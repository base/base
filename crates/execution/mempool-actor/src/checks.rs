//! The check queue and the workers that empty it: checks run in parallel, before the actor.

use std::{
    collections::VecDeque,
    panic::{self, AssertUnwindSafe},
    sync::Arc,
    time::Instant,
};

use alloy_primitives::keccak256;
use base_mempool::Checked;
use base_mempool_check::{CheckError, CheckFinal, Head, PooledTx, State, Submission};
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;
use tracing::{debug, error};

use crate::{FinalReason, MempoolMetrics, NotNowReason, Rechecked, Shared, Verdict};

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
    /// Transactions the pool rechecks: those an input changed the check of, those a block
    /// a reorg abandons had removed, and every transaction after a resync.
    Recheck {
        /// The transactions.
        txs: Vec<Arc<PooledTx>>,
        /// Checks of this batch that already came back stale.
        stale: usize,
    },
}

/// The jobs waiting for a worker.
#[derive(Debug, Default)]
pub struct Jobs {
    rechecks: VecDeque<CheckJob>,
    submits: VecDeque<CheckJob>,
    stopping: bool,
}

/// The queue in front of the check workers, rechecks first. It has no bound of its own: each
/// caller waits for its verdicts before it submits more (one call in flight per ingress, one
/// page at a time per reloading replica), a worker skips the job of a caller that stopped waiting,
/// and rechecks are bounded by the pool.
#[derive(Debug, Default)]
pub struct CheckQueue {
    jobs: Mutex<Jobs>,
    wake: Condvar,
}

impl CheckQueue {
    /// Queues a submission job, or gives it back if stopping.
    pub fn submit(&self, job: CheckJob) -> Result<(), CheckJob> {
        let mut jobs = self.jobs.lock();
        if jobs.stopping {
            return Err(job);
        }
        jobs.submits.push_back(job);
        self.wake.notify_one();
        Ok(())
    }

    /// Queues pooled transactions to recheck.
    pub fn recheck(&self, txs: Vec<Arc<PooledTx>>, stale: usize) {
        let mut jobs = self.jobs.lock();
        if !jobs.stopping {
            jobs.rechecks.push_back(CheckJob::Recheck { txs, stale });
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
            if let Some(job) = jobs.rechecks.pop_front().or_else(|| jobs.submits.pop_front()) {
                return Some(job);
            }
            self.wake.wait(&mut jobs);
        }
    }

    /// Stops the workers and drops the queued jobs, which their submitters see as
    /// [`NotNowReason::Stopping`].
    pub fn stop(&self) {
        let mut jobs = self.jobs.lock();
        jobs.stopping = true;
        jobs.rechecks.clear();
        jobs.submits.clear();
        self.wake.notify_all();
    }
}

/// A check worker: checks a job at the pool's head and hands the result to the actor.
///
/// A submitted transaction the actor answers stale, because its head moved during the check,
/// is rechecked at most [`Self::MAX_RECHECKS`] times, then answered
/// [`NotNowReason::HeadMoving`]: the submitter decides whether to send it again. A transaction the
/// pool rechecks goes back to the actor whatever the result, and the actor rechecks a stale
/// one, as many times.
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
                // Its caller gave up, at its timeout or on a disconnect: nobody would use the
                // verdicts, and the caller's own recovery (a gap, a reload) sends the
                // transactions again if still wanted.
                CheckJob::Submit { reply, .. } if reply.is_closed() => {}
                CheckJob::Submit { txs, received, reply } => {
                    let _ = reply.send(self.check(txs, received));
                }
                CheckJob::Recheck { txs, stale } => self.recheck(txs, stale),
            }
        }
    }

    /// Rechecks pooled transactions at the pool's head and posts the results to the
    /// actor, without waiting for it.
    pub fn recheck(&self, txs: Vec<Arc<PooledTx>>, stale: usize) {
        let head = *self.shared.head.lock();
        let results = self.shared.chain.state(head.id().hash).map(|state| {
            txs.iter().map(|tx| self.check_one(&head, &*state, tx.resubmission())).collect()
        });
        self.shared.mailbox.rechecked(Rechecked { at: head.id(), txs, stale, results });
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
                        verdicts[index] = Some(Verdict::NotNow(NotNowReason::State));
                    }
                    break;
                }
            };
            let mut checked = Vec::with_capacity(pending.len());
            let mut sent = Vec::with_capacity(pending.len());
            for (index, submission) in core::mem::take(&mut pending) {
                match self.check_one(&head, &*state, submission) {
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
                    verdicts[index] = Some(Verdict::NotNow(NotNowReason::Stopping));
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
            verdicts[index] = Some(Verdict::NotNow(NotNowReason::HeadMoving));
        }
        verdicts
            .into_iter()
            .map(|verdict| verdict.expect("every transaction has a verdict"))
            .collect()
    }

    /// Checks one transaction at `head`. Every transaction reaches every replica, so a panic in
    /// its check would stop them all at once: it refuses only this transaction instead. Unwinding
    /// leaves nothing broken because a check only reads its fixed policy and `state`.
    fn check_one(
        &self,
        head: &Head,
        state: &dyn State,
        submission: Submission,
    ) -> Result<Checked<PooledTx>, CheckError> {
        let raw = submission.raw.clone();
        panic::catch_unwind(AssertUnwindSafe(|| self.shared.check.check(head, state, submission)))
            .unwrap_or_else(|_| {
                MempoolMetrics::check_panics().increment(1);
                error!(tx = %keccak256(&raw), "check panicked, transaction refused");
                Err(CheckFinal::Internal.into())
            })
    }

    fn refusal(error: CheckError) -> Verdict {
        match error {
            CheckError::Final(why) => Verdict::Final(FinalReason::Check(why)),
            CheckError::NotNow(why) => Verdict::NotNow(NotNowReason::Check(why)),
            CheckError::State(error) => {
                debug!(error = %error, "state read failed during a check");
                Verdict::NotNow(NotNowReason::State)
            }
        }
    }
}
