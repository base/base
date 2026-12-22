//! Proving pipeline for the proposer.

use std::{
    any::Any,
    future::Future,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use base_optimism_rpc::SyncStatus;
use base_proof_rpc::RollupProvider;
use futures::FutureExt;
use thiserror::Error;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::{
    Metrics,
    driver::{DriverConfig, ProposerReadiness, RecoveredState},
    output_proposer::ProposalOutcome,
    proof_collector::{CollectorOutcome, ProofCollector},
    proof_dispatcher::{DispatcherCursor, ProofDispatcher},
    proof_recovery::{ProofRecovery, ProofRecoveryCache},
};

/// Consecutive recovery polls disagreeing with the collector's in-memory
/// cursor before restarting the session from onchain state.
///
/// Tolerates brief L1 RPC read lag after local submissions while ensuring L1
/// reorgs and same-depth parent swaps recover cleanly without leaving the
/// dispatcher and collector in split-brain state.
const MAX_UNCONFIRMED_SNAPSHOTS: u64 = 3;

/// A single recovery poll snapshot broadcast from the recovery loop to the
/// dispatcher and collector loops.
#[derive(Debug, Clone)]
pub struct RecoverySnapshot {
    /// Monotonic per-session sequence number incremented on each published poll.
    pub seq: u64,
    /// Latest recovered onchain state.
    pub recovered: RecoveredState,
    /// Rollup sync status fetched for this poll.
    pub sync_status: SyncStatus,
}

/// Details of an uncaught panic that terminated the proving pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{source_name} panicked: {message}")]
pub struct PipelinePanic {
    /// Component or loop where the panic occurred (e.g. `"recovery loop"` or `"proving pipeline"`).
    pub source_name: &'static str,
    /// Human-readable message extracted from the panic payload.
    pub message: String,
}

impl PipelinePanic {
    /// Builds a [`PipelinePanic`] from a caught unwind payload.
    pub fn from_payload(source_name: &'static str, payload: &(dyn Any + Send)) -> Self {
        let message = payload
            .downcast_ref::<&'static str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("unknown panic payload")
            .to_owned();
        Self { source_name, message }
    }
}

/// The proving pipeline.
///
/// Runs a single recovery coordinator together with concurrent dispatcher and
/// collector tasks per [`Self::run`] session. The collector chains ready proofs
/// internally and restarts the session only when it needs fresh onchain state.
pub struct ProvingPipeline<R>
where
    R: RollupProvider + 'static,
{
    config: DriverConfig,
    proof_dispatcher: ProofDispatcher,
    proof_recovery: Arc<ProofRecovery>,
    proof_collector: ProofCollector<R>,
    readiness: ProposerReadiness,
}

impl<R> std::fmt::Debug for ProvingPipeline<R>
where
    R: RollupProvider + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvingPipeline").field("config", &self.config).finish_non_exhaustive()
    }
}

