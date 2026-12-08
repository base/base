//! The flag that runs the new mempool, and its start on the node.

use core::{num::NonZeroUsize, time::Duration};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use alloy_rpc_client::RpcClient;
use base_execution_txpool::{
    MAX_SNAPSHOT_PAGE, MempoolSnapshot, TransactionValidity, ValidatedTransaction,
    ValidatedTransactionExtensions,
};
use base_mempool_actor::{Mempool, MempoolConfig, MempoolMode, Verdict};
use base_mempool_reth::{RethMempool, RethProvider, RethStartError};
use reth_chainspec::EthChainSpec;
use reth_node_builder::BuilderContext;
use tracing::{error, info, warn};
use url::Url;

use crate::{BuilderApiExtensionConfig, NodeBounds};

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
    /// flag asks, and a [`MempoolLoader`] that loads the pools of `peers` through the builder
    /// RPC's `checks`. Its check applies the node's admission policy, as the node's own pool does:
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
        checks: BuilderApiExtensionConfig,
    ) -> eyre::Result<MempoolMode>
    where
        Node: NodeBounds<Provider: RethProvider>,
    {
        let txpool = &ctx.config().txpool;
        // A shadow pool journals nothing: the node's own pool does.
        let mut config = MempoolConfig {
            workers,
            journal: self == Self::On,
            ..MempoolConfig::new(ctx.chain_spec().chain_id())
        };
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
            let loader =
                MempoolLoader { mempool: mempool.clone(), peers, page: MAX_SNAPSHOT_PAGE, checks };
            ctx.task_executor().spawn_task(loader.run());
        }
        Ok(mode)
    }
}

/// Loads the peers' pools into the node's starting one, then marks it loaded, so a copy that
/// restarts holds what the other copies hold: what users were told is held, and what waits on
/// the chain.
///
/// It first waits for the node to catch up with the chain, so the transactions are checked at
/// a current head: a halted chain defers the load until blocks move. Then it asks every peer
/// for its pool, page by page, holds each transaction to the builder RPC's own checks on
/// validity predicates, as the RPC does an insert, and admits each page as it admits live
/// traffic, waiting for room in the check queue. Admission is idempotent, so the pool ends with
/// the union of the peers' pools. A peer that fails, or refuses because it is not loaded
/// itself, is skipped. With no peer, or none that serves, the pool starts empty.
///
/// Once loaded, it loads again each time the pool asks for it ([`Mempool::ask_reload`]): when
/// the node sending transactions reports it lost some for this copy, or this copy shed some
/// itself. A transaction the pool holds is answered at once, so a reload checks only what the
/// pool lacks. After each reload it rests for [`Self::RELOAD_COOLDOWN`]; asks meanwhile make one
/// more reload after it.
///
/// A loaded transaction starts its validity lifetime and flips afresh, as a resent one does.
#[derive(Debug)]
pub struct MempoolLoader {
    /// The node's pool.
    pub mempool: Mempool,
    /// The builder RPC URLs of the other copies.
    pub peers: Vec<Url>,
    /// Most transactions to ask a peer for in one page.
    pub page: NonZeroUsize,
    /// The builder RPC's checks on validity predicates.
    pub checks: BuilderApiExtensionConfig,
}

impl MempoolLoader {
    /// How recent the node's head must be for the node to have caught up with the chain.
    pub const CAUGHT_UP: Duration = Duration::from_secs(10);
    /// How long a peer may take to serve one page.
    pub const PAGE_TIMEOUT: Duration = Duration::from_secs(10);
    /// The rest after a reload before the next one.
    pub const RELOAD_COOLDOWN: Duration = Duration::from_secs(60);

    /// Loads the pool and marks it loaded, then reloads it each time the pool asks, until the
    /// node stops.
    pub async fn run(self) {
        if self.peers.is_empty() {
            self.mempool.mark_loaded();
            return;
        }
        if !self.load().await {
            warn!("no mempool peer served its pool: the mempool starts empty");
        }
        self.mempool.mark_loaded();
        loop {
            self.mempool.reload_asked().await;
            info!("reloading the mempool peers' pools");
            if !self.load().await {
                warn!("no mempool peer served its pool for a reload");
            }
            tokio::time::sleep(Self::RELOAD_COOLDOWN).await;
        }
    }

    /// Waits for the node to catch up with the chain, then loads the pool of every peer that
    /// serves it, once. Returns whether one did. [`Self::run`] is the loop; this is public so a
    /// test can run one load.
    pub async fn load(&self) -> bool {
        if !self.caught_up() {
            info!("waiting for the node to catch up with the chain before loading the mempool");
            while !self.caught_up() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        let mut served = false;
        for peer in &self.peers {
            let start = Instant::now();
            match self.load_from(peer).await {
                Ok((held, refused)) => {
                    let seconds = start.elapsed().as_secs_f64();
                    info!(peer = %peer, held, refused, seconds, "mempool loaded a peer's pool");
                    served = true;
                }
                Err(error) => warn!(peer = %peer, error = %error, "mempool peer did not serve"),
            }
        }
        served
    }

    /// Whether the node's head is recent enough to check transactions at.
    fn caught_up(&self) -> bool {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        Duration::from_millis(self.mempool.head().timestamp_ms()) + Self::CAUGHT_UP >= now
    }

    /// Admits the pool of `peer`. Returns how many transactions the pool holds and refused.
    async fn load_from(&self, peer: &Url) -> eyre::Result<(usize, usize)> {
        let client = RpcClient::builder().http(peer.clone());
        let (mut after, mut held, mut refused) = (None, 0, 0);
        loop {
            let request =
                client.request::<_, MempoolSnapshot>("base_mempoolSnapshot", (after, self.page));
            let page = tokio::time::timeout(Self::PAGE_TIMEOUT, request).await??;
            let (admissible, refusing): (Vec<_>, Vec<_>) =
                page.txs.iter().partition(|tx| self.admissible(tx));
            refused += refusing.len();
            let txs = admissible.into_iter().map(ValidatedTransaction::submission).collect();
            for verdict in self.mempool.submit_waiting(txs).await {
                if verdict == Verdict::Held {
                    held += 1;
                } else {
                    refused += 1;
                }
            }
            let Some(next) = page.next else { return Ok((held, refused)) };
            eyre::ensure!(after < Some(next), "the peer's next page does not start past this one");
            after = Some(next);
        }
    }

    /// Whether the builder RPC would pass `tx` on to the pool: at most as many validity
    /// predicates as it takes, signed as its rollout policy requires.
    fn admissible(&self, tx: &ValidatedTransaction<TransactionValidity>) -> bool {
        let validity = &tx.extensions;
        validity.validate(self.checks.max_validity_predicates).is_ok()
            && self
                .checks
                .validity_signature_mode
                .check(!validity.validity.is_empty(), validity.validity_signature.as_ref())
                .is_ok()
    }
}
