//! The flag that runs the new mempool, and its start on the node.

use core::{num::NonZeroUsize, time::Duration};
use std::{collections::BTreeMap, time::Instant};

use alloy_rpc_client::RpcClient;
use base_mempool_actor::{Failure, Mempool, MempoolConfig, MempoolMode, Verdict};
use base_mempool_reth::{RethMempool, RethProvider};
use base_mempool_rpc::{MempoolPage, REQUEST_TIMEOUT, ReplicaTx};
use futures::FutureExt;
use reth_chainspec::EthChainSpec;
use reth_node_builder::BuilderContext;
use tracing::{info, warn};
use url::Url;

use crate::{NodeBounds, ReplicaApiExtensionConfig};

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

    /// Starts the new mempool on the node of `ctx`, with `workers` check workers, as this flag
    /// asks, and a [`MempoolReloader`] that reloads the pools of `replicas` through the replica
    /// RPC's `checks`. It applies the node's admission policy, as the node's own pool does: the
    /// largest transaction, the most gas one transaction may reserve, the smallest max priority
    /// fee, and the replacement price bump (`--txpool.pricebump`). The most transactions one
    /// account may have pooled is the pool's own (`max_account_txs` in
    /// [`MempoolConfig::pool`]): the node's `--txpool.max-account-slots` does not bound the
    /// transactions sent to its RPC, which its own pool takes as local. The signature policy over
    /// validity predicates is the replica RPC's alone, so the check leaves it off. An error
    /// starting it stops the node, as does a node that keeps no block in memory
    /// (`--engine.memory-block-buffer-target 0`) or whose canonical head is before Ecotone.
    pub fn start<Node>(
        self,
        ctx: &BuilderContext<Node>,
        workers: NonZeroUsize,
        replicas: Vec<Url>,
        checks: ReplicaApiExtensionConfig,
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
        config.check.min_max_priority_fee_per_gas = txpool.minimum_priority_fee.unwrap_or_default();
        config.pool.replacement_bump_percent = txpool.price_bump;
        let mempool = RethMempool::start(ctx.provider().clone(), ctx.task_executor(), config)?;
        info!(workers = %workers, "mempool started");
        let reloader = MempoolReloader {
            mempool: mempool.clone(),
            replicas,
            checks,
            cooldown: MempoolReloader::RELOAD_COOLDOWN,
        };
        ctx.task_executor().spawn_task(reloader.run());
        Ok(MempoolMode::On(mempool))
    }
}

/// Reloads the other replicas' pools into the node's starting one, then marks it reloaded, so a
/// replica that restarts holds what the other replicas hold: what users were told is held, and what
/// waits on the chain.
///
/// It asks every replica for its pool, page by page, holds each transaction to the replica RPC's
/// own checks on validity predicates, as the RPC does an insert, and admits each page as it admits
/// live traffic. Admission is idempotent, so the pool ends with the union of the replicas' pools.
/// It admits a page only once the pool's head has reached the block the replica served it at
/// (within [`REQUEST_TIMEOUT`], otherwise the replica is retried after the cooldown): a restarted
/// node imports the chain after it starts, and a check against an older state refuses what the
/// replica's state funds or allows. A replica that fails, or refuses because it is not reloaded
/// itself, is skipped. With no replica, or none that serves, the pool starts empty.
///
/// Once reloaded, it reloads every replica each time the pool asks for it
/// ([`Mempool::ask_reload`]): when the node sending transactions reports it lost some for this
/// replica. A transaction the pool holds is answered at once, so a reload checks only what the pool
/// lacks. After each reload it rests for its cooldown; asks meanwhile make one more reload after
/// it. The replicas that did not serve a reload are reloaded after the cooldown, asked or not,
/// until they serve: they may hold what the pool lacks. An ask meanwhile reloads every replica
/// instead. A reload fails, and its replica is retried, when a request fails, or when the pool took
/// no decision on a transaction of it because its head moved or its state read failed: a retry
/// checks again, at a later head, what that replica still holds then. A refusal is final, and a
/// check that panicked or a stopping pool is not retried.
#[derive(Debug)]
pub struct MempoolReloader {
    /// The node's pool.
    pub mempool: Mempool,
    /// The replica RPC URLs of the other replicas.
    pub replicas: Vec<Url>,
    /// The replica RPC's checks on validity predicates.
    pub checks: ReplicaApiExtensionConfig,
    /// The rest after a reload before the next one: [`Self::RELOAD_COOLDOWN`] on a node.
    pub cooldown: Duration,
}

impl MempoolReloader {
    /// The rest after a reload before the next one.
    pub const RELOAD_COOLDOWN: Duration = Duration::from_secs(60);

    /// How often a reload waiting for the pool's head to reach a replica's looks at it again: well
    /// under a block.
    const HEAD_POLL: Duration = Duration::from_millis(50);

