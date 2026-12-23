//! Lookahead execution stage orchestration for the Base payload builder.
//!
//! Runs candidate selection, validity-predicate evaluation, and policy checks on a dedicated scout
//! thread while the build thread follows accepted transactions in order to build the block and
//! drive the parallel state-root task. Direct mode remains untouched when lookahead is disabled.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_evm::{
    Evm,
    block::{BlockExecutionError, BlockExecutor, CommitChanges, GasOutput},
};
use alloy_primitives::{Address, TxHash};
use base_execution_lookahead::{
    LookaheadBlockBuilder, LookaheadBreaker, LookaheadBreakerDecision, LookaheadBreakerPermit,
    LookaheadBuildPath, LookaheadConfig, LookaheadConfigError, LookaheadConsumer, LookaheadDrop,
    LookaheadExecutor, LookaheadFailureKind, LookaheadFeed, LookaheadMetrics, LookaheadPolicy,
    LookaheadProgress, LookaheadStopHandle, LookaheadStopToken, LookaheadTruncationCause,
    LookaheadTxMeta, LookaheadWorkerFailure, LookaheadWorkerHandle,
};
use base_execution_txpool::{BasePooledTx, DormancyBuild, ValidityClock};
use crossbeam_channel::Receiver;
use reth_evm::execute::{BlockBuilder, BlockBuilderOutcome, ExecutorTx};
use reth_payload_util::PayloadTransactions;
use reth_storage_api::StateProvider;
use reth_tasks::CancelOnDrop;
use reth_transaction_pool::{PoolTransaction, ValidPoolTransaction};
use reth_trie_common::updates::TrieUpdates;
use revm::state::EvmState;
use tracing::{debug, warn};

use crate::{
    DormancyDisposer, LookaheadCandidates, LookaheadFollowerDivergence, LookaheadFollowerStats,
    LookaheadFollowerStop, LookaheadScoutResult, LookaheadVerdict, ParkablePayloadTransactions,
    PendingScoutOutcome, ScoutDormancy, ScoutPoll, ScoutRun,
};

/// Result of [`LookaheadRuntime::decide_path`], pairing the chosen path with the circuit-breaker
/// admission epoch to pass back when reporting the build's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LookaheadPathDecision {
    /// Execution path selected for this build.
    pub path: LookaheadBuildPath,
    /// Circuit-breaker epoch assigned at admission (ignored when `path` is not `Lookahead`).
    pub epoch: u64,
}

/// Shared runtime state holding the lookahead configuration, worker pool, and circuit breaker.
///
/// Mode and deadline are fixed at startup from CLI flags and Config Service.
#[derive(Debug)]
pub struct LookaheadRuntime {
    config: LookaheadConfig,
    executor: Arc<LookaheadExecutor>,
    breaker: Mutex<LookaheadBreaker>,
    metrics: LookaheadMetrics,
    /// Runs whose worker had not exited when their build finished. Every running scout occupies a
    /// worker slot whether or not it is marked stuck, and admission drains the list, so the worker
    /// count bounds it. Entries are never discarded before their worker exits.
    pending: Mutex<Vec<PendingScoutOutcome>>,
    disposer: DormancyDisposer,
    dormancy_held_builds: AtomicU64,
}

