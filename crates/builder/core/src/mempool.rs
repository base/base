//! The flag that runs the new mempool, and its start on the node.

use core::{num::NonZeroUsize, time::Duration};
use std::{collections::BTreeMap, time::Instant};

use alloy_rpc_client::RpcClient;
use base_mempool_actor::{Mempool, MempoolConfig, MempoolMode};
use base_mempool_reth::{RethMempool, RethProvider};
use base_mempool_rpc::{MempoolSnapshot, REQUEST_TIMEOUT, ValidatedTransaction};
use reth_chainspec::EthChainSpec;
use reth_node_builder::BuilderContext;
use tracing::{info, warn};
use url::Url;

use crate::{BuilderApiExtensionConfig, NodeBounds};

/// How the node runs the new mempool (`--mempool.mode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum MempoolFlag {
    /// Without it.
    #[default]
    Off,
    /// Building the blocks, with the node's own pool closed.
    On,
}

impl MempoolFlag {
    /// Check workers of the new mempool unless `--mempool.workers` says otherwise: a sequencer
    /// leaves its other cores to block execution.
    pub const DEFAULT_WORKERS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

    /// Starts the new mempool on the node of `ctx`, with `workers` check workers, as this
    /// flag asks, and a [`MempoolLoader`] that loads the pools of `peers` through the builder
    /// RPC's `checks`. It applies the node's admission policy, as the node's own pool does: the
    /// largest transaction, the most gas one transaction may reserve, and the smallest tip. The
    /// most transactions one account may have pooled is the pool's own (`max_account_txs` in
    /// [`MempoolConfig::pool`]): the node's `--txpool.max-account-slots` does not bound the
    /// transactions sent to its RPC, which its own pool takes as local. The signature policy
    /// over validity predicates is the builder RPC's alone, so the check leaves it off. An error
    /// starting it stops the node, as does a node that keeps no block in memory
    /// (`--engine.memory-block-buffer-target 0`).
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
        if self == Self::Off {
            return Ok(MempoolMode::Off);
        }
        // The pool reads the chain from the blocks reth holds in memory: with none, a build on
        // the head gets no pool transaction.
        eyre::ensure!(
            ctx.config().engine.memory_block_buffer_target() > 0,
            "--mempool.mode on needs --engine.memory-block-buffer-target above 0 (unset, it is at \
             most --engine.persistence-threshold): the mempool reads the head from the blocks the \
             node holds in memory"
        );
        let txpool = &ctx.config().txpool;
        let mut config =
            MempoolConfig { workers, ..MempoolConfig::new(ctx.chain_spec().chain_id()) };
        config.check.max_tx_bytes = txpool.max_tx_input_bytes;
        config.check.max_tx_gas = txpool.max_tx_gas_limit;
        config.check.min_priority_fee = txpool.minimum_priority_fee.unwrap_or_default();
        let mempool = RethMempool::start(ctx.provider().clone(), ctx.task_executor(), config)?;
        info!(workers = %workers, "mempool started");
        let loader = MempoolLoader {
            mempool: mempool.clone(),
            peers,
            checks,
            cooldown: MempoolLoader::RELOAD_COOLDOWN,
        };
        ctx.task_executor().spawn_task(loader.run());
        Ok(MempoolMode::On(mempool))
    }
}

/// Loads the peers' pools into the node's starting one, then marks it loaded, so a copy that
/// restarts holds what the other copies hold: what users were told is held, and what waits on
/// the chain.
///
/// It asks every peer for its pool, page by page, holds each transaction to the builder RPC's
/// own checks on validity predicates, as the RPC does an insert, and admits each page as it
/// admits live traffic. Admission is idempotent, so the pool ends with the union of the peers'
/// pools. It admits a page only once the pool's head has reached the block the peer served it
/// at (within [`REQUEST_TIMEOUT`], otherwise the peer is retried after the cooldown): a restarted
/// node imports the chain after it starts, and a check against an older state refuses what the
/// peer's state funds or allows. A peer that fails, or refuses because it is not loaded itself,
/// is skipped. With no peer, or none that serves, the pool starts empty.
///
/// Once loaded, it loads every peer again each time the pool asks for it
/// ([`Mempool::ask_reload`]): when the node sending transactions reports it lost some for this
/// copy. A transaction the pool holds is answered at once, so a reload checks only what the
/// pool lacks. After each reload it rests for its cooldown; asks meanwhile make one more reload
/// after it. The peers that did not serve a load are loaded again after the cooldown, asked or
/// not, until they serve: they may hold what the pool lacks. Only a failed request counts: a
/// transaction the pool answered not now during a load, because its head moved or its state
/// read failed, is not asked for again.
#[derive(Debug)]
pub struct MempoolLoader {
    /// The node's pool.
    pub mempool: Mempool,
    /// The builder RPC URLs of the other copies.
    pub peers: Vec<Url>,
    /// The builder RPC's checks on validity predicates.
    pub checks: BuilderApiExtensionConfig,
    /// The rest after a reload before the next one: [`Self::RELOAD_COOLDOWN`] on a node.
    pub cooldown: Duration,
}

