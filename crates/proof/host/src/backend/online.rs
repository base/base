use std::{collections::HashSet, fmt, sync::Arc, time::Duration};

use async_trait::async_trait;
use base_proof::{Hint, HintType};
use base_proof_preimage::{
    HintRouter, PreimageFetcher, PreimageKey,
    errors::{PreimageOracleError, PreimageOracleResult},
};
use tokio::{sync::RwLock, time};
use tracing::{debug, error, trace, warn};

use crate::{
    HostConfig, HostProviders, Metrics, SharedKeyValueStore,
    handler::{
        L1HeaderCache, L1HeaderPrefetcher, PayloadWitnessPrefetcher, handle_hint_with_prefetchers,
    },
};

/// Cap on `handle_hint` attempts before [`OnlineHostBackend::get_preimage`] gives up; previously
/// the loop was unbounded and could pin a [`PreimageServer`](crate::PreimageServer) task forever
/// when an upstream RPC consistently failed.
const MAX_HINT_ATTEMPTS: u32 = 5;

/// Initial backoff between hint retry attempts; doubles each attempt up to [`MAX_HINT_RETRY_BACKOFF`].
const INITIAL_HINT_RETRY_BACKOFF: Duration = Duration::from_millis(50);

/// Cap on per-attempt backoff between hint retries.
const MAX_HINT_RETRY_BACKOFF: Duration = Duration::from_secs(1);

/// Fetches data from remote sources in response to hints.
pub struct OnlineHostBackend {
    cfg: Arc<HostConfig>,
    kv: SharedKeyValueStore,
    providers: Arc<HostProviders>,
    proactive_hints: HashSet<HintType>,
    last_hint: Arc<RwLock<Option<Hint<HintType>>>>,
    /// Latest proactive hint whose eager fetch failed, with its remaining retry budget; retried
    /// ahead of `last_hint` by [`PreimageFetcher::get_preimage`] until it succeeds, its budget is
    /// spent, or a newer proactive hint replaces it.
    pending_proactive_hint: RwLock<Option<(Hint<HintType>, u32)>>,
    payload_witness_prefetcher: PayloadWitnessPrefetcher,
    l1_header_prefetcher: L1HeaderPrefetcher,
}

impl fmt::Debug for OnlineHostBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnlineHostBackend").finish_non_exhaustive()
    }
}

impl OnlineHostBackend {
    /// Creates a new [`OnlineHostBackend`].
    pub fn new(cfg: HostConfig, kv: SharedKeyValueStore, providers: HostProviders) -> Self {
        Self::new_with_l1_header_cache(cfg, kv, providers, L1HeaderCache::new())
    }

    /// Creates a new [`OnlineHostBackend`] with a shared L1 header cache.
    pub(crate) fn new_with_l1_header_cache(
        cfg: HostConfig,
        kv: SharedKeyValueStore,
        providers: HostProviders,
        l1_header_cache: L1HeaderCache,
    ) -> Self {
        let cfg = Arc::new(cfg);
        let providers = Arc::new(providers);
        let payload_witness_prefetcher =
            PayloadWitnessPrefetcher::new(Arc::clone(&cfg), Arc::clone(&providers));
        let l1_header_prefetcher = L1HeaderPrefetcher::new(Arc::clone(&providers), l1_header_cache);

        Self {
            cfg,
            kv,
            providers,
            proactive_hints: HashSet::default(),
            last_hint: Arc::new(RwLock::new(None)),
            pending_proactive_hint: RwLock::new(None),
            payload_witness_prefetcher,
            l1_header_prefetcher,
        }
    }

    /// Adds a proactive hint type that is immediately fetched upon receipt.
    pub fn with_proactive_hint(mut self, hint_type: HintType) -> Self {
        self.proactive_hints.insert(hint_type);
        self
    }

