//! The node's block tree, canonical chain and state.
//!
//! Everything canonical lives in the datadir (`base-tiger-store` and `base-tiger-trie`), a
//! base-reth storage v2 datadir under `--datadir`: state, and block data in reth's layout
//! (headers, transactions, senders and receipts in static files, with reth's indexes), read on
//! demand. As in base-reth's engine tree, a validated block stays in memory with its state
//! changes until it becomes canonical; making a branch canonical unwinds the datadir to the fork
//! point and commits the branch's state and blocks, with the forkchoice heads, in one write
//! transaction, so the datadir tip is always the canonical head. Side-branch state is read as a
//! datadir view at the fork point with the branch's changes on top. Blocks stay in memory while
//! they are within `MEMORY_DEPTH` of the head, so a shallow reorg back onto an unwound branch
//! needs no download; older and never-canonical blocks are not persisted, and after a restart
//! the consensus node sends them again.
//!
//! A stateless node (`Chain::open` with a [`StatelessStart`]) starts from a recent block with
//! none of its state: the datadir holds a partial state (base-tiger-trie) and blocks from the
//! start block on. A block whose execution reads state that is not local is validated over an
//! execution witness from the upstream instead, verified node by node against the parent's state
//! root, and the witness is stored with the block when it commits.

use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use alloy_consensus::{Header, TxReceipt};
use alloy_eips::eip2718::{Decodable2718, Encodable2718};
use alloy_primitives::{Address, B256, map::HashMap};
use alloy_rlp::{Decodable, RlpDecodable, RlpEncodable};
use base_common_consensus::{BaseReceipt, BaseReceiptEnvelope, BaseTxEnvelope as SignedTx};
use base_tiger_proofs::{BlockDiff, ProofsStore};
use base_tiger_store::{Fault, Segment, Table, WriteTxn};
use base_tiger_trie::{BlockChanges, HashedState, MemState, PreparedRoot, RevertFrom, StateDb, TrieError};
use serde_json::json;

use crate::{
    ExecutionWitness, Executed, Genesis, NodeState, Upstream, block_befores, block_changes, genesis::genesis_changes,
};

/// Blocks `BLOCKHASH` can reach.
pub const BLOCK_HASH_WINDOW: u64 = 256;
/// Blocks whose [`Chain::block_hashes`] are kept for sharing (a few, so sibling payloads at the
/// same height do not evict each other).
const RECENT_BLOCK_HASHES: usize = 4;
/// A block's [`Chain::block_hashes`], shared by its states.
type BlockHashes = Arc<HashMap<u64, B256>>;
/// Blocks this far below the head or deeper leave memory (base-reth's engine tree keeps a
/// similar window of executed blocks in memory).
const MEMORY_DEPTH: u64 = 64;
/// Blocks this far below the head or deeper drop their values before the block
/// ([`Chain::befores`]): a state at most this deep reverts the blocks above it with them. At
/// ~150 KB a mainnet block, ~40 MB.
const BEFORES_DEPTH: u64 = 256;
/// A full node persists canonical blocks once more than this many are in memory: the default of
/// `--engine.persistence-threshold`, as in base-reth.
pub const PERSISTENCE_THRESHOLD: u64 = 70;
/// A persistence batch leaves this many canonical blocks below the head in memory: the default
/// of `--engine.memory-block-buffer-target`, as in base-reth.
pub const MEMORY_BLOCK_BUFFER_TARGET: u64 = 5;
/// The least default of `--engine.persistence-backpressure-threshold`: base-reth defaults it to
/// the larger of this and twice `--engine.persistence-threshold`.
pub const PERSISTENCE_BACKPRESSURE_THRESHOLD: u64 = 160;
/// The `TigerForkchoice` key of the forkchoice heads.
/// Most blocks below the head whose trie-node journal a stateless node keeps, even when the
/// finalized block has not moved (the consensus node does not finalize while the node catches
/// up). Base finalizes well within this (about 2 hours of 2 s blocks); an unwind deeper than it
/// recomputes the trie instead and may fail as unknown. About 575 KB per mainnet block.
const UNWIND_JOURNAL_BLOCKS: u64 = 4096;
/// Read transactions that warm a persistence batch's pages ahead of its commit
/// ([`StateDb::prefetch`]); `TIGER_PREFETCH_THREADS` overrides it, 0 turns the prefetch off.
const PREFETCH_THREADS: usize = 8;
/// How many blocks the prefetch reads ahead of the commit: far enough to hide its reads, near
/// enough that the pages are still cached on a host short of memory.
const PREFETCH_AHEAD: usize = 256;
const FORKCHOICE_KEY: &[u8] = b"forkchoice";
/// The `TigerForkchoice` key of a stateless datadir's start block number (big-endian).
const START_KEY: &[u8] = b"stateless-start";

/// Where a stateless node starts: the upstream it reads from and the block to start at (a
/// number or a tag such as `finalized`).
#[derive(Debug, Clone, Copy)]
pub struct StatelessStart<'a> {
    /// The upstream base-reth RPC.
    pub upstream: &'a Upstream,
    /// The start block, as `debug_getRawBlock` takes it.
    pub block: &'a str,
}

/// What validating a block leaves for its commit.
#[derive(Debug)]
pub enum Validation {
    /// The trie changes of its state root, computed over the database.
    Prepared(Box<PreparedRoot>),
    /// The verified execution witness it was validated over (a partial state), stored with it.
    Witness(ExecutionWitness),
}

/// A block [`Chain::find_block`] or [`Chain::find_canonical`] found: held in memory, or
/// canonical in the datadir, where [`Self::load`] reads it. An RPC call loads it after releasing
/// the chain lock, so a slow datadir read does not hold up a block's insert behind the lock.
#[derive(Debug)]
pub enum FoundBlock {
    /// Held in memory.
    Memory(Arc<StoredBlock>),
    /// Canonical block `number`, with hash `hash`, in the datadir.
    Datadir {
        /// The datadir.
        db: Arc<StateDb>,
        /// The block number.
        number: u64,
        /// The block hash.
        hash: B256,
    },
}

impl FoundBlock {
    /// The block. Read without the chain lock, a reorg may have unwound it from the datadir
    /// meanwhile: it is then not found (`None`), or its read fails.
    pub fn load(self) -> Result<Option<Arc<StoredBlock>>, String> {
        match self {
            Self::Memory(block) => Ok(Some(block)),
            Self::Datadir { db, number, hash } => {
                Ok(Chain::load(&db, number)?.filter(|block| block.hash == hash).map(Arc::new))
            }
        }
    }
}

/// Where a state's reads start: the in-memory layer over the stored tip, or a stored block.
#[derive(Debug)]
enum StateBase {
    Mem(Arc<MemState>),
    /// An in-memory canonical block below the head: the in-memory layer with the blocks after
    /// it reverted ([`StateDb::view_mem_before`]): the validations of the blocks after it up to
    /// the layer's head, and where their keys' values at the block come from.
    MemBefore { number: u64, mem: Arc<MemState>, newer: Vec<Arc<Validation>>, from: RevertSource },
    Stored(u64),
}

/// What a [`StateBase::MemBefore`] reverts the newer blocks with (see [`RevertFrom`]).
#[derive(Debug)]
enum RevertSource {
    /// The newer blocks' values before them, newest first.
    Befores(Vec<Arc<BlockChanges>>),
    /// The validations of the in-memory blocks up to the state's block, newest first.
    Older(Vec<Arc<Validation>>),
}

/// What [`Chain::state_after`] opens, taken under the chain lock. An RPC call opens it with
/// [`Self::open`] after releasing the lock, so a slow read (a proof over many in-memory blocks)
/// does not hold up a block's insert behind the lock. The parts stay valid while the datadir
/// only gains blocks: the in-memory layer holds the latest value of everything the blocks it
/// merged change, and a view below the tip reads the changesets back to its block.
#[derive(Debug)]
pub struct StateParts {
    db: Arc<StateDb>,
    base: StateBase,
    /// Blocks on top of `base`, oldest first.
    overlays: Vec<Arc<BlockChanges>>,
    block_hashes: BlockHashes,
    cache: Option<Arc<crate::ExecCache>>,
    epoch: Arc<AtomicU64>,
    /// `epoch` when the parts were taken.
    started: u64,
}

impl StateParts {
    /// The state, outside the chain lock. `None` when the datadir changed under the parts since
    /// they were taken, by a reorg that may have unwound it or a commit past the layer's head:
    /// take them again. (A reorg bumps the epoch before it writes, so a view opened while the
    /// epoch is unchanged reads the datadir from before any unwind.)
    pub fn open(&self) -> Result<Option<NodeState<'_>>, String> {
        let state = self.open_on(&self.db)?;
        let reorged = self.epoch.load(Ordering::SeqCst) != self.started;
        // A persistence commit of blocks above the layer's head would show their later values.
        let overtaken = match &self.base {
            StateBase::Mem(mem) => state.stored_tip() > mem.head,
            StateBase::MemBefore { .. } | StateBase::Stored(_) => false,
        };
        Ok((!reorged && !overtaken).then_some(state))
    }

    /// The hashed changes of prepared blocks.
    fn hashed(validations: &[Arc<Validation>]) -> Vec<&HashedState> {
        validations
            .iter()
            .map(|validation| match &**validation {
                Validation::Prepared(prepared) => prepared.hashed(),
                Validation::Witness(_) => unreachable!("a full state's canonical blocks are prepared"),
            })
            .collect()
    }

    fn open_on<'d>(&self, db: &'d StateDb) -> Result<NodeState<'d>, String> {
        let overlays = self.overlays.iter().map(|changes| BlockChanges::clone(changes)).collect();
        let view = match &self.base {
            StateBase::Mem(mem) => db.view_mem(Arc::clone(mem), overlays),
            StateBase::MemBefore { number, mem, newer, from } => {
                let (befores, older): (Vec<&BlockChanges>, Vec<&HashedState>) = match from {
                    RevertSource::Befores(befores) => (befores.iter().map(|before| &**before).collect(), Vec::new()),
                    RevertSource::Older(older) => (Vec::new(), Self::hashed(older)),
                };
                let from = match from {
                    RevertSource::Befores(_) => RevertFrom::Befores(&befores),
                    RevertSource::Older(_) => RevertFrom::Older(&older),
                };
                let view = db.view_mem_before(Arc::clone(mem), &Self::hashed(newer), from, overlays.clone());
                // A persistence commit past the block since: the stored block reads its own state.
                match view {
                    Ok(view) if view.tip() > *number => db.view(*number, overlays),
                    view => view,
                }
            }
            StateBase::Stored(number) => db.view(*number, overlays),
        }
        .map_err(|error| error.to_string())?;
        let state = NodeState::new(view, Arc::clone(&self.block_hashes));
        Ok(match &self.cache {
            Some(cache) => state.with_cache(Arc::clone(cache)),
            None => state,
        })
    }
}

