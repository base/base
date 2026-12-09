//! Where a build takes its pool transactions from.

use base_mempool_actor::{Mempool, MempoolMode};

/// Where a build takes its pool transactions from: the node's own pool or the mempool.
#[derive(Debug, Clone, Default)]
pub enum PoolSource {
    /// The node's own pool.
    #[default]
    Node,
    /// The mempool.
    Mempool(Mempool),
}

impl From<MempoolMode> for PoolSource {
    /// The source the node's mempool `mode` asks for.
    fn from(mode: MempoolMode) -> Self {
        match mode {
            MempoolMode::Off => Self::Node,
            MempoolMode::On(mempool) => Self::Mempool(mempool),
        }
    }
}
