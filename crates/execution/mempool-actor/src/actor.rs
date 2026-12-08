//! The pool actor: the only writer of pool state, following the chain by pulling blocks.

use std::{collections::VecDeque, slice, sync::Arc};

use base_mempool::{Admission, Alert, AuditError, Config, Effects, Env, Pool, Removal, Status};
use base_mempool_check::{CheckError, PooledTx};
use tracing::{error, info, warn};

use crate::{
    AdmitRequest, BuildRequest, BuildView, Candidate, ChainBlock, Mempool, MempoolMetrics, Message,
    Rechecked, Report, Shared,
};

/// A block the pool applied, with the pooled transactions it removed by consuming their slot,
/// which a reorg that abandons it checks again.
#[derive(Debug)]
pub struct Applied {
    /// The block.
    pub block: Arc<ChainBlock>,
    /// The pooled transactions it included or whose slot it consumed.
    pub consumed: Vec<Arc<PooledTx>>,
}

/// Where a walk from a target block back to the pool's blocks ended.
#[derive(Debug)]
pub enum Walk {
    /// The target joins the pool's blocks at `ring[fork]`; `blocks` lead from there to the
    /// target, newest first.
    Joins {
        /// Index in the ring of the last block both chains share.
        fork: usize,
        /// The blocks to apply, newest first.
        blocks: Vec<Arc<ChainBlock>>,
    },
    /// The target is further from the pool's blocks than [`Actor::REORG_DEPTH`], or the node
    /// no longer holds a block in between.
    Lost,
}

/// The pool actor. It owns the pool and is its only writer; it handles one message at a time,
/// highest priority first, and never waits on I/O: blocks come from the node's memory and every
/// state read happens on the check workers.
#[derive(Debug)]
pub struct Actor {
    shared: Arc<Shared>,
    max_build_txs: usize,
    pool: Pool<PooledTx>,
    /// The last applied blocks, oldest first, the pool's head last: the node drops abandoned
    /// blocks, so a reorg rewinds from these.
    ring: VecDeque<Applied>,
    /// Transactions to check again at the end of the current message.
    rechecks: Vec<Arc<PooledTx>>,
}

impl Actor {
    /// Deepest reorg the pool follows by rewinding; beyond it, the pool resyncs.
    pub const REORG_DEPTH: usize = 64;

    /// An empty pool at `head`.
    pub fn new(
        shared: Arc<Shared>,
        config: Config,
        max_build_txs: usize,
        head: Arc<ChainBlock>,
    ) -> Self {
        let pool = Pool::new(config, head.block().id, *head.env());
        let ring = VecDeque::from([Applied { block: head, consumed: Vec::new() }]);
        Self { shared, max_build_txs, pool, ring, rechecks: Vec::new() }
    }

    /// Handles messages until told to stop.
    pub fn run(mut self) {
        let (ready_txs, parked_txs) = (MempoolMetrics::txs("ready"), MempoolMetrics::txs("parked"));
        loop {
            match self.shared.mailbox.next() {
                Message::Build(request) => self.build(request),
                Message::Chain => self.follow(),
                Message::Report(report) => self.report(report),
                Message::Rechecked(batch) => self.rechecked(batch),
                Message::Admit(request) => self.admit(request),
                Message::Audit(reply) => {
                    let _ = reply.send(self.audit());
                }
                Message::Stop => return,
            }
            self.flush_rechecks();
            let ready = self.pool.ready_len();
            ready_txs.set(ready as f64);
            parked_txs.set((self.pool.len() - ready) as f64);
        }
    }

    /// Answers a build: moves the pool to the parent, sets the block's environment (the
    /// builder's attributes over the parent's), and hands over the Ready transactions. A parent
    /// the node no longer holds gets no answer, so the block carries no pool transactions, and
    /// the pool stays where it is.
    fn build(&mut self, request: BuildRequest) {
        if self.pool.head().hash != request.parent {
            let Some(parent) = self.shared.chain.block(request.parent) else {
                error!(parent = %request.parent, "build on a block the node no longer holds: no pool transactions");
                MempoolMetrics::build_parent_unknown().increment(1);
                return;
            };
            self.sync(parent);
        }
        let env = Env {
            timestamp_ms: request.attributes.timestamp_ms,
            tx_gas_limit: request.attributes.tx_gas_limit,
            ..*self.head_block().env()
        };
        let fx = self.pool.set_env(env);
        self.absorb(fx);
        let txs: Vec<Candidate> = self
            .pool
            .ready()
            .take(self.max_build_txs)
            .map(|ranked| Candidate {
                tx: Arc::clone(ranked.tx),
                standing: ranked.standing,
                lane: ranked.lane,
                preds: ranked.preds,
            })
            .collect();
        let cut = txs.len() < self.pool.ready_len();
        let floor = txs.last().filter(|_| cut).map(|last| last.standing);
        let view = BuildView { parent: self.pool.head(), env: *self.pool.env(), txs, floor };
        let _ = request.reply.send(view);
    }

