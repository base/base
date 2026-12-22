//! Lookahead execution stage orchestration for the Base payload builder.
//!
//! Runs candidate selection, validity-predicate evaluation, and policy checks on a dedicated scout
//! thread while the build thread follows accepted transactions in order to build the block and
//! drive the parallel state-root task. Direct mode remains untouched when lookahead is disabled.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_evm::{
    Evm,
    block::{BlockExecutionError, BlockExecutor, CommitChanges, GasOutput},
};
use alloy_primitives::{Address, TxHash};
use base_execution_lookahead::{
    LookaheadBlockBuilder, LookaheadBreaker, LookaheadBreakerDecision, LookaheadBuildPath,
    LookaheadConfig, LookaheadConsumer, LookaheadDivergenceCause, LookaheadDrop, LookaheadExecutor,
    LookaheadFailureKind, LookaheadFeed, LookaheadMetrics, LookaheadPolicy, LookaheadProgress,
    LookaheadStopHandle, LookaheadTruncationCause, LookaheadTxMeta, LookaheadWorkerFailure,
    LookaheadWorkerHandle,
};
use base_execution_txpool::{BasePooledTx, DormancyBuild};
use crossbeam_channel::RecvTimeoutError;
use reth_evm::execute::{BlockBuilder, BlockBuilderOutcome, ExecutorTx};
use reth_payload_util::PayloadTransactions;
use reth_storage_api::StateProvider;
use reth_tasks::CancelOnDrop;
use reth_transaction_pool::{PoolTransaction, ValidPoolTransaction};
use reth_trie_common::updates::TrieUpdates;
use revm::state::EvmState;
use tracing::{debug, warn};

use crate::{
    LookaheadCandidates, LookaheadFollowerDivergence, LookaheadFollowerStats,
    LookaheadFollowerStop, ParkablePayloadTransactions,
};

/// Upper bound used when waiting for a scout summary in observe mode with a zero deadline.
pub const DEFAULT_UNBOUNDED_SCOUT_WAIT: Duration = Duration::from_secs(2);

/// Shared runtime state holding the lookahead configuration, worker pool, and circuit breaker.
///
/// Mode and deadline are fixed at startup from CLI flags and Config Service.
#[derive(Debug)]
pub struct LookaheadRuntime {
    config: LookaheadConfig,
    executor: Arc<LookaheadExecutor>,
    breaker: Mutex<LookaheadBreaker>,
    metrics: LookaheadMetrics,
}

impl LookaheadRuntime {
    /// Creates a new lookahead runtime and spawns its scout worker threads.
    pub fn new(config: LookaheadConfig) -> Self {
        let executor = Arc::new(LookaheadExecutor::new(config.max_stuck_workers));
        let breaker = Mutex::new(LookaheadBreaker::new(
            config.breaker_failures,
            config.breaker_cooloff_builds,
        ));
        Self { config, executor, breaker, metrics: LookaheadMetrics }
    }

    /// Returns the immutable lookahead configuration.
    pub const fn config(&self) -> &LookaheadConfig {
        &self.config
    }

    /// Returns `true` when lookahead mode is `Observe` or `Enforce`.
    pub const fn is_enabled(&self) -> bool {
        self.config.is_enabled()
    }

    /// Returns `true` when the circuit breaker is currently open or probing.
    pub fn is_breaker_open(&self) -> bool {
        self.breaker.lock().unwrap_or_else(|e| e.into_inner()).is_open()
    }

    /// Returns the number of currently abandoned/stuck scout workers.
    pub fn stuck_workers(&self) -> usize {
        self.executor.stuck_workers()
    }

    /// Evaluates whether the next build may run on the lookahead path.
    pub fn decide_path(&self) -> LookaheadBuildPath {
        if !self.config.is_enabled() {
            return LookaheadBuildPath::Direct;
        }
        let decision = self.breaker.lock().unwrap_or_else(|e| e.into_inner()).acquire();
        match decision {
            LookaheadBreakerDecision::Allow | LookaheadBreakerDecision::Probe => {
                LookaheadBuildPath::Lookahead
            }
            LookaheadBreakerDecision::SkipBreakerOpen => LookaheadBuildPath::BreakerOpen,
        }
    }

