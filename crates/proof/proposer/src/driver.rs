//! Proposer driver types and lifecycle management.
//!
//! Contains configuration types ([`DriverConfig`], [`RecoveredState`]) shared
//! by the [`crate::ProvingPipeline`], and the [`PipelineHandle`] that wraps a
//! pipeline with start/stop/is-running semantics exposed through the
//! [`ProposerDriverControl`] trait for the admin JSON-RPC server.

use std::{
    num::NonZeroUsize,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use alloy_primitives::{Address, B256};
use async_trait::async_trait;
use base_proof_rpc::RollupProvider;
use eyre::Result;
use futures::FutureExt;
use thiserror::Error;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::pipeline::{PipelinePanic, ProvingPipeline};

// ---------------------------------------------------------------------------
// Core types
// ---------------------------------------------------------------------------

/// Driver configuration.
#[derive(Debug, Clone)]
pub struct DriverConfig {
    /// Polling interval for new blocks.
    pub poll_interval: Duration,
    /// Maximum number of concurrent RPC calls during the recovery scan.
    pub recovery_scan_concurrency: NonZeroUsize,
    /// Maximum number of proof ranges dispatched ahead of the confirmed tip.
    pub max_in_flight_proofs: NonZeroUsize,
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

impl DriverConfig {
    /// Default maximum number of concurrent RPC calls during the recovery scan.
    pub const DEFAULT_RECOVERY_SCAN_CONCURRENCY: NonZeroUsize = NonZeroUsize::new(8).unwrap();
    /// Default maximum number of proof ranges dispatched ahead of the confirmed tip.
    ///
    /// Keeps enough work queued to saturate prover workers during normal operation and
    /// brief catchup without flooding `prover-service` or pinning stale `l1_head` values
    /// far ahead of submission during an L1 stall or deep backlog.
    pub const DEFAULT_MAX_IN_FLIGHT_PROOFS: NonZeroUsize = NonZeroUsize::new(8).unwrap();
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(12),
            recovery_scan_concurrency: Self::DEFAULT_RECOVERY_SCAN_CONCURRENCY,
            max_in_flight_proofs: Self::DEFAULT_MAX_IN_FLIGHT_PROOFS,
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
// Lifecycle management
// ---------------------------------------------------------------------------

/// Errors returned by [`ProposerDriverControl`] lifecycle operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DriverControlError {
    /// The proposer is shutting down and cannot start new pipeline sessions.
    #[error("proposer is shutting down")]
    ShuttingDown,
    /// The proving pipeline is already running.
    #[error("proposer is already running")]
    AlreadyRunning,
    /// The proving pipeline is currently draining a stop request.
    #[error("proposer is stopping")]
    Stopping,
    /// The proving pipeline is not currently running.
    #[error("proposer is not running")]
    NotRunning,
    /// The proving pipeline terminated due to an uncaught panic.
    #[error("proving pipeline failed: {0}")]
    Panicked(#[from] PipelinePanic),
}

/// Trait for controlling the proposer at runtime.
///
/// This is the type-erased interface consumed by [`crate::ProposerService`] and the admin JSON-RPC server.
/// [`PipelineHandle`] is the concrete implementation.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ProposerDriverControl: Send + Sync {
    /// Start the proving pipeline.
    async fn start_proposer(&self) -> Result<(), DriverControlError>;
    /// Stop the proving pipeline and join its task, even if it already exited on its own.
    async fn stop_proposer(&self) -> Result<(), DriverControlError>;
    /// Returns whether the proving pipeline is currently running.
    fn is_running(&self) -> bool;
}

/// Tracks an active or unjoined proving pipeline task inside [`PipelineHandle`].
#[derive(Debug)]
pub struct PipelineSession {
    id: u64,
    cancel: CancellationToken,
    done: CancellationToken,
    stopping: bool,
    task: JoinHandle<()>,
}

/// Manages the lifecycle of a [`ProvingPipeline`], allowing it to be started
/// and stopped at runtime (e.g. via the admin RPC).
pub struct PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    pipeline: Arc<ProvingPipeline<R>>,
    /// Next session ID and active or unjoined run; locked only for brief state transitions, never across `.await`.
    session: Mutex<(u64, Option<PipelineSession>)>,
    global_cancel: CancellationToken,
    /// First uncaught panic recorded from a pipeline task, if any.
    panic_reason: Arc<OnceLock<PipelinePanic>>,
}

impl<R> std::fmt::Debug for PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineHandle")
            .field("running", &self.is_running())
            .field("panicked", &self.panic_reason.get().is_some())
            .finish_non_exhaustive()
    }
}

