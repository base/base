//! Benchmark v2: the node's own transaction pool (`--mempool.mode off`, the old side) against
//! the new mempool behind the ingress (the new side), on the transaction mix of the sampled
//! public chain, and the new mempool's multi-copy behaviour: failover, reorgs, reloads, stalls.
//!
//! Every scenario is one ignored test; run each in its own process, in an optimized build, as
//! the metrics and the memory are the process's. `BENCH2_*` variables set the run (see
//! [`Params`]), `BENCH2_SIDE` picks the side (`old` or `new`) and `BENCH2_COPIES` the number of
//! copies of the new side. Each run writes, under `BENCH2_OUT`, `<scenario>_<side>_steps.csv`
//! (one row per step), `_reasons.csv` (refusals by kind), `_blocks.csv` (one row per block),
//! `_criteria.csv` (each pass criterion, its value and threshold) and `_series.csv` (the
//! mempool and ingress metrics at the end, per copy):
//!
//! ```sh
//! BENCH2_SIDE=new BENCH2_OUT=$PWD/out cargo test --profile profiling -p base-builder-core \
//!   --test mempool_bench2 -- --ignored --exact --nocapture m1_validity_flip
//! ```
//!
//! A conductor builds every block on the leader and imports it on every follower, so the copies
//! share one chain; blocks are built back to back, each waiting `BENCH2_BLOCK_MS` for its build.
//! The calls the scenarios make go to the burner and setter contracts of [`mix`], deployed at
//! the start of every run.

use core::{
    net::Ipv4Addr,
    str::FromStr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

use alloy_consensus::TxEip7702;
use alloy_eips::{eip2718::Encodable2718, eip7702::SignedAuthorization};
use alloy_primitives::{Address, B256, Bytes, TxHash, U256};
use alloy_provider::Provider;
use alloy_rpc_client::RpcClient;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    MempoolFlag,
    test_utils::{ONE_ETH, sign_base_tx, validity_expiry},
};
use base_common_consensus::BaseTypedTransaction;
use base_mempool_check::ValiditySignatureMode;
use base_mempool_ingress::{Ingress, IngressConfig, IngressHandle, Limits};
use base_mempool_rpc::{ValidityOperator, ValidityPredicate};
use builds::{BUILD_SECONDS, EXECUTION_SECONDS, histogram, usage};
use cluster::{Chain, Setup};
use common::{percentile, series};
use load::{Generator as Runtime, Outcome, Sent, Tx, ms, send_all, submit};
use mix::{GWEI, Kind, Mix, Plan, SETTER_GAS, Shape, signers};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use url::Url;

#[path = "common/builds.rs"]
mod builds;
#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/load.rs"]
mod load;
#[path = "common/mix.rs"]
mod mix;
#[path = "common/relay.rs"]
mod relay;

const SEED: u64 = 0xbe2c;
/// The new mempool's histogram of a build's round trip, block apply included.
const MEMPOOL_BUILD_SECONDS: &str = "reth_mempool_build_seconds";
/// How often the process's memory is sampled for its peak.
const SAMPLE_EVERY: Duration = Duration::from_millis(250);
/// Validity transactions the validity budget holds by default.
const VALIDITY_BUDGET: usize = 40_000;
/// Transactions one account may have pooled: the production cap.
const ACCOUNT_CAP: usize = 16;
/// The rate in tx/s at which scenarios fill a pool before they measure.
const FILL_RATE: f64 = 2_000.0;
/// The code a refusal carries when no copy answered as the leader.
const NO_LEADER: &str = "-32002";

/// What a run does, read from `BENCH2_*` environment variables.
#[derive(Debug, Clone)]
struct Params {
    /// `old` or `new` (`BENCH2_SIDE`).
    flag: MempoolFlag,
    /// Copies of the new side (`BENCH2_COPIES`); the old side has one node.
    copies: usize,
    /// Check workers per copy (`BENCH2_WORKERS`).
    workers: usize,
    /// How long each block's build runs (`BENCH2_BLOCK_MS`).
    block: Duration,
    /// Block gas limit (`BENCH2_GAS_LIMIT`), the sampled chain's by default.
    gas_limit: u64,
    /// Funded senders of the mix (`BENCH2_SENDERS`).
    senders: usize,
    /// How long the measured part runs (`BENCH2_SECS`).
    secs: u64,
    /// Offered rate in tx/s where a scenario takes one (`BENCH2_RATE`); its own default if unset.
    rate: Option<f64>,
    /// Rates of the peak ramp, as multiples of the sampled peak (`BENCH2_MULTIPLIERS`).
    multipliers: Vec<f64>,
    /// Longest a ramp step sends (`BENCH2_STEP_SECS`).
    step_secs: u64,
    /// Transactions a scenario fills the pool with (`BENCH2_FILL`).
    fill: usize,
    /// Predicates per validity transaction (`BENCH2_PREDICATES`), at most 64.
    predicates: usize,
    /// The variant of a scenario (`BENCH2_VARIANT`).
    variant: String,
    /// Share of the mix carrying validity predicates (`BENCH2_VALIDITY_SHARE`): a parameter.
    validity_share: f64,
    /// Most requests in flight (`BENCH2_CONNECTIONS`).
    connections: usize,
    /// Worker threads of the generator's runtime (`BENCH2_GENERATOR_THREADS`).
    threads: usize,
    /// Most each node's database may grow, in gibibytes (`BENCH2_DB_GB`).
    db_gib: usize,
    /// Where the CSV files go (`BENCH2_OUT`).
    out: PathBuf,
    /// The pools' regular budget in transactions, when lowered (`BENCH2_REGULAR_CAP`).
    regular_cap: Option<usize>,
    /// The pools' validity budget in transactions, when lowered (`BENCH2_VALIDITY_CAP`).
    validity_cap: Option<usize>,
    /// Whether the conductor keeps every payload: set by the scenarios that restart a copy.
    keep_payloads: bool,
}

impl Params {
    fn from_env() -> Self {
        fn var<T: FromStr>(name: &str, default: T) -> T {
            std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
        }
        let flag = match var("BENCH2_SIDE", String::from("new")).as_str() {
            "old" => MempoolFlag::Off,
            _ => MempoolFlag::On,
        };
        let multipliers = var("BENCH2_MULTIPLIERS", String::from("1,2,3,5,8,10"));
        Self {
            flag,
            copies: if flag == MempoolFlag::Off { 1 } else { var("BENCH2_COPIES", 1) },
            workers: var("BENCH2_WORKERS", 4),
            block: Duration::from_millis(var("BENCH2_BLOCK_MS", 1_000)),
            gas_limit: var("BENCH2_GAS_LIMIT", Mix::sampled(0.0).gas_limit),
            senders: var("BENCH2_SENDERS", 20_000),
            secs: var("BENCH2_SECS", 60),
            rate: std::env::var("BENCH2_RATE").ok().and_then(|rate| rate.parse().ok()),
            multipliers: multipliers
                .split(',')
                .map(|m| m.trim().parse().expect("a number"))
                .collect(),
            step_secs: var("BENCH2_STEP_SECS", 20),
            fill: var("BENCH2_FILL", VALIDITY_BUDGET),
            predicates: var("BENCH2_PREDICATES", 64).clamp(2, 64),
            variant: var("BENCH2_VARIANT", String::new()),
            validity_share: var("BENCH2_VALIDITY_SHARE", 0.1),
            connections: var("BENCH2_CONNECTIONS", 1_024),
            threads: var("BENCH2_GENERATOR_THREADS", 4),
            db_gib: var("BENCH2_DB_GB", 4),
            out: var("BENCH2_OUT", std::env::temp_dir()),
            regular_cap: std::env::var("BENCH2_REGULAR_CAP").ok().and_then(|cap| cap.parse().ok()),
            validity_cap: std::env::var("BENCH2_VALIDITY_CAP")
                .ok()
                .and_then(|cap| cap.parse().ok()),
            keep_payloads: false,
        }
    }

    /// What tells this run's files from another run of the same scenario and side: the variant,
    /// and the workers when not the default.
    fn tag(&self) -> String {
        let mut tag = String::new();
        if !self.variant.is_empty() {
            tag = format!("_{}", self.variant.replace(',', "-"));
        }
        if self.workers != 4 {
            tag = format!("{tag}_w{}", self.workers);
        }
        tag
    }

    const fn side(&self) -> &'static str {
        match self.flag {
            MempoolFlag::Off => "old",
            MempoolFlag::On => "new",
        }
    }
}

/// What the block producer records of a block.
#[derive(Debug, Clone)]
struct BlockRow {
    /// When it was built, from the run's start.
    at: Duration,
    number: u64,
    txs: usize,
    gas: u64,
    build: Duration,
    execution: Duration,
    /// The new mempool's part of the build: the round trip of its build request.
    mempool_build: Duration,
    /// The leader's pooled transactions once it was built.
    pool: usize,
    /// Whether the leader failed to build it, so the conductor built it again without the pool.
    failed: bool,
}

/// What the generator, the block producer and the scenario share.
#[derive(Debug, Default)]
struct Shared {
    sent: Arc<Sent>,
    /// Each included transaction's time from its send to its block.
    inclusions: Mutex<HashMap<TxHash, Duration>>,
    blocks: Mutex<Vec<BlockRow>>,
    stop: AtomicBool,
    /// While set, the producer builds no block.
    pause: AtomicBool,
    /// The process's peak resident memory since the last reset, in kibibytes.
    peak_rss: AtomicU64,
}

/// What the producer puts in a block, asked before each build: transactions at its top, and
/// transactions submitted to the pool once it is built.
type Hook = Box<dyn FnMut(u64) -> (Vec<Bytes>, Vec<Tx<Kind>>) + Send>;

/// One run: the chain and its copies, the ingresses in front of them, the funded accounts,
/// the generator and the files.
struct Bench {
    name: &'static str,
    params: Params,
    setup: Setup,
    mix: Mix,
    chain: Arc<AsyncMutex<Chain>>,
    ingresses: Vec<IngressHandle>,
    /// Where the load goes, in turn: the ingresses on the new side, the node on the old one.
    clients: Vec<RpcClient>,
    chain_id: u64,
    burner: Address,
    setter: Address,
    /// Deployed the contracts, and sends the setter's writes; its next nonce.
    admin: (PrivateKeySigner, u64),
    traffic: mix::Generator,
    shared: Arc<Shared>,
    runtime: Runtime,
    started: Instant,
    producer: Option<JoinHandle<eyre::Result<()>>>,
    sampler: Option<JoinHandle<()>>,
    steps: String,
    reasons: String,
    criteria: String,
    failed: Vec<String>,
}

