//! `tiger bench`: replays real blocks through the node's validation path on a full datadir and
//! reports where the time goes, for measuring optimizations on a fixed workload.
//!
//! - `tiger bench fetch --rpc <url> --from <n> --count <n> --out <file>` saves canonical blocks
//!   (`debug_getRawBlock`) to a file, each as a little-endian `u32` length and the block's RLP.
//! - `tiger bench replay --chain <chain> --datadir <dir> --blocks <file> [--skip <n>] [--count <n>]
//!   [--no-prewarm] [--no-cache] [--full-cache]` validates the blocks after the datadir's tip in order, the
//!   way the Engine API does on a full node (prewarm, the cross-block execution cache, the
//!   in-memory layer), checks each state root, makes each block canonical in memory, and prints
//!   per-phase percentiles. `--skip` replays that many blocks first without timing them, so a run
//!   can measure a block range other than another run's (PGO trains on one range and is measured
//!   on the next). With `TIGER_BENCH_PERF_CTL=<fifo>`, it writes `enable` to the fifo when the
//!   timed blocks start and `disable` when they end, so `perf stat -D -1 --control fifo:<fifo>`
//!   counts only them. `--full-cache` first fills the execution cache to its caps with entries
//!   no block reads, so every block's cache fills evict, as on a node that has run for a while
//!   (a replay alone does not fill it). It never persists: the datadir is opened but not written, so the
//!   same datadir replays the same blocks again (with a warmer page cache). `--witness` records
//!   each block's reads during validation and builds its execution witness after the insert, as
//!   a node serving `debug_executionWitness` does, and reports the build time and witness size.
//! - `--record-hints <file>` saves each block's read set (accounts, slots, code hashes), what a
//!   block access list would name; `--hints <file>` loads that set from parallel threads before
//!   each block executes, timed as part of validation (hints that arrive with the block) or, with
//!   `--hints-ahead`, before the timing starts (hints that arrive ahead of it).
//! - `newpayload` is validation plus storing the block, what `engine_newPayload` waits for. With
//!   `TIGER_READ_LATENCY=<duration>` (see [`ReadLatency`]) every datadir state read is delayed
//!   that long, and the replay also prints the datadir reads per block on every thread (`reads`)
//!   and on the validating thread (`serial reads`, the round trips on the critical path).

