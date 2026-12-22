//! Lookahead execution stage orchestration for the Base payload builder.
//!
//! Runs candidate selection, validity-predicate evaluation, and policy checks on a dedicated scout
//! thread while the build thread follows accepted transactions in order to build the block and
//! drive the parallel state-root task. Direct mode remains untouched when lookahead is disabled.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use alloy_evm::{
    Evm,
    block::{BlockExecutionError, BlockExecutor, CommitChanges, GasOutput},
};
use alloy_primitives::{Address, TxHash};
use base_execution_lookahead::{
    LookaheadBlockBuilder, LookaheadBreaker, LookaheadBreakerDecision, LookaheadBreakerPermit,
    LookaheadBuildPath, LookaheadConfig, LookaheadConsumer, LookaheadDivergenceCause,
    LookaheadDrop, LookaheadExecutor, LookaheadFailureKind, LookaheadFeed, LookaheadMetrics,
    LookaheadPolicy, LookaheadProgress, LookaheadStopHandle, LookaheadStopToken,
    LookaheadTruncationCause, LookaheadTxMeta, LookaheadWorkerFailure, LookaheadWorkerHandle,
};
use base_execution_txpool::{BasePooledTx, DormancyBuild, ValidityClock};
use crossbeam_channel::{Sender, TryRecvError, TrySendError};
use reth_evm::execute::{BlockBuilder, BlockBuilderOutcome, ExecutorTx};
use reth_payload_util::PayloadTransactions;
use reth_storage_api::StateProvider;
use reth_tasks::CancelOnDrop;
use reth_transaction_pool::{PoolTransaction, ValidPoolTransaction};
use reth_trie_common::updates::TrieUpdates;
use revm::state::EvmState;
use tracing::{debug, warn};

use crate::{
    LookaheadCandidates, LookaheadEvictionMetrics, LookaheadFollowerDivergence,
    LookaheadFollowerStats, LookaheadFollowerStop, ParkablePayloadTransactions,
};

/// Upper bound used when waiting for a scout summary in observe mode with a zero deadline.
pub const DEFAULT_UNBOUNDED_SCOUT_WAIT: Duration = Duration::from_secs(2);

/// Default maximum number of pending background pool-eviction jobs for lookahead builds.
pub const DEFAULT_EVICTION_QUEUE_CAPACITY: usize = 64;

/// Snapshot of background lookahead pool-eviction counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LookaheadEvictionStats {
    /// Total transaction hashes accepted onto the eviction queue.
    pub enqueued: u64,
    /// Total transaction hashes whose eviction job completed without panicking.
    pub completed: u64,
    /// Total transaction hashes dropped because the queue was full, stopped, or spawn failed.
    pub dropped: u64,
    /// Total transaction hashes whose eviction job panicked.
    pub failed: u64,
}

/// Atomic counters shared between [`LookaheadEvictionQueue`] and its worker thread.
#[derive(Debug, Default)]
pub struct LookaheadEvictionCounters {
    enqueued: AtomicU64,
    completed: AtomicU64,
    dropped: AtomicU64,
    failed: AtomicU64,
}

impl LookaheadEvictionCounters {
    /// Returns a point-in-time snapshot of all eviction counters.
    pub fn snapshot(&self) -> LookaheadEvictionStats {
        LookaheadEvictionStats {
            enqueued: self.enqueued.load(Ordering::Acquire),
            completed: self.completed.load(Ordering::Acquire),
            dropped: self.dropped.load(Ordering::Acquire),
            failed: self.failed.load(Ordering::Acquire),
        }
    }
}

/// Boxed eviction job queued on [`LookaheadEvictionQueue`].
pub type LookaheadEvictionJob = Box<dyn FnOnce() + Send + 'static>;

