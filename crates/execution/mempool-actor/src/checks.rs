//! The check queue and the workers that empty it: checks run in parallel, before the actor.

use std::{
    collections::VecDeque,
    panic::{self, AssertUnwindSafe},
    sync::Arc,
    time::Instant,
};

use alloy_primitives::keccak256;
use base_mempool::Checked;
use base_mempool_check::{CheckError, CheckFinal, Head, PooledTx, Predicate, State, Submission};
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;
use tracing::{debug, error};

use crate::{FinalReason, MempoolMetrics, NotNowReason, Shared, Verdict};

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

/// A queued submission job, with what it counts against [`CheckQueue::MAX_SUBMIT_BYTES`].
#[derive(Debug)]
pub struct SubmitJob {
    /// The transactions.
    pub txs: Vec<Submission>,
    /// When the pool received them.
    pub received: Instant,
    /// Where the verdicts go, one per transaction, in order.
    pub reply: oneshot::Sender<Vec<Verdict>>,
    /// What they count against [`CheckQueue::MAX_SUBMIT_BYTES`]: see
    /// [`CheckQueue::submit_bytes`].
    pub bytes: usize,
}

/// The jobs waiting for a worker.
#[derive(Debug, Default)]
pub struct Jobs {
    rechecks: VecDeque<Vec<Arc<PooledTx>>>,
    submits: VecDeque<SubmitJob>,
    /// The bytes of the queued submissions.
    submit_bytes: usize,
    /// Whether the next job is a submission, when both kinds wait.
    submit_turn: bool,
    stopping: bool,
}

/// The queue in front of the check workers, taking submissions and rechecks in turn. Queued
/// submissions are bounded by [`Self::MAX_SUBMIT_BYTES`]: past it, the jobs of callers that
/// stopped waiting are dropped, then new ones refused [`NotNowReason::Busy`]. A worker skips the
/// job of a caller that stopped waiting, and rechecks are bounded by the pool.
#[derive(Debug, Default)]
pub struct CheckQueue {
    jobs: Mutex<Jobs>,
    wake: Condvar,
}

impl CheckQueue {
    /// Most bytes of submissions queued, as [`Self::submit_bytes`] counts them.
    pub const MAX_SUBMIT_BYTES: usize = 32 << 20;

    /// What `txs` count against [`Self::MAX_SUBMIT_BYTES`]: each one's encoding, the size of
    /// each of its queued predicates and 256 bytes, so the one budget bounds the raw bytes, the
    /// predicates and the number of transactions.
    pub fn submit_bytes(txs: &[Submission]) -> usize {
        txs.iter()
            .map(|tx| {
                tx.raw
                    .len()
                    .saturating_add(
                        tx.validity
                            .predicates
                            .len()
                            .saturating_mul(core::mem::size_of::<Predicate>()),
                    )
                    .saturating_add(256)
            })
            .fold(0, usize::saturating_add)
    }

    /// Queues `txs`, received at `received`, for checking; the verdicts go to `reply`. Refuses
    /// them [`NotNowReason::Stopping`] if stopping, or [`NotNowReason::Busy`] if they would take
    /// the queued submissions past [`Self::MAX_SUBMIT_BYTES`] once the jobs of callers that
    /// stopped waiting are dropped.
    pub fn submit(
        &self,
        txs: Vec<Submission>,
        received: Instant,
        reply: oneshot::Sender<Vec<Verdict>>,
    ) -> Result<(), NotNowReason> {
        let bytes = Self::submit_bytes(&txs);
        let mut jobs = self.jobs.lock();
        if jobs.stopping {
            return Err(NotNowReason::Stopping);
        }
        if jobs.submit_bytes.saturating_add(bytes) > Self::MAX_SUBMIT_BYTES {
            jobs.submits.retain(|job| !job.reply.is_closed());
            jobs.submit_bytes =
                jobs.submits.iter().map(|job| job.bytes).fold(0, usize::saturating_add);
            if jobs.submit_bytes.saturating_add(bytes) > Self::MAX_SUBMIT_BYTES {
                return Err(NotNowReason::Busy);
            }
        }
        jobs.submits.push_back(SubmitJob { txs, received, reply, bytes });
        jobs.submit_bytes = jobs.submit_bytes.saturating_add(bytes);
        self.wake.notify_one();
        Ok(())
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
            let job = if submit && let Some(job) = jobs.submits.pop_front() {
                jobs.submit_bytes = jobs.submit_bytes.saturating_sub(job.bytes);
                Some(CheckJob::Submit { txs: job.txs, received: job.received, reply: job.reply })
            } else {
                jobs.rechecks.pop_front().map(|txs| CheckJob::Recheck { txs })
            };
            if let Some(job) = job {
                jobs.submit_turn = matches!(job, CheckJob::Recheck { .. });
                return Some(job);
            }
            self.wake.wait(&mut jobs);
        }
    }

    /// Stops the workers and drops the queued jobs, which their submitters see as
    /// [`NotNowReason::Stopping`].
    pub fn stop(&self) {
        *self.jobs.lock() = Jobs { stopping: true, ..Jobs::default() };
        self.wake.notify_all();
    }
}

/// A check worker: checks a job at the pool's head and hands the result to the actor.
///
/// A submitted transaction the actor answers stale, because its head moved during the check,
/// is rechecked at most [`Self::MAX_RECHECKS`] times, then answered
/// [`NotNowReason::HeadMoving`]: the submitter decides whether to send it again. A transaction the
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
        let results = self.shared.chain.state(head.id().hash).map(|state| {
            txs.iter().map(|tx| self.check_one(&head, &*state, tx.resubmission())).collect()
        });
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
