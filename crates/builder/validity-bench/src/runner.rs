//! Orchestrates one benchmark run: setup, load, driven builds, and output.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::{Address, B256, keccak256};
use alloy_signer_local::PrivateKeySigner;
use base_execution_txpool::BasePooledTransaction;
use base_test_utils::DEVNET_CHAIN_ID;
use eyre::{Result, bail};
use metrics_exporter_prometheus::PrometheusBuilder;
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use reth_node_metrics::recorder::try_install_prometheus_recorder_with_builder;
use reth_storage_api::StateProviderFactory as _;
use reth_transaction_pool::TransactionPool;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::{
    BenchArgs, BenchGenesis, BenchNode, BuildRecord, Churn, DENIM_SLOT_MILLIS, FundedAccounts,
    GateFlipper, GateKind, IncludedValidity, InjectPath, InsertOutcome, KeyRole, LoadReport,
    MachineInfo, NonceReader, Occupancy, OrdinaryTraffic, Percentiles, PhaseReport, PoolInserter,
    ProcessSample, RpcSubmitter, RssSampler, SeedStream, SetupReport, Summary, TxClass,
    ValidityIngress, ValidityTracking, ValidityTx, Workload,
};

/// Worker threads of the runtime churn runs on.
pub const CHURN_WORKERS: usize = 4;

/// Default log filter: benchmark progress plus node warnings.
pub const DEFAULT_LOG_FILTER: &str = "warn,base_validity_bench=info";

/// Quantiles the Prometheus recorder renders for every histogram.
pub const METRIC_QUANTILES: [f64; 7] = [0.0, 0.5, 0.9, 0.95, 0.99, 0.999, 1.0];

/// Block built while the initial load is admitted: the first block after genesis.
pub const LOAD_BLOCK: u64 = 1;

/// One benchmark run.
///
/// Owns the temporary data directory, so callers drop the run only after the Tokio runtime that
/// drove it has shut down and every node task has released the database.
#[derive(Debug)]
pub struct ValidityBench {
    args: BenchArgs,
    temp_datadir: Option<tempfile::TempDir>,
}

/// Senders of every role.
#[derive(Debug)]
pub struct BenchSigners {
    /// Senders of the initial load.
    pub validity: Arc<Vec<PrivateKeySigner>>,
    /// Senders of churn inserts.
    pub churn: Arc<Vec<PrivateKeySigner>>,
    /// Senders of ordinary traffic.
    pub ordinary: Arc<Vec<PrivateKeySigner>>,
    /// Balance-gate accounts.
    pub gates: Vec<PrivateKeySigner>,
    /// Gate flipper.
    pub flipper: PrivateKeySigner,
}

impl BenchSigners {
    /// Derives every sender the run needs.
    pub fn derive(args: &BenchArgs, workload: &Workload) -> Self {
        let stream = SeedStream::new(args.workload.seed);
        let ordinary =
            if args.traffic.ordinary_tps > 0.0 { args.traffic.ordinary_senders } else { 0 };
        Self {
            validity: Arc::new(stream.signers(KeyRole::Validity, args.workload.validity_txs)),
            churn: Arc::new(stream.signers(KeyRole::Churn, args.churn_senders())),
            ordinary: Arc::new(stream.signers(KeyRole::Ordinary, ordinary)),
            gates: if workload.layout.gate_kind == GateKind::Balance {
                stream.signers(KeyRole::Gate, workload.layout.gate_count())
            } else {
                Vec::new()
            },
            flipper: stream.signer(KeyRole::Flipper, 0),
        }
    }
}

impl ValidityBench {
    /// Creates a run for `args`.
    pub const fn new(args: BenchArgs) -> Self {
        Self { args, temp_datadir: None }
    }

    /// Installs a compact stderr logger honoring `RUST_LOG`.
    pub fn init_tracing() {
        let filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .try_init();
    }