    /// Fetches the data for `hint` into the KV store.
    async fn fetch_hint(&self, hint: Hint<HintType>) -> crate::Result<()> {
        handle_hint_with_prefetchers(
            hint,
            &self.cfg,
            &self.providers,
            Arc::clone(&self.kv),
            Some(self.payload_witness_prefetcher.clone()),
            Some(self.l1_header_prefetcher.clone()),
        )
        .await
    }

    /// Re-runs the pending proactive hint, if any, returning whether it ran successfully. The hint
    /// is cleared once it succeeds and dropped once its retry budget is spent.
    async fn retry_pending_proactive_hint(&self) -> crate::Result<bool> {
        let Some((hint, _)) = self.pending_proactive_hint.read().await.clone() else {
            return Ok(false);
        };
        let result = self.fetch_hint(hint.clone()).await;

        let mut pending = self.pending_proactive_hint.write().await;
        // A newer proactive hint may have replaced this one while it was being fetched.
        let Some((_, remaining)) = pending.as_mut().filter(|(current, _)| *current == hint) else {
            return result.map(|()| true);
        };
        let Err(e) = result else {
            *pending = None;
            return Ok(true);
        };

        *remaining -= 1;
        if *remaining == 0 {
            warn!(
                target: "host_backend",
                error = %e,
                hint_type = %hint.ty,
                "pending proactive hint retries exhausted, falling back to fine-grained hints",
            );
            *pending = None;
        } else {
            warn!(
                target: "host_backend",
                error = %e,
                hint_type = %hint.ty,
                attempts_remaining = *remaining,
                "pending proactive hint retry failed",
            );
        }
        Err(e)
    }
}

#[async_trait]
impl HintRouter for OnlineHostBackend {
    async fn route_hint(&self, hint: String) -> PreimageOracleResult<()> {
        trace!(target: "host_backend", raw_hint = %hint, "received hint");

        let parsed_hint = hint
            .parse::<Hint<HintType>>()
            .map_err(|e| PreimageOracleError::HintParseFailed(e.to_string()))?;
        if self.proactive_hints.contains(&parsed_hint.ty) {
            debug!(target: "host_backend", raw_hint = %hint, "proactive hint received, immediately fetching");
            // An error here would end the hint router and the proof session, so a failed fetch is
            // retained for `get_preimage` to retry with backoff instead.
            let pending = match self.fetch_hint(parsed_hint.clone()).await {
                Ok(()) => None,
                Err(e) => {
                    warn!(
                        target: "host_backend",
                        error = %e,
                        hint_type = %parsed_hint.ty,
                        "proactive hint fetch failed, deferring to preimage retries",
                    );
                    Some((parsed_hint, MAX_HINT_ATTEMPTS))
                }
            };
            *self.pending_proactive_hint.write().await = pending;
        } else {
            let mut hint_lock = self.last_hint.write().await;
            hint_lock.replace(parsed_hint);
        }

        Ok(())
    }
}