/// Bounded, lazily spawned single-thread queue that runs lookahead pool evictions off the build
/// thread so sealing never blocks on a pool lock held by an abandoned scout.
///
/// Dropping this queue closes the channel so the worker exits after draining queued work, without
/// joining so shutdown cannot hang on a wedged pool lock.
#[derive(Debug)]
pub struct LookaheadEvictionQueue {
    capacity: usize,
    sender: Mutex<Option<Sender<LookaheadEvictionJob>>>,
    stopped: AtomicBool,
    counters: Arc<LookaheadEvictionCounters>,
}

impl LookaheadEvictionQueue {
    /// Creates a new queue bounded to at least 1 pending eviction job.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            sender: Mutex::new(None),
            stopped: AtomicBool::new(false),
            counters: Arc::new(LookaheadEvictionCounters::default()),
        }
    }

    /// Attempts to enqueue a pool eviction job without blocking the caller.
    ///
    /// Returns `true` if queued, or `false` if dropped because the queue is full, stopped, or
    /// the background worker could not be spawned.
    pub fn enqueue<F>(&self, label: &'static str, count: usize, job: F) -> bool
    where
        F: FnOnce() + Send + 'static,
    {
        if count == 0 {
            return true;
        }
        let delta = count as u64;
        if self.stopped.load(Ordering::Acquire) {
            self.counters.dropped.fetch_add(delta, Ordering::AcqRel);
            LookaheadEvictionMetrics::dropped(label).increment(delta);
            warn!(
                target: "payload_builder",
                kind = label,
                count,
                "lookahead eviction queue stopped; dropping pool eviction batch"
            );
            return false;
        }
        let mut guard = self.sender.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopped.load(Ordering::Acquire) {
            self.counters.dropped.fetch_add(delta, Ordering::AcqRel);
            LookaheadEvictionMetrics::dropped(label).increment(delta);
            warn!(
                target: "payload_builder",
                kind = label,
                count,
                "lookahead eviction queue stopped; dropping pool eviction batch"
            );
            return false;
        }
        if guard.is_none() {
            let (tx, rx) =
                crossbeam_channel::bounded::<Box<dyn FnOnce() + Send + 'static>>(self.capacity);
            match thread::Builder::new().name("lookahead-evictor".to_owned()).spawn(move || {
                for task in rx {
                    task();
                }
            }) {
                Ok(_) => {
                    *guard = Some(tx);
                }
                Err(err) => {
                    self.counters.dropped.fetch_add(delta, Ordering::AcqRel);
                    LookaheadEvictionMetrics::dropped(label).increment(delta);
                    warn!(
                        target: "payload_builder",
                        kind = label,
                        count,
                        error = %err,
                        "failed to spawn lookahead eviction worker; dropping pool eviction batch"
                    );
                    return false;
                }
            }
        }
        let counters = Arc::clone(&self.counters);
        let wrapped: Box<dyn FnOnce() + Send + 'static> =
            Box::new(move || match catch_unwind(AssertUnwindSafe(job)) {
                Ok(()) => {
                    counters.completed.fetch_add(delta, Ordering::AcqRel);
                    LookaheadEvictionMetrics::completed(label).increment(delta);
                }
                Err(_) => {
                    counters.failed.fetch_add(delta, Ordering::AcqRel);
                    LookaheadEvictionMetrics::failed(label).increment(delta);
                    warn!(
                        target: "payload_builder",
                        kind = label,
                        count,
                        "lookahead eviction job panicked"
                    );
                }
            });
        let Some(sender) = guard.as_ref() else {
            return false;
        };
        match sender.try_send(wrapped) {
            Ok(()) => {
                self.counters.enqueued.fetch_add(delta, Ordering::AcqRel);
                LookaheadEvictionMetrics::enqueued(label).increment(delta);
                true
            }
            Err(TrySendError::Full(_)) => {
                self.counters.dropped.fetch_add(delta, Ordering::AcqRel);
                LookaheadEvictionMetrics::dropped(label).increment(delta);
                warn!(
                    target: "payload_builder",
                    kind = label,
                    count,
                    capacity = self.capacity,
                    "lookahead eviction queue full; dropping pool eviction batch"
                );
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                self.counters.dropped.fetch_add(delta, Ordering::AcqRel);
                LookaheadEvictionMetrics::dropped(label).increment(delta);
                warn!(
                    target: "payload_builder",
                    kind = label,
                    count,
                    "lookahead eviction worker disconnected; dropping pool eviction batch"
                );
                false
            }
        }
    }

    /// Returns a point-in-time snapshot of queue counters.
    pub fn stats(&self) -> LookaheadEvictionStats {
        self.counters.snapshot()
    }
}

