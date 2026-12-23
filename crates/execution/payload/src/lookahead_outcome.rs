//! Accounting for scout outcomes that arrive after the build thread has moved on.
//!
//! Sealing never waits for the scout, so a run can still be returning, or still executing, when
//! its build finishes. [`PendingScoutOutcome`] keeps such a run until its worker exits so late
//! results, errors, and panics still reach the metrics and the circuit breaker.

use std::{
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use alloy_primitives::TxHash;
use base_execution_lookahead::{
    LookaheadDrop, LookaheadFailureKind, LookaheadFeed, LookaheadMetrics, LookaheadProgress,
    LookaheadTruncationCause, LookaheadWorkerFailure, LookaheadWorkerHandle,
};
use base_execution_txpool::DormancyBuild;
use crossbeam_channel::{Receiver, Sender, TryRecvError};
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
    /// The follower consumed everything the scout accepted, and neither was stopped.
    Success,
    /// The run was stopped before it proved anything about worker health.
    Inconclusive,
    /// The run failed in a breaker-eligible way.
    Failure(LookaheadFailureKind),
}

/// Publishes a scout's result and closes the accepted-transaction feed, in that order.
///
/// Holds its own sender on the feed, so the feed stays open on every return path until a result is
/// published. If the scout panics, unwinding drops this value and closes the feed with nothing
/// published, which the follower must treat as an unknown outcome.
#[derive(Debug)]
pub struct ScoutPublisher<T> {
    results: Sender<LookaheadScoutResult>,
    feed: Option<LookaheadFeed<T>>,
    progress: Arc<LookaheadProgress>,
}

impl<T> ScoutPublisher<T> {
    /// Creates a publisher that keeps `feed` open until it publishes on `results`.
    pub const fn new(
        results: Sender<LookaheadScoutResult>,
        feed: LookaheadFeed<T>,
        progress: Arc<LookaheadProgress>,
    ) -> Self {
        Self { results, feed: Some(feed), progress }
    }

    /// Publishes `result` and releases the feed. Only the first call has an effect.
    pub fn publish(&mut self, result: LookaheadScoutResult) {
        let Some(feed) = self.feed.take() else { return };
        let completed = result.as_ref().is_ok_and(|output| !output.cancelled);
        let _ = self.results.try_send(result);
        if completed {
            self.progress.mark_finished();
        }
        drop(feed);
    }
}

/// Drops unsealed dormancy indexes on a background thread.
///
/// Dropping one takes the pool's write lock, so the build thread must not do it. The queue needs no
/// capacity limit because a pool lends its index to one build at a time.
#[derive(Debug)]
pub struct DormancyDisposer {
    sender: Sender<DormancyBuild>,
    waiting: Arc<AtomicUsize>,
}

impl DormancyDisposer {
    /// Spawns the disposal thread, which exits once this value is dropped and the queue is empty.
    pub fn new() -> Self {
        let (sender, receiver) = crossbeam_channel::unbounded::<DormancyBuild>();
        let waiting = Arc::new(AtomicUsize::new(0));
        let remaining = Arc::clone(&waiting);
        thread::Builder::new()
            .name("lookahead-disposer".to_owned())
            .spawn(move || {
                for index in receiver {
                    if catch_unwind(AssertUnwindSafe(|| drop(index))).is_err() {
                        warn!(target: "payload_builder", "discarding a dormancy index panicked");
                    }
                    remaining.fetch_sub(1, Ordering::AcqRel);
                }
            })
            .expect("spawn lookahead disposer thread");
        Self { sender, waiting }
    }

    /// Queues `index` to be dropped, without blocking.
    pub fn dispose(&self, index: DormancyBuild) {
        self.waiting.fetch_add(1, Ordering::AcqRel);
        let _ = self.sender.send(index);
    }

    /// Returns the number of indexes not dropped yet.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Acquire)
    }
}

impl Default for DormancyDisposer {
    fn default() -> Self {
        Self::new()
    }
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