/// One block with its execution results.
#[derive(Debug, Clone)]
pub struct StoredBlock {
    /// The header.
    pub header: Header,
    /// The block hash.
    pub hash: B256,
    /// Transactions, in block order.
    pub transactions: Vec<SignedTx>,
    /// Transaction hashes, in block order.
    pub tx_hashes: Vec<B256>,
    /// Sender of each transaction.
    pub senders: Vec<Address>,
    /// Receipt of each transaction.
    pub receipts: Vec<BaseReceiptEnvelope>,
    /// The block's state changes while the block is held in memory (`None` for blocks read
    /// from the datadir, whose changes are its changesets).
    pub changes: Option<Arc<BlockChanges>>,
}

impl StoredBlock {
    fn new(
        header: Header,
        hash: B256,
        transactions: Vec<SignedTx>,
        senders: Vec<Address>,
        receipts: Vec<BaseReceiptEnvelope>,
        changes: Option<Arc<BlockChanges>>,
    ) -> Self {
        assert_eq!(transactions.len(), senders.len());
        assert_eq!(transactions.len(), receipts.len());
        let tx_hashes = transactions.iter().map(|tx| tx.trie_hash()).collect();
        Self { header, hash, transactions, tx_hashes, senders, receipts, changes }
    }

    /// The block number.
    pub const fn number(&self) -> u64 {
        self.header.number
    }

    /// Appends the block to the datadir's canonical block data.
    fn append(&self, w: &mut WriteTxn<'_>) -> Result<(), String> {
        let receipts: Vec<BaseReceipt> = self.receipts.iter().cloned().map(BaseReceipt::from).collect();
        w.append_block(&self.header, self.hash, &self.transactions, &self.senders, &receipts)
            .map_err(|error| format!("appending block {}: {error}", self.number()))
    }
}

/// The three heads the consensus node sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, RlpEncodable, RlpDecodable)]
pub struct Forkchoice {
    /// The canonical head.
    pub head: B256,
    /// The safe head.
    pub safe: B256,
    /// The finalized head.
    pub finalized: B256,
}

/// The block tree, the canonical chain, and the forkchoice heads.
#[derive(Debug)]
pub struct Chain {
    /// The chain and its genesis.
    pub genesis: Genesis,
    /// The state database, shared with the persistence thread.
    pub db: Arc<StateDb>,
    /// The proofs history (`--proofs-history`), kept in step with the datadir.
    pub proofs: Option<Arc<ProofsStore>>,
    /// Executed blocks within `MEMORY_DEPTH` of the head, canonical or not, with their changes.
    blocks: HashMap<B256, Arc<StoredBlock>>,
    /// What validating in-memory blocks left for their commit.
    validations: HashMap<B256, Arc<Validation>>,
    /// The values before each recent block of what it touched ([`crate::state::block_befores`]),
    /// within [`BEFORES_DEPTH`] of the head, for states below the head ([`Self::mem_before`]).
    befores: HashMap<B256, Arc<BlockChanges>>,
    /// The depth bound of the last [`Self::prune`], while nothing it dropped could have come
    /// back; `None` asks the next prune to walk every block.
    pruned_low: Option<u64>,
    /// The first block the datadir holds: the genesis block, or a stateless start block.
    first: u64,
    /// The first block whose body and receipts the datadir holds: `first`, or above it in a
    /// base-reth datadir with pruned bodies (reth's `earliest_history_height`). Blocks below it
    /// keep only their headers.
    earliest: u64,
    /// The first block whose post-state the datadir can rebuild: `first`, or the block base-reth's
    /// pruner removed history up to.
    earliest_state: u64,
    head: Arc<StoredBlock>,
    forkchoice: Forkchoice,
    /// The datadir tip as of the last persistence batch the chain took in (full states; a
    /// partial state commits every canonical block, so it is the head).
    disk: (u64, B256),
    /// The canonical blocks above `disk`, oldest first, not yet taken in as persisted (full
    /// states only).
    canon: Vec<Arc<StoredBlock>>,
    /// `canon` merged over the datadir tip: what reads at the head check before the datadir.
    mem: Arc<MemState>,
    /// Where the transactions of `canon` are, by hash.
    mem_txs: HashMap<B256, (u64, usize)>,
    /// Bumped by every reorg below the head, so a persistence batch prepared before one does
    /// not commit blocks that left the canonical chain.
    epoch: Arc<AtomicU64>,
    /// [`PERSISTENCE_THRESHOLD`] and [`MEMORY_BLOCK_BUFFER_TARGET`] unless set.
    persistence_threshold: u64,
    memory_block_buffer_target: u64,
    persistence_backpressure_threshold: u64,
    /// The cross-block execution cache (full states), holding the state after `cache_head`.
    exec_cache: Arc<crate::ExecCache>,
    cache_head: B256,
    exec_cache_enabled: bool,
    /// The [`Self::block_hashes`] of the last blocks states were taken at, least recent first:
    /// the states of one block (validation and its prewarm workers) share them, and a child's
    /// are derived from its parent's.
    recent_block_hashes: Mutex<Vec<(B256, BlockHashes)>>,
}

/// The in-memory layer of the canonical blocks above a committed persistence batch, built by
/// the persistence thread without the chain lock ([`Chain::blocks_above`], [`MemRebuild::build`])
/// so that [`Chain::persisted`] only swaps it in: rebuilding under the write lock stalled block
/// imports for hundreds of milliseconds after a slow batch left many blocks above it.
#[derive(Debug)]
pub struct MemRebuild {
    mem: MemState,
    txs: HashMap<B256, (u64, usize)>,
    blocks: Vec<B256>,
}

/// An in-memory layer [`Chain::persisted`] replaced, with its transaction index.
pub type Retired = (Arc<MemState>, HashMap<B256, (u64, usize)>);

impl MemRebuild {
    /// Merges `blocks` (from [`Chain::blocks_above`]) over stored block `over`.
    pub fn build(over: u64, blocks: &[(Arc<StoredBlock>, Arc<Validation>)]) -> Self {
        let mut rebuilt = Self { mem: MemState::new(over), txs: HashMap::default(), blocks: Vec::with_capacity(blocks.len()) };
        rebuilt.extend(blocks);
        rebuilt
    }

    /// Merges the blocks of `above` (from [`Chain::blocks_above`]) past those already merged,
    /// when it still starts with them. Returns whether it merged any.
    pub fn catch_up(&mut self, above: &[(Arc<StoredBlock>, Arc<Validation>)]) -> bool {
        let merged = self.blocks.len();
        let extends = above.len() > merged && above.iter().zip(&self.blocks).all(|((block, _), hash)| block.hash == *hash);
        if extends {
            self.extend(&above[merged..]);
        }
        extends
    }

    fn extend(&mut self, blocks: &[(Arc<StoredBlock>, Arc<Validation>)]) {
        for (block, validation) in blocks {
            let Validation::Prepared(prepared) = &**validation else { unreachable!("blocks_above takes prepared ones") };
            let trie = prepared.trie_updates().expect("blocks_above takes ones with trie updates");
            let changes = block.changes.as_ref().expect("blocks_above takes ones with changes");
            self.mem.extend(block.number(), prepared.hashed(), trie, &changes.codes);
            for (index, tx) in block.tx_hashes.iter().enumerate() {
                self.txs.insert(*tx, (block.number(), index));
            }
            self.blocks.push(block.hash);
        }
    }
}

/// Canonical blocks for the persistence thread to commit, oldest first, from
/// [`Chain::persistence_batch`].
#[derive(Debug)]
pub struct PersistBatch {
    db: Arc<StateDb>,
    proofs: Option<Arc<ProofsStore>>,
    epoch: Arc<AtomicU64>,
    started: u64,
    /// The datadir tip the batch commits on.
    pub disk: (u64, B256),
    blocks: Vec<(Arc<StoredBlock>, Option<Arc<Validation>>)>,
    forkchoice: Forkchoice,
    /// Finalized and safe block numbers, at most the batch's last block.
    chain_state: (u64, u64),
}

impl PersistBatch {
    /// The last block the batch commits.
    pub fn last(&self) -> (u64, B256) {
        let block = self.blocks.last().expect("a batch is not empty");
        (block.0.number(), block.0.hash)
    }