    /// Dispatches a scout job on an idle worker slot.
    pub fn try_spawn<R, F>(&self, job: F) -> Result<LookaheadWorkerHandle<R>, F>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        self.executor.try_spawn(job)
    }

    /// Marks an unfinished scout worker handle as stuck until its job returns.
    pub fn mark_stuck<R>(&self, handle: &LookaheadWorkerHandle<R>) -> bool {
        let transitioned = self.executor.mark_stuck(handle);
        self.metrics.set_stuck_workers(self.executor.stuck_workers());
        transitioned
    }

    /// Records a healthy lookahead build, resetting the circuit breaker.
    pub fn record_success(&self) {
        self.breaker.lock().unwrap_or_else(|e| e.into_inner()).record_success();
        self.metrics.set_breaker_open(false);
        self.metrics.set_stuck_workers(self.executor.stuck_workers());
    }

    /// Records a breaker-eligible failure (panic, setup error, disconnect, or divergence).
    ///
    /// Stalls, stuck workers, and deadline drops must not call this method.
    pub fn record_failure(&self, kind: LookaheadFailureKind) -> bool {
        let opened = self.breaker.lock().unwrap_or_else(|e| e.into_inner()).record_failure(kind);
        self.metrics.record_worker_failure(kind.as_str());
        let is_open = self.is_breaker_open();
        self.metrics.set_breaker_open(is_open);
        if opened {
            warn!(
                target: "payload_builder",
                failure = %kind,
                "lookahead circuit breaker opened; falling back to direct mode"
            );
        }
        opened
    }

    /// Returns a `HalfOpen` probe to `Open` with zero cooloff after an inconclusive build.
    pub fn cancel_probe(&self) {
        self.breaker.lock().unwrap_or_else(|e| e.into_inner()).cancel_probe();
        self.metrics.set_breaker_open(self.is_breaker_open());
    }

    /// Records the execution path selected for a build.
    pub fn record_build_path(&self, path: LookaheadBuildPath) {
        self.metrics.record_build(path);
    }
}

/// Terminal error returned by a scout job before producing a summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookaheadScoutError {
    /// Setup failed before executing candidates (opens the circuit breaker on repeat failure).
    Setup(String),
    /// Execution failed during pre-execution, sequencer transactions, or candidate selection.
    Execution(String),
}

/// Result returned by a completed scout job over the executor's summary channel.
#[derive(Debug)]
pub struct LookaheadScoutOutput {
    /// Transactions dropped by policy during this build.
    pub drops: Vec<LookaheadDrop>,
    /// Observe-mode count of candidates that would have been dropped.
    pub would_drops: u64,
    /// Number of accepted pool candidates committed on the scout.
    pub accepted_count: u64,
    /// Cumulative gas used by accepted pool candidates on the scout.
    pub cumulative_gas_used: u64,
    /// Cumulative DA bytes of accepted pool candidates on the scout.
    pub cumulative_da_bytes: u64,
    /// Whether the scout reached the configured per-build drop cap.
    pub drop_cap_reached: bool,
    /// Permanently rejected pool transaction hashes collected on the scout.
    pub permanently_rejected_txs: Vec<TxHash>,
    /// Unpayable validity transaction hashes collected on the scout.
    pub unpayable_validity_txs: Vec<TxHash>,
    /// Nonce-too-low transaction hashes collected on the scout.
    pub nonce_too_low_txs: Vec<TxHash>,
    /// Dormancy handle owned by the scout during selection, returned for sealing on completion.
    pub dormancy: Option<DormancyBuild>,
    /// Whether the scout observed cancellation on its own cancel handle.
    pub cancelled: bool,
    /// Wall-clock duration spent executing on the scout.
    pub scout_duration: Duration,

impl LookaheadScoutOutput {
    /// Constructs an empty cancelled output when the scout observes a stop or cancel signal.
    pub const fn cancelled(scout_duration: Duration) -> Self {
        Self {
            drops: Vec::new(),
            would_drops: 0,
            accepted_count: 0,
            cumulative_gas_used: 0,
            cumulative_da_bytes: 0,
            drop_cap_reached: false,
            permanently_rejected_txs: Vec::new(),
            unpayable_validity_txs: Vec::new(),
            nonce_too_low_txs: Vec::new(),
            dormancy: None,
            cancelled: true,
            scout_duration,
        }
    }
}
}

/// Evictions and dormancy state stitched back onto the build thread after following the scout.
#[derive(Debug, Default)]
pub struct LookaheadStitchOutcome {
    /// Permanently rejected transaction hashes to evict and cache (empty on strict prefix).
    pub permanently_rejected_txs: Vec<TxHash>,
    /// Unpayable validity transaction hashes to evict (empty on strict prefix).
    pub unpayable_validity_txs: Vec<TxHash>,
    /// Nonce-too-low transaction hashes to prune (empty on strict prefix).
    pub nonce_too_low_txs: Vec<TxHash>,
    /// Dormancy handle to seal with the final block hash (`None` when discarded on strict prefix).
    pub dormancy: Option<DormancyBuild>,
    /// Policy drops recorded by the scout (retained even on strict prefix as timing evidence).
    pub drops: Vec<LookaheadDrop>,
    /// In-flight transaction executing when the scout exceeded the stuck timeout, if any.
    pub stuck_tx: Option<TxHash>,
    /// Whether the build committed fewer transactions than the scout accepted or diverged.
    pub strict_prefix: bool,
}

/// Build-thread handle managing a single scout run and its isolated [`CancelOnDrop`].
#[derive(Debug)]
pub struct LookaheadBuildHandle {
    worker: LookaheadWorkerHandle<Result<LookaheadScoutOutput, LookaheadScoutError>>,
    stop_handle: LookaheadStopHandle,
    scout_cancel: Option<CancelOnDrop>,
    progress: Arc<LookaheadProgress>,
    runtime: Arc<LookaheadRuntime>,
    stuck_timeout: Option<Duration>,
    build_start: Instant,
    finished: bool,
}

