//! Proposer driver types and lifecycle management.
//!
//! Contains configuration types ([`DriverConfig`], [`RecoveredState`]) shared
//! by the [`crate::ProvingPipeline`], and the [`PipelineHandle`] that wraps a
//! pipeline with start/stop/is-running semantics exposed through the
//! [`ProposerDriverControl`] trait for the admin JSON-RPC server.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::{Address, B256};
use async_trait::async_trait;
use base_proof_rpc::RollupProvider;
use eyre::Result;
use tokio::{sync::Mutex as TokioMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::{Metrics, pipeline::ProvingPipeline};

// ---------------------------------------------------------------------------
// Core types
// ---------------------------------------------------------------------------

/// Driver configuration.
#[derive(Debug, Clone)]
pub struct DriverConfig {
    /// Polling interval for new blocks.
    pub poll_interval: Duration,
    /// Maximum number of concurrent RPC calls during the recovery scan.
    pub recovery_scan_concurrency: usize,
    /// Timeout for individual pre-send and post-send RPC operations.
    pub rpc_timeout: Duration,
    /// Game type ID for `AggregateVerifier` dispute games.
    ///
    /// The proposal intervals are deliberately absent: they change at the Denim
    /// activation block and are resolved per game by
    /// [`crate::IntervalResolver`].
    pub game_type: u32,
    /// Address of the proposer that submits proof transactions onchain.
    /// Included in the proof journal so the enclave signs over the correct `msg.sender`.
    pub proposer_address: Address,
    /// Address of the `AnchorStateRegistry` contract on L1.
    /// Used as the "no parent" sentinel when creating the first game from anchor state.
    pub anchor_state_registry_address: Address,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(12),
            recovery_scan_concurrency: 8,
            rpc_timeout: Duration::from_secs(30),
            game_type: 0,
            proposer_address: Address::ZERO,
            anchor_state_registry_address: Address::ZERO,
        }
    }
}

/// Onchain state recovered by the pipeline.
///
/// This is either a game found in the `DisputeGameFactory` or the
/// anchor root from the `AnchorStateRegistry` when no games exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveredState {
    /// Proxy address of the parent game, or the `AnchorStateRegistry` address
    /// when creating the first game from anchor state (no parent game exists).
    pub parent_address: Address,
    /// Output root claimed by the game or anchor state.
    pub output_root: B256,
    /// L2 block number of the claim.
    pub l2_block_number: u64,
}

// ---------------------------------------------------------------------------
// Readiness state
// ---------------------------------------------------------------------------

/// Consecutive failed recovery ticks before `/readyz` flips to `503 Service Unavailable`.
pub const UNREADY_RECOVERY_FAILURE_THRESHOLD: u32 = 3;

/// Point-in-time snapshot of the signals that determine `/readyz`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReadinessState {
    /// Whether the proving pipeline is currently running.
    pub running: bool,
    /// Whether the service is shutting down.
    pub shutting_down: bool,
    /// Whether the pipeline has been halted due to a permanent error (e.g. invalid parent game).
    pub halted: bool,
    /// Number of consecutive failed recovery ticks since the last healthy tick.
    pub consecutive_recovery_failures: u32,
}

impl ReadinessState {
    /// Returns `true` when all readiness conditions are satisfied.
    pub const fn is_ready(&self) -> bool {
        self.running
            && !self.shutting_down
            && !self.halted
            && self.consecutive_recovery_failures < UNREADY_RECOVERY_FAILURE_THRESHOLD
    }
}

/// Shared readiness controller backing `HealthServer`'s `/readyz` endpoint.
///
/// Keeps an [`AtomicBool`] synchronized with [`ReadinessState`] so `/readyz`
/// probes remain lock-free while state transitions across admin controls,
/// recovery ticks, permanent halts, and shutdown stay race-free.
#[derive(Debug, Clone)]
pub struct ProposerReadiness {
    ready: Arc<AtomicBool>,
    state: Arc<Mutex<ReadinessState>>,
}

impl Default for ProposerReadiness {
    fn default() -> Self {
        Self::new()
    }
}

