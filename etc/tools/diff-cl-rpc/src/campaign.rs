//! The live RPC campaign: sends every generated case to all nodes at once, compares the
//! answers with the first node (the reference), and periodically checks sync status, the
//! execution/consensus head agreement of every node, and the safe-head databases.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use eyre::Context;
use rand::{SeedableRng, rngs::StdRng};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    Answer, Case, Class, Generator, Heights, HttpClient, JsonDiff, JsonRpc, Node, Normalizer,
    RESET_DERIVATION, RawRequest, SafeDbDump, SyncCheck,
};

/// Running totals, written to `summary.json` after every report interval.
#[derive(Debug, Default, Serialize)]
pub struct Totals {
    /// Cases sent.
    pub cases: u64,
    /// Cases whose answers matched on the first attempt.
    pub matched_first: u64,
    /// Cases that matched only after retrying (head movement).
    pub matched_retry: u64,
    /// Cases that never matched.
    pub diverged: u64,
    /// Head-dependent cases never sent while all nodes reported the same sync status (the
    /// nodes' heads differed throughout; persistent differences are the sync check's findings).
    pub unsettled: u64,
    /// Cases per method.
    pub per_method: BTreeMap<String, u64>,
    /// Divergences per signature.
    pub findings: BTreeMap<String, u64>,
    /// Known divergences per label and signature.
    pub known: BTreeMap<String, u64>,
    /// Expected safe-head differences by class and pair (such as `reset-anchor`).
    pub expected: BTreeMap<String, u64>,
    /// Sync-status comparisons.
    pub sync_checks: u64,
    /// Safe-head database comparisons and entries compared.
    pub safedb_checks: u64,
    /// Safe-head entries compared in total.
    pub safedb_entries: u64,
    /// Derivation resets sent.
    pub resets: u64,
    /// Node errors (unreachable, malformed answers) by node.
    pub node_errors: BTreeMap<String, u64>,
}

/// Campaign settings.
#[derive(Debug, Clone)]
pub struct CampaignConfig {
    /// Output directory.
    pub out: PathBuf,
    /// RNG seed.
    pub seed: u64,
    /// How long to run.
    pub duration: Duration,
    /// L1 JSON-RPC for checking L1 references.
    pub l1: Option<HttpClient>,
    /// Comparison options.
    pub normalizer: Normalizer,
    /// Interval between derivation resets (`admin_resetDerivationPipeline` on every node), or
    /// `None` for no resets.
    pub reset_every: Option<Duration>,
    /// Interval between safe-head database comparisons.
    pub safedb_every: Duration,
    /// Sends `admin_postUnsafePayload` payloads with undecodable transactions.
    pub undecodable_tx_payloads: bool,
    /// Known divergences: (`*`-separated substrings that all occur in a finding signature, label). Matching divergences are
    /// counted under `known` instead of being recorded as findings.
    pub known: Vec<(String, String)>,
}

/// The live RPC campaign.
#[derive(Debug)]
pub struct Campaign {
    /// Nodes with consensus RPC; the first is the reference.
    pub nodes: Vec<Node>,
    /// Nodes without consensus RPC yet: only their heads are checked, against the reference.
    pub followers: Vec<Node>,
    /// Settings.
    pub config: CampaignConfig,
    /// Case generator.
    pub generator: Generator,
    /// Totals.
    pub totals: Totals,
    /// Sync-status checker.
    pub sync: SyncCheck,
    /// Safe-head join point of each node (see [`SafeDbDump::compare_live`]).
    pub joins: BTreeMap<String, u64>,
    /// Safe-head keys the last safe-head database comparison classified as expected, per node.
    pub safedb_expected: BTreeMap<String, BTreeSet<u64>>,
}

impl Campaign {
    /// Creates a campaign.
    pub fn new(nodes: Vec<Node>, config: CampaignConfig) -> Self {
        let (nodes, followers): (Vec<Node>, Vec<Node>) = nodes.into_iter().partition(|n| n.cl.is_some());
        let generator = Generator {
            rng: StdRng::seed_from_u64(config.seed),
            heights: Heights::default(),
            recent_payload: None,
            protected_peers: Vec::new(),
            undecodable_tx_payloads: config.undecodable_tx_payloads,
        };
        let sync = SyncCheck::new(config.l1);
        Self { nodes, followers, config, generator, totals: Totals::default(), sync, joins: BTreeMap::new(), safedb_expected: BTreeMap::new() }
    }