impl LookaheadBuildHandle {
    /// Creates a handle for a newly dispatched scout run.
    pub const fn new(
        worker: LookaheadWorkerHandle<Result<LookaheadScoutOutput, LookaheadScoutError>>,
        stop_handle: LookaheadStopHandle,
        scout_cancel: CancelOnDrop,
        progress: Arc<LookaheadProgress>,
        runtime: Arc<LookaheadRuntime>,
        stuck_timeout: Option<Duration>,
        build_start: Instant,
    ) -> Self {
        Self {
            worker,
            stop_handle,
            scout_cancel: Some(scout_cancel),
            progress,
            runtime,
            stuck_timeout,
            build_start,
            finished: false,
        }
    }

    /// Requests cooperative finalization on the scout without touching the build job's cancel token.
    pub fn request_finalization(&self) {
        if let Some(cancel) = &self.scout_cancel {
            cancel.request_finalization();
        }
    }

    /// Signals the scout to stop and cancels its isolated cancel handle.
    pub fn cancel(&mut self) {
        self.stop_handle.stop();
        // Dropping the build thread's clone transitions the scout's CancelOnDrop to CANCELLED.
        self.scout_cancel.take();
    }

    /// Returns the shared progress tracker updated by the scout.
    pub const fn progress(&self) -> &Arc<LookaheadProgress> {
        &self.progress
    }

    /// Stops the scout if still active, collects its summary with a bounded wait, records metrics
    /// and breaker outcomes, and returns the evictions and dormancy handle to apply.
    pub fn finish_and_stitch(
        &mut self,
        follower_stats: &LookaheadFollowerStats,
        gas_divergence: Option<LookaheadFollowerDivergence>,
        job_cancel: &CancelOnDrop,
    ) -> LookaheadStitchOutcome {
        self.finished = true;
        let metrics = LookaheadMetrics;
        self.stop_handle.stop();
        self.scout_cancel.take();

        metrics.record_follower_wait(follower_stats.wait_duration);
        if follower_stats.stalled_at_seal {
            metrics.record_stall();
        }

        let divergence = match follower_stats.stop_reason {
            Some(LookaheadFollowerStop::Diverged(cause)) => Some(cause),
            _ => gas_divergence,
        };
        if let Some(cause) = divergence {
            metrics.record_divergence(map_divergence_cause(cause));
            metrics.record_truncated(LookaheadTruncationCause::Divergence);
        }

        let wait_timeout = self.stuck_timeout.unwrap_or(DEFAULT_UNBOUNDED_SCOUT_WAIT);
        match self.worker.recv_summary_timeout(wait_timeout) {
            Ok(Ok(Ok(output))) => {
                metrics.record_scout_duration(output.scout_duration);
                let total_wait = self.build_start.elapsed();
                metrics.record_lag(total_wait.saturating_sub(output.scout_duration));

                for _ in 0..output.would_drops {
                    metrics.record_would_drop();
                }
                let configured_deadline = self
                    .runtime
                    .config()
                    .is_deadline_enabled()
                    .then_some(self.runtime.config().deadline);
                for drop in &output.drops {
                    metrics.record_drop(drop.reason);
                    if let Some(deadline) = configured_deadline
                        && drop.evm_duration > deadline
                    {
                        metrics.record_overshoot(drop.evm_duration.saturating_sub(deadline));
                    }
                }
                if output.drop_cap_reached {
                    metrics.record_truncated(LookaheadTruncationCause::DropCap);
                }

                let ratio = if output.accepted_count == 0 {
                    1.0
                } else {
                    (follower_stats.committed as f64 / output.accepted_count as f64).clamp(0.0, 1.0)
                };
                metrics.record_fill_ratio(ratio);

                let strict_prefix = follower_stats.committed < output.accepted_count
                    || divergence.is_some()
                    || job_cancel.is_cancelled()
                    || output.cancelled;

                if let Some(cause) = divergence {
                    warn!(
                        target: "payload_builder",
                        cause = %cause,
                        committed = follower_stats.committed,
                        scout_accepted = output.accepted_count,
                        "lookahead follower diverged from scout"
                    );
                    self.runtime.record_failure(LookaheadFailureKind::Divergence);
                } else {
                    self.runtime.record_success();
                }

                if strict_prefix {
                    if output.dormancy.is_some() {
                        metrics.record_dormancy_discard();
                    }
                    if matches!(
                        follower_stats.stop_reason,
                        Some(LookaheadFollowerStop::SealRequested)
                    ) && follower_stats.committed < output.accepted_count
                    {
                        metrics.record_truncated(LookaheadTruncationCause::Seal);
                    }
                    debug!(
                        target: "payload_builder",
                        committed = follower_stats.committed,
                        scout_accepted = output.accepted_count,
                        "lookahead strict prefix; discarding dormancy and skipping scout evictions"
                    );
                    LookaheadStitchOutcome {
                        drops: output.drops,
                        strict_prefix: true,
                        ..Default::default()
                    }
                } else {
                    LookaheadStitchOutcome {
                        permanently_rejected_txs: output.permanently_rejected_txs,
                        unpayable_validity_txs: output.unpayable_validity_txs,
                        nonce_too_low_txs: output.nonce_too_low_txs,
                        dormancy: output.dormancy,
                        drops: output.drops,
                        stuck_tx: None,
                        strict_prefix: false,
                    }
                }
            }
            Ok(Ok(Err(err))) => {
                let failure_kind = match &err {
                    LookaheadScoutError::Setup(_) => LookaheadFailureKind::Setup,
                    LookaheadScoutError::Execution(_) => LookaheadFailureKind::Execution,
                };
                warn!(
                    target: "payload_builder",
                    error = ?err,
                    kind = %failure_kind,
                    "lookahead scout returned an error"
                );
                metrics.record_truncated(LookaheadTruncationCause::Failure);
                self.runtime.record_failure(failure_kind);
                LookaheadStitchOutcome { strict_prefix: true, ..Default::default() }
            }
                warn!(
                    target: "payload_builder",
                    error = ?err,
                    "lookahead scout returned an error"
                );
                metrics.record_truncated(LookaheadTruncationCause::Failure);
                self.runtime.record_failure(LookaheadFailureKind::Setup);
                LookaheadStitchOutcome { strict_prefix: true, ..Default::default() }
            }
            Ok(Err(LookaheadWorkerFailure::Panic(msg))) => {
                warn!(
                    target: "payload_builder",
                    panic = %msg,
                    "lookahead scout panicked"
                );
                metrics.record_truncated(LookaheadTruncationCause::Failure);
                self.runtime.record_failure(LookaheadFailureKind::Panic);
                LookaheadStitchOutcome { strict_prefix: true, ..Default::default() }
            }
            Ok(Err(LookaheadWorkerFailure::Disconnected)) | Err(RecvTimeoutError::Disconnected) => {
                warn!(target: "payload_builder", "lookahead scout channel disconnected");
                metrics.record_truncated(LookaheadTruncationCause::Failure);
                self.runtime.record_failure(LookaheadFailureKind::Disconnected);
                LookaheadStitchOutcome { strict_prefix: true, ..Default::default() }
            }
            Err(RecvTimeoutError::Timeout) => {
                let stuck_tx =
                    self.stuck_timeout.and_then(|timeout| self.progress.stuck_tx(timeout));
                warn!(
                    target: "payload_builder",
                    stuck_tx = ?stuck_tx,
                    "lookahead scout timed out after build; marking worker stuck"
                );
                self.runtime.mark_stuck(&self.worker);
                self.runtime.cancel_probe();
                metrics.record_truncated(LookaheadTruncationCause::Stuck);
                LookaheadStitchOutcome { stuck_tx, strict_prefix: true, ..Default::default() }
            }
        }
    }
}

