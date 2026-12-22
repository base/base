//! Accounting for scout outcomes that arrive after the build thread has moved on.
//!
//! Sealing never waits for the scout, so a run can still be returning, or still executing, when
//! its build finishes. [`PendingScoutOutcome`] keeps such a run until its worker exits so late
//! results, errors, and panics still reach the metrics and the circuit breaker.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::TxHash;
use base_execution_lookahead::{
    LookaheadDrop, LookaheadFailureKind, LookaheadMetrics, LookaheadTruncationCause,
    LookaheadWorkerFailure, LookaheadWorkerHandle,
};
use crossbeam_channel::{Receiver, TryRecvError};
use tracing::warn;

use crate::{
    LookaheadRuntime, LookaheadScoutError, LookaheadScoutOutput, RejectionCache,
    RejectionCacheMetrics,
};

/// Result produced by one scout run.
pub type LookaheadScoutResult = Result<LookaheadScoutOutput, LookaheadScoutError>;

/// Circuit-breaker verdict for one lookahead build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookaheadVerdict {
    /// The scout and follower completed cleanly.
    Success,
    /// The run was stopped before it proved anything about worker health.
    Inconclusive,
    /// The run failed in a breaker-eligible way.
    Failure(LookaheadFailureKind),
}

/// Everything newly observed by one [`ScoutRun::poll`].
#[derive(Debug)]
pub struct ScoutPoll {
    /// Scout result, if one has arrived.
    pub outcome: Option<LookaheadScoutResult>,
    /// How the worker exited, or `None` while its job is still running or returning.
    pub exit: Option<Result<(), LookaheadWorkerFailure>>,
}

/// Receiving side of one dispatched scout job.
///
/// A scout publishes its result on `published` before it closes the accepted-transaction feed, so
/// a follower that saw the feed close always finds the result here. The worker handle reports when
/// the job has actually returned, which is later because the scout still has to drop its state.
#[derive(Debug)]
pub struct ScoutRun {
    /// Handle to the worker executing the job.
    pub worker: LookaheadWorkerHandle<LookaheadScoutResult>,
    /// Channel carrying the result published before the feed closed.
    pub published: Option<Receiver<LookaheadScoutResult>>,
}

impl ScoutRun {
    /// Polls the published result and the worker exit without blocking.
    pub fn poll(&self) -> ScoutPoll {
        // The worker must be read first. Once it has exited, anything it published is already in
        // the channel, so the published result always takes precedence over the return value.
        let (returned, exit) = match self.worker.try_recv_summary() {
            Ok(Ok(result)) => (Some(result), Some(Ok(()))),
            Ok(Err(failure)) => (None, Some(Err(failure))),
            Err(TryRecvError::Disconnected) => {
                (None, Some(Err(LookaheadWorkerFailure::Disconnected)))
            }
            Err(TryRecvError::Empty) => (None, None),
        };
        let published = self.published.as_ref().and_then(|published| published.try_recv().ok());
        ScoutPoll { outcome: published.or(returned), exit }
    }
}

/// Tracks whether a scout run took the dormancy index and whether that was accounted for.
#[derive(Debug, Default)]
pub struct ScoutDormancy {
    /// Set by the scout once it holds the dormancy index.
    pub started: Arc<AtomicBool>,
    /// Whether the index was sealed by the build or already counted as discarded.
    pub accounted: bool,
}

impl ScoutDormancy {
    /// Returns `true` once the scout has taken the dormancy index.
    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    /// Counts the index as discarded, at most once per run and only if the scout took it.
    pub fn record_discard_once(&mut self) {
        if !self.accounted && self.is_started() {
            self.accounted = true;
            LookaheadMetrics.record_dormancy_discard();
        }
    }
}

/// Evicts candidates that an enforce-mode scout dropped for exceeding the deadline.
#[derive(Clone)]
pub struct LookaheadDropEviction {
    rejection_cache: RejectionCache,
    remove: Arc<dyn Fn(Vec<TxHash>) + Send + Sync>,
}

impl LookaheadDropEviction {
    /// Creates an eviction that marks hashes in `rejection_cache` and takes them out of the pool
    /// with `remove`.
    pub fn new(
        rejection_cache: RejectionCache,
        remove: impl Fn(Vec<TxHash>) + Send + Sync + 'static,
    ) -> Self {
        Self { rejection_cache, remove: Arc::new(remove) }
    }

    /// Returns the dropped transactions that ran for at least `deadline`.
    ///
    /// Stopping a scout interrupts its current transaction the same way an expired deadline does.
    /// Such a transaction did nothing wrong and stays in the pool.
    pub fn overran(drops: &[LookaheadDrop], deadline: Duration) -> Vec<TxHash> {
        drops.iter().filter(|drop| drop.evm_duration >= deadline).map(|drop| drop.tx_hash).collect()
    }