    /// Commits the batch in one write transaction: state, then block data, the heads and the
    /// stage checkpoints, so the datadir's crash order is that of a single block. Holds no chain
    /// lock. Returns `false`, committing nothing, when a reorg since the batch was taken made
    /// it stale.
    pub fn commit(&self) -> Result<bool, String> {
        let blocks = self
            .blocks
            .iter()
            .map(|(block, validation)| {
                let changes = block.changes.as_deref().ok_or_else(|| format!("state of block {} is gone", block.hash))?;
                let prepared = match validation.as_deref() {
                    Some(Validation::Prepared(prepared)) => Some(&**prepared),
                    _ => None,
                };
                Ok((changes, prepared))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let threads = std::env::var("TIGER_PREFETCH_THREADS").ok().and_then(|n| n.parse().ok()).unwrap_or(PREFETCH_THREADS);
        let progress = base_tiger_trie::CommitProgress::default();
        std::thread::scope(|scope| {
            // The commit's reads find their pages cached: the prefetch reads a window ahead of
            // it. A failed prefetch read costs only speed; the commit makes the same read and
            // reports its error.
            scope.spawn(|| drop(self.db.prefetch(&blocks, threads, PREFETCH_AHEAD, &progress)));
            let committed = self.commit_blocks(&blocks, &progress);
            progress.finish();
            committed
        })
    }

    /// Commits `blocks` (the batch's, with their prepared roots), advancing `progress` block by
    /// block.
    fn commit_blocks(
        &self,
        blocks: &[(&BlockChanges, Option<&PreparedRoot>)],
        progress: &base_tiger_trie::CommitProgress,
    ) -> Result<bool, String> {
        let mut w = self.db.write().map_err(|error| error.to_string())?;
        // A reorg bumps the epoch before it waits for this write transaction.
        if self.epoch.load(Ordering::SeqCst) != self.started {
            return Ok(false);
        }
        let tip = base_tiger_store::Datadir::tip_in(w.txn(), &self.db.datadir.db).map_err(|error| error.to_string())?;
        if tip != Some(self.disk.0) {
            return Err(format!("persisting on block {}, but the datadir tip is {tip:?}", self.disk.0));
        }
        let mut diffs = Vec::new();
        for (index, ((block, _), (changes, prepared))) in self.blocks.iter().zip(blocks).enumerate() {
            let (root, diff) = self
                .db
                .commit_indexed(&mut w, block.number(), changes, *prepared, self.proofs.is_some())
                .map_err(|error| format!("committing block {} {}: {error}", block.number(), block.hash))?;
            diffs.extend(diff.map(|diff| (block, diff)));
            if root != block.header.state_root {
                return Err(format!(
                    "committing block {} {} gave state root {root}, not {}",
                    block.number(),
                    block.hash,
                    block.header.state_root
                ));
            }
            block.append(&mut w)?;
            progress.advance(index + 1);
        }
        w.set_chain_state(self.chain_state.0, self.chain_state.1).map_err(|error| error.to_string())?;
        Chain::put_forkchoice(&mut w, self.forkchoice)?;
        // The proofs history goes first: a crash before the datadir commit leaves it ahead, and
        // the next append or startup unwinds it to the datadir tip.
        if let Some(proofs) = &self.proofs {
            let diffs: Vec<BlockDiff<'_>> = diffs
                .iter()
                .map(|(block, (state, trie))| BlockDiff {
                    number: block.number(),
                    hash: block.hash,
                    parent: block.header.parent_hash,
                    state,
                    trie,
                })
                .collect();
            Fault::phase(self.last().0, "proofs-history");
            let started = std::time::Instant::now();
            if !proofs.append(self.disk, &diffs)? {
                eprintln!("tiger: the proofs history does not follow the datadir tip {}; appends skip it", self.disk.0);
            }
            if std::env::var_os("TIGER_VALIDATION_LOG").is_some() {
                let ms = started.elapsed().as_secs_f64() * 1e3;
                crate::Log::line(format!("tiger: proofs history appended {} blocks in {ms:.1}ms", diffs.len()));
            }
        }
        w.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }
}

impl Chain {
    /// Opens (or initializes) the chain in the datadir `datadir`. A new datadir starts at the
    /// genesis block, or, with `stateless`, at the upstream's start block with no state.
    pub fn open(datadir: &Path, genesis: Genesis, stateless: Option<StatelessStart<'_>>) -> Result<Self, String> {
        Fault::init();
        let open_error = |error: base_tiger_trie::TrieError| format!("opening {}: {error}", datadir.display());
        let mut db = StateDb::open(datadir).map_err(open_error)?;
        if let Some(start) = stateless
            && db.tip().map_err(|error| error.to_string())?.is_none()
        {
            drop(db);
            let block = Self::fetch_start(start, &genesis)?;
            db = StateDb::open_partial(datadir, block.number(), block.header.state_root).map_err(open_error)?;
            let mut w = db.write().map_err(|error| error.to_string())?;
            block.append(&mut w)?;
            w.set_chain_state(block.number(), block.number()).map_err(|error| error.to_string())?;
            let heads = Forkchoice { head: block.hash, safe: block.hash, finalized: block.hash };
            Self::put_forkchoice(&mut w, heads)?;
            let dbi = w.db().dbi(Table::TigerForkchoice);
            w.txn().put(dbi, START_KEY, &block.number().to_be_bytes()).map_err(|error| error.to_string())?;
            w.commit().map_err(|error| error.to_string())?;
            eprintln!("tiger: stateless start at block {} {}", block.number(), block.hash);
        }
        let genesis_block = Arc::new(StoredBlock::new(
            genesis.header.clone(),
            genesis.hash,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        ));
        let mut chain = Self {
            db: Arc::new(db),
            blocks: HashMap::default(),
            validations: HashMap::default(),
            befores: HashMap::default(),
            pruned_low: None,
            first: genesis.header.number,
            earliest: genesis.header.number,
            earliest_state: genesis.header.number,
            head: Arc::clone(&genesis_block),
            forkchoice: Forkchoice { head: genesis.hash, safe: genesis.hash, finalized: genesis.hash },
            disk: (genesis.header.number, genesis.hash),
            canon: Vec::new(),
            mem: Arc::new(MemState::new(genesis.header.number)),
            mem_txs: HashMap::default(),
            epoch: Arc::new(AtomicU64::new(0)),
            persistence_threshold: PERSISTENCE_THRESHOLD,
            memory_block_buffer_target: MEMORY_BLOCK_BUFFER_TARGET,
            persistence_backpressure_threshold: PERSISTENCE_BACKPRESSURE_THRESHOLD,
            exec_cache: Arc::default(),
            cache_head: genesis.hash,
            exec_cache_enabled: true,
            recent_block_hashes: Mutex::new(Vec::new()),
            proofs: None,
            genesis,
        };
        let genesis_number = chain.genesis.header.number;
        let tip = chain.db.tip().map_err(|error| error.to_string())?;
        let Some(tip) = tip else {
            let alloc = chain.genesis.alloc.clone().ok_or(
                "a new datadir for a built-in chain needs a genesis file with its full allocation",
            )?;
            let mut w = chain.db.write().map_err(|error| error.to_string())?;
            let root = chain
                .db
                .commit_block(&mut w, genesis_number, &genesis_changes(&alloc))
                .map_err(|error| error.to_string())?;
            if root != chain.genesis.header.state_root {
                return Err(format!("genesis state root {root} is not {}", chain.genesis.header.state_root));
            }
            genesis_block.append(&mut w)?;
            w.set_chain_state(genesis_number, genesis_number).map_err(|error| error.to_string())?;
            Self::put_forkchoice(&mut w, chain.forkchoice)?;
            w.commit().map_err(|error| error.to_string())?;
            return Ok(chain);
        };
        {
            let txn = chain.db.datadir.db.read().map_err(|error| error.to_string())?;
            if let Some(bytes) = txn
                .get(chain.db.datadir.db.dbi(Table::TigerForkchoice), START_KEY)
                .map_err(|error| error.to_string())?
            {
                let bytes: [u8; 8] = bytes.try_into().map_err(|_| "stateless start record".to_owned())?;
                chain.first = u64::from_be_bytes(bytes);
            }
        }
        chain.earliest = chain.db.datadir.static_files.first_block(Segment::Transactions).map_or(chain.first, |b| b.max(chain.first));
        let pruned = chain.db.datadir.history_pruned_to().map_err(|error| error.to_string())?;
        chain.earliest_state = pruned.map_or(chain.first, |b| b.max(chain.first));
        if chain.db.is_partial() != (chain.first != genesis_number) {
            return Err("the datadir's partial state and its start block record disagree".into());
        }
        if !chain.db.is_partial() {
            match chain.db.datadir.header(genesis_number).map_err(|error| error.to_string())? {
                Some((_, hash)) if hash == chain.genesis.hash => {}
                Some((_, hash)) => return Err(format!("datadir holds another chain (genesis {hash})")),
                None => return Err(format!("datadir has no genesis block {genesis_number}")),
            }
        }
        chain.head = Arc::new(Self::load(&chain.db, tip)?.ok_or_else(|| format!("datadir has state up to block {tip} but no block {tip}"))?);
        {
            let txn = chain.db.datadir.db.read().map_err(|error| error.to_string())?;
            if let Some(bytes) = txn
                .get(chain.db.datadir.db.dbi(Table::TigerForkchoice), FORKCHOICE_KEY)
                .map_err(|error| error.to_string())?
            {
                chain.forkchoice =
                    alloy_rlp::decode_exact(bytes).map_err(|error| format!("forkchoice record: {error}"))?;
            } else {
                // A datadir base-reth wrote keeps no head hash (the head is the tip) and only the
                // safe and finalized numbers, in `ChainState`.
                let (finalized, safe) =
                    chain.db.datadir.chain_state().map_err(|error| error.to_string())?.unwrap_or((tip, tip));
                let hash = |number: u64| -> Result<B256, String> {
                    let header = chain.db.datadir.header(number.min(tip)).map_err(|error| error.to_string())?;
                    Ok(header.ok_or_else(|| format!("datadir has no canonical block {number}"))?.1)
                };
                chain.forkchoice = Forkchoice { head: chain.head.hash, safe: hash(safe)?, finalized: hash(finalized)? };
            }
        }
        if chain.forkchoice.head != chain.head.hash {
            // The record names a head the datadir does not end at: blocks after it were cut (an
            // older build's unwind for its proofs history left such datadirs). base-reth opens
            // them with the tip as head, and so does tiger, keeping safe and finalized only while
            // they are canonical blocks at or below the tip.
            eprintln!(
                "tiger: forkchoice head {} is not the stored tip {} {}; following the tip",
                chain.forkchoice.head,
                tip,
                chain.head.hash
            );
            let canonical = |hash: B256| -> Result<bool, String> {
                let Some(number) = chain.db.datadir.block_number(hash).map_err(|error| error.to_string())? else { return Ok(false) };
                let stored = chain.db.datadir.header(number).map_err(|error| error.to_string())?;
                Ok(number <= tip && stored.is_some_and(|(_, stored)| stored == hash))
            };
            let head = chain.head.hash;
            let safe = if canonical(chain.forkchoice.safe)? { chain.forkchoice.safe } else { head };
            let finalized = if canonical(chain.forkchoice.finalized)? { chain.forkchoice.finalized } else { head };
            chain.forkchoice = Forkchoice { head, safe, finalized };
        }
        chain.disk = (tip, chain.head.hash);
        chain.mem = Arc::new(MemState::new(tip));
        chain.cache_head = chain.head.hash;
        Ok(chain)
    }

    /// Fetches the stateless start block from the upstream and checks it: the chain id, the
    /// block's hash, and its transactions and receipts against its header. The start block is
    /// labeled safe and finalized, and a stateless datadir holds no block below it to reorg to, so
    /// a requested block above the upstream's finalized block, or off its canonical chain (a hash
    /// on a side branch), starts at the upstream's finalized block instead.
    fn fetch_start(start: StatelessStart<'_>, genesis: &Genesis) -> Result<StoredBlock, String> {
        let replies = start.upstream.call_batch(&[
            ("eth_chainId", json!([])),
            ("debug_getRawBlock", json!([start.block])),
            ("eth_getBlockByNumber", json!(["finalized", false])),
        ])?;
        let [chain_id, block_rlp, finalized]: [serde_json::Value; 3] =
            replies.try_into().map_err(|_| "upstream batch: reply count".to_owned())?;
        if chain_id != json!(format!("{:#x}", genesis.chain.chain_id)) {
            return Err(format!("the upstream serves chain {chain_id}, not {}", genesis.chain.chain_id));
        }
        let block_rlp: alloy_primitives::Bytes =
            serde_json::from_value(block_rlp).map_err(|error| format!("upstream debug_getRawBlock: {error}"))?;
        let mut fields = &block_rlp[..];
        alloy_rlp::Header::decode(&mut fields).map_err(|error| format!("upstream block: {error}"))?;
        let header = Header::decode(&mut fields).map_err(|error| format!("upstream block header: {error}"))?;
        let (number, hash) = (header.number, header.hash_slow());
        let finalized: Option<alloy_rpc_types_eth::Header> =
            serde_json::from_value(finalized).map_err(|error| format!("upstream finalized block: {error}"))?;
        let finalized = finalized.ok_or("the upstream has no finalized block to start a stateless node at")?;
        let canonical = number <= finalized.number && {
            let at: Option<alloy_rpc_types_eth::Header> = serde_json::from_value(
                start.upstream.call("eth_getBlockByNumber", json!([format!("{number:#x}"), false]))?,
            )
            .map_err(|error| format!("upstream block {number}: {error}"))?;
            at.is_some_and(|at| at.hash == hash)
        };
        let block = if canonical {
            let receipts = serde_json::from_value(start.upstream.call("debug_getRawReceipts", json!([hash]))?)
                .map_err(|error| format!("upstream debug_getRawReceipts: {error}"))?;
            Self::decode_block(&block_rlp, receipts, &genesis.chain)?
        } else {
            eprintln!(
                "tiger: stateless start: requested block {number} {hash} is not finalized upstream, starting at finalized block {} {}",
                finalized.number, finalized.hash
            );
            Self::fetch_block(start.upstream, &finalized.hash.to_string(), &genesis.chain)?
        };
        if block.number() <= genesis.header.number {
            return Err(format!("stateless start block {} is not above the genesis block", block.number()));
        }
        Ok(block)
    }

    /// The upstream's block `block` (a number, tag or hash, as `debug_getRawBlock` takes it) with
    /// its receipts, both checked against its header.
    pub fn fetch_block(upstream: &Upstream, block: &str, chain: &base_tiger_evm::ChainSpec) -> Result<StoredBlock, String> {
        let (block_rlp, raw_receipts) = upstream.raw_block(block)?;
        Self::decode_block(&block_rlp, raw_receipts, chain)
    }

    /// Decodes an upstream block's RLP and EIP-2718 receipts, checking both against its header.
    pub fn decode_block(
        block_rlp: &[u8],
        raw_receipts: Vec<alloy_primitives::Bytes>,
        chain: &base_tiger_evm::ChainSpec,
    ) -> Result<StoredBlock, String> {
        let block: alloy_consensus::Block<SignedTx> =
            alloy_rlp::decode_exact(block_rlp).map_err(|error| format!("upstream block: {error}"))?;
        let header = block.header;
        let mut transactions = Vec::with_capacity(block.body.transactions.len());
        let mut senders = Vec::with_capacity(block.body.transactions.len());
        for tx in &block.body.transactions {
            let (signed, recovered) = base_tiger_evm::Transactions::decode(&tx.encoded_2718().into())
                .map_err(|error| format!("upstream block transaction: {error}"))?;
            senders.push(recovered.signer());
            transactions.push(signed);
        }
        if alloy_consensus::proofs::calculate_transaction_root(&transactions) != header.transactions_root {
            return Err("upstream block: transactions do not match its header".into());
        }
        let receipts = raw_receipts
            .iter()
            .map(|raw| BaseReceiptEnvelope::decode_2718_exact(raw))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("upstream block receipt: {error}"))?;
        if receipts.len() != transactions.len()
            || base_tiger_evm::receipts_root(chain, header.timestamp, &receipts) != header.receipts_root
        {
            return Err("upstream block: receipts do not match its header".into());
        }
        let hash = header.hash_slow();
        Ok(StoredBlock::new(header, hash, transactions, senders, receipts, None))
    }

    /// Reads canonical block `number` from the datadir.
    fn load(db: &StateDb, number: u64) -> Result<Option<StoredBlock>, String> {
        let datadir = &db.datadir;
        let read = || -> Result<Option<StoredBlock>, base_tiger_store::StoreError> {
            let Some((header, hash)) = datadir.header(number)? else { return Ok(None) };
            let missing = || base_tiger_store::StoreError::Corrupt(format!("block {number} has a header but no body"));
            let transactions = datadir.transactions(number)?.ok_or_else(missing)?;
            let senders = match datadir.senders(number)? {
                Some(senders) => senders,
                None => transactions
                    .iter()
                    .map(alloy_consensus::transaction::SignerRecoverable::recover_signer_unchecked)
                    .collect::<Result<_, _>>()
                    .map_err(|error| base_tiger_store::StoreError::Corrupt(format!("block {number} sender: {error}")))?,
            };
            let receipts = datadir.receipts(number)?.ok_or_else(missing)?;
            let receipts = receipts.into_iter().map(|receipt| receipt.into_with_bloom().into()).collect();
            Ok(Some(StoredBlock::new(header, hash, transactions, senders, receipts, None)))
        };
        read().map_err(|error| format!("reading block {number}: {error}"))
    }

    /// Reads canonical block `number`, which the datadir must hold.
    fn load_canonical(&self, number: u64) -> Arc<StoredBlock> {
        match Self::load(&self.db, number) {
            Ok(Some(block)) => Arc::new(block),
            Ok(None) => panic!("canonical block {number} is not in the datadir"),
            Err(error) => panic!("{error}"),
        }
    }

    fn put_forkchoice(w: &mut WriteTxn<'_>, forkchoice: Forkchoice) -> Result<(), String> {
        let dbi = w.db().dbi(Table::TigerForkchoice);
        w.txn().put(dbi, FORKCHOICE_KEY, &alloy_rlp::encode(forkchoice)).map_err(|error| error.to_string())
    }

    /// The block with hash `hash`: in memory, or canonical in the datadir.
    pub fn block(&self, hash: &B256) -> Option<Arc<StoredBlock>> {
        Some(self.held(self.find_block(hash)?))
    }

    /// Whether block `hash`, numbered `number`, is stored. A block above the datadir's tip as
    /// this chain knows it is looked up in memory only: the datadir cannot hold it, and its
    /// random-hash read can fault in cold pages under the chain lock.
    pub fn has_block(&self, hash: &B256, number: u64) -> bool {
        if number > self.disk.0 {
            return self.blocks.contains_key(hash) || *hash == self.head.hash;
        }
        self.find_block(hash).is_some()
    }

    /// Where block `hash` is ([`Self::block`] without reading the datadir).
    pub fn find_block(&self, hash: &B256) -> Option<FoundBlock> {
        if let Some(block) = self.blocks.get(hash) {
            return Some(FoundBlock::Memory(Arc::clone(block)));
        }
        if *hash == self.head.hash {
            return Some(FoundBlock::Memory(Arc::clone(&self.head)));
        }
        let number = self.db.datadir.block_number(*hash).unwrap_or_else(|error| panic!("reading block {hash}: {error}"))?;
        (number >= self.earliest).then(|| FoundBlock::Datadir { db: Arc::clone(&self.db), number, hash: *hash })
    }

    /// The header of known block `hash`, also below [`Self::earliest`].
    pub fn header(&self, hash: &B256) -> Option<Header> {
        if let Some(block) = self.blocks.get(hash) {
            return Some(block.header.clone());
        }
        let number = self.db.datadir.block_number(*hash).unwrap_or_else(|error| panic!("reading block {hash}: {error}"))?;
        self.canonical_header(number)
    }

    /// The canonical header at `number`, also below [`Self::earliest`].
    pub fn canonical_header(&self, number: u64) -> Option<Header> {
        if number == self.head.number() {
            return Some(self.head.header.clone());
        }
        self.canonical_hash(number)?;
        if let Some(block) = self.in_canon(number) {
            return Some(block.header.clone());
        }
        let header = self.db.datadir.header(number).unwrap_or_else(|error| panic!("reading header {number}: {error}"));
        header.map(|(header, _)| header)
    }

    /// The number of canonical block `hash` when its body is pruned (below [`Self::earliest`]).
    pub fn expired(&self, hash: &B256) -> Option<u64> {
        let number = self.db.datadir.block_number(*hash).unwrap_or_else(|error| panic!("reading block {hash}: {error}"))?;
        (number < self.earliest).then_some(number)
    }

    /// The first block whose body and receipts the datadir holds.
    pub const fn earliest(&self) -> u64 {
        self.earliest
    }

    /// The first block whose post-state the datadir holds.
    pub const fn earliest_state(&self) -> u64 {
        self.earliest_state
    }

    /// The first block the datadir holds: the genesis block, or a stateless start block.
    pub const fn first(&self) -> u64 {
        self.first
    }

    /// The canonical block hash at `number`.
    pub fn canonical_hash(&self, number: u64) -> Option<B256> {
        if number < self.first || number > self.head.number() {
            return None;
        }
        if number == self.head.number() {
            return Some(self.head.hash);
        }
        if let Some(block) = self.in_canon(number) {
            return Some(block.hash);
        }
        let header = self.db.datadir.header(number).unwrap_or_else(|error| panic!("reading header {number}: {error}"));
        Some(header.unwrap_or_else(|| panic!("canonical header {number} is not in the datadir")).1)
    }

    /// The canonical block at `number`.
    pub fn canonical_block(&self, number: u64) -> Option<Arc<StoredBlock>> {
        Some(self.held(self.find_canonical(number)?))
    }

    /// `found`, read under the chain lock, where the datadir must hold it.
    fn held(&self, found: FoundBlock) -> Arc<StoredBlock> {
        match found {
            FoundBlock::Memory(block) => block,
            FoundBlock::Datadir { number, .. } => self.load_canonical(number),
        }
    }

    /// Where the canonical block at `number` is ([`Self::canonical_block`] without reading the
    /// datadir).
    pub fn find_canonical(&self, number: u64) -> Option<FoundBlock> {
        if number < self.earliest {
            return None;
        }
        let hash = self.canonical_hash(number)?;
        let held = self.blocks.get(&hash).cloned().or_else(|| {
            if hash == self.head.hash { Some(Arc::clone(&self.head)) } else { self.in_canon(number).cloned() }
        });
        Some(match held {
            Some(block) => FoundBlock::Memory(block),
            None => FoundBlock::Datadir { db: Arc::clone(&self.db), number, hash },
        })
    }

    /// Whether `hash` is on the canonical chain.
    pub fn is_canonical(&self, hash: &B256) -> bool {
        match self.blocks.get(hash) {
            Some(block) => self.canonical_hash(block.number()) == Some(*hash),
            None => {
                *hash == self.head.hash
                    || self
                        .db
                        .datadir
                        .block_number(*hash)
                        .unwrap_or_else(|error| panic!("reading block {hash}: {error}"))
                        .is_some_and(|number| self.canonical_hash(number) == Some(*hash))
            }
        }
    }

    /// The canonical head.
    pub fn head(&self) -> Arc<StoredBlock> {
        Arc::clone(&self.head)
    }

    /// The forkchoice heads.
    pub const fn forkchoice(&self) -> Forkchoice {
        self.forkchoice
    }

    /// Where the canonical transaction `hash` is: block number and index.
    pub fn transaction(&self, hash: &B256) -> Option<(u64, usize)> {
        if let Some(location) = self.mem_txs.get(hash) {
            return Some(*location);
        }
        let location =
            self.db.datadir.transaction_location(*hash).unwrap_or_else(|error| panic!("reading transaction {hash}: {error}"))?;
        // reth keeps the hash index of pruned bodies; their transactions are not found.
        (self.earliest..=self.head.number()).contains(&location.0).then_some(location)
    }

    /// The state after `block` (canonical or a side branch) with the block hashes `BLOCKHASH`
    /// reads in a child of it. Holds a database read transaction: use it and drop it.
    pub fn state_after(&self, block: &StoredBlock) -> Result<NodeState<'_>, String> {
        self.state_parts(block)?.open_on(&self.db)
    }

