//! Per-build records, run summaries, and their machine- and human-readable output.

use std::{
    collections::BTreeMap, fmt::Write as _, fs, io::Write as _, path::Path, process::Command,
};

use eyre::Result;
use reth_transaction_pool::PoolSize;
use serde::Serialize;

use crate::{
    BenchArgs, ChurnReport, InsertOutcome, ProcessSample, RejectionTally, RssPoint, TrafficReport,
};

/// Metric-name fragments copied from the Prometheus snapshot into `summary.json`.
pub const SUMMARY_METRIC_FRAGMENTS: [&str; 8] = [
    "validity",
    "predicate",
    "native_payload",
    "dormant",
    "payload_ready",
    "txs_included",
    "txpool_guard",
    "rejection",
];

/// Order statistics of a sample, using the nearest-rank method.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Percentiles {
    /// Sample size.
    pub count: usize,
    /// Arithmetic mean.
    pub mean: f64,
    /// Smallest value.
    pub min: f64,
    /// Median.
    pub p50: f64,
    /// 90th percentile.
    pub p90: f64,
    /// 95th percentile.
    pub p95: f64,
    /// 99th percentile.
    pub p99: f64,
    /// 99.9th percentile.
    pub p999: f64,
    /// Largest value.
    pub max: f64,
}

impl Percentiles {
    /// Summarizes `values`; all fields are zero for an empty sample.
    pub fn of(mut values: Vec<f64>) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        values.sort_by(f64::total_cmp);
        let rank = |quantile: f64| {
            let index = ((quantile * values.len() as f64).ceil() as usize).max(1) - 1;
            values[index.min(values.len() - 1)]
        };
        Self {
            count: values.len(),
            mean: values.iter().sum::<f64>() / values.len() as f64,
            min: values[0],
            p50: rank(0.50),
            p90: rank(0.90),
            p95: rank(0.95),
            p99: rank(0.99),
            p999: rank(0.999),
            max: values[values.len() - 1],
        }
    }
}

/// Pool occupancy at one instant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Occupancy {
    /// Transactions in the validity pool.
    pub validity: usize,
    /// Summed size of the validity pool in bytes.
    pub validity_bytes: usize,
    /// Pending transactions in the protocol pool.
    pub pending: usize,
    /// Queued transactions in the protocol pool.
    pub queued: usize,
    /// Base-fee-parked transactions in the protocol pool.
    pub basefee: usize,
    /// Total reported by `pool_size()`.
    pub total: usize,
}

impl Occupancy {
    /// Combines the protocol pool's size with the validity pool's `(count, bytes)`.
    pub const fn of(size: PoolSize, validity: (usize, usize)) -> Self {
        Self {
            validity: validity.0,
            validity_bytes: validity.1,
            pending: size.pending,
            queued: size.queued,
            basefee: size.basefee,
            total: size.total,
        }
    }
}

/// One driven block.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BuildRecord {
    /// Build sequence number, warmup included, from zero.
    pub index: u64,
    /// Block number built.
    pub block: u64,
    /// Whether the build is a warmup (cold-start) sample.
    pub warmup: bool,
    /// Slots skipped because the previous build overran its slot.
    pub skipped_slots: u64,
    /// FCU send time after its slot boundary, in milliseconds.
    pub slot_lag_ms: f64,
    /// FCU-with-attributes call duration.
    pub fcu_call_ms: f64,
    /// FCU sent to frozen-payload hint; `None` if the hint never arrived.
    pub ready_ms: Option<f64>,
    /// FCU sent to `getPayload` returned: gossip-ready latency.
    pub gossip_ready_ms: f64,
    /// Whether gossip-ready latency exceeded the deadline.
    pub missed_deadline: bool,
    /// `newPayload` duration.
    pub new_payload_ms: f64,
    /// Head FCU duration.
    pub head_fcu_ms: f64,
    /// FCU sent to head FCU returned.
    pub total_ms: f64,
    /// Transactions in the block, deposits included.
    pub tx_count: usize,
    /// Validity transactions in the block.
    pub validity_included: usize,
    /// Gate flips in the block.
    pub flips_included: usize,
    /// Gate flips submitted for this block.
    pub flips_submitted: usize,
    /// Gas used.
    pub gas_used: u64,
    /// Gas limit.
    pub gas_limit: u64,
    /// Pool occupancy before the FCU.
    pub occupancy_before: Occupancy,
    /// Pool occupancy after import.
    pub occupancy_after: Occupancy,
    /// User CPU from FCU to import, in milliseconds.
    pub cpu_user_ms: f64,
    /// System CPU from FCU to import, in milliseconds.
    pub cpu_sys_ms: f64,
    /// Resident memory after import.
    pub rss_bytes: u64,
}