impl<R> PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    /// Creates a new [`PipelineHandle`] wrapping the given proving pipeline.
    pub fn new(pipeline: ProvingPipeline<R>, global_cancel: CancellationToken) -> Self {
        Self {
            pipeline: Arc::new(pipeline),
            session: Mutex::new((1, None)),
            global_cancel,
            panic_reason: Arc::new(OnceLock::new()),
        }
    }

    fn record_panic(
        panic_reason: &OnceLock<PipelinePanic>,
        global_cancel: &CancellationToken,
        panic: PipelinePanic,
    ) {
        let _ = panic_reason.set(panic);
        global_cancel.cancel();
    }

    async fn join_task(task: JoinHandle<()>) {
        if let Err(err) = task.await {
            error!(error = %err, "Proving pipeline task exited abnormally");
        }
    }
}

#[async_trait]
impl<R> ProposerDriverControl for PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    async fn start_proposer(&self) -> Result<(), DriverControlError> {
        let stale_task = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(panic) = self.panic_reason.get() {
                return Err(DriverControlError::Panicked(panic.clone()));
            }
            if self.global_cancel.is_cancelled() {
                return Err(DriverControlError::ShuttingDown);
            }
            if let Some(session) = guard.1.as_ref()
                && !session.done.is_cancelled()
            {
                if session.stopping {
                    return Err(DriverControlError::Stopping);
                }
                return Err(DriverControlError::AlreadyRunning);
            }

            let stale_task = guard.1.take().map(|session| session.task);

