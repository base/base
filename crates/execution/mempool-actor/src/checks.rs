//! The check queue and the workers that empty it: checks run in parallel, before the actor.

use core::num::NonZeroUsize;
use std::{collections::VecDeque, sync::Arc, time::Instant};

use base_mempool_check::{CheckError, PooledTx, Submission};
use parking_lot::{Condvar, Mutex};
use tokio::sync::{Semaphore, oneshot};
use tracing::debug;

use crate::{Later, Rechecked, Refused, Shared, Verdict};

/// Transactions to check, at most [`crate::Mempool::ADMIT_BATCH`].
#[derive(Debug)]
pub enum CheckJob {
    /// Submitted transactions to check and admit; the submitter waits for the verdicts.
    Submit {
        /// The transactions.
        txs: Vec<Submission>,
        /// When the pool received them.
        received: Instant,
        /// Where the verdicts go, one per transaction, in order.
        reply: oneshot::Sender<Vec<Verdict>>,
    },
    /// Transactions the pool checks again: those an input changed the check of, those a block
    /// a reorg abandons had removed, and every transaction after a resync.
    Recheck(Vec<Arc<PooledTx>>),
}

/// The jobs waiting for a worker.
#[derive(Debug, Default)]
pub struct Jobs {
    rechecks: VecDeque<CheckJob>,
    submits: VecDeque<CheckJob>,
    stopping: bool,
}

/// The queue in front of the check workers. Submissions are bounded, and refused or kept
/// waiting when it is full; rechecks are not, since they are bounded by the pool, and go first.
#[derive(Debug)]
pub struct CheckQueue {
    jobs: Mutex<Jobs>,
    wake: Condvar,
    /// The free places for submission jobs, handed out in the order they were asked for.
    room: Semaphore,
}

impl CheckQueue {
    /// A queue holding at most `max_submits` submission jobs.
    pub fn new(max_submits: NonZeroUsize) -> Self {
        Self {
            jobs: Mutex::default(),
            wake: Condvar::new(),
            room: Semaphore::new(max_submits.get()),
        }
    }

    /// Queues a submission job, or gives it back if the queue is full or stopping.
    pub fn submit(&self, job: CheckJob) -> Result<(), CheckJob> {
        match self.room.try_acquire() {
            Ok(place) => {
                place.forget();
                self.push(job)
            }
            Err(_) => Err(job),
        }
    }

    /// Queues a submission job once the queue has room for it, or gives it back if stopping or
    /// still full at `deadline`.
    pub async fn submit_waiting(&self, job: CheckJob, deadline: Instant) -> Result<(), CheckJob> {
        match tokio::time::timeout_at(deadline.into(), self.room.acquire()).await {
            Ok(Ok(place)) => {
                place.forget();
                self.push(job)
            }
            Ok(Err(_)) | Err(_) => Err(job),
        }
    }

    fn push(&self, job: CheckJob) -> Result<(), CheckJob> {
        let mut jobs = self.jobs.lock();
        if jobs.stopping {
            return Err(job);
        }
        jobs.submits.push_back(job);
        self.wake.notify_one();
        Ok(())
    }

    /// Queues pooled transactions to check again.
    pub fn recheck(&self, txs: Vec<Arc<PooledTx>>) {
        let mut jobs = self.jobs.lock();
        if !jobs.stopping {
            jobs.rechecks.push_back(CheckJob::Recheck(txs));
            self.wake.notify_one();
        }
    }

    /// Waits for the next job, rechecks first, or `None` once stopping.
    pub fn next(&self) -> Option<CheckJob> {
        let mut jobs = self.jobs.lock();
        loop {
            if jobs.stopping {
                return None;
            }
            if let Some(job) = jobs.rechecks.pop_front() {
                return Some(job);
            }
            if let Some(job) = jobs.submits.pop_front() {
                self.room.add_permits(1);
                return Some(job);
            }
            self.wake.wait(&mut jobs);
        }
    }

    /// Stops the workers and drops the queued jobs, which their submitters see as busy, as do
    /// those waiting for room.
    pub fn stop(&self) {
        let mut jobs = self.jobs.lock();
        jobs.stopping = true;
        self.room.close();
        jobs.rechecks.clear();
        jobs.submits.clear();
        self.wake.notify_all();
    }
}

/// A check worker: checks a job at the pool's head and hands the result to the actor.
///
/// A submitted transaction the actor answers stale, because its head moved during the check,
/// is checked again at most [`Self::MAX_RECHECKS`] times, then answered
/// [`Later::HeadMoving`]: the submitter decides whether to send it again. A transaction the
/// pool checks again goes back to the actor whatever the result, and the actor checks a stale
/// one again: nobody else would send it.
#[derive(Debug)]
pub struct Worker {
    shared: Arc<Shared>,
}

impl Worker {
    /// Checks of one transaction after the first, when the pool's head keeps moving.
    pub const MAX_RECHECKS: usize = 2;

    /// A worker of the pool behind `shared`.
    pub const fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    /// Runs jobs until the queue stops.
    pub fn run(self) {
        while let Some(job) = self.shared.checks.next() {
            match job {
                CheckJob::Submit { txs, received, reply } => {
                    let _ = reply.send(self.check(txs, received));
                }
                CheckJob::Recheck(txs) => self.recheck(txs),
            }
        }
    }

