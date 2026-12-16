use std::{fmt, net::SocketAddr, sync::Arc};

use alloy_signer::utils::public_key_to_address;
use base_health::{HealthzApiServer, HealthzRpc};
use base_proof_host::ProverConfig;
use base_proof_primitives::{EnclaveApiServer, ProofRequest, ProofResult, ProverApiServer};
use base_proof_tee_nitro_enclave::{
    EnclaveClient, EnclaveFailure, EnclaveLinkError, EnclaveRequest,
};
use jsonrpsee::{
    RpcModule,
    core::{RpcResult, async_trait},
    server::{Server, ServerHandle, middleware::http::ProxyGetRequestLayer},
};
use k256::ecdsa::VerifyingKey;
use tracing::{info, warn};

use super::{
    health::{RegistrationHealthConfig, RegistrationHealthzRpc},
    pool::{NitroEnclavePool, NitroEnclavePoolError},
    registration::RegistrationChecker,
};

/// Host-side TEE prover server exposing a JSON-RPC interface.
///
/// Implements two JSON-RPC namespaces:
/// - `prover_*`: proving operations (forwarded to the enclave over the Enclave link)
/// - `enclave_*`: signer info queries (also forwarded over the Enclave link)
pub struct NitroProverServer {
    pool: NitroEnclavePool,
    registration_health: Option<RegistrationHealthConfig>,
}

impl fmt::Debug for NitroProverServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NitroProverServer").finish_non_exhaustive()
    }
}

impl NitroProverServer {
    fn rpc_err(code: i32, err: impl std::fmt::Display) -> jsonrpsee::types::ErrorObjectOwned {
        jsonrpsee::types::ErrorObjectOwned::owned(code, err.to_string(), None::<()>)
    }

    fn link_err(err: EnclaveLinkError) -> jsonrpsee::types::ErrorObjectOwned {
        match err {
            EnclaveLinkError::Enclave(EnclaveFailure::InvalidRequest(_)) => {
                Self::rpc_err(-32602, err)
            }
            _ => Self::rpc_err(-32001, err),
        }
    }

    fn pool_err(err: NitroEnclavePoolError) -> jsonrpsee::types::ErrorObjectOwned {
        match err {
            NitroEnclavePoolError::Registration(e) => {
                warn!(error = %e, "rejecting proof request: signer validation failed");
                Self::rpc_err(-32001, e)
            }
            NitroEnclavePoolError::Busy => Self::rpc_err(-32002, err),
            NitroEnclavePoolError::RegistrationCheckerMismatch { .. }
            | NitroEnclavePoolError::Prover(_) => Self::rpc_err(-32000, err),
        }
    }

    /// Create a server with the given prover config and enclave client.
    pub fn new(config: ProverConfig, enclave_client: Arc<EnclaveClient>) -> Self {
        Self::new_multi(config, vec![enclave_client])
    }

    /// Create a server with multiple enclave clients for dual-enclave deployments.
    ///
    /// # Panics
    ///
    /// Panics if `enclave_clients` is empty.
    pub fn new_multi(config: ProverConfig, enclave_clients: Vec<Arc<EnclaveClient>>) -> Self {
        let pool = NitroEnclavePool::new_multi(config, enclave_clients);
        Self { pool, registration_health: None }
    }

    /// Enables registration-gated health checks.
    pub fn with_registration_health(mut self, config: RegistrationHealthConfig) -> Self {
        self.registration_health = Some(config);
        self
    }

    /// Start the JSON-RPC HTTP server on the given address.
    pub async fn run(self, addr: SocketAddr) -> eyre::Result<ServerHandle> {
        // SECURITY: This unauthenticated RPC server is an internal control-plane endpoint.
        // Deployments must restrict it to trusted components on a private network.
        let middleware = tower::ServiceBuilder::new()
            .layer(ProxyGetRequestLayer::new([("/healthz", "healthz")])?);
        let server = Server::builder().set_http_middleware(middleware).build(addr).await?;
        let addr = server.local_addr()?;
        info!(addr = %addr, "nitro rpc server started");

        let mut module = RpcModule::new(());
        let enclave_clients = self.pool.enclave_clients();
        let mut pool = self.pool;

        let checker = match self.registration_health {
            Some(config) => {
                info!(
                    registry = %config.registry_address,
                    "registration-gated health and proving guard enabled"
                );
                let checker = Arc::new(
                    RegistrationChecker::from_health_config(enclave_clients.clone(), &config)
                        .map_err(|e| eyre::eyre!("registration checker init failed: {e}"))?,
                );
                module.merge(
                    RegistrationHealthzRpc::new(env!("CARGO_PKG_VERSION"), Arc::clone(&checker))
                        .into_rpc(),
                )?;
                Some(checker)
            }
            None => {
                module.merge(HealthzRpc::new(env!("CARGO_PKG_VERSION")).into_rpc())?;
                None
            }
        };

        if let Some(checker) = checker {
            pool = pool
                .with_registration_checker(checker)
                .map_err(|e| eyre::eyre!("registration checker init failed: {e}"))?;
        }
        module.merge(NitroProverRpc { pool: Arc::new(pool) }.into_rpc())?;

        module.merge(NitroSignerRpc { enclave_clients }.into_rpc())?;

        Ok(server.start(module))
    }