/// Setup timings and sizes before the first build.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SetupReport {
    /// Keys derived across all roles.
    pub keys: usize,
    /// Key derivation wall time.
    pub key_derivation_ms: f64,
    /// Genesis accounts.
    pub genesis_accounts: usize,
    /// Genesis allocation assembly.
    pub genesis_alloc_ms: f64,
    /// Chain-spec construction, including the in-memory genesis state root.
    pub chain_spec_ms: f64,
    /// Node launch, including MDBX genesis initialization and its state root.
    pub node_launch_ms: f64,
    /// Validity transaction signing.
    pub signing_ms: f64,
    /// Validity transactions signed per second.
    pub signing_tps: f64,
}

/// Initial validity-pool load.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LoadReport {
    /// Ingress checks and sender recovery wall time (pool path only).
    pub ingress_ms: f64,
    /// Transactions admitted by ingress checks.
    pub ingress_accepted: u64,
    /// Ingress rejections.
    pub ingress_rejections: RejectionTally,
    /// Pool (or RPC) insert outcome.
    pub insert: InsertOutcome,
    /// Batch (pool) or request (RPC) latency in milliseconds.
    pub insert_latency_ms: Percentiles,
    /// Accepted transactions per second of insert wall time.
    pub insert_tps: f64,
    /// Occupancy after the load.
    pub occupancy: Occupancy,
    /// Accepted transactions missing from the validity pool after the load.
    pub evicted_after_load: u64,
    /// Validity transactions per eligibility class.
    pub classes: BTreeMap<String, u64>,
    /// Whether any rejection or eviction occurred.
    pub unexpected: bool,
}

/// Measured-phase statistics.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PhaseReport {
    /// Builds in the phase.
    pub builds: usize,
    /// Gossip-ready latency in milliseconds.
    pub gossip_ready_ms: Percentiles,
    /// FCU-to-ready-hint latency in milliseconds.
    pub ready_ms: Percentiles,
    /// `newPayload` latency in milliseconds.
    pub new_payload_ms: Percentiles,
    /// Head FCU latency in milliseconds.
    pub head_fcu_ms: Percentiles,
    /// Builds past the deadline.
    pub deadline_misses: usize,
    /// Builds whose ready hint never arrived.
    pub ready_timeouts: usize,
    /// Slots skipped because builds overran.
    pub skipped_slots: u64,
    /// Transactions per block.
    pub tx_count: Percentiles,
    /// Validity transactions per block.
    pub validity_included: Percentiles,
    /// Total validity transactions included.
    pub validity_included_total: usize,
    /// Gas used per block.
    pub gas_used: Percentiles,
    /// Smallest validity-pool occupancy seen before a build.
    pub validity_occupancy_min: usize,
    /// Largest validity-pool occupancy seen before a build.
    pub validity_occupancy_max: usize,
    /// User CPU per build in milliseconds.
    pub cpu_user_ms: Percentiles,
    /// System CPU per build in milliseconds.
    pub cpu_sys_ms: Percentiles,
}

