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
                // Past the chain's tip, for the live test.
                if block.is_null() {
                    continue;
                }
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

/// The real chain as the execution layer the driver talks to: its blocks are all present as
/// unsafe blocks, so derivation consolidates them (and the driver seeds their system configs),
/// as on a validator that follows gossip. It answers `newPayload` and forkchoice updates
/// `VALID`, keeps the forkchoice labels, and refuses to build: a build means consolidation
/// found a mismatch.
struct ChainEl {
    chain: Arc<RpcEngine>,
    /// Latest, safe and finalized.
    labels: Mutex<[B256; 3]>,
    /// The highest block the EL holds: the unsafe tip, then whatever `newPayload` inserted.
    head: std::sync::atomic::AtomicU64,
    /// The first build request: the parent's hash and the payload attributes.
    build: Mutex<Option<(B256, BasePayloadAttributes)>>,
}

impl ChainEl {
    /// A block reply, or null for a block past the EL's head.
    fn held(&self, block: Value) -> Value {
        let number = block["number"].as_str().map(|n| u64::from_str_radix(n.trim_start_matches("0x"), 16).unwrap());
        match number {
            Some(number) if number <= self.head.load(std::sync::atomic::Ordering::Relaxed) => block,
            _ => Value::Null,
        }
    }
}