    /// Start the registrar-facing signer API without exposing proof execution.
    pub async fn run_registrar_rpc_server(
        addr: SocketAddr,
        enclave_clients: Vec<Arc<EnclaveClient>>,
        registration_checker: Option<Arc<RegistrationChecker>>,
    ) -> eyre::Result<ServerHandle> {
        // SECURITY: This unauthenticated RPC server is an internal control-plane endpoint.
        // Deployments must restrict it to trusted components on a private network.
        let middleware = tower::ServiceBuilder::new()
            .layer(ProxyGetRequestLayer::new([("/healthz", "healthz"), ("/readyz", "readyz")])?);
        let server = Server::builder().set_http_middleware(middleware).build(addr).await?;
        let addr = server.local_addr()?;
        info!(addr = %addr, "nitro registrar rpc server started");

        let mut module = RpcModule::new(());
        module.register_method("readyz", |_, _, _| RpcResult::Ok(()))?;
        match registration_checker {
            Some(checker) => {
                module.merge(
                    RegistrationHealthzRpc::new(env!("CARGO_PKG_VERSION"), checker).into_rpc(),
                )?;
            }
            None => {
                module.merge(HealthzRpc::new(env!("CARGO_PKG_VERSION")).into_rpc())?;
            }
        }
        module.merge(NitroSignerRpc { enclave_clients }.into_rpc())?;

        Ok(server.start(module))
    }
}

/// Inner RPC handler for `prover_*` methods.
struct NitroProverRpc {
    pool: Arc<NitroEnclavePool>,
}

#[async_trait]
impl ProverApiServer for NitroProverRpc {
    async fn prove(&self, request: ProofRequest) -> RpcResult<ProofResult> {
        self.pool.prove(request).await.map_err(NitroProverServer::pool_err)
    }
}

/// Inner RPC handler for `enclave_*` methods.
///
/// All-or-nothing: both `signer_public_key` and `signer_attestation` fail if
/// **any** enclave client is unreachable.  Callers need the complete set of keys /
/// attestations (one per enclave) to register all signers onchain, so a
/// partial response would be unusable.
struct NitroSignerRpc {
    enclave_clients: Vec<Arc<EnclaveClient>>,
}

#[async_trait]
impl EnclaveApiServer for NitroSignerRpc {
    async fn signer_public_key(&self) -> RpcResult<Vec<Vec<u8>>> {
        let mut keys = Vec::with_capacity(self.enclave_clients.len());
        for enclave_client in &self.enclave_clients {
            keys.push(
                enclave_client.signer_public_key().await.map_err(NitroProverServer::link_err)?,
            );
        }
        // Per-call signer log so an investigator can trace every signer
        // the host has ever returned to the registrar. Makes a silent
        // mid-run enclave re-key visible as a sequence of log lines
        // with changing addresses.
        let signers: Vec<String> = keys
            .iter()
            .map(|k| {
                VerifyingKey::from_sec1_bytes(k)
                    .map(|vk| format!("{}", public_key_to_address(&vk)))
                    .unwrap_or_else(|e| {
                        warn!(error = %e, "failed to parse enclave signer public key");
                        "<unparseable>".to_string()
                    })
            })
            .collect();
        info!(signers = ?signers, "nitro_host.signer_public_key_rpc");
        Ok(keys)
    }

