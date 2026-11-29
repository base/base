//! Reads L1 ahead of the derivation pipeline during historical sync: blocks with their
//! transactions, receipts, and the blobs sent to the batch inbox, fetched on background threads
//! in batched JSON-RPC calls.
//!
//! A block read by number is kept by its computed hash, so what the providers serve from here is
//! exactly what the RPC would answer for the same question: a hash names one block, and lookups
//! by number are answered only for finalized blocks, which cannot reorg. A block read by number
//! counts as finalized when its number is at or below the finalized label's, unless the same read
//! returned another block than the label's at the label's number; a new label that disagrees
//! with the block held at its number drops the finalized blocks at or below it. At the chain tip the
//! L1 head (`set_l1_head`) extends the window past finalized: those blocks are served by hash
//! only, and a lookup by hash waits for a read in flight, so the block, its receipts and its
//! blobs arrive in one batch and one beacon call while the pipeline reads the header. Memory is bounded by a
//! window of blocks around the pipeline's origin. Anything not here (beyond finalized, a failed
//! fetch, blobs the beacon did not give) the providers fetch themselves.
//!
//! Behind the pipeline's origin a block keeps only its header and receipts, which the attributes
//! builder reads for the L2 epoch (that lags the origin by the batcher's delay); its transactions
//! and blobs are needed only while it is the origin.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use alloy_consensus::{Header, Receipt, Transaction, TxEnvelope};
use alloy_eips::{BlockNumHash, eip4844::Blob};
use alloy_primitives::{Address, B256};
use base_protocol::BlockInfo;
use serde_json::json;

use super::{BlockTag, L1Client, parse_block, parse_receipts};

/// Blocks read ahead of the pipeline's next block.
const AHEAD: u64 = 64;
/// Blocks whose header and receipts are kept behind it (the attributes builder reads its epoch's,
/// which lags the origin by the batcher's delay).
const BEHIND: u64 = 64;
/// Blocks in one batched call (two calls each: the block and its receipts).
const BATCH: u64 = 8;
/// Fetch threads.
const WORKERS: usize = 4;
/// How often the finalized block is read again while the window waits on it.
const FINALIZED_POLL: Duration = Duration::from_secs(6);
/// How long a worker waits after a failed fetch.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// One block read ahead: what the chain and blob providers would fetch for it.
#[derive(Debug)]
pub struct Prefetched {
    /// The block's info (its hash is the header's computed hash).
    pub info: BlockInfo,
    /// Whether the block was finalized when it was read by number, so it is the canonical block
    /// at its number (otherwise it is served by hash only).
    pub finalized: bool,
    /// The header.
    pub header: Header,
    /// The transactions; dropped once the block is behind the origin.
    pub transactions: Option<Vec<TxEnvelope>>,
    /// The receipts.
    pub receipts: Vec<Receipt>,
    /// The blobs of the blob transactions sent to the batch inbox, by versioned hash, each
    /// checked against its hash. Empty when the beacon did not give them all, and once the block
    /// is behind the origin.
    pub blobs: HashMap<B256, Box<Blob>>,
}

#[derive(Debug, Default)]
struct State {
    /// The next block the pipeline reads.
    next: u64,
    /// The latest finalized block number seen, and when it was read.
    finalized: u64,
    /// The hash of the finalized block at `finalized` (zero: none read yet).
    finalized_hash: B256,
    /// The L1 head the watcher last reported (0: none yet).
    head: u64,
    finalized_at: Option<Instant>,
    /// Whether the first read of the finalized block finished (whatever its outcome).
    finalized_known: bool,
    blocks: BTreeMap<u64, Arc<Prefetched>>,
    by_hash: HashMap<B256, u64>,
    claimed: BTreeSet<u64>,
    stopped: bool,
}

impl State {
    /// The finalized label.
    const fn finalized_label(&self) -> BlockNumHash {
        BlockNumHash { number: self.finalized, hash: self.finalized_hash }
    }

    /// Takes a finalized label read from the L1 node. When the block held at its number is
    /// another block, the finalized blocks at or below it came from a by-number view the label
    /// contradicts, so they are dropped and read again.
    fn apply_finalized(&mut self, label: BlockNumHash) {
        if label.number < self.finalized {
            return;
        }
        if self.blocks.get(&label.number).is_some_and(|block| block.info.hash != label.hash) {
            let dropped: Vec<u64> =
                self.blocks.range(..=label.number).filter(|(_, block)| block.finalized).map(|(n, _)| *n).collect();
            for number in dropped {
                let block = self.blocks.remove(&number).expect("listed");
                self.by_hash.remove(&block.info.hash);
            }
        }
        self.finalized = label.number;
        self.finalized_hash = label.hash;
    }
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

/// Where blobs are and which ones to read.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlobSchedule {
    pub(crate) genesis_time: u64,
    pub(crate) seconds_per_slot: u64,
    pub(crate) batch_inbox: Address,
}

