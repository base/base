//! Reads L1 ahead of the derivation pipeline during historical sync: blocks with their
//! transactions, receipts, and the blobs sent to the batch inbox, fetched on background threads
//! in batched JSON-RPC calls.
//!
//! Only finalized blocks are read ahead, and a block read by number is kept by its computed hash,
//! so what the providers serve from here is exactly what the RPC would answer for the same
//! question: finalized blocks cannot reorg, and a hash names one block. Memory is bounded by a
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
use alloy_eips::eip4844::Blob;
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
    finalized_at: Option<Instant>,
    blocks: BTreeMap<u64, Arc<Prefetched>>,
    by_hash: HashMap<B256, u64>,
    claimed: BTreeSet<u64>,
    stopped: bool,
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
            let (info, header, receipts) = match Arc::try_unwrap(block) {
                Ok(block) => (block.info, block.header, block.receipts),
                Err(block) => (block.info, block.header.clone(), block.receipts.clone()),
            };
            let stripped = Prefetched { info, header, transactions: None, receipts, blobs: HashMap::new() };
            state.blocks.insert(number, Arc::new(stripped));
        }
        drop(state);
        self.shared.wake.notify_all();
    }

    /// The finalized block at `number`, if it was read ahead.
    pub fn by_number(&self, number: u64) -> Option<Arc<Prefetched>> {
        self.shared.state.lock().expect("prefetch state").blocks.get(&number).cloned()
    }

    /// The block with hash `hash`, if it was read ahead.
    pub fn by_hash(&self, hash: &B256) -> Option<Arc<Prefetched>> {
        let state = self.shared.state.lock().expect("prefetch state");
        state.by_hash.get(hash).and_then(|number| state.blocks.get(number)).cloned()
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
        let (numbers, refresh) = {
            let mut state = shared.state.lock().expect("prefetch state");
            loop {
                if state.stopped {
                    return;
                }
                let refresh_due =
                    state.finalized_at.is_none_or(|at| at.elapsed() >= FINALIZED_POLL);
                let high = (state.next + AHEAD).min(state.finalized);
                let numbers: Vec<u64> = (state.next.max(1)..=high)
                    .filter(|number| !state.blocks.contains_key(number) && !state.claimed.contains(number))
                    .take(BATCH as usize)
                    .collect();
                if !numbers.is_empty() {
                    state.claimed.extend(&numbers);
                    break (numbers, false);
                }
                // The window is full, or waits on finalization: read the finalized block again
                // when it is due (one thread at a time), else wait for the pipeline to advance.
                if state.next > 0 && state.next + AHEAD > state.finalized && refresh_due {
                    state.finalized_at = Some(Instant::now());
                    break (Vec::new(), true);
                }
                state = shared.wake.wait_timeout(state, FINALIZED_POLL).expect("prefetch state").0;
            }
        };
        if refresh {
            if let Ok(Some(block)) = l1.block(BlockTag::Finalized, false) {
                let mut state = shared.state.lock().expect("prefetch state");
                state.finalized = state.finalized.max(block.header.number);
                drop(state);
                shared.wake.notify_all();
            }
            continue;
        }
        let fetched = fetch(l1, &numbers, schedule);
        let mut state = shared.state.lock().expect("prefetch state");
        for number in &numbers {
            state.claimed.remove(number);
        }
        match fetched {
            Ok(blocks) => {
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

/// Reads blocks `numbers` with their receipts in one batch, then their inbox blobs.
fn fetch(l1: &L1Client, numbers: &[u64], schedule: BlobSchedule) -> Result<Vec<Prefetched>, String> {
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
        let blobs = inbox_blobs(l1, &info, &block.transactions, schedule);
        blocks.push(Prefetched { info, header: block.header, transactions: Some(block.transactions), receipts, blobs });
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
