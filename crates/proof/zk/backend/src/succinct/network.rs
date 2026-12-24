//! SP1 prover network [`ZkProver`] backend.
//!
//! This backend ports the old SP1 network range-proof path into the new
//! stateless worker shape. `submit` generates the range witness and submits it to
//! the network, `poll` checks the network proof request status, and `download`
//! fetches and serializes the completed proof for `submitProof`.

use std::{
    fmt,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy_primitives::B256;
use async_trait::async_trait;
use backoff::{ExponentialBackoff, ExponentialBackoffBuilder};
use base_common_genesis::RollupConfig;
use base_proof_zk_host::{
    ProofJobAttempt, SubmittedBackendSession, ZkDownloadRequest, ZkProver, ZkProverError,
    ZkSessionState,
};
use base_prover_service_protocol::{ProofResult, SnarkPlonkProofRequest, ZkProofRequest};
use reqwest::redirect;
use sp1_sdk::{
    HashableKey, NetworkProver, ProveRequest, Prover, ProverClient, ProvingKey,
    SP1ProofWithPublicValues, SP1ProvingKey,
    network::{
        NetworkMode,
        proto::{
            GetProofRequestStatusResponse,
            auction_network::prover_network_client::ProverNetworkClient,
            auction_types::GetProofRequestStatusRequest,
            types::{FulfillmentStatus, FulfillmentStrategy, ProofRequest},
        },
        signer::NetworkSigner,
    },
};
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tracing::{error, info, warn};

use crate::succinct::{
    OpSuccinctWitnessProvider, SuccinctProofVerifier, SuccinctRpcConfig, SuccinctVerificationKeys,
    SuccinctZkProverBuildError, SuccinctZkProverBuilder,
};

macro_rules! backend_error {
    ($($arg:tt)*) => {
        ZkProverError::Backend(std::io::Error::other(format!($($arg)*)).into())
    };
}

/// SP1 Network backend settings.
#[derive(Clone)]
pub struct SuccinctNetworkBackendConfig {
    /// Shared RPC settings.
    pub rpc: SuccinctRpcConfig,
    /// SP1 network requester private key, or KMS key ARN when `use_kms_requester` is true.
    pub network_private_key: String,
    /// Use the requester key as an AWS KMS ARN instead of a local private key.
    pub use_kms_requester: bool,
    /// Proof timeout.
    pub timeout: Duration,
    /// Cycle limit for range proof requests.
    pub range_cycle_limit: u64,
    /// Gas limit for range proof requests.
    pub range_gas_limit: u64,
    /// Cycle limit for aggregation proof requests.
    pub aggregation_cycle_limit: u64,
    /// Gas limit for aggregation proof requests.
    pub aggregation_gas_limit: u64,
}

impl fmt::Debug for SuccinctNetworkBackendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuccinctNetworkBackendConfig")
            .field("rpc", &self.rpc)
            .field("network_private_key", &"<redacted>")
            .field("use_kms_requester", &self.use_kms_requester)
            .field("timeout", &self.timeout)
            .field("range_cycle_limit", &self.range_cycle_limit)
            .field("range_gas_limit", &self.range_gas_limit)
            .field("aggregation_cycle_limit", &self.aggregation_cycle_limit)
            .field("aggregation_gas_limit", &self.aggregation_gas_limit)
            .finish()
    }
}

/// Configuration for [`NetworkZkProver`].
#[derive(Clone)]
pub struct NetworkZkProverConfig {
    /// Pre-built SP1 network prover.
    pub network_prover: Arc<NetworkProver>,
    /// SP1 Network gRPC RPC URL used for bounded proof status lookups and artifact downloads.
    pub rpc_url: String,
    /// Range program proving key.
    pub range_pk: Arc<SP1ProvingKey>,
    /// Aggregation program proving key.
    pub aggregation_pk: Arc<SP1ProvingKey>,
    /// Effective rollup config mirroring `BootInfo::load`, used to verify downloaded proofs.
    pub effective_rollup_config: RollupConfig,
    /// Proof timeout.
    pub timeout: Duration,
    /// Cycle limit for range proof requests.
    pub range_cycle_limit: u64,
    /// Gas limit for range proof requests.
    pub range_gas_limit: u64,
    /// Cycle limit for aggregation proof requests.
    pub aggregation_cycle_limit: u64,
    /// Gas limit for aggregation proof requests.
    pub aggregation_gas_limit: u64,
}

impl fmt::Debug for NetworkZkProverConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let range_pk = self.range_pk.verifying_key().bytes32();
        let aggregation_pk = self.aggregation_pk.verifying_key().bytes32();

        f.debug_struct("NetworkZkProverConfig")
            .field("rpc_url", &self.rpc_url)
            .field("range_pk", &range_pk)
            .field("aggregation_pk", &aggregation_pk)
            .field("chain_id", &self.effective_rollup_config.l2_chain_id.id())
            .field("timeout", &self.timeout)
            .field("range_cycle_limit", &self.range_cycle_limit)
            .field("range_gas_limit", &self.range_gas_limit)
            .field("aggregation_cycle_limit", &self.aggregation_cycle_limit)
            .field("aggregation_gas_limit", &self.aggregation_gas_limit)
            .finish_non_exhaustive()
    }
}

/// [`ZkProver`] backed by the SP1 prover network.
#[derive(Clone)]
pub struct NetworkZkProver {
    provider: OpSuccinctWitnessProvider,
    config: NetworkZkProverConfig,
    verification_keys: SuccinctVerificationKeys,
    http_client: reqwest::Client,
    status_channel: Arc<OnceLock<Channel>>,
}

impl std::fmt::Debug for NetworkZkProver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkZkProver").finish_non_exhaustive()
    }
}