/// The read-ahead cache and its fetch threads, which stop when it is dropped.
#[derive(Debug)]
pub struct Prefetcher {
    shared: Arc<Shared>,
}

impl Prefetcher {
    pub(crate) fn start(l1: L1Client, schedule: BlobSchedule) -> Self {
        let shared = Arc::new(Shared::default());
        for _ in 0..WORKERS {
            let (l1, shared) = (l1.clone(), Arc::clone(&shared));
            thread::Builder::new()
                .name("tiger-cl-prefetch".into())
                .spawn(move || work(&l1, &shared, schedule))
                .expect("spawn prefetch thread");
        }
        Self { shared }
    }

    /// A prefetcher holding `blocks`, with no fetch threads.
    #[cfg(test)]
    pub(crate) fn holding(blocks: Vec<Prefetched>) -> Self {
        let shared = Arc::new(Shared::default());
        {
            let mut state = shared.state.lock().expect("prefetch state");
            for block in blocks {
                state.by_hash.insert(block.info.hash, block.info.number);
                state.blocks.insert(block.info.number, Arc::new(block));
            }
        }
        Self { shared }
    }

    /// Tells the prefetcher which block the pipeline reads next.
    pub fn advance(&self, next: u64) {
        let mut state = self.shared.state.lock().expect("prefetch state");
        if state.next == next {
            return;
        }
        state.next = next;
        let low = next.saturating_sub(BEHIND);
        let high = next + AHEAD;
        let dropped: Vec<u64> =
            state.blocks.keys().copied().filter(|number| *number < low || *number > high).collect();
        for number in dropped {
            let block = state.blocks.remove(&number).expect("listed");
            state.by_hash.remove(&block.info.hash);
        }
        let behind: Vec<u64> = state
            .blocks
            .range(..next.saturating_sub(1))
            .filter(|(_, block)| block.transactions.is_some())
            .map(|(number, _)| *number)
            .collect();
        for number in behind {
            let block = state.blocks.remove(&number).expect("listed");
            let (info, finalized, header, receipts) = match Arc::try_unwrap(block) {
                Ok(block) => (block.info, block.finalized, block.header, block.receipts),
                Err(block) => (block.info, block.finalized, block.header.clone(), block.receipts.clone()),
            };
            let stripped = Prefetched { info, finalized, header, transactions: None, receipts, blobs: HashMap::new() };
            state.blocks.insert(number, Arc::new(stripped));
        }
        drop(state);
        self.shared.wake.notify_all();
    }

    /// Tells the prefetcher the L1 head, which it reads up to (served by hash only past
    /// finalized).
    pub fn set_head(&self, head: u64) {
        let mut state = self.shared.state.lock().expect("prefetch state");
        if head > state.head {
            state.head = head;
            drop(state);
            self.shared.wake.notify_all();
        }
    }

    /// The finalized block at `number`, if it was read ahead.
    pub fn by_number(&self, number: u64) -> Option<Arc<Prefetched>> {
        let state = self.shared.state.lock().expect("prefetch state");
        state.blocks.get(&number).filter(|block| block.finalized).cloned()
    }

    /// The block with hash `hash`, if it was read ahead. If blocks past finalized are being
    /// read, it waits for those reads (not later ones) to finish, since one may be this block.
    pub fn by_hash(&self, hash: &B256) -> Option<Arc<Prefetched>> {
        let mut state = self.shared.state.lock().expect("prefetch state");
        let pending: Vec<u64> = state.claimed.range(state.finalized + 1..).copied().collect();
        loop {
            if let Some(block) = state.by_hash.get(hash).and_then(|number| state.blocks.get(number)) {
                return Some(Arc::clone(block));
            }
            if !pending.iter().any(|number| state.claimed.contains(number)) {
                return None;
            }
            state = self.shared.wake.wait(state).expect("prefetch state");
        }
    }
}

impl Drop for Prefetcher {
    fn drop(&mut self) {
        self.shared.state.lock().expect("prefetch state").stopped = true;
        self.shared.wake.notify_all();
    }
}