impl Drop for LookaheadBuildHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
            self.runtime.cancel_probe();
        }
    }
}

/// Shared single-thread slot passing the current candidate handle from [`SlotRecordingTransactions`]
/// to [`ScoutBlockBuilder`] during pool selection.
pub type LookaheadCurrentSlot<T> = Arc<Mutex<Option<Arc<ValidPoolTransaction<T>>>>>;

/// Wraps [`LookaheadCandidates`] on the scout thread and mirrors the current candidate handle into
/// a shared slot so [`ScoutBlockBuilder`] can build metadata and forward accepted items.
#[derive(Debug)]
pub struct SlotRecordingTransactions<I>
where
    I: ParkablePayloadTransactions,
{
    inner: LookaheadCandidates<I>,
    slot: LookaheadCurrentSlot<I::Pooled>,
    drop_cap_flag: Option<Arc<AtomicBool>>,
}

impl<I> SlotRecordingTransactions<I>
where
    I: ParkablePayloadTransactions,
{
    /// Creates a new adapter recording yielded candidates into `slot`.
    pub const fn new(inner: I, slot: LookaheadCurrentSlot<I::Pooled>) -> Self {
        Self { inner: LookaheadCandidates::new(inner), slot, drop_cap_flag: None }
    }

    /// Attaches a flag checked before yielding each candidate so enforce-mode builds stop cleanly
    /// once `max_drops_per_build` is reached.
    #[must_use]
    pub fn with_drop_cap_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.drop_cap_flag = Some(flag);
        self
    }

    /// Unwraps the inner candidate source.
    pub fn into_inner(self) -> I {
        self.inner.into_inner()
    }
}

impl<I> PayloadTransactions for SlotRecordingTransactions<I>
where
    I: ParkablePayloadTransactions,
{
    type Transaction = Arc<ValidPoolTransaction<I::Pooled>>;

    fn next(&mut self, ctx: ()) -> Option<Self::Transaction> {
        if self.drop_cap_flag.as_ref().is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return None;
        }
        let tx = self.inner.next(ctx)?;
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&tx));
        Some(tx)
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.inner.mark_invalid(sender, nonce);
    }
}

