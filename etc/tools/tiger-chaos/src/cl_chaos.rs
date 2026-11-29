//! EL+CL crash mode: tiger with its embedded consensus layer (`tiger node --cl`, launch name
//! `tigercl`) follows a live devnet while the driver kills it mid-derivation (SIGKILL, SIGTERM
//! then SIGKILL, a kill while it reopens) or restarts it with a `TIGER_FAULT` store fault armed,
//! which reaches the CL's safe-head database through its file hooks. A reader thread checks
//! every forkchoice tag tiger serves against a base-consensus + base-reth reference node of the
//! same devnet; after every crash the safe-head database left on disk must agree with the
//! reference, and once tiger is back it must catch up and its database must agree with its own
//! EL.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use base_diff_fuzz::{NodeClient, NodeProcess, Rng};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{NodeProcs, SmallDisk, StoreFault};

/// Settings of an EL+CL crash campaign.
#[derive(Debug, Clone)]
pub struct ClChaosConfig {
    /// Directory of the campaign: tiger's datadir (`tigercl/`), its log, kept datadirs and the
    /// report.
    pub root: PathBuf,
    /// Launch script (`<launch> tigercl <datadir>` runs `tiger node --cl` on the devnet).
    pub launch: PathBuf,
    /// tiger as `name=http_url,auth_url`.
    pub tiger: String,
    /// tiger's CL JSON-RPC URL (`--rpc.port`: `optimism_syncStatus`, `optimism_safeHeadAtL1Block`).
    pub tiger_cl: String,
    /// The reference node's EL JSON-RPC URL (base-reth of a base-consensus + base-reth pair).
    pub reference_el: String,
    /// The reference node's CL JSON-RPC URL (base-consensus).
    pub reference_cl: String,
    /// Path of tiger's safe-head database (`--safedb.path`).
    pub safedb: PathBuf,
    /// Campaign seed.
    pub seed: u64,
    /// How long the campaign runs.
    pub hours: f64,
    /// Seconds tiger runs between chaos actions, as `min..max`.
    pub interval: (u64, u64),
    /// Percentage of restarts with a store fault armed.
    pub fault_percent: u64,
    /// Fault modes to arm.
    pub fault_modes: Vec<String>,
    /// How long tiger may take after a reopen to reach the safe block it had before.
    pub catch_up: Duration,
    /// Stateless mode: tiger runs `--stateless.upstream <this>` (a full node's HTTP RPC with
    /// the debug API) and starts on a fresh datadir `stateless_behind` blocks behind its tip.
    pub stateless_upstream: Option<String>,
    /// How far behind the upstream's tip a fresh stateless datadir starts.
    pub stateless_behind: u64,
    /// Percentage of chaos actions that wipe the datadir and start a stateless node again behind.
    pub fresh_percent: u64,
    /// Percentage of fresh starts at `latest`, which must land on the upstream's finalized block.
    pub latest_percent: u64,
    /// Percentage of chaos actions that hold the safe-head database's file system full (it is
    /// mounted as a tmpfs of its own, filled with a ballast) for 5 to 60 seconds while tiger runs.
    pub safedb_hold_percent: u64,
}

/// A violation of the EL+CL crash mode.
#[derive(Debug, Clone, Serialize)]
pub struct ClViolation {
    /// What broke.
    pub kind: String,
    /// The process lifetime it happened in.
    pub epoch: u64,
    /// Seconds since the campaign started.
    pub at: f64,
    /// What was expected and what tiger did.
    pub detail: Value,
}

/// One entry of tiger's safe-head database: the L2 safe head derived up to an L1 block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SafeDbEntry {
    /// The L1 block hash.
    pub l1_hash: B256,
    /// The L2 safe head's number.
    pub l2_number: u64,
    /// The L2 safe head's hash.
    pub l2_hash: B256,
}

/// tiger's safe-head database file (`tiger/cl/src/safedb.rs`): an append-only log of 89-byte
/// records (kind, L1 number, L1 hash, L2 hash, L2 number, all big-endian, then the first 8 bytes
/// of the body's SHA-256), replayed until the first torn or corrupt record.
#[derive(Debug, Clone, Copy)]
pub struct SafeDbFile;

impl SafeDbFile {
    const BODY: usize = 81;
    const RECORD: usize = Self::BODY + 8;

