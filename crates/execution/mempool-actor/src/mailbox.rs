//! The pool actor's mailbox: one queue per kind of message, read by priority.

use std::{collections::VecDeque, sync::mpsc};

use alloy_primitives::{B256, TxHash};
use base_mempool::{Admission, Checked, Env};
use base_mempool_check::PooledTx;
use parking_lot::{Condvar, Mutex};

use crate::Build;

/// A request to build on `parent`.
#[derive(Debug)]
pub struct BuildRequest {
    /// The parent block.
    pub parent: B256,
    /// The environment of the block being built.
    pub env: Env,
    /// Where the answer goes.
    pub reply: mpsc::SyncSender<Build>,
}

/// A transaction the builder failed to include on `parent`, for no reason its block explains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// The parent block of the build.
    pub parent: B256,
    /// The transaction.
    pub tx: TxHash,
}

/// Checked transactions to admit, at most [`crate::Mempool::ADMIT_BATCH`].
#[derive(Debug)]
pub struct AdmitRequest {
    /// The transactions.
    pub txs: Vec<Checked<PooledTx>>,
    /// Where the answers go, one per transaction, in order.
    pub reply: mpsc::SyncSender<Vec<Admission>>,
}

/// The next message for the actor.
#[derive(Debug)]
pub enum Message {
    /// Build on a parent.
    Build(BuildRequest),
    /// The chain may have moved.
    Chain,
    /// A failure the builder cannot explain.
    Report(Report),
    /// Admit a batch.
    Admit(AdmitRequest),
    /// Stop.
    Stop,
}

/// The queues behind the mailbox.
#[derive(Debug, Default)]
pub struct Queues {
    builds: VecDeque<BuildRequest>,
    chain: bool,
    reports: VecDeque<Report>,
    admits: VecDeque<AdmitRequest>,
    stopping: bool,
}

impl Queues {
    /// The highest-priority message: Stop, Build, Chain, Report, then Admit.
    fn pop(&mut self) -> Option<Message> {
        if self.stopping {
            return Some(Message::Stop);
        }
        if let Some(build) = self.builds.pop_front() {
            return Some(Message::Build(build));
        }
        if core::mem::take(&mut self.chain) {
            return Some(Message::Chain);
        }
        if let Some(report) = self.reports.pop_front() {
            return Some(Message::Report(report));
        }
        self.admits.pop_front().map(Message::Admit)
    }
}

/// The actor's mailbox. Each kind of message has its own queue and the actor takes one message
/// at a time, highest priority first, so a build never waits behind more than the one batch of
/// admissions in progress. Chain wake-ups carry no data and coalesce into one.
///
/// Admissions are not bounded here: each check worker has at most one batch in flight and waits
/// for its answer, so the queue holds at most one batch per worker. The bounded queue is the
/// check queue in front of the workers.
#[derive(Debug, Default)]
pub struct Mailbox {
    queues: Mutex<Queues>,
    wake: Condvar,
}

impl Mailbox {
    /// Asks for a build on `parent` and waits for the answer, or `None` if the actor stopped.
    pub fn build(&self, parent: B256, env: Env) -> Option<Build> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.post(|queues| queues.builds.push_back(BuildRequest { parent, env, reply }));
        answer.recv().ok()
    }

    /// Tells the actor the chain may have moved.
    pub fn chain(&self) {
        self.post(|queues| queues.chain = true);
    }

    /// Reports a failure the builder cannot explain.
    pub fn report(&self, report: Report) {
        self.post(|queues| queues.reports.push_back(report));
    }

    /// Admits a batch and waits for the answers, or `None` if the actor stopped.
    pub fn admit(&self, txs: Vec<Checked<PooledTx>>) -> Option<Vec<Admission>> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.post(|queues| queues.admits.push_back(AdmitRequest { txs, reply }));
        answer.recv().ok()
    }

    /// Stops the actor. Requests already queued and later ones are dropped, which their
    /// senders see as a stopped actor.
    pub fn stop(&self) {
        let mut queues = self.queues.lock();
        queues.stopping = true;
        queues.builds.clear();
        queues.reports.clear();
        queues.admits.clear();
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