/// A fetch thread: claims the lowest missing blocks of the window and reads them.
fn work(l1: &L1Client, shared: &Shared, schedule: BlobSchedule) {
    loop {
        let (numbers, finalized, refresh) = {
            let mut state = shared.state.lock().expect("prefetch state");
            loop {
                if state.stopped {
                    return;
                }
                let refresh_due =
                    state.finalized_at.is_none_or(|at| at.elapsed() >= FINALIZED_POLL);
                let high = (state.next + AHEAD).min(state.finalized.max(state.head));
                // Which blocks are finalized must be known before any is read.
                if !state.finalized_known {
                    if state.finalized_at.is_none() && state.next > 0 {
                        state.finalized_at = Some(Instant::now());
                        break (Vec::new(), BlockNumHash::default(), true);
                    }
                    state = shared.wake.wait_timeout(state, FINALIZED_POLL).expect("prefetch state").0;
                    continue;
                }
                let numbers: Vec<u64> = (state.next.max(1)..=high)
                    .filter(|number| !state.blocks.contains_key(number) && !state.claimed.contains(number))
                    .take(BATCH as usize)
                    .collect();
                if !numbers.is_empty() {
                    #[cfg(test)]
                    numbers.iter().for_each(|number| crate::derive::trace("prefetch.claim", *number));
                    state.claimed.extend(&numbers);
                    break (numbers, state.finalized_label(), false);
                }
                // The window is full, or waits on finalization: read the finalized block again
                // when it is due (one thread at a time), else wait for the pipeline to advance.
                if state.next > 0 && state.next + AHEAD > state.finalized.max(state.head) && refresh_due {
                    state.finalized_at = Some(Instant::now());
                    break (Vec::new(), BlockNumHash::default(), true);
                }
                state = shared.wake.wait_timeout(state, FINALIZED_POLL).expect("prefetch state").0;
            }
        };
        if refresh {
            let finalized = l1.block(BlockTag::Finalized, false);
            let mut state = shared.state.lock().expect("prefetch state");
            if let Ok(Some(block)) = finalized {
                state.apply_finalized(BlockNumHash { number: block.header.number, hash: block.hash });
            }
            state.finalized_known = true;
            drop(state);
            shared.wake.notify_all();
            continue;
        }
        let fetched = fetch(l1, &numbers, finalized, schedule);
        let mut state = shared.state.lock().expect("prefetch state");
        shared.wake.notify_all();
        for number in &numbers {
            state.claimed.remove(number);
        }
        match fetched {
            Ok(mut blocks) => {
                // A label read since the claim may contradict this read as well.
                let label = state.finalized_label();
                if !consistent(&blocks, label) {
                    blocks.iter_mut().for_each(|block| block.finalized = false);
                }
                let low = state.next.saturating_sub(BEHIND);
                let high = state.next + AHEAD;
                for block in blocks {
                    let number = block.info.number;
                    if number >= low && number <= high {
                        state.by_hash.insert(block.info.hash, number);
                        state.blocks.insert(number, Arc::new(block));
                    }
                }
            }
            Err(_) => {
                drop(state);
                thread::sleep(RETRY_DELAY);
            }
        }
    }
}

/// Whether a read agrees with the finalized label: it holds no other block at its number.
fn consistent(blocks: &[Prefetched], label: BlockNumHash) -> bool {
    blocks.iter().all(|block| block.info.number != label.number || block.info.hash == label.hash)
}

/// Reads blocks `numbers` with their receipts in one batch, then their inbox blobs. They count
/// as finalized at or below `finalized`, the label when they were claimed, unless the read holds
/// another block at the label's number.
fn fetch(
    l1: &L1Client,
    numbers: &[u64],
    finalized: BlockNumHash,
    schedule: BlobSchedule,
) -> Result<Vec<Prefetched>, String> {
    let mut calls = Vec::with_capacity(numbers.len() * 2);
    for number in numbers {
        let tag = format!("{number:#x}");
        calls.push(("eth_getBlockByNumber", json!([tag, true])));
        calls.push(("eth_getBlockReceipts", json!([tag])));
    }
    let results = l1.batch(&calls).map_err(|error| error.to_string())?;
    let mut blocks = Vec::with_capacity(numbers.len());
    for (pair, number) in results.chunks(2).zip(numbers) {
        let block = pair[0].as_ref().map_err(ToString::to_string)?;
        let receipts = pair[1].as_ref().map_err(ToString::to_string)?;
        let block = parse_block(block)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("no block {number}"))?;
        let (receipts_block, receipts) = parse_receipts(receipts, block.hash)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("no receipts of block {number}"))?;
        // Receipts read by number in the same batch must belong to the block read: a block
        // without transactions has no receipt to say so.
        if receipts_block.is_some_and(|hash| hash != block.hash) || receipts.len() != block.transactions.len() {
            return Err(format!("receipts of block {number} are of another block"));
        }
        let info = block.info();
        assert_eq!(info.number, *number);
        #[cfg(test)]
        crate::derive::trace("prefetch.read", info.number);
        let blobs = inbox_blobs(l1, &info, &block.transactions, schedule);
        #[cfg(test)]
        if !blobs.is_empty() {
            crate::derive::trace("prefetch.blobs", info.number);
        }
        blocks.push(Prefetched {
            info,
            finalized: *number <= finalized.number,
            header: block.header,
            transactions: Some(block.transactions),
            receipts,
            blobs,
        });
    }
    if !consistent(&blocks, finalized) {
        blocks.iter_mut().for_each(|block| block.finalized = false);
    }
    Ok(blocks)
}