    /// What [`Self::state_after`] opens, for a reader to open after releasing the chain lock
    /// ([`StateParts::open`]).
    pub fn state_parts(&self, block: &StoredBlock) -> Result<StateParts, String> {
        let mut overlays = Vec::new();
        let mut number = block.number();
        if !self.is_canonical(&block.hash) {
            let (mut hash, mut changes, mut parent) = (block.hash, block.changes.clone(), block.header.parent_hash);
            loop {
                overlays.push(changes.ok_or_else(|| format!("state of block {hash} is gone"))?);
                let at = self.block(&parent).ok_or_else(|| format!("block {hash} has no stored parent"))?;
                if self.is_canonical(&at.hash) {
                    number = at.number();
                    break;
                }
                (hash, changes, parent) = (at.hash, at.changes.clone(), at.header.parent_hash);
            }
        }
        overlays.reverse();
        let base = if self.batched() && number == self.head.number() {
            StateBase::Mem(Arc::clone(&self.mem))
        } else if let Some(base) = self.mem_before(number) {
            base
        } else if let Some(at) = number.checked_sub(self.disk.0).filter(|&above| above > 0 && self.batched()) {
            // A canonical block below the head: the canonical blocks up to it as overlays.
            let canon = self.canon[..at as usize].iter().map(|block| {
                Arc::clone(block.changes.as_ref().expect("in-memory canonical blocks keep their changes"))
            });
            overlays = canon.chain(overlays).collect();
            StateBase::Stored(self.disk.0)
        } else {
            StateBase::Stored(number)
        };
        // Only the head's own state reads the execution cache.
        let cached = self.exec_cache_enabled && self.batched() && block.hash == self.head.hash && self.cache_head == self.head.hash;
        Ok(StateParts {
            db: Arc::clone(&self.db),
            base,
            overlays,
            block_hashes: self.shared_block_hashes(block),
            cache: cached.then(|| Arc::clone(&self.exec_cache)),
            epoch: Arc::clone(&self.epoch),
            started: self.epoch.load(Ordering::SeqCst),
        })
    }