impl<I> ParkablePayloadTransactions for SlotRecordingTransactions<I>
where
    I: ParkablePayloadTransactions,
{
    type Pooled = I::Pooled;

    fn park_current(&mut self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.inner.park_current();
    }

    fn mark_current_committed(&mut self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.inner.mark_current_committed();
    }

    fn promote(&mut self, transaction_hash: TxHash) -> bool {
        self.inner.promote(transaction_hash)
    }

    fn discard_parked(&mut self, transaction_hash: TxHash) -> bool {
        self.inner.discard_parked(transaction_hash)
    }

    fn wake_by_state(&mut self, state: &EvmState) -> bool {
        self.inner.wake_by_state(state)
    }
}

/// [`BlockBuilder`] wrapper used on the scout thread so `execute_best_transactions`
/// runs unchanged while pool transactions pass through [`LookaheadBlockBuilder`].
#[derive(Debug)]
pub struct ScoutBlockBuilder<B, P, T>
where
    P: LookaheadPolicy,
    T: PoolTransaction,
{
    adapter: LookaheadBlockBuilder<B, P, Arc<ValidPoolTransaction<T>>>,
    slot: LookaheadCurrentSlot<T>,
    feed_active: bool,
    drop_cap_flag: Option<Arc<AtomicBool>>,
    enforce_mode: bool,
}

impl<B, P, T> ScoutBlockBuilder<B, P, T>
where
    P: LookaheadPolicy,
    T: PoolTransaction,
{
    /// Creates a new scout block builder with policy/feed wrapping initially inactive (so
    /// pre-execution changes and sequencer transactions bypass the feed and policy).
    pub fn new(
        inner: B,
        policy: P,
        consumers: Vec<Arc<dyn LookaheadConsumer>>,
        feed: Option<LookaheadFeed<Arc<ValidPoolTransaction<T>>>>,
        progress: Arc<LookaheadProgress>,
        config: &LookaheadConfig,
        slot: LookaheadCurrentSlot<T>,
    ) -> Self {
        Self {
            adapter: LookaheadBlockBuilder::new(inner, policy, consumers, feed, progress, config),
            slot,
            feed_active: false,
            drop_cap_flag: None,
            enforce_mode: config.mode.is_enforce(),
        }
    }

    /// Attaches a shared flag raised when enforce mode reaches `max_drops_per_build`.
    #[must_use]
    pub fn with_drop_cap_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.drop_cap_flag = Some(flag);
        self
    }

    /// Attaches a cooperative stop token checked when the bounded feed is full.
    pub fn with_stop_token(
        mut self,
        stop_token: base_execution_lookahead::LookaheadStopToken,
    ) -> Self {
        self.adapter = self.adapter.with_stop_token(stop_token);
        self
    }

    /// Enables policy evaluation and accepted-transaction forwarding for pool selection.
    pub const fn enable_feed(&mut self) {
        self.feed_active = true;
    }

    /// Returns a reference to the underlying [`LookaheadBlockBuilder`].
    pub const fn adapter(&self) -> &LookaheadBlockBuilder<B, P, Arc<ValidPoolTransaction<T>>> {
        &self.adapter
    }

    /// Consumes the builder and returns the summary fields collected during the scout run.
    pub fn into_summary(self) -> ScoutSummaryParts {
        let mut adapter = self.adapter;
        let drops = adapter.take_drops();
        ScoutSummaryParts {
            drops,
            would_drops: adapter.would_drops(),
            accepted_count: adapter.accepted_count(),
            cumulative_gas_used: adapter.cumulative_gas_used(),
            cumulative_da_bytes: adapter.cumulative_da_bytes(),
            drop_cap_reached: adapter.drop_cap_reached(),
        }
    }
}

/// Summary fields extracted from [`ScoutBlockBuilder`] once pool selection completes.
#[derive(Debug, Default)]
pub struct ScoutSummaryParts {
    /// Policy drops recorded during the scout run.
    pub drops: Vec<LookaheadDrop>,
    /// Observe-mode count of would-drop candidates.
    pub would_drops: u64,
    /// Number of accepted pool candidates committed on the scout.
    pub accepted_count: u64,
    /// Cumulative gas used across accepted candidates on the scout.
    pub cumulative_gas_used: u64,
    /// Cumulative DA bytes across accepted candidates on the scout.
    pub cumulative_da_bytes: u64,
    /// Whether the scout reached the configured per-build drop cap.
    pub drop_cap_reached: bool,
}