            let id = guard.0;
            guard.0 += 1;
            let cancel = self.global_cancel.child_token();
            let done = CancellationToken::new();
            let pipeline = Arc::clone(&self.pipeline);
            let run_cancel = cancel.clone();
            let global_cancel = self.global_cancel.clone();
            let panic_reason = Arc::clone(&self.panic_reason);
            let done_guard = done.clone().drop_guard();
            let handle = tokio::spawn(async move {
                let _done_guard = done_guard;
                match AssertUnwindSafe(pipeline.run(run_cancel, global_cancel.clone()))
                    .catch_unwind()
                    .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(panic)) => Self::record_panic(&panic_reason, &global_cancel, panic),
                    Err(payload) => {
                        let panic =
                            PipelinePanic::from_payload("proving pipeline", payload.as_ref());
                        error!(panic = %panic.message, "Proving pipeline task panicked");
                        Self::record_panic(&panic_reason, &global_cancel, panic);
                    }
                }
            });

            guard.1 = Some(PipelineSession { id, cancel, done, stopping: false, task: handle });
            stale_task
        };

        // Reclaim any stale task handle from a self-terminated pipeline run.
        if let Some(task) = stale_task {
            Self::join_task(task).await;
        }

        info!("proving pipeline started");
        Ok(())
    }

    async fn stop_proposer(&self) -> Result<(), DriverControlError> {
        let (session_id, done) = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            let Some(session) = guard.1.as_mut() else {
                if let Some(panic) = self.panic_reason.get() {
                    return Err(DriverControlError::Panicked(panic.clone()));
                }
                return Err(DriverControlError::NotRunning);
            };
            let first_stop = !session.stopping;
            session.stopping = true;
            session.cancel.cancel();
            if first_stop && !session.done.is_cancelled() {
                info!("stopping proving pipeline, waiting for in-flight work to settle");
            }
            (session.id, session.done.clone())
        };

        done.cancelled().await;

        let task = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(guard.1.as_ref(), Some(session) if session.id == session_id) {
                guard.1.take().map(|session| session.task)
            } else {
                None
            }
        };
        if let Some(task) = task {
            Self::join_task(task).await;
            if self.panic_reason.get().is_none() {
                info!("proving pipeline stopped");
            }
        }
        if let Some(panic) = self.panic_reason.get() {
            return Err(DriverControlError::Panicked(panic.clone()));
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        guard.1.as_ref().is_some_and(|session| !session.done.is_cancelled())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, atomic::Ordering},
        time::Duration,
    };

    use alloy_primitives::B256;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        ProofCollector, ProofDispatcher, ProofRecovery, ProofRecoveryConfig, ProofSubmitter,
        test_utils::{
            BlockingOutputProposer, MockAggregateVerifier, MockAnchorStateRegistry,
            MockDisputeGameFactory, MockL1, MockL2, MockOutputProposer, MockProofRequester,
            MockRollupClient, PanicOnDemandRollup, test_anchor_root, test_fixed_interval_resolver,
            test_proof_request, test_sync_status,
        },
    };

    fn build_pipeline_handle<R: RollupProvider + 'static>(
        global_cancel: CancellationToken,
        rollup: Arc<R>,
        output_proposer: Arc<dyn crate::OutputProposer>,
        proof_requester: Arc<dyn base_prover_service_client::ProofRequesterProvider>,
        poll_interval: Duration,
        block_interval: u64,
    ) -> PipelineHandle<R> {
        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let anchor_registry: Arc<dyn base_proof_contracts::AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let factory: Arc<dyn base_proof_contracts::DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::default());
        let verifier: Arc<dyn base_proof_contracts::AggregateVerifierClient> =
            Arc::new(MockAggregateVerifier::default().client());
        let config = DriverConfig { poll_interval, ..Default::default() };
        let intervals = test_fixed_interval_resolver(block_interval, block_interval);

        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::<MockL1>::clone(&l1),
            l2,
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
            Arc::clone(&intervals),
            &config,
        );
        let proof_submitter = ProofSubmitter::new(
            output_proposer,
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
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
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
            anchor_registry,
            factory,
            Arc::clone(&intervals),
        ));
        let proof_collector = ProofCollector::new(
            proof_requester,
            rollup,
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        let pipeline =
            ProvingPipeline::new(config, proof_dispatcher, proof_recovery, proof_collector);
        PipelineHandle::new(pipeline, global_cancel)
    }

    fn default_mock_rollup() -> Arc<MockRollupClient> {
        Arc::new(MockRollupClient {
            sync_status: test_sync_status(200, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        })
    }

    fn test_pipeline_handle(global_cancel: CancellationToken) -> PipelineHandle<MockRollupClient> {
        build_pipeline_handle(
            global_cancel,
            default_mock_rollup(),
            Arc::new(MockOutputProposer::default()),
            Arc::new(MockProofRequester::default()),
            Duration::from_secs(3600),
            512,
        )
    }

    async fn blocking_pipeline_handle()
    -> (Arc<PipelineHandle<MockRollupClient>>, Arc<BlockingOutputProposer>) {
        let target_block = 100;
        let proof_requester = Arc::new(MockProofRequester::default());
        let proof_request = base_proof_primitives::ProofRequest {
            claimed_l2_output_root: B256::repeat_byte(target_block as u8),
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        base_prover_service_client::ProofRequesterProvider::prove_block_range(
            proof_requester.as_ref(),
            crate::ProposerProofAdapter::tee_prove_block_range_request(proof_request),
        )
        .await
        .expect("test setup should dispatch root session");

        let proposer = Arc::new(BlockingOutputProposer::default());
        let handle = Arc::new(build_pipeline_handle(
            CancellationToken::new(),
            default_mock_rollup(),
            Arc::clone(&proposer) as Arc<dyn crate::OutputProposer>,
            proof_requester,
            Duration::from_millis(20),
            target_block,
        ));
        (handle, proposer)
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
        assert_eq!(handle.start_proposer().await, Err(DriverControlError::AlreadyRunning));
        handle.stop_proposer().await.unwrap();
    }

    #[tokio::test]
    async fn test_pipeline_handle_stop_when_not_running() {
        let cancel = CancellationToken::new();
        let handle = test_pipeline_handle(cancel);

        assert_eq!(handle.stop_proposer().await, Err(DriverControlError::NotRunning));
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
        assert_eq!(handle.stop_proposer().await, Err(DriverControlError::NotRunning));
    }

    #[tokio::test(start_paused = true)]
    async fn test_pipeline_handle_stop_proposer_is_cancel_safe() {
        let (handle, proposer) = blocking_pipeline_handle().await;

        let entered = proposer.entered.notified();
        handle.start_proposer().await.unwrap();
        entered.await;

        // Dropping the first stop_proposer call (e.g. HTTP client timeout) must keep the
        // session handle intact so a subsequent stop_proposer still joins the task.
        let timed_out =
            tokio::time::timeout(Duration::from_millis(30), handle.stop_proposer()).await;
        assert!(timed_out.is_err(), "stop_proposer must wait for in-flight tx");
        assert!(handle.is_running());
        assert_eq!(proposer.completed.load(Ordering::SeqCst), 0);

        let retry_stop = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { handle.stop_proposer().await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!retry_stop.is_finished(), "retried stop_proposer must still wait for the task");

        // Concurrent start_proposer must fail fast instead of blocking behind the drain.
        let start_err = tokio::time::timeout(Duration::from_millis(50), handle.start_proposer())
            .await
            .expect("start_proposer must not block while stopping")
            .expect_err("start_proposer must reject while stopping");
        assert_eq!(start_err, DriverControlError::Stopping);

        proposer.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), retry_stop)
            .await
            .expect("retried stop_proposer should finish once tx settles")
            .expect("stop task should not panic")
            .expect("retried stop_proposer should succeed");

        assert!(!handle.is_running());
        assert_eq!(proposer.started.load(Ordering::SeqCst), 1);
        assert_eq!(proposer.completed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_pipeline_handle_start_proposer_recovers_after_dropped_stop() {
        let (handle, proposer) = blocking_pipeline_handle().await;

        let entered = proposer.entered.notified();
        handle.start_proposer().await.unwrap();
        entered.await;

        assert!(
            tokio::time::timeout(Duration::from_millis(30), handle.stop_proposer()).await.is_err()
        );
        assert_eq!(handle.start_proposer().await, Err(DriverControlError::Stopping));

        // Once the in-flight tx finishes on its own, start_proposer must be able to drain
        // the finished task and start a new run without requiring another stop_proposer.
        proposer.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while handle.is_running() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("pipeline should finish after in-flight tx settles");

        let second_entered = proposer.entered.notified();
        handle.start_proposer().await.expect("start_proposer should succeed after drain finishes");
        second_entered.await;

        proposer.release.notify_one();
        handle.stop_proposer().await.unwrap();
        assert_eq!(proposer.completed.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_pipeline_handle_start_proposer_rejects_after_global_cancel() {
        let cancel = CancellationToken::new();
        let handle = test_pipeline_handle(cancel.clone());
        cancel.cancel();

        let err = handle
            .start_proposer()
            .await
            .expect_err("start_proposer must reject once shutdown has begun");
        assert_eq!(err, DriverControlError::ShuttingDown);
        assert!(!handle.is_running());
    }

    #[tokio::test(start_paused = true)]
    async fn test_pipeline_handle_concurrent_stop_proposer_shares_drain() {
        let (handle, proposer) = blocking_pipeline_handle().await;

        let entered = proposer.entered.notified();
        handle.start_proposer().await.unwrap();
        entered.await;

        let stop_one = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { handle.stop_proposer().await }
        });
        let stop_two = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { handle.stop_proposer().await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!stop_one.is_finished(), "first stop_proposer must wait for in-flight tx");
        assert!(!stop_two.is_finished(), "second stop_proposer must share the same drain");

        assert_eq!(handle.start_proposer().await, Err(DriverControlError::Stopping));

        proposer.release.notify_one();
        let (res_one, res_two) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(stop_one, stop_two)
        })
        .await
        .expect("both concurrent stop_proposer calls should finish once tx settles");
        res_one.expect("first stop task should not panic").expect("first stop should succeed");
        res_two.expect("second stop task should not panic").expect("second stop should succeed");

        assert!(!handle.is_running());
        assert_eq!(handle.stop_proposer().await, Err(DriverControlError::NotRunning));
    }

    #[tokio::test]
    async fn test_pipeline_handle_panic_cancels_global_token_and_blocks_restart() {
        let cancel = CancellationToken::new();
        let handle = build_pipeline_handle(
            cancel.clone(),
            Arc::new(PanicOnDemandRollup::always("simulated rollup panic")),
            Arc::new(MockOutputProposer::default()),
            Arc::new(MockProofRequester::default()),
            Duration::from_secs(60),
            512,
        );

        handle.start_proposer().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
            .await
            .expect("pipeline panic must cancel global shutdown token");

        let expected_panic = DriverControlError::Panicked(PipelinePanic {
            source_name: "recovery loop",
            message: "simulated rollup panic".into(),
        });
        let stop_err = handle.stop_proposer().await.expect_err("stop must surface panic error");
        assert_eq!(stop_err, expected_panic);
        assert!(!handle.is_running());

        // Subsequent stop calls also surface the panic rather than reporting NotRunning.
        let second_stop_err =
            handle.stop_proposer().await.expect_err("repeat stop must still surface panic");
        assert_eq!(second_stop_err, expected_panic);

        let restart_err =
            handle.start_proposer().await.expect_err("cannot restart after pipeline panic");
        assert_eq!(restart_err, expected_panic);
    }

    #[tokio::test(start_paused = true)]
    async fn test_pipeline_handle_concurrent_stop_surfaces_panic_to_all_callers() {
        let target_block = 100;
        let proof_requester = Arc::new(MockProofRequester::default());
        let proof_request = base_proof_primitives::ProofRequest {
            claimed_l2_output_root: B256::repeat_byte(target_block as u8),
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        base_prover_service_client::ProofRequesterProvider::prove_block_range(
            proof_requester.as_ref(),
            crate::ProposerProofAdapter::tee_prove_block_range_request(proof_request),
        )
        .await
        .expect("test setup should dispatch root session");

        let cancel = CancellationToken::new();
        let rollup = Arc::new(PanicOnDemandRollup::toggleable(
            MockRollupClient {
                sync_status: test_sync_status(200, B256::ZERO),
                output_roots: HashMap::new(),
                max_safe_block: None,
            },
            "simulated mid-flight rollup panic",
        ));
        let proposer = Arc::new(BlockingOutputProposer::default());
        let handle = Arc::new(build_pipeline_handle(
            cancel.clone(),
            Arc::clone(&rollup),
            Arc::clone(&proposer) as Arc<dyn crate::OutputProposer>,
            proof_requester,
            Duration::from_millis(20),
            target_block,
        ));

        let entered = proposer.entered.notified();
        handle.start_proposer().await.unwrap();
        entered.await;

        rollup.should_panic.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
            .await
            .expect("recovery panic must cancel global token while tx is in flight");
        assert!(handle.is_running(), "pipeline should remain running while in-flight tx drains");

        let stop_one = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { handle.stop_proposer().await }
        });
        let stop_two = tokio::spawn({
            let handle = Arc::clone(&handle);
            async move { handle.stop_proposer().await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!stop_one.is_finished());
        assert!(!stop_two.is_finished());

        proposer.release.notify_one();
        let (res_one, res_two) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(stop_one, stop_two)
        })
        .await
        .expect("both concurrent stops should finish once tx drains");
        let err_one = res_one
            .expect("first stop task should not panic")
            .expect_err("first stop must return panic error");
        let err_two = res_two
            .expect("second stop task should not panic")
            .expect_err("second stop must also return panic error");

        let expected_panic = DriverControlError::Panicked(PipelinePanic {
            source_name: "recovery loop",
            message: "simulated mid-flight rollup panic".into(),
        });
        assert_eq!(err_one, expected_panic);
        assert_eq!(err_two, expected_panic);
        assert!(!handle.is_running());
        assert_eq!(proposer.completed.load(Ordering::SeqCst), 1);
    }
}