    /// Marks `hashes` as rejected at once and queues their pool removal without blocking.
    ///
    /// Later builds skip the hashes even if the removal is delayed or dropped.
    pub fn evict(&self, runtime: &LookaheadRuntime, hashes: Vec<TxHash>) {
        if hashes.is_empty() {
            return;
        }
        let count = hashes.len();
        self.rejection_cache.mark_rejected(&hashes);
        RejectionCacheMetrics::insertions().increment(count as u64);
        RejectionCacheMetrics::size().set(self.rejection_cache.entry_count() as f64);
        let remove = Arc::clone(&self.remove);
        runtime.enqueue_eviction("enforce_drop", count, move || remove(hashes));
    }
}

impl fmt::Debug for LookaheadDropEviction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LookaheadDropEviction")
            .field("rejection_cache", &self.rejection_cache)
            .finish_non_exhaustive()
    }
}

/// Scout run retained after its build finished, until its worker exits.
#[derive(Debug)]
pub struct PendingScoutOutcome {
    /// The run being waited on.
    pub run: ScoutRun,
    /// Dormancy accounting carried over from the build.
    pub dormancy: ScoutDormancy,
    /// Transactions the follower committed from this run.
    pub committed: u64,
    /// Circuit-breaker admission epoch of the build.
    pub breaker_epoch: u64,
    /// Whether the scout result was already consumed.
    pub outcome_received: bool,
    /// Breaker verdict not yet recorded, held back because a late failure would replace it.
    pub verdict: Option<LookaheadVerdict>,
    /// Whether a failure was already attributed to this run.
    pub failed: bool,
    /// Evicts drops reported after the build finished. `None` unless the build enforced the
    /// deadline and followed the scout without diverging.
    pub drop_eviction: Option<LookaheadDropEviction>,
    /// Hashes the build already evicted.
    pub evicted: Vec<TxHash>,
}

impl PendingScoutOutcome {
    /// Polls the run without blocking and returns `true` once its worker has exited.
    pub fn poll(&mut self, runtime: &LookaheadRuntime) -> bool {
        let ScoutPoll { outcome, exit } = self.run.poll();
        if let Some(outcome) = outcome
            && !self.outcome_received
        {
            self.outcome_received = true;
            match outcome {
                Ok(output) => {
                    output.record_metrics(self.committed, runtime.config());
                    if let Some(eviction) = &self.drop_eviction {
                        let mut late = LookaheadDropEviction::overran(
                            &output.drops,
                            runtime.config().deadline,
                        );
                        late.retain(|hash| !self.evicted.contains(hash));
                        eviction.evict(runtime, late);
                    }
                    // The block sealed without this result, so its evictions and dormancy state
                    // describe transactions that block may not contain.
                    if self.verdict.is_some() && !self.failed {
                        self.verdict = Some(output.verdict());
                    }
                }
                Err(error) => {
                    warn!(
                        target: "payload_builder",
                        error = ?error,
                        "lookahead scout returned an error after its build finished"
                    );
                    LookaheadMetrics.record_truncated(LookaheadTruncationCause::Failure);
                    self.fail(error.failure_kind());
                }
            }
        }
        let Some(exit) = exit else {
            return false;
        };
        match exit {
            Err(LookaheadWorkerFailure::Panic(message)) => {
                warn!(
                    target: "payload_builder",
                    panic = %message,
                    "lookahead scout panicked after its build finished"
                );
                if !self.outcome_received {
                    LookaheadMetrics.record_truncated(LookaheadTruncationCause::Failure);
                }
                self.fail(LookaheadFailureKind::Panic);
            }
            Err(LookaheadWorkerFailure::Disconnected) if !self.outcome_received => {
                warn!(
                    target: "payload_builder",
                    "lookahead scout disconnected after its build finished"
                );
                LookaheadMetrics.record_truncated(LookaheadTruncationCause::Failure);
                self.fail(LookaheadFailureKind::Disconnected);
            }
            Err(LookaheadWorkerFailure::Disconnected) | Ok(()) => {}
        }
        self.dormancy.record_discard_once();
        self.commit_verdict(runtime);
        true
    }

    /// Replaces the verdict with a failure unless one was already attributed to this run.
    pub const fn fail(&mut self, kind: LookaheadFailureKind) {
        if !self.failed {
            self.failed = true;
            self.verdict = Some(LookaheadVerdict::Failure(kind));
        }
    }

    /// Records the held verdict on the circuit breaker, if it has not been recorded yet.
    pub fn commit_verdict(&mut self, runtime: &LookaheadRuntime) {
        if let Some(verdict) = self.verdict.take() {
            runtime.record_verdict(verdict, self.breaker_epoch);
        }
    }

    /// Returns `true` while the scout may still hold the dormancy index.
    pub fn holds_dormancy(&self) -> bool {
        !self.outcome_received && self.dormancy.is_started()
    }
}