impl<B, P, T> BlockBuilder for ScoutBlockBuilder<B, P, T>
where
    B: BlockBuilder,
    <B::Executor as BlockExecutor>::Evm:
        Evm<Inspector: base_execution_lookahead::LookaheadInspectorControl>,
    P: LookaheadPolicy,
    T: PoolTransaction + BasePooledTx,
{
    type Primitives = B::Primitives;
    type Executor = B::Executor;

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.adapter.inner_mut().apply_pre_execution_changes()
    }

    fn execute_transaction_with_commit_condition(
        &mut self,
        tx: impl ExecutorTx<Self::Executor>,
        f: impl FnOnce(&<Self::Executor as BlockExecutor>::Result) -> CommitChanges,
    ) -> Result<Option<GasOutput>, BlockExecutionError> {
        if !self.feed_active {
            return self.adapter.inner_mut().execute_transaction_with_commit_condition(tx, f);
        }

        let current = self.slot.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(pooled) = current else {
            return self.adapter.inner_mut().execute_transaction_with_commit_condition(tx, f);
        };

        let meta = LookaheadTxMeta {
            tx_hash: *pooled.hash(),
            sender: pooled.sender(),
            nonce: pooled.nonce(),
            gas_limit: pooled.gas_limit(),
            da_bytes: pooled.transaction.estimated_da_size(),
        };

        let outcome = self.adapter.execute_candidate(tx, meta, Some(pooled), f)?;
        if self.enforce_mode
            && self.adapter.drop_cap_reached()
            && let Some(flag) = &self.drop_cap_flag
        {
            flag.store(true, Ordering::Relaxed);
        }
        match outcome {
            base_execution_lookahead::LookaheadExecOutcome::Committed(gas_output) => {
                Ok(Some(gas_output))
            }
            base_execution_lookahead::LookaheadExecOutcome::Dropped(_)
            | base_execution_lookahead::LookaheadExecOutcome::RejectedByCommitCondition => Ok(None),
        }
    }

    fn finish(
        self,
        state_provider: impl StateProvider,
        state_root_precomputed: Option<(alloy_primitives::B256, TrieUpdates)>,
    ) -> Result<BlockBuilderOutcome<Self::Primitives>, BlockExecutionError> {
        self.adapter.into_inner().finish(state_provider, state_root_precomputed)
    }

    fn executor_mut(&mut self) -> &mut Self::Executor {
        self.adapter.inner_mut().executor_mut()
    }

    fn executor(&self) -> &Self::Executor {
        self.adapter.inner().executor()
    }

    fn into_executor(self) -> Self::Executor {
        self.adapter.into_inner().into_executor()
    }
}

const fn map_divergence_cause(cause: LookaheadFollowerDivergence) -> LookaheadDivergenceCause {
    match cause {
        LookaheadFollowerDivergence::Parked => LookaheadDivergenceCause::Parked,
        LookaheadFollowerDivergence::Invalid => LookaheadDivergenceCause::Invalid,
        LookaheadFollowerDivergence::Skipped => LookaheadDivergenceCause::Excluded,
        LookaheadFollowerDivergence::GasMismatch => LookaheadDivergenceCause::GasMismatch,
    }
}

#[cfg(test)]
mod tests {
    use base_execution_lookahead::LookaheadMode;

    use super::*;

    #[test]
    fn runtime_returns_direct_when_mode_is_off() {
        let runtime = LookaheadRuntime::new(LookaheadConfig::default());
        assert!(!runtime.is_enabled());
        assert_eq!(runtime.decide_path(), LookaheadBuildPath::Direct);
        assert!(!runtime.is_breaker_open());
        assert_eq!(runtime.stuck_workers(), 0);
    }

