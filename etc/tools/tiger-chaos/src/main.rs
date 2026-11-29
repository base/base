//! `base-tiger-chaos`: records chains with base-reth and replays them into tiger under chaos.

use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use base_tiger_chaos::{ChaosConfig, ChaosRun, ClChaos, ClChaosConfig, Recording};
use clap::{Parser, Subcommand};
use serde_json::json;

#[derive(Debug, Parser)]
#[command(about = "Chaos and Jepsen-style history checking of tiger's database")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Records a chain: base-reth follows the state generator's chain of branches; writes the
    /// recording directory.
    Record {
        /// Chain seed.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Canonical height to stop at.
        #[arg(long, default_value_t = 300)]
        blocks: u64,
        /// Reference adapter that builds the chain, as `name=command args...`.
        #[arg(long)]
        adapter: String,
        /// base-reth node as `base=http_url,auth_url`.
        #[arg(long)]
        node: String,
        /// Launch script.
        #[arg(long)]
        launch: PathBuf,
        /// Scratch directory of the node.
        #[arg(long)]
        root: PathBuf,
        /// Recording directory.
        #[arg(long)]
        out: PathBuf,
    },
    /// Replays recordings into tiger under chaos, run after run, until `--runs` or `--hours`.
    Chaos {
        /// Recording directories, used in turn.
        #[arg(long = "recording", required = true)]
        recordings: Vec<PathBuf>,
        /// Directory of the runs.
        #[arg(long)]
        root: PathBuf,
        /// Launch script.
        #[arg(long)]
        launch: PathBuf,
        /// tiger binary.
        #[arg(long)]
        tiger_bin: PathBuf,
        /// base-reth binary.
        #[arg(long)]
        base_bin: PathBuf,
        /// Port offset.
        #[arg(long, default_value_t = 200)]
        port_offset: u16,
        /// Reader threads.
        #[arg(long, default_value_t = 6)]
        readers: usize,
        /// Campaign seed.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// First run index.
        #[arg(long, default_value_t = 0)]
        first_run: u64,
        /// Runs (0: until `--hours`).
        #[arg(long, default_value_t = 0)]
        runs: u64,
        /// Hours to run.
        #[arg(long, default_value_t = 1.0)]
        hours: f64,
        /// Chaos actions per 1000 steps.
        #[arg(long, default_value_t = 40)]
        intensity: u64,
        /// Comma-separated fault modes tiger supports.
        #[arg(long, default_value = "torn,lose_unsynced,enospc")]
        fault_modes: String,
        /// Percentage of runs starting from base-reth's snapshot datadir.
        #[arg(long, default_value_t = 30)]
        snapshot_percent: u64,
        /// Percentage of crashes base-reth reopens first.
        #[arg(long, default_value_t = 20)]
        crash_handoff_percent: u64,
        /// Summary file, rewritten after every run.
        #[arg(long)]
        summary: PathBuf,
        /// Percentage of Engine API calls sent twice at once.
        #[arg(long, default_value_t = 3)]
        duplicate_percent: u64,
        /// Percentage of runs where base-reth follows the recording first and is killed, and
        /// tiger opens its crashed datadir.
        #[arg(long, default_value_t = 20)]
        base_crash_percent: u64,
        /// Percentage of runs with a stateless tiger (upstream: base-reth on the final datadir).
        #[arg(long, default_value_t = 15)]
        stateless_percent: u64,
        /// Percentage of runs whose datadir is a small tmpfs that chaos fills (real ENOSPC; needs
        /// passwordless sudo for mount).
        #[arg(long, default_value_t = 30)]
        real_disk_percent: u64,
        /// Percentage of restarts killed again 0 to 400 ms into reopening.
        #[arg(long, default_value_t = 20)]
        reopen_kill_percent: u64,
        /// Keep passing runs' datadirs too.
        #[arg(long)]
        keep_datadirs: bool,
        /// Percentage of timed kills aimed inside a persistence commit's parallel libmdbx page
        /// writes.
        #[arg(long, default_value_t = 0)]
        page_kill_percent: u64,
        /// `tiptool` binary (prints a stopped datadir's last committed block): a crashed unarmed
        /// tiger must reopen exactly there.
        #[arg(long)]
        tip_tool: Option<PathBuf>,
        /// Percentage of full-node runs with `--proofs-history`.
        #[arg(long, default_value_t = 0)]
        proofs_history_percent: u64,
        /// Comma-separated proofs-history windows (blocks) a run picks from; small ones make
        /// pruning run during the run.
        #[arg(long, value_delimiter = ',', default_value = "32,64,1000000")]
        proofs_history_windows: Vec<u64>,
    },
    /// EL+CL crash mode: kills tiger with its embedded consensus layer (`--cl`) while it
    /// follows a live devnet, and checks its forkchoice tags and safe-head database against a
    /// base-consensus + base-reth reference node.
    ClChaos {
        /// Directory of the campaign (tiger's datadir is `tigercl/` in it).
        #[arg(long)]
        root: PathBuf,
        /// Launch script; `<launch> tigercl <datadir>` runs `tiger node --cl` on the devnet.
        #[arg(long)]
        launch: PathBuf,
        /// tiger as `name=http_url,auth_url`.
        #[arg(long)]
        tiger: String,
        /// tiger's CL JSON-RPC URL (its `--rpc.port`).
        #[arg(long)]
        tiger_cl: String,
        /// The reference node's EL JSON-RPC URL.
        #[arg(long)]
        reference_el: String,
        /// The reference node's CL JSON-RPC URL.
        #[arg(long)]
        reference_cl: String,
        /// tiger's safe-head database (its `--safedb.path`).
        #[arg(long)]
        safedb: PathBuf,
        /// Campaign seed.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// How long to run.
        #[arg(long, default_value_t = 1000.0)]
        hours: f64,
        /// Fewest seconds tiger runs between chaos actions.
        #[arg(long, default_value_t = 5)]
        min_interval: u64,
        /// Most seconds tiger runs between chaos actions.
        #[arg(long, default_value_t = 60)]
        max_interval: u64,
        /// Percentage of restarts with a store fault armed.
        #[arg(long, default_value_t = 30)]
        fault_percent: u64,
        /// Store fault modes to arm.
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "torn,lose_unsynced,enospc,eio,fsync_eio"
        )]
        fault_modes: Vec<String>,
        /// Seconds tiger may take after a reopen to reach the safe block it had before.
        #[arg(long, default_value_t = 300)]
        catch_up_secs: u64,
        /// Stateless mode: the upstream full node's HTTP RPC (with the debug API).
        #[arg(long)]
        stateless_upstream: Option<String>,
        /// How many blocks behind the upstream's tip a fresh stateless datadir starts.
        #[arg(long, default_value_t = 600)]
        stateless_behind: u64,
        /// Percentage of chaos actions that start a fresh stateless datadir again.
        #[arg(long, default_value_t = 25)]
        fresh_percent: u64,
        /// Percentage of fresh stateless starts at `latest`.
        #[arg(long, default_value_t = 30)]
        latest_percent: u64,
        /// Percentage of chaos actions that hold the safe-head database's own tmpfs full.
        #[arg(long, default_value_t = 0)]
        safedb_hold_percent: u64,
    },
}

