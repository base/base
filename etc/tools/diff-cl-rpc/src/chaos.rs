//! Crash and restart testing of a live node: kills it (SIGKILL at random points, SIGTERM,
//! SIGTERM then SIGKILL, again while it reopens), fills its disk, and after each recovery checks
//! what it persisted and that it converges back to the reference.
//!
//! Checks:
//! - durability: after a kill, the offline safe-head database still holds every entry the node
//!   served before it died (`optimism_safeHeadAtL1Block` reads only committed entries);
//! - monotonicity: within one process lifetime the safe and finalized heads never go back;
//! - reopen: the first heads the restarted node reports are on the reference chain, and its
//!   execution and consensus heads agree;
//! - convergence: within a deadline the node's heads, output roots and safe-head entries
//!   equal the reference's.

use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use eyre::{Context, bail};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde::Serialize;
use serde_json::{Value, json};

use base_tiger_chaos::{SmallDisk, StoreFault};

use crate::{JsonRpc, Node, SafeDbDump, SafeHeadEntry, SyncCheck};

/// Chaos settings.
#[derive(Debug, Clone)]
pub struct ChaosConfig {
    /// Launch script, run as `SCRIPT KIND DATADIR OFFSET`.
    pub launch: PathBuf,
    /// Node kind passed to the script (`base` or `tiger`).
    pub kind: String,
    /// The target's datadir. It should be its own filesystem for the full-disk action.
    pub datadir: PathBuf,
    /// Port offset passed to the script.
    pub offset: u16,
    /// Output directory.
    pub out: PathBuf,
    /// RNG seed.
    pub seed: u64,
    /// How long to run.
    pub duration: Duration,
    /// Safe-head database file inside the datadir, for offline dumps.
    pub safedb: PathBuf,
    /// Checkpoint database file inside the datadir, for offline dumps (base-consensus only).
    pub checkpoint: Option<PathBuf>,
    /// Offline dump command for nodes that are not base-consensus (`tiger cl dump`), run as
    /// `CMD --datadir DATADIR --safedb.path SAFEDB`; its stdout is the shared dump schema.
    pub dump_cmd: Option<String>,
    /// Percent of rounds that fill the disk (0 disables the full-disk action).
    pub full_disk_percent: u32,
    /// Percent of restarts armed with a random `TIGER_FAULT` store fault (tiger only).
    pub fault_percent: u32,
    /// `TIGER_FAULT` modes to draw from.
    pub fault_modes: Vec<String>,
    /// How long the node may take to converge after a restart.
    pub converge_deadline: Duration,
}

/// The action applied in one round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Action {
    /// SIGKILL.
    Kill,
    /// SIGTERM, then wait for exit.
    Term,
    /// SIGTERM, then SIGKILL up to 1.5 s later (inside the shutdown drain).
    TermKill,
    /// SIGKILL, restart, and SIGKILL again 0 to 3 s into reopening, up to three times.
    KillReopen,
    /// Fill the disk for a while, then free it.
    FullDisk,
}

/// Running totals.
#[derive(Debug, Default, Serialize)]
pub struct ChaosTotals {
    /// Rounds per action.
    pub actions: BTreeMap<String, u64>,
    /// Restarts.
    pub restarts: u64,
    /// Rounds that converged.
    pub converged: u64,
    /// Issues by signature.
    pub findings: BTreeMap<String, u64>,
    /// Expected safe-head differences by class and pair (such as `reset-anchor`).
    pub expected: BTreeMap<String, u64>,
    /// Safe-head entries checked for durability.
    pub durable_entries_checked: u64,
    /// Reopens where the finalized head was below the last one served before the crash, and the
    /// largest such gap (an observation, not a failure: compare with the reference client).
    pub finalized_regressions: u64,
    /// Largest finalized regression across a restart.
    pub max_finalized_regression: u64,
    /// Same for the safe head.
    pub safe_regressions: u64,
    /// Largest safe regression across a restart.
    pub max_safe_regression: u64,
    /// Seconds to converge after restarts (sum, for the mean).
    pub converge_secs_total: u64,
}

