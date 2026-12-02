//! The check queue and the workers that empty it: checks run in parallel, before the actor.

use std::{collections::VecDeque, sync::Arc};

use base_mempool_check::{CheckError, PooledTx, Submission};
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;
use tracing::debug;

use crate::{Later, Refused, Shared, Verdict};

/// Who waits for the verdicts of a check job.
#[derive(Debug)]
pub enum Origin {
    /// A submitter.
    Submit(oneshot::Sender<Vec<Verdict>>),
    /// The pool, checking pooled transactions again: after a reorg or a code change, or for a
    /// resync or a fork activation (`rebuild`), whose end the pool waits for.
    Recheck {
        /// Whether the job is part of a rebuild.
        rebuild: bool,
    },
}

/// Transactions to check and admit, at most [`crate::Mempool::ADMIT_BATCH`].
#[derive(Debug)]
pub struct CheckJob {
    /// The transactions.
    pub txs: Vec<Submission>,
    /// Who waits for the verdicts.
    pub origin: Origin,
}

impl CheckJob {
    /// A job checking pooled transactions again, as trusted submissions.
    pub fn recheck(txs: &[Arc<PooledTx>], rebuild: bool) -> Self {
        Self {
            txs: txs.iter().map(|tx| tx.resubmission()).collect(),
            origin: Origin::Recheck { rebuild },
        }
    }
}

/// The jobs waiting for a worker.
#[derive(Debug, Default)]
pub struct Jobs {
    rechecks: VecDeque<CheckJob>,
    submits: VecDeque<CheckJob>,
    stopping: bool,
}

/// The queue in front of the check workers. Submissions are bounded and refused when it is
/// full; rechecks are not, since they are bounded by the pool, and go first.
#[derive(Debug)]
pub struct CheckQueue {
    jobs: Mutex<Jobs>,
    wake: Condvar,
    max_submits: usize,
}

impl CheckQueue {
    /// A queue holding at most `max_submits` submission jobs.
    pub fn new(max_submits: usize) -> Self {
        Self { jobs: Mutex::default(), wake: Condvar::new(), max_submits }
    }

    /// Queues a submission job, or gives it back if the queue is full or stopping.
    pub fn submit(&self, job: CheckJob) -> Result<(), CheckJob> {
        let mut jobs = self.jobs.lock();
        if jobs.stopping || jobs.submits.len() >= self.max_submits {
            return Err(job);
        }
        jobs.submits.push_back(job);
        self.wake.notify_one();
        Ok(())
    }

    /// Queues a recheck job.
    pub fn recheck(&self, job: CheckJob) {
        let mut jobs = self.jobs.lock();
        if !jobs.stopping {
            jobs.rechecks.push_back(job);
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

    /// Stops the workers and drops the queued jobs, which their submitters see as busy.
    pub fn stop(&self) {
        let mut jobs = self.jobs.lock();
        jobs.stopping = true;
        jobs.rechecks.clear();
        jobs.submits.clear();
        self.wake.notify_all();
    }
}

/// A check worker: checks a job at the pool's head, admits what passed, and checks again what
/// the actor answers stale, because its head moved during the check.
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
            let verdicts = self.check(job.txs);
            match job.origin {
                Origin::Submit(reply) => {
                    let _ = reply.send(verdicts);
                }
                Origin::Recheck { rebuild: false } => {}
                Origin::Recheck { rebuild: true } => self.shared.rebuild_job_done(),
            }
        }
    }

    /// Checks and admits `txs`, one verdict each, in order.
    pub fn check(&self, txs: Vec<Submission>) -> Vec<Verdict> {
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
            let Some(admissions) = self.shared.mailbox.admit(checked) else {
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
