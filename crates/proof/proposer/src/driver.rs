//! Proposer driver types and lifecycle management.
//!
//! Contains configuration types ([`DriverConfig`], [`RecoveredState`]) shared
//! by the [`crate::ProvingPipeline`], and the [`PipelineHandle`] that wraps a
//! pipeline with start/stop/is-running semantics exposed through the
//! [`ProposerDriverControl`] trait for the admin JSON-RPC server.

use std::{
    sync::{
        Arc,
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
use tracing::{error, info};

use crate::pipeline::ProvingPipeline;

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
    /// Optional maximum duration for pre-send validation before L1 transaction
    /// submission. `None` disables the validation timeout. L1 transaction
    /// submission is bounded by the transaction manager's `tx_send_timeout`.
    pub submit_timeout: Option<Duration>,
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
            submit_timeout: None,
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

/// Trait for controlling the proposer at runtime.
///
/// This is the type-erased interface consumed by the admin JSON-RPC server.
/// [`PipelineHandle`] is the concrete implementation.
#[async_trait]
pub trait ProposerDriverControl: Send + Sync {
    /// Start the proving pipeline.
    async fn start_proposer(&self) -> Result<(), String>;
    /// Stop the proving pipeline and join its task, even if it already exited on its own.
    ///
    /// Cancels cooperatively and waits for any in-flight L1 transaction submission to finish
    /// (bounded by the transaction manager's `tx_send_timeout`, or unbounded when `tx_send_timeout`
    /// is `0s`). Process shutdown closes the transaction manager before calling this so exit is
    /// not blocked. Dropping the returned future while draining keeps the cancelled session tracked
    /// so a subsequent stop or shutdown call still joins the pipeline task.
    async fn stop_proposer(&self) -> Result<(), String>;
    /// Returns whether the proving pipeline is currently running.
    fn is_running(&self) -> bool;
}

/// Manages the lifecycle of a [`ProvingPipeline`], allowing it to be started
/// and stopped at runtime (e.g. via the admin RPC).
pub struct PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    pipeline: Arc<ProvingPipeline<R>>,
    /// Last started run, kept until joined even after it exits on its own.
    session: TokioMutex<Option<(CancellationToken, JoinHandle<()>)>>,
    global_cancel: CancellationToken,
    running: Arc<AtomicBool>,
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
    pub fn new(pipeline: ProvingPipeline<R>, global_cancel: CancellationToken) -> Self {
        Self {
            pipeline: Arc::new(pipeline),
            session: TokioMutex::new(None),
            global_cancel,
            running: Arc::new(AtomicBool::new(false)),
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

        if self.running.load(Ordering::Acquire) {
            return Err("proposer is already running".into());
        }

        // Drain any stale task from a self-terminated pipeline run so panics
        // are surfaced and the JoinHandle resources are properly reclaimed.
        // Keep the session in place until `task.await` completes so dropping
        // this future mid-await cannot detach the task.
        if let Some((_, task)) = session.as_mut() {
            let result = task.await;
            *session = None;
            if let Err(e) = result {
                error!(error = %e, "previous pipeline run panicked");
            }
        }

        self.running.store(true, Ordering::Release);

        let cancel = self.global_cancel.child_token();
        let pipeline = Arc::clone(&self.pipeline);

        let running = Arc::clone(&self.running);
        let run_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            pipeline.run(run_cancel).await;
            running.store(false, Ordering::Release);
        });

        *session = Some((cancel, handle));

        info!("proving pipeline started");
        Ok(())
    }

    async fn stop_proposer(&self) -> Result<(), String> {
        let mut session = self.session.lock().await;
        let Some((cancel, task)) = session.as_mut() else {
            return Err("proposer is not running".into());
        };

        // Keep `(cancel, task)` in `self.session` until `task.await` completes
        // (`JoinHandle` is `Unpin`) so an admin RPC caller disconnecting while an
        // in-flight L1 submission drains cannot detach the running task.
        cancel.cancel();
        let result = task.await;
        *session = None;
        if let Err(e) = result {
            error!(error = %e, "proving pipeline task panicked");
        }

        self.running.store(false, Ordering::Release);
        info!("proving pipeline stopped");
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use alloy_primitives::{Address, B256, U256};
    use async_trait::async_trait;
    use base_proof_primitives::{ProofRequest, Proposal};
    use base_prover_service_client::ProofRequesterProvider;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        OutputProposer, ProofCollector, ProofDispatcher, ProofRecovery, ProofRecoveryConfig,
        ProofSubmitter, ProposerError, ProposerProofAdapter,
        test_utils::{
            MockAggregateVerifier, MockAnchorStateRegistry, MockDisputeGameFactory, MockL1, MockL2,
            MockOutputProposer, MockProofRequester, MockRollupClient, test_anchor_root,
            test_fixed_interval_resolver, test_proof_request, test_sync_status,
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
            submit_timeout: Some(std::time::Duration::from_secs(60)),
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
        let pipeline =
            ProvingPipeline::new(config, proof_dispatcher, proof_recovery, proof_collector);
        PipelineHandle::new(pipeline, global_cancel)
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

    #[derive(Debug)]
    struct GatedOutputProposer {
        started: Arc<Notify>,
        release: Arc<Notify>,
        completed: Arc<AtomicBool>,
    }

    #[async_trait]
    impl OutputProposer for GatedOutputProposer {
        async fn propose_output(
            &self,
            _proposal: &Proposal,
            _parent_address: Address,
            _intermediate_roots: &[B256],
            _init_bond: U256,
        ) -> Result<(), ProposerError> {
            self.started.notify_one();
            self.release.notified().await;
            self.completed.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn verify_proposal_proof(
            &self,
            _game_address: Address,
            _proposal: &Proposal,
        ) -> Result<(), ProposerError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn stop_proposer_drop_during_in_flight_submission_does_not_detach_pipeline() {
        let target_block = 100u64;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let game_address = Address::repeat_byte(0x42);

        let requester = Arc::new(MockProofRequester::default());
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("setup dispatch should succeed");

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let completed = Arc::new(AtomicBool::new(false));
        let output_proposer: Arc<dyn OutputProposer> = Arc::new(GatedOutputProposer {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            completed: Arc::clone(&completed),
        });

        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let rollup = Arc::new(MockRollupClient {
            sync_status: test_sync_status(target_block, B256::ZERO),
            output_roots: HashMap::from([(target_block, claimed_root)]),
            max_safe_block: None,
        });
        let anchor_registry: Arc<dyn base_proof_contracts::AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let recovery_factory: Arc<dyn base_proof_contracts::DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::default());
        let submit_factory: Arc<dyn base_proof_contracts::DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::with_uuid_game_responses([
                Address::ZERO,
                game_address,
            ]));
        let verifier: Arc<dyn base_proof_contracts::AggregateVerifierClient> =
            Arc::new(MockAggregateVerifier::default());
        let config =
            DriverConfig { poll_interval: Duration::from_millis(10), ..Default::default() };
        let intervals = test_fixed_interval_resolver(100, 100);
        let proof_requester: Arc<dyn ProofRequesterProvider> = requester;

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
            submit_factory,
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
            recovery_factory,
            Arc::clone(&intervals),
        ));
        let proof_collector = ProofCollector::new(
            proof_requester,
            Arc::clone(&rollup),
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        let pipeline =
            ProvingPipeline::new(config, proof_dispatcher, proof_recovery, proof_collector);
        let handle = Arc::new(PipelineHandle::new(pipeline, CancellationToken::new()));

        handle.start_proposer().await.expect("initial start should succeed");
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("pipeline should reach propose_output");

        // Simulate an admin HTTP client timing out and dropping stop_proposer mid-drain.
        let dropped_stop =
            tokio::time::timeout(Duration::from_millis(50), handle.stop_proposer()).await;
        assert!(
            dropped_stop.is_err(),
            "stop_proposer should remain pending while the in-flight L1 submission drains"
        );
        assert!(handle.is_running(), "pipeline should still report running while draining");
        assert!(
            handle.start_proposer().await.unwrap_err().contains("already running"),
            "start_proposer must reject starting a second session while draining"
        );

        // A subsequent stop_proposer (retry or SIGTERM shutdown) must still own and join the task.
        let retry_handle = Arc::clone(&handle);
        let retry_stop = tokio::spawn(async move { retry_handle.stop_proposer().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !retry_stop.is_finished(),
            "retried stop_proposer must wait for the in-flight submission instead of returning not running"
        );

        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), retry_stop)
            .await
            .expect("retried stop_proposer should finish once the in-flight send completes")
            .expect("retry_stop task should not panic")
            .expect("retried stop_proposer should join the still-tracked pipeline task");
        assert!(completed.load(Ordering::SeqCst), "in-flight L1 submission must complete");
        assert!(!handle.is_running(), "pipeline must report stopped after join");
        assert!(
            handle.stop_proposer().await.unwrap_err().contains("not running"),
            "session should be cleared once joined"
        );
    }
}