    /// The state base of in-memory canonical block `number` below the head as the in-memory
    /// layer with the blocks after it reverted, when that walks fewer blocks than overlaying the
    /// ones up to it on the stored tip: the trie then recomputes only what the blocks after it
    /// changed. `None` when the blocks after it wipe a storage (or delete an account), which
    /// a revert cannot express, or the layer's blocks lack their prepared roots.
    fn mem_before(&self, number: u64) -> Option<StateBase> {
        if !self.batched() || number <= self.disk.0 || number >= self.head.number() {
            return None;
        }
        let at = (number - self.disk.0) as usize;
        let validations = |blocks: &[Arc<StoredBlock>]| -> Option<Vec<Arc<Validation>>> {
            blocks
                .iter()
                .map(|block| {
                    let validation = self.validations.get(&block.hash)?;
                    matches!(&**validation, Validation::Prepared(_)).then(|| Arc::clone(validation))
                })
                .collect()
        };
        let newer = validations(&self.canon[at..])?;
        let wipes = |validation: &Arc<Validation>| match &**validation {
            Validation::Prepared(prepared) => prepared.hashed().storages.values().any(|storage| storage.wiped),
            Validation::Witness(_) => true,
        };
        if newer.iter().any(wipes) {
            return None;
        }
        let befores: Option<Vec<Arc<BlockChanges>>> =
            self.canon[at..].iter().rev().map(|block| self.befores.get(&block.hash).cloned()).collect();
        let from = match befores {
            Some(befores) => RevertSource::Befores(befores),
            // Without the values before, the older blocks are searched: worth it only when
            // they are more than the newer ones.
            None if newer.len() < at => {
                let mut older = validations(&self.canon[..at])?;
                older.reverse();
                RevertSource::Older(older)
            }
            None => return None,
        };
        Some(StateBase::MemBefore { number, mem: Arc::clone(&self.mem), newer, from })
    }

    /// [`Self::block_hashes`], shared with the recent blocks' states: a block's are reused, and a
    /// child's are derived from its exact parent's (the oldest dropped, the child added) instead
    /// of 256 header reads. A block whose parent's are not held reads them all.
    fn shared_block_hashes(&self, block: &StoredBlock) -> BlockHashes {
        let mut recent = self.recent_block_hashes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = recent.iter().position(|(hash, _)| *hash == block.hash) {
            let entry = recent.remove(index);
            let hashes = Arc::clone(&entry.1);
            recent.push(entry);
            return hashes;
        }
        let hashes = match recent.iter().find(|(hash, _)| *hash == block.header.parent_hash) {
            Some((_, parent)) => {
                let mut hashes = HashMap::clone(parent);
                if let Some(oldest) = block.number().checked_sub(BLOCK_HASH_WINDOW) {
                    hashes.remove(&oldest);
                }
                hashes.insert(block.number(), block.hash);
                Arc::new(hashes)
            }
            None => Arc::new(self.block_hashes(block)),
        };
        if recent.len() == RECENT_BLOCK_HASHES {
            recent.remove(0);
        }
        recent.push((block.hash, Arc::clone(&hashes)));
        hashes
    }

    /// The hashes of `block` and its ancestors in the `BLOCKHASH` window, zero below genesis.
    /// Ancestors below a stateless start block are left out (unknown).
    pub fn block_hashes(&self, block: &StoredBlock) -> HashMap<u64, B256> {
        let first = block.number().saturating_sub(BLOCK_HASH_WINDOW - 1);
        let mut hashes = HashMap::with_capacity_and_hasher(BLOCK_HASH_WINDOW as usize, Default::default());
        let mut number = block.number();
        let mut hash = block.hash;
        // Walk the in-memory side branch down to the canonical chain, then read canonical hashes.
        loop {
            hashes.insert(number, hash);
            if number <= first || self.canonical_hash(number) == Some(hash) {
                break;
            }
            match self.blocks.get(&hash) {
                Some(at) => {
                    hash = at.header.parent_hash;
                    number -= 1;
                }
                // `block` itself may be outside memory (being executed): its parent is next.
                None if number == block.number() => {
                    hash = block.header.parent_hash;
                    number -= 1;
                }
                None => break,
            }
        }
        for below in first..number {
            if below < self.genesis.header.number {
                hashes.insert(below, B256::ZERO);
            } else if let Some(hash) = self.canonical_hash(below) {
                hashes.insert(below, hash);
            }
        }
        hashes
    }

    /// Keeps a validated block in memory until it becomes canonical, with what its validation
    /// leaves for the commit.
    pub fn insert(
        &mut self,
        hash: B256,
        executed: &Executed,
        validation: Option<Validation>,
    ) -> Result<Arc<StoredBlock>, String> {
        if let Some(block) = self.blocks.get(&hash) {
            return Ok(Arc::clone(block));
        }
        assert!(self.block(&executed.header.parent_hash).is_some(), "parent is stored");
        let block = Arc::new(StoredBlock::new(
            executed.header.clone(),
            hash,
            executed.transactions.clone(),
            executed.senders.clone(),
            executed.receipts.clone(),
            Some(Arc::new(block_changes(&executed.changes))),
        ));
        if self.pruned_low.is_some_and(|low| block.number() <= low) {
            self.pruned_low = None;
        }
        self.blocks.insert(hash, Arc::clone(&block));
        self.befores.insert(hash, Arc::new(block_befores(&executed.changes)));
        if let Some(validation) = validation {
            self.validations.insert(hash, Arc::new(validation));
        }
        Ok(block)
    }

    /// Whether canonical blocks stay in memory for the persistence thread to commit in batches
    /// (a full state). A partial state commits each canonical block at once: its proofs need the
    /// parent to be the stored tip.
    fn batched(&self) -> bool {
        !self.db.is_partial()
    }

    /// The in-memory canonical block at `number`, above the datadir tip.
    fn in_canon(&self, number: u64) -> Option<&Arc<StoredBlock>> {
        let above = number.checked_sub(self.disk.0)?.checked_sub(1)?;
        self.canon.get(usize::try_from(above).ok()?)
    }

    /// Canonical blocks in memory that the datadir does not hold yet.
    pub fn unpersisted(&self) -> u64 {
        self.canon.len() as u64
    }

    /// Sets when canonical blocks are persisted (`--engine.persistence-threshold` and
    /// `--engine.memory-block-buffer-target`) and when the Engine API waits for persistence
    /// (`--engine.persistence-backpressure-threshold`, by default the larger of
    /// [`PERSISTENCE_BACKPRESSURE_THRESHOLD`] and twice the threshold, as in base-reth).
    pub fn set_persistence(&mut self, threshold: u64, buffer_target: u64, backpressure: Option<u64>) -> Result<(), String> {
        if buffer_target > threshold {
            return Err(format!(
                "--engine.memory-block-buffer-target {buffer_target} is above --engine.persistence-threshold {threshold}"
            ));
        }
        if let Some(backpressure) = backpressure.filter(|backpressure| *backpressure <= threshold) {
            return Err(format!(
                "--engine.persistence-backpressure-threshold {backpressure} must be above --engine.persistence-threshold {threshold}"
            ));
        }
        self.persistence_threshold = threshold;
        self.memory_block_buffer_target = buffer_target;
        self.persistence_backpressure_threshold =
            backpressure.unwrap_or(PERSISTENCE_BACKPRESSURE_THRESHOLD.max(threshold.saturating_mul(2)));
        Ok(())
    }

    /// Turns the cross-block execution cache on or off (on by default; `tiger bench` compares).
    pub fn set_exec_cache(&mut self, enabled: bool) {
        self.exec_cache_enabled = enabled;
    }

    /// The cross-block execution cache (`tiger bench --full-cache` fills it).
    pub(crate) fn exec_cache(&self) -> &crate::ExecCache {
        &self.exec_cache
    }

    /// Whether the Engine API should wait for persistence: the canonical blocks in memory are
    /// the backpressure threshold beyond the buffer target.
    pub fn persistence_backlogged(&self) -> bool {
        self.unpersisted().saturating_sub(self.memory_block_buffer_target) >= self.persistence_backpressure_threshold
    }

    /// The branch from `head` down to the canonical chain, oldest first, and the canonical block
    /// it forks from.
    fn branch_to_canonical(&self, head: B256) -> Result<(Vec<Arc<StoredBlock>>, Arc<StoredBlock>), String> {
        let genesis_number = self.genesis.header.number;
        let mut branch = Vec::new();
        let mut at = head;
        loop {
            let block = self.block(&at).ok_or_else(|| format!("block {at} is not stored"))?;
            if self.canonical_hash(block.number()) == Some(at) {
                branch.reverse();
                return Ok((branch, block));
            }
            if block.number() == genesis_number {
                return Err(format!("block {head} does not descend from the genesis block"));
            }
            at = block.header.parent_hash;
            branch.push(block);
        }
    }

