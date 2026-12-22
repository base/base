//! Command-line configuration for the validity-pool benchmark.

use std::{fmt, path::PathBuf, str::FromStr, time::Duration};

use base_builder_cli::Args as BuilderArgs;
use base_execution_txpool::DEFAULT_MAX_VALIDITY_EXPIRY_SECS;
use clap::{Args, Parser, ValueEnum};
use eyre::{Result, bail, eyre};
use reth_node_core::args::{EngineArgs, TxPoolArgs};
use serde::Serialize;

/// Base mainnet's chain-config genesis gas limit, used as the default block gas limit.
pub const DEFAULT_BENCH_GAS_LIMIT: u64 = 30_000_000;

/// Denim's L2 block interval in milliseconds.
pub const DENIM_SLOT_MILLIS: u64 = 200;

/// Mainnet cap on validity predicates per validity transaction.
pub const MAX_BENCH_PREDICATES: usize = 16;

/// Predicate counts drawn from when `--predicates mixed` is selected.
pub const MIXED_PREDICATE_COUNTS: [usize; 4] = [1, 4, 8, 16];

/// Full benchmark command line: workload, driver, and the production builder, pool, and engine
/// flags with their production defaults.
#[derive(Debug, Clone, Parser)]
#[command(name = "validity-bench")]
pub struct BenchArgs {
    /// Validity workload shape.
    #[command(flatten)]
    pub workload: WorkloadArgs,
    /// Block-production driver.
    #[command(flatten)]
    pub driver: DriverArgs,
    /// Ordinary (non-validity) traffic during the run.
    #[command(flatten)]
    pub traffic: TrafficArgs,
    /// Concurrent validity-pool churn during the run.
    #[command(flatten)]
    pub churn: ChurnArgs,
    /// Output and data locations.
    #[command(flatten)]
    pub output: OutputArgs,
    /// Production builder flags (`base-builder`), including the rollup and validity-pool limits.
    #[command(flatten)]
    pub builder: BuilderArgs,
    /// Production reth transaction-pool flags.
    #[command(flatten)]
    pub txpool: TxPoolArgs,
    /// Production reth engine flags.
    #[command(flatten)]
    pub engine: EngineArgs,
}

