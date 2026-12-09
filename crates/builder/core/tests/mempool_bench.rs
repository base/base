//! Benchmarks the node's own transaction pool (`--mempool.mode off`) against the new mempool
//! (`--mempool.mode on`) on the same seeded workload: admission throughput and latency, block
//! builds from a full pool, both again under spam, and the memory 100k pooled transactions
//! take. Each test runs one side and reads the process's metrics and memory, so run each in its
//! own process, in an optimized build:
//!
//! ```sh
//! for t in ingest spam memory; do for side in old new; do
//!   cargo test --profile profiling -p base-builder-core --test mempool_bench -- \
//!     --ignored --exact --nocapture "${t}_${side}"
//! done; done
//! ```
//!
//! Both sides take each batch in process with the sender the ingress recovered, so neither
//! recovers a signature: the old pool through its batch add, after the decoding its RPC would
//! do, the new one through `Mempool::submit`, which decodes.

use core::time::Duration;
use std::{process::Command, sync::Arc, time::Instant};

use alloy_consensus::transaction::Recovered;
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, U256, keccak256};
use alloy_provider::Provider;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionArgs, BuilderApiExtensionConfig, BuilderConfig,
    MempoolFlag,
    test_utils::{
        ChainDriver, ChainDriverExt, ExternalTransactionPool, Ipc, LocalInstance,
        LocalInstanceBuilder, ONE_ETH, default_node_config, generate_signer_from_seed,
        validity_expiry,
    },
};
use base_common_consensus::BaseTxEnvelope;
use base_execution_txpool::BasePooledTransaction;
use base_mempool::Status;
use base_mempool_actor::{Mempool, MempoolMode, Verdict};
use base_mempool_rpc::{ValidatedTransaction, ValidityOperator, ValidityPredicate};
use common::{percentile, series, transfer};
use rand::{Rng, SeedableRng, rngs::StdRng};

mod common;

const SEED: u64 = 0xbe9c;
/// Funded senders of the ingest, each sending [`PER_SENDER`] transfers in nonce order.
const SENDERS: usize = 5_000;
/// Funded senders of the memory test: 100k transactions.
const MEMORY_SENDERS: usize = 10_000;
const PER_SENDER: u64 = 10;
/// Share of the valid transactions carrying validity predicates, which hold.
const VALIDITY_SHARE: f64 = 0.1;
/// Transactions per submitted batch.
const BATCH: usize = 256;
/// Blocks built from the pool after the ingest.
const BLOCKS: usize = 20;
/// The test genesis's block gas limit: about 1400 transfers.
const GAS_LIMIT: u64 = 30_000_000;
/// Accounts funded per block: a funding deposit uses 53k gas.
const FUND_CHUNK: usize = 500;
/// Unfunded senders of the spam.
const POOR: usize = 100;
/// The old pool's count limits, as the new pool's own, above anything here.
const OLD_POOL_MAX: usize = 200_000;
/// The old pool's size limits, in megabytes.
const OLD_POOL_MAX_MB: usize = 2_048;
const BUILD_SECONDS: &str = "reth_base_builder_native_payload_build_duration";
const EXECUTION_SECONDS: &str = "reth_base_builder_native_payload_execution_duration";

/// The pool a node builds from, as the benchmark submits to it.
enum Pool {
    /// The node's own pool: `--mempool.mode off`.
    Old(Arc<dyn ExternalTransactionPool>),
    /// The new mempool: `--mempool.mode on`.
    New(Mempool),
}

impl Pool {
    /// A node running the mempool as `flag` says, its driver and its pool.
    async fn start(flag: MempoolFlag) -> eyre::Result<(LocalInstance, ChainDriver<Ipc>, Self)> {
        let mut node = default_node_config();
        node.txpool.pending_max_count = OLD_POOL_MAX;
        node.txpool.basefee_max_count = OLD_POOL_MAX;
        node.txpool.queued_max_count = OLD_POOL_MAX;
        node.txpool.pending_max_size = OLD_POOL_MAX_MB;
        node.txpool.basefee_max_size = OLD_POOL_MAX_MB;
        node.txpool.queued_max_size = OLD_POOL_MAX_MB;
        node.txpool.max_account_slots = 64;
        // One build per block, as with one-shot building: the one at the forkchoice update.
        node.builder.interval = Duration::from_secs(60);
        let config = BuilderConfig::for_tests().with_mempool_flag(flag);
        let rpc = BuilderApiExtensionArgs::from(BuilderApiExtensionConfig::default())
            .with_mempool(Arc::clone(&config.mempool));
        let instance = LocalInstanceBuilder::new(config)
            .with_node_config(node)
            .install_ext::<BuilderApiExtension>(rpc)
            .build()
            .await?;
        let pool = match instance.builder_config().mempool.get() {
            Some(MempoolMode::On(mempool)) => Self::New(mempool.clone()),
            _ => Self::Old(instance.pool_handle()),
        };
        let driver = instance.driver().await?.with_gas_limit(GAS_LIMIT);
        Ok((instance, driver, pool))
    }

