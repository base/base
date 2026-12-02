//! What a build gets from the pool: the Ready transactions at its parent, best first.

use std::sync::Arc;

use alloy_eips::BlockNumHash;
use base_mempool::{Env, Standing};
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

/// The Ready transactions at a parent block. The Parked transactions the block's own writes can
/// make Ready are read from [`crate::Mempool::waiting_on`] while it executes.
#[derive(Debug)]
pub struct BuildView {
    /// The parent block; reports name it.
    pub parent: BlockNumHash,
    /// The environment the transactions are Ready for.
    pub env: Env,
    /// The Ready transactions, best first. Every lane appears in nonce order.
    pub txs: Vec<Candidate>,
}

/// A transaction offered to a build, with its standing in the pool's order.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The transaction.
    pub tx: Arc<PooledTx>,
    /// Its standing: a build that merges woken transactions compares them by it.
    pub standing: Standing,
}