/// The chaos driver.
#[derive(Debug)]
pub struct Chaos {
    /// The undisturbed reference.
    pub reference: Node,
    /// The node under test.
    pub target: Node,
    /// Settings.
    pub config: ChaosConfig,
    /// Totals.
    pub totals: ChaosTotals,
    rng: StdRng,
    child: Option<Child>,
    epoch: u64,
    /// Entries served by the target in the current epoch, by L1 number.
    served: BTreeMap<u64, SafeHeadEntry>,
    /// Highest safe and finalized numbers served in the current epoch.
    last_heads: (u64, u64),
    fault_rng: base_diff_fuzz::Rng,
    /// The `TIGER_FAULT` armed in the current epoch.
    armed: Option<String>,
    joins: BTreeMap<String, u64>,
    /// Whether the disk may have been full since the datadir was created: set when full-disk
    /// rounds are enabled, since earlier sessions on the same datadir filled it too. A safe-head write that fails on a full
    /// disk is logged and dropped by both clients, so the key keeps the earlier safe head from
    /// the same L1 block.
    disk_was_full: bool,
}

impl Chaos {
    /// Creates a driver.
    pub fn new(reference: Node, target: Node, config: ChaosConfig) -> Self {
        let rng = StdRng::seed_from_u64(config.seed);
        let fault_rng = base_diff_fuzz::Rng::new(&[config.seed, 0xc1]);
        let disk_was_full = config.full_disk_percent > 0;
        Self {
            reference,
            target,
            config,
            totals: ChaosTotals::default(),
            rng,
            child: None,
            epoch: 0,
            served: BTreeMap::new(),
            last_heads: (0, 0),
            fault_rng,
            armed: None,
            joins: BTreeMap::new(),
            disk_was_full,
        }
    }

    fn issue(&mut self, signature: String, details: Value) {
        let count = self.totals.findings.entry(signature.clone()).or_default();
        *count += 1;
        eprintln!("ISSUE epoch {}: {signature}", self.epoch);
        if *count == 1 {
            let n = self.totals.findings.len();
            let dir = self.config.out.join("findings").join(format!("{n:04}"));
            let _ = fs::create_dir_all(&dir);
            let _ = fs::write(
                dir.join("finding.json"),
                serde_json::to_string_pretty(
                    &json!({"signature": signature, "epoch": self.epoch, "details": details}),
                )
                .unwrap_or_default(),
            );
            let log = self.config.out.join(format!("epoch-{}.log", self.epoch));
            let _ = fs::copy(&log, dir.join("node.log"));
        }
    }

    fn start(&mut self) -> eyre::Result<()> {
        self.start_with(false)
    }

    /// Starts the target; with `arm`, possibly with a random `TIGER_FAULT`.
    fn start_with(&mut self, arm: bool) -> eyre::Result<()> {
        self.epoch += 1;
        self.totals.restarts += 1;
        self.served.clear();
        self.last_heads = (0, 0);
        let log = fs::File::create(self.config.out.join(format!("epoch-{}.log", self.epoch)))?;
        // Keep only the logs of the last few epochs.
        if self.epoch > 5 {
            let _ = fs::remove_file(self.config.out.join(format!("epoch-{}.log", self.epoch - 5)));
        }
        self.armed = (arm
            && self.config.kind == "tiger"
            && self.rng.random_range(0..100) < self.config.fault_percent)
            .then(|| StoreFault::random(&mut self.fault_rng, &self.config.fault_modes));
        if let Some(spec) = &self.armed {
            eprintln!("epoch {}: TIGER_FAULT={spec}", self.epoch);
        }
        let mut cmd = Command::new(&self.config.launch);
        if let Some(spec) = &self.armed {
            cmd.env("TIGER_FAULT", spec);
        }
        let child = cmd
            .arg(&self.config.kind)
            .arg(&self.config.datadir)
            .arg(self.config.offset.to_string())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .wrap_err("launch")?;
        self.child = Some(child);
        Ok(())
    }

    fn signal(&self, sig: i32) {
        if let Some(c) = &self.child {
            // SAFETY: plain kill(2) on our own child's pid.
            unsafe {
                libc::kill(c.id() as i32, sig);
            }
        }
    }