#[async_trait]
impl PreimageFetcher for OnlineHostBackend {
    async fn get_preimage(&self, key: PreimageKey) -> PreimageOracleResult<Vec<u8>> {
        trace!(target: "host_backend", preimage_key = %key, "preimage requested");

        let kv_lock = self.kv.read().await;
        let preimage = kv_lock.get(key.into());
        drop(kv_lock);

        if let Some(data) = preimage {
            return Ok(data);
        }

        Metrics::kv_cold_lookups_total().increment(1);

        // Snapshot the hint once, so failures observe a stable target rather than racing with the
        // hint writer.
        let hint = self.last_hint.read().await.clone();
        if hint.is_none() && self.pending_proactive_hint.read().await.is_none() {
            warn!(
                target: "host_backend",
                preimage_key = %key,
                "preimage missing from KV with no pending hint to fetch it",
            );
            return Err(PreimageOracleError::Other(format!(
                "preimage {key} missing from KV and no hint has been routed",
            )));
        }

        let mut backoff = INITIAL_HINT_RETRY_BACKOFF;
        let mut last_error: Option<String> = None;
        // Latest error from the pending proactive hint, if it never succeeded in this call.
        let mut proactive_error: Option<String> = None;
        for attempt in 1..=MAX_HINT_ATTEMPTS {
            // The pending proactive hint goes first: it bulk-populates the KV and can supply keys
            // the fine-grained hint cannot, so its failure keeps the attempt failed.
            let proactive = self.retry_pending_proactive_hint().await;
            match &proactive {
                Ok(true) => {
                    proactive_error = None;
                    let preimage = self.kv.read().await.get(key.into());
                    if let Some(data) = preimage {
                        return Ok(data);
                    }
                }
                Ok(false) => {}
                Err(e) => proactive_error = Some(e.to_string()),
            }

            let mut result = proactive.map(drop);
            if let Some(hint) = &hint
                && let Err(e) = self.fetch_hint(hint.clone()).await
            {
                error!(
                    target: "host_backend",
                    error = %e,
                    hint = ?hint,
                    attempt,
                    max_attempts = MAX_HINT_ATTEMPTS,
                    "failed to prefetch hint",
                );
                result = Err(e);
            }

            let preimage = self.kv.read().await.get(key.into());
            if let Some(data) = preimage {
                return Ok(data);
            }

            match result {
                Ok(()) => {
                    // The pending proactive hint failed earlier attempts and then spent its
                    // budget; surface its error rather than a bare `KeyNotFound`.
                    if let Some(proactive_error) = proactive_error {
                        return Err(PreimageOracleError::Other(format!(
                            "pending proactive hint for preimage {key} failed: {proactive_error}",
                        )));
                    }
                    // The hints completed but did not populate the requested key. Retrying them
                    // will not produce a different result, so fail fast.
                    warn!(
                        target: "host_backend",
                        preimage_key = %key,
                        hint = ?hint,
                        attempt,
                        "hint succeeded but did not populate requested preimage",
                    );
                    return Err(PreimageOracleError::KeyNotFound);
                }
                Err(e) => {
                    last_error = Some(e.to_string());

                    if attempt < MAX_HINT_ATTEMPTS {
                        time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_HINT_RETRY_BACKOFF);
                    }
                }
            }
        }

