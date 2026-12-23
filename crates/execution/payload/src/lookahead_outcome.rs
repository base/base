//! Accounting for how one scout run ended.
//!
//! Sealing never waits for the scout, so a run can still be returning, or still executing, when
//! its build finishes. The build and the scout's worker share one [`ScoutRun`], and whichever of
//! them finishes last accounts for what the other could not see. Late results, errors, and panics
//! therefore reach the metrics and the circuit breaker without a later build.

use std::{
    ops::{Deref, DerefMut},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
};

use alloy_primitives::B256;
use base_execution_lookahead::{
    LookaheadAdmission, LookaheadExecutor, LookaheadFailureKind, LookaheadFeed, LookaheadMetrics,
    LookaheadProgress, LookaheadTruncationCause,
};
use base_execution_txpool::DormancyBuild;
use crossbeam_channel::Sender;
use revm::database::BundleState;
use tracing::warn;

use crate::{LookaheadRuntime, LookaheadScoutError, LookaheadScoutOutput};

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
    run: Arc<ScoutRun>,
    feed: Option<LookaheadFeed<T>>,
    progress: Arc<LookaheadProgress>,
}

impl<T> ScoutPublisher<T> {
    /// Creates a publisher that keeps `feed` open until it publishes to `run`.
    pub const fn new(
        run: Arc<ScoutRun>,
        feed: LookaheadFeed<T>,
        progress: Arc<LookaheadProgress>,
    ) -> Self {
        Self { run, feed: Some(feed), progress }
    }

    /// Publishes `result` and releases the feed. Only the first call has an effect.
    pub fn publish(&mut self, result: LookaheadScoutResult) {
        let Some(feed) = self.feed.take() else { return };
        let completed = result.as_ref().is_ok_and(|output| !output.cancelled);
        self.run.publish(result);
        if completed {
            self.progress.mark_finished();
        }
        drop(feed);
    }
}

/// Counts one lent dormancy index until it is sealed or discarded.
#[derive(Debug)]
pub struct DormancyHold(Arc<AtomicUsize>);

impl DormancyHold {
    /// Adds one to `held` until the returned value is dropped.
    pub fn new(held: Arc<AtomicUsize>) -> Self {
        held.fetch_add(1, Ordering::AcqRel);
        Self(held)
    }
}

impl Drop for DormancyHold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Drops unsealed dormancy indexes on a background thread.
///
/// Dropping one takes the pool's write lock, so the build thread must not do it. The queue needs no
/// capacity limit because a pool lends its index to one build at a time.
#[derive(Debug)]
pub struct DormancyDisposer {
    sender: Sender<(DormancyBuild, DormancyHold)>,
    held: Arc<AtomicUsize>,
    discards: Arc<AtomicU64>,
}

impl DormancyDisposer {
    /// Spawns the disposal thread, which exits once this value and every index it guards are gone.
    pub fn new() -> Self {
        let (sender, receiver) = crossbeam_channel::unbounded::<(DormancyBuild, DormancyHold)>();
        thread::Builder::new()
            .name("lookahead-disposer".to_owned())
            .spawn(move || {
                for index in receiver {
                    if catch_unwind(AssertUnwindSafe(|| drop(index))).is_err() {
                        warn!(target: "payload_builder", "discarding a dormancy index panicked");
                    }
                }
            })
            .expect("spawn lookahead disposer thread");
        Self { sender, held: Arc::default(), discards: Arc::default() }
    }

    /// Takes an index with `begin` and wraps it so that dropping it unsealed discards it on the
    /// disposal thread.
    ///
    /// The hold is counted before `begin` runs, so the pool never lends an index that
    /// [`Self::held`] does not show yet.
    pub fn guard(&self, begin: impl FnOnce() -> Option<DormancyBuild>) -> Option<ScoutDormancy> {
        let hold = DormancyHold::new(Arc::clone(&self.held));
        let index = begin()?;
        Some(ScoutDormancy {
            index: Some((index, hold)),
            sender: self.sender.clone(),
            discards: Arc::clone(&self.discards),
        })
    }

    /// Returns the number of guarded indexes not yet returned to their pool.
    pub fn held(&self) -> usize {
        self.held.load(Ordering::Acquire)
    }

    /// Returns the number of guarded indexes that were dropped unsealed.
    pub fn discards(&self) -> u64 {
        self.discards.load(Ordering::Acquire)
    }
}

impl Default for DormancyDisposer {
    fn default() -> Self {
        Self::new()
    }
}

/// Dormancy index taken by a scout.
///
/// Either [`Self::seal`] consumes it, or dropping it counts one discard and hands the index to the
/// disposal thread. This covers every exit of the scout and of the build that stitched it. The
/// guard keeps the disposal thread alive, so it also works after the runtime is gone.
#[derive(Debug)]
pub struct ScoutDormancy {
    /// Present until the guard is sealed or dropped.
    index: Option<(DormancyBuild, DormancyHold)>,
    sender: Sender<(DormancyBuild, DormancyHold)>,
    discards: Arc<AtomicU64>,
}