impl Bench {
    /// Starts the side `params` names, deploys the burner and the setter, and funds the mix's
    /// senders.
    async fn start(name: &'static str, params: Params) -> eyre::Result<Self> {
        let mix = Mix::sampled(params.validity_share);
        println!("{name} {} x{} {params:?}\nmix: {}", params.side(), params.copies, mix.source);
        let setup = Setup {
            flag: params.flag,
            workers: params.workers,
            db_gib: params.db_gib,
            regular_cap: params.regular_cap,
            validity_cap: params.validity_cap,
        };
        let (copies, gas_limit, block) = (params.copies, params.gas_limit, params.block);
        let mut chain =
            Chain::start(&setup, copies, gas_limit, block, params.keep_payloads).await?;
        let provider = chain.nodes[0].provider.clone();
        let chain_id = provider.get_chain_id().await?;
        let admin = signers("admin", 1).remove(0);
        let senders = signers("sender", params.senders);
        let mut funded: Vec<Address> = senders.iter().map(PrivateKeySigner::address).collect();
        funded.push(admin.address());
        chain.fund(&funded, ONE_ETH).await?;
        // The funding deposit used nonce 0.
        let burner = chain.deploy(&admin, 1, chain_id, mix::BURNER_CODE).await?;
        let setter = chain.deploy(&admin, 2, chain_id, mix::SETTER_CODE).await?;
        let ingresses = match params.flag {
            MempoolFlag::Off => Vec::new(),
            MempoolFlag::On => {
                let count = params.copies.min(2);
                let mut ingresses = Vec::with_capacity(count);
                for _ in 0..count {
                    ingresses.push(Ingress::start(ingress_config(&chain, chain_id)).await?);
                }
                ingresses
            }
        };
        let clients = match params.flag {
            MempoolFlag::Off => vec![RpcClient::builder().http(chain.nodes[0].url())],
            MempoolFlag::On => ingresses
                .iter()
                .map(|ingress| RpcClient::builder().http(url(ingress.local_addr().port())))
                .collect(),
        };
        let traffic = mix::Generator::new(mix.clone(), senders, burner, SEED);
        let runtime = Runtime::start(params.threads)?;
        let shared = Arc::new(Shared::default());
        let sampler = tokio::spawn(sample(Arc::clone(&shared)));
        Ok(Self {
            name,
            setup,
            mix,
            chain: Arc::new(AsyncMutex::new(chain)),
            ingresses,
            clients,
            chain_id,
            burner,
            setter,
            admin: (admin, 3),
            traffic,
            shared,
            runtime,
            started: Instant::now(),
            producer: None,
            sampler: Some(sampler),
            steps: String::new(),
            reasons: String::from("scenario,side,copies,step,kind,reason,count\n"),
            criteria: String::from("scenario,side,copies,criterion,value,threshold,pass\n"),
            failed: Vec::new(),
            params,
        })
    }

    /// Transactions per second the chain's blocks hold: the sampled chain's at its gas limit,
    /// scaled to this chain's gas limit and block interval.
    fn capacity(&self) -> f64 {
        self.mix.peak_tx_s * self.mix.interval_ms as f64 / ms(self.params.block)
            * self.params.gas_limit as f64
            / self.mix.gas_limit as f64
    }

    /// Starts building a block after another until the run ends, with `hook`'s transactions.
    fn produce(&mut self, hook: Option<Hook>) {
        let client = self.clients[0].clone();
        let task = produce(Arc::clone(&self.chain), Arc::clone(&self.shared), hook, client);
        self.producer = Some(tokio::spawn(task));
    }

    /// Whether the producer stopped on an error.
    fn producer_failed(&self) -> bool {
        self.producer.as_ref().is_some_and(JoinHandle::is_finished)
    }

    /// The chain's head number.
    async fn head(&self) -> u64 {
        self.chain.lock().await.head.header.number
    }

    /// Funds `addresses` with one ether each, pausing the producer meanwhile.
    async fn fund(&self, addresses: &[Address]) -> eyre::Result<()> {
        self.chain.lock().await.fund(addresses, ONE_ETH).await
    }

    /// `count` transactions of the mix, due in order at `rate` from now, as `kind`.
    async fn mix(&mut self, count: usize, rate: f64, kind: Kind) -> Vec<Plan> {
        let head = self.head().await;
        let per_block = (rate * self.params.block.as_secs_f64()).max(1.0) as usize;
        (0..count).map(|index| self.traffic.next((index / per_block) as u64, head, kind)).collect()
    }

    /// Sends `plans` at `rate` across the clients and measures them as step `label`: the
    /// answers, then the blocks until `settle` after the last answer.
    async fn send(
        &self,
        label: &str,
        plans: Vec<Plan>,
        rate: f64,
        settle: Duration,
    ) -> eyre::Result<Window> {
        let tips: Vec<u128> = plans.iter().map(|plan| plan.tip).collect();
        let chain_id = self.chain_id;
        let txs = tokio::task::block_in_place(|| Plan::sign_all(&plans, chain_id));
        drop(plans);
        self.send_txs(label, txs, tips, rate, settle).await
    }

    /// Sends signed `txs`, of `tips`, as [`Self::send`] does.
    async fn send_txs(
        &self,
        label: &str,
        txs: Vec<Tx<Kind>>,
        tips: Vec<u128>,
        rate: f64,
        settle: Duration,
    ) -> eyre::Result<Window> {
        let (rss, cpu) = usage();
        self.shared.peak_rss.store(rss, Ordering::Relaxed);
        let begin = self.started.elapsed();
        let clock = Instant::now();
        // Transaction `i` goes to client `i % n`, at `rate / n` each: what a load balancer does.
        let lanes = self.clients.len();
        let mut parts: Vec<Vec<Tx<Kind>>> = (0..lanes).map(|_| Vec::new()).collect();
        for (index, tx) in txs.into_iter().enumerate() {
            parts[index % lanes].push(tx);
        }
        let step = self.steps.lines().count();
        let head = Arc::clone(&self.chain.lock().await.number);
        let mut sends = Vec::new();
        for (client, part) in self.clients.iter().zip(parts) {
            let sent = Arc::clone(&self.shared.sent);
            let send = send_all(
                client.clone(),
                part,
                (rate / lanes as f64).max(1.0) as u64,
                self.params.connections,
                sent,
                step,
                Some(Arc::clone(&head)),
            );
            sends.push(self.runtime.runtime().spawn(send));
        }
        let mut answers: Vec<Vec<Outcome<Kind>>> = Vec::new();
        let mut sending = Duration::ZERO;
        for send in sends {
            let (outcomes, took) = send.await?;
            sending = sending.max(took);
            answers.push(outcomes);
        }
        // Back in the order sent, beside each one's tip.
        let mut outcomes = Vec::with_capacity(tips.len());
        let mut lanes: Vec<_> = answers.into_iter().map(Vec::into_iter).collect();
        for (index, tip) in tips.into_iter().enumerate() {
            let lane = index % lanes.len();
            outcomes.push((lanes[lane].next().expect("one answer each"), tip));
        }
        tokio::time::sleep(settle).await;
        let (rss_end, cpu_end) = usage();
        Ok(Window {
            label: label.to_owned(),
            rate,
            outcomes,
            sending,
            begin,
            end: self.started.elapsed(),
            rss_peak: self.shared.peak_rss.load(Ordering::Relaxed).max(rss_end),
            rss_end,
            cpu_pct: 100.0 * (cpu_end - cpu) / clock.elapsed().as_secs_f64(),
        })
    }

    /// Writes `window`'s row and refusals, and flushes every file, so a crash loses nothing
    /// measured so far.
    async fn record(&mut self, window: &Window) -> eyre::Result<Row> {
        let blocks = self.shared.blocks.lock().expect("unpoisoned").clone();
        let inclusions = self.shared.inclusions.lock().expect("unpoisoned").clone();
        let pools = {
            let chain = self.chain.lock().await;
            chain.nodes.iter().map(cluster::Node::pool_len).collect::<Vec<_>>()
        };
        let row = window.row(&blocks, &inclusions, &pools, self.params.block);
        if self.steps.is_empty() {
            writeln!(self.steps, "scenario,side,copies,{}", row.header())?;
        }
        let prefix = format!("{},{},{}", self.name, self.params.side(), self.params.copies);
        writeln!(self.steps, "{prefix},{}", row.values())?;
        println!("{} {}", window.label, row.pretty());
        for ((kind, why), count) in window.reasons() {
            writeln!(self.reasons, "{prefix},{},{kind:?},{why},{count}", window.label)?;
        }
        self.flush()?;
        Ok(row)
    }

    /// Records criterion `name`: its `value`, the `threshold` it is held to, and whether it
    /// passes. A failed criterion fails the run once it ends.
    fn criterion(&mut self, name: &str, value: f64, threshold: &str, pass: bool) {
        let side = self.params.side();
        let line = format!(
            "{},{side},{},{name},{value:.3},{threshold},{pass}",
            self.name, self.params.copies
        );
        println!("CRITERION {line}");
        self.criteria.push_str(&line);
        self.criteria.push('\n');
        if !pass {
            self.failed.push(name.to_owned());
        }
    }

    fn csv(&self, kind: &str) -> PathBuf {
        let params = &self.params;
        let name = format!(
            "{}{}_{}_x{}_{kind}.csv",
            self.name,
            params.tag(),
            params.side(),
            params.copies
        );
        params.out.join(name)
    }

    fn flush(&self) -> eyre::Result<()> {
        std::fs::write(self.csv("steps"), &self.steps)?;
        std::fs::write(self.csv("reasons"), &self.reasons)?;
        std::fs::write(self.csv("criteria"), &self.criteria)?;
        let mut blocks =
            String::from("t_s,number,txs,gas,build_ms,exec_ms,mempool_build_ms,pool\n");
        for block in self.shared.blocks.lock().expect("unpoisoned").iter() {
            writeln!(
                blocks,
                "{:.2},{},{},{},{:.2},{:.2},{:.2},{},{}",
                block.at.as_secs_f64(),
                block.number,
                block.txs,
                block.gas,
                ms(block.build),
                ms(block.execution),
                ms(block.mempool_build),
                block.pool,
                block.failed,
            )?;
        }
        std::fs::write(self.csv("blocks"), blocks)?;
        Ok(())
    }