    #[test]
    fn runtime_opens_breaker_only_on_worker_failures() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            breaker_failures: 2,
            breaker_cooloff_builds: 1,
            max_stuck_workers: 1,
            ..LookaheadConfig::default()
        };
        let runtime = LookaheadRuntime::new(config);
        assert_eq!(runtime.decide_path(), LookaheadBuildPath::Lookahead);

        assert!(!runtime.record_failure(LookaheadFailureKind::Panic));
        assert_eq!(runtime.decide_path(), LookaheadBuildPath::Lookahead);

        assert!(runtime.record_failure(LookaheadFailureKind::Disconnected));
        assert!(runtime.is_breaker_open());
        assert_eq!(runtime.decide_path(), LookaheadBuildPath::BreakerOpen);
    }

    #[test]
    fn stitch_discards_dormancy_and_evictions_on_strict_prefix() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            deadline: Duration::from_millis(50),
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config));
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let scout_cancel = CancelOnDrop::default();
        let job_cancel = CancelOnDrop::default();
        let progress = Arc::new(LookaheadProgress::new());

        let worker = runtime
            .try_spawn(|| {
                Ok(LookaheadScoutOutput {
                    drops: vec![],
                    would_drops: 1,
                    accepted_count: 3,
                    cumulative_gas_used: 63_000,
                    cumulative_da_bytes: 300,
                    drop_cap_reached: false,
                    permanently_rejected_txs: vec![TxHash::with_last_byte(1)],
                    unpayable_validity_txs: vec![TxHash::with_last_byte(2)],
                    nonce_too_low_txs: vec![TxHash::with_last_byte(3)],
                    dormancy: None,
                    cancelled: false,
                    scout_duration: Duration::from_millis(5),
                })
            })
            .ok()
            .expect("spawn scout");

        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            scout_cancel,
            progress,
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        );

        let stats = LookaheadFollowerStats {
            yielded: 2,
            committed: 2,
            stop_reason: Some(LookaheadFollowerStop::SealRequested),
            ..Default::default()
        };

        let stitched = handle.finish_and_stitch(&stats, None, &job_cancel);
        assert!(stitched.strict_prefix);
        assert!(stitched.permanently_rejected_txs.is_empty());
        assert!(stitched.unpayable_validity_txs.is_empty());
        assert!(stitched.nonce_too_low_txs.is_empty());

        assert!(stitched.dormancy.is_none());
        assert!(!runtime.is_breaker_open());

    #[test]
    fn stitch_does_not_fail_breaker_on_stopped_scout_output() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            deadline: Duration::from_millis(50),
            breaker_failures: 1,
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config));
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let worker = runtime
            .try_spawn(|| Ok(LookaheadScoutOutput::cancelled(Duration::from_millis(2))))
            .ok()
            .expect("spawn cancelled scout");
        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            CancelOnDrop::default(),
            Arc::new(LookaheadProgress::new()),
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        );
        let stitched = handle.finish_and_stitch(
            &LookaheadFollowerStats::default(),
            None,
            &CancelOnDrop::default(),
        );
        assert!(stitched.strict_prefix);
        assert!(!runtime.is_breaker_open());
    }

    #[test]
    fn stitch_records_setup_and_execution_errors_as_failures() {
        for err in [
            LookaheadScoutError::Setup("provider error".to_owned()),
            LookaheadScoutError::Execution("evm error".to_owned()),
        ] {
            let config = LookaheadConfig {
                mode: LookaheadMode::Observe,
                deadline: Duration::from_millis(50),
                breaker_failures: 1,
                ..LookaheadConfig::default()
            };
            let runtime = Arc::new(LookaheadRuntime::new(config));
            let (stop_handle, _stop_token) = LookaheadStopHandle::new();
            let worker = runtime.try_spawn(move || Err(err)).ok().expect("spawn failing scout");
            let mut handle = LookaheadBuildHandle::new(
                worker,
                stop_handle,
                CancelOnDrop::default(),
                Arc::new(LookaheadProgress::new()),
                Arc::clone(&runtime),
                config.stuck_timeout(),
                Instant::now(),
            );
            let stitched = handle.finish_and_stitch(
                &LookaheadFollowerStats::default(),
                None,
                &CancelOnDrop::default(),
            );
            assert!(stitched.strict_prefix);
            assert!(runtime.is_breaker_open());
        }
    }
    }

    #[test]
    fn runtime_returns_no_worker_when_stuck_cap_reached() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_millis(50),
            max_stuck_workers: 1,
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config));
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(0);
        let (started_tx, started_rx) = crossbeam_channel::bounded::<()>(1);

        let first = runtime
            .try_spawn(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok::<LookaheadScoutOutput, LookaheadScoutError>(LookaheadScoutOutput {
                    drops: vec![],
                    would_drops: 0,
                    accepted_count: 0,
                    cumulative_gas_used: 0,
                    cumulative_da_bytes: 0,
                    drop_cap_reached: false,
                    permanently_rejected_txs: vec![],
                    unpayable_validity_txs: vec![],
                    nonce_too_low_txs: vec![],
                    dormancy: None,
                    cancelled: false,
                    scout_duration: Duration::from_millis(1),
                })
            })
            .ok()
            .expect("spawn first worker");
        started_rx.recv().expect("worker started");
        assert!(runtime.mark_stuck(&first));
        assert_eq!(runtime.stuck_workers(), 1);

        // With max_stuck_workers = 1, the pool has one reserve slot; filling both exhausts it.
        let (release2_tx, release2_rx) = crossbeam_channel::bounded::<()>(0);
        let (started2_tx, started2_rx) = crossbeam_channel::bounded::<()>(1);
        let second = runtime
            .try_spawn(move || {
                let _ = started2_tx.send(());
                let _ = release2_rx.recv();
                Ok::<LookaheadScoutOutput, LookaheadScoutError>(LookaheadScoutOutput {
                    drops: vec![],
                    would_drops: 0,
                    accepted_count: 0,
                    cumulative_gas_used: 0,
                    cumulative_da_bytes: 0,
                    drop_cap_reached: false,
                    permanently_rejected_txs: vec![],
                    unpayable_validity_txs: vec![],
                    nonce_too_low_txs: vec![],
                    dormancy: None,
                    cancelled: false,
                    scout_duration: Duration::from_millis(1),
                })
            })
            .ok()
            .expect("spawn second worker");
        started2_rx.recv().expect("second worker started");
        assert!(runtime.mark_stuck(&second));
        assert_eq!(runtime.stuck_workers(), 2);
        assert!(
            runtime
                .try_spawn(|| Ok::<LookaheadScoutOutput, LookaheadScoutError>(
                    LookaheadScoutOutput {
                        drops: vec![],
                        would_drops: 0,
                        accepted_count: 0,
                        cumulative_gas_used: 0,
                        cumulative_da_bytes: 0,
                        drop_cap_reached: false,
                        permanently_rejected_txs: vec![],
                        unpayable_validity_txs: vec![],
                        nonce_too_low_txs: vec![],
                        dormancy: None,
                        cancelled: false,
                        scout_duration: Duration::ZERO,
                    }
                ))
                .is_err()
        );

        let _ = release_tx.send(());
        let _ = release2_tx.send(());
        let _ = first.recv_summary_timeout(Duration::from_secs(2));
        let _ = second.recv_summary_timeout(Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(2);
        while runtime.stuck_workers() > 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(runtime.stuck_workers(), 0);
    }

    #[test]
    fn finish_and_stitch_returns_stuck_tx_on_timeout_without_opening_breaker() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_millis(15),
            stuck_grace: Duration::from_millis(5),
            breaker_failures: 1,
            max_stuck_workers: 1,
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config));
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let scout_cancel = CancelOnDrop::default();
        let job_cancel = CancelOnDrop::default();
        let progress = Arc::new(LookaheadProgress::new());
        let stuck_hash = TxHash::with_last_byte(0xab);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(0);
        let (started_tx, started_rx) = crossbeam_channel::bounded::<()>(1);
        let worker_progress = Arc::clone(&progress);

        let worker = runtime
            .try_spawn(move || {
                let _guard = base_execution_lookahead::LookaheadProgressGuard::begin(
                    &worker_progress,
                    stuck_hash,
                );
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(LookaheadScoutOutput {
                    drops: vec![],
                    would_drops: 0,
                    accepted_count: 0,
                    cumulative_gas_used: 0,
                    cumulative_da_bytes: 0,
                    drop_cap_reached: false,
                    permanently_rejected_txs: vec![],
                    unpayable_validity_txs: vec![],
                    nonce_too_low_txs: vec![],
                    dormancy: None,
                    cancelled: false,
                    scout_duration: Duration::from_millis(100),
                })
            })
            .ok()
            .expect("spawn scout");
        started_rx.recv().expect("scout started");

        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            scout_cancel,
            progress,
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        );
        let stitched =
            handle.finish_and_stitch(&LookaheadFollowerStats::default(), None, &job_cancel);
        assert!(stitched.strict_prefix);
        assert_eq!(stitched.stuck_tx, Some(stuck_hash));
        assert!(!runtime.is_breaker_open());

        let _ = release_tx.send(());
    }

    #[test]
    fn finish_and_stitch_retains_drops_on_strict_prefix_and_counts_panic() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_millis(50),
            breaker_failures: 1,
            max_stuck_workers: 1,
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config));
        let dropped_hash = TxHash::with_last_byte(0xcd);
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let scout_cancel = CancelOnDrop::default();
        let job_cancel = CancelOnDrop::default();
        let worker = runtime
            .try_spawn(move || {
                Ok(LookaheadScoutOutput {
                    drops: vec![LookaheadDrop {
                        tx_hash: dropped_hash,
                        sender: Address::ZERO,
                        nonce: 7,
                        reason: base_execution_lookahead::LookaheadDropReason::Interrupted,
                        evm_duration: Duration::from_millis(65),
                    }],
                    would_drops: 0,
                    accepted_count: 2,
                    cumulative_gas_used: 42_000,
                    cumulative_da_bytes: 200,
                    drop_cap_reached: true,
                    permanently_rejected_txs: vec![TxHash::with_last_byte(1)],
                    unpayable_validity_txs: vec![],
                    nonce_too_low_txs: vec![],
                    dormancy: None,
                    cancelled: false,
                    scout_duration: Duration::from_millis(70),
                })
            })
            .ok()
            .expect("spawn scout");
        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            scout_cancel,
            Arc::new(LookaheadProgress::new()),
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        );
        let stats = LookaheadFollowerStats {
            yielded: 1,
            committed: 1,
            stop_reason: Some(LookaheadFollowerStop::SealRequested),
            ..Default::default()
        };
        let stitched = handle.finish_and_stitch(&stats, None, &job_cancel);
        assert!(stitched.strict_prefix);
        assert_eq!(stitched.drops.len(), 1);
        assert_eq!(stitched.drops[0].tx_hash, dropped_hash);
        assert!(stitched.permanently_rejected_txs.is_empty());
        assert!(!runtime.is_breaker_open());

        let (stop_handle2, _stop_token2) = LookaheadStopHandle::new();
        let panic_worker = runtime
            .try_spawn(|| -> Result<LookaheadScoutOutput, LookaheadScoutError> {
                panic!("boom");
            })
            .ok()
            .expect("spawn panic scout");
        let mut panic_handle = LookaheadBuildHandle::new(
            panic_worker,
            stop_handle2,
            CancelOnDrop::default(),
            Arc::new(LookaheadProgress::new()),
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        );
        let _ =
            panic_handle.finish_and_stitch(&LookaheadFollowerStats::default(), None, &job_cancel);
        assert!(runtime.is_breaker_open());
    }
}
