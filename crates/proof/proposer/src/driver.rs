//! Proposer driver types and lifecycle management.
//!
//! Contains configuration types ([`DriverConfig`], [`RecoveredState`]) shared
//! by the [`crate::ProvingPipeline`], and the [`PipelineHandle`] that wraps a
//! pipeline with start/stop/is-running semantics exposed through the
//! [`ProposerDriverControl`] trait for the admin JSON-RPC server.

use std::{
    num::NonZeroUsize,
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
    pub recovery_scan_concurrency: NonZeroUsize,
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
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(12),
            recovery_scan_concurrency: Self::DEFAULT_RECOVERY_SCAN_CONCURRENCY,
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
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ProposerDriverControl: Send + Sync {
    /// Start the proving pipeline.
    async fn start_proposer(&self) -> Result<(), String>;
    /// Stop the proving pipeline and join its task, even if it already exited on its own.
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
    panicked: Arc<AtomicBool>,
}

impl<R> std::fmt::Debug for PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineHandle")
            .field("running", &self.running.load(Ordering::Relaxed))
            .field("panicked", &self.panicked.load(Ordering::Relaxed))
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
            panicked: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns a shared flag set to `true` if a pipeline task panics.
    pub fn panic_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.panicked)
    }
}

#[async_trait]
impl<R> ProposerDriverControl for PipelineHandle<R>
where
    R: RollupProvider + 'static,
{
    async fn start_proposer(&self) -> Result<(), String> {
        let mut session = self.session.lock().await;

        if self.panicked.load(Ordering::Acquire) {
            return Err("proving pipeline task panicked; service is shutting down".into());
        }

        if self.running.load(Ordering::Acquire) {
            return Err("proposer is already running".into());
        }

        // Drain any stale task from a self-terminated pipeline run so panics
        // are surfaced and the JoinHandle resources are properly reclaimed.
        if let Some((_, task)) = session.take()
            && let Err(e) = task.await
        {
            self.panicked.store(true, Ordering::Release);
            error!(error = %e, "previous pipeline run panicked");
            return Err(format!("proving pipeline task panicked: {e}"));
        }

        self.running.store(true, Ordering::Release);

        let cancel = self.global_cancel.child_token();
        let pipeline = Arc::clone(&self.pipeline);

        let running = Arc::clone(&self.running);
        let global_cancel = self.global_cancel.clone();
        let run_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            // If `pipeline.run` unwinds, dropping `panic_guard` cancels the service-wide
            // token immediately so `ProposerService` drains and exits with an error.
            let panic_guard = global_cancel.drop_guard();
            pipeline.run(run_cancel).await;
            panic_guard.disarm();
            running.store(false, Ordering::Release);
        });

        *session = Some((cancel, handle));

        info!("proving pipeline started");
        Ok(())
    }

    async fn stop_proposer(&self) -> Result<(), String> {
        let mut session = self.session.lock().await;
        let Some((cancel, task)) = session.take() else {
            if self.panicked.load(Ordering::Acquire) {
                return Err("proving pipeline task panicked".into());
            }
            return Err("proposer is not running".into());
        };

        cancel.cancel();
        let result = task.await;
        self.running.store(false, Ordering::Release);
        if let Err(e) = result {
            self.panicked.store(true, Ordering::Release);
            error!(error = %e, "proving pipeline task panicked");
            return Err(format!("proving pipeline task panicked: {e}"));
        }

        info!("proving pipeline stopped");
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc, time::Duration};

    use alloy_primitives::B256;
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
            Arc::new(MockAggregateVerifier::default().client());
        let output_proposer: Arc<dyn crate::OutputProposer> =
            Arc::new(MockOutputProposer::default());
        let config =
            DriverConfig { poll_interval: Duration::from_secs(3600), ..Default::default() };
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

    #[tokio::test]
    async fn test_pipeline_handle_panic_cancels_global_token_and_blocks_restart() {
        #[derive(Debug)]
        struct PanickingRollup;

        #[async_trait]
        impl RollupProvider for PanickingRollup {
            async fn sync_status(
                &self,
            ) -> base_proof_rpc::RpcResult<base_optimism_rpc::SyncStatus> {
                panic!("simulated rollup panic");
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

        let cancel = CancellationToken::new();
        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let rollup = Arc::new(PanickingRollup);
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
            Arc::new(MockAggregateVerifier::default().client());
        let output_proposer: Arc<dyn crate::OutputProposer> =
            Arc::new(MockOutputProposer::default());
        let config = DriverConfig { poll_interval: Duration::from_secs(60), ..Default::default() };
        let intervals = test_fixed_interval_resolver(512, 512);

        let pipeline = ProvingPipeline::new(
            config.clone(),
            ProofDispatcher::new(
                Arc::clone(&proof_requester),
                Arc::<MockL1>::clone(&l1),
                l2,
                Arc::<PanickingRollup>::clone(&rollup),
                Arc::clone(&intervals),
                config.proposer_address,
            ),
            Arc::new(ProofRecovery::new(
                ProofRecoveryConfig {
                    game_type: config.game_type,
                    anchor_state_registry_address: config.anchor_state_registry_address,
                    scan_concurrency: config.recovery_scan_concurrency,
                },
                Arc::<PanickingRollup>::clone(&rollup),
                anchor_registry,
                Arc::clone(&factory),
                Arc::clone(&intervals),
            )),
            ProofCollector::new(
                proof_requester,
                Arc::clone(&rollup),
                ProofSubmitter::new(
                    output_proposer,
                    rollup,
                    factory,
                    verifier,
                    Arc::clone(&intervals),
                    &config,
                ),
                intervals,
                config.proposer_address,
            ),
        );
        let handle = PipelineHandle::new(pipeline, cancel.clone());
        let panic_flag = handle.panic_flag();

        handle.start_proposer().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
            .await
            .expect("pipeline panic must cancel global shutdown token");

        let stop_err = handle.stop_proposer().await.expect_err("stop must surface panic error");
        assert!(stop_err.contains("panicked"), "unexpected error: {stop_err}");
        assert!(panic_flag.load(Ordering::Acquire));
        assert!(!handle.is_running());

        let restart_err =
            handle.start_proposer().await.expect_err("cannot restart after pipeline panic");
        assert!(restart_err.contains("panicked"), "unexpected error: {restart_err}");
    }
}