impl ProposerReadiness {
    /// Creates a new readiness controller starting in the unready state.
    pub fn new() -> Self {
        Self {
            ready: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(ReadinessState::default())),
        }
    }

    /// Returns the shared atomic flag consumed by [`base_health::HealthServer`].
    pub fn ready_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.ready)
    }

    /// Returns `true` if `/readyz` currently reports ready (`200 OK`).
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Returns a snapshot of the underlying readiness state.
    pub fn state(&self) -> ReadinessState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Marks the pipeline as running and clears prior recovery failure counts.
    pub fn mark_running(&self) {
        self.update(|state| {
            state.running = true;
            state.consecutive_recovery_failures = 0;
        });
    }

    /// Marks the pipeline as stopped (e.g. via `admin_stopProposer` or pipeline exit).
    pub fn mark_stopped(&self) {
        self.update(|state| {
            state.running = false;
        });
    }

    /// Marks the service as shutting down; `/readyz` stays `503` permanently.
    pub fn mark_shutting_down(&self) {
        self.update(|state| {
            state.shutting_down = true;
            state.running = false;
        });
    }

    /// Marks the pipeline as permanently halted (e.g. invalid parent game or contract halt).
    pub fn mark_halted(&self) {
        let (was_ready, is_ready) = self.update(|state| {
            state.halted = true;
        });
        if was_ready && !is_ready {
            warn!("Proposer marked unready due to permanent halt");
        }
    }

    /// Clears a previously recorded permanent halt.
    pub fn clear_halted(&self) {
        let (was_ready, is_ready) = self.update(|state| {
            state.halted = false;
        });
        if !was_ready && is_ready {
            info!("Proposer permanent halt cleared, restoring readiness");
        }
    }

    /// Records a healthy recovery tick, resetting consecutive failures and restoring `/readyz`
    /// if no other unready condition is active.
    pub fn record_recovery_success(&self) {
        let (was_ready, is_ready) = self.update(|state| {
            state.consecutive_recovery_failures = 0;
        });
        if !was_ready && is_ready {
            info!("Recovery tick succeeded, restoring readiness");
        }
    }

    /// Records a failed recovery tick, flipping `/readyz` to `503` once
    /// [`UNREADY_RECOVERY_FAILURE_THRESHOLD`] consecutive failures occur.
    pub fn record_recovery_failure(&self) {
        let mut failures = 0;
        let (was_ready, is_ready) = self.update(|state| {
            state.consecutive_recovery_failures =
                state.consecutive_recovery_failures.saturating_add(1);
            failures = state.consecutive_recovery_failures;
        });
        if was_ready && !is_ready {
            warn!(
                consecutive_failures = failures,
                threshold = UNREADY_RECOVERY_FAILURE_THRESHOLD,
                "Consecutive recovery failures reached threshold, marking proposer unready"
            );
        }
    }

    fn update(&self, mutate: impl FnOnce(&mut ReadinessState)) -> (bool, bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let was_ready = guard.is_ready();
        mutate(&mut guard);
        let is_ready = guard.is_ready();
        self.ready.store(is_ready, Ordering::Release);
        (was_ready, is_ready)
    }
}

// ---------------------------------------------------------------------------
// Lifecycle management
// ---------------------------------------------------------------------------

/// Trait for controlling the proposer at runtime.
///
/// This is the type-erased interface consumed by the admin JSON-RPC server.
/// [`PipelineHandle`] is the concrete implementation.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ProposerDriverControl: Send + Sync {
    /// Start the proving pipeline.
    async fn start_proposer(&self) -> Result<(), String>;
    /// Stop the proving pipeline and join its task, even if it already exited on its own.
    async fn stop_proposer(&self) -> Result<(), String>;
    /// Returns whether the proving pipeline is currently running.
    fn is_running(&self) -> bool;
    /// Returns whether a proving pipeline run exited due to a panic.
    fn has_panicked(&self) -> bool;
}

/// Active pipeline run handle storing its cancellation token and monitor task.
pub type PipelineSession = (CancellationToken, JoinHandle<Result<(), String>>);

/// Manages the lifecycle of a [`ProvingPipeline`], allowing it to be started
/// and stopped at runtime (e.g. via the admin RPC).
pub struct PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    pipeline: Arc<ProvingPipeline<R>>,
    /// Last started run, kept until joined even after it exits on its own.
    session: TokioMutex<Option<PipelineSession>>,
    global_cancel: CancellationToken,
    running: Arc<AtomicBool>,
    readiness: ProposerReadiness,
    panicked: Arc<AtomicBool>,
}

