//! An end-to-end load test of the node's own transaction pool (`--mempool.mode off`) against the
//! new mempool (`--mempool.mode on`) behind the ingress. A node builds a block every interval
//! while an open-loop generator sends signed raw transactions over HTTP JSON-RPC at a fixed rate,
//! whatever the answers, in steps of rising rate. The old side takes them on the node's own RPC,
//! the new side on an ingress in front of the node; each recovers every signature and answers
//! each transaction with a verdict.
//!
//! Two ramps measure two limits:
//! - burst: how fast a pool admits. Each step is a burst well under both pools' caps, and the
//!   pool drains between steps, so blocks do not limit it. The ramp stops at the first step
//!   the side cannot keep up with.
//! - sustained: how much the chain includes, end to end, at rates up to and past what the blocks
//!   hold, and how each side pushes back once its pool fills. Every step runs.
//!
//! Each test runs one side and reads the process's metrics and usage, so run each in its own
//! process, in an optimized build. `LOADTEST_*` variables set the run (see [`Params`]); the CSV
//! files go to `LOADTEST_OUT`:
//!
//! ```sh
//! for test in burst_old burst_new sustained_old sustained_new; do
//!   LOADTEST_OUT=$PWD/out cargo test --profile profiling -p base-builder-core \
//!     --test mempool_loadtest -- --ignored --exact --nocapture "$test"
//! done
//! ```

use core::{
    net::Ipv4Addr,
    str::FromStr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

use alloy_consensus::TxEip1559;
use alloy_eips::eip2718::Encodable2718;
use alloy_json_rpc::RpcError;
use alloy_primitives::{Address, Bytes, TxHash, TxKind, U256, keccak256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::RpcClient;
use alloy_signer_local::PrivateKeySigner;
use alloy_transport::TransportErrorKind;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionArgs, BuilderApiExtensionConfig, BuilderConfig,
    MempoolFlag,
    test_utils::{
        ChainDriver, ChainDriverExt, ExternalTransactionPool, Ipc, LocalInstance,
        LocalInstanceBuilder, ONE_ETH, default_node_config, generate_signer_from_seed,
        get_available_port, sign_base_tx, validity_expiry,
    },
};
use base_common_consensus::BaseTypedTransaction;
use base_common_network::Base;
use base_mempool_actor::{Mempool, MempoolMode};
use base_mempool_check::ValiditySignatureMode;
use base_mempool_ingress::{Ingress, IngressConfig, IngressHandle, Limits};
use base_mempool_rpc::{ValidityOperator, ValidityPredicate};
use base_txpool_rpc::{
    SendRawTransactionValidityConfig, SendRawTransactionValidityExtension,
    SendRawTransactionValidityOptions,
};
use builds::{BUILD_SECONDS, EXECUTION_SECONDS, histogram, usage};
use common::{percentile, transfer};
use dashmap::DashMap;
use rand::{Rng, SeedableRng, rngs::StdRng};
use tokio::{runtime::Runtime, sync::Semaphore};
use url::Url;

#[path = "common/builds.rs"]
mod builds;
mod common;

const SEED: u64 = 0x10ad;
const GWEI: u128 = 1_000_000_000;
/// Funded senders of the spam's bad transactions, apart from the valid traffic's.
const SPAM_SENDERS: usize = 5_000;
/// Unfunded senders of the spam.
const POOR: usize = 1_000;
/// Gas a funding deposit takes, with margin: it uses 53k.
const FUNDING_GAS: u64 = 60_000;
/// Input of an oversized transaction: above the 128 kibibytes a node accepts.
const OVERSIZED: usize = 132 * 1024;
/// Longest the generator waits for an answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A step's pool has drained once it holds no more than this, or stops shrinking for
/// [`STALLED`]: transactions that wait on a nonce gap or a fee never leave it.
const DRAINED: usize = 2_000;
const STALLED: Duration = Duration::from_secs(5);
/// How long after its original a replacement is due: long enough that the original is held
/// first though the two travel on different connections, short enough that no block includes
/// the original in between.
const REPLACE_AFTER: Duration = Duration::from_millis(50);
/// Most HTTP connections each side's server accepts: the ingress's own limit.
const MAX_CONNECTIONS: u32 = 4_096;
/// How often the process's memory is sampled for its peak.
const SAMPLE_EVERY: Duration = Duration::from_millis(250);

/// Which limit a ramp measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// How fast a pool admits: bursts under its cap, stopping at the first step it cannot keep up
    /// with.
    Burst,
    /// How much the chain includes, at rates up to and past what the blocks hold; every step runs.
    Sustained,
}