    /// Runs the benchmark and writes its output, returning the summary. Fails after writing
    /// output when the run aborted.
    pub async fn run(&mut self) -> Result<Summary> {
        let args = self.args.clone();
        args.validate()?;
        let output_dir = args.output.output_dir.clone().unwrap_or_else(|| {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            PathBuf::from("target/validity-bench").join(now.to_string())
        });
        fs::create_dir_all(&output_dir)?;
        // Installed before the node so reth's launch reuses this recorder, which adds reth's
        // `reth_` prefix, instead of installing its own.
        let prometheus = try_install_prometheus_recorder_with_builder(
            PrometheusBuilder::new().set_quantiles(&METRIC_QUANTILES)?,
        )?;
        prometheus.spawn_upkeep();
        // A private pool leaves rayon's global pool for reth to size at launch.
        let work = rayon::ThreadPoolBuilder::new()
            .thread_name(|index| format!("validity-bench-{index}"))
            .build()?;
        let rss = RssSampler::start();
        let process_start = ProcessSample::now();
        let machine = MachineInfo::collect();
        if machine.debug_build {
            warn!("debug build: latencies are not representative, use --release");
        }
        info!(output = %output_dir.display(), validity_txs = args.workload.validity_txs, "starting");

        let mut setup = SetupReport::default();
        let started = Instant::now();
        let workload = Arc::new(Workload::new(args.workload.clone(), DEVNET_CHAIN_ID));
        let signers = work.install(|| BenchSigners::derive(&args, &workload));
        setup.keys = signers.validity.len()
            + signers.churn.len()
            + signers.ordinary.len()
            + signers.gates.len()
            + 1;
        setup.key_derivation_ms = started.elapsed().as_secs_f64() * 1e3;
        info!(keys = setup.keys, ms = setup.key_derivation_ms, "derived keys");

        let addresses = |signers: &[PrivateKeySigner]| -> Vec<Address> {
            work.install(|| signers.par_iter().map(|signer| signer.address()).collect())
        };
        let genesis = BenchGenesis::build(
            &args.workload,
            &workload.layout,
            FundedAccounts {
                validity: &addresses(&signers.validity),
                churn: &addresses(&signers.churn),
                ordinary: &addresses(&signers.ordinary),
                flipper: signers.flipper.address(),
            },
        )?;
        setup.genesis_accounts = genesis.accounts;
        setup.genesis_alloc_ms = genesis.alloc_ms;
        setup.chain_spec_ms = genesis.chain_spec_ms;
        info!(
            accounts = genesis.accounts,
            alloc_ms = genesis.alloc_ms,
            chain_spec_ms = genesis.chain_spec_ms,
            "built genesis"
        );

        let started = Instant::now();
        let txs = work.install(|| workload.initial_load(&signers.validity, LOAD_BLOCK))?;
        setup.signing_ms = started.elapsed().as_secs_f64() * 1e3;
        setup.signing_tps = txs.len() as f64 / started.elapsed().as_secs_f64().max(1e-9);
        info!(txs = txs.len(), ms = setup.signing_ms, "signed validity transactions");

        let (datadir, temp) = match &args.output.datadir {
            Some(path) => {
                if path.exists() {
                    bail!("--datadir {} already exists", path.display());
                }
                fs::create_dir_all(path)?;
                (path.clone(), None)
            }
            None => {
                let temp = tempfile::Builder::new().prefix("validity-bench-").tempdir()?;
                if args.output.keep_datadir {
                    (temp.keep(), None)
                } else {
                    (temp.path().to_path_buf(), Some(temp))
                }
            }
        };
        self.temp_datadir = temp;
        let started = Instant::now();
        let mut node = BenchNode::launch(&args, Arc::clone(&genesis.chain_spec), &datadir).await?;
        drop(genesis);
        setup.node_launch_ms = started.elapsed().as_secs_f64() * 1e3;
        info!(ms = setup.node_launch_ms, datadir = %datadir.display(), "launched node");

        let pool = node.launched.handle.node.pool.clone();
        let occupancy = {
            let pool = pool.clone();
            move || Occupancy::of(pool.pool_size(), pool.validity_pool_occupancy())
        };
        let ingress = ValidityIngress {
            max_predicates: args.builder.validity_max_predicates,
            max_expiry_secs: args.workload.max_validity_expiry_secs,
            block_interval_millis: DENIM_SLOT_MILLIS,
            signature_mode: args.builder.validity_signature_mode,
        };
        let origin = args.workload.validity_origin.pool_origin();

        let mut load = Self::load(&args, &workload, &txs, &pool, &node, ingress, &work).await?;
        load.occupancy = occupancy();
        load.evicted_after_load =
            load.insert.accepted.saturating_sub(load.occupancy.validity as u64);
        load.unexpected = load.ingress_rejections.total() > 0
            || load.insert.rejections.total() > 0
            || load.evicted_after_load > 0;
        info!(
            accepted = load.insert.accepted,
            ingress_rejected = load.ingress_rejections.total(),
            pool_rejected = load.insert.rejections.total(),
            evicted = load.evicted_after_load,
            occupancy = load.occupancy.validity,
            tps = load.insert_tps,
            "loaded validity pool"
        );
        let accepted: HashSet<B256> = load.insert.accepted_hashes.iter().copied().collect();
        let live = Arc::new(Mutex::new(
            txs.iter().map(|tx| accepted.contains(&tx.hash).then_some((tx.hash, 0))).collect(),
        ));
        let validity_hashes = Arc::new(RwLock::new(accepted));
        drop(txs);

        let mut aborted = None;
        if load.unexpected && !args.workload.allow_rejections {
            aborted = Some(format!(
                "initial load saw {} ingress rejections, {} pool rejections, {} evictions; rerun \
                 with --allow-rejections to continue anyway",
                load.ingress_rejections.total(),
                load.insert.rejections.total(),
                load.evicted_after_load
            ));
        }

        let head = Arc::new(AtomicU64::new(node.head.number));
        let cancel = CancellationToken::new();
        let traffic = (aborted.is_none() && args.traffic.ordinary_tps > 0.0)
            .then(|| -> Result<_> {
                let rpc = (args.traffic.ordinary_via == InjectPath::Rpc)
                    .then(|| RpcSubmitter::new(&node.rpc_url))
                    .transpose()?;
                let task = OrdinaryTraffic {
                    workload: Arc::clone(&workload),
                    senders: Arc::clone(&signers.ordinary),
                    args: args.traffic.clone(),
                };
                Ok(tokio::spawn(task.run(pool.clone(), rpc, cancel.clone())))
            })
            .transpose()?;
        // Churn runs on a runtime of its own: a slot's inserts and signing keep its workers busy
        // for hundreds of milliseconds, which must not delay the driver standing in for the
        // consensus client.
        let churn_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(CHURN_WORKERS)
            .thread_name("bench-churn")
            .enable_all()
            .build()?;
        let included = IncludedValidity::default();
        let churn = (aborted.is_none() && Churn::enabled(&args.churn)).then(|| {
            let task = Churn {
                workload: Arc::clone(&workload),
                validity_signers: Arc::clone(&signers.validity),
                churn_signers: Arc::clone(&signers.churn),
                args: args.churn.clone(),
                ingress,
                origin,
                slot: Duration::from_millis(args.driver.slot_ms),
                head: Arc::clone(&head),
                hashes: Arc::clone(&validity_hashes),
                live: Arc::clone(&live),
                nonces: args.churn.topup_recycle.then(|| {
                    let provider = node.launched.handle.node.provider.clone();
                    NonceReader(Arc::new(move |address| {
                        provider
                            .latest()
                            .ok()
                            .and_then(|state| state.account_nonce(&address).ok().flatten())
                            .unwrap_or_default()
                    }))
                }),
                included: Arc::clone(&included),
            };
            let occupancy = occupancy.clone();
            churn_runtime.spawn(task.run(
                pool.clone(),
                move || occupancy().validity,
                cancel.clone(),
            ))
        });

        let mut flipper =
            GateFlipper::new(Arc::clone(&workload), signers.flipper.clone(), signers.gates.clone());
        let mut records = Vec::new();
        let mut measured_started = None;
        if aborted.is_none() {
            let slot = Duration::from_millis(args.driver.slot_ms);
            let first_slot = tokio::time::Instant::now() + slot;
            let mut last_slot = None;
            for index in 0..args.total_builds() {
                let warmup = index < args.driver.warmup;
                if !warmup {
                    let started = *measured_started.get_or_insert_with(Instant::now);
                    if args.duration_limit().is_some_and(|limit| started.elapsed() >= limit) {
                        break;
                    }
                }
                let now = tokio::time::Instant::now();
                let slot_number = if now <= first_slot {
                    0
                } else {
                    (now - first_slot).as_nanos().div_ceil(slot.as_nanos()) as u64
                };
                let boundary = first_slot + slot * slot_number as u32;
                tokio::time::sleep_until(boundary).await;
                let skipped_slots =
                    last_slot.map_or(0, |last: u64| slot_number.saturating_sub(last + 1));
                last_slot = Some(slot_number);
                let step = Self::build_once(
                    &args,
                    &mut node,
                    &pool,
                    &occupancy,
                    &mut flipper,
                    &ValidityTracking {
                        admitted: Arc::clone(&validity_hashes),
                        included: Arc::clone(&included),
                    },
                    boundary.into_std(),
                )
                .await;
                match step {
                    Ok(mut record) => {
                        record.index = index;
                        record.warmup = warmup;
                        record.skipped_slots = skipped_slots;
                        head.store(node.head.number, Ordering::Relaxed);
                        info!(
                            block = record.block,
                            warmup,
                            gossip_ready_ms = record.gossip_ready_ms,
                            ready_ms = ?record.ready_ms,
                            txs = record.tx_count,
                            validity_included = record.validity_included,
                            validity_pool = record.occupancy_before.validity,
                            "built block"
                        );
                        records.push(record);
                    }
                    Err(error) => {
                        warn!(error = %error, index, "build failed; stopping");
                        aborted = Some(format!("build {index} failed: {error:#}"));
                        break;
                    }
                }
            }
        }
        let measured_wall_s =
            measured_started.map_or(0.0, |started| started.elapsed().as_secs_f64());
        cancel.cancel();
        let traffic = match traffic {
            Some(task) => Some(task.await?),
            None => None,
        };
        let churn = match churn {
            Some(task) => Some(task.await?),
            None => None,
        };
        churn_runtime.shutdown_background();

        let metrics = prometheus.handle().render();
        let process_end = ProcessSample::now();
        let rss = rss.finish();
        let summary = Summary {
            config: Summary::config_of(&args),
            seed: args.workload.seed,
            machine,
            setup,
            load,
            warmup: PhaseReport::of(records.iter().filter(|record| record.warmup)),
            measured: PhaseReport::of(records.iter().filter(|record| !record.warmup)),
            deadline_ms: args.driver.deadline_ms,
            traffic,
            churn,
            flips_accepted: flipper.submitted.len(),
            flip_rejections: flipper.rejections.clone(),
            memory: Summary::memory(&rss, &process_end),
            cpu_total_ms: process_end.cpu_ms_since(&process_start),
            measured_wall_s,
            metrics: Summary::selected_metrics(&metrics),
            aborted,
        };
        summary.write(&output_dir, &records, &rss, &metrics)?;
        println!("{}", summary.markdown());
        info!(output = %output_dir.display(), "wrote results");
        // Release every pool handle so the node's providers close before the datadir goes.
        drop((pool, occupancy, flipper));
        if let Err(error) = node.shutdown().await {
            warn!(error = %error, "node shutdown did not complete cleanly");
        }
        if let Some(reason) = &summary.aborted {
            bail!("run aborted: {reason}");
        }
        Ok(summary)
    }