    /// Submits `batch` and answers how many of it the pool holds.
    async fn submit(&self, batch: &[ValidatedTransaction]) -> usize {
        match self {
            Self::Old(pool) => {
                let txs = batch
                    .iter()
                    .map(|tx| {
                        let envelope =
                            BaseTxEnvelope::decode_2718(&mut tx.raw.as_ref()).expect("decodes");
                        let recovered = Recovered::new_unchecked(envelope, tx.sender);
                        BasePooledTransaction::new(recovered, tx.raw.len())
                            .with_validity(tx.validity.clone())
                    })
                    .collect();
                pool.add_external_transactions(txs).await.iter().filter(|added| added.is_ok()).count()
            }
            Self::New(mempool) => {
                let txs = batch.iter().map(ValidatedTransaction::submission).collect();
                let verdicts = mempool.submit(txs).await;
                verdicts.iter().filter(|verdict| **verdict == Verdict::Held).count()
            }
        }
    }

    /// The pooled transactions ready to include, and all of them.
    fn size(&self, txs: &[ValidatedTransaction]) -> (usize, usize) {
        match self {
            Self::Old(pool) => {
                let size = pool.pool_size();
                (size.pending, size.total)
            }
            Self::New(mempool) => {
                let ready = txs
                    .iter()
                    .filter(|tx| {
                        mempool
                            .get(&keccak256(&tx.raw))
                            .is_some_and(|record| record.status == Status::Ready)
                    })
                    .count();
                (ready, mempool.len())
            }
        }
    }
}

/// The name of `flag`'s side in the results.
const fn side(flag: MempoolFlag) -> &'static str {
    match flag {
        MempoolFlag::Off => "old",
        MempoolFlag::On => "new",
    }
}

/// `count` senders of `kind`, the same on both sides.
fn signers(kind: &str, count: usize) -> Vec<PrivateKeySigner> {
    (0..count).map(|n| generate_signer_from_seed(&format!("bench/{kind}/{n}"))).collect()
}

/// `count` senders, each funded with one ether.
async fn funded(driver: &ChainDriver<Ipc>, count: usize) -> eyre::Result<Vec<PrivateKeySigner>> {
    let senders = signers("sender", count);
    for chunk in senders.chunks(FUND_CHUNK) {
        driver.fund_many(chunk.iter().map(PrivateKeySigner::address).collect(), ONE_ETH).await?;
    }
    Ok(senders)
}

/// Each sender's [`PER_SENDER`] transfers, in nonce order and interleaved across senders,
/// [`VALIDITY_SHARE`] of them waiting on their sender's balance, which holds. With `poor`
/// senders, a bad transaction follows each valid one, of four kinds in turn: signed for another
/// chain, unfunded, an underpriced replacement and a used nonce.
fn workload(
    chain_id: u64,
    head: u64,
    senders: &[PrivateKeySigner],
    poor: &[PrivateKeySigner],
) -> Vec<ValidatedTransaction> {
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut txs = Vec::new();
    // The funding deposit is sent from each account, so each starts at nonce 1.
    for nonce in 1..=PER_SENDER {
        for (n, sender) in senders.iter().enumerate() {
            let tip = rng.random_range(1..=4);
            let validity = if rng.random_bool(VALIDITY_SHARE) {
                let balance = ValidityPredicate::Balance {
                    address: sender.address(),
                    op: ValidityOperator::GreaterThanOrEqual,
                    value: U256::ONE,
                };
                vec![balance, validity_expiry(head)]
            } else {
                Vec::new()
            };
            let to = Address::from(rng.random::<[u8; 20]>());
            txs.push(transfer(sender, chain_id, nonce, tip, to, validity.clone()));
            if poor.is_empty() {
                continue;
            }
            let to = Address::from(rng.random::<[u8; 20]>());
            txs.push(match txs.len() / 2 % 4 {
                // The ingress refuses a bad signature, and both sides trust the sender it
                // recovered: the closest a builder sees is a transaction it must refuse itself.
                0 => transfer(sender, chain_id + 1, nonce, tip, to, Vec::new()),
                1 => transfer(&poor[n % poor.len()], chain_id, 0, tip, to, Vec::new()),
                2 => transfer(sender, chain_id, nonce, tip, to, validity),
                _ => transfer(sender, chain_id, 0, tip, to, Vec::new()),
            });
        }
    }
    txs
}

/// Submits `txs` in batches of [`BATCH`], one at a time: how many the pool holds, the time it
/// took and each batch's round trip, sorted.
async fn ingest(pool: &Pool, txs: &[ValidatedTransaction]) -> (usize, Duration, Vec<Duration>) {
    let mut held = 0;
    let mut batches = Vec::new();
    let started = Instant::now();
    for batch in txs.chunks(BATCH) {
        let start = Instant::now();
        held += pool.submit(batch).await;
        batches.push(start.elapsed());
    }
    let elapsed = started.elapsed();
    batches.sort();
    (held, elapsed, batches)
}