    /// Checks pooled transactions again at the pool's head and posts the results to the
    /// actor, without waiting for it.
    pub fn recheck(&self, txs: Vec<Arc<PooledTx>>) {
        let head = *self.shared.head.lock();
        let results = self.shared.chain.state(head.id().hash).map(|state| {
            txs.iter()
                .map(|tx| self.shared.check.check(&head, &*state, tx.resubmission()))
                .collect()
        });
        self.shared.mailbox.rechecked(Rechecked { at: head.id(), txs, results });
    }

    /// Checks and admits `txs`, received at `received`, one verdict each, in order.
    pub fn check(&self, txs: Vec<Submission>, received: Instant) -> Vec<Verdict> {
        let mut verdicts: Vec<Option<Verdict>> = vec![None; txs.len()];
        let mut pending: Vec<(usize, Submission)> = txs.into_iter().enumerate().collect();
        for _ in 0..=Self::MAX_RECHECKS {
            let head = *self.shared.head.lock();
            let state = match self.shared.chain.state(head.id().hash) {
                Ok(state) => state,
                Err(error) => {
                    debug!(error = %error, head = %head.id().hash, "state unavailable for checks");
                    for (index, _) in core::mem::take(&mut pending) {
                        verdicts[index] = Some(Verdict::NotNow(Later::State));
                    }
                    break;
                }
            };
            let mut checked = Vec::with_capacity(pending.len());
            let mut sent = Vec::with_capacity(pending.len());
            for (index, submission) in core::mem::take(&mut pending) {
                match self.shared.check.check(&head, &*state, submission) {
                    Ok(tx) => {
                        sent.push((index, Arc::clone(tx.tx())));
                        checked.push(tx);
                    }
                    Err(error) => verdicts[index] = Some(Self::refusal(error)),
                }
            }
            drop(state);
            if checked.is_empty() {
                break;
            }
            let Some(admissions) = self.shared.mailbox.admit(checked, received) else {
                for (index, _) in sent {
                    verdicts[index] = Some(Verdict::NotNow(Later::Busy));
                }
                break;
            };
            for ((index, tx), admission) in sent.into_iter().zip(admissions) {
                match Verdict::of(admission) {
                    Some(verdict) => verdicts[index] = Some(verdict),
                    None => pending.push((index, tx.resubmission())),
                }
            }
            if pending.is_empty() {
                break;
            }
        }
        for (index, _) in pending {
            verdicts[index] = Some(Verdict::NotNow(Later::HeadMoving));
        }
        verdicts
            .into_iter()
            .map(|verdict| verdict.expect("every transaction has a verdict"))
            .collect()
    }

    fn refusal(error: CheckError) -> Verdict {
        match error {
            CheckError::Invalid(invalid) => Verdict::Final(Refused::Invalid(invalid)),
            CheckError::Retryable(retryable) => Verdict::NotNow(Later::Head(retryable)),
            CheckError::State(error) => {
                debug!(error = %error, "state read failed during a check");
                Verdict::NotNow(Later::State)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submit() -> CheckJob {
        CheckJob::Submit { txs: Vec::new(), received: Instant::now(), reply: oneshot::channel().0 }
    }

    fn later() -> Instant {
        Instant::now() + core::time::Duration::from_secs(60)
    }

    /// Submissions beyond the bound are given back until a worker takes one; checks again are
    /// never refused, and go first; stopping refuses everything.
    #[test]
    fn the_queue_bounds_submissions_only() {
        let queue = CheckQueue::new(NonZeroUsize::MIN);
        assert!(queue.submit(submit()).is_ok());
        assert!(queue.submit(submit()).is_err(), "full");
        queue.recheck(Vec::new());
        queue.recheck(Vec::new());
        assert!(matches!(queue.next(), Some(CheckJob::Recheck(_))));
        assert!(matches!(queue.next(), Some(CheckJob::Recheck(_))));
        assert!(matches!(queue.next(), Some(CheckJob::Submit { .. })));
        assert!(queue.submit(submit()).is_ok(), "room again");

        queue.stop();
        assert!(queue.submit(submit()).is_err());
        assert!(queue.next().is_none());
    }

    /// A waiting submission is queued as soon as a worker takes a job, and stopping gives it
    /// back.
    #[tokio::test]
    async fn a_waiting_submission_gets_the_next_free_place() {
        let queue = Arc::new(CheckQueue::new(NonZeroUsize::MIN));
        assert!(queue.submit(submit()).is_ok());
        let waiting = tokio::spawn({
            let queue = Arc::clone(&queue);
            async move { queue.submit_waiting(submit(), later()).await.is_ok() }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "full");
        assert!(matches!(queue.next(), Some(CheckJob::Submit { .. })));
        assert!(waiting.await.unwrap(), "queued once a worker took a job");
        assert!(queue.submit(submit()).is_err(), "the waiter took the free place");

        let waiting = tokio::spawn({
            let queue = Arc::clone(&queue);
            async move { queue.submit_waiting(submit(), later()).await.is_ok() }
        });
        tokio::task::yield_now().await;
        queue.stop();
        assert!(!waiting.await.unwrap(), "stopping gives it back");
    }

    /// A waiting submission is given back once its deadline passes with the queue still full.
    #[tokio::test]
    async fn a_waiting_submission_gives_up_at_its_deadline() {
        let queue = CheckQueue::new(NonZeroUsize::MIN);
        assert!(queue.submit(submit()).is_ok());
        let deadline = Instant::now() + core::time::Duration::from_millis(50);
        let waited = tokio::time::timeout(
            core::time::Duration::from_secs(5),
            queue.submit_waiting(submit(), deadline),
        )
        .await
        .expect("the wait ends at its deadline");
        assert!(waited.is_err(), "still full");
        assert!(Instant::now() >= deadline, "it waited until the deadline");
    }
}