    /// Admits the initial load through the configured path.
    async fn load<P>(
        args: &BenchArgs,
        workload: &Workload,
        txs: &[ValidityTx],
        pool: &P,
        node: &BenchNode,
        ingress: ValidityIngress,
        work: &rayon::ThreadPool,
    ) -> Result<LoadReport>
    where
        P: TransactionPool<Transaction = BasePooledTransaction>,
    {
        let mut load = LoadReport {
            classes: work.install(|| Self::classes(workload, txs.len() as u64)),
            ..Default::default()
        };
        let insert = match args.workload.validity_inject {
            InjectPath::Pool => {
                let started = Instant::now();
                let admitted: Vec<_> = work
                    .install(|| txs.par_iter().map(|tx| ingress.admit(tx, LOAD_BLOCK)).collect());
                let mut ready = Vec::with_capacity(admitted.len());
                for result in admitted {
                    match result {
                        Ok(tx) => ready.push(tx),
                        Err((label, message)) => load.ingress_rejections.record(label, || message),
                    }
                }
                load.ingress_ms = started.elapsed().as_secs_f64() * 1e3;
                load.ingress_accepted = ready.len() as u64;
                PoolInserter {
                    origin: args.workload.validity_origin.pool_origin(),
                    batch: args.workload.insert_batch,
                    concurrency: args.workload.insert_concurrency,
                }
                .insert(pool, ready)
                .await
            }
            InjectPath::Rpc => {
                RpcSubmitter::new(&node.rpc_url)?
                    .insert_validity(txs, args.workload.insert_concurrency)
                    .await
            }
        };
        load.insert_latency_ms = Percentiles::of(insert.latencies_ms.clone());
        load.insert_tps = insert.accepted as f64 / (insert.wall_ms / 1e3).max(1e-9);
        load.insert = InsertOutcome { latencies_ms: Vec::new(), ..insert };
        Ok(load)
    }