/// Validity workload knobs. Everything generated from them is deterministic in `--seed`.
#[derive(Debug, Clone, Args, Serialize)]
pub struct WorkloadArgs {
    /// Seed for every generated key, fee, predicate, and class assignment.
    #[arg(long = "seed", default_value_t = 1)]
    pub seed: u64,
    /// Validity transactions loaded into the pool before the first build, one per sender.
    #[arg(long = "validity-txs", default_value_t = 10_000)]
    pub validity_txs: usize,
    /// Predicates per validity transaction, including the block-number deadline: 1 to 16, or
    /// `mixed` to draw each transaction's count from 1, 4, 8, and 16.
    #[arg(long = "predicates", default_value = "4")]
    pub predicates: PredicateCount,
    /// Whether filler predicates share a few watched locations or each watch distinct ones.
    #[arg(long = "diversity", value_enum, default_value_t = Diversity::Shared)]
    pub diversity: Diversity,
    /// Distinct watched locations per predicate kind in `shared` diversity.
    #[arg(long = "shared-locations", default_value_t = 16)]
    pub shared_locations: usize,
    /// Fraction of validity transactions whose gate is open at genesis.
    #[arg(long = "eligible-fraction", default_value_t = 0.1)]
    pub eligible_fraction: f64,
    /// Eligibility phase `ON:OFF:FRACTION`: FRACTION of the pool is gated closed at genesis,
    /// opened by an ordinary transaction included in block ON (the builder wakes the class
    /// within that block) and closed again in block OFF (`never` keeps it open). Repeatable.
    #[arg(long = "flip")]
    pub flips: Vec<FlipPhase>,
    /// Gates per eligibility class; transactions in a class are spread over its gates.
    #[arg(long = "gates-per-phase", default_value_t = 1)]
    pub gates_per_phase: usize,
    /// State kind backing each eligibility gate.
    #[arg(long = "gate-kind", value_enum, default_value_t = GateKind::Storage)]
    pub gate_kind: GateKind,
    /// Non-zero calldata bytes carried by each validity transaction.
    #[arg(long = "calldata-bytes", default_value_t = 0)]
    pub calldata_bytes: usize,
    /// Latest block, relative to the block being built at admission, through which each
    /// validity transaction stays includable.
    #[arg(long = "deadline-blocks", default_value_t = 300)]
    pub deadline_blocks: u64,
    /// Earliest relative deadline; deadlines are spread uniformly between this and
    /// `--deadline-blocks`. Defaults to `--deadline-blocks` (no spread).
    #[arg(long = "deadline-min-blocks")]
    pub deadline_min_blocks: Option<u64>,
    /// Ingress validity window in seconds, as `base_sendRawTransactionValidity` enforces.
    #[arg(long = "max-validity-expiry-secs", default_value_t = DEFAULT_MAX_VALIDITY_EXPIRY_SECS)]
    pub max_validity_expiry_secs: u64,
    /// Chain gas limit written into genesis and requested in every payload attribute.
    #[arg(long = "gas-limit", default_value_t = DEFAULT_BENCH_GAS_LIMIT)]
    pub gas_limit: u64,
    /// Minimum base fee carried in the payload attributes, in wei.
    #[arg(long = "min-base-fee", default_value_t = 0)]
    pub min_base_fee: u64,
    /// `maxFeePerGas` of every validity transaction, in wei.
    #[arg(long = "max-fee-per-gas", default_value_t = 100_000_000_000)]
    pub max_fee_per_gas: u128,
    /// Lowest validity priority fee, in wei; fees are spread uniformly up to the maximum.
    #[arg(long = "priority-fee-min", default_value_t = 1_000_000)]
    pub priority_fee_min: u128,
    /// Highest validity priority fee, in wei.
    #[arg(long = "priority-fee-max", default_value_t = 100_000_000)]
    pub priority_fee_max: u128,
    /// Pool origin used for direct validity inserts.
    #[arg(long = "validity-origin", value_enum, default_value_t = InsertOrigin::Private)]
    pub validity_origin: InsertOrigin,
    /// How validity transactions are injected.
    #[arg(long = "validity-inject", value_enum, default_value_t = InjectPath::Pool)]
    pub validity_inject: InjectPath,
    /// Transactions per `add_transactions` call on the direct pool path.
    #[arg(long = "insert-batch", default_value_t = 1024)]
    pub insert_batch: usize,
    /// Pool insert batches (direct path) or JSON-RPC requests (RPC path) in flight at once.
    #[arg(long = "insert-concurrency", default_value_t = 4)]
    pub insert_concurrency: usize,
    /// Continue when the initial load sees rejections or evictions instead of failing.
    #[arg(long = "allow-rejections", default_value_t = false)]
    pub allow_rejections: bool,
    /// Genesis timestamp in seconds; block timestamps follow the Denim schedule from it.
    #[arg(long = "genesis-timestamp", default_value_t = 1)]
    pub genesis_timestamp: u64,
}

/// Block-production driver knobs.
#[derive(Debug, Clone, Args, Serialize)]
pub struct DriverArgs {
    /// Measured builds after warmup. The run stops at `--builds` or `--duration`, whichever
    /// comes first.
    #[arg(long = "builds", default_value_t = 100)]
    pub builds: u64,
    /// Wall-clock limit on the measured phase, for example `30s` or `5m`.
    #[arg(long = "duration")]
    #[serde(serialize_with = "DriverArgs::serialize_duration")]
    pub duration: Option<humantime::Duration>,
    /// Builds run first and reported separately as cold-start samples.
    #[arg(long = "warmup", default_value_t = 5)]
    pub warmup: u64,
    /// Slot length in milliseconds; every build starts on a slot boundary.
    #[arg(long = "slot-ms", default_value_t = DENIM_SLOT_MILLIS)]
    pub slot_ms: u64,
    /// Gossip-ready deadline from FCU, in milliseconds; later builds count as misses.
    #[arg(long = "deadline-ms", default_value_t = 150)]
    pub deadline_ms: u64,
    /// Longest wait for the frozen-payload hint before falling back to `getPayload`.
    #[arg(long = "ready-timeout-ms", default_value_t = 10_000)]
    pub ready_timeout_ms: u64,
}

