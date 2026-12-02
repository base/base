//! The pool actor: the only writer of pool state, following the chain by pulling blocks.

use std::{collections::VecDeque, sync::Arc};

use alloy_primitives::B256;
use base_mempool::{Admission, Alert, Config, Effects, Env, Pool, Removal};
use base_mempool_check::PooledTx;
use tracing::{error, info, warn};

use crate::{
    AdmitRequest, Build, BuildRequest, BuildView, Candidate, ChainBlock, CheckJob, Mempool,
    Message, Report, Shared, WakeIndex,
};

/// A block the pool applied, with the pooled transactions it included, which a reorg that
/// abandons it checks again.
#[derive(Debug)]
pub struct Applied {
    /// The block.
    pub block: Arc<ChainBlock>,
    /// The pooled transactions it included.
    pub included: Vec<Arc<PooledTx>>,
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
    config: Config,
    max_build_txs: usize,
    pool: Pool<PooledTx>,
    /// The last applied blocks, oldest first, the pool's head last: the node drops abandoned
    /// blocks, so a reorg rewinds from these.
    ring: VecDeque<Applied>,
    /// While every pooled transaction is checked again, the Ready list from before, which
    /// builds get meanwhile.
    rebuilding: Option<Vec<Arc<PooledTx>>>,
    /// Pooled transactions to check again at the end of the current message.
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
        let ring = VecDeque::from([Applied { block: head, included: Vec::new() }]);
        Self { shared, config, max_build_txs, pool, ring, rebuilding: None, rechecks: Vec::new() }
    }

    /// Handles messages until told to stop.
    pub fn run(mut self) {
        loop {
            match self.shared.mailbox.next() {
                Message::Build(request) => self.build(request),
                Message::Chain => self.follow(),
                Message::Report(report) => self.report(report),
                Message::Admit(request) => self.admit(request),
                Message::Stop => return,
            }
            self.flush_rechecks();
        }
    }

    /// The pool.
    pub const fn pool(&self) -> &Pool<PooledTx> {
        &self.pool
    }

    /// Answers a build: moves the pool to the parent, sets the block's environment, and hands
    /// over the Ready transactions and the wake index.
    pub fn build(&mut self, request: BuildRequest) {
        let build = self.prepare(request.parent, request.env);
        let _ = request.reply.send(build);
    }

    fn prepare(&mut self, parent: B256, env: Env) -> Build {
        if !self.finish_rebuild() {
            return Build::Fallback(self.rebuilding.clone().unwrap_or_default());
        }
        if !self.sync(parent) {
            return Build::Fallback(self.ready_txs());
        }
        if let Some(fallback) = &self.rebuilding {
            return Build::Fallback(fallback.clone());
        }
        let fx = self.pool.set_env(env);
        self.absorb(None, fx, None);
        Build::AtParent(Box::new(BuildView {
            parent: self.pool.head(),
            env: *self.pool.env(),
            txs: self
                .pool
                .ready()
                .take(self.max_build_txs)
                .map(|ranked| Candidate { tx: Arc::clone(ranked.tx), standing: ranked.standing })
                .collect(),
            wake: WakeIndex::new(self.pool.wakeable()),
        }))
    }

    /// Moves the pool to the node's canonical head.
    pub fn follow(&mut self) {
        if self.finish_rebuild() {
            let tip = self.shared.chain.tip();
            self.sync(tip);
        }
    }

    /// Parks a transaction the builder could not include. Ignored while rebuilding: builds
    /// then use a list from another head.
    pub fn report(&mut self, report: Report) {
        if self.rebuilding.is_none() {
            let fx = self.pool.report(report.parent, report.tx);
            self.absorb(None, fx, None);
        }
    }

    /// Admits a batch of checked transactions, recording each in the read table before
    /// answering.
    pub fn admit(&mut self, request: AdmitRequest) {
        let mut admissions = Vec::with_capacity(request.txs.len());
        for checked in request.txs {
            let tx = Arc::clone(checked.tx());
            let known = self.pool.contains(&tx.hash());
            let (admission, fx) = self.pool.admit(checked);
            let held = (admission == Admission::Held && !known).then_some(&tx);
            self.absorb(held, fx, None);
            admissions.push(admission);
        }
        let _ = request.reply.send(admissions);
    }

    /// Moves the pool to `target`: walks parent links back to a block it applied, rewinds the
    /// blocks the target abandons, and applies the missing ones. Resyncs when the walk is lost.
    /// Returns `false` when the node does not hold `target`.
    fn sync(&mut self, target: B256) -> bool {
        if self.pool.head().hash == target {
            return true;
        }
        let upgrade = self.head_block().head().upgrade();
        match self.walk(target) {
            Walk::Joins { fork, blocks } => {
                while self.ring.len() > fork + 1 {
                    let abandoned = self.ring.pop_back().expect("the ring holds the fork");
                    let env = *self.head_block().env();
                    let fx = self.pool.rewind(abandoned.block.block(), env);
                    self.absorb(None, fx, None);
                    self.rechecks.extend(abandoned.included);
                }
                for block in blocks.into_iter().rev() {
                    let fx = self.pool.extend(block.block(), *block.env());
                    let mut included = Vec::new();
                    self.absorb(None, fx, Some(&mut included));
                    self.ring.push_back(Applied { block, included });
                    if self.ring.len() > Self::REORG_DEPTH + 1 {
                        self.ring.pop_front();
                    }
                }
            }
            Walk::Lost => {
                let Some(block) = self.shared.chain.block(target) else {
                    error!(target = %target, "pool cannot reach a block the node does not hold");
                    return false;
                };
                warn!(
                    from = %self.pool.head().hash,
                    to = %target,
                    "pool resyncs: the new head is beyond its last blocks",
                );
                self.ring.clear();
                self.ring.push_back(Applied { block, included: Vec::new() });
                self.rebuild();
                return true;
            }
        }
        let head = *self.head_block().head();
        *self.shared.head.lock() = head;
        if head.upgrade() != upgrade {
            info!(upgrade = ?head.upgrade(), "pool checks every transaction under new rules");
            self.rebuild();
        }
        true
    }

    /// Walks parent links from `target` to a block in the ring, at most
    /// [`Self::REORG_DEPTH`] blocks.
    pub fn walk(&self, target: B256) -> Walk {
        let mut blocks = Vec::new();
        let mut hash = target;
        loop {
            if let Some(fork) = self.ring.iter().rposition(|applied| applied.block.hash() == hash) {
                return Walk::Joins { fork, blocks };
            }
            if blocks.len() == Self::REORG_DEPTH {
                return Walk::Lost;
            }
            let Some(block) = self.shared.chain.block(hash) else { return Walk::Lost };
            hash = block.block().parent;
            blocks.push(block);
        }
    }

    /// Replaces the pool with an empty one at the ring's head and checks every transaction
    /// again there, on the workers: every value the pool tracks is read again at the new head
    /// and under its rules. The pool stays at that head until every check is back, and builds
    /// get the last Ready list meanwhile.
    fn rebuild(&mut self) {
        let fallback = self.ready_txs();
        let mut txs = self.pool.txs_by_arrival();
        txs.append(&mut self.rechecks);
        let head = &self.head_block();
        let (id, env, check_head) = (head.block().id, *head.env(), *head.head());
        self.pool = Pool::new(self.config, id, env);
        *self.shared.head.lock() = check_head;
        let jobs: Vec<CheckJob> =
            txs.chunks(Mempool::ADMIT_BATCH).map(|txs| CheckJob::recheck(txs, true)).collect();
        if jobs.is_empty() {
            self.shared.table.retain(|_| false);
            return;
        }
        self.rebuilding = Some(fallback);
        self.shared.start_rebuild(jobs.len());
        for job in jobs {
            self.shared.checks.recheck(job);
        }
    }

    /// Ends a rebuild whose checks are all back. Returns whether the pool is free to move.
    fn finish_rebuild(&mut self) -> bool {
        if self.rebuilding.is_none() {
            return true;
        }
        if self.shared.rebuild_pending() {
            return false;
        }
        self.rebuilding = None;
        let pool = &self.pool;
        self.shared.table.retain(|hash| pool.contains(hash));
        info!(txs = self.pool.len(), "pool checked every transaction again");
        true
    }

    /// Records what a pool input did: the read table, alerts, transactions to check again,
    /// and the pooled transactions a block included.
    fn absorb(
        &mut self,
        held: Option<&Arc<PooledTx>>,
        fx: Effects<PooledTx>,
        mut included: Option<&mut Vec<Arc<PooledTx>>>,
    ) {
        self.shared.table.apply(held, &fx);
        for alert in &fx.alerts {
            match alert {
                Alert::Unexplained(tx) => {
                    error!(tx = %tx, "builder failed a transaction the pool cannot explain");
                }
                Alert::Diverged(key) => warn!(key = ?key, "pool value differs from the chain"),
                Alert::CodeDiverged(address) => {
                    warn!(account = %address, "pool code hash differs from the chain");
                }
            }
        }
        for removed in fx.removed {
            match removed.reason {
                Removal::Included => {
                    if let Some(included) = included.as_deref_mut() {
                        included.push(removed.tx);
                    }
                }
                Removal::Recheck => self.rechecks.push(removed.tx),
                Removal::SlotConsumed
                | Removal::Expired
                | Removal::Replaced
                | Removal::Evicted
                | Removal::Flapping => {}
            }
        }
    }

    fn flush_rechecks(&mut self) {
        for txs in self.rechecks.chunks(Mempool::ADMIT_BATCH) {
            self.shared.checks.recheck(CheckJob::recheck(txs, false));
        }
        self.rechecks.clear();
    }

    fn ready_txs(&self) -> Vec<Arc<PooledTx>> {
        self.pool.ready().take(self.max_build_txs).map(|ranked| Arc::clone(ranked.tx)).collect()
    }

    fn head_block(&self) -> &Arc<ChainBlock> {
        &self.ring.back().expect("the ring holds the pool's head").block
    }
}