    /// Counts transactions per eligibility class.
    fn classes(workload: &Workload, count: u64) -> BTreeMap<String, u64> {
        let classes: Vec<TxClass> =
            (0..count).into_par_iter().map(|index| workload.class(index)).collect();
        let mut counts = BTreeMap::new();
        for class in classes {
            let name = match class {
                TxClass::Eligible => "eligible".to_owned(),
                TxClass::Phase(phase) => format!("phase_{phase}"),
                TxClass::Dormant => "dormant".to_owned(),
            };
            *counts.entry(name).or_default() += 1;
        }
        counts
    }

    /// Drives one block: flips due for it, FCU with attributes, the ready hint, `getPayload`,
    /// and import.
    async fn build_once<P>(
        args: &BenchArgs,
        node: &mut BenchNode,
        pool: &P,
        occupancy: &impl Fn() -> Occupancy,
        flipper: &mut GateFlipper,
        validity: &ValidityTracking,
        boundary: Instant,
    ) -> Result<BuildRecord>
    where
        P: TransactionPool<Transaction = BasePooledTransaction>,
    {
        let block = node.head.number + 1;
        let flips_submitted = flipper.submit_due(pool, block).await?;
        let occupancy_before = occupancy();
        let cpu_before = ProcessSample::now();
        let build = node.start_build().await?;
        let ready =
            node.wait_ready(&build, Duration::from_millis(args.driver.ready_timeout_ms)).await;
        let envelope = node.get_payload(build.payload_id).await?;
        let gossip_ready = build.sent_at.elapsed();
        let payload = &envelope.execution_payload.payload_inner.payload_inner.payload_inner;
        let hashes: Vec<B256> = payload.transactions.iter().map(keccak256).collect();
        let validity_included = {
            let set = validity.admitted.read();
            let included: Vec<B256> =
                hashes.iter().filter(|hash| set.contains(*hash)).copied().collect();
            let count = included.len();
            validity.included.lock().extend(included);
            count
        };
        let flips_included = hashes.iter().filter(|hash| flipper.submitted.contains(hash)).count();
        let (tx_count, gas_used, gas_limit) =
            (payload.transactions.len(), payload.gas_used, payload.gas_limit);
        let import = node.import(envelope).await?;
        let total = build.sent_at.elapsed();
        let cpu_after = ProcessSample::now();
        let (cpu_user_ms, cpu_sys_ms) = cpu_after.cpu_ms_since(&cpu_before);
        let ms = |duration: Duration| duration.as_secs_f64() * 1e3;
        let gossip_ready_ms = ms(gossip_ready);
        Ok(BuildRecord {
            block,
            slot_lag_ms: ms(build.sent_at.saturating_duration_since(boundary)),
            fcu_call_ms: ms(build.returned_at - build.sent_at),
            ready_ms: ready.map(|at| ms(at - build.sent_at)),
            gossip_ready_ms,
            missed_deadline: gossip_ready_ms > args.driver.deadline_ms as f64,
            new_payload_ms: import.new_payload_ms,
            head_fcu_ms: import.fcu_ms,
            total_ms: ms(total),
            tx_count,
            validity_included,
            flips_included,
            flips_submitted,
            gas_used,
            gas_limit,
            occupancy_before,
            occupancy_after: occupancy(),
            cpu_user_ms,
            cpu_sys_ms,
            rss_bytes: cpu_after.rss_bytes,
            ..Default::default()
        })
    }
}