impl PhaseReport {
    /// Summarizes `records` against `deadline_ms`.
    pub fn of<'a>(records: impl Iterator<Item = &'a BuildRecord> + Clone) -> Self {
        let collect = |field: fn(&BuildRecord) -> f64| records.clone().map(field).collect();
        let occupancy = records.clone().map(|record| record.occupancy_before.validity);
        Self {
            builds: records.clone().count(),
            gossip_ready_ms: Percentiles::of(collect(|record| record.gossip_ready_ms)),
            ready_ms: Percentiles::of(
                records.clone().filter_map(|record| record.ready_ms).collect(),
            ),
            new_payload_ms: Percentiles::of(collect(|record| record.new_payload_ms)),
            head_fcu_ms: Percentiles::of(collect(|record| record.head_fcu_ms)),
            deadline_misses: records.clone().filter(|record| record.missed_deadline).count(),
            ready_timeouts: records.clone().filter(|record| record.ready_ms.is_none()).count(),
            skipped_slots: records.clone().map(|record| record.skipped_slots).sum(),
            tx_count: Percentiles::of(collect(|record| record.tx_count as f64)),
            validity_included: Percentiles::of(collect(|record| record.validity_included as f64)),
            validity_included_total: records.clone().map(|record| record.validity_included).sum(),
            gas_used: Percentiles::of(collect(|record| record.gas_used as f64)),
            validity_occupancy_min: occupancy.clone().min().unwrap_or_default(),
            validity_occupancy_max: occupancy.max().unwrap_or_default(),
            cpu_user_ms: Percentiles::of(collect(|record| record.cpu_user_ms)),
            cpu_sys_ms: Percentiles::of(collect(|record| record.cpu_sys_ms)),
        }
    }
}

/// Host and source identity of a run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MachineInfo {
    /// Operating system and architecture.
    pub os: String,
    /// CPU model, if readable.
    pub cpu: Option<String>,
    /// Logical CPUs.
    pub logical_cpus: usize,
    /// Physical memory in bytes, if readable.
    pub memory_bytes: Option<u64>,
    /// OS version, if readable.
    pub os_version: Option<String>,
    /// Hardware model, if readable.
    pub model: Option<String>,
    /// Git revision of the working tree.
    pub git_rev: Option<String>,
    /// Whether tracked files had uncommitted changes.
    pub git_dirty: Option<bool>,
    /// Whether the binary was built with debug assertions.
    pub debug_build: bool,
}

impl MachineInfo {
    /// Collects machine and source identity, leaving unreadable fields empty.
    pub fn collect() -> Self {
        let run = |program: &str, args: &[&str]| {
            Command::new(program)
                .args(args)
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
                .filter(|output| !output.is_empty())
        };
        let (cpu, memory_bytes, os_version, model) = if cfg!(target_os = "macos") {
            (
                run("sysctl", &["-n", "machdep.cpu.brand_string"]),
                run("sysctl", &["-n", "hw.memsize"]).and_then(|bytes| bytes.parse().ok()),
                run("sw_vers", &["-productVersion"]),
                run("sysctl", &["-n", "hw.model"]),
            )
        } else {
            let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
            let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
            (
                cpuinfo
                    .lines()
                    .find_map(|line| line.strip_prefix("model name"))
                    .map(|line| line.trim_start_matches([' ', '\t', ':']).to_owned()),
                meminfo.lines().find_map(|line| {
                    let kib = line.strip_prefix("MemTotal:")?.trim().strip_suffix("kB")?;
                    kib.trim().parse::<u64>().ok().map(|kib| kib * 1024)
                }),
                run("uname", &["-r"]),
                None,
            )
        };
        let git_rev = run("git", &["rev-parse", "HEAD"]);
        Self {
            os: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            cpu,
            logical_cpus: std::thread::available_parallelism().map_or(0, usize::from),
            memory_bytes,
            os_version,
            model,
            git_dirty: git_rev.as_ref().map(|_| {
                // `run` drops empty output, so any output means uncommitted changes.
                run("git", &["status", "--porcelain", "--untracked-files=no"]).is_some()
            }),
            git_rev,
            debug_build: cfg!(debug_assertions),
        }
    }
}

/// Memory usage over the run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MemoryReport {
    /// Smallest sampled resident memory.
    pub rss_min_bytes: u64,
    /// Largest sampled resident memory.
    pub rss_max_bytes: u64,
    /// Resident memory at the end.
    pub rss_final_bytes: u64,
    /// Peak resident memory from `getrusage`.
    pub peak_rss_bytes: u64,
    /// Samples taken.
    pub samples: usize,
}