impl Drop for LookaheadEvictionQueue {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // Closing the channel lets the worker exit after draining without risking a hang on a
        // wedged pool lock.
        let mut guard = self.sender.lock().unwrap_or_else(|e| e.into_inner());
        guard.take();
    }
}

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
    eviction_queue: LookaheadEvictionQueue,
}

impl LookaheadRuntime {
    /// Creates a new lookahead runtime and spawns its scout worker threads.
    pub fn new(config: LookaheadConfig) -> Self {
        let executor = Arc::new(LookaheadExecutor::new(config.max_stuck_workers));
        let breaker = Mutex::new(LookaheadBreaker::new(
            config.breaker_failures,
            config.breaker_cooloff_builds,
        ));
        Self {
            config,
            executor,
            breaker,
            metrics: LookaheadMetrics,
            eviction_queue: LookaheadEvictionQueue::new(DEFAULT_EVICTION_QUEUE_CAPACITY),
        }
    }

    /// Replaces the background eviction queue capacity (minimum 1).
    #[must_use]
    pub fn with_eviction_queue_capacity(mut self, capacity: usize) -> Self {
        self.eviction_queue = LookaheadEvictionQueue::new(capacity);
        self
    }

    /// Enqueues a non-blocking background pool eviction job off the build thread.
    pub fn enqueue_eviction<F>(&self, label: &'static str, count: usize, job: F) -> bool
    where
        F: FnOnce() + Send + 'static,
    {
        self.eviction_queue.enqueue(label, count, job)
    }

    /// Returns a point-in-time snapshot of background eviction queue counters.
    pub fn eviction_stats(&self) -> LookaheadEvictionStats {
        self.eviction_queue.stats()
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
    pub fn decide_path(&self) -> LookaheadPathDecision {
        if !self.config.is_enabled() {
            return LookaheadPathDecision { path: LookaheadBuildPath::Direct, epoch: 0 };
        }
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

impl LookaheadStitchOutcome {
    /// Returns transaction hashes eligible for enforce-mode eviction when the follower did not
    /// diverge from the scout prefix.
    ///
    /// Scout-side validity/rejection lists are handled separately by strict-prefix gating so
    /// unused or diverged state never triggers evictions.
    pub fn enforce_eviction_hashes(&self, diverged: bool) -> Vec<TxHash> {
        if diverged {
            return Vec::new();
        }
        let mut hashes: Vec<TxHash> = self.drops.iter().map(|drop| drop.tx_hash).collect();
        if let Some(stuck_tx) = self.stuck_tx {
            hashes.push(stuck_tx);
        }
        hashes
    }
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
    breaker_epoch: u64,
    dormancy_started: Arc<AtomicBool>,
    dormancy_discarded: bool,
    finished: bool,
    drop_cap_flag: Option<Arc<AtomicBool>>,
    shared_drops: Option<Arc<Mutex<Vec<LookaheadDrop>>>>,
}

impl LookaheadBuildHandle {
    /// Creates a handle for a newly dispatched scout run.
    pub fn new(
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
            breaker_epoch: 0,
            dormancy_started: Arc::new(AtomicBool::new(false)),
            dormancy_discarded: false,
            finished: false,
            drop_cap_flag: None,
            shared_drops: None,
        }
    }

    /// Attaches the shared drop-cap flag so [`Self::finish_and_stitch`] reads it after drain.
    #[must_use]
    pub fn with_drop_cap_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.drop_cap_flag = Some(flag);
        self
    }

    /// Attaches a non-blocking drop log populated by the scout so earlier drops survive a summary
    /// timeout without waiting on the worker.
    #[must_use]
    pub fn with_shared_drops(mut self, drops: Arc<Mutex<Vec<LookaheadDrop>>>) -> Self {
        self.shared_drops = Some(drops);
        self
    }

    fn shared_drops_non_blocking(&self) -> Vec<LookaheadDrop> {
        self.shared_drops
            .as_ref()
            .and_then(|drops| drops.try_lock().ok().map(|guard| guard.clone()))
            .unwrap_or_default()
    }

    fn record_drop_cap_once(&self, output_drop_cap_reached: bool) {
        let flag_reached =
            self.drop_cap_flag.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire));
        if output_drop_cap_reached || flag_reached {
            LookaheadMetrics.record_truncated(LookaheadTruncationCause::DropCap);
        }
    }

