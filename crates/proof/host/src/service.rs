use std::{fmt, future::Future, sync::OnceLock, time::Instant};

use base_proof_preimage::WitnessOracle;
use base_proof_primitives::ProofRequest;
use tracing::{Instrument, info, info_span};

use crate::{
    Host, HostConfig, HostError, Metrics, ProverConfig, handler::L1HeaderCache,
    metrics::proof_guard,
};

/// Orchestrates witness generation ([`Host`]) and proving with a shared L1 header cache.
///
/// Long-lived — holds static config and a shared L1 header cache across requests.
/// Callers pass a per-request proving closure via [`prove_block_with`](Self::prove_block_with)
/// so a single built witness can be dispatched across backend attempts without rebuilding it.
pub struct ProofRunner {
    config: ProverConfig,
    l1_header_cache: OnceLock<L1HeaderCache>,
}

impl fmt::Debug for ProofRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProofRunner").field("config", &self.config).finish_non_exhaustive()
    }
}

impl ProofRunner {
    /// Creates a new proof runner.
    pub const fn new(config: ProverConfig) -> Self {
        Self { config, l1_header_cache: OnceLock::new() }
    }

    /// Returns a reference to the prover configuration.
    pub const fn config(&self) -> &ProverConfig {
        &self.config
    }

    /// Build a witness for `request` once and pass the populated oracle to `prove`.
    ///
    /// 1. Assembles [`HostConfig`] from static config + per-proof request
    /// 2. Creates a fresh [`Host`] (connects RPCs internally)
    /// 3. Runs witness generation into `oracle` with a shared L1 header cache
    /// 4. Hands the populated oracle to `prove`
    ///
    /// Duration histograms (`witness_build_duration_seconds`, `prover_duration_seconds`, and
    /// `proof_duration_seconds`) are recorded only once their phase completes and omitted on
    /// cancellation/drop (matching [`Metrics::OUTCOME_DROPPED`]) so aborts do not skew latency
    /// histograms. When `prove` returns [`BackendError::Busy`], `witness_build_duration_seconds`
    /// is still recorded while `prover_duration_seconds` and `proof_duration_seconds` are omitted.
    pub async fn prove_block_with<O, T, E, F, Fut>(
        &self,
        request: ProofRequest,
        oracle: O,
        prover_label: &'static str,
        prove: F,
    ) -> Result<T, ProverError<E>>
    where
        O: WitnessOracle + fmt::Debug + Send + Sync + 'static,
        F: FnOnce(O) -> Fut,
        Fut: Future<Output = Result<T, BackendError<E>>>,
    {
        let l2_block = request.claimed_l2_block_number;
        let host = Host::new(HostConfig { request, prover: self.config.clone() });
        let l1_header_cache = self.l1_header_cache.get_or_init(L1HeaderCache::new).clone();
        Self::run_with_witness(
            l2_block,
            prover_label,
            async move { host.build_witness_with_l1_header_cache(oracle, l1_header_cache).await },
            prove,
        )
        .await
    }

    async fn run_with_witness<O, T, E, W, F, Fut>(
        l2_block: u64,
        prover_label: &'static str,
        build_witness: W,
        prove: F,
    ) -> Result<T, ProverError<E>>
    where
        W: Future<Output = Result<O, HostError>>,
        F: FnOnce(O) -> Fut,
        Fut: Future<Output = Result<T, BackendError<E>>>,
    {
        Metrics::requests_total(Metrics::MODE_ONLINE).increment(1);
        let mut guard = proof_guard!();
        let proof_start = Instant::now();

        let result = Box::pin(
            async move {
                info!(l2_block, "starting proof generation");

                let witness_start = Instant::now();
                let oracle = build_witness.await.map_err(ProverError::Host);
                Metrics::witness_build_duration_seconds(prover_label)
                    .record(witness_start.elapsed().as_secs_f64());
                let oracle = oracle?;

                let prove_start = Instant::now();
                match prove(oracle).await {
                    Ok(proof) => {
                        Metrics::prover_duration_seconds()
                            .record(prove_start.elapsed().as_secs_f64());
                        Ok(proof)
                    }
                    Err(BackendError::Busy) => Err(ProverError::Busy),
                    Err(BackendError::Failed(error)) => {
                        Metrics::prover_duration_seconds()
                            .record(prove_start.elapsed().as_secs_f64());
                        Err(ProverError::Backend(error))
                    }
                }
            }
            .instrument(info_span!("proof_request", l2_block)),
        )
        .await;

        if !matches!(result, Err(ProverError::Busy)) {
            Metrics::proof_duration_seconds().record(proof_start.elapsed().as_secs_f64());
        }
        guard.set_outcome(Self::outcome_label(&result));
        result
    }

    const fn outcome_label<T, E>(result: &Result<T, ProverError<E>>) -> &'static str {
        match result {
            Ok(_) => Metrics::OUTCOME_SUCCESS,
            Err(ProverError::Host(_)) => Metrics::OUTCOME_WITNESS_ERROR,
            Err(ProverError::Busy) => Metrics::OUTCOME_BUSY,
            Err(ProverError::Backend(_)) => Metrics::OUTCOME_PROVE_ERROR,
        }
    }
}

