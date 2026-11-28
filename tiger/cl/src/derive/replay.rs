//! Derives real Base mainnet blocks from real L1 and compares every attribute set with the block
//! Base mainnet has, then reports derivation throughput. Needs the network, so it is ignored by
//! default:
//!
//! ```sh
//! cargo test --release -p base-tiger-cl mainnet_replay -- --ignored --nocapture
//! ```
//!
//! `TIGER_REPLAY_COUNT` (default 2000) blocks are derived from the safe head at
//! `TIGER_REPLAY_START` (default: that many blocks plus a margin below Base's safe head).
//! Endpoints: `TIGER_L1_RPC`, `TIGER_L1_BEACON`, `TIGER_L2_RPC` (the publicnode ones by default;
//! mainnet.base.org allows 25 requests per second, batch members included).
//! The L2 blocks are read before the clock starts, so the measured time is derivation's: L1 and
//! beacon reads (prefetched), the pipeline, and parsing the L2 blocks the in-process EL would
//! hand over as JSON.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::B256;
use base_common_consensus::BaseBlock;
use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_consensus_derive::{
    ActivationSignal, PipelineError, PipelineErrorKind, ResetError, ResetSignal, StepResult,
};
use base_protocol::L2BlockInfo;
use serde_json::{Value, json};

use super::{Derivation, L1Config};
use crate::{Engine, EngineError, L1Client};

/// L2 blocks read in one batched call.
const L2_BATCH: u64 = 50;

/// An `Engine` that answers the L2 provider's reads from a Base RPC, through a cache filled by
/// number ranges ahead of time.
struct RpcEngine {
    rpc: L1Client,
    blocks: Mutex<(HashMap<B256, Value>, BTreeMap<u64, B256>)>,
}

