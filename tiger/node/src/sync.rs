//! Execution-layer sync: when the consensus node names a block tiger does not have (a
//! forkchoice head or a payload's parent), tiger downloads the missing blocks from peers and
//! imports them, as base-reth's engine tree does. Gaps above [`BACKFILL_THRESHOLD`] are fetched
//! forward by number in batches (base-reth's backfill); the last stretch, and any reorg below the
//! local head, is fetched backward by hash from the target. Payloads the consensus node sent that
//! could not be imported yet (`EngineState::pending`) are imported from there, without a
//! download.

use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use alloy_primitives::{B256, Bytes};
use base_tiger_net::{
    BlockBody, BlockId, BlockSource, ChainHead, Downloader, HeadersRequest, Network, SealedHeader,
};

#[cfg(feature = "tp2p")]
use crate::Fetcher;
use crate::{Node, engine::Imported};

/// Where sync downloads blocks from: devp2p, or with feature `tp2p` devp2p or tiger peers.
#[cfg(not(feature = "tp2p"))]
type Fetcher = Downloader;

/// Gaps longer than this are backfilled forward by number (base-reth's
/// `MIN_BLOCKS_FOR_PIPELINE_RUN`).
pub const BACKFILL_THRESHOLD: u64 = 32;
/// Headers per forward batch, each imported before the next is fetched.
const BATCH: u64 = 1024;
/// Most headers fetched backward from one target before giving up on linking it.
const MAX_BACKWARD: u64 = 4 * BATCH;
/// Longest wait for one block's execution witness from the upstream.
const WITNESS_TIMEOUT: Duration = Duration::from_secs(120);
/// Blocks below the forkchoice head under which a catch-up commits a block of another branch as
/// it imports it (see [`Node::advance_canonical`]).
const REORG_COMMIT_GAP: u64 = 64;
/// Blocks ahead of the import whose witnesses may be fetched and held (within the fetch
/// window's in-flight limit); under the fetched witnesses kept ([`crate::Witnesses`]).
const WITNESS_LOOKAHEAD: usize = 256;
/// Waits for one block's witness before its import fails (and with it the sync round).
const WITNESS_WAITS: usize = 3;
/// How often sync logs where its import time went ([`SyncStats`]).
const STATS_INTERVAL: Duration = Duration::from_secs(30);
/// The default most downloaded blocks a stateless node imports before it commits them, in one
/// durable commit (see [`CommitBatch`], `--stateless.commit-blocks`).
pub const STATELESS_COMMIT_BLOCKS: u64 = 32;
/// The most `--stateless.commit-blocks` takes: each block in a batch holds its witness in memory.
pub const MAX_STATELESS_COMMIT_BLOCKS: u64 = 256;

/// Downloaded blocks extending a stateless datadir's tip, imported but not committed yet. A
/// stateless datadir commits a block only with its state (no persistence thread keeps it in
/// memory), and each commit syncs the database and the static files, which held eagle's
/// catch-up near 2.4 blocks/s; batching them commits up to [`Node::stateless_commit_blocks`] in one
/// transaction, as base-reth persists in batches. Blocks import from their witnesses meanwhile,
/// which need no stored parent state; a crash loses only the uncommitted blocks, which sync
/// fetches again from the tip the datadir reopens at.
#[derive(Debug, Default)]
struct CommitBatch {
    /// The newest block imported and not committed.
    last: Option<B256>,
    /// How many blocks are not committed.
    blocks: u64,
}

/// Where a sync's import time went since the last summary line: the waits for witnesses, body
/// downloads and block validation, logged every [`STATS_INTERVAL`] while blocks import.
#[derive(Debug)]
struct SyncStats {
    since: Option<Instant>,
    imported: u64,
    witness_waits_ms: Vec<u64>,
    bodies: (u64, Duration),
    validate_ms: Vec<u64>,
    commits: (u64, Duration),
    /// Of the commits' time, nanoseconds in the static files, RocksDB and MDBX commits.
    commit_phases: [u64; 3],
    /// The pages the commits' MDBX transactions dirtied, in bytes: what MDBX writes and syncs.
    commit_dirty: u64,
}

