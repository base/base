//! What a build gets from the pool: the Ready transactions at its parent, best first, and the
//! Parked transactions its own writes can wake.

use std::sync::Arc;

use alloy_eips::BlockNumHash;
use alloy_primitives::{U256, map::HashMap};
use base_mempool::{CondKind, Env, Key, Predicate, Ranked, Standing};
use base_mempool_check::PooledTx;

/// The pool's answer to a build request.
#[derive(Debug)]
pub enum Build {
    /// The pool is at the requested parent.
    AtParent(Box<BuildView>),
    /// The pool cannot be at the requested parent now: it is checking every transaction again
    /// after a resync or a fork activation, or the node does not hold the parent. These are the
    /// last Ready transactions it had, best first, at another head. A failure to include one is
    /// not reported: the pool would not know what it applies to.
    Fallback(Vec<Arc<PooledTx>>),
}

/// The Ready transactions at a parent block, and the index of those waiting on state.
#[derive(Debug)]
pub struct BuildView {
    /// The parent block; reports name it.
    pub parent: BlockNumHash,
    /// The environment the transactions are Ready for.
    pub env: Env,
    /// The Ready transactions, best first. Every lane appears in nonce order.
    pub txs: Vec<Candidate>,
    /// The Parked transactions the block's own writes can make Ready.
    pub wake: WakeIndex,
}

/// A transaction offered to a build, with its standing in the pool's order.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The transaction.
    pub tx: Arc<PooledTx>,
    /// Its standing: a build that merges woken transactions compares them by it.
    pub standing: Standing,
}

/// A Parked transaction a block's writes can make Ready: it is the first Parked transaction of
/// its lane and waits only on its conditions on state.
#[derive(Debug, Clone)]
pub struct Wakeable {
    /// The transaction.
    pub tx: Arc<PooledTx>,
    /// The standing it takes once Ready.
    pub standing: Standing,
    /// Its conditions on state; it can join the block once all of them hold.
    pub preds: Vec<Predicate>,
}

impl Wakeable {
    /// Whether every condition holds, reading each key's current value with `value`.
    pub fn holds(&self, mut value: impl FnMut(Key) -> U256) -> bool {
        self.preds.iter().all(|pred| pred.holds(value(pred.key)))
    }
}

/// The Parked transactions a block's writes can make Ready, by the state keys that do not hold
/// yet. A read-only copy: the build reads it on its own thread while the pool moves on.
#[derive(Debug, Default)]
pub struct WakeIndex {
    txs: Vec<Wakeable>,
    by_key: HashMap<Key, Vec<u32>>,
}

impl WakeIndex {
    /// Indexes the pool's wakeable transactions.
    pub fn new<'a>(wakeable: impl Iterator<Item = Ranked<'a, PooledTx>>) -> Self {
        let mut index = Self::default();
        for ranked in wakeable {
            let position = index.txs.len() as u32;
            let mut preds = Vec::with_capacity(ranked.conds.len());
            for live in ranked.conds {
                if live.kind != CondKind::User || !live.pred.key.is_state() {
                    continue;
                }
                preds.push(live.pred);
                if !live.holds {
                    let waiting = index.by_key.entry(live.pred.key).or_default();
                    if waiting.last() != Some(&position) {
                        waiting.push(position);
                    }
                }
            }
            index.txs.push(Wakeable {
                tx: Arc::clone(ranked.tx),
                standing: ranked.standing,
                preds,
            });
        }
        index
    }

    /// The transactions a write to `key` may make Ready; each still needs [`Wakeable::holds`].
    pub fn waiting_on(&self, key: Key) -> impl Iterator<Item = &Wakeable> + '_ {
        self.by_key.get(&key).into_iter().flatten().map(|position| &self.txs[*position as usize])
    }

    /// Number of indexed transactions.
    pub const fn len(&self) -> usize {
        self.txs.len()
    }

    /// Whether nothing is indexed.
    pub const fn is_empty(&self) -> bool {
        self.txs.is_empty()
    }
}