impl Engine for ChainEl {
    fn call(&self, method: &str, params: &Value) -> Result<Value, EngineError> {
        if method.starts_with("engine_newPayload") {
            let number = u64::from_str_radix(params[0]["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
            self.head.fetch_max(number, std::sync::atomic::Ordering::Relaxed);
            return Ok(json!({ "status": "VALID", "latestValidHash": params[0]["blockHash"], "validationError": null }));
        }
        if method.starts_with("engine_forkchoiceUpdated") {
            if !params[1].is_null() {
                let parent = serde_json::from_value(params[0]["headBlockHash"].clone()).unwrap();
                let attributes = serde_json::from_value(params[1].clone()).unwrap();
                self.build.lock().unwrap().get_or_insert((parent, attributes));
                return Err(EngineError { code: -32000, message: "the replay EL does not build".into() });
            }
            let mut labels = self.labels.lock().unwrap();
            for (index, key) in ["headBlockHash", "safeBlockHash", "finalizedBlockHash"].iter().enumerate() {
                let hash: B256 = serde_json::from_value(params[0][key].clone()).unwrap();
                if !hash.is_zero() {
                    labels[index] = hash;
                }
            }
            let head = labels[0];
            return Ok(json!({
                "payloadStatus": { "status": "VALID", "latestValidHash": head, "validationError": null },
                "payloadId": null,
            }));
        }
        match (method, params[0].as_str()) {
            ("eth_getBlockByNumber", Some(label @ ("latest" | "safe" | "finalized"))) => {
                let index = ["latest", "safe", "finalized"].iter().position(|l| *l == label).unwrap();
                let hash = self.labels.lock().unwrap()[index];
                self.chain.call("eth_getBlockByHash", &json!([hash, true]))
            }
            ("eth_getBlockByNumber", Some(number)) => {
                let number = u64::from_str_radix(number.trim_start_matches("0x"), 16).unwrap();
                if number > self.head.load(std::sync::atomic::Ordering::Relaxed) {
                    return Ok(Value::Null);
                }
                self.chain.call(method, params)
            }
            ("eth_getBlockByHash", _) => Ok(self.held(self.chain.call(method, params)?)),
            ("eth_chainId", _) => Ok(json!("0x2105")),
            _ => Err(EngineError { code: -32601, message: format!("{method} not served") }),
        }
    }
}

/// Derives Base mainnet through the real driver (engine driver, derivation actor, seeding) on
/// an EL that already holds the real chain as unsafe blocks, and reports how fast the safe head
/// advances. Same endpoints and `TIGER_REPLAY_START`/`TIGER_REPLAY_COUNT` as `mainnet_replay`.
#[test]
#[ignore = "needs the network: derives Base mainnet blocks from L1 through the driver"]
fn mainnet_driver_replay() {
    use crate::{Driver, EngineDriver, Event};
    use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;

    let rollup: Arc<RollupConfig> =
        Arc::new(serde_json::from_str(include_str!("../../testdata/base-mainnet-rollup.json")).unwrap());
    let l1_chain = Arc::new(serde_json::from_str(include_str!("../../testdata/eth-mainnet-l1.json")).unwrap());
    let count: u64 = env("TIGER_REPLAY_COUNT", "2000").parse().unwrap();
    let start: u64 = env("TIGER_REPLAY_START", "63530000").parse().unwrap();
    // The unsafe chain reaches well past what the L1 limit lets derivation reach.
    let tip = start + count + 3000;
    let l2 = L1Client::new(&env("TIGER_L2_RPC", "https://base-rpc.publicnode.com"), "http://unused").unwrap();
    let chain = Arc::new(RpcEngine { rpc: l2, blocks: Mutex::default() });
    chain.load(start.saturating_sub(4000), tip + 2 - start.saturating_sub(4000));
    let hash = |number: u64| chain.info(&rollup, number).block_info.hash;
    let el = Arc::new(ChainEl { chain: Arc::clone(&chain), labels: Mutex::new([hash(tip), hash(start), hash(start)]),
        head: std::sync::atomic::AtomicU64::new(tip),
        build: Mutex::default(),
    });

    let l1 = L1Client::new(
        &env("TIGER_L1_RPC", "https://ethereum-rpc.publicnode.com"),
        &env("TIGER_L1_BEACON", "https://ethereum-beacon-api.publicnode.com"),
    )
    .unwrap();
    // Derivation reads L1 up to `limit`: one confirmation behind an L1 head at `limit + 1`.
    let limit = chain.info(&rollup, start + count).l1_origin.number + 40;
    let mut l1_config = L1Config::new(l1_chain);
    l1_config.verifier_l1_confs = 1;
    let derivation = Derivation::new(Arc::clone(&rollup), l1_config, l1.clone(), el.clone()).unwrap();
    let mut driver = Driver::new(EngineDriver::new(Arc::clone(&rollup), el.clone()), derivation, Arc::new(l1.clone()), None);

    // The L1 watcher's head first: derivation starts as soon as EL sync finishes.
    let head = l1.block_info(crate::BlockTag::Number(limit + 1)).unwrap().unwrap();
    let derivation_head = l1.block_info(crate::BlockTag::Number(limit)).unwrap().unwrap();
    driver.derivation.pipeline.set_l1_head(head);
    driver.bootstrap();
    driver.handle(Event::L1Head { head, derivation: derivation_head }).unwrap();
    let next = chain.block(tip + 1);
    let envelope = BaseExecutionPayloadEnvelope {
        parent_beacon_block_root: next.header.parent_beacon_block_root,
        execution_payload: base_common_rpc_types_engine::BaseExecutionPayload::from_block_unchecked(hash(tip + 1), &next).0,
    };
    let before = driver.derivation.pipeline.stats();
    let started = Instant::now();
    let mut first: Option<(Instant, super::DerivationStats, u64)> = None;
    driver.handle(Event::UnsafePayload(Box::new(envelope))).unwrap();
    while driver.step().unwrap() {
        let safe = driver.engine.state.sync.safe_head.block_info.number;
        if first.is_none() && safe > start {
            first = Some((Instant::now(), driver.derivation.pipeline.stats(), safe));
        }
    }
    assert!(driver.heads.el_sync_finished, "EL sync did not finish");
    let elapsed = started.elapsed().as_secs_f64();
    let after = driver.derivation.pipeline.stats();
    let (first_at, at_first, first_safe) = first.expect("no block made safe");
    let safe = driver.heads.sync.safe_head;
    assert_eq!(safe.block_info.hash, hash(safe.block_info.number), "safe head is not the real block");
    let advanced = safe.block_info.number - start;
    assert!(advanced >= count, "safe head {} short of {}", safe.block_info.number, start + count);
    let delta = |a: (u64, u64), b: (u64, u64)| (seconds(a.0 - b.0), a.1 - b.1);
    let steady = first_at.elapsed().as_secs_f64();
    eprintln!(
        "driver: safe head {start} -> {} (real blocks, L1 up to {limit}) in {elapsed:.2} s, the first after {:.2} s; \
         then {} blocks in {steady:.2} s: {:.0} blocks/s. Since the first: steps {:?}, L1 RPC waits {:?}, \
         beacon waits {:?}, L2 reads {:?}; prefetch hits {}; resets {}; before: {:?}",
        safe.block_info.number,
        elapsed - steady,
        safe.block_info.number - first_safe,
        (safe.block_info.number - first_safe) as f64 / steady,
        delta(after.step, at_first.step),
        delta(after.l1_rpc, at_first.l1_rpc),
        delta(after.beacon, at_first.beacon),
        delta(after.l2, at_first.l2),
        after.prefetch_hits - at_first.prefetch_hits,
        driver.resets.len(),
        before,
    );
}

/// What one L1 block costs on the chain-tip path, read through the providers as the pipeline
/// reads it (header by number, receipts, transactions, the batcher's blobs with their KZG checks),
/// for the latest L1 blocks that carry Base blobs: without read-ahead, and with the prefetcher
/// told the new head at the moment the pipeline starts on it.
#[test]
#[ignore = "needs the network: times the tip path on recent L1 blocks"]
fn tip_blob_latency() {
    use alloy_consensus::Transaction;
    use base_consensus_derive::{BlobProvider, ChainProvider};

    use super::{BeaconBlobProvider, L1ChainProvider, LiveReads, Stats, block_on};
    use crate::l1::{BlobSchedule, Prefetcher};

    let rollup: RollupConfig = serde_json::from_str(include_str!("../../testdata/base-mainnet-rollup.json")).unwrap();
    let l1 = L1Client::new(
        &env("TIGER_L1_RPC", "https://ethereum-rpc.publicnode.com"),
        &env("TIGER_L1_BEACON", "https://ethereum-beacon-api.publicnode.com"),
    )
    .unwrap();
    let genesis = l1.beacon().genesis_time().unwrap();
    let head = l1.block_number().unwrap();
    let schedule = BlobSchedule { genesis_time: genesis, seconds_per_slot: 12, batch_inbox: rollup.batch_inbox_address };
    let ms = |started: Instant| started.elapsed().as_secs_f64() * 1e3;
    let mut batcher_blocks = Vec::new();
    for number in (head - 80..=head).rev() {
        let block = retry(|| l1.block(crate::BlockTag::Number(number), true).map_err(|e| e.to_string())).unwrap();
        let blobs: usize = block
            .transactions
            .iter()
            .filter(|tx| Transaction::to(*tx) == Some(rollup.batch_inbox_address))
            .map(|tx| tx.blob_versioned_hashes().map_or(0, <[B256]>::len))
            .sum();
        if blobs > 0 {
            batcher_blocks.push((number, blobs));
        }
        if batcher_blocks.len() == 6 {
            break;
        }
    }
    for (number, blobs) in batcher_blocks {
        let mut line = format!("L1 {number}: {blobs} blobs;");
        for prefetching in [true, false] {
            let stats = Arc::new(Stats::default());
            let prefetch = prefetching.then(|| Arc::new(Prefetcher::start(l1.clone(), schedule)));
            let head = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let live_reads = LiveReads::new();
            let mut chain =
                L1ChainProvider::new(l1.clone(), prefetch.clone(), true, head, 0, live_reads.clone(), Arc::clone(&stats));
            let mut blob_provider =
                BeaconBlobProvider::new(l1.clone(), prefetch.clone(), live_reads, Arc::default(), genesis, 12, stats);
            if let Some(prefetch) = &prefetch {
                // A running node knows the finalized block already.
                prefetch.advance(number);
                std::thread::sleep(Duration::from_secs(1));
            }
            let started = Instant::now();
            if let Some(prefetch) = &prefetch {
                prefetch.set_head(number);
            }
            let info = block_on(chain.block_info_by_number(number)).unwrap();
            let header_ms = ms(started);
            block_on(chain.receipts_by_hash(info.hash)).unwrap();
            let receipts_ms = ms(started);
            let (_, transactions) = block_on(chain.block_info_and_transactions_by_hash(info.hash)).unwrap();
            let txs_ms = ms(started);
            let hashes: Vec<B256> = transactions
                .iter()
                .filter(|tx| Transaction::to(*tx) == Some(rollup.batch_inbox_address))
                .flat_map(|tx| tx.blob_versioned_hashes().unwrap_or_default().to_vec())
                .collect();
            block_on(blob_provider.get_and_validate_blobs(&info, &hashes)).unwrap();
            let total_ms = ms(started);
            line += &format!(
                " {}: header {header_ms:.0}, +receipts {receipts_ms:.0}, +txs {txs_ms:.0}, +blobs {total_ms:.0} ms;",
                if prefetching { "read-ahead" } else { "serial" },
            );
        }
        eprintln!("{line}");
    }
}

/// An L1 RPC for the reorg test, in front of the real one. It answers `latest` and `safe` with
/// the head it is told, `finalized` with a fixed block, and hides blocks past the head. Once the
/// fork is on, blocks `first..first + fork.len()` are replaced by a fork that carries the same
/// transactions, receipts and blobs under other hashes (one more byte of extra data), as when a
/// batcher transaction is included again after a reorg. Calls naming an original block's hash
/// still get the original, as an L1 node keeps serving a reorged-out block by hash.
struct ForkL1 {
    upstream: L1Client,
    finalized: u64,
    head: std::sync::atomic::AtomicU64,
    forked: std::sync::atomic::AtomicBool,
    first: u64,
    /// Per forked block: the original hash, the fork's hash and the fork's extra data, as hex.
    fork: Vec<(String, String, String)>,
}

impl ForkL1 {
    fn new(upstream: L1Client, finalized: u64, first: u64, len: u64) -> Self {
        let mut parent: Option<B256> = None;
        let mut fork = Vec::new();
        for number in first..first + len {
            let value = retry(|| {
                upstream.call("eth_getBlockByNumber", json!([format!("{number:#x}"), false])).map_err(|e| e.to_string())
            });
            let original: B256 = serde_json::from_value(value["hash"].clone()).unwrap();
            let mut header: alloy_rpc_types_eth::Header = serde_json::from_value(value).unwrap();
            assert_eq!(header.inner.hash_slow(), original);
            let mut extra = header.inner.extra_data.to_vec();
            extra.push(0xff);
            header.inner.extra_data = extra.into();
            if let Some(parent) = parent {
                header.inner.parent_hash = parent;
            }
            let hash = header.inner.hash_slow();
            parent = Some(hash);
            fork.push((
                alloy_primitives::hex::encode_prefixed(original),
                alloy_primitives::hex::encode_prefixed(hash),
                alloy_primitives::hex::encode_prefixed(&header.inner.extra_data),
            ));
        }
        Self {
            upstream,
            finalized,
            head: std::sync::atomic::AtomicU64::new(0),
            forked: std::sync::atomic::AtomicBool::new(false),
            first,
            fork,
        }
    }

    fn fork_hash(&self, number: u64) -> B256 {
        self.fork[usize::try_from(number - self.first).unwrap()].1.parse().unwrap()
    }

    /// `text` with every original hash replaced by its fork's, or the reverse.
    fn swap(&self, text: &str, to_fork: bool) -> String {
        self.fork.iter().fold(text.to_owned(), |text, (original, fork, _)| {
            if to_fork { text.replace(original, fork) } else { text.replace(fork, original) }
        })
    }

    /// Sets the fork's extra data on its block objects.
    fn patch(&self, value: &mut Value) {
        match value {
            Value::Object(object) => {
                let fork = object.get("hash").and_then(Value::as_str).and_then(|hash| {
                    self.fork.iter().find(|(_, fork, _)| fork == hash).map(|(_, _, extra)| extra.clone())
                });
                if let (Some(extra), true) = (fork, object.contains_key("extraData")) {
                    object.insert("extraData".into(), Value::String(extra));
                }
                object.values_mut().for_each(|value| self.patch(value));
            }
            Value::Array(values) => values.iter_mut().for_each(|value| self.patch(value)),
            _ => {}
        }
    }

    fn result(&self, method: &str, params: &Value) -> Result<Value, String> {
        let head = self.head.load(std::sync::atomic::Ordering::SeqCst);
        if method == "eth_blockNumber" {
            return Ok(json!(format!("{head:#x}")));
        }
        let text = params.to_string();
        let forked = self.forked.load(std::sync::atomic::Ordering::SeqCst)
            && !self.fork.iter().any(|(original, _, _)| text.contains(original.as_str()));
        let mut params: Value =
            if forked { serde_json::from_str(&self.swap(&text, false)).unwrap() } else { params.clone() };
        if matches!(method, "eth_getBlockByNumber" | "eth_getBlockReceipts")
            && let Some(tag) = params[0].as_str()
            && tag.len() < 66
        {
            let number = match tag {
                "latest" | "safe" | "pending" => head,
                "finalized" => self.finalized,
                number => u64::from_str_radix(number.trim_start_matches("0x"), 16).unwrap(),
            };
            if number > head {
                return Ok(Value::Null);
            }
            params[0] = json!(format!("{number:#x}"));
        }
        let value = self.upstream.call(method, params).map_err(|error| error.to_string())?;
        if !forked {
            return Ok(value);
        }
        let mut value: Value = serde_json::from_str(&self.swap(&value.to_string(), true)).unwrap();
        self.patch(&mut value);
        Ok(value)
    }

    fn answer(&self, request: &Value) -> Value {
        match self.result(request["method"].as_str().unwrap_or_default(), &request["params"]) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }),
            Err(message) => {
                json!({ "jsonrpc": "2.0", "id": request["id"], "error": { "code": -32000, "message": message } })
            }
        }
    }

    /// Serves JSON-RPC over HTTP/1.1 with keep-alive on a local port; returns its URL.
    fn serve(self: &Arc<Self>) -> String {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = Arc::clone(self);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = Arc::clone(&server);
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut length = 0;
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let header = line.trim();
                            if header.is_empty() {
                                break;
                            }
                            if let Some((name, value)) = header.split_once(':')
                                && name.eq_ignore_ascii_case("content-length")
                            {
                                length = value.trim().parse().unwrap();
                            }
                        }
                        let mut body = vec![0; length];
                        if reader.read_exact(&mut body).is_err() {
                            return;
                        }
                        let reply = match serde_json::from_slice::<Value>(&body).unwrap() {
                            Value::Array(calls) => Value::Array(calls.iter().map(|call| server.answer(call)).collect()),
                            call => server.answer(&call),
                        };
                        let body = reply.to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if writer.write_all(response.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        url
    }
}