use std::{
    io::{Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, U256};
use base_common_consensus::BaseTxEnvelope as SignedTx;
use base_tiger_trie::ReadLatency;
use serde_json::json;

use crate::{BlockExecution, Genesis, Node, Upstream, Validation};

/// Blocks per `debug_getRawBlock` batch.
const FETCH_BATCH: u64 = 50;

/// Runs `tiger bench <args>`.
pub fn run(args: &[String]) -> Result<(), String> {
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    let value = |name: &str| -> Option<&str> {
        args.iter().position(|arg| arg == name).and_then(|index| args.get(index + 1)).map(String::as_str)
    };
    let required = |name: &str| value(name).ok_or_else(|| format!("tiger bench needs {name}"));
    let number = |name: &str| -> Result<u64, String> {
        required(name)?.parse().map_err(|error| format!("{name}: {error}"))
    };
    match args.first().map(String::as_str) {
        Some("fetch") => fetch(required("--rpc")?, number("--from")?, number("--count")?, required("--out")?),
        Some("replay") => replay(&Replay {
            chain: required("--chain")?.to_owned(),
            datadir: PathBuf::from(required("--datadir")?),
            blocks: PathBuf::from(required("--blocks")?),
            skip: value("--skip").map(str::parse).transpose().map_err(|error| format!("--skip: {error}"))?.unwrap_or(0),
            count: value("--count").map(str::parse).transpose().map_err(|error| format!("--count: {error}"))?,
            prewarm: !flag("--no-prewarm"),
            cache: !flag("--no-cache"),
            full_cache: flag("--full-cache"),
            witness: flag("--witness"),
            record_hints: value("--record-hints").map(PathBuf::from),
            hints: value("--hints").map(read_hints).transpose()?,
            hints_ahead: flag("--hints-ahead"),
        }),
        _ => Err("usage: tiger bench fetch|replay (see node/src/bench.rs)".into()),
    }
}

fn fetch(rpc: &str, from: u64, count: u64, out: &str) -> Result<(), String> {
    let upstream = Upstream::new(rpc)?;
    let mut file = std::io::BufWriter::new(std::fs::File::create(out).map_err(|error| format!("{out}: {error}"))?);
    let mut next = from;
    while next < from + count {
        let batch: Vec<u64> = (next..(next + FETCH_BATCH).min(from + count)).collect();
        let calls: Vec<_> = batch.iter().map(|n| ("debug_getRawBlock", json!([format!("{n:#x}")]))).collect();
        for (n, raw) in batch.iter().zip(upstream.call_batch(&calls)?) {
            let raw: Bytes = serde_json::from_value(raw).map_err(|error| format!("block {n}: {error}"))?;
            let len = u32::try_from(raw.len()).map_err(|_| format!("block {n} is too large"))?;
            file.write_all(&len.to_le_bytes()).and_then(|()| file.write_all(&raw)).map_err(|error| error.to_string())?;
        }
        next += batch.len() as u64;
        eprintln!("tiger bench: fetched up to block {}", next - 1);
    }
    file.flush().map_err(|error| error.to_string())
}

struct Replay {
    chain: String,
    datadir: PathBuf,
    blocks: PathBuf,
    /// Blocks replayed before the timed ones.
    skip: usize,
    /// Timed blocks.
    count: Option<usize>,
    prewarm: bool,
    cache: bool,
    full_cache: bool,
    witness: bool,
    /// Where to save each replayed block's read set (`--record-hints`).
    record_hints: Option<PathBuf>,
    /// Read sets to load before each block, in replay order (`--hints`).
    hints: Option<Vec<Vec<u8>>>,
    /// Load the hints before timing the block, as if they arrived ahead of it.
    hints_ahead: bool,
}

/// Threads that load a block's hinted read set.
const HINT_THREADS: usize = 16;

/// The keys of one block's read set as a hint: a `u32` count of addresses, the addresses, a
/// `u32` count of (address, slot) pairs, the pairs, a `u32` count of code hashes, the hashes.
fn encode_hint(reads: &crate::Reads) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(reads.accounts.len() as u32).to_le_bytes());
    for address in &reads.accounts {
        out.extend_from_slice(address.as_slice());
    }
    let slots: usize = reads.storage.values().map(std::collections::BTreeSet::len).sum();
    out.extend_from_slice(&(slots as u32).to_le_bytes());
    for (address, slots) in &reads.storage {
        for slot in slots {
            out.extend_from_slice(address.as_slice());
            out.extend_from_slice(&slot.to_be_bytes::<32>());
        }
    }
    out.extend_from_slice(&(reads.codes.len() as u32).to_le_bytes());
    for hash in &reads.codes {
        out.extend_from_slice(hash.as_slice());
    }
    out
}

/// One block's hint as accounts, slots and code hashes.
fn decode_hint(hint: &[u8]) -> (Vec<Address>, Vec<(Address, U256)>, Vec<B256>) {
    let mut rest = hint;
    let mut take = |n: usize| {
        let (head, tail) = rest.split_at(n);
        rest = tail;
        head
    };
    let count = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().expect("4 bytes")) as usize;
    let accounts = (0..count(take(4))).map(|_| Address::from_slice(take(20))).collect();
    let slots = (0..count(take(4))).map(|_| (Address::from_slice(take(20)), U256::from_be_slice(take(32)))).collect();
    let codes = (0..count(take(4))).map(|_| B256::from_slice(take(32))).collect();
    (accounts, slots, codes)
}

/// The hints file: per block a `u32` length and the hint.
fn read_hints(path: &str) -> Result<Vec<Vec<u8>>, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{path}: {error}"))?;
    let (mut hints, mut rest) = (Vec::new(), bytes.as_slice());
    while let Some((len, tail)) = rest.split_first_chunk::<4>() {
        let (hint, tail) = tail.split_at_checked(u32::from_le_bytes(*len) as usize).ok_or("truncated hints")?;
        hints.push(hint.to_vec());
        rest = tail;
    }
    Ok(hints)
}

