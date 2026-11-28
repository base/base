//! The derivation ops of the CL diff adapter, agreed with the CL derivation fuzz harness
//! (etc/tools/diff-cl/PROTOCOL.md): the harness serves L1 JSON-RPC, the beacon API and a mock
//! execution layer over HTTP, and the adapter runs the whole CL against them: this crate's L1
//! client, read-ahead, providers and pipeline, and the driver.
//!
//! - `start` `{rollupConfig, l1ChainConfig, l1Rpc, beacon, l2, verifierL1Confs}` builds the CL,
//!   bootstraps from the EL and settles.
//! - `l1Head` / `l1Finalized` `{number, hash}`: the L1 watcher's updates, then settle.
//! - `unsafe` `{payload}`: a gossiped execution payload envelope, then settle.
//! - `restart`: drops all CL state and starts again from the `start` request.
//!
//! Each answers with the heads: `safe`, `finalized`, `unsafe` (base-protocol's `L2BlockInfo`
//! serde), `origin`, and `resets` (the safe heads the pipeline was reset to since the last op).

use std::{sync::Arc, time::Duration};

use alloy_genesis::ChainConfig;
use alloy_primitives::B256;
use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;
use base_protocol::BlockInfo;
use serde_json::{Value, json};

use crate::{
    BlockTag, Derivation, Driver, Engine, EngineDriver, EngineError, Event, L1Client, L1Config,
    http::Http,
};

/// How long the mock EL may take to answer one call.
const ENGINE_TIMEOUT: Duration = Duration::from_secs(30);

/// An [`Engine`] that forwards every call as JSON-RPC to an execution layer's URL.
#[derive(Debug)]
struct HttpEngine {
    http: Http,
}

impl Engine for HttpEngine {
    fn call(&self, method: &str, params: &Value) -> Result<Value, EngineError> {
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let failed = |message: String| EngineError { code: -32603, message };
        let response = self
            .http
            .post_json(&serde_json::to_vec(&request).expect("request serializes"))
            .map_err(|error| failed(format!("{method}: {error}")))?;
        let mut reply: Value = serde_json::from_slice(&response.body)
            .map_err(|error| failed(format!("{method}: HTTP {}: {error}", response.status)))?;
        if let Some(error) = reply.get("error") {
            return Err(EngineError {
                code: error["code"].as_i64().unwrap_or(-32603),
                message: error["message"].as_str().unwrap_or_default().to_owned(),
            });
        }
        Ok(reply["result"].take())
    }
}

/// A running CL and the `start` request it came from.
#[derive(Debug)]
pub(crate) struct Session {
    start: Value,
    l1: L1Client,
    verifier_l1_confs: u64,
    driver: Driver<Derivation>,
}

impl Session {
    /// `start`: builds the CL and bootstraps it.
    pub(crate) fn start(request: &Value) -> Result<(Self, Value), String> {
        let rollup: Arc<RollupConfig> = Arc::new(
            serde_json::from_value(request["rollupConfig"].clone()).map_err(|error| format!("rollupConfig: {error}"))?,
        );
        let chain: ChainConfig = serde_json::from_value(request["l1ChainConfig"].clone())
            .map_err(|error| format!("l1ChainConfig: {error}"))?;
        let url = |key: &str| request[key].as_str().ok_or(format!("missing {key}"));
        let l1 = L1Client::new(url("l1Rpc")?, url("beacon")?)?;
        let engine: Arc<dyn Engine> = Arc::new(HttpEngine { http: Http::new(url("l2")?, ENGINE_TIMEOUT)? });
        let verifier_l1_confs = request["verifierL1Confs"].as_u64().unwrap_or(0);
        let mut l1_config = L1Config::new(Arc::new(chain));
        l1_config.verifier_l1_confs = verifier_l1_confs;
        let derivation = Derivation::new(Arc::clone(&rollup), l1_config, l1.clone(), Arc::clone(&engine))?;
        let engine = EngineDriver::new(rollup, engine);
        let mut driver = Driver::new(engine, derivation, Arc::new(l1.clone()), None);
        driver.bootstrap();
        driver.settle()?;
        let mut session = Self { start: request.clone(), l1, verifier_l1_confs, driver };
        let report = session.report();
        Ok((session, report))
    }

    /// Answers a derivation op other than `start`.
    pub(crate) fn handle(&mut self, op: &str, request: &Value) -> Result<Value, String> {
        match op {
            "l1Head" => {
                let head = self.l1_block(request)?;
                // The block derivation may use: the head minus the verifier confirmations, as
                // base-consensus's L1 watcher sends it.
                let derivation = if self.verifier_l1_confs > 0 && head.number >= self.verifier_l1_confs {
                    self.l1
                        .block_info(BlockTag::Number(head.number - self.verifier_l1_confs))
                        .map_err(|error| error.to_string())?
                        .ok_or("no derivation head")?
                } else {
                    head
                };
                self.driver.derivation.pipeline.set_l1_head(head.number);
                self.driver.handle(Event::L1Head { head, derivation })?;
            }
            "l1Finalized" => {
                let block = self.l1_block(request)?;
                self.driver.handle(Event::L1Finalized(block))?;
            }
            "unsafe" => {
                let envelope: BaseExecutionPayloadEnvelope = serde_json::from_value(request["payload"].clone())
                    .map_err(|error| format!("payload: {error}"))?;
                self.driver.handle(Event::UnsafePayload(Box::new(envelope)))?;
            }
            "restart" => {
                let start = self.start.clone();
                *self = Self::start(&start)?.0;
                return Ok(self.report());
            }
            _ => unreachable!("not a derivation op: {op}"),
        }
        self.driver.settle()?;
        Ok(self.report())
    }

    /// The L1 block a watcher update names, read from L1 (the update carries number and hash).
    fn l1_block(&self, request: &Value) -> Result<BlockInfo, String> {
        let hash: B256 = serde_json::from_value(request["hash"].clone()).map_err(|error| format!("hash: {error}"))?;
        let block = self.l1.block_by_hash(hash, false).map_err(|error| error.to_string())?.ok_or("unknown L1 block")?;
        let info = block.info();
        if request["number"].as_u64() != Some(info.number) {
            return Err(format!("L1 block {hash} is number {}", info.number));
        }
        Ok(info)
    }

    fn report(&mut self) -> Value {
        let heads = self.driver.heads;
        let resets: Vec<Value> =
            std::mem::take(&mut self.driver.resets).into_iter().map(|head| json!({ "safeHead": head })).collect();
        json!({
            "ok": true,
            "report": {
                "safe": heads.sync.safe_head,
                "finalized": heads.sync.finalized_head,
                "unsafe": heads.sync.unsafe_head,
                "origin": heads.derivation_origin,
                "resets": resets,
            },
        })
    }
}
