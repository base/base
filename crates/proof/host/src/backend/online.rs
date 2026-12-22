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
    HostConfig, HostError, HostProviders, Metrics, PAYLOAD_WITNESS_RPC_TIMEOUT,
    SharedKeyValueStore,
    handler::{
        L1HeaderCache, L1HeaderPrefetcher, PayloadWitnessFetchState, PayloadWitnessPrefetcher,
        handle_hint_with_prefetchers, is_terminal_proactive_rpc_error,
    },
};

/// Cap on `handle_hint` attempts before [`OnlineHostBackend::get_preimage`] gives up, or before
/// [`OnlineHostBackend::route_hint`] falls back from a failed proactive hint; previously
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
            payload_witness_prefetcher,
            l1_header_prefetcher,
        }
    }

    /// Adds a proactive hint type that is immediately fetched upon receipt.
    pub fn with_proactive_hint(mut self, hint_type: HintType) -> Self {
        self.proactive_hints.insert(hint_type);
        self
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
            // An error here would end the hint router and the proof session, so a fetch that keeps
            // failing is logged and execution falls back to fine-grained hints.
            let witness_deadline = time::Instant::now() + PAYLOAD_WITNESS_RPC_TIMEOUT;
            let mut backoff = INITIAL_HINT_RETRY_BACKOFF;
            let mut payload_witness = PayloadWitnessFetchState::new(witness_deadline);
            for attempt in 1..=MAX_HINT_ATTEMPTS {
                if time::Instant::now() >= witness_deadline {
                    warn!(
                        target: "host_backend",
                        hint_type = %parsed_hint.ty,
                        attempt,
                        "proactive hint fetch budget exhausted, falling back to fine-grained hints",
                    );
                    break;
                }
                if payload_witness.skip_full_witness()
                    && self.payload_witness_prefetcher.is_without_bytecode_unsupported()
                {
                    warn!(
                        target: "host_backend",
                        hint_type = %parsed_hint.ty,
                        attempt,
                        "proactive witness oversized and fallback unsupported, falling back to fine-grained hints",
                    );
                    break;
                }
                let Err(e) = handle_hint_with_prefetchers(
                    parsed_hint.clone(),
                    &self.cfg,
                    &self.providers,
                    Arc::clone(&self.kv),
                    Some(self.payload_witness_prefetcher.clone()),
                    Some(self.l1_header_prefetcher.clone()),
                    &mut payload_witness,
                )
                .await
                else {
                    break;
                };

                // Only RPC failures can succeed on a retry. Other errors, such as malformed hint
                // data, are bugs and end the session.
                if !matches!(e, HostError::Transport(_) | HostError::PayloadWitnessTimeout(_)) {
                    return Err(PreimageOracleError::Other(e.to_string()));
                }

                // Retries stop once they have used one witness RPC deadline in total or hit a
                // deterministic RPC failure (oversized response with terminal fallback failure,
                // unsupported method, invalid params), so a wedged or unsupported endpoint costs
                // at most one deadline per block instead of looping across `MAX_HINT_ATTEMPTS`.
                if is_terminal_proactive_rpc_error(&e)
                    || time::Instant::now() >= witness_deadline
                    || attempt == MAX_HINT_ATTEMPTS
                {
                    warn!(
                        target: "host_backend",
                        error = %e,
                        hint_type = %parsed_hint.ty,
                        attempt,
                        "proactive hint fetch failed, falling back to fine-grained hints",
                    );
                    break;
                }
                let remaining = witness_deadline.saturating_duration_since(time::Instant::now());
                if remaining <= backoff {
                    warn!(
                        target: "host_backend",
                        error = %e,
                        hint_type = %parsed_hint.ty,
                        attempt,
                        "proactive hint fetch budget exhausted before retry backoff, falling back to fine-grained hints",
                    );
                    break;
                }
                warn!(
                    target: "host_backend",
                    error = %e,
                    hint_type = %parsed_hint.ty,
                    attempt,
                    max_attempts = MAX_HINT_ATTEMPTS,
                    "proactive hint fetch failed, retrying",
                );
                time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_HINT_RETRY_BACKOFF);
            }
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
        let Some(hint) = self.last_hint.read().await.clone() else {
            warn!(
                target: "host_backend",
                preimage_key = %key,
                "preimage missing from KV with no pending hint to fetch it",
            );
            return Err(PreimageOracleError::Other(format!(
                "preimage {key} missing from KV and no hint has been routed",
            )));
        };

        let mut backoff = INITIAL_HINT_RETRY_BACKOFF;
        let mut last_error: Option<String> = None;
        for attempt in 1..=MAX_HINT_ATTEMPTS {
            match handle_hint_with_prefetchers(
                hint.clone(),
                &self.cfg,
                &self.providers,
                Arc::clone(&self.kv),
                Some(self.payload_witness_prefetcher.clone()),
                Some(self.l1_header_prefetcher.clone()),
                &mut PayloadWitnessFetchState::new(
                    time::Instant::now() + PAYLOAD_WITNESS_RPC_TIMEOUT,
                ),
            )
            .await
            {
                Ok(()) => {
                    let kv_lock = self.kv.read().await;
                    let preimage = kv_lock.get(key.into());
                    drop(kv_lock);

                    if let Some(data) = preimage {
                        return Ok(data);
                    }

                    // The hint completed but did not populate the requested key. Retrying the
                    // same hint will not produce a different result, so fail fast.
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
                    let message = e.to_string();
                    error!(
                        target: "host_backend",
                        error = %e,
                        hint = ?hint,
                        attempt,
                        max_attempts = MAX_HINT_ATTEMPTS,
                        "failed to prefetch hint",
                    );
                    last_error = Some(message);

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

    use alloy_genesis::ChainConfig;
    use alloy_primitives::{B256, Bytes, keccak256};
    use alloy_provider::{RootProvider, builder as provider_builder, mock::Asserter};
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
    use httpmock::{Method::POST, MockServer};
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

    fn witness_hint() -> String {
        let attributes = serde_json::to_vec(&BasePayloadAttributes::default()).unwrap();
        HintType::L2PayloadWitness
            .with_data(&[B256::ZERO.as_slice(), attributes.as_slice()])
            .encode()
    }

    fn witness_backend(l2: RootProvider<Base>) -> OnlineHostBackend {
        let mut cfg = test_cfg();
        cfg.prover.enable_experimental_witness_endpoint = true;
        let mut providers = test_providers();
        providers.l2 = l2;
        OnlineHostBackend::new(cfg, test_kv(), providers)
            .with_proactive_hint(HintType::L2PayloadWitness)
    }

    /// A transient `debug_executePayload` failure is retried inside `route_hint`, so the witness
    /// nodes are in the KV before any preimage is requested.
    #[tokio::test]
    async fn retries_failed_proactive_witness_fetch() {
        let node = Bytes::from_static(b"witness trie node");
        let asserter = Asserter::new();
        asserter.push_failure_msg("proof node unavailable");
        asserter
            .push_success(&ExecutionWitness { state: vec![node.clone()], ..Default::default() });
        let backend = witness_backend(provider_builder::<Base>().connect_mocked_client(asserter));

        backend
            .route_hint(witness_hint())
            .await
            .expect("a transient witness failure must not fail the hint");

        let key = PreimageKey::new_keccak256(*keccak256(&node));
        let preimage = backend.get_preimage(key).await.expect("witness node should be in the KV");
        assert_eq!(preimage, node.to_vec());
    }

    /// A witness fetch that keeps failing stops after `MAX_HINT_ATTEMPTS`, acknowledges the hint,
    /// and leaves nothing behind for later cold lookups to retry.
    #[tokio::test]
    async fn falls_back_after_proactive_witness_retries_exhausted() {
        let asserter = Asserter::new();
        for _ in 0..MAX_HINT_ATTEMPTS {
            asserter.push_failure_msg("proof node unavailable");
        }
        let node = Bytes::from_static(b"witness trie node");
        asserter
            .push_success(&ExecutionWitness { state: vec![node.clone()], ..Default::default() });
        let backend = witness_backend(provider_builder::<Base>().connect_mocked_client(asserter));

        backend
            .route_hint(witness_hint())
            .await
            .expect("an exhausted witness fetch must not fail the hint");

        let key = PreimageKey::new_keccak256(*keccak256(&node));
        match backend.get_preimage(key).await {
            Err(PreimageOracleError::Other(msg)) => {
                assert!(msg.contains("no hint"), "unexpected error message: {msg}");
            }
            other => panic!("expected no witness retry after the budget, got {other:?}"),
        }
    }

    /// Malformed witness hint data cannot succeed on a retry, so it fails the hint and the session
    /// instead of falling back.
    #[tokio::test]
    async fn fails_malformed_proactive_witness_hint() {
        let backend =
            witness_backend(provider_builder::<Base>().connect_mocked_client(Asserter::new()));
        let hint = HintType::L2PayloadWitness.with_data(&[&[0u8; 8][..]]).encode();

        let result = backend.route_hint(hint).await;
        assert!(
            matches!(result, Err(PreimageOracleError::Other(ref msg)) if msg.contains("Invalid hint data length")),
            "expected the malformed hint to fail, got {result:?}",
        );
    }

    /// A timed-out witness fetch has already used the whole retry budget, so it is not retried: a
    /// wedged endpoint costs one RPC deadline per block rather than `MAX_HINT_ATTEMPTS` of them.
    #[tokio::test(start_paused = true)]
    async fn does_not_retry_timed_out_proactive_witness_fetch() {
        // Accepts connections and never responds, so every request runs into the deadline.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut connections = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                connections.push(socket);
            }
        });
        let backend = witness_backend(RootProvider::new_http(url.parse().unwrap()));

        let start = time::Instant::now();
        backend
            .route_hint(witness_hint())
            .await
            .expect("a timed-out witness fetch must not fail the hint");
        let elapsed = start.elapsed();
        assert!(
            elapsed >= PAYLOAD_WITNESS_RPC_TIMEOUT && elapsed < PAYLOAD_WITNESS_RPC_TIMEOUT * 2,
            "expected exactly one timed-out attempt, took {elapsed:?}",
        );
    }

    /// When `debug_executePayload` returns `OVERSIZED_RESPONSE_CODE` and the bytecode-free fallback
    /// is unsupported, proactive hint routing falls back to fine-grained hints after one attempt
    /// instead of repeating across `MAX_HINT_ATTEMPTS`.
    #[tokio::test]
    async fn does_not_retry_oversized_witness_when_fallback_fails_terminally() {
        let server = MockServer::start_async().await;
        let full = server
            .mock_async(|when, then| {
                when.method(POST).body_excludes("debug_executePayloadWithoutCodes");
                then.json_body(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "error": { "code": crate::handler::OVERSIZED_RESPONSE_CODE, "message": "Response is too big" }
                }));
            })
            .await;
        let without_bytecode = server
            .mock_async(|when, then| {
                when.method(POST).body_includes("debug_executePayloadWithoutCodes");
                then.json_body(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "error": { "code": crate::handler::METHOD_NOT_FOUND_CODE, "message": "method not found" }
                }));
            })
            .await;
        let backend = witness_backend(RootProvider::new_http(server.url("/").parse().unwrap()));

        backend
            .route_hint(witness_hint())
            .await
            .expect("terminal oversized witness failure must fall back cleanly");

        full.assert_calls_async(1).await;
        without_bytecode.assert_calls_async(1).await;
    }

    /// When `debug_executePayload` returns `OVERSIZED_RESPONSE_CODE` but the bytecode-free fallback
    /// fails transiently, proactive hint routing still retries within the shared budget.
    #[tokio::test]
    async fn retries_oversized_witness_when_fallback_fails_transiently() {
        let server = MockServer::start_async().await;
        let full = server
            .mock_async(|when, then| {
                when.method(POST).body_excludes("debug_executePayloadWithoutCodes");
                then.json_body(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "error": { "code": crate::handler::OVERSIZED_RESPONSE_CODE, "message": "Response is too big" }
                }));
            })
            .await;
        let without_bytecode = server
            .mock_async(|when, then| {
                when.method(POST).body_includes("debug_executePayloadWithoutCodes");
                then.json_body(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "error": { "code": -32000, "message": "temporary upstream failure" }
                }));
            })
            .await;
        let backend = witness_backend(RootProvider::new_http(server.url("/").parse().unwrap()));

        backend
            .route_hint(witness_hint())
            .await
            .expect("exhausted transient fallback retries must fall back cleanly");

        full.assert_calls_async(1).await;
        without_bytecode.assert_calls_async(MAX_HINT_ATTEMPTS as usize).await;
    }

    /// When `debug_executePayload` drops transiently on a node that does not implement
    /// `debug_executePayloadWithoutCodes` (`-32601`), proactive hint routing remembers that the
    /// fallback is unsupported and retries `debug_executePayload` directly instead of stopping on
    /// attempt 1.
    #[tokio::test]
    async fn retries_dropped_full_witness_without_retrying_unsupported_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let full_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fallback_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let full_counter = Arc::clone(&full_calls);
        let fallback_counter = Arc::clone(&fallback_calls);
        let server_task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let full_counter = Arc::clone(&full_counter);
                let fallback_counter = Arc::clone(&fallback_counter);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body_json = req
                        .split("\r\n\r\n")
                        .nth(1)
                        .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok());
                    let method = body_json
                        .as_ref()
                        .and_then(|json| json.get("method"))
                        .and_then(|m| m.as_str())
                        .unwrap_or("");
                    let id = body_json
                        .as_ref()
                        .and_then(|json| json.get("id").cloned())
                        .unwrap_or_else(|| serde_json::json!(1));
                    if method == "debug_executePayloadWithoutCodes" {
                        fallback_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": crate::handler::METHOD_NOT_FOUND_CODE, "message": "method not found" }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body,
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else if method == "debug_executePayload" {
                        let attempt =
                            full_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if attempt == 0 {
                            drop(socket);
                        } else {
                            let body = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": alloy_rpc_types::debug::ExecutionWitness::default(),
                            })
                            .to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body,
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                    }
                });
            }
        });
        let backend = witness_backend(RootProvider::new_http(url.parse().unwrap()));

        backend
            .route_hint(witness_hint())
            .await
            .expect("retry after unsupported fallback must succeed");

        assert_eq!(full_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(backend.payload_witness_prefetcher.is_without_bytecode_unsupported());
        server_task.abort();
    }

    /// When `debug_executePayload` drops and `debug_executePayloadWithoutCodes` fails with a
    /// shared terminal error (`-32602` invalid params), proactive hint routing stops after one
    /// attempt.
    #[tokio::test]
    async fn does_not_retry_dropped_full_witness_when_fallback_returns_invalid_params() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted = Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let count = accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if count == 0 {
                    drop(socket);
                } else {
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 4096];
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let id = req
                            .split("\r\n\r\n")
                            .nth(1)
                            .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
                            .and_then(|json| json.get("id").cloned())
                            .unwrap_or_else(|| serde_json::json!(1));
                        let body = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": crate::handler::INVALID_PARAMS_CODE, "message": "invalid params" }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body,
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    });
                }
            }
        });
        let backend = witness_backend(RootProvider::new_http(url.parse().unwrap()));

        backend
            .route_hint(witness_hint())
            .await
            .expect("terminal invalid-params fallback must fall back cleanly");

        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// Non-2xx HTTP responses carrying a bare JSON-RPC terminal error object with trailing text
    /// stop after a single attempt without triggering the bytecode-free fallback.
    #[tokio::test]
    async fn does_not_retry_http_error_carrying_terminal_json_rpc_error() {
        let server = MockServer::start_async().await;
        let full = server
            .mock_async(|when, then| {
                when.method(POST).body_excludes("debug_executePayloadWithoutCodes");
                then.status(500)
                    .body(r#"{"code":-32601,"message":"method not found"} trailing diagnostic"#);
            })
            .await;
        let without_bytecode = server
            .mock_async(|when, then| {
                when.method(POST).body_includes("debug_executePayloadWithoutCodes");
                then.status(500).body("unexpected fallback call");
            })
            .await;
        let backend = witness_backend(RootProvider::new_http(server.url("/").parse().unwrap()));

        backend
            .route_hint(witness_hint())
            .await
            .expect("HTTP error carrying terminal RPC code must fall back cleanly");

        full.assert_calls_async(1).await;
        without_bytecode.assert_calls_async(0).await;
    }
}
