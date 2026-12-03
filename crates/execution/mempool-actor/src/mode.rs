//! How the node runs the mempool, with the pool once it started.

use std::sync::{Arc, OnceLock};

use crate::Mempool;

/// How the node runs the mempool, with the pool once it started.
#[derive(Debug, Clone)]
pub enum MempoolMode {
    /// The node runs without it.
    Off,
    /// It sees the node's transactions and chain, and is compared with the node's own pool,
    /// which builds the blocks. It never touches a block, and a panic in it leaves the node
    /// running without it.
    Shadow(Mempool),
    /// It builds the blocks, and the node's own pool refuses every transaction. A panic in it
    /// stops the node.
    On(Mempool),
}

/// The mode the node set once it started the pool. Whoever reads it starts after the pool did.
pub type SharedMempool = Arc<OnceLock<MempoolMode>>;