impl<R> std::fmt::Debug for PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineHandle")
            .field("running", &self.running.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl<R> PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    /// Creates a new [`PipelineHandle`] wrapping the given proving pipeline.
    pub fn new(
        pipeline: ProvingPipeline<R>,
        global_cancel: CancellationToken,
        readiness: ProposerReadiness,
    ) -> Self {
        Self {
            pipeline: Arc::new(pipeline),
            session: TokioMutex::new(None),
            global_cancel,
            running: Arc::new(AtomicBool::new(false)),
            readiness,
            panicked: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl<R> ProposerDriverControl for PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    async fn start_proposer(&self) -> Result<(), String> {
        let mut session = self.session.lock().await;

        if self.global_cancel.is_cancelled() || self.has_panicked() {
            return Err("service is shutting down".into());
        }

        if self.running.load(Ordering::Acquire) {
            return Err("proposer is already running".into());
        }

        // Drain any stale task from a self-terminated pipeline run so panics
        // are surfaced and the JoinHandle resources are properly reclaimed.
        if let Some((_, task)) = session.take() {
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => error!(error = %e, "previous pipeline run failed"),
                Err(e) => error!(error = %e, "previous pipeline monitor task panicked"),
            }
        }

        if self.global_cancel.is_cancelled() || self.has_panicked() {
            return Err("service is shutting down".into());
        }

        self.running.store(true, Ordering::Release);
        self.readiness.mark_running();
        Metrics::up().set(1.0);

        let cancel = self.global_cancel.child_token();
        let pipeline = Arc::clone(&self.pipeline);
        let run_cancel = cancel.clone();
        let inner_handle = tokio::spawn(async move {
            pipeline.run(run_cancel).await;
        });

        let running = Arc::clone(&self.running);
        let readiness = self.readiness.clone();
        let global_cancel = self.global_cancel.clone();
        let panicked = Arc::clone(&self.panicked);
        let handle = tokio::spawn(async move {
            let result = inner_handle.await;
            readiness.mark_stopped();
            Metrics::up().set(0.0);
            if let Err(err) = result {
                error!(error = %err, "proving pipeline task panicked");
                panicked.store(true, Ordering::Release);
                running.store(false, Ordering::Release);
                global_cancel.cancel();
                return Err(format!("proving pipeline task panicked: {err}"));
            }
            running.store(false, Ordering::Release);
            Ok(())
        });

        *session = Some((cancel, handle));

        info!("proving pipeline started");
        Ok(())
    }

    async fn stop_proposer(&self) -> Result<(), String> {
        let mut session = self.session.lock().await;
        let Some((cancel, task)) = session.take() else {
            return Err("proposer is not running".into());
        };

        // Flip readiness and up gauge immediately while letting any in-flight L1
        // transaction settle before returning quiescence to the caller.
        self.readiness.mark_stopped();
        Metrics::up().set(0.0);
        cancel.cancel();

        let result = match task.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => {
                error!(error = %e, "proving pipeline monitor task panicked");
                self.panicked.store(true, Ordering::Release);
                self.global_cancel.cancel();
                Err(format!("proving pipeline monitor task panicked: {e}"))
            }
        };

        self.running.store(false, Ordering::Release);
        if result.is_ok() {
            info!("proving pipeline stopped");
        }
        result
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    fn has_panicked(&self) -> bool {
        self.panicked.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    //! Driver lifecycle and readiness tests.
    //!
    //! Hand-rolled `GatedOutputProposer` and `PanickingRollupClient` are used because
    //! tests coordinate concurrent cancellation and panic unwinding while the pipeline
    //! task is actively running.

    use std::{collections::HashMap, sync::Arc, time::Duration};

    use alloy_primitives::B256;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        ProofCollector, ProofDispatcher, ProofRecovery, ProofRecoveryConfig, ProofSubmitter,
        test_utils::{
            MockAggregateVerifier, MockAnchorStateRegistry, MockDisputeGameFactory, MockL1, MockL2,
            MockOutputProposer, MockProofRequester, MockRollupClient, test_anchor_root,
            test_fixed_interval_resolver, test_sync_status,
        },
    };

    fn test_pipeline_handle(global_cancel: CancellationToken) -> PipelineHandle<MockRollupClient> {
        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let rollup = Arc::new(MockRollupClient {
            sync_status: test_sync_status(200, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        let anchor_registry: Arc<dyn base_proof_contracts::AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let factory: Arc<dyn base_proof_contracts::DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::default());
        let proof_requester: Arc<dyn base_prover_service_client::ProofRequesterProvider> =
            Arc::new(MockProofRequester::default());
        let verifier: Arc<dyn base_proof_contracts::AggregateVerifierClient> =
            Arc::new(MockAggregateVerifier::default());
        let output_proposer: Arc<dyn crate::OutputProposer> =
            Arc::new(MockOutputProposer::default());
        let config = DriverConfig {
            poll_interval: Duration::from_secs(3600),
            recovery_scan_concurrency: 8,
            ..Default::default()
        };
        let intervals = test_fixed_interval_resolver(512, 512);

        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::<MockL1>::clone(&l1),
            l2,
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::clone(&intervals),
            config.proposer_address,
        );
        let proof_submitter = ProofSubmitter::new(
            output_proposer,
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::clone(&factory),
            verifier,
            Arc::clone(&intervals),
            &config,
        );
        let proof_recovery = Arc::new(ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: config.game_type,
                anchor_state_registry_address: config.anchor_state_registry_address,
                scan_concurrency: config.recovery_scan_concurrency,
            },
            Arc::<MockRollupClient>::clone(&rollup),
            anchor_registry,
            factory,
            Arc::clone(&intervals),
        ));
        let proof_collector = ProofCollector::new(
            Arc::clone(&proof_requester),
            Arc::clone(&rollup),
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        let readiness = ProposerReadiness::new();
        let pipeline = ProvingPipeline::new(
            config,
            proof_dispatcher,
            proof_recovery,
            proof_collector,
            readiness.clone(),
        );
        PipelineHandle::new(pipeline, global_cancel, readiness)
    }

    #[tokio::test]
    async fn test_pipeline_handle_start_stop() {
        let cancel = CancellationToken::new();
        let handle = test_pipeline_handle(cancel);

        assert!(!handle.is_running());
        handle.start_proposer().await.unwrap();
        assert!(handle.is_running());
        handle.stop_proposer().await.unwrap();
        assert!(!handle.is_running());
    }

    #[tokio::test]
    async fn test_pipeline_handle_double_start_errors() {
        let cancel = CancellationToken::new();
        let handle = test_pipeline_handle(cancel);

        handle.start_proposer().await.unwrap();
        let result = handle.start_proposer().await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("already running"));
        handle.stop_proposer().await.unwrap();
    }

    #[tokio::test]
    async fn test_pipeline_handle_stop_when_not_running() {
        let cancel = CancellationToken::new();
        let handle = test_pipeline_handle(cancel);

        let result = handle.stop_proposer().await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not running"));
    }

    #[tokio::test]
    async fn test_pipeline_handle_restart() {
        let cancel = CancellationToken::new();
        let handle = test_pipeline_handle(cancel);

        handle.start_proposer().await.unwrap();
        handle.stop_proposer().await.unwrap();
        handle.start_proposer().await.unwrap();
        assert!(handle.is_running());
        handle.stop_proposer().await.unwrap();
        assert!(!handle.is_running());
    }

    #[tokio::test]
    async fn test_pipeline_handle_global_cancel_stops_pipeline() {
        let cancel = CancellationToken::new();
        let handle = test_pipeline_handle(cancel.clone());

        handle.start_proposer().await.unwrap();
        assert!(handle.is_running());

        cancel.cancel();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!handle.is_running());

        handle.stop_proposer().await.expect("stop should join the run that exited on its own");
        assert!(handle.stop_proposer().await.unwrap_err().contains("not running"));
    }

    struct GatedOutputProposer {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        completed: AtomicBool,
    }

    impl std::fmt::Debug for GatedOutputProposer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("GatedOutputProposer").finish_non_exhaustive()
        }
    }

    #[async_trait]
    impl crate::OutputProposer for GatedOutputProposer {
        async fn propose_output(
            &self,
            _proposal: &base_proof_primitives::Proposal,
            _parent_address: Address,
            _intermediate_roots: &[B256],
        ) -> std::result::Result<crate::ProposalOutcome, crate::ProposerError> {
            self.started.notify_one();
            self.release.notified().await;
            self.completed.store(true, Ordering::SeqCst);
            Ok(crate::ProposalOutcome::Submitted)
        }

        async fn verify_proposal_proof(
            &self,
            _game_address: Address,
            _proposal: &base_proof_primitives::Proposal,
        ) -> std::result::Result<crate::ProposalOutcome, crate::ProposerError> {
            Ok(crate::ProposalOutcome::Submitted)
        }
    }

    #[derive(Debug)]
    struct PanickingRollupClient;

    #[async_trait]
    impl RollupProvider for PanickingRollupClient {
        async fn rollup_config(
            &self,
        ) -> base_proof_rpc::RpcResult<base_common_genesis::RollupConfig> {
            unimplemented!()
        }
        async fn sync_status(&self) -> base_proof_rpc::RpcResult<base_optimism_rpc::SyncStatus> {
            panic!("simulated recovery panic")
        }
        async fn output_at_block(
            &self,
            _: u64,
        ) -> base_proof_rpc::RpcResult<base_optimism_rpc::OutputAtBlock> {
            unimplemented!()
        }
        async fn fresh_output_at_block(
            &self,
            _: u64,
        ) -> base_proof_rpc::RpcResult<base_optimism_rpc::OutputAtBlock> {
            unimplemented!()
        }
    }

    #[test]
    fn test_readiness_state_transitions() {
        let readiness = ProposerReadiness::new();
        assert!(!readiness.is_ready());

        readiness.mark_running();
        assert!(readiness.is_ready());

        // 1 and 2 recovery failures stay ready; 3rd flips unready.
        readiness.record_recovery_failure();
        assert!(readiness.is_ready());
        readiness.record_recovery_failure();
        assert!(readiness.is_ready());
        readiness.record_recovery_failure();
        assert!(!readiness.is_ready());
        assert_eq!(readiness.state().consecutive_recovery_failures, 3);

        // Healthy tick restores readiness.
        readiness.record_recovery_success();
        assert!(readiness.is_ready());
        assert_eq!(readiness.state().consecutive_recovery_failures, 0);

        // Permanent halt overrides healthy recovery ticks until explicitly cleared.
        readiness.mark_halted();
        assert!(!readiness.is_ready());
        readiness.record_recovery_success();
        assert!(!readiness.is_ready());
        readiness.clear_halted();
        assert!(readiness.is_ready());

        // Admin stop flips unready immediately; healthy tick does not restore it.
        readiness.mark_stopped();
        assert!(!readiness.is_ready());
        readiness.record_recovery_success();
        assert!(!readiness.is_ready());
        readiness.mark_running();
        assert!(readiness.is_ready());

        // Shutdown flips unready permanently.
        readiness.mark_shutting_down();
        assert!(!readiness.is_ready());
        readiness.mark_running();
        assert!(!readiness.is_ready());
    }

    #[tokio::test]
    async fn test_admin_stop_sets_unready_immediately_and_waits_for_in_flight_submit() {
        let cancel = CancellationToken::new();
        let readiness = ProposerReadiness::new();
        let gated = Arc::new(GatedOutputProposer {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            completed: AtomicBool::new(false),
        });
        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let rollup = Arc::new(MockRollupClient {
            sync_status: test_sync_status(200, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        let anchor_registry: Arc<dyn base_proof_contracts::AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let factory: Arc<dyn base_proof_contracts::DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::default());
        let proof_requester: Arc<dyn base_prover_service_client::ProofRequesterProvider> =
            Arc::new(MockProofRequester::default());
        let verifier: Arc<dyn base_proof_contracts::AggregateVerifierClient> =
            Arc::new(MockAggregateVerifier::default());
        let config = DriverConfig { poll_interval: Duration::from_secs(60), ..Default::default() };
        let intervals = test_fixed_interval_resolver(100, 100);
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::<MockL1>::clone(&l1),
            l2,
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::clone(&intervals),
            config.proposer_address,
        );
        let proof_submitter = ProofSubmitter::new(
            Arc::clone(&gated) as Arc<dyn crate::OutputProposer>,
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::clone(&factory),
            verifier,
            Arc::clone(&intervals),
            &config,
        );
        let proof_recovery = Arc::new(ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: config.game_type,
                anchor_state_registry_address: config.anchor_state_registry_address,
                scan_concurrency: config.recovery_scan_concurrency,
            },
            Arc::<MockRollupClient>::clone(&rollup),
            anchor_registry,
            factory,
            Arc::clone(&intervals),
        ));
        let proof_collector = ProofCollector::new(
            Arc::clone(&proof_requester),
            Arc::clone(&rollup),
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        let pipeline = ProvingPipeline::new(
            config,
            proof_dispatcher,
            proof_recovery,
            proof_collector,
            readiness.clone(),
        );
        let handle = Arc::new(PipelineHandle::new(pipeline, cancel, readiness.clone()));

        handle.start_proposer().await.unwrap();
        assert!(readiness.is_ready());

        // Wait until an L1 submission is in flight.
        tokio::time::timeout(Duration::from_secs(2), gated.started.notified())
            .await
            .expect("submission should start");

        // Trigger admin_stopProposer concurrently.
        let stop_handle = Arc::clone(&handle);
        let stop_task = tokio::spawn(async move { stop_handle.stop_proposer().await });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        // /readyz must already be 503 while stop waits for the in-flight tx to settle.
        assert!(!readiness.is_ready(), "admin_stopProposer must flip /readyz to 503 immediately");
        assert!(!stop_task.is_finished(), "admin_stopProposer must wait for in-flight tx");
        assert!(!gated.completed.load(Ordering::SeqCst));

        // Release the in-flight tx and verify clean quiescence.
        gated.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), stop_task)
            .await
            .expect("stop_proposer should return once tx settles")
            .unwrap()
            .unwrap();
        assert!(gated.completed.load(Ordering::SeqCst));
        assert!(!handle.is_running());
        assert!(!readiness.is_ready());
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn test_admin_stop_sets_up_gauge_to_zero_and_start_restores_one() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let read_up = || {
            snapshotter.snapshot().into_vec().into_iter().find_map(|(ck, _, _, v)| {
                if ck.kind() == MetricKind::Gauge && ck.key().name() == "base_proposer.up" {
                    match v {
                        DebugValue::Gauge(val) => Some(val.into_inner()),
                        _ => None,
                    }
                } else {
                    None
                }
            })
        };

        ::metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let handle = test_pipeline_handle(CancellationToken::new());
                handle.start_proposer().await.unwrap();
                assert_eq!(read_up(), Some(1.0));
                handle.stop_proposer().await.unwrap();
                assert_eq!(read_up(), Some(0.0));
            });
        });
    }

    #[tokio::test]
    async fn test_pipeline_panic_cancels_global_token_and_marks_unready() {
        let cancel = CancellationToken::new();
        let readiness = ProposerReadiness::new();
        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let rollup = Arc::new(PanickingRollupClient);
        let anchor_registry: Arc<dyn base_proof_contracts::AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let factory: Arc<dyn base_proof_contracts::DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::default());
        let proof_requester: Arc<dyn base_prover_service_client::ProofRequesterProvider> =
            Arc::new(MockProofRequester::default());
        let verifier: Arc<dyn base_proof_contracts::AggregateVerifierClient> =
            Arc::new(MockAggregateVerifier::default());
        let config = DriverConfig { poll_interval: Duration::from_secs(60), ..Default::default() };
        let intervals = test_fixed_interval_resolver(100, 100);
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::<MockL1>::clone(&l1),
            l2,
            Arc::<PanickingRollupClient>::clone(&rollup),
            Arc::clone(&intervals),
            config.proposer_address,
        );
        let proof_submitter = ProofSubmitter::new(
            Arc::new(MockOutputProposer::default()),
            Arc::<PanickingRollupClient>::clone(&rollup),
            Arc::clone(&factory),
            verifier,
            Arc::clone(&intervals),
            &config,
        );
        let proof_recovery = Arc::new(ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: config.game_type,
                anchor_state_registry_address: config.anchor_state_registry_address,
                scan_concurrency: config.recovery_scan_concurrency,
            },
            Arc::<PanickingRollupClient>::clone(&rollup),
            anchor_registry,
            factory,
            Arc::clone(&intervals),
        ));
        let proof_collector = ProofCollector::new(
            Arc::clone(&proof_requester),
            Arc::clone(&rollup),
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        let pipeline = ProvingPipeline::new(
            config,
            proof_dispatcher,
            proof_recovery,
            proof_collector,
            readiness.clone(),
        );
        let handle = PipelineHandle::new(pipeline, cancel.clone(), readiness.clone());

        handle.start_proposer().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
            .await
            .expect("pipeline panic must cancel global token immediately");
        assert!(handle.has_panicked());
        assert!(!handle.is_running());
        assert!(!readiness.is_ready());
        let stop_err = handle.stop_proposer().await.unwrap_err();
        assert!(stop_err.contains("panicked"), "got: {stop_err}");
    }
}
