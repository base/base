//! A build request and what it gets from the pool: the Ready transactions at its parent, best
//! first.

use std::sync::Arc;

use alloy_eips::BlockNumHash;
use base_mempool::{Env, Standing};
use base_mempool_check::PooledTx;

/// What the builder knows of the block it builds better than the parent does. The rest of the
/// block's environment (number, base fee, rollup fee prices, rules) comes from the parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildAttributes {
    /// The block's timestamp, in milliseconds.
    pub timestamp_ms: u64,
    /// Most gas one transaction can use: the block gas limit less the system transactions.
    pub tx_gas_limit: u64,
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