    async fn signer_attestation(
        &self,
        user_data: Option<Vec<u8>>,
        nonces: Option<Vec<Vec<u8>>>,
    ) -> RpcResult<Vec<Vec<u8>>> {
        if nonces.as_ref().is_some_and(|items| items.len() != self.enclave_clients.len()) {
            return Err(NitroProverServer::rpc_err(
                -32602,
                format!("nonces length must equal signer count {}", self.enclave_clients.len()),
            ));
        }

        EnclaveRequest::SignerAttestation { user_data: user_data.clone(), nonce: None }
            .validate()
            .map_err(|error| NitroProverServer::link_err(error.into()))?;
        for nonce in nonces.iter().flatten() {
            EnclaveRequest::SignerAttestation { user_data: None, nonce: Some(nonce.clone()) }
                .validate()
                .map_err(|error| NitroProverServer::link_err(error.into()))?;
        }

        let mut attestations = Vec::with_capacity(self.enclave_clients.len());
        for (index, enclave_client) in self.enclave_clients.iter().enumerate() {
            let nonce = nonces.as_ref().map(|items| items[index].clone());
            attestations.push(
                enclave_client
                    .signer_attestation(user_data.clone(), nonce)
                    .await
                    .map_err(NitroProverServer::link_err)?,
            );
        }
        Ok(attestations)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use base_proof_primitives::EnclaveApiServer;
    use base_proof_tee_nitro_enclave::Server as EnclaveServer;
    use jsonrpsee::core::client::ClientT as _;

    use super::*;
    use crate::test_utils::MockRegistry;

    async fn http_status(addr: std::net::SocketAddr, path: &str) -> u16 {
        reqwest::get(format!("http://{addr}{path}")).await.unwrap().status().as_u16()
    }

    #[tokio::test]
    async fn signer_public_key_routed_to_enclave_client() {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(Arc::clone(&server)));
        let expected = server.signer_public_key();

        let rpc = NitroSignerRpc { enclave_clients: vec![enclave_client] };
        let result = EnclaveApiServer::signer_public_key(&rpc).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], expected);
        assert_eq!(result[0].len(), 65);
        assert_eq!(result[0][0], 0x04);
    }

    #[tokio::test]
    async fn healthz_returns_version() {
        let rpc = HealthzRpc::new(env!("CARGO_PKG_VERSION"));
        let result = HealthzApiServer::healthz(&rpc).await.unwrap();
        assert_eq!(result.version, env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn registrar_rpc_server_exposes_signer_api() {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(Arc::clone(&server)));
        let expected = server.signer_public_key();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let handle = NitroProverServer::run_registrar_rpc_server(addr, vec![enclave_client], None)
            .await
            .unwrap();
        let client = jsonrpsee::http_client::HttpClientBuilder::default()
            .build(format!("http://{addr}"))
            .unwrap();

        let result: Vec<Vec<u8>> =
            client.request("enclave_signerPublicKey", jsonrpsee::rpc_params![]).await.unwrap();
        assert_eq!(result, vec![expected]);
        handle.stop().unwrap();
    }

    #[tokio::test]
    async fn registrar_rpc_server_uses_shared_registration_checker() {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        let registry = MockRegistry::new(true);
        let call_count = Arc::clone(&registry.call_count);
        let checker = Arc::new(
            RegistrationChecker::new(vec![Arc::clone(&enclave_client)], registry.clone()).unwrap(),
        );
        assert!(checker.check_health().await.unwrap());
        registry.validity.lock().unwrap().reset(Err("mock RPC failure"));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let handle = NitroProverServer::run_registrar_rpc_server(
            addr,
            vec![enclave_client],
            Some(Arc::clone(&checker)),
        )
        .await
        .unwrap();
        let client = jsonrpsee::http_client::HttpClientBuilder::default()
            .build(format!("http://{addr}"))
            .unwrap();

        let result: base_health::HealthzResponse =
            client.request("healthz", jsonrpsee::rpc_params![]).await.unwrap();
        assert_eq!(result.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(call_count.load(Ordering::Relaxed), 1);
        handle.stop().unwrap();
    }

    #[tokio::test]
    async fn registrar_rpc_server_healthz_accepts_pending_image() {
        let pending = alloy_primitives::B256::repeat_byte(1);
        let registry = MockRegistry::new(false);
        registry.image_hash.lock().unwrap().reset(Ok(pending));
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        let checker = Arc::new(
            RegistrationChecker::new(vec![Arc::clone(&enclave_client)], registry)
                .unwrap()
                .with_pending_image_hash(Some(pending))
                .unwrap(),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let handle =
            NitroProverServer::run_registrar_rpc_server(addr, vec![enclave_client], Some(checker))
                .await
                .unwrap();

        let status = http_status(addr, "/healthz").await;
        handle.stop().unwrap();
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn registrar_rpc_server_readyz_bypasses_registration() {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        let registry = MockRegistry::new(false);
        let call_count = Arc::clone(&registry.call_count);
        let checker = Arc::new(
            RegistrationChecker::new(vec![Arc::clone(&enclave_client)], registry).unwrap(),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let handle =
            NitroProverServer::run_registrar_rpc_server(addr, vec![enclave_client], Some(checker))
                .await
                .unwrap();

        let client = jsonrpsee::http_client::HttpClientBuilder::default()
            .build(format!("http://{addr}"))
            .unwrap();
        client.request::<(), _>("readyz", jsonrpsee::rpc_params![]).await.unwrap();
        assert_eq!(call_count.load(Ordering::Relaxed), 0);
        assert_eq!(http_status(addr, "/readyz").await, 200);
        assert_eq!(call_count.load(Ordering::Relaxed), 0);
        assert_eq!(http_status(addr, "/healthz").await, 500);
        assert_eq!(call_count.load(Ordering::Relaxed), 1);
        handle.stop().unwrap();
    }

    #[tokio::test]
    async fn signer_attestation_routed_to_enclave_client() {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(Arc::clone(&server)));

        let rpc = NitroSignerRpc { enclave_clients: vec![enclave_client] };
        // NSM is unavailable outside a real Nitro enclave, so attestation fails.
        // Assert the error is propagated (not swallowed) through the RPC layer.
        let result = EnclaveApiServer::signer_attestation(&rpc, None, None).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn signer_attestation_validates_second_nonce_before_contacting_enclaves() {
        let client =
            Arc::new(EnclaveClient::in_process(Arc::new(EnclaveServer::new_local().unwrap())));
        let rpc = NitroSignerRpc { enclave_clients: vec![Arc::clone(&client), client] };
        let nonces = vec![Vec::new(), vec![0; EnclaveRequest::MAX_NONCE_BYTES + 1]];

        let err = EnclaveApiServer::signer_attestation(&rpc, None, Some(nonces)).await.unwrap_err();

        assert_eq!(err.code(), -32602);
        assert!(err.message().contains("nonce"));
    }

    #[tokio::test]
    async fn signer_attestation_rejects_oversized_user_data() {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(Arc::clone(&server)));
        let rpc = NitroSignerRpc { enclave_clients: vec![enclave_client] };

        let oversized = vec![0u8; EnclaveRequest::MAX_USER_DATA_BYTES + 1];
        let result = EnclaveApiServer::signer_attestation(&rpc, Some(oversized), None).await;
        let err = result.unwrap_err();
        assert_eq!(err.code(), -32602);
        assert!(err.message().contains("user_data"));
    }

    #[tokio::test]
    async fn signer_attestation_rejects_oversized_nonce() {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(Arc::clone(&server)));
        let rpc = NitroSignerRpc { enclave_clients: vec![enclave_client] };

        let oversized = vec![0u8; EnclaveRequest::MAX_NONCE_BYTES + 1];
        let result = EnclaveApiServer::signer_attestation(&rpc, None, Some(vec![oversized])).await;
        let err = result.unwrap_err();
        assert_eq!(err.code(), -32602);
        assert!(err.message().contains("nonce"));
    }

    #[tokio::test]
    async fn signer_attestation_rejects_nonce_count_mismatch() {
        let server_a = Arc::new(EnclaveServer::new_local().unwrap());
        let server_b = Arc::new(EnclaveServer::new_local().unwrap());
        let rpc = NitroSignerRpc {
            enclave_clients: vec![
                Arc::new(EnclaveClient::in_process(server_a)),
                Arc::new(EnclaveClient::in_process(server_b)),
            ],
        };

        let result =
            EnclaveApiServer::signer_attestation(&rpc, None, Some(vec![vec![0u8; 32]])).await;
        let err = result.unwrap_err();
        assert_eq!(err.code(), -32602);
        assert!(err.message().contains("nonces length"));
    }

    #[test]
    fn pool_busy_error_maps_to_retryable_rpc_code() {
        let err = NitroProverServer::pool_err(NitroEnclavePoolError::Busy);
        assert_eq!(err.code(), -32002);
        assert!(err.message().contains("enclave busy"));
    }
}