impl NetworkZkProver {
    /// Create a network prover with a witness provider and network config.
    ///
    /// Derives [`SuccinctVerificationKeys`] directly from `config.range_pk`,
    /// `config.aggregation_pk`, and `config.effective_rollup_config` so proving and verifying keys
    /// cannot diverge.
    pub fn new(
        provider: OpSuccinctWitnessProvider,
        config: NetworkZkProverConfig,
    ) -> Result<Self, SuccinctZkProverBuildError> {
        let verification_keys = SuccinctVerificationKeys::new(
            config.range_pk.verifying_key().clone(),
            config.aggregation_pk.verifying_key().clone(),
            config.effective_rollup_config.clone(),
        );
        let http_client = Self::build_artifact_http_client()?;
        Ok(Self {
            provider,
            config,
            verification_keys,
            http_client,
            status_channel: Arc::new(OnceLock::new()),
        })
    }

    /// Builds an SP1 Network backend.
    pub async fn build_until_cancelled(
        config: SuccinctNetworkBackendConfig,
        witness_provider: Option<OpSuccinctWitnessProvider>,
        cancel: &CancellationToken,
    ) -> Result<Option<Arc<dyn ZkProver>>, SuccinctZkProverBuildError> {
        let SuccinctNetworkBackendConfig {
            rpc,
            network_private_key,
            use_kms_requester,
            timeout,
            range_cycle_limit,
            range_gas_limit,
            aggregation_cycle_limit,
            aggregation_gas_limit,
        } = config;

        info!(backend = "network", "using Succinct SP1 Network backend");
        info!("computing range and aggregation proving keys");
        let Some((range_pk, _range_vk, aggregation_pk, _aggregation_vk)) =
            SuccinctZkProverBuilder::complete_unless_cancelled(
                cancel,
                async {
                    super::utils::cluster_setup_keys().await.map_err(|error| {
                        SuccinctZkProverBuildError::boxed_operation(
                            "failed to compute proving keys",
                            error.into_boxed_dyn_error(),
                        )
                    })
                },
                "proving_keys",
            )
            .await?
        else {
            return Ok(None);
        };
        info!("range and aggregation proving keys computed successfully");

        let provider = match witness_provider {
            Some(provider) => provider,
            None => {
                let Some(provider) =
                    SuccinctZkProverBuilder::build_witness_provider(rpc, cancel).await?
                else {
                    return Ok(None);
                };
                provider
            }
        };
        let effective_rollup_config = provider.effective_rollup_config().map_err(|error| {
            SuccinctZkProverBuildError::operation(
                "failed to resolve effective rollup config",
                error,
            )
        })?;

        // This worker always submits public SP1 Network auction requests; reserved and hosted
        // capacity are intentionally not exposed as deployment knobs.
        let fulfillment_strategy = FulfillmentStrategy::Auction;
        let network_mode = NetworkMode::Mainnet;
        let Some(network_signer) =
            Self::network_signer(network_private_key, use_kms_requester, cancel).await?
        else {
            return Ok(None);
        };

        let rpc_url = Self::resolve_rpc_url(network_mode);
        let builder_rpc_url = rpc_url.clone();
        info!(
            network_mode = ?network_mode,
            fulfillment_strategy = ?fulfillment_strategy,
            "creating SP1 Network prover"
        );
        let Some(network_prover) = SuccinctZkProverBuilder::complete_unless_cancelled(
            cancel,
            async move {
                Ok(ProverClient::builder()
                    .network_for(network_mode)
                    .rpc_url(&builder_rpc_url)
                    .signer(network_signer)
                    .build()
                    .await)
            },
            "sp1_network_prover",
        )
        .await?
        else {
            return Ok(None);
        };
        let network_prover = Arc::new(network_prover);

        let prover_config = NetworkZkProverConfig {
            network_prover,
            rpc_url,
            range_pk: range_pk.into(),
            aggregation_pk: aggregation_pk.into(),
            effective_rollup_config,
            timeout,
            range_cycle_limit,
            range_gas_limit,
            aggregation_cycle_limit,
            aggregation_gas_limit,
        };

        Ok(Some(Arc::new(Self::new(provider, prover_config)?)))
    }

    const ARTIFACT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
    const ARTIFACT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
    const STATUS_RPC_TIMEOUT: Duration = Duration::from_secs(60);
    const STATUS_RPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
    /// Upper bound on upfront `Vec::with_capacity` from an untrusted `Content-Length` header.
    pub const MAX_INITIAL_DOWNLOAD_CAPACITY_BYTES: usize = 4 * 1024 * 1024;
    /// Maximum number of `https://` redirect hops followed when downloading a proof artifact.
    pub const MAX_ARTIFACT_REDIRECTS: usize = 3;
    /// Maximum total attempts (initial + retries) for transient SP1 Network status/artifact errors.
    pub const MAX_TRANSIENT_DOWNLOAD_ATTEMPTS: usize = 3;
    const RETRY_INITIAL_INTERVAL: Duration = Duration::from_millis(250);
    const RETRY_MAX_INTERVAL: Duration = Duration::from_secs(4);

    /// Builds the hardened HTTP client used for SP1 Network proof artifact downloads.
    ///
    /// Enforces connect/request timeouts and restricts redirects to at most
    /// [`Self::MAX_ARTIFACT_REDIRECTS`] hops over `https://`.
    pub fn build_artifact_http_client() -> Result<reqwest::Client, SuccinctZkProverBuildError> {
        reqwest::Client::builder()
            .connect_timeout(Self::ARTIFACT_CONNECT_TIMEOUT)
            .timeout(Self::ARTIFACT_DOWNLOAD_TIMEOUT)
            .redirect(Self::https_only_redirect_policy())
            .build()
            .map_err(|error| {
                SuccinctZkProverBuildError::operation(
                    "failed to build SP1 Network artifact HTTP client",
                    error,
                )
            })
    }