    /// Transactions a reload submits at once: a batch for each of the default
    /// [`MempoolFlag::DEFAULT_WORKERS`].
    const RELOAD_CHUNK: usize = 4 * Mempool::ADMIT_BATCH;

    /// Reloads the pool and marks it reloaded, then reloads it each time the pool asks, until the
    /// node stops.
    pub async fn run(self) {
        if self.replicas.is_empty() {
            self.mempool.mark_reloaded();
            return;
        }
        let mut failed = self.reload(&self.replicas).await;
        self.mempool.mark_reloaded();
        loop {
            let replicas = if failed.is_empty() {
                self.mempool.reload_asked().await;
                info!("reloading the mempool replicas' pools");
                self.replicas.clone()
            } else {
                tokio::time::sleep(self.cooldown).await;
                // A replica that stays down must not keep an asked reload from the others.
                if self.mempool.reload_asked().now_or_never().is_some() {
                    info!("reloading the mempool replicas' pools");
                    self.replicas.clone()
                } else {
                    info!(
                        replicas = failed.len(),
                        "reloading the pools of the replicas that did not serve"
                    );
                    failed
                }
            };
            failed = self.reload(&replicas).await;
            if failed.is_empty() {
                tokio::time::sleep(self.cooldown).await;
            }
        }
    }

    /// Reloads the pool of each of `replicas` that serves it, once. Returns the replicas that did
    /// not. [`Self::run`] is the loop; this is public so a test can run one reload.
    pub async fn reload(&self, replicas: &[Url]) -> Vec<Url> {
        let mut failed = Vec::new();
        for replica in replicas {
            let start = Instant::now();
            match self.reload_from(replica).await {
                Ok((verdicts, undecided, retry)) => {
                    let seconds = start.elapsed().as_secs_f64();
                    let held = verdicts.get("held").copied().unwrap_or_default();
                    // A transaction the pool took no decision on is not refused.
                    let refused = verdicts.values().sum::<usize>() - held - undecided;
                    info!(replica = %replica, held, refused, undecided, ?verdicts, seconds, "mempool reloaded a replica's pool");
                    if retry > 0 {
                        warn!(replica = %replica, txs = retry, "mempool took no decision on reloaded transactions: reloading after the cooldown");
                        failed.push(replica.clone());
                    }
                }
                Err(error) => {
                    warn!(replica = %replica, error = %error, "mempool replica did not serve: reloading after the cooldown");
                    failed.push(replica.clone());
                }
            }
        }
        failed
    }

    /// Admits the pool of `replica`. Returns how many transactions got each kind of verdict
    /// ([`Verdict::label`]), `rpc_checks` for those the replica RPC's checks refuse, how many the
    /// pool took no decision on, and how many of those because its head moved or its state read
    /// failed, which a later reload may decide.
    async fn reload_from(
        &self,
        replica: &Url,
    ) -> eyre::Result<(BTreeMap<&'static str, usize>, usize, usize)> {
        let client = RpcClient::builder().http(replica.clone());
        let (mut after, mut verdicts) = (None, BTreeMap::new());
        let (mut undecided, mut retry) = (0, 0);
        loop {
            let request = client.request::<_, MempoolPage>("base_mempoolPage", (after,));
            let page = tokio::time::timeout(REQUEST_TIMEOUT, request).await??;
            tokio::time::timeout(REQUEST_TIMEOUT, async {
                while self.mempool.head().id().number < page.head {
                    tokio::time::sleep(Self::HEAD_POLL).await;
                }
            })
            .await
            .map_err(|_| {
                eyre::eyre!(
                    "pool head {} did not reach replica head {} within {}s",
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
            // Enough at a time to keep the default workers busy, not so many that the reload
            // crowds live submissions out of the check queue.
            for chunk in admissible.chunks(Self::RELOAD_CHUNK) {
                let txs = chunk.iter().copied().map(ReplicaTx::submission).collect();
                for verdict in self.mempool.submit(txs).await {
                    if let Verdict::Failed(failure) = verdict {
                        undecided += 1;
                        if matches!(failure, Failure::StateUnavailable | Failure::HeadMoving) {
                            retry += 1;
                        }
                    }
                    *verdicts.entry(verdict.label()).or_default() += 1;
                }
            }
            let Some(next) = page.next else { return Ok((verdicts, undecided, retry)) };
            eyre::ensure!(
                after < Some(next),
                "the replica's next page does not start past this one"
            );
            after = Some(next);
        }
    }

    /// Whether the replica RPC would pass `tx` on to the pool.
    fn admissible(&self, tx: &ReplicaTx) -> bool {
        tx.validity
            .admit(self.checks.max_validity_predicates, self.checks.validity_signature_mode)
            .is_ok()
    }
}