    /// Moves the pool to the node's canonical head. A head the node no longer holds was
    /// replaced since, and the change that replaced it is the next message.
    fn follow(&mut self) {
        let tip = self.shared.chain.tip();
        if let Some(block) = self.shared.chain.block(tip) {
            self.sync(block);
        }
    }

    /// Parks a transaction that failed in a build, or removes one no block can include.
    fn report(&mut self, report: Report) {
        let fx = match report {
            Report::Failed { parent, tx } => self.pool.report(parent, tx),
            Report::Refused(tx) => self.pool.refuse(tx),
        };
        self.absorb(fx);
    }

    /// Admits a batch of checked transactions, recording them in the read table, under one
    /// write lock, before answering.
    fn admit(&mut self, request: AdmitRequest) {
        let mut admissions = Vec::with_capacity(request.txs.len());
        let mut fxs = Vec::with_capacity(request.txs.len());
        for checked in request.txs {
            let (admission, fx) = self.pool.admit(checked);
            admissions.push(admission);
            fxs.push(fx);
        }
        self.shared.table.apply(&fxs);
        // Only the transactions this batch added: a duplicate was offered when it first came.
        let (ready_latency, latency) =
            (MempoolMetrics::ready_latency(), request.received.elapsed().as_secs_f64());
        for fx in &fxs {
            if let Some(tx) = &fx.added
                && fx.moved.contains(&(tx.hash(), Status::Ready))
            {
                ready_latency.record(latency);
            }
        }
        let _ = request.reply.send(admissions);
        for fx in fxs {
            self.shared.events.record(&fx, true);
            self.react(fx);
        }
    }

    /// Files the results of checks again. A batch checked at a head the pool has left is
    /// checked again whatever its results, since they say nothing of the pool's head. At the
    /// pool's head, a refusal removes the transaction if the pool still holds it waiting for
    /// this check, and so does a failed state read: the node serves state at its head, so the
    /// failure is a node fault. Each batch logs its refusals and failed reads in one line each.
    fn rechecked(&mut self, batch: Rechecked) {
        if batch.at != self.pool.head() {
            self.rechecks.extend(batch.txs);
            return;
        }
        let mut fxs = Vec::with_capacity(batch.txs.len());
        let (mut refused, mut failed_reads, mut read_error) = (0, 0, None);
        match batch.results {
            Ok(results) => {
                for (tx, result) in batch.txs.iter().zip(results) {
                    match result {
                        Ok(checked) => {
                            let (admission, fx) = self.pool.rechecked(checked);
                            match admission {
                                Admission::Held => {}
                                Admission::Stale => {
                                    unreachable!("the batch was checked at the pool's head")
                                }
                                Admission::NotNow(_) | Admission::Final(_) => refused += 1,
                            }
                            fxs.push(fx);
                        }
                        Err(error) => {
                            if let CheckError::State(error) = error {
                                failed_reads += 1;
                                read_error.get_or_insert(error);
                            } else {
                                refused += 1;
                            }
                            fxs.push(self.pool.refused(tx.hash()));
                        }
                    }
                }
            }
            Err(error) => {
                failed_reads = batch.txs.len();
                read_error = Some(error);
                fxs.extend(batch.txs.iter().map(|tx| self.pool.refused(tx.hash())));
            }
        }
        if let Some(error) = read_error {
            warn!(error = %error, txs = failed_reads, "state read failed at the pool's head: transactions checked again are refused");
        }
        if refused > 0 {
            info!(txs = refused, "transactions refused when checked again");
        }
        self.shared.table.apply(&fxs);
        for fx in fxs {
            self.shared.events.record(&fx, false);
            self.react(fx);
        }
    }

    /// Audits the pool, then compares the read table with it. Both hold after every message.
    fn audit(&self) -> Result<(), AuditError> {
        self.pool.audit()?;
        self.shared.table.audit(&self.pool)
    }

