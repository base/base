//! Chain-state checks: sync status across nodes, execution/consensus head agreement within a
//! node, and the safe-head database, read live over RPC or offline from base-consensus's redb
//! files.

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use eyre::{Context, eyre};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{HttpClient, JsonRpc, Node};

/// One safe-head database entry: the safe head after deriving from an L1 block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SafeHeadEntry {
    /// L1 block number (the key).
    pub l1_number: u64,
    /// L1 block hash.
    pub l1_hash: String,
    /// Safe L2 block number.
    pub l2_number: u64,
    /// Safe L2 block hash.
    pub l2_hash: String,
}

/// A problem found by a state check.
#[derive(Debug, Clone, Serialize)]
pub struct Issue {
    /// Grouping signature.
    pub signature: String,
    /// Details.
    pub details: Value,
}

const L2_FIELDS: [&str; 4] = ["unsafe_l2", "local_safe_l2", "safe_l2", "finalized_l2"];
const L1_FIELDS: [&str; 5] =
    ["current_l1", "current_l1_finalized", "head_l1", "safe_l1", "finalized_l1"];
const ZERO_HASH: &str = "0x0000000000000000000000000000000000000000000000000000000000000000";

/// Compares sync status across nodes and against the chains.
#[derive(Debug)]
pub struct SyncCheck {
    /// L1 JSON-RPC used to check L1 references.
    pub l1: Option<HttpClient>,
    /// Since when a node's head field has been at a different number from the reference.
    pub lagging_since: BTreeMap<String, Instant>,
    /// Per node and field: samples behind or ahead of the reference, and the largest gap.
    pub lag: BTreeMap<String, (u64, u64)>,
}

impl SyncCheck {
    /// Creates a checker.
    pub const fn new(l1: Option<HttpClient>) -> Self {
        Self { l1, lagging_since: BTreeMap::new(), lag: BTreeMap::new() }
    }

    /// Lag statistics for the summary.
    pub fn lag_stats(&self) -> Value {
        json!(
            self.lag
                .iter()
                .map(|(k, (n, max))| (k.clone(), json!({"samples": n, "maxGap": max})))
                .collect::<BTreeMap<_, _>>()
        )
    }

    fn statuses(nodes: &[Node]) -> Vec<eyre::Result<Value>> {
        thread::scope(|s| {
            let hs: Vec<_> =
                nodes.iter().map(|n| s.spawn(move || JsonRpc::sync_status(n))).collect();
            hs.into_iter().map(|h| h.join().expect("thread")).collect()
        })
    }

