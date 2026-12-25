//! Dedicated OS thread pool for lookahead scout workers with a stuck-worker dispatch threshold.

use std::{
    any::Any,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};

use crate::LookaheadMetrics;

const SLOT_RUNNING: u8 = 0;
const SLOT_FINISHED: u8 = 1;
const SLOT_STUCK: u8 = 2;

/// Execution path chosen for a single build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadBuildPath {
    /// Build ran on the lookahead scout/follower pipeline.
    Lookahead,
    /// Build ran directly on the build thread (lookahead disabled or single setup fallback).
    Direct,
    /// Circuit breaker was open; build fell back to direct mode.
    BreakerOpen,
    /// No idle worker slot remained below `max_stuck_workers`.
    NoWorker,
}

impl LookaheadBuildPath {
    /// Returns the canonical metric label for this build path.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lookahead => "lookahead",
            Self::Direct => "direct",
            Self::BreakerOpen => "breaker_open",
            Self::NoWorker => "no_worker",
        }
    }
}

impl fmt::Display for LookaheadBuildPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Terminal failure returned when a scout job does not produce a summary.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LookaheadWorkerFailure {
    /// The scout job panicked.
    #[error("lookahead worker panicked: {0}")]
    Panic(String),
    /// The scout summary channel closed without delivering a result.
    #[error("lookahead worker disconnected without summary")]
    Disconnected,
}

/// Shared slot availability and stuck-worker counter for [`LookaheadExecutor`].
#[derive(Debug)]
pub struct LookaheadPoolInner {
    idle_slots: Mutex<Vec<usize>>,
    stuck_workers: AtomicUsize,
}

/// Guard that returns a worker slot to the idle pool and clears stuck status on drop.
#[derive(Debug)]
pub struct LookaheadSlotGuard {
    pool: Arc<LookaheadPoolInner>,
    slot: usize,
    state: Arc<AtomicU8>,
}

impl Drop for LookaheadSlotGuard {
    fn drop(&mut self) {
        let mut idle_slots = self.pool.idle_slots.lock().unwrap_or_else(|e| e.into_inner());
        idle_slots.push(self.slot);
        if self.state.swap(SLOT_FINISHED, Ordering::AcqRel) == SLOT_STUCK {
            let stuck = self.pool.stuck_workers.fetch_sub(1, Ordering::AcqRel) - 1;
            // Set under the lock, as in `mark_stuck`, so the gauge ends at the latest count.
            LookaheadMetrics.set_stuck_workers(stuck);
        }
    }
}

/// Handle representing a single dispatched scout job.
#[derive(Debug)]
pub struct LookaheadWorkerHandle<R> {
    pool: Arc<LookaheadPoolInner>,
    state: Arc<AtomicU8>,
    summary_rx: Receiver<Result<R, LookaheadWorkerFailure>>,
}

impl<R> LookaheadWorkerHandle<R> {
    /// Attempts to receive the scout job summary without blocking.
    pub fn try_recv_summary(&self) -> Result<Result<R, LookaheadWorkerFailure>, TryRecvError> {
        self.summary_rx.try_recv()
    }

    /// Waits up to `timeout` for the scout job summary.
    pub fn recv_summary_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Result<R, LookaheadWorkerFailure>, RecvTimeoutError> {
        self.summary_rx.recv_timeout(timeout)
    }

    /// Returns `true` if the worker job has already finished executing.
    pub fn is_finished(&self) -> bool {
        self.state.load(Ordering::Acquire) == SLOT_FINISHED
    }
}

/// Owns `1 + max_stuck_workers` named OS threads that execute lookahead scout jobs.
///
/// Jobs run inside `catch_unwind` so a panic never kills the worker thread. Abandoned jobs keep
/// their slot unavailable and counted toward [`Self::stuck_workers`] until they actually return.
#[derive(Debug)]
pub struct LookaheadExecutor {
    inner: Arc<LookaheadPoolInner>,
    senders: Vec<Sender<Box<dyn FnOnce() + Send + 'static>>>,
    max_stuck_workers: usize,
}