/// Reads every key of `hint` through the state after `parent` from [`HINT_THREADS`] threads,
/// filling the execution cache and the page cache: an oracle of what a block access list would
/// let a node load before executing.
fn load_hint(chain: &crate::Chain, parent: &crate::StoredBlock, hint: &[u8]) {
    let (accounts, slots, codes) = decode_hint(hint);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let total = accounts.len() + slots.len() + codes.len();
    std::thread::scope(|scope| {
        for _ in 0..HINT_THREADS {
            scope.spawn(|| {
                let Ok(state) = chain.state_after(parent) else { return };
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if index >= total {
                        return;
                    }
                    if let Some(address) = accounts.get(index) {
                        let _ = state.account(address);
                    } else if let Some((address, slot)) = slots.get(index - accounts.len()) {
                        let _ = state.storage(address, slot);
                    } else {
                        let _ = state.bytecode(&codes[index - accounts.len() - slots.len()]);
                    }
                }
            });
        }
    });
}

/// One replayed block's timings.
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// Validation minus roots: decoding, checks and execution (with prewarm running beside it).
    exec: Duration,
    /// State and storage roots.
    root: Duration,
    /// Storing the block and making it canonical in memory.
    canonical: Duration,
    /// Storing the block (the rest of `newPayload` after validation).
    insert: Duration,
    /// Building the execution witness (`--witness`).
    witness: Duration,
    /// The witness's bytes (`--witness`).
    witness_bytes: usize,
    gas: u64,
    /// Datadir state reads during validation, on every thread (with `TIGER_READ_LATENCY`).
    datadir_reads: u64,
    /// The ones the validating thread made itself: round trips on the critical path.
    serial_reads: u64,
    /// Loading the hinted read set (`--hints`; inside `exec` unless `--hints-ahead`).
    hint: Duration,
}

pub(crate) fn read_blocks(path: &PathBuf) -> Result<Vec<alloy_consensus::Block<SignedTx>>, String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).and_then(|mut file| file.read_to_end(&mut bytes)).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut blocks = Vec::new();
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let (len, tail) = rest.split_at_checked(4).ok_or("truncated blocks file")?;
        let len = u32::from_le_bytes(len.try_into().expect("4 bytes")) as usize;
        let (raw, tail) = tail.split_at_checked(len).ok_or("truncated blocks file")?;
        blocks.push(alloy_rlp::decode_exact(raw).map_err(|error| format!("block {}: {error}", blocks.len()))?);
        rest = tail;
    }
    Ok(blocks)
}

/// Writes a command to the `perf stat --control` fifo named by `TIGER_BENCH_PERF_CTL`, if set.
fn perf_control(command: &str) -> Result<(), String> {
    let Some(path) = std::env::var_os("TIGER_BENCH_PERF_CTL") else { return Ok(()) };
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut fifo| fifo.write_all(format!("{command}\n").as_bytes()))
        .map_err(|error| format!("TIGER_BENCH_PERF_CTL {}: {error}", path.display()))
}

/// Fills `cache` past its caps with accounts and slots of addresses no block reads.
fn fill_exec_cache(cache: &crate::ExecCache) {
    use alloy_primitives::{Address, U256};
    let generation = cache.generation();
    let dummy = |n: usize| {
        let mut address = [0xee; 20];
        address[12..].copy_from_slice(&(n as u64).to_be_bytes());
        Address::from(address)
    };
    let account = Some(base_tiger_trie::AccountInfo { nonce: 1, ..Default::default() });
    for n in 0..2 * crate::exec_cache::MAX_ACCOUNTS {
        cache.put_account(generation, dummy(n), account);
    }
    for n in 0..2 * crate::exec_cache::MAX_SLOTS {
        cache.put_storage(generation, dummy(n / 64), U256::from(n), U256::from(1));
    }
}

