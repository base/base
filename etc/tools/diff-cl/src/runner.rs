//! Runs a case against adapter processes and compares what they report and what they asked of
//! their mock ELs.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
};

use crate::{
    Activity, ElEvent, KnownL2Block, L1Block, L1View, L2Block, MockEl, ReadSwitch, Scenario,
    Server, Step,
};

/// Longest one adapter may take for a whole case. A CL that keeps working without settling, but
/// within each op's timeout, otherwise holds a fuzz worker for hours.
pub const CASE_DEADLINE: Duration = Duration::from_secs(15 * 60);

/// How the error for a case past [`CASE_DEADLINE`] starts.
pub const CASE_DEADLINE_ERROR: &str = "case ran past the deadline";

/// An adapter as `name=command args...`.
#[derive(Clone, Debug)]
pub struct AdapterSpec {
    /// Name.
    pub name: String,
    /// Program and arguments.
    pub command: Vec<String>,
}

impl std::str::FromStr for AdapterSpec {
    type Err = eyre::Report;

    fn from_str(s: &str) -> eyre::Result<Self> {
        let (name, command) =
            s.split_once('=').ok_or_else(|| eyre::eyre!("expected name=command"))?;
        let command: Vec<String> = command.split_whitespace().map(String::from).collect();
        eyre::ensure!(!command.is_empty(), "empty adapter command");
        Ok(Self { name: name.to_string(), command })
    }
}

