//! The flag that runs the new mempool, and its start on the node.

use core::{num::NonZeroUsize, time::Duration};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use alloy_rpc_client::RpcClient;
use base_execution_txpool::{MAX_SNAPSHOT_PAGE, MempoolSnapshot, ValidatedTransaction};
use base_mempool_actor::{Mempool, MempoolConfig, MempoolMode, Verdict};
use base_mempool_reth::{RethMempool, RethProvider, RethStartError};
use reth_chainspec::EthChainSpec;
use reth_node_builder::BuilderContext;
use tracing::{error, info, warn};
use url::Url;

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
    /// flag asks, and a [`MempoolLoader`] that loads the pool of the first of `peers` that
    /// serves it. Its check applies the node's admission policy, as the node's own pool does:
    /// the largest transaction, the most gas one transaction may reserve, and the smallest
    /// tip. The signature policy over validity predicates is the builder RPC's alone, so the
    /// check leaves it off.
    ///
    /// A shadow pool that does not start leaves the node running without it; in `On` the
    /// error stops the node.
    pub fn start<Node>(
        self,
        ctx: &BuilderContext<Node>,
        workers: NonZeroUsize,
        peers: Vec<Url>,
    ) -> eyre::Result<MempoolMode>
    where
        Node: NodeBounds<Provider: RethProvider>,
    {
        let txpool = &ctx.config().txpool;
        let mut config =
            MempoolConfig { workers, ..MempoolConfig::new(ctx.chain_spec().chain_id()) };
        config.check.max_tx_bytes = txpool.max_tx_input_bytes;
        config.check.max_tx_gas = txpool.max_tx_gas_limit;
        config.check.min_priority_fee = txpool.minimum_priority_fee.unwrap_or_default();
        let start = |critical| {
            let mempool =
                RethMempool::start(ctx.provider().clone(), ctx.task_executor(), config, critical)?;
            info!(critical, workers = %workers, "mempool started");
            Ok::<_, RethStartError>(mempool)
        };
        let mode = match self {
            Self::Off => MempoolMode::Off,
            Self::Shadow => match start(false) {
                Ok(mempool) => MempoolMode::Shadow(mempool),
                Err(error) => {
                    error!(error = %error, "the shadow mempool did not start; the node runs without it");
                    MempoolMode::Off
                }
            },
            Self::On => MempoolMode::On(start(true)?),
        };
        if let MempoolMode::Shadow(mempool) | MempoolMode::On(mempool) = &mode {
            ctx.task_executor().spawn_task(MempoolLoader { mempool: mempool.clone(), peers }.run());
        }
        Ok(mode)
    }
}

/// Loads a peer's pool into the node's starting one, then marks it loaded, so a copy that
/// restarts holds what the other copies hold: what users were told is held, and what waits on
/// the chain.
///
/// It first waits for the node to catch up with the chain, so the transactions are checked at
/// a current head. Then it asks each peer in turn for its pool, page by page, and admits each
/// page as it admits live traffic, waiting for room in the check queue. The first peer that
/// serves its whole pool ends the load; one that fails, or refuses because it is not loaded
/// itself, is skipped. With no peer, or none that serves, the pool starts empty.
#[derive(Debug)]
pub struct MempoolLoader {
    /// The node's pool.
    pub mempool: Mempool,
    /// The builder RPC URLs of the other copies, asked in this order.
    pub peers: Vec<Url>,
}

impl MempoolLoader {
    /// How recent the node's head must be for the node to have caught up with the chain.
    pub const CAUGHT_UP: Duration = Duration::from_secs(10);
    /// How long a peer may take to serve one page.
    pub const PAGE_TIMEOUT: Duration = Duration::from_secs(10);

    /// Loads the pool, then marks it loaded.
    pub async fn run(self) {
        if !self.peers.is_empty() && !self.load().await {
            warn!("no mempool peer served its pool: the mempool starts empty");
        }
        self.mempool.mark_loaded();
    }

    /// Waits for the node to catch up with the chain, then loads the pool of the first peer
    /// that serves it. Returns whether one did.
    async fn load(&self) -> bool {
        loop {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            if Duration::from_millis(self.mempool.head().timestamp_ms()) + Self::CAUGHT_UP >= now {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let start = Instant::now();
        for peer in &self.peers {
            match self.load_from(peer).await {
                Ok((held, refused)) => {
                    let seconds = start.elapsed().as_secs_f64();
                    info!(peer = %peer, held, refused, seconds, "mempool loaded from a peer");
                    return true;
                }
                Err(error) => warn!(peer = %peer, error = %error, "mempool peer did not serve"),
            }
        }
        false
    }

    /// Admits the pool of `peer`. Returns how many transactions the pool holds and refused.
    async fn load_from(&self, peer: &Url) -> eyre::Result<(usize, usize)> {
        let client = RpcClient::builder().http(peer.clone());
        let (mut after, mut held, mut refused) = (None, 0, 0);
        loop {
            let request = client
                .request::<_, MempoolSnapshot>("base_mempoolSnapshot", (after, MAX_SNAPSHOT_PAGE));
            let page = tokio::time::timeout(Self::PAGE_TIMEOUT, request).await??;
            let txs = page.txs.iter().map(ValidatedTransaction::submission).collect();
            for verdict in self.mempool.submit_waiting(txs).await {
                if verdict == Verdict::Held {
                    held += 1;
                } else {
                    refused += 1;
                }
            }
            let Some(next) = page.next else { return Ok((held, refused)) };
            after = Some(next);
        }
    }
}