/// Error returned by the proving closure passed to [`ProofRunner::prove_block_with`].
#[derive(Debug, thiserror::Error)]
pub enum BackendError<E> {
    /// The backend rejected the request because it is at capacity.
    #[error("backend is busy")]
    Busy,

    /// The backend failed to prove the witness.
    #[error(transparent)]
    Failed(E),
}

impl<E> From<E> for BackendError<E> {
    fn from(error: E) -> Self {
        Self::Failed(error)
    }
}

/// Error type for [`ProofRunner`] operations.
///
/// Generic over the backend error type to carry it without boxing.
#[derive(Debug, thiserror::Error)]
pub enum ProverError<E> {
    /// Witness generation failed.
    #[error("witness generation failed: {0}")]
    Host(HostError),

    /// Backend rejected the request because it is at capacity.
    #[error("backend is busy")]
    Busy,

    /// Backend proving failed.
    #[error("proving failed: {0}")]
    Backend(E),
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::RwLock};
    #[cfg(feature = "metrics")]
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };

    use alloy_genesis::ChainConfig;
    use base_common_genesis::RollupConfig;
    use base_proof_preimage::PreimageKey;
    #[cfg(feature = "metrics")]
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use super::*;

    #[derive(Debug, Default)]
    struct NoopOracle {
        preimages: RwLock<HashMap<PreimageKey, Vec<u8>>>,
    }

    impl WitnessOracle for NoopOracle {
        fn insert_preimage(
            &self,
            key: PreimageKey,
            value: &[u8],
        ) -> base_proof_preimage::WitnessOracleResult<()> {
            self.preimages.write().unwrap().insert(key, value.to_vec());
            Ok(())
        }

        fn finalize(&self) -> base_proof_preimage::WitnessOracleResult<()> {
            Ok(())
        }

        fn preimage_count(&self) -> base_proof_preimage::WitnessOracleResult<usize> {
            Ok(self.preimages.read().unwrap().len())
        }
    }

    #[derive(Debug, thiserror::Error)]
    #[error("noop")]
    struct NoopError;

    #[test]
    fn prover_error_host_display() {
        let err: ProverError<NoopError> =
            ProverError::Host(HostError::Custom("rpc timeout".into()));
        assert!(err.to_string().contains("witness generation failed"));
        assert!(err.to_string().contains("rpc timeout"));
    }

    #[test]
    fn prover_error_backend_display() {
        let err: ProverError<NoopError> = ProverError::Backend(NoopError);
        assert!(err.to_string().contains("proving failed"));
        assert!(err.to_string().contains("noop"));
    }

    #[test]
    fn prover_error_busy_display() {
        let err: ProverError<NoopError> = ProverError::Busy;
        assert!(err.to_string().contains("busy"));
    }

    #[tokio::test]
    async fn prove_block_with_returns_host_error_before_invoking_prove_closure() {
        let runner = ProofRunner::new(ProverConfig {
            l1_eth_url: "http://127.0.0.1:1".to_string(),
            l2_eth_url: "http://127.0.0.1:1".to_string(),
            l2_node_url: "http://127.0.0.1:1".to_string(),
            l1_beacon_url: "http://127.0.0.1:1".to_string(),
            l2_chain_id: 0,
            rollup_config: RollupConfig::default(),
            l1_config: ChainConfig::default(),
            enable_experimental_witness_endpoint: false,
        });
        let mut called = false;
        let err = runner
            .prove_block_with(ProofRequest::for_tests(10, 1), NoopOracle::default(), "test", |_| {
                called = true;
                async { Ok::<_, BackendError<NoopError>>(()) }
            })
            .await
            .unwrap_err();
        assert!(!called);
        assert!(matches!(err, ProverError::Host(_)), "{err:?}");
    }

    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn run_with_witness_records_outcomes_and_skips_histograms_on_drop() {
        fn outcome_count(
            snapshot: &[(
                metrics_util::CompositeKey,
                Option<metrics::Unit>,
                Option<metrics::SharedString>,
                DebugValue,
            )],
            outcome: &str,
        ) -> u64 {
            snapshot
                .iter()
                .find_map(|(key, _, _, value)| {
                    if key.key().name() == "base_proof_host.requests_result_total"
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "outcome" && label.value() == outcome)
                    {
                        match value {
                            DebugValue::Counter(count) => Some(*count),
                            _ => None,
                        }
                    } else {
                        None
                    }
                })
                .unwrap_or(0)
        }

        fn histogram_samples(
            snapshot: &[(
                metrics_util::CompositeKey,
                Option<metrics::Unit>,
                Option<metrics::SharedString>,
                DebugValue,
            )],
            name: &str,
        ) -> usize {
            snapshot
                .iter()
                .find_map(|(key, _, _, value)| {
                    if key.key().name() == name {
                        match value {
                            DebugValue::Histogram(values) => Some(values.len()),
                            _ => None,
                        }
                    } else {
                        None
                    }
                })
                .unwrap_or(0)
        }

        // Success records success outcome and all three duration histograms.
        {
            let recorder = DebuggingRecorder::new();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let res = ProofRunner::run_with_witness(
                10,
                "test",
                async { Ok(NoopOracle::default()) },
                |_| async { Ok::<_, BackendError<NoopError>>(42u64) },
            )
            .await;
            assert_eq!(res.unwrap(), 42);
            let snapshot = recorder.snapshotter().snapshot().into_vec();
            assert_eq!(outcome_count(&snapshot, Metrics::OUTCOME_SUCCESS), 1);
            assert_eq!(
                histogram_samples(&snapshot, "base_proof_host.witness_build_duration_seconds"),
                1
            );
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.proof_duration_seconds"), 1);
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.prover_duration_seconds"), 1);
        }

        // Backend error records prove_error outcome and all three duration histograms.
        {
            let recorder = DebuggingRecorder::new();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let res = ProofRunner::run_with_witness(
                12,
                "test",
                async { Ok(NoopOracle::default()) },
                |_| async { Err::<(), _>(BackendError::Failed(NoopError)) },
            )
            .await;
            assert!(matches!(res, Err(ProverError::Backend(NoopError))));
            let snapshot = recorder.snapshotter().snapshot().into_vec();
            assert_eq!(outcome_count(&snapshot, Metrics::OUTCOME_PROVE_ERROR), 1);
            assert_eq!(
                histogram_samples(&snapshot, "base_proof_host.witness_build_duration_seconds"),
                1
            );
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.proof_duration_seconds"), 1);
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.prover_duration_seconds"), 1);
        }

        // Busy rejection records busy outcome and witness duration, but skips proof and prover
        // duration histograms.
        {
            let recorder = DebuggingRecorder::new();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let res = ProofRunner::run_with_witness(
                16,
                "test",
                async { Ok(NoopOracle::default()) },
                |_| async { Err::<(), BackendError<NoopError>>(BackendError::Busy) },
            )
            .await;
            assert!(matches!(res, Err(ProverError::Busy)));
            let snapshot = recorder.snapshotter().snapshot().into_vec();
            assert_eq!(outcome_count(&snapshot, Metrics::OUTCOME_BUSY), 1);
            assert_eq!(
                histogram_samples(&snapshot, "base_proof_host.witness_build_duration_seconds"),
                1
            );
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.proof_duration_seconds"), 0);
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.prover_duration_seconds"), 0);
        }

        // Host error records witness_error outcome, witness duration, and proof duration, but skips
        // prover duration.
        {
            let recorder = DebuggingRecorder::new();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let res: Result<(), ProverError<NoopError>> = ProofRunner::run_with_witness(
                13,
                "test",
                async { Err::<NoopOracle, _>(HostError::Custom("rpc".into())) },
                |_| async { Ok(()) },
            )
            .await;
            assert!(matches!(res, Err(ProverError::Host(_))));
            let snapshot = recorder.snapshotter().snapshot().into_vec();
            assert_eq!(outcome_count(&snapshot, Metrics::OUTCOME_WITNESS_ERROR), 1);
            assert_eq!(
                histogram_samples(&snapshot, "base_proof_host.witness_build_duration_seconds"),
                1
            );
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.proof_duration_seconds"), 1);
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.prover_duration_seconds"), 0);
        }

        // Future dropped during witness build records dropped outcome and skips all duration
        // histograms.
        {
            let recorder = DebuggingRecorder::new();
            let _guard = metrics::set_default_local_recorder(&recorder);
            {
                let mut fut = Box::pin(ProofRunner::run_with_witness(
                    14,
                    "test",
                    std::future::pending::<Result<NoopOracle, HostError>>(),
                    |_| async { Ok::<_, BackendError<NoopError>>(()) },
                ));
                let state = poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await;
                assert!(state.is_pending());
            }
            let snapshot = recorder.snapshotter().snapshot().into_vec();
            assert_eq!(outcome_count(&snapshot, Metrics::OUTCOME_DROPPED), 1);
            assert_eq!(
                histogram_samples(&snapshot, "base_proof_host.witness_build_duration_seconds"),
                0
            );
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.proof_duration_seconds"), 0);
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.prover_duration_seconds"), 0);
        }

        // Future dropped during proving records dropped outcome and witness duration, but skips
        // proof and prover duration histograms.
        {
            let recorder = DebuggingRecorder::new();
            let _guard = metrics::set_default_local_recorder(&recorder);
            {
                let mut fut = Box::pin(ProofRunner::run_with_witness(
                    15,
                    "test",
                    async { Ok(NoopOracle::default()) },
                    |_| std::future::pending::<Result<(), BackendError<NoopError>>>(),
                ));
                let state = poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await;
                assert!(state.is_pending());
            }
            let snapshot = recorder.snapshotter().snapshot().into_vec();
            assert_eq!(outcome_count(&snapshot, Metrics::OUTCOME_DROPPED), 1);
            assert_eq!(
                histogram_samples(&snapshot, "base_proof_host.witness_build_duration_seconds"),
                1
            );
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.proof_duration_seconds"), 0);
            assert_eq!(histogram_samples(&snapshot, "base_proof_host.prover_duration_seconds"), 0);
        }
    }
}