/// The complete run summary written to `summary.json`.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    /// Every CLI setting of the run.
    pub config: serde_json::Value,
    /// Seed of the run.
    pub seed: u64,
    /// Host and source identity.
    pub machine: MachineInfo,
    /// Setup timings.
    pub setup: SetupReport,
    /// Initial load.
    pub load: LoadReport,
    /// Warmup builds.
    pub warmup: PhaseReport,
    /// Measured builds.
    pub measured: PhaseReport,
    /// Gossip-ready deadline in milliseconds.
    pub deadline_ms: u64,
    /// Ordinary traffic.
    pub traffic: Option<TrafficReport>,
    /// Churn.
    pub churn: Option<ChurnReport>,
    /// Gate flips accepted and rejected.
    pub flips_accepted: usize,
    /// Gate flip rejections.
    pub flip_rejections: RejectionTally,
    /// Memory over the run.
    pub memory: MemoryReport,
    /// Process CPU for the whole run, in milliseconds: `(user, system)`.
    pub cpu_total_ms: (f64, f64),
    /// Measured-phase wall time in seconds.
    pub measured_wall_s: f64,
    /// Selected builder and pool metrics from the final Prometheus snapshot.
    pub metrics: BTreeMap<String, f64>,
    /// Whether the run stopped early, and why.
    pub aborted: Option<String>,
}