/// An L1 reorg past a batcher block at the tip, through the real driver. Derivation reads L1 up
/// to one block after a batcher block `B` and makes its batches safe; then L1 reorgs from `B` on
/// to a fork that carries the same data under other hashes, and the head moves 20 blocks on.
/// The pipeline must detect the reorg when its origin's successor no longer links to it, reset,
/// and re-derive from the fork every real block whose L1 origin precedes it. The L2 blocks whose
/// L1 origin was reorged out leave the unsafe chain, and their batches no longer apply.
#[test]
#[ignore = "needs the network: an L1 reorg at the tip, through the driver"]
fn mainnet_driver_l1_reorg() {
    use alloy_consensus::Transaction;
    use base_protocol::BlockInfo;

    use crate::{Driver, EngineDriver, Event};
    use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;

    const FORK_LEN: u64 = 21;
    let rollup: Arc<RollupConfig> =
        Arc::new(serde_json::from_str(include_str!("../../testdata/base-mainnet-rollup.json")).unwrap());
    let l1_chain: Arc<alloy_genesis::ChainConfig> =
        Arc::new(serde_json::from_str(include_str!("../../testdata/eth-mainnet-l1.json")).unwrap());
    let start: u64 = env("TIGER_REPLAY_START", "63530000").parse().unwrap();
    let tip = start + 3000;
    let l2 = L1Client::new(&env("TIGER_L2_RPC", "https://base-rpc.publicnode.com"), "http://unused").unwrap();
    let chain = Arc::new(RpcEngine { rpc: l2, blocks: Mutex::default() });
    chain.load(start.saturating_sub(4000), tip + 2 - start.saturating_sub(4000));
    let hash = |number: u64| chain.info(&rollup, number).block_info.hash;
    let rpc_url = env("TIGER_L1_RPC", "https://ethereum-rpc.publicnode.com");
    let beacon_url = env("TIGER_L1_BEACON", "https://ethereum-beacon-api.publicnode.com");
    let upstream = L1Client::new(&rpc_url, &beacon_url).unwrap();

    // The first batcher block 40 L1 blocks past the start's origin: its batches extend the safe
    // chain.
    let mut batcher = chain.info(&rollup, start).l1_origin.number + 40;
    loop {
        let block =
            retry(|| upstream.block(crate::BlockTag::Number(batcher), true).map_err(|e| e.to_string())).unwrap();
        if block.transactions.iter().any(|tx| Transaction::to(tx) == Some(rollup.batch_inbox_address)) {
            break;
        }
        batcher += 1;
    }
    let last = batcher + FORK_LEN - 1;

    let run = |reorg: bool| -> (L2BlockInfo, L2BlockInfo, usize, BlockInfo, ForkL1Probe) {
        let server = Arc::new(ForkL1::new(upstream.clone(), batcher - 10, batcher, FORK_LEN));
        let l1 = L1Client::new(&server.serve(), &beacon_url).unwrap();
        let el = Arc::new(ChainEl {
            chain: Arc::clone(&chain),
            labels: Mutex::new([hash(tip), hash(start), hash(start)]),
            head: std::sync::atomic::AtomicU64::new(tip),
            build: Mutex::default(),
        });
        let mut l1_config = L1Config::new(Arc::clone(&l1_chain));
        l1_config.verifier_l1_confs = 1;
        let derivation = Derivation::new(Arc::clone(&rollup), l1_config, l1.clone(), el.clone()).unwrap();
        let mut driver =
            Driver::new(EngineDriver::new(Arc::clone(&rollup), el.clone()), derivation, Arc::new(l1.clone()), None);
        let l1_head = |driver: &mut Driver<Derivation>, number: u64| {
            server.head.store(number, std::sync::atomic::Ordering::SeqCst);
            let head = l1.block_info(crate::BlockTag::Number(number)).unwrap().unwrap();
            let derivation = l1.block_info(crate::BlockTag::Number(number - 1)).unwrap().unwrap();
            driver.derivation.pipeline.set_l1_head(head);
            driver.handle(Event::L1Head { head, derivation }).unwrap();
        };

        // Derivation reads L1 up to `batcher + 1`, one confirmation behind the head.
        l1_head(&mut driver, batcher + 2);
        driver.bootstrap();
        let next = chain.block(tip + 1);
        let envelope = BaseExecutionPayloadEnvelope {
            parent_beacon_block_root: next.header.parent_beacon_block_root,
            execution_payload: base_common_rpc_types_engine::BaseExecutionPayload::from_block_unchecked(
                hash(tip + 1),
                &next,
            )
            .0,
        };
        driver.handle(Event::UnsafePayload(Box::new(envelope))).unwrap();
        driver.settle().unwrap();
        assert!(driver.heads.el_sync_finished, "EL sync did not finish");
        let before = driver.heads.sync.safe_head;
        let origin_before = driver.heads.derivation_origin.unwrap();
        let resets = driver.resets.len();

        server.forked.store(reorg, std::sync::atomic::Ordering::SeqCst);
        // The head that shows the reorg, then the next one: as in base-consensus, a reset that
        // leaves the safe head where it was lets derivation wait for the next L1 head.
        l1_head(&mut driver, last - 1);
        driver.settle().unwrap();
        l1_head(&mut driver, last);
        driver.settle().unwrap();
        let probe = ForkL1Probe {
            origin_before,
            fork: if reorg { (batcher..=last).map(|number| server.fork_hash(number)).collect() } else { Vec::new() },
            build: el.build.lock().unwrap().take(),
        };
        let origin = driver.heads.derivation_origin.unwrap();
        (before, driver.heads.sync.safe_head, driver.resets.len() - resets, origin, probe)
    };

    let (control_before, control_after, control_resets, control_origin, control) = run(false);
    let (before, after, resets, origin, probe) = run(true);
    eprintln!(
        "reorg at batcher L1 block {batcher}: safe {} -> {} through the reorg (origin {} at the reorg, then {} {}), \
         {resets} resets; control without it: safe {} -> {}, {control_resets} resets, origin {} {}",
        before.block_info.number,
        after.block_info.number,
        probe.origin_before.number,
        origin.number,
        origin.hash,
        control_before.block_info.number,
        control_after.block_info.number,
        control_origin.number,
        control_origin.hash,
    );
    assert_eq!(before, control_before, "the runs differ before the reorg");
    assert!(before.block_info.number > start, "the batcher block made nothing safe");
    assert!(probe.origin_before.number >= batcher, "derivation never consumed the batcher block");
    assert_eq!(control_resets, 0, "the control run reset");
    assert!(control.build.is_none(), "the control run built a block");
    assert!(resets >= 1, "the reorg caused no reset");
    // One confirmation behind the head.
    assert_eq!(origin.number, last - 1);
    assert_eq!(origin.hash, probe.fork[probe.fork.len() - 2], "the origin is not on the fork");
    assert_ne!(origin.hash, control_origin.hash);
    // Every real block whose L1 origin precedes the fork is derived again and stays safe.
    assert_eq!(after.block_info.hash, hash(after.block_info.number), "safe head is not the real block");
    let next = chain.info(&rollup, after.block_info.number + 1);
    assert!(after.l1_origin.number < batcher && next.l1_origin.number >= batcher, "safe head {after:?}");
    assert!(control_after.block_info.number > after.block_info.number);
    // The batches of the next blocks name the reorged-out L1 block as their origin, so they are
    // dropped: nothing more is derived, and nothing is built, within the sequencing window.
    assert!(probe.build.is_none(), "built {:?}", probe.build);
}