impl LookaheadRuntime {
    /// Creates a new lookahead runtime and spawns its scout worker threads.
    ///
    /// Every construction path goes through this check, so an invalid or unsupported
    /// configuration never reaches a build.
    pub fn new(config: LookaheadConfig) -> Result<Self, LookaheadConfigError> {
        config.validate()?;
        let executor = Arc::new(LookaheadExecutor::new(config.max_stuck_workers));
        let breaker = Mutex::new(LookaheadBreaker::new(
            config.breaker_failures,
            config.breaker_cooloff_builds,
        ));
        Ok(Self {
            config,
            executor,
            breaker,
            metrics: LookaheadMetrics,
            pending: Mutex::new(Vec::new()),
            disposer: DormancyDisposer::new(),
            dormancy_held_builds: AtomicU64::new(0),
        })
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
    ///
    /// Accounts for runs left over from earlier builds first, so a late failure can open the
    /// breaker before this build is admitted.
    pub fn decide_path(&self) -> LookaheadPathDecision {
        if !self.config.is_enabled() {
            return LookaheadPathDecision { path: LookaheadBuildPath::Direct, epoch: 0 };
        }
        self.settle_pending();
        if self.executor.is_at_stuck_cap() {
            return LookaheadPathDecision { path: LookaheadBuildPath::NoWorker, epoch: 0 };
        }
        let LookaheadBreakerPermit { decision, epoch } =
            self.breaker.lock().unwrap_or_else(|e| e.into_inner()).acquire();
        let path = match decision {
            LookaheadBreakerDecision::Allow | LookaheadBreakerDecision::Probe => {
                LookaheadBuildPath::Lookahead
            }
            LookaheadBreakerDecision::SkipBreakerOpen => LookaheadBuildPath::BreakerOpen,
        };
        LookaheadPathDecision { path, epoch }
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
    pub fn record_success(&self, epoch: u64) {
        self.breaker.lock().unwrap_or_else(|e| e.into_inner()).record_success(epoch);
        self.metrics.set_breaker_open(false);
        self.metrics.set_stuck_workers(self.executor.stuck_workers());
    }

    /// Records a breaker-eligible failure (panic, setup error, disconnect, or divergence).
    ///
    /// Stalls, stuck workers, and deadline drops must not call this method.
    pub fn record_failure(&self, kind: LookaheadFailureKind, epoch: u64) -> bool {
        let opened =
            self.breaker.lock().unwrap_or_else(|e| e.into_inner()).record_failure(kind, epoch);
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
    pub fn cancel_probe(&self, epoch: u64) {
        self.breaker.lock().unwrap_or_else(|e| e.into_inner()).cancel_probe(epoch);
        self.metrics.set_breaker_open(self.is_breaker_open());
    }

    /// Records the execution path selected for a build.
    pub fn record_build_path(&self, path: LookaheadBuildPath) {
        self.metrics.record_build(path);
    }

    /// Records a build verdict on the circuit breaker.
    pub fn record_verdict(&self, verdict: LookaheadVerdict, epoch: u64) {
        match verdict {
            LookaheadVerdict::Success => self.record_success(epoch),
            LookaheadVerdict::Inconclusive => self.cancel_probe(epoch),
            LookaheadVerdict::Failure(kind) => {
                self.record_failure(kind, epoch);
            }
        }
    }

    /// Records a failure of a run whose verdict was already recorded.
    ///
    /// The verdict may have moved the breaker to a new epoch, so the failure counts against the
    /// current one instead of being ignored as stale.
    pub fn record_late_failure(&self, kind: LookaheadFailureKind) {
        let epoch = self.breaker.lock().unwrap_or_else(|e| e.into_inner()).epoch();
        self.record_failure(kind, epoch);
    }

    /// Takes the pool's dormancy index with `begin`, and counts the build if it has to go without
    /// the index because an earlier scout still holds it.
    ///
    /// Stopping a scout is cooperative, so nothing bounds how long it keeps the index.
    pub fn begin_dormancy(
        &self,
        begin: impl FnOnce() -> Option<DormancyBuild>,
    ) -> Option<DormancyBuild> {
        // Checked on both sides because the index can be taken or released during `begin`.
        let held = self.scout_holds_dormancy();
        let dormancy = begin();
        if dormancy.is_none() && (held || self.scout_holds_dormancy()) {
            self.dormancy_held_builds.fetch_add(1, Ordering::Relaxed);
            self.metrics.record_dormancy_held();
        }
        dormancy
    }

    /// Returns `true` while the scout of a finished build may still hold the dormancy index.
    pub fn scout_holds_dormancy(&self) -> bool {
        self.disposer.waiting() > 0
            || self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(PendingScoutOutcome::holds_dormancy)
    }

    /// Returns how many builds ran without the dormancy index because a scout still held it.
    pub fn dormancy_held_builds(&self) -> u64 {
        self.dormancy_held_builds.load(Ordering::Relaxed)
    }

    /// Discards an unsealed dormancy index without taking pool locks on the calling thread.
    pub fn dispose_dormancy(&self, index: DormancyBuild) {
        self.disposer.dispose(index);
    }

    /// Retains a run whose worker has not exited yet.
    pub fn retain_pending(&self, pending: PendingScoutOutcome) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).push(pending);
    }

    /// Returns the number of retained runs whose worker has not been seen to exit.
    pub fn pending_outcomes(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Accounts for retained runs whose result or exit has arrived, without blocking.
    pub fn drain_pending(&self) {
        // Polled outside the lock, so accounting for one run never blocks a build retaining another.
        let mut runs = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        runs.retain_mut(|run| !run.poll(self));
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).append(&mut runs);
    }

    /// Drains retained runs, then records the verdicts still held for runs that remain.
    ///
    /// Bounds how long a verdict is held to one build, so an unfinished probe cannot keep the
    /// breaker half-open. A failure that arrives later is still recorded.
    pub fn settle_pending(&self) {
        self.drain_pending();
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for run in pending.iter_mut() {
            run.commit_verdict(self);
        }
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

impl LookaheadScoutError {
    /// Returns the breaker failure kind for this error.
    pub const fn failure_kind(&self) -> LookaheadFailureKind {
        match self {
            Self::Setup(_) => LookaheadFailureKind::Setup,
            Self::Execution(_) => LookaheadFailureKind::Execution,
        }
    }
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
}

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

    /// Records the metrics owned by the scout side of a build that committed `committed` of this
    /// run's transactions. Policy drops are counted per transaction by the metrics consumer.
    pub fn record_metrics(&self, committed: u64) {
        let metrics = LookaheadMetrics;
        metrics.record_scout_duration(self.scout_duration);
        for _ in 0..self.would_drops {
            metrics.record_would_drop();
        }
        if self.drop_cap_reached {
            metrics.record_truncated(LookaheadTruncationCause::DropCap);
        }
        let ratio = if self.accepted_count == 0 {
            1.0
        } else {
            (committed as f64 / self.accepted_count as f64).clamp(0.0, 1.0)
        };
        metrics.record_fill_ratio(ratio);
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
    /// Whether the build committed fewer transactions than the scout accepted or diverged.
    pub strict_prefix: bool,
}

/// Build-thread handle managing a single scout run and its isolated [`CancelOnDrop`].
#[derive(Debug)]
pub struct LookaheadBuildHandle {
    /// Taken when the run is handed to the runtime because its worker has not exited.
    run: Option<ScoutRun>,
    stop_handle: LookaheadStopHandle,
    scout_cancel: Option<CancelOnDrop>,
    progress: Arc<LookaheadProgress>,
    runtime: Arc<LookaheadRuntime>,
    stuck_timeout: Option<Duration>,
    build_start: Instant,
    breaker_epoch: u64,
    dormancy: ScoutDormancy,
    finished: bool,
}

impl LookaheadBuildHandle {
    /// Creates a handle for a newly dispatched scout run.
    pub fn new(
        worker: LookaheadWorkerHandle<LookaheadScoutResult>,
        stop_handle: LookaheadStopHandle,
        scout_cancel: CancelOnDrop,
        progress: Arc<LookaheadProgress>,
        runtime: Arc<LookaheadRuntime>,
        stuck_timeout: Option<Duration>,
        build_start: Instant,
    ) -> Self {
        Self {
            run: Some(ScoutRun { worker, published: None }),
            stop_handle,
            scout_cancel: Some(scout_cancel),
            progress,
            runtime,
            stuck_timeout,
            build_start,
            breaker_epoch: 0,
            dormancy: ScoutDormancy::default(),
            finished: false,
        }
    }

    /// Sets the breaker epoch that guards probe cancellation for this scout run.
    pub const fn with_breaker_epoch(mut self, breaker_epoch: u64) -> Self {
        self.breaker_epoch = breaker_epoch;
        self
    }

    /// Sets the flag recording whether the scout opened the dormancy filter.
    pub fn with_dormancy_started(mut self, dormancy_started: Arc<AtomicBool>) -> Self {
        self.dormancy.started = dormancy_started;
        self
    }

    /// Sets the channel on which the scout publishes its result before closing the feed.
    pub fn with_published(mut self, published: Receiver<LookaheadScoutResult>) -> Self {
        if let Some(run) = &mut self.run {
            run.published = Some(published);
        }
        self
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

    /// Hands the run to the runtime so its result and exit are accounted for later.
    pub fn retain_run(
        &mut self,
        committed: u64,
        outcome_received: bool,
        verdict: Option<LookaheadVerdict>,
        failed: bool,
    ) {
        if let Some(run) = self.run.take() {
            self.runtime.retain_pending(PendingScoutOutcome {
                run,
                dormancy: std::mem::take(&mut self.dormancy),
                committed,
                breaker_epoch: self.breaker_epoch,
                outcome_received,
                verdict,
                verdict_recorded: verdict.is_none(),
                failed,
            });
        }
    }

    /// Stops the scout if still active, polls its result without waiting so sealing is never
    /// delayed, records metrics and breaker outcomes, and returns evictions and dormancy state.
    ///
    /// Only this build's run is handled here. Runs left over from earlier builds wait for the next
    /// [`LookaheadRuntime::decide_path`], so they cannot delay sealing either.
    ///
    /// A run whose worker has not exited is retained by the runtime. Its verdict is held back
    /// because a late failure would replace it.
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
        let mut verdict = LookaheadVerdict::Inconclusive;
        if let Some(cause) = divergence {
            warn!(
                target: "payload_builder",
                cause = %cause,
                committed = follower_stats.committed,
                "lookahead follower diverged from scout"
            );
            metrics.record_divergence(cause.metric_cause());
            metrics.record_truncated(LookaheadTruncationCause::Divergence);
            verdict = LookaheadVerdict::Failure(LookaheadFailureKind::Divergence);
        }

        let ScoutPoll { outcome, exit } =
            self.run.as_ref().map_or(ScoutPoll { outcome: None, exit: None }, ScoutRun::poll);
        let outcome_received = outcome.is_some();
        let mut stuck = false;
        let mut stitched = LookaheadStitchOutcome { strict_prefix: true, ..Default::default() };
        match outcome {
            Some(Ok(output)) => {
                output.record_metrics(follower_stats.committed);
                metrics
                    .record_lag(self.build_start.elapsed().saturating_sub(output.scout_duration));
                let truncated = follower_stats.committed < output.accepted_count;
                if divergence.is_none()
                    && !truncated
                    && !output.cancelled
                    && !job_cancel.is_cancelled()
                    && follower_stats.stop_reason == Some(LookaheadFollowerStop::ScoutFinished)
                {
                    verdict = LookaheadVerdict::Success;
                }
                if truncated
                    && follower_stats.stop_reason == Some(LookaheadFollowerStop::SealRequested)
                {
                    metrics.record_truncated(LookaheadTruncationCause::Seal);
                }
                stitched.drops = output.drops;
                if truncated
                    || divergence.is_some()
                    || job_cancel.is_cancelled()
                    || output.cancelled
                {
                    debug!(
                        target: "payload_builder",
                        committed = follower_stats.committed,
                        scout_accepted = output.accepted_count,
                        "lookahead strict prefix; discarding dormancy and skipping scout evictions"
                    );
                    if let Some(index) = output.dormancy {
                        self.runtime.dispose_dormancy(index);
                    }
                } else {
                    // The build thread now owns the index and seals it with the block.
                    self.dormancy.accounted = true;
                    stitched.strict_prefix = false;
                    stitched.permanently_rejected_txs = output.permanently_rejected_txs;
                    stitched.unpayable_validity_txs = output.unpayable_validity_txs;
                    stitched.nonce_too_low_txs = output.nonce_too_low_txs;
                    stitched.dormancy = output.dormancy;
                }
            }
            Some(Err(error)) => {
                warn!(
                    target: "payload_builder",
                    error = ?error,
                    "lookahead scout returned an error"
                );
                metrics.record_truncated(LookaheadTruncationCause::Failure);
                verdict = LookaheadVerdict::Failure(error.failure_kind());
            }
            None if exit.is_none() => {
                let stuck_tx =
                    self.stuck_timeout.and_then(|timeout| self.progress.stuck_tx(timeout));
                stuck = stuck_tx.is_some()
                    || follower_stats.stop_reason == Some(LookaheadFollowerStop::ScoutStuck);
                if stuck {
                    warn!(
                        target: "payload_builder",
                        stuck_tx = ?stuck_tx,
                        "lookahead scout exceeded stuck timeout; marking worker stuck"
                    );
                    if let Some(run) = &self.run {
                        self.runtime.mark_stuck(&run.worker);
                    }
                    metrics.record_truncated(LookaheadTruncationCause::Stuck);
                } else if follower_stats.stop_reason == Some(LookaheadFollowerStop::SealRequested) {
                    metrics.record_truncated(LookaheadTruncationCause::Seal);
                }
            }
            None => {}
        }
        match &exit {
            Some(Err(LookaheadWorkerFailure::Panic(message))) => {
                warn!(
                    target: "payload_builder",
                    panic = %message,
                    "lookahead scout panicked"
                );
                if !outcome_received {
                    metrics.record_truncated(LookaheadTruncationCause::Failure);
                }
                verdict = LookaheadVerdict::Failure(LookaheadFailureKind::Panic);
            }
            Some(Err(LookaheadWorkerFailure::Disconnected)) if !outcome_received => {
                warn!(target: "payload_builder", "lookahead scout channel disconnected");
                metrics.record_truncated(LookaheadTruncationCause::Failure);
                verdict = LookaheadVerdict::Failure(LookaheadFailureKind::Disconnected);
            }
            Some(Err(LookaheadWorkerFailure::Disconnected) | Ok(())) | None => {}
        }

        if stitched.strict_prefix {
            self.dormancy.record_discard_once();
        }
        let failed = matches!(verdict, LookaheadVerdict::Failure(_));
        // A stuck worker may never exit, so its verdict cannot be held back.
        let held = exit.is_none() && !failed && !stuck;
        if !held {
            self.runtime.record_verdict(verdict, self.breaker_epoch);
        }
        if exit.is_none() {
            self.retain_run(
                follower_stats.committed,
                outcome_received,
                held.then_some(verdict),
                failed,
            );
        }
        stitched
    }
}

impl Drop for LookaheadBuildHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
            self.dormancy.record_discard_once();
            self.retain_run(0, false, Some(LookaheadVerdict::Inconclusive), false);
        }
    }
}