    /// Evicts the drops that exceeded the deadline on state the follower confirmed, and counts the
    /// other over-deadline drops.
    ///
    /// `confirmed` is the number of the scout's accepted transactions that the follower committed
    /// with matching results, or `None` if the follower diverged or never reported. A drop made after
    /// that point ran on state the block does not have, so its timing is no evidence against it.
    ///
    /// Stopping a scout interrupts its current transaction the same way an expired deadline does.
    /// Such a transaction did not run for the whole deadline and is neither evicted nor counted.
    ///
    /// `handled` lists hashes already evicted or counted for this run, so reporting a drop again has
    /// no effect.
    pub fn evict_confirmed(
        &self,
        runtime: &LookaheadRuntime,
        drops: &[LookaheadDrop],
        confirmed: Option<u64>,
        handled: &mut Vec<TxHash>,
    ) {
        let mut evicted = Vec::new();
        let mut unconfirmed = 0;
        for dropped in drops {
            if dropped.evm_duration < runtime.config().deadline
                || handled.contains(&dropped.tx_hash)
            {
                continue;
            }
            handled.push(dropped.tx_hash);
            if confirmed.is_some_and(|confirmed| dropped.accepted_before <= confirmed) {
                evicted.push(dropped.tx_hash);
            } else {
                unconfirmed += 1;
            }
        }
        if unconfirmed > 0 {
            runtime.record_unconfirmed_drops(unconfirmed);
        }
        self.evict(runtime, evicted);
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
    /// Whether a verdict was already recorded for this run.
    pub verdict_recorded: bool,
    /// Whether a failure was already attributed to this run.
    pub failed: bool,
    /// Evicts drops reported after the build finished. `None` unless the build enforced the
    /// deadline.
    pub drop_eviction: Option<LookaheadDropEviction>,
    /// Number of the scout's accepted transactions the follower confirmed. `None` if it diverged or
    /// never reported.
    pub confirmed: Option<u64>,
    /// Hashes of drops the build already evicted or counted.
    pub handled_drops: Vec<TxHash>,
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
                        eviction.evict_confirmed(
                            runtime,
                            &output.drops,
                            self.confirmed,
                            &mut self.handled_drops,
                        );
                    }
                    // The block sealed without this result, so its evictions and dormancy state
                    // describe transactions that block may not contain. The build did not follow
                    // the scout to the end either, so the result is no evidence of success.
                    if let Some(index) = output.dormancy {
                        runtime.dispose_dormancy(index);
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
    ///
    /// A failure found after another verdict was recorded counts against the current breaker epoch,
    /// because recording that verdict may have ended the epoch this run was admitted in.
    pub fn commit_verdict(&mut self, runtime: &LookaheadRuntime) {
        match self.verdict.take() {
            Some(LookaheadVerdict::Failure(kind)) if self.verdict_recorded => {
                runtime.record_late_failure(kind);
            }
            Some(verdict) => runtime.record_verdict(verdict, self.breaker_epoch),
            None => return,
        }
        self.verdict_recorded = true;
    }

    /// Returns `true` while the scout may still hold the dormancy index.
    pub fn holds_dormancy(&self) -> bool {
        !self.outcome_received && self.dormancy.is_started()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base_execution_lookahead::LookaheadChannel;
    use crossbeam_channel::RecvTimeoutError;

    use super::*;

    #[test]
    fn publisher_publishes_error_before_closing_feed() {
        let (feed, accepted) = LookaheadChannel::bounded::<u64>(1);
        let (results, published) = crossbeam_channel::bounded(1);
        let progress = Arc::new(LookaheadProgress::new());
        let mut publisher = ScoutPublisher::new(results, feed.clone(), Arc::clone(&progress));
        drop(feed);
        assert_eq!(
            accepted.recv_timeout(Duration::ZERO).unwrap_err(),
            RecvTimeoutError::Timeout,
            "the feed stays open until a result is published"
        );

        let error = LookaheadScoutError::Setup("provider error".to_owned());
        let scout_error = error.clone();
        let scout = thread::spawn(move || publisher.publish(Err(scout_error)));
        assert_eq!(
            accepted.recv_timeout(Duration::from_secs(10)).unwrap_err(),
            RecvTimeoutError::Disconnected
        );
        let result = published.try_recv().expect("published before the feed closed");
        assert_eq!(result.unwrap_err(), error);
        assert!(!progress.is_finished());
        scout.join().expect("publisher thread");
    }

    #[test]
    fn panicking_scout_closes_feed_without_a_result() {
        let (feed, accepted) = LookaheadChannel::bounded::<u64>(1);
        let (results, published) = crossbeam_channel::bounded(1);
        let progress = Arc::new(LookaheadProgress::new());
        let publisher = ScoutPublisher::new(results, feed, Arc::clone(&progress));
        let scout = thread::spawn(move || {
            let _publisher = publisher;
            panic!("intentional scout test panic");
        });
        assert!(scout.join().is_err());
        assert_eq!(
            accepted.recv_timeout(Duration::ZERO).unwrap_err(),
            RecvTimeoutError::Disconnected
        );
        assert!(published.try_recv().is_err());
        assert!(!progress.is_finished());
    }
}
