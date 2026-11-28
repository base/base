use std::io::{self, BufRead, Write};

use alloy_primitives::{Address, hex};
use base_common_genesis::RollupConfig;
use serde_json::{Value, json};

use crate::BlockValidator;

/// The CL side of the differential fuzz harness (`tiger cl-diff-adapter`): one JSON request per
/// line on stdin, one JSON reply per line on stdout.
///
/// Ops, agreed with the CL p2p fuzz harness:
/// - `{"op":"reset","rollup":<rollup.json>,"signer":"0x.."}` → `{"ok":true}`: drops all state.
/// - `{"op":"validate","topic":"/optimism/<chain>/<n>/blocks","data":"<hex snappy>","now":s,
///   "now_ms":ms}` → `{"result":"accept|ignore|reject|unsubscribed","reason":"..",
///   "msg_id":"<hex>"}`. `unsubscribed` is a topic gossipsub never delivers (not one of the four
///   block topics); `msg_id` is the gossipsub id base-consensus computes.
/// - `{"op":"enr","enr":"enr:.."}` → `{"accept":bool,"reason":".."}` and
///   `{"op":"peer","peer":"<id>","event":"..",..}` → `{"score","graylisted","banned","topic",
///   "ip_colocation","behaviour","slow"}`: libp2p ENR admission and peer scoring (see
///   `libp2p/adapter.rs`); `reset` also takes `ban`, `scoring` (`off|light`) and `topic_scoring`.
///
/// A malformed request or an unknown op answers `{"error":".."}`. Each op is one arm of
/// [`Self::handle`].
#[derive(Debug, Default)]
pub struct Adapter {
    /// Unsafe block validation, set by `reset`.
    gossip: Option<BlockValidator>,
    /// The CL under derivation fuzzing, set by `start` (see `derive_adapter.rs`).
    derivation: Option<crate::derive_adapter::Session>,
    /// The `peer` and `enr` ops, set by `reset` (see `libp2p/adapter.rs`).
    libp2p: Option<crate::libp2p::Libp2pAdapter>,
}

impl Adapter {
    /// Serves requests from stdin until it closes.
    pub fn run() -> io::Result<()> {
        let mut adapter = Self::default();
        let stdin = io::stdin().lock();
        let mut stdout = io::stdout().lock();
        for line in stdin.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let reply = match serde_json::from_str::<Value>(&line) {
                Ok(request) => adapter.handle(&request),
                Err(error) => json!({ "error": format!("bad request: {error}") }),
            };
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        }
        Ok(())
    }

    /// Answers one request.
    pub fn handle(&mut self, request: &Value) -> Value {
        let result = match request["op"].as_str() {
            Some("reset") => self.reset(request),
            Some("validate") => self.validate(request),
            Some(op @ ("peer" | "enr")) => match self.libp2p.as_mut() {
                Some(libp2p) => libp2p.handle(op, request),
                None => Err(format!("{op} before reset")),
            },
            Some("start") => crate::derive_adapter::Session::start(request).map(|(session, report)| {
                self.derivation = Some(session);
                report
            }),
            Some(op @ ("l1Head" | "l1Finalized" | "unsafe" | "restart")) => match self.derivation.as_mut() {
                Some(session) => session.handle(op, request),
                None => Err(format!("{op} before start")),
            },
            Some("stop") => {
                self.derivation = None;
                Ok(json!({ "ok": true }))
            }
            Some(op) => Err(format!("unknown op {op:?}")),
            None => Err("missing op".to_owned()),
        };
        let mut reply = result.unwrap_or_else(|error| json!({ "error": error }));
        // The derivation harness numbers its requests and reads `ok` on every reply.
        if let Some(id) = request.get("id") {
            reply["id"] = id.clone();
            if reply.get("error").is_some() {
                reply["ok"] = false.into();
            }
        }
        reply
    }

    fn reset(&mut self, request: &Value) -> Result<Value, String> {
        let rollup: RollupConfig = serde_json::from_value(request["rollup"].clone())
            .map_err(|error| format!("rollup: {error}"))?;
        let signer: Address = request["signer"]
            .as_str()
            .ok_or("missing signer")?
            .parse()
            .map_err(|error| format!("signer: {error}"))?;
        let libp2p = crate::libp2p::Libp2pAdapter::reset(&rollup, request)?;
        let gossip = BlockValidator::new(rollup, signer);
        self.libp2p = Some(libp2p);
        self.gossip = Some(gossip);
        Ok(json!({ "ok": true }))
    }

    fn validate(&mut self, request: &Value) -> Result<Value, String> {
        let validator = self.gossip.as_mut().ok_or("validate before reset")?;
        let topic = request["topic"].as_str().ok_or("missing topic")?;
        let data = hex::decode(request["data"].as_str().ok_or("missing data")?)
            .map_err(|error| format!("data: {error}"))?;
        // The window is in whole seconds, as base-consensus's; `now_ms` alone also works.
        let now = match (request["now"].as_u64(), request["now_ms"].as_u64()) {
            (Some(now), _) => now,
            (None, Some(now_ms)) => now_ms / 1_000,
            (None, None) => return Err("missing now".to_owned()),
        };
        let msg_id = hex::encode(crate::gossipsub_message_id(topic, &data));
        let Some(index) = validator.topic_index(topic) else {
            return Ok(json!({
                "result": "unsubscribed",
                "reason": "unknown topic (handle() would reject)",
                "msg_id": msg_id,
            }));
        };
        let validated = validator.validate(Some(index), &data, now);
        Ok(json!({
            "result": validated.verdict.as_str(),
            "reason": validated.reason,
            "msg_id": msg_id,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{SEQUENCER_KEY, address, block, rollup_config, signed};

    #[test]
    fn resets_and_validates_over_json() {
        let mut adapter = Adapter::default();
        let data = signed(4, &block(4, 1, 1_000, Vec::new(), 0), SEQUENCER_KEY);
        let validate = |topic: &str| {
            json!({
                "op": "validate", "topic": topic, "data": hex::encode(&data),
                "now": 1_000, "now_ms": 1_000_400,
            })
        };
        assert!(adapter.handle(&validate("/optimism/8453/3/blocks"))["error"].is_string());

        let rollup = serde_json::to_value(rollup_config(None, None)).unwrap();
        let reset = json!({ "op": "reset", "rollup": rollup, "signer": address(SEQUENCER_KEY) });
        assert_eq!(adapter.handle(&reset), json!({ "ok": true }));

        let reply = adapter.handle(&validate("/optimism/8453/3/blocks"));
        assert_eq!(reply["result"], "accept", "{reply}");
        assert_eq!(
            reply["msg_id"],
            hex::encode(crate::gossipsub_message_id("/optimism/8453/3/blocks", &data))
        );
        assert_eq!(adapter.handle(&validate("/optimism/8453/3/blocks"))["result"], "ignore");
        assert_eq!(adapter.handle(&validate("/optimism/8453/2/blocks"))["result"], "ignore");
        assert_eq!(adapter.handle(&validate("/optimism/8453/4/blocks"))["result"], "unsubscribed");
        assert_eq!(adapter.handle(&validate("/optimism/10/3/blocks"))["result"], "unsubscribed");

        // A reset forgets the seen block.
        assert_eq!(adapter.handle(&reset), json!({ "ok": true }));
        assert_eq!(adapter.handle(&validate("/optimism/8453/3/blocks"))["result"], "accept");
        assert!(adapter.handle(&json!({ "op": "nope" }))["error"].is_string());
    }
}