    /// Makes `head` (a stored block) the canonical head. A full state keeps the canonical
    /// blocks in memory for the persistence thread ([`Self::persistence_batch`]); a partial
    /// state commits them at once.
    pub fn set_canonical(&mut self, head: B256) -> Result<(), String> {
        if !self.batched() {
            return self.set_canonical_committed(head);
        }
        let (branch, fork_block) = self.branch_to_canonical(head)?;
        // A canonical block, the head or an ancestor of it, leaves the head where it is, as in
        // base-reth (a block built on the ancestor reorgs once it is imported and chosen).
        if branch.is_empty() {
            return Ok(());
        }
        let fork_number = fork_block.number();
        let extends = fork_number == self.head.number();
        if extends {
            for block in branch {
                self.extend_canon(Arc::clone(&block))?;
                // The execution cache moves with the head when the head's child is added.
                if self.cache_head == block.header.parent_hash
                    && let Some(changes) = &block.changes
                {
                    self.exec_cache.apply(changes);
                } else {
                    self.exec_cache.clear();
                }
                self.cache_head = block.hash;
            }
        } else {
            self.reorg(fork_block, branch)?;
            self.exec_cache.clear();
            self.cache_head = self.head.hash;
        }
        self.forkchoice.head = head;
        // Extending the head drops no block while the depth bound stays: every kept block
        // still descends from a canonical one.
        let low = self.head.number().saturating_sub(MEMORY_DEPTH).min(self.disk.0);
        if extends && self.pruned_low == Some(low) {
            self.prune_befores();
        } else {
            self.prune();
        }
        Ok(())
    }

    /// Makes `block`, a child of the head, the head: merges its state into the in-memory layer.
    fn extend_canon(&mut self, block: Arc<StoredBlock>) -> Result<(), String> {
        debug_assert_eq!(block.header.parent_hash, self.head.hash);
        let changes = block.changes.as_ref().ok_or_else(|| format!("state of block {} is gone", block.hash))?;
        let validation = match self.validations.get(&block.hash) {
            Some(validation) if matches!(&**validation, Validation::Prepared(p) if p.trie_updates().is_some()) => {
                Arc::clone(validation)
            }
            // Validated over side-branch overlays, or not at all: compute its trie changes over
            // the layer.
            _ => {
                let view = self.db.view_mem(Arc::clone(&self.mem), Vec::new()).map_err(|error| error.to_string())?;
                let prepared = view
                    .prepare_root(changes)
                    .map_err(|error| format!("state root of block {} {}: {error}", block.number(), block.hash))?;
                if prepared.root != block.header.state_root {
                    return Err(format!(
                        "block {} {} has state root {}, not {}",
                        block.number(),
                        block.hash,
                        prepared.root,
                        block.header.state_root
                    ));
                }
                let validation = Arc::new(Validation::Prepared(Box::new(prepared)));
                self.validations.insert(block.hash, Arc::clone(&validation));
                validation
            }
        };
        let Validation::Prepared(prepared) = &*validation else { unreachable!("matched above") };
        let trie = prepared.trie_updates().expect("matched above");
        Arc::make_mut(&mut self.mem).extend(block.number(), prepared.hashed(), trie, &changes.codes);
        for (index, tx) in block.tx_hashes.iter().enumerate() {
            self.mem_txs.insert(*tx, (block.number(), index));
        }
        self.canon.push(Arc::clone(&block));
        self.head = block;
        Ok(())
    }

    /// The block at the datadir tip `disk`.
    fn disk_block(&self) -> Arc<StoredBlock> {
        match self.blocks.get(&self.disk.1) {
            Some(block) => Arc::clone(block),
            None if self.head.hash == self.disk.1 => Arc::clone(&self.head),
            None => self.load_canonical(self.disk.0),
        }
    }

    /// Rebuilds the in-memory layer from `canon` over the datadir tip, which must be `disk`.
    fn rebuild_mem(&mut self) -> Result<(), String> {
        self.mem = Arc::new(MemState::new(self.disk.0));
        self.mem_txs.clear();
        let canon = std::mem::take(&mut self.canon);
        self.head = self.disk_block();
        for block in canon {
            self.extend_canon(block)?;
        }
        Ok(())
    }

    /// Makes `branch` on canonical `fork_block`, below the head, canonical.
    /// Waits for a persistence commit in flight, and unwinds the datadir when it holds blocks
    /// above the fork point: an unwind invalidates the in-memory layer, so it commits under the
    /// chain lock (deep reorgs only).
    fn reorg(&mut self, fork_block: Arc<StoredBlock>, branch: Vec<Arc<StoredBlock>>) -> Result<(), String> {
        let fork_number = fork_block.number();
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let mut w = self.db.write().map_err(|error| error.to_string())?;
        let tip = base_tiger_store::Datadir::tip_in(w.txn(), &self.db.datadir.db)
            .map_err(|error| error.to_string())?
            .ok_or("empty datadir")?;
        // Cloned, not taken: a failed unwind (a full disk) leaves the chain as it was.
        let mut canon: Vec<Arc<StoredBlock>> =
            self.canon.iter().filter(|block| block.number() > tip && block.number() <= fork_number).cloned().collect();
        if tip > fork_number {
            // Before the datadir unwind, so a crash in between leaves the history ahead or empty.
            Self::clear_stale_proofs(&self.proofs, self.disk, fork_number);
            self.db
                .unwind_in(&mut w, fork_number)
                .map_err(|error| format!("unwinding from block {tip} to {fork_number}: {error}"))?;
            Self::put_forkchoice(&mut w, Forkchoice { head: fork_block.hash, ..self.forkchoice })?;
            w.commit().map_err(|error| error.to_string())?;
            self.disk = (fork_number, fork_block.hash);
            // After the datadir: a crash in between leaves the history ahead, which startup unwinds.
            // A failure leaves it ahead, appended on this branch: the next append unwinds it.
            if let Some(Err(error)) = self.proofs.as_ref().map(|proofs| proofs.unwind(self.disk)) {
                eprintln!("tiger: unwinding the proofs history to block {fork_number}: {error}");
            }
        } else {
            drop(w);
            let hash = self.db.datadir.header(tip).map_err(|error| error.to_string())?.ok_or("datadir tip has no header")?.1;
            self.disk = (tip, hash);
        }
        canon.extend(branch);
        self.canon = canon;
        self.rebuild_mem()
    }

    /// Canonical blocks to persist, when more than the persistence threshold are in memory: all
    /// but the last buffer target's worth, with the heads clamped to the batch.
    pub fn persistence_batch(&self) -> Option<PersistBatch> {
        if !self.batched() || self.unpersisted() <= self.persistence_threshold {
            return None;
        }
        let count = (self.unpersisted() - self.memory_block_buffer_target) as usize;
        let blocks: Vec<_> = self.canon[..count]
            .iter()
            .map(|block| (Arc::clone(block), self.validations.get(&block.hash).cloned()))
            .collect();
        let last = &blocks.last().expect("count > 0").0;
        let number = |hash: &B256| self.block(hash).map_or(self.disk.0, |block| block.number());
        let clamp = |hash: B256| if number(&hash) <= last.number() { hash } else { last.hash };
        let forkchoice =
            Forkchoice { head: last.hash, safe: clamp(self.forkchoice.safe), finalized: clamp(self.forkchoice.finalized) };
        let chain_state = (number(&forkchoice.finalized), number(&forkchoice.safe));
        Some(PersistBatch {
            db: Arc::clone(&self.db),
            proofs: self.proofs.clone(),
            epoch: Arc::clone(&self.epoch),
            started: self.epoch.load(Ordering::SeqCst),
            disk: self.disk,
            blocks,
            forkchoice,
            chain_state,
        })
    }

    /// The canonical blocks above `batch` with their validations, for [`MemRebuild::build`];
    /// `None` when the batch is stale or a block lacks its trie changes (the layer is then
    /// rebuilt under the lock).
    pub fn blocks_above(&self, batch: &PersistBatch) -> Option<Vec<(Arc<StoredBlock>, Arc<Validation>)>> {
        if self.epoch.load(Ordering::SeqCst) != batch.started || self.disk != batch.disk {
            return None;
        }
        let above = (batch.last().0 - self.disk.0) as usize;
        self.canon.get(above..)?
            .iter()
            .map(|block| {
                let validation = self.validations.get(&block.hash)?;
                let prepared = matches!(&**validation, Validation::Prepared(p) if p.trie_updates().is_some());
                (prepared && block.changes.is_some()).then(|| (Arc::clone(block), Arc::clone(validation)))
            })
            .collect()
    }

    /// Takes in a committed persistence batch: its blocks leave `canon` for the datadir, and the
    /// in-memory layer becomes `rebuilt` (when it covers a prefix of the blocks still above the
    /// batch, the later ones merged on top) or is rebuilt here. A batch a reorg overtook is
    /// ignored (the reorg took in the datadir tip itself). Returns the replaced layer, for the
    /// caller to free after it drops the chain lock.
    pub fn persisted(&mut self, batch: &PersistBatch, rebuilt: Option<MemRebuild>) -> Result<Option<Retired>, String> {
        if self.epoch.load(Ordering::SeqCst) != batch.started || self.disk != batch.disk {
            return Ok(None);
        }
        let (number, hash) = batch.last();
        self.canon.drain(..(number - self.disk.0) as usize);
        self.disk = (number, hash);
        let covers = |rebuilt: &MemRebuild, canon: &[Arc<StoredBlock>]| {
            rebuilt.blocks.len() <= canon.len() && rebuilt.blocks.iter().zip(canon).all(|(hash, block)| *hash == block.hash)
        };
        let mut retired = None;
        match rebuilt {
            Some(rebuilt) if covers(&rebuilt, &self.canon) => {
                let later = self.canon.split_off(rebuilt.blocks.len());
                let mem = std::mem::replace(&mut self.mem, Arc::new(rebuilt.mem));
                retired = Some((mem, std::mem::replace(&mut self.mem_txs, rebuilt.txs)));
                self.head = match self.canon.last() {
                    Some(block) => Arc::clone(block),
                    None => self.disk_block(),
                };
                for block in later {
                    self.extend_canon(block)?;
                }
            }
            _ => self.rebuild_mem()?,
        }
        self.prune();
        Ok(retired)
    }

