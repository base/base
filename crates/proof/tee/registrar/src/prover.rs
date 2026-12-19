//! JSON-RPC client for polling prover instance readiness and signer endpoints.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use alloy_primitives::Address;
use alloy_signer::utils::public_key_to_address;
use base_proof_primitives::EnclaveApiClient;
use jsonrpsee::{
    core::client::ClientT,
    http_client::{HttpClient, HttpClientBuilder},
    rpc_params,
};
use k256::ecdsa::VerifyingKey;
use tracing::debug;
use url::Url;

use crate::{EnclaveEndpointClient, RegistrarError, Result};

/// Default upper bound on cached per-endpoint HTTP clients retained by [`ProverClient`].
pub const DEFAULT_MAX_CACHED_CLIENTS: usize = 256;

/// JSON-RPC client for prover instance readiness and signer endpoints.
///
/// Implements [`EnclaveEndpointClient`] with HTTP JSON-RPC calls to the prover's
/// `readyz`, `enclave_signerPublicKey`, and `enclave_signerAttestation` endpoints.
///
/// The `timeout` is configured once at construction and applied to all requests.
/// Per-endpoint [`HttpClient`] instances (and their underlying connection pools)
/// are cached and reused across calls, with explicit pruning via
/// [`EnclaveEndpointClient::retain_endpoints`] and bounded LRU eviction.
#[derive(Debug)]
pub struct ProverClient {
    /// Timeout applied to all JSON-RPC requests.
    timeout: Duration,
    /// Maximum number of per-endpoint HTTP clients retained simultaneously.
    max_cached_clients: usize,
    /// Monotonic counter used for LRU eviction ordering.
    access_seq: AtomicU64,
    /// Cached HTTP clients keyed by endpoint URL with last-use sequence number.
    clients: Mutex<HashMap<Url, (HttpClient, u64)>>,
}

impl ProverClient {
    /// Creates a new client with the given request timeout and [`DEFAULT_MAX_CACHED_CLIENTS`].
    pub fn new(timeout: Duration) -> Self {
        Self::with_max_cached_clients(timeout, DEFAULT_MAX_CACHED_CLIENTS)
    }

    /// Creates a new client with an explicit maximum number of cached per-endpoint clients.
    pub fn with_max_cached_clients(timeout: Duration, max_cached_clients: usize) -> Self {
        Self {
            timeout,
            max_cached_clients,
            access_seq: AtomicU64::new(0),
            clients: Mutex::new(HashMap::new()),
        }
    }

    /// Returns a cached `jsonrpsee` HTTP client for `endpoint`, building and caching one on miss.
    ///
    /// The URL must include a scheme (e.g. `http://10.0.1.5:8000`).
    fn client_for(&self, endpoint: &Url) -> Result<HttpClient> {
        let use_seq = self.access_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        {
            let mut cache = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((client, last_used)) = cache.get_mut(endpoint) {
                *last_used = use_seq;
                return Ok(client.clone());
            }
        }

        let built = HttpClientBuilder::default()
            .request_timeout(self.timeout)
            .build(endpoint.as_str())
            .map_err(|e| RegistrarError::ProverClient {
                instance: endpoint.to_string(),
                source: Box::new(e),
            })?;

        if self.max_cached_clients == 0 {
            return Ok(built);
        }

        let mut cache = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((client, last_used)) = cache.get_mut(endpoint) {
            *last_used = use_seq;
            return Ok(client.clone());
        }

        if cache.len() >= self.max_cached_clients
            && let Some(evict_key) = cache
                .iter()
                .min_by_key(|(_, (_, last_used))| *last_used)
                .map(|(url, _)| url.clone())
        {
            cache.remove(&evict_key);
        }

        cache.insert(endpoint.clone(), (built.clone(), use_seq));
        Ok(built)
    }

    /// Derives an Ethereum [`Address`] from a SEC1-encoded public key.
    ///
    /// Accepts both compressed (33-byte) and uncompressed (65-byte) SEC1 formats.
    pub fn derive_address(public_key: &[u8]) -> Result<Address> {
        let verifying_key = VerifyingKey::from_sec1_bytes(public_key)
            .map_err(|e| RegistrarError::InvalidPublicKey(e.to_string()))?;
        Ok(public_key_to_address(&verifying_key))
    }
}

impl EnclaveEndpointClient for ProverClient {
    async fn readyz(&self, endpoint: &Url) -> Result<()> {
        let client = self.client_for(endpoint)?;
        client.request::<(), _>("readyz", rpc_params![]).await.map_err(|e| {
            RegistrarError::ProverClient { instance: endpoint.to_string(), source: Box::new(e) }
        })
    }

    async fn signer_public_key(&self, endpoint: &Url) -> Result<Vec<Vec<u8>>> {
        debug!(endpoint = %endpoint, "fetching signer public keys");
        let client = self.client_for(endpoint)?;
        client.signer_public_key().await.map_err(|e| RegistrarError::ProverClient {
            instance: endpoint.to_string(),
            source: Box::new(e),
        })
    }

