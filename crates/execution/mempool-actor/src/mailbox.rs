//! The pool actor's mailbox: one queue per kind of message, read by priority.

use std::{
    collections::VecDeque,
    sync::{Arc, mpsc},
    time::Instant,
};

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, TxHash};
use base_mempool::{Admission, AuditError, Checked};
use base_mempool_check::{PooledTx, StateError};
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;

use crate::{BuildAttributes, BuildView, Unchecked};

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
/// build completes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The parent block of the build.
    pub parent: B256,
    /// The transactions it rejected: the EVM rejected them, or no block can include them.
    pub rejected: Vec<TxHash>,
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

/// What an operator drops from the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discard {
    /// The transaction with this hash.
    Tx(TxHash),
    /// Every transaction of this sender.
    Sender(Address),
    /// Every transaction.
    All,
}

/// A request to drop transactions from the pool.
#[derive(Debug)]
pub struct DiscardRequest {
    /// What to drop.
    pub target: Discard,
    /// Where the hashes of the transactions dropped go.
    pub reply: oneshot::Sender<Vec<TxHash>>,
}

/// Pooled transactions rechecked at one head, with the checks' results.
#[derive(Debug)]
pub struct Rechecked {
    /// The head the checks read at.
    pub at: BlockNumHash,
    /// The transactions, in order.
    pub txs: Vec<Arc<PooledTx>>,
    /// One result per transaction, in order, or the error of the state read they all needed.
    pub results: Result<Vec<Result<Checked<PooledTx>, Unchecked>>, StateError>,
    /// Dropped once the actor filed the batch, which wakes the worker that posted it.
    pub done: mpsc::SyncSender<()>,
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
    /// Drop transactions, as an operator asks.
    Discard(DiscardRequest),
    /// Pooled transactions rechecked.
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
    discards: VecDeque<DiscardRequest>,
    rechecked: VecDeque<Rechecked>,
    admits: VecDeque<AdmitRequest>,
    audits: VecDeque<mpsc::SyncSender<Result<(), AuditError>>>,
    stopping: bool,
}

impl Queues {
    /// The highest-priority message: Stop, Report, Build, Chain, Discard, Rechecked, Admit, then
    /// Audit.
    ///
    /// A build sends its report before it ends, so the pool files it at the build's parent,
    /// before the block built lands or the next build is answered.
    ///
    /// Results of rechecks that wait while a block lands are stale once the actor reads
    /// them, and it rechecks them. That costs one more round, short next to a block:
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
        if let Some(discard) = self.discards.pop_front() {
            return Some(Message::Discard(discard));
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
/// Admissions and rechecks are not bounded here: each check worker has at most one batch in
/// flight and waits until the actor handled it, so each queue holds at most one batch per worker.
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

    /// Asks to drop `target`, without waiting: the answer comes on the receiver, which errs if
    /// the actor stopped.
    pub fn discard(&self, target: Discard) -> oneshot::Receiver<Vec<TxHash>> {
        let (reply, answer) = oneshot::channel();
        self.post(|queues| queues.discards.push_back(DiscardRequest { target, reply }));
        answer
    }

    /// Hands over the results of rechecks read at `at` and waits until the actor filed them, or
    /// stopped.
    pub fn rechecked(
        &self,
        at: BlockNumHash,
        txs: Vec<Arc<PooledTx>>,
        results: Result<Vec<Result<Checked<PooledTx>, Unchecked>>, StateError>,
    ) {
        let (done, ack) = mpsc::sync_channel(1);
        self.post(|queues| queues.rechecked.push_back(Rechecked { at, txs, results, done }));
        let _ = ack.recv();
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
        *self.queues.lock() = Queues { stopping: true, ..Queues::default() };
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