        let last_error = last_error.unwrap_or_else(|| "unknown error".to_string());
        Err(PreimageOracleError::Other(format!(
            "exhausted {MAX_HINT_ATTEMPTS} hint attempts for preimage {key}: {last_error}",
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::Header;
    use alloy_genesis::ChainConfig;
    use alloy_primitives::{B256, Bytes, keccak256};
    use alloy_provider::{RootProvider, builder as provider_builder, mock::Asserter};
    use alloy_rlp::Encodable;
    use alloy_rpc_types::debug::ExecutionWitness;
    use base_common_genesis::RollupConfig;
    use base_common_network::Base;
    use base_common_rpc_types_engine::BasePayloadAttributes;
    use base_consensus_providers::{OnlineBeaconClient, OnlineBlobProvider};
    use base_proof::{Hint, HintType};
    use base_proof_preimage::{
        HintRouter, PreimageFetcher, PreimageKey, errors::PreimageOracleError,
    };
    use base_proof_primitives::ProofRequest;
    use tokio::sync::RwLock;

    use super::*;
    use crate::{
        HostConfig, HostProviders, MemoryKeyValueStore, ProverConfig, SharedKeyValueStore,
    };

    fn test_kv() -> SharedKeyValueStore {
        Arc::new(RwLock::new(MemoryKeyValueStore::new()))
    }

    fn test_providers() -> HostProviders {
        // The tests below trigger `handle_hint` failures *before* any RPC call (via invalid hint
        // payloads), so the providers never need to dial the unreachable endpoints.
        let l1 = RootProvider::new_http("http://127.0.0.1:1".parse().unwrap());
        let l2 = RootProvider::new_http("http://127.0.0.1:1".parse().unwrap());
        let beacon = OnlineBeaconClient::new_http("http://127.0.0.1:1".to_string());
        let blobs =
            OnlineBlobProvider { beacon_client: beacon, genesis_time: 0, slot_interval: 12 };
        let l2_node = RootProvider::new_http("http://127.0.0.1:1".parse().unwrap());
        HostProviders { l1, blobs, l2, l2_node }
    }

    fn test_cfg() -> HostConfig {
        HostConfig {
            request: ProofRequest::for_tests(600, 30),
            prover: ProverConfig {
                l1_eth_url: "http://127.0.0.1:1".to_string(),
                l2_eth_url: "http://127.0.0.1:1".to_string(),
                l2_node_url: "http://127.0.0.1:1".to_string(),
                l1_beacon_url: "http://127.0.0.1:1".to_string(),
                l2_chain_id: 0,
                rollup_config: RollupConfig::default(),
                l1_config: ChainConfig::default(),
                enable_experimental_witness_endpoint: false,
            },
            data_dir: None,
        }
    }

    fn unknown_key() -> PreimageKey {
        PreimageKey::new_keccak256([0xAB; 32])
    }

    /// Path B: no hint has been routed and the key is not in the KV. The backend must fail fast
    /// rather than spin on `last_hint.read()`.
    #[tokio::test]
    async fn returns_error_when_no_hint_and_key_missing() {
        let backend = OnlineHostBackend::new(test_cfg(), test_kv(), test_providers());

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            backend.get_preimage(unknown_key()),
        )
        .await
        .expect("get_preimage should not hang when no hint is set");

        match result {
            Err(PreimageOracleError::Other(msg)) => {
                assert!(msg.contains("no hint"), "unexpected error message: {msg}");
            }
            other => panic!("expected Other error, got {other:?}"),
        }
    }

    /// Path A: a hint is routed but `handle_hint` fails on every attempt. The backend must give
    /// up after `MAX_HINT_ATTEMPTS` and propagate an error rather than retrying forever.
    ///
    /// `L1BlockHeader` with empty data triggers `HostError::InvalidHintDataLength` *before* any
    /// RPC call, giving us a deterministic, repeated failure to exercise the retry budget.
    #[tokio::test]
    async fn returns_error_after_exhausting_hint_retries() {
        let backend = OnlineHostBackend::new(test_cfg(), test_kv(), test_providers());

        // Route a hint whose handler always errors deterministically.
        let bad_hint = Hint::new(HintType::L1BlockHeader, Vec::<u8>::new());
        backend.route_hint(bad_hint.encode()).await.expect("route_hint should accept the hint");

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            backend.get_preimage(unknown_key()),
        )
        .await
        .expect("get_preimage must terminate after exhausting retries");

        match result {
            Err(PreimageOracleError::Other(msg)) => {
                assert!(msg.contains("exhausted"), "unexpected error message: {msg}");
                assert!(
                    msg.contains(&MAX_HINT_ATTEMPTS.to_string()),
                    "error should mention attempt count: {msg}",
                );
            }
            other => panic!("expected Other error after retries, got {other:?}"),
        }
    }

    /// A transient `debug_executePayload` failure must not end the hint router: `route_hint` still
    /// succeeds, and the next cold `get_preimage` retries the witness fetch and serves its nodes.
    #[tokio::test]
    async fn retries_failed_proactive_witness_fetch_on_preimage_request() {
        let node = Bytes::from_static(b"witness trie node");
        let asserter = Asserter::new();
        asserter.push_failure_msg("proof node unavailable");
        asserter
            .push_success(&ExecutionWitness { state: vec![node.clone()], ..Default::default() });

        let mut cfg = test_cfg();
        cfg.prover.enable_experimental_witness_endpoint = true;
        let mut providers = test_providers();
        providers.l2 = provider_builder::<Base>().connect_mocked_client(asserter);
        let backend = OnlineHostBackend::new(cfg, test_kv(), providers)
            .with_proactive_hint(HintType::L2PayloadWitness);

        let attributes = serde_json::to_vec(&BasePayloadAttributes::default()).unwrap();
        let hint =
            HintType::L2PayloadWitness.with_data(&[B256::ZERO.as_slice(), attributes.as_slice()]);
        backend
            .route_hint(hint.encode())
            .await
            .expect("a failed witness fetch must not fail the hint");

        let key = PreimageKey::new_keccak256(*keccak256(&node));
        let preimage =
            tokio::time::timeout(std::time::Duration::from_secs(10), backend.get_preimage(key))
                .await
                .expect("get_preimage should terminate")
                .expect("witness fetch should be retried");
        assert_eq!(preimage, node.to_vec());
    }

    /// With no pending proactive hint, a fine-grained hint that fails once and then succeeds
    /// without populating the key reports `KeyNotFound`, not the stale transient error.
    #[tokio::test]
    async fn reports_key_not_found_after_transient_fine_grained_failure() {
        let header = Header { number: 7, ..Default::default() };
        let mut raw_header = Vec::new();
        header.encode(&mut raw_header);
        let asserter = Asserter::new();
        asserter.push_failure_msg("l1 unavailable");
        asserter.push_success(&Bytes::from(raw_header));

        let mut providers = test_providers();
        providers.l1 = provider_builder().connect_mocked_client(asserter);
        let backend = OnlineHostBackend::new(test_cfg(), test_kv(), providers);

        let hint = HintType::L1BlockHeader.with_data(&[header.hash_slow().as_slice()]);
        backend.route_hint(hint.encode()).await.expect("route_hint should accept the hint");

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            backend.get_preimage(unknown_key()),
        )
        .await
        .expect("get_preimage should terminate");
        assert!(
            matches!(result, Err(PreimageOracleError::KeyNotFound)),
            "expected KeyNotFound, got {result:?}",
        );
    }

