//! A build request and what it gets from the pool: the Ready transactions at its parent, best
//! first.

use std::sync::Arc;

use alloy_eips::BlockNumHash;
use alloy_primitives::map::HashMap;
use base_mempool::{Env, LaneKey, Standing, Unmet};
use base_mempool_check::PooledTx;

/// What the builder knows of the block it builds better than the parent does. The rest of the
/// block's environment (number, rollup fee prices, rules) comes from the parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildAttributes {
    /// The block's timestamp, in milliseconds.
    pub timestamp_ms: u64,
    /// The block's base fee, as its EVM environment sets it: the one the build charges, so the
    /// pool ranks and readies transactions by it.
    pub base_fee_per_gas: u64,
}

/// The Ready transactions at a parent block, and the Parked ones that can follow a woken
/// transaction of their lane. The Parked transactions the block's own writes can make Ready are
/// read from [`crate::Mempool::wakeables`] while it executes.
#[derive(Debug)]
pub struct BuildView {
    /// The parent block; reports name it.
    pub parent: BlockNumHash,
    /// The read table's sequence once the pool reached this view: the build wakes only the
    /// records set at or before it, see [`crate::ReadTable::wakeables`].
    pub seq: u64,
    /// The environment the transactions are Ready for.
    pub env: Env,
    /// The Ready transactions, best first. Every lane appears in nonce order.
    pub txs: Vec<Candidate>,
    /// The Parked transactions a block can include once their lane's next nonce reaches theirs,
    /// by lane and nonce: see [`base_mempool::Pool::successors`]. Each stands as Ready at the
    /// view's base fee and carries its own unmet conditions, so the build still evaluates them.
    pub successors: HashMap<(LaneKey, u64), Candidate>,
}

/// A transaction offered to a build, with its standing in the pool's order and its conditions
/// on state.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The transaction.
    pub tx: Arc<PooledTx>,
    /// Its standing: a build that merges woken transactions compares them by it.
    pub standing: Standing,
    /// Its lane: once the build skips one of its transactions, the rest of the lane
    /// cannot follow in that block.
    pub lane: LaneKey,
    /// Its conditions that do not hold at the parent: none for a Ready transaction, and only
    /// predicate conditions on state keys for a woken one. The builder reads its conditions on
    /// state with [`Conditional::state_conditions`](base_mempool::Conditional::state_conditions)
    /// and evaluates only those on the keys its block wrote before the transaction.
    pub unmet: Unmet,
}

impl Candidate {
    /// Whether a write of the block woke it: it was Parked at the parent, where one of its
    /// conditions did not hold.
    pub const fn is_woken(&self) -> bool {
        !self.unmet.is_empty()
    }
}
