//! Lookahead execution stage orchestration for the Base payload builder.
//!
//! Runs candidate selection, validity-predicate evaluation, and policy checks on a dedicated scout
//! thread while the build thread follows accepted transactions in order to build the block and
//! drive the parallel state-root task. Direct mode remains untouched when lookahead is disabled.

use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, TxHash};
use base_execution_lookahead::{
    DeadlineInspector, LookaheadAdmission, LookaheadBlockBuilder, LookaheadBreaker,
    LookaheadBreakerDecision, LookaheadBreakerPermit, LookaheadBuildPath, LookaheadConfig,
    LookaheadConfigError, LookaheadConsumer, LookaheadDrop, LookaheadExecutor,
    LookaheadFailureKind, LookaheadFeed, LookaheadMetrics, LookaheadPolicy, LookaheadProgress,
    LookaheadStopHandle, LookaheadStopToken, LookaheadTruncationCause, LookaheadTxMeta,
    LookaheadWorkerHandle,
};
use base_execution_txpool::{BasePooledTx, DormancyBuild, ValidityClock};
use crossbeam_channel::{Sender, TrySendError};
use evm2::evm::TxStateChanges;
use reth_evm::{
    BlockExecutionError, BlockExecutor, CommitChanges, Evm, ExecutorTx, GasOutput,
    execute::{BlockBuilder, BlockBuilderOutcome},
};
use reth_execution_types::{BlockExecutionOutput, StateUpdate};
use reth_payload_util::PayloadTransactions;
use reth_primitives_traits::NodePrimitives;
use reth_storage_api::StateProvider;
use reth_tasks::CancelOnDrop;
use reth_transaction_pool::{PoolTransaction, ValidPoolTransaction};
use reth_trie_common::updates::TrieUpdates;
use tracing::{debug, warn};

use crate::{
    DormancyDisposer, LookaheadCandidates, LookaheadEvictionMetrics, LookaheadFollowerDivergence,
    LookaheadFollowerStats, LookaheadFollowerStop, LookaheadVerdict, ParkablePayloadTransactions,
    ScoutDormancy, ScoutRun,
};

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
/// admission to pass back when reporting the build's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LookaheadPathDecision {
    /// Execution path selected for this build.
    pub path: LookaheadBuildPath,
    /// Circuit-breaker admission of this build (unused when `path` is not `Lookahead`).
    pub admission: LookaheadAdmission,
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
    disposer: DormancyDisposer,
    dormancy_held_builds: AtomicU64,
    unconfirmed_drops: AtomicU64,
}