    /// Runs one comparison and returns the issues found.
    pub fn check(&mut self, nodes: &[Node]) -> Vec<Issue> {
        let mut issues = Vec::new();
        let mut last = Vec::new();
        for _ in 0..40 {
            last = Self::statuses(nodes);
            if last.iter().all(|s| s.is_ok()) {
                let partial = nodes.iter().any(|n| n.cl.is_none());
                let view = |s: &Value| if partial { JsonRpc::heads(s) } else { s.clone() };
                let first = view(last[0].as_ref().expect("ok"));
                if last.iter().all(|s| view(s.as_ref().expect("ok")) == first) {
                    self.lagging_since.clear();
                    break;
                }
            }
            thread::sleep(Duration::from_millis(250));
        }
        let Ok(reference) = last[0].as_ref() else {
            return issues;
        };
        for (node, status) in nodes.iter().zip(&last) {
            let Ok(status) = status else { continue };
            // Every L2 head must be a block of the reference's chain.
            for field in L2_FIELDS {
                let (num, hash) = (
                    status[field]["number"].as_u64().unwrap_or(0),
                    status[field]["hash"].as_str().unwrap_or(""),
                );
                match JsonRpc::el_hash(&nodes[0], json!(num)) {
                    // A zeroed head means "not known yet" (base-consensus zeroes heads it
                    // has not derived or loaded).
                    Ok(Some((_, h))) if h != hash && hash != ZERO_HASH => issues.push(Issue {
                        signature: format!("sync/{field} off reference chain: {}", node.name),
                        details: json!({"node": node.name, "field": field, "reported": status[field], "referenceHash": h, "status": status}),
                    }),
                    _ => {}
                }
                let ref_num = reference[field]["number"].as_u64().unwrap_or(0);
                let key = format!("{}/{field}", node.name);
                if num != ref_num {
                    let e = self.lag.entry(key.clone()).or_default();
                    e.0 += 1;
                    e.1 = e.1.max(num.abs_diff(ref_num));
                    let since = *self.lagging_since.entry(key.clone()).or_insert_with(Instant::now);
                    let limit = if field == "unsafe_l2" { 120 } else { 600 };
                    if since.elapsed() > Duration::from_secs(limit) {
                        issues.push(Issue {
                            signature: format!("sync/{field} differs from reference for over {limit}s: {}", node.name),
                            details: json!({"node": node.name, "status": status, "reference": reference}),
                        });
                        self.lagging_since.remove(&key);
                    }
                } else {
                    self.lagging_since.remove(&key);
                }
            }
            // L1 references must be blocks of the L1 chain.
            if let Some(l1) = &self.l1 {
                for field in L1_FIELDS {
                    let hash = status[field]["hash"].as_str().unwrap_or(ZERO_HASH);
                    if hash == ZERO_HASH {
                        continue;
                    }
                    let num = status[field]["number"].as_u64().unwrap_or(0);
                    let tmp = Node { name: "l1".into(), cl: None, el: *l1 };
                    if let Ok(Some((_, h))) = JsonRpc::el_hash(&tmp, json!(num))
                        && h != hash
                    {
                        issues.push(Issue {
                            signature: format!("sync/{field} off L1 chain: {}", node.name),
                            details: json!({"node": node.name, "field": field, "reported": status[field], "l1Hash": h}),
                        });
                    }
                }
            }
            if node.cl.is_some() {
                issues.extend(Self::el_agreement(node));
            }
        }
        issues
    }

    /// Checks that a node's consensus heads and its execution node's tags agree: the
    /// execution node's `safe` and `finalized` blocks are the consensus node's safe and
    /// finalized heads, and the unsafe head is canonical in the execution node.
    pub fn el_agreement(node: &Node) -> Vec<Issue> {
        let mut last = json!(null);
        for _ in 0..40 {
            let sample = (|| -> eyre::Result<Value> {
                let s = JsonRpc::sync_status(node)?;
                let safe = JsonRpc::el_hash(node, json!("safe"))?;
                let fin = JsonRpc::el_hash(node, json!("finalized"))?;
                let unsafe_n = s["unsafe_l2"]["number"].as_u64().unwrap_or(0);
                let at_unsafe = JsonRpc::el_hash(node, json!(unsafe_n))?;
                let s2 = JsonRpc::sync_status(node)?;
                Ok(
                    json!({"status": s, "statusAfter": s2, "elSafe": safe, "elFinalized": fin, "elAtUnsafe": at_unsafe}),
                )
            })();
            let Ok(v) = sample else { return Vec::new() };
            let s = &v["status"];
            let pair = |x: &Value| json!([x["number"], x["hash"]]);
            let stable = v["status"] == v["statusAfter"];
            let safe_ok = v["elSafe"] == pair(&s["safe_l2"])
                || (v["elSafe"].is_null() && s["safe_l2"]["number"] == 0);
            let fin_ok = v["elFinalized"] == pair(&s["finalized_l2"])
                || (v["elFinalized"].is_null() && s["finalized_l2"]["number"] == 0);
            let unsafe_ok = v["elAtUnsafe"] == pair(&s["unsafe_l2"]);
            if stable && safe_ok && fin_ok && unsafe_ok {
                return Vec::new();
            }
            last = v;
            thread::sleep(Duration::from_millis(250));
        }
        vec![Issue { signature: format!("el-cl/heads disagree: {}", node.name), details: last }]
    }
}

/// The safe-head database, dumped and compared.
#[derive(Debug, Clone, Copy)]
pub struct SafeDbDump;