    /// A persistently failing witness is retried at most `MAX_HINT_ATTEMPTS` times after the eager
    /// failure, then dropped so later cold lookups stop re-issuing it.
    #[tokio::test]
    async fn drops_failed_proactive_witness_after_retry_budget() {
        let asserter = Asserter::new();
        for _ in 0..=MAX_HINT_ATTEMPTS {
            asserter.push_failure_msg("proof node unavailable");
        }

        let mut cfg = test_cfg();
        cfg.prover.enable_experimental_witness_endpoint = true;
        let mut providers = test_providers();
        providers.l2 = provider_builder::<Base>().connect_mocked_client(asserter);
        let backend = OnlineHostBackend::new(cfg, test_kv(), providers)
            .with_proactive_hint(HintType::L2PayloadWitness);

        let attributes = serde_json::to_vec(&BasePayloadAttributes::default()).unwrap();
        let hint =
            HintType::L2PayloadWitness.with_data(&[B256::ZERO.as_slice(), attributes.as_slice()]);
        backend
            .route_hint(hint.encode())
            .await
            .expect("a failed witness fetch must not fail the hint");

        let timeout = std::time::Duration::from_secs(10);
        match tokio::time::timeout(timeout, backend.get_preimage(unknown_key()))
            .await
            .expect("get_preimage should terminate")
        {
            Err(PreimageOracleError::Other(msg)) => {
                assert!(msg.contains("exhausted"), "unexpected error message: {msg}");
            }
            other => panic!("expected exhausted retries, got {other:?}"),
        }

        match tokio::time::timeout(timeout, backend.get_preimage(unknown_key()))
            .await
            .expect("get_preimage should terminate")
        {
            Err(PreimageOracleError::Other(msg)) => {
                assert!(msg.contains("no hint"), "unexpected error message: {msg}");
            }
            other => panic!("expected the pending witness to be dropped, got {other:?}"),
        }
    }
}