/// What a run does, read from `LOADTEST_*` environment variables, with defaults for a full run of
/// its [`Mode`].
#[derive(Debug, Clone)]
struct Params {
    /// Offered rates of the steps, in tx/s (`LOADTEST_RATES`, comma-separated).
    rates: Vec<u64>,
    /// Longest a step sends (`LOADTEST_STEP_SECS`).
    step: Duration,
    /// Most transactions a step sends (`LOADTEST_STEP_MAX_TXS`). A burst stays under both pools'
    /// caps: 100k transactions, 40k of them with validity predicates on the new side apart.
    step_max_txs: u64,
    /// Most transactions a run sends (`LOADTEST_MAX_TXS`).
    max_txs: u64,
    /// Block interval (`LOADTEST_BLOCK_MS`).
    block_time: Duration,
    /// Block gas limit (`LOADTEST_GAS_LIMIT`). The data-availability footprint caps a block at
    /// 750 transfers per 30M gas.
    gas_limit: u64,
    /// Funded senders of the valid traffic (`LOADTEST_SENDERS`).
    senders: usize,
    /// Most requests in flight (`LOADTEST_CONNECTIONS`).
    connections: usize,
    /// Worker threads of the generator's runtime (`LOADTEST_GENERATOR_THREADS`).
    generator_threads: usize,
    /// Longest the pool may take to drain after a step (`LOADTEST_DRAIN_SECS`).
    drain: Duration,
    /// Most the node's database may grow, in gibibytes (`LOADTEST_DB_GB`). It holds the state and
    /// the recent history; blocks go to static files beside it. Both are deleted after the run.
    db_gib: usize,
    /// Where the CSV files go (`LOADTEST_OUT`).
    out: PathBuf,
}

impl Params {
    fn from_env(mode: Mode) -> Self {
        fn var<T: FromStr>(name: &str, default: T) -> T {
            std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
        }
        // A block of 300M gas holds about 7k transfers, and takes more than a second to make.
        let (rates, step, step_max_txs) = match mode {
            Mode::Burst => ("5000,10000,20000,40000,80000,120000,160000,240000,320000", 20, 80_000),
            Mode::Sustained => ("1000,2000,3000,4000,5000,6000,8000,10000", 30, u64::MAX),
        };
        let rates = std::env::var("LOADTEST_RATES").unwrap_or_else(|_| rates.into());
        Self {
            rates: rates.split(',').map(|rate| rate.trim().parse().expect("a rate")).collect(),
            step: Duration::from_secs(var("LOADTEST_STEP_SECS", step)),
            step_max_txs: var("LOADTEST_STEP_MAX_TXS", step_max_txs),
            max_txs: var("LOADTEST_MAX_TXS", 2_000_000),
            block_time: Duration::from_millis(var("LOADTEST_BLOCK_MS", 1_000)),
            gas_limit: var("LOADTEST_GAS_LIMIT", 300_000_000),
            senders: var("LOADTEST_SENDERS", 20_000),
            connections: var("LOADTEST_CONNECTIONS", 1_024),
            generator_threads: var("LOADTEST_GENERATOR_THREADS", 4),
            drain: Duration::from_secs(var("LOADTEST_DRAIN_SECS", 60)),
            db_gib: var("LOADTEST_DB_GB", 16),
            out: var("LOADTEST_OUT", std::env::temp_dir()),
        }
    }
}

/// What the generator sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Workload {
    /// Transfers, 10% with validity predicates, 2.5% replaced and 2.5% sent behind a nonce gap.
    Mix,
    /// Transfers, 10% with validity predicates, and as many bad transactions.
    Spam,
}

/// How a planned transaction is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Valid,
    /// Its signature is altered, so it recovers to some unfunded address.
    BadSignature,
    WrongChain,
    Unfunded,
    /// It pays no fee at all.
    FeeTooLow,
    Oversized,
}

/// A transaction to sign.
#[derive(Debug, Clone)]
struct Plan {
    signer: PrivateKeySigner,
    chain_id: u64,
    nonce: u64,
    tip: u128,
    to: Address,
    validity: Vec<ValidityPredicate>,
    kind: Kind,
}

/// A signed transaction to send.
#[derive(Debug)]
struct Tx {
    raw: Bytes,
    validity: Option<Vec<ValidityPredicate>>,
    kind: Kind,
}