    fn https_only_redirect_policy() -> redirect::Policy {
        redirect::Policy::custom(|attempt| {
            // `attempt.previous()` includes the initial URL, so `previous().len()` equals the
            // number of redirects that would be followed if this attempt proceeds.
            if attempt.previous().len() > Self::MAX_ARTIFACT_REDIRECTS {
                attempt.error("too many redirects downloading SP1 Network proof artifact")
            } else if attempt.url().scheme() != "https" {
                attempt.error("refusing redirect to non-HTTPS SP1 Network proof artifact URI")
            } else {
                attempt.follow()
            }
        })
    }

    fn download_retry_backoff() -> ExponentialBackoff {
        ExponentialBackoffBuilder::new()
            .with_initial_interval(Self::RETRY_INITIAL_INTERVAL)
            .with_max_interval(Self::RETRY_MAX_INTERVAL)
            .with_max_elapsed_time(None)
            .build()
    }

    fn retry_or_permanent(
        attempt: usize,
        max_attempts: usize,
        error: ZkProverError,
    ) -> backoff::Error<ZkProverError> {
        if attempt < max_attempts {
            backoff::Error::transient(error)
        } else {
            backoff::Error::permanent(error)
        }
    }

    /// Returns true if a gRPC status code is transient and safe to retry for read-only lookups.
    pub const fn is_transient_grpc_code(code: tonic::Code) -> bool {
        matches!(
            code,
            tonic::Code::Unavailable
                | tonic::Code::DeadlineExceeded
                | tonic::Code::ResourceExhausted
                | tonic::Code::Aborted
                | tonic::Code::Unknown
                | tonic::Code::Internal
        )
    }

    /// Returns true if an HTTP status code is transient and safe to retry for artifact downloads.
    pub fn is_transient_http_status(status: reqwest::StatusCode) -> bool {
        status.is_server_error()
            || matches!(
                status,
                reqwest::StatusCode::REQUEST_TIMEOUT | reqwest::StatusCode::TOO_MANY_REQUESTS
            )
    }

    /// Computes a bounded initial `Vec` capacity from an optional `Content-Length` header so an
    /// untrusted header cannot force an upfront allocation of `max_bytes`.
    pub fn initial_download_capacity(content_length: Option<u64>, max_bytes: usize) -> usize {
        content_length
            .and_then(|len| usize::try_from(len).ok())
            .map_or(0, |len| len.min(max_bytes).min(Self::MAX_INITIAL_DOWNLOAD_CAPACITY_BYTES))
    }

