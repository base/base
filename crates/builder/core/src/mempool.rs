//! The flag that runs the new mempool, and its start on the node.

use core::num::NonZeroUsize;

use base_mempool_actor::{MempoolConfig, MempoolMode};
use base_mempool_reth::{RethMempool, RethProvider, RethStartError};
use reth_chainspec::EthChainSpec;
use reth_node_builder::BuilderContext;
use tracing::{error, info};

use crate::NodeBounds;

/// How the node runs the new mempool (`--mempool.mode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum MempoolFlag {
    /// Without it.
    #[default]
    Off,
    /// Next to the node's own pool, which builds the blocks.
    Shadow,
    /// Building the blocks, with the node's own pool closed.
    On,
}

impl MempoolFlag {
    /// Check workers of the new mempool unless `--mempool.workers` says otherwise: a sequencer
    /// leaves its other cores to block execution.
    pub const DEFAULT_WORKERS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

    /// Starts the new mempool on the node of `ctx`, with `workers` check workers, as this
    /// flag asks.
    ///
    /// A shadow pool that does not start leaves the node running without it; in `On` the
    /// error stops the node.
    pub fn start<Node>(
        self,
        ctx: &BuilderContext<Node>,
        workers: NonZeroUsize,
    ) -> eyre::Result<MempoolMode>
    where
        Node: NodeBounds<Provider: RethProvider>,
    {
        let config = MempoolConfig { workers, ..MempoolConfig::new(ctx.chain_spec().chain_id()) };
        let start = |critical| {
            let mempool =
                RethMempool::start(ctx.provider().clone(), ctx.task_executor(), config, critical)?;
            info!(critical, workers = %workers, "mempool started");
            Ok::<_, RethStartError>(mempool)
        };
        Ok(match self {
            Self::Off => MempoolMode::Off,
            Self::Shadow => match start(false) {
                Ok(mempool) => MempoolMode::Shadow(mempool),
                Err(error) => {
                    error!(error = %error, "the shadow mempool did not start; the node runs without it");
                    MempoolMode::Off
                }
            },
            Self::On => MempoolMode::On(start(true)?),
        })
    }
}