impl<R> ProvingPipeline<R>
where
    R: RollupProvider + 'static,
{
    /// Creates a new proving pipeline.
    pub const fn new(
        config: DriverConfig,
        proof_dispatcher: ProofDispatcher,
        proof_recovery: Arc<ProofRecovery>,
        proof_collector: ProofCollector<R>,
        readiness: ProposerReadiness,
    ) -> Self {
        Self { config, proof_dispatcher, proof_recovery, proof_collector, readiness }
    }

    /// Returns the shared live readiness handle for this pipeline.
    pub const fn readiness(&self) -> &ProposerReadiness {
        &self.readiness
    }

    async fn run_isolated<Fut>(
        loop_name: &'static str,
        fut: Fut,
        first_panic: &OnceLock<PipelinePanic>,
        panic_cancel: &CancellationToken,
    ) where
        Fut: Future<Output = ()>,
    {
        if let Err(payload) = AssertUnwindSafe(fut).catch_unwind().await {
            let panic = PipelinePanic::from_payload(loop_name, payload.as_ref());
            error!(loop_name, panic = %panic.message, "Pipeline loop panicked");
            if first_panic.set(panic).is_ok() {
                panic_cancel.cancel();
            }
        }
    }

    /// Runs the proving pipeline until `cancel` is triggered or a pipeline loop panics.
    ///
    /// Each session runs one recovery loop that fans out [`RecoverySnapshot`]
    /// values to concurrent dispatcher and collector tasks. Within a session,
    /// both cursors move monotonically forward while tolerating brief L1 read
    /// lag; sustained onchain divergence or terminal submission outcomes restart
    /// the session cleanly with cancel-aware backoff when no forward progress
    /// was made.
    ///
    /// Each loop runs with unwind isolation so a panic in recovery or dispatch
    /// cancels the session and cancels `panic_cancel` immediately (allowing the
    /// service to trigger shutdown and close `SimpleTxManager`) while letting
    /// any in-flight L1 transaction in `collector_loop` drain cleanly. Panics
    /// never restart the session; `run` returns `Err` once all loops exit.
    ///
    /// Callers (typically [`crate::PipelineHandle`]) mark [`ProposerReadiness`] running
    /// before starting `run` and stopped when cancelling.
    pub async fn run(
        &self,
        cancel: CancellationToken,
        panic_cancel: CancellationToken,
    ) -> Result<(), PipelinePanic> {
        info!(
            poll_interval_secs = self.config.poll_interval.as_secs(),
            "Starting proving pipeline"
        );

        let mut highest_tip: Option<u64> = None;

        loop {
            let dispatched_through = AtomicU64::new(0);
            let session_tip = Mutex::new(None::<u64>);
            let first_panic = OnceLock::new();
            let (recovery_tx, recovery_rx) = watch::channel::<Option<RecoverySnapshot>>(None);
            let (collected_tx, collected_rx) = watch::channel::<Option<RecoveredState>>(None);

            let session_cancel = cancel.child_token();

            // Run all three loops under `tokio::join!` with a shared child token and per-loop
            // unwind isolation so cancellation, session restart, or a panic in recovery or
            // dispatch stops the other loops promptly while letting any in-flight L1 transaction
            // in `collector_loop` drain cleanly.
            //
            // Unwind safety: each assertion is scoped to one pipeline session, and a caught panic
            // terminates `run` with `Err` rather than reusing loop-local session state.
            tokio::join!(
                Self::run_isolated(
                    "recovery loop",
                    self.recovery_loop(recovery_tx, &session_tip, &session_cancel),
                    &first_panic,
                    &panic_cancel,
                ),
                Self::run_isolated(
                    "dispatcher loop",
                    self.dispatcher_loop(
                        recovery_rx.clone(),
                        collected_rx,
                        &dispatched_through,
                        &session_cancel,
                    ),
                    &first_panic,
                    &panic_cancel,
                ),
                Self::run_isolated(
                    "collector loop",
                    self.collector_loop(
                        recovery_rx,
                        collected_tx,
                        &session_cancel,
                        &dispatched_through,
                        &session_tip,
                    ),
                    &first_panic,
                    &panic_cancel,
                ),
            );
            if let Some(panic) = first_panic.into_inner() {
                info!("Proving pipeline stopped after panic");
                return Err(panic);
            }

            let curr_tip = session_tip.into_inner().unwrap_or_else(|e| e.into_inner());
            let prev_tip = highest_tip;
            if let Some(curr) = curr_tip {
                highest_tip = Some(highest_tip.map_or(curr, |prev| prev.max(curr)));
            }

            if cancel.is_cancelled() {
                break;
            }

            // Allow one immediate restart after the first session observes a tip
            // (e.g. a freshly submitted game missed by RPC lag); subsequent restarts
            // back off unless the monotonic tip watermark advanced.
            let made_progress = match (prev_tip, curr_tip) {
                (None, Some(_)) => true,
                (Some(prev), Some(curr)) => curr > prev,
                (_, None) => false,
            };
            if !made_progress {
                warn!(
                    backoff_secs = self.config.poll_interval.as_secs(),
                    "Pipeline restarted without progress, backing off"
                );
                if cancel
                    .run_until_cancelled(tokio::time::sleep(self.config.poll_interval))
                    .await
                    .is_none()
                {
                    break;
                }
            }

            info!("Restarting proving pipeline session");
        }

        info!("Proving pipeline stopped");
        Ok(())
    }

    async fn recovery_loop(
        &self,
        tx: watch::Sender<Option<RecoverySnapshot>>,
        session_tip: &Mutex<Option<u64>>,
        session_cancel: &CancellationToken,
    ) {
        let _session_guard = session_cancel.clone().drop_guard();
        let mut cache: Option<ProofRecoveryCache> = None;
        let mut seq: u64 = 0;

        while !session_cancel.is_cancelled() {
            let Some(snapshot) = session_cancel
                .run_until_cancelled(async {
                    let _tick_timer =
                        base_metrics::timed!(Metrics::recovery_tick_duration_seconds());
                    self.proof_recovery.try_recover_and_plan(&mut cache).await
                })
                .await
            else {
                return;
            };
            if let Some((recovered, sync_status)) = snapshot {
                self.readiness.record_recovery_success();
                let finalized_head = sync_status.finalized_l2.number;
                Metrics::safe_head().set(finalized_head as f64);
                Metrics::finalized_head().set(finalized_head as f64);
                Self::record_tip(session_tip, recovered.l2_block_number);

                seq += 1;
                if tx.send(Some(RecoverySnapshot { seq, recovered, sync_status })).is_err() {
                    return;
                }
            } else {
                self.readiness.record_recovery_failure();
            }

            if session_cancel
                .run_until_cancelled(tokio::time::sleep(self.config.poll_interval))
                .await
                .is_none()
            {
                return;
            }
        }
    }

    async fn dispatcher_loop(
        &self,
        mut recovery_rx: watch::Receiver<Option<RecoverySnapshot>>,
        mut collected_rx: watch::Receiver<Option<RecoveredState>>,
        dispatched_through: &AtomicU64,
        session_cancel: &CancellationToken,
    ) {
        let _session_guard = session_cancel.clone().drop_guard();
        let mut latest_snapshot: Option<RecoverySnapshot> = None;
        let mut cursor: Option<DispatcherCursor> = None;

        while !session_cancel.is_cancelled() {
            tokio::select! {
                biased;
                () = session_cancel.cancelled() => break,
                res = recovery_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    latest_snapshot = recovery_rx.borrow_and_update().clone();
                }
                res = collected_rx.changed(), if latest_snapshot.is_some() => {
                    if res.is_err() {
                        break;
                    }
                }
            }
            // Coalesce a recovery snapshot that arrived alongside a collector update.
            if recovery_rx.has_changed().unwrap_or(false) {
                latest_snapshot = recovery_rx.borrow_and_update().clone();
            }
            let Some(snapshot) = latest_snapshot.as_ref() else {
                continue;
            };
            let latest_collected = *collected_rx.borrow_and_update();
            let confirmed = match latest_collected {
                Some(collected)
                    if collected.l2_block_number > snapshot.recovered.l2_block_number =>
                {
                    collected
                }
                _ => snapshot.recovered,
            };

            let _tick_timer = base_metrics::timed!(Metrics::tick_duration_seconds());
            let current =
                cursor.get_or_insert_with(|| DispatcherCursor::from_recovered(&confirmed));
            if session_cancel
                .run_until_cancelled(self.proof_dispatcher.tick(
                    current,
                    &confirmed,
                    &snapshot.sync_status,
                    dispatched_through,
                ))
                .await
                .is_none()
            {
                break;
            }
        }
        Metrics::in_flight_proofs().set(0.0);
    }

    async fn collector_loop(
        &self,
        mut rx: watch::Receiver<Option<RecoverySnapshot>>,
        collected_tx: watch::Sender<Option<RecoveredState>>,
        session_cancel: &CancellationToken,
        dispatched_through: &AtomicU64,
        session_tip: &Mutex<Option<u64>>,
    ) {
        let _session_guard = session_cancel.clone().drop_guard();
        let mut cursor: Option<RecoveredState> = None;
        let mut last_seen_seq: u64 = 0;
        let mut cursor_advanced_at_seq: u64 = 0;
        let mut unconfirmed_snapshots: u64 = 0;
        let mut cursor_is_dry_run = false;
        let mut backed_off = false;

        while !session_cancel.is_cancelled() {
            if backed_off {
                backed_off = false;
                if rx.has_changed().is_err() {
                    return;
                }
            } else {
                match session_cancel.run_until_cancelled(rx.changed()).await {
                    Some(Ok(())) => {}
                    Some(Err(_)) | None => return,
                }
            }
            let Some(snapshot) = rx.borrow_and_update().clone() else {
                continue;
            };

            let new_snapshots =
                snapshot.seq.saturating_sub(last_seen_seq.max(cursor_advanced_at_seq));
            last_seen_seq = snapshot.seq;
            let finalized_head = snapshot.sync_status.finalized_l2.number;

            let outcome = {
                let _tick_timer = base_metrics::timed!(Metrics::collector_tick_duration_seconds());

                if !Self::reconcile_collector_cursor(
                    &mut cursor,
                    &mut cursor_is_dry_run,
                    &mut unconfirmed_snapshots,
                    snapshot.recovered,
                    new_snapshots,
                ) {
                    return;
                }
                let current =
                    cursor.as_mut().expect("collector cursor initialized from recovered state");
                let before_block = current.l2_block_number;

                let tick = self
                    .proof_collector
                    .tick(
                        current,
                        finalized_head,
                        dispatched_through.load(Ordering::Acquire),
                        session_cancel,
                    )
                    .await;

                if let Some(proposal_outcome) = tick.last_proposal {
                    cursor_is_dry_run = proposal_outcome == ProposalOutcome::DryRun;
                }

                if current.l2_block_number > before_block {
                    Self::record_tip(session_tip, current.l2_block_number);
                    let _ = collected_tx.send(Some(*current));
                    // Snapshots published before or during our submission cannot confirm
                    // the game we just submitted, so only count later polls toward divergence.
                    cursor_advanced_at_seq =
                        rx.borrow().as_ref().map_or(snapshot.seq, |latest| latest.seq);
                    unconfirmed_snapshots = 0;
                }

                tick.outcome
            };

            match outcome {
                CollectorOutcome::Restart => return,
                CollectorOutcome::Backoff => {
                    if session_cancel
                        .run_until_cancelled(tokio::time::sleep(self.config.poll_interval))
                        .await
                        .is_none()
                    {
                        return;
                    }
                    backed_off = true;
                }
                CollectorOutcome::Idle => {}
            }
        }
    }

    fn record_tip(session_tip: &Mutex<Option<u64>>, block: u64) {
        let mut guard = session_tip.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(guard.map_or(block, |prev| prev.max(block)));
    }

    /// Reconciles the collector's in-memory cursor against the latest recovery snapshot.
    ///
    /// For onchain-submitted cursors, returns `false` once onchain recovery has disagreed with
    /// the cursor across [`MAX_UNCONFIRMED_SNAPSHOTS`] polls, signaling the session to restart so
    /// recovery, dispatcher, and collector reset together without split-brain state. When the
    /// cursor was advanced in dry-run mode, no L1 games were submitted, so lagging snapshots
    /// never trigger a restart, onchain catch-up at the same block and output root refreshes
    /// `parent_address`, and a same-block output root mismatch restarts the session.
    fn reconcile_collector_cursor(
        cursor: &mut Option<RecoveredState>,
        cursor_is_dry_run: &mut bool,
        unconfirmed_snapshots: &mut u64,
        recovered: RecoveredState,
        new_snapshots: u64,
    ) -> bool {
        match cursor.as_mut() {
            None => {
                *cursor = Some(recovered);
                *cursor_is_dry_run = false;
                *unconfirmed_snapshots = 0;
                Metrics::last_proposed_block().set(recovered.l2_block_number as f64);
                true
            }
            Some(current) if recovered.l2_block_number > current.l2_block_number => {
                *current = recovered;
                *cursor_is_dry_run = false;
                *unconfirmed_snapshots = 0;
                Metrics::last_proposed_block().set(recovered.l2_block_number as f64);
                true
            }
            Some(current) if *current == recovered => {
                if *cursor_is_dry_run {
                    Metrics::last_proposed_block().set(recovered.l2_block_number as f64);
                }
                *cursor_is_dry_run = false;
                *unconfirmed_snapshots = 0;
                true
            }
            Some(current) if *cursor_is_dry_run => {
                if recovered.l2_block_number == current.l2_block_number {
                    if recovered.output_root != current.output_root {
                        warn!(
                            cursor_block = current.l2_block_number,
                            cursor_root = ?current.output_root,
                            recovered_root = ?recovered.output_root,
                            "Dry-run collector cursor disagrees with recovered output root at same block, restarting session"
                        );
                        return false;
                    }
                    *current = recovered;
                    *cursor_is_dry_run = false;
                    Metrics::last_proposed_block().set(recovered.l2_block_number as f64);
                }
                *unconfirmed_snapshots = 0;
                true
            }
            Some(current) if new_snapshots > 0 => {
                *unconfirmed_snapshots = unconfirmed_snapshots.saturating_add(new_snapshots);
                if *unconfirmed_snapshots >= MAX_UNCONFIRMED_SNAPSHOTS {
                    warn!(
                        cursor_block = current.l2_block_number,
                        cursor_parent = %current.parent_address,
                        recovered_block = recovered.l2_block_number,
                        recovered_parent = %recovered.parent_address,
                        unconfirmed_snapshots = *unconfirmed_snapshots,
                        "Collector cursor unconfirmed by recovery across consecutive polls, restarting session"
                    );
                    return false;
                }
                true
            }
            Some(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    //! Pipeline coordination tests.
    //!
    //! The stateful fakes below (`CountingRollupClient`, `GatedProofRequester`,
    //! `DynamicFactory`, `RecordingOutputProposer`) are hand-rolled rather than
    //! `mockall::automock` because tests mutate L1 visibility, proof readiness,
    //! and factory game state concurrently while `ProvingPipeline::run` is in flight.

    use std::{
        collections::HashMap,
        net::{Ipv4Addr, SocketAddr},
        num::NonZeroUsize,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_primitives::{Address, B256, Bytes, U256};
    use async_trait::async_trait;
    use base_health::HealthServer;
    use base_optimism_rpc::OutputAtBlock;
    use base_proof_contracts::{
        AnchorStateRegistryClient, ContractError, DisputeGameFactoryClient, GameAtIndex,
        game_lookup_key,
    };
    use base_proof_primitives::{ProofRequest, Proposal};
    use base_proof_rpc::{RollupProvider, RpcResult};
    use base_proof_submission::ProofSubmissionError;
    use base_prover_service_client::{ProofRequesterProvider, ProverServiceClientError};
    use base_prover_service_protocol::{
        DeleteProofRequest, DeleteProofsByTeeSignerRequest, DeleteStaleTeeProofsRequest,
        GetProofRequest, GetProofResponse, ListProofsRequest, ListProofsResponse, ProofRequestKind,
        ProofStatus, ProveBlockRangeRequest, ProveBlockRangeResponse,
    };
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        DryRunProposer, OutputProposer, ProofRecoveryConfig, ProofSubmitter, ProposerError,
        ProposerProofAdapter,
        test_utils::{
            BlockingOutputProposer, MockAggregateVerifier, MockAnchorStateRegistry,
            MockDisputeGameFactory, MockL1, MockL2, MockOutputProposer, MockProofRequester,
            MockRollupClient, SteppedRollupClient, TEST_IMPL_ADDRESS, test_anchor_root,
            test_fixed_interval_resolver, test_l1_block_ref, test_proof_request, test_sync_status,
        },
    };

    const BLOCK_INTERVAL: u64 = 100;

    #[derive(Debug, Default)]
    struct RejectingProofRequester {
        prove_count: AtomicUsize,
        panic_on_first_prove: bool,
    }

    #[async_trait]
    impl ProofRequesterProvider for RejectingProofRequester {
        async fn prove_block_range(
            &self,
            _request: ProveBlockRangeRequest,
        ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
            let prove_count = self.prove_count.fetch_add(1, Ordering::SeqCst);
            if self.panic_on_first_prove && prove_count == 0 {
                panic!("simulated dispatch panic");
            }
            Err(ProverServiceClientError::Timeout("simulated dispatch failure".into()))
        }

        async fn get_proof(
            &self,
            _request: GetProofRequest,
        ) -> Result<GetProofResponse, ProverServiceClientError> {
            Err(ProverServiceClientError::Timeout("simulated poll failure".into()))
        }

        async fn delete_proof_request(
            &self,
            _request: DeleteProofRequest,
        ) -> Result<(), ProverServiceClientError> {
            unimplemented!("pipeline tests do not delete proofs")
        }

        async fn delete_proofs_by_tee_signer(
            &self,
            _request: DeleteProofsByTeeSignerRequest,
        ) -> Result<u64, ProverServiceClientError> {
            unimplemented!("pipeline tests do not delete proofs")
        }

        async fn delete_stale_tee_proofs(
            &self,
            _request: DeleteStaleTeeProofsRequest,
        ) -> Result<u64, ProverServiceClientError> {
            unimplemented!("pipeline tests do not delete stale proofs")
        }

        async fn list_proofs(
            &self,
            _request: ListProofsRequest,
        ) -> Result<ListProofsResponse, ProverServiceClientError> {
            unimplemented!("pipeline tests do not list proofs")
        }
    }

    #[derive(Debug)]
    struct CountingRollupClient {
        inner: MockRollupClient,
        sync_status_calls: AtomicUsize,
        panic_next_sync_status: AtomicBool,
        panicked: tokio::sync::Notify,
    }

    impl CountingRollupClient {
        fn new(finalized_head: u64) -> Self {
            Self {
                inner: MockRollupClient {
                    sync_status: test_sync_status(finalized_head, B256::ZERO),
                    output_roots: HashMap::new(),
                    max_safe_block: None,
                },
                sync_status_calls: AtomicUsize::new(0),
                panic_next_sync_status: AtomicBool::new(false),
                panicked: tokio::sync::Notify::new(),
            }
        }
    }

    #[async_trait]
    impl RollupProvider for CountingRollupClient {
        async fn sync_status(&self) -> RpcResult<SyncStatus> {
            self.sync_status_calls.fetch_add(1, Ordering::SeqCst);
            if self.panic_next_sync_status.swap(false, Ordering::SeqCst) {
                self.panicked.notify_one();
                panic!("simulated recovery panic");
            }
            self.inner.sync_status().await
        }
        async fn output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
            self.inner.output_at_block(block_number).await
        }
        async fn fresh_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
            self.inner.fresh_output_at_block(block_number).await
        }
    }

    #[derive(Debug)]
    struct GatedProofRequester {
        inner: MockProofRequester,
        prove_calls: AtomicUsize,
        dispatched_blocks: Mutex<Vec<u64>>,
        ready_through: AtomicU64,
    }

    impl GatedProofRequester {
        fn new(ready_through: u64) -> Self {
            Self {
                inner: MockProofRequester::default(),
                prove_calls: AtomicUsize::new(0),
                dispatched_blocks: Mutex::new(Vec::new()),
                ready_through: AtomicU64::new(ready_through),
            }
        }
    }

    #[async_trait]
    impl ProofRequesterProvider for GatedProofRequester {
        async fn prove_block_range(
            &self,
            request: ProveBlockRangeRequest,
        ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
            self.prove_calls.fetch_add(1, Ordering::SeqCst);
            if let ProofRequestKind::Tee(tee) = &request.proof.request {
                self.dispatched_blocks.lock().unwrap().push(tee.proof.claimed_l2_block_number);
            }
            self.inner.prove_block_range(request).await
        }

        async fn get_proof(
            &self,
            request: GetProofRequest,
        ) -> Result<GetProofResponse, ProverServiceClientError> {
            let response = self.inner.get_proof(request.clone()).await?;
            let ready_through = self.ready_through.load(Ordering::SeqCst);
            let block =
                self.inner.requests.lock().unwrap().get(&request.session_id).and_then(|req| {
                    match &req.proof.request {
                        ProofRequestKind::Tee(tee) => Some(tee.proof.claimed_l2_block_number),
                        _ => None,
                    }
                });
            if let Some(block) = block
                && block > ready_through
            {
                return Ok(GetProofResponse {
                    status: ProofStatus::Running,
                    error_message: None,
                    result: None,
                    generation: None,
                });
            }
            Ok(response)
        }

        async fn delete_proof_request(
            &self,
            request: DeleteProofRequest,
        ) -> Result<(), ProverServiceClientError> {
            self.inner.delete_proof_request(request).await
        }

        async fn delete_proofs_by_tee_signer(
            &self,
            request: DeleteProofsByTeeSignerRequest,
        ) -> Result<u64, ProverServiceClientError> {
            self.inner.delete_proofs_by_tee_signer(request).await
        }

        async fn delete_stale_tee_proofs(
            &self,
            request: DeleteStaleTeeProofsRequest,
        ) -> Result<u64, ProverServiceClientError> {
            self.inner.delete_stale_tee_proofs(request).await
        }

        async fn list_proofs(
            &self,
            request: ListProofsRequest,
        ) -> Result<ListProofsResponse, ProverServiceClientError> {
            self.inner.list_proofs(request).await
        }
    }

    #[derive(Debug, Default)]
    struct DynamicFactoryState {
        games: Vec<((u32, B256, Bytes), Address)>,
    }

    impl DynamicFactoryState {
        fn insert_game(&mut self, starting_block: u64, parent_address: Address) -> Address {
            let target_block = starting_block + BLOCK_INTERVAL;
            let root = B256::repeat_byte(target_block as u8);
            let key = game_lookup_key(
                starting_block,
                parent_address,
                BLOCK_INTERVAL,
                BLOCK_INTERVAL,
                &[root],
            )
            .expect("valid game lookup key");
            let addr = Address::with_last_byte((self.games.len() as u8) + 1);
            self.games.push(((0, key.root_claim, key.extra_data), addr));
            addr
        }
    }

    #[derive(Debug)]
    struct DynamicFactory {
        state: Arc<Mutex<DynamicFactoryState>>,
        visible_limit: Option<Arc<AtomicUsize>>,
    }

    impl DynamicFactory {
        fn new(state: Arc<Mutex<DynamicFactoryState>>) -> Arc<Self> {
            Arc::new(Self { state, visible_limit: None })
        }

        fn lagging_view(
            state: Arc<Mutex<DynamicFactoryState>>,
            visible_limit: Arc<AtomicUsize>,
        ) -> Arc<Self> {
            Arc::new(Self { state, visible_limit: Some(visible_limit) })
        }

        fn visible_len(&self, total: usize) -> usize {
            self.visible_limit
                .as_ref()
                .map_or(total, |limit| total.min(limit.load(Ordering::SeqCst)))
        }
    }

    #[async_trait]
    impl DisputeGameFactoryClient for DynamicFactory {
        async fn game_count(&self) -> Result<u64, ContractError> {
            let total = self.state.lock().unwrap().games.len();
            Ok(self.visible_len(total) as u64)
        }
        async fn game_at_index(&self, _: u64) -> Result<GameAtIndex, ContractError> {
            unimplemented!("unused in pipeline tests")
        }
        async fn init_bonds(&self, _: u32) -> Result<U256, ContractError> {
            Ok(U256::ZERO)
        }
        async fn game_impls(&self, _: u32) -> Result<Address, ContractError> {
            Ok(TEST_IMPL_ADDRESS)
        }
        async fn games(
            &self,
            game_type: u32,
            root_claim: B256,
            extra_data: Bytes,
        ) -> Result<Address, ContractError> {
            let guard = self.state.lock().unwrap();
            let visible = self.visible_len(guard.games.len());
            let key = (game_type, root_claim, extra_data);
            Ok(guard.games[..visible]
                .iter()
                .find(|(k, _)| *k == key)
                .map_or(Address::ZERO, |(_, addr)| *addr))
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum ProposalFault {
        None,
        AlwaysFail,
        SlowAlwaysFail(Duration),
        ValidateParentContract,
        ValidateParentInvalidGame,
    }

    #[derive(Debug)]
    struct RecordingOutputProposer {
        factory_state: Arc<Mutex<DynamicFactoryState>>,
        submitted: Mutex<Vec<(u64, Address)>>,
        attempts: AtomicUsize,
        attempted_blocks: Mutex<Vec<u64>>,
        fault: ProposalFault,
    }

    impl RecordingOutputProposer {
        fn new(factory_state: Arc<Mutex<DynamicFactoryState>>, fault: ProposalFault) -> Self {
            Self {
                factory_state,
                submitted: Mutex::new(Vec::new()),
                attempts: AtomicUsize::new(0),
                attempted_blocks: Mutex::new(Vec::new()),
                fault,
            }
        }
    }

    #[async_trait]
    impl OutputProposer for RecordingOutputProposer {
        async fn propose_output(
            &self,
            proposal: &Proposal,
            parent_address: Address,
            intermediate_roots: &[B256],
            _init_bond: U256,
        ) -> Result<ProposalOutcome, ProposerError> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            self.attempted_blocks.lock().unwrap().push(proposal.l2_block_number);
            match self.fault {
                ProposalFault::AlwaysFail => {
                    return Err(ProposerError::Contract("insufficient funds".into()));
                }
                ProposalFault::SlowAlwaysFail(delay) => {
                    tokio::time::sleep(delay).await;
                    return Err(ProposerError::Contract("slow revert".into()));
                }
                _ => {}
            }
            let mut guard = self.factory_state.lock().unwrap();
            let missing_parent = parent_address != Address::ZERO
                && !guard.games.iter().any(|(_, addr)| *addr == parent_address);
            if missing_parent {
                match self.fault {
                    ProposalFault::ValidateParentContract => {
                        return Err(ProposerError::Contract(format!(
                            "parent game {parent_address} missing onchain"
                        )));
                    }
                    ProposalFault::ValidateParentInvalidGame => {
                        return Err(ProposerError::Submission(
                            ProofSubmissionError::InvalidParentGame,
                        ));
                    }
                    ProposalFault::None
                    | ProposalFault::AlwaysFail
                    | ProposalFault::SlowAlwaysFail(_) => {}
                }
            }
            self.submitted.lock().unwrap().push((proposal.l2_block_number, parent_address));
            let starting_block = proposal.l2_block_number - BLOCK_INTERVAL;
            let key = game_lookup_key(
                starting_block,
                parent_address,
                BLOCK_INTERVAL,
                BLOCK_INTERVAL,
                intermediate_roots,
            )
            .expect("valid game lookup key");
            let game_addr = Address::with_last_byte((guard.games.len() as u8) + 1);
            guard.games.push(((0, key.root_claim, key.extra_data), game_addr));
            Ok(ProposalOutcome::Submitted)
        }

        async fn verify_proposal_proof(
            &self,
            _game_address: Address,
            _proposal: &Proposal,
        ) -> Result<ProposalOutcome, ProposerError> {
            Ok(ProposalOutcome::Submitted)
        }
    }

    fn build_pipeline<R: RollupProvider + 'static>(
        config: DriverConfig,
        proof_requester: Arc<dyn ProofRequesterProvider>,
        rollup: Arc<R>,
        recovery_factory: Arc<dyn DisputeGameFactoryClient>,
        submitter_factory: Arc<dyn DisputeGameFactoryClient>,
        output_proposer: Arc<dyn OutputProposer>,
    ) -> ProvingPipeline<R> {
        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let anchor_registry: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let verifier = Arc::new(MockAggregateVerifier::default().client());
        let intervals = test_fixed_interval_resolver(BLOCK_INTERVAL, BLOCK_INTERVAL);
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::<MockL1>::clone(&l1),
            l2,
            Arc::<R>::clone(&rollup),
            Arc::clone(&intervals),
            &config,
        );
        let proof_recovery = Arc::new(ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: config.game_type,
                anchor_state_registry_address: config.anchor_state_registry_address,
                scan_concurrency: config.recovery_scan_concurrency,
            },
            Arc::<R>::clone(&rollup),
            anchor_registry,
            recovery_factory,
            Arc::clone(&intervals),
        ));
        let proof_submitter = ProofSubmitter::new(
            output_proposer,
            Arc::<R>::clone(&rollup),
            submitter_factory,
            verifier,
            Arc::clone(&intervals),
            &config,
        );
        let proof_collector = ProofCollector::new(
            proof_requester,
            rollup,
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        ProvingPipeline::new(
            config,
            proof_dispatcher,
            proof_recovery,
            proof_collector,
            ProposerReadiness::new(),
        )
    }

    /// Running pipeline fixture with handles to mutate onchain/prover state in flight.
    struct RunningHarness {
        requester: Arc<GatedProofRequester>,
        rollup: Arc<CountingRollupClient>,
        factory_state: Arc<Mutex<DynamicFactoryState>>,
        proposer: Arc<RecordingOutputProposer>,
        recovery_visible: Option<Arc<AtomicUsize>>,
        submitter_visible: Option<Arc<AtomicUsize>>,
        cancel: CancellationToken,
        handle: JoinHandle<()>,
    }

    impl RunningHarness {
        fn start(
            finalized_head: u64,
            ready_through: u64,
            poll_interval: Duration,
            fault: ProposalFault,
            lagging_recovery: Option<usize>,
            lagging_submitter: Option<usize>,
            seed_games: impl FnOnce(&mut DynamicFactoryState),
        ) -> Self {
            let requester = Arc::new(GatedProofRequester::new(ready_through));
            let rollup = Arc::new(CountingRollupClient::new(finalized_head));
            let factory_state = Arc::new(Mutex::new(DynamicFactoryState::default()));
            seed_games(&mut factory_state.lock().unwrap());

            let recovery_visible = lagging_recovery.map(|n| Arc::new(AtomicUsize::new(n)));
            let recovery_factory: Arc<dyn DisputeGameFactoryClient> =
                recovery_visible.as_ref().map_or_else(
                    || DynamicFactory::new(Arc::clone(&factory_state)),
                    |limit| {
                        DynamicFactory::lagging_view(Arc::clone(&factory_state), Arc::clone(limit))
                    },
                );
            let submitter_visible = lagging_submitter.map(|n| Arc::new(AtomicUsize::new(n)));
            let submitter_factory: Arc<dyn DisputeGameFactoryClient> =
                submitter_visible.as_ref().map_or_else(
                    || DynamicFactory::new(Arc::clone(&factory_state)),
                    |limit| {
                        DynamicFactory::lagging_view(Arc::clone(&factory_state), Arc::clone(limit))
                    },
                );
            let proposer =
                Arc::new(RecordingOutputProposer::new(Arc::clone(&factory_state), fault));
            let pipeline = build_pipeline(
                DriverConfig { poll_interval, ..Default::default() },
                Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
                Arc::clone(&rollup),
                recovery_factory,
                submitter_factory,
                Arc::clone(&proposer) as Arc<dyn OutputProposer>,
            );
            let cancel = CancellationToken::new();
            let run_cancel = cancel.clone();
            let handle = tokio::spawn(async move {
                pipeline
                    .run(run_cancel, CancellationToken::new())
                    .await
                    .expect("harness pipeline should not panic");
            });
            Self {
                requester,
                rollup,
                factory_state,
                proposer,
                recovery_visible,
                submitter_visible,
                cancel,
                handle,
            }
        }

        fn submitted(&self) -> Vec<(u64, Address)> {
            self.proposer.submitted.lock().unwrap().clone()
        }

        async fn stop(self) {
            self.cancel.cancel();
            self.handle.await.unwrap();
        }
    }

    fn test_pipeline(requester: Arc<RejectingProofRequester>) -> ProvingPipeline<MockRollupClient> {
        let config =
            DriverConfig { poll_interval: Duration::from_millis(10), ..Default::default() };
        let rollup = Arc::new(MockRollupClient {
            sync_status: test_sync_status(200, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        build_pipeline(
            config,
            requester,
            rollup,
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockOutputProposer::default()),
        )
    }

    #[tokio::test]
    async fn dispatcher_failure_keeps_dispatcher_loop_running() {
        let requester = Arc::new(RejectingProofRequester::default());
        let pipeline = test_pipeline(Arc::clone(&requester));
        let cancel = CancellationToken::new();

        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                pipeline.run(cancel.clone(), CancellationToken::new()),
            )
            .await
            .is_err(),
            "dispatcher failures should not end the pipeline"
        );
        cancel.cancel();
        assert!(
            requester.prove_count.load(Ordering::SeqCst) > 1,
            "dispatcher should keep retrying after failures"
        );
    }

    #[test]
    fn pipeline_panic_from_payload_handles_str_string_and_unknown_payloads() {
        let static_str: Box<dyn Any + Send> = Box::new("boom");
        let panic = PipelinePanic::from_payload("recovery loop", static_str.as_ref());
        assert_eq!(panic.to_string(), "recovery loop panicked: boom");

        let owned: Box<dyn Any + Send> = Box::new(String::from("formatted panic"));
        let panic = PipelinePanic::from_payload("dispatcher loop", owned.as_ref());
        assert_eq!(panic.to_string(), "dispatcher loop panicked: formatted panic");

        let unknown: Box<dyn Any + Send> = Box::new(42_u32);
        let panic = PipelinePanic::from_payload("collector loop", unknown.as_ref());
        assert_eq!(panic.to_string(), "collector loop panicked: unknown panic payload");
    }

    #[tokio::test]
    async fn dispatcher_panic_exits_pipeline_and_cancels_panic_token() {
        let requester =
            Arc::new(RejectingProofRequester { panic_on_first_prove: true, ..Default::default() });
        let pipeline = test_pipeline(Arc::clone(&requester));
        let cancel = CancellationToken::new();
        let panic_cancel = CancellationToken::new();

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            pipeline.run(cancel, panic_cancel.clone()),
        )
        .await
        .expect("pipeline should exit immediately on dispatcher panic")
        .expect_err("dispatcher panic must fail the pipeline instead of restarting");

        assert_eq!(err.source_name, "dispatcher loop");
        assert_eq!(err.message, "simulated dispatch panic");
        assert!(panic_cancel.is_cancelled());
        assert_eq!(requester.prove_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn happy_path_pipelining_dispatches_once_per_target_without_redispatch() {
        let h = RunningHarness::start(
            400,
            0,
            Duration::from_secs(5),
            ProposalFault::None,
            None,
            None,
            |_| {},
        );

        // Tick 0: recovery runs once, dispatcher dispatches all 4 targets ahead.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(*h.requester.dispatched_blocks.lock().unwrap(), vec![100, 200, 300, 400]);
        assert_eq!(h.requester.prove_calls.load(Ordering::SeqCst), 4);
        assert_eq!(h.rollup.sync_status_calls.load(Ordering::SeqCst), 1);
        assert!(h.submitted().is_empty());

        // Release block 100 proof: collector lands game 100 without dispatcher re-dispatching.
        h.requester.ready_through.store(100, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(h.submitted(), vec![(100, Address::ZERO)]);

        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(h.requester.prove_calls.load(Ordering::SeqCst), 4);

        // Release remaining proofs: collector chains 200 -> 300 -> 400.
        h.requester.ready_through.store(400, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            h.submitted(),
            vec![
                (100, Address::ZERO),
                (200, Address::with_last_byte(1)),
                (300, Address::with_last_byte(2)),
                (400, Address::with_last_byte(3)),
            ]
        );
        assert_eq!(h.requester.prove_calls.load(Ordering::SeqCst), 4);
        h.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_submit_failure_backs_off_without_redispatching() {
        let h = RunningHarness::start(
            100,
            100,
            Duration::from_secs(10),
            ProposalFault::AlwaysFail,
            None,
            None,
            |_| {},
        );

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(h.proposer.attempts.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_secs(8)).await;
        assert_eq!(h.proposer.attempts.load(Ordering::SeqCst), 1);

        for expected in 2..=5 {
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert_eq!(h.proposer.attempts.load(Ordering::SeqCst), expected);
        }
        assert_eq!(h.requester.prove_calls.load(Ordering::SeqCst), 1);
        h.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn consecutive_stalled_restarts_respect_poll_interval() {
        let output_proposer = Arc::new(MockOutputProposer::default());
        let pipeline = build_pipeline(
            DriverConfig { poll_interval: Duration::from_secs(10), ..Default::default() },
            Arc::new(MockProofRequester::default()),
            Arc::new(CountingRollupClient::new(100)),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::clone(&output_proposer) as Arc<dyn OutputProposer>,
        );
        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move { pipeline.run(cancel, CancellationToken::new()).await }
        });

        // Session 1 restarts once immediately; session 2 stalls and enters poll_interval backoff.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(*output_proposer.created.lock().unwrap(), 2);

        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(*output_proposer.created.lock().unwrap(), 2);

        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(*output_proposer.created.lock().unwrap(), 3);

        cancel.cancel();
        handle.await.unwrap().expect("pipeline should stop cleanly on cancel");
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_restart_after_advance_and_flickering_rpc_respect_backoff() {
        let h = RunningHarness::start(
            200,
            200,
            Duration::from_secs(10),
            ProposalFault::None,
            Some(1),
            Some(1),
            |_| {},
        );

        // Session 1 advances 0 -> 100, stalls on 200, restarts immediately; session 2 stalls on
        // 200 and backs off (highest_tip = Some(100)).
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(h.proposer.attempts.load(Ordering::SeqCst), 3);

        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(h.proposer.attempts.load(Ordering::SeqCst), 3);

        // Flicker recovery down to 0 during backoff, then back up to 1: tip returning 0 -> 100
        // (<= highest_tip 100) must still back off rather than resetting the watermark.
        h.recovery_visible.as_ref().unwrap().store(0, Ordering::SeqCst);
        h.submitter_visible.as_ref().unwrap().store(0, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(h.proposer.attempts.load(Ordering::SeqCst), 4);

        h.recovery_visible.as_ref().unwrap().store(1, Ordering::SeqCst);
        h.submitter_visible.as_ref().unwrap().store(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(h.proposer.attempts.load(Ordering::SeqCst), 5);
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(h.proposer.attempts.load(Ordering::SeqCst), 5);

        h.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn lagging_l1_read_does_not_regress_collector_cursor() {
        let h = RunningHarness::start(
            400,
            200,
            Duration::from_secs(5),
            ProposalFault::None,
            Some(0),
            None,
            |_| {},
        );

        // Tick 0: collector chains 100 and 200 in memory.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(h.submitted(), vec![(100, Address::ZERO), (200, Address::with_last_byte(1))]);

        // Recovery lags at game 100 for 2 polls (< MAX_UNCONFIRMED_SNAPSHOTS): cursor holds 200.
        h.recovery_visible.as_ref().unwrap().store(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(h.submitted(), vec![(100, Address::ZERO), (200, Address::with_last_byte(1))]);

        // Release 300 and 400 while recovery still lags: collector chains cleanly from 200.
        h.requester.ready_through.store(400, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            h.submitted(),
            vec![
                (100, Address::ZERO),
                (200, Address::with_last_byte(1)),
                (300, Address::with_last_byte(2)),
                (400, Address::with_last_byte(3)),
            ]
        );
        h.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn l1_reorg_dropping_external_tip_game_restarts_and_dispatches() {
        // Session starts caught up at block 100 (e.g. submitted by another proposer), so
        // dispatcher initializes at 100 with dispatched_through == 0 and prover has no proof 100.
        let h = RunningHarness::start(
            100,
            100,
            Duration::from_secs(5),
            ProposalFault::None,
            None,
            None,
            |state| {
                state.insert_game(0, Address::ZERO);
            },
        );

        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(h.requester.prove_calls.load(Ordering::SeqCst), 0);
        assert!(h.submitted().is_empty());

        // L1 reorg drops game 100 while finalized_head stays at 100. After 3 unconfirmed polls,
        // the session restarts so dispatcher resets to 0, dispatches 100, and collector submits it.
        h.factory_state.lock().unwrap().games.clear();
        tokio::time::sleep(Duration::from_secs(16)).await;
        assert_eq!(h.requester.prove_calls.load(Ordering::SeqCst), 1);
        assert_eq!(h.submitted(), vec![(100, Address::ZERO)]);
        h.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn l1_reorg_restarts_session_and_chains_subsequent_proofs() {
        let h = RunningHarness::start(
            200,
            100,
            Duration::from_secs(5),
            ProposalFault::ValidateParentContract,
            None,
            None,
            |_| {},
        );

        // Tick 0 submits 100; Tick 1 populates ProofRecoveryCache at block 100.
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(h.submitted(), vec![(100, Address::ZERO)]);

        // Drop game 100 on L1 while proof 200 is still running.
        h.factory_state.lock().unwrap().games.clear();

        // After 3 unconfirmed polls, session restarts cleanly and re-submits block 100.
        tokio::time::sleep(Duration::from_secs(16)).await;
        assert_eq!(h.submitted(), vec![(100, Address::ZERO), (100, Address::ZERO)]);

        // Block 200 finishes proving and chains against the re-submitted game 100.
        h.requester.ready_through.store(200, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            h.submitted(),
            vec![(100, Address::ZERO), (100, Address::ZERO), (200, Address::with_last_byte(1))]
        );
        h.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn same_depth_parent_swap_recovers_post_cache() {
        let h = RunningHarness::start(
            200,
            100,
            Duration::from_secs(5),
            ProposalFault::ValidateParentContract,
            None,
            None,
            |_| {},
        );

        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(h.submitted(), vec![(100, Address::ZERO)]);

        // Same-depth reorg replaces game 100 with 0x99 while keeping game_count == 1.
        let replacement_parent = Address::with_last_byte(0x99);
        h.factory_state.lock().unwrap().games[0].1 = replacement_parent;

        // After 3 unconfirmed polls, session restarts from 0x99 and block 200 chains onto 0x99.
        tokio::time::sleep(Duration::from_secs(16)).await;
        h.requester.ready_through.store(200, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(h.submitted(), vec![(100, Address::ZERO), (200, replacement_parent)]);
        h.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_parent_game_discards_proof_and_recovers_after_parent_swap() {
        let h = RunningHarness::start(
            200,
            100,
            Duration::from_secs(5),
            ProposalFault::ValidateParentInvalidGame,
            None,
            None,
            |_| {},
        );

        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(h.submitted(), vec![(100, Address::ZERO)]);

        let replacement_parent = Address::with_last_byte(0x99);
        h.factory_state.lock().unwrap().games[0].1 = replacement_parent;
        h.requester.ready_through.store(200, Ordering::SeqCst);

        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(h.submitted(), vec![(100, Address::ZERO), (200, replacement_parent)]);
        h.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn slow_failing_submit_counts_coalesced_unconfirmed_snapshots() {
        // Submit takes 16s (> 3 * 5s poll_interval), so 3 recovery snapshots coalesce in watch
        // during a single failing submission + 5s backoff. Sequence tracking must still restart
        // immediately on the next wake rather than waiting 3 full slow-submit cycles.
        let h = RunningHarness::start(
            200,
            200,
            Duration::from_secs(5),
            ProposalFault::SlowAlwaysFail(Duration::from_secs(16)),
            None,
            None,
            |state| {
                state.insert_game(0, Address::ZERO);
            },
        );

        // Tick 0 recovers game 100 and starts slow failing submission for block 200.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(h.proposer.attempts.load(Ordering::SeqCst), 1);

        // Drop game 100 while the slow submission for block 200 is in flight.
        h.factory_state.lock().unwrap().games.clear();

        // At t=16s submit fails -> 5s backoff -> wakes at t=21s having observed 4 coalesced
        // unconfirmed snapshots (seq 2..=5) and immediately restarts into session 2 (attempt 2).
        tokio::time::sleep(Duration::from_secs(21)).await;
        assert_eq!(*h.proposer.attempted_blocks.lock().unwrap(), vec![200, 100]);
        h.stop().await;
    }

    #[test]
    fn reconcile_collector_cursor_dry_run_skips_restarts_and_refreshes_parent() {
        let anchor = RecoveredState {
            parent_address: Address::ZERO,
            output_root: B256::repeat_byte(0x01),
            l2_block_number: 100,
        };
        let dry_run_tip = RecoveredState {
            parent_address: Address::ZERO,
            output_root: B256::repeat_byte(0x02),
            l2_block_number: 200,
        };
        let mut cursor = Some(dry_run_tip);
        let mut cursor_is_dry_run = true;
        let mut unconfirmed = 0;

        // Lagging onchain recovery across more than MAX_UNCONFIRMED_SNAPSHOTS polls must not restart.
        for _ in 0..=MAX_UNCONFIRMED_SNAPSHOTS {
            assert!(ProvingPipeline::<MockRollupClient>::reconcile_collector_cursor(
                &mut cursor,
                &mut cursor_is_dry_run,
                &mut unconfirmed,
                anchor,
                1,
            ));
            assert_eq!(cursor, Some(dry_run_tip));
            assert!(cursor_is_dry_run);
            assert_eq!(unconfirmed, 0);
        }

        // When a live proposer catches up onchain at the same block, refresh parent_address
        // and mark the cursor confirmed onchain again.
        let onchain_same_block = RecoveredState {
            parent_address: Address::repeat_byte(0xaa),
            output_root: B256::repeat_byte(0x02),
            l2_block_number: 200,
        };
        assert!(ProvingPipeline::<MockRollupClient>::reconcile_collector_cursor(
            &mut cursor,
            &mut cursor_is_dry_run,
            &mut unconfirmed,
            onchain_same_block,
            1,
        ));
        assert_eq!(cursor, Some(onchain_same_block));
        assert!(!cursor_is_dry_run);
        assert_eq!(unconfirmed, 0);
    }

    #[test]
    fn reconcile_collector_cursor_dry_run_restarts_on_same_block_root_mismatch() {
        let dry_run_tip = RecoveredState {
            parent_address: Address::ZERO,
            output_root: B256::repeat_byte(0x02),
            l2_block_number: 200,
        };
        let mut cursor = Some(dry_run_tip);
        let mut cursor_is_dry_run = true;
        let mut unconfirmed = 0;

        let diverged_onchain = RecoveredState {
            parent_address: Address::repeat_byte(0xaa),
            output_root: B256::repeat_byte(0x99),
            l2_block_number: 200,
        };
        assert!(!ProvingPipeline::<MockRollupClient>::reconcile_collector_cursor(
            &mut cursor,
            &mut cursor_is_dry_run,
            &mut unconfirmed,
            diverged_onchain,
            1,
        ));
        assert_eq!(cursor, Some(dry_run_tip));
        assert!(cursor_is_dry_run);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn reconcile_collector_cursor_dry_run_records_metric_on_exact_match_catch_up() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let attached_tip = RecoveredState {
            parent_address: Address::repeat_byte(0xaa),
            output_root: B256::repeat_byte(0x02),
            l2_block_number: 200,
        };
        let mut cursor = Some(attached_tip);
        let mut cursor_is_dry_run = true;
        let mut unconfirmed = 0;

        ::metrics::with_local_recorder(&recorder, || {
            assert!(ProvingPipeline::<MockRollupClient>::reconcile_collector_cursor(
                &mut cursor,
                &mut cursor_is_dry_run,
                &mut unconfirmed,
                attached_tip,
                1,
            ));
        });

        assert_eq!(cursor, Some(attached_tip));
        assert!(!cursor_is_dry_run);
        assert_eq!(unconfirmed, 0);
        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().any(|(ck, _, _, value)| {
            ck.kind() == MetricKind::Gauge
                && ck.key().name() == "base_proposer.last_proposed_block"
                && matches!(value, DebugValue::Gauge(v) if (v.into_inner() - 200.0).abs() < f64::EPSILON)
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn dry_run_pipeline_advances_across_unconfirmed_snapshots_without_restarting() {
        let requester = Arc::new(GatedProofRequester::new(200));
        let rollup = Arc::new(CountingRollupClient::new(200));
        let factory_state = Arc::new(Mutex::new(DynamicFactoryState::default()));
        let poll_interval = Duration::from_secs(5);
        let pipeline = build_pipeline(
            DriverConfig { poll_interval, ..Default::default() },
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            Arc::clone(&rollup),
            DynamicFactory::new(Arc::clone(&factory_state)),
            DynamicFactory::new(Arc::clone(&factory_state)),
            Arc::new(DryRunProposer),
        );

        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let handle =
            tokio::spawn(async move { pipeline.run(run_cancel, CancellationToken::new()).await });

        // Run through more than MAX_UNCONFIRMED_SNAPSHOTS recovery polls while no onchain
        // games exist. Dry-run must keep its in-memory cursor instead of restarting and
        // re-dispatching from block 0.
        tokio::time::sleep(poll_interval * (MAX_UNCONFIRMED_SNAPSHOTS as u32 + 3)).await;

        assert!(
            rollup.sync_status_calls.load(Ordering::SeqCst) > MAX_UNCONFIRMED_SNAPSHOTS as usize
        );
        assert_eq!(*requester.dispatched_blocks.lock().unwrap(), vec![100, 200]);
        assert!(factory_state.lock().unwrap().games.is_empty());

        cancel.cancel();
        handle.await.unwrap().expect("dry-run pipeline should stop cleanly on cancel");
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_waits_for_in_flight_tx_without_starting_another() {
        let requester = Arc::new(GatedProofRequester::new(200));
        let rollup = Arc::new(CountingRollupClient::new(200));
        let factory_state = Arc::new(Mutex::new(DynamicFactoryState::default()));
        let proposer = Arc::new(BlockingOutputProposer::default());
        let pipeline = build_pipeline(
            DriverConfig { poll_interval: Duration::from_millis(20), ..Default::default() },
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup,
            DynamicFactory::new(Arc::clone(&factory_state)),
            DynamicFactory::new(Arc::clone(&factory_state)),
            Arc::clone(&proposer) as Arc<dyn OutputProposer>,
        );

        let cancel = CancellationToken::new();
        let entered = proposer.entered.notified();
        let run_cancel = cancel.clone();
        let handle =
            tokio::spawn(async move { pipeline.run(run_cancel, CancellationToken::new()).await });

        entered.await;
        cancel.cancel();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!handle.is_finished(), "pipeline must let in-flight L1 tx finish before stopping");

        proposer.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("pipeline should exit promptly once in-flight tx completes")
            .expect("pipeline task should not panic")
            .expect("cancelled pipeline should return Ok");

        assert_eq!(proposer.started.load(Ordering::SeqCst), 1);
        assert_eq!(proposer.completed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_panic_drains_in_flight_tx_then_exits_with_error() {
        let requester = Arc::new(GatedProofRequester::new(200));
        let rollup = Arc::new(CountingRollupClient::new(200));
        let factory_state = Arc::new(Mutex::new(DynamicFactoryState::default()));
        let proposer = Arc::new(BlockingOutputProposer::default());
        let pipeline = build_pipeline(
            DriverConfig { poll_interval: Duration::from_millis(20), ..Default::default() },
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            Arc::clone(&rollup),
            DynamicFactory::new(Arc::clone(&factory_state)),
            DynamicFactory::new(Arc::clone(&factory_state)),
            Arc::clone(&proposer) as Arc<dyn OutputProposer>,
        );

        let cancel = CancellationToken::new();
        let panic_cancel = CancellationToken::new();
        let entered = proposer.entered.notified();
        let panicked = rollup.panicked.notified();
        let run_cancel = cancel.clone();
        let run_panic_cancel = panic_cancel.clone();
        let handle = tokio::spawn(async move { pipeline.run(run_cancel, run_panic_cancel).await });

        entered.await;
        rollup.panic_next_sync_status.store(true, Ordering::SeqCst);
        panicked.await;
        tokio::time::timeout(Duration::from_secs(1), panic_cancel.cancelled())
            .await
            .expect("panic_cancel must fire immediately while in-flight tx drains");
        let sync_calls_at_panic = rollup.sync_status_calls.load(Ordering::SeqCst);

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!handle.is_finished(), "pipeline must let in-flight L1 tx finish before exiting");
        assert_eq!(proposer.started.load(Ordering::SeqCst), 1);
        assert_eq!(
            proposer.completed.load(Ordering::SeqCst),
            0,
            "recovery panic must not drop or restart the collector's in-flight L1 tx",
        );

        // Once the in-flight tx settles, the pipeline must exit with Err rather than restarting.
        proposer.release.notify_one();
        let err = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("pipeline should exit promptly once in-flight tx completes")
            .expect("pipeline task should not unwind past catch_unwind")
            .expect_err("recovery panic must terminate pipeline with Err");

        assert_eq!(err.source_name, "recovery loop");
        assert_eq!(err.message, "simulated recovery panic");
        assert_eq!(proposer.started.load(Ordering::SeqCst), 1);
        assert_eq!(proposer.completed.load(Ordering::SeqCst), 1);
        assert_eq!(
            rollup.sync_status_calls.load(Ordering::SeqCst),
            sync_calls_at_panic,
            "pipeline must not restart recovery after a panic",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dispatcher_respects_max_in_flight_proofs_and_refills_immediately_on_submission() {
        let requester = Arc::new(GatedProofRequester::new(0));
        let rollup = Arc::new(CountingRollupClient::new(500));
        let factory_state = Arc::new(Mutex::new(DynamicFactoryState::default()));
        let proposer =
            Arc::new(RecordingOutputProposer::new(Arc::clone(&factory_state), ProposalFault::None));
        let poll_interval = Duration::from_secs(5);
        let pipeline = build_pipeline(
            DriverConfig {
                poll_interval,
                max_in_flight_proofs: NonZeroUsize::new(2).unwrap(),
                ..Default::default()
            },
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            Arc::clone(&rollup),
            DynamicFactory::new(Arc::clone(&factory_state)),
            DynamicFactory::new(Arc::clone(&factory_state)),
            Arc::clone(&proposer) as Arc<dyn OutputProposer>,
        );

        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let handle =
            tokio::spawn(async move { pipeline.run(run_cancel, CancellationToken::new()).await });

        // Tick 0 and tick 1: proofs are unready, so lookahead stays capped at 2 ranges.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(*requester.dispatched_blocks.lock().unwrap(), vec![100, 200]);
        tokio::time::sleep(poll_interval).await;
        assert_eq!(*requester.dispatched_blocks.lock().unwrap(), vec![100, 200]);

        // Submitting block 100 frees one slot; collector wakes dispatcher immediately within
        // the same poll cycle (one poll_interval, not two) to dispatch 300 and stop at 2 in flight.
        requester.ready_through.store(100, Ordering::SeqCst);
        tokio::time::sleep(poll_interval).await;
        assert_eq!(*proposer.submitted.lock().unwrap(), vec![(100, Address::ZERO)]);
        assert_eq!(*requester.dispatched_blocks.lock().unwrap(), vec![100, 200, 300]);

        cancel.cancel();
        handle.await.unwrap().expect("pipeline should stop cleanly on cancel");
    }

    #[tokio::test(start_paused = true)]
    async fn dry_run_pipeline_advances_past_max_in_flight_proofs_via_collected_channel() {
        let requester = Arc::new(GatedProofRequester::new(400));
        let rollup = Arc::new(CountingRollupClient::new(400));
        let factory_state = Arc::new(Mutex::new(DynamicFactoryState::default()));
        let poll_interval = Duration::from_secs(5);
        let pipeline = build_pipeline(
            DriverConfig {
                poll_interval,
                max_in_flight_proofs: NonZeroUsize::new(2).unwrap(),
                ..Default::default()
            },
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            Arc::clone(&rollup),
            DynamicFactory::new(Arc::clone(&factory_state)),
            DynamicFactory::new(Arc::clone(&factory_state)),
            Arc::new(DryRunProposer),
        );

        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let handle =
            tokio::spawn(async move { pipeline.run(run_cancel, CancellationToken::new()).await });

        // Onchain recovery stays at 0 in dry-run, yet collector updates free capacity and wake
        // the dispatcher to dispatch 300 and 400 without re-dispatching 100 or 200.
        tokio::time::sleep(poll_interval + Duration::from_secs(1)).await;
        assert_eq!(*requester.dispatched_blocks.lock().unwrap(), vec![100, 200, 300, 400]);
        assert!(factory_state.lock().unwrap().games.is_empty());

        cancel.cancel();
        handle.await.unwrap().expect("dry-run pipeline should stop cleanly on cancel");
    }

    /// EIP-2935 blockhash history window enforced onchain by `AggregateVerifier` (in L1 blocks).
    const EIP2935_L1_ORIGIN_WINDOW_BLOCKS: u64 = 8_191;

    /// [`RecordingOutputProposer`] wrapper that reverts proposals whose L1 origin has left the
    /// EIP-2935 window at `head_l1`, as `AggregateVerifier` does onchain.
    ///
    /// Hand-rolled instead of `mockall::automock` because accepted proposals must create games
    /// in the factory state shared with the recovery and submitter lookups.
    #[derive(Debug)]
    struct L1OriginWindowProposer {
        inner: RecordingOutputProposer,
        head_l1: u64,
        l1_origin_reverts: AtomicUsize,
    }

    #[async_trait]
    impl OutputProposer for L1OriginWindowProposer {
        async fn propose_output(
            &self,
            proposal: &Proposal,
            parent_address: Address,
            intermediate_roots: &[B256],
            init_bond: U256,
        ) -> Result<ProposalOutcome, ProposerError> {
            if self.head_l1.saturating_sub(proposal.l1_origin_number)
                > EIP2935_L1_ORIGIN_WINDOW_BLOCKS
            {
                self.l1_origin_reverts.fetch_add(1, Ordering::SeqCst);
                return Err(ProposerError::Submission(ProofSubmissionError::L1OriginTooOld));
            }
            self.inner.propose_output(proposal, parent_address, intermediate_roots, init_bond).await
        }

        async fn verify_proposal_proof(
            &self,
            game_address: Address,
            proposal: &Proposal,
        ) -> Result<ProposalOutcome, ProposerError> {
            self.inner.verify_proposal_proof(game_address, proposal).await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pipeline_recovers_stale_backlog_in_one_wave_after_l1_origin_too_old() {
        let proposer_address = Address::repeat_byte(0x17);
        let head_l1 = 28_500;
        let finalized_l1 = 28_436;
        let prover =
            Arc::new(MockProofRequester { enforce_l1_head_conflict: true, ..Default::default() });
        // Three aged run-ahead proofs (100, 200, 300) and one fresh proof (400), each chained
        // onto the previous target's root and proved against an older L1 head.
        let mut agreed_root = B256::ZERO;
        for (block, l1_head_number) in
            [(100_u64, 19_936), (200, 20_036), (300, 20_136), (400, 27_500)]
        {
            let claimed_root = B256::repeat_byte(block as u8);
            let request = ProposerProofAdapter::tee_prove_block_range_request(ProofRequest {
                l1_head: B256::repeat_byte(0xee),
                agreed_l2_output_root: agreed_root,
                claimed_l2_output_root: claimed_root,
                claimed_l2_block_number: block,
                l1_head_number,
                proposer: proposer_address,
                ..test_proof_request()
            });
            prover.requests.lock().unwrap().insert(request.proof.session_id.clone(), request);
            agreed_root = claimed_root;
        }

        let mut sync_status = test_sync_status(400, B256::ZERO);
        sync_status.head_l1 = test_l1_block_ref(head_l1);
        sync_status.finalized_l1 = test_l1_block_ref(finalized_l1);
        let rollup = Arc::new(MockRollupClient {
            sync_status,
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        let factory_state = Arc::new(Mutex::new(DynamicFactoryState::default()));
        let factory: Arc<dyn DisputeGameFactoryClient> =
            DynamicFactory::new(Arc::clone(&factory_state));
        let output_proposer = Arc::new(L1OriginWindowProposer {
            inner: RecordingOutputProposer::new(factory_state, ProposalFault::None),
            head_l1,
            l1_origin_reverts: AtomicUsize::new(0),
        });
        let config = DriverConfig {
            poll_interval: Duration::from_secs(5),
            proposer_address,
            ..Default::default()
        };
        // Built by hand instead of through `build_pipeline` because the dispatcher's L1 client
        // must serve the finalized L1 head used above.
        let intervals = test_fixed_interval_resolver(BLOCK_INTERVAL, BLOCK_INTERVAL);
        let proof_requester: Arc<dyn ProofRequesterProvider> =
            Arc::<MockProofRequester>::clone(&prover);
        let anchor_registry: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::new(MockL1::new(finalized_l1)),
            Arc::new(MockL2),
            Arc::<MockRollupClient>::clone(&rollup),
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
            Arc::clone(&factory),
            Arc::clone(&intervals),
        ));
        let proof_submitter = ProofSubmitter::new(
            Arc::<L1OriginWindowProposer>::clone(&output_proposer) as Arc<dyn OutputProposer>,
            Arc::<MockRollupClient>::clone(&rollup),
            factory,
            Arc::new(MockAggregateVerifier::default().client()),
            Arc::clone(&intervals),
            &config,
        );
        let proof_collector = ProofCollector::new(
            proof_requester,
            rollup,
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        let pipeline = ProvingPipeline::new(
            config,
            proof_dispatcher,
            proof_recovery,
            proof_collector,
            ProposerReadiness::new(),
        );

        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let handle =
            tokio::spawn(async move { pipeline.run(run_cancel, CancellationToken::new()).await });

        tokio::time::sleep(Duration::from_secs(60)).await;
        cancel.cancel();
        handle.await.unwrap().expect("pipeline should stop cleanly on cancel");

        assert_eq!(
            *output_proposer.inner.submitted.lock().unwrap(),
            vec![
                (100, Address::ZERO),
                (200, Address::with_last_byte(1)),
                (300, Address::with_last_byte(2)),
                (400, Address::with_last_byte(3)),
            ]
        );
        assert_eq!(
            output_proposer.l1_origin_reverts.load(Ordering::SeqCst),
            1,
            "only the head aged proof should revert; the stale cohort is purged together"
        );
        assert_eq!(
            *prover.dispatched_l1_heads.lock().unwrap(),
            vec![(100, finalized_l1), (200, finalized_l1), (300, finalized_l1)],
            "aged targets are re-dispatched once with the fresh finalized L1 head while fresh \
             target 400 is reused"
        );
    }

    #[tokio::test]
    async fn test_recovery_loop_flips_readyz_on_consecutive_failures_and_recovers() {
        let (rollup, mut entered_rx, outcome_tx) = SteppedRollupClient::new(0);
        let pipeline = build_pipeline(
            DriverConfig { poll_interval: Duration::from_millis(1), ..Default::default() },
            Arc::new(MockProofRequester::default()),
            Arc::new(rollup),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockOutputProposer::default()),
        );
        let readiness = pipeline.readiness().clone();

        let health_cancel = CancellationToken::new();
        let health_server = HealthServer::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind health server");
        let health_addr = health_server.local_addr();
        let health_handle =
            tokio::spawn(health_server.serve(readiness.ready_flag(), health_cancel.clone()));

        let http_status = |path: &'static str| async move {
            reqwest::get(format!("http://{health_addr}{path}")).await.unwrap().status().as_u16()
        };

        readiness.mark_running();
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let pipeline_handle =
            tokio::spawn(async move { pipeline.run(run_cancel, CancellationToken::new()).await });

        // Wait for tick 1 to enter sync_status; not yet ready.
        tokio::time::timeout(Duration::from_secs(2), entered_rx.wait_for(|&n| n >= 1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(http_status("/readyz").await, 503);
        assert_eq!(http_status("/healthz").await, 200);

        // Tick 1 succeeds -> /readyz becomes 200.
        outcome_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered_rx.wait_for(|&n| n >= 2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(http_status("/readyz").await, 200);

        // Consecutive failures 1 and 2 keep /readyz at 200.
        outcome_tx.send(false).unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered_rx.wait_for(|&n| n >= 3))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(http_status("/readyz").await, 200);

        outcome_tx.send(false).unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered_rx.wait_for(|&n| n >= 4))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(http_status("/readyz").await, 200);

        // 3rd consecutive failure flips /readyz to 503 while /healthz stays 200.
        outcome_tx.send(false).unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered_rx.wait_for(|&n| n >= 5))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(http_status("/readyz").await, 503);
        assert_eq!(http_status("/healthz").await, 200);

        // First healthy tick restores /readyz to 200.
        outcome_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered_rx.wait_for(|&n| n >= 6))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(http_status("/readyz").await, 200);

        // Once marked stopped, a healthy tick does not flip /readyz back to 200.
        readiness.mark_stopped();
        assert_eq!(http_status("/readyz").await, 503);
        outcome_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered_rx.wait_for(|&n| n >= 7))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(http_status("/readyz").await, 503);

        cancel.cancel();
        pipeline_handle.await.unwrap().expect("pipeline should exit cleanly");
        health_cancel.cancel();
        health_handle.await.unwrap().unwrap();
    }
}
