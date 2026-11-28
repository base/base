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
    driver.derivation.pipeline.set_l1_head(head.number);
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

    use super::{BeaconBlobProvider, L1ChainProvider, Stats, block_on};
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
            let mut chain = L1ChainProvider::new(l1.clone(), prefetch.clone(), true, head, 0, Arc::clone(&stats));
            let mut blob_provider = BeaconBlobProvider::new(l1.clone(), prefetch.clone(), genesis, 12, stats);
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
