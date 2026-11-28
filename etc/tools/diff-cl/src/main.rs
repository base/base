//! `base-diff-cl` command-line entry point.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use base_diff_cl::{
    AdapterProcess, AdapterSpec, Divergence, Generator, OpRecord, PreparedCase, Profile, Scenario,
    compare, run_case,
};
use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(about = "Differential fuzzing and mainnet replay of Base consensus-layer derivation")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Args)]
struct Common {
    /// Adapter as `name=command args...`; the first is the reference. Repeat for each client.
    #[arg(long = "adapter", required = true)]
    adapters: Vec<AdapterSpec>,
    /// Per-op timeout in seconds.
    #[arg(long, default_value_t = 180)]
    timeout: u64,
    /// Output directory.
    #[arg(long, default_value = "diff-cl-out")]
    out: PathBuf,
    /// Compare the batch drops adapters report.
    #[arg(long)]
    drops: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Generates one case and writes it as JSON.
    Gen {
        /// Seed.
        #[arg(long)]
        seed: u64,
        /// L1 blocks.
        #[arg(long, default_value_t = 30)]
        l1_blocks: u64,
        /// Profile: tip, denim-transition, holocene, pre-holocene (default: random).
        #[arg(long)]
        profile: Option<String>,
        /// Output file.
        #[arg(long)]
        out: PathBuf,
    },
    /// Runs saved cases.
    Run {
        #[command(flatten)]
        common: Common,
        /// Case files.
        paths: Vec<PathBuf>,
    },
    /// Generates and runs cases until the duration ends.
    Fuzz {
        #[command(flatten)]
        common: Common,
        /// Parallel workers; each runs one process of every adapter.
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// How long to run, such as `90s`, `20m`, or `24h`.
        #[arg(long, default_value = "1h", value_parser = parse_duration)]
        duration: Duration,
        /// First seed.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Largest case in L1 blocks.
        #[arg(long, default_value_t = 40)]
        max_l1_blocks: u64,
        /// Restrict to a profile.
        #[arg(long)]
        profile: Option<String>,
    },
}

fn parse_duration(s: &str) -> Result<Duration, String> {
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = n.parse().map_err(|_| format!("bad duration {s}"))?;
    Ok(Duration::from_secs(match unit {
        "" | "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => return Err(format!("bad duration unit in {s}")),
    }))
}

fn parse_profile(s: &Option<String>) -> eyre::Result<Option<Profile>> {
    Ok(match s.as_deref() {
        None => None,
        Some("tip") => Some(Profile::Tip),
        Some("denim-transition") => Some(Profile::DenimTransition),
        Some("holocene") => Some(Profile::Holocene),
        Some("pre-holocene") => Some(Profile::PreHolocene),
        Some(p) => eyre::bail!("unknown profile {p}"),
    })
}

/// One worker's adapter processes.
struct Worker {
    specs: Vec<AdapterSpec>,
    procs: Vec<Option<AdapterProcess>>,
    id: usize,
}

/// The outcome of a case.
struct Outcome {
    records: Vec<(String, Vec<OpRecord>)>,
    divergences: Vec<Divergence>,
    failures: Vec<String>,
}

impl Worker {
    fn new(specs: &[AdapterSpec], id: usize) -> Self {
        Self { specs: specs.to_vec(), procs: specs.iter().map(|_| None).collect(), id }
    }

    async fn run(
        &mut self,
        case: &PreparedCase,
        timeout: Duration,
        drops: bool,
        out: &Path,
    ) -> Outcome {
        let mut futures = vec![];
        for (i, spec) in self.specs.iter().enumerate() {
            let existing = self.procs[i].take().and_then(|mut p| p.alive().then_some(p));
            let mut proc = match existing {
                Some(p) => p,
                None => match AdapterProcess::spawn(spec) {
                    Ok(p) => p,
                    Err(e) => {
                        return Outcome {
                            records: vec![],
                            divergences: vec![],
                            failures: vec![format!("{}: spawn failed: {e}", spec.name)],
                        };
                    }
                },
            };
            let datadir = out.join("tmp").join(format!("w{}-{}", self.id, spec.name));
            let case = case.clone();
            futures.push(async move {
                let result = run_case(&case, &mut proc, datadir, timeout).await;
                (proc, result)
            });
        }
        let results = futures::future::join_all(futures).await;
        let mut records = vec![];
        let mut failures = vec![];
        for (i, (proc, result)) in results.into_iter().enumerate() {
            let name = self.specs[i].name.clone();
            match result {
                Ok(r) => {
                    self.procs[i] = Some(proc);
                    records.push((name, r));
                }
                Err(e) => {
                    failures.push(format!("{name}: {e:#}"));
                    records.push((name, vec![]));
                }
            }
        }
        let divergences = if records.len() > 1 && failures.is_empty() {
            compare(&records[0], &records[1..], drops)
        } else {
            vec![]
        };
        Outcome { records, divergences, failures }
    }
}