    /// Sets the breaker epoch that guards probe cancellation for this scout run.
    pub const fn with_breaker_epoch(mut self, breaker_epoch: u64) -> Self {
        self.breaker_epoch = breaker_epoch;
        self
    }

    /// Sets the flag recording whether the scout opened the dormancy filter.
    pub fn with_dormancy_started(mut self, dormancy_started: Arc<AtomicBool>) -> Self {
        self.dormancy_started = dormancy_started;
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

    /// Records the dormancy-discard metric at most once when this build started a dormancy index.
    fn record_dormancy_discard_once(&mut self) {
        if !self.dormancy_discarded && self.dormancy_started.load(Ordering::Acquire) {
            self.dormancy_discarded = true;
            LookaheadMetrics.record_dormancy_discard();
        }
    }

    /// Stops the scout if still active, polls its summary without waiting so sealing is never
    /// delayed, records metrics and breaker outcomes, and returns evictions and dormancy state.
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

        // Never block sealing waiting for the scout summary; poll non-blockingly and move on.
        match self.worker.try_recv_summary() {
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
                self.record_drop_cap_once(output.drop_cap_reached);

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
                    self.runtime
                        .record_failure(LookaheadFailureKind::Divergence, self.breaker_epoch);
                } else if output.cancelled {
                    self.runtime.cancel_probe(self.breaker_epoch);
                } else {
                    self.runtime.record_success(self.breaker_epoch);
                }

                if strict_prefix {
                    if output.dormancy.is_some() {
                        self.dormancy_discarded = true;
                        metrics.record_dormancy_discard();
                    } else {
                        self.record_dormancy_discard_once();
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
                self.record_drop_cap_once(false);
                self.runtime.record_failure(failure_kind, self.breaker_epoch);
                self.record_dormancy_discard_once();
                LookaheadStitchOutcome {
                    drops: self.shared_drops_non_blocking(),
                    strict_prefix: true,
                    ..Default::default()
                }
            }
            Ok(Err(LookaheadWorkerFailure::Panic(msg))) => {
                warn!(
                    target: "payload_builder",
                    panic = %msg,
                    "lookahead scout panicked"
                );
                metrics.record_truncated(LookaheadTruncationCause::Failure);
                self.record_drop_cap_once(false);
                self.runtime.record_failure(LookaheadFailureKind::Panic, self.breaker_epoch);
                self.record_dormancy_discard_once();
                LookaheadStitchOutcome {
                    drops: self.shared_drops_non_blocking(),
                    strict_prefix: true,
                    ..Default::default()
                }
            }
            Ok(Err(LookaheadWorkerFailure::Disconnected)) | Err(TryRecvError::Disconnected) => {
                warn!(target: "payload_builder", "lookahead scout channel disconnected");
                metrics.record_truncated(LookaheadTruncationCause::Failure);
                self.record_drop_cap_once(false);
                self.runtime.record_failure(LookaheadFailureKind::Disconnected, self.breaker_epoch);
                self.record_dormancy_discard_once();
                LookaheadStitchOutcome {
                    drops: self.shared_drops_non_blocking(),
                    strict_prefix: true,
                    ..Default::default()
                }
            }
            Err(TryRecvError::Empty) => {
                let stuck_tx =
                    self.stuck_timeout.and_then(|timeout| self.progress.stuck_tx(timeout));
                let is_stuck =
                    matches!(follower_stats.stop_reason, Some(LookaheadFollowerStop::ScoutStuck))
                        || stuck_tx.is_some();
                if is_stuck {
                    warn!(
                        target: "payload_builder",
                        stuck_tx = ?stuck_tx,
                        "lookahead scout exceeded stuck timeout; marking worker stuck"
                    );
                    self.runtime.mark_stuck(&self.worker);
                    metrics.record_truncated(LookaheadTruncationCause::Stuck);
                } else if matches!(
                    follower_stats.stop_reason,
                    Some(LookaheadFollowerStop::SealRequested)
                ) {
                    metrics.record_truncated(LookaheadTruncationCause::Seal);
                }
                // Remaining blame-attribution dimensions (scheduling delay, cold state reads,
                // and feed-delivery lag) are not attributed as policy drops here.
                self.runtime.cancel_probe(self.breaker_epoch);
                self.record_drop_cap_once(false);
                self.record_dormancy_discard_once();
                LookaheadStitchOutcome {
                    drops: self.shared_drops_non_blocking(),
                    stuck_tx: is_stuck.then_some(stuck_tx).flatten(),
                    strict_prefix: true,
                    ..Default::default()
                }
            }
        }
    }
}