impl DriverArgs {
    /// Serializes `--duration` in its human-readable form.
    fn serialize_duration<S: serde::Serializer>(
        duration: &Option<humantime::Duration>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match duration {
            Some(duration) => serializer.collect_str(duration),
            None => serializer.serialize_none(),
        }
    }
}

/// Ordinary-traffic knobs.
#[derive(Debug, Clone, Args, Serialize)]
pub struct TrafficArgs {
    /// Ordinary transactions submitted per second during the run; 0 disables the stream.
    #[arg(long = "ordinary-tps", default_value_t = 0.0)]
    pub ordinary_tps: f64,
    /// Funded senders the ordinary stream rotates through.
    #[arg(long = "ordinary-senders", default_value_t = 256)]
    pub ordinary_senders: usize,
    /// Submission path for ordinary transactions.
    #[arg(long = "ordinary-via", value_enum, default_value_t = InjectPath::Pool)]
    pub ordinary_via: InjectPath,
    /// Fraction of ordinary transactions that write a scratch storage slot instead of
    /// transferring value.
    #[arg(long = "ordinary-storage-fraction", default_value_t = 0.0)]
    pub ordinary_storage_fraction: f64,
}

/// Validity-pool churn knobs.
#[derive(Debug, Clone, Args, Serialize)]
pub struct ChurnArgs {
    /// New validity transactions inserted per slot.
    #[arg(long = "churn-insert-per-slot", default_value_t = 0)]
    pub insert_per_slot: usize,
    /// Pooled validity transactions replaced by a fee bump per slot.
    #[arg(long = "churn-replace-per-slot", default_value_t = 0)]
    pub replace_per_slot: usize,
    /// Pooled validity transactions removed per slot.
    #[arg(long = "churn-remove-per-slot", default_value_t = 0)]
    pub remove_per_slot: usize,
    /// Validity-pool occupancy the churn task tops back up to each slot.
    #[arg(long = "churn-target-occupancy")]
    pub target_occupancy: Option<usize>,
    /// Most top-up inserts per slot toward `--churn-target-occupancy`.
    #[arg(long = "churn-max-topup-per-slot", default_value_t = 1_000)]
    pub max_topup_per_slot: usize,
    /// Funded senders reserved for churn inserts. Defaults to enough for every slot.
    #[arg(long = "churn-senders")]
    pub senders: Option<usize>,
    /// Top up with senders of the initial load whose transaction left the pool (expired,
    /// removed, or included), at their current nonce, instead of fresh senders. Runs longer than
    /// the validity deadline then hold their occupancy with funded senders sized for one load.
    #[arg(long = "churn-topup-recycle", default_value_t = false)]
    pub topup_recycle: bool,
}

/// Output and data-directory knobs.
#[derive(Debug, Clone, Args, Serialize)]
pub struct OutputArgs {
    /// Directory receiving `builds.jsonl`, `summary.json`, `summary.md`, and metrics dumps.
    /// Defaults to `target/validity-bench/<unix-seconds>`.
    #[arg(long = "output-dir")]
    pub output_dir: Option<PathBuf>,
    /// Node data directory; must not exist yet. Defaults to a temporary directory.
    #[arg(long = "datadir")]
    pub datadir: Option<PathBuf>,
    /// Keep the temporary data directory after the run.
    #[arg(long = "keep-datadir", default_value_t = false)]
    pub keep_datadir: bool,
}

