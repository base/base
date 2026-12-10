//! The pool actor's mailbox: one queue per kind of message, read by priority.

use std::{
    collections::VecDeque,
    sync::{Arc, mpsc},
    time::Instant,
};

use alloy_eips::BlockNumHash;
use alloy_primitives::{B256, TxHash};
use base_mempool::{Admission, AuditError, Checked};
use base_mempool_check::{CheckError, PooledTx, StateError};
use parking_lot::{Condvar, Mutex};

use crate::{BuildAttributes, BuildView};

/// A request to build on `parent`.
#[derive(Debug)]
pub struct BuildRequest {
    /// The parent block.
    pub parent: B256,
    /// What the builder sets in the block being built.
    pub attributes: BuildAttributes,
    /// Where the answer goes.
    pub reply: mpsc::SyncSender<BuildView>,
}

/// What a build on `parent` says of the transactions it did not include, sent once when the
/// build ends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The parent block of the build.
    pub parent: B256,
    /// The transactions it refused: the EVM refused them, or no block can include them.
    pub refused: Vec<TxHash>,
    /// The transactions its writes woke whose conditions did not hold when they came up.
    pub left_out: Vec<TxHash>,
}

/// Checked transactions to admit, at most [`crate::Mempool::ADMIT_BATCH`].
#[derive(Debug)]
pub struct AdmitRequest {
    /// The transactions.
    pub txs: Vec<Checked<PooledTx>>,
    /// When the pool received them.
    pub received: Instant,
    /// Where the answers go, one per transaction, in order.
    pub reply: mpsc::SyncSender<Vec<Admission>>,
}

/// Pooled transactions checked again at one head, with the checks' results.
#[derive(Debug)]
pub struct Rechecked {
    /// The head the checks read at.
    pub at: BlockNumHash,
    /// The transactions, in order.
    pub txs: Vec<Arc<PooledTx>>,
    /// Checks of this batch that already came back stale.
    pub stale: usize,
    /// One result per transaction, in order, or the error of the state read they all needed.
    pub results: Result<Vec<Result<Checked<PooledTx>, CheckError>>, StateError>,
}

/// The next message for the actor.
#[derive(Debug)]
pub enum Message {
    /// Build on a parent.
    Build(BuildRequest),
    /// The chain may have moved.
    Chain,
    /// What a build did not include.
    Report(Report),
    /// Pooled transactions checked again.
    Rechecked(Rechecked),
    /// Admit a batch.
    Admit(AdmitRequest),
    /// Compare the read table with the pool, and audit the pool.
    Audit(mpsc::SyncSender<Result<(), AuditError>>),
    /// Stop.
    Stop,
}

/// The queues behind the mailbox.
#[derive(Debug, Default)]
pub struct Queues {
    builds: VecDeque<BuildRequest>,
    chain: bool,
    reports: VecDeque<Report>,
    rechecked: VecDeque<Rechecked>,
    admits: VecDeque<AdmitRequest>,
    audits: VecDeque<mpsc::SyncSender<Result<(), AuditError>>>,
    stopping: bool,
}

impl Queues {
    /// The highest-priority message: Stop, Report, Build, Chain, Rechecked, Admit, then Audit.
    ///
    /// A build sends its report before it ends, so the pool files it at the build's parent,
    /// before the block built lands or the next build is answered.
    ///
    /// Results of checks again that wait while a block lands are stale once the actor reads
    /// them, and it checks them again. That costs one more round, short next to a block:
    /// checking a batch takes far less than a block's time.
    fn pop(&mut self) -> Option<Message> {
        if self.stopping {
            return Some(Message::Stop);
        }
        if let Some(report) = self.reports.pop_front() {
            return Some(Message::Report(report));
        }
        if let Some(build) = self.builds.pop_front() {
            return Some(Message::Build(build));
        }
        if core::mem::take(&mut self.chain) {
            return Some(Message::Chain);
        }
        if let Some(rechecked) = self.rechecked.pop_front() {
            return Some(Message::Rechecked(rechecked));
        }
        if let Some(admit) = self.admits.pop_front() {
            return Some(Message::Admit(admit));
        }
        self.audits.pop_front().map(Message::Audit)
    }
}

/// The actor's mailbox. Each kind of message has its own queue and the actor takes one message
/// at a time, highest priority first, so a build waits behind the message in progress: one
/// batch of admissions or rechecks, or the blocks to apply. Chain wake-ups carry no data and
/// coalesce into one.
///
/// Admissions are not bounded here: each check worker has at most one batch in flight and waits
/// for its answer, so the queue holds at most one batch per worker.
#[derive(Debug, Default)]
pub struct Mailbox {
    queues: Mutex<Queues>,
    wake: Condvar,
}