    /// Stops the run, writes the per-copy table and every file, and fails if a criterion did.
    async fn finish(mut self) -> eyre::Result<()> {
        let failed =
            self.shared.blocks.lock().expect("unpoisoned").iter().filter(|row| row.failed).count();
        self.criterion("failed_builds", failed as f64, "== 0", failed == 0);
        self.shared.stop.store(true, Ordering::Relaxed);
        let produced = match self.producer.take() {
            Some(producer) => producer.await?,
            None => Ok(()),
        };
        if let Some(sampler) = self.sampler.take() {
            sampler.await?;
        }
        let mut table = String::from("series,value\n");
        for (name, value) in series("") {
            if name.contains("mempool_") || name.contains("ingress_") {
                writeln!(table, "\"{}\",{value}", name.replace('"', "'"))?;
            }
        }
        {
            let chain = self.chain.lock().await;
            for (index, node) in chain.nodes.iter().enumerate() {
                let audit = node.mempool.as_ref().and_then(|mempool| mempool.audit());
                let line = format!(
                    "copy{index}{},pool={},loaded={},audit={:?}",
                    if index == chain.leader { "*" } else { "" },
                    node.pool_len(),
                    node.mempool.as_ref().is_some_and(|mempool| mempool.is_loaded()),
                    audit.map(|audit| audit.is_ok()),
                );
                println!("{line}");
                writeln!(table, "\"{line}\",0")?;
            }
            println!("duplicated: {}", chain.duplicated);
        }
        std::fs::write(self.csv("series"), table)?;
        self.flush()?;
        for ingress in self.ingresses.drain(..) {
            ingress.stop().await;
        }
        produced?;
        eyre::ensure!(self.failed.is_empty(), "failed criteria: {:?}", self.failed);
        Ok(())
    }
}

fn url(port: u16) -> Url {
    format!("http://127.0.0.1:{port}").parse().expect("a valid URL")
}

/// An ingress in front of every copy of `chain`, through their relays.
fn ingress_config(chain: &Chain, chain_id: u64) -> IngressConfig {
    IngressConfig {
        chain_id,
        listen: (Ipv4Addr::LOCALHOST, 0).into(),
        sequencers: chain.nodes.iter().map(|node| node.relay.url.clone()).collect(),
        observers: vec![],
        signature_mode: ValiditySignatureMode::Off,
        limits: Limits::DEFAULT,
    }
}

/// Builds a block after another until stopped, recording each, with `hook`'s transactions.
async fn produce(
    chain: Arc<AsyncMutex<Chain>>,
    shared: Arc<Shared>,
    mut hook: Option<Hook>,
    client: RpcClient,
) -> eyre::Result<()> {
    let started = Instant::now();
    while !shared.stop.load(Ordering::Relaxed) {
        if shared.pause.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        let mut chain = chain.lock().await;
        let next = chain.head.header.number + 1;
        let (top, pool) = hook.as_mut().map_or_else(Default::default, |hook| hook(next));
        let (build, _) = histogram(BUILD_SECONDS);
        let (execution, _) = histogram(EXECUTION_SECONDS);
        let (mempool_build, _) = histogram(MEMPOOL_BUILD_SECONDS);
        let (block, failed) = match chain.build(top.clone()).await {
            Ok(block) => (block, false),
            Err(error) => {
                println!("block {next}: the build failed, building it without the pool: {error}");
                let head = chain.head.clone();
                (chain.build_on(&head, top, true).await?, true)
            }
        };
        let pool_len = chain.nodes[chain.leader].pool_len();
        drop(chain);
        let built = Instant::now();
        let mut included = Vec::new();
        for hash in block.transactions.hashes() {
            if let Some((_, (_, sent))) = shared.sent.remove(&hash) {
                included.push((hash, built.saturating_duration_since(sent)));
            }
        }
        shared.inclusions.lock().expect("unpoisoned").extend(included);
        let since = |name: &str, before: f64| {
            Duration::from_secs_f64((histogram(name).0 - before).max(0.0))
        };
        let row = BlockRow {
            at: built - started,
            number: block.header.number,
            // Leaves out the L1 info deposit.
            txs: block.transactions.len() - 1,
            gas: block.header.gas_used,
            build: since(BUILD_SECONDS, build),
            execution: since(EXECUTION_SECONDS, execution),
            mempool_build: since(MEMPOOL_BUILD_SECONDS, mempool_build),
            pool: pool_len,
            failed,
        };
        shared.blocks.lock().expect("unpoisoned").push(row);
        for tx in pool {
            if let Err(why) = submit(&client, &tx).await {
                println!("a hook's transaction was refused: {why}");
            }
        }
    }
    Ok(())
}

/// Samples the process's resident memory into its peak until stopped.
async fn sample(shared: Arc<Shared>) {
    while !shared.stop.load(Ordering::Relaxed) {
        shared.peak_rss.fetch_max(usage().0, Ordering::Relaxed);
        tokio::time::sleep(SAMPLE_EVERY).await;
    }
}

/// The answers to one step's transactions, with their tips, and what the process did meanwhile.
#[derive(Debug)]
struct Window {
    label: String,
    rate: f64,
    outcomes: Vec<(Outcome<Kind>, u128)>,
    sending: Duration,
    /// When the step started and ended, from the run's start.
    begin: Duration,
    end: Duration,
    rss_peak: u64,
    rss_end: u64,
    cpu_pct: f64,
}