impl Plan {
    fn sign(&self) -> Tx {
        let raw = match self.kind {
            Kind::FeeTooLow | Kind::Oversized => {
                let oversized = self.kind == Kind::Oversized;
                let fee = if oversized { GWEI + self.tip * GWEI } else { 0 };
                let tx = TxEip1559 {
                    chain_id: self.chain_id,
                    nonce: self.nonce,
                    gas_limit: if oversized { 1_000_000 } else { 21_000 },
                    max_fee_per_gas: fee,
                    max_priority_fee_per_gas: fee,
                    to: TxKind::Call(self.to),
                    value: U256::from(1),
                    input: if oversized { vec![0; OVERSIZED].into() } else { Bytes::new() },
                    ..Default::default()
                };
                let tx = sign_base_tx(&self.signer, BaseTypedTransaction::Eip1559(tx));
                tx.expect("signs").encoded_2718().into()
            }
            _ => {
                let tx =
                    transfer(&self.signer, self.chain_id, self.nonce, self.tip, self.to, vec![]);
                if self.kind == Kind::BadSignature {
                    // The last byte is the signature's `s`: the encoding stays valid.
                    let mut raw = tx.raw.to_vec();
                    *raw.last_mut().expect("a signature") ^= 1;
                    raw.into()
                } else {
                    tx.raw
                }
            }
        };
        let validity = (!self.validity.is_empty()).then(|| self.validity.clone());
        Tx { raw, validity, kind: self.kind }
    }

    /// Signs `plans` on every core.
    fn sign_all(plans: &[Self]) -> Vec<Tx> {
        let threads = std::thread::available_parallelism().map_or(4, usize::from);
        let chunk = plans.len().div_ceil(threads).max(1);
        std::thread::scope(|scope| {
            let signers: Vec<_> = plans
                .chunks(chunk)
                .map(|chunk| scope.spawn(move || chunk.iter().map(Self::sign).collect::<Vec<_>>()))
                .collect();
            signers.into_iter().flat_map(|signer| signer.join().expect("signs")).collect()
        })
    }
}

/// The generator's accounts and the next nonce of each sender.
#[derive(Debug)]
struct Accounts {
    chain_id: u64,
    senders: Vec<PrivateKeySigner>,
    nonces: Vec<u64>,
    next: usize,
    spam: Vec<PrivateKeySigner>,
    poor: Vec<PrivateKeySigner>,
    rng: StdRng,
}

impl Accounts {
    /// Funds the senders `workload` needs, a block's worth at a time.
    async fn fund(
        driver: &ChainDriver<Ipc>,
        params: &Params,
        workload: Workload,
    ) -> eyre::Result<Self> {
        let signers = |kind: &str, count| -> Vec<PrivateKeySigner> {
            (0..count).map(|n| generate_signer_from_seed(&format!("loadtest/{kind}/{n}"))).collect()
        };
        let senders = signers("sender", params.senders);
        let spam = if workload == Workload::Spam { signers("spam", SPAM_SENDERS) } else { vec![] };
        let funded: Vec<Address> =
            senders.iter().chain(&spam).map(PrivateKeySigner::address).collect();
        for chunk in funded.chunks((params.gas_limit / FUNDING_GAS) as usize) {
            driver.fund_many(chunk.to_vec(), ONE_ETH).await?;
        }
        Ok(Self {
            chain_id: driver.provider().get_chain_id().await?,
            // The funding deposit is sent from each account, so each starts at nonce 1.
            nonces: vec![1; senders.len()],
            senders,
            next: 0,
            spam,
            poor: signers("poor", POOR),
            rng: StdRng::seed_from_u64(SEED),
        })
    }

    /// At least `count` transactions of `workload`, to send at `rate` from when the chain is at
    /// `head` with a block every `block_time`: the senders in turn, each in nonce order but for
    /// its gaps. Each pays to a sender, so the state does not grow with the transactions.
    fn plan(
        &mut self,
        count: usize,
        workload: Workload,
        head: u64,
        rate: u64,
        block_time: Duration,
    ) -> Vec<Plan> {
        let mut plans = Vec::with_capacity(count + 1);
        let mut replacements = VecDeque::new();
        let replace_after = ((rate as f64 * REPLACE_AFTER.as_secs_f64()) as usize).max(1);
        let blocks_per_tx = 1.0 / (rate as f64 * block_time.as_secs_f64());
        while plans.len() < count {
            while replacements.front().is_some_and(|(due, _)| *due <= plans.len()) {
                plans.push(replacements.pop_front().expect("one is due").1);
            }
            if workload == Workload::Spam && plans.len() % 2 == 1 {
                plans.push(self.bad());
                continue;
            }
            let sender = self.next;
            self.next = (self.next + 1) % self.senders.len();
            let roll: f64 = self.rng.random();
            let validity = if roll < 0.1 {
                let balance = ValidityPredicate::Balance {
                    address: self.senders[sender].address(),
                    op: ValidityOperator::GreaterThanOrEqual,
                    value: U256::ONE,
                };
                // As far ahead as the check allows from when it is due.
                let due = head + (plans.len() as f64 * blocks_per_tx) as u64;
                vec![balance, validity_expiry(due)]
            } else {
                vec![]
            };
            let plan = Plan {
                signer: self.senders[sender].clone(),
                chain_id: self.chain_id,
                nonce: self.take_nonce(sender),
                tip: self.rng.random_range(1..=4),
                to: self.address(),
                validity,
                kind: Kind::Valid,
            };
            match workload {
                Workload::Mix if roll >= 0.975 => {
                    // A nonce gap the next transaction fills.
                    let next =
                        Plan { nonce: self.take_nonce(sender), to: self.address(), ..plan.clone() };
                    plans.extend([next, plan]);
                }
                Workload::Mix if roll >= 0.95 => {
                    let replacement =
                        Plan { tip: plan.tip * 2, to: self.address(), ..plan.clone() };
                    replacements.push_back((plans.len() + replace_after, replacement));
                    plans.push(plan);
                }
                _ => plans.push(plan),
            }
        }
        plans.extend(replacements.into_iter().map(|(_, replacement)| replacement));
        plans
    }