    /// Resolves the SP1 Network gRPC URL matching `sp1-sdk`'s `NETWORK_RPC_URL` override.
    pub fn resolve_rpc_url(network_mode: NetworkMode) -> String {
        std::env::var("NETWORK_RPC_URL")
            .ok()
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| sp1_sdk::network::get_default_rpc_url_for_mode(network_mode))
    }

    fn status_channel(&self) -> Result<Channel, ZkProverError> {
        if let Some(channel) = self.status_channel.get() {
            return Ok(channel.clone());
        }
        let mut endpoint = Endpoint::new(self.config.rpc_url.clone())
            .map_err(|e| backend_error!("invalid SP1 Network RPC URL: {e}"))?
            .timeout(Self::STATUS_RPC_TIMEOUT)
            .connect_timeout(Self::STATUS_RPC_CONNECT_TIMEOUT)
            .keep_alive_while_idle(true)
            .http2_keep_alive_interval(Duration::from_secs(15))
            .keep_alive_timeout(Duration::from_secs(15))
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .tcp_nodelay(true);
        if self.config.rpc_url.starts_with("https://") {
            endpoint = endpoint
                .tls_config(ClientTlsConfig::new().with_enabled_roots())
                .map_err(|e| backend_error!("failed to configure SP1 Network TLS: {e}"))?;
        }
        let channel = endpoint.connect_lazy();
        Ok(self.status_channel.get_or_init(|| channel).clone())
    }

    /// Builds an SP1 Network signer.
    pub async fn network_signer(
        key: String,
        use_kms_requester: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<NetworkSigner>, SuccinctZkProverBuildError> {
        if use_kms_requester {
            SuccinctZkProverBuilder::complete_unless_cancelled(
                cancel,
                async {
                    NetworkSigner::aws_kms(&key).await.map_err(|error| {
                        SuccinctZkProverBuildError::operation(
                            "failed to create KMS network signer",
                            error,
                        )
                    })
                },
                "kms_network_signer",
            )
            .await
        } else {
            NetworkSigner::local(&key).map(Some).map_err(|error| {
                SuccinctZkProverBuildError::operation(
                    "failed to create local network signer",
                    error,
                )
            })
        }
    }

    /// Parse a network proof ID from its hex string representation.
    pub fn parse_proof_id(proof_id: &str) -> Result<B256, ZkProverError> {
        proof_id.parse::<B256>().map_err(|e| backend_error!("invalid network proof ID: {e}"))
    }

    /// Map SP1 Network fulfillment and execution status codes to the service session state.
    pub fn session_state_from_status(
        fulfillment_status: i32,
        execution_status: i32,
    ) -> ZkSessionState {
        match FulfillmentStatus::try_from(fulfillment_status) {
            Ok(FulfillmentStatus::Fulfilled) => ZkSessionState::Completed,
            Ok(FulfillmentStatus::Unfulfillable) => ZkSessionState::Failed(format!(
                "proof unfulfillable, execution_status={execution_status}"
            )),
            Ok(FulfillmentStatus::Reverted) => {
                ZkSessionState::Failed("proof request reverted".to_string())
            }
            Ok(FulfillmentStatus::Expired) => {
                ZkSessionState::Failed("proof request expired".to_string())
            }
            Ok(
                FulfillmentStatus::UnspecifiedFulfillmentStatus
                | FulfillmentStatus::Requested
                | FulfillmentStatus::Assigned,
            ) => ZkSessionState::Running,
            Err(_) => ZkSessionState::Failed(format!(
                "unknown network proof fulfillment status: {fulfillment_status}"
            )),
        }
    }

    /// Map an SP1 Network proof status response to the service session state.
    pub fn session_state(status: &GetProofRequestStatusResponse) -> ZkSessionState {
        Self::session_state_from_status(status.fulfillment_status(), status.execution_status())
    }

    /// Map an SP1 Network proof request details record to the service session state.
    pub fn session_state_from_request(request: &ProofRequest) -> ZkSessionState {
        Self::session_state_from_status(request.fulfillment_status, request.execution_status)
    }

    /// Returns true if any error in `error`'s chain is a gRPC `NotFound` status.
    pub fn is_tonic_not_found(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<tonic::Status>()
                .is_some_and(|status| status.code() == tonic::Code::NotFound)
        })
    }

    /// Fetches the SP1 Network proof request status metadata (including `proof_uri`) without
    /// triggering `sp1-sdk`'s unbounded inline `bincode::deserialize`, retrying transient gRPC
    /// failures up to [`Self::MAX_TRANSIENT_DOWNLOAD_ATTEMPTS`] attempts.
    pub async fn get_network_proof_status_metadata(
        &self,
        backend_session_id: &str,
    ) -> Result<GetProofRequestStatusResponse, ZkProverError> {
        let proof_id = Self::parse_proof_id(backend_session_id)?;
        let channel = self.status_channel()?;
        let request_id = proof_id.to_vec();
        let attempts = AtomicUsize::new(0);
        let response = backoff::future::retry(Self::download_retry_backoff(), || {
            let channel = channel.clone();
            let request_id = request_id.clone();
            let attempt = attempts.fetch_add(1, Ordering::Relaxed) + 1;
            async move {
                let mut client = ProverNetworkClient::new(channel);
                match client
                    .get_proof_request_status(GetProofRequestStatusRequest { request_id })
                    .await
                {
                    Ok(response) => Ok(response.into_inner()),
                    Err(status) if status.code() == tonic::Code::NotFound => {
                        Err(backoff::Error::permanent(ZkProverError::BackendSessionNotFound {
                            backend_session_id: backend_session_id.to_owned(),
                        }))
                    }
                    Err(status) if Self::is_transient_grpc_code(status.code()) => {
                        let wrapped =
                            backend_error!("failed to get network proof status: {status}");
                        if attempt < Self::MAX_TRANSIENT_DOWNLOAD_ATTEMPTS {
                            warn!(
                                backend_session_id = %backend_session_id,
                                attempt,
                                code = ?status.code(),
                                error = %status,
                                "transient SP1 Network status lookup error; retrying"
                            );
                        }
                        Err(Self::retry_or_permanent(
                            attempt,
                            Self::MAX_TRANSIENT_DOWNLOAD_ATTEMPTS,
                            wrapped,
                        ))
                    }
                    Err(status) => Err(backoff::Error::permanent(backend_error!(
                        "failed to get network proof status: {status}"
                    ))),
                }
            }
        })
        .await?;
        Ok(GetProofRequestStatusResponse::Auction(response))
    }

    /// Downloads and bincode-decodes a proof artifact from an `https://` `proof_uri` using a
    /// strict byte cap, bounded transient retries, and off-runtime deserialization.
    pub async fn download_proof_artifact(
        http_client: &reqwest::Client,
        backend_session_id: &str,
        proof_uri: &str,
    ) -> Result<SP1ProofWithPublicValues, ZkProverError> {
        Self::download_proof_artifact_with_options(
            http_client,
            backend_session_id,
            proof_uri,
            SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
            false,
            Self::MAX_TRANSIENT_DOWNLOAD_ATTEMPTS,
            Self::download_retry_backoff(),
        )
        .await
    }

    async fn download_proof_artifact_with_options(
        http_client: &reqwest::Client,
        backend_session_id: &str,
        proof_uri: &str,
        max_bytes: usize,
        allow_http: bool,
        max_attempts: usize,
        retry_backoff: ExponentialBackoff,
    ) -> Result<SP1ProofWithPublicValues, ZkProverError> {
        let parsed =
            url::Url::parse(proof_uri).map_err(|error| ZkProverError::BackendDownloadFailed {
                backend_session_id: backend_session_id.to_owned(),
                source: format!("invalid network proof artifact URI: {error}").into(),
            })?;
        let scheme_allowed = if allow_http {
            matches!(parsed.scheme(), "http" | "https")
        } else {
            parsed.scheme() == "https"
        };
        if !scheme_allowed {
            return Err(ZkProverError::BackendDownloadFailed {
                backend_session_id: backend_session_id.to_owned(),
                source: format!(
                    "unsupported network proof artifact URI scheme: {}",
                    parsed.scheme()
                )
                .into(),
            });
        }

        let max_attempts = max_attempts.max(1);
        let attempts = AtomicUsize::new(0);
        let bytes = backoff::future::retry(retry_backoff, || {
            let url = parsed.clone();
            let attempt = attempts.fetch_add(1, Ordering::Relaxed) + 1;
            async move {
                let mut response = http_client.get(url).send().await.map_err(|error| {
                    let is_redirect = error.is_redirect();
                    // Strip the URL so presigned artifact query parameters never enter logs/errors.
                    let sanitized = error.without_url();
                    let wrapped =
                        backend_error!("failed to download network proof artifact: {sanitized}");
                    if is_redirect {
                        backoff::Error::permanent(wrapped)
                    } else {
                        if attempt < max_attempts {
                            warn!(
                                backend_session_id = %backend_session_id,
                                attempt,
                                error = %sanitized,
                                "transient SP1 Network artifact download error; retrying"
                            );
                        }
                        Self::retry_or_permanent(attempt, max_attempts, wrapped)
                    }
                })?;

                let status = response.status();
                if matches!(status, reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE) {
                    return Err(backoff::Error::permanent(ZkProverError::BackendDownloadFailed {
                        backend_session_id: backend_session_id.to_owned(),
                        source: format!("network proof artifact unavailable: HTTP {status}").into(),
                    }));
                }
                if !status.is_success() {
                    let wrapped =
                        backend_error!("failed to download network proof artifact: HTTP {status}");
                    return if Self::is_transient_http_status(status) {
                        if attempt < max_attempts {
                            warn!(
                                backend_session_id = %backend_session_id,
                                attempt,
                                status = %status,
                                "transient SP1 Network artifact HTTP status; retrying"
                            );
                        }
                        Err(Self::retry_or_permanent(attempt, max_attempts, wrapped))
                    } else {
                        Err(backoff::Error::permanent(wrapped))
                    };
                }

                if let Some(content_length) = response.content_length()
                    && content_length > max_bytes as u64
                {
                    let detail = format!(
                        "network proof artifact Content-Length {content_length} bytes exceeds maximum {max_bytes} bytes"
                    );
                    SuccinctProofVerifier::record_artifact_decode_failure(
                        backend_session_id,
                        &detail,
                    );
                    return Err(backoff::Error::permanent(ZkProverError::Verification {
                        backend_session_id: backend_session_id.to_owned(),
                        source: detail.into(),
                    }));
                }

                let initial_cap =
                    Self::initial_download_capacity(response.content_length(), max_bytes);
                let mut bytes = Vec::with_capacity(initial_cap);
                while let Some(chunk) = response.chunk().await.map_err(|error| {
                    let sanitized = error.without_url();
                    if attempt < max_attempts {
                        warn!(
                            backend_session_id = %backend_session_id,
                            attempt,
                            error = %sanitized,
                            "transient SP1 Network artifact body stream error; retrying"
                        );
                    }
                    Self::retry_or_permanent(
                        attempt,
                        max_attempts,
                        backend_error!(
                            "failed to read network proof artifact body: {sanitized}"
                        ),
                    )
                })? {
                    if bytes.len().saturating_add(chunk.len()) > max_bytes {
                        let detail = format!(
                            "network proof artifact body exceeded maximum {max_bytes} bytes"
                        );
                        SuccinctProofVerifier::record_artifact_decode_failure(
                            backend_session_id,
                            &detail,
                        );
                        return Err(backoff::Error::permanent(ZkProverError::Verification {
                            backend_session_id: backend_session_id.to_owned(),
                            source: detail.into(),
                        }));
                    }
                    bytes.extend_from_slice(&chunk);
                }

                Ok(bytes)
            }
        })
        .await?;

        SuccinctProofVerifier::decode_proof_artifact_async(bytes, backend_session_id, "network")
            .await
    }

    /// Submit a compressed range proof to the SP1 prover network.
    pub async fn submit_range_proof(
        &self,
        request: &ZkProofRequest,
        request_session_id: &str,
    ) -> Result<String, ZkProverError> {
        let stdin = self
            .provider
            .generate_range_witness(request)
            .await
            .map_err(|e| backend_error!("witness generation failed: {e}"))?;

        info!(
            request_session_id = %request_session_id,
            range_cycle_limit = self.config.range_cycle_limit,
            range_gas_limit = self.config.range_gas_limit,
            "witness generated, submitting range proof to SP1 Network"
        );

        let proof_id = self
            .config
            .network_prover
            .prove(self.config.range_pk.as_ref(), stdin)
            .compressed()
            .skip_simulation(true)
            .strategy(FulfillmentStrategy::Auction)
            .timeout(self.config.timeout)
            .cycle_limit(self.config.range_cycle_limit)
            .gas_limit(self.config.range_gas_limit)
            .request()
            .await
            .map_err(|e| {
                error!(error = %e, "failed to submit proof to SP1 Network");
                backend_error!("failed to submit to SP1 Network: {e}")
            })?;

        info!(
            request_session_id = %request_session_id,
            proof_id = %proof_id,
            "proof request submitted to SP1 Network"
        );

        Ok(proof_id.to_string())
    }

    /// Submit the PLONK aggregation proof after the compressed range proof completes.
    ///
    /// Unlike the cluster backend, the SP1 Network assigns the proof id, so this submission
    /// cannot be made idempotent: a crash after the network accepts the request but before the
    /// host records the SNARK session will orphan the request and re-submit a fresh one on
    /// resume. The orphaned proof only wastes proving resources; it does not affect correctness.
    pub async fn submit_aggregation_proof(
        &self,
        request: &SnarkPlonkProofRequest,
        request_session_id: &str,
        range_backend_session_id: &str,
    ) -> Result<SubmittedBackendSession, ZkProverError> {
        info!(
            request_session_id = %request_session_id,
            range_backend_session_id = %range_backend_session_id,
            "submitting non-idempotent network aggregation; a crash before the snark session is \
             recorded will orphan this request and re-submit on resume"
        );

        let range_proof = self.download_completed_proof(range_backend_session_id).await?;

        let (range_proof, boot_info) = SuccinctProofVerifier::verify_compressed_async(
            range_proof,
            &self.verification_keys,
            request.proof.clone(),
            range_backend_session_id,
        )
        .await?;
        let expected_journal_digest = SuccinctProofVerifier::expected_aggregation_digest(
            &boot_info,
            &self.verification_keys.range_vk,
            request.prover_address,
        );

        let stdin = self
            .provider
            .generate_aggregation_witness(
                range_proof.proof,
                boot_info,
                self.verification_keys.range_vk.as_ref(),
                request.prover_address,
            )
            .await
            .map_err(|e| backend_error!("aggregation witness generation failed: {e}"))?;

        info!(
            request_session_id = %request_session_id,
            aggregation_cycle_limit = self.config.aggregation_cycle_limit,
            aggregation_gas_limit = self.config.aggregation_gas_limit,
            "aggregation witness generated, submitting PLONK proof to SP1 Network"
        );

        let proof_id = self
            .config
            .network_prover
            .prove(self.config.aggregation_pk.as_ref(), stdin)
            .plonk()
            .skip_simulation(true)
            .strategy(FulfillmentStrategy::Auction)
            .timeout(self.config.timeout)
            .cycle_limit(self.config.aggregation_cycle_limit)
            .gas_limit(self.config.aggregation_gas_limit)
            .request()
            .await
            .map_err(|e| {
                error!(error = %e, "failed to submit aggregation proof to SP1 Network");
                backend_error!("failed to submit aggregation to SP1 Network: {e}")
            })?;

        info!(
            request_session_id = %request_session_id,
            proof_id = %proof_id,
            "aggregation proof request submitted to SP1 Network"
        );

        Ok(SubmittedBackendSession {
            backend_session_id: proof_id.to_string(),
            expected_journal_digest: Some(expected_journal_digest),
        })
    }

    /// Resolves the proof artifact URI from a network status lookup or returns a classified error.
    pub fn resolve_download_uri<'a>(
        backend_session_id: &str,
        state: ZkSessionState,
        proof_uri: Option<&'a str>,
    ) -> Result<&'a str, ZkProverError> {
        match state {
            ZkSessionState::Completed => {
                proof_uri.filter(|uri| !uri.is_empty()).ok_or_else(|| {
                    ZkProverError::BackendDownloadFailed {
                        backend_session_id: backend_session_id.to_owned(),
                        source: format!(
                            "network proof {backend_session_id} is fulfilled but no proof URI was returned"
                        )
                        .into(),
                    }
                })
            }
            ZkSessionState::Running => {
                Err(backend_error!("network proof {backend_session_id} is not fulfilled yet"))
            }
            ZkSessionState::Failed(reason) => Err(ZkProverError::BackendSessionFailed {
                backend_session_id: backend_session_id.to_owned(),
                reason,
            }),
            ZkSessionState::NotFound => Err(ZkProverError::BackendSessionNotFound {
                backend_session_id: backend_session_id.to_owned(),
            }),
        }
    }

    /// Downloads the proof payload for a completed SP1 Network proof session.
    pub async fn download_completed_proof(
        &self,
        backend_session_id: &str,
    ) -> Result<SP1ProofWithPublicValues, ZkProverError> {
        let status = self.get_network_proof_status_metadata(backend_session_id).await?;
        let state = Self::session_state(&status);
        let proof_uri = Self::resolve_download_uri(backend_session_id, state, status.proof_uri())?;
        Self::download_proof_artifact(&self.http_client, backend_session_id, proof_uri).await
    }
}