/// One CSV row: named columns.
#[derive(Debug, Default)]
struct Row(Vec<(&'static str, String)>);

impl Row {
    fn push(&mut self, name: &'static str, value: impl ToString) {
        self.0.push((name, value.to_string()));
    }

    fn get(&self, name: &str) -> f64 {
        self.0
            .iter()
            .find(|(column, _)| *column == name)
            .and_then(|(_, value)| value.parse().ok())
            .unwrap_or_default()
    }

    fn header(&self) -> String {
        self.0.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(",")
    }

    fn values(&self) -> String {
        self.0.iter().map(|(_, value)| value.as_str()).collect::<Vec<_>>().join(",")
    }

    fn pretty(&self) -> String {
        self.0.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join(" ")
    }
}

impl Window {
    fn held(&self, kind: impl Fn(Kind) -> bool) -> usize {
        self.outcomes
            .iter()
            .filter(|(outcome, _)| kind(outcome.kind) && outcome.refusal.is_none())
            .count()
    }

    fn count(&self, kind: impl Fn(Kind) -> bool) -> usize {
        self.outcomes.iter().filter(|(outcome, _)| kind(outcome.kind)).count()
    }

    /// Answer latencies of `kind`, sorted.
    fn latencies(&self, kind: impl Fn(Kind) -> bool) -> Vec<Duration> {
        let mut latencies: Vec<_> = self
            .outcomes
            .iter()
            .filter(|(outcome, _)| kind(outcome.kind))
            .map(|(outcome, _)| outcome.latency)
            .collect();
        latencies.sort();
        latencies
    }

    /// Inclusion latencies of `kind`, sorted.
    fn inclusions(
        &self,
        inclusions: &HashMap<TxHash, Duration>,
        kind: impl Fn(Kind) -> bool,
    ) -> Vec<Duration> {
        let mut latencies: Vec<_> = self
            .outcomes
            .iter()
            .filter(|(outcome, _)| kind(outcome.kind))
            .filter_map(|(outcome, _)| inclusions.get(&outcome.hash).copied())
            .collect();
        latencies.sort();
        latencies
    }

    /// Refusals by kind and reason, and held transactions that should not have been.
    fn reasons(&self) -> BTreeMap<(Kind, String), usize> {
        let mut reasons = BTreeMap::new();
        for (outcome, _) in &self.outcomes {
            let why = match &outcome.refusal {
                Some(why) => why.clone(),
                None if outcome.kind.valid() => continue,
                None => "held".into(),
            };
            *reasons.entry((outcome.kind, why)).or_default() += 1;
        }
        reasons
    }

    /// Refusals of `kind` because no copy answered as the leader.
    fn no_leader(&self, kind: impl Fn(Kind) -> bool) -> usize {
        self.outcomes
            .iter()
            .filter(|(outcome, _)| kind(outcome.kind))
            .filter(|(outcome, _)| {
                outcome.refusal.as_deref().is_some_and(|why| why.starts_with(NO_LEADER))
            })
            .count()
    }

    /// The common metrics of the step.
    fn row(
        &self,
        blocks: &[BlockRow],
        inclusions: &HashMap<TxHash, Duration>,
        pools: &[usize],
        block: Duration,
    ) -> Row {
        let blocks: Vec<&BlockRow> =
            blocks.iter().filter(|row| row.at >= self.begin && row.at <= self.end).collect();
        let count = blocks.len().max(1);
        let sorted = |pick: fn(&BlockRow) -> Duration| {
            let mut values: Vec<Duration> = blocks.iter().map(|row| pick(row)).collect();
            values.sort();
            values
        };
        let (builds, executions, mempool_builds) =
            (sorted(|row| row.build), sorted(|row| row.execution), sorted(|row| row.mempool_build));
        let valid = |kind: Kind| kind.valid();
        let honest = |kind: Kind| kind == Kind::Honest;
        let latencies = self.latencies(|_| true);
        let honest_latencies = self.latencies(honest);
        let included = self.inclusions(inclusions, valid);
        let honest_included = self.inclusions(inclusions, honest);
        let seconds = self.sending.as_secs_f64().max(1e-3);
        let span = (self.end - self.begin).as_secs_f64().max(1e-3);
        let mut row = Row::default();
        row.push("step", &self.label);
        row.push("target_tx_s", format!("{:.0}", self.rate));
        row.push("sent", self.outcomes.len());
        row.push("valid", self.count(valid));
        row.push("send_s", format!("{seconds:.2}"));
        row.push("accepted_tx_s", format!("{:.0}", self.held(|_| true) as f64 / seconds));
        row.push(
            "held_valid_pct",
            format!("{:.2}", 100.0 * self.held(valid) as f64 / self.count(valid).max(1) as f64),
        );
        let mut lags: Vec<Duration> =
            self.outcomes.iter().map(|(outcome, _)| outcome.lag).collect();
        lags.sort();
        row.push("lag_p99_ms", format!("{:.2}", ms(percentile(&lags, 99.0))));
        row.push("lat_p50_ms", format!("{:.2}", ms(percentile(&latencies, 50.0))));
        row.push("lat_p99_ms", format!("{:.2}", ms(percentile(&latencies, 99.0))));
        row.push("lat_p999_ms", format!("{:.2}", ms(percentile(&latencies, 99.9))));
        row.push("honest_lat_p99_ms", format!("{:.2}", ms(percentile(&honest_latencies, 99.0))));
        row.push("refused", self.outcomes.len() - self.held(|_| true));
        row.push("no_leader", self.no_leader(|_| true));
        row.push("errors", self.outcomes.iter().filter(|(outcome, _)| outcome.lost()).count());
        row.push("included", included.len());
        row.push(
            "included_tx_s",
            format!("{:.0}", blocks.iter().map(|row| row.txs).sum::<usize>() as f64 / span),
        );
        row.push("incl_p50_ms", format!("{:.0}", ms(percentile(&included, 50.0))));
        row.push("incl_p99_ms", format!("{:.0}", ms(percentile(&included, 99.0))));
        row.push("honest_incl_p99_ms", format!("{:.0}", ms(percentile(&honest_included, 99.0))));
        row.push("blocks", blocks.len());
        row.push("failed_builds", blocks.iter().filter(|row| row.failed).count());
        row.push("txs_per_block", blocks.iter().map(|row| row.txs).sum::<usize>() / count);
        row.push("gas_per_block", blocks.iter().map(|row| row.gas).sum::<u64>() / count as u64);
        row.push("build_p50_ms", format!("{:.1}", ms(percentile(&builds, 50.0))));
        row.push("build_p99_ms", format!("{:.1}", ms(percentile(&builds, 99.0))));
        row.push("exec_p50_ms", format!("{:.1}", ms(percentile(&executions, 50.0))));
        row.push("mempool_build_p99_ms", format!("{:.1}", ms(percentile(&mempool_builds, 99.0))));
        row.push("block_ms", ms(block));
        row.push("pool_max", blocks.iter().map(|row| row.pool).max().unwrap_or_default());
        row.push("pool_end", pools.iter().map(ToString::to_string).collect::<Vec<_>>().join("/"));
        row.push("rss_peak_mb", self.rss_peak / 1024);
        row.push("rss_end_mb", self.rss_end / 1024);
        row.push("cpu_pct", format!("{:.0}", self.cpu_pct));
        row
    }
}

/// A storage predicate on the setter's `slot`: `== value`.
fn slot_is(setter: Address, slot: u64, value: u64) -> ValidityPredicate {
    ValidityPredicate::Storage {
        address: setter,
        slot: U256::from(slot),
        mask: U256::MAX,
        op: ValidityOperator::Equal,
        value: U256::from(value),
    }
}

/// `count` validity transactions from `senders`, [`ACCOUNT_CAP`] each in nonce order, tipping
/// `tip` gwei, each with `predicates` and the expiry after `head`.
fn validity_fill(
    senders: &[PrivateKeySigner],
    count: usize,
    head: u64,
    tip: u128,
    predicates: impl Fn(usize) -> Vec<ValidityPredicate>,
) -> Vec<Plan> {
    (0..count)
        .map(|index| {
            let nonce = 1 + (index % ACCOUNT_CAP) as u64;
            let mut plan = Plan::transfer(&senders[index / ACCOUNT_CAP], nonce, tip, Kind::Filler);
            plan.validity = predicates(index);
            plan.validity.push(validity_expiry(head));
            plan
        })
        .collect()
}

/// M1, O1, M2/M3 (`BENCH2_VARIANT`): the validity budget full of transactions whose predicates
/// one write per block decides, and honest traffic ranked below them.
/// - `m1` (default): each has `X == 0` on the setter's slot, Ready at every head; a write at the
///   top of each block sets X to 1, falsifying them all, and one at the bottom (the lowest fee)
///   sets it back to 0, restoring them.
/// - `o1`: each has `X == 0` and `X == 1`, never both, and the slot is toggled every block.
/// - `flip`: each waits for X to hold its own value, which never comes, and the slot is toggled
///   every block: one write flips every waiter on one key.
///
/// Every predicate list is padded to `BENCH2_PREDICATES` with predicates that always hold.
/// Pass: the fill stays pooled (else the run measures nothing). The old-vs-new comparison of
/// build time and honest inclusion is the results table's.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn m1_validity_flip() -> eyre::Result<()> {
    let mut params = Params::from_env();
    params.senders = params.senders.min(5_000);
    let variant = if params.variant.is_empty() { "m1".to_owned() } else { params.variant.clone() };
    let mut bench = Bench::start("m1_validity_flip", params).await?;
    let fill = bench.params.fill;
    let fillers = signers("filler", fill.div_ceil(ACCOUNT_CAP));
    bench.fund(&fillers.iter().map(PrivateKeySigner::address).collect::<Vec<_>>()).await?;
    let restorer = signers("restorer", 1).remove(0);
    bench.fund(&[restorer.address()]).await?;

    // The writes each block makes.
    let setter = bench.setter;
    let (chain_id, mut admin, mut restored) = (bench.chain_id, bench.admin.clone(), 1);
    let write = move |signer: &PrivateKeySigner, nonce: u64, value: u64, tip: u128| {
        let input = Bytes::from(B256::from(U256::from(value)).to_vec());
        let plan = Plan::call(signer, nonce, setter, input, SETTER_GAS, 0, Kind::Setter);
        Plan { tip, max_fee: 100 * GWEI + tip, ..plan }.sign(chain_id)
    };
    let top_only = variant != "m1";
    let hook: Hook = Box::new(move |number| {
        let value = if top_only { number % 2 } else { 1 };
        let top = write(&admin.0, admin.1, value, 0).raw;
        admin.1 += 1;
        if top_only {
            return (vec![top], vec![]);
        }
        // One wei of tip: below every other transaction, so it lands last.
        let bottom = write(&restorer, restored, 0, 1);
        restored += 1;
        (vec![top], vec![bottom])
    });
    bench.produce(Some(hook));

    let pad = bench.params.predicates - 1;
    let predicates = move |index: usize| -> Vec<ValidityPredicate> {
        let mut list = match variant.as_str() {
            "o1" => vec![slot_is(setter, 0, 0), slot_is(setter, 0, 1)],
            "flip" => vec![slot_is(setter, 0, index as u64 + 2)],
            _ => vec![slot_is(setter, 0, 0)],
        };
        // Slots the setter never writes hold zero.
        let mut slot = 1;
        while list.len() < pad {
            list.push(slot_is(setter, slot, 0));
            slot += 1;
        }
        list
    };
    let head = bench.head().await;
    let plans = validity_fill(&fillers, fill, head, 20, predicates);
    let window = bench.send("fill", plans, FILL_RATE, Duration::from_secs(2)).await?;
    bench.record(&window).await?;
    let pooled_after_fill = bench.chain.lock().await.nodes[0].pool_len();

    // Honest traffic until the fill nears its expiry.
    let rate = bench.params.rate.unwrap_or(100.0);
    // The fill expires 30 blocks after it was planned: the honest traffic ends before.
    let left = Duration::from_secs(bench.params.secs.min(15));
    let plans = bench.mix((rate * left.as_secs_f64()) as usize, rate, Kind::Honest).await;
    let window = bench.send("honest", plans, rate, Duration::from_secs(3)).await?;
    let row = bench.record(&window).await?;
    let pooled = bench.chain.lock().await.nodes[0].pool_len();
    bench.criterion(
        "fill_pooled",
        pooled_after_fill as f64,
        &format!(">= {}", fill * 9 / 10),
        pooled_after_fill >= fill * 9 / 10,
    );
    bench.criterion(
        "fill_still_pooled",
        pooled as f64,
        &format!(">= {}", fill * 9 / 10),
        pooled >= fill * 9 / 10,
    );
    bench.criterion(
        "honest_included_pct",
        100.0 * row.get("included") / row.get("valid").max(1.0),
        "report",
        true,
    );
    bench.criterion("build_p99_ms", row.get("build_p99_ms"), "report: new <= old", true);
    bench.finish().await
}

/// S1: admission at rising rates, bursts under the pool's caps with the pool drained between
/// steps, so blocks do not limit it. Stops at the first saturated step. Pass at 3x the sampled
/// peak: answer p99 under one block, no `no_leader`, 99% of the valid held. Unless set, steps
/// last 5 s and blocks hold 200M gas, so the pool drains between steps within a minute.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s1_peak_admission() -> eyre::Result<()> {
    let mut params = Params::from_env();
    if std::env::var("BENCH2_GAS_LIMIT").is_err() {
        params.gas_limit = 200_000_000;
    }
    if std::env::var("BENCH2_STEP_SECS").is_err() {
        params.step_secs = 5;
    }
    let mut bench = Bench::start("s1_peak_admission", params).await?;
    bench.produce(None);
    let peak = bench.mix.peak_tx_s;
    let mut saturation = None;
    for multiplier in bench.params.multipliers.clone() {
        let rate = peak * multiplier;
        let count = ((rate * bench.params.step_secs as f64) as usize).min(80_000);
        let plans = bench.mix(count, rate, Kind::Valid).await;
        let window = bench.send(&format!("{multiplier}x"), plans, rate, Duration::ZERO).await?;
        drain(&bench, Duration::from_secs(90)).await;
        let row = bench.record(&window).await?;
        let block_ms = ms(bench.params.block);
        let saturated = row.get("held_valid_pct") < 99.0 || row.get("lat_p99_ms") > block_ms;
        if (multiplier - 3.0).abs() < f64::EPSILON {
            bench.criterion(
                "3x_lat_p99_ms",
                row.get("lat_p99_ms"),
                &format!("< {block_ms}"),
                row.get("lat_p99_ms") < block_ms,
            );
            bench.criterion(
                "3x_no_leader",
                row.get("no_leader"),
                "== 0",
                row.get("no_leader") == 0.0,
            );
            bench.criterion(
                "3x_held_valid_pct",
                row.get("held_valid_pct"),
                ">= 99",
                row.get("held_valid_pct") >= 99.0,
            );
        }
        if saturated && saturation.is_none() {
            saturation = Some(multiplier);
        }
        if saturated || bench.producer_failed() {
            break;
        }
    }
    bench.criterion("saturation_multiplier", saturation.unwrap_or(f64::INFINITY), "report", true);
    bench.finish().await
}