impl MempoolLoader {
    /// The rest after a reload before the next one.
    pub const RELOAD_COOLDOWN: Duration = Duration::from_secs(60);

    /// How often a load waiting for the pool's head to reach a peer's looks at it again: well
    /// under a block.
    const HEAD_POLL: Duration = Duration::from_millis(50);

    /// Loads the pool and marks it loaded, then reloads it each time the pool asks, until the
    /// node stops.
    pub async fn run(self) {
        if self.peers.is_empty() {
            self.mempool.mark_loaded();
            return;
        }
        let mut failed = self.load(&self.peers).await;
        self.mempool.mark_loaded();
        loop {
            let peers = if failed.is_empty() {
                self.mempool.reload_asked().await;
                info!("reloading the mempool peers' pools");
                self.peers.clone()
            } else {
                tokio::time::sleep(self.cooldown).await;
                info!(
                    peers = failed.len(),
                    "loading again the pools of the peers that did not serve"
                );
                failed
            };
            failed = self.load(&peers).await;
            if failed.is_empty() {
                tokio::time::sleep(self.cooldown).await;
            }
        }
    }

    /// Loads the pool of each of `peers` that serves it, once. Returns the peers that did not.
    /// [`Self::run`] is the loop; this is public so a test can run one load.
    pub async fn load(&self, peers: &[Url]) -> Vec<Url> {
        let mut failed = Vec::new();
        for peer in peers {
            let start = Instant::now();
            match self.load_from(peer).await {
                Ok(verdicts) => {
                    let seconds = start.elapsed().as_secs_f64();
                    let held = verdicts.get("held").copied().unwrap_or_default();
                    let refused = verdicts.values().sum::<usize>() - held;
                    info!(peer = %peer, held, refused, ?verdicts, seconds, "mempool loaded a peer's pool");
                }
                Err(error) => {
                    warn!(peer = %peer, error = %error, "mempool peer did not serve: loading again after the cooldown");
                    failed.push(peer.clone());
                }
            }
        }
        failed
    }

    /// Admits the pool of `peer`. Returns how many transactions got each kind of verdict
    /// ([`Verdict::label`](base_mempool_actor::Verdict::label)), `rpc_checks` for those the builder RPC's checks refuse.
    async fn load_from(&self, peer: &Url) -> eyre::Result<BTreeMap<&'static str, usize>> {
        let client = RpcClient::builder().http(peer.clone());
        let (mut after, mut verdicts) = (None, BTreeMap::new());
        loop {
            let request = client.request::<_, MempoolSnapshot>("base_mempoolSnapshot", (after,));
            let page = tokio::time::timeout(REQUEST_TIMEOUT, request).await??;
            tokio::time::timeout(REQUEST_TIMEOUT, async {
                while self.mempool.head().id().number < page.head {
                    tokio::time::sleep(Self::HEAD_POLL).await;
                }
            })
            .await
            .map_err(|_| {
                eyre::eyre!(
                    "pool head {} did not reach peer head {} within {}s",
                    self.mempool.head().id().number,
                    page.head,
                    REQUEST_TIMEOUT.as_secs(),
                )
            })?;
            let (admissible, refusing): (Vec<_>, Vec<_>) =
                page.txs.iter().partition(|tx| self.admissible(tx));
            if !refusing.is_empty() {
                *verdicts.entry("rpc_checks").or_default() += refusing.len();
            }
            let txs = admissible.into_iter().map(ValidatedTransaction::submission).collect();
            for verdict in self.mempool.submit(txs).await {
                *verdicts.entry(verdict.label()).or_default() += 1;
            }
            let Some(next) = page.next else { return Ok(verdicts) };
            eyre::ensure!(after < Some(next), "the peer's next page does not start past this one");
            after = Some(next);
        }
    }

    /// Whether the builder RPC would pass `tx` on to the pool.
    fn admissible(&self, tx: &ValidatedTransaction) -> bool {
        tx.validity
            .admit(self.checks.max_validity_predicates, self.checks.validity_signature_mode)
            .is_ok()
    }
}
