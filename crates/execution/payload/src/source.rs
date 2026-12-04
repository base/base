//! Where a build takes its pool transactions from.

use base_mempool_actor::{Mempool, MempoolMode};
use tracing::error;

use crate::ShadowBuilds;

/// Where a build takes its pool transactions from: the node's own pool, alone or compared with
/// the mempool, or the mempool.
#[derive(Debug, Clone, Default)]
pub enum PoolSource {
    /// The node's own pool.
    #[default]
    Node,
    /// The node's own pool, with each build compared with the mempool's on a thread of its own.
    Shadow(ShadowBuilds),
    /// The mempool.
    Mempool(Mempool),
}

impl PoolSource {
    /// The source the node's mempool `mode` asks for. In shadow mode this starts the thread
    /// that compares each build with the mempool's; if it does not start, builds take the
    /// node's pool uncompared.
    pub fn start(mode: MempoolMode) -> Self {
        match mode {
            MempoolMode::Off => Self::Node,
            MempoolMode::Shadow(mempool) => match ShadowBuilds::spawn(mempool) {
                Ok(shadow) => Self::Shadow(shadow),
                Err(error) => {
                    error!(target: "payload_builder", error = %error, "the shadow build thread did not start; builds are not compared");
                    Self::Node
                }
            },
            MempoolMode::On(mempool) => Self::Mempool(mempool),
        }
    }
}