impl LookaheadExecutor {
    /// Spawns `1 + max_stuck_workers` named scout threads.
    pub fn new(max_stuck_workers: usize) -> Self {
        let total_workers = 1usize.saturating_add(max_stuck_workers);
        let mut senders = Vec::with_capacity(total_workers);
        let mut idle_slots = Vec::with_capacity(total_workers);

        for slot in (0..total_workers).rev() {
            idle_slots.push(slot);
        }

        for slot in 0..total_workers {
            let (tx, rx) = crossbeam_channel::bounded::<Box<dyn FnOnce() + Send + 'static>>(1);
            senders.push(tx);
            let name = format!("lookahead-scout-{slot}");
            thread::Builder::new()
                .name(name)
                .spawn(move || {
                    for job in rx {
                        // The job catches its own panics. This covers returning its slot.
                        let _ = catch_unwind(AssertUnwindSafe(job));
                    }
                })
                .expect("spawn lookahead scout thread");
        }

        Self {
            inner: Arc::new(LookaheadPoolInner {
                idle_slots: Mutex::new(idle_slots),
                stuck_workers: AtomicUsize::new(0),
            }),
            senders,
            max_stuck_workers,
        }
    }

    /// Dispatches `job` on an idle worker slot, or returns `Err(job)` if all slots are busy or if
    /// `stuck_workers()` has reached the dispatch admission cap (`max_stuck_workers`).
    ///
    /// Because `max_stuck_workers` is enforced at dispatch time only, jobs that were already
    /// dispatched concurrently before the cap was reached can all later be marked stuck (up to
    /// `total_workers() == 1 + max_stuck_workers`). They stay stuck until they return, however long
    /// that takes.
    pub fn try_spawn<R, F>(&self, job: F) -> Result<LookaheadWorkerHandle<R>, F>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        let slot = {
            let mut idle_slots = self.inner.idle_slots.lock().unwrap_or_else(|e| e.into_inner());
            let stuck = self.inner.stuck_workers.load(Ordering::Acquire);
            if stuck > 0 && stuck >= self.max_stuck_workers {
                return Err(job);
            }
            idle_slots.pop()
        };
        let Some(slot) = slot else {
            return Err(job);
        };

        let (summary_tx, summary_rx) = crossbeam_channel::bounded(1);
        let state = Arc::new(AtomicU8::new(SLOT_RUNNING));
        let guard =
            LookaheadSlotGuard { pool: Arc::clone(&self.inner), slot, state: Arc::clone(&state) };