impl Drop for LookaheadBuildHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
            self.runtime.cancel_probe(self.breaker_epoch);
            self.record_dormancy_discard_once();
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
    shared_drops: Option<Arc<Mutex<Vec<LookaheadDrop>>>>,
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
        feed: Option<(LookaheadFeed<Arc<ValidPoolTransaction<T>>>, LookaheadStopToken)>,
        progress: Arc<LookaheadProgress>,
        config: &LookaheadConfig,
        slot: LookaheadCurrentSlot<T>,
    ) -> Self {
        Self {
            adapter: LookaheadBlockBuilder::new(inner, policy, consumers, feed, progress, config),
            slot,
            feed_active: false,
            drop_cap_flag: None,
            shared_drops: None,
            enforce_mode: config.mode.is_enforce(),
        }
    }

    /// Attaches a shared flag raised when enforce mode reaches `max_drops_per_build`.
    #[must_use]
    pub fn with_drop_cap_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.drop_cap_flag = Some(flag);
        self
    }

    /// Attaches a shared drop log populated immediately on each policy drop so earlier drops
    /// survive a summary timeout without blocking sealing.
    #[must_use]
    pub fn with_shared_drops(mut self, drops: Arc<Mutex<Vec<LookaheadDrop>>>) -> Self {
        self.shared_drops = Some(drops);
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
        if matches!(outcome, base_execution_lookahead::LookaheadExecOutcome::Dropped(_))
            && let Some(shared) = &self.shared_drops
            && let Some(latest) = self.adapter.drops().last().copied()
            && let Ok(mut guard) = shared.lock()
        {
            guard.push(latest);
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
    use base_execution_lookahead::{LookaheadDropReason, LookaheadMode};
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
    fn runtime_returns_direct_when_mode_is_off() {
        let runtime = LookaheadRuntime::new(LookaheadConfig::default());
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
        let runtime = LookaheadRuntime::new(config);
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
        let runtime = Arc::new(LookaheadRuntime::new(config));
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
        let runtime = Arc::new(LookaheadRuntime::new(config));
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
            let runtime = Arc::new(LookaheadRuntime::new(config));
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
        let runtime = Arc::new(LookaheadRuntime::new(config));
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
        let runtime = Arc::new(LookaheadRuntime::new(config));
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

        // With max_stuck_workers = 1, a single stuck worker blocks further spawns until it returns.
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
        let _ = first.recv_summary_timeout(Duration::from_secs(2));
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
        std::thread::sleep(config.stuck_timeout().unwrap() + Duration::from_millis(20));

        let epoch = runtime.decide_path().epoch;
        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            scout_cancel,
            progress,
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        )
        .with_breaker_epoch(epoch);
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
                        reason: LookaheadDropReason::Interrupted,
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
        let wait_deadline = Instant::now() + Duration::from_secs(1);
        while !worker.is_finished() && Instant::now() < wait_deadline {
            std::thread::yield_now();
        }
        let epoch = runtime.decide_path().epoch;
        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            scout_cancel,
            Arc::new(LookaheadProgress::new()),
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        )
        .with_breaker_epoch(epoch);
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
        let panic_deadline = Instant::now() + Duration::from_secs(1);
        while !panic_worker.is_finished() && Instant::now() < panic_deadline {
            std::thread::yield_now();
        }
        let panic_epoch = runtime.decide_path().epoch;
        let mut panic_handle = LookaheadBuildHandle::new(
            panic_worker,
            stop_handle2,
            CancelOnDrop::default(),
            Arc::new(LookaheadProgress::new()),
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        )
        .with_breaker_epoch(panic_epoch);
        let _ =
            panic_handle.finish_and_stitch(&LookaheadFollowerStats::default(), None, &job_cancel);
        assert!(runtime.is_breaker_open());
    }

    #[test]
    fn finish_and_stitch_preserves_earlier_drops_on_summary_timeout() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_millis(15),
            stuck_grace: Duration::from_millis(5),
            max_stuck_workers: 1,
            ..LookaheadConfig::default()
        };
        let runtime = Arc::new(LookaheadRuntime::new(config));
        let dropped_hash = TxHash::with_last_byte(0x42);
        let stuck_hash = TxHash::with_last_byte(0x99);
        let shared_drops = Arc::new(Mutex::new(vec![LookaheadDrop {
            tx_hash: dropped_hash,
            sender: Address::ZERO,
            nonce: 1,
            reason: LookaheadDropReason::Interrupted,
            evm_duration: Duration::from_millis(60),
        }]));
        let progress = Arc::new(LookaheadProgress::new());
        let worker_progress = Arc::clone(&progress);
        let (started_tx, started_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        let epoch = runtime.decide_path().epoch;
        let worker = runtime
            .try_spawn(move || {
                let _guard = base_execution_lookahead::LookaheadProgressGuard::begin(
                    &worker_progress,
                    stuck_hash,
                );
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(LookaheadScoutOutput::cancelled(Duration::from_millis(100)))
            })
            .ok()
            .expect("spawn scout");
        started_rx.recv().expect("scout started");
        std::thread::sleep(config.stuck_timeout().unwrap() + Duration::from_millis(20));
        let mut handle = LookaheadBuildHandle::new(
            worker,
            stop_handle,
            CancelOnDrop::default(),
            progress,
            Arc::clone(&runtime),
            config.stuck_timeout(),
            Instant::now(),
        )
        .with_breaker_epoch(epoch)
        .with_shared_drops(shared_drops);
        let stats = LookaheadFollowerStats {
            stop_reason: Some(LookaheadFollowerStop::ScoutStuck),
            ..Default::default()
        };
        let stitched = handle.finish_and_stitch(&stats, None, &CancelOnDrop::default());
        assert!(stitched.strict_prefix);
        assert_eq!(stitched.drops.len(), 1);
        assert_eq!(stitched.drops[0].tx_hash, dropped_hash);
        assert_eq!(stitched.stuck_tx, Some(stuck_hash));
        assert_eq!(stitched.enforce_eviction_hashes(false), vec![dropped_hash, stuck_hash]);
        assert!(stitched.enforce_eviction_hashes(true).is_empty());
        let _ = release_tx.send(());
    }

    #[test]
    fn finish_and_stitch_records_drop_cap_flag_after_drain() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let prom = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let config = LookaheadConfig {
                mode: LookaheadMode::Enforce,
                deadline: Duration::from_secs(5),
                max_stuck_workers: 1,
                ..LookaheadConfig::default()
            };
            let runtime = Arc::new(LookaheadRuntime::new(config));
            let drop_cap_flag = Arc::new(AtomicBool::new(true));
            let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
            let (stop_handle, _stop_token) = LookaheadStopHandle::new();
            let epoch = runtime.decide_path().epoch;
            let worker = runtime
                .try_spawn(move || {
                    let _ = release_rx.recv();
                    Ok(LookaheadScoutOutput::cancelled(Duration::from_millis(10)))
                })
                .ok()
                .expect("spawn scout");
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
            .with_drop_cap_flag(drop_cap_flag);
            let _ = handle.finish_and_stitch(
                &LookaheadFollowerStats::default(),
                None,
                &CancelOnDrop::default(),
            );
            let _ = release_tx.send(());
        });
        let rendered = prom.render();
        assert_eq!(
            read_counter(
                &rendered,
                "base_builder_lookahead_truncated_builds_total{cause=\"drop_cap\"}"
            ),
            1
        );
    }

    #[test]
    fn eviction_queue_runs_off_thread_and_tracks_completed() {
        let queue = LookaheadEvictionQueue::new(4);
        let caller_thread = thread::current().id();
        let (done_tx, done_rx) = crossbeam_channel::bounded::<thread::ThreadId>(1);
        assert!(queue.enqueue("enforce_drop", 2, move || {
            let _ = done_tx.send(thread::current().id());
        }));
        let worker_thread = done_rx.recv_timeout(Duration::from_secs(2)).expect("worker ran");
        assert_ne!(worker_thread, caller_thread);
        let deadline = Instant::now() + Duration::from_secs(2);
        while queue.stats().completed < 2 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(
            queue.stats(),
            LookaheadEvictionStats { enqueued: 2, completed: 2, dropped: 0, failed: 0 }
        );
    }

    #[test]
    fn eviction_queue_drops_when_full_without_blocking() {
        let queue = LookaheadEvictionQueue::new(1);
        let (started_tx, started_rx) = crossbeam_channel::bounded::<()>(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(0);
        assert!(queue.enqueue("enforce_drop", 1, move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        }));
        started_rx.recv_timeout(Duration::from_secs(2)).expect("first job started");
        assert!(queue.enqueue("enforce_drop", 1, || {}));
        assert!(!queue.enqueue("enforce_drop", 3, || {}));
        assert_eq!(queue.stats().dropped, 3);
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while queue.stats().completed < 2 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(
            queue.stats(),
            LookaheadEvictionStats { enqueued: 2, completed: 2, dropped: 3, failed: 0 }
        );
    }

    #[test]
    fn eviction_queue_catches_panic_and_continues() {
        let queue = LookaheadEvictionQueue::new(4);
        assert!(queue.enqueue("enforce_drop", 2, || panic!("simulated eviction panic")));
        let (done_tx, done_rx) = crossbeam_channel::bounded::<()>(1);
        assert!(queue.enqueue("remove", 1, move || {
            let _ = done_tx.send(());
        }));
        done_rx.recv_timeout(Duration::from_secs(2)).expect("subsequent job ran");
        let deadline = Instant::now() + Duration::from_secs(2);
        while (queue.stats().failed < 2 || queue.stats().completed < 1) && Instant::now() < deadline
        {
            thread::yield_now();
        }
        assert_eq!(
            queue.stats(),
            LookaheadEvictionStats { enqueued: 3, completed: 1, dropped: 0, failed: 2 }
        );
    }

    #[test]
    fn eviction_queue_drop_does_not_block_on_wedged_job() {
        let queue = LookaheadEvictionQueue::new(1);
        let (started_tx, started_rx) = crossbeam_channel::bounded::<()>(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(0);
        assert!(queue.enqueue("enforce_drop", 1, move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        }));
        started_rx.recv_timeout(Duration::from_secs(2)).expect("job started");
        drop(queue);
        let _ = release_tx.send(());
    }
}
