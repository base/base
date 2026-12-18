//! The check queue and the workers that empty it: checks run in parallel, before the actor.

use std::{
    collections::VecDeque,
    panic::{self, AssertUnwindSafe},
    sync::Arc,
    time::Instant,
};

use alloy_primitives::keccak256;
use base_mempool::Checked;
use base_mempool_check::{Head, PooledTx, State, Submission};
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;
use tracing::{debug, error};

use crate::{Failure, MempoolMetrics, Shared, Unchecked, Verdict};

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
    /// a reorg abandons had included, and every transaction after a resync.
    Recheck {
        /// The transactions.
        txs: Vec<Arc<PooledTx>>,
    },
}

/// The jobs waiting for a worker.
#[derive(Debug, Default)]
pub struct Jobs {
    rechecks: VecDeque<Vec<Arc<PooledTx>>>,
    /// Only [`CheckJob::Submit`] jobs.
    submits: VecDeque<CheckJob>,
    /// Whether the next job is a submission, when both kinds wait.
    submit_turn: bool,
    stopping: bool,
}

/// The queue in front of the check workers, taking submissions and rechecks in turn. Each new
/// submission drops the queued jobs of callers that stopped waiting, so a caller's timeout bounds
/// the submissions queued, and a worker skips such a job too. Rechecks are bounded by the pool.
#[derive(Debug, Default)]
pub struct CheckQueue {
    jobs: Mutex<Jobs>,
    wake: Condvar,
}

impl CheckQueue {
    /// Queues `txs`, received at `received`, for checking; the verdicts go to `reply`. Returns
    /// `false`, queuing nothing, if stopping.
    pub fn submit(
        &self,
        txs: Vec<Submission>,
        received: Instant,
        reply: oneshot::Sender<Vec<Verdict>>,
    ) -> bool {
        let mut jobs = self.jobs.lock();
        if jobs.stopping {
            return false;
        }
        jobs.submits
            .retain(|job| !matches!(job, CheckJob::Submit { reply, .. } if reply.is_closed()));
        jobs.submits.push_back(CheckJob::Submit { txs, received, reply });
        self.wake.notify_one();
        true
    }

    /// Queues pooled transactions to recheck.
    pub fn recheck(&self, txs: Vec<Arc<PooledTx>>) {
        let mut jobs = self.jobs.lock();
        if !jobs.stopping {
            jobs.rechecks.push_back(txs);
            self.wake.notify_one();
        }
    }

    /// Waits for the next job, or `None` once stopping. When both kinds wait, it takes a
    /// submission and a recheck in turn.
    pub fn next(&self) -> Option<CheckJob> {
        let mut jobs = self.jobs.lock();
        loop {
            if jobs.stopping {
                return None;
            }
            let submit = jobs.submit_turn || jobs.rechecks.is_empty();
            let submitted = if submit { jobs.submits.pop_front() } else { None };
            let job = submitted
                .or_else(|| jobs.rechecks.pop_front().map(|txs| CheckJob::Recheck { txs }));
            if let Some(job) = job {
                jobs.submit_turn = matches!(job, CheckJob::Recheck { .. });
                return Some(job);
            }
            self.wake.wait(&mut jobs);
        }
    }

    /// Stops the workers and drops the queued jobs, which their submitters see as
    /// [`Failure::Stopping`].
    pub fn stop(&self) {
        *self.jobs.lock() = Jobs { stopping: true, ..Jobs::default() };
        self.wake.notify_all();
    }
}

/// A check worker: checks a job at the pool's head and hands the result to the actor.
///
/// A submitted transaction the actor answers stale, because its head moved during the check,
/// is rechecked at most [`Self::MAX_RECHECKS`] times, then answered
/// [`Failure::HeadMoving`]: no decision, and the submitter decides whether to send it again. A transaction the
/// pool rechecks goes back to the actor whatever the result, and the actor rechecks a stale
/// one until it lands at the pool's head: nobody waits on it, and the pool bounds the work.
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
                CheckJob::Recheck { txs } => self.recheck(txs),
            }
        }
    }

    /// Rechecks pooled transactions at the pool's head, posts the results to the actor and
    /// waits until it filed them: a worker holds one rechecked batch at most.
    pub fn recheck(&self, txs: Vec<Arc<PooledTx>>) {
        let head = *self.shared.head.lock();
        let check =
            |state: &dyn State, tx: &PooledTx| self.check_one(&head, state, tx.resubmission());
        let open = || self.shared.chain.state(head.id().hash);
        // A fresh provider can recover a transient read failure. Open at most twice per batch,
        // keeping completed verdicts and their order. The actor still checks the head on return.
        let results = open().map_or_else(
            |_| open().map(|state| txs.iter().map(|tx| check(&*state, tx)).collect()),
            |state| {
                let mut results: Vec<_> = txs.iter().map(|tx| check(&*state, tx)).collect();
                drop(state);
                let mut failed = results
                    .iter_mut()
                    .zip(&txs)
                    .filter(|(r, _)| matches!(r, Err(Unchecked::State(_))))
                    .peekable();
                if failed.peek().is_some()
                    && let Ok(state) = open()
                {
                    for (result, tx) in failed {
                        *result = check(&*state, tx);
                    }
                }
                Ok(results)
            },
        );
        self.shared.mailbox.rechecked(head.id(), txs, results);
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
                        verdicts[index] = Some(Verdict::Failed(Failure::StateUnavailable));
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
                    Err(Unchecked::State(error)) => {
                        debug!(error = %error, "state read failed during a check");
                        verdicts[index] = Some(Verdict::Failed(Failure::StateUnavailable));
                    }
                    Err(unchecked) => verdicts[index] = Some(unchecked.into()),
                }
            }
            drop(state);
            if checked.is_empty() {
                break;
            }
            let Some(admissions) = self.shared.mailbox.admit(checked, received) else {
                for (index, _) in sent {
                    verdicts[index] = Some(Verdict::Failed(Failure::Stopping));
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
            verdicts[index] = Some(Verdict::Failed(Failure::HeadMoving));
        }
        verdicts
            .into_iter()
            .map(|verdict| verdict.expect("every transaction has a verdict"))
            .collect()
    }

    /// Checks one transaction at `head`. Every transaction reaches every replica, so a panic in
    /// its check would stop them all at once: it fails only this transaction instead, as
    /// [`Unchecked::Panicked`], which is no refusal. Unwinding leaves nothing broken because a
    /// check only reads its fixed policy and `state`.
    fn check_one(
        &self,
        head: &Head,
        state: &dyn State,
        submission: Submission,
    ) -> Result<Checked<PooledTx>, Unchecked> {
        let raw = submission.raw.clone();
        panic::catch_unwind(AssertUnwindSafe(|| self.shared.check.check(head, state, submission)))
            .map_or_else(
                |_| {
                    MempoolMetrics::check_panics().increment(1);
                    error!(tx = %keccak256(&raw), "check panicked, transaction failed");
                    Err(Unchecked::Panicked)
                },
                |result| result.map_err(Unchecked::from),
            )
    }
}