/// A running adapter process.
#[derive(Debug)]
pub struct AdapterProcess {
    spec: AdapterSpec,
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl AdapterProcess {
    /// Starts `spec`.
    pub fn spawn(spec: &AdapterSpec) -> eyre::Result<Self> {
        let mut child = Command::new(&spec.command[0])
            .args(&spec.command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if std::env::var_os("BASE_DIFF_CL_ADAPTER_STDERR").is_some() {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .kill_on_drop(true)
            .spawn()?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = BufReader::new(child.stdout.take().expect("piped")).lines();
        Ok(Self { spec: spec.clone(), child, stdin, stdout, next_id: 0 })
    }

    /// Sends one request and waits for its response.
    pub async fn call(&mut self, mut request: Value, timeout: Duration) -> eyre::Result<Value> {
        self.next_id += 1;
        request["id"] = json!(self.next_id);
        let line = format!("{request}\n");
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        let response = tokio::time::timeout(timeout, self.stdout.next_line())
            .await
            .map_err(|_| eyre::eyre!("{}: no response within {timeout:?}", self.spec.name))??
            .ok_or_else(|| eyre::eyre!("{}: adapter exited", self.spec.name))?;
        Ok(serde_json::from_str(&response)?)
    }

    /// Whether the process is still running.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

/// What one adapter did for one op.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpRecord {
    /// The op.
    pub op: String,
    /// The adapter's response (`report` or `error`).
    pub response: Value,
    /// What the CL asked of the EL during the op.
    pub el: Vec<ElEvent>,
    /// The EL's forkchoice after the op.
    pub forkchoice: [B256; 3],
    /// L1, beacon and EL requests the CL made during the op, by method.
    #[serde(default)]
    pub requests: BTreeMap<String, u64>,
    /// The CL's requests about an armed read switch's blocks and slot during the op.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub l1_trace: Vec<String>,
}

/// The decoded L1 blocks of a scenario, shared by every adapter's servers.
#[derive(Debug, Clone)]
pub struct PreparedCase {
    /// The case.
    pub scenario: Arc<Scenario>,
    /// Decoded L1 blocks.
    pub l1: Vec<Arc<L1Block>>,
}

impl PreparedCase {
    /// Decodes `scenario`'s blocks.
    pub fn new(scenario: Scenario) -> eyre::Result<Self> {
        let l1 = scenario
            .l1_blocks
            .iter()
            .map(|b| L1Block::new(b.clone()).map(Arc::new))
            .collect::<eyre::Result<Vec<_>>>()?;
        Ok(Self { scenario: Arc::new(scenario), l1 })
    }
}

fn l2_block(known: &KnownL2Block) -> eyre::Result<L2Block> {
    L2Block::from_known(known)
}

fn block_op(op: &str, block: &L1Block) -> Value {
    json!({
        "op": op,
        "number": block.number(),
        "hash": block.hash,
        "parentHash": block.data.header.parent_hash,
        "timestamp": block.data.header.timestamp,
    })
}

/// Runs `case` on one adapter process, op by op, into `records`. Stops at the first failed op.
/// An error (such as an adapter that stops answering) leaves the ops before it in `records`.
pub async fn run_case(
    case: &PreparedCase,
    adapter: &mut AdapterProcess,
    datadir: PathBuf,
    timeout: Duration,
    records: &mut Vec<OpRecord>,
) -> eyre::Result<()> {
    let s = &case.scenario;
    let mut view =
        L1View::new(case.l1.iter().cloned(), s.beacon_genesis, s.rollup_config.l1_chain_id);
    view.set_head(case.l1.first().ok_or_else(|| eyre::eyre!("no L1 blocks"))?.hash)?;
    let view = Arc::new(RwLock::new(view));
    let chain = s.l2_chain.iter().map(l2_block).collect::<eyre::Result<Vec<_>>>()?;
    let last = chain.last().map(|b| b.hash).unwrap_or_default();
    let known = s.known_l2.iter().map(l2_block).collect::<eyre::Result<Vec<_>>>()?;
    let el = Arc::new(Mutex::new(MockEl::new(
        Arc::new(s.rollup_config.clone()),
        chain,
        s.l2_safe.unwrap_or(last),
        s.l2_finalized.unwrap_or(last),
        known,
    )));
    let activity = Arc::new(Activity::default());
    let l1_server = Server::spawn(Arc::clone(&view) as _, Arc::clone(&activity)).await?;
    let el_server = Server::spawn(Arc::clone(&el) as _, Arc::clone(&activity)).await?;
    let started = Instant::now();
    let _ = std::fs::remove_dir_all(&datadir);
    std::fs::create_dir_all(&datadir)?;

    // The CL never reads the terminal total difficulty, and a u128 does not fit a JSON value.
    let mut l1_chain_config = s.l1_chain_config.clone();
    l1_chain_config.terminal_total_difficulty = None;
    let mut ops = vec![json!({
        "op": "start",
        "rollupConfig": s.rollup_config,
        "l1ChainConfig": l1_chain_config,
        "l1Rpc": l1_server.url,
        "beacon": l1_server.url,
        "l2": el_server.url,
        "datadir": datadir,
        "verifierL1Confs": 0,
    })];
    ops.extend(s.steps.iter().map(|step| match step {
        Step::L1Head { hash } => json!({"op": "l1Head", "hash": hash}),
        Step::L1Silent { hash } => json!({"op": "l1Silent", "hash": hash}),
        Step::L1SwitchOnRead { block, reads, to, hold_ms } => json!({
            "op": "l1SwitchOnRead", "block": block, "reads": reads, "to": to, "holdMs": hold_ms,
        }),
        Step::L1Finalized { hash } => json!({"op": "l1Finalized", "hash": hash}),
        // `payload` is an alias some adapters read.
        Step::Unsafe { envelope } => {
            json!({"op": "unsafe", "envelope": envelope, "payload": envelope})
        }
        Step::Restart => json!({"op": "restart"}),
    }));
    for mut op in ops {
        let name = op["op"].as_str().unwrap_or_default().to_string();
        eyre::ensure!(
            started.elapsed() < CASE_DEADLINE,
            "{CASE_DEADLINE_ERROR} ({CASE_DEADLINE:?}) after {} ops",
            records.len()
        );
        if name == "l1SwitchOnRead" {
            // Armed on this CL's own view; the CL is not told and makes no record.
            let mut v = view.write().expect("l1 lock");
            let block = |key: &str| -> eyre::Result<Arc<L1Block>> {
                let hash: B256 = serde_json::from_value(op[key].clone())?;
                Ok(Arc::clone(v.blocks.get(&hash).ok_or_else(|| eyre::eyre!("unknown L1 {hash}"))?))
            };
            let (block, to) = (block("block")?, block("to")?);
            let reads = op["reads"].as_u64().unwrap_or(1) as u32;
            let hold = Duration::from_millis(op["holdMs"].as_u64().unwrap_or_default());
            v.switch = Some(ReadSwitch {
                block,
                reads,
                to,
                hold,
                seen: 0,
                fired: false,
                pending: false,
                reported: false,
                armed: Instant::now(),
            });
            continue;
        }
        if name == "l1Head" || name == "l1Finalized" || name == "l1Silent" {
            let hash: B256 = serde_json::from_value(op["hash"].clone())?;
            let mut v = view.write().expect("l1 lock");
            let block =
                Arc::clone(v.blocks.get(&hash).ok_or_else(|| eyre::eyre!("unknown L1 {hash}"))?);
            // A read switch lives until the head moves on from its block: a CL that reads the
            // block only later, such as after EL sync, must not pull the head back to the twin.
            if name != "l1Finalized"
                && let Some(switch) = v.switch.as_mut()
            {
                if switch.reported && !switch.fired {
                    v.switch = None;
                } else if hash == switch.block.hash {
                    switch.reported = true;
                }
            }
            if name == "l1Silent" {
                // The CL is not told and makes no record.
                v.set_head(hash)?;
                v.safe = Some(hash);
                continue;
            }
            if name == "l1Head" {
                v.set_head(hash)?;
                v.safe = Some(hash);
            } else {
                v.finalized = Some(hash);
            }
            op = block_op(&name, &block);
        }
        // A CL that never settles (both CLs can loop on an EL that refuses their forkchoice)
        // fails the op like any other failure; the process is replaced afterwards.
        let mut response = match adapter.call(op, timeout).await {
            Ok(response) => response,
            Err(e) if adapter.alive() => {
                json!({"ok": false, "error": format!("{e:#}"), "unresponsive": true})
            }
            Err(e) => return Err(e),
        };
        // Accept report fields at the top level too.
        if response.get("ok") == Some(&Value::Bool(true))
            && response.get("report").is_none()
            && let Value::Object(fields) = &response
        {
            let report: serde_json::Map<String, Value> = fields
                .iter()
                .filter(|(k, _)| *k != "id" && *k != "ok")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            response = json!({"id": response["id"], "ok": true, "report": report});
        }
        let (events, forkchoice) = {
            let mut el = el.lock().expect("el lock");
            (std::mem::take(&mut el.events), el.forkchoice())
        };
        let failed = response.get("ok") != Some(&Value::Bool(true));
        let requests = activity.take_methods();
        let l1_trace = std::mem::take(&mut view.write().expect("l1 lock").trace);
        records.push(OpRecord { op: name, response, el: events, forkchoice, requests, l1_trace });
        if failed {
            break;
        }
    }
    if records.last().is_none_or(|r| r.response.get("unresponsive").is_none()) {
        let _ = adapter.call(json!({"op": "stop"}), timeout).await;
    }
    let _ = std::fs::remove_dir_all(&datadir);
    Ok(())
}

/// Flattens one op record into comparable fields.
pub fn flatten(record: &OpRecord, include_drops: bool) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let r = &record.response;
    out.insert("ok".into(), r.get("ok").cloned().unwrap_or(Value::Null).to_string());
    // Error text is each CL's own wording; `ok` already says whether the op failed.
    if let Some(report) = r.get("report") {
        for key in ["safe", "finalized", "unsafe", "origin", "resets"] {
            out.insert(
                format!("report.{key}"),
                report.get(key).cloned().unwrap_or(Value::Null).to_string(),
            );
        }
        if include_drops {
            out.insert(
                "report.drops".into(),
                report.get("drops").cloned().unwrap_or(Value::Null).to_string(),
            );
        }
    }
    let mut built = 0;
    for event in &record.el {
        if let ElEvent::Built { parent, number, attributes, result, .. } = event {
            let prefix = format!("built[{built}]");
            out.insert(format!("{prefix}.number"), number.to_string());
            out.insert(format!("{prefix}.parent"), parent.to_string());
            out.insert(format!("{prefix}.result"), result.clone());
            if let Value::Object(fields) = attributes {
                for (k, v) in fields {
                    out.insert(format!("{prefix}.attributes.{k}"), v.to_string());
                }
            }
            built += 1;
        }
    }
    out.insert("built.count".into(), built.to_string());
    let labels = ["head", "safe", "finalized"];
    for (label, hash) in labels.iter().zip(record.forkchoice) {
        out.insert(format!("el.{label}"), hash.to_string());
    }
    out
}

/// A difference between the reference and another adapter at one op.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Divergence {
    /// The other adapter.
    pub adapter: String,
    /// Index of the op (0 is `start`).
    pub op_index: usize,
    /// The op.
    pub op: String,
    /// Field, reference value, other value.
    pub fields: Vec<(String, String, String)>,
}

impl Divergence {
    /// A short signature for deduplication: adapter, op kind and field names.
    pub fn signature(&self) -> String {
        let mut names: Vec<String> = self
            .fields
            .iter()
            .map(|(f, _, _)| {
                f.split('.')
                    .map(|p| if p.starts_with("built[") { "built[]" } else { p })
                    .collect::<Vec<_>>()
                    .join(".")
            })
            .collect();
        names.sort();
        names.dedup();
        format!("{}:{}:{}", self.adapter, self.op, names.join(","))
    }
}

/// Compares every adapter's records against the reference's and returns the first divergence
/// per adapter.
pub fn compare(
    reference: &(String, Vec<OpRecord>),
    others: &[(String, Vec<OpRecord>)],
    include_drops: bool,
) -> Vec<Divergence> {
    let mut divergences = vec![];
    for (name, records) in others {
        let n = reference.1.len().max(records.len());
        for i in 0..n {
            let a = reference.1.get(i).map(|r| flatten(r, include_drops)).unwrap_or_default();
            let b = records.get(i).map(|r| flatten(r, include_drops)).unwrap_or_default();
            let mut fields = vec![];
            for key in a.keys().chain(b.keys()).collect::<std::collections::BTreeSet<_>>() {
                let va = a.get(key).cloned().unwrap_or_else(|| "<missing>".into());
                let vb = b.get(key).cloned().unwrap_or_else(|| "<missing>".into());
                if va != vb {
                    fields.push((key.clone(), va, vb));
                }
            }
            if !fields.is_empty() {
                let op = reference
                    .1
                    .get(i)
                    .or_else(|| records.get(i))
                    .map(|r| r.op.clone())
                    .unwrap_or_default();
                divergences.push(Divergence { adapter: name.clone(), op_index: i, op, fields });
                break;
            }
        }
    }
    divergences
}