/// What a reorg test run saw besides the heads: the origin when the reorg happened, the fork's
/// block hashes from the batcher block on, and the first block the EL was asked to build.
struct ForkL1Probe {
    origin_before: base_protocol::BlockInfo,
    fork: Vec<B256>,
    build: Option<(B256, BasePayloadAttributes)>,
}

/// The derivation pipeline with the time each attributes set came out: (the L1 block it was
/// derived from, its L2 block number, when).
struct TracedPipeline {
    derivation: Derivation,
    attributes: Arc<Mutex<Vec<(u64, u64, std::time::SystemTime)>>>,
}

impl crate::Pipeline for TracedPipeline {
    fn step(&mut self, cursor: L2BlockInfo) -> StepResult {
        let result = crate::Pipeline::step(&mut self.derivation, cursor);
        // Errors that make the derivation actor wait for the next input.
        if let StepResult::StepFailed(error) | StepResult::OriginAdvanceErr(error) = &result
            && !matches!(error, PipelineErrorKind::Temporary(PipelineError::NotEnoughData))
        {
            let origin = crate::Pipeline::origin(&self.derivation).map_or(0, |block| block.number);
            eprintln!("live: step at origin {origin}: {error:?}");
        }
        result
    }

    fn next(&mut self) -> Option<base_protocol::AttributesWithParent> {
        let attributes = crate::Pipeline::next(&mut self.derivation)?;
        let derived_from = attributes.derived_from.map_or(0, |block| block.number);
        let number = attributes.parent.block_info.number + 1;
        self.attributes.lock().unwrap().push((derived_from, number, std::time::SystemTime::now()));
        Some(attributes)
    }