/// Shared single-thread slot passing the current candidate handle from [`SlotRecordingTransactions`]
/// to [`ScoutBlockBuilder`] during pool selection.
pub type LookaheadCurrentSlot<T> = Arc<Mutex<Option<Arc<ValidPoolTransaction<T>>>>>;

/// Validity consideration indexes the scout assigned, keyed by transaction hash.
///
/// The follower sees only accepted transactions, so it cannot count considered candidates itself.
/// Each index is stored before its transaction enters the feed.
#[derive(Debug, Default, Clone)]
pub struct LookaheadConsiderations(Arc<Mutex<HashMap<TxHash, u64>>>);

impl LookaheadConsiderations {
    /// Stores the index assigned to `tx_hash`.
    pub fn insert(&self, tx_hash: TxHash, index: u64) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(tx_hash, index);
    }

    /// Returns the index the scout assigned to `tx_hash`.
    pub fn get(&self, tx_hash: &TxHash) -> Option<u64> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get(tx_hash).copied()
    }
}

/// Wraps [`LookaheadCandidates`] on the scout thread and mirrors the current candidate handle into
/// a shared slot so [`ScoutBlockBuilder`] can build metadata and forward accepted items.
#[derive(Debug)]
pub struct SlotRecordingTransactions<I>
where
    I: ParkablePayloadTransactions,
{
    inner: LookaheadCandidates<I>,
    slot: LookaheadCurrentSlot<I::Pooled>,
    considerations: LookaheadConsiderations,
}