    /// Moves the pool to `target`: walks parent links back to a block it applied, rewinds the
    /// blocks the target abandons, and applies the missing ones. Every pooled transaction an
    /// abandoned block removed is checked again. Resyncs when the walk is lost.
    fn sync(&mut self, target: Arc<ChainBlock>) {
        if self.pool.head().hash == target.hash() {
            return;
        }
        match self.walk(Arc::clone(&target)) {
            Walk::Joins { fork, blocks } => {
                while self.ring.len() > fork + 1 {
                    let abandoned = self.ring.pop_back().expect("the ring holds the fork");
                    let env = *self.head_block().env();
                    let fx = self.pool.rewind(abandoned.block.block(), env);
                    self.absorb(fx);
                    self.rechecks.extend(abandoned.consumed);
                    MempoolMetrics::rewinds().increment(1);
                }
                for block in blocks.into_iter().rev() {
                    let fx = self.pool.extend(block.block(), *block.env());
                    let consumed = self.absorb(fx);
                    self.ring.push_back(Applied { block, consumed });
                    if self.ring.len() > Self::REORG_DEPTH + 1 {
                        self.ring.pop_front();
                    }
                }
            }
            Walk::Lost => {
                warn!(
                    from = %self.pool.head().hash,
                    to = %target.hash(),
                    "pool resyncs: the new head is beyond its last blocks",
                );
                MempoolMetrics::resyncs().increment(1);
                // The target may abandon any block the pool applied.
                for applied in self.ring.drain(..) {
                    self.rechecks.extend(applied.consumed);
                }
                let fx = self.pool.restart(target.block().id, *target.env());
                self.absorb(fx);
                self.ring.push_back(Applied { block: target, consumed: Vec::new() });
            }
        }
        *self.shared.head.lock() = *self.head_block().head();
    }

    /// Walks parent links from `target` to a block in the ring, at most
    /// [`Self::REORG_DEPTH`] blocks.
    fn walk(&self, target: Arc<ChainBlock>) -> Walk {
        let mut blocks = Vec::new();
        let mut hash = target.hash();
        let mut target = Some(target);
        loop {
            if let Some(fork) = self.ring.iter().rposition(|applied| applied.block.hash() == hash) {
                return Walk::Joins { fork, blocks };
            }
            if blocks.len() == Self::REORG_DEPTH {
                return Walk::Lost;
            }
            let Some(block) = target.take().or_else(|| self.shared.chain.block(hash)) else {
                return Walk::Lost;
            };
            hash = block.block().parent;
            blocks.push(block);
        }
    }

    /// Records what a pool input did in the read table and the journal, then acts on it.
    /// Returns the pooled transactions it consumed.
    fn absorb(&mut self, fx: Effects<PooledTx>) -> Vec<Arc<PooledTx>> {
        self.shared.table.apply(slice::from_ref(&fx));
        self.shared.events.record(&fx, false);
        self.react(fx)
    }

    /// Acts on what a pool input did, once the read table has it: logs its alerts, queues the
    /// transactions to check again, and returns the pooled transactions it consumed (included,
    /// or whose slot another transaction took).
    fn react(&mut self, fx: Effects<PooledTx>) -> Vec<Arc<PooledTx>> {
        for alert in &fx.alerts {
            let kind = match alert {
                Alert::Unexplained(tx) => {
                    error!(tx = %tx, "builder failed a transaction the next block does not explain");
                    "unexplained"
                }
                Alert::Diverged(key) => {
                    warn!(key = ?key, "pool value differs from the chain");
                    "diverged"
                }
                Alert::CodeDiverged(address) => {
                    warn!(account = %address, "pool code hash differs from the chain");
                    "code_diverged"
                }
            };
            MempoolMetrics::alerts(kind).increment(1);
        }
        self.rechecks.extend(fx.rechecks);
        let mut consumed = Vec::new();
        for removed in fx.removed {
            match removed.reason {
                Removal::Included | Removal::SlotConsumed => consumed.push(removed.tx),
                Removal::Resync => self.rechecks.push(removed.tx),
                Removal::Expired
                | Removal::Replaced
                | Removal::Evicted
                | Removal::Flapping
                | Removal::Refused => {}
            }
        }
        consumed
    }

    fn flush_rechecks(&mut self) {
        for txs in self.rechecks.chunks(Mempool::ADMIT_BATCH) {
            self.shared.checks.recheck(txs.to_vec());
        }
        self.rechecks.clear();
    }

    fn head_block(&self) -> &Arc<ChainBlock> {
        &self.ring.back().expect("the ring holds the pool's head").block
    }
}