impl LookaheadRuntime {
    /// Creates a new lookahead runtime and spawns its scout worker threads.
    ///
    /// Every construction path goes through this check, so an invalid configuration
    /// never reaches a build.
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
            eviction_queue: LookaheadEvictionQueue::new(DEFAULT_EVICTION_QUEUE_CAPACITY),
            disposer: DormancyDisposer::new(),
            dormancy_held_builds: AtomicU64::new(0),
            unconfirmed_drops: AtomicU64::new(0),
        })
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

    /// Returns the number of scout workers whose job has not returned.
    ///
    /// A worker accounts for a run that outlived its build before it stops being counted here.
    pub fn running_scouts(&self) -> usize {
        self.executor.total_workers() - self.executor.idle_workers()
    }

    /// Updates the circuit breaker and its gauge under one lock, so overlapping builds and scouts
    /// cannot leave the gauge showing an earlier state.
    pub fn update_breaker<T>(&self, update: impl FnOnce(&mut LookaheadBreaker) -> T) -> T {
        let mut breaker = self.breaker.lock().unwrap_or_else(|e| e.into_inner());
        let result = update(&mut breaker);
        self.metrics.set_breaker_open(breaker.is_open());
        result
    }

    /// Evaluates whether the next build may run on the lookahead path.
    pub fn decide_path(&self) -> LookaheadPathDecision {
        if !self.config.is_enabled() {
            return LookaheadPathDecision {
                path: LookaheadBuildPath::Direct,
                admission: LookaheadAdmission::default(),
            };
        }
        if self.executor.is_at_stuck_cap() {
            self.update_breaker(LookaheadBreaker::record_skipped);
            return LookaheadPathDecision {
                path: LookaheadBuildPath::NoWorker,
                admission: LookaheadAdmission::default(),
            };
        }
        let LookaheadBreakerPermit { decision, admission } =
            self.breaker.lock().unwrap_or_else(|e| e.into_inner()).acquire();
        let path = match decision {
            LookaheadBreakerDecision::Allow | LookaheadBreakerDecision::Probe => {
                LookaheadBuildPath::Lookahead
            }
            LookaheadBreakerDecision::SkipBreakerOpen => LookaheadBuildPath::BreakerOpen,
        };
        LookaheadPathDecision { path, admission }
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
        self.executor.mark_stuck(handle)
    }

    /// Records a healthy lookahead build. A stale admission has no effect.
    pub fn record_success(&self, admission: LookaheadAdmission) {
        self.update_breaker(|breaker| breaker.record_success(admission));
    }

    /// Records a breaker-eligible failure (panic, setup error, disconnect, or divergence) against
    /// the breaker's current state, and returns `true` if it opened the breaker.
    ///
    /// Stalls, stuck workers, and deadline drops must not call this method.
    pub fn record_failure(
        &self,
        admission: LookaheadAdmission,
        kind: LookaheadFailureKind,
    ) -> bool {
        let opened = self.update_breaker(|breaker| breaker.record_failure(admission, kind));
        self.metrics.record_worker_failure(kind.as_str());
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
    pub fn cancel_probe(&self, admission: LookaheadAdmission) {
        self.update_breaker(|breaker| breaker.cancel_probe(admission));
    }

    /// Records the execution path selected for a build.
    pub fn record_build_path(&self, path: LookaheadBuildPath) {
        self.metrics.record_build(path);
    }

    /// Records a build verdict on the circuit breaker.
    pub fn record_verdict(&self, verdict: LookaheadVerdict, admission: LookaheadAdmission) {
        match verdict {
            LookaheadVerdict::Success => self.record_success(admission),
            LookaheadVerdict::Inconclusive => self.cancel_probe(admission),
            LookaheadVerdict::Failure(kind) => {
                self.record_failure(admission, kind);
            }
        }
    }

    /// Takes the pool's dormancy index with `begin`, and counts the build if it has to go without
    /// the index because an earlier scout still holds it.
    ///
    /// Stopping a scout is cooperative, so nothing bounds how long it keeps the index.
    pub fn begin_dormancy<T>(&self, begin: impl FnOnce() -> Option<T>) -> Option<T> {
        // Checked on both sides because the index can be taken or released during `begin`.
        let held = self.scout_holds_dormancy();
        let dormancy = begin();
        if dormancy.is_none() && (held || self.scout_holds_dormancy()) {
            self.dormancy_held_builds.fetch_add(1, Ordering::Relaxed);
            self.metrics.record_dormancy_held();
        }
        dormancy
    }

    /// Takes an index for a scout with `begin`, and wraps it so that dropping it unsealed never takes
    /// pool locks on the calling thread.
    pub fn guard_dormancy(
        &self,
        begin: impl FnOnce() -> Option<DormancyBuild>,
    ) -> Option<ScoutDormancy> {
        self.disposer.guard(begin)
    }

    /// Returns `true` while a scout is taking an index, and until every index taken by one has been
    /// returned to its pool.
    pub fn scout_holds_dormancy(&self) -> bool {
        self.disposer.held() > 0
    }

    /// Returns how many indexes taken by a scout were dropped unsealed.
    pub fn dormancy_discards(&self) -> u64 {
        self.disposer.discards()
    }

    /// Returns how many builds ran without the dormancy index because a scout still held it.
    pub fn dormancy_held_builds(&self) -> u64 {
        self.dormancy_held_builds.load(Ordering::Relaxed)
    }

    /// Counts over-deadline drops that were not evicted because the follower never confirmed the
    /// state they ran on.
    pub fn record_unconfirmed_drops(&self, count: u64) {
        self.unconfirmed_drops.fetch_add(count, Ordering::Relaxed);
        self.metrics.record_unconfirmed_drops(count);
    }

    /// Returns how many over-deadline drops were left in the pool as unconfirmed.
    pub fn unconfirmed_drops(&self) -> u64 {
        self.unconfirmed_drops.load(Ordering::Relaxed)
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

/// Result published by a completed scout.
#[derive(Debug)]
pub struct LookaheadScoutOutput {
    /// Observe-mode count of candidates that would have been dropped.
    pub would_drops: u64,
    /// Number of accepted pool candidates committed on the scout.
    pub accepted_count: u64,
    /// Cumulative gas used by accepted pool candidates on the scout.
    pub cumulative_gas_used: u64,
    /// Cumulative DA bytes of accepted pool candidates on the scout.
    pub cumulative_da_bytes: u64,
    /// Whether reaching the per-build drop cap ended the scout's selection.
    pub stopped_at_drop_cap: bool,
    /// Permanently rejected pool transaction hashes collected on the scout.
    pub permanently_rejected_txs: Vec<TxHash>,
    /// Unpayable validity transaction hashes collected on the scout.
    pub unpayable_validity_txs: Vec<TxHash>,
    /// Nonce-too-low transaction hashes collected on the scout.
    pub nonce_too_low_txs: Vec<TxHash>,
    /// Dormancy handle owned by the scout during selection, returned for sealing on completion.
    pub dormancy: Option<ScoutDormancy>,
    /// Whether the scout observed cancellation on its own cancel handle.
    pub cancelled: bool,
    /// Wall-clock duration spent executing on the scout.
    pub scout_duration: Duration,
}

impl LookaheadScoutOutput {
    /// Constructs an empty cancelled output when the scout observes a stop or cancel signal.
    pub const fn cancelled(scout_duration: Duration) -> Self {
        Self {
            would_drops: 0,
            accepted_count: 0,
            cumulative_gas_used: 0,
            cumulative_da_bytes: 0,
            stopped_at_drop_cap: false,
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
        if self.would_drops > 0 {
            metrics.record_would_drops(self.would_drops);
        }
        if self.stopped_at_drop_cap {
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
    pub dormancy: Option<ScoutDormancy>,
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
    worker: LookaheadWorkerHandle<()>,
    run: Arc<ScoutRun>,
    stop_handle: LookaheadStopHandle,
    scout_cancel: Option<CancelOnDrop>,
    progress: Arc<LookaheadProgress>,
    stuck_timeout: Option<Duration>,
    build_start: Instant,
    finished: bool,
}

impl LookaheadBuildHandle {
    /// Creates a handle for `run`, which was dispatched on `worker`.
    pub const fn new(
        worker: LookaheadWorkerHandle<()>,
        run: Arc<ScoutRun>,
        stop_handle: LookaheadStopHandle,
        scout_cancel: CancelOnDrop,
        progress: Arc<LookaheadProgress>,
        stuck_timeout: Option<Duration>,
        build_start: Instant,
    ) -> Self {
        Self {
            worker,
            run,
            stop_handle,
            scout_cancel: Some(scout_cancel),
            progress,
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

    /// Stops the scout if still active, takes what it has reported without waiting so sealing is
    /// never delayed, records metrics and breaker outcomes, and returns evictions and dormancy
    /// state.
    ///
    /// Whatever the scout reports after this, its worker accounts for. A failure that arrives after
    /// this build recorded its verdict still counts against the breaker.
    pub fn finish_and_stitch(
        &mut self,
        follower_stats: &LookaheadFollowerStats,
        gas_divergence: Option<LookaheadFollowerDivergence>,
        job_cancel: &CancelOnDrop,
    ) -> LookaheadStitchOutcome {
        self.cancel();
        let divergence = match follower_stats.stop_reason {
            Some(LookaheadFollowerStop::Diverged(cause)) => Some(cause),
            _ => gas_divergence,
        };
        let confirmed = divergence.is_none().then_some(follower_stats.committed);
        let snapshot = self.run.seal(follower_stats.committed, divergence.is_some(), confirmed);
        self.finished = true;
        let failure =
            snapshot.failure().or_else(|| divergence.map(|_| LookaheadFailureKind::Divergence));
        let followed_to_end = follower_stats.stop_reason
            == Some(LookaheadFollowerStop::ScoutFinished)
            && !job_cancel.is_cancelled()
            && matches!(
                &snapshot.outcome,
                Some(Ok(output))
                    if !output.cancelled && follower_stats.committed >= output.accepted_count
            );
        self.run.record_verdict(match failure {
            Some(kind) => LookaheadVerdict::Failure(kind),
            None if followed_to_end => LookaheadVerdict::Success,
            None => LookaheadVerdict::Inconclusive,
        });
        self.run.settle_drops(&snapshot.drops, confirmed);

        let metrics = LookaheadMetrics;
        metrics.record_follower_wait(follower_stats.wait_duration);
        if follower_stats.stalled_at_seal {
            metrics.record_stall();
        }
        if let Some(cause) = divergence {
            warn!(
                target: "payload_builder",
                cause = %cause,
                committed = follower_stats.committed,
                "lookahead follower diverged from scout"
            );
            metrics.record_divergence(cause.metric_cause());
            metrics.record_truncated(LookaheadTruncationCause::Divergence);
        }

        if let Some(Err(message)) = &snapshot.exit {
            warn!(
                target: "payload_builder",
                panic = %message,
                "lookahead scout panicked"
            );
        }
        let mut stitched = LookaheadStitchOutcome {
            strict_prefix: true,
            drops: snapshot.drops,
            ..Default::default()
        };
        match snapshot.outcome {
            Some(Ok(output)) => {
                output.record_metrics(follower_stats.committed);
                metrics
                    .record_lag(self.build_start.elapsed().saturating_sub(output.scout_duration));
                let truncated = follower_stats.committed < output.accepted_count;
                if truncated
                    && follower_stats.stop_reason == Some(LookaheadFollowerStop::SealRequested)
                {
                    metrics.record_truncated(LookaheadTruncationCause::Seal);
                }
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
                } else {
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
            }
            None if snapshot.exit.is_some() => {
                metrics.record_truncated(LookaheadTruncationCause::Failure);
            }
            None => {
                let stuck_tx =
                    self.stuck_timeout.and_then(|timeout| self.progress.stuck_tx(timeout));
                if stuck_tx.is_some()
                    || follower_stats.stop_reason == Some(LookaheadFollowerStop::ScoutStuck)
                {
                    self.run.runtime().mark_stuck(&self.worker);
                    warn!(
                        target: "payload_builder",
                        stuck_tx = ?stuck_tx.map(|stuck| stuck.tx_hash),
                        "lookahead scout exceeded stuck timeout; marked worker stuck"
                    );
                    metrics.record_truncated(LookaheadTruncationCause::Stuck);
                    if let Some(stuck) = stuck_tx {
                        stitched.stuck_tx = Some(stuck.tx_hash);
                        self.run.record_stuck(stuck);
                    }
                } else if follower_stats.stop_reason == Some(LookaheadFollowerStop::SealRequested) {
                    metrics.record_truncated(LookaheadTruncationCause::Seal);
                }
            }
        }
        stitched
    }
}

impl Drop for LookaheadBuildHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
            self.run.abandon();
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

/// Per-build drop cap, shared by the scout's [`ScoutBlockBuilder`], which reaches it, and its
/// [`SlotRecordingTransactions`], which ends selection.
///
/// A build can stop its scout while the transaction that reaches the cap is still executing. The
/// build ended selection then, not the cap, so the two are tracked separately.
#[derive(Debug)]
pub struct LookaheadDropCap {
    stop: LookaheadStopToken,
    reached: AtomicBool,
    stopped_selection: AtomicBool,
}

impl LookaheadDropCap {
    /// Creates a cap that has not been reached, for a scout that `stop` can stop.
    pub const fn new(stop: LookaheadStopToken) -> Self {
        Self { stop, reached: AtomicBool::new(false), stopped_selection: AtomicBool::new(false) }
    }

    /// Marks the cap reached, so the next request for a candidate ends selection.
    pub fn reach(&self) {
        self.reached.store(true, Ordering::Relaxed);
    }

    /// Returns `true` if a request for another candidate must end selection, and remembers that the
    /// cap ended it unless the scout was already stopped.
    pub fn stops_selection(&self) -> bool {
        let reached = self.reached.load(Ordering::Relaxed);
        if reached && !self.stop.is_stopped() {
            self.stopped_selection.store(true, Ordering::Relaxed);
        }
        reached
    }

    /// Returns `true` if the cap ended selection.
    pub fn stopped_selection(&self) -> bool {
        self.stopped_selection.load(Ordering::Relaxed)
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
    drop_cap: Option<Arc<LookaheadDropCap>>,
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
            drop_cap: None,
        }
    }

    /// Ends selection once `drop_cap` is reached.
    pub fn with_drop_cap(mut self, drop_cap: Arc<LookaheadDropCap>) -> Self {
        self.drop_cap = Some(drop_cap);
        self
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
        if self.drop_cap.as_ref().is_some_and(|cap| cap.stops_selection()) {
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

    fn wake_by_state(&mut self, state: TxStateChanges<'_>) -> bool {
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
    drop_cap: Option<Arc<LookaheadDropCap>>,
    run: Option<Arc<ScoutRun>>,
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
            drop_cap: None,
            run: None,
        }
    }

    /// Installs `inspector` on the inner builder's EVM; see
    /// [`LookaheadBlockBuilder::with_inspector`].
    #[must_use]
    pub fn with_inspector(mut self, inspector: DeadlineInspector) -> Self
    where
        B: BlockBuilder,
    {
        self.adapter = self.adapter.with_inspector(inspector);
        self
    }

    /// Marks `drop_cap` reached once policy drops reach the per-build cap.
    pub fn with_drop_cap(mut self, drop_cap: Arc<LookaheadDropCap>) -> Self {
        self.drop_cap = Some(drop_cap);
        self
    }

    /// Reports each policy drop to `run` as it happens.
    pub fn with_run(mut self, run: Arc<ScoutRun>) -> Self {
        self.run = Some(run);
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

    /// Returns the summary fields collected during the scout run.
    ///
    /// Borrows the builder so the feed stays open until the scout has published its result.
    pub fn summary(&self) -> ScoutSummaryParts {
        ScoutSummaryParts {
            would_drops: self.adapter.would_drops(),
            accepted_count: self.adapter.accepted_count(),
            cumulative_gas_used: self.adapter.cumulative_gas_used(),
            cumulative_da_bytes: self.adapter.cumulative_da_bytes(),
            stopped_at_drop_cap: self.drop_cap.as_ref().is_some_and(|cap| cap.stopped_selection()),
        }
    }
}

/// Summary fields extracted from [`ScoutBlockBuilder`] once pool selection completes.
#[derive(Debug, Default)]
pub struct ScoutSummaryParts {
    /// Observe-mode count of would-drop candidates.
    pub would_drops: u64,
    /// Number of accepted pool candidates committed on the scout.
    pub accepted_count: u64,
    /// Cumulative gas used across accepted candidates on the scout.
    pub cumulative_gas_used: u64,
    /// Cumulative DA bytes across accepted candidates on the scout.
    pub cumulative_da_bytes: u64,
    /// Whether reaching the per-build drop cap ended the scout's selection.
    pub stopped_at_drop_cap: bool,
}

impl<B, P, T> BlockBuilder for ScoutBlockBuilder<B, P, T>
where
    B: BlockBuilder,
    P: LookaheadPolicy,
    T: PoolTransaction + BasePooledTx,
{
    type Primitives = B::Primitives;
    type Executor = B::Executor;
    type EvmEnv = B::EvmEnv;

    fn evm_env(&self) -> &Self::EvmEnv {
        self.adapter.inner().evm_env()
    }

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.adapter.inner_mut().apply_pre_execution_changes()
    }

    fn execute_transaction_with_commit_condition(
        &mut self,
        tx: impl ExecutorTx<Self::Executor>,
        f: impl FnOnce(
            &evm2::TxResult<<<Self::Executor as BlockExecutor>::Evm as Evm>::EvmTypes>,
            TxStateChanges<'_>,
        ) -> CommitChanges,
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
            base_execution_lookahead::LookaheadExecOutcome::Dropped(_) => {
                if let (Some(run), Some(dropped)) = (&self.run, self.adapter.drops().last()) {
                    run.record_drop(*dropped);
                }
                if let Some(drop_cap) = &self.drop_cap
                    && self.adapter.drop_cap_reached()
                {
                    drop_cap.reach();
                }
                Ok(None)
            }
            base_execution_lookahead::LookaheadExecOutcome::RejectedByCommitCondition => Ok(None),
        }
    }

    fn execute_transaction_with_result_closure(
        &mut self,
        tx: impl ExecutorTx<Self::Executor>,
        f: impl FnOnce(&<Self::Executor as BlockExecutor>::TransactionResultWithState),
    ) -> Result<GasOutput, BlockExecutionError> {
        self.adapter.inner_mut().execute_transaction_with_result_closure(tx, f)
    }

    fn finish_with_state_root(
        self,
        state_provider: impl StateProvider,
        state_root: impl FnOnce(
            &BlockExecutionOutput<<Self::Primitives as NodePrimitives>::Receipt>,
        ) -> Result<
            Option<(alloy_primitives::B256, TrieUpdates)>,
            BlockExecutionError,
        >,
    ) -> Result<BlockBuilderOutcome<Self::Primitives>, BlockExecutionError> {
        self.adapter.into_inner().finish_with_state_root(state_provider, state_root)
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.adapter.inner_mut().set_state_hook(hook)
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
    use base_execution_lookahead::{LookaheadDropReason, LookaheadMode, LookaheadProgressGuard};
    use metrics_exporter_prometheus::PrometheusBuilder;

    use super::*;
    use crate::{
        LookaheadDropEviction, LookaheadScoutResult, NoopMeteringProvider, RejectionCache,
    };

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
    fn runtime_rejects_invalid_configs() {
        let observe =
            LookaheadConfig { mode: LookaheadMode::Observe, ..LookaheadConfig::default() };
        for (config, expected) in [
            (
                LookaheadConfig { mode: LookaheadMode::Enforce, max_drops_per_build: 0, ..observe },
                LookaheadConfigError::ZeroMaxDropsPerBuild,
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

    fn observe_runtime(max_stuck_workers: usize, breaker_failures: usize) -> Arc<LookaheadRuntime> {
        observe_runtime_with_cooloff(max_stuck_workers, breaker_failures, 0)
    }

    fn observe_runtime_with_cooloff(
        max_stuck_workers: usize,
        breaker_failures: usize,
        breaker_cooloff_builds: u64,
    ) -> Arc<LookaheadRuntime> {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            max_stuck_workers,
            breaker_failures,
            breaker_cooloff_builds,
            ..LookaheadConfig::default()
        };
        Arc::new(LookaheadRuntime::new(config).expect("valid lookahead config"))
    }

    /// Records the failure of a build that no test follows.
    fn fail_earlier_build(runtime: &LookaheadRuntime) -> bool {
        runtime.record_failure(LookaheadAdmission::default(), LookaheadFailureKind::Panic)
    }

    fn window_failures(runtime: &LookaheadRuntime) -> usize {
        runtime.update_breaker(|breaker| breaker.window_failures())
    }

    /// Result of a scout that accepted three transactions.
    fn finished_output(dormancy: Option<ScoutDormancy>) -> LookaheadScoutOutput {
        LookaheadScoutOutput {
            accepted_count: 3,
            cancelled: false,
            permanently_rejected_txs: vec![TxHash::with_last_byte(1)],
            unpayable_validity_txs: vec![TxHash::with_last_byte(2)],
            nonce_too_low_txs: vec![TxHash::with_last_byte(3)],
            dormancy,
            ..LookaheadScoutOutput::cancelled(Duration::from_millis(5))
        }
    }

    /// Guards an index that reports the name of the thread it is discarded on.
    fn dormancy_index(
        runtime: &LookaheadRuntime,
    ) -> (ScoutDormancy, crossbeam_channel::Receiver<Option<String>>) {
        let (discard_tx, discard_rx) = crossbeam_channel::bounded(1);
        let index = DormancyBuild::new(1, ValidityClock::new(Duration::ZERO), move |sealed| {
            assert!(sealed.is_none());
            let _ = discard_tx.send(std::thread::current().name().map(str::to_owned));
        });
        (runtime.guard_dormancy(|| Some(index)).expect("index taken"), discard_rx)
    }

    /// Dispatches `scout` as the worker's side of `run`.
    fn spawn_scout(
        runtime: &Arc<LookaheadRuntime>,
        run: Arc<ScoutRun>,
        scout: impl FnOnce(&ScoutRun) + Send + 'static,
    ) -> LookaheadBuildHandle {
        let worker_run = Arc::clone(&run);
        let worker = runtime
            .try_spawn(move || worker_run.supervise(|| scout(&worker_run)))
            .ok()
            .expect("spawn scout");
        let (stop_handle, _stop_token) = LookaheadStopHandle::new();
        LookaheadBuildHandle::new(
            worker,
            run,
            stop_handle,
            CancelOnDrop::default(),
            Arc::new(LookaheadProgress::new()),
            None,
            Instant::now(),
        )
    }

    /// Admits a build and dispatches `scout` as its run.
    fn spawn_run(
        runtime: &Arc<LookaheadRuntime>,
        scout: impl FnOnce() + Send + 'static,
    ) -> LookaheadBuildHandle {
        let run = Arc::new(ScoutRun::new(Arc::clone(runtime), runtime.decide_path().admission));
        spawn_scout(runtime, run, move |_| scout())
    }

    /// Starts a run that has published `published` but whose worker returns, or panics, only once
    /// the returned sender is used or dropped.
    fn gated_run(
        runtime: &Arc<LookaheadRuntime>,
        published: Option<LookaheadScoutResult>,
        panics: bool,
    ) -> (LookaheadBuildHandle, crossbeam_channel::Sender<()>) {
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(1);
        let handle = spawn_run(runtime, move || {
            let _ = gate_rx.recv();
            assert!(!panics, "intentional scout test panic");
        });
        if let Some(result) = published {
            handle.run.publish(result);
        }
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

    /// Waits for every worker to exit. No later build is admitted, so whatever a scout reported
    /// late must already be accounted for.
    fn settle(runtime: &LookaheadRuntime) {
        wait_until("every scout has exited", || runtime.running_scouts() == 0);
    }

    #[test]
    fn runtime_opens_breaker_only_on_worker_failures() {
        let runtime = LookaheadRuntime::new(LookaheadConfig {
            mode: LookaheadMode::Observe,
            breaker_failures: 2,
            breaker_cooloff_builds: 1,
            max_stuck_workers: 1,
            ..LookaheadConfig::default()
        })
        .expect("valid lookahead config");
        let first = runtime.decide_path();
        assert_eq!(first.path, LookaheadBuildPath::Lookahead);
        assert!(!runtime.record_failure(first.admission, LookaheadFailureKind::Panic));
        let second = runtime.decide_path();
        assert_eq!(second.path, LookaheadBuildPath::Lookahead);
        assert!(runtime.record_failure(second.admission, LookaheadFailureKind::Disconnected));
        assert!(runtime.is_breaker_open());
        assert_eq!(runtime.decide_path().path, LookaheadBuildPath::BreakerOpen);
    }

    #[test]
    fn stitch_discards_dormancy_and_evictions_on_strict_prefix() {
        let runtime = observe_runtime(2, 1);
        let (index, discarded) = dormancy_index(&runtime);
        let (mut handle, _gate) =
            gated_run(&runtime, Some(Ok(finished_output(Some(index)))), false);

        let recorder = PrometheusBuilder::new().build_recorder();
        let prometheus_handle = recorder.handle();
        let stitched = metrics::with_local_recorder(&recorder, || {
            finish(&mut handle, 2, LookaheadFollowerStop::SealRequested)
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
        assert_eq!(runtime.dormancy_discards(), 1);
        discarded.recv_timeout(Duration::from_secs(10)).expect("index discarded");
    }

    /// Recorder whose metrics cannot be used. `Recorder` belongs to the `metrics` crate, so
    /// `automock` cannot derive it here.
    #[derive(Debug)]
    pub struct PanickingRecorder;

    impl metrics::Recorder for PanickingRecorder {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }

        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }

        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }

        fn register_counter(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            panic!("intentional counter panic");
        }

        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            panic!("intentional gauge panic");
        }

        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            panic!("intentional histogram panic");
        }
    }

    #[test]
    fn panicking_metrics_leave_the_run_settled() {
        let runtime = observe_runtime(2, 1);
        let error = LookaheadScoutError::Setup("provider error".to_owned());
        let (mut handle, _gate) = gated_run(&runtime, Some(Err(error)), false);
        let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            metrics::with_local_recorder(&PanickingRecorder, || {
                finish(&mut handle, 0, LookaheadFollowerStop::ScoutDisconnected);
            });
        }));
        assert!(finished.is_err());
        assert!(runtime.is_breaker_open(), "the failure was recorded first");
    }

    #[test]
    fn stitch_does_not_fail_breaker_on_stopped_scout_output() {
        let runtime = observe_runtime(2, 1);
        let stopped = LookaheadScoutOutput::cancelled(Duration::from_millis(2));
        let (mut handle, gate) = gated_run(&runtime, Some(Ok(stopped)), false);
        drop(gate);
        settle(&runtime);
        let stitched = finish(&mut handle, 0, LookaheadFollowerStop::SealRequested);
        assert!(stitched.strict_prefix);
        assert!(!runtime.is_breaker_open());
    }

    /// Ways a scout can fail while it holds the dormancy index.
    #[derive(Debug, Clone, Copy)]
    pub enum ScoutFailure {
        Setup,
        Execution,
        Panic,
        NoResult,
    }

    /// A failure counts once, and the index the scout held is discarded once, whichever side
    /// finishes first and without a later build.
    #[rstest::rstest]
    fn failed_run_is_accounted_for_once(
        #[values(
            ScoutFailure::Setup,
            ScoutFailure::Execution,
            ScoutFailure::Panic,
            ScoutFailure::NoResult
        )]
        failure: ScoutFailure,
        #[values(true, false)] ends_before_seal: bool,
    ) {
        let runtime = observe_runtime(2, 10);
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(0);
        let (run_tx, run_rx) = crossbeam_channel::bounded::<Arc<ScoutRun>>(1);
        let (index, discarded) = dormancy_index(&runtime);
        let mut handle = spawn_run(&runtime, move || {
            let _index = index;
            let run = run_rx.recv().expect("receive run");
            let _ = gate_rx.recv();
            match failure {
                ScoutFailure::Setup => {
                    run.publish(Err(LookaheadScoutError::Setup("provider error".to_owned())));
                }
                ScoutFailure::Execution => {
                    run.publish(Err(LookaheadScoutError::Execution("evm error".to_owned())));
                }
                ScoutFailure::Panic => panic!("intentional scout test panic"),
                ScoutFailure::NoResult => {}
            }
        });
        run_tx.send(Arc::clone(&handle.run)).expect("send run");
        let seal = |handle: &mut LookaheadBuildHandle| {
            assert!(finish(handle, 0, LookaheadFollowerStop::SealRequested).strict_prefix);
        };

        if ends_before_seal {
            drop(gate_tx);
            settle(&runtime);
            assert_eq!(window_failures(&runtime), 0, "the build accounts for the failure");
            seal(&mut handle);
        } else {
            seal(&mut handle);
            assert_eq!(runtime.running_scouts(), 1, "the build did not wait for the scout");
            assert_eq!(window_failures(&runtime), 0);
            assert_eq!(runtime.dormancy_discards(), 0, "the scout still holds the index");
            drop(gate_tx);
            settle(&runtime);
        }
        assert_eq!(window_failures(&runtime), 1);
        assert_eq!(runtime.dormancy_discards(), 1);
        let discarded_on =
            discarded.recv_timeout(Duration::from_secs(10)).expect("index discarded");
        assert_eq!(discarded_on.as_deref(), Some("lookahead-disposer"));
    }

    #[test]
    fn run_ending_while_its_build_seals_is_accounted_for_once() {
        let runtime = observe_runtime(2, 100);
        for round in 1..=40 {
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let scout_barrier = Arc::clone(&barrier);
            let (index, _discarded) = dormancy_index(&runtime);
            let mut handle = spawn_run(&runtime, move || {
                let _index = index;
                scout_barrier.wait();
                panic!("intentional scout test panic");
            });
            barrier.wait();
            finish(&mut handle, 0, LookaheadFollowerStop::SealRequested);
            settle(&runtime);
            assert_eq!(window_failures(&runtime), round);
            assert_eq!(runtime.dormancy_discards(), round as u64);
        }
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
        assert_eq!(runtime.running_scouts(), 1, "the worker is still running");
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
        fail_earlier_build(&runtime);
        let (mut handle, gate) = gated_run(&runtime, Some(Ok(finished_output(None))), false);
        finish(&mut handle, committed, stop_reason);
        drop(gate);
        settle(&runtime);
        assert_eq!(!runtime.is_breaker_open(), closes_breaker);
    }

    #[test]
    fn result_arriving_after_seal_is_inconclusive() {
        let runtime = observe_runtime(2, 1);
        fail_earlier_build(&runtime);
        let (mut handle, gate) = gated_run(&runtime, None, false);
        finish(&mut handle, 3, LookaheadFollowerStop::SealRequested);
        handle.run.publish(Ok(finished_output(None)));
        drop(gate);
        settle(&runtime);
        assert!(runtime.is_breaker_open(), "a late result must not close the breaker");
    }

    #[test]
    fn panic_after_recorded_success_reopens_breaker() {
        let runtime = observe_runtime(2, 1);
        fail_earlier_build(&runtime);
        let (mut handle, gate) = gated_run(&runtime, Some(Ok(finished_output(None))), true);
        finish(&mut handle, 3, LookaheadFollowerStop::ScoutFinished);
        assert!(!runtime.is_breaker_open(), "the probe succeeded");
        drop(gate);
        settle(&runtime);
        assert!(runtime.is_breaker_open());
    }

    /// A probe that is sealed early proves nothing, so the next build may probe at once. If its scout
    /// then panics, builds must wait for a full cooloff again, whether or not a newer probe started.
    #[rstest::rstest]
    fn late_panic_of_an_early_sealed_probe_starts_a_full_cooloff(
        #[values(false, true)] newer_probe: bool,
    ) {
        let cooloff = 2;
        let runtime = observe_runtime_with_cooloff(2, 1, cooloff);
        let wait_for_cooloff = || {
            for _ in 0..cooloff {
                assert_eq!(runtime.decide_path().path, LookaheadBuildPath::BreakerOpen);
            }
        };
        fail_earlier_build(&runtime);
        wait_for_cooloff();
        let (mut probe, gate) = gated_run(&runtime, None, true);
        finish(&mut probe, 0, LookaheadFollowerStop::SealRequested);
        let mut newer =
            newer_probe.then(|| gated_run(&runtime, Some(Ok(finished_output(None))), false));

        drop(gate);
        let still_running = usize::from(newer_probe);
        wait_until("the panicked scout has exited", || runtime.running_scouts() == still_running);
        if let Some((newer, _gate)) = &mut newer {
            finish(newer, 3, LookaheadFollowerStop::ScoutFinished);
        }
        assert!(runtime.is_breaker_open(), "the newer probe's success is stale");
        wait_for_cooloff();
        assert_eq!(runtime.decide_path().path, LookaheadBuildPath::Lookahead);
    }

    /// A scout can outlive its build while overlapping builds open the breaker and probe it. Its
    /// late panic counts against the state it finds.
    #[rstest::rstest]
    #[case::while_probing(false)]
    #[case::after_recovery(true)]
    fn late_panic_counts_after_an_overlapping_build_moves_the_breaker(#[case] recovers: bool) {
        let runtime = observe_runtime(2, 1);
        let (mut late, late_gate) = gated_run(&runtime, None, true);
        let error = LookaheadScoutError::Setup("provider error".to_owned());
        let (mut failing, _failing_gate) = gated_run(&runtime, Some(Err(error)), false);
        finish(&mut late, 0, LookaheadFollowerStop::SealRequested);
        finish(&mut failing, 0, LookaheadFollowerStop::ScoutDisconnected);
        assert!(runtime.is_breaker_open());

        let (mut probe, _probe_gate) = gated_run(&runtime, Some(Ok(finished_output(None))), false);
        if recovers {
            finish(&mut probe, 3, LookaheadFollowerStop::ScoutFinished);
            assert!(!runtime.is_breaker_open(), "the probe succeeded");
        }
        drop(late_gate);
        wait_until("the late scout has exited", || runtime.running_scouts() == 2);
        assert!(runtime.is_breaker_open());

        if !recovers {
            let recorder = PrometheusBuilder::new().build_recorder();
            let prometheus_handle = recorder.handle();
            metrics::with_local_recorder(&recorder, || {
                finish(&mut probe, 3, LookaheadFollowerStop::ScoutFinished);
            });
            assert!(runtime.is_breaker_open(), "the late panic already ended the probe");
            assert_eq!(
                read_counter(&prometheus_handle.render(), "base_builder_lookahead_breaker_open"),
                1
            );
        }
    }

    #[test]
    fn builds_without_a_worker_age_out_failures() {
        let runtime = observe_runtime(1, 2);
        assert!(!fail_earlier_build(&runtime));
        let (handle, _gate) = gated_run(&runtime, None, false);
        assert!(runtime.mark_stuck(&handle.worker));
        let window_builds = runtime.update_breaker(|breaker| breaker.window_builds());
        for _ in 0..window_builds {
            assert_eq!(runtime.decide_path().path, LookaheadBuildPath::NoWorker);
        }
        assert_eq!(window_failures(&runtime), 0);
        assert!(!fail_earlier_build(&runtime));
    }

    /// The pool's lock can be held elsewhere, so discarding an index must not block the build.
    #[rstest::rstest]
    #[case::on_time(true)]
    #[case::late(false)]
    fn unsealed_dormancy_is_discarded_off_the_build_thread(#[case] on_time: bool) {
        let runtime = observe_runtime(2, 1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(0);
        let index = DormancyBuild::new(1, ValidityClock::new(Duration::ZERO), move |sealed| {
            assert!(sealed.is_none());
            let _ = release_rx.recv();
        });
        let index = runtime.guard_dormancy(|| Some(index)).expect("index taken");
        let (mut handle, gate) = gated_run(&runtime, None, false);
        let mut output = Some(Ok(finished_output(Some(index))));
        if on_time {
            handle.run.publish(output.take().expect("scout output"));
        }
        let stitched = finish(&mut handle, 1, LookaheadFollowerStop::SealRequested);
        assert!(stitched.dormancy.is_none());
        if let Some(late) = output {
            handle.run.publish(late);
        }
        drop(gate);
        settle(&runtime);
        assert_eq!(runtime.dormancy_discards(), 1);

        assert!(runtime.begin_dormancy(|| None::<ScoutDormancy>).is_none());
        assert_eq!(runtime.dormancy_held_builds(), 1);
        drop(release_tx);
        wait_until("the index is released", || !runtime.scout_holds_dormancy());
        assert!(runtime.begin_dormancy(|| None::<ScoutDormancy>).is_none());
        assert_eq!(runtime.dormancy_held_builds(), 1, "no scout holds the index");
    }

    /// The pool can lend its index to a scout just before another build asks for it.
    #[test]
    fn build_starting_while_a_scout_takes_the_index_is_counted() {
        let runtime = observe_runtime(2, 1);
        let taken = runtime.guard_dormancy(|| {
            assert!(runtime.begin_dormancy(|| None::<ScoutDormancy>).is_none());
            None
        });
        assert!(taken.is_none());
        assert_eq!(runtime.dormancy_held_builds(), 1);
        assert!(!runtime.scout_holds_dormancy(), "a failed attempt holds nothing");
    }

    #[test]
    fn stitched_dormancy_is_discarded_if_the_build_never_seals() {
        let runtime = observe_runtime(2, 1);
        let (index, discarded) = dormancy_index(&runtime);
        let (mut handle, _gate) =
            gated_run(&runtime, Some(Ok(finished_output(Some(index)))), false);
        let stitched = finish(&mut handle, 3, LookaheadFollowerStop::ScoutFinished);
        assert!(stitched.dormancy.is_some());
        assert_eq!(runtime.dormancy_discards(), 0);

        // A build that is cancelled or fails after stitching drops the stitched state.
        drop(stitched);
        assert_eq!(runtime.dormancy_discards(), 1);
        let discarded_on =
            discarded.recv_timeout(Duration::from_secs(10)).expect("index discarded");
        assert_eq!(discarded_on.as_deref(), Some("lookahead-disposer"));
    }

    /// A build that fails before following its scout drops the handle without sealing the run.
    #[rstest::rstest]
    #[case::finished_scout(true, false, 0)]
    #[case::late_result(false, false, 0)]
    #[case::late_panic(false, true, 1)]
    fn abandoned_build_leaves_the_run_accounted_for(
        #[case] published: bool,
        #[case] panics: bool,
        #[case] failures: usize,
    ) {
        let runtime = observe_runtime(2, 10);
        let (index, discarded) = dormancy_index(&runtime);
        let (handle, gate) = gated_run(&runtime, None, panics);
        let run = Arc::clone(&handle.run);
        let mut output = Some(Ok(finished_output(Some(index))));
        if published {
            run.publish(output.take().expect("scout output"));
        }
        drop(handle);
        if let Some(late) = output {
            run.publish(late);
        }
        drop(gate);
        settle(&runtime);
        assert_eq!(window_failures(&runtime), failures);
        assert_eq!(runtime.dormancy_discards(), 1);
        discarded.recv_timeout(Duration::from_secs(10)).expect("index discarded");
    }

    #[test]
    fn scout_outliving_the_runtime_discards_its_index_off_thread() {
        let runtime = observe_runtime(2, 1);
        let (index, discarded) = dormancy_index(&runtime);
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(0);
        let handle = spawn_run(&runtime, move || {
            let _index = index;
            let _ = gate_rx.recv();
            panic!("intentional scout test panic");
        });
        // The worker now holds the last reference to the runtime.
        drop(handle);
        drop(runtime);
        drop(gate_tx);
        let discarded_on =
            discarded.recv_timeout(Duration::from_secs(10)).expect("index discarded");
        assert_eq!(discarded_on.as_deref(), Some("lookahead-disposer"));
    }

    /// Dropped transactions, each with whether it was evicted.
    pub type DropReports = crossbeam_channel::Receiver<(TxHash, bool)>;

    /// An enforced run whose worker runs `scout` with the run, and the eviction's rejection cache,
    /// removed hashes, and reported drops.
    fn enforced_run(
        runtime: &Arc<LookaheadRuntime>,
        scout: impl FnOnce(&ScoutRun) + Send + 'static,
    ) -> (LookaheadBuildHandle, RejectionCache, crossbeam_channel::Receiver<Vec<TxHash>>, DropReports)
    {
        let rejection_cache = RejectionCache::default();
        let (removed_tx, removed_rx) = crossbeam_channel::unbounded();
        let (reported_tx, reported_rx) = crossbeam_channel::unbounded();
        let eviction = LookaheadDropEviction::new(
            rejection_cache.clone(),
            Arc::new(NoopMeteringProvider),
            move |hashes| {
                let _ = removed_tx.send(hashes);
            },
            move |tx_hash, evicted| {
                let _ = reported_tx.send((tx_hash, evicted));
            },
        );
        let run = ScoutRun::new(Arc::clone(runtime), runtime.decide_path().admission)
            .with_drop_eviction(eviction);
        (spawn_scout(runtime, Arc::new(run), scout), rejection_cache, removed_rx, reported_rx)
    }

    fn enforce_runtime(max_stuck_workers: usize) -> Arc<LookaheadRuntime> {
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_millis(50),
            stuck_grace: Duration::ZERO,
            max_stuck_workers,
            breaker_failures: 1,
            ..LookaheadConfig::default()
        };
        Arc::new(LookaheadRuntime::new(config).expect("valid lookahead config"))
    }

    fn dropped(byte: u8, millis: u64, accepted_before: u64) -> LookaheadDrop {
        LookaheadDrop {
            tx_hash: TxHash::with_last_byte(byte),
            sender: Address::ZERO,
            nonce: 0,
            reason: LookaheadDropReason::Interrupted,
            evm_duration: Duration::from_millis(millis),
            accepted_before,
        }
    }

    /// Ways a scout can end after it dropped candidates.
    #[derive(Debug, Clone, Copy)]
    pub enum ScoutEnd {
        Publishes,
        Fails,
        Panics,
    }

    /// Each drop is evicted or counted once, whether it was made before or after the build sealed,
    /// and even if the scout then panics.
    #[rstest::rstest]
    fn drops_are_accounted_for_once_however_the_scout_ends(
        #[values(ScoutEnd::Publishes, ScoutEnd::Fails, ScoutEnd::Panics)] end: ScoutEnd,
        #[values(None, Some(LookaheadFollowerDivergence::GasMismatch))] divergence: Option<
            LookaheadFollowerDivergence,
        >,
    ) {
        let runtime = enforce_runtime(2);
        // The follower stops after two transactions. A drop right after the second ran on state the
        // follower confirmed. A drop after the third did not.
        let known = dropped(1, 60, 2);
        let known_unconfirmed = dropped(4, 60, 3);
        let late = dropped(2, 60, 2);
        let late_unconfirmed = dropped(5, 60, 3);
        let (known_tx, known_rx) = crossbeam_channel::bounded::<()>(1);
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(0);
        let (mut handle, rejection_cache, removed, reported) = enforced_run(&runtime, move |run| {
            run.record_drop(known);
            run.record_drop(known_unconfirmed);
            let _ = known_tx.send(());
            let _ = gate_rx.recv();
            for dropped in [late, late_unconfirmed] {
                run.record_drop(dropped);
            }
            match end {
                ScoutEnd::Publishes => {
                    run.publish(Ok(LookaheadScoutOutput::cancelled(Duration::from_millis(70))));
                }
                ScoutEnd::Fails => {
                    run.publish(Err(LookaheadScoutError::Execution("evm error".to_owned())));
                }
                ScoutEnd::Panics => panic!("intentional scout test panic"),
            }
        });
        known_rx.recv_timeout(Duration::from_secs(10)).expect("scout made its first drops");
        let stitched = handle.finish_and_stitch(
            &LookaheadFollowerStats { committed: 2, ..Default::default() },
            divergence,
            &CancelOnDrop::default(),
        );
        assert_eq!(stitched.drops, vec![known, known_unconfirmed]);
        let evicts = divergence.is_none();
        assert_eq!(rejection_cache.is_rejected(&known.tx_hash), evicts);
        assert!(!rejection_cache.is_rejected(&late.tx_hash));

        drop(gate_tx);
        settle(&runtime);
        assert_eq!(rejection_cache.is_rejected(&late.tx_hash), evicts);
        for kept in [known_unconfirmed, late_unconfirmed] {
            assert!(!rejection_cache.is_rejected(&kept.tx_hash));
        }
        assert_eq!(runtime.unconfirmed_drops(), if evicts { 2 } else { 4 });
        let expected =
            if evicts { vec![vec![known.tx_hash], vec![late.tx_hash]] } else { Vec::new() };
        for hashes in expected {
            assert_eq!(removed.recv_timeout(Duration::from_secs(10)), Ok(hashes));
        }
        assert_eq!(runtime.eviction_stats().enqueued, if evicts { 2 } else { 0 });
        assert_eq!(
            reported.try_iter().collect::<Vec<_>>(),
            [
                (known.tx_hash, evicts),
                (known_unconfirmed.tx_hash, false),
                (late.tx_hash, evicts),
                (late_unconfirmed.tx_hash, false),
            ]
        );
    }

    #[test]
    fn drops_before_a_panic_are_evicted_when_the_scout_ends_first() {
        let runtime = enforce_runtime(2);
        let confirmed = dropped(1, 60, 1);
        let unconfirmed = dropped(2, 60, 2);
        let (mut handle, rejection_cache, _removed, _reported) =
            enforced_run(&runtime, move |run| {
                run.record_drop(confirmed);
                run.record_drop(unconfirmed);
                panic!("intentional scout test panic");
            });
        settle(&runtime);
        let stitched = finish(&mut handle, 1, LookaheadFollowerStop::ScoutDisconnected);
        assert_eq!(stitched.drops, vec![confirmed, unconfirmed]);
        assert!(rejection_cache.is_rejected(&confirmed.tx_hash));
        assert!(!rejection_cache.is_rejected(&unconfirmed.tx_hash));
        assert_eq!(runtime.unconfirmed_drops(), 1);
        assert!(runtime.is_breaker_open());
    }

    /// The scout makes drops while its build seals. Whichever side the run's lock assigns each drop
    /// to, it is evicted or counted exactly once.
    #[test]
    fn drops_racing_the_seal_are_accounted_for_once() {
        let runtime = enforce_runtime(2);
        for round in 1..=40 {
            // The follower stops after one transaction, so it confirms every other drop.
            let drops = [(1, 1), (2, 2), (3, 1), (4, 2), (5, 1), (6, 2), (7, 1), (8, 2)]
                .map(|(byte, accepted_before)| dropped(byte, 60, accepted_before));
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let scout_barrier = Arc::clone(&barrier);
            let (mut handle, _rejection_cache, removed, reported) =
                enforced_run(&runtime, move |run| {
                    scout_barrier.wait();
                    for dropped in drops {
                        run.record_drop(dropped);
                    }
                    run.publish(Ok(LookaheadScoutOutput::cancelled(Duration::ZERO)));
                });
            barrier.wait();
            finish(&mut handle, 1, LookaheadFollowerStop::SealRequested);
            settle(&runtime);

            let mut evicted = Vec::new();
            while evicted.len() < 4 {
                evicted.extend(
                    removed.recv_timeout(Duration::from_secs(10)).expect("confirmed drop evicted"),
                );
            }
            evicted.sort_unstable();
            assert_eq!(evicted, [1, 3, 5, 7].map(TxHash::with_last_byte));
            assert_eq!(runtime.eviction_stats().enqueued, round * 4);
            assert_eq!(runtime.unconfirmed_drops(), round * 4);
            assert_eq!(reported.try_iter().count(), drops.len());
        }
    }

    #[test]
    fn abandoned_build_leaves_drops_unconfirmed() {
        let runtime = enforce_runtime(2);
        let early = dropped(1, 60, 0);
        let late = dropped(2, 60, 0);
        let (early_tx, early_rx) = crossbeam_channel::bounded::<()>(1);
        let (gate_tx, gate_rx) = crossbeam_channel::bounded::<()>(0);
        let (handle, rejection_cache, _removed, _reported) = enforced_run(&runtime, move |run| {
            run.record_drop(early);
            let _ = early_tx.send(());
            let _ = gate_rx.recv();
            run.record_drop(late);
        });
        early_rx.recv_timeout(Duration::from_secs(10)).expect("scout made its first drop");
        drop(handle);
        assert_eq!(runtime.unconfirmed_drops(), 1);
        drop(gate_tx);
        settle(&runtime);
        assert_eq!(runtime.unconfirmed_drops(), 2);
        assert!(!rejection_cache.is_rejected(&early.tx_hash));
        assert!(!rejection_cache.is_rejected(&late.tx_hash));
    }

    /// A stuck candidate is accounted for at seal, and not again when its worker finally drops it.
    #[rstest::rstest]
    #[case::stuck_on_confirmed_state(0)]
    #[case::stuck_past_confirmed_state(1)]
    fn stuck_candidate_is_accounted_for_once_and_keeps_the_breaker_closed(
        #[case] stuck_after: u64,
    ) {
        let runtime = enforce_runtime(1);
        let earlier = dropped(0x42, 60, 0);
        let stuck = dropped(0x99, 200, stuck_after);
        let progress = Arc::new(LookaheadProgress::new());
        let worker_progress = Arc::clone(&progress);
        let (started_tx, started_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(0);
        let (mut handle, rejection_cache, _removed, reported) =
            enforced_run(&runtime, move |run| {
                run.record_drop(earlier);
                let _guard =
                    LookaheadProgressGuard::begin(&worker_progress, stuck.tx_hash, stuck_after);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                run.record_drop(stuck);
                run.publish(Ok(LookaheadScoutOutput::cancelled(Duration::from_millis(200))));
            });
        started_rx.recv_timeout(Duration::from_secs(10)).expect("scout started");
        handle.progress = progress;
        // Any candidate still in flight counts as stuck.
        handle.stuck_timeout = Some(Duration::ZERO);

        let stitched = finish(&mut handle, 0, LookaheadFollowerStop::ScoutStuck);
        assert!(stitched.strict_prefix);
        assert_eq!(stitched.drops, vec![earlier]);
        assert_eq!(stitched.stuck_tx, Some(stuck.tx_hash));
        assert_eq!(runtime.stuck_workers(), 1);

        drop(release_tx);
        settle(&runtime);
        assert!(rejection_cache.is_rejected(&earlier.tx_hash));
        assert_eq!(rejection_cache.is_rejected(&stuck.tx_hash), stuck_after == 0);
        assert_eq!(runtime.unconfirmed_drops(), stuck_after);
        assert_eq!(runtime.eviction_stats().enqueued, 2 - stuck_after);
        assert_eq!(
            reported.try_iter().collect::<Vec<_>>(),
            [(earlier.tx_hash, true), (stuck.tx_hash, stuck_after == 0)]
        );
        assert!(!runtime.is_breaker_open());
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