    /// Makes `head` (a stored block) the canonical head of a partial state: unwinds the datadir
    /// to the fork point and commits the new branch's state and blocks and the head in one
    /// transaction.
    fn set_canonical_committed(&mut self, head: B256) -> Result<(), String> {
        let genesis_number = self.genesis.header.number;
        let mut branch = Vec::new();
        let mut at = head;
        let fork_number = loop {
            let block = self.block(&at).ok_or_else(|| format!("block {at} is not stored"))?;
            if self.canonical_hash(block.number()) == Some(at) {
                break block.number();
            }
            if block.number() == genesis_number {
                return Err(format!("block {head} does not descend from the genesis block"));
            }
            at = block.header.parent_hash;
            branch.push(block);
        };
        // A canonical block, the head or an ancestor of it, leaves the head where it is, as in
        // base-reth (a block built on the ancestor reorgs once it is imported and chosen).
        if branch.is_empty() {
            return Ok(());
        }
        let tip = self.head.number();
        branch.reverse();
        let fork_block = self.canonical_block(fork_number).expect("the fork point is canonical");
        if fork_number < tip {
            // Unwinding cuts the static files after its commit, so it commits on its own, with
            // the fork point as the persisted head.
            let mut w = self.db.write().map_err(|error| error.to_string())?;
            self.db
                .unwind_in(&mut w, fork_number)
                .map_err(|error| format!("unwinding from block {tip} to {fork_number}: {error}"))?;
            Self::put_forkchoice(&mut w, Forkchoice { head: at, ..self.forkchoice })?;
            w.commit().map_err(|error| error.to_string())?;
            self.head = fork_block;
        }
        let mut w = self.db.write().map_err(|error| error.to_string())?;
        for block in &branch {
            let changes = block.changes.as_ref().ok_or_else(|| format!("state of block {} is gone", block.hash))?;
            // Kept until the commit succeeds: a failed commit (a full disk) retries with it, and
            // `prune` drops it once the block is stored.
            let validation = self.validations.get(&block.hash).cloned();
            let prepared = match validation.as_deref() {
                Some(Validation::Prepared(prepared)) => Some(&**prepared),
                Some(Validation::Witness(witness)) => {
                    self.db
                        .absorb_witness(&mut w, &witness.state, &witness.codes)
                        .map_err(|error| format!("storing the witness of block {} {}: {error}", block.number(), block.hash))?;
                    None
                }
                None => None,
            };
            let root = self.db.commit_prepared(&mut w, block.number(), changes, prepared).map_err(|error| {
                let message = format!("committing block {} {}: {error}", block.number(), block.hash);
                if matches!(error, TrieError::UnheldWipe { .. }) {
                    // Every retry fails the same way, so stop instead of retrying forever
                    // (SCOPE.md, accepted differences: S2). The queued log lines go first.
                    crate::Log::flush();
                    eprintln!(
                        "tiger: fatal: {message}; a stateless datadir cannot record this wipe, so \
                         restart the node from a full datadir"
                    );
                    std::process::exit(1);
                }
                message
            })?;
            if root != block.header.state_root {
                return Err(format!(
                    "committing block {} {} gave state root {root}, not {}",
                    block.number(),
                    block.hash,
                    block.header.state_root
                ));
            }
            block.append(&mut w)?;
        }
        let head_number = branch.last().expect("the branch is not empty").number();
        if let Some(through) = head_number.checked_sub(UNWIND_JOURNAL_BLOCKS) {
            self.db.prune_unwind_journal(&mut w, through).map_err(|error| error.to_string())?;
        }
        Self::put_forkchoice(&mut w, Forkchoice { head, ..self.forkchoice })?;
        w.commit().map_err(|error| error.to_string())?;
        self.head = branch.pop().expect("the branch is not empty");
        self.forkchoice.head = head;
        self.disk = (self.head.number(), self.head.hash);

        self.prune();
        Ok(())
    }

    /// Drops blocks `MEMORY_DEPTH` or more below the head, and blocks whose state is no longer
    /// reachable: a side block must descend, through blocks in memory, from a canonical block.
    /// (An unwound block that was read from the datadir has no changes in memory, so its
    /// descendants go too, and report as unknown until they are sent again.)
    fn prune(&mut self) {
        let low = self.head.number().saturating_sub(MEMORY_DEPTH);
        let low = low.min(self.disk.0);
        let mut kept: Vec<Arc<StoredBlock>> =
            self.blocks.values().filter(|block| block.number() > low).cloned().collect();
        kept.sort_by_key(|block| block.number());
        let mut reachable = HashMap::with_capacity_and_hasher(kept.len(), Default::default());
        for block in kept {
            let parent = block.header.parent_hash;
            let in_canon = self.in_canon(block.number()).is_some_and(|canon| canon.hash == block.hash);
            if in_canon
                || reachable.contains_key(&parent)
                || self.is_canonical(&block.hash)
                || self.is_canonical(&parent)
            {
                reachable.insert(block.hash, block);
            }
        }
        self.blocks = reachable;
        self.pruned_low = Some(low);
        // Persisted blocks need no validation any more.
        let (blocks, disk) = (&self.blocks, self.disk.0);
        self.validations.retain(|hash, _| blocks.get(hash).is_some_and(|block| block.number() > disk));
        self.prune_befores();
    }

    /// Drops the befores of blocks `BEFORES_DEPTH` or more below the head, or persisted.
    fn prune_befores(&mut self) {
        let (blocks, disk) = (&self.blocks, self.disk.0);
        let low = self.head.number().saturating_sub(BEFORES_DEPTH).max(disk);
        self.befores.retain(|hash, _| blocks.get(hash).is_some_and(|block| block.number() > low));
    }

    /// Applies a forkchoice update whose blocks are all stored, and persists it. `safe` and
    /// `finalized` must be canonical after the head moves (zero hashes leave them unchanged).
    pub fn update_forkchoice(&mut self, update: Forkchoice) -> Result<(), String> {
        self.set_canonical(update.head)?;
        let mut next = Forkchoice { head: update.head, ..self.forkchoice };
        if !update.safe.is_zero() {
            next.safe = update.safe;
        }
        if !update.finalized.is_zero() {
            next.finalized = update.finalized;
        }
        if next != self.forkchoice && self.batched() {
            // Persisted with the next batch, clamped to it.
            self.forkchoice = next;
        } else if next != self.forkchoice {
            let number = |hash: &B256| self.block(hash).map(|block| block.number()).ok_or_else(|| format!("block {hash} is not stored"));
            let (safe, finalized) = (number(&next.safe)?, number(&next.finalized)?);
            let mut w = self.db.write().map_err(|error| error.to_string())?;
            w.set_chain_state(finalized, safe).map_err(|error| error.to_string())?;
            // A stateless node's unwinds restore journaled trie nodes; nothing unwinds below the
            // finalized block, so its journal goes.
            if next.finalized != self.forkchoice.finalized {
                self.db.prune_unwind_journal(&mut w, finalized).map_err(|error| error.to_string())?;
            }
            Self::put_forkchoice(&mut w, next)?;
            w.commit().map_err(|error| error.to_string())?;
            self.forkchoice = next;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Header;
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, B256, Bytes, TxKind, U256};
    use base_common_consensus::{BaseTxEnvelope, TxDeposit};

    use evm2::evm::{BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS};

    use crate::{BlockExecution, Node, rpc::test_utils::node};

    /// Builds and stores a child of `parent`, `seconds` later, with `transactions`.
    fn build(node: &Node, parent: B256, seconds: u64, transactions: &[Bytes]) -> B256 {
        let mut chain = node.chain.write().unwrap();
        let parent = chain.block(&parent).expect("parent stored");
        let header = Header {
            parent_hash: parent.hash,
            number: parent.number() + 1,
            timestamp: parent.header.timestamp + seconds,
            gas_limit: parent.header.gas_limit,
            base_fee_per_gas: parent.header.base_fee_per_gas,
            beneficiary: parent.header.beneficiary,
            parent_beacon_block_root: Some(B256::ZERO),
            ..Header::default()
        };
        let state = chain.state_after(&parent).unwrap();
        let built = BlockExecution { chain: &node.spec }
            .build(&BlockExecution::env(&header), parent.header.extra_data.clone(), Some(0), transactions, false, &state)
            .unwrap();
        drop(state);
        let executed = built.executed.expect("the block builds");
        assert_eq!(executed.transactions.len(), transactions.len(), "every transaction is included");
        let hash = executed.header.hash_slow();
        chain.insert(hash, &executed, None).unwrap();
        hash
    }

    /// A deposit minting one wei to `to`.
    fn deposit(to: Address) -> Bytes {
        let tx = TxDeposit {
            source_hash: B256::left_padding_from(to.as_slice()),
            from: Address::with_last_byte(0x10),
            to: TxKind::Call(to),
            mint: 1,
            value: U256::from(1),
            gas_limit: 100_000,
            is_system_transaction: false,
            input: Bytes::new(),
        };
        BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(tx)).encoded_2718().into()
    }

    /// A stateless start labels its start block safe and finalized, so it starts only at a block
    /// the upstream has finalized: `latest` above the finalized block, and a side-branch block
    /// below it, both start at the finalized block; a canonical block below it starts there.
    #[test]
    fn a_stateless_start_is_a_finalized_block() {
        let block = |number: u64, side: u8| {
            let header = Header { number, timestamp: number * 2, extra_data: Bytes::from(vec![side]), ..Header::default() };
            let block = alloy_consensus::Block::<BaseTxEnvelope> { header, body: Default::default() };
            (block.header.hash_slow(), Bytes::from(alloy_rlp::encode(&block)), block.header)
        };
        let (canonical, side, finalized, latest) = (block(8, 0), block(8, 1), block(10, 0), block(12, 0));
        let json_header = |(hash, _, header): &(B256, Bytes, Header)| {
            serde_json::to_value(alloy_rpc_types_eth::Header { hash: *hash, inner: header.clone(), total_difficulty: None, size: None })
                .unwrap()
        };
        let answer = {
            let (canonical, side, finalized, latest) = (canonical.clone(), side.clone(), finalized.clone(), latest.clone());
            move |call: &serde_json::Value| -> serde_json::Value {
                let param = &call["params"][0];
                let result = match call["method"].as_str().unwrap() {
                    "eth_chainId" => serde_json::json!("0x2105"),
                    "debug_getRawReceipts" => serde_json::json!([]),
                    "eth_getBlockByNumber" if param == "finalized" => json_header(&finalized),
                    "eth_getBlockByNumber" if param == "0x8" => json_header(&canonical),
                    "debug_getRawBlock" => {
                        let found = [&canonical, &side, &finalized].into_iter().find(|block| *param == serde_json::json!(block.0));
                        let found = match param.as_str().unwrap() {
                            "latest" => &latest,
                            "0x8" => &canonical,
                            _ => found.unwrap(),
                        };
                        serde_json::json!(found.1)
                    }
                    method => panic!("unexpected upstream call {method}"),
                };
                serde_json::json!({ "jsonrpc": "2.0", "id": call["id"], "result": result })
            }
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{BufRead, Read, Write};
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let response = match request.as_array() {
                    Some(calls) => serde_json::Value::Array(calls.iter().map(&answer).collect()),
                    None => answer(&request),
                }
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
        });