    /// The entries `path` holds, keyed by L1 number, as tiger replays them on open.
    pub fn entries(path: &Path) -> BTreeMap<u64, SafeDbEntry> {
        let mut entries = BTreeMap::new();
        let Ok(bytes) = fs::read(path) else { return entries };
        for record in bytes.chunks_exact(Self::RECORD) {
            let (body, sum) = record.split_at(Self::BODY);
            if &Sha256::digest(body)[..8] != sum {
                break;
            }
            let l1_number = u64::from_be_bytes(body[1..9].try_into().expect("8 bytes"));
            let entry = SafeDbEntry {
                l1_hash: B256::from_slice(&body[9..41]),
                l2_hash: B256::from_slice(&body[41..73]),
                l2_number: u64::from_be_bytes(body[73..81].try_into().expect("8 bytes")),
            };
            match body[0] {
                1 => {
                    entries.insert(l1_number, entry);
                }
                2 => {
                    // base-consensus's reset: drop from the first entry at or after the origin
                    // whose L2 head reaches the reset head, and record the head at the origin.
                    let first = entries
                        .range(l1_number..)
                        .find(|(_, e)| e.l2_number >= entry.l2_number)
                        .map(|(&n, _)| n);
                    if let Some(first) = first {
                        entries.split_off(&first);
                        entries.insert(l1_number, entry);
                    }
                }
                _ => break,
            }
        }
        entries
    }
}

/// A forkchoice tag's block as a node serves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct Tagged {
    number: u64,
    hash: B256,
}

/// State the driver shares with the reader thread.
#[derive(Debug, Default)]
struct ClShared {
    started: Mutex<Option<Instant>>,
    /// Readers check only while set (tiger is up and its reopen was checked).
    open: AtomicBool,
    stop: AtomicBool,
    epoch: AtomicU64,
    /// The highest safe and finalized blocks tiger served in the current epoch.
    safe: Mutex<Option<Tagged>>,
    finalized: Mutex<Option<Tagged>>,
    /// The CL's safe head (`optimism_syncStatus`) last read in the current epoch.
    cl_safe: Mutex<Option<Tagged>>,
    /// Reads that compared the CL's heads with the EL's tags.
    cl_reads: AtomicU64,
    /// The highest safe block tiger served in any epoch.
    max_safe: AtomicU64,
    reads: AtomicU64,
    violations: Mutex<Vec<ClViolation>>,
    events: Mutex<BTreeMap<String, u64>>,
}

impl ClShared {
    fn now(&self) -> f64 {
        self.started.lock().expect("started").map_or(0.0, |s| s.elapsed().as_secs_f64())
    }

    fn violation(&self, kind: &str, detail: Value) {
        let violation = ClViolation {
            kind: kind.to_owned(),
            epoch: self.epoch.load(Ordering::SeqCst),
            at: self.now(),
            detail,
        };
        eprintln!("VIOLATION {}", serde_json::to_string(&violation).unwrap_or_default());
        self.violations.lock().expect("violations").push(violation);
    }

    fn event(&self, kind: &str) {
        *self.events.lock().expect("events").entry(kind.to_owned()).or_default() += 1;
    }
}

/// The EL+CL crash campaign.
#[derive(Debug)]
pub struct ClChaos {
    config: ClChaosConfig,
    rng: Rng,
    proc: NodeProcess,
    tiger: NodeClient,
    tiger_cl: NodeClient,
    reference: NodeClient,
    reference_cl: NodeClient,
    shared: Arc<ClShared>,
    /// Set just before the driver kills tiger on purpose.
    expected_death: Arc<AtomicBool>,
    /// The start block of a fresh stateless datadir whose CL has not reset onto the backfilled
    /// chain yet.
    backfill: Option<u64>,
    /// The newest L1 block the safe-head database held after a full-disk hold: every later
    /// replay of the file must still reach it.
    hold_mark: Option<u64>,
}

impl ClChaos {
    /// Starts tiger (on its existing datadir, if any) and runs the campaign until `hours` pass,
    /// writing `report.json` in the root after every action. Returns the violations.
    pub fn run(config: ClChaosConfig) -> eyre::Result<Vec<ClViolation>> {
        fs::create_dir_all(&config.root)?;
        let jwt = config.root.join("jwt.hex");
        let tiger = NodeClient::parse(&config.tiger, &jwt)?;
        let tiger_cl = NodeClient::parse(&format!("tiger-cl={0},{0}", config.tiger_cl), &jwt)?;
        let reference =
            NodeClient::parse(&format!("reference={0},{0}", config.reference_el), &jwt)?;
        let reference_cl =
            NodeClient::parse(&format!("reference-cl={0},{0}", config.reference_cl), &jwt)?;
        let proc = NodeProcess::new("tigercl".into(), config.launch.clone(), config.root.clone());
        let mut this = Self {
            rng: Rng::new(&[config.seed, 0xc1c4a05]),
            config,
            proc,
            tiger,
            tiger_cl,
            reference,
            reference_cl,
            shared: Arc::new(ClShared::default()),
            expected_death: Arc::new(AtomicBool::new(false)),
            backfill: None,
            hold_mark: None,
        };
        if this.config.safedb_hold_percent > 0
            && let Some(dir) = this.config.safedb.parent()
        {
            // The safe-head database gets a file system of its own to fill (kept across the
            // campaign's datadir wipes).
            fs::create_dir_all(dir)?;
            let mounted = fs::read_to_string("/proc/mounts")?
                .lines()
                .any(|l| l.split_whitespace().nth(1) == dir.to_str());
            if !mounted && !SmallDisk::mount(dir)? {
                eyre::bail!("could not mount a tmpfs on {}", dir.display());
            }
        }
        *this.shared.started.lock().expect("started") = Some(Instant::now());
        let reader = {
            let (shared, tiger, tiger_cl, reference) = (
                Arc::clone(&this.shared),
                this.tiger.clone(),
                this.tiger_cl.clone(),
                this.reference.clone(),
            );
            thread::spawn(move || Self::read_loop(&shared, &tiger, &tiger_cl, &reference))
        };
        let result = this.drive();
        this.shared.stop.store(true, Ordering::SeqCst);
        let _ = reader.join();
        this.proc.stop(false);
        this.write_report()?;
        result?;
        Ok(this.shared.violations.lock().expect("violations").clone())
    }