#[async_trait]
impl ZkProver for NetworkZkProver {
    async fn submit(
        &self,
        request: &ZkProofRequest,
        request_session_id: &str,
        _job_attempt: &ProofJobAttempt,
        _resubmit_after: Option<String>,
    ) -> Result<String, ZkProverError> {
        self.submit_range_proof(request, request_session_id).await
    }

    async fn submit_next(
        &self,
        request: &SnarkPlonkProofRequest,
        request_session_id: &str,
        _job_attempt: &ProofJobAttempt,
        completed_backend_session_id: &str,
        _resubmit_after: Option<String>,
    ) -> Result<SubmittedBackendSession, ZkProverError> {
        self.submit_aggregation_proof(request, request_session_id, completed_backend_session_id)
            .await
    }

    async fn poll(&self, backend_session_id: &str) -> Result<ZkSessionState, ZkProverError> {
        let proof_id = Self::parse_proof_id(backend_session_id)?;
        match self.config.network_prover.get_proof_request(proof_id).await {
            Ok(Some(request)) => Ok(Self::session_state_from_request(&request)),
            Ok(None) => Ok(ZkSessionState::NotFound),
            Err(error) if Self::is_tonic_not_found(&error) => Ok(ZkSessionState::NotFound),
            Err(error) => Err(backend_error!("failed to poll network proof request: {error:#}")),
        }
    }