    /// A bad transaction: 24% each with a bad signature, for another chain, unfunded and paying
    /// no fee, 4% oversized.
    fn bad(&mut self) -> Plan {
        let kind = match self.rng.random_range(0..25) {
            0..=5 => Kind::BadSignature,
            6..=11 => Kind::WrongChain,
            12..=17 => Kind::Unfunded,
            18..=23 => Kind::FeeTooLow,
            _ => Kind::Oversized,
        };
        let (signer, nonce) = if kind == Kind::Unfunded {
            (&self.poor[self.rng.random_range(0..self.poor.len())], 0)
        } else {
            (&self.spam[self.rng.random_range(0..self.spam.len())], 1)
        };
        let chain_id = if kind == Kind::WrongChain { self.chain_id + 1 } else { self.chain_id };
        Plan {
            signer: signer.clone(),
            chain_id,
            nonce,
            tip: self.rng.random_range(1..=4),
            to: self.address(),
            validity: vec![],
            kind,
        }
    }

    fn take_nonce(&mut self, sender: usize) -> u64 {
        self.nonces[sender] += 1;
        self.nonces[sender] - 1
    }

    /// A recipient: some sender.
    fn address(&mut self) -> Address {
        self.senders[self.rng.random_range(0..self.senders.len())].address()
    }
}

/// The pool a side builds from.
#[derive(Debug, Clone)]
enum Pool {
    Old(Arc<dyn ExternalTransactionPool>),
    New(Mempool),
}

impl Pool {
    /// The number of pooled transactions.
    fn len(&self) -> usize {
        match self {
            Self::Old(pool) => pool.pool_size().total,
            Self::New(mempool) => mempool.len(),
        }
    }

    /// What the pool does with the held transaction `hash`, if it tells.
    fn status(&self, hash: &TxHash) -> String {
        match self {
            Self::Old(_) => "held".into(),
            Self::New(mempool) => mempool
                .get(hash)
                .map_or_else(|| "held, gone since".into(), |record| format!("{:?}", record.status)),
        }
    }
}

/// One side: a node, and on the new side the ingress in front of it.
struct Side {
    name: &'static str,
    ingress: Option<IngressHandle>,
    /// Where the load goes.
    url: Url,
    pool: Pool,
    // Keeps the node running; dropped after the ingress stops.
    _instance: LocalInstance,
}

impl Side {
    /// Starts the side `flag` runs, and a driver of its chain. Both sides' pools have the same
    /// caps, as far as the old pool's subpools allow.
    async fn start(flag: MempoolFlag, params: &Params) -> eyre::Result<(Self, ChainDriver<Ipc>)> {
        let port = get_available_port();
        let mut node = default_node_config();
        node.rpc.http = true;
        node.rpc.http_addr = Ipv4Addr::LOCALHOST.into();
        node.rpc.http_port = port;
        node.rpc.rpc_max_connections = MAX_CONNECTIONS.into();
        // The new pool's caps: 100k transactions, validity ones apart, 64 per sender.
        node.txpool.pending_max_count = 100_000;
        node.txpool.basefee_max_count = 20_000;
        node.txpool.queued_max_count = 20_000;
        node.txpool.max_account_slots = 64;
        // One build per block, as with one-shot building: the one at the forkchoice update.
        node.builder.interval = Duration::from_secs(60);
        let config = BuilderConfig::for_tests().with_mempool_flag(flag);
        let api = BuilderApiExtensionArgs::from(BuilderApiExtensionConfig::default())
            .with_mempool(Arc::clone(&config.mempool))
            .with_leader(Arc::new(AtomicBool::new(true)));
        let instance = LocalInstanceBuilder::new(config)
            .with_node_config(node)
            .with_db_max_size(params.db_gib << 30)
            .install_ext::<BuilderApiExtension>(api)
            .install_ext::<SendRawTransactionValidityExtension>(
                SendRawTransactionValidityConfig::default(),
            )
            .build()
            .await?;
        let driver = instance
            .driver()
            .await?
            .with_gas_limit(params.gas_limit)
            .with_block_time(params.block_time);
        let node_url = url(port);
        let side = match instance.builder_config().mempool.get() {
            Some(MempoolMode::On(mempool)) => {
                let ingress = Ingress::start(IngressConfig {
                    chain_id: driver.provider().get_chain_id().await?,
                    listen: (Ipv4Addr::LOCALHOST, 0).into(),
                    sequencers: vec![node_url],
                    observers: vec![],
                    signature_mode: ValiditySignatureMode::Off,
                    limits: Limits::DEFAULT,
                })
                .await?;
                let url = url(ingress.local_addr().port());
                let pool = Pool::New(mempool.clone());
                Self { name: "new", ingress: Some(ingress), url, pool, _instance: instance }
            }
            _ => {
                let pool = Pool::Old(instance.pool_handle());
                Self { name: "old", ingress: None, url: node_url, pool, _instance: instance }
            }
        };
        Ok((side, driver))
    }