impl Mailbox {
    /// Asks for a build on `parent` and waits for the answer, or `None` if the actor stopped or
    /// the node no longer holds `parent`.
    pub fn build(&self, parent: B256, attributes: BuildAttributes) -> Option<BuildView> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.post(|queues| queues.builds.push_back(BuildRequest { parent, attributes, reply }));
        answer.recv().ok()
    }

    /// Tells the actor the chain may have moved.
    pub fn chain(&self) {
        self.post(|queues| queues.chain = true);
    }

    /// Files what a build did not include.
    pub fn report(&self, report: Report) {
        self.post(|queues| queues.reports.push_back(report));
    }

    /// Hands over the results of checks again, without waiting: they are bounded by the pool.
    pub fn rechecked(&self, batch: Rechecked) {
        self.post(|queues| queues.rechecked.push_back(batch));
    }

    /// Admits a batch the pool received at `received` and waits for the answers, or `None` if
    /// the actor stopped.
    pub fn admit(&self, txs: Vec<Checked<PooledTx>>, received: Instant) -> Option<Vec<Admission>> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.post(|queues| queues.admits.push_back(AdmitRequest { txs, received, reply }));
        answer.recv().ok()
    }

    /// Asks for an audit and waits for its result, or `None` if the actor stopped.
    pub fn audit(&self) -> Option<Result<(), AuditError>> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.post(|queues| queues.audits.push_back(reply));
        answer.recv().ok()
    }

    /// Stops the actor. Requests already queued and later ones are dropped, which their
    /// senders see as a stopped actor.
    pub fn stop(&self) {
        let mut queues = self.queues.lock();
        queues.stopping = true;
        queues.builds.clear();
        queues.reports.clear();
        queues.rechecked.clear();
        queues.admits.clear();
        queues.audits.clear();
        self.wake.notify_all();
    }

    /// Waits for the next message, highest priority first.
    pub fn next(&self) -> Message {
        let mut queues = self.queues.lock();
        loop {
            if let Some(message) = queues.pop() {
                return message;
            }
            self.wake.wait(&mut queues);
        }
    }

    fn post(&self, push: impl FnOnce(&mut Queues)) {
        let mut queues = self.queues.lock();
        if queues.stopping {
            return;
        }
        push(&mut queues);
        self.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use base_mempool_check::test_utils::MemoryState;

    use super::*;
    use crate::test_utils::MemoryChain;

    /// Reports go first, then builds, a single coalesced chain wake-up, results of checks
    /// again, admissions one batch per message, and audits last; stopping overrides everything.
    /// A build's report queued with the chain wake-up for the block it built is filed first,
    /// at the build's parent.
    #[test]
    fn messages_come_out_by_priority() {
        let chain =
            MemoryChain::new(MemoryState::default(), base_common_genesis::BaseUpgrade::Jovian, &[]);
        let attributes = chain.attributes_after(chain.tip_hash());
        let mut queues = Queues::default();
        let (admit_reply, _admit) = mpsc::sync_channel(1);
        let (build_reply, _build) = mpsc::sync_channel(1);
        queues.admits.push_back(AdmitRequest {
            txs: Vec::new(),
            received: Instant::now(),
            reply: admit_reply.clone(),
        });
        queues.admits.push_back(AdmitRequest {
            txs: Vec::new(),
            received: Instant::now(),
            reply: admit_reply,
        });
        queues.reports.push_back(Report::default());
        queues.rechecked.push_back(Rechecked {
            at: chain.id(chain.tip_hash()),
            txs: Vec::new(),
            stale: 0,
            results: Ok(Vec::new()),
        });
        let (audit_reply, _audit) = mpsc::sync_channel(1);
        queues.audits.push_back(audit_reply);
        queues.chain = true;
        queues.chain = true;
        queues.builds.push_back(BuildRequest {
            parent: B256::ZERO,
            attributes,
            reply: build_reply,
        });

        let order: Vec<&str> = core::iter::from_fn(|| queues.pop())
            .map(|message| match message {
                Message::Build(_) => "build",
                Message::Chain => "chain",
                Message::Report(_) => "report",
                Message::Rechecked(_) => "rechecked",
                Message::Admit(_) => "admit",
                Message::Audit(_) => "audit",
                Message::Stop => "stop",
            })
            .collect();
        assert_eq!(order, ["report", "build", "chain", "rechecked", "admit", "admit", "audit"]);

        queues.chain = true;
        queues.stopping = true;
        assert!(matches!(queues.pop(), Some(Message::Stop)));
    }
}
