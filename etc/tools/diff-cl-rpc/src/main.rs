//! `base-diff-cl-rpc`: differential fuzzing of consensus-node RPC, safe-head database and
//! crash recovery against base-consensus.

use std::{path::PathBuf, time::Duration};

use base_diff_cl_rpc::{
    Campaign, CampaignConfig, Chaos, ChaosConfig, HttpClient, Node, Normalizer, SafeDbDump,
};
use clap::{Parser, Subcommand};
use serde_json::json;

#[derive(Parser)]
#[command(about = "Differential fuzzing of consensus-node RPC and persisted state")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(clap::Args)]
struct ChaosArgs {
    /// The undisturbed reference, `name=CL,EL`.
    #[arg(long)]
    reference: Node,
    /// The node under test, `name=CL,EL`.
    #[arg(long)]
    target: Node,
    #[arg(long)]
    launch: PathBuf,
    #[arg(long, default_value = "base")]
    kind: String,
    #[arg(long)]
    datadir: PathBuf,
    #[arg(long)]
    offset: u16,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    #[arg(long, default_value_t = 60)]
    minutes: u64,
    /// Safe-head database path (default DATADIR/cl/safedb).
    #[arg(long)]
    safedb: Option<PathBuf>,
    /// Checkpoint database path (base-consensus only).
    #[arg(long)]
    checkpoint: Option<PathBuf>,
    /// Offline dump command for non-base nodes, such as `tiger cl dump`.
    #[arg(long)]
    dump_cmd: Option<String>,
    /// Enables the full-disk action (the datadir must be its own filesystem).
    #[arg(long)]
    full_disk: bool,
    /// Percent of rounds that fill the disk when `--full-disk` is set.
    #[arg(long, default_value_t = 14)]
    full_disk_percent: u32,
    /// Percent of restarts armed with a random `TIGER_FAULT` (tiger only).
    #[arg(long, default_value_t = 25)]
    fault_percent: u32,
    /// Comma-separated `TIGER_FAULT` modes.
    #[arg(long, default_value = "torn,lose_unsynced,enospc,eio,fsync_eio")]
    fault_modes: String,
    /// Seconds the node may take to converge after a restart.
    #[arg(long, default_value_t = 600)]
    converge_secs: u64,
}

#[derive(Subcommand)]
enum Cmd {
    /// Live RPC campaign against two or more nodes following the same chain.
    Rpc {
        /// `name=CL_ADDR,EL_ADDR`; the first is the reference.
        #[arg(long = "node", required = true, num_args = 1)]
        nodes: Vec<Node>,
        /// L1 JSON-RPC address for checking L1 references.
        #[arg(long)]
        l1: Option<String>,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Duration in minutes.
        #[arg(long, default_value_t = 60)]
        minutes: u64,
        #[arg(long)]
        out: PathBuf,
        /// Treat version strings as equal (different client implementations).
        #[arg(long)]
        ignore_version: bool,
        /// Minutes between derivation resets on every node (0 disables).
        #[arg(long, default_value_t = 30)]
        reset_minutes: u64,
        /// Minutes between safe-head database comparisons.
        #[arg(long, default_value_t = 5)]
        safedb_minutes: u64,
        /// Also send `admin_postUnsafePayload` payloads with undecodable transactions.
        #[arg(long)]
        undecodable_tx_payloads: bool,
        /// File of known divergences, one `PATTERN<TAB>LABEL` per line, where PATTERN is `*`-separated substrings of the finding signature.
        #[arg(long)]
        known: Option<PathBuf>,
    },
    /// Crash, restart and full-disk testing of one node against a reference.
    Chaos(Box<ChaosArgs>),
    /// Dumps base-consensus's redb safe-head and checkpoint databases as JSON.
    DumpRedb {
        #[arg(long)]
        safedb: Option<PathBuf>,
        #[arg(long)]
        checkpoint: Option<PathBuf>,
    },
    /// Dumps a live node's safe-head entries through `optimism_safeHeadAtL1Block`.
    DumpLive {
        #[arg(long)]
        node: Node,
        #[arg(long, default_value_t = 0)]
        from: u64,
        #[arg(long)]
        to: u64,
    },
}

fn main() -> eyre::Result<()> {
    match Cli::parse().command {
        Cmd::Rpc {
            nodes,
            l1,
            seed,
            minutes,
            out,
            ignore_version,
            reset_minutes,
            safedb_minutes,
            undecodable_tx_payloads,
            known,
        } => {
            let known = match known {
                Some(p) => std::fs::read_to_string(p)?
                    .lines()
                    .filter_map(|l| l.split_once('\t'))
                    .map(|(a, b)| (a.to_string(), b.to_string()))
                    .collect(),
                None => Vec::new(),
            };
            let l1 = l1
                .map(|a| -> eyre::Result<HttpClient> {
                    Ok(HttpClient {
                        addr: a.trim_start_matches("http://").parse()?,
                        timeout: Duration::from_secs(20),
                    })
                })
                .transpose()?;
            let config = CampaignConfig {
                out,
                seed,
                duration: Duration::from_secs(minutes * 60),
                l1,
                normalizer: Normalizer { ignore_version },
                reset_every: (reset_minutes > 0).then(|| Duration::from_secs(reset_minutes * 60)),
                safedb_every: Duration::from_secs(safedb_minutes * 60),
                undecodable_tx_payloads,
                known,
            };
            Campaign::new(nodes, config).run()
        }
        Cmd::Chaos(args) => {
            let ChaosArgs {
                reference,
                target,
                launch,
                kind,
                datadir,
                offset,
                out,
                seed,
                minutes,
                safedb,
                checkpoint,
                dump_cmd,
                full_disk,
                full_disk_percent,
                fault_percent,
                fault_modes,
                converge_secs,
            } = *args;
            let config = ChaosConfig {
                launch,
                kind,
                safedb: safedb.unwrap_or_else(|| datadir.join("cl/safedb")),
                datadir,
                offset,
                out,
                seed,
                duration: Duration::from_secs(minutes * 60),
                checkpoint,
                dump_cmd,
                full_disk_percent: if full_disk { full_disk_percent.min(100) } else { 0 },
                fault_percent,
                fault_modes: fault_modes.split(',').map(str::to_string).collect(),
                converge_deadline: Duration::from_secs(converge_secs),
            };
            Chaos::new(reference, target, config).run()
        }
        Cmd::DumpRedb { safedb, checkpoint } => {
            let scratch = std::env::temp_dir().join(format!("diff-cl-dump-{}", std::process::id()));
            let v = SafeDbDump::dump_redb(safedb.as_deref(), checkpoint.as_deref(), &scratch)?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        Cmd::DumpLive { node, from, to } => {
            let m = SafeDbDump::fetch_live(&node, from, to)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"safedb": m.values().collect::<Vec<_>>()}))?
            );
            Ok(())
        }
    }
}