    /// Waits until the pool holds at most [`DRAINED`] transactions, stops shrinking for
    /// [`STALLED`], or `timeout` passes.
    async fn drain(&self, timeout: Duration) {
        let started = Instant::now();
        let (mut least, mut shrunk) = (usize::MAX, Instant::now());
        loop {
            let len = self.pool.len();
            if len < least {
                (least, shrunk) = (len, Instant::now());
            }
            if len <= DRAINED || shrunk.elapsed() > STALLED || started.elapsed() > timeout {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

fn url(port: u16) -> Url {
    format!("http://127.0.0.1:{port}").parse().expect("a valid URL")
}

/// What the block producer records of a block.
#[derive(Debug)]
struct BlockRow {
    /// When it was built, from the run's start.
    at: Duration,
    number: u64,
    txs: usize,
    gas: u64,
    build: Duration,
    execution: Duration,
    /// The pooled transactions once it was built.
    pool: usize,
}

/// What the generator and the block producer share.
#[derive(Debug, Default)]
struct Shared {
    /// When each transaction in flight or pooled was sent, and in which step.
    sent: DashMap<TxHash, (usize, Instant)>,
    /// Each included transaction's step and time from its send to its block.
    inclusions: Mutex<Vec<(usize, Duration)>>,
    blocks: Mutex<Vec<BlockRow>>,
    stop: AtomicBool,
    /// The process's peak resident memory since the last reset, in kibibytes.
    peak_rss: AtomicU64,
}

impl Shared {
    /// Builds a block every interval until stopped, recording each.
    async fn produce(
        self: Arc<Self>,
        driver: ChainDriver<Ipc>,
        pool: Pool,
        started: Instant,
    ) -> eyre::Result<()> {
        while !self.stop.load(Ordering::Relaxed) {
            let (build, _) = histogram(BUILD_SECONDS);
            let (execution, _) = histogram(EXECUTION_SECONDS);
            let block = driver.build_new_block().await?;
            let built = Instant::now();
            let mut included = Vec::new();
            for hash in block.transactions.hashes() {
                if let Some((_, (step, sent))) = self.sent.remove(&hash) {
                    included.push((step, built.saturating_duration_since(sent)));
                }
            }
            self.inclusions.lock().expect("unpoisoned").extend(included);
            let row = BlockRow {
                at: built - started,
                number: block.header.number,
                // The first transaction is the L1 info deposit.
                txs: block.transactions.len() - 1,
                gas: block.header.gas_used,
                build: Duration::from_secs_f64(histogram(BUILD_SECONDS).0 - build),
                execution: Duration::from_secs_f64(histogram(EXECUTION_SECONDS).0 - execution),
                pool: pool.len(),
            };
            self.blocks.lock().expect("unpoisoned").push(row);
        }
        Ok(())
    }

    /// The blocks built so far, as CSV.
    fn blocks_csv(&self, side: &str, workload: Workload) -> String {
        let mut csv = String::from("side,workload,t_s,number,txs,gas,build_ms,exec_ms,pool");
        for block in self.blocks.lock().expect("unpoisoned").iter() {
            csv.push_str(&format!(
                "\n{side},{workload:?},{:.2},{},{},{},{:.2},{:.2},{}",
                block.at.as_secs_f64(),
                block.number,
                block.txs,
                block.gas,
                ms(block.build),
                ms(block.execution),
                block.pool,
            ));
        }
        csv
    }

    /// Samples the process's resident memory into its peak until stopped.
    async fn sample(self: Arc<Self>) {
        while !self.stop.load(Ordering::Relaxed) {
            self.peak_rss.fetch_max(usage().0, Ordering::Relaxed);
            tokio::time::sleep(SAMPLE_EVERY).await;
        }
    }
}

/// An answer to one transaction.
#[derive(Debug)]
struct Outcome {
    hash: TxHash,
    kind: Kind,
    /// From when it was due to be sent to when its request went out: the generator's lag,
    /// waiting for a connection included.
    lag: Duration,
    /// From when it was due to be sent to its answer.
    latency: Duration,
    /// Why it was refused, or `None` if it was held.
    refusal: Option<String>,
}

impl Outcome {
    fn held_valid(&self) -> bool {
        self.kind == Kind::Valid && self.refusal.is_none()
    }

    /// Whether no verdict came: a timeout or a transport error.
    fn lost(&self) -> bool {
        self.refusal.as_deref().is_some_and(|why| why == "timeout" || why.starts_with("transport"))
    }
}

/// Sends `txs` at `rate`, each when it is due whatever the answers to the earlier ones, with at
/// most `connections` in flight: their answers, and how long the sending took.
async fn send_all(
    client: RpcClient,
    txs: Vec<Tx>,
    rate: u64,
    connections: usize,
    shared: Arc<Shared>,
    step: usize,
) -> (Vec<Outcome>, Duration) {
    let start = Instant::now();
    let slots = Arc::new(Semaphore::new(connections));
    let mut answers = Vec::with_capacity(txs.len());
    for (index, tx) in txs.into_iter().enumerate() {
        let due = start + Duration::from_secs_f64(index as f64 / rate as f64);
        tokio::time::sleep_until(due.into()).await;
        let slot = Arc::clone(&slots).acquire_owned().await.expect("never closed");
        let (client, shared) = (client.clone(), Arc::clone(&shared));
        answers.push(tokio::spawn(async move {
            let hash = keccak256(&tx.raw);
            let lag = due.elapsed();
            shared.sent.insert(hash, (step, due));
            let refusal = submit(&client, &tx).await.err();
            drop(slot);
            if refusal.is_some() {
                shared.sent.remove(&hash);
            }
            Outcome { hash, kind: tx.kind, lag, latency: due.elapsed(), refusal }
        }));
    }
    let sending = start.elapsed();
    let mut outcomes = Vec::with_capacity(answers.len());
    for answer in answers {
        outcomes.push(answer.await.expect("the request task ends"));
    }
    (outcomes, sending)
}

/// Sends `tx` through the method a user would, and answers why it was refused, if it was.
async fn submit(client: &RpcClient, tx: &Tx) -> Result<(), String> {
    let call = async {
        match &tx.validity {
            None => client.request::<_, TxHash>("eth_sendRawTransaction", (&tx.raw,)).await,
            Some(validity) => {
                let options = SendRawTransactionValidityOptions {
                    validity: validity.clone(),
                    validity_signature: None,
                };
                client.request("base_sendRawTransactionValidity", (&tx.raw, options)).await
            }
        }
    };
    match tokio::time::timeout(REQUEST_TIMEOUT, call).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(reason(&error)),
        Err(_) => Err("timeout".into()),
    }
}

/// A refusal's code and message, numbers masked, so refusals group by reason.
fn reason(error: &RpcError<TransportErrorKind>) -> String {
    let (code, message) = match error {
        RpcError::ErrorResp(payload) => (payload.code.to_string(), payload.message.to_string()),
        other => ("transport:".into(), other.to_string()),
    };
    let message: String = message
        .chars()
        .take(120)
        .map(|char| match char {
            '0'..='9' => '#',
            ',' => ';',
            char => char,
        })
        .collect();
    format!("{code} {message}")
}

/// The generator's runtime, shut down without blocking when dropped, as the test's own runtime
/// does not allow blocking.
#[derive(Debug)]
struct Generator(Option<Runtime>);

impl Drop for Generator {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

/// One step's results.
#[derive(Debug)]
struct Step {
    rate: u64,
    sent: usize,
    valid: usize,
    sending: Duration,
    held: usize,
    held_valid: usize,
    errors: usize,
    lags: Vec<Duration>,
    latencies: Vec<Duration>,
    /// The bad transactions held and the transactions refused, by kind and reason.
    reasons: BTreeMap<(Kind, String), usize>,
    inclusions: Vec<Duration>,
    /// Transactions the blocks included while the step sent, per second.
    included_per_s: f64,
    blocks: Vec<(usize, u64, Duration, Duration, usize)>,
    rss_peak: u64,
    rss_end: u64,
    cpu: f64,
}

impl Step {
    const HEADER: &str = "side,mode,workload,step,target_tx_s,sent,valid,send_s,offered_tx_s,\
        accepted_tx_s,accepted_valid_pct,lag_p99_ms,lat_p50_ms,lat_p99_ms,lat_p999_ms,lat_max_ms,\
        refused,errors,included,included_tx_s,incl_p50_ms,incl_p99_ms,blocks,txs_per_block,\
        gas_per_block,build_p50_ms,build_p99_ms,exec_p50_ms,pool_max,pool_end,rss_peak_mb,\
        rss_end_mb,cpu_pct,saturated";

    /// Whether the side could not keep up: under 90% of the valid transactions held, a p99
    /// answer over a second, or over 5% of the transactions lost or valid ones refused.
    fn saturated(&self) -> bool {
        self.held_valid * 10 < self.valid * 9
            || percentile(&self.latencies, 99.0) > Duration::from_secs(1)
            || (self.errors + self.valid - self.held_valid) * 20 > self.sent
    }

    fn csv(&self, side: &str, mode: Mode, workload: Workload, step: usize) -> String {
        let blocks = self.blocks.len().max(1);
        let mut builds: Vec<_> = self.blocks.iter().map(|block| block.2).collect();
        let mut executions: Vec<_> = self.blocks.iter().map(|block| block.3).collect();
        builds.sort();
        executions.sort();
        let seconds = self.sending.as_secs_f64();
        format!(
            "{side},{mode:?},{workload:?},{step},{},{},{},{seconds:.2},{:.0},{:.0},{:.1},{:.2},\
             {:.2},{:.2},{:.2},{:.2},{},{},{},{:.0},{:.0},{:.0},{},{},{},{:.1},{:.1},{:.1},{},{},{},\
             {},{:.0},{}",
            self.rate,
            self.sent,
            self.valid,
            self.sent as f64 / seconds,
            self.held as f64 / seconds,
            100.0 * self.held_valid as f64 / self.valid.max(1) as f64,
            ms(percentile(&self.lags, 99.0)),
            ms(percentile(&self.latencies, 50.0)),
            ms(percentile(&self.latencies, 99.0)),
            ms(percentile(&self.latencies, 99.9)),
            ms(self.latencies.last().copied().unwrap_or_default()),
            self.sent - self.held,
            self.errors,
            self.inclusions.len(),
            self.included_per_s,
            ms(percentile(&self.inclusions, 50.0)),
            ms(percentile(&self.inclusions, 99.0)),
            self.blocks.len(),
            self.blocks.iter().map(|block| block.0).sum::<usize>() / blocks,
            self.blocks.iter().map(|block| block.1).sum::<u64>() / blocks as u64,
            ms(percentile(&builds, 50.0)),
            ms(percentile(&builds, 99.0)),
            ms(percentile(&executions, 50.0)),
            self.blocks.iter().map(|block| block.4).max().unwrap_or_default(),
            self.blocks.last().map_or(0, |block| block.4),
            self.rss_peak / 1024,
            self.rss_end / 1024,
            self.cpu,
            self.saturated(),
        )
    }
}

/// Runs the ramp of `mode` and `workload` on the side `flag` runs, prints a row per step and
/// writes the steps, the reasons and the blocks as CSV.
async fn ramp(flag: MempoolFlag, mode: Mode, workload: Workload) -> eyre::Result<()> {
    let params = Params::from_env(mode);
    println!("{mode:?} {workload:?} {params:?}");
    let (mut side, driver) = Side::start(flag, &params).await?;
    let provider: RootProvider<Base> = driver.provider().clone();
    let mut accounts = Accounts::fund(&driver, &params, workload).await?;
    let label = format!("{mode:?}_{workload:?}_{}", side.name).to_lowercase();
    let csv = |name: &str| params.out.join(format!("{label}_{name}.csv"));
    let shared = Arc::new(Shared::default());
    let started = Instant::now();
    let producer = tokio::spawn(Arc::clone(&shared).produce(driver, side.pool.clone(), started));
    let sampler = tokio::spawn(Arc::clone(&shared).sample());
    let generator = Generator(Some(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(params.generator_threads)
            .thread_name("load-generator")
            .enable_all()
            .build()?,
    ));
    let client = RpcClient::builder().http(side.url.clone());

    let mut steps = format!("{}\n", Step::HEADER);
    let mut reasons = String::from("side,mode,workload,step,kind,reason,count\n");
    println!("{}", Step::HEADER);
    let mut total = 0;
    for (step, &rate) in params.rates.iter().enumerate() {
        let count = ((rate as f64 * params.step.as_secs_f64()) as u64).min(params.step_max_txs);
        if total + count > params.max_txs {
            println!("stopping: the next step would pass {} transactions", params.max_txs);
            break;
        }
        let head = provider.get_block_number().await?;
        let plans = accounts.plan(count as usize, workload, head, rate, params.block_time);
        let txs = tokio::task::block_in_place(|| Plan::sign_all(&plans));
        drop(plans);
        let sent = txs.len();
        let valid = txs.iter().filter(|tx| tx.kind == Kind::Valid).count();
        total += sent as u64;

        let (rss, cpu) = usage();
        shared.peak_rss.store(rss, Ordering::Relaxed);
        let (begin, window) = (started.elapsed(), Instant::now());
        let send =
            send_all(client.clone(), txs, rate, params.connections, Arc::clone(&shared), step);
        let runtime = generator.0.as_ref().expect("running");
        let (outcomes, sending) = runtime.spawn(send).await?;
        side.drain(params.drain).await;
        let (rss_end, cpu_end) = usage();
        let end = started.elapsed();

        let blocks = shared.blocks.lock().expect("unpoisoned");
        let sending_until = begin + sending;
        let included_while_sending: usize = blocks
            .iter()
            .filter(|block| block.at >= begin && block.at <= sending_until)
            .map(|block| block.txs)
            .sum();
        let mut result = Step {
            rate,
            sent,
            valid,
            sending,
            held: outcomes.iter().filter(|outcome| outcome.refusal.is_none()).count(),
            held_valid: outcomes.iter().filter(|outcome| outcome.held_valid()).count(),
            errors: outcomes.iter().filter(|outcome| outcome.lost()).count(),
            lags: outcomes.iter().map(|outcome| outcome.lag).collect(),
            latencies: outcomes.iter().map(|outcome| outcome.latency).collect(),
            reasons: BTreeMap::new(),
            inclusions: shared
                .inclusions
                .lock()
                .expect("unpoisoned")
                .iter()
                .filter(|(of, _)| *of == step)
                .map(|(_, latency)| *latency)
                .collect(),
            included_per_s: included_while_sending as f64 / sending.as_secs_f64(),
            blocks: blocks
                .iter()
                .filter(|block| block.at >= begin && block.at <= end)
                .map(|block| (block.txs, block.gas, block.build, block.execution, block.pool))
                .collect(),
            rss_peak: shared.peak_rss.load(Ordering::Relaxed).max(rss_end),
            rss_end,
            cpu: 100.0 * (cpu_end - cpu) / window.elapsed().as_secs_f64(),
        };
        drop(blocks);
        for outcome in &outcomes {
            let why = match &outcome.refusal {
                Some(why) => why.clone(),
                None if outcome.kind == Kind::Valid => continue,
                None => format!("held: {}", side.pool.status(&outcome.hash)),
            };
            *result.reasons.entry((outcome.kind, why)).or_default() += 1;
        }
        result.lags.sort();
        result.latencies.sort();
        result.inclusions.sort();
        let row = result.csv(side.name, mode, workload, step);
        println!("{row}");
        for ((kind, why), count) in &result.reasons {
            println!("  {kind:?} {count}: {why}");
            reasons.push_str(&format!(
                "{},{mode:?},{workload:?},{step},{kind:?},{why},{count}\n",
                side.name
            ));
        }
        steps.push_str(&row);
        steps.push('\n');
        std::fs::write(csv("steps"), &steps)?;
        std::fs::write(csv("reasons"), &reasons)?;
        std::fs::write(csv("blocks"), shared.blocks_csv(side.name, workload))?;
        if producer.is_finished() {
            println!("stopping: the node stopped building blocks");
            break;
        }
        if mode == Mode::Burst && result.saturated() {
            println!("saturated at {rate} tx/s offered");
            break;
        }
    }

    shared.stop.store(true, Ordering::Relaxed);
    drop(generator);
    sampler.await?;
    let produced = producer.await?;
    std::fs::write(csv("blocks"), shared.blocks_csv(side.name, workload))?;
    if let Some(ingress) = side.ingress.take() {
        ingress.stop().await;
    }
    produced
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "load test: run by hand, one per process, in an optimized build"]
async fn burst_old() -> eyre::Result<()> {
    ramp(MempoolFlag::Off, Mode::Burst, Workload::Mix).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "load test: run by hand, one per process, in an optimized build"]
async fn burst_new() -> eyre::Result<()> {
    ramp(MempoolFlag::On, Mode::Burst, Workload::Mix).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "load test: run by hand, one per process, in an optimized build"]
async fn sustained_old() -> eyre::Result<()> {
    ramp(MempoolFlag::Off, Mode::Sustained, Workload::Mix).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "load test: run by hand, one per process, in an optimized build"]
async fn sustained_new() -> eyre::Result<()> {
    ramp(MempoolFlag::On, Mode::Sustained, Workload::Mix).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "load test: run by hand, one per process, in an optimized build"]
async fn spam_old() -> eyre::Result<()> {
    ramp(MempoolFlag::Off, Mode::Burst, Workload::Spam).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "load test: run by hand, one per process, in an optimized build"]
async fn spam_new() -> eyre::Result<()> {
    ramp(MempoolFlag::On, Mode::Burst, Workload::Spam).await
}