    fn drive(&mut self) -> eyre::Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(self.config.hours * 3600.0);
        if self.config.stateless_upstream.is_some() && !self.proc.datadir().exists() {
            self.fresh_start()?;
        } else {
            self.spawn()?;
            self.proc.wait_ready(&self.tiger)?;
            self.reopened(None)?;
        }
        while Instant::now() < deadline {
            let (min, max) = self.config.interval;
            let live = Duration::from_secs(self.rng.range(min, max.max(min + 1)));
            if !self.live_for(live) {
                // tiger died without being killed: an armed fault, or a crash.
                self.recover()?;
                continue;
            }
            if self.config.stateless_upstream.is_some()
                && self.rng.chance(self.config.fresh_percent)
            {
                self.kill(Duration::ZERO, false);
                self.expected_death.store(false, Ordering::SeqCst);
                self.fresh_start()?;
                self.write_report()?;
                continue;
            }
            if self.rng.chance(self.config.safedb_hold_percent) {
                self.hold_safedb_disk()?;
                self.write_report()?;
                continue;
            }
            match self.rng.below(100) {
                0..40 => {
                    self.shared.event("kill");
                    self.kill(Duration::ZERO, false);
                }
                40..60 => {
                    self.shared.event("killDuring");
                    let delay = Duration::from_millis(self.rng.below(2000));
                    self.kill(delay, false);
                }
                60..75 => {
                    self.shared.event("termThenKill");
                    let delay = Duration::from_millis(self.rng.below(1500));
                    self.kill(delay, true);
                }
                _ => {
                    self.shared.event("restart");
                    self.close();
                    if !self.proc.stop(false) {
                        self.shared
                            .violation("stop", json!({ "log": self.log_tail(), "clean": false }));
                    }
                }
            }
            self.recover()?;
            self.write_report()?;
        }
        Ok(())
    }

    /// Lets tiger run for `duration`; false when it died on its own meanwhile.
    fn live_for(&mut self, duration: Duration) -> bool {
        let until = Instant::now() + duration;
        while Instant::now() < until {
            if !self.proc.alive() {
                self.close();
                return false;
            }
            thread::sleep(Duration::from_millis(200));
        }
        true
    }

    fn close(&self) {
        self.shared.open.store(false, Ordering::SeqCst);
    }

    /// Kills tiger after `delay` (with `term`, SIGTERM first) and waits for it to exit.
    fn kill(&mut self, delay: Duration, term: bool) {
        self.close();
        let expected = Arc::clone(&self.expected_death);
        let killer = NodeProcs::kill_after(self.proc.datadir(), delay, term, move || {
            expected.store(true, Ordering::SeqCst);
        });
        let _ = killer.join();
        self.proc.stop(true);
    }

    /// After tiger stopped (killed, crashed, or stopped cleanly): checks the safe-head database
    /// it left, restarts it (maybe with a fault armed, maybe killing it again while it reopens),
    /// and checks the reopened node.
    fn recover(&mut self) -> eyre::Result<()> {
        self.proc.stop(true);
        let log = self.log_since_start();
        let expected = self.expected_death.swap(false, Ordering::SeqCst);
        if log.contains("tiger-fault:") {
            self.shared.event("faultCrash");
        } else if !expected && !log.contains("shutting down") {
            self.shared.violation("died", json!({ "log": self.log_tail() }));
            self.keep("died")?;
        }
        let crashed = SafeDbFile::entries(&self.config.safedb);
        self.check_safedb_against_reference(&crashed, "crashed");
        if let Some(mark) = self.hold_mark
            && crashed.keys().next_back().is_none_or(|last| *last < mark)
        {
            self.shared.violation(
                "safedb-lost-after-hold",
                json!({ "mark": mark, "replayed": crashed.keys().next_back(), "fileLen": fs::metadata(&self.config.safedb).map(|m| m.len()).ok() }),
            );
        }
        let before = self.shared.max_safe.load(Ordering::SeqCst);
        self.proc.fault = self
            .rng
            .chance(self.config.fault_percent)
            .then(|| StoreFault::random(&mut self.rng, &self.config.fault_modes));
        if let Some(spec) = &self.proc.fault {
            self.shared.event(&format!("fault:{}", spec.split("mode=").nth(1).unwrap_or("?")));
        }
        for attempt in 0..3 {
            self.spawn()?;
            if attempt < 2 && self.rng.chance(20) {
                self.shared.event("killDuringReopen");
                let delay = Duration::from_millis(self.rng.below(1500));
                self.kill(delay, false);
                self.expected_death.store(false, Ordering::SeqCst);
                continue;
            }
            break;
        }
        if let Err(error) = self.proc.wait_ready(&self.tiger) {
            if self.log_since_start().contains("tiger-fault:") {
                // The armed fault crashed it while it opened: reopen unarmed.
                self.shared.event("faultCrashOnOpen");
            } else {
                self.shared.violation(
                    "reopen",
                    json!({ "error": format!("{error:#}"), "log": self.log_tail() }),
                );
                self.keep("reopen")?;
            }
            self.proc.stop(true);
            self.proc.fault = None;
            self.spawn()?;
            self.proc.wait_ready(&self.tiger)?;
        }
        self.reopened(Some(before))
    }

    /// Checks a freshly (re)opened tiger: its tags are canonical on the reference, it catches up
    /// to the safe block it served before within `catch_up`, and its safe-head database agrees
    /// with its own EL. Then lets the reader in for a new epoch.
    fn reopened(&mut self, before: Option<u64>) -> eyre::Result<()> {
        if let Some(start) = self.backfill {
            return self.watch_backfill(start, false, None);
        }
        let epoch = self.shared.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        *self.shared.safe.lock().expect("safe") = None;
        *self.shared.finalized.lock().expect("finalized") = None;
        *self.shared.cl_safe.lock().expect("cl safe") = None;
        for tag in ["safe", "finalized"] {
            if let Some(block) = Self::tagged(&self.tiger, tag) {
                Self::check_canonical(
                    &self.shared,
                    &self.reference,
                    &format!("reopen-{tag}"),
                    block,
                );
            }
        }
        self.shared.open.store(true, Ordering::SeqCst);
        if let Some(before) = before {
            let started = Instant::now();
            loop {
                let safe = Self::tagged(&self.tiger, "safe").map_or(0, |b| b.number);
                if safe >= before {
                    self.shared.event("caughtUp");
                    break;
                }
                if !self.proc.alive() {
                    // An armed fault crashed it; the main loop recovers.
                    return Ok(());
                }
                if started.elapsed() > self.config.catch_up {
                    // A validator waits for gossip before derivation starts (as base-consensus
                    // does), so a reopen without a single gossip peer is a peer-liveness
                    // failure, told apart from a node that had peers and still fell behind.
                    let kind = if Self::never_had_peers(&self.log_since_start()) {
                        "catch-up-no-peers"
                    } else {
                        "catch-up"
                    };
                    self.shared.violation(
                        kind,
                        json!({ "safeBefore": before, "safeNow": safe, "epoch": epoch, "log": self.log_tail() }),
                    );
                    self.keep(kind)?;
                    break;
                }
                thread::sleep(Duration::from_millis(500));
            }
        }
        self.check_safe_head_at_current_l1();
        let entries = SafeDbFile::entries(&self.config.safedb);
        self.check_safedb_against_reference(&entries, "reopened");
        // Every entry's L2 block must be tiger's own canonical block at that height.
        for entry in entries.values().rev().take(16) {
            let got = self
                .tiger
                .result("eth_getBlockByNumber", &json!([format!("{:#x}", entry.l2_number), false]))
                .ok()
                .and_then(|b| b["hash"].as_str().and_then(|h| h.parse::<B256>().ok()));
            if got.is_some_and(|h| h != entry.l2_hash) {
                self.shared.violation("safedb-vs-el", json!({ "entry": entry, "tigerBlock": got }));
            }
        }
        Ok(())
    }

    /// Holds the safe-head database's file system full while tiger runs, then frees it: tiger
    /// must keep running, the database must append again (its replay must pass the newest L1
    /// block it held before the hold) and agree with the reference, and later replays must keep
    /// what it held after the hold.
    fn hold_safedb_disk(&mut self) -> eyre::Result<()> {
        let Some(dir) = self.config.safedb.parent().map(Path::to_path_buf) else { return Ok(()) };
        let last = |path: &Path| SafeDbFile::entries(path).keys().next_back().copied();
        let before = last(&self.config.safedb);
        let leave = self.rng.below(400);
        let (avail, ok) = SmallDisk::fill(&dir, leave)?;
        self.shared.event(if ok { "safedbDiskFull" } else { "safedbDiskFillFailed" });
        let hold = Duration::from_secs(self.rng.range(5, 61));
        let alive = self.live_for(hold);
        SmallDisk::release(&dir);
        if !alive {
            // It died under the full disk: the main loop's recovery reports how.
            self.shared.violation(
                "died-on-full-safedb",
                json!({ "avail": avail, "leave": leave, "log": self.log_tail() }),
            );
            self.keep("died-on-full-safedb")?;
            return self.recover();
        }
        let started = Instant::now();
        loop {
            let now = last(&self.config.safedb);
            if now > before {
                self.shared.event("safedbAppendedAfterHold");
                break;
            }
            if started.elapsed() > Duration::from_secs(120) {
                let len = fs::metadata(&self.config.safedb).map(|m| m.len()).ok();
                self.shared.violation(
                    "safedb-stuck-after-hold",
                    json!({ "before": before, "now": now, "fileLen": len, "holdSecs": hold.as_secs(), "log": self.log_tail() }),
                );
                self.keep("safedb-stuck-after-hold")?;
                break;
            }
            thread::sleep(Duration::from_millis(500));
        }
        let entries = SafeDbFile::entries(&self.config.safedb);
        self.check_safedb_against_reference(&entries, "afterHold");
        self.hold_mark = entries.keys().next_back().copied();
        Ok(())
    }

    /// Wipes tiger's datadir and starts a stateless node `stateless_behind` blocks behind the
    /// upstream's tip, or at `latest`, sometimes killing it while it backfills. The start must be
    /// the requested block when the upstream has finalized it, and the upstream's finalized block
    /// otherwise.
    fn fresh_start(&mut self) -> eyre::Result<()> {
        let upstream = self.config.stateless_upstream.clone().expect("stateless mode");
        let node = NodeClient::parse(
            &format!("upstream={upstream},{upstream}"),
            &self.config.root.join("jwt.hex"),
        )?;
        let tip = node.result("eth_blockNumber", &json!([]))?;
        let tip = u64::from_str_radix(tip.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16)?;
        let finalized = |node: &NodeClient| Self::tagged(node, "finalized").map_or(0, |b| b.number);
        // Some starts ask for `latest`; a start above the upstream's finalized block lands on it.
        let latest = self.rng.chance(self.config.latest_percent);
        let requested = if latest {
            "latest".to_owned()
        } else {
            tip.saturating_sub(self.config.stateless_behind).to_string()
        };
        let finalized_before = finalized(&node);
        let datadir = self.proc.datadir();
        if datadir.exists() {
            fs::remove_dir_all(&datadir)?;
        }
        // A safe-head database outside the datadir (on its own file system) goes with it.
        let _ = fs::remove_file(&self.config.safedb);
        self.hold_mark = None;
        fs::write(
            self.config.root.join("stateless.env"),
            format!(
                "CL_STATELESS=\"--stateless.upstream {upstream} --stateless.start {requested}\"\n"
            ),
        )?;
        self.shared.event(if latest { "freshStartLatest" } else { "freshStart" });
        self.proc.fault = None;
        self.spawn()?;
        self.proc.wait_ready(&self.tiger)?;
        let finalized_after = finalized(&node);
        // `tiger: stateless start at block <number> <hash>`
        let log = self.log_since_start();
        let line = log.lines().find(|l| l.contains("stateless start at block")).unwrap_or_default();
        let words: Vec<&str> = line.split_whitespace().collect();
        let start = words.get(5).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
        let hash = words.get(6).and_then(|h| h.parse::<B256>().ok());
        let expected = match requested.parse::<u64>() {
            Ok(n) if n <= finalized_before => n..=n,
            _ => finalized_before..=finalized_after,
        };
        let upstream_hash = Self::block_hash(&node, &format!("{start:#x}"));
        if !expected.contains(&start) || hash.is_none() || hash != upstream_hash {
            self.shared.violation(
                "stateless-start",
                json!({
                    "requested": requested, "line": line, "upstreamHash": upstream_hash,
                    "finalized": [finalized_before, finalized_after],
                }),
            );
        }
        self.shared.max_safe.store(start, Ordering::SeqCst);
        self.backfill = Some(start);
        let kill_at =
            self.rng.chance(50).then(|| Duration::from_millis(500 + self.rng.below(15_000)));
        self.watch_backfill(start, true, kill_at)
    }

    /// Watches a fresh stateless node until its CL resets onto the backfilled chain and derives
    /// past the start block: until the reset the CL holds its unsafe head (at the start block on
    /// a fresh datadir; base-consensus: SYNCING never advances it), the reset names the start as safe and
    /// finalized, and the first safe block above the start is the reference's. `kill_at` kills
    /// it that long into the backfill, before the reset, and recovers.
    fn watch_backfill(
        &mut self,
        start: u64,
        fresh: bool,
        kill_at: Option<Duration>,
    ) -> eyre::Result<()> {
        let epoch = self.shared.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        *self.shared.safe.lock().expect("safe") = None;
        *self.shared.finalized.lock().expect("finalized") = None;
        *self.shared.cl_safe.lock().expect("cl safe") = None;
        let started = Instant::now();
        let timeout = self.config.catch_up * 2;
        let mut reset = None;
        // A fresh datadir holds the start block; one reopened mid-backfill holds the EL head it
        // reopened at (its first non-zero reading).
        let mut hold = fresh.then_some(start);
        let mut advanced = false;
        loop {
            if !self.proc.alive() {
                // An armed fault or a crash: the main loop recovers.
                return Ok(());
            }
            let log = self.log_since_start();
            if reset.is_none()
                && let Some(line) = log.lines().find(|l| l.contains("tiger-cl: reset to safe"))
            {
                let words: Vec<&str> = line.split_whitespace().collect();
                let field = |name: &str| {
                    words
                        .iter()
                        .position(|w| *w == name)
                        .and_then(|i| words.get(i + 1)?.parse::<u64>().ok())
                };
                if field("safe") != Some(start) || field("finalized") != Some(start) {
                    self.shared
                        .violation("stateless-reset", json!({ "start": start, "line": line }));
                }
                self.shared.event("statelessReset");
                // Readers check the tags from the reset on.
                self.shared.open.store(true, Ordering::SeqCst);
                reset = Some(started.elapsed().as_secs_f64());
            }
            if reset.is_none() {
                if let Some(at) = kill_at
                    && started.elapsed() >= at
                {
                    self.shared.event("killMidBackfill");
                    self.kill(Duration::ZERO, false);
                    return self.recover();
                }
                let unsafe_head = self
                    .tiger_cl
                    .result("optimism_syncStatus", &json!([]))
                    .ok()
                    .and_then(|s| s["unsafe_l2"]["number"].as_u64());
                // The unsafe head may read zero before the CL has a forkchoice state.
                let unsafe_head = unsafe_head.filter(|n| *n > 0);
                if hold.is_none() {
                    hold = unsafe_head;
                }
                if !advanced
                    && unsafe_head.is_some_and(|n| Some(n) != hold)
                    && !self.log_since_start().contains("tiger-cl: reset to safe")
                {
                    advanced = true;
                    self.shared.violation(
                        "stateless-unsafe-advanced",
                        json!({ "start": start, "held": hold, "unsafe": unsafe_head, "log": self.log_tail() }),
                    );
                }
            } else if let Some(safe) = Self::sync_status(&self.tiger_cl).map(|h| h[0])
                && safe.number > start
            {
                let reference = Self::block_hash(&self.reference, &format!("{:#x}", safe.number));
                if reference.is_some_and(|h| h != safe.hash) {
                    self.shared.violation(
                        "stateless-safe",
                        json!({ "start": start, "tiger": safe, "reference": reference }),
                    );
                }
                self.shared.event("statelessDerived");
                eprintln!(
                    "stateless epoch {epoch}: start {start} reset after {:.1}s, safe {} after {:.1}s",
                    reset.unwrap_or_default(),
                    safe.number,
                    started.elapsed().as_secs_f64()
                );
                self.backfill = None;
                return Ok(());
            }
            if started.elapsed() > timeout {
                let kind =
                    if reset.is_some() { "stateless-no-derive" } else { "stateless-no-reset" };
                self.shared.violation(
                    kind,
                    json!({ "start": start, "epoch": epoch, "log": self.log_tail() }),
                );
                self.keep(kind)?;
                self.backfill = None;
                self.shared.open.store(true, Ordering::SeqCst);
                return Ok(());
            }
            thread::sleep(Duration::from_millis(250));
        }
    }

    /// tiger's `optimism_safeHeadAtL1Block` at its current L1 block names its CL's safe head, when
    /// neither moved across the reads.
    fn check_safe_head_at_current_l1(&self) {
        let status = |node: &NodeClient| node.result("optimism_syncStatus", &json!([])).ok();
        let Some(before) = status(&self.tiger_cl) else { return };
        let Some(l1) = before["current_l1"]["number"].as_u64().filter(|n| *n > 0) else { return };
        let answer =
            self.tiger_cl.result("optimism_safeHeadAtL1Block", &json!([format!("{l1:#x}")]));
        let Some(after) = status(&self.tiger_cl) else { return };
        if before["safe_l2"] != after["safe_l2"] || before["current_l1"] != after["current_l1"] {
            return;
        }
        self.shared.event("safeHeadAtL1Checked");
        let head = answer.as_ref().ok().map(|a| a["safeHead"]["hash"].clone());
        if head.as_ref() != Some(&after["safe_l2"]["hash"]) {
            self.shared.violation(
                "safedb-vs-cl-safe",
                json!({ "l1": l1, "safeHeadAtL1Block": format!("{answer:?}"), "safe_l2": after["safe_l2"] }),
            );
        }
    }

    /// Every entry of tiger's safe-head database names the reference's canonical block at its
    /// L2 number, and where the reference keeps an entry at the same L1 block, the same safe
    /// head.
    fn check_safedb_against_reference(&self, entries: &BTreeMap<u64, SafeDbEntry>, when: &str) {
        self.shared.event(&format!("safedbChecked:{when}"));
        let mut canonical: HashMap<u64, Option<B256>> = HashMap::new();
        for (&l1_number, entry) in entries.iter().rev().take(32) {
            let reference_hash = *canonical.entry(entry.l2_number).or_insert_with(|| {
                Self::block_hash(&self.reference, &format!("{:#x}", entry.l2_number))
            });
            if reference_hash.is_some_and(|h| h != entry.l2_hash) {
                self.shared.violation(
                    &format!("safedb-noncanonical-{when}"),
                    json!({ "l1": l1_number, "entry": entry, "reference": reference_hash }),
                );
                continue;
            }
            let Ok(answer) = self
                .reference_cl
                .result("optimism_safeHeadAtL1Block", &json!([format!("{l1_number:#x}")]))
            else {
                continue;
            };
            let keyed = answer["l1Block"]["number"].as_u64();
            let head = answer["safeHead"]["hash"].as_str().and_then(|h| h.parse::<B256>().ok());
            if keyed == Some(l1_number) && head.is_some_and(|h| h != entry.l2_hash) {
                self.shared.violation(
                    &format!("safedb-mismatch-{when}"),
                    json!({ "l1": l1_number, "entry": entry, "reference": answer }),
                );
            }
        }
    }

    fn read_loop(
        shared: &ClShared,
        tiger: &NodeClient,
        tiger_cl: &NodeClient,
        reference: &NodeClient,
    ) {
        while !shared.stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(250));
            if !shared.open.load(Ordering::SeqCst) {
                continue;
            }
            let epoch = shared.epoch.load(Ordering::SeqCst);
            let before = Self::sync_status(tiger_cl);
            // Read in the order the tags move past each other (finalized, safe, latest), so a
            // forkchoice update between two reads cannot make them look out of order.
            let finalized = Self::tagged(tiger, "finalized");
            let safe = Self::tagged(tiger, "safe");
            let latest = Self::tagged(tiger, "latest");
            let after = Self::sync_status(tiger_cl);
            // A read that straddled a kill belongs to no epoch.
            if !shared.open.load(Ordering::SeqCst) || shared.epoch.load(Ordering::SeqCst) != epoch {
                continue;
            }
            shared.reads.fetch_add(1, Ordering::SeqCst);
            for (tag, block, last) in
                [("safe", safe, &shared.safe), ("finalized", finalized, &shared.finalized)]
            {
                let Some(block) = block else { continue };
                let mut last = last.lock().expect("tag");
                if let Some(prev) = *last
                    && block.number < prev.number
                {
                    shared.violation(
                        &format!("{tag}-backwards"),
                        json!({ "before": prev, "now": block }),
                    );
                }
                if last.is_none_or(|prev| block.number > prev.number) {
                    *last = Some(block);
                    Self::check_canonical(shared, reference, tag, block);
                }
            }
            if let Some(safe) = safe {
                shared.max_safe.fetch_max(safe.number, Ordering::SeqCst);
            }
            // The CL's heads, where they did not move across the EL reads, are the EL's tags.
            if let (Some(before), Some(after)) = (before, after) {
                shared.cl_reads.fetch_add(1, Ordering::SeqCst);
                for (tag, i, el) in [("safe", 0, safe), ("finalized", 1, finalized)] {
                    if before[i] == after[i]
                        && el.is_some_and(|el| el != before[i])
                        && !Self::status_reaches(tiger_cl, i, el)
                    {
                        shared.violation(
                            &format!("el-cl-{tag}"),
                            json!({ "cl": before[i], "el": el }),
                        );
                    }
                }
                let mut last = shared.cl_safe.lock().expect("cl safe");
                if let Some(prev) = *last
                    && after[0].number < prev.number
                {
                    shared
                        .violation("cl-safe-backwards", json!({ "before": prev, "now": after[0] }));
                }
                *last = Some(after[0]);
            }
            if let (Some(latest), Some(safe), Some(finalized)) = (latest, safe, finalized)
                && !(finalized.number <= safe.number && safe.number <= latest.number)
            {
                shared.violation(
                    "tag-order",
                    json!({ "latest": latest, "safe": safe, "finalized": finalized }),
                );
            }
        }
    }

    /// `block` (served as `tag`) must be the reference's block at its height, when the
    /// reference has one.
    fn check_canonical(shared: &ClShared, reference: &NodeClient, tag: &str, block: Tagged) {
        let reference_hash = Self::block_hash(reference, &format!("{:#x}", block.number));
        if reference_hash.is_some_and(|h| h != block.hash) {
            shared.violation(
                &format!("{tag}-noncanonical"),
                json!({ "tiger": block, "reference": reference_hash }),
            );
        }
    }

    /// tiger's CL `[safe_l2, finalized_l2]` from `optimism_syncStatus`, once it has them.
    /// Whether the CL's head `i` (0 safe, 1 finalized) reaches `el` within two seconds: the CL
    /// publishes its heads after the forkchoice update that moved the EL's tag, so a read can
    /// land between the two.
    fn status_reaches(tiger_cl: &NodeClient, i: usize, el: Option<Tagged>) -> bool {
        let Some(el) = el else { return true };
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(2) {
            // The EL's tag is checked against the reference chain on its own.
            if Self::sync_status(tiger_cl).is_some_and(|heads| heads[i].number >= el.number) {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn sync_status(node: &NodeClient) -> Option<[Tagged; 2]> {
        let status = node.result("optimism_syncStatus", &json!([])).ok()?;
        let head = |key: &str| {
            Some(Tagged {
                number: status[key]["number"].as_u64()?,
                hash: status[key]["hash"].as_str()?.parse().ok()?,
            })
        };
        let heads = [head("safe_l2")?, head("finalized_l2")?];
        // Until the CL has its first forkchoice state it reports zero heads.
        (!heads[0].hash.is_zero()).then_some(heads)
    }

    fn tagged(node: &NodeClient, tag: &str) -> Option<Tagged> {
        let block = node.result("eth_getBlockByNumber", &json!([tag, false])).ok()?;
        Some(Tagged {
            number: u64::from_str_radix(block["number"].as_str()?.trim_start_matches("0x"), 16)
                .ok()?,
            hash: block["hash"].as_str()?.parse().ok()?,
        })
    }

    fn block_hash(node: &NodeClient, number: &str) -> Option<B256> {
        let block = node.result("eth_getBlockByNumber", &json!([number, false])).ok()?;
        block["hash"].as_str()?.parse().ok()
    }

    /// Starts tiger, marking the start in its log.
    fn spawn(&mut self) -> eyre::Result<()> {
        let mut log =
            fs::OpenOptions::new().create(true).append(true).open(self.proc.log_path())?;
        std::io::Write::write_all(&mut log, b"launch: start\n")?;
        self.proc.spawn(false)
    }

    /// Whether every libp2p status line in `log` (`tiger-cl: libp2p: N peers, ...`) reports 0
    /// peers, and there is at least one.
    fn never_had_peers(log: &str) -> bool {
        let mut counts = log.lines().filter_map(|l| {
            l.split("libp2p: ").nth(1)?.split_once(" peers,")?.0.parse::<u64>().ok()
        });
        let first = counts.next();
        first == Some(0) && counts.all(|c| c == 0)
    }

    /// The current process's part of tiger's log.
    fn log_since_start(&self) -> String {
        let text = fs::read(self.proc.log_path()).unwrap_or_default();
        let text = String::from_utf8_lossy(&text).into_owned();
        match text.rfind("launch: start") {
            Some(at) => text[at..].to_owned(),
            None => text,
        }
    }

    fn log_tail(&self) -> Vec<String> {
        let log = self.log_since_start();
        let lines: Vec<&str> = log.lines().collect();
        lines[lines.len().saturating_sub(30)..].iter().map(|l| (*l).to_owned()).collect()
    }

    /// Copies tiger's datadir (stopped or not) for a repro.
    fn keep(&self, kind: &str) -> eyre::Result<()> {
        let kept = self
            .config
            .root
            .join(format!("kept-{kind}-{}", self.shared.epoch.load(Ordering::SeqCst)));
        if !kept.exists() {
            crate::copy_dir(&self.proc.datadir(), &kept)?;
        }
        Ok(())
    }

    fn write_report(&self) -> eyre::Result<()> {
        let report = json!({
            "seconds": self.shared.now(),
            "epochs": self.shared.epoch.load(Ordering::SeqCst),
            "reads": self.shared.reads.load(Ordering::SeqCst),
            "clReads": self.shared.cl_reads.load(Ordering::SeqCst),
            "maxSafe": self.shared.max_safe.load(Ordering::SeqCst),
            "events": *self.shared.events.lock().expect("events"),
            "violations": *self.shared.violations.lock().expect("violations"),
        });
        fs::write(self.config.root.join("report.json"), serde_json::to_vec_pretty(&report)?)?;
        Ok(())
    }
}