    async fn signer_attestation(
        &self,
        endpoint: &Url,
        nonces: Option<Vec<Vec<u8>>>,
    ) -> Result<Vec<Vec<u8>>> {
        debug!(endpoint = %endpoint, "fetching signer attestations");
        let client = self.client_for(endpoint)?;
        client.signer_attestation(None, nonces).await.map_err(|e| RegistrarError::ProverClient {
            instance: endpoint.to_string(),
            source: Box::new(e),
        })
    }

    fn retain_endpoints(&self, endpoints: &HashSet<Url>) {
        let mut cache = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        cache.retain(|url, _| endpoints.contains(url));
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::address;
    use hex_literal::hex;
    use jsonrpsee::server::{RpcModule, Server};

    use super::*;
    use crate::test_utils::{HARDHAT_KEY_0, public_key_from_private};

    const HARDHAT_COMPRESSED_PUBLIC_KEY: [u8; 33] =
        hex!("038318535b54105d4a7aae60c08fc45f9687181b4fdfc625bd1a753fa7397fed75");

    #[test]
    fn derive_address_hardhat_account_zero_public_keys() {
        let uncompressed = public_key_from_private(&HARDHAT_KEY_0);

        for public_key in [uncompressed.as_slice(), HARDHAT_COMPRESSED_PUBLIC_KEY.as_slice()] {
            let derived = ProverClient::derive_address(public_key).unwrap();
            assert_eq!(derived, address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266"));
        }
    }

    #[test]
    fn derive_address_rejects_invalid_bytes() {
        let mut prefix_length_mismatch = public_key_from_private(&HARDHAT_KEY_0);
        prefix_length_mismatch[0] = 0x02;

        for key in [vec![], vec![0x04; 33], vec![0x04; 66], prefix_length_mismatch] {
            assert!(ProverClient::derive_address(&key).is_err());
        }
    }

    #[test]
    fn client_cache_reuses_and_prunes_endpoints() {
        let prover = ProverClient::new(Duration::from_secs(1));
        let ep1 = Url::parse("http://10.0.0.1:8000").unwrap();
        let ep2 = Url::parse("http://10.0.0.2:8000").unwrap();

        let _ = prover.client_for(&ep1).unwrap();
        let first_seq = prover.clients.lock().unwrap().get(&ep1).unwrap().1;
        let _ = prover.client_for(&ep1).unwrap();
        let second_seq = prover.clients.lock().unwrap().get(&ep1).unwrap().1;
        assert_eq!(prover.clients.lock().unwrap().len(), 1);
        assert!(second_seq > first_seq);

        let _ = prover.client_for(&ep2).unwrap();
        assert_eq!(prover.clients.lock().unwrap().len(), 2);

        prover.retain_endpoints(&HashSet::from([ep2.clone()]));
        let cache = prover.clients.lock().unwrap();
        assert_eq!(cache.len(), 1);
        assert!(!cache.contains_key(&ep1));
        assert!(cache.contains_key(&ep2));
    }

    #[test]
    fn client_cache_evicts_least_recently_used_when_full() {
        let prover = ProverClient::with_max_cached_clients(Duration::from_secs(1), 2);
        let ep1 = Url::parse("http://10.0.0.1:8000").unwrap();
        let ep2 = Url::parse("http://10.0.0.2:8000").unwrap();
        let ep3 = Url::parse("http://10.0.0.3:8000").unwrap();

        let _ = prover.client_for(&ep1).unwrap();
        let _ = prover.client_for(&ep2).unwrap();
        // Touch ep1 so ep2 becomes least recently used.
        let _ = prover.client_for(&ep1).unwrap();
        let _ = prover.client_for(&ep3).unwrap();

        let cache = prover.clients.lock().unwrap();
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key(&ep1));
        assert!(!cache.contains_key(&ep2));
        assert!(cache.contains_key(&ep3));
    }

    #[test]
    fn client_cache_zero_capacity_does_not_store_entries() {
        let prover = ProverClient::with_max_cached_clients(Duration::from_secs(1), 0);
        let ep1 = Url::parse("http://10.0.0.1:8000").unwrap();

        let _ = prover.client_for(&ep1).unwrap();
        assert!(prover.clients.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn readyz_reuses_cached_http_client_across_calls() {
        let server = Server::builder().build("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let mut module = RpcModule::new(());
        module.register_method("readyz", |_, _, _| ()).unwrap();
        let handle = server.start(module);

        let prover = ProverClient::new(Duration::from_secs(2));
        let endpoint = Url::parse(&format!("http://{addr}")).unwrap();
        prover.readyz(&endpoint).await.unwrap();
        let first_seq = prover.clients.lock().unwrap().get(&endpoint).unwrap().1;
        prover.readyz(&endpoint).await.unwrap();
        let second_seq = prover.clients.lock().unwrap().get(&endpoint).unwrap().1;

        assert_eq!(prover.clients.lock().unwrap().len(), 1);
        assert!(second_seq > first_seq);
        handle.stop().unwrap();
        handle.stopped().await;
    }
}