fn save_finding(
    out: &Path,
    kind: &str,
    sig: &str,
    scenario: &Scenario,
    outcome: &Outcome,
) -> eyre::Result<PathBuf> {
    let hash = alloy_primitives::keccak256(sig.as_bytes());
    let dir = out.join(kind).join(&hash.to_string()[2..14]);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("case.json"), serde_json::to_vec(scenario)?)?;
    std::fs::write(
        dir.join("result.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "signature": sig,
            "divergences": outcome.divergences,
            "failures": outcome.failures,
        }))?,
    )?;
    std::fs::write(dir.join("records.json"), serde_json::to_vec_pretty(&outcome.records)?)?;
    Ok(dir)
}

fn summarize(outcome: &Outcome) -> String {
    let mut lines = vec![];
    for f in &outcome.failures {
        lines.push(format!("FAILURE {f}"));
    }
    for d in &outcome.divergences {
        lines.push(format!("DIVERGENCE {} at op {} ({})", d.adapter, d.op_index, d.op));
        for (field, a, b) in d.fields.iter().take(12) {
            lines.push(format!("  {field}: reference={a} {}={b}", d.adapter));
        }
    }
    lines.join("\n")
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> eyre::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Gen { seed, l1_blocks, profile, out } => {
            let profile = parse_profile(&profile)?;
            let scenario = tokio::task::spawn_blocking(move || {
                Generator::new(seed, profile).generate(l1_blocks)
            })
            .await??;
            std::fs::write(&out, serde_json::to_vec(&scenario)?)?;
            println!(
                "{}: {} L1 blocks, {} ops, L2 to #{}",
                scenario.name,
                scenario.l1_blocks.len(),
                scenario.steps.len(),
                scenario.sequenced_to
            );
        }
        Command::Run { common, paths } => {
            let mut worker = Worker::new(&common.adapters, 0);
            for path in paths {
                let scenario: Scenario = serde_json::from_slice(&std::fs::read(&path)?)?;
                let case = PreparedCase::new(scenario)?;
                let started = Instant::now();
                let outcome = worker
                    .run(&case, Duration::from_secs(common.timeout), common.drops, &common.out)
                    .await;
                std::fs::create_dir_all(&common.out)?;
                std::fs::write(
                    common.out.join("last-records.json"),
                    serde_json::to_vec_pretty(&outcome.records)?,
                )?;
                let ops: Vec<usize> = outcome.records.iter().map(|(_, r)| r.len()).collect();
                println!("{}: ops {:?} in {:?}", path.display(), ops, started.elapsed());
                let summary = summarize(&outcome);
                if summary.is_empty() {
                    println!("  agree");
                } else {
                    println!("{summary}");
                }
            }
        }
        Command::Fuzz { common, jobs, duration, seed, max_l1_blocks, profile } => {
            let profile = parse_profile(&profile)?;
            std::fs::create_dir_all(&common.out)?;
            let next_seed = Arc::new(AtomicU64::new(seed));
            let stats = Arc::new(Mutex::new(Stats::default()));
            let deadline = Instant::now() + duration;
            let common = Arc::new(common);
            let mut handles = vec![];
            for id in 0..jobs {
                let next_seed = Arc::clone(&next_seed);
                let stats = Arc::clone(&stats);
                let common = Arc::clone(&common);
                handles.push(tokio::spawn(async move {
                    let mut worker = Worker::new(&common.adapters, id);
                    while Instant::now() < deadline {
                        let seed = next_seed.fetch_add(1, Ordering::Relaxed);
                        let blocks = 4 + seed % max_l1_blocks.max(5);
                        let generated = tokio::task::spawn_blocking(move || {
                            Generator::new(seed, profile).generate(blocks)
                        })
                        .await;
                        let scenario = match generated {
                            Ok(Ok(s)) => s,
                            Ok(Err(e)) => {
                                stats
                                    .lock()
                                    .expect("stats")
                                    .gen_errors
                                    .push(format!("seed {seed}: {e:#}"));
                                continue;
                            }
                            Err(e) => {
                                stats
                                    .lock()
                                    .expect("stats")
                                    .gen_errors
                                    .push(format!("seed {seed}: panic {e}"));
                                continue;
                            }
                        };
                        let case = match PreparedCase::new(scenario.clone()) {
                            Ok(c) => c,
                            Err(e) => {
                                stats
                                    .lock()
                                    .expect("stats")
                                    .gen_errors
                                    .push(format!("seed {seed}: {e:#}"));
                                continue;
                            }
                        };
                        let outcome = worker
                            .run(
                                &case,
                                Duration::from_secs(common.timeout),
                                common.drops,
                                &common.out,
                            )
                            .await;
                        let mut s = stats.lock().expect("stats");
                        s.record(&scenario, &outcome);
                        let mut new = vec![];
                        for d in &outcome.divergences {
                            let sig = d.signature();
                            let count = s.signatures.entry(sig.clone()).or_default();
                            *count += 1;
                            if *count == 1 {
                                new.push(sig);
                            }
                        }
                        for f in &outcome.failures {
                            let sig =
                                format!("failure:{}", f.split(':').next().unwrap_or_default());
                            let short: String = f.chars().take(160).collect();
                            let count =
                                s.failure_kinds.entry(format!("{sig} {short}")).or_default();
                            *count += 1;
                            if *count == 1 {
                                new.push(format!("{sig} {short}"));
                            }
                        }
                        drop(s);
                        for sig in new {
                            let kind =
                                if sig.starts_with("failure:") { "failures" } else { "findings" };
                            if let Ok(dir) =
                                save_finding(&common.out, kind, &sig, &scenario, &outcome)
                            {
                                eprintln!(
                                    "seed {seed}: new {kind} {sig} -> {}\n{}",
                                    dir.display(),
                                    summarize(&outcome)
                                );
                            }
                        }
                    }
                }));
            }
            let stats_task = {
                let stats = Arc::clone(&stats);
                let out = common.out.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        let s = stats.lock().expect("stats");
                        let _ = std::fs::write(
                            out.join("stats.json"),
                            serde_json::to_vec_pretty(&s.json()).unwrap_or_default(),
                        );
                    }
                })
            };
            for h in handles {
                let _ = h.await;
            }
            stats_task.abort();
            let s = stats.lock().expect("stats");
            std::fs::write(common.out.join("stats.json"), serde_json::to_vec_pretty(&s.json())?)?;
            println!("{}", serde_json::to_string_pretty(&s.json())?);
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
struct Stats {
    cases: u64,
    ops: u64,
    built_blocks: u64,
    agree: u64,
    diverged: u64,
    failed: u64,
    by_profile: BTreeMap<String, u64>,
    signatures: BTreeMap<String, u64>,
    failure_kinds: BTreeMap<String, u64>,
    gen_errors: Vec<String>,
    started: Option<Instant>,
    resets: u64,
    invalid_builds: u64,
    drops: u64,
    restarts: u64,
    safe_blocks: u64,
    sequenced_blocks: u64,
}