    async fn cancel(&self, backend_session_id: &str) -> Result<(), ZkProverError> {
        let proof_id = Self::parse_proof_id(backend_session_id)?;
        self.config
            .network_prover
            .cancel_request(proof_id)
            .await
            .map_err(|e| backend_error!("failed to cancel network proof request: {e}"))
    }

    async fn download(&self, request: &ZkDownloadRequest) -> Result<ProofResult, ZkProverError> {
        let backend_session_id = request.backend_session_id();
        let proof = self.download_completed_proof(backend_session_id).await?;
        SuccinctProofVerifier::verify_and_encode_download(
            request,
            proof,
            &self.verification_keys,
            |range_id| async move { self.download_completed_proof(&range_id).await },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use rstest::rstest;
    use sp1_sdk::{
        ProofFromNetwork, SP1_CIRCUIT_VERSION, SP1Proof, SP1PublicValues,
        network::proto::auction_types,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    fn fast_retry_backoff() -> ExponentialBackoff {
        ExponentialBackoffBuilder::new()
            .with_initial_interval(Duration::from_millis(5))
            .with_max_interval(Duration::from_millis(20))
            .with_max_elapsed_time(None)
            .build()
    }

    #[rstest]
    #[case::unspecified(FulfillmentStatus::UnspecifiedFulfillmentStatus, ZkSessionState::Running)]
    #[case::requested(FulfillmentStatus::Requested, ZkSessionState::Running)]
    #[case::assigned(FulfillmentStatus::Assigned, ZkSessionState::Running)]
    #[case::fulfilled(FulfillmentStatus::Fulfilled, ZkSessionState::Completed)]
    #[case::unfulfillable(FulfillmentStatus::Unfulfillable, ZkSessionState::Failed(String::new()))]
    #[case::reverted(FulfillmentStatus::Reverted, ZkSessionState::Failed(String::new()))]
    #[case::expired(FulfillmentStatus::Expired, ZkSessionState::Failed(String::new()))]
    fn session_state_maps_fulfillment_status(
        #[case] fulfillment_status: FulfillmentStatus,
        #[case] expected: ZkSessionState,
    ) {
        let status =
            GetProofRequestStatusResponse::Auction(auction_types::GetProofRequestStatusResponse {
                fulfillment_status: fulfillment_status.into(),
                ..Default::default()
            });

        let state = NetworkZkProver::session_state(&status);

        assert_eq!(std::mem::discriminant(&state), std::mem::discriminant(&expected), "{state:?}");
    }

    #[test]
    fn parse_proof_id_accepts_b256_hex_and_rejects_malformed() {
        let expected = B256::repeat_byte(0xab);
        assert_eq!(NetworkZkProver::parse_proof_id(&expected.to_string()).unwrap(), expected);
        assert!(matches!(
            NetworkZkProver::parse_proof_id("not-a-b256"),
            Err(ZkProverError::Backend(_))
        ));
    }

    #[test]
    fn resolve_download_uri_maps_all_session_states() {
        assert_eq!(
            NetworkZkProver::resolve_download_uri(
                "net-1",
                ZkSessionState::Completed,
                Some("https://example.com/proof.bin"),
            )
            .expect("completed with URI should resolve"),
            "https://example.com/proof.bin"
        );
        for missing_uri in [None, Some("")] {
            assert!(matches!(
                NetworkZkProver::resolve_download_uri(
                    "net-1",
                    ZkSessionState::Completed,
                    missing_uri,
                ),
                Err(ZkProverError::BackendDownloadFailed { ref backend_session_id, .. })
                    if backend_session_id == "net-1"
            ));
        }
        assert!(matches!(
            NetworkZkProver::resolve_download_uri("net-1", ZkSessionState::Running, None),
            Err(ZkProverError::Backend(_))
        ));
        assert!(matches!(
            NetworkZkProver::resolve_download_uri(
                "net-1",
                ZkSessionState::Failed("expired".to_owned()),
                None,
            ),
            Err(ZkProverError::BackendSessionFailed { ref backend_session_id, ref reason })
                if backend_session_id == "net-1" && reason == "expired"
        ));
        assert!(matches!(
            NetworkZkProver::resolve_download_uri("net-1", ZkSessionState::NotFound, None),
            Err(ZkProverError::BackendSessionNotFound { ref backend_session_id })
                if backend_session_id == "net-1"
        ));
    }

    #[test]
    fn initial_download_capacity_caps_large_content_length_headers() {
        assert_eq!(NetworkZkProver::initial_download_capacity(None, 256 * 1024 * 1024), 0);
        assert_eq!(NetworkZkProver::initial_download_capacity(Some(1024), 256 * 1024 * 1024), 1024);
        assert_eq!(NetworkZkProver::initial_download_capacity(Some(1024), 512), 512);
        assert_eq!(
            NetworkZkProver::initial_download_capacity(
                Some(SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES as u64),
                SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
            ),
            NetworkZkProver::MAX_INITIAL_DOWNLOAD_CAPACITY_BYTES
        );
    }

    #[test]
    fn session_state_from_request_maps_fulfillment_status() {
        let request = ProofRequest {
            fulfillment_status: FulfillmentStatus::Fulfilled.into(),
            execution_status: 0,
            ..Default::default()
        };
        assert!(matches!(
            NetworkZkProver::session_state_from_request(&request),
            ZkSessionState::Completed
        ));

        let unfulfillable = ProofRequest {
            fulfillment_status: FulfillmentStatus::Unfulfillable.into(),
            execution_status: 3,
            ..Default::default()
        };
        assert!(matches!(
            NetworkZkProver::session_state_from_request(&unfulfillable),
            ZkSessionState::Failed(ref msg) if msg.contains("execution_status=3")
        ));
    }

    async fn spawn_http_artifact_server(
        responses: Vec<Vec<u8>>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind test HTTP listener");
        let addr = listener.local_addr().expect("local addr");
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_bg = Arc::clone(&attempts);
        let handle = tokio::spawn(async move {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                attempts_bg.fetch_add(1, Ordering::SeqCst);
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf).await;
                let _ = stream.write_all(&response).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{addr}/proof.bin"), attempts, handle)
    }

    fn valid_network_artifact_http_response() -> Vec<u8> {
        let valid_payload = bincode::serde::encode_to_vec(
            ProofFromNetwork {
                proof: SP1Proof::Plonk(Default::default()),
                public_values: SP1PublicValues::from(&[0x42u8; 32][..]),
                sp1_version: SP1_CIRCUIT_VERSION.to_owned(),
            },
            bincode::config::legacy(),
        )
        .expect("encode ProofFromNetwork");
        let mut ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            valid_payload.len()
        )
        .into_bytes();
        ok_resp.extend_from_slice(&valid_payload);
        ok_resp
    }

    #[tokio::test]
    async fn download_proof_artifact_decodes_valid_and_classifies_http_and_size_errors() {
        let client = NetworkZkProver::build_artifact_http_client()
            .expect("artifact HTTP client should build");

        // Production entry point rejects plaintext http:// and unsupported/malformed URIs.
        for bad_uri in ["http://127.0.0.1/proof.bin", "file:///etc/passwd", "not a url"] {
            let err = NetworkZkProver::download_proof_artifact(&client, "net-uri", bad_uri)
                .await
                .expect_err("non-HTTPS or malformed URI must fail");
            assert!(matches!(
                err,
                ZkProverError::BackendDownloadFailed { ref backend_session_id, .. }
                    if backend_session_id == "net-uri"
            ));
        }

        // Valid bincode ProofFromNetwork artifact over test HTTP.
        let (url, attempts, task) =
            spawn_http_artifact_server(vec![valid_network_artifact_http_response()]).await;
        let decoded = NetworkZkProver::download_proof_artifact_with_options(
            &client,
            "net-ok",
            &url,
            SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
            true,
            1,
            fast_retry_backoff(),
        )
        .await
        .expect("valid HTTP artifact should decode");
        task.abort();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(decoded.public_values.as_slice(), &[0x42u8; 32]);

        // HTTP 404 and 410 -> permanent BackendDownloadFailed without retrying.
        for status_line in ["404 Not Found", "410 Gone"] {
            let resp =
                format!("HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .into_bytes();
            let (url, attempts, task) = spawn_http_artifact_server(vec![resp.clone(), resp]).await;
            let err = NetworkZkProver::download_proof_artifact_with_options(
                &client,
                "net-missing",
                &url,
                SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
                true,
                3,
                fast_retry_backoff(),
            )
            .await
            .expect_err("missing artifact must fail");
            task.abort();
            assert_eq!(attempts.load(Ordering::SeqCst), 1, "404/410 must not retry");
            assert!(matches!(
                err,
                ZkProverError::BackendDownloadFailed { ref backend_session_id, .. }
                    if backend_session_id == "net-missing"
            ));
        }

        // HTTP 403 -> non-transient Backend error without retrying the same URL.
        let resp_403 =
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let (url, attempts, task) =
            spawn_http_artifact_server(vec![resp_403.clone(), resp_403]).await;
        let err = NetworkZkProver::download_proof_artifact_with_options(
            &client,
            "net-403",
            &url,
            SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
            true,
            3,
            fast_retry_backoff(),
        )
        .await
        .expect_err("403 must fail without retrying");
        task.abort();
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "403 must not retry");
        assert!(matches!(err, ZkProverError::Backend(_)));

        // Transient HTTP 503 x2 followed by 200 succeeds within max_attempts=3.
        let resp_503 =
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec();
        let (url, attempts, task) = spawn_http_artifact_server(vec![
            resp_503.clone(),
            resp_503.clone(),
            valid_network_artifact_http_response(),
        ])
        .await;
        let decoded = NetworkZkProver::download_proof_artifact_with_options(
            &client,
            "net-retry-ok",
            &url,
            SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
            true,
            3,
            fast_retry_backoff(),
        )
        .await
        .expect("transient 503s should retry and succeed");
        task.abort();
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(decoded.public_values.as_slice(), &[0x42u8; 32]);

        // Exhausted HTTP 503 stops after max_attempts=3 and returns Backend error.
        let (url, attempts, task) = spawn_http_artifact_server(vec![
            resp_503.clone(),
            resp_503.clone(),
            resp_503.clone(),
            resp_503,
        ])
        .await;
        let err = NetworkZkProver::download_proof_artifact_with_options(
            &client,
            "net-503",
            &url,
            SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
            true,
            3,
            fast_retry_backoff(),
        )
        .await
        .expect_err("503 must fail after exhausting retries");
        task.abort();
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(matches!(err, ZkProverError::Backend(_)));

        // Redirect to http:// is rejected immediately without retrying, and presigned query
        // parameters are stripped from the returned error.
        let redirect_resp = b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/downgrade\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let (url, attempts, task) =
            spawn_http_artifact_server(vec![redirect_resp.clone(), redirect_resp]).await;
        let presigned_url = format!("{url}?X-Amz-Signature=super-secret-sig");
        let err = NetworkZkProver::download_proof_artifact_with_options(
            &client,
            "net-redirect",
            &presigned_url,
            SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
            true,
            3,
            fast_retry_backoff(),
        )
        .await
        .expect_err("redirect to non-HTTPS URI must fail");
        task.abort();
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "rejected redirect must not retry");
        assert!(matches!(err, ZkProverError::Backend(_)));
        assert!(
            !err.to_string().contains("super-secret-sig"),
            "error must not leak presigned URL query parameters: {err}"
        );

        // Oversized Content-Length -> permanent Verification without retrying.
        let oversized_cl = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES + 1
        )
        .into_bytes();
        let (url, attempts, task) =
            spawn_http_artifact_server(vec![oversized_cl.clone(), oversized_cl]).await;
        let err = NetworkZkProver::download_proof_artifact_with_options(
            &client,
            "net-cl",
            &url,
            SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
            true,
            3,
            fast_retry_backoff(),
        )
        .await
        .expect_err("oversized Content-Length must fail verification");
        task.abort();
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "oversized Content-Length must not retry");
        assert!(matches!(
            err,
            ZkProverError::Verification { ref backend_session_id, .. }
                if backend_session_id == "net-cl"
        ));

        // Oversized streamed body without Content-Length -> permanent Verification without retrying.
        let mut streamed = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        streamed.extend_from_slice(&[0xaa; 65]);
        let (url, attempts, task) =
            spawn_http_artifact_server(vec![streamed.clone(), streamed]).await;
        let err = NetworkZkProver::download_proof_artifact_with_options(
            &client,
            "net-stream",
            &url,
            64,
            true,
            3,
            fast_retry_backoff(),
        )
        .await
        .expect_err("oversized streamed body must fail verification");
        task.abort();
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "oversized stream must not retry");
        assert!(matches!(
            err,
            ZkProverError::Verification { ref backend_session_id, .. }
                if backend_session_id == "net-stream"
        ));

        // Crafted malicious bincode length prefix -> Verification without OOM.
        let mut crafted = vec![0u8; 32];
        crafted[0..4].copy_from_slice(&2u32.to_le_bytes());
        crafted[4..12].copy_from_slice(&(1u64 << 62).to_le_bytes());
        let mut oom_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            crafted.len()
        )
        .into_bytes();
        oom_resp.extend_from_slice(&crafted);
        let (url, attempts, task) = spawn_http_artifact_server(vec![oom_resp]).await;
        let err = NetworkZkProver::download_proof_artifact_with_options(
            &client,
            "net-oom",
            &url,
            SuccinctProofVerifier::MAX_PROOF_ARTIFACT_BYTES,
            true,
            1,
            fast_retry_backoff(),
        )
        .await
        .expect_err("malicious bincode length prefix must fail verification");
        task.abort();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(matches!(
            err,
            ZkProverError::Verification { ref backend_session_id, .. }
                if backend_session_id == "net-oom"
        ));
    }
}