const SAFE_HEADS: TableDefinition<'_, u64, &[u8; 72]> = TableDefinition::new("safe_heads");
const CHECKPOINTS: TableDefinition<'_, u8, &[u8; 128]> = TableDefinition::new("checkpoints");

impl SafeDbDump {
    /// Reads every entry with key in `from..=to` through `optimism_safeHeadAtL1Block`. A lookup
    /// returns the entry with the highest key at or below the asked number, so the distinct
    /// answers are exactly the stored entries in the range (plus the one below `from`).
    pub fn fetch_live(
        node: &Node,
        from: u64,
        to: u64,
    ) -> eyre::Result<BTreeMap<u64, SafeHeadEntry>> {
        let mut out = BTreeMap::new();
        let mut n = from;
        while n <= to {
            let end = (n + 499).min(to);
            let calls: Vec<(String, Value)> = (n..=end)
                .map(|i| ("optimism_safeHeadAtL1Block".to_string(), json!([format!("0x{i:x}")])))
                .collect();
            for r in JsonRpc::batch(node.cl()?, &calls)? {
                if r.get("error").is_some() {
                    continue;
                }
                let e = SafeHeadEntry {
                    l1_number: r["l1Block"]["number"]
                        .as_u64()
                        .ok_or_else(|| eyre!("bad safe head answer {r}"))?,
                    l1_hash: r["l1Block"]["hash"].as_str().unwrap_or_default().to_string(),
                    l2_number: r["safeHead"]["number"].as_u64().unwrap_or_default(),
                    l2_hash: r["safeHead"]["hash"].as_str().unwrap_or_default().to_string(),
                };
                if e.l1_number >= from {
                    out.insert(e.l1_number, e);
                }
            }
            n = end + 1;
        }
        Ok(out)
    }

    /// The highest L1 key every node has finished writing: below the lowest `current_l1`.
    pub fn settled_upper(nodes: &[Node]) -> eyre::Result<u64> {
        let mut upper = u64::MAX;
        for n in nodes {
            let s = JsonRpc::sync_status(n)?;
            upper = upper.min(s["current_l1"]["number"].as_u64().unwrap_or(0));
        }
        Ok(upper.saturating_sub(2))
    }

    /// Compares every node's live safe-head entries with the reference's over the settled
    /// range. Returns the number of entries compared and the issues.
    ///
    /// `joins` holds each node's join point: the lowest L1 key it ever held a real (nonzero)
    /// entry for. A node has no entries from before it joined the chain (it started later or
    /// caught up by execution-layer sync), so keys below the later join point of a pair are
    /// classified `pre-join`. A join point never moves up, so a node that later loses entries
    /// above it is still caught.
    pub fn compare_live(nodes: &[Node], joins: &mut BTreeMap<String, u64>) -> eyre::Result<(usize, Vec<Value>)> {
        let cfg = JsonRpc::call(nodes[0].cl()?, "optimism_rollupConfig", json!([]))?;
        let from = cfg["genesis"]["l1"]["number"].as_u64().unwrap_or(0);
        let mut issues = Vec::new();
        let mut compared = 0;
        let upper = Self::settled_upper(nodes)?;
        let reference = Self::fetch_live(&nodes[0], from, upper)?;
        Self::note_join(joins, &nodes[0].name, &reference);
        for node in &nodes[1..] {
            let mut theirs = Self::fetch_live(node, from, upper)?;
            let mut mine = reference.clone();
            if theirs != mine {
                // A write may have been in flight; read both once more.
                thread::sleep(Duration::from_secs(20));
                mine = Self::fetch_live(&nodes[0], from, upper)?;
                theirs = Self::fetch_live(node, from, upper)?;
            }
            compared += mine.len();
            Self::note_join(joins, &node.name, &theirs);
            let joined = joins.get(&nodes[0].name).copied().unwrap_or(0).max(joins.get(&node.name).copied().unwrap_or(0));
            let (expected, unexpected) =
                Self::classify(&nodes[0], (&nodes[0].name, &mine), (&node.name, &theirs), joined);
            for (class, keys) in expected {
                issues.push(json!({
                    "signature": format!("{class}: {} vs {}", nodes[0].name, node.name),
                    "expected": class,
                    "node": node.name,
                    "keys": keys,
                }));
            }
            if !unexpected.is_empty() {
                issues.push(json!({
                    "signature": format!("safedb/entries differ: {} vs {}", nodes[0].name, node.name),
                    "range": [from, upper],
                    "differences": unexpected.into_iter().take(20).map(|k| json!({"l1Number": k, "left": mine.get(&k), "right": theirs.get(&k)})).collect::<Vec<_>>(),
                }));
            }
        }
        Ok((compared, issues))
    }