    /// Runs until the duration elapses.
    pub fn run(&mut self) -> eyre::Result<()> {
        fs::create_dir_all(self.config.out.join("findings"))?;
        // Start from empty block lists on every node.
        self.cleanup();
        let start = Instant::now();
        let mut last_heights = Instant::now() - Duration::from_secs(3600);
        let mut last_sync = Instant::now();
        let mut last_payload = Instant::now() - Duration::from_secs(3600);
        let mut last_safedb = Instant::now();
        let mut last_reset = Instant::now();
        let mut last_report = Instant::now();
        let mut last_cleanup = Instant::now();
        while start.elapsed() < self.config.duration {
            if last_heights.elapsed() > Duration::from_secs(5) {
                if let Err(e) = self.refresh_heights() {
                    self.node_error("ref", &e);
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
                last_heights = Instant::now();
            }
            if last_payload.elapsed() > Duration::from_secs(60) {
                self.generator.recent_payload = Self::recent_payload(&self.nodes[0]).ok();
                last_payload = Instant::now();
            }
            if last_sync.elapsed() > Duration::from_secs(15) {
                self.sync_check();
                last_sync = Instant::now();
            }
            if last_safedb.elapsed() > self.config.safedb_every {
                self.safedb_check();
                last_safedb = Instant::now();
            }
            if let Some(every) = self.config.reset_every
                && last_reset.elapsed() > every
            {
                self.reset_derivation();
                last_reset = Instant::now();
            }
            if last_cleanup.elapsed() > Duration::from_secs(120) {
                self.cleanup();
                last_cleanup = Instant::now();
            }
            let case = self.generator.next_case();
            self.run_case(&case);
            if last_report.elapsed() > Duration::from_secs(60) {
                self.write_summary()?;
                last_report = Instant::now();
            }
        }
        self.write_summary()
    }

    fn node_error(&mut self, node: &str, e: &eyre::Report) {
        *self.totals.node_errors.entry(node.to_string()).or_default() += 1;
        eprintln!("node error {node}: {e:#}");
    }

    fn refresh_heights(&mut self) -> eyre::Result<()> {
        let s = JsonRpc::sync_status(&self.nodes[0])?;
        let n = |k: &str| s[k]["number"].as_u64().unwrap_or(0);
        let genesis_l1 = self.generator.heights.genesis_l1;
        self.generator.heights = Heights {
            unsafe_l2: n("unsafe_l2"),
            safe_l2: n("safe_l2"),
            finalized_l2: n("finalized_l2"),
            head_l1: n("head_l1"),
            current_l1: n("current_l1"),
            finalized_l1: n("finalized_l1"),
            genesis_l1,
        };
        if genesis_l1 == 0 {
            let cfg = JsonRpc::call(self.nodes[0].cl()?, "optimism_rollupConfig", json!([]))?;
            self.generator.heights.genesis_l1 =
                cfg["genesis"]["l1"]["number"].as_u64().unwrap_or(0);
        }
        Ok(())
    }

    /// Builds an execution payload envelope from the reference execution node's latest block.
    pub fn recent_payload(node: &Node) -> eyre::Result<Value> {
        let b = JsonRpc::call(&node.el, "eth_getBlockByNumber", json!(["latest", false]))?;
        let mut txs = Vec::new();
        for i in 0..b["transactions"].as_array().map_or(0, |t| t.len()) {
            txs.push(JsonRpc::call(
                &node.el,
                "eth_getRawTransactionByBlockNumberAndIndex",
                json!([b["number"], format!("0x{i:x}")]),
            )?);
        }
        let mut payload = json!({
            "parentHash": b["parentHash"],
            "feeRecipient": b["miner"],
            "stateRoot": b["stateRoot"],
            "receiptsRoot": b["receiptsRoot"],
            "logsBloom": b["logsBloom"],
            "prevRandao": b["mixHash"],
            "blockNumber": b["number"],
            "gasLimit": b["gasLimit"],
            "gasUsed": b["gasUsed"],
            "timestamp": b["timestamp"],
            "extraData": b["extraData"],
            "baseFeePerGas": b["baseFeePerGas"],
            "blockHash": b["hash"],
            "transactions": txs,
            "withdrawals": [],
            "blobGasUsed": b["blobGasUsed"],
            "excessBlobGas": b["excessBlobGas"],
        });
        if !b["withdrawalsRoot"].is_null() {
            payload["withdrawalsRoot"] = b["withdrawalsRoot"].clone();
        }
        Ok(
            json!({"parentBeaconBlockRoot": b["parentBeaconBlockRoot"], "executionPayload": payload}),
        )
    }

    /// Sends `req` to every node at the same time.
    pub fn send_all(&self, case: &Case, req: &RawRequest) -> Vec<Answer> {
        thread::scope(|s| {
            let handles: Vec<_> =
                self.nodes.iter().map(|n| s.spawn(move || n.cl.as_ref().expect("checked at start").send(req))).collect();
            handles
                .into_iter()
                .map(|h| self.config.normalizer.answer(case, &h.join().expect("sender thread")))
                .collect()
        })
    }

    const fn tries(class: Class) -> usize {
        match class {
            Class::Static | Class::Shape => 3,
            Class::Live => 12,
            Class::Mutating => 1,
        }
    }

    /// Runs one case and records the outcome.
    pub fn run_case(&mut self, case: &Case) {
        self.totals.cases += 1;
        *self.totals.per_method.entry(case.method.clone()).or_default() += 1;
        let tries = Self::tries(case.class);
        let mut answers = Vec::new();
        for attempt in 0..tries {
            answers = self.send_all(case, &case.req);
            if answers.iter().all(|a| *a == answers[0]) {
                if attempt == 0 {
                    self.totals.matched_first += 1;
                } else {
                    self.totals.matched_retry += 1;
                }
                return;
            }
            thread::sleep(Duration::from_millis(250));
        }
        if case.class == Class::Live {
            // Head-dependent answers may differ only because the nodes' heads differ. Resend
            // the case at a moment when every node reports the same sync status; a difference
            // then is a divergence.
            for _ in 0..15 {
                let statuses: Vec<_> =
                    self.nodes.iter().map(|n| JsonRpc::sync_status(n).ok()).collect();
                if statuses.iter().all(|s| s.is_some() && *s == statuses[0]) {
                    answers = self.send_all(case, &case.req);
                    if answers.iter().all(|a| *a == answers[0]) {
                        self.totals.matched_retry += 1;
                        return;
                    }
                    let after: Vec<_> =
                        self.nodes.iter().map(|n| JsonRpc::sync_status(n).ok()).collect();
                    if after == statuses {
                        self.totals.diverged += 1;
                        self.record(case, &answers);
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
            self.totals.unsettled += 1;
            return;
        }
        self.totals.diverged += 1;
        self.record(case, &answers);
    }

    fn record(&mut self, case: &Case, answers: &[Answer]) {
        // A failed exchange is a finding only when the node is down afterwards (the request may
        // have crashed it); otherwise it is counted as a transient node error.
        let failed: Vec<usize> =
            (0..answers.len()).filter(|i| answers[*i].body == json!({"transportError": true})).collect();
        if !failed.is_empty() {
            thread::sleep(Duration::from_secs(2));
            let down: Vec<String> = failed
                .iter()
                .filter(|i| JsonRpc::sync_status(&self.nodes[**i]).is_err())
                .map(|i| self.nodes[*i].name.clone())
                .collect();
            if down.is_empty() {
                for i in failed {
                    *self.totals.node_errors.entry(self.nodes[i].name.clone()).or_default() += 1;
                }
                return;
            }
        }
        let (idx, (path, l, r)) = answers
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, a)| {
                let left = json!({"status": answers[0].status, "media": answers[0].media, "body": answers[0].body});
                let right = json!({"status": a.status, "media": a.media, "body": a.body});
                JsonDiff::first(&left, &right).map(|d| (i, d))
            })
            .expect("a differing answer");
        let family = case.label.split('/').next().unwrap_or_default().to_string();
        let sig = format!(
            "{family} {} vs {}: {}",
            self.nodes[0].name,
            self.nodes[idx].name,
            JsonDiff::signature(&path, &l, &r)
        );
        if let Some((_, label)) = self.config.known.iter().find(|(pat, _)| pat.split('*').all(|part| sig.contains(part))) {
            *self.totals.known.entry(format!("{label}: {sig}")).or_default() += 1;
            return;
        }
        if case.method == "optimism_safeHeadAtL1Block" && self.safedb_class_explains(idx, answers) {
            *self.totals.expected.entry(format!("safedb class: {sig}")).or_default() += 1;
            return;
        }
        let count = self.totals.findings.entry(sig.clone()).or_default();
        *count += 1;
        if *count > 1 {
            return;
        }
        let minimized = if case.class == Class::Mutating { None } else { self.minimize(case) };
        let n = self.totals.findings.len();
        let dir = self.config.out.join("findings").join(format!("{n:04}"));
        let report = json!({
            "signature": sig,
            "label": case.label,
            "class": case.class,
            "request": case.req,
            "minimizedRequest": minimized,
            "diffPath": path,
            "left": l,
            "right": r,
            "answers": self.nodes.iter().zip(answers).map(|(n, a)| json!({"node": n.name, "answer": a})).collect::<Vec<_>>(),
            "heights": self.generator.heights,
            "time": Self::now(),
        });
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(
            dir.join("finding.json"),
            serde_json::to_string_pretty(&report).unwrap_or_default(),
        );
        eprintln!("FINDING {n}: {sig}");
    }

    /// Simplifies a diverging JSON request (drops members, params and batch items, resets the
    /// id) while the nodes still disagree.
    fn minimize(&self, case: &Case) -> Option<RawRequest> {
        let mut best: Value = serde_json::from_str(&case.req.body).ok()?;
        let diverges = |v: &Value| {
            let mut req = case.req.clone();
            req.body = v.to_string();
            let answers = self.send_all(case, &req);
            !answers.iter().all(|a| *a == answers[0])
        };
        let mut changed = true;
        while changed {
            changed = false;
            for cand in Self::simplifications(&best) {
                if diverges(&cand) && diverges(&cand) {
                    best = cand;
                    changed = true;
                    break;
                }
            }
        }
        let mut req = case.req.clone();
        req.body = best.to_string();
        Some(req)
    }

    fn simplifications(v: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        match v {
            Value::Array(a) => {
                for i in 0..a.len() {
                    let mut c = a.clone();
                    c.remove(i);
                    out.push(Value::Array(c));
                }
            }
            Value::Object(o) => {
                if o.get("id").is_some_and(|id| *id != json!(1)) {
                    let mut c = o.clone();
                    c.insert("id".into(), json!(1));
                    out.push(Value::Object(c));
                }
                if let Some(Value::Array(p)) = o.get("params") {
                    for i in 0..p.len() {
                        let mut c = o.clone();
                        let mut p = p.clone();
                        p.remove(i);
                        c.insert("params".into(), Value::Array(p));
                        out.push(Value::Object(c));
                    }
                    for (i, item) in p.iter().enumerate() {
                        if let Value::Object(fields) = item {
                            for k in fields.keys() {
                                let mut f = fields.clone();
                                f.remove(k);
                                let mut p = p.clone();
                                p[i] = Value::Object(f);
                                let mut c = o.clone();
                                c.insert("params".into(), Value::Array(p));
                                out.push(Value::Object(c));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn sync_check(&mut self) {
        self.totals.sync_checks += 1;
        let all: Vec<Node> = self.nodes.iter().chain(&self.followers).cloned().collect();
        for issue in self.sync.check(&all) {
            *self.totals.findings.entry(issue.signature.clone()).or_default() += 1;
            if self.totals.findings[&issue.signature] == 1 {
                let n = self.totals.findings.len();
                let dir = self.config.out.join("findings").join(format!("{n:04}"));
                let _ = fs::create_dir_all(&dir);
                let _ = fs::write(
                    dir.join("finding.json"),
                    serde_json::to_string_pretty(&issue).unwrap_or_default(),
                );
                eprintln!("FINDING {n}: {}", issue.signature);
            }
        }
    }

    /// Whether the two answers differ because of a safe-head key a fresh safe-head database
    /// comparison classifies as expected for that node (such as a reset anchor or gap). Each side
    /// answers its latest entry at or below the queried L1 block, so the higher of the two
    /// answered keys is the one whose entry the nodes disagree on.
    fn safedb_class_explains(&mut self, idx: usize, answers: &[Answer]) -> bool {
        let keys: Vec<Option<u64>> = [&answers[0], &answers[idx]]
            .iter()
            .map(|a| a.body["result"]["l1Block"]["number"].as_u64())
            .collect();
        let Some(key) = keys.iter().copied().collect::<Option<Vec<u64>>>().and_then(|k| k.into_iter().max())
        else {
            return false;
        };
        self.safedb_check();
        self.safedb_expected.get(&self.nodes[idx].name).is_some_and(|set| set.contains(&key))
    }

    fn safedb_check(&mut self) {
        self.totals.safedb_checks += 1;
        match SafeDbDump::compare_live(&self.nodes, &mut self.joins) {
            Ok((entries, issues)) => {
                self.totals.safedb_entries += entries as u64;
                self.safedb_expected.clear();
                for issue in issues {
                    let sig = issue["signature"].as_str().unwrap_or("safedb").to_string();
                    if issue.get("expected").is_some() {
                        let keys = issue["keys"].as_array().into_iter().flatten().filter_map(Value::as_u64);
                        self.safedb_expected
                            .entry(issue["node"].as_str().unwrap_or_default().to_string())
                            .or_default()
                            .extend(keys);
                        *self.totals.expected.entry(sig).or_default() += 1;
                        continue;
                    }
                    let count = self.totals.findings.entry(sig.clone()).or_default();
                    *count += 1;
                    if *count == 1 {
                        let n = self.totals.findings.len();
                        let dir = self.config.out.join("findings").join(format!("{n:04}"));
                        let _ = fs::create_dir_all(&dir);
                        let _ = fs::write(
                            dir.join("finding.json"),
                            serde_json::to_string_pretty(&issue).unwrap_or_default(),
                        );
                        eprintln!("FINDING {n}: {sig}");
                    }
                }
            }
            Err(e) => self.node_error("safedb", &e),
        }
    }

    /// Resets derivation on every node at once; the following safe-head comparisons check that
    /// the safe-head databases recover identically.
    fn reset_derivation(&mut self) {
        self.totals.resets += 1;
        let case = Case {
            label: format!("{RESET_DERIVATION}/scheduled"),
            method: RESET_DERIVATION.into(),
            class: Class::Mutating,
            req: RawRequest::json_post(
                json!({"jsonrpc": "2.0", "id": 1, "method": RESET_DERIVATION, "params": []})
                    .to_string(),
            ),
        };
        self.run_case(&case);
    }

    /// Removes everything the mutating cases blocked or protected, on every node, so block
    /// lists stay small and real peers stay reachable.
    fn cleanup(&self) {
        let lists = [
            ("opp2p_listBlockedPeers", "opp2p_unblockPeer"),
            ("opp2p_listBlockedAddrs", "opp2p_unblockAddr"),
            ("opp2p_listBlockedSubnets", "opp2p_unblockSubnet"),
        ];
        for node in &self.nodes {
            let Some(cl) = &node.cl else { continue };
            for (list, unblock) in lists {
                if let Ok(Value::Array(items)) = JsonRpc::call(cl, list, json!([])) {
                    for item in items {
                        let _ = JsonRpc::call(cl, unblock, json!([item]));
                    }
                }
            }
            let _ = JsonRpc::call(cl, "admin_setRecoverMode", json!([false]));
        }
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    /// Writes `summary.json`.
    pub fn write_summary(&self) -> eyre::Result<()> {
        let path = self.config.out.join("summary.json");
        let v = json!({"time": Self::now(), "nodes": self.nodes.iter().map(|n| &n.name).collect::<Vec<_>>(), "followers": self.followers.iter().map(|n| &n.name).collect::<Vec<_>>(),
            "heights": self.generator.heights, "totals": self.totals, "lag": self.sync.lag_stats()});
        fs::write(&path, serde_json::to_string_pretty(&v)?).wrap_err("summary")
    }
}