/// Waits until the leader's pool holds at most 2,000 transactions, stops shrinking for 5 s, or
/// `timeout` passes.
async fn drain(bench: &Bench, timeout: Duration) {
    let started = Instant::now();
    let (mut least, mut shrunk) = (usize::MAX, Instant::now());
    loop {
        let len = {
            let chain = bench.chain.lock().await;
            chain.nodes[chain.leader].pool_len()
        };
        if len < least {
            (least, shrunk) = (len, Instant::now());
        }
        if len <= 2_000 || shrunk.elapsed() > Duration::from_secs(5) || started.elapsed() > timeout
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// S2: the mix at 1.2x what the blocks hold for `BENCH2_SECS` (default 1,200), in one-minute
/// steps. Pass: RSS grows under 1 MiB/min over the last 10 minutes, build p99 under half a
/// block, and on the new side the pool drops lower tips than it includes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s2_sustained() -> eyre::Result<()> {
    let mut params = Params::from_env();
    if std::env::var("BENCH2_SECS").is_err() {
        params.secs = 1_200;
    }
    let mut bench = Bench::start("s2_sustained", params).await?;
    bench.produce(None);
    let rate = bench.params.rate.unwrap_or_else(|| 1.2 * bench.capacity());
    let minutes = bench.params.secs.div_ceil(60);
    let mut rss = Vec::new();
    let mut builds = Vec::new();
    let (mut included_tips, mut dropped_tips) = (Vec::new(), Vec::new());
    for minute in 0..minutes {
        let plans = bench.mix((rate * 60.0) as usize, rate, Kind::Valid).await;
        let window = bench.send(&format!("min{minute}"), plans, rate, Duration::ZERO).await?;
        let row = bench.record(&window).await?;
        rss.push(row.get("rss_end_mb"));
        builds.push(row.get("build_p99_ms"));
        // Held, then neither included nor pooled: dropped by the pool.
        let chain = bench.chain.lock().await;
        let inclusions = bench.shared.inclusions.lock().expect("unpoisoned");
        for (outcome, tip) in &window.outcomes {
            if outcome.refusal.is_some() {
                continue;
            }
            if inclusions.contains_key(&outcome.hash) {
                included_tips.push(*tip);
            } else if chain.nodes[chain.leader].mempool.is_some()
                && !chain.nodes[chain.leader].holds(&outcome.hash)
            {
                dropped_tips.push(*tip);
            }
        }
        drop((chain, inclusions));
        if bench.producer_failed() {
            break;
        }
    }
    let last = rss.len().saturating_sub(10);
    let slope = (rss.last().copied().unwrap_or_default()
        - rss[last.min(rss.len().saturating_sub(1))])
        / (rss.len() - last).max(1) as f64;
    bench.criterion(
        "rss_slope_mb_per_min",
        slope,
        "< 1",
        slope < 1.0 || bench.params.flag == MempoolFlag::Off,
    );
    let worst = builds.iter().copied().fold(0.0, f64::max);
    let half = ms(bench.params.block) / 2.0;
    bench.criterion("build_p99_ms_worst_minute", worst, &format!("< {half}"), worst < half);
    included_tips.sort_unstable();
    dropped_tips.sort_unstable();
    let median =
        |tips: &[u128]| tips.get(tips.len() / 2).copied().unwrap_or_default() as f64 / GWEI as f64;
    bench.criterion("dropped", dropped_tips.len() as f64, "report", true);
    bench.criterion(
        "dropped_tip_median_gwei",
        median(&dropped_tips),
        &format!("<= {:.2} (included median)", median(&included_tips)),
        dropped_tips.is_empty() || median(&dropped_tips) <= median(&included_tips),
    );
    bench.finish().await
}

/// S3: spam, 90% bad transactions in equal parts of [`Kind::SPAM`] and 10% honest ones, then
/// each kind alone for its cost. Pass: honest answer p99 under one block, honest inclusion p99
/// under two, both within 20% of the honest traffic alone, and build p99 within 20%.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s3_spam() -> eyre::Result<()> {
    let mut bench = Bench::start("s3_spam", Params::from_env()).await?;
    bench.produce(None);
    let rate = bench.params.rate.unwrap_or(3.0 * bench.mix.peak_tx_s);
    let secs = bench.params.step_secs as f64;
    let settle = bench.params.block * 3;

    let honest_rate = rate / 10.0;
    let plans = bench.mix((honest_rate * secs) as usize, honest_rate, Kind::Honest).await;
    let alone = bench.send("honest_alone", plans, honest_rate, settle).await?;
    let alone = bench.record(&alone).await?;

    let head = bench.head().await;
    let mut plans = Vec::new();
    for index in 0..(rate * secs) as usize {
        let per_block = (rate * bench.params.block.as_secs_f64()) as usize;
        let slot = (index / per_block.max(1)) as u64;
        plans.push(if index % 10 == 0 {
            bench.traffic.next(slot, head, Kind::Honest)
        } else {
            bench.traffic.spam(Kind::SPAM[index % Kind::SPAM.len()], slot, head)
        });
    }
    let spam = bench.send("spam", plans, rate, settle).await?;
    let spam = bench.record(&spam).await?;
    let block_ms = ms(bench.params.block);
    bench.criterion(
        "honest_lat_p99_ms",
        spam.get("honest_lat_p99_ms"),
        &format!("< {block_ms}"),
        spam.get("honest_lat_p99_ms") < block_ms,
    );
    bench.criterion(
        "honest_incl_p99_ms",
        spam.get("honest_incl_p99_ms"),
        &format!("<= {}", 2.0 * block_ms),
        spam.get("honest_incl_p99_ms") <= 2.0 * block_ms,
    );
    for column in ["honest_lat_p99_ms", "honest_incl_p99_ms", "build_p99_ms"] {
        let (with, without) = (spam.get(column), alone.get(column));
        bench.criterion(
            &format!("{column}_vs_alone"),
            with,
            &format!("<= {:.1}", 1.2 * without + 1.0),
            with <= 1.2 * without + 1.0,
        );
    }

    for kind in Kind::SPAM {
        let head = bench.head().await;
        let plans =
            (0..(0.9 * rate * secs) as usize).map(|_| bench.traffic.spam(kind, 0, head)).collect();
        let window = bench.send(&format!("{kind:?}"), plans, 0.9 * rate, Duration::ZERO).await?;
        let row = bench.record(&window).await?;
        // CPU percent is CPU seconds per 100 s: the cost of one transaction.
        let micros = row.get("cpu_pct") / 100.0 * window.sending.as_secs_f64()
            / row.get("sent").max(1.0)
            * 1e6;
        bench.criterion(&format!("{kind:?}_cpu_us_per_tx"), micros, "report", true);
    }
    bench.finish().await
}

/// S4: a recheck storm. 2,000 accounts with 16 pending transfers each, then one block of
/// EIP-7702 transactions (15 authorizations each) that delegates all 2,000, with honest traffic
/// meanwhile; then transactions of 128 kibibytes with 15 authorizations. Pass: the delegated
/// accounts' transactions stay pooled, honest submissions are held, no `no_leader`, no alert.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s4_recheck_storm() -> eyre::Result<()> {
    let mut params = Params::from_env();
    params.senders = params.senders.min(5_000);
    let mut bench = Bench::start("s4_recheck_storm", params).await?;
    let accounts = signers("storm", 2_000);
    let delegators = signers("delegator", accounts.len().div_ceil(15));
    let addresses: Vec<Address> =
        accounts.iter().chain(&delegators).map(PrivateKeySigner::address).collect();
    bench.fund(&addresses).await?;

    // The pending transfers, with no block built: each account's nonce stays 1.
    bench.shared.pause.store(true, Ordering::Relaxed);
    bench.produce(None);
    let plans: Vec<Plan> = accounts
        .iter()
        .flat_map(|account| {
            (1..=ACCOUNT_CAP as u64)
                .map(move |nonce| Plan::transfer(account, nonce, 1, Kind::Filler))
        })
        .collect();
    let window = bench.send("fill", plans, FILL_RATE, Duration::from_secs(1)).await?;
    bench.record(&window).await?;
    let before = bench.chain.lock().await.nodes[0].pool_len();
    let alerts = metric("mempool_alerts");
    let ready = histogram("reth_mempool_ready_latency");

    // The delegation block: the authorities' nonce is 1, and stays so in the block.
    let delegations: Vec<Bytes> = delegators
        .iter()
        .zip(accounts.chunks(15))
        .map(|(delegator, authorities)| {
            let list = authorities
                .iter()
                .map(|authority| mix::authorize(authority, bench.chain_id, bench.burner, 1))
                .collect();
            delegate(delegator, bench.chain_id, bench.burner, list)
        })
        .collect();
    {
        let mut chain = bench.chain.lock().await;
        let head = chain.head.clone();
        chain.build_on(&head, delegations, true).await?;
    }
    bench.shared.pause.store(false, Ordering::Relaxed);
    let rate = bench.params.rate.unwrap_or(100.0);
    let plans = bench.mix((rate * 10.0) as usize, rate, Kind::Honest).await;
    let storm = bench.send("storm", plans, rate, bench.params.block * 2).await?;
    let row = bench.record(&storm).await?;
    let ready_after = histogram("reth_mempool_ready_latency");
    let ready_mean = (ready_after.0 - ready.0) / (ready_after.1 - ready.1).max(1.0);
    let block_s = bench.params.block.as_secs_f64();
    bench.criterion("pool_before", before as f64, "report", true);
    bench.criterion(
        "ready_latency_mean_s",
        ready_mean,
        &format!("< {block_s}"),
        ready_mean < block_s || bench.params.flag == MempoolFlag::Off,
    );
    bench.criterion(
        "storm_held_valid_pct",
        row.get("held_valid_pct"),
        ">= 99",
        row.get("held_valid_pct") >= 99.0,
    );
    bench.criterion("storm_no_leader", row.get("no_leader"), "== 0", row.get("no_leader") == 0.0);
    let alerts = metric("mempool_alerts") - alerts;
    bench.criterion("alerts", alerts, "== 0", alerts == 0.0);

    // The largest EIP-7702 transaction: 128 kibibytes of calldata and 15 authorizations.
    let head = bench.head().await;
    let mut plans = Vec::new();
    for index in 0..100 {
        let mut plan = bench.traffic.next(index, head, Kind::Valid);
        plan.shape = Shape::Eip7702(15);
        plan.to = bench.burner;
        plan.input = Some(vec![1u8; 120 * 1024].into());
        plan.gas_limit = 21_000 + 40 * 120 * 1024 + 15 * 25_000 + 10_000;
        plan.validity.clear();
        plans.push(plan);
    }
    plans.extend(bench.mix(1_000, rate, Kind::Honest).await);
    let window = bench.send("max_7702", plans, rate, bench.params.block * 2).await?;
    let max = bench.record(&window).await?;
    bench.criterion("max_7702_honest_lat_p99_ms", max.get("honest_lat_p99_ms"), "report", true);
    bench.finish().await
}

/// An EIP-7702 transaction from `delegator` (nonce 1) to `to` with `list`.
fn delegate(
    delegator: &PrivateKeySigner,
    chain_id: u64,
    to: Address,
    list: Vec<SignedAuthorization>,
) -> Bytes {
    let tx = TxEip7702 {
        chain_id,
        nonce: 1,
        gas_limit: 21_000 + 25_000 * list.len() as u64 + 10_000,
        max_fee_per_gas: 100 * GWEI,
        max_priority_fee_per_gas: 0,
        to,
        authorization_list: list,
        ..Default::default()
    };
    let tx = sign_base_tx(delegator, BaseTypedTransaction::Eip7702(tx));
    tx.expect("signs").encoded_2718().into()
}

/// The sum of every series whose name contains `name`, quantiles left out.
fn metric(name: &str) -> f64 {
    series("")
        .into_iter()
        .filter(|(series, _)| series.contains(name) && !series.contains("quantile"))
        .map(|(_, value)| value)
        .sum()
}