/// The current interval's [`SyncStats`] (one sync thread per node).
static SYNC_STATS: Mutex<SyncStats> =
    Mutex::new(SyncStats {
    since: None,
    imported: 0,
    witness_waits_ms: Vec::new(),
    bodies: (0, Duration::ZERO),
    validate_ms: Vec::new(),
    commits: (0, Duration::ZERO),
    commit_phases: [0; 3],
    commit_dirty: 0,
});

impl SyncStats {
    /// Updates the current interval with `update`, then logs and restarts it when it is due.
    fn record(update: impl FnOnce(&mut Self)) {
        let mut stats = SYNC_STATS.lock().expect("sync stats lock");
        let since = *stats.since.get_or_insert_with(Instant::now);
        update(&mut stats);
        if since.elapsed() >= STATS_INTERVAL {
            stats.log(since);
        }
    }

    /// Logs the current interval now, if it holds anything: at the end of a sync round, so a
    /// short round gets its own line instead of one spanning the idle time until the next.
    fn flush() {
        let mut stats = SYNC_STATS.lock().expect("sync stats lock");
        if let Some(since) = stats.since {
            stats.log(since);
        }
    }

    /// Logs the interval that started at `since` and starts the next.
    fn log(&mut self, since: Instant) {
        let quantiles = |values: &mut Vec<u64>| {
            values.sort_unstable();
            let at = |q: usize| values.get((values.len() * q / 100).min(values.len().saturating_sub(1))).copied().unwrap_or(0);
            (values.len(), at(50), at(90), values.last().copied().unwrap_or(0))
        };
        let (waits, wait_p50, wait_p90, wait_max) = quantiles(&mut self.witness_waits_ms);
        let (validated, validate_p50, validate_p90, validate_max) = quantiles(&mut self.validate_ms);
        crate::Log::line(format!(
            "tiger: sync {:.0}s: imported {} blocks, witness waits {waits} p50 {wait_p50}ms p90 {wait_p90}ms max {wait_max}ms, bodies {} blocks in {}ms, validated {validated} p50 {validate_p50}ms p90 {validate_p90}ms max {validate_max}ms, commits {} in {}ms (static files {}ms, rocksdb {}ms, mdbx {}ms, mdbx dirty {}MB)",
            since.elapsed().as_secs_f64(),
            self.imported,
            self.bodies.0,
            self.bodies.1.as_millis(),
            self.commits.0,
            self.commits.1.as_millis(),
            self.commit_phases[0] / 1_000_000,
            self.commit_phases[1] / 1_000_000,
            self.commit_phases[2] / 1_000_000,
            self.commit_dirty >> 20,
        ));
        *self = Self {
            since: None,
            imported: 0,
            witness_waits_ms: Vec::new(),
            bodies: (0, Duration::ZERO),
            validate_ms: Vec::new(),
            commits: (0, Duration::ZERO),
            commit_phases: [0; 3],
            commit_dirty: 0,
        };
    }
}

/// The node's network and sync requests.
#[derive(Debug)]
pub struct Sync {
    /// The running devp2p network, unless the node syncs over tp2p only.
    pub network: Option<Network>,
    targets: Mutex<mpsc::Sender<B256>>,
}

impl Node {
    /// Starts the network and the sync thread.
    pub fn start_sync(
        self: &Arc<Self>,
        config: base_tiger_net::NetworkConfig,
    ) -> Result<(), String> {
        let source: Arc<dyn BlockSource> = Arc::clone(self) as Arc<dyn BlockSource>;
        let network = Network::start(config, source).map_err(|error| format!("starting the network: {error}"))?;
        eprintln!("tiger: node id {}", alloy_primitives::hex::encode(network.local_id()));
        let downloader = Downloader::new(network.clone(), base_tiger_net::DownloadConfig::default());
        #[cfg(feature = "tp2p")]
        let downloader = Fetcher::Devp2p(downloader);
        self.start_sync_with(Some(network), downloader)
    }