/// Number of predicates per validity transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredicateCount {
    /// Every transaction carries this many predicates.
    Fixed(usize),
    /// Each transaction's count is drawn from [`MIXED_PREDICATE_COUNTS`].
    Mixed,
}

impl FromStr for PredicateCount {
    type Err = eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        if s == "mixed" {
            return Ok(Self::Mixed);
        }
        let count: usize = s.parse().map_err(|_| eyre!("expected 1-16 or `mixed`, got {s}"))?;
        if !(1..=MAX_BENCH_PREDICATES).contains(&count) {
            bail!("predicate count must be 1-{MAX_BENCH_PREDICATES}, got {count}");
        }
        Ok(Self::Fixed(count))
    }
}

impl fmt::Display for PredicateCount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fixed(count) => write!(f, "{count}"),
            Self::Mixed => f.write_str("mixed"),
        }
    }
}

impl Serialize for PredicateCount {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// How filler predicates choose the state they watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Diversity {
    /// Many transactions watch a few genesis-populated locations.
    Shared,
    /// Every transaction watches its own, otherwise empty, locations.
    Diverse,
}

/// State kind backing an eligibility gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    /// A storage slot of the bench storage contract equal to one.
    Storage,
    /// An account balance of at least two ether.
    Balance,
}

/// Pool origin for direct inserts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertOrigin {
    /// `TransactionOrigin::Private`, as `base_sendRawTransactionValidity` and extension-bearing
    /// builder inserts use.
    Private,
    /// `TransactionOrigin::External`, as extension-free forwarded builder inserts use.
    External,
}

/// Submission path for generated transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectPath {
    /// Recover in process and call the node's pool directly.
    Pool,
    /// Submit over the node's HTTP JSON-RPC server.
    Rpc,
}

/// One eligibility phase of the schedule.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct FlipPhase {
    /// Block that includes the gate-opening transaction.
    pub on_block: u64,
    /// Block that includes the gate-closing transaction, if any.
    pub off_block: Option<u64>,
    /// Fraction of all validity transactions in this class.
    pub fraction: f64,
}

impl FromStr for FlipPhase {
    type Err = eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        let parts: Vec<&str> = s.split(':').collect();
        let [on, off, fraction] = parts.as_slice() else {
            bail!("expected ON:OFF:FRACTION, got {s}");
        };
        let on_block: u64 = on.parse().map_err(|_| eyre!("invalid ON block in {s}"))?;
        let off_block = if *off == "never" {
            None
        } else {
            Some(off.parse::<u64>().map_err(|_| eyre!("invalid OFF block in {s}"))?)
        };
        let fraction: f64 = fraction.parse().map_err(|_| eyre!("invalid FRACTION in {s}"))?;
        if on_block == 0 {
            bail!("ON block must be at least 1 in {s}");
        }
        if off_block.is_some_and(|off| off <= on_block) {
            bail!("OFF block must follow ON block in {s}");
        }
        if !(0.0..=1.0).contains(&fraction) {
            bail!("FRACTION must be within [0, 1] in {s}");
        }
        Ok(Self { on_block, off_block, fraction })
    }
}