impl ScoutDormancy {
    /// Seals the index with the block that the build produced.
    pub fn seal(mut self, block_hash: B256, written: &BundleState) {
        if let Some((index, _hold)) = self.index.take() {
            index.seal(block_hash, written);
        }
    }
}

impl Deref for ScoutDormancy {
    type Target = DormancyBuild;

    fn deref(&self) -> &Self::Target {
        &self.index.as_ref().expect("index is present until the guard is consumed").0
    }
}

impl DerefMut for ScoutDormancy {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.index.as_mut().expect("index is present until the guard is consumed").0
    }
}

impl Drop for ScoutDormancy {
    fn drop(&mut self) {
        if let Some(index) = self.index.take() {
            self.discards.fetch_add(1, Ordering::AcqRel);
            // The disposal thread runs for as long as this sender exists.
            let _ = self.sender.send(index);
            LookaheadMetrics.record_dormancy_discard();
        }
    }
}

/// What the scout had reported when its build finished.
#[derive(Debug)]
pub struct ScoutRunSnapshot {
    /// Scout result, if one was published.
    pub outcome: Option<LookaheadScoutResult>,
    /// How the job ended, with the message of a panic. `None` while it is still running.
    pub exit: Option<Result<(), String>>,
}

impl ScoutRunSnapshot {
    /// Returns the breaker-eligible failure this snapshot shows, if any.
    pub const fn failure(&self) -> Option<LookaheadFailureKind> {
        match (&self.exit, &self.outcome) {
            (Some(Err(_)), _) => Some(LookaheadFailureKind::Panic),
            (_, Some(Err(error))) => Some(error.failure_kind()),
            (Some(Ok(())), None) => Some(LookaheadFailureKind::Disconnected),
            _ => None,
        }
    }
}

/// State shared by a build and its scout, guarded by the lock in [`ScoutRun`].
#[derive(Debug, Default)]
pub struct ScoutRunState {
    /// Result waiting for the build.
    pub outcome: Option<LookaheadScoutResult>,
    /// Whether a result was ever published.
    pub outcome_received: bool,
    /// Job exit waiting for the build.
    pub exit: Option<Result<(), String>>,
    /// Transactions the build committed from this run. Set once the build has finished.
    pub committed: Option<u64>,
    /// Whether a failure was already attributed to this run.
    pub failed: bool,
}

/// One dispatched scout run, shared by its build and its worker.
///
/// Until the build seals the run, [`Self::publish`] and [`Self::exit`] store what the scout reports
/// for the build to take. After that, the worker accounts for it directly, before it releases its
/// slot. The lock decides which side it is, so each item is accounted for exactly once.
///
/// The lock is a leaf: nothing is accounted for or freed while it is held. Metrics and logs come
/// after the state they describe has been settled, so a panic in one cannot leave a run unsettled.
#[derive(Debug)]
pub struct ScoutRun {
    runtime: Arc<LookaheadRuntime>,
    admission: LookaheadAdmission,
    state: Mutex<ScoutRunState>,
}

impl ScoutRun {
    /// Creates a run that reports to `runtime`, for the build admitted as `admission`.
    pub fn new(runtime: Arc<LookaheadRuntime>, admission: LookaheadAdmission) -> Self {
        Self { runtime, admission, state: Mutex::default() }
    }

    /// Returns the runtime this run reports to.
    pub const fn runtime(&self) -> &Arc<LookaheadRuntime> {
        &self.runtime
    }

    /// Locks the shared state.
    pub fn lock(&self) -> MutexGuard<'_, ScoutRunState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `scout` on the calling worker thread and reports how it ended.
    ///
    /// Everything `scout` owns is dropped first, so a panic while dropping it is reported too.
    pub fn supervise(&self, scout: impl FnOnce()) {
        let exit = catch_unwind(AssertUnwindSafe(scout)).map_err(LookaheadExecutor::panic_message);
        self.exit(exit);
    }

    /// Reports the scout's result.
    pub fn publish(&self, result: LookaheadScoutResult) {
        let mut state = self.lock();
        state.outcome_received = true;
        let Some(committed) = state.committed else {
            state.outcome = Some(result);
            return;
        };
        drop(state);
        match result {
            // The block sealed without this result, so its evictions and dormancy state describe
            // transactions that block may not contain. The build did not follow the scout to the
            // end either, so the result is no evidence of success.
            Ok(output) => output.record_metrics(committed),
            Err(error) => {
                self.fail(error.failure_kind());
                warn!(
                    target: "payload_builder",
                    error = ?error,
                    "lookahead scout returned an error after its build finished"
                );
                LookaheadMetrics.record_truncated(LookaheadTruncationCause::Failure);
            }
        }
    }

