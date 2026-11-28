//! Normalizes node answers for comparison and describes how two answers differ.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{Case, Class, RawResponse};

/// One node's answer, reduced to what is compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// HTTP status (0 when the exchange failed).
    pub status: u16,
    /// Media type without parameters, such as `application/json`.
    pub media: Option<String>,
    /// Normalized body: parsed JSON when the body is JSON, else the raw text.
    pub body: Value,
}

/// Comparison options.
#[derive(Debug, Clone, Copy, Default)]
pub struct Normalizer {
    /// Replaces version strings (`optimism_version`, `healthz`) with a placeholder, for
    /// comparing different client implementations.
    pub ignore_version: bool,
}

impl Normalizer {
    /// Reduces `resp`, the answer to `case`, to an [`Answer`].
    pub fn answer(&self, case: &Case, resp: &RawResponse) -> Answer {
        let media = resp
            .content_type
            .as_ref()
            .map(|c| c.split(';').next().unwrap_or("").trim().to_string());
        let mut body = if resp.error.is_some() && resp.status == 0 {
            json!({"transportError": true})
        } else {
            serde_json::from_str::<Value>(&resp.body)
                .unwrap_or_else(|_| Value::String(Self::text(&resp.body)))
        };
        self.normalize(case, &mut body);
        Answer { status: resp.status, media, body }
    }

    /// Long non-JSON bodies are compared by length and prefix.
    fn text(s: &str) -> String {
        if s.len() > 512 {
            format!("{}...<{} bytes>", &s[..512.min(s.len())], s.len())
        } else {
            s.to_string()
        }
    }

    fn normalize(&self, case: &Case, body: &mut Value) {
        let items: Vec<&mut Value> = match body {
            Value::Array(a) => a.iter_mut().collect(),
            v => vec![v],
        };
        for item in items {
            let Some(result) = item.get_mut("result") else { continue };
            match case.method.as_str() {
                // The embedded sync status is compared by the sync-status check.
                "optimism_outputAtBlock" => {
                    if let Some(o) = result.as_object_mut() {
                        o.remove("syncStatus");
                    }
                }
                "optimism_version" | "transport" if self.ignore_version => {
                    if result.is_string() {
                        *result = json!("<version>");
                    }
                }
                // Block lists come from hash sets, so their order is arbitrary.
                "opp2p_listBlockedPeers" | "opp2p_listBlockedAddrs" | "opp2p_listBlockedSubnets" => {
                    if let Some(a) = result.as_array_mut() {
                        a.sort_by_key(|v| v.to_string());
                    }
                }
                "healthz" if self.ignore_version => {
                    if let Some(v) = result.get_mut("version") {
                        *v = json!("<version>");
                    }
                }
                _ => {}
            }
            if case.class == Class::Shape {
                *result = Self::shape(result);
            }
        }
    }

    /// The structure of a value: object keys with the shapes of their values, the type of
    /// every scalar, and arrays collapsed to the sorted set of their element shapes.
    pub fn shape(v: &Value) -> Value {
        match v {
            Value::Null => json!("null"),
            Value::Bool(_) => json!("bool"),
            Value::Number(_) => json!("number"),
            Value::String(_) => json!("string"),
            Value::Array(a) => {
                // Peer lists can be empty on one node and full on another, and which optional
                // fields a peer has depends on how it was found: keep the fields every element has.
                json!({"array": Self::common(a.iter())})
            }
            Value::Object(o) => {
                // Maps keyed by peer id: compare the shape of their values only.
                if o.keys().all(|k| {
                    k.starts_with("16Uiu2") || k.starts_with("12D3") || k.starts_with("Qm")
                }) && !o.is_empty()
                {
                    return json!({"peerMap": Self::common(o.values())});
                }
                Value::Object(
                    o.iter().map(|(k, v)| (k.clone(), Self::shape(v))).collect::<Map<_, _>>(),
                )
            }
        }
    }
}

impl Normalizer {
    /// The shape common to all `values`: for objects, the keys every object has with the
    /// shape of their first value, minus `ENR`, which a peer only has while it is in the
    /// discovery table; otherwise the first value's shape.
    fn common<'a>(values: impl Iterator<Item = &'a Value>) -> Value {
        let shapes: Vec<Value> = values.map(Self::shape).collect();
        let Some(first) = shapes.first() else { return json!("any") };
        match first {
            Value::Object(o) => Value::Object(
                o.iter()
                    .filter(|(k, _)| k.as_str() != "ENR")
                    .filter(|(k, _)| shapes.iter().all(|s| s.get(k.as_str()).is_some()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
            v => v.clone(),
        }
    }
}

/// Describes the first difference between two JSON values as a path and the two sides.
#[derive(Debug, Clone, Copy)]
pub struct JsonDiff;

impl JsonDiff {
    /// Returns `None` when equal, else `(path, left, right)` at the first difference.
    pub fn first(a: &Value, b: &Value) -> Option<(String, Value, Value)> {
        Self::walk(a, b, String::new())
    }

    fn walk(a: &Value, b: &Value, path: String) -> Option<(String, Value, Value)> {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                let mut keys: Vec<&String> = x.keys().chain(y.keys()).collect();
                keys.sort();
                keys.dedup();
                for k in keys {
                    let p = format!("{path}.{k}");
                    match (x.get(k), y.get(k)) {
                        (Some(l), Some(r)) => {
                            if let Some(d) = Self::walk(l, r, p) {
                                return Some(d);
                            }
                        }
                        (l, r) => {
                            return Some((
                                p,
                                l.cloned().unwrap_or_else(|| json!("<absent>")),
                                r.cloned().unwrap_or_else(|| json!("<absent>")),
                            ));
                        }
                    }
                }
                None
            }
            (Value::Array(x), Value::Array(y)) if x.len() == y.len() => x
                .iter()
                .zip(y)
                .enumerate()
                .find_map(|(i, (l, r))| Self::walk(l, r, format!("{path}[{i}]"))),
            _ if a == b => None,
            _ => Some((if path.is_empty() { ".".into() } else { path }, a.clone(), b.clone())),
        }
    }

    /// A stable signature of a difference for grouping findings: the path with array indices
    /// removed and, for errors, both error codes.
    pub fn signature(path: &str, a: &Value, b: &Value) -> String {
        let path: String = {
            let mut out = String::new();
            let mut skip = false;
            for c in path.chars() {
                match c {
                    '[' => {
                        skip = true;
                        out.push_str("[]");
                    }
                    ']' => skip = false,
                    _ if !skip => out.push(c),
                    _ => {}
                }
            }
            out
        };
        let kind = |v: &Value| match v {
            Value::Object(o) if o.contains_key("code") => format!("code{}", o["code"]),
            Value::Object(_) => "object".into(),
            Value::Array(_) => "array".into(),
            Value::String(_) => "string".into(),
            Value::Number(_) => "number".into(),
            Value::Bool(_) => "bool".into(),
            Value::Null => "null".into(),
        };
        format!("{path}:{}|{}", kind(a), kind(b))
    }
}