impl<I> SlotRecordingTransactions<I>
where
    I: ParkablePayloadTransactions,
{
    /// Creates a new adapter recording yielded candidates into `slot`.
    pub fn new(inner: I, slot: LookaheadCurrentSlot<I::Pooled>) -> Self {
        Self {
            inner: LookaheadCandidates::new(inner),
            slot,
            considerations: LookaheadConsiderations::default(),
        }
    }

    /// Shares validity consideration indexes with the follower through `considerations`.
    pub fn with_considerations(mut self, considerations: LookaheadConsiderations) -> Self {
        self.considerations = considerations;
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

    fn mark_current_skipped(&mut self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.inner.mark_current_skipped();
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

    fn set_validity_clock(&mut self, clock: ValidityClock) {
        self.inner.set_validity_clock(clock);
    }

    fn set_consideration_index(&mut self, index: u64) {
        let slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = slot.as_ref() {
            self.considerations.insert(*current.hash(), index);
        }
        drop(slot);
        self.inner.set_consideration_index(index);
    }

    fn consideration_index(&self) -> Option<u64> {
        self.inner.consideration_index()
    }

    fn check_committed_gas(&mut self, cumulative_gas: u64) {
        self.inner.check_committed_gas(cumulative_gas);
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
        feed: Option<(LookaheadFeed<Arc<ValidPoolTransaction<T>>>, LookaheadStopToken)>,
        progress: Arc<LookaheadProgress>,
        config: &LookaheadConfig,
        slot: LookaheadCurrentSlot<T>,
    ) -> Self {
        Self {
            adapter: LookaheadBlockBuilder::new(inner, policy, consumers, feed, progress, config),
            slot,
            feed_active: false,
        }
    }

    /// Enables policy evaluation and accepted-transaction forwarding for pool selection.
    pub const fn enable_feed(&mut self) {
        self.feed_active = true;
    }

    /// Returns a reference to the underlying [`LookaheadBlockBuilder`].
    pub const fn adapter(&self) -> &LookaheadBlockBuilder<B, P, Arc<ValidPoolTransaction<T>>> {
        &self.adapter
    }

    /// Takes the summary fields collected during the scout run.
    ///
    /// Borrows the builder so the feed stays open until the scout has published its result.
    pub fn take_summary(&mut self) -> ScoutSummaryParts {
        // Read before the drops are taken, because the cap is derived from their count.
        let drop_cap_reached = self.adapter.drop_cap_reached();
        ScoutSummaryParts {
            drops: self.adapter.take_drops(),
            would_drops: self.adapter.would_drops(),
            accepted_count: self.adapter.accepted_count(),
            cumulative_gas_used: self.adapter.cumulative_gas_used(),
            cumulative_da_bytes: self.adapter.cumulative_da_bytes(),
            drop_cap_reached,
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

        match self.adapter.execute_candidate(tx, meta, Some(pooled), f)? {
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

#[cfg(test)]
mod tests {
    use base_execution_lookahead::LookaheadMode;
    use metrics_exporter_prometheus::PrometheusBuilder;

    use super::*;

    fn read_counter(rendered: &str, name: &str) -> u64 {
        rendered
            .lines()
            .find_map(|line| {
                let (metric, value) = line.split_once(' ')?;
                (metric == name).then(|| value.trim().parse::<u64>().ok()).flatten()
            })
            .unwrap_or(0)
    }

    #[test]
    fn runtime_rejects_invalid_and_unsupported_configs() {
        let observe =
            LookaheadConfig { mode: LookaheadMode::Observe, ..LookaheadConfig::default() };
        for (config, expected) in [
            (
                LookaheadConfig { mode: LookaheadMode::Enforce, ..observe },
                LookaheadConfigError::EnforceUnsupported,
            ),
            (
                LookaheadConfig { deadline_check_interval_steps: 0, ..observe },
                LookaheadConfigError::ZeroDeadlineCheckIntervalSteps,
            ),
            (
                LookaheadConfig { queue_capacity: 0, ..observe },
                LookaheadConfigError::ZeroQueueCapacity,
            ),
            (
                LookaheadConfig { breaker_failures: 0, ..observe },
                LookaheadConfigError::ZeroBreakerFailures,
            ),
            (
                LookaheadConfig { max_stuck_workers: 0, ..observe },
                LookaheadConfigError::ZeroMaxStuckWorkers,
            ),
        ] {
            assert_eq!(LookaheadRuntime::new(config).unwrap_err(), expected);
        }
    }

    #[test]
    fn runtime_returns_direct_when_mode_is_off() {
        let runtime =
            LookaheadRuntime::new(LookaheadConfig::default()).expect("valid lookahead config");
        assert!(!runtime.is_enabled());
        assert_eq!(runtime.decide_path().path, LookaheadBuildPath::Direct);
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
        let runtime = LookaheadRuntime::new(config).expect("valid lookahead config");
        let d1 = runtime.decide_path();
        assert_eq!(d1.path, LookaheadBuildPath::Lookahead);

        assert!(!runtime.record_failure(LookaheadFailureKind::Panic, d1.epoch));
        let d2 = runtime.decide_path();
        assert_eq!(d2.path, LookaheadBuildPath::Lookahead);

        assert!(runtime.record_failure(LookaheadFailureKind::Disconnected, d2.epoch));
        assert!(runtime.is_breaker_open());
        assert_eq!(runtime.decide_path().path, LookaheadBuildPath::BreakerOpen);
    }

    #[test]
    fn stitch_discards_dormancy_and_evictions_on_strict_prefix() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            deadline: Duration::from_millis(50),
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config).expect("valid lookahead config"));
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let scout_cancel = CancelOnDrop::default();
        let job_cancel = CancelOnDrop::default();
        let progress = Arc::new(LookaheadProgress::new());
        let epoch = runtime.decide_path().epoch;
        let dormancy_started = Arc::new(AtomicBool::new(true));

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

        // Wait for the fast test scout to return before calling non-blocking stitch.
        let deadline = Instant::now() + Duration::from_secs(1);
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::yield_now();
        }

        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            scout_cancel,
            progress,
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        )
        .with_breaker_epoch(epoch)
        .with_dormancy_started(dormancy_started);

        let stats = LookaheadFollowerStats {
            yielded: 2,
            committed: 2,
            stop_reason: Some(LookaheadFollowerStop::SealRequested),
            ..Default::default()
        };

        let recorder = PrometheusBuilder::new().build_recorder();
        let prometheus_handle = recorder.handle();
        let stitched = metrics::with_local_recorder(&recorder, || {
            handle.finish_and_stitch(&stats, None, &job_cancel)
        });
        assert!(stitched.strict_prefix);
        assert!(stitched.permanently_rejected_txs.is_empty());
        assert!(stitched.unpayable_validity_txs.is_empty());
        assert!(stitched.nonce_too_low_txs.is_empty());
        assert!(stitched.dormancy.is_none());
        assert!(!runtime.is_breaker_open());
        assert_eq!(
            read_counter(
                &prometheus_handle.render(),
                "base_builder_lookahead_dormancy_discards_total",
            ),
            1
        );
    }

    #[test]
    fn stitch_does_not_fail_breaker_on_stopped_scout_output() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            deadline: Duration::from_millis(50),
            breaker_failures: 1,
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config).expect("valid lookahead config"));
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let epoch = runtime.decide_path().epoch;
        let worker = runtime
            .try_spawn(|| Ok(LookaheadScoutOutput::cancelled(Duration::from_millis(2))))
            .ok()
            .expect("spawn cancelled scout");
        let deadline = Instant::now() + Duration::from_secs(1);
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            CancelOnDrop::default(),
            Arc::new(LookaheadProgress::new()),
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        )
        .with_breaker_epoch(epoch);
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
            let runtime = Arc::new(LookaheadRuntime::new(config).expect("valid lookahead config"));
            let (stop_handle, _stop_token) = LookaheadStopHandle::new();
            let epoch = runtime.decide_path().epoch;
            let worker = runtime.try_spawn(move || Err(err)).ok().expect("spawn failing scout");
            let deadline = Instant::now() + Duration::from_secs(1);
            while !worker.is_finished() && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let mut handle = LookaheadBuildHandle::new(
                worker,
                stop_handle,
                CancelOnDrop::default(),
                Arc::new(LookaheadProgress::new()),
                Arc::clone(&runtime),
                config.stuck_timeout(),
                Instant::now(),
            )
            .with_breaker_epoch(epoch)
            .with_dormancy_started(Arc::new(AtomicBool::new(true)));
            let recorder = PrometheusBuilder::new().build_recorder();
            let prometheus_handle = recorder.handle();
            let stitched = metrics::with_local_recorder(&recorder, || {
                handle.finish_and_stitch(
                    &LookaheadFollowerStats::default(),
                    None,
                    &CancelOnDrop::default(),
                )
            });
            assert!(stitched.strict_prefix);
            assert!(runtime.is_breaker_open());
            assert_eq!(
                read_counter(
                    &prometheus_handle.render(),
                    "base_builder_lookahead_dormancy_discards_total",
                ),
                1
            );
        }
    }

    #[test]
    fn finish_and_stitch_returns_immediately_for_blocked_scout_and_counts_dormancy_discard() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            deadline: Duration::from_secs(5),
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config).expect("valid lookahead config"));
        let (stop_handle, stop_token) = LookaheadStopHandle::new();
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(0);
        let epoch = runtime.decide_path().epoch;
        let worker = runtime
            .try_spawn(move || {
                let _ = gate_rx.recv();
                let _ = stop_token.is_stopped();
                Ok(LookaheadScoutOutput::cancelled(Duration::from_millis(10)))
            })
            .ok()
            .expect("spawn blocked scout");
        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            CancelOnDrop::default(),
            Arc::new(LookaheadProgress::new()),
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        )
        .with_breaker_epoch(epoch)
        .with_dormancy_started(Arc::new(AtomicBool::new(true)));
        let stats = LookaheadFollowerStats {
            stop_reason: Some(LookaheadFollowerStop::SealRequested),
            ..Default::default()
        };
        let recorder = PrometheusBuilder::new().build_recorder();
        let prometheus_handle = recorder.handle();
        let start = Instant::now();
        let stitched = metrics::with_local_recorder(&recorder, || {
            handle.finish_and_stitch(&stats, None, &CancelOnDrop::default())
        });
        assert!(start.elapsed() < Duration::from_millis(100));
        assert!(stitched.strict_prefix);
        assert_eq!(
            read_counter(
                &prometheus_handle.render(),
                "base_builder_lookahead_dormancy_discards_total",
            ),
            1
        );
        // Release the blocked scout thread so the worker slot is reclaimed cleanly.
        let _ = gate_tx.send(());
    }

    #[test]
    fn stitch_counts_dormancy_discard_once_on_scout_panic() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            deadline: Duration::from_millis(50),
            breaker_failures: 1,
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config).expect("valid lookahead config"));
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let epoch = runtime.decide_path().epoch;
        let worker = runtime
            .try_spawn(|| -> Result<LookaheadScoutOutput, LookaheadScoutError> {
                panic!("intentional scout test panic");
            })
            .ok()
            .expect("spawn panicking scout");
        let deadline = Instant::now() + Duration::from_secs(1);
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            CancelOnDrop::default(),
            Arc::new(LookaheadProgress::new()),
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        )
        .with_breaker_epoch(epoch)
        .with_dormancy_started(Arc::new(AtomicBool::new(true)));
        let recorder = PrometheusBuilder::new().build_recorder();
        let prometheus_handle = recorder.handle();
        let stitched = metrics::with_local_recorder(&recorder, || {
            handle.finish_and_stitch(
                &LookaheadFollowerStats::default(),
                None,
                &CancelOnDrop::default(),
            )
        });
        assert!(stitched.strict_prefix);
        assert!(runtime.is_breaker_open());
        assert_eq!(
            read_counter(
                &prometheus_handle.render(),
                "base_builder_lookahead_dormancy_discards_total",
            ),
            1
        );
    }

    #[test]
    fn dormancy_taken_after_stitch_is_counted_once_when_worker_exits() {
        let runtime = Arc::new(
            LookaheadRuntime::new(LookaheadConfig {
                mode: LookaheadMode::Observe,
                ..LookaheadConfig::default()
            })
            .expect("valid lookahead config"),
        );
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(0);
        let started = Arc::new(AtomicBool::new(false));
        let scout_started = Arc::clone(&started);
        let epoch = runtime.decide_path().epoch;
        let worker = runtime
            .try_spawn(move || {
                let _ = gate_rx.recv();
                scout_started.store(true, Ordering::Release);
                Ok(LookaheadScoutOutput::cancelled(Duration::from_millis(1)))
            })
            .ok()
            .expect("spawn blocked scout");
        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            CancelOnDrop::default(),
            Arc::new(LookaheadProgress::new()),
            Arc::clone(&runtime),
            None,
            Instant::now(),
        )
        .with_breaker_epoch(epoch)
        .with_dormancy_started(started);
        let recorder = PrometheusBuilder::new().build_recorder();
        let prometheus_handle = recorder.handle();
        let discards = || {
            read_counter(
                &prometheus_handle.render(),
                "base_builder_lookahead_dormancy_discards_total",
            )
        };
        metrics::with_local_recorder(&recorder, || {
            handle.finish_and_stitch(
                &LookaheadFollowerStats::default(),
                None,
                &CancelOnDrop::default(),
            );
            assert_eq!(discards(), 0, "the scout has not taken the index yet");
            drop(gate_tx);
            let give_up = Instant::now() + Duration::from_secs(10);
            while runtime.pending_outcomes() > 0 {
                assert!(Instant::now() < give_up, "scout worker must exit");
                runtime.drain_pending();
                std::thread::yield_now();
            }
            runtime.drain_pending();
            assert_eq!(discards(), 1);
        });
    }

    fn observe_runtime(max_stuck_workers: usize, breaker_failures: usize) -> Arc<LookaheadRuntime> {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            max_stuck_workers,
            breaker_failures,
            breaker_cooloff_builds: 0,
            ..LookaheadConfig::default()
        };
        Arc::new(LookaheadRuntime::new(config).expect("valid lookahead config"))
    }

    /// Result of a scout that accepted three transactions.
    fn finished_output(dormancy: Option<DormancyBuild>) -> LookaheadScoutOutput {
        LookaheadScoutOutput {
            accepted_count: 3,
            cancelled: false,
            dormancy,
            ..LookaheadScoutOutput::cancelled(Duration::from_millis(5))
        }
    }

    /// Starts a run that has published `published` but whose worker returns, or panics, only once
    /// the returned sender is used or dropped.
    fn gated_run(
        runtime: &Arc<LookaheadRuntime>,
        published: Option<LookaheadScoutResult>,
        panics: bool,
    ) -> (LookaheadBuildHandle, crossbeam_channel::Sender<()>) {
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(1);
        let (publish_tx, publish_rx) = crossbeam_channel::bounded(1);
        if let Some(result) = published {
            publish_tx.send(result).expect("publish scout result");
        }
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let epoch = runtime.decide_path().epoch;
        let worker = runtime
            .try_spawn(move || {
                let _publish_tx = publish_tx;
                let _ = gate_rx.recv();
                assert!(!panics, "intentional scout test panic");
                Ok(LookaheadScoutOutput::cancelled(Duration::ZERO))
            })
            .ok()
            .expect("spawn gated scout");
        let handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            CancelOnDrop::default(),
            Arc::new(LookaheadProgress::new()),
            Arc::clone(runtime),
            None,
            Instant::now(),
        )
        .with_breaker_epoch(epoch)
        .with_published(publish_rx);
        (handle, gate_tx)
    }

    fn finish(
        handle: &mut LookaheadBuildHandle,
        committed: u64,
        stop_reason: LookaheadFollowerStop,
    ) -> LookaheadStitchOutcome {
        let stats = LookaheadFollowerStats {
            yielded: committed,
            committed,
            stop_reason: Some(stop_reason),
            ..Default::default()
        };
        handle.finish_and_stitch(&stats, None, &CancelOnDrop::default())
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let give_up = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < give_up, "timed out waiting until {what}");
            std::thread::yield_now();
        }
    }

    fn settle(runtime: &LookaheadRuntime) {
        wait_until("every scout has exited", || {
            runtime.settle_pending();
            runtime.pending_outcomes() == 0
        });
    }

    #[test]
    fn feed_closed_without_result_is_not_a_clean_finish() {
        let runtime = observe_runtime(2, 1);
        let (mut handle, gate) = gated_run(&runtime, None, true);
        let stitched = finish(&mut handle, 0, LookaheadFollowerStop::ScoutDisconnected);
        assert!(stitched.strict_prefix);
        assert!(!runtime.is_breaker_open(), "the outcome is unknown until the worker exits");
        drop(gate);
        settle(&runtime);
        assert!(runtime.is_breaker_open());
    }

    #[test]
    fn published_error_reaches_breaker_before_worker_exits() {
        let runtime = observe_runtime(2, 1);
        let error = LookaheadScoutError::Setup("provider error".to_owned());
        let (mut handle, _gate) = gated_run(&runtime, Some(Err(error)), false);
        let stitched = finish(&mut handle, 0, LookaheadFollowerStop::ScoutDisconnected);
        assert!(stitched.strict_prefix);
        assert_eq!(runtime.pending_outcomes(), 1, "the worker is still running");
        assert!(runtime.is_breaker_open());
    }

    #[rstest::rstest]
    #[case::whole_feed(3, LookaheadFollowerStop::ScoutFinished, true)]
    #[case::sealed_early(1, LookaheadFollowerStop::SealRequested, false)]
    #[case::sealed_before_feed_closed(3, LookaheadFollowerStop::SealRequested, false)]
    #[case::stuck(3, LookaheadFollowerStop::ScoutStuck, false)]
    fn probe_succeeds_only_after_following_whole_feed(
        #[case] committed: u64,
        #[case] stop_reason: LookaheadFollowerStop,
        #[case] closes_breaker: bool,
    ) {
        let runtime = observe_runtime(2, 1);
        runtime.record_failure(LookaheadFailureKind::Panic, runtime.decide_path().epoch);
        let (mut handle, gate) = gated_run(&runtime, Some(Ok(finished_output(None))), false);
        finish(&mut handle, committed, stop_reason);
        drop(gate);
        settle(&runtime);
        assert_eq!(!runtime.is_breaker_open(), closes_breaker);
    }

    #[test]
    fn result_arriving_after_seal_is_inconclusive() {
        let runtime = observe_runtime(2, 1);
        runtime.record_failure(LookaheadFailureKind::Panic, runtime.decide_path().epoch);
        let (mut handle, gate) = gated_run(&runtime, None, false);
        let (publish_tx, publish_rx) = crossbeam_channel::bounded(1);
        handle = handle.with_published(publish_rx);
        finish(&mut handle, 3, LookaheadFollowerStop::SealRequested);
        publish_tx.send(Ok(finished_output(None))).expect("publish late result");
        drop(gate);
        settle(&runtime);
        assert!(runtime.is_breaker_open(), "a late result must not close the breaker");
    }

    #[test]
    fn panic_after_recorded_success_reopens_breaker() {
        let runtime = observe_runtime(2, 1);
        runtime.record_failure(LookaheadFailureKind::Panic, runtime.decide_path().epoch);
        let (mut handle, gate) = gated_run(&runtime, Some(Ok(finished_output(None))), true);
        finish(&mut handle, 3, LookaheadFollowerStop::ScoutFinished);
        runtime.settle_pending();
        assert!(!runtime.is_breaker_open(), "the probe succeeded");
        drop(gate);
        settle(&runtime);
        assert!(runtime.is_breaker_open());
    }

    #[test]
    fn stitch_leaves_earlier_runs_to_the_next_admission() {
        let runtime = observe_runtime(2, 1);
        let (mut earlier, gate) = gated_run(&runtime, None, true);
        finish(&mut earlier, 0, LookaheadFollowerStop::SealRequested);
        let (mut current, _current_gate) =
            gated_run(&runtime, Some(Ok(finished_output(None))), false);
        drop(gate);
        wait_until("the earlier scout has exited", || runtime.executor.idle_workers() == 2);

        finish(&mut current, 3, LookaheadFollowerStop::ScoutFinished);
        assert_eq!(runtime.pending_outcomes(), 2);
        assert!(!runtime.is_breaker_open());
        runtime.decide_path();
        assert_eq!(runtime.pending_outcomes(), 1);
        assert!(runtime.is_breaker_open());
    }

    #[rstest::rstest]
    #[case::on_time(true)]
    #[case::late(false)]
    fn unsealed_dormancy_is_discarded_off_the_build_thread(#[case] on_time: bool) {
        let runtime = observe_runtime(2, 1);
        let (discard_tx, discard_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(0);
        let index = DormancyBuild::new(1, ValidityClock::new(Duration::ZERO), move |sealed| {
            assert!(sealed.is_none());
            let _ = discard_tx.send(std::thread::current().id());
            let _ = release_rx.recv();
        });
        let (mut handle, gate) = gated_run(&runtime, None, false);
        let (publish_tx, publish_rx) = crossbeam_channel::bounded(1);
        handle = handle.with_published(publish_rx);
        let mut index = Some(index);
        if on_time {
            publish_tx.send(Ok(finished_output(index.take()))).expect("publish result");
        }
        let stitched = finish(&mut handle, 1, LookaheadFollowerStop::SealRequested);
        assert!(stitched.dormancy.is_none());
        if index.is_some() {
            publish_tx.send(Ok(finished_output(index.take()))).expect("publish late result");
        }
        drop(gate);
        // Returns although the discard is blocked, as it is while another thread holds the pool.
        settle(&runtime);
        let discarded_on =
            discard_rx.recv_timeout(Duration::from_secs(10)).expect("index discarded");
        assert_ne!(discarded_on, std::thread::current().id());

        assert!(runtime.begin_dormancy(|| None).is_none());
        assert_eq!(runtime.dormancy_held_builds(), 1);
        drop(release_tx);
        wait_until("the index is released", || !runtime.scout_holds_dormancy());
        assert!(runtime.begin_dormancy(|| None).is_none());
        assert_eq!(runtime.dormancy_held_builds(), 1, "no scout holds the index");
    }

    #[test]
    fn every_running_scout_is_retained_until_it_exits() {
        // One stuck worker is allowed, so two scouts can run at once without being marked stuck.
        let runtime = observe_runtime(1, 2);
        let mut gates = Vec::new();
        for _ in 0..2 {
            let (mut handle, gate) = gated_run(&runtime, None, true);
            finish(&mut handle, 0, LookaheadFollowerStop::SealRequested);
            gates.push(gate);
        }
        assert_eq!(runtime.stuck_workers(), 0);
        assert_eq!(runtime.pending_outcomes(), 2);
        drop(gates);
        settle(&runtime);
        assert!(runtime.is_breaker_open(), "both late panics must count");
    }
}