impl Summary {
    /// Extracts metrics whose names contain a [`SUMMARY_METRIC_FRAGMENTS`] entry.
    pub fn selected_metrics(rendered: &str) -> BTreeMap<String, f64> {
        rendered
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| {
                let (name, value) = line.rsplit_once(' ')?;
                SUMMARY_METRIC_FRAGMENTS
                    .iter()
                    .any(|fragment| name.contains(fragment))
                    .then(|| Some((name.to_owned(), value.parse().ok()?)))?
            })
            .collect()
    }

    /// Builds the memory report from background samples and the final process sample.
    pub fn memory(points: &[RssPoint], last: &ProcessSample) -> MemoryReport {
        let rss = points.iter().map(|point| point.rss_bytes);
        MemoryReport {
            rss_min_bytes: rss.clone().min().unwrap_or(last.rss_bytes),
            rss_max_bytes: rss.max().unwrap_or(last.rss_bytes).max(last.rss_bytes),
            rss_final_bytes: last.rss_bytes,
            peak_rss_bytes: last.peak_rss_bytes,
            samples: points.len(),
        }
    }

    /// Serialized CLI settings.
    pub fn config_of(args: &BenchArgs) -> serde_json::Value {
        serde_json::json!({
            "workload": args.workload,
            "driver": args.driver,
            "traffic": args.traffic,
            "churn": args.churn,
            "output": args.output,
            "builder_debug": format!("{:?}", args.builder),
            "txpool_debug": format!("{:?}", args.txpool),
            "engine_debug": format!("{:?}", args.engine),
            "argv": std::env::args().collect::<Vec<_>>(),
        })
    }

    /// Writes `summary.json`, `summary.md`, `builds.jsonl`, `rss.jsonl`, and `metrics.prom`.
    pub fn write(
        &self,
        dir: &Path,
        records: &[BuildRecord],
        rss: &[RssPoint],
        metrics: &str,
    ) -> Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("summary.json"), serde_json::to_vec_pretty(self)?)?;
        let mut builds = fs::File::create(dir.join("builds.jsonl"))?;
        for record in records {
            serde_json::to_writer(&mut builds, record)?;
            builds.write_all(b"\n")?;
        }
        let mut samples = fs::File::create(dir.join("rss.jsonl"))?;
        for point in rss {
            serde_json::to_writer(&mut samples, point)?;
            samples.write_all(b"\n")?;
        }
        fs::write(dir.join("metrics.prom"), metrics)?;
        fs::write(dir.join("summary.md"), self.markdown())?;
        Ok(())
    }

    /// Short human-readable summary.
    pub fn markdown(&self) -> String {
        let mut out = String::new();
        let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        let row = |out: &mut String, name: &str, p: &Percentiles| {
            let _ = writeln!(
                out,
                "| {name} | {} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} |",
                p.count, p.p50, p.p90, p.p95, p.p99, p.p999, p.max
            );
        };
        let _ = writeln!(out, "# Validity pool benchmark\n");
        let _ = writeln!(
            out,
            "- validity txs: {}, seed {}, git {} (dirty: {:?}), debug build: {}",
            self.load.insert.submitted,
            self.seed,
            self.machine.git_rev.as_deref().unwrap_or("unknown"),
            self.machine.git_dirty,
            self.machine.debug_build,
        );
        let _ = writeln!(
            out,
            "- machine: {} / {} CPUs / {:.0} GiB / {}",
            self.machine.cpu.as_deref().unwrap_or("unknown CPU"),
            self.machine.logical_cpus,
            gib(self.machine.memory_bytes.unwrap_or_default()),
            self.machine.os,
        );
        let _ = writeln!(
            out,
            "- setup: keys {:.0} ms, genesis alloc {:.0} ms, chain spec {:.0} ms, node launch {:.0} ms, signing {:.0} ms",
            self.setup.key_derivation_ms,
            self.setup.genesis_alloc_ms,
            self.setup.chain_spec_ms,
            self.setup.node_launch_ms,
            self.setup.signing_ms,
        );
        let _ = writeln!(
            out,
            "- load: {} accepted of {} ({} ingress + {} pool rejections, {} evicted), {:.0} tx/s insert, occupancy {}",
            self.load.insert.accepted,
            self.load.insert.submitted,
            self.load.ingress_rejections.total(),
            self.load.insert.rejections.total(),
            self.load.evicted_after_load,
            self.load.insert_tps,
            self.load.occupancy.validity,
        );
        let _ = writeln!(
            out,
            "- measured: {} builds, {} deadline misses (> {} ms), {} ready timeouts, {} skipped slots, {} validity txs included",
            self.measured.builds,
            self.measured.deadline_misses,
            self.deadline_ms,
            self.measured.ready_timeouts,
            self.measured.skipped_slots,
            self.measured.validity_included_total,
        );
        let _ = writeln!(
            out,
            "- memory: peak {:.2} GiB, final {:.2} GiB",
            gib(self.memory.peak_rss_bytes),
            gib(self.memory.rss_final_bytes),
        );
        if let Some(reason) = &self.aborted {
            let _ = writeln!(out, "- **aborted**: {reason}");
        }
        let _ = writeln!(out, "\n| ms | n | p50 | p90 | p95 | p99 | p99.9 | max |");
        let _ = writeln!(out, "|---|---|---|---|---|---|---|---|");
        row(&mut out, "gossip-ready (measured)", &self.measured.gossip_ready_ms);
        row(&mut out, "ready hint (measured)", &self.measured.ready_ms);
        row(&mut out, "newPayload (measured)", &self.measured.new_payload_ms);
        row(&mut out, "head FCU (measured)", &self.measured.head_fcu_ms);
        row(&mut out, "gossip-ready (warmup)", &self.warmup.gossip_ready_ms);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_percentiles() {
        let summary = Percentiles::of((1..=1000).map(f64::from).rev().collect());
        assert_eq!(summary.count, 1000);
        assert_eq!(summary.min, 1.0);
        assert_eq!(summary.p50, 500.0);
        assert_eq!(summary.p99, 990.0);
        assert_eq!(summary.p999, 999.0);
        assert_eq!(summary.max, 1000.0);
        assert_eq!(summary.mean, 500.5);
        assert_eq!(Percentiles::of(vec![7.0]).p999, 7.0);
        assert_eq!(Percentiles::of(Vec::new()), Percentiles::default());
    }

    #[test]
    fn selected_metrics_keep_matching_samples_only() {
        let rendered = "# TYPE x counter\n\
            base_builder_validity_predicate_evaluations_total{outcome=\"satisfied\"} 12\n\
            reth_network_peers 3\n\
            txpool_validity_dormant_transactions 4.5\n";
        let metrics = Summary::selected_metrics(rendered);
        assert_eq!(metrics.len(), 2);
        assert_eq!(
            metrics["base_builder_validity_predicate_evaluations_total{outcome=\"satisfied\"}"],
            12.0
        );
        assert_eq!(metrics["txpool_validity_dormant_transactions"], 4.5);
    }

    #[test]
    fn phase_report_counts_misses_and_timeouts() {
        let records = [
            BuildRecord { gossip_ready_ms: 100.0, ready_ms: Some(90.0), ..Default::default() },
            BuildRecord { gossip_ready_ms: 400.0, missed_deadline: true, ..Default::default() },
        ];
        let phase = PhaseReport::of(records.iter());
        assert_eq!(phase.builds, 2);
        assert_eq!(phase.deadline_misses, 1);
        assert_eq!(phase.ready_timeouts, 1);
        assert_eq!(phase.gossip_ready_ms.max, 400.0);
        assert_eq!(phase.ready_ms.count, 1);
    }
}