/// Held valid transactions in `window` that no canonical block included and no copy holds:
/// those lost, and those that expired, which the pools rightly drop once the head passes the
/// last block their predicates allow.
async fn lost(bench: &Bench, window: &Window) -> (usize, usize) {
    missing(bench, window, |outcome| outcome.refusal.is_none()).await
}

/// Valid transactions in `window` that `counts` selects and that no canonical block included
/// and no copy holds, as [`lost`] splits them.
async fn missing(
    bench: &Bench,
    window: &Window,
    counts: impl Fn(&Outcome<Kind>) -> bool,
) -> (usize, usize) {
    let chain = bench.chain.lock().await;
    let head = chain.head.header.number;
    let gone: Vec<_> = window
        .outcomes
        .iter()
        .filter(|(outcome, _)| outcome.kind.valid() && counts(outcome))
        .filter(|(outcome, _)| !chain.included.contains_key(&outcome.hash))
        .filter(|(outcome, _)| !chain.nodes.iter().any(|node| node.holds(&outcome.hash)))
        .map(|(outcome, _)| outcome.expiry)
        .collect();
    let expired = gone.iter().filter(|expiry| expiry.is_some_and(|last| last <= head)).count();
    (gone.len() - expired, expired)
}

/// The copies of a multi-copy scenario: `BENCH2_COPIES`, at least 2.
fn cluster_params() -> Params {
    let mut params = Params::from_env();
    assert_eq!(params.flag, MempoolFlag::On, "a multi-copy scenario runs the new side only");
    params.copies = params.copies.max(2);
    params
}