/// The sum and count of the builder's histogram `name`.
fn histogram(name: &str) -> (f64, f64) {
    let series = series(name);
    let value = |suffix| series.get(&format!("{name}_{suffix}")).copied().unwrap_or_default();
    (value("sum"), value("count"))
}

/// Ingests the workload, with spam or not, then builds [`BLOCKS`] blocks from the pool, and
/// prints what it measured.
async fn ingest_and_build(flag: MempoolFlag, spam: bool) -> eyre::Result<()> {
    let (_instance, driver, pool) = Pool::start(flag).await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let senders = funded(&driver, SENDERS).await?;
    let poor = if spam { signers("poor", POOR) } else { Vec::new() };
    let head = driver.provider().get_block_number().await?;
    let txs = workload(chain_id, head, &senders, &poor);
    let valid = senders.len() * PER_SENDER as usize;

    let (held, elapsed, batches) = ingest(&pool, &txs).await;
    let (ready, pooled) = pool.size(&txs);
    let label = format!("{}{}", if spam { "spam_" } else { "ingest_" }, side(flag));
    println!(
        "RESULT {label} ingest: sent {} (valid {valid}), held {held}, ready right after {ready}, \
         pooled {pooled}, {elapsed:?}, {:.0} tx/s sent, {:.0} valid tx/s",
        txs.len(),
        txs.len() as f64 / elapsed.as_secs_f64(),
        valid as f64 / elapsed.as_secs_f64(),
    );
    println!(
        "RESULT {label} batch of {BATCH}: p50 {:?}, p99 {:?}, max {:?}",
        percentile(&batches, 50),
        percentile(&batches, 99),
        batches.last().expect("batches"),
    );

    let (mut builds, mut executions) = (Vec::new(), Vec::new());
    let (mut included, mut gas, mut runs) = (0, 0, 0.0);
    for _ in 0..BLOCKS {
        let (build, count) = histogram(BUILD_SECONDS);
        let (execution, _) = histogram(EXECUTION_SECONDS);
        let block = driver.build_new_block().await?;
        let (build_after, count_after) = histogram(BUILD_SECONDS);
        builds.push(Duration::from_secs_f64(build_after - build));
        executions.push(Duration::from_secs_f64(histogram(EXECUTION_SECONDS).0 - execution));
        runs += count_after - count;
        // The first transaction is the L1 info deposit.
        included += block.transactions.len() - 1;
        gas += block.header.gas_used;
    }
    builds.sort();
    executions.sort();
    let (ready, pooled) = pool.size(&txs);
    println!(
        "RESULT {label} build: {BLOCKS} blocks, {runs} builds, build p50 {:?} p99 {:?} max {:?}, \
         execution p50 {:?} p99 {:?}, {} txs/block, {} gas/block, then ready {ready} pooled {pooled}",
        percentile(&builds, 50),
        percentile(&builds, 99),
        builds.last().expect("builds"),
        percentile(&executions, 50),
        percentile(&executions, 99),
        included / BLOCKS,
        gas / BLOCKS as u64,
    );
    Ok(())
}

/// This process's resident memory, in KiB.
fn rss_kib() -> u64 {
    let pid = std::process::id().to_string();
    let out = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output().expect("ps runs");
    String::from_utf8_lossy(&out.stdout).trim().parse().expect("ps prints the RSS")
}

/// Pools 100k transactions and prints how much the process's resident memory grew.
async fn memory(flag: MempoolFlag) -> eyre::Result<()> {
    let (_instance, driver, pool) = Pool::start(flag).await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let senders = funded(&driver, MEMORY_SENDERS).await?;
    let head = driver.provider().get_block_number().await?;
    // Built before the first reading, and kept until the last, so neither counts them.
    let txs = workload(chain_id, head, &senders, &[]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = rss_kib();
    let (held, elapsed, _) = ingest(&pool, &txs).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = rss_kib();
    let (ready, pooled) = pool.size(&txs);
    println!(
        "RESULT memory_{} : held {held} of {}, ready {ready}, pooled {pooled}, in {elapsed:?}; \
         RSS {before} KiB -> {after} KiB: +{} MiB, {} bytes per pooled tx",
        side(flag),
        txs.len(),
        after.saturating_sub(before) / 1024,
        after.saturating_sub(before) * 1024 / pooled.max(1) as u64,
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn ingest_old() -> eyre::Result<()> {
    ingest_and_build(MempoolFlag::Off, false).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn ingest_new() -> eyre::Result<()> {
    ingest_and_build(MempoolFlag::On, false).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn spam_old() -> eyre::Result<()> {
    ingest_and_build(MempoolFlag::Off, true).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn spam_new() -> eyre::Result<()> {
    ingest_and_build(MempoolFlag::On, true).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn memory_old() -> eyre::Result<()> {
    memory(MempoolFlag::Off).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn memory_new() -> eyre::Result<()> {
    memory(MempoolFlag::On).await
}