fn replay(options: &Replay) -> Result<(), String> {
    let blocks = read_blocks(&options.blocks)?;
    let node = Node::open(&options.datadir, Genesis::load(&options.chain, &[])?, None)?;
    {
        let mut chain = node.chain.write().expect("chain lock");
        chain.set_persistence(u64::MAX, 0, None)?;
        chain.set_exec_cache(options.cache);
        if options.full_cache {
            fill_exec_cache(chain.exec_cache());
        }
    }
    let tip = node.chain.read().expect("chain lock").head().number();
    let todo: Vec<_> = blocks.into_iter().filter(|block| block.header.number > tip).take(options.count.map_or(usize::MAX, |count| options.skip + count)).collect();
    let first = todo.first().ok_or_else(|| format!("no blocks after the datadir tip {tip}"))?.header.number;
    if first != tip + 1 {
        return Err(format!("the blocks start at {first}, the datadir tip is {tip}"));
    }
    if todo.len() <= options.skip {
        return Err(format!("--skip {} leaves none of the {} blocks to time", options.skip, todo.len()));
    }
    eprintln!(
        "tiger bench: replaying {} blocks from {first}, timing the last {} (prewarm {}, execution cache {})",
        todo.len(),
        todo.len() - options.skip,
        options.prewarm,
        options.cache
    );
    let mut started = Instant::now();
    let mut timings = Vec::with_capacity(todo.len());
    let mut recorded = Vec::new();
    for (index, block) in todo.into_iter().enumerate() {
        if index == options.skip {
            perf_control("enable")?;
            started = Instant::now();
        }
        let header = block.header;
        let hash = header.hash_slow();
        let transactions: Vec<Bytes> = block.body.transactions.iter().map(|tx| tx.encoded_2718().into()).collect();
        let chain = node.chain.read().expect("chain lock");
        let parent = chain.block(&header.parent_hash).ok_or_else(|| format!("block {} has no parent", header.number))?;
        let state = chain.state_after(&parent)?;
        let state = if options.witness || options.record_hints.is_some() { state.recording() } else { state };
        let hint = options.hints.as_ref().map(|hints| hints.get(index).ok_or("fewer hints than blocks")).transpose()?;
        let hint_started = Instant::now();
        if let (Some(hint), true) = (hint, options.hints_ahead) {
            load_hint(&chain, &parent, hint);
        }
        let hint_ahead = hint_started.elapsed();
        let validate = || BlockExecution { chain: &node.spec }.validate(&header, &transactions, &parent.header, &state);
        let (datadir_reads, serial_reads) = (ReadLatency::reads(), ReadLatency::thread_reads());
        let validation_started = Instant::now();
        if let (Some(hint), false) = (hint, options.hints_ahead) {
            load_hint(&chain, &parent, hint);
        }
        let hint_with = validation_started.elapsed();
        let validated = if options.prewarm {
            crate::prewarm::warm_while(&chain, &node.spec, &header, &transactions, &parent, validate)
        } else {
            validate()
        }?;
        let (validation, root) = (validation_started.elapsed(), state.root_time());
        let datadir_reads = ReadLatency::reads() - datadir_reads;
        let serial_reads = ReadLatency::thread_reads() - serial_reads;
        if let Some(invalid) = validated.invalid {
            return Err(format!("block {} {hash} is invalid: {invalid}", header.number));
        }
        let mut executed = validated.executed.ok_or("a valid block executed")?;
        let prepared = state.take_prepared().map(|prepared| Validation::Prepared(Box::new(prepared)));
        let reads = state.take_reads();
        if options.record_hints.is_some() {
            recorded.push(encode_hint(&reads));
        }
        drop(state);
        drop(chain);
        let canonical_started = Instant::now();
        let gas = header.gas_used;
        executed.header = header;
        let mut chain = node.chain.write().expect("chain lock");
        chain.insert(hash, &executed, prepared)?;
        let insert = canonical_started.elapsed();
        chain.set_canonical(hash)?;
        drop(chain);
        let canonical = canonical_started.elapsed();
        let (mut witness, mut witness_bytes) = (Duration::ZERO, 0);
        if options.witness {
            let witness_started = Instant::now();
            let chain = node.chain.read().expect("chain lock");
            let block = chain.block(&hash).ok_or("the inserted block is held")?;
            witness_bytes = crate::build_witness(&chain, &block, &reads)?.size();
            witness = witness_started.elapsed();
        }
        if index < options.skip {
            continue;
        }
        timings.push(Timing { exec: validation - root, root, canonical, insert, witness, witness_bytes, gas, datadir_reads, serial_reads, hint: hint_ahead + hint_with });
    }
    let elapsed = started.elapsed();
    perf_control("disable")?;
    if let Some(path) = &options.record_hints {
        let mut out = Vec::new();
        for hint in &recorded {
            out.extend_from_slice(&(hint.len() as u32).to_le_bytes());
            out.extend_from_slice(hint);
        }
        std::fs::write(path, out).map_err(|error| format!("{}: {error}", path.display()))?;
        let mut sizes: Vec<usize> = recorded.iter().map(Vec::len).collect();
        sizes.sort_unstable();
        println!(
            "hints: {} blocks saved, bytes per block p50 {} p99 {} max {}",
            sizes.len(),
            sizes[sizes.len() / 2],
            sizes[(sizes.len() * 99 / 100).min(sizes.len() - 1)],
            sizes[sizes.len() - 1]
        );
    }
    let gas: u64 = timings.iter().map(|t| t.gas).sum();
    println!(
        "blocks {} in {:.2}s: {:.1} blocks/s, {:.0} Mgas/s",
        timings.len(),
        elapsed.as_secs_f64(),
        timings.len() as f64 / elapsed.as_secs_f64(),
        gas as f64 / elapsed.as_secs_f64() / 1e6
    );
    for (name, pick) in [
        ("validate", (|t: &Timing| t.exec + t.root) as fn(&Timing) -> Duration),
        ("exec", |t: &Timing| t.exec),
        ("root", |t: &Timing| t.root),
        ("canonical", |t: &Timing| t.canonical),
        ("newpayload", |t: &Timing| t.exec + t.root + t.insert),
        ("hint", |t: &Timing| t.hint),
        ("witness", |t: &Timing| t.witness),
        ("witness size", |t: &Timing| Duration::from_secs_f64(t.witness_bytes as f64 / 1e9)),
    ] {
        if (name.starts_with("witness") && !options.witness) || (name == "hint" && options.hints.is_none()) {
            continue;
        }
        let mut values: Vec<f64> = timings.iter().map(|t| pick(t).as_secs_f64() * 1e3).collect();
        values.sort_by(f64::total_cmp);
        let at = |p: f64| values[((values.len() as f64 * p) as usize).min(values.len() - 1)];
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        println!(
            "{name:>10} {}: mean {mean:7.2}  p50 {:7.2}  p90 {:7.2}  p99 {:7.2}  max {:7.2}",
            if name == "witness size" { "MB" } else { "ms" },
            at(0.5),
            at(0.9),
            at(0.99),
            values[values.len() - 1]
        );
    }
    if let Some(latency) = ReadLatency::configured() {
        let reads: u64 = timings.iter().map(|t| t.datadir_reads).sum();
        println!(
            "read latency {latency:?}: {reads} datadir reads, mean injected delay {:?}",
            ReadLatency::waited().checked_div(u32::try_from(reads).unwrap_or(u32::MAX)).unwrap_or_default()
        );
        for (name, pick) in [("reads", (|t: &Timing| t.datadir_reads) as fn(&Timing) -> u64), ("serial reads", |t: &Timing| t.serial_reads)] {
            let mut values: Vec<u64> = timings.iter().map(pick).collect();
            values.sort_unstable();
            let at = |p: f64| values[((values.len() as f64 * p) as usize).min(values.len() - 1)];
            let mean = values.iter().sum::<u64>() as f64 / values.len() as f64;
            println!("{name:>13}: mean {mean:7.1}  p50 {:5}  p90 {:5}  p99 {:5}  max {:5}", at(0.5), at(0.9), at(0.99), values[values.len() - 1]);
        }
    }
    Ok(())
}