        let wrapped: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
            let outcome = match catch_unwind(AssertUnwindSafe(job)) {
                Ok(value) => Ok(value),
                Err(payload) => Err(LookaheadWorkerFailure::Panic(Self::panic_message(payload))),
            };
            let _ = summary_tx.send(outcome);
            drop(guard);
        });

        // Slot was removed from `idle_slots` after its previous job dropped `SlotGuard`, so this
        // bounded(1) send cannot block.
        self.senders[slot].send(wrapped).expect("lookahead scout thread alive");

        Ok(LookaheadWorkerHandle { pool: Arc::clone(&self.inner), state, summary_rx })
    }

    /// Marks an unfinished worker handle as abandoned/stuck until its job returns.
    ///
    /// Always transitions a still-running job to stuck even if `stuck_workers()` already meets
    /// `max_stuck_workers`, so the count truthfully reflects every abandoned thread.
    ///
    /// Returns `true` if the worker was still running and transitioned to stuck.
    pub fn mark_stuck<R>(&self, handle: &LookaheadWorkerHandle<R>) -> bool {
        if !Arc::ptr_eq(&handle.pool, &self.inner) {
            return false;
        }
        let _idle_slots = self.inner.idle_slots.lock().unwrap_or_else(|e| e.into_inner());
        if handle
            .state
            .compare_exchange(SLOT_RUNNING, SLOT_STUCK, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let stuck = self.inner.stuck_workers.fetch_add(1, Ordering::AcqRel) + 1;
            LookaheadMetrics.set_stuck_workers(stuck);
            return true;
        }
        false
    }

    /// Returns the number of workers currently marked stuck and still executing.
    ///
    /// `max_stuck_workers` is a dispatch threshold, not a limit on this count. Jobs that were already
    /// running when the threshold was reached can also be marked stuck, so the count can reach
    /// `total_workers()`, which is `max_stuck_workers + 1`. Jobs are never preempted, so there is no
    /// time limit on how long the count stays there.
    pub fn stuck_workers(&self) -> usize {
        self.inner.stuck_workers.load(Ordering::Acquire)
    }

    /// Returns the number of idle worker slots available for immediate dispatch.
    pub fn idle_workers(&self) -> usize {
        self.inner.idle_slots.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Returns total worker threads owned by this executor (`1 + max_stuck_workers`).
    pub const fn total_workers(&self) -> usize {
        self.senders.len()
    }

    /// Returns the configured dispatch admission cap on stuck workers.
    pub const fn max_stuck_workers(&self) -> usize {
        self.max_stuck_workers
    }

    /// Returns `true` when stuck workers have reached or exceeded the dispatch admission cap.
    pub fn is_at_stuck_cap(&self) -> bool {
        let stuck = self.stuck_workers();
        stuck > 0 && stuck >= self.max_stuck_workers
    }

    /// Returns the message carried by a caught panic.
    pub fn panic_message(payload: Box<dyn Any + Send>) -> String {
        payload.downcast_ref::<&str>().map_or_else(
            || {
                payload
                    .downcast_ref::<String>()
                    .map_or_else(|| "unknown panic payload".to_owned(), Clone::clone)
            },
            |s| (*s).to_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use metrics_exporter_prometheus::PrometheusBuilder;

    use super::*;

    #[test]
    fn last_stuck_worker_to_exit_clears_the_gauge() {
        let pool = Arc::new(LookaheadPoolInner {
            idle_slots: Mutex::new(Vec::new()),
            stuck_workers: AtomicUsize::new(1),
        });
        let state = Arc::new(AtomicU8::new(SLOT_STUCK));
        // Local recorders are per thread, so the worker's exit runs on this one.
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            drop(LookaheadSlotGuard { pool: Arc::clone(&pool), slot: 0, state });
        });
        assert!(handle.render().contains("base_builder_lookahead_stuck_workers 0"));
        assert_eq!(*pool.idle_slots.lock().unwrap(), vec![0]);
    }

    #[test]
    fn refuses_spawn_past_stuck_cap_and_reclaims_when_released() {
        let executor = LookaheadExecutor::new(1);
        assert_eq!(executor.total_workers(), 2);
        assert_eq!(executor.idle_workers(), 2);

        let release_a = Arc::new(AtomicBool::new(false));
        let release_b = Arc::new(AtomicBool::new(false));
        let release_a_job = Arc::clone(&release_a);
        let release_b_job = Arc::clone(&release_b);

        let handle_a = executor
            .try_spawn(move || {
                while !release_a_job.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(1));
                }
                1u64
            })
            .ok()
            .expect("first slot available");
        let handle_b = executor
            .try_spawn(move || {
                while !release_b_job.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(1));
                }
                2u64
            })
            .ok()
            .expect("second slot available");

        assert_eq!(executor.idle_workers(), 0);
        assert!(executor.try_spawn(|| 3u64).is_err());

        assert!(executor.mark_stuck(&handle_a));
        // Marking twice must not double-count.
        assert!(!executor.mark_stuck(&handle_a));
        assert_eq!(executor.stuck_workers(), 1);
        assert!(executor.is_at_stuck_cap());

        release_b.store(true, Ordering::Release);
        assert_eq!(handle_b.recv_summary_timeout(Duration::from_secs(2)), Ok(Ok(2)));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while executor.idle_workers() < 1 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(executor.idle_workers(), 1);
        assert_eq!(executor.stuck_workers(), 1);
        // Releasing the non-stuck worker leaves an idle spare slot, but dispatch must remain
        // refused while stuck_workers >= max_stuck_workers.
        assert!(executor.try_spawn(|| 3u64).is_err());

        release_a.store(true, Ordering::Release);
        assert_eq!(handle_a.recv_summary_timeout(Duration::from_secs(2)), Ok(Ok(1)));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while executor.idle_workers() < 2 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(executor.idle_workers(), 2);
        assert_eq!(executor.stuck_workers(), 0);
        assert!(!executor.is_at_stuck_cap());
        let handle_c = executor.try_spawn(|| 3u64).ok().expect("slot reclaimed after stuck exited");
        assert_eq!(handle_c.recv_summary_timeout(Duration::from_secs(2)), Ok(Ok(3)));
    }

    #[test]
    fn marks_both_active_jobs_stuck_beyond_dispatch_cap_and_reclaims_both() {
        let executor = LookaheadExecutor::new(1);
        assert_eq!(executor.total_workers(), 2);

        let release_a = Arc::new(AtomicBool::new(false));
        let release_b = Arc::new(AtomicBool::new(false));
        let release_a_job = Arc::clone(&release_a);
        let release_b_job = Arc::clone(&release_b);

        let handle_a = executor
            .try_spawn(move || {
                while !release_a_job.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(1));
                }
                1u64
            })
            .ok()
            .expect("first slot available");
        let handle_b = executor
            .try_spawn(move || {
                while !release_b_job.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(1));
                }
                2u64
            })
            .ok()
            .expect("second slot available");

        assert!(executor.mark_stuck(&handle_a));
        assert_eq!(executor.stuck_workers(), 1);
        assert!(executor.is_at_stuck_cap());
        // Second already-active job is still counted truthfully so no stuck thread is hidden.
        assert!(executor.mark_stuck(&handle_b));
        assert_eq!(executor.stuck_workers(), 2);
        assert!(executor.is_at_stuck_cap());
        assert!(executor.try_spawn(|| 3u64).is_err());

        release_a.store(true, Ordering::Release);
        assert_eq!(handle_a.recv_summary_timeout(Duration::from_secs(2)), Ok(Ok(1)));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while executor.stuck_workers() > 1 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(executor.stuck_workers(), 1);
        assert!(executor.is_at_stuck_cap());
        assert!(executor.try_spawn(|| 3u64).is_err());

        release_b.store(true, Ordering::Release);
        assert_eq!(handle_b.recv_summary_timeout(Duration::from_secs(2)), Ok(Ok(2)));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while executor.stuck_workers() > 0 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(executor.stuck_workers(), 0);
        assert!(!executor.is_at_stuck_cap());
        let handle_c = executor.try_spawn(|| 3u64).ok().expect("both stuck slots reclaimed");
        assert_eq!(handle_c.recv_summary_timeout(Duration::from_secs(2)), Ok(Ok(3)));
    }

    #[test]
    fn catches_panics_and_keeps_worker_thread_usable() {
        let executor = LookaheadExecutor::new(0);
        let handle =
            executor.try_spawn(|| -> u64 { panic!("boom") }).ok().expect("single worker available");

        let outcome = handle.recv_summary_timeout(Duration::from_secs(2)).expect("summary sent");
        assert!(matches!(outcome, Err(LookaheadWorkerFailure::Panic(msg)) if msg == "boom"));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while executor.idle_workers() < 1 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }

        let next = executor.try_spawn(|| 42u64).ok().expect("thread survived panic");
        assert_eq!(next.recv_summary_timeout(Duration::from_secs(2)), Ok(Ok(42)));
    }
}