/// The blobs of the block's blob transactions to the batch inbox (whoever sent them; the
/// pipeline picks the batcher's), or none when the beacon does not give them all.
fn inbox_blobs(
    l1: &L1Client,
    info: &BlockInfo,
    transactions: &[TxEnvelope],
    schedule: BlobSchedule,
) -> HashMap<B256, Box<Blob>> {
    let mut hashes: Vec<B256> = Vec::new();
    for tx in transactions {
        if Transaction::to(tx) == Some(schedule.batch_inbox) {
            hashes.extend_from_slice(tx.blob_versioned_hashes().unwrap_or_default());
        }
    }
    if hashes.is_empty() || schedule.seconds_per_slot == 0 || info.timestamp < schedule.genesis_time {
        return HashMap::new();
    }
    let slot = (info.timestamp - schedule.genesis_time) / schedule.seconds_per_slot;
    match l1.beacon().blobs(slot, &hashes) {
        Ok(blobs) => hashes.into_iter().zip(blobs).collect(),
        Err(_) => HashMap::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::atomic::{AtomicU64, Ordering},
    };

    use serde_json::Value;

    use super::*;
    use serde_json::json;

    /// The header at `number` of a chain of empty blocks.
    pub(crate) fn header(number: u64) -> Header {
        header_on(number, NO_FORK)
    }

    /// No fork: [`header_on`] gives [`header`]'s chain.
    pub(crate) const NO_FORK: u64 = u64::MAX;

    /// The header at `number` of the chain that branches off [`header`]'s at block `fork`: its
    /// blocks from `fork` on carry one byte of extra data.
    pub(crate) fn header_on(number: u64, fork: u64) -> Header {
        let mut chain = Header { timestamp: 1_000, ..Default::default() };
        for n in 1..=number {
            let extra_data = if n >= fork { vec![1].into() } else { Default::default() };
            chain = Header {
                parent_hash: chain.hash_slow(),
                number: n,
                timestamp: 1_000 + n * 12,
                extra_data,
                ..Default::default()
            };
        }
        chain
    }

    fn header_hash(number: u64) -> B256 {
        header(number).hash_slow()
    }

    /// What a test L1 node serves: blocks by number from the chain branching at `fork`, and the
    /// finalized label at `finalized` on the chain branching at `finalized_fork`. Tests change
    /// them to reorg the node.
    #[derive(Debug)]
    pub(crate) struct TestL1 {
        pub(crate) fork: AtomicU64,
        pub(crate) finalized: AtomicU64,
        pub(crate) finalized_fork: AtomicU64,
        /// JSON-RPC calls answered.
        pub(crate) calls: AtomicU64,
    }

    impl TestL1 {
        pub(crate) fn new(fork: u64, finalized: u64, finalized_fork: u64) -> Arc<Self> {
            Arc::new(Self {
                fork: AtomicU64::new(fork),
                finalized: AtomicU64::new(finalized),
                finalized_fork: AtomicU64::new(finalized_fork),
                calls: AtomicU64::new(0),
            })
        }
    }

    /// The JSON of the block at `number` of the chain branching at `fork`.
    fn block_json(number: u64, fork: u64) -> Value {
        let chain = header_on(number, fork);
        let block = alloy_rpc_types_eth::Block::<TxEnvelope>::from_consensus(
            alloy_consensus::Block { header: chain, body: Default::default() },
            None,
        );
        serde_json::to_value(block).unwrap()
    }

    /// An L1 node whose finalized block is 5, answering blocks by number and empty receipts.
    pub(crate) fn serve_l1() -> String {
        serve_test_l1(TestL1::new(NO_FORK, 5, NO_FORK))
    }

    /// An L1 node serving `l1`'s chain and finalized label, with empty receipts.
    pub(crate) fn serve_test_l1(l1: Arc<TestL1>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let l1 = Arc::clone(&l1);
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    loop {
                        let (mut line, mut length) = (String::new(), 0);
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if let Some(value) = line.strip_prefix("Content-Length: ") {
                                length = value.trim().parse().unwrap();
                            }
                            if line == "\r\n" {
                                break;
                            }
                        }
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).unwrap();
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        let answer = |call: &Value| {
                            l1.calls.fetch_add(1, Ordering::SeqCst);
                            let result = match (call["method"].as_str().unwrap(), call["params"][0].as_str().unwrap()) {
                                ("eth_getBlockByNumber", "finalized") => block_json(
                                    l1.finalized.load(Ordering::SeqCst),
                                    l1.finalized_fork.load(Ordering::SeqCst),
                                ),
                                ("eth_getBlockByNumber", number) => block_json(
                                    u64::from_str_radix(number.trim_start_matches("0x"), 16).unwrap(),
                                    l1.fork.load(Ordering::SeqCst),
                                ),
                                ("eth_getBlockReceipts", _) => json!([]),
                                _ => Value::Null,
                            };
                            json!({ "jsonrpc": "2.0", "id": call["id"], "result": result })
                        };
                        let reply = match &request {
                            Value::Array(calls) => Value::Array(calls.iter().map(answer).collect()),
                            call => answer(call),
                        };
                        let reply = reply.to_string();
                        write!(writer, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).unwrap();
                    }
                });
            }
        });
        url
    }

    /// Blocks past finalized are read up to the L1 head but served by hash only: by number, the
    /// canonical block could still change.
    #[test]
    fn serves_unfinalized_blocks_by_hash_only() {
        let l1 = L1Client::new(&serve_l1(), "http://127.0.0.1:1").unwrap();
        let schedule = BlobSchedule { genesis_time: 0, seconds_per_slot: 12, batch_inbox: Address::ZERO };
        let prefetcher = Prefetcher::start(l1, schedule);
        prefetcher.advance(3);
        prefetcher.set_head(8);
        let deadline = Instant::now() + Duration::from_secs(10);
        while prefetcher.by_hash(&header_hash(8)).is_none() {
            assert!(Instant::now() < deadline, "block 8 never read");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(prefetcher.by_number(5).map(|block| block.info.hash), Some(header_hash(5)));
        assert!(prefetcher.by_number(6).is_none(), "block 6 is not finalized");
        assert_eq!(prefetcher.by_hash(&header_hash(6)).map(|block| block.info.number), Some(6));
        assert!(prefetcher.by_number(9).is_none() && prefetcher.by_hash(&header_hash(9)).is_none(), "past the head");
    }

    /// A finalized label that disagrees with the block held at its number drops the finalized
    /// blocks at or below it, which came from the by-number view the label contradicts.
    #[test]
    fn a_contradicting_finalized_label_drops_the_finalized_blocks_below_it() {
        let held = |number: u64, fork: u64, finalized: bool| {
            let header = header_on(number, fork);
            let info = BlockInfo::new(header.hash_slow(), number, header.parent_hash, header.timestamp);
            Prefetched { info, finalized, header, transactions: None, receipts: Vec::new(), blobs: HashMap::new() }
        };
        let mut state = State::default();
        for block in [held(26, NO_FORK, true), held(27, 27, true), held(28, 27, true), held(29, 27, false)] {
            state.by_hash.insert(block.info.hash, block.info.number);
            state.blocks.insert(block.info.number, Arc::new(block));
        }
        state.apply_finalized(BlockNumHash { number: 28, hash: header_hash(28) });
        assert_eq!(state.blocks.keys().copied().collect::<Vec<_>>(), vec![29]);
        assert_eq!(state.by_hash.len(), 1);
        assert_eq!(state.finalized_label(), BlockNumHash { number: 28, hash: header_hash(28) });
        // A label that agrees keeps what is held.
        let mut state = State::default();
        let block = held(28, NO_FORK, true);
        state.blocks.insert(28, Arc::new(block));
        state.apply_finalized(BlockNumHash { number: 28, hash: header_hash(28) });
        assert!(state.blocks.contains_key(&28));
    }
}