        base_tiger_store::Env::set_max_size(64 << 30);
        let genesis = || crate::Genesis::parse(&crate::rpc::test_utils::genesis().to_string(), &[]).unwrap();
        let upstream = crate::Upstream::new(&format!("http://{address}")).unwrap();
        for (requested, start) in [
            ("latest".to_owned(), finalized.0),
            (side.0.to_string(), finalized.0),
            ("0x8".to_owned(), canonical.0),
            (canonical.0.to_string(), canonical.0),
        ] {
            let dir = std::env::temp_dir().join(format!("tiger-stateless-start-{}-{requested}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let stateless = crate::StatelessStart { upstream: &upstream, block: &requested };
            let chain = crate::Chain::open(&dir, genesis(), Some(stateless)).unwrap();
            assert_eq!(chain.head().hash, start, "start requested at {requested}");
            assert_eq!(chain.forkchoice().finalized, start, "finalized label when requested at {requested}");
            drop(chain);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A block's states read its own ancestry's hashes when the shared hashes were last derived
    /// for a sibling at the same height (a reorg between payloads), and match the full read.
    #[test]
    fn block_hashes_follow_each_blocks_own_ancestry() {
        let node = node();
        let build = |parent: B256, seconds: u64| build(&node, parent, seconds, &[]);
        let genesis = node.chain.read().unwrap().head().hash;
        let (a1, b1) = (build(genesis, 2), build(genesis, 4));
        let (a2, b2) = (build(a1, 2), build(b1, 2));
        node.chain.write().unwrap().set_canonical(a2).unwrap();
        let chain = node.chain.read().unwrap();
        let check = |block: B256, parent: B256| {
            let stored = chain.block(&block).unwrap();
            let state = chain.state_after(&stored).unwrap();
            let number = stored.number();
            assert_eq!(state.block_hash(number), Ok(block));
            assert_eq!(state.block_hash(number - 1), Ok(parent));
            assert_eq!(state.block_hash(0), Ok(genesis));
            for (number, hash) in chain.block_hashes(&stored) {
                assert_eq!(state.block_hash(number), Ok(hash), "block {number}");
            }
            assert!(state.block_hash(number + 1).is_err(), "no hash above the block");
        };
        // Each block read right after its parent's sibling, then again.
        for (block, parent) in [(a1, genesis), (b1, genesis), (a2, a1), (b2, b1), (a2, a1), (b2, b1)] {
            check(block, parent);
        }
    }

    /// The backpressure threshold follows base-reth: the larger of 160 and twice the persistence
    /// threshold unless set, and an explicit value must be above the persistence threshold.
    #[test]
    fn backpressure_threshold_follows_the_persistence_threshold() {
        let node = node();
        let mut chain = node.chain.write().unwrap();
        for (threshold, backpressure, expected) in [(70, None, 160), (2048, None, 4096), (2048, Some(2049), 2049)] {
            chain.set_persistence(threshold, 5, backpressure).unwrap();
            assert_eq!(chain.persistence_backpressure_threshold, expected, "threshold {threshold}");
        }
        assert!(chain.set_persistence(2048, 5, Some(2048)).is_err());
    }

    /// State parts taken under the chain lock (an RPC call's) read the same state after a
    /// persistence commit moves the datadir tip under them, for the head (the in-memory layer)
    /// and a canonical block below it (overlays on the stored tip); after a reorg they are
    /// taken again.
    #[test]
    fn state_parts_outlive_persistence_and_retake_after_reorg() {
        let node = node();
        let genesis = node.chain.read().unwrap().head().hash;
        let mut blocks = vec![genesis];
        for n in 1..=4u8 {
            blocks.push(build(&node, blocks[n as usize - 1], 2, &[deposit(Address::with_last_byte(n))]));
        }
        node.chain.write().unwrap().set_canonical(blocks[4]).unwrap();
        let (two, four) = (Address::with_last_byte(2), Address::with_last_byte(4));
        let taken: Vec<_> = {
            let chain = node.chain.read().unwrap();
            [blocks[2], blocks[4]]
                .iter()
                .map(|hash| {
                    let block = chain.block(hash).unwrap();
                    let state = chain.state_after(&block).unwrap();
                    let proofs = [state.proof(two, &[]).unwrap(), state.proof(four, &[]).unwrap()];
                    (chain.state_parts(&block).unwrap(), proofs)
                })
                .collect()
        };
        // Block 2's state holds the deposit to 0x…02 but not yet the one to 0x…04.
        assert!(taken[0].1[0].account.is_some() && taken[0].1[1].account.is_none());
        assert!(taken[1].1[1].account.is_some());
        node.chain.write().unwrap().set_persistence(0, 0, None).unwrap();
        while node.persist_once().unwrap() {}
        assert_eq!(node.chain.read().unwrap().unpersisted(), 0, "every block persisted");
        for (parts, proofs) in &taken {
            let state = parts.open().unwrap().expect("the datadir only gained the parts' blocks");
            assert_eq!(state.stored_tip(), 4);
            assert_eq!([state.proof(two, &[]).unwrap(), state.proof(four, &[]).unwrap()], *proofs);
        }
        let parts = {
            let chain = node.chain.read().unwrap();
            chain.state_parts(&chain.head()).unwrap()
        };
        let sibling = build(&node, blocks[3], 4, &[]);
        node.chain.write().unwrap().set_canonical(sibling).unwrap();
        assert!(parts.open().unwrap().is_none(), "a reorg since the parts were taken");
    }

    /// A state read at a block a reorg dropped after the request resolved it (`latest` naming the
    /// old head while a forkchoice update replaced it) is answered again rather than failing,
    /// whether the old head's ancestors were in memory or read back from the datadir.
    #[test]
    fn a_state_read_at_a_reorged_head_is_answered_again() {
        let node = node();
        let genesis = node.chain.read().unwrap().head().hash;
        let mut blocks = vec![genesis];
        for n in 1..=4u8 {
            blocks.push(build(&node, blocks[n as usize - 1], 2, &[deposit(Address::with_last_byte(n))]));
            node.chain.write().unwrap().set_canonical(blocks[n as usize]).unwrap();
        }
        node.chain.write().unwrap().set_persistence(0, 0, None).unwrap();
        while node.persist_once().unwrap() {}
        // After a restart the stored blocks are read back from the datadir, with no changes in
        // memory, and the head is a block sent again on top of them.
        let node = crate::rpc::test_utils::reopen(node, 0);
        let head = build(&node, blocks[4], 2, &[deposit(Address::with_last_byte(5))]);
        node.chain.write().unwrap().set_canonical(head).unwrap();
        let old_head = node.chain.read().unwrap().head();
        assert_eq!(old_head.hash, head);
        let sibling = build(&node, blocks[2], 4, &[]);
        node.chain.write().unwrap().set_canonical(sibling).unwrap();
        let chain = node.chain.read().unwrap();
        let error = chain.state_after(&old_head).expect_err("the old head's state is gone");
        assert_eq!(Node::state_error(&chain, &old_head, error).code, crate::RpcError::REORGED);
        drop(chain);
        // The new head forks below block 3, so block 3's deposit to 0x…03 is not in its state.
        let address = Address::with_last_byte(3);
        let body = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "eth_getBalance",
            "params": [address, "latest"] });
        let reply = crate::rpc::test_utils::reply(&node, &body.to_string()).unwrap();
        assert_eq!(reply["result"], serde_json::json!("0x0"), "{reply}");
    }

    /// A forkchoice record whose head the datadir does not hold (a datadir an older build's
    /// startup unwind left behind, T17) opens with the stored tip as head, as base-reth opens it.
    #[test]
    fn a_forkchoice_head_past_the_stored_tip_opens_at_the_tip() {
        let node = node();
        let genesis = node.chain.read().unwrap().head().hash;
        {
            let chain = node.chain.read().unwrap();
            let mut w = chain.db.write().unwrap();
            let lost = super::Forkchoice { head: B256::repeat_byte(1), safe: B256::repeat_byte(2), finalized: genesis };
            super::Chain::put_forkchoice(&mut w, lost).unwrap();
            w.commit().unwrap();
        }
        let node = crate::rpc::test_utils::reopen(node, 0);
        let chain = node.chain.read().unwrap();
        assert_eq!(chain.head().hash, genesis);
        assert_eq!(chain.forkchoice(), super::Forkchoice { head: genesis, safe: genesis, finalized: genesis });
    }

    /// A state below the head reverts the in-memory blocks above it (with their values before,
    /// or by searching the blocks below) and answers what the same block answers once stored:
    /// proofs, accounts and slots, including accounts created after it.
    #[test]
    fn states_below_the_head_revert_the_blocks_above() {
        let node = node();
        node.chain.write().unwrap().set_persistence(1_000, 0, None).unwrap();
        let mut hash = node.chain.read().unwrap().head().hash;
        // 0x…10, the depositor, is touched by both of a block's deposits: its value before the
        // block is the first transaction's original, not the second's.
        let addresses: Vec<Address> = (1..=6u8).chain([0x10]).map(Address::with_last_byte).collect();
        for n in 0..12usize {
            // Each block pays two of the addresses, so some are created after the states below.
            let txs = [deposit(addresses[n % 6]), deposit(addresses[(n * 5 + 1) % 6])];
            hash = build(&node, hash, 2, &txs);
            node.chain.write().unwrap().set_canonical(hash).unwrap();
        }
        let window = U256::from(8191);
        let read = |chain: &super::Chain, number: u64| {
            let block = chain.canonical_block(number).unwrap();
            let state = chain.state_after(&block).unwrap();
            let beacon = U256::from(block.header.timestamp) % window;
            let history = U256::from(number - 1) % window;
            let mut out = Vec::new();
            for address in &addresses {
                out.push(format!("{:?}", state.account(address).unwrap()));
                out.push(format!("{:?}", state.proof(*address, &[]).unwrap()));
            }
            for (address, slots) in [(BEACON_ROOTS_ADDRESS, vec![beacon, beacon + window]), (HISTORY_STORAGE_ADDRESS, vec![history])] {
                for slot in &slots {
                    out.push(state.storage(&address, slot).unwrap().to_string());
                }
                out.push(format!("{:?}", state.proof(address, &slots).unwrap()));
            }
            out
        };
        let (with_befores, searched) = {
            let mut chain = node.chain.write().unwrap();
            for number in 1..12 {
                let parts = chain.state_parts(&chain.canonical_block(number).unwrap()).unwrap();
                assert!(matches!(parts.base, super::StateBase::MemBefore { .. }), "block {number} reverts");
            }
            let with_befores: Vec<_> = (1..12).map(|number| read(&chain, number)).collect();
            chain.befores.clear();
            // Without the values before, only the states nearer the head than the stored tip
            // revert; the rest overlay the blocks below them.
            let searched: Vec<_> = (1..12).map(|number| read(&chain, number)).collect();
            (with_befores, searched)
        };
        node.chain.write().unwrap().set_persistence(0, 0, None).unwrap();
        while node.persist_once().unwrap() {}
        let chain = node.chain.read().unwrap();
        for number in 1..12u64 {
            let stored = read(&chain, number);
            assert_eq!(with_befores[number as usize - 1], stored, "block {number} with the values before");
            assert_eq!(searched[number as usize - 1], stored, "block {number} searched");
        }
    }

}