/// S5: leader failover under the mix at twice what the blocks hold. `BENCH2_FLIPS` flips (default
/// 10), `BENCH2_STEP_SECS` apart (default 20), in turn: plain (between two blocks), mid-build
/// (the bits change while a block builds), with the old leader's relay cut for 5 s, and with
/// both copies leading for 500 ms. Pass: nothing held is lost (left every pool unincluded
/// before its expiry; those that expired are reported apart) or included twice, the
/// `no_leader` time per flip stays under the probe interval plus a request timeout, and
/// resubmissions of what `no_leader` refused end up held or included.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s5_failover() -> eyre::Result<()> {
    let mut bench = Bench::start("s5_failover", cluster_params()).await?;
    bench.produce(None);
    let rate = bench.params.rate.unwrap_or_else(|| 2.0 * bench.capacity());
    let flips: usize =
        std::env::var("BENCH2_FLIPS").ok().and_then(|n| n.parse().ok()).unwrap_or(10);
    let every = Duration::from_secs(bench.params.step_secs);
    let chain = Arc::clone(&bench.chain);
    let flipper = tokio::spawn(async move {
        for flip in 0..flips {
            tokio::time::sleep(every).await;
            let (old, next) = {
                let chain = chain.lock().await;
                (chain.leader, (chain.leader + 1) % chain.nodes.len())
            };
            match flip % 4 {
                // Mid-build: the bits change now, the conductor's builder at the next block.
                1 => {
                    let bits: Vec<_> = chain
                        .lock()
                        .await
                        .nodes
                        .iter()
                        .map(|node| Arc::clone(&node.leader))
                        .collect();
                    bits[old].store(false, Ordering::Relaxed);
                    bits[next].store(true, Ordering::Relaxed);
                }
                2 => {
                    chain.lock().await.nodes[old].relay.cut.send_replace(true);
                }
                3 => {
                    chain.lock().await.nodes[next].leader.store(true, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                _ => {}
            }
            chain.lock().await.flip(next);
            if flip % 4 == 2 {
                tokio::time::sleep(Duration::from_secs(5)).await;
                chain.lock().await.nodes[old].relay.cut.send_replace(false);
            }
        }
    });
    let count = (rate * every.as_secs_f64() * (flips + 1) as f64) as usize;
    let plans = bench.mix(count, rate, Kind::Valid).await;
    let replay = plans.clone();
    let window = bench
        .send("failover", plans, rate, bench.params.block * 3 + Duration::from_secs(5))
        .await?;
    flipper.await?;
    let row = bench.record(&window).await?;
    let (lost, expired) = lost(&bench, &window).await;
    let duplicated = bench.chain.lock().await.duplicated;
    bench.criterion("lost", lost as f64, "== 0", lost == 0);
    bench.criterion("expired", expired as f64, "report", true);
    bench.criterion("duplicated", duplicated as f64, "== 0", duplicated == 0);
    let per_flip = row.get("no_leader") / rate / flips.max(1) as f64;
    let bound = 0.5 + Limits::DEFAULT.request.as_secs_f64();
    bench.criterion("no_leader_s_per_flip", per_flip, &format!("<= {bound}"), per_flip <= bound);
    let again: Vec<Plan> = window
        .outcomes
        .iter()
        .zip(replay)
        .filter(|((outcome, _), _)| {
            outcome.refusal.as_deref().is_some_and(|why| why.starts_with(NO_LEADER))
        })
        .map(|(_, plan)| plan)
        .collect();
    if !again.is_empty() {
        let window = bench.send("resubmit", again, rate, bench.params.block * 2).await?;
        bench.record(&window).await?;
        // Whatever the answer: one refused as already used was held, and a block included it.
        let (missing, _) = missing(&bench, &window, |_| true).await;
        bench.criterion("resubmitted_missing", missing as f64, "== 0", missing == 0);
    }
    bench.finish().await
}

/// S6 and M15: reorgs of each depth in `BENCH2_VARIANT` (default `1,2,3,65`) on a pool filled with
/// `BENCH2_FILL` transactions; 65 passes the pool's ring, so it resyncs. Each reorg is one empty
/// block on an ancestor, with no other block meanwhile. For each: the time from its import until
/// the leader's pool follows it and holds 99% of what it held before, and the rewinds and
/// resyncs. Pass: every
/// copy's audit holds, no alert, nothing included twice.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s6_reorg() -> eyre::Result<()> {
    let params = cluster_params();
    let depths =
        if params.variant.is_empty() { "1,2,3,65".to_owned() } else { params.variant.clone() };
    let mut bench = Bench::start("s6_reorg", params).await?;
    let funded_at = bench.head().await;
    bench.produce(None);
    let fill = bench.params.fill;
    let plans = bench.mix(fill, FILL_RATE, Kind::Valid).await;
    let window = bench.send("fill", plans, FILL_RATE, Duration::from_secs(2)).await?;
    bench.record(&window).await?;
    let alerts = metric("mempool_alerts");
    for depth in depths.split(',').map(|depth| depth.trim().parse::<u64>().expect("a depth")) {
        // The fork point must come after the funding, or the senders lose their funds.
        while bench.head().await < funded_at + depth + 2 {
            tokio::time::sleep(bench.params.block).await;
        }
        // No block meanwhile but the reorg's own, empty one: the pool changes by the reorg only.
        bench.shared.pause.store(true, Ordering::Relaxed);
        let (rewinds, resyncs) = (metric("mempool_rewinds"), metric("mempool_resyncs"));
        let (before, sibling) = {
            let mut chain = bench.chain.lock().await;
            let before = chain.nodes[chain.leader].pool_len();
            let provider = chain.nodes[chain.leader].provider.clone();
            let number = chain.head.header.number - depth;
            let fork = provider.get_block_by_number(number.into()).full().await?;
            let fork = fork.ok_or_else(|| eyre::eyre!("no fork block"))?;
            let fork = fork.map_header(|header| header.into_inner());
            (before, chain.build_on(&fork, vec![], true).await?.header.hash)
        };
        // Back once the pool follows the new head and holds 99% of what it held.
        let started = Instant::now();
        let back = loop {
            let (len, head) = {
                let chain = bench.chain.lock().await;
                let mempool = chain.nodes[chain.leader].mempool.clone().expect("the new side");
                (mempool.len(), mempool.head().id().hash)
            };
            let done = head == sibling && len * 100 >= before * 99;
            if done || started.elapsed() > Duration::from_secs(60) {
                break started.elapsed();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        bench.shared.pause.store(false, Ordering::Relaxed);
        bench.criterion(&format!("depth{depth}_pool_before"), before as f64, "report", true);
        bench.criterion(&format!("depth{depth}_back_ms"), ms(back), "report", true);
        bench.criterion(
            &format!("depth{depth}_rewinds"),
            metric("mempool_rewinds") - rewinds,
            "report",
            true,
        );
        bench.criterion(
            &format!("depth{depth}_resyncs"),
            metric("mempool_resyncs") - resyncs,
            "report",
            true,
        );
    }
    let audits = {
        let chain = bench.chain.lock().await;
        chain
            .nodes
            .iter()
            .filter(|node| {
                node.mempool
                    .as_ref()
                    .and_then(|mempool| mempool.audit())
                    .is_some_and(|audit| audit.is_ok())
            })
            .count()
    };
    let copies = bench.params.copies;
    bench.criterion("audits_ok", audits as f64, &format!("== {copies}"), audits == copies);
    let alerts = metric("mempool_alerts") - alerts;
    bench.criterion("alerts", alerts, "== 0", alerts == 0.0);
    let duplicated = bench.chain.lock().await.duplicated;
    bench.criterion("duplicated", duplicated as f64, "== 0", duplicated == 0);
    bench.finish().await
}

/// The time until copy `index` holds 99% of what the leader holds, at most `timeout`.
async fn caught_up(bench: &Bench, index: usize, timeout: Duration) -> Duration {
    let started = Instant::now();
    loop {
        let (len, target) = {
            let chain = bench.chain.lock().await;
            (chain.nodes[index].pool_len(), chain.nodes[chain.leader].pool_len())
        };
        if len * 100 >= target * 99 || started.elapsed() > timeout {
            return started.elapsed();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// S7 and M7: reloads, with the pool filled with `BENCH2_FILL` transactions and the mix at what
/// the blocks hold. (a) Restart the last follower: the time until it holds the leader's pool,
/// and the answer p99 meanwhile against before. (b) Restart an ingress, then send: how many
/// held transactions a follower lacks. (c) Restart every follower back to back: what they lack
/// after. With 2 copies the restarted one loads from one peer, with 5 from four.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s7_reload() -> eyre::Result<()> {
    let mut params = cluster_params();
    params.keep_payloads = true;
    let mut bench = Bench::start("s7_reload", params).await?;
    bench.produce(None);
    let fill = bench.params.fill;
    let plans = bench.mix(fill, FILL_RATE, Kind::Valid).await;
    let window = bench.send("fill", plans, FILL_RATE, Duration::from_secs(2)).await?;
    bench.record(&window).await?;
    let rate = bench.params.rate.unwrap_or_else(|| bench.capacity());
    let secs = bench.params.step_secs as f64;
    let plans = bench.mix((rate * secs) as usize, rate, Kind::Honest).await;
    let window = bench.send("before", plans, rate, Duration::ZERO).await?;
    let before = bench.record(&window).await?;

    // (a)
    let last = bench.params.copies - 1;
    let gaps = metric("ingress_gaps_total");
    let (chain, setup) = (Arc::clone(&bench.chain), bench.setup.clone());
    // In this task, beside the load: a node cannot move to another thread while it starts.
    let restart = async move { chain.lock().await.restart(&setup, last).await };
    let plans = bench.mix((rate * secs) as usize, rate, Kind::Honest).await;
    let (restarted, window) =
        tokio::join!(restart, bench.send("during_load", plans, rate, Duration::ZERO));
    restarted?;
    let window = window?;
    let load = caught_up(&bench, last, Duration::from_secs(120)).await;
    let during = bench.record(&window).await?;
    bench.criterion("a_load_s", load.as_secs_f64(), "< 10", load < Duration::from_secs(10));
    let (with, without) = (during.get("lat_p99_ms"), before.get("lat_p99_ms"));
    bench.criterion(
        "a_lat_p99_vs_before",
        with,
        &format!("<= {:.1}", 1.2 * without + 1.0),
        with <= 1.2 * without + 1.0,
    );
    bench.criterion("a_gaps", metric("ingress_gaps_total") - gaps, "report", true);

    // (b)
    let old = bench.ingresses.remove(0);
    old.stop().await;
    let ingress =
        Ingress::start(ingress_config(&*bench.chain.lock().await, bench.chain_id)).await?;
    bench.clients[0] = RpcClient::builder().http(url(ingress.local_addr().port()));
    bench.ingresses.insert(0, ingress);
    let plans = bench.mix(1_000, 200.0, Kind::Honest).await;
    let window = bench.send("after_ingress_restart", plans, 200.0, Duration::from_secs(2)).await?;
    bench.record(&window).await?;
    let lacking = {
        let chain = bench.chain.lock().await;
        window
            .outcomes
            .iter()
            .filter(|(outcome, _)| {
                outcome.refusal.is_none() && !chain.included.contains_key(&outcome.hash)
            })
            .filter(|(outcome, _)| chain.nodes.iter().any(|node| !node.holds(&outcome.hash)))
            .count()
    };
    bench.criterion("b_held_a_copy_lacks", lacking as f64, "report", true);

    // (c)
    for index in (0..bench.params.copies).filter(|index| *index != 0) {
        let setup = bench.setup.clone();
        bench.chain.lock().await.restart(&setup, index).await?;
    }
    tokio::time::sleep(Duration::from_secs(10)).await;
    let (leader, least) = {
        let chain = bench.chain.lock().await;
        (
            chain.nodes[0].pool_len(),
            chain.nodes.iter().map(cluster::Node::pool_len).min().unwrap_or_default(),
        )
    };
    bench.criterion(
        "c_lacking_after_all_restarts",
        leader.saturating_sub(least) as f64,
        "report",
        true,
    );
    bench.finish().await
}

/// S8: a stalled copy, under the mix at what the blocks hold. The last follower's relay is cut
/// for `BENCH2_SECS` (default 90): its outbox fills and drops, then on reconnect it reloads.
/// Then the leader's relay is cut for 10 s. The ingress series are sampled every second to
/// `_stall.csv`. Pass: the follower catches up within one load, honest answer p99 during the cut
/// within 20% of before, and nothing held is lost once `no_leader` refusals are resubmitted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s8_stall() -> eyre::Result<()> {
    let mut params = cluster_params();
    if std::env::var("BENCH2_SECS").is_err() {
        params.secs = 90;
    }
    let mut bench = Bench::start("s8_stall", params).await?;
    bench.produce(None);
    let shared = Arc::clone(&bench.shared);
    let path = bench.csv("stall");
    let started = bench.started;
    let sampler = tokio::spawn(async move {
        let mut csv = String::from("t_s,series,value\n");
        while !shared.stop.load(Ordering::Relaxed) {
            for (name, value) in series("") {
                if name.contains("ingress_outbox_bytes")
                    || name.contains("ingress_dropped_total")
                    || name.contains("ingress_gaps_total")
                {
                    let _ = writeln!(
                        csv,
                        "{:.1},\"{}\",{value}",
                        started.elapsed().as_secs_f64(),
                        name.replace('"', "'")
                    );
                }
            }
            let _ = std::fs::write(&path, &csv);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    let rate = bench.params.rate.unwrap_or_else(|| bench.capacity());
    let secs = bench.params.step_secs as f64;
    let plans = bench.mix((rate * secs) as usize, rate, Kind::Honest).await;
    let window = bench.send("before", plans, rate, Duration::ZERO).await?;
    let before = bench.record(&window).await?;

    let follower = bench.params.copies - 1;
    let (gaps, reloads) = (metric("ingress_gaps_total"), metric("mempool_reload_requests"));
    bench.chain.lock().await.nodes[follower].relay.cut.send_replace(true);
    let cut = bench.params.secs as f64;
    let plans = bench.mix((rate * cut) as usize, rate, Kind::Honest).await;
    let window = bench.send("follower_cut", plans, rate, Duration::ZERO).await?;
    bench.chain.lock().await.nodes[follower].relay.cut.send_replace(false);
    let during = bench.record(&window).await?;
    let (with, without) = (during.get("honest_lat_p99_ms"), before.get("honest_lat_p99_ms"));
    bench.criterion(
        "follower_cut_lat_p99_vs_before",
        with,
        &format!("<= {:.1}", 1.2 * without + 1.0),
        with <= 1.2 * without + 1.0,
    );
    // The next batch to the copy carries the gap bit.
    let plans = bench.mix(100, 100.0, Kind::Honest).await;
    bench.send("reconnect", plans, 100.0, Duration::ZERO).await?;
    let union = caught_up(&bench, follower, Duration::from_secs(120)).await;
    bench.criterion("union_restored_s", union.as_secs_f64(), "report", true);
    bench.criterion("gaps", metric("ingress_gaps_total") - gaps, "report", true);
    bench.criterion("reload_requests", metric("mempool_reload_requests") - reloads, "report", true);

    let chain = Arc::clone(&bench.chain);
    let cutter = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let leader = chain.lock().await.leader;
        chain.lock().await.nodes[leader].relay.cut.send_replace(true);
        tokio::time::sleep(Duration::from_secs(10)).await;
        chain.lock().await.nodes[leader].relay.cut.send_replace(false);
    });
    let plans = bench.mix((rate * 20.0) as usize, rate, Kind::Honest).await;
    let replay = plans.clone();
    let window = bench.send("leader_cut", plans, rate, bench.params.block * 3).await?;
    cutter.await?;
    bench.record(&window).await?;
    let again: Vec<Plan> = window
        .outcomes
        .iter()
        .zip(replay)
        .filter(|((outcome, _), _)| {
            outcome.refusal.as_deref().is_some_and(|why| why.starts_with(NO_LEADER))
        })
        .map(|(_, plan)| plan)
        .collect();
    if !again.is_empty() {
        let resent = bench.send("resubmit", again, rate, bench.params.block * 3).await?;
        bench.record(&resent).await?;
        let (lost_after, _) = lost(&bench, &resent).await;
        bench.criterion("resubmitted_lost", lost_after as f64, "== 0", lost_after == 0);
    }
    let (lost, _) = lost(&bench, &window).await;
    bench.criterion("leader_cut_lost", lost as f64, "== 0", lost == 0);
    bench.shared.stop.store(true, Ordering::Relaxed);
    sampler.await?;
    bench.finish().await
}

/// M10: the memory one pooled transaction takes, with `BENCH2_VARIANT` predicates each (default
/// 0; 1, 8 and 64 are the other runs). `BENCH2_FILL` transfers, at most the validity budget with
/// predicates, with no block built; RSS before and after. Test binaries use the system
/// allocator, not the node's jemalloc.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn memory() -> eyre::Result<()> {
    let mut params = Params::from_env();
    params.senders = params.senders.min(1_000);
    let predicates: usize = params.variant.parse().unwrap_or(0);
    let fill = if predicates > 0 { params.fill.min(VALIDITY_BUDGET) } else { params.fill };
    let mut bench = Bench::start("memory", params).await?;
    let senders = signers("memory", fill.div_ceil(ACCOUNT_CAP));
    bench.fund(&senders.iter().map(PrivateKeySigner::address).collect::<Vec<_>>()).await?;
    bench.shared.pause.store(true, Ordering::Relaxed);
    bench.produce(None);
    let head = bench.head().await;
    let setter = bench.setter;
    let txs: Vec<Tx<Kind>> = (0..fill)
        .map(|index| {
            let signer = &senders[index / ACCOUNT_CAP];
            let mut validity: Vec<_> = (0..predicates.saturating_sub(1))
                .map(|slot| slot_is(setter, slot as u64 + 1, 0))
                .collect();
            if predicates > 0 {
                validity.push(validity_expiry(head));
            }
            let nonce = 1 + (index % ACCOUNT_CAP) as u64;
            let tx = common::transfer(
                signer,
                bench.chain_id,
                nonce,
                1,
                signer.address(),
                validity.clone(),
            );
            Tx {
                raw: tx.raw,
                validity: (!validity.is_empty()).then_some(validity),
                kind: Kind::Filler,
            }
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = usage().0;
    let tips = vec![GWEI; txs.len()];
    let window = bench.send_txs("fill", txs, tips, FILL_RATE, Duration::from_secs(2)).await?;
    let row = bench.record(&window).await?;
    let after = usage().0;
    let pooled = bench.chain.lock().await.nodes[0].pool_len().max(1);
    let per_tx = after.saturating_sub(before) as f64 * 1024.0 / pooled as f64;
    bench.criterion(
        "pooled",
        pooled as f64,
        &format!(">= {}", fill * 9 / 10),
        pooled >= fill * 9 / 10,
    );
    bench.criterion(&format!("bytes_per_tx_{predicates}_predicates"), per_tx, "report", true);
    bench.criterion(
        "rss_peak_mb",
        row.get("rss_peak_mb"),
        "< 8192",
        row.get("rss_peak_mb") < 8_192.0,
    );
    bench.finish().await
}

/// S9 RC-01/04/39: 10,000 senders funded for one transfer of 60% of their balance, each sending
/// two, so either pays alone but not both, beside honest traffic: how many second transfers a
/// block includes (none can execute), build p99 and honest inclusion p99.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s9_rc01_overcommitted() -> eyre::Result<()> {
    let mut params = Params::from_env();
    params.senders = params.senders.min(5_000);
    let mut bench = Bench::start("s9_rc01", params).await?;
    let overcommitted = signers("overcommitted", 10_000);
    let funds = ONE_ETH / 100;
    let addresses: Vec<Address> = overcommitted.iter().map(PrivateKeySigner::address).collect();
    bench.chain.lock().await.fund(&addresses, funds).await?;
    bench.produce(None);
    let mut plans: Vec<Plan> = overcommitted
        .iter()
        .flat_map(|sender| {
            (1..=2).map(move |nonce| Plan {
                value: funds * 6 / 10,
                ..Plan::transfer(sender, nonce, 2, Kind::Valid)
            })
        })
        .collect();
    let rate = bench.params.rate.unwrap_or(1_000.0);
    let honest = bench.mix(plans.len() / 4, rate, Kind::Honest).await;
    for (index, plan) in honest.into_iter().enumerate() {
        plans.insert(index * 5, plan);
    }
    let window = bench.send("overcommitted", plans, rate, bench.params.block * 10).await?;
    let row = bench.record(&window).await?;
    let second = {
        let chain = bench.chain.lock().await;
        window
            .outcomes
            .iter()
            .filter(|(outcome, _)| {
                outcome.kind == Kind::Valid && chain.included.contains_key(&outcome.hash)
            })
            .count()
    };
    bench.criterion(
        "overcommitted_included",
        second as f64,
        "<= 10000 (one per sender)",
        second <= overcommitted.len(),
    );
    bench.criterion("build_p99_ms", row.get("build_p99_ms"), "report: new <= old", true);
    bench.criterion(
        "honest_incl_p99_ms",
        row.get("honest_incl_p99_ms"),
        "report: new <= old",
        true,
    );
    bench.finish().await
}

/// S9 RC-14: 20,000 transactions of the mix, included, then the same bytes again while blocks
/// land: how many end pooled. Pass: none.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s9_rc14_replay() -> eyre::Result<()> {
    let mut bench = Bench::start("s9_rc14", Params::from_env()).await?;
    bench.produce(None);
    let count = bench.params.fill.min(20_000);
    let rate = bench.capacity();
    let plans = bench.mix(count, rate, Kind::Valid).await;
    let txs = Plan::sign_all(&plans, bench.chain_id);
    let tips = vec![GWEI; txs.len()];
    let window = bench.send_txs("first", txs.clone(), tips.clone(), rate, Duration::ZERO).await?;
    drain(&bench, Duration::from_secs(120)).await;
    bench.record(&window).await?;
    let pooled_before = bench.chain.lock().await.nodes[0].pool_len();
    let window = bench.send_txs("replay", txs, tips, FILL_RATE, bench.params.block * 3).await?;
    let row = bench.record(&window).await?;
    let pooled = bench.chain.lock().await.nodes[0].pool_len();
    let replayed = pooled.saturating_sub(pooled_before);
    bench.criterion("replays_held", count as f64 - row.get("refused"), "report", true);
    bench.criterion("replays_pooled", replayed as f64, "== 0", replayed == 0);
    bench.finish().await
}

/// S9 RC-20: 100 transactions of 120 kibibytes of calldata in one burst: how many reach a block within
/// 20 blocks.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s9_rc20_large() -> eyre::Result<()> {
    let mut bench = Bench::start("s9_rc20", Params::from_env()).await?;
    bench.produce(None);
    let head = bench.head().await;
    let mut plans = Vec::new();
    for index in 0..100 {
        let mut plan = bench.traffic.next(index, head, Kind::Valid);
        plan.shape = Shape::Call(120 * 1024);
        plan.to = bench.burner;
        plan.value = 0;
        plan.input = None;
        plan.gas_limit = 21_000 + 40 * 120 * 1024 + 10_000;
        plan.validity.clear();
        plans.push(plan);
    }
    let window = bench.send("large", plans, 1_000.0, bench.params.block * 20).await?;
    let row = bench.record(&window).await?;
    bench.criterion("large_held", 100.0 - row.get("refused"), "report", true);
    bench.criterion("large_included", row.get("included"), "report", true);
    bench.finish().await
}

/// S9 RC-02: validity transactions from 2,000 senders with no funds yet, each waiting on its own
/// balance, then the blocks that fund them: how many land within 10 blocks.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s9_rc02_funded_later() -> eyre::Result<()> {
    let mut params = Params::from_env();
    params.senders = params.senders.min(1_000);
    let mut bench = Bench::start("s9_rc02", params).await?;
    bench.produce(None);
    let fresh = signers("fresh", 2_000);
    let head = bench.head().await;
    let plans: Vec<Plan> = fresh
        .iter()
        .map(|sender| {
            let mut plan = Plan::transfer(sender, 0, 2, Kind::Valid);
            plan.validity = vec![
                ValidityPredicate::Balance {
                    address: sender.address(),
                    op: ValidityOperator::GreaterThanOrEqual,
                    value: U256::from(ONE_ETH / 2),
                },
                validity_expiry(head),
            ];
            plan
        })
        .collect();
    let window = bench.send("unfunded", plans, 1_000.0, Duration::ZERO).await?;
    // The funding deposits come from each account, so the transfers' nonce 0 is taken: they
    // land only if the pool sees that the deposit spent the nonce. Funding by another account
    // keeps it free.
    let funder = signers("funder", 1).remove(0);
    bench.fund(&[funder.address()]).await?;
    let chain_id = bench.chain_id;
    let transfers: Vec<Bytes> = fresh
        .iter()
        .enumerate()
        .map(|(index, sender)| {
            let plan = Plan {
                value: ONE_ETH / 2 + 1,
                to: sender.address(),
                ..Plan::transfer(&funder, 1 + index as u64, 0, Kind::Valid)
            };
            plan.sign(chain_id).raw
        })
        .collect();
    for chunk in transfers.chunks(500) {
        bench.chain.lock().await.build(chunk.to_vec()).await?;
    }
    tokio::time::sleep(bench.params.block * 10).await;
    let row = bench.record(&window).await?;
    bench.criterion("held", row.get("sent") - row.get("refused"), "report", true);
    bench.criterion("landed", row.get("included"), "report", true);
    bench.finish().await
}

/// S9 RC-22: a pool full of one transaction per sender, its regular budget lowered to
/// `BENCH2_REGULAR_CAP` (default 20,000) on both sides, then a quarter as many better ones from
/// new senders, with no block built: admission latency and the longest stall while each
/// newcomer evicts.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s9_rc22_full_pool() -> eyre::Result<()> {
    let mut params = Params::from_env();
    params.senders = params.senders.min(1_000);
    let cap = params.regular_cap.unwrap_or(20_000);
    params.regular_cap = Some(cap);
    let mut bench = Bench::start("s9_rc22", params).await?;
    let first = signers("one_each", cap);
    let better = signers("better", cap / 4);
    let addresses: Vec<Address> =
        first.iter().chain(&better).map(PrivateKeySigner::address).collect();
    bench.fund(&addresses).await?;
    bench.shared.pause.store(true, Ordering::Relaxed);
    bench.produce(None);
    let plans = first.iter().map(|sender| Plan::transfer(sender, 1, 1, Kind::Filler)).collect();
    let window = bench.send("fill", plans, FILL_RATE, Duration::from_secs(1)).await?;
    bench.record(&window).await?;
    let plans = better.iter().map(|sender| Plan::transfer(sender, 1, 5, Kind::Valid)).collect();
    let window = bench.send("better", plans, 2_000.0, Duration::from_secs(1)).await?;
    let row = bench.record(&window).await?;
    let stall = window.latencies(|_| true).last().copied().unwrap_or_default();
    bench.criterion("better_held_valid_pct", row.get("held_valid_pct"), "report", true);
    bench.criterion("better_lat_p99_ms", row.get("lat_p99_ms"), "report: new <= old", true);
    bench.criterion("longest_stall_ms", ms(stall), "report: new <= old", true);
    bench.finish().await
}