impl RpcEngine {
    /// Reads blocks `from..from + count` into the cache.
    fn load(&self, from: u64, count: u64) {
        let mut number = from;
        while number < from + count {
            let missing: Vec<u64> = {
                let blocks = self.blocks.lock().unwrap();
                (number..(number + L2_BATCH).min(from + count)).filter(|n| !blocks.1.contains_key(n)).collect()
            };
            number += L2_BATCH;
            if missing.is_empty() {
                continue;
            }
            let calls: Vec<(&str, Value)> = missing
                .iter()
                .map(|n| ("eth_getBlockByNumber", json!([format!("{n:#x}"), true])))
                .collect();
            let results = retry(|| {
                let results = self.rpc.batch(&calls).map_err(|error| error.to_string())?;
                results.into_iter().collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())
            });
            let mut blocks = self.blocks.lock().unwrap();
            for result in results {
                let block: Value = serde_json::from_str(result.get()).unwrap();
                let hash: B256 = serde_json::from_value(block["hash"].clone()).unwrap();
                let n = u64::from_str_radix(block["number"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                blocks.1.insert(n, hash);
                blocks.0.insert(hash, block);
            }
        }
    }

    fn by_number(&self, number: u64) -> Value {
        let hash = self.blocks.lock().unwrap().1.get(&number).copied();
        if hash.is_none() {
            self.load(number, L2_BATCH * 4);
        }
        let blocks = self.blocks.lock().unwrap();
        blocks.1.get(&number).map_or(Value::Null, |hash| blocks.0[hash].clone())
    }

    fn block(&self, number: u64) -> BaseBlock {
        let value = self.by_number(number);
        let block: alloy_rpc_types_eth::Block<base_common_rpc_types::Transaction> =
            serde_json::from_value(value).unwrap();
        block.into_consensus().map_transactions(|tx| tx.inner.inner.into_inner())
    }

    fn info(&self, rollup: &RollupConfig, number: u64) -> L2BlockInfo {
        let value = self.by_number(number);
        let hash: B256 = serde_json::from_value(value["hash"].clone()).unwrap();
        let mut info = L2BlockInfo::from_block_and_genesis(&self.block(number), &rollup.genesis).unwrap();
        assert_eq!(info.block_info.hash, hash);
        info.block_info.hash = hash;
        info
    }
}

impl Engine for RpcEngine {
    fn call(&self, method: &str, params: &Value) -> Result<Value, EngineError> {
        match method {
            "eth_getBlockByNumber" => {
                let number = u64::from_str_radix(params[0].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                Ok(self.by_number(number))
            }
            "eth_getBlockByHash" => {
                let hash: B256 = serde_json::from_value(params[0].clone()).unwrap();
                if let Some(block) = self.blocks.lock().unwrap().0.get(&hash) {
                    return Ok(block.clone());
                }
                // A reset walks back from the safe head by parent hash: read the blocks before
                // this one by number.
                let block = retry(|| {
                    self.rpc.call("eth_getBlockByHash", json!([hash, true])).map_err(|error| error.to_string())
                });
                if let Some(number) = block["number"].as_str() {
                    let number = u64::from_str_radix(number.trim_start_matches("0x"), 16).unwrap();
                    self.load(number.saturating_sub(400), 400);
                }
                Ok(block)
            }
            _ => Err(EngineError { code: -32601, message: format!("{method} not served") }),
        }
    }
}

/// An `Engine` that forwards every read to the L2 RPC over HTTP, as base-consensus reads its EL,
/// for comparing the two pipelines like for like (`TIGER_REPLAY_L2_HTTP=1`).
struct HttpL2(L1Client);

impl Engine for HttpL2 {
    fn call(&self, method: &str, params: &Value) -> Result<Value, EngineError> {
        self.0.call(method, params.clone()).map_err(|error| EngineError { code: -32603, message: error.to_string() })
    }
}

fn retry<T>(mut call: impl FnMut() -> Result<T, String>) -> T {
    for attempt in 1.. {
        match call() {
            Ok(value) => return value,
            Err(error) if attempt < 10 => {
                eprintln!("retrying after: {error}");
                std::thread::sleep(Duration::from_secs(attempt));
            }
            Err(error) => panic!("{error}"),
        }
    }
    unreachable!()
}

/// Checks derived attributes against the block Base mainnet built from them.
fn compare(attributes: &BasePayloadAttributes, block: &BaseBlock) -> Result<(), String> {
    let payload = &attributes.payload_attributes;
    let header = &block.header;
    let mut diffs = Vec::new();
    if payload.timestamp != header.timestamp {
        diffs.push(format!("timestamp {} != {}", payload.timestamp, header.timestamp));
    }
    if payload.prev_randao != header.mix_hash {
        diffs.push(format!("prev_randao {} != {}", payload.prev_randao, header.mix_hash));
    }
    if payload.suggested_fee_recipient != header.beneficiary {
        diffs.push("fee recipient".into());
    }
    if payload.parent_beacon_block_root != header.parent_beacon_block_root {
        diffs.push("parent beacon block root".into());
    }
    if payload.withdrawals.as_ref() != block.body.withdrawals.as_ref().map(|w| &w.0) {
        diffs.push("withdrawals".into());
    }
    if attributes.gas_limit != Some(header.gas_limit) {
        diffs.push(format!("gas limit {:?} != {}", attributes.gas_limit, header.gas_limit));
    }
    // Holocene and later encode the EIP-1559 parameters (and from Jovian the minimum base fee)
    // in the extra data; zero parameters mean the chain's defaults.
    let extra = &header.extra_data;
    if let Some(params) = attributes.eip_1559_params.filter(|params| !params.is_zero())
        && (extra.len() < 9 || extra[1..9] != params[..])
    {
        diffs.push(format!("eip1559 params {params} vs extra data {extra}"));
    }
    if let Some(min_base_fee) = attributes.min_base_fee
        && (extra.len() < 17 || extra[9..17] != min_base_fee.to_be_bytes())
    {
        diffs.push(format!("min base fee {min_base_fee} vs extra data {extra}"));
    }
    let derived = attributes.transactions.clone().unwrap_or_default();
    let built: Vec<Vec<u8>> = block.body.transactions.iter().map(|tx| tx.encoded_2718()).collect();
    if derived.len() != built.len() {
        diffs.push(format!("{} transactions != {}", derived.len(), built.len()));
    } else if let Some(index) = derived.iter().zip(&built).position(|(a, b)| a[..] != b[..]) {
        diffs.push(format!("transaction {index} differs"));
    }
    if diffs.is_empty() { Ok(()) } else { Err(diffs.join("; ")) }
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn seconds(nanos: u64) -> f64 {
    nanos as f64 / 1e9
}

#[test]
#[ignore = "needs the network: derives Base mainnet blocks from L1"]
fn mainnet_replay() {
    let rollup: Arc<RollupConfig> =
        Arc::new(serde_json::from_str(include_str!("../../testdata/base-mainnet-rollup.json")).unwrap());
    let l1_chain = Arc::new(serde_json::from_str(include_str!("../../testdata/eth-mainnet-l1.json")).unwrap());
    let count: u64 = env("TIGER_REPLAY_COUNT", "2000").parse().unwrap();
    let l2 = L1Client::new(&env("TIGER_L2_RPC", "https://base-rpc.publicnode.com"), "http://unused").unwrap();
    let start = match std::env::var("TIGER_REPLAY_START") {
        Ok(start) => start.parse().unwrap(),
        Err(_) => {
            let safe = retry(|| l2.call("eth_getBlockByNumber", json!(["safe", false])).map_err(|e| e.to_string()));
            u64::from_str_radix(safe["number"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap() - count - 3000
        }
    };
    let engine = Arc::new(RpcEngine { rpc: l2, blocks: Mutex::default() });
    eprintln!("reading L2 blocks {}..={}", start.saturating_sub(4000), start + count);
    let loading = Instant::now();
    engine.load(start.saturating_sub(4000), 4000 + count + 1);
    eprintln!("read in {:?}", loading.elapsed());

    let l1 = L1Client::new(
        &env("TIGER_L1_RPC", "https://ethereum-rpc.publicnode.com"),
        &env("TIGER_L1_BEACON", "https://ethereum-beacon-api.publicnode.com"),
    )
    .unwrap();
    let mut l1_config = L1Config::new(l1_chain);
    l1_config.prefetch = env("TIGER_REPLAY_PREFETCH", "1") == "1";
    let l2_engine: Arc<dyn Engine> = if env("TIGER_REPLAY_L2_HTTP", "0") == "1" {
        let url = env("TIGER_L2_RPC", "https://base-rpc.publicnode.com");
        Arc::new(HttpL2(L1Client::new(&url, "http://unused").unwrap()))
    } else {
        engine.clone()
    };
    let mut derivation = Derivation::new(Arc::clone(&rollup), l1_config, l1, l2_engine).unwrap();

    let seed = env("TIGER_REPLAY_SEED", "1") == "1";
    let mut cursor = engine.info(&rollup, start);
    eprintln!("safe head {} (L1 origin {})", cursor.block_info.number, cursor.l1_origin.number);
    let started = Instant::now();
    derivation.signal(ResetSignal { l2_safe_head: cursor }.signal()).unwrap();
    let mut first: Option<(Instant, super::DerivationStats)> = None;
    let (mut derived, mut yields, mut resets) = (0u64, 0u64, 0u64);
    while derived < count {
        match derivation.step(cursor) {
            StepResult::PreparedAttributes | StepResult::AdvancedOrigin => {}
            StepResult::OriginAdvanceErr(error) | StepResult::StepFailed(error) => match error {
                PipelineErrorKind::Temporary(PipelineError::NotEnoughData) => {}
                PipelineErrorKind::Temporary(error) => {
                    yields += 1;
                    eprintln!("yield at origin {:?}: {error}", derivation.origin().map(|o| o.number));
                    assert!(yields < 100, "too many yields");
                    std::thread::sleep(Duration::from_secs(1));
                }
                PipelineErrorKind::Reset(ResetError::HoloceneActivation) => {
                    derivation.signal(ActivationSignal { l2_safe_head: cursor }.signal()).unwrap();
                }
                PipelineErrorKind::Reset(error) => {
                    resets += 1;
                    eprintln!("reset at origin {:?}: {error}", derivation.origin().map(|o| o.number));
                    assert!(resets < 5, "too many resets");
                    derivation.signal(ResetSignal { l2_safe_head: cursor }.signal()).unwrap();
                }
                PipelineErrorKind::Critical(error) => panic!("critical: {error}"),
            },
        }
        while let Some(attributes) = derivation.next() {
            assert_eq!(attributes.parent, cursor, "attributes on another parent");
            let number = cursor.block_info.number + 1;
            if let Err(diff) = compare(&attributes.attributes, &engine.block(number)) {
                panic!("block {number} differs: {diff}");
            }
            cursor = engine.info(&rollup, number);
            if seed {
                // As the driver does after consolidation: the block it read, by hash. The config
                // served from the seed must be the one decoded from the whole block.
                let rpc_block = serde_json::from_value(engine.by_number(number)).unwrap();
                derivation.seed_l2_block(&rpc_block);
                let seeded = derivation.system_config_by_l2_hash(cursor.block_info.hash).unwrap();
                assert_eq!(seeded, base_protocol::to_system_config(&engine.block(number), &rollup).unwrap());
            }
            derived += 1;
            if first.is_none() {
                first = Some((Instant::now(), derivation.stats()));
                eprintln!("first attributes after {:?}: {:?}", started.elapsed(), derivation.stats());
            }
            if derived % 500 == 0 {
                eprintln!("{derived} blocks, origin {:?}", derivation.origin().map(|o| o.number));
            }
        }
    }
    let (first_at, before) = first.unwrap();
    let elapsed = first_at.elapsed().as_secs_f64();
    let after = derivation.stats();
    let delta = |a: (u64, u64), b: (u64, u64)| (seconds(a.0 - b.0), a.1 - b.1);
    eprintln!(
        "derived {count} blocks {}..={} identical to Base mainnet, {} after the first in {elapsed:.2} s: {:.0} blocks/s \
         (start {:.2} s, {resets} resets, {yields} yields)",
        start + 1,
        start + count,
        count - 1,
        (count - 1) as f64 / elapsed,
        (first_at - started).as_secs_f64(),
    );
    eprintln!(
        "after the first: steps {:?}, L1 RPC waits {:?}, beacon waits {:?}, L2 reads {:?}, prefetch hits {} misses {}",
        delta(after.step, before.step),
        delta(after.l1_rpc, before.l1_rpc),
        delta(after.beacon, before.beacon),
        delta(after.l2, before.l2),
        after.prefetch_hits - before.prefetch_hits,
        after.prefetch_misses - before.prefetch_misses,
    );
}