fn main() -> eyre::Result<()> {
    match Cli::parse().command {
        Command::Record { seed, blocks, adapter, node, launch, root, out } => {
            let recording = Recording::record(seed, blocks, &adapter, &launch, &root, &node, &out)?;
            println!(
                "{}",
                json!({ "steps": recording.steps.len(), "blocks": recording.blocks.len(), "height": recording.oracle.len() })
            );
        }
        Command::ClChaos {
            root,
            launch,
            tiger,
            tiger_cl,
            reference_el,
            reference_cl,
            safedb,
            seed,
            hours,
            min_interval,
            max_interval,
            fault_percent,
            fault_modes,
            catch_up_secs,
            stateless_upstream,
            stateless_behind,
            fresh_percent,
            latest_percent,
            safedb_hold_percent,
        } => {
            let violations = ClChaos::run(ClChaosConfig {
                root,
                launch,
                tiger,
                tiger_cl,
                reference_el,
                reference_cl,
                safedb,
                seed,
                hours,
                interval: (min_interval, max_interval),
                fault_percent,
                fault_modes,
                catch_up: Duration::from_secs(catch_up_secs),
                stateless_upstream,
                stateless_behind,
                fresh_percent,
                latest_percent,
                safedb_hold_percent,
            })?;
            println!("{}", json!({ "violations": violations.len() }));
        }
        Command::Chaos {
            recordings,
            root,
            launch,
            tiger_bin,
            base_bin,
            port_offset,
            readers,
            seed,
            first_run,
            runs,
            hours,
            intensity,
            fault_modes,
            snapshot_percent,
            crash_handoff_percent,
            summary,
            keep_datadirs,
            duplicate_percent,
            base_crash_percent,
            stateless_percent,
            real_disk_percent,
            reopen_kill_percent,
            page_kill_percent,
            tip_tool,
            proofs_history_percent,
            proofs_history_windows,
        } => {
            fs::create_dir_all(&root)?;
            let loaded: Vec<Arc<Recording>> = recordings
                .iter()
                .map(|r| Recording::load(r).map(Arc::new))
                .collect::<eyre::Result<_>>()?;
            let started = Instant::now();
            let mut totals: BTreeMap<String, u64> = BTreeMap::new();
            let mut reads: BTreeMap<String, u64> = BTreeMap::new();
            let mut violations = Vec::new();
            let mut done = 0u64;
            let mut run = first_run;
            loop {
                if (runs > 0 && done >= runs)
                    || (runs == 0 && started.elapsed().as_secs_f64() > hours * 3600.0)
                {
                    break;
                }
                let which = (run as usize) % loaded.len();
                let config = ChaosConfig {
                    recording: recordings[which].clone(),
                    root: root.clone(),
                    launch: launch.clone(),
                    tiger_bin: tiger_bin.clone(),
                    base_bin: base_bin.clone(),
                    port_offset,
                    readers,
                    seed,
                    intensity,
                    // `--fault-modes ''` arms no faults.
                    fault_modes: fault_modes
                        .split(',')
                        .filter(|m| !m.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    snapshot_percent,
                    crash_handoff_percent,
                    duplicate_percent,
                    base_crash_percent,
                    stateless_percent,
                    real_disk_percent,
                    reopen_kill_percent,
                    page_kill_percent,
                    tip_tool: tip_tool.clone(),
                    proofs_history_percent,
                    proofs_history_windows: proofs_history_windows.clone(),
                };
                let report = ChaosRun::execute(&config, &loaded[which], run)?;
                eprintln!(
                    "run {run}: {} steps, {} violations, events {:?}, {:.0}s",
                    report.steps,
                    report.violations.len(),
                    report.events,
                    report.seconds
                );
                for (k, v) in &report.events {
                    *totals.entry(k.clone()).or_default() += v;
                }
                for (k, v) in &report.reads {
                    *reads.entry(k.clone()).or_default() += v;
                }
                if !report.violations.is_empty() {
                    violations.push(json!({ "run": run, "seed": report.seed, "dir": root.join(format!("run-{run}")), "violations": report.violations }));
                } else if !keep_datadirs {
                    // Keep failing runs' datadirs and logs; drop passing ones.
                    let dir = root.join(format!("run-{run}"));
                    let _ = fs::remove_dir_all(dir.join("tiger"));
                    let _ = fs::remove_dir_all(dir.join("base-crashed"));
                }
                done += 1;
                run += 1;
                let all_reads: u64 = reads.values().sum();
                fs::write(
                    &summary,
                    serde_json::to_vec_pretty(&json!({
                        "runs": done,
                        "hours": started.elapsed().as_secs_f64() / 3600.0,
                        "events": totals,
                        "reads": reads,
                        "totalReads": all_reads,
                        "failingRuns": violations.len(),
                        "violations": violations,
                    }))?,
                )?;
            }
        }
    }
    Ok(())
}