    /// Reports how the scout job ended, with the message of a panic.
    pub fn exit(&self, exit: Result<(), String>) {
        let mut state = self.lock();
        if state.committed.is_none() {
            state.exit = Some(exit);
            return;
        }
        let outcome_received = state.outcome_received;
        drop(state);
        match exit {
            Err(message) => {
                self.fail(LookaheadFailureKind::Panic);
                warn!(
                    target: "payload_builder",
                    panic = %message,
                    "lookahead scout panicked after its build finished"
                );
            }
            Ok(()) if outcome_received => return,
            Ok(()) => self.fail(LookaheadFailureKind::Disconnected),
        }
        if !outcome_received {
            LookaheadMetrics.record_truncated(LookaheadTruncationCause::Failure);
        }
    }

    /// Ends the build's part in this run without waiting, and returns what the scout has reported.
    ///
    /// `committed` is the number of transactions the build committed from the run, and `diverged`
    /// whether the follower disagreed with the scout. The caller must record the failure if either
    /// `diverged` or [`ScoutRunSnapshot::failure`] shows one, because the worker will not.
    pub fn seal(&self, committed: u64, diverged: bool) -> ScoutRunSnapshot {
        let mut state = self.lock();
        state.committed = Some(committed);
        let snapshot = ScoutRunSnapshot { outcome: state.outcome.take(), exit: state.exit.take() };
        state.failed = diverged || snapshot.failure().is_some();
        snapshot
    }

    /// Ends the build's part in this run when the build failed before following the scout.
    pub fn abandon(&self) {
        let snapshot = self.seal(0, false);
        let failure = snapshot.failure();
        self.record_verdict(
            failure.map_or(LookaheadVerdict::Inconclusive, LookaheadVerdict::Failure),
        );
        if failure.is_some() {
            LookaheadMetrics.record_truncated(LookaheadTruncationCause::Failure);
        }
        if let Some(Ok(output)) = &snapshot.outcome {
            output.record_metrics(0);
        }
    }

    /// Records the verdict of the build that sealed this run on the circuit breaker.
    pub fn record_verdict(&self, verdict: LookaheadVerdict) {
        self.runtime.record_verdict(verdict, self.admission);
    }

    /// Attributes a failure to this run and records it, unless the run already has one.
    pub fn fail(&self, kind: LookaheadFailureKind) {
        if !std::mem::replace(&mut self.lock().failed, true) {
            self.runtime.record_failure(self.admission, kind);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base_execution_lookahead::{LookaheadChannel, LookaheadConfig};
    use crossbeam_channel::RecvTimeoutError;

    use super::*;

    fn scout_run() -> Arc<ScoutRun> {
        let runtime =
            LookaheadRuntime::new(LookaheadConfig::default()).expect("valid lookahead config");
        Arc::new(ScoutRun::new(Arc::new(runtime), LookaheadAdmission::default()))
    }

    #[test]
    fn publisher_publishes_error_before_closing_feed() {
        let (feed, accepted) = LookaheadChannel::bounded::<u64>(1);
        let run = scout_run();
        let progress = Arc::new(LookaheadProgress::new());
        let mut publisher =
            ScoutPublisher::new(Arc::clone(&run), feed.clone(), Arc::clone(&progress));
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
        let result = run.seal(0, false).outcome.expect("published before the feed closed");
        assert_eq!(result.unwrap_err(), error);
        assert!(!progress.is_finished());
        scout.join().expect("publisher thread");
    }

    #[test]
    fn panicking_scout_closes_feed_without_a_result() {
        let (feed, accepted) = LookaheadChannel::bounded::<u64>(1);
        let run = scout_run();
        let progress = Arc::new(LookaheadProgress::new());
        let publisher = ScoutPublisher::new(Arc::clone(&run), feed, Arc::clone(&progress));
        run.supervise(move || {
            let _publisher = publisher;
            panic!("intentional scout test panic");
        });
        assert_eq!(
            accepted.recv_timeout(Duration::ZERO).unwrap_err(),
            RecvTimeoutError::Disconnected
        );
        assert!(!progress.is_finished());
        let snapshot = run.seal(0, false);
        assert!(snapshot.outcome.is_none());
        assert_eq!(snapshot.exit, Some(Err("intentional scout test panic".to_owned())));
    }

    #[test]
    fn dormancy_guard_outlives_the_disposer() {
        let (dropped_tx, dropped_rx) = crossbeam_channel::bounded(1);
        let disposer = DormancyDisposer::new();
        let index = DormancyBuild::new(
            1,
            base_execution_txpool::ValidityClock::new(Duration::ZERO),
            move |sealed| {
                let _ = dropped_tx.send((sealed.is_some(), thread::current().id()));
            },
        );
        let guard = disposer.guard(|| Some(index)).expect("index taken");
        drop(disposer);
        drop(guard);
        let (sealed, dropped_on) =
            dropped_rx.recv_timeout(Duration::from_secs(10)).expect("index dropped");
        assert!(!sealed);
        assert_ne!(dropped_on, thread::current().id());
    }
}
