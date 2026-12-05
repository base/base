//! Proposer driver types and lifecycle management.
//!
//! Contains configuration and coordination types ([`DriverConfig`], [`RecoveredState`],
//! [`BlockWatermark`]) shared by the [`crate::ProvingPipeline`], and the [`PipelineHandle`]
//! that wraps a pipeline with start/stop/is-running semantics exposed through the
//! [`ProposerDriverControl`] trait for the admin JSON-RPC server.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use alloy_primitives::{Address, B256};
use async_trait::async_trait;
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
    /// Optional maximum duration for a single inline submit (validation + L1
    /// transaction). `None` disables the outer pipeline timeout.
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

/// Monotonic atomic watermark for L2 block numbers.
///
/// Internally encodes `block + 1` in an [`AtomicU64`] so block `0` is distinct
/// from the unset state (`0`).
#[derive(Debug, Default)]
pub struct BlockWatermark(AtomicU64);

impl BlockWatermark {
    /// Creates an unset [`BlockWatermark`].
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Advances the watermark to `block` if it is strictly higher than the
    /// current value (or if unset). Returns `true` if the watermark advanced.
    pub fn advance(&self, block: u64) -> bool {
        let encoded = block.saturating_add(1);
        encoded > self.0.fetch_max(encoded, Ordering::AcqRel)
    }

    /// Returns the highest recorded block number, or `None` if unset.
    pub fn get(&self) -> Option<u64> {
        self.0.load(Ordering::Acquire).checked_sub(1)
    }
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
    async fn stop_proposer(&self) -> Result<(), String>;
    /// Returns whether the proving pipeline is currently running.
    fn is_running(&self) -> bool;
}

/// Manages the lifecycle of a [`ProvingPipeline`], allowing it to be started
/// and stopped at runtime (e.g. via the admin RPC).
pub struct PipelineHandle {
    pipeline: Arc<ProvingPipeline>,
    /// Last started run, kept until joined even after it exits on its own.
    session: TokioMutex<Option<(CancellationToken, JoinHandle<()>)>>,
    global_cancel: CancellationToken,
    running: Arc<AtomicBool>,
}

impl std::fmt::Debug for PipelineHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineHandle")
            .field("running", &self.running.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl PipelineHandle {
    /// Creates a new [`PipelineHandle`] wrapping the given proving pipeline.
    pub fn new(pipeline: ProvingPipeline, global_cancel: CancellationToken) -> Self {
        Self {
            pipeline: Arc::new(pipeline),
            session: TokioMutex::new(None),
            global_cancel,
            running: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl ProposerDriverControl for PipelineHandle {
    async fn start_proposer(&self) -> Result<(), String> {
        let mut session = self.session.lock().await;

        if self.running.load(Ordering::Acquire) {
            return Err("proposer is already running".into());
        }

        // Drain any stale task from a self-terminated pipeline run so panics
        // are surfaced and the JoinHandle resources are properly reclaimed.
        if let Some((_, task)) = session.take()
            && let Err(e) = task.await
        {
            error!(error = %e, "previous pipeline run panicked");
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
        let Some((cancel, task)) = session.take() else {
            return Err("proposer is not running".into());
        };

        cancel.cancel();
        if let Err(e) = task.await {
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

    fn test_pipeline_handle(global_cancel: CancellationToken) -> PipelineHandle {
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
            rollup,
            proof_submitter,
            intervals,
            config.submit_timeout,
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

    #[test]
    fn block_watermark_distinguishes_unset_from_block_zero_and_is_monotonic() {
        let watermark = BlockWatermark::new();
        assert_eq!(watermark.get(), None);

        assert!(watermark.advance(0));
        assert_eq!(watermark.get(), Some(0));
        assert!(!watermark.advance(0));

        assert!(watermark.advance(100));
        assert_eq!(watermark.get(), Some(100));
        assert!(!watermark.advance(50));
        assert!(!watermark.advance(100));
        assert_eq!(watermark.get(), Some(100));
    }
}
