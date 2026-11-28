//! Nodes under comparison and JSON-RPC helpers for their consensus and execution endpoints.

use std::{net::SocketAddr, str::FromStr, time::Duration};

use eyre::{Context, bail, eyre};
use serde_json::{Value, json};

use crate::{HttpClient, RawRequest};

/// A consensus node with the execution node it drives.
#[derive(Debug, Clone)]
pub struct Node {
    /// Name used in reports.
    pub name: String,
    /// Consensus-node RPC, or `None` for a node whose consensus layer serves no RPC yet; its
    /// heads then come from the execution node's `latest`, `safe` and `finalized` blocks.
    pub cl: Option<HttpClient>,
    /// Execution-node JSON-RPC.
    pub el: HttpClient,
}

impl FromStr for Node {
    type Err = eyre::Report;

    /// Parses `name=CL_ADDR,EL_ADDR`, such as `ref=127.0.0.1:19545,127.0.0.1:19645`. An
    /// `http://` prefix is accepted and ignored; `-` as `CL_ADDR` means no consensus RPC.
    fn from_str(s: &str) -> eyre::Result<Self> {
        let (name, rest) = s.split_once('=').ok_or_else(|| eyre!("expected name=CL,EL: {s}"))?;
        let (cl, el) = rest.split_once(',').ok_or_else(|| eyre!("expected name=CL,EL: {s}"))?;
        let addr = |a: &str| -> eyre::Result<SocketAddr> {
            let a = a.trim_start_matches("http://").trim_end_matches('/');
            let a = a.replace("localhost", "127.0.0.1");
            a.parse().wrap_err_with(|| format!("bad address {a}"))
        };
        let timeout = Duration::from_secs(20);
        Ok(Self {
            name: name.to_string(),
            cl: if cl == "-" { None } else { Some(HttpClient { addr: addr(cl)?, timeout }) },
            el: HttpClient { addr: addr(el)?, timeout },
        })
    }
}

impl Node {
    /// The consensus RPC; fails for a node without one.
    pub fn cl(&self) -> eyre::Result<&HttpClient> {
        self.cl.as_ref().ok_or_else(|| eyre!("{} serves no consensus RPC", self.name))
    }
}

/// JSON-RPC calls over a [`HttpClient`].
#[derive(Debug, Clone, Copy)]
pub struct JsonRpc;

impl JsonRpc {
    /// Sends one call and returns the whole response envelope.
    pub fn envelope(client: &HttpClient, method: &str, params: Value) -> eyre::Result<Value> {
        let body =
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        let resp = client.send(&RawRequest::json_post(body));
        if let Some(e) = resp.error {
            bail!("{method} to {}: {e}", client.addr);
        }
        serde_json::from_str(&resp.body).wrap_err_with(|| {
            format!("{method} to {}: status {} body {:.200}", client.addr, resp.status, resp.body)
        })
    }

    /// Sends one call and returns its result, failing on a JSON-RPC error.
    pub fn call(client: &HttpClient, method: &str, params: Value) -> eyre::Result<Value> {
        let env = Self::envelope(client, method, params)?;
        if let Some(err) = env.get("error") {
            bail!("{method} to {}: {err}", client.addr);
        }
        env.get("result").cloned().ok_or_else(|| eyre!("{method}: no result in {env}"))
    }

    /// Sends a batch of calls and returns the result or error of each, in request order.
    pub fn batch(client: &HttpClient, calls: &[(String, Value)]) -> eyre::Result<Vec<Value>> {
        let reqs: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(i, (m, p))| json!({"jsonrpc": "2.0", "id": i, "method": m, "params": p}))
            .collect();
        let resp = client.send(&RawRequest::json_post(Value::Array(reqs).to_string()));
        if let Some(e) = resp.error {
            bail!("batch to {}: {e}", client.addr);
        }
        let v: Value = serde_json::from_str(&resp.body).wrap_err("batch response")?;
        let mut out = vec![Value::Null; calls.len()];
        for item in v.as_array().ok_or_else(|| eyre!("batch answer is not an array: {v:.300}"))? {
            let id = item["id"].as_u64().ok_or_else(|| eyre!("batch item without id"))? as usize;
            if id < out.len() {
                out[id] =
                    item.get("result").cloned().unwrap_or_else(|| json!({"error": item["error"]}));
            }
        }
        Ok(out)
    }

    /// The node's `optimism_syncStatus`, or for a node without consensus RPC the L2 heads read
    /// from its execution node (`{"unsafe_l2", "local_safe_l2", "safe_l2", "finalized_l2"}`, each
    /// `{number, hash}`).
    pub fn sync_status(node: &Node) -> eyre::Result<Value> {
        if let Some(cl) = &node.cl {
            return Self::call(cl, "optimism_syncStatus", json!([]));
        }
        let head = |tag: &str| -> eyre::Result<Value> {
            Ok(match Self::el_hash(node, json!(tag))? {
                Some((n, h)) => json!({"number": n, "hash": h}),
                None => json!({"number": 0, "hash": format!("0x{}", "0".repeat(64))}),
            })
        };
        let safe = head("safe")?;
        Ok(json!({"unsafe_l2": head("latest")?, "local_safe_l2": safe, "safe_l2": safe, "finalized_l2": head("finalized")?}))
    }

    /// The `{number, hash}` of each L2 head, the part of the sync status every node can report.
    pub fn heads(status: &Value) -> Value {
        let h = |f: &str| json!([status[f]["number"], status[f]["hash"]]);
        json!({"unsafe_l2": h("unsafe_l2"), "safe_l2": h("safe_l2"), "finalized_l2": h("finalized_l2")})
    }

    /// The execution node's block hash at `tag` (a number or a tag), or `None` when it has none.
    pub fn el_hash(node: &Node, tag: Value) -> eyre::Result<Option<(u64, String)>> {
        let tag = match tag {
            Value::Number(n) => json!(format!("0x{:x}", n.as_u64().unwrap_or(0))),
            t => t,
        };
        let b = Self::call(&node.el, "eth_getBlockByNumber", json!([tag, false]))?;
        if b.is_null() {
            return Ok(None);
        }
        let num = Self::hex_u64(&b["number"])?;
        Ok(Some((num, b["hash"].as_str().unwrap_or_default().to_string())))
    }

    /// Parses a `0x` quantity.
    pub fn hex_u64(v: &Value) -> eyre::Result<u64> {
        match v {
            Value::Number(n) => n.as_u64().ok_or_else(|| eyre!("not a u64: {v}")),
            Value::String(s) => u64::from_str_radix(s.trim_start_matches("0x"), 16)
                .wrap_err_with(|| format!("bad quantity {s}")),
            _ => bail!("not a quantity: {v}"),
        }
    }
}