    /// The lowest key holding a real (nonzero) entry.
    pub fn join_point(m: &BTreeMap<u64, SafeHeadEntry>) -> u64 {
        m.values().find(|e| e.l1_hash != ZERO_HASH).map_or(0, |e| e.l1_number)
    }

    fn note_join(joins: &mut BTreeMap<String, u64>, name: &str, m: &BTreeMap<u64, SafeHeadEntry>) {
        if let Some(k) = m.values().find(|e| e.l1_hash != ZERO_HASH).map(|e| e.l1_number) {
            let j = joins.entry(name.to_string()).or_insert(k);
            *j = (*j).min(k);
        }
    }

    /// Splits the keys whose entries differ into expected classes and unexpected keys.
    /// `reset-anchor` is the entry a reset writes at its safe head's L1 origin (both clients
    /// re-anchor there), recognized by the entry's L2 block having that L1 origin on the
    /// reference chain. `reset-gap` is a key above an anchor that the other node holds for an L2
    /// block at or below the anchor's, which a reset deleted and re-derivation does not write
    /// again. Keys below `joined` are
    /// `pre-join`. The command in `DIFF_CL_CLASSIFIER`, when set, then reclassifies the
    /// remaining keys: it reads `{"left": {"name", "entries"}, "right": {...}, "keys": [...]}`
    /// on stdin and prints `{"expected": {"<class>": [keys]}}`.
    pub fn classify(
        reference: &Node,
        a: (&str, &BTreeMap<u64, SafeHeadEntry>),
        b: (&str, &BTreeMap<u64, SafeHeadEntry>),
        joined: u64,
    ) -> (BTreeMap<String, Vec<u64>>, Vec<u64>) {
        let mut keys: Vec<u64> = a.1.keys().chain(b.1.keys()).copied().collect();
        keys.sort_unstable();
        keys.dedup();
        let mut expected: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let mut unexpected = Vec::new();
        // Reset anchors per side: (key, L2 number) of entries whose L2 block has that key as
        // its L1 origin on the reference chain.
        let is_anchor = |k: u64, e: &SafeHeadEntry| {
            reference
                .cl()
                .and_then(|cl| JsonRpc::call(cl, "optimism_outputAtBlock", json!([format!("0x{:x}", e.l2_number)])))
                .is_ok_and(|o| o["blockRef"]["l1origin"]["number"].as_u64() == Some(k))
        };
        let differing: Vec<u64> = keys.into_iter().filter(|k| a.1.get(k) != b.1.get(k)).collect();
        let mut anchors: [Vec<(u64, u64)>; 2] = [Vec::new(), Vec::new()];
        for &k in &differing {
            for (side, m) in [a.1, b.1].iter().enumerate() {
                if let Some(e) = m.get(&k)
                    && is_anchor(k, e)
                {
                    anchors[side].push((k, e.l2_number));
                }
            }
        }
        for k in differing {
            if k < joined && !anchors.iter().flatten().any(|(ak, _)| *ak == k) {
                expected.entry("pre-join".into()).or_default().push(k);
            } else if anchors.iter().flatten().any(|(ak, _)| *ak == k) {
                expected.entry("reset-anchor".into()).or_default().push(k);
            } else if [(a.1, b.1, 0), (b.1, a.1, 1)].iter().any(|(mine, other, side)| {
                // A reset deletes entries from the first one at or above the reset head and
                // re-derivation does not write the reset head again, so the side that reset
                // lacks the other's entry for the reset head itself. A second reset to the same
                // head finds the anchor itself at the reset head and also deletes the entries
                // between the anchor and the reset head.
                !mine.contains_key(&k)
                    && other.get(&k).is_some_and(|e| anchors[*side].iter().any(|(ak, n)| *ak < k && e.l2_number <= *n))
            }) {
                expected.entry("reset-gap".into()).or_default().push(k);
            } else {
                unexpected.push(k);
            }
        }
        if let (Ok(cmd), false) = (std::env::var("DIFF_CL_CLASSIFIER"), unexpected.is_empty()) {
            let input = json!({
                "left": {"name": a.0, "entries": a.1.values().collect::<Vec<_>>()},
                "right": {"name": b.0, "entries": b.1.values().collect::<Vec<_>>()},
                "keys": unexpected,
            });
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write;
                    child.stdin.take().expect("piped").write_all(input.to_string().as_bytes())?;
                    child.wait_with_output()
                });
            if let Ok(out) = out
                && let Ok(v) = serde_json::from_slice::<Value>(&out.stdout)
                && let Some(classes) = v["expected"].as_object()
            {
                for (class, keys) in classes {
                    let keys: Vec<u64> = keys.as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
                    unexpected.retain(|k| !keys.contains(k));
                    expected.entry(class.clone()).or_default().extend(keys);
                }
            }
        }
        (expected, unexpected)
    }

    /// Dumps base-consensus's redb safe-head database and checkpoint database in the shared
    /// schema: `{"safedb": [entries ascending], "checkpoints": {"safe", "finalized"}, "meta": {}}`.
    /// The files are copied first, because opening a crashed redb file repairs it in place.
    pub fn dump_redb(
        safedb: Option<&Path>,
        checkpoint: Option<&Path>,
        scratch: &Path,
    ) -> eyre::Result<Value> {
        fs::create_dir_all(scratch)?;
        let mut entries = Vec::new();
        if let Some(path) = safedb.filter(|p| p.exists()) {
            let copy = scratch.join("safedb.redb");
            fs::copy(path, &copy).wrap_err("copy safedb")?;
            let db = Database::create(&copy).wrap_err("open safedb")?;
            let txn = db.begin_read()?;
            let table = txn.open_table(SAFE_HEADS)?;
            for item in table.iter()? {
                let (k, v) = item?;
                let v = v.value();
                entries.push(SafeHeadEntry {
                    l1_number: k.value(),
                    l1_hash: Self::hex(&v[..32]),
                    l2_hash: Self::hex(&v[32..64]),
                    l2_number: u64::from_be_bytes(v[64..72].try_into().expect("8 bytes")),
                });
            }
        }
        let mut checkpoints = json!({"safe": null, "finalized": null});
        if let Some(path) = checkpoint.filter(|p| p.exists()) {
            let copy = scratch.join("checkpoint.redb");
            fs::copy(path, &copy).wrap_err("copy checkpoint")?;
            let db = Database::create(&copy).wrap_err("open checkpoint")?;
            let txn = db.begin_read()?;
            let table = txn.open_table(CHECKPOINTS)?;
            for (key, name) in [(0u8, "safe"), (1u8, "finalized")] {
                if let Some(v) = table.get(key)? {
                    let b = v.value();
                    let u = |o: usize| u64::from_be_bytes(b[o..o + 8].try_into().expect("8 bytes"));
                    checkpoints[name] = json!({
                        "hash": Self::hex(&b[0..32]),
                        "number": u(32),
                        "parentHash": Self::hex(&b[40..72]),
                        "timestamp": u(72),
                        "l1origin": {"number": u(80), "hash": Self::hex(&b[88..120])},
                        "sequenceNumber": u(120),
                    });
                }
            }
        }
        let _ = fs::remove_dir_all(scratch);
        Ok(json!({"safedb": entries, "checkpoints": checkpoints, "meta": {}}))
    }

    fn hex(b: &[u8]) -> String {
        let mut s = String::with_capacity(2 + b.len() * 2);
        s.push_str("0x");
        for x in b {
            s.push_str(&format!("{x:02x}"));
        }
        s
    }
}