impl BenchArgs {
    /// Rejects inconsistent workload settings before any expensive setup.
    pub fn validate(&self) -> Result<()> {
        let workload = &self.workload;
        let total: f64 =
            workload.eligible_fraction + workload.flips.iter().map(|f| f.fraction).sum::<f64>();
        if !(0.0..=1.0).contains(&workload.eligible_fraction) || total > 1.0 + 1e-9 {
            bail!("eligible fraction plus flip fractions must stay within [0, 1], got {total}");
        }
        if workload.gates_per_phase == 0 {
            bail!("--gates-per-phase must be at least 1");
        }
        if workload.shared_locations == 0 {
            bail!("--shared-locations must be at least 1");
        }
        if workload.priority_fee_min > workload.priority_fee_max {
            bail!("--priority-fee-min must not exceed --priority-fee-max");
        }
        if workload.priority_fee_max >= workload.max_fee_per_gas {
            bail!("--priority-fee-max must stay below --max-fee-per-gas");
        }
        if workload.deadline_min_blocks.is_some_and(|min| min > workload.deadline_blocks) {
            bail!("--deadline-min-blocks must not exceed --deadline-blocks");
        }
        if workload.insert_batch == 0 || workload.insert_concurrency == 0 {
            bail!("--insert-batch and --insert-concurrency must be at least 1");
        }
        if self.driver.slot_ms == 0 {
            bail!("--slot-ms must be at least 1");
        }
        if !(0.0..=1.0).contains(&self.traffic.ordinary_storage_fraction) {
            bail!("--ordinary-storage-fraction must be within [0, 1]");
        }
        if self.traffic.ordinary_tps < 0.0 {
            bail!("--ordinary-tps must not be negative");
        }
        if self.traffic.ordinary_tps > 0.0 && self.traffic.ordinary_senders == 0 {
            bail!("--ordinary-senders must be at least 1 when ordinary traffic is enabled");
        }
        Ok(())
    }

    /// Total builds the driver runs, warmup included.
    pub const fn total_builds(&self) -> u64 {
        self.driver.builds + self.driver.warmup
    }

    /// Funded senders reserved for churn inserts.
    pub fn churn_senders(&self) -> usize {
        self.churn.senders.unwrap_or_else(|| {
            let topup = self
                .churn
                .target_occupancy
                .filter(|_| !self.churn.topup_recycle)
                .map_or(0, |_| self.churn.max_topup_per_slot);
            let per_slot = self.churn.insert_per_slot + topup;
            per_slot.saturating_mul(self.total_builds() as usize)
        })
    }

    /// Wall-clock limit on the measured phase.
    pub fn duration_limit(&self) -> Option<Duration> {
        self.driver.duration.map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flip_phase_parses_bounded_and_open_phases() {
        assert_eq!(
            "20:40:0.25".parse::<FlipPhase>().unwrap(),
            FlipPhase { on_block: 20, off_block: Some(40), fraction: 0.25 }
        );
        assert_eq!(
            "3:never:1".parse::<FlipPhase>().unwrap(),
            FlipPhase { on_block: 3, off_block: None, fraction: 1.0 }
        );
    }

    #[test]
    fn flip_phase_rejects_inverted_or_out_of_range_phases() {
        assert!("40:20:0.1".parse::<FlipPhase>().is_err());
        assert!("0:5:0.1".parse::<FlipPhase>().is_err());
        assert!("5:9:1.5".parse::<FlipPhase>().is_err());
        assert!("5:0.1".parse::<FlipPhase>().is_err());
    }

    #[test]
    fn predicate_count_accepts_mainnet_range_and_mixed() {
        assert_eq!("16".parse::<PredicateCount>().unwrap(), PredicateCount::Fixed(16));
        assert_eq!("mixed".parse::<PredicateCount>().unwrap(), PredicateCount::Mixed);
        assert!("0".parse::<PredicateCount>().is_err());
        assert!("17".parse::<PredicateCount>().is_err());
    }

    #[test]
    fn production_and_bench_flags_parse_together() {
        let args = BenchArgs::try_parse_from([
            "validity-bench",
            "--validity-txs",
            "5",
            "--flip",
            "2:4:0.5",
            "--rollup.validity-pool-max-count",
            "9",
            "--txpool.pending-max-count",
            "11",
        ])
        .unwrap();
        args.validate().unwrap();
        assert_eq!(args.workload.validity_txs, 5);
        assert_eq!(args.builder.rollup_args.validity_pool_max_count, Some(9));
        assert_eq!(args.txpool.pending_max_count, 11);
    }

    #[test]
    fn validate_rejects_oversubscribed_eligibility() {
        let args = BenchArgs::try_parse_from([
            "validity-bench",
            "--eligible-fraction",
            "0.8",
            "--flip",
            "2:4:0.5",
        ])
        .unwrap();
        assert!(args.validate().is_err());
    }
}