impl Stats {
    fn record(&mut self, scenario: &Scenario, outcome: &Outcome) {
        self.started.get_or_insert_with(Instant::now);
        self.cases += 1;
        let profile = scenario.name.split_whitespace().next().unwrap_or_default().to_string();
        *self.by_profile.entry(profile).or_default() += 1;
        if let Some((_, records)) = outcome.records.first() {
            self.ops += records.len() as u64;
            for r in records {
                let report = r.response.get("report");
                let len = |k: &str| {
                    report
                        .and_then(|v| v.get(k))
                        .and_then(|v| v.as_array())
                        .map_or(0, |a| a.len() as u64)
                };
                self.resets += len("resets");
                self.drops += len("drops");
                self.restarts += u64::from(r.op == "restart");
                self.invalid_builds += r
                    .el
                    .iter()
                    .filter(|e| matches!(e, base_diff_cl::ElEvent::Built { result, .. } if result.starts_with("INVALID")))
                    .count() as u64;
            }
            if let Some(safe) = records
                .last()
                .and_then(|r| r.response.get("report"))
                .and_then(|r| r.get("safe"))
                .and_then(|s| s.get("number"))
                .and_then(|n| n.as_u64())
            {
                self.safe_blocks += safe;
            }
            self.sequenced_blocks += scenario.sequenced_to;
            self.built_blocks += records
                .iter()
                .flat_map(|r| &r.el)
                .filter(|e| matches!(e, base_diff_cl::ElEvent::Built { .. }))
                .count() as u64;
        }
        if !outcome.failures.is_empty() {
            self.failed += 1;
        } else if !outcome.divergences.is_empty() {
            self.diverged += 1;
        } else {
            self.agree += 1;
        }
    }

    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "cases": self.cases,
            "ops": self.ops,
            "referenceBuiltBlocks": self.built_blocks,
            "agree": self.agree,
            "diverged": self.diverged,
            "failed": self.failed,
            "elapsedSecs": self.started.map(|s| s.elapsed().as_secs()),
            "byProfile": self.by_profile,
            "divergenceSignatures": self.signatures,
            "failureKinds": self.failure_kinds,
            "genErrors": self.gen_errors.iter().take(50).collect::<Vec<_>>(),
            "genErrorCount": self.gen_errors.len(),
            "referenceResets": self.resets,
            "referenceInvalidBuilds": self.invalid_builds,
            "referenceDrops": self.drops,
            "restarts": self.restarts,
            "finalSafeBlocks": self.safe_blocks,
            "sequencedBlocks": self.sequenced_blocks,
        })
    }
}