    /// Starts the sync thread downloading through `downloader`.
    pub fn start_sync_with(self: &Arc<Self>, network: Option<Network>, downloader: Fetcher) -> Result<(), String> {
        let (sender, receiver) = mpsc::channel();
        let sync = Sync { network, targets: Mutex::new(sender) };
        assert!(self.sync.set(sync).is_ok(), "sync starts once");
        let node = Arc::clone(self);
        thread::Builder::new()
            .name("sync".into())
            .spawn(Node::essential("sync", move || node.sync_loop(&downloader, &receiver)))
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Asks the sync thread to fetch `target` and its missing ancestors (no-op without a network).
    pub fn request_sync(&self, target: B256) {
        if let Some(sync) = self.sync.get() {
            let _ = sync.targets.lock().expect("sync lock").send(target);
        }
    }

    fn sync_loop(&self, downloader: &Fetcher, targets: &mpsc::Receiver<B256>) {
        while let Ok(mut target) = targets.recv() {
            // Only the newest request matters.
            while let Ok(newer) = targets.try_recv() {
                target = newer;
            }
            if self.chain.read().expect("chain lock").block(&target).is_some() {
                continue;
            }
            match self.sync_to(downloader, target) {
                Ok(imported) => {
                    SyncStats::flush();
                    eprintln!("tiger: synced {imported} blocks to {target}");
                }
                Err(error) => {
                    eprintln!("tiger: sync to {target}: {error}");
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
    }

    /// Downloads and imports the blocks up to `target`. Returns how many were imported.
    fn sync_to(&self, downloader: &Fetcher, target: B256) -> Result<u64, String> {
        let error = |error: base_tiger_net::DownloadError| error.to_string();
        if let Some(imported) = self.import_pending(target)? {
            return Ok(imported);
        }
        eprintln!("tiger: syncing to {target}");
        let top = downloader.headers_back(target, u64::MAX, 1).map_err(error)?.remove(0);
        eprintln!("tiger: sync target is block {}", top.number());
        let mut imported = 0;
        // Forward backfill while the gap is long: by number, linked to the last block imported
        // (imported blocks become canonical only with the next forkchoice update).
        let head = self.chain.read().expect("chain lock").head();
        let (mut number, mut hash) = (head.number(), head.hash);
        while top.number() > number + BACKFILL_THRESHOLD {
            let count = BATCH.min(top.number() - number - 1);
            let headers = downloader
                .headers(HeadersRequest {
                    start: BlockId::Number(number + 1),
                    limit: count,
                    skip: 0,
                    reverse: false,
                })
                .map_err(error)?;
            if headers.first().is_none_or(|first| first.header.parent_hash != hash) {
                // Peers are on another branch below our head: fetch backward instead.
                break;
            }
            let linked = headers.windows(2).all(|pair| pair[1].header.parent_hash == pair[0].hash);
            if !linked {
                return Err("peer headers do not link".into());
            }
            eprintln!("tiger: backfilling blocks {}..={}", number + 1, number + headers.len() as u64);
            imported += self.import_downloaded(downloader, &headers)?;
            let last = headers.last().expect("checked non-empty");
            (number, hash) = (last.number(), last.hash);
        }
        // The last stretch (and reorgs): backward by hash from the target to a stored block.
        let mut headers: Vec<SealedHeader> = Vec::new();
        let mut from = target;
        let floor = self.chain.read().expect("chain lock").first();
        loop {
            let known = |hash: &B256| self.chain.read().expect("chain lock").block(hash).is_some();
            let top_number = headers.last().map_or(top.number(), |lowest| lowest.number() - 1);
            if top_number < floor {
                return Err(format!("{target} does not descend from the first stored block {floor}"));
            }
            let stop_at = top_number.saturating_sub(BATCH - 1).max(floor);
            let batch = downloader.headers_back(from, stop_at, BATCH).map_err(error)?;
            let mut done = false;
            for header in batch {
                if known(&header.hash) {
                    done = true;
                    break;
                }
                let parent = header.header.parent_hash;
                headers.push(header);
                if known(&parent) {
                    done = true;
                    break;
                }
            }
            if done {
                break;
            }
            if headers.len() as u64 >= MAX_BACKWARD {
                return Err(format!("no stored ancestor within {MAX_BACKWARD} blocks of {target}"));
            }
            from = headers.last().ok_or("peers returned no headers")?.header.parent_hash;
        }
        headers.reverse();
        imported += self.import_downloaded(downloader, &headers)?;
        Ok(imported)
    }

    /// Imports the buffered payloads from `target` down to a stored block, when they reach one.
    /// Returns how many were imported, or `None` when they do not link to a stored block.
    fn import_pending(&self, target: B256) -> Result<Option<u64>, String> {
        let mut blocks = Vec::new();
        {
            let engine = self.engine.lock().expect("engine lock");
            let chain = self.chain.read().expect("chain lock");
            let mut at = target;
            while chain.block(&at).is_none() {
                let Some((header, transactions)) = engine.pending.get(&at) else { return Ok(None) };
                blocks.push((header.clone(), at, transactions.clone()));
                at = header.parent_hash;
            }
        }
        blocks.reverse();
        for (header, hash, _) in &blocks {
            self.prewarm(header, *hash);
        }
        let mut imported = 0;
        let mut pipelined = self.upstream_witnesses();
        for (index, (header, hash, transactions)) in blocks.iter().enumerate() {
            if pipelined {
                self.prefetch_witnesses(blocks[index..].iter().map(|(header, hash, _)| (*hash, header.number)));
            }
            imported += self.import_one(header.clone(), *hash, transactions, &mut pipelined)?;
            self.advance_canonical(*hash)?;
            self.persistence_backpressure();
        }
        Ok(Some(imported))
    }

    /// Makes imported block `hash` canonical when it is an ancestor of the latest forkchoice
    /// head, so a long catch-up commits as it goes, as base-reth's backfill does, instead of
    /// holding every block in memory until the head is reached. On a stateless node this also
    /// keeps the stored tip at the next block's parent, where its proofs are fetched.
    fn advance_canonical(&self, hash: B256) -> Result<(), String> {
        let engine = self.engine.lock().expect("engine lock");
        let Some(head) = engine.forkchoice_head else { return Ok(()) };
        let mut chain = self.chain.write().expect("chain lock");
        let Some(block) = chain.block(&hash) else { return Ok(()) };
        // Walk back from the forkchoice head, through buffered payloads and stored blocks.
        let mut at = head;
        let mut head_number = None;
        loop {
            let (number, parent) = match engine.pending.get(&at) {
                Some((header, _)) => (header.number, header.parent_hash),
                None => match chain.block(&at) {
                    Some(stored) => (stored.number(), stored.header.parent_hash),
                    // A gap: the head is a gossiped block far ahead of the blocks being
                    // backfilled. A block extending the canonical tip is committed (as base-reth's
                    // backfill does); a forkchoice to another branch later unwinds it.
                    None => {
                        if block.header.parent_hash == chain.head().hash {
                            chain.set_canonical(hash)?;
                        }
                        return Ok(());
                    }
                },
            };
            let head_number = *head_number.get_or_insert(number);
            if number <= block.number() {
                // A block on another branch than the canonical tip is committed (unwinding the
                // tip) only far below the head: a short reorg waits for the forkchoice update to
                // its head, as base-reth's keeps the old chain canonical until the new one is
                // in, so readers never see the canonical chain cut short mid-reorg.
                // A block extending the canonical tip above a canonical forkchoice head is
                // committed too: the consensus node's head can trail blocks a backfill committed,
                // and leaving one such block out makes every later block's parent non-canonical.
                let extends = block.header.parent_hash == chain.head().hash;
                let above_head = head_number < block.number() && chain.is_canonical(&head);
                if (at == hash || above_head) && extends
                    || at == hash && (hash == head || head_number - block.number() > REORG_COMMIT_GAP)
                {
                    chain.set_canonical(hash)?;
                }
                return Ok(());
            }
            at = parent;
        }
    }

    /// Makes downloaded block `hash` canonical when it extends the canonical tip, as base-reth's
    /// backfill commits what it downloads toward its target: the next block then validates on
    /// the head's own state (execution cache, prepared root) instead of on a growing chain of
    /// side-branch overlays, whatever forkchoice head the consensus node last named (a block
    /// below, which leaves the head behind, or one far ahead). Anything else (a reorg below the
    /// head) waits for [`Self::advance_canonical`]'s forkchoice walk.
    fn commit_downloaded(&self, hash: B256) -> Result<(), String> {
        let mut chain = self.chain.write().expect("chain lock");
        let extends = chain.block(&hash).is_some_and(|block| block.header.parent_hash == chain.head().hash);
        if extends {
            return chain.set_canonical(hash);
        }
        drop(chain);
        self.advance_canonical(hash)
    }

    /// Wants the witnesses of the next of `blocks` (in import order), when blocks import from the
    /// upstream's witnesses or once a stretch's import has needed one: the fetch workers keep
    /// [`crate::Witnesses::window`] of them in flight while the blocks before them import, and
    /// while the import commits, instead of one at a time as each import asks.
    fn prefetch_witnesses(&self, blocks: impl Iterator<Item = (B256, u64)>) {
        let Some(witnesses) = &self.witnesses else { return };
        // Up to the window's fetches in flight, however many ahead are held: in-order import
        // waits on the slowest, and the rest must keep the upstream busy meanwhile.
        witnesses.want(blocks.take(WITNESS_LOOKAHEAD));
    }

    /// Imports one block whose parent is stored, waiting (without holding the Engine API lock)
    /// for its execution witness when it needs one, which sets `awaited`. Returns 1 when it was
    /// imported now.
    fn import_one(
        &self,
        header: alloy_consensus::Header,
        hash: B256,
        transactions: &[Bytes],
        awaited: &mut bool,
    ) -> Result<u64, String> {
        let number = header.number;
        let mut waits = 0;
        // A stretch importing from the upstream's witnesses waits for each one: falling back to
        // proofs after `validate_block`'s short wait (meant for a tip payload) only adds proof
        // load on an upstream whose historical witnesses take seconds (eagle's mainnet catch-up:
        // 1,549 eth_getProof among 2,285 witnesses).
        if let Some(witnesses) = self.witnesses.as_ref().filter(|_| self.upstream_witnesses()) {
            witnesses.wait(hash, number, WITNESS_TIMEOUT);
        }
        loop {
            // Validation runs without the Engine API lock, so newPayload and forkchoiceUpdated
            // calls are answered (and buffered) while a long stretch imports.
            let checked = Self::check_known_invalid(
                &mut self.engine.lock().expect("engine lock"),
                &header,
                hash,
            );
            let outcome = match checked {
                Some(outcome) => outcome,
                None => match {
                    let started = Instant::now();
                    let validated = self.validate_block(&header, hash, transactions).map_err(|error| error.message)?;
                    SyncStats::record(|stats| stats.validate_ms.push(started.elapsed().as_millis() as u64));
                    validated
                } {
                    Ok(validated) => {
                        let mut engine = self.engine.lock().expect("engine lock");
                        self.store_validated(&mut engine, header.clone(), hash, validated)
                            .map_err(|error| error.message)?
                    }
                    Err(outcome) => outcome,
                },
            };
            if !matches!(outcome, Imported::AwaitingWitness) {
                self.engine.lock().expect("engine lock").pending.remove(&hash);
            }
            match outcome {
                Imported::Valid => {
                    SyncStats::record(|stats| stats.imported += 1);
                    return Ok(1);
                }
                Imported::Known => return Ok(0),
                Imported::AwaitingWitness => {
                    *awaited = true;
                    let witnesses = self.witnesses.as_ref().expect("only a stateless node awaits witnesses");
                    waits += 1;
                    let started = Instant::now();
                    let arrived = witnesses.wait(hash, number, WITNESS_TIMEOUT);
                    SyncStats::record(|stats| stats.witness_waits_ms.push(started.elapsed().as_millis() as u64));
                    if !arrived && waits >= WITNESS_WAITS {
                        return Err(format!("no execution witness of block {number} {hash} from the upstream"));
                    }
                }
                Imported::MissingParent => return Err(format!("block {hash} has no parent")),
                Imported::Invalid { error, .. } => {
                    return Err(format!("block {number} {hash} is invalid: {error}"));
                }
            }
        }
    }

    /// Downloads the bodies of `headers` (ascending, linked) and imports the blocks in order.
    fn import_downloaded(
        &self,
        downloader: &Fetcher,
        headers: &[SealedHeader],
    ) -> Result<u64, String> {
        let started = Instant::now();
        let bodies = downloader.bodies(headers, &mut |_| {}).map_err(|error| error.to_string())?;
        SyncStats::record(|stats| stats.bodies = (stats.bodies.0 + headers.len() as u64, stats.bodies.1 + started.elapsed()));
        for header in headers {
            self.prewarm(&header.header, header.hash);
        }
        let mut imported = 0;
        let mut pipelined = self.upstream_witnesses();
        // Only blocks importing from the upstream's witnesses batch: one that falls back to
        // proofs needs its parent stored as the tip, where the proofs are fetched.
        let batching = self.upstream_witnesses() && self.chain.read().expect("chain lock").db.is_partial();
        let mut batch = CommitBatch::default();
        for (index, (header, body)) in headers.iter().zip(bodies).enumerate() {
            if pipelined {
                self.prefetch_witnesses(headers[index..].iter().map(|header| (header.hash, header.header.number)));
            }
            // Each block waits for its witness here (recorded), then imports from it; one that
            // does not arrive commits the batch first, for its proofs at the stored tip.
            if let Some(witnesses) = self.witnesses.as_ref().filter(|_| self.upstream_witnesses()) {
                let started = Instant::now();
                let arrived = witnesses.wait(header.hash, header.header.number, WITNESS_TIMEOUT);
                SyncStats::record(|stats| stats.witness_waits_ms.push(started.elapsed().as_millis() as u64));
                if !arrived {
                    self.commit_batch(&mut batch)?;
                }
            }
            imported += self.import_one(header.header.clone(), header.hash, &body.transactions, &mut pipelined)?;
            let tip = batch.last.unwrap_or_else(|| self.chain.read().expect("chain lock").head().hash);
            if batching && header.header.parent_hash == tip {
                batch.last = Some(header.hash);
                batch.blocks += 1;
                if batch.blocks >= self.stateless_commit_blocks {
                    self.commit_batch(&mut batch)?;
                }
            } else {
                self.commit_batch(&mut batch)?;
                let started = Instant::now();
                self.commit_downloaded(header.hash)?;
                SyncStats::record(|stats| stats.commits = (stats.commits.0 + 1, stats.commits.1 + started.elapsed()));
            }
            self.persistence_backpressure();
        }
        self.commit_batch(&mut batch)?;
        Ok(imported)
    }

    /// Commits the blocks of `batch` in one transaction, its newest the canonical head.
    fn commit_batch(&self, batch: &mut CommitBatch) -> Result<(), String> {
        let Some(last) = batch.last.take() else { return Ok(()) };
        let started = Instant::now();
        let mut chain = self.chain.write().expect("chain lock");
        let before = (chain.db.datadir.commit_nanos(), chain.db.datadir.commit_dirty_bytes());
        chain.set_canonical(last)?;
        let after = (chain.db.datadir.commit_nanos(), chain.db.datadir.commit_dirty_bytes());
        drop(chain);
        let blocks = std::mem::take(&mut batch.blocks);
        SyncStats::record(|stats| {
            stats.commits = (stats.commits.0 + blocks, stats.commits.1 + started.elapsed());
            for (total, (after, before)) in stats.commit_phases.iter_mut().zip(after.0.iter().zip(before.0)) {
                *total += after - before;
            }
            stats.commit_dirty += after.1 - before.1;
        });
        Ok(())
    }
}

impl BlockSource for Node {
    fn chain_head(&self) -> ChainHead {
        let chain = self.chain.read().expect("chain lock");
        let head = chain.head();
        ChainHead {
            number: head.number(),
            hash: head.hash,
            timestamp: head.header.timestamp,
            earliest: chain.earliest(),
        }
    }

    fn header_by_hash(&self, hash: B256) -> Option<alloy_consensus::Header> {
        self.chain.read().expect("chain lock").header(&hash)
    }

    fn header_by_number(&self, number: u64) -> Option<alloy_consensus::Header> {
        self.chain.read().expect("chain lock").canonical_header(number)
    }

    fn body_by_hash(&self, hash: B256) -> Option<BlockBody> {
        use alloy_eips::eip2718::Encodable2718;
        let block = self.chain.read().expect("chain lock").block(&hash)?;
        Some(BlockBody {
            transactions: block.transactions.iter().map(|tx| Bytes::from(tx.encoded_2718())).collect(),
            ommers: Vec::new(),
            withdrawals: block.header.withdrawals_root.map(|_| Vec::new()),
        })
    }

    fn receipts_by_hash(&self, hash: B256) -> Option<Vec<Bytes>> {
        use alloy_eips::eip2718::Encodable2718;
        let block = self.chain.read().expect("chain lock").block(&hash)?;
        Some(block.receipts.iter().map(|receipt| Bytes::from(receipt.encoded_2718())).collect())
    }
}