    /// Waits for the child to exit, up to `timeout`; returns whether it exited.
    fn wait_exit(&mut self, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            match self.child.as_mut().map(|c| c.try_wait()) {
                Some(Ok(Some(_))) | None => {
                    self.child = None;
                    return true;
                }
                _ => thread::sleep(Duration::from_millis(50)),
            }
        }
        false
    }

    fn kill_now(&mut self) {
        self.signal(libc::SIGKILL);
        self.wait_exit(Duration::from_secs(30));
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.as_mut().map(|c| c.try_wait()), Some(Ok(None)))
    }

    /// Waits until the target answers `optimism_syncStatus`.
    fn wait_ready(&mut self, timeout: Duration) -> Option<Value> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let Ok(s) = JsonRpc::sync_status(&self.target) {
                return Some(s);
            }
            if !self.alive() {
                return None;
            }
            thread::sleep(Duration::from_millis(200));
        }
        None
    }

    /// Observes the running target for `dur`: monotonic heads, and records served safe-head
    /// entries for the durability check.
    fn observe(&mut self, dur: Duration) {
        let start = Instant::now();
        while start.elapsed() < dur {
            let Ok(s) = JsonRpc::sync_status(&self.target) else {
                thread::sleep(Duration::from_secs(1));
                continue;
            };
            let safe = s["safe_l2"]["number"].as_u64().unwrap_or(0);
            let fin = s["finalized_l2"]["number"].as_u64().unwrap_or(0);
            if safe < self.last_heads.0 || fin < self.last_heads.1 {
                self.issue(
                    format!("chaos/heads went back within a process lifetime: {}", self.target.name),
                    json!({"before": {"safe": self.last_heads.0, "finalized": self.last_heads.1}, "status": s}),
                );
            }
            self.last_heads = (self.last_heads.0.max(safe), self.last_heads.1.max(fin));
            let cur = s["current_l1"]["number"].as_u64().unwrap_or(0);
            if cur > 0
                && self.target.cl.is_some()
                && let Ok(m) = SafeDbDump::fetch_live(&self.target, cur.saturating_sub(3), cur)
            {
                self.served.extend(m);
            }
            thread::sleep(Duration::from_millis(self.rng.random_range(200..2000)));
        }
    }

    fn offline_dump(&self) -> eyre::Result<Value> {
        if let Some(cmd) = &self.config.dump_cmd {
            let out = Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "{cmd} --datadir {} --safedb.path {}",
                    self.config.datadir.display(),
                    self.config.safedb.display()
                ))
                .output()?;
            if !out.status.success() {
                bail!("dump failed: {}", String::from_utf8_lossy(&out.stderr));
            }
            return Ok(serde_json::from_slice(&out.stdout)?);
        }
        SafeDbDump::dump_redb(
            Some(&self.config.safedb),
            self.config.checkpoint.as_deref(),
            &self.config.out.join("scratch"),
        )
    }

    /// After a crash: every entry served before it must be in the database unchanged.
    fn check_durability(&mut self) {
        let dump = match self.offline_dump() {
            Ok(d) => d,
            Err(e) => {
                self.issue(
                    format!("chaos/offline dump failed: {}", self.target.name),
                    json!({"error": format!("{e:#}")}),
                );
                return;
            }
        };
        let stored: BTreeMap<u64, SafeHeadEntry> = dump["safedb"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|e| serde_json::from_value::<SafeHeadEntry>(e.clone()).ok())
                    .map(|e| (e.l1_number, e))
                    .collect()
            })
            .unwrap_or_default();
        self.totals.durable_entries_checked += self.served.len() as u64;
        let lost: Vec<Value> = self
            .served
            .iter()
            // Safe heads derived later from the same L1 block replace its entry, so a served
            // entry may have been superseded by a higher L2 block for the same L1 block.
            .filter(|(k, v)| {
                !stored
                    .get(k)
                    .is_some_and(|s| s.l1_hash == v.l1_hash && s.l2_number >= v.l2_number)
            })
            .take(20)
            .map(|(k, v)| json!({"l1Number": k, "served": v, "stored": stored.get(k)}))
            .collect();
        if !lost.is_empty() {
            self.issue(
                format!(
                    "chaos/served safe-head entry lost or changed after crash: {}",
                    self.target.name
                ),
                json!({"lost": lost, "checkpoints": dump["checkpoints"]}),
            );
        }
        let n = self.epoch;
        let _ = fs::write(self.config.out.join(format!("dump-epoch-{n}.json")), dump.to_string());
        if n > 5 {
            let _ = fs::remove_file(self.config.out.join(format!("dump-epoch-{}.json", n - 5)));
        }
    }

    /// One round: observe, act, recover, check.
    fn round(&mut self) -> eyre::Result<()> {
        let observe = Duration::from_secs(self.rng.random_range(20..240));
        self.observe(observe);
        let actions = [
            Action::Kill,
            Action::Kill,
            Action::Kill,
            Action::Term,
            Action::TermKill,
            Action::KillReopen,
        ];
        let action = if self.rng.random_range(0..100) < self.config.full_disk_percent {
            Action::FullDisk
        } else {
            actions[self.rng.random_range(0..actions.len())]
        };
        *self.totals.actions.entry(format!("{action:?}")).or_default() += 1;
        let before = JsonRpc::sync_status(&self.target).ok();
        let _crashed = match action {
            Action::Kill => {
                // A random point between observations.
                thread::sleep(Duration::from_millis(self.rng.random_range(0..2000)));
                self.kill_now();
                true
            }
            Action::Term => {
                self.signal(libc::SIGTERM);
                if !self.wait_exit(Duration::from_secs(60)) {
                    self.issue(
                        format!("chaos/no exit within 60s of SIGTERM: {}", self.target.name),
                        json!({}),
                    );
                    self.kill_now();
                }
                false
            }
            Action::TermKill => {
                self.signal(libc::SIGTERM);
                thread::sleep(Duration::from_millis(self.rng.random_range(0..1500)));
                self.kill_now();
                true
            }
            Action::KillReopen => {
                self.kill_now();
                for _ in 0..self.rng.random_range(1..=3) {
                    self.check_durability();
                    self.start()?;
                    thread::sleep(Duration::from_millis(self.rng.random_range(0..3000)));
                    self.kill_now();
                }
                true
            }
            Action::FullDisk => {
                self.disk_was_full = true;
                let (avail, filled) =
                    SmallDisk::fill(&self.config.datadir, 1 << 20).unwrap_or((0, false));
                // Mostly short; a third long enough for the execution layer to persist and every L1
                // block's safe-head write to meet the full disk.
                let hold = if self.rng.random_ratio(1, 3) {
                    Duration::from_secs(self.rng.random_range(300..900))
                } else {
                    Duration::from_secs(self.rng.random_range(10..120))
                };
                eprintln!("disk full (filled {avail} free bytes to 1 MiB: {filled}) for {hold:?}");
                let start = Instant::now();
                while start.elapsed() < hold {
                    if !self.alive() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(500));
                }
                SmallDisk::release(&self.config.datadir);
                // A node that survived the full disk keeps running; one that died is
                // restarted below like after a crash.
                if self.alive() {
                    thread::sleep(Duration::from_secs(10));
                    if self.alive() {
                        self.check_running_after_disk()?;
                        return Ok(());
                    }
                }
                self.wait_exit(Duration::from_secs(5));
                true
            }
        };
        // After a clean stop as well: nothing served may be missing from the files.
        self.check_durability();
        let served_before = (self.last_heads, before);
        self.start_with(true)?;
        if self.armed.is_some() {
            // An armed fault crashes the node or fails its writes at some point; let it play
            // out, then restart unarmed, as an operator would.
            let secs = self.rng.random_range(10..90);
            self.observe(Duration::from_secs(secs));
            self.kill_now();
            self.check_durability();
            self.start()?;
        }
        let Some(reopened) = self.wait_ready(Duration::from_secs(120)) else {
            self.issue(
                format!(
                    "chaos/node did not answer within 120s of restart after {action:?}: {}",
                    self.target.name
                ),
                json!({}),
            );
            self.kill_now();
            self.start()?;
            return Ok(());
        };
        // Right after opening, heads not yet loaded read as zero; wait for the safe head.
        let mut reopened = reopened;
        let start = Instant::now();
        while reopened["safe_l2"]["number"].as_u64().unwrap_or(0) == 0 && start.elapsed() < Duration::from_secs(120) {
            thread::sleep(Duration::from_millis(200));
            if let Ok(s) = JsonRpc::sync_status(&self.target) {
                reopened = s;
            }
        }
        self.after_reopen(action, &reopened, served_before.0);
        self.converge(action);
        Ok(())
    }

    fn check_running_after_disk(&mut self) -> eyre::Result<()> {
        self.converge(Action::FullDisk);
        Ok(())
    }

    fn after_reopen(&mut self, action: Action, reopened: &Value, last: (u64, u64)) {
        let safe = reopened["safe_l2"]["number"].as_u64().unwrap_or(0);
        let fin = reopened["finalized_l2"]["number"].as_u64().unwrap_or(0);
        if fin < last.1 {
            self.totals.finalized_regressions += 1;
            self.totals.max_finalized_regression =
                self.totals.max_finalized_regression.max(last.1 - fin);
        }
        if safe < last.0 {
            self.totals.safe_regressions += 1;
            self.totals.max_safe_regression = self.totals.max_safe_regression.max(last.0 - safe);
        }
        // After a clean stop nothing served may be lost.
        if action == Action::Term && (fin < last.1 || safe < last.0) && fin != 0 {
            self.issue(
                format!("chaos/heads went back across a clean stop: {}", self.target.name),
                json!({"before": {"safe": last.0, "finalized": last.1}, "reopened": reopened}),
            );
        }
        let pair = [self.reference.clone(), self.target.clone()];
        let mut sync = SyncCheck::new(None);
        // Only the chain checks matter here: lag is expected right after a restart.
        for issue in sync
            .check(&pair)
            .into_iter()
            .filter(|i| !i.signature.contains("differs from reference"))
        {
            self.issue(
                format!("chaos/after reopen ({action:?}): {}", issue.signature),
                issue.details,
            );
        }
    }

    fn converge(&mut self, action: Action) {
        let start = Instant::now();
        let pair = [self.reference.clone(), self.target.clone()];
        loop {
            let (r, t) =
                (JsonRpc::sync_status(&self.reference), JsonRpc::sync_status(&self.target));
            if let (Ok(r), Ok(t)) = (&r, &t) {
                let same = JsonRpc::heads(r) == JsonRpc::heads(t);
                if same {
                    break;
                }
            }
            if start.elapsed() > self.config.converge_deadline {
                self.issue(
                    format!("chaos/did not converge to the reference after {action:?}: {}", self.target.name),
                    json!({"reference": r.ok(), "target": t.ok(), "secs": start.elapsed().as_secs()}),
                );
                return;
            }
            thread::sleep(Duration::from_millis(500));
        }
        self.totals.converged += 1;
        self.totals.converge_secs_total += start.elapsed().as_secs();
        self.compare_blocks(action);
        if self.target.cl.is_none() {
            self.compare_dump(action);
            return;
        }
        match SafeDbDump::compare_live(&pair, &mut self.joins) {
            Ok((_, issues)) => {
                for mut i in issues {
                    if self.disk_was_full && let Some(diffs) = i["differences"].as_array_mut() {
                        let before = diffs.len();
                        diffs.retain(|d| {
                            !(d["left"]["l1Hash"] == d["right"]["l1Hash"]
                                && d["right"]["l2Number"].as_u64() < d["left"]["l2Number"].as_u64())
                        });
                        if diffs.len() < before {
                            *self.totals.expected.entry(format!("full-disk-dropped-update: {}", self.target.name)).or_default() += 1;
                        }
                        if diffs.is_empty() {
                            continue;
                        }
                    }
                    if i.get("expected").is_some() {
                        let sig = i["signature"].as_str().unwrap_or("expected").to_string();
                        *self.totals.expected.entry(sig).or_default() += 1;
                        continue;
                    }
                    self.issue(
                        format!(
                            "chaos/after {action:?}: {}",
                            i["signature"].as_str().unwrap_or("safedb")
                        ),
                        i,
                    );
                }
            }
            Err(e) => eprintln!("safedb compare: {e:#}"),
        }
        self.compare_outputs(action);
    }

    /// For a target without consensus RPC: compares its safe-head database, read with the dump
    /// command while it runs, with the reference's entries, up to ten L1 blocks below the
    /// reference's current L1 block (both nodes have settled those).
    fn compare_dump(&mut self, action: Action) {
        let (Ok(dump), Ok(status)) = (self.offline_dump(), JsonRpc::sync_status(&self.reference)) else { return };
        let upper = status["current_l1"]["number"].as_u64().unwrap_or(0).saturating_sub(10);
        let theirs: BTreeMap<u64, SafeHeadEntry> = dump["safedb"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| serde_json::from_value::<SafeHeadEntry>(e.clone()).ok())
            .filter(|e| e.l1_number <= upper)
            .map(|e| (e.l1_number, e))
            .collect();
        let Ok(mine) = SafeDbDump::fetch_live(&self.reference, 0, upper) else { return };
        let joined = SafeDbDump::join_point(&mine).max(SafeDbDump::join_point(&theirs));
        let (expected, unexpected) =
            SafeDbDump::classify(&self.reference, (&self.reference.name, &mine), (&self.target.name, &theirs), joined);
        for class in expected.keys() {
            *self.totals.expected.entry(format!("{class}: {} vs {}", self.reference.name, self.target.name)).or_default() += 1;
        }
        if !unexpected.is_empty() {
            let d: Vec<Value> = unexpected
                .iter()
                .take(20)
                .map(|k| json!({"l1Number": k, "reference": mine.get(k), "target": theirs.get(k)}))
                .collect();
            self.issue(format!("chaos/after {action:?}: safedb/entries differ (dump): {}", self.target.name), json!({"upper": upper, "differences": d}));
        }
    }

    /// Compares the execution nodes' blocks (hash and state root) at random safe heights.
    fn compare_blocks(&mut self, action: Action) {
        let Ok(s) = JsonRpc::sync_status(&self.reference) else { return };
        let safe = s["safe_l2"]["number"].as_u64().unwrap_or(0);
        for _ in 0..10 {
            let n = self.rng.random_range(0..=safe);
            let p = json!([format!("0x{n:x}"), false]);
            let get = |node: &Node| {
                JsonRpc::call(&node.el, "eth_getBlockByNumber", p.clone())
                    .map(|b| json!({"hash": b["hash"], "stateRoot": b["stateRoot"], "receiptsRoot": b["receiptsRoot"]}))
            };
            if let (Ok(a), Ok(b)) = (get(&self.reference), get(&self.target))
                && a != b
            {
                self.issue(
                    format!("chaos/execution block differs after {action:?}: {}", self.target.name),
                    json!({"block": n, "reference": a, "target": b}),
                );
            }
        }
    }

    /// Compares `optimism_outputAtBlock` on random safe blocks.
    fn compare_outputs(&mut self, action: Action) {
        let Ok(s) = JsonRpc::sync_status(&self.reference) else { return };
        let safe = s["safe_l2"]["number"].as_u64().unwrap_or(0);
        for _ in 0..10 {
            let n = self.rng.random_range(0..=safe);
            let p = json!([format!("0x{n:x}")]);
            let (Ok(rcl), Ok(tcl)) = (self.reference.cl(), self.target.cl()) else { return };
            let a = JsonRpc::envelope(rcl, "optimism_outputAtBlock", p.clone());
            let b = JsonRpc::envelope(tcl, "optimism_outputAtBlock", p);
            if let (Ok(mut a), Ok(mut b)) = (a, b) {
                for v in [&mut a, &mut b] {
                    if let Some(o) = v.get_mut("result").and_then(|r| r.as_object_mut()) {
                        o.remove("syncStatus");
                    }
                }
                if a != b {
                    self.issue(
                        format!(
                            "chaos/outputAtBlock differs after {action:?}: {}",
                            self.target.name
                        ),
                        json!({"block": n, "reference": a, "target": b}),
                    );
                }
            }
        }
    }

    /// Runs rounds until the duration elapses.
    pub fn run(&mut self) -> eyre::Result<()> {
        fs::create_dir_all(self.config.out.join("findings"))?;
        SmallDisk::release(&self.config.datadir);
        self.start()?;
        if self.wait_ready(Duration::from_secs(300)).is_none() {
            bail!("target did not start");
        }
        self.converge(Action::Term);
        let start = Instant::now();
        while start.elapsed() < self.config.duration {
            if let Err(e) = self.round() {
                eprintln!("round error: {e:#}");
                thread::sleep(Duration::from_secs(5));
            }
            if !self.alive() {
                self.start()?;
                self.wait_ready(Duration::from_secs(120));
            }
            let summary = json!({"epoch": self.epoch, "totals": self.totals});
            let _ = fs::write(
                self.config.out.join("summary.json"),
                serde_json::to_string_pretty(&summary)?,
            );
        }
        self.kill_now();
        Ok(())
    }
}