/// S9 RC-08/46: the validity budget, lowered to `BENCH2_VALIDITY_CAP` (default 5,000; on the old
/// side the whole pool), filled with honest validity transactions, then as many that can never
/// hold at a high fee and one large newcomer ranked between, with no block built: how many
/// honest ones the pool evicts (read per transaction on the new side, from the pool's size on
/// the old one).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: run by hand, one per process, in an optimized build"]
async fn s9_rc08_validity_budget() -> eyre::Result<()> {
    let mut params = Params::from_env();
    params.senders = params.senders.min(1_000);
    let cap = params.validity_cap.unwrap_or(5_000);
    params.validity_cap = Some(cap);
    let mut bench = Bench::start("s9_rc08", params).await?;
    let honest = signers("honest_validity", cap.div_ceil(ACCOUNT_CAP));
    let attackers = signers("never_true", cap.div_ceil(ACCOUNT_CAP) + 1);
    let addresses: Vec<Address> =
        honest.iter().chain(&attackers).map(PrivateKeySigner::address).collect();
    bench.fund(&addresses).await?;
    bench.shared.pause.store(true, Ordering::Relaxed);
    bench.produce(None);
    let head = bench.head().await;
    let setter = bench.setter;
    let balance = |sender: &PrivateKeySigner| ValidityPredicate::Balance {
        address: sender.address(),
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::ONE,
    };
    let fill =
        validity_fill(&honest, cap, head, 2, |index| vec![balance(&honest[index / ACCOUNT_CAP])]);
    let window = bench.send("honest_fill", fill, FILL_RATE, Duration::from_secs(1)).await?;
    bench.record(&window).await?;
    let mut attack = validity_fill(&attackers, cap, head, 50, |_| vec![slot_is(setter, 0, 999)]);
    let last = attackers.last().expect("attackers");
    let mut large =
        Plan::call(last, 1, bench.burner, vec![1u8; 100 * 1024].into(), 4_200_000, 3, Kind::Valid);
    large.validity = vec![balance(last), validity_expiry(head)];
    attack.push(large);
    let attacked = bench.send("attack", attack, FILL_RATE, Duration::from_secs(1)).await?;
    bench.record(&attacked).await?;
    let evicted = {
        let chain = bench.chain.lock().await;
        let leader = &chain.nodes[chain.leader];
        match leader.mempool {
            Some(_) => window
                .outcomes
                .iter()
                .filter(|(outcome, _)| outcome.refusal.is_none() && !leader.holds(&outcome.hash))
                .count(),
            None => {
                (window.held(|_| true) + attacked.held(|_| true)).saturating_sub(leader.pool_len())
            }
        }
    };
    bench.criterion("honest_evicted", evicted as f64, "report", true);
    bench.criterion("attack_held", attacked.held(|_| true) as f64, "report", true);
    bench.finish().await
}