    fn signal(&mut self, signal: base_consensus_derive::Signal) -> base_consensus_derive::PipelineResult<()> {
        crate::Pipeline::signal(&mut self.derivation, signal)
    }

    fn origin(&self) -> Option<base_protocol::BlockInfo> {
        crate::Pipeline::origin(&self.derivation)
    }

    fn seed_l2_block(&self, block: &crate::RpcBlock) {
        crate::Pipeline::seed_l2_block(&self.derivation, block);
    }
}

fn unix(time: std::time::SystemTime) -> f64 {
    time.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

/// Follows the real L1 tip for `TIGER_LIVE_SECS` (default 1800) through the real driver loop,
/// L1 watcher (4 s head poll, default verifier confs 0) and prefetcher, on an EL that holds
/// Base mainnet as it grows (new blocks arrive as unsafe payloads, as from gossip). For every
/// L1 block that attributes were derived from, it reports when the block was made, seen as the
/// head, its blobs read and validated, its first and last attributes derived, and the safe head
/// past them. Endpoints: `TIGER_L1_RPC`, `TIGER_L1_BEACON`, `TIGER_L2_RPC` (publicnode by
/// default; the caching proxies would serve stale tips).
#[test]
#[ignore = "needs the network: follows the live L1 tip for half an hour"]
fn live_tip_latency() {
    use std::{sync::mpsc, time::SystemTime};

    use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;

    use crate::{Driver, EngineDriver, Event, L1Blocks, WatcherConfig};

    let seconds: u64 = env("TIGER_LIVE_SECS", "1800").parse().unwrap();
    let rollup: Arc<RollupConfig> =
        Arc::new(serde_json::from_str(include_str!("../../testdata/base-mainnet-rollup.json")).unwrap());
    let l1_chain = Arc::new(serde_json::from_str(include_str!("../../testdata/eth-mainnet-l1.json")).unwrap());
    let l2 = L1Client::new(&env("TIGER_L2_RPC", "https://base-rpc.publicnode.com"), "http://unused").unwrap();
    let number_of = |label: &str| {
        let block = retry(|| l2.call("eth_getBlockByNumber", json!([label, false])).map_err(|e| e.to_string()));
        u64::from_str_radix(block["number"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
    };
    let (safe, latest) = (number_of("safe"), number_of("latest"));
    let chain = Arc::new(RpcEngine { rpc: l2.clone(), blocks: Mutex::default() });
    chain.load(safe, latest + 1 - safe);
    let hash = |number: u64| chain.info(&rollup, number).block_info.hash;
    let el = Arc::new(ChainEl {
        chain: Arc::clone(&chain),
        labels: Mutex::new([hash(latest), hash(safe), hash(safe)]),
        head: std::sync::atomic::AtomicU64::new(latest),
        build: Mutex::default(),
    });
    let l1 = L1Client::new(
        &env("TIGER_L1_RPC", "https://ethereum-rpc.publicnode.com"),
        &env("TIGER_L1_BEACON", "https://ethereum-beacon-api.publicnode.com"),
    )
    .unwrap();
    let derivation = Derivation::new(Arc::clone(&rollup), L1Config::new(l1_chain), l1.clone(), el.clone()).unwrap();
    let attributes = Arc::new(Mutex::new(Vec::new()));
    let pipeline = TracedPipeline { derivation, attributes: Arc::clone(&attributes) };
    let mut driver =
        Driver::new(EngineDriver::new(Arc::clone(&rollup), el.clone()), pipeline, Arc::new(l1.clone()), None);

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (events, event_rx) = mpsc::sync_channel::<Event>(1024);
    // The watcher, with the time each head was seen.
    let heads = Arc::new(Mutex::new(Vec::<(base_protocol::BlockInfo, SystemTime)>::new()));
    let (watched, watched_rx) = mpsc::sync_channel::<Event>(1024);
    crate::spawn_l1_watcher(
        Arc::clone(&rollup),
        Arc::new(l1.clone()) as Arc<dyn L1Blocks + Send + Sync>,
        WatcherConfig {
            verifier_confs: 0,
            finalized_poll_interval: crate::default_finalized_poll_interval(rollup.l1_chain_id),
            l1_slot: Duration::from_secs(crate::L1_SLOT_SECONDS),
        },
        watched,
        Box::new(|_| {}),
        Arc::clone(&stop),
    )
    .unwrap();
    {
        let (events, heads) = (events.clone(), Arc::clone(&heads));
        std::thread::spawn(move || {
            while let Ok(event) = watched_rx.recv() {
                if let Event::L1Head { head, .. } = &event {
                    heads.lock().unwrap().push((*head, SystemTime::now()));
                }
                if events.send(event).is_err() {
                    return;
                }
            }
        });
    }
    // Unsafe payloads: every new L2 block, polled every 250 ms.
    {
        let (events, chain, rollup, stop) = (events, Arc::clone(&chain), Arc::clone(&rollup), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut fed = latest;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(250));
                let Ok(tip) = chain.rpc.call("eth_blockNumber", json!([])) else { continue };
                let tip = u64::from_str_radix(tip.as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                if tip <= fed {
                    continue;
                }
                chain.load(fed + 1, tip - fed);
                for number in fed + 1..=tip {
                    let block = chain.block(number);
                    let envelope = BaseExecutionPayloadEnvelope {
                        parent_beacon_block_root: block.header.parent_beacon_block_root,
                        execution_payload: base_common_rpc_types_engine::BaseExecutionPayload::from_block_unchecked(
                            chain.info(&rollup, number).block_info.hash,
                            &block,
                        )
                        .0,
                    };
                    if events.send(Event::UnsafePayload(Box::new(envelope))).is_err() {
                        return;
                    }
                    fed = number;
                }
            }
        });
    }

    // The node's driver loop, noting when the safe head passes each attributes set.
    let mut safe_at: HashMap<u64, SystemTime> = HashMap::new();
    let mut caught_up: Option<SystemTime> = None;
    let started = Instant::now();
    let mut next_status = Instant::now();
    driver.bootstrap();
    while started.elapsed() < Duration::from_secs(seconds) {
        if Instant::now() >= next_status {
            next_status = Instant::now() + Duration::from_secs(30);
            let heads = driver.heads;
            eprintln!(
                "live: {:.0} s: unsafe {} safe {} l1 origin {} l1 head {}",
                started.elapsed().as_secs_f64(),
                heads.sync.unsafe_head.block_info.number,
                heads.sync.safe_head.block_info.number,
                heads.derivation_origin.map_or(0, |b| b.number),
                heads.l1_head.map_or(0, |b| b.number),
            );
        }
        let apply = |driver: &mut Driver<TracedPipeline>, event: Event| {
            if let Event::L1Head { head, .. } = &event {
                driver.derivation.pipeline.derivation.set_l1_head(*head);
                super::trace("head.applied", head.number);
            }
            driver.handle(event).unwrap();
        };
        while let Ok(event) = event_rx.try_recv() {
            apply(&mut driver, event);
        }
        let more = driver.step().unwrap();
        let safe = driver.heads.sync.safe_head.block_info.number;
        for (_, number, _) in attributes.lock().unwrap().iter() {
            if *number <= safe {
                safe_at.entry(*number).or_insert_with(SystemTime::now);
            }
        }
        if caught_up.is_none()
            && let (Some(origin), Some(head)) = (driver.heads.derivation_origin, driver.heads.l1_head)
            && origin.number >= head.number
        {
            caught_up = Some(SystemTime::now());
            eprintln!("live: caught up with L1 head {} after {:.1} s", head.number, started.elapsed().as_secs_f64());
        }
        if more {
            continue;
        }
        if let Ok(event) = event_rx.recv_timeout(Duration::from_millis(500)) {
            apply(&mut driver, event);
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let caught_up = caught_up.expect("derivation never caught up with the L1 head");

    // One row per L1 block attributes came from, after the catch-up.
    let trace = super::TRACE.lock().unwrap().clone();
    let first_mark = |event: &str, number: u64| {
        trace.iter().find(|(e, n, _)| *e == event && *n == number).map(|(_, _, time)| unix(*time))
    };
    let heads = heads.lock().unwrap().clone();
    let attributes = attributes.lock().unwrap().clone();
    if std::env::var("TIGER_LIVE_TRACE").is_ok() {
        let t0 = unix(trace[0].2);
        for (event, number, time) in trace.iter().filter(|(_, _, time)| *time <= caught_up) {
            eprintln!("trace {:.3} {event} {number}", unix(*time) - t0);
        }
    }
    let mut by_block: BTreeMap<u64, Vec<(u64, SystemTime)>> = BTreeMap::new();
    for (l1_number, number, time) in &attributes {
        by_block.entry(*l1_number).or_default().push((*number, *time));
    }
    let steps = [
        "head seen - L1 timestamp",
        "head applied - seen",
        "read claimed - seen",
        "block read - seen",
        "blobs requested - seen",
        "blobs read ahead - seen",
        "blobs served - seen",
        "first attributes - seen",
        "last attributes - seen",
        "safe past last - last attributes",
        "safe past last - L1 timestamp",
    ];
    let mut samples: Vec<Vec<f64>> = vec![Vec::new(); steps.len()];
    for (l1_number, derived) in &by_block {
        let Some((head, seen)) = heads.iter().find(|(head, _)| head.number >= *l1_number) else { continue };
        if *seen < caught_up {
            continue;
        }
        let timestamp = if head.number == *l1_number {
            head.timestamp
        } else {
            l1.block_info(crate::BlockTag::Number(*l1_number)).unwrap().unwrap().timestamp
        } as f64;
        let seen = unix(*seen);
        let applied = first_mark("head.applied", head.number);
        let claimed = first_mark("prefetch.claim", *l1_number);
        let read = first_mark("prefetch.read", *l1_number);
        let requested = first_mark("blobs.request", *l1_number);
        let read_ahead = first_mark("prefetch.blobs", *l1_number);
        let served = first_mark("blobs.prefetched", *l1_number).or_else(|| first_mark("blobs.beacon", *l1_number));
        let first = unix(derived.iter().map(|(_, time)| *time).min().unwrap());
        let last = unix(derived.iter().map(|(_, time)| *time).max().unwrap());
        let last_number = derived.iter().map(|(number, _)| *number).max().unwrap();
        let safe = safe_at.get(&last_number).map(|time| unix(*time));
        let row = [
            Some(seen - timestamp),
            applied.map(|t| t - seen),
            claimed.map(|t| t - seen),
            read.map(|t| t - seen),
            requested.map(|t| t - seen),
            read_ahead.map(|t| t - seen),
            served.map(|t| t - seen),
            Some(first - seen),
            Some(last - seen),
            safe.map(|t| t - last),
            safe.map(|t| t - timestamp),
        ];
        let show = |value: Option<f64>| value.map_or_else(|| "-".to_owned(), |v| format!("{v:.2}"));
        eprintln!(
            "live: L1 {l1_number} (head {}): {} attributes to L2 {last_number}; {}",
            head.number,
            derived.len(),
            steps.iter().zip(&row).map(|(step, value)| format!("{step} {}", show(*value))).collect::<Vec<_>>().join(", "),
        );
        for (sample, value) in samples.iter_mut().zip(row) {
            if let Some(value) = value {
                sample.push(value);
            }
        }
    }
    let percentile = |values: &mut Vec<f64>, p: f64| {
        values.sort_by(f64::total_cmp);
        values[((values.len() - 1) as f64 * p).round() as usize]
    };
    eprintln!(
        "live: {} L1 blocks with attributes after the catch-up; seconds p10 / p50 / p90 / max:",
        samples[0].len()
    );
    for (step, values) in steps.iter().zip(&mut samples) {
        if values.is_empty() {
            eprintln!("live:   {step}: none");
            continue;
        }
        eprintln!(
            "live:   {step} (n={}): {:.2} / {:.2} / {:.2} / {:.2}",
            values.len(),
            percentile(values, 0.1),
            percentile(values, 0.5),
            percentile(values, 0.9),
            percentile(values, 1.0)
        );
    }
    assert!(!samples[0].is_empty(), "no L1 block with attributes after the catch-up");
}
