//! Verified reads from the archive.
//!
//! Every request runs at one highest marker (read in it, or shared from a request begun
//! shortly before; see [`ArchiveHead`]) in one store session floored at the sequence where
//! that marker was first seen, so its reads see every row sequenced before the marker. After
//! the request's reads, the marker is read again in the same session; if a prune moved the
//! retention window past a block the request touched, the request fails with
//! [`ArchiveError::Pruned`] instead of returning a partial answer.
//!
//! Block, hash and receipt answers are verified per request. State and log answers detect
//! false positives only; their completeness relies on a non-corrupt store, checked on demand
//! by [`crate::SegmentAuditor`].

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_consensus::{Header, constants::KECCAK_EMPTY};
use alloy_primitives::{Address, B256, Bloom, Bytes as AlloyBytes, Log, U256};
use base_common_consensus::{BaseReceipt, BaseTimeUpdateTx, BaseTxEnvelope};
use bytes::Bytes;
use exoware_sdk::RangeMode;
use futures::StreamExt;
use lru::LruCache;
use roaring::RoaringBitmap;
use tokio::sync::OnceCell;
use tracing::{debug, error, warn};

use crate::{
    AccountChange, AccountInfo, ArchiveConfig, ArchiveError, ArchiveKey, ArchiveMetrics,
    ArchiveStore, BlockBody, BlockCodec, BlockVerifier, ExowareArchive, Family, HighestMarker,
    NodeState, OffsetSet, PartAssembly, SegmentMarker, StateKey, StorageChange, StoreSession,
    ValueParts,
};

/// Default maximum address plus topic alternatives in one log query.
pub const DEFAULT_MAX_LOG_ALTERNATIVES: usize = 100;

/// Default maximum candidate blocks in one log query.
pub const DEFAULT_MAX_LOG_CANDIDATES: usize = 10_000;

/// Headers read per range page of a wildcard log scan.
pub const HEADER_PAGE: u64 = 1_024;

/// Default of [`ReaderLimits::prefetch_blocks`].
pub const DEFAULT_PREFETCH_BLOCKS: u64 = 8;

/// Default byte budget of one execution's prefetched changesets (see [`ExecutionState`]).
pub const DEFAULT_PREFETCH_BYTES: usize = 4 * 1024 * 1024;

/// Default byte budget of the reader's cross-request cache (see [`ReadCache`]).
pub const DEFAULT_CACHE_BYTES: usize = 256 * 1024 * 1024;

/// Candidate blocks whose header, body and receipts a log query reads per `get_many`. Each
/// chunk is decoded, verified and filtered, then dropped, so a query holds at most
/// [`LOG_CHUNKS_IN_FLIGHT`] chunks of rows at once whatever its candidate count, and a
/// `max_logs` cap stops reading once the chunk that crossed it is reached.
pub const LOG_BLOCKS_PER_READ: usize = 32;

/// Chunks of [`LOG_BLOCKS_PER_READ`] candidate blocks a log query reads at once; their logs are
/// still taken in block order.
pub const LOG_CHUNKS_IN_FLIGHT: usize = 4;

/// Default time a request may start from the highest marker an earlier request read (see
/// [`ReaderLimits::head_ttl`]).
pub const DEFAULT_HEAD_TTL: Duration = Duration::from_secs(1);

/// Reader limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderLimits {
    /// Maximum address plus topic alternatives in one log query.
    pub max_log_alternatives: usize,
    /// Maximum candidate blocks in one log query.
    pub max_log_candidates: usize,
    /// Byte budget of the cross-request cache ([`ReadCache`]); 0 caches nothing.
    pub cache_bytes: usize,
    /// How long after one request read the highest marker later requests start from it
    /// instead of reading it again (see [`ArchiveHead`]); zero reads it in every request.
    pub head_ttl: Duration,
    /// Blocks after the base block whose changesets one execution prefetches, within its byte
    /// budget (see [`ExecutionState`]).
    pub prefetch_blocks: u64,
}

impl Default for ReaderLimits {
    fn default() -> Self {
        Self {
            max_log_alternatives: DEFAULT_MAX_LOG_ALTERNATIVES,
            max_log_candidates: DEFAULT_MAX_LOG_CANDIDATES,
            cache_bytes: DEFAULT_CACHE_BYTES,
            head_ttl: DEFAULT_HEAD_TTL,
            prefetch_blocks: DEFAULT_PREFETCH_BLOCKS,
        }
    }
}

/// The highest marker as a request last read it, which requests begun within
/// [`ReaderLimits::head_ttl`] start from without a store call.
///
/// Starting from a head up to `head_ttl` old is safe: the head only moves forward by whole
/// segments, everything at or below it stays published, and a node keeps more than a segment
/// of history above the archive head, so a block above a slightly old head is still on the
/// node. A request that needs a block above it fails with [`ArchiveError::NotArchived`]
/// and is rerun from a fresh head ([`ArchiveReader::begin_fresh`]); a hash locator missing
/// below it is looked up in the segments published since ([`ArchiveReader::locate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveHead {
    /// When it was read.
    pub read_at: Instant,
    /// The highest marker, `None` when nothing is published.
    pub highest: Option<HighestMarker>,
    /// The store sequence at which its segment was first seen: the fixed read floor of every
    /// session that relies on it (see [`ArchiveStore::fixed_session`]).
    pub floor: Option<u64>,
}

/// The archive's extent as resolved at the start of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveSnapshot {
    /// Highest published segment.
    pub highest_segment: u64,
    /// Its marker.
    pub marker: SegmentMarker,
    /// Earliest served segment.
    pub earliest_segment: u64,
}

/// One read request: a session, the snapshot it runs at, and the lowest block the request
/// touched.
#[derive(Debug)]
pub struct ArchiveRequest<Sess> {
    /// Store session shared by every read of the request.
    pub session: Sess,
    /// Archive extent, `None` when no segment is published.
    pub snapshot: Option<ArchiveSnapshot>,
    /// Lowest block read, `u64::MAX` before any read.
    pub lowest_block: AtomicU64,
    /// Header hashes of segments verified by linkage in this request.
    pub segment_hashes: Mutex<HashMap<u64, Arc<Vec<B256>>>>,
    /// Whether the snapshot came from an earlier request's [`ArchiveHead`].
    pub cached_head: bool,
}

impl<Sess> ArchiveRequest<Sess> {
    /// Records that the request read block `number`.
    pub fn touch(&self, number: u64) {
        self.lowest_block.fetch_min(number, Ordering::Relaxed);
    }
}

/// A decoded changeset row type: the account or storage changes of one block, sorted by key.
pub trait ChangeRow: Sized + Send + Sync + 'static {
    /// Family the rows are stored in.
    const FAMILY: Family;

    /// Decodes one block's row.
    fn decode(raw: &[u8]) -> Result<Vec<Self>, ArchiveError>;

    /// The reader cache's key for block `block`'s row.
    fn cache_key(block: u64) -> CacheKey;

    /// Wraps a row for the reader cache.
    fn entry(row: Arc<Vec<Self>>) -> CacheEntry;

    /// The row held by a cache entry of this family.
    fn from_entry(entry: CacheEntry) -> Option<Arc<Vec<Self>>>;

    /// Estimated resident bytes of `row`, including its cache entry.
    fn bytes(row: &[Self]) -> usize {
        row.len().saturating_mul(size_of::<Self>()).saturating_add(CACHE_ENTRY_OVERHEAD)
    }
}

impl ChangeRow for AccountChange {
    const FAMILY: Family = Family::AccountChanges;

    fn decode(raw: &[u8]) -> Result<Vec<Self>, ArchiveError> {
        BlockCodec::decode_account_changes(raw)
    }

    fn cache_key(block: u64) -> CacheKey {
        CacheKey::AccountChanges(block)
    }

    fn entry(row: Arc<Vec<Self>>) -> CacheEntry {
        CacheEntry::AccountChanges(row)
    }

    fn from_entry(entry: CacheEntry) -> Option<Arc<Vec<Self>>> {
        match entry {
            CacheEntry::AccountChanges(row) => Some(row),
            _ => None,
        }
    }
}

impl ChangeRow for StorageChange {
    const FAMILY: Family = Family::StorageChanges;

    fn decode(raw: &[u8]) -> Result<Vec<Self>, ArchiveError> {
        BlockCodec::decode_storage_changes(raw)
    }

    fn cache_key(block: u64) -> CacheKey {
        CacheKey::StorageChanges(block)
    }

    fn entry(row: Arc<Vec<Self>>) -> CacheEntry {
        CacheEntry::StorageChanges(row)
    }

    fn from_entry(entry: CacheEntry) -> Option<Arc<Vec<Self>>> {
        match entry {
            CacheEntry::StorageChanges(row) => Some(row),
            _ => None,
        }
    }
}

/// One family's changeset rows of blocks `base + 1..=frontier`, prefetched for an execution
/// over the state at the end of `base`, in block order. The earliest row holding a key is the
/// key's first change after `base`, so its before-value there is the key's value at the end of
/// `base`. A key absent from every row did not change in `base + 1..=frontier`, so its first
/// change after `base` is its first change after `frontier`.
#[derive(Debug, Clone)]
pub struct ChangesetWindow<T> {
    /// Last block of the contiguous, fully decoded prefix; `base` when none was admitted.
    pub frontier: u64,
    /// Rows of blocks `base + 1..=frontier`, each sorted by key.
    pub rows: Vec<Arc<Vec<T>>>,
}

impl<T> ChangesetWindow<T> {
    /// A window that proves nothing past `base`.
    pub const fn empty(base: u64) -> Self {
        Self { frontier: base, rows: Vec::new() }
    }

    /// The change of the earliest row whose entry `probe` finds (`probe` orders an entry
    /// against the wanted key, as for [`slice::binary_search_by`]).
    pub fn find(&self, probe: impl Fn(&T) -> std::cmp::Ordering) -> Option<&T> {
        self.rows.iter().find_map(|row| row.binary_search_by(&probe).ok().map(|index| &row[index]))
    }
}

/// Estimated bookkeeping bytes of one reader cache entry (LRU node, key and value header).
pub const CACHE_ENTRY_OVERHEAD: usize = 128;

/// Key of an entry of the reader's cross-request cache. Every entry describes published
/// segments, which are immutable, so an entry never goes stale; it is only evicted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheKey {
    /// What a state key's posting rows say about a range of segments.
    Postings(StateKey),
    /// Decoded account changeset row of a block.
    AccountChanges(u64),
    /// Decoded storage changeset row of a block.
    StorageChanges(u64),
    /// Verified header hash of a block.
    HeaderHash(u64),
    /// Locator row of a hash in a locator family, as stored; callers verify what it points at.
    Locator(Family, B256),
    /// A block read and verified by [`ArchiveReader::block_in`].
    Block(u64),
}

/// Value of a reader cache entry.
#[derive(Debug, Clone)]
pub enum CacheEntry {
    /// See [`CacheKey::Postings`].
    Postings(Arc<KeyPostings>),
    /// See [`CacheKey::AccountChanges`].
    AccountChanges(Arc<Vec<AccountChange>>),
    /// See [`CacheKey::StorageChanges`].
    StorageChanges(Arc<Vec<StorageChange>>),
    /// See [`CacheKey::HeaderHash`].
    HeaderHash(B256),
    /// See [`CacheKey::Locator`]: the locator's segment and value.
    Locator(u64, Bytes),
    /// See [`CacheKey::Block`].
    Block(Arc<ArchivedBlock>),
}

/// A state key's postings over segments `from..=to`: the key changed in exactly the blocks of
/// `postings` there, and in no other block of those segments. A segment without a posting
/// row is absent. Published segments never change, so this stays true for later requests; a
/// request whose archive head is below `to` uses it only up to its head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPostings {
    /// First segment covered.
    pub from: u64,
    /// Last segment covered.
    pub to: u64,
    /// Posting of each covered segment that has one, ascending by segment.
    pub postings: Vec<(u64, OffsetSet)>,
}

impl KeyPostings {
    /// The first block `c` with `block < c` and `seg(c) ≤ min(to, highest_segment)` where the
    /// key changed. The caller ensures `from ≤ seg(block)`.
    pub fn first_change_after(
        &self,
        config: &ArchiveConfig,
        block: u64,
        highest_segment: u64,
    ) -> Option<u64> {
        let last = self.to.min(highest_segment);
        self.postings.iter().filter(|(segment, _)| *segment <= last).find_map(|(segment, set)| {
            let first = config.first_block(*segment);
            set.iter().map(|o| first + u64::from(o)).find(|c| *c > block)
        })
    }

    /// `self` and `newer` together when their segment ranges overlap or touch; otherwise
    /// `newer` alone.
    pub fn merge(&self, newer: Self) -> Self {
        if newer.from > self.to.saturating_add(1) || self.from > newer.to.saturating_add(1) {
            return newer;
        }
        let mut postings: BTreeMap<u64, OffsetSet> = self.postings.iter().cloned().collect();
        postings.extend(newer.postings);
        Self {
            from: self.from.min(newer.from),
            to: self.to.max(newer.to),
            postings: postings.into_iter().collect(),
        }
    }

    /// Estimated resident bytes, including the cache entry.
    pub fn bytes(&self) -> usize {
        self.postings.iter().fold(CACHE_ENTRY_OVERHEAD, |sum, (_, set)| {
            sum.saturating_add(size_of::<(u64, OffsetSet)>() + set.bits.serialized_size())
        })
    }
}

/// The reader cache's entries and their estimated bytes.
#[derive(Debug)]
pub struct CacheEntries {
    /// Entries with their estimated bytes, least recently used first out.
    pub lru: LruCache<CacheKey, (CacheEntry, usize)>,
    /// Sum of the entries' estimated bytes.
    pub bytes: usize,
}

/// The reader's cross-request cache of decoded changeset rows, state postings and verified
/// header hashes, bounded by estimated bytes and evicted least recently used first. Budget 0
/// caches nothing.
#[derive(Debug)]
pub struct ReadCache {
    /// Byte budget.
    pub budget: usize,
    /// The entries.
    pub entries: Mutex<CacheEntries>,
}

impl ReadCache {
    /// An empty cache of `budget` bytes.
    pub fn new(budget: usize) -> Self {
        Self { budget, entries: Mutex::new(CacheEntries { lru: LruCache::unbounded(), bytes: 0 }) }
    }

    /// The entry at `key`, marked as recently used.
    pub fn get(&self, key: &CacheKey) -> Option<CacheEntry> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.lru.get(key).map(|(entry, _)| entry.clone())
    }

    /// Stores `entry` of estimated `bytes` at `key`, evicting the least recently used entries
    /// past the budget. An entry larger than the whole budget is not stored.
    pub fn insert(&self, key: CacheKey, entry: CacheEntry, bytes: usize) {
        if bytes > self.budget {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, old)) = entries.lru.put(key, (entry, bytes)) {
            entries.bytes -= old;
        }
        entries.bytes += bytes;
        while entries.bytes > self.budget {
            let Some((_, (_, evicted))) = entries.lru.pop_lru() else { break };
            entries.bytes -= evicted;
        }
    }
}

/// Request-local state of one execution over the state at the end of `base`: the changeset
/// rows of the blocks right after `base`, prefetched once, the node's verified archive head,
/// and the accounts it resolved. Built by [`ArchiveReader::prefetch_in`]; read through
/// [`ArchiveReader::account_at_cached`] and [`ArchiveReader::storage_at_cached`], which answer
/// exactly what [`ArchiveReader::account_at_in`] and [`ArchiveReader::storage_at_in`] answer.
#[derive(Debug)]
pub struct ExecutionState {
    /// Block whose post-state the execution reads.
    pub base: u64,
    /// Prefetched account changes.
    pub accounts: ChangesetWindow<AccountChange>,
    /// Prefetched storage changes.
    pub storage: ChangesetWindow<StorageChange>,
    /// The archive head once the node's hash at it matched the marker.
    pub node_head: std::sync::OnceLock<u64>,
    /// Accounts read outside the window, so a speculative read and the EVM's read of the same
    /// account share one lookup.
    pub accounts_read: ReadMemo<Address, Option<AccountInfo>>,
    /// Slots read outside the window, shared the same way.
    pub storage_read: ReadMemo<(Address, B256), U256>,
}

/// One lookup per key, shared by every reader of the key in an execution.
pub type ReadMemo<K, V> = Mutex<HashMap<K, Arc<OnceCell<V>>>>;

impl ExecutionState {
    /// State with no prefetched window.
    pub fn unprefetched(base: u64) -> Self {
        Self {
            base,
            accounts: ChangesetWindow::empty(base),
            storage: ChangesetWindow::empty(base),
            node_head: std::sync::OnceLock::new(),
            accounts_read: Mutex::default(),
            storage_read: Mutex::default(),
        }
    }

    /// The account at `base` if this state already holds it (in the window or resolved),
    /// without a read.
    pub fn known_account(&self, address: Address) -> Option<Option<AccountInfo>> {
        if let Some(change) = self.accounts.find(|c| c.address.cmp(&address)) {
            return Some(change.before);
        }
        let read = self.accounts_read.lock().unwrap_or_else(PoisonError::into_inner);
        read.get(&address).and_then(|cell| cell.get().copied())
    }

    /// The slot at `base` if this state already holds it, without a read.
    pub fn known_storage(&self, address: Address, slot: B256) -> Option<U256> {
        if let Some(change) = self.storage.find(|c| (c.address, c.slot).cmp(&(address, slot))) {
            return Some(change.before);
        }
        let read = self.storage_read.lock().unwrap_or_else(PoisonError::into_inner);
        read.get(&(address, slot)).and_then(|cell| cell.get().copied())
    }

    /// Estimated resident bytes of both windows' rows.
    pub fn window_bytes(&self) -> usize {
        let accounts = self.accounts.rows.iter().map(|row| AccountChange::bytes(row));
        let storage = self.storage.rows.iter().map(|row| StorageChange::bytes(row));
        accounts.chain(storage).sum()
    }
}

/// A verified block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedBlock {
    /// Block hash.
    pub hash: B256,
    /// Header.
    pub header: Header,
    /// Body.
    pub body: BlockBody,
    /// Receipts.
    pub receipts: Vec<BaseReceipt>,
    /// Senders.
    pub senders: Vec<Address>,
}

/// A verified transaction and its position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedTransaction {
    /// Block number.
    pub block_number: u64,
    /// Block hash.
    pub block_hash: B256,
    /// Index in the block.
    pub index: u32,
    /// Header of the block.
    pub header: Header,
    /// Transaction.
    pub transaction: BaseTxEnvelope,
}

/// A log query over `[from, to]`. An empty address list or topic position is a wildcard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogFilter {
    /// First block.
    pub from: u64,
    /// Last block.
    pub to: u64,
    /// Addresses, any of which matches.
    pub addresses: Vec<Address>,
    /// Topic alternatives per position.
    pub topics: [Vec<B256>; 4],
}

impl LogFilter {
    /// Whether `log` matches the filter exactly.
    pub fn matches(&self, log: &Log) -> bool {
        if !self.addresses.is_empty() && !self.addresses.contains(&log.address) {
            return false;
        }
        self.topics.iter().enumerate().all(|(position, alternatives)| {
            alternatives.is_empty()
                || log.topics().get(position).is_some_and(|topic| alternatives.contains(topic))
        })
    }

    /// Whether the filter has no address or topic constraint.
    pub fn is_wildcard(&self) -> bool {
        self.addresses.is_empty() && self.topics.iter().all(Vec::is_empty)
    }

    /// Address plus topic alternatives.
    pub fn alternatives(&self) -> usize {
        self.addresses.len() + self.topics.iter().map(Vec::len).sum::<usize>()
    }
}

/// A matching log with its position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedLog {
    /// Block number.
    pub block_number: u64,
    /// Block hash.
    pub block_hash: B256,
    /// Block timestamp.
    pub block_timestamp: u64,
    /// `BaseTime` millisecond timestamp, when the block carries one.
    pub block_timestamp_ms: Option<u64>,
    /// Transaction hash.
    pub transaction_hash: B256,
    /// Transaction index.
    pub transaction_index: u64,
    /// Log index within the block.
    pub log_index: u64,
    /// The log.
    pub log: Log,
}

/// Verified reader over an archive.
#[derive(Debug)]
pub struct ArchiveReader<S, N: ?Sized> {
    /// Archive handle.
    pub archive: ExowareArchive<S>,
    /// Stored config, checked against the node's identity.
    pub config: ArchiveConfig,
    /// Root and sender checks.
    pub verifier: BlockVerifier,
    /// Node state and canonical hashes.
    pub node: Arc<N>,
    /// Limits.
    pub limits: ReaderLimits,
    /// Decoded changeset rows, state postings and header hashes shared by every request.
    pub cache: ReadCache,
    /// The head the last fresh request read.
    pub head: Mutex<Option<ArchiveHead>>,
}

impl<S: ArchiveStore, N: NodeState + ?Sized> ArchiveReader<S, N> {
    /// Opens a reader. The stored config must name the node's chain id and genesis hash;
    /// otherwise the archive link is disabled.
    pub async fn open(
        archive: ExowareArchive<S>,
        verifier: BlockVerifier,
        node: Arc<N>,
        chain_id: u64,
        genesis_hash: B256,
        limits: ReaderLimits,
    ) -> Result<Self, ArchiveError> {
        let session = archive.store.session();
        let config =
            ExowareArchive::<S>::read_config(&session).await?.ok_or(ArchiveError::ConfigMissing)?;
        let mismatch = if config.chain_id != chain_id {
            Some(format!(
                "archive chain id {} differs from node chain id {chain_id}",
                config.chain_id
            ))
        } else if config.genesis_hash != genesis_hash {
            Some(format!(
                "archive genesis {} differs from node genesis {genesis_hash}",
                config.genesis_hash
            ))
        } else {
            None
        };
        if let Some(reason) = mismatch {
            ArchiveMetrics::link_disabled().set(1.0);
            error!(reason = %reason, "archive link disabled");
            return Err(ArchiveError::LinkDisabled { reason });
        }
        ArchiveMetrics::link_disabled().set(0.0);
        Ok(Self {
            archive,
            config,
            verifier,
            node,
            limits,
            cache: ReadCache::new(limits.cache_bytes),
            head: Mutex::default(),
        })
    }

    /// Starts a request: from the last head read if it is younger than
    /// [`ReaderLimits::head_ttl`], else from the highest marker read now
    /// ([`Self::begin_fresh`]).
    pub async fn begin(&self) -> Result<ArchiveRequest<S::Session>, ArchiveError> {
        let head = *self.head.lock().unwrap_or_else(PoisonError::into_inner);
        match head.filter(|head| head.read_at.elapsed() < self.limits.head_ttl) {
            Some(head) => {
                ArchiveMetrics::requests().increment(1);
                Ok(self.request_at(self.archive.store.fixed_session(head.floor), head, true))
            }
            None => self.begin_fresh().await,
        }
    }

    /// Starts a request from the highest marker read now, in a session floored at the last
    /// head's sequence, and makes it the reader's head.
    pub async fn begin_fresh(&self) -> Result<ArchiveRequest<S::Session>, ArchiveError> {
        ArchiveMetrics::requests().increment(1);
        let last = *self.head.lock().unwrap_or_else(PoisonError::into_inner);
        let session = self.archive.store.fixed_session(last.and_then(|head| head.floor));
        let highest = ExowareArchive::<S>::highest_marker(&session).await?;
        let floor = match last {
            Some(last) if last.highest.map(|h| h.segment) == highest.map(|h| h.segment) => {
                last.floor
            }
            _ => session.observed().max(last.and_then(|head| head.floor)),
        };
        let head = ArchiveHead { read_at: Instant::now(), highest, floor };
        *self.head.lock().unwrap_or_else(PoisonError::into_inner) = Some(head);
        Ok(self.request_at(session, head, false))
    }

    /// A request over `session` with `head` as its snapshot.
    pub fn request_at(
        &self,
        session: S::Session,
        head: ArchiveHead,
        cached_head: bool,
    ) -> ArchiveRequest<S::Session> {
        ArchiveRequest {
            session,
            snapshot: head.highest.map(|highest| ArchiveSnapshot {
                highest_segment: highest.segment,
                marker: highest.marker,
                earliest_segment: self.config.earliest_segment(Some(highest.segment)),
            }),
            lowest_block: AtomicU64::new(u64::MAX),
            segment_hashes: Mutex::default(),
            cached_head,
        }
    }

    /// Ends a request: with retention configured, rereads the highest marker in the request's
    /// session and fails with [`ArchiveError::Pruned`] if the retention window moved past a
    /// block the request read.
    /// Records verification faults.
    pub async fn conclude<T>(
        &self,
        request: &ArchiveRequest<S::Session>,
        result: Result<T, ArchiveError>,
    ) -> Result<T, ArchiveError> {
        let concluded = self.conclude_inner(request, result).await;
        ArchiveMetrics::request_store_reads().record(request.session.calls() as f64);
        concluded
    }

    /// [`Self::conclude`] before its store calls are recorded.
    pub async fn conclude_inner<T>(
        &self,
        request: &ArchiveRequest<S::Session>,
        result: Result<T, ArchiveError>,
    ) -> Result<T, ArchiveError> {
        let lowest = request.lowest_block.load(Ordering::Relaxed);
        // Without retention the earliest block never moves, and `check_range` already held
        // every touched block to it: the reread could not refuse anything.
        if lowest != u64::MAX && self.config.retain_segments.is_some() {
            let highest = ExowareArchive::<S>::highest_marker(&request.session).await?;
            let earliest =
                self.config.first_block(self.config.earliest_segment(highest.map(|h| h.segment)));
            if lowest < earliest {
                return Err(ArchiveError::Pruned { block: lowest, earliest });
            }
        }
        if let Err(ArchiveError::Unavailable { family, reason }) = &result {
            ArchiveMetrics::faults(family.name()).increment(1);
            warn!(family = family.name(), reason = %reason, "archive answer rejected");
        }
        result
    }

    /// Highest archived block of a request, if any.
    pub fn highest_block(&self, request: &ArchiveRequest<S::Session>) -> Option<u64> {
        request.snapshot.map(|s| self.config.last_block(s.highest_segment))
    }

    /// Checks that `number` is inside `[E·N, H]` and records it as touched.
    pub fn check_range(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<ArchiveSnapshot, ArchiveError> {
        let snapshot =
            request.snapshot.ok_or(ArchiveError::NotArchived { block: number, highest: None })?;
        let highest = self.config.last_block(snapshot.highest_segment);
        if number > highest {
            return Err(ArchiveError::NotArchived { block: number, highest: Some(highest) });
        }
        let earliest = self.config.first_block(snapshot.earliest_segment);
        if number < earliest {
            return Err(ArchiveError::Pruned { block: number, earliest });
        }
        request.touch(number);
        Ok(snapshot)
    }

    /// Maps a decode failure of stored data to an integrity fault.
    pub fn integrity(err: ArchiveError) -> ArchiveError {
        match err {
            ArchiveError::Decode { family, reason } => ArchiveError::Unavailable { family, reason },
            other => other,
        }
    }

    /// Fails with [`ArchiveError::Unavailable`] for a missing row inside `[E, H]`.
    pub fn require_row(
        value: Option<Bytes>,
        family: Family,
        number: u64,
    ) -> Result<Bytes, ArchiveError> {
        value.ok_or_else(|| {
            ArchiveError::unavailable(family, format!("row for block {number} is missing"))
        })
    }

    /// Requires block `number`'s `family` base row, read at `ArchiveKey::block(family, number)`,
    /// and completes it from its continuation parts. A base value shorter than
    /// [`crate::VALUE_PART_LEN`] is returned without another read; a missing or over-long part
    /// is [`ArchiveError::Unavailable`].
    pub async fn require_block_row(
        session: &S::Session,
        value: Option<Bytes>,
        family: Family,
        number: u64,
    ) -> Result<Bytes, ArchiveError> {
        let base = Self::require_row(value, family, number)?;
        Self::read_parts(session, ValueParts::default().assemble(family, number, base)?).await
    }

    /// Completes `assembly` with one range read of its remaining continuation parts, so a
    /// value of many parts costs one store call rather than one per part. Parts past the one
    /// that ends the value are ignored; a gap is [`ArchiveError::Unavailable`].
    pub async fn read_parts(
        session: &S::Session,
        mut assembly: PartAssembly,
    ) -> Result<Bytes, ArchiveError> {
        let Some(next) = assembly.next_part() else { return assembly.finish() };
        let (family, number) = (assembly.family, assembly.number);
        let rows = session
            .range(
                &ArchiveKey::block_part(family, number, next),
                &ArchiveKey::block_part(family, number, u16::MAX),
                usize::from(u16::MAX),
                RangeMode::Forward,
            )
            .await?;
        for (key, value) in rows {
            if assembly.next_part().is_none() {
                break;
            }
            let part = ArchiveKey::part(&key)
                .filter(|_| {
                    ArchiveKey::family(&key) == Some(family)
                        && ArchiveKey::number(&key) == Some(number)
                })
                .ok_or_else(|| {
                    ArchiveError::unavailable(family, "part range returned a foreign key")
                })?;
            assembly.push(part, &value)?;
        }
        assembly.finish()
    }

    /// Reads the `family` values of blocks `first..=last` with a range scan, reassembling
    /// continuation parts from the scan (and, for block `last`, by one range read past the scan's
    /// end). Returns `(block, value)` in block order; the caller checks for absent blocks. When
    /// no value continues, this is one range request of `last − first + 1` rows.
    pub async fn block_range_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        first: u64,
        last: u64,
    ) -> Result<Vec<(u64, Bytes)>, ArchiveError> {
        let start = ArchiveKey::block(family, first);
        let end = ArchiveKey::block(family, last);
        let page = (last - first + 1) as usize;
        let mut rows = request.session.range(&start, &end, page, RangeMode::Forward).await?;
        // Continuation parts take room in the page: read on while a full page stops short of
        // block `last`'s key.
        while rows.len() >= page && rows.last().is_some_and(|(key, _)| *key != end) {
            let mut from = rows.last().map(|(key, _)| key.to_vec()).unwrap_or_default();
            from.push(0);
            let more = request.session.range(&from.into(), &end, page, RangeMode::Forward).await?;
            if more.is_empty() {
                break;
            }
            rows.extend(more);
        }
        let parts = ValueParts::default();
        let mut out = Vec::with_capacity(page);
        let mut current: Option<PartAssembly> = None;
        for (key, value) in rows {
            let number = ArchiveKey::number(&key)
                .filter(|n| (first..=last).contains(n) && ArchiveKey::family(&key) == Some(family))
                .ok_or_else(|| {
                    ArchiveError::unavailable(family, "block range returned a foreign key")
                })?;
            match ArchiveKey::part(&key) {
                None => {
                    if let Some(done) = current.take() {
                        out.push((done.number, done.finish()?));
                    }
                    current = Some(parts.assemble(family, number, value)?);
                }
                Some(part) => match current.as_mut().filter(|a| a.number == number) {
                    Some(assembly) => assembly.push(part, &value)?,
                    None => {
                        return Err(ArchiveError::unavailable(
                            family,
                            format!("continuation part {part} of block {number} has no base row"),
                        ));
                    }
                },
            }
        }
        if let Some(assembly) = current {
            let number = assembly.number;
            out.push((number, Self::read_parts(&request.session, assembly).await?));
        }
        Ok(out)
    }

    /// Verifies a fetched header for block `number` and returns its hash: against the node's
    /// canonical hash when the node has it, else by linkage within the segment to the marker.
    pub async fn verify_header(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
        header: &Header,
    ) -> Result<B256, ArchiveError> {
        let hash = header.hash_slow();
        if header.number != number {
            return Err(ArchiveError::unavailable(
                Family::Header,
                format!("row for block {number} holds header {}", header.number),
            ));
        }
        let expected = match self.node.canonical_hash(number).await? {
            Some(canonical) => canonical,
            None => {
                let segment = self.config.segment_of(number);
                let hashes = self.segment_hashes(request, segment).await?;
                hashes[(number - self.config.first_block(segment)) as usize]
            }
        };
        if hash != expected {
            return Err(ArchiveError::unavailable(
                Family::Header,
                format!("header {number} hashes to {hash}, expected {expected}"),
            ));
        }
        Ok(hash)
    }

    /// Header hashes of `segment`, verified by parent linkage up to the segment's marker.
    pub async fn segment_hashes(
        &self,
        request: &ArchiveRequest<S::Session>,
        segment: u64,
    ) -> Result<Arc<Vec<B256>>, ArchiveError> {
        if let Some(hashes) =
            request.segment_hashes.lock().unwrap_or_else(PoisonError::into_inner).get(&segment)
        {
            return Ok(Arc::clone(hashes));
        }
        let marker = match request.snapshot {
            Some(s) if s.highest_segment == segment => s.marker,
            _ => {
                ExowareArchive::<S>::marker(&request.session, segment).await?.ok_or_else(|| {
                    ArchiveError::unavailable(
                        Family::Marker,
                        format!("marker {segment} is missing"),
                    )
                })?
            }
        };
        let first = self.config.first_block(segment);
        let last = self.config.last_block(segment);
        let rows = self.block_range_in(request, Family::Header, first, last).await?;
        if rows.len() as u64 != self.config.blocks_per_segment {
            return Err(ArchiveError::unavailable(
                Family::Header,
                format!(
                    "segment {segment} has {} of {} headers",
                    rows.len(),
                    self.config.blocks_per_segment
                ),
            ));
        }
        let headers = rows
            .iter()
            .map(|(_, value)| BlockCodec::decode_header(value))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Self::integrity)?;
        if headers.first().map(|h| h.number) != Some(first) {
            return Err(ArchiveError::unavailable(
                Family::Header,
                format!("segment {segment} starts at the wrong block"),
            ));
        }
        let hashes = Arc::new(BlockVerifier::verify_linkage(&headers, marker.last_hash)?);
        request
            .segment_hashes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(segment, Arc::clone(&hashes));
        Ok(hashes)
    }

    /// Reads and verifies the header of block `number`.
    pub async fn header_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<(Header, B256), ArchiveError> {
        self.check_range(request, number)?;
        let raw = request.session.get(&ArchiveKey::block(Family::Header, number)).await?;
        let header = BlockCodec::decode_header(
            &Self::require_block_row(&request.session, raw, Family::Header, number).await?,
        )
        .map_err(Self::integrity)?;
        let hash = self.verify_header(request, number, &header).await?;
        Ok((header, hash))
    }

    /// Reads and verifies header and body of block `number`, or takes them from a block
    /// [`Self::block_in`] cached.
    pub async fn body_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<(Header, B256, BlockBody), ArchiveError> {
        self.check_range(request, number)?;
        if let Some(CacheEntry::Block(block)) = self.cache.get(&CacheKey::Block(number)) {
            return Ok((block.header.clone(), block.hash, block.body.clone()));
        }
        let mut values = request
            .session
            .get_many(&[
                ArchiveKey::block(Family::Header, number),
                ArchiveKey::block(Family::Body, number),
            ])
            .await?
            .into_iter();
        let session = &request.session;
        let (header, body) = tokio::try_join!(
            Self::require_block_row(session, values.next().flatten(), Family::Header, number),
            Self::require_block_row(session, values.next().flatten(), Family::Body, number),
        )?;
        let header = BlockCodec::decode_header(&header).map_err(Self::integrity)?;
        let body = BlockCodec::decode_body(&body).map_err(Self::integrity)?;
        let hash = self.verify_header(request, number, &header).await?;
        self.verifier.verify_body(&header, &body)?;
        Ok((header, hash, body))
    }

    /// In the Regolith window, reads block `number`'s account changeset and checks every
    /// deposit nonce against it ([`BlockVerifier::verify_deposit_nonces`]); the receipt root
    /// does not cover that field.
    pub async fn verify_deposit_nonces_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        header: &Header,
        senders: &[Address],
        receipts: &[BaseReceipt],
    ) -> Result<(), ArchiveError> {
        if !self.verifier.deposit_nonce_uncovered(header.timestamp)
            || !receipts.iter().any(|r| matches!(r, BaseReceipt::Deposit(_)))
        {
            return Ok(());
        }
        let number = header.number;
        let raw = request.session.get(&ArchiveKey::block(Family::AccountChanges, number)).await?;
        let changes = BlockCodec::decode_account_changes(
            &Self::require_block_row(&request.session, raw, Family::AccountChanges, number).await?,
        )
        .map_err(Self::integrity)?;
        self.verifier.verify_deposit_nonces(header, senders, receipts, &changes)
    }

    /// Reads and verifies every block family of block `number` except the changesets, through
    /// the reader cache: a cached block skips both the reads and the verification.
    pub async fn block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<ArchivedBlock, ArchiveError> {
        self.check_range(request, number)?;
        let cache_key = CacheKey::Block(number);
        if let Some(CacheEntry::Block(block)) = self.cache.get(&cache_key) {
            return Ok(ArchivedBlock::clone(&block));
        }
        let families = [Family::Header, Family::Body, Family::Receipts, Family::Senders];
        let keys: Vec<Bytes> = families.iter().map(|f| ArchiveKey::block(*f, number)).collect();
        let values = request.session.get_many(&keys).await?;
        let rows =
            futures::future::try_join_all(families.iter().zip(values).map(|(family, value)| {
                Self::require_block_row(&request.session, value, *family, number)
            }))
            .await?;
        let header = BlockCodec::decode_header(&rows[0]).map_err(Self::integrity)?;
        let body = BlockCodec::decode_body(&rows[1]).map_err(Self::integrity)?;
        let receipts = BlockCodec::decode_receipts(&rows[2]).map_err(Self::integrity)?;
        let senders = BlockCodec::decode_senders(&rows[3]).map_err(Self::integrity)?;
        let hash = self.verify_header(request, number, &header).await?;
        self.verifier.verify_body(&header, &body)?;
        self.verifier.verify_receipts(&header, body.transactions.len(), &receipts)?;
        self.verifier.verify_senders(number, &body.transactions, &senders)?;
        self.verify_deposit_nonces_in(request, &header, &senders, &receipts).await?;
        let block = ArchivedBlock { hash, header, body, receipts, senders };
        // Decoded, the block takes about twice its stored bytes.
        let bytes = CACHE_ENTRY_OVERHEAD + 2 * rows.iter().map(Bytes::len).sum::<usize>();
        self.cache.insert(cache_key, CacheEntry::Block(Arc::new(block.clone())), bytes);
        Ok(block)
    }

    /// Reads and verifies the header, body and receipts of blocks `first..=last`, with one
    /// range read per family sent together. Senders are neither read nor checked.
    pub async fn blocks_with_receipts_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        first: u64,
        last: u64,
    ) -> Result<Vec<(Header, BlockBody, Vec<BaseReceipt>)>, ArchiveError> {
        self.check_range(request, first)?;
        self.check_range(request, last)?;
        let (headers, bodies, receipts) = tokio::try_join!(
            self.block_range_in(request, Family::Header, first, last),
            self.block_range_in(request, Family::Body, first, last),
            self.block_range_in(request, Family::Receipts, first, last),
        )?;
        let mut out = Vec::with_capacity((last - first + 1) as usize);
        for (number, ((header, body), receipts)) in
            (first..=last).zip(headers.into_iter().zip(bodies).zip(receipts))
        {
            for (family, found) in
                [(Family::Header, header.0), (Family::Body, body.0), (Family::Receipts, receipts.0)]
            {
                if found != number {
                    return Err(ArchiveError::unavailable(
                        family,
                        format!("row for block {number} is missing"),
                    ));
                }
            }
            let header = BlockCodec::decode_header(&header.1).map_err(Self::integrity)?;
            let body = BlockCodec::decode_body(&body.1).map_err(Self::integrity)?;
            let receipts = BlockCodec::decode_receipts(&receipts.1).map_err(Self::integrity)?;
            self.verify_header(request, number, &header).await?;
            self.verifier.verify_body(&header, &body)?;
            self.verifier.verify_receipts(&header, body.transactions.len(), &receipts)?;
            out.push((header, body, receipts));
        }
        if out.len() as u64 != last - first + 1 {
            let missing = first + out.len() as u64;
            return Err(ArchiveError::unavailable(
                Family::Header,
                format!("rows for block {missing} are missing"),
            ));
        }
        Ok(out)
    }

    /// Finds the locator row for `hash` in `family` within the snapshot's segment window.
    pub async fn locate(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        hash: B256,
    ) -> Result<Option<(u64, Bytes)>, ArchiveError> {
        let Some(snapshot) = request.snapshot else { return Ok(None) };
        // A hash's locator row never changes once published, so a cached one stands while
        // retention still holds its segment.
        let cache_key = CacheKey::Locator(family, hash);
        if let Some(CacheEntry::Locator(segment, value)) = self.cache.get(&cache_key)
            && segment >= snapshot.earliest_segment
        {
            // As on a miss: a prune during the request may have deleted what it points at.
            request.touch(self.config.first_block(segment));
            return Ok(Some((segment, value)));
        }
        let rows = request
            .session
            .range(
                &ArchiveKey::build(family, hash.as_slice(), snapshot.earliest_segment),
                &ArchiveKey::build(family, hash.as_slice(), snapshot.highest_segment),
                1,
                RangeMode::Forward,
            )
            .await?;
        let found = match rows.into_iter().next() {
            Some(row) => Some(row),
            None if request.cached_head => self.locate_past(request, family, hash).await?,
            None => None,
        };
        let Some((key, value)) = found else {
            // A prune after `begin` can delete the locator, turning a hit into a miss. Record
            // the whole searched window as touched so `conclude` rejects the miss if retention
            // advanced over it.
            request.touch(self.config.first_block(snapshot.earliest_segment));
            return Ok(None);
        };
        let segment = ArchiveKey::number(&key)
            .filter(|_| ArchiveKey::fields(&key) == Some(hash.as_slice()))
            .ok_or_else(|| {
                ArchiveError::unavailable(family, "locator range returned a foreign key")
            })?;
        let bytes = CACHE_ENTRY_OVERHEAD + value.len();
        self.cache.insert(cache_key, CacheEntry::Locator(segment, value.clone()), bytes);
        Ok(Some((segment, value)))
    }

    /// For a request started from a cached head: the locator row for `hash` in `family` in a
    /// segment published after that head, if any. The caller's read of its block then fails
    /// with [`ArchiveError::NotArchived`], which reruns the request from a fresh head.
    pub async fn locate_past(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        hash: B256,
    ) -> Result<Option<(Bytes, Bytes)>, ArchiveError> {
        let Some(snapshot) = request.snapshot else { return Ok(None) };
        let Some(highest) = ExowareArchive::<S>::highest_marker(&request.session)
            .await?
            .filter(|highest| highest.segment > snapshot.highest_segment)
        else {
            return Ok(None);
        };
        let rows = request
            .session
            .range(
                &ArchiveKey::build(family, hash.as_slice(), snapshot.highest_segment + 1),
                &ArchiveKey::build(family, hash.as_slice(), highest.segment),
                1,
                RangeMode::Forward,
            )
            .await?;
        Ok(rows.into_iter().next())
    }

    /// Decodes the block-hash locator for `hash` without reading the block: the block number
    /// the archive claims, before any header check. A caller that must tell "the archive knows
    /// this hash" from "the store failed first" treats `Some` as resolved.
    pub async fn locate_block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<u64>, ArchiveError> {
        let Some((segment, value)) = self.locate(request, Family::BlockHash, hash).await? else {
            return Ok(None);
        };
        let number = <[u8; 8]>::try_from(value.as_ref())
            .map(u64::from_be_bytes)
            .map_err(|_| ArchiveError::unavailable(Family::BlockHash, "bad locator value"))?;
        if self.config.segment_of(number) != segment {
            return Err(ArchiveError::unavailable(
                Family::BlockHash,
                "locator segment does not hold its block",
            ));
        }
        Ok(Some(number))
    }

    /// Verifies that block `number` hashes to `hash`, as a located block hash must.
    pub async fn verify_located_block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
        number: u64,
    ) -> Result<(), ArchiveError> {
        let (_, found) = self.header_in(request, number).await?;
        if found != hash {
            return Err(ArchiveError::unavailable(
                Family::BlockHash,
                format!("locator for {hash} points at block {number} with hash {found}"),
            ));
        }
        Ok(())
    }

    /// Resolves a block hash to its number, verifying the header hashes to `hash`.
    pub async fn block_number_by_hash_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<u64>, ArchiveError> {
        let Some(number) = self.locate_block_in(request, hash).await? else {
            return Ok(None);
        };
        self.verify_located_block_in(request, hash, number).await?;
        Ok(Some(number))
    }

    /// Resolves a transaction hash, verifying the transaction at the located position hashes
    /// to `hash`.
    pub async fn transaction_by_hash_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<ArchivedTransaction>, ArchiveError> {
        let Some((number, index)) = self.locate_transaction_in(request, hash).await? else {
            return Ok(None);
        };
        self.transaction_at_in(request, hash, number, index).await.map(Some)
    }

    /// Decodes the transaction-hash locator for `hash` without reading the block: the
    /// `(block, index)` the archive claims. `Some` means the archive knows the hash.
    pub async fn locate_transaction_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<(u64, u32)>, ArchiveError> {
        let Some((segment, value)) = self.locate(request, Family::TxHash, hash).await? else {
            return Ok(None);
        };
        if value.len() != 12 {
            return Err(ArchiveError::unavailable(Family::TxHash, "bad locator value"));
        }
        let number = u64::from_be_bytes(value[..8].try_into().expect("8 bytes"));
        let index = u32::from_be_bytes(value[8..].try_into().expect("4 bytes"));
        if self.config.segment_of(number) != segment {
            return Err(ArchiveError::unavailable(
                Family::TxHash,
                "locator segment does not hold its block",
            ));
        }
        Ok(Some((number, index)))
    }

    /// Reads the transaction a locator points at, verifying it hashes to `hash`.
    pub async fn transaction_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
        number: u64,
        index: u32,
    ) -> Result<ArchivedTransaction, ArchiveError> {
        let (header, block_hash, body) = self.body_in(request, number).await?;
        let transaction = body
            .transactions
            .into_iter()
            .nth(index as usize)
            .filter(|tx| tx.tx_hash() == hash)
            .ok_or_else(|| {
                ArchiveError::unavailable(Family::TxHash, format!("locator for {hash} points at block {number} index {index}, which holds another transaction"))
            })?;
        Ok(ArchivedTransaction { block_number: number, block_hash, index, header, transaction })
    }

    /// First block `c` with `block < c ≤ H` where `key` changed. Scans `seg(block)..=seg(H)`;
    /// only `seg(block)` may hold no qualifying offset.
    pub async fn first_change_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        key: &StateKey,
        block: u64,
    ) -> Result<Option<u64>, ArchiveError> {
        let snapshot = self.check_range(request, block)?;
        let highest = self.config.last_block(snapshot.highest_segment);
        let first_segment = self.config.segment_of(block);
        let rows = request
            .session
            .range(
                &ArchiveKey::state(key, first_segment),
                &ArchiveKey::state(key, snapshot.highest_segment),
                2,
                RangeMode::Forward,
            )
            .await?;
        let family = Family::StateHistory;
        for (row_key, value) in rows {
            let segment = ArchiveKey::number(&row_key)
                .filter(|s| (first_segment..=snapshot.highest_segment).contains(s))
                .filter(|_| ArchiveKey::fields(&row_key) == Some(&key.fields()[..]))
                .ok_or_else(|| {
                    ArchiveError::unavailable(family, "state range returned a foreign key")
                })?;
            let set = OffsetSet::decode(family, &value).map_err(Self::integrity)?;
            if set.is_empty() || set.iter().any(|o| u64::from(o) >= self.config.blocks_per_segment)
            {
                return Err(ArchiveError::unavailable(
                    family,
                    format!("invalid posting in segment {segment}"),
                ));
            }
            let first = self.config.first_block(segment);
            if let Some(change) =
                set.iter().map(|o| first + u64::from(o)).find(|c| *c > block && *c <= highest)
            {
                return Ok(Some(change));
            }
            if segment != first_segment {
                return Err(ArchiveError::unavailable(
                    family,
                    format!("posting in segment {segment} has no change after block {block}"),
                ));
            }
        }
        Ok(None)
    }

    /// Requires the node's hash of block `H` to equal the highest marker's `last_hash`, so
    /// that the node's state at `H` continues the archive's history.
    pub async fn require_node_at_highest(
        &self,
        request: &ArchiveRequest<S::Session>,
    ) -> Result<u64, ArchiveError> {
        let snapshot =
            request.snapshot.ok_or(ArchiveError::NotArchived { block: 0, highest: None })?;
        let highest = self.config.last_block(snapshot.highest_segment);
        ArchiveMetrics::node_head_checks().increment(1);
        let node_hash = self.node.canonical_hash(highest).await?;
        if node_hash != Some(snapshot.marker.last_hash) {
            return Err(ArchiveError::unavailable(
                Family::Marker,
                format!(
                    "node hash of block {highest} is {node_hash:?}, marker says {}",
                    snapshot.marker.last_hash
                ),
            ));
        }
        Ok(highest)
    }

    /// Account at the end of block `block`.
    pub async fn account_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        let Some(change) =
            self.first_change_in(request, &StateKey::account(address), block).await?
        else {
            let highest = self.require_node_at_highest(request).await?;
            ArchiveMetrics::node_state_reads().increment(1);
            return match self.node.account_at(highest, address).await {
                Err(ArchiveError::Local { .. }) if request.cached_head => {
                    let fresh = self.begin_fresh().await?;
                    Box::pin(self.account_at_in(&fresh, address, block)).await
                }
                result => result,
            };
        };
        let raw = request.session.get(&ArchiveKey::block(Family::AccountChanges, change)).await?;
        let changes = BlockCodec::decode_account_changes(
            &Self::require_block_row(&request.session, raw, Family::AccountChanges, change).await?,
        )
        .map_err(Self::integrity)?;
        let index = changes.binary_search_by_key(&address, |c| c.address).map_err(|_| {
            ArchiveError::unavailable(
                Family::AccountChanges,
                format!(
                    "block {change} is indexed as changing {address} but its changeset lacks it"
                ),
            )
        })?;
        Ok(changes[index].before)
    }

    /// Storage slot at the end of block `block`.
    pub async fn storage_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        slot: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        let key = StateKey::storage(address, slot);
        let Some(change) = self.first_change_in(request, &key, block).await? else {
            let highest = self.require_node_at_highest(request).await?;
            ArchiveMetrics::node_state_reads().increment(1);
            return match self.node.storage_at(highest, address, slot).await {
                Err(ArchiveError::Local { .. }) if request.cached_head => {
                    let fresh = self.begin_fresh().await?;
                    Box::pin(self.storage_at_in(&fresh, address, slot, block)).await
                }
                result => result,
            };
        };
        let raw = request.session.get(&ArchiveKey::block(Family::StorageChanges, change)).await?;
        let changes = BlockCodec::decode_storage_changes(
            &Self::require_block_row(&request.session, raw, Family::StorageChanges, change).await?,
        )
        .map_err(Self::integrity)?;
        let index = changes.binary_search_by_key(&(address, slot), |c| (c.address, c.slot)).map_err(|_| {
            ArchiveError::unavailable(
                Family::StorageChanges,
                format!("block {change} is indexed as changing {address} {slot} but its changeset lacks it"),
            )
        })?;
        Ok(changes[index].before)
    }

    /// [`Self::first_change_in`] through the reader cache. A key whose postings are cached
    /// over `seg(block)..=seg(H)` costs no store call; one cached up to an older head reads
    /// only the segments published since; any other reads `seg(block)..=seg(H)` as the point
    /// path does. What each read proves is cached for later requests.
    pub async fn first_change_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        key: &StateKey,
        block: u64,
    ) -> Result<Option<u64>, ArchiveError> {
        let snapshot = self.check_range(request, block)?;
        let highest = snapshot.highest_segment;
        let first_segment = self.config.segment_of(block);
        let cache_key = CacheKey::Postings(*key);
        let cached = match self.cache.get(&cache_key) {
            Some(CacheEntry::Postings(known)) => Some(known),
            _ => None,
        };
        // A cached range that starts at or before `seg(block)` and reaches it answers for its
        // segments; past them only newer segments are read.
        let scan_from = match &cached {
            Some(known) if known.from <= first_segment && first_segment <= known.to => {
                if let Some(change) = known.first_change_after(&self.config, block, highest) {
                    ArchiveMetrics::posting_cache_hits().increment(1);
                    return Ok(Some(change));
                }
                if known.to >= highest {
                    ArchiveMetrics::posting_cache_hits().increment(1);
                    return Ok(None);
                }
                known.to + 1
            }
            _ => first_segment,
        };
        let rows = request
            .session
            .range(
                &ArchiveKey::state(key, scan_from),
                &ArchiveKey::state(key, highest),
                2,
                RangeMode::Forward,
            )
            .await?;
        let family = Family::StateHistory;
        let mut postings = Vec::with_capacity(rows.len());
        for (row_key, value) in &rows {
            let segment = ArchiveKey::number(row_key)
                .filter(|s| (scan_from..=highest).contains(s))
                .filter(|_| ArchiveKey::fields(row_key) == Some(&key.fields()[..]))
                .filter(|s| postings.last().is_none_or(|(prev, _)| prev < s))
                .ok_or_else(|| {
                    ArchiveError::unavailable(family, "state range returned a foreign key")
                })?;
            let set = OffsetSet::decode(family, value).map_err(Self::integrity)?;
            if set.is_empty() || set.iter().any(|o| u64::from(o) >= self.config.blocks_per_segment)
            {
                return Err(ArchiveError::unavailable(
                    family,
                    format!("invalid posting in segment {segment}"),
                ));
            }
            postings.push((segment, set));
        }
        // Fewer rows than the limit means the scan saw every segment through H; a full answer
        // proves only the segments up to its last row.
        let to = if rows.len() < 2 { highest } else { postings[1].0 };
        let fresh = KeyPostings { from: scan_from, to, postings };
        // Both describe immutable segments, so any cached range that overlaps or touches the
        // new one extends it.
        let merged = match &cached {
            Some(old) => old.merge(fresh),
            None => fresh,
        };
        let change = merged.first_change_after(&self.config, block, highest);
        let bytes = merged.bytes();
        self.cache.insert(cache_key, CacheEntry::Postings(Arc::new(merged)), bytes);
        Ok(change)
    }

    /// The verified hash of block `number`'s archived header, through the reader cache.
    pub async fn header_hash_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<B256, ArchiveError> {
        self.check_range(request, number)?;
        let key = CacheKey::HeaderHash(number);
        if let Some(CacheEntry::HeaderHash(hash)) = self.cache.get(&key) {
            return Ok(hash);
        }
        let (_, hash) = self.header_in(request, number).await?;
        self.cache.insert(key, CacheEntry::HeaderHash(hash), CACHE_ENTRY_OVERHEAD);
        Ok(hash)
    }

    /// Prefetches, for an execution over the state at the end of `base`, the account and
    /// storage changesets of blocks `base + 1..=min(base + prefetch_blocks, H)`. Rows in the
    /// reader cache are used as they are; the rest of each family's window is one bounded
    /// range read, issued together. Each family's window is the contiguous prefix of rows that
    /// are present, complete in their base row, decodable and within `budget` (both families'
    /// rows together); the first row that is not ends it. A failed read, a missing, continued,
    /// corrupt or over-budget row never fails the execution: it only ends the window, and later
    /// reads of the keys it might hold take the lookup path. `budget` 0 prefetches nothing.
    pub async fn prefetch_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        base: u64,
        budget: usize,
    ) -> ExecutionState {
        let mut state = ExecutionState::unprefetched(base);
        let Some(highest) = self.highest_block(request) else { return state };
        let last = base.saturating_add(self.limits.prefetch_blocks).min(highest);
        if budget == 0 || last <= base || self.check_range(request, base).is_err() {
            return state;
        }
        let mut used = 0usize;
        let mut accounts = self.cached_window::<AccountChange>(base, last, &mut used, budget);
        let mut storage = self.cached_window::<StorageChange>(base, last, &mut used, budget);
        let remaining = budget.saturating_sub(used);
        let (account_rows, storage_rows) = tokio::join!(
            self.window_rest(request, &accounts, last, remaining),
            self.window_rest(request, &storage, last, remaining),
        );
        self.admit_rows(&mut accounts, account_rows, &mut used, budget);
        self.admit_rows(&mut storage, storage_rows, &mut used, budget);
        state.accounts = accounts;
        state.storage = storage;
        state
    }

    /// The window of `T` rows from the reader cache: the longest run of cached rows of blocks
    /// `base + 1, base + 2, …, last` within `budget`.
    pub fn cached_window<T: ChangeRow>(
        &self,
        base: u64,
        last: u64,
        used: &mut usize,
        budget: usize,
    ) -> ChangesetWindow<T> {
        let mut window = ChangesetWindow::empty(base);
        for block in base + 1..=last {
            let Some(row) = self.cache.get(&T::cache_key(block)).and_then(T::from_entry) else {
                break;
            };
            let cost = T::bytes(&row);
            if used.saturating_add(cost) > budget {
                break;
            }
            *used += cost;
            window.rows.push(row);
            window.frontier = block;
        }
        window
    }

    /// The base rows of `T` for blocks after `window`'s frontier through `last`, from one
    /// range read that stops once its values pass `budget` bytes, in key order; empty when the
    /// window already reaches `last` or the read fails. [`Self::admit_rows`] checks them.
    pub async fn window_rest<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        window: &ChangesetWindow<T>,
        last: u64,
        budget: usize,
    ) -> Vec<(Bytes, Bytes)> {
        if window.frontier >= last || budget == 0 {
            return Vec::new();
        }
        let family = T::FAMILY;
        let start = ArchiveKey::block(family, window.frontier + 1);
        let end = ArchiveKey::block(family, last);
        let limit = (last - window.frontier) as usize;
        match request.session.range_within(&start, &end, limit, budget).await {
            Ok((rows, _)) => rows,
            Err(err) => {
                debug!(family = family.name(), error = %err, "changeset prefetch failed");
                Vec::new()
            }
        }
    }

    /// Extends `window` with the longest prefix of `rows` that holds the base rows of its next
    /// blocks in turn, each complete in its base row, decodable, and keeping `used` within
    /// `budget`. Admitted rows are also offered to the reader cache.
    pub fn admit_rows<T: ChangeRow>(
        &self,
        window: &mut ChangesetWindow<T>,
        rows: Vec<(Bytes, Bytes)>,
        used: &mut usize,
        budget: usize,
    ) {
        for (key, value) in rows {
            let expected = window.frontier + 1;
            if ArchiveKey::family(&key) != Some(T::FAMILY)
                || ArchiveKey::part(&key).is_some()
                || ArchiveKey::number(&key) != Some(expected)
                || value.len() >= crate::VALUE_PART_LEN
            {
                break;
            }
            let Ok(row) = T::decode(&value) else { break };
            let cost = T::bytes(&row);
            if used.saturating_add(cost) > budget {
                break;
            }
            *used += cost;
            let row = Arc::new(row);
            self.cache.insert(T::cache_key(expected), T::entry(Arc::clone(&row)), cost);
            window.rows.push(row);
            window.frontier = expected;
        }
    }

    /// [`Self::account_at_in`] for an execution with prefetched `state` at `state.base`: a
    /// key in the account window is answered from it; any other takes the two-step lookup from
    /// the window's frontier through the reader cache, once per execution.
    pub async fn account_at_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.check_range(request, state.base)?;
        if let Some(change) = state.accounts.find(|c| c.address.cmp(&address)) {
            return Ok(change.before);
        }
        let cell = Arc::clone(
            state
                .accounts_read
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(address)
                .or_default(),
        );
        cell.get_or_try_init(|| async {
            let key = StateKey::account(address);
            let frontier = state.accounts.frontier;
            let Some(change) = self.first_change_cached(request, &key, frontier).await? else {
                let highest = self.node_head(request, state).await?;
                ArchiveMetrics::node_state_reads().increment(1);
                return match self.node.account_at(highest, address).await {
                    Err(ArchiveError::Local { .. }) if request.cached_head => {
                        let fresh = self.begin_fresh().await?;
                        Box::pin(self.account_at_in(&fresh, address, state.base)).await
                    }
                    result => result,
                };
            };
            let changes = self.changes_cached::<AccountChange>(request, change).await?;
            let index = changes.binary_search_by_key(&address, |c| c.address).map_err(|_| {
                ArchiveError::unavailable(
                    Family::AccountChanges,
                    format!(
                        "block {change} is indexed as changing {address} but its changeset \
                         lacks it"
                    ),
                )
            })?;
            Ok(changes[index].before)
        })
        .await
        .copied()
    }

    /// [`Self::storage_at_in`] for an execution with prefetched `state`, as
    /// [`Self::account_at_cached`].
    pub async fn storage_at_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        address: Address,
        slot: B256,
    ) -> Result<U256, ArchiveError> {
        self.check_range(request, state.base)?;
        if let Some(change) = state.storage.find(|c| (c.address, c.slot).cmp(&(address, slot))) {
            return Ok(change.before);
        }
        let cell = Arc::clone(
            state
                .storage_read
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry((address, slot))
                .or_default(),
        );
        cell.get_or_try_init(|| async {
            let key = StateKey::storage(address, slot);
            let frontier = state.storage.frontier;
            let Some(change) = self.first_change_cached(request, &key, frontier).await? else {
                let highest = self.node_head(request, state).await?;
                ArchiveMetrics::node_state_reads().increment(1);
                return match self.node.storage_at(highest, address, slot).await {
                    Err(ArchiveError::Local { .. }) if request.cached_head => {
                        let fresh = self.begin_fresh().await?;
                        Box::pin(self.storage_at_in(&fresh, address, slot, state.base)).await
                    }
                    result => result,
                };
            };
            let changes = self.changes_cached::<StorageChange>(request, change).await?;
            let index = changes
                .binary_search_by_key(&(address, slot), |c| (c.address, c.slot))
                .map_err(|_| {
                    ArchiveError::unavailable(
                        Family::StorageChanges,
                        format!(
                            "block {change} is indexed as changing {address} {slot} but its \
                             changeset lacks it"
                        ),
                    )
                })?;
            Ok(changes[index].before)
        })
        .await
        .copied()
    }

    /// The archive head, checked against the node's hash once per execution.
    pub async fn node_head(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
    ) -> Result<u64, ArchiveError> {
        if let Some(highest) = state.node_head.get() {
            return Ok(*highest);
        }
        let highest = self.require_node_at_highest(request).await?;
        Ok(*state.node_head.get_or_init(|| highest))
    }

    /// Block `block`'s `T` changes, from the reader cache or read and offered to it.
    pub async fn changes_cached<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        block: u64,
    ) -> Result<Arc<Vec<T>>, ArchiveError> {
        if let Some(row) = self.cache.get(&T::cache_key(block)).and_then(T::from_entry) {
            return Ok(row);
        }
        let family = T::FAMILY;
        let raw = request.session.get(&ArchiveKey::block(family, block)).await?;
        let raw = Self::require_block_row(&request.session, raw, family, block).await?;
        let row = Arc::new(T::decode(&raw).map_err(Self::integrity)?);
        self.cache.insert(T::cache_key(block), T::entry(Arc::clone(&row)), T::bytes(&row));
        Ok(row)
    }

    /// Code of `address` at the end of block `block`. A missing non-empty bytecode is an
    /// error, never empty code.
    pub async fn code_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        block: u64,
    ) -> Result<AlloyBytes, ArchiveError> {
        let state = ExecutionState::unprefetched(block);
        let Some(account) = self.account_at_cached(request, &state, address).await? else {
            return Ok(AlloyBytes::new());
        };
        if account.code_hash == KECCAK_EMPTY || account.code_hash == B256::ZERO {
            return Ok(AlloyBytes::new());
        }
        self.node.bytecode(account.code_hash).await?.ok_or_else(|| ArchiveError::Local {
            reason: format!("bytecode {} of {address} is missing", account.code_hash),
        })
    }

    /// Candidate blocks for `filter`: posting algebra per segment, or header blooms for a
    /// wildcard filter, clamped to `[from, to]`.
    pub async fn log_candidates_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
    ) -> Result<Vec<u64>, ArchiveError> {
        if filter.from > filter.to {
            return Err(ArchiveError::LimitExceeded { reason: "from is above to".to_string() });
        }
        self.check_range(request, filter.to)?;
        self.check_range(request, filter.from)?;
        if filter.alternatives() > self.limits.max_log_alternatives {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "{} address and topic alternatives, limit {}",
                    filter.alternatives(),
                    self.limits.max_log_alternatives
                ),
            });
        }
        let candidates = if filter.is_wildcard() {
            self.bloom_candidates(request, filter).await?
        } else {
            self.posting_candidates(request, filter).await?
        };
        if candidates.len() > self.limits.max_log_candidates {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "{} candidate blocks, limit {}",
                    candidates.len(),
                    self.limits.max_log_candidates
                ),
            });
        }
        Ok(candidates)
    }

    /// Wildcard candidates: blocks whose header bloom is non-empty. Headers are scanned in
    /// pages of [`HEADER_PAGE`] and the candidate cap is enforced as candidates accumulate, so a
    /// sparse range is not refused for its length alone.
    pub async fn bloom_candidates(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
    ) -> Result<Vec<u64>, ArchiveError> {
        let mut out = Vec::new();
        let mut start = filter.from;
        while start <= filter.to {
            let end = filter.to.min(start.saturating_add(HEADER_PAGE - 1));
            let span = end - start + 1;
            let rows = self.block_range_in(request, Family::Header, start, end).await?;
            if rows.len() as u64 != span {
                return Err(ArchiveError::unavailable(
                    Family::Header,
                    format!("{} of {span} headers present", rows.len()),
                ));
            }
            for (number, value) in rows {
                let header = BlockCodec::decode_header(&value).map_err(Self::integrity)?;
                if number != header.number {
                    return Err(ArchiveError::unavailable(
                        Family::Header,
                        "header row holds another block",
                    ));
                }
                if header.logs_bloom != Bloom::ZERO {
                    out.push(header.number);
                    if out.len() > self.limits.max_log_candidates {
                        return Err(ArchiveError::LimitExceeded {
                            reason: format!(
                                "more than {} candidate blocks",
                                self.limits.max_log_candidates
                            ),
                        });
                    }
                }
            }
            let Some(next) = end.checked_add(1) else { break };
            start = next;
        }
        Ok(out)
    }

    /// Reads every posting of one lookup field across segments `[from, to]`.
    pub async fn postings(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        fields: &[u8],
        segments: (u64, u64),
    ) -> Result<BTreeMap<u64, RoaringBitmap>, ArchiveError> {
        let rows = request
            .session
            .range(
                &ArchiveKey::build(family, fields, segments.0),
                &ArchiveKey::build(family, fields, segments.1),
                (segments.1 - segments.0 + 1) as usize,
                RangeMode::Forward,
            )
            .await?;
        let mut out = BTreeMap::new();
        for (key, value) in rows {
            let segment = ArchiveKey::number(&key)
                .filter(|s| (segments.0..=segments.1).contains(s))
                .filter(|_| ArchiveKey::fields(&key) == Some(fields))
                .ok_or_else(|| {
                    ArchiveError::unavailable(family, "posting range returned a foreign key")
                })?;
            let set = OffsetSet::decode(family, &value).map_err(Self::integrity)?;
            if set.is_empty() || set.iter().any(|o| u64::from(o) >= self.config.blocks_per_segment)
            {
                return Err(ArchiveError::unavailable(
                    family,
                    format!("invalid posting in segment {segment}"),
                ));
            }
            out.insert(segment, set.bits);
        }
        Ok(out)
    }

    /// Candidates from postings: `OR(addresses) AND OR(topics at p)` for each constrained `p`.
    pub async fn posting_candidates(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
    ) -> Result<Vec<u64>, ArchiveError> {
        let segments = (self.config.segment_of(filter.from), self.config.segment_of(filter.to));
        let mut groups: Vec<BTreeMap<u64, RoaringBitmap>> = Vec::new();
        if !filter.addresses.is_empty() {
            let mut union: BTreeMap<u64, RoaringBitmap> = BTreeMap::new();
            for address in &filter.addresses {
                for (segment, bits) in
                    self.postings(request, Family::LogAddress, address.as_slice(), segments).await?
                {
                    *union.entry(segment).or_default() |= bits;
                }
            }
            groups.push(union);
        }
        for (position, alternatives) in filter.topics.iter().enumerate() {
            if alternatives.is_empty() {
                continue;
            }
            let mut union: BTreeMap<u64, RoaringBitmap> = BTreeMap::new();
            for topic in alternatives {
                let mut fields = [0u8; 33];
                fields[0] = position as u8;
                fields[1..].copy_from_slice(topic.as_slice());
                for (segment, bits) in
                    self.postings(request, Family::LogTopic, &fields, segments).await?
                {
                    *union.entry(segment).or_default() |= bits;
                }
            }
            groups.push(union);
        }
        let mut out = Vec::new();
        let Some((first, rest)) = groups.split_first() else { return Ok(out) };
        for (segment, bits) in first {
            let mut bits = bits.clone();
            for group in rest {
                match group.get(segment) {
                    Some(other) => bits &= other,
                    None => bits.clear(),
                }
            }
            let base = self.config.first_block(*segment);
            out.extend(
                bits.iter()
                    .map(|o| base + u64::from(o))
                    .filter(|n| (filter.from..=filter.to).contains(n)),
            );
        }
        Ok(out)
    }

    /// Logs matching `filter`, exactly filtered on verified receipts. Candidates are read in
    /// chunks of [`LOG_BLOCKS_PER_READ`] blocks; with `max_logs`, a query whose matches exceed
    /// it fails with [`ArchiveError::TooManyLogs`] after the chunk that crossed it, without
    /// reading the rest.
    pub async fn logs_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        max_logs: Option<usize>,
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        self.logs_in_chunks(request, filter, max_logs, LOG_BLOCKS_PER_READ).await
    }

    /// [`Self::logs_in`] with `chunk_blocks` candidate blocks per `get_many` (at least one),
    /// [`LOG_CHUNKS_IN_FLIGHT`] chunks at a time.
    pub async fn logs_in_chunks(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        max_logs: Option<usize>,
        chunk_blocks: usize,
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        let candidates = self.log_candidates_in(request, filter).await?;
        let reads: Vec<_> = candidates
            .chunks(chunk_blocks.max(1))
            .map(|chunk| self.chunk_logs(request, filter, chunk))
            .collect();
        let mut chunks = futures::stream::iter(reads).buffered(LOG_CHUNKS_IN_FLIGHT);
        let mut out = Vec::new();
        while let Some(logs) = chunks.next().await {
            out.extend(logs?);
            if let Some(max) = max_logs
                && out.len() > max
            {
                return Err(ArchiveError::TooManyLogs { max, crossing: out[max].block_number });
            }
        }
        Ok(out)
    }

    /// Reads, verifies and filters the candidate blocks `chunk` in one `get_many`, returning
    /// their matching logs.
    pub async fn chunk_logs(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        chunk: &[u64],
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        let mut out = Vec::new();
        let families = [Family::Header, Family::Body, Family::Receipts];
        let keys: Vec<Bytes> = chunk
            .iter()
            .flat_map(|n| families.iter().map(move |f| ArchiveKey::block(*f, *n)))
            .collect();
        let values = request.session.get_many(&keys).await?;
        for (number, rows) in chunk.iter().zip(values.chunks_exact(families.len())) {
            let number = *number;
            let session = &request.session;
            let header = BlockCodec::decode_header(
                &Self::require_block_row(session, rows[0].clone(), Family::Header, number).await?,
            )
            .map_err(Self::integrity)?;
            let body = BlockCodec::decode_body(
                &Self::require_block_row(session, rows[1].clone(), Family::Body, number).await?,
            )
            .map_err(Self::integrity)?;
            let receipts = BlockCodec::decode_receipts(
                &Self::require_block_row(session, rows[2].clone(), Family::Receipts, number)
                    .await?,
            )
            .map_err(Self::integrity)?;
            let block_hash = self.verify_header(request, number, &header).await?;
            self.verifier.verify_body(&header, &body)?;
            self.verifier.verify_receipts(&header, body.transactions.len(), &receipts)?;
            let block_timestamp_ms = BaseTimeUpdateTx::extract_timestamp_ms(
                &body.transactions,
                number,
                header.timestamp,
            )
            .ok();
            let mut log_index = 0;
            for (tx_index, (tx, receipt)) in body.transactions.iter().zip(&receipts).enumerate() {
                for log in &receipt.as_receipt().logs {
                    if filter.matches(log) {
                        out.push(ArchivedLog {
                            block_number: number,
                            block_hash,
                            block_timestamp: header.timestamp,
                            block_timestamp_ms,
                            transaction_hash: tx.tx_hash(),
                            transaction_index: tx_index as u64,
                            log_index,
                            log: log.clone(),
                        });
                    }
                    log_index += 1;
                }
            }
        }
        Ok(out)
    }

    /// Reads and verifies block `number` in its own request.
    pub async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError> {
        let request = self.begin().await?;
        let result = self.block_in(&request, number).await;
        self.conclude(&request, result).await
    }

    /// Reads and verifies the header of block `number` in its own request.
    pub async fn header(&self, number: u64) -> Result<(Header, B256), ArchiveError> {
        let request = self.begin().await?;
        let result = self.header_in(&request, number).await;
        self.conclude(&request, result).await
    }

    /// Resolves a block hash in its own request.
    pub async fn block_number_by_hash(&self, hash: B256) -> Result<Option<u64>, ArchiveError> {
        let request = self.begin().await?;
        let result = self.block_number_by_hash_in(&request, hash).await;
        self.conclude(&request, result).await
    }

    /// Resolves a transaction hash in its own request.
    pub async fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> Result<Option<ArchivedTransaction>, ArchiveError> {
        let request = self.begin().await?;
        let result = self.transaction_by_hash_in(&request, hash).await;
        self.conclude(&request, result).await
    }

    /// Account at the end of block `block`, in its own request.
    pub async fn account_at(
        &self,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        let request = self.begin().await?;
        let result = self.account_at_in(&request, address, block).await;
        self.conclude(&request, result).await
    }

    /// Storage slot at the end of block `block`, in its own request.
    pub async fn storage_at(
        &self,
        address: Address,
        slot: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        let request = self.begin().await?;
        let result = self.storage_at_in(&request, address, slot, block).await;
        self.conclude(&request, result).await
    }

    /// Code at the end of block `block`, in its own request.
    pub async fn code_at(&self, address: Address, block: u64) -> Result<AlloyBytes, ArchiveError> {
        let request = self.begin().await?;
        let result = self.code_at_in(&request, address, block).await;
        self.conclude(&request, result).await
    }

    /// Logs matching `filter`, in their own request.
    pub async fn logs(&self, filter: &LogFilter) -> Result<Vec<ArchivedLog>, ArchiveError> {
        let request = self.begin().await?;
        let result = self.logs_in(&request, filter, None).await;
        self.conclude(&request, result).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AuditFinding, BlockCodec, BlockData, ExowareSession, ExowareStore, SegmentAuditor,
        test_utils::{
            CONTRACT_CODE, ChainFixture, FaultyStore, FixtureNode, SPARSE_BLOCKS, SPARSE_SLOT,
            TEST_N, TEST_TIMEOUT, TestSimulator, dump, publish_through, publisher, reader,
            reader_with,
        },
    };

    /// Runs `fut` under the per-test network budget.
    async fn bounded<F: std::future::Future>(fut: F) -> F::Output {
        tokio::time::timeout(TEST_TIMEOUT, fut).await.expect("test timed out")
    }

    /// A block range scan reassembles values from continuation parts in the scan, pages on
    /// when parts fill the page, and reads the parts of the last block past the scan's end.
    #[tokio::test(flavor = "multi_thread")]
    async fn block_range_reassembles_parts() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-range-parts/", &config).await;
            let full = Bytes::from(vec![7u8; crate::VALUE_PART_LEN]);
            let values: [(u64, Vec<Bytes>); 3] = [
                (10, vec![full.clone(), Bytes::from_static(b"ten")]),
                (11, vec![Bytes::from_static(b"eleven")]),
                (12, vec![full.clone(), full.clone(), Bytes::new()]),
            ];
            for (number, parts) in &values {
                for (part, value) in parts.iter().enumerate() {
                    let key = if part == 0 {
                        ArchiveKey::block(Family::Body, *number)
                    } else {
                        ArchiveKey::block_part(Family::Body, *number, part as u16)
                    };
                    archive.store.put(&[(key, value.clone())]).await.unwrap();
                }
            }
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            assert_eq!(faulty.take_gets(), vec![ArchiveKey::config()], "open reads the config");
            let request = r.begin().await.unwrap();
            let found = r.block_range_in(&request, Family::Body, 10, 12).await.unwrap();
            let expected: Vec<(u64, Bytes)> =
                values.iter().map(|(n, parts)| (*n, Bytes::from(parts.concat()))).collect();
            assert_eq!(found.len(), 3, "three blocks");
            assert!(found == expected, "every value reassembled byte for byte");
            assert!(faulty.take_gets().is_empty(), "the last block's parts come in one range read");
            let short = r.block_range_in(&request, Family::Body, 11, 11).await.unwrap();
            assert_eq!(short, vec![(11, Bytes::from_static(b"eleven"))], "a single short value");
            assert!(faulty.take_gets().is_empty(), "a short value needs no part read");
        })
        .await;
    }

    /// Publishes segments 0..=3 (H = 31) of the standard fixture into `namespace`.
    async fn published(
        sim: &TestSimulator,
        namespace: &str,
    ) -> (Arc<ChainFixture>, ExowareArchive<ExowareStore>) {
        let fixture = Arc::new(ChainFixture::standard());
        let config = fixture.config(TEST_N, 0, None);
        let archive = sim.archive(namespace, &config).await;
        publish_through(&archive, &fixture, config, 3).await;
        (fixture, archive)
    }

    /// Test 8: an overwritten receipts row fails the root check and the audit flags its
    /// segment; a tampered header fails linkage when the node no longer has the hash.
    #[tokio::test(flavor = "multi_thread")]
    async fn overwritten_rows_are_detected() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t8/").await;
            let foreign = BlockCodec::encode_receipts(&fixture.blocks[11].receipts);
            archive
                .store
                .put(&[(ArchiveKey::block(Family::Receipts, 10), Bytes::from(foreign))])
                .await
                .unwrap();
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            assert!(
                matches!(
                    r.block(10).await,
                    Err(ArchiveError::Unavailable { family: Family::Receipts, .. })
                ),
                "overwritten receipts rejected"
            );
            let filter =
                LogFilter { from: 10, to: 10, addresses: vec![], topics: Default::default() };
            assert!(
                matches!(
                    r.logs(&filter).await,
                    Err(ArchiveError::Unavailable { family: Family::Receipts, .. })
                ),
                "logs too"
            );
            let auditor = SegmentAuditor::new(archive.clone(), r.config, fixture.verifier());
            let report = auditor.audit_segment(1).await.unwrap();
            assert_eq!(report.findings.len(), 1, "one finding: {:?}", report.findings);
            assert!(
                matches!(&report.findings[0], AuditFinding::BlockInvalid { block: 10, .. }),
                "block 10 flagged"
            );
            assert!(auditor.audit_segment(0).await.unwrap().is_clean(), "segment 0 is clean");
            assert_eq!(
                auditor.audit_segment(9).await.unwrap().findings,
                vec![AuditFinding::MarkerMissing],
                "unpublished"
            );

            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.headers_from = 100;
            let r = reader(archive.clone(), node).await;
            assert_eq!(
                r.header(20).await.unwrap().1,
                fixture.blocks[20].hash(),
                "linkage verifies without node hashes"
            );
            let mut header = fixture.blocks[19].header.clone();
            header.extra_data = AlloyBytes::from_static(b"forged");
            archive
                .store
                .put(&[(
                    ArchiveKey::block(Family::Header, 19),
                    Bytes::from(BlockCodec::encode_header(&header)),
                )])
                .await
                .unwrap();
            assert!(
                matches!(
                    r.header(20).await,
                    Err(ArchiveError::Unavailable { family: Family::Header, .. })
                ),
                "forged parent breaks linkage"
            );
        })
        .await;
    }

    /// Test 10 / A6: state reads at a change, before a change at the next segment's offset 0,
    /// before a change at H, and with the next change at H + 1 (delegated to the node).
    #[tokio::test(flavor = "multi_thread")]
    async fn state_reads_follow_first_change() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t10/").await;
            assert_eq!(SPARSE_BLOCKS, [8, 12, 31, 32], "cases below assume these change blocks");
            // The node serves state only at H = 31, so a read delegated at the requested
            // block fails instead of returning the oracle's value.
            let node =
                FixtureNode { state_only_at: Some(31), ..FixtureNode::new(Arc::clone(&fixture)) };
            let state_reads = Arc::clone(&node.state_reads);
            let r = reader(archive.clone(), node).await;
            let sparse = fixture.sparse;
            let slot_owner = fixture.contracts[1];
            for (block, case, node_reads) in [
                (7, "change at next segment offset 0", vec![]),
                (8, "change at B", vec![]),
                (12, "next change at H", vec![]),
                (20, "no posting in seg(B), change at H", vec![]),
                (31, "B = H, next change at H + 1: node at H", vec![31, 31]),
            ] {
                let state = &fixture.states[block as usize];
                assert_eq!(
                    r.account_at(sparse, block).await.unwrap(),
                    state.accounts.get(&sparse).copied(),
                    "account: {case}"
                );
                assert_eq!(
                    r.storage_at(slot_owner, SPARSE_SLOT, block).await.unwrap(),
                    state.storage.get(&(slot_owner, SPARSE_SLOT)).copied().unwrap_or_default(),
                    "storage: {case}"
                );
                assert_eq!(
                    std::mem::take(&mut *state_reads.lock().unwrap()),
                    node_reads,
                    "node state reads: {case}"
                );
            }
            assert_ne!(
                fixture.states[20].accounts.get(&sparse),
                fixture.states[31].accounts.get(&sparse),
                "B = 20 must come from the archive, not the node's state at H"
            );
            let request = r.begin().await.unwrap();
            assert_eq!(
                r.first_change_in(&request, &StateKey::account(sparse), 8).await.unwrap(),
                Some(12),
                "first change after 8"
            );
            assert_eq!(
                r.first_change_in(&request, &StateKey::account(sparse), 7).await.unwrap(),
                Some(8),
                "offset 0 of segment 1"
            );
            assert_eq!(
                r.first_change_in(&request, &StateKey::account(sparse), 31).await.unwrap(),
                None,
                "32 is beyond H"
            );
            assert_eq!(
                r.code_at(fixture.contracts[0], 10).await.unwrap(),
                AlloyBytes::from_static(&CONTRACT_CODE),
                "code"
            );
            assert_eq!(
                r.code_at(fixture.recipient, 10).await.unwrap(),
                AlloyBytes::new(),
                "no code"
            );
            assert_eq!(
                r.account_at(sparse, 33).await.unwrap_err(),
                ArchiveError::NotArchived { block: 33, highest: Some(31) },
                "B > H"
            );

            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.headers_from = 32;
            let r = reader(archive.clone(), node).await;
            assert!(
                matches!(
                    r.account_at(sparse, 31).await,
                    Err(ArchiveError::Unavailable { family: Family::Marker, .. })
                ),
                "node fallback requires the node's hash at H to match the marker"
            );

            let config = fixture.config(TEST_N, 0, Some(2));
            let retained = sim.archive("t10-retain/", &config).await;
            publish_through(&retained, &fixture, config, 3).await;
            let r = reader(retained, FixtureNode::new(Arc::clone(&fixture))).await;
            assert_eq!(
                r.account_at(sparse, 3).await.unwrap_err(),
                ArchiveError::Pruned { block: 3, earliest: 16 },
                "B < E"
            );
        })
        .await;
    }

    /// Test 11: address and topic algebra, a cross-log false positive excluded by the exact
    /// filter, wildcard filters via header blooms, and limits.
    #[tokio::test(flavor = "multi_thread")]
    async fn log_queries() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t11/").await;
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            let [c0, c1, c2] = fixture.contracts;
            let [e0, _] = fixture.events;
            let filters = [
                LogFilter {
                    from: 1,
                    to: 31,
                    addresses: vec![c0],
                    topics: [vec![e0], vec![], vec![], vec![]],
                },
                LogFilter { from: 3, to: 29, addresses: vec![c1, c2], topics: Default::default() },
                LogFilter {
                    from: 0,
                    to: 31,
                    addresses: vec![],
                    topics: [vec![], vec![B256::from(U256::from(10))], vec![], vec![]],
                },
                LogFilter { from: 0, to: 31, addresses: vec![], topics: Default::default() },
                LogFilter {
                    from: 9,
                    to: 9,
                    addresses: vec![c2],
                    topics: [vec![], vec![B256::from(U256::from(10))], vec![], vec![]],
                },
            ];
            for filter in &filters {
                let got: Vec<_> = r
                    .logs(filter)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|l| (l.block_number, l.log_index, l.log))
                    .collect();
                let expected = fixture.expected_logs(filter);
                assert_eq!(got, expected, "filter {filter:?}");
            }
            assert_eq!(
                fixture.expected_logs(&filters[2]).len(),
                2,
                "topic 1 = 10 matches both logs of block 10"
            );
            assert!(
                fixture.expected_logs(&filters[4]).is_empty(),
                "disjoint filter matches nothing"
            );

            let request = r.begin().await.unwrap();
            let candidates = r.log_candidates_in(&request, &filters[0]).await.unwrap();
            // Posting algebra per block: some log from c0 and some log with topic0 e0, not
            // necessarily the same log.
            let oracle: Vec<u64> = fixture.blocks[1..32]
                .iter()
                .filter(|b| {
                    let logs = || b.receipts.iter().flat_map(|r| r.as_receipt().logs.iter());
                    logs().any(|l| l.address == c0)
                        && logs().any(|l| l.topics().first() == Some(&e0))
                })
                .map(BlockData::number)
                .collect();
            assert_eq!(candidates, oracle, "exact candidates from the fixture's logs");
            for false_positive in [5, 12, 19, 26] {
                assert!(
                    candidates.contains(&false_positive),
                    "block {false_positive} is an index candidate"
                );
                assert!(
                    !fixture
                        .expected_logs(&filters[0])
                        .iter()
                        .any(|(n, _, _)| *n == false_positive),
                    "block {false_positive} has no matching log"
                );
            }
            assert_eq!(
                r.log_candidates_in(&request, &filters[3]).await.unwrap(),
                (1..=31).collect::<Vec<_>>(),
                "wildcard candidates are blocks with a non-empty bloom"
            );
            let logs = r.logs(&filters[2]).await.unwrap();
            assert_eq!(
                logs[0].transaction_hash,
                fixture.blocks[10].body.transactions[1].tx_hash(),
                "tx hash"
            );
            assert_eq!(
                (logs[0].transaction_index, logs[1].transaction_index),
                (1, 2),
                "tx indexes"
            );
            assert_eq!(logs[0].block_hash, fixture.blocks[10].hash(), "block hash");

            let wide = LogFilter {
                addresses: (0..101u8).map(Address::with_last_byte).collect(),
                ..filters[1].clone()
            };
            assert!(
                matches!(r.logs(&wide).await, Err(ArchiveError::LimitExceeded { .. })),
                "101 alternatives"
            );
            let tight = ArchiveReader {
                limits: ReaderLimits { max_log_candidates: 5, ..ReaderLimits::default() },
                ..reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await
            };
            assert!(
                matches!(tight.logs(&filters[3]).await, Err(ArchiveError::LimitExceeded { .. })),
                "candidate limit"
            );
            assert!(
                matches!(tight.logs(&filters[0]).await, Err(ArchiveError::LimitExceeded { .. })),
                "index candidate limit"
            );
            let above = LogFilter { to: 32, ..filters[0].clone() };
            assert_eq!(
                r.logs(&above).await.unwrap_err(),
                ArchiveError::NotArchived { block: 32, highest: Some(31) },
                "to above H"
            );
        })
        .await;
    }

    /// A2 / B9: a request that resolved its snapshot and *successfully* read a block before a
    /// prune has its answer discarded at `conclude`; a request that read after the prune fails
    /// with `Pruned` too; a fresh request is refused up front.
    #[tokio::test(flavor = "multi_thread")]
    async fn paused_reader_across_prune() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, Some(1));
            let archive = sim.archive("t-paused/", &config).await;
            let mut p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            p.options.prune_grace_segments = 1;
            for segment in 0..2 {
                p.publish_segment(segment).await.unwrap();
            }
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            let request = r.begin().await.unwrap();
            assert_eq!(request.snapshot.map(|s| s.earliest_segment), Some(1), "E = 1 at start");
            let answer = r.block_in(&request, 9).await;
            assert_eq!(
                answer.as_ref().map(|b| b.hash),
                Ok(fixture.blocks[9].hash()),
                "read succeeds before the prune"
            );
            let late = r.begin().await.unwrap();
            for segment in 2..4 {
                p.publish_segment(segment).await.unwrap();
            }
            assert_eq!(
                archive.prune(&config, Some(3), 1).await.unwrap(),
                Some(2),
                "segments below 2 pruned"
            );
            assert_eq!(
                r.conclude(&request, answer).await.unwrap_err(),
                ArchiveError::Pruned { block: 9, earliest: 24 },
                "successful answer discarded"
            );
            // The rows are gone; the reader may still hold the block it read, but either answer
            // is refused.
            let result = r.block_in(&late, 9).await;
            assert_eq!(
                r.conclude(&late, result).await.unwrap_err(),
                ArchiveError::Pruned { block: 9, earliest: 24 },
                "paused request"
            );
            assert_eq!(
                r.block(9).await.unwrap_err(),
                ArchiveError::Pruned { block: 9, earliest: 24 },
                "fresh request"
            );
            assert_eq!(
                r.block(24).await.unwrap().hash,
                fixture.blocks[24].hash(),
                "retained block"
            );
        })
        .await;
    }

    /// B3: a block or transaction hash whose locator a prune deleted after `begin` is a
    /// `Pruned` error, not a successful miss; an unknown hash in an unpruned window is `None`.
    #[tokio::test(flavor = "multi_thread")]
    async fn locator_miss_after_prune_is_rejected() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, Some(1));
            let archive = sim.archive("t-locator/", &config).await;
            let mut p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            p.options.prune_grace_segments = 1;
            for segment in 0..2 {
                p.publish_segment(segment).await.unwrap();
            }
            // `r` reads the store on every lookup; `cached` keeps the locators it resolved.
            let node = || FixtureNode::new(Arc::clone(&fixture));
            let uncached =
                ReaderLimits { cache_bytes: 0, head_ttl: Duration::ZERO, ..Default::default() };
            let r = reader_with(archive.clone(), node(), uncached).await;
            let cached = reader(archive.clone(), node()).await;
            let block_hash = fixture.blocks[9].hash();
            let tx_hash = fixture.blocks[9].body.transactions[1].tx_hash();
            for r in [&r, &cached] {
                assert_eq!(
                    r.block_number_by_hash(block_hash).await,
                    Ok(Some(9)),
                    "the block hash resolves before the prune"
                );
                assert!(
                    r.transaction_by_hash(tx_hash).await.is_ok_and(|tx| tx.is_some()),
                    "the transaction hash resolves before the prune"
                );
            }
            let block_request = r.begin().await.unwrap();
            let tx_request = r.begin().await.unwrap();
            let cached_block_request = cached.begin().await.unwrap();
            let cached_tx_request = cached.begin().await.unwrap();
            let unknown = r.begin().await.unwrap();
            assert_eq!(
                r.conclude(
                    &unknown,
                    r.block_number_by_hash_in(&unknown, B256::repeat_byte(9)).await
                )
                .await,
                Ok(None),
                "unknown hash before any prune is a miss"
            );
            for segment in 2..4 {
                p.publish_segment(segment).await.unwrap();
            }
            assert_eq!(
                archive.prune(&config, Some(3), 1).await.unwrap(),
                Some(2),
                "segments below 2 pruned"
            );
            let rows = dump(archive.store.as_ref()).await;
            for (key, what) in [
                (ArchiveKey::block_hash(block_hash, 1), "block"),
                (ArchiveKey::tx_hash(tx_hash, 1), "transaction"),
            ] {
                assert!(!rows.iter().any(|(k, _)| *k == key), "the {what} locator row is deleted");
            }
            let block = r.block_number_by_hash_in(&block_request, block_hash).await;
            assert_eq!(block, Ok(None), "the locator range finds nothing");
            assert_eq!(
                r.conclude(&block_request, block).await,
                Err(ArchiveError::Pruned { block: 8, earliest: 24 }),
                "block hash miss after prune rejected"
            );
            let tx = r.transaction_by_hash_in(&tx_request, tx_hash).await;
            assert_eq!(tx, Ok(None), "the tx locator range finds nothing");
            assert_eq!(
                r.conclude(&tx_request, tx).await,
                Err(ArchiveError::Pruned { block: 8, earliest: 24 }),
                "tx hash miss after prune rejected"
            );
            let block = cached.block_number_by_hash_in(&cached_block_request, block_hash).await;
            assert_eq!(
                cached.conclude(&cached_block_request, block).await,
                Err(ArchiveError::Pruned { block: 8, earliest: 24 }),
                "a cached block locator whose block was pruned is rejected the same way"
            );
            let tx = cached.transaction_by_hash_in(&cached_tx_request, tx_hash).await;
            assert_eq!(
                cached.conclude(&cached_tx_request, tx).await,
                Err(ArchiveError::Pruned { block: 8, earliest: 24 }),
                "a cached tx locator whose block was pruned is rejected the same way"
            );
        })
        .await;
    }

    /// B8: the wildcard candidate cap counts candidates, not scanned headers, so a sparse
    /// range longer than the cap is served while a dense one is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn wildcard_cap_counts_candidates() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-wild/").await;
            let tight = ArchiveReader {
                limits: ReaderLimits { max_log_candidates: 1, ..ReaderLimits::default() },
                ..reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await
            };
            let sparse =
                LogFilter { from: 0, to: 1, addresses: vec![], topics: Default::default() };
            assert_eq!(fixture.blocks[0].header.logs_bloom, Bloom::ZERO, "genesis has no logs");
            let logs = tight.logs(&sparse).await.unwrap();
            assert_eq!(
                logs.len(),
                2,
                "two logs of block 1 over a two-block range with one candidate"
            );
            assert!(logs.iter().all(|l| l.block_number == 1), "both from block 1");
            let dense = LogFilter { from: 1, to: 2, ..sparse };
            assert!(
                matches!(tight.logs(&dense).await, Err(ArchiveError::LimitExceeded { .. })),
                "two candidates exceed one"
            );
        })
        .await;
    }

    /// M2: reading log candidates in chunks of 1, 3 or [`LOG_BLOCKS_PER_READ`] blocks gives
    /// the same logs as the fixture oracle, and each `get_many` holds at most one chunk.
    #[tokio::test(flavor = "multi_thread")]
    async fn chunked_logs_match_the_whole_read() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-chunk/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let filter =
                LogFilter { from: 0, to: 31, addresses: vec![], topics: Default::default() };
            let expected = fixture.expected_logs(&filter);
            assert!(expected.len() > 3, "the wildcard filter matches logs in many blocks");
            let request = r.begin().await.unwrap();
            let candidates = r.log_candidates_in(&request, &filter).await.unwrap();
            assert_eq!(
                candidates,
                fixture.blocks[1..32]
                    .iter()
                    .filter(|b| b.header.logs_bloom != Bloom::ZERO)
                    .map(BlockData::number)
                    .collect::<Vec<_>>(),
                "wildcard candidates are the fixture's blocks with logs"
            );
            for chunk in [1, 3, LOG_BLOCKS_PER_READ] {
                faulty.take_get_many();
                let logs = r.logs_in_chunks(&request, &filter, None, chunk).await.unwrap();
                let got: Vec<_> =
                    logs.iter().map(|l| (l.block_number, l.log_index, l.log.clone())).collect();
                assert_eq!(got, expected, "chunks of {chunk} blocks give the oracle's logs");
                // Three rows (header, body, receipts) per candidate, one get_many per chunk.
                let sizes: Vec<usize> =
                    candidates.chunks(chunk).map(|blocks| 3 * blocks.len()).collect();
                assert_eq!(
                    faulty.take_get_many(),
                    sizes,
                    "get_many sizes, in order, for chunks of {chunk}"
                );
            }
            let full = r.logs_in(&request, &filter, None).await.unwrap();
            let one = r.logs_in_chunks(&request, &filter, None, 1).await.unwrap();
            assert_eq!(full, one, "default chunking equals block-by-block reads, field for field");
            assert_eq!(r.conclude(&request, Ok(())).await, Ok(()), "request concludes");
        })
        .await;
    }

    /// M2: with `max_logs`, reading stops once the chunk whose logs crossed the cap is reached
    /// (only chunks already in flight are read past it) and reports the block of the first log
    /// past it; a cap the query fits in changes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn log_cap_stops_after_the_crossing_chunk() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-cap/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let filter =
                LogFilter { from: 0, to: 31, addresses: vec![], topics: Default::default() };
            let expected = fixture.expected_logs(&filter);
            let request = r.begin().await.unwrap();
            let candidates = r.log_candidates_in(&request, &filter).await.unwrap();
            let chunk = 4;
            let max = 3;
            let crossing = expected[max].0;
            let crossing_chunk =
                candidates.iter().position(|n| *n == crossing).expect("crossing is a candidate")
                    / chunk;
            assert!(
                crossing_chunk + 1 < candidates.len().div_ceil(chunk),
                "chunks remain after the crossing one"
            );
            faulty.take_get_many();
            assert_eq!(
                r.logs_in_chunks(&request, &filter, Some(max), chunk).await,
                Err(ArchiveError::TooManyLogs { max, crossing }),
                "the cap error names the block of log {max}"
            );
            let read = faulty.take_get_many().len();
            assert!(
                (crossing_chunk + 1..=crossing_chunk + LOG_CHUNKS_IN_FLIGHT).contains(&read),
                "only chunks already in flight are read after the crossing one ({read})"
            );
            let fits =
                r.logs_in_chunks(&request, &filter, Some(expected.len()), chunk).await.unwrap();
            assert_eq!(
                fits.into_iter().map(|l| (l.block_number, l.log_index, l.log)).collect::<Vec<_>>(),
                expected,
                "a cap equal to the match count returns every log"
            );
            assert_eq!(
                faulty.take_get_many().len(),
                candidates.len().div_ceil(chunk),
                "every chunk read under a fitting cap"
            );
            assert_eq!(
                r.logs_in_chunks(&request, &filter, Some(0), chunk).await,
                Err(ArchiveError::TooManyLogs { max: 0, crossing: expected[0].0 }),
                "a zero cap fails at the first matching block"
            );
        })
        .await;
    }

    /// B2: a Regolith-window receipts row whose only change is a deposit nonce passes the
    /// receipt root but is rejected by the reader's changeset check.
    #[tokio::test(flavor = "multi_thread")]
    async fn regolith_nonce_corruption_is_rejected_on_read() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-nonce/").await;
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            assert_eq!(
                r.block(5).await.unwrap().receipts,
                fixture.blocks[5].receipts,
                "intact block reads"
            );
            let mut receipts = fixture.blocks[5].receipts.clone();
            match &mut receipts[0] {
                BaseReceipt::Deposit(deposit) => deposit.deposit_nonce = Some(99),
                other => panic!("receipt 0 is a deposit, got {other:?}"),
            }
            archive
                .store
                .put(&[(
                    ArchiveKey::block(Family::Receipts, 5),
                    Bytes::from(BlockCodec::encode_receipts(&receipts)),
                )])
                .await
                .unwrap();
            // A fresh reader: `r` has the intact block cached.
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            assert!(
                matches!(
                    r.block(5).await,
                    Err(ArchiveError::Unavailable { family: Family::Receipts, .. })
                ),
                "nonce-only corruption rejected"
            );
        })
        .await;
    }

    /// Every account and slot the fixture ever holds, plus one absent account.
    fn every_key(fixture: &ChainFixture) -> (Vec<Address>, Vec<(Address, B256)>) {
        let mut accounts = std::collections::BTreeSet::new();
        let mut slots = std::collections::BTreeSet::new();
        for state in &fixture.states {
            accounts.extend(state.accounts.keys().copied());
            slots.extend(state.storage.keys().copied());
        }
        accounts.insert(Address::with_last_byte(0x99));
        (accounts.into_iter().collect(), slots.into_iter().collect())
    }

    /// E1: at every base block of a published archive (H = 31), every account and slot the
    /// fixture holds reads the same through the prefetched window as through the point path,
    /// and both equal the fixture's state. This covers keys changed twice in the window (the
    /// earliest change wins), accounts created in the window (a `None` before-value is a
    /// hit), zero slots, keys first changed right after the window (block 31 for base 22,
    /// whose window ends at 30), and keys unchanged up to H (the node at H).
    #[tokio::test(flavor = "multi_thread")]
    async fn prefetched_reads_match_the_point_path() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-prefetch/").await;
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            let (accounts, slots) = every_key(&fixture);
            for base in 0..=31u64 {
                let request = r.begin().await.unwrap();
                let state = r.prefetch_in(&request, base, DEFAULT_PREFETCH_BYTES).await;
                let frontier = (base + DEFAULT_PREFETCH_BLOCKS).min(31);
                assert_eq!(state.accounts.frontier, frontier, "base {base}: account frontier");
                assert_eq!(state.storage.frontier, frontier, "base {base}: storage frontier");
                let expected = &fixture.states[base as usize];
                for address in &accounts {
                    let cached = r.account_at_cached(&request, &state, *address).await.unwrap();
                    let point = r.account_at_in(&request, *address, base).await.unwrap();
                    assert_eq!(
                        cached, point,
                        "base {base}: account {address} matches the point path"
                    );
                    assert_eq!(
                        cached,
                        expected.accounts.get(address).copied(),
                        "base {base}: account {address}"
                    );
                }
                for (address, slot) in &slots {
                    let cached =
                        r.storage_at_cached(&request, &state, *address, *slot).await.unwrap();
                    let point = r.storage_at_in(&request, *address, *slot, base).await.unwrap();
                    assert_eq!(
                        cached, point,
                        "base {base}: slot {address} {slot} matches the point path"
                    );
                    assert_eq!(
                        cached,
                        expected.storage.get(&(*address, *slot)).copied().unwrap_or_default(),
                        "base {base}: slot {address} {slot}"
                    );
                }
                r.conclude(&request, Ok(())).await.unwrap();
            }
            let request = r.begin().await.unwrap();
            let window = |state: &ExecutionState, address: Address| {
                state.accounts.find(|c| c.address.cmp(&address)).map(|c| c.before)
            };
            let state = r.prefetch_in(&request, 22, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(
                window(&state, fixture.sparse),
                None,
                "the sparse account first changes after base 22 at 31, past the window 23..=30"
            );
            let state = r.prefetch_in(&request, 7, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(
                window(&state, fixture.sparse),
                Some(None),
                "the sparse account is created at 8: a present entry with no before-value"
            );
            assert_eq!(
                window(&state, fixture.recipient),
                Some(fixture.states[7].accounts.get(&fixture.recipient).copied()),
                "the recipient changes in every block: the earliest row of the window wins"
            );
        })
        .await;
    }

    /// E1: a cached read holds its base block to the archived range exactly as the point path
    /// does: past the archive head both refuse with the same error, even for a key the
    /// window would answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn cached_reads_check_the_base_block() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-prefetch-range/").await;
            let r = reader(archive, FixtureNode::new(Arc::clone(&fixture))).await;
            let request = r.begin().await.unwrap();
            let mut state = ExecutionState::unprefetched(32);
            state
                .accounts
                .rows
                .push(Arc::new(vec![AccountChange { address: fixture.recipient, before: None }]));
            state.storage.rows.push(Arc::new(vec![StorageChange {
                address: fixture.contracts[0],
                slot: SPARSE_SLOT,
                before: U256::ZERO,
            }]));
            let expected = Err(ArchiveError::NotArchived { block: 32, highest: Some(31) });
            assert_eq!(
                r.account_at_in(&request, fixture.recipient, 32).await,
                expected,
                "the point path refuses a base past H"
            );
            assert_eq!(
                r.account_at_cached(&request, &state, fixture.recipient).await,
                expected,
                "the cached account read refuses it too, before the window"
            );
            assert_eq!(
                r.storage_at_cached(&request, &state, fixture.contracts[0], SPARSE_SLOT).await,
                expected.map(|_: Option<AccountInfo>| U256::ZERO),
                "the cached storage read refuses it too, before the window"
            );
        })
        .await;
    }

    /// E6: exact store calls of executions sharing the reader cache. Prefetching is two
    /// bounded ranges; a window hit is free; a miss is the posting range plus one row read,
    /// and a second key of the same row reuses it; a key unchanged up to H is one posting
    /// range and the node, whose hash at H is checked once. A repeated execution reads only
    /// the marker: its window rows, postings and change rows are cached. The point path pays
    /// a posting range and a row read per changed key every time.
    #[tokio::test(flavor = "multi_thread")]
    async fn prefetched_reads_make_exact_store_calls() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-prefetch-calls/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let take = |faulty: &FaultyStore<ExowareStore>| {
                (faulty.take_gets().len(), faulty.take_ranges().len(), faulty.take_get_many().len())
            };
            take(&faulty);
            let base = 2;
            let absent = Address::with_last_byte(0x99);
            for round in ["cold", "warm"] {
                let request = r.begin().await.unwrap();
                assert_eq!(take(&faulty), (0, 1, 0), "{round}: begin reads the highest marker");
                let state = r.prefetch_in(&request, base, DEFAULT_PREFETCH_BYTES).await;
                let prefetch = if round == "cold" { (0, 2, 0) } else { (0, 0, 0) };
                assert_eq!(take(&faulty), prefetch, "{round}: one bounded range per family");
                // Changes in 3..=10: hits.
                let hit = r.account_at_cached(&request, &state, fixture.recipient).await.unwrap();
                assert_eq!(hit, fixture.states[2].accounts.get(&fixture.recipient).copied());
                assert_eq!(take(&faulty), (0, 0, 0), "{round}: a window hit makes no store call");
                // The sparse slot first changes at 8, inside the window 3..=10: a hit too.
                let slot = r
                    .storage_at_cached(&request, &state, fixture.contracts[1], SPARSE_SLOT)
                    .await
                    .unwrap();
                assert_eq!(slot, U256::ZERO, "sparse slot before its first write");
                assert_eq!(take(&faulty), (0, 0, 0), "{round}: a storage hit makes no call");
                let state = ExecutionState::unprefetched(11);
                let a = r
                    .storage_at_cached(&request, &state, fixture.contracts[1], SPARSE_SLOT)
                    .await
                    .unwrap();
                assert_eq!(a, U256::from(8), "lookup through the cache");
                let miss = if round == "cold" { (1, 1, 0) } else { (0, 0, 0) };
                assert_eq!(take(&faulty), miss, "{round}: a posting range and one row read");
                let b = r.account_at_cached(&request, &state, fixture.sparse).await.unwrap();
                assert_eq!(b, fixture.states[11].accounts.get(&fixture.sparse).copied());
                assert_eq!(take(&faulty), miss, "{round}: the account row is another family's");
                let again = r.account_at_cached(&request, &state, fixture.depositor).await.unwrap();
                assert_eq!(again, fixture.states[11].accounts.get(&fixture.depositor).copied());
                let shared = if round == "cold" { (0, 1, 0) } else { (0, 0, 0) };
                assert_eq!(
                    take(&faulty),
                    shared,
                    "{round}: the depositor's first change (12) reuses the cached row"
                );
                for _ in 0..2 {
                    assert_eq!(r.account_at_cached(&request, &state, absent).await.unwrap(), None);
                }
                assert_eq!(
                    take(&faulty),
                    shared,
                    "{round}: a key unchanged up to H is at most one posting range"
                );
                for _ in 0..2 {
                    assert_eq!(r.account_at_in(&request, absent, 11).await.unwrap(), None);
                }
                assert_eq!(take(&faulty), (0, 2, 0), "{round}: the point path reads it each time");
                let point = r.account_at_in(&request, fixture.depositor, 11).await.unwrap();
                assert_eq!(point, again, "point path");
                assert_eq!(take(&faulty), (1, 1, 0), "{round}: the point path reads the row");
                r.conclude(&request, Ok(())).await.unwrap();
                assert_eq!(take(&faulty), (0, 0, 0), "without retention, conclude reads nothing");
            }
        })
        .await;
    }

    /// Cached postings stay exact while the archive head moves: once segment 4 is published,
    /// a key whose postings are cached through segment 3 reads only segment 4's posting, then
    /// none. Every answer equals the point path's and the fixture's state.
    #[tokio::test(flavor = "multi_thread")]
    async fn cached_postings_read_only_new_segments() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-postings-head/", &config).await;
            publish_through(&archive, &fixture, config, 3).await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let (contract, absent) = (fixture.contracts[1], Address::with_last_byte(0x99));
            let sparse = StateKey::storage(contract, SPARSE_SLOT);
            let read = async |base: u64| {
                let request = r.begin().await.unwrap();
                faulty.take_ranges();
                faulty.take_gets();
                let state = ExecutionState::unprefetched(base);
                let slot = r.storage_at_cached(&request, &state, contract, SPARSE_SLOT).await;
                let account = r.account_at_cached(&request, &state, absent).await;
                let calls = (faulty.take_ranges(), faulty.take_gets());
                let point = (
                    r.storage_at_in(&request, contract, SPARSE_SLOT, base).await,
                    r.account_at_in(&request, absent, base).await,
                );
                assert_eq!((slot.clone(), account.clone()), point, "base {base}: the point path");
                (slot.unwrap(), account.unwrap(), calls)
            };
            // Base 13: the slot's next change is 31 (segment 3); the account never changes.
            let (slot, account, (ranges, gets)) = read(13).await;
            assert_eq!(slot, fixture.states[13].storage[&(contract, SPARSE_SLOT)]);
            assert_eq!(account, None);
            assert_eq!(
                ranges,
                vec![
                    ArchiveKey::state(&sparse, 1),
                    ArchiveKey::state(&StateKey::account(absent), 1)
                ],
                "cold: both keys read their postings from segment 1"
            );
            assert_eq!(gets, vec![ArchiveKey::block(Family::StorageChanges, 31)], "one row");
            let (_, _, calls) = read(13).await;
            assert_eq!(calls, (vec![], vec![]), "warm: no store call");
            // Base 31: past the slot's last change in segment 3, so the node answers at H = 31.
            let (slot, _, calls) = read(31).await;
            assert_eq!(slot, fixture.states[31].storage[&(contract, SPARSE_SLOT)]);
            assert_eq!(calls, (vec![], vec![]), "cached through H: no store call");
            publish_through(&archive, &fixture, config, 4).await;
            // H = 39: the slot changes again at 32, in segment 4.
            let (slot, account, (ranges, gets)) = read(31).await;
            assert_eq!(slot, fixture.states[31].storage[&(contract, SPARSE_SLOT)]);
            assert_eq!(account, None);
            assert_eq!(
                ranges,
                vec![
                    ArchiveKey::state(&sparse, 4),
                    ArchiveKey::state(&StateKey::account(absent), 4)
                ],
                "a new segment: only segment 4 is read"
            );
            assert_eq!(gets, vec![ArchiveKey::block(Family::StorageChanges, 32)], "its row");
            let (_, _, calls) = read(31).await;
            assert_eq!(calls, (vec![], vec![]), "cached through the new head");
            let (slot, _, calls) = read(33).await;
            assert_eq!(slot, fixture.states[33].storage[&(contract, SPARSE_SLOT)]);
            assert_eq!(calls, (vec![], vec![]), "a later base inside the cached range");
        })
        .await;
    }

    /// The fee-history read returns each block's header, body and receipts as published,
    /// across a segment boundary, with one range read per family; a range past the head is
    /// refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn blocks_with_receipts_match_the_published_blocks() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-fee/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let request = r.begin().await.unwrap();
            faulty.take_ranges();
            let blocks = r.blocks_with_receipts_in(&request, 6, 10).await.unwrap();
            let expected: Vec<_> = fixture.blocks[6..=10]
                .iter()
                .map(|b| (b.header.clone(), b.body.clone(), b.receipts.clone()))
                .collect();
            assert_eq!(blocks, expected, "blocks 6..=10 as published");
            assert_eq!(faulty.take_ranges().len(), 3, "one range read per family");
            assert_eq!(
                r.blocks_with_receipts_in(&request, 30, 32).await.unwrap_err(),
                ArchiveError::NotArchived { block: 32, highest: Some(31) },
                "past the head"
            );
        })
        .await;
    }

    /// A block read once is served again, and its header and body to `body_in`, from the
    /// reader cache without a store call; the cache never widens the request's range.
    #[tokio::test(flavor = "multi_thread")]
    async fn verified_blocks_are_cached() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-block-cache/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let request = r.begin().await.unwrap();
            let first = r.block_in(&request, 9).await.unwrap();
            assert_eq!(first.body, fixture.blocks[9].body, "the published body");
            assert_eq!(first.senders, fixture.blocks[9].senders, "the published senders");
            let calls = || (faulty.take_gets(), faulty.take_get_many(), faulty.take_ranges());
            assert_ne!(calls(), (vec![], vec![], vec![]), "the first read reads the store");
            // A later request (its marker read aside) reads nothing.
            let request = r.begin().await.unwrap();
            calls();
            assert_eq!(r.block_in(&request, 9).await.unwrap(), first, "the same block");
            let (header, hash, body) = r.body_in(&request, 9).await.unwrap();
            assert_eq!((header, hash, body), (first.header, first.hash, first.body), "body_in");
            assert_eq!(calls(), (vec![], vec![], vec![]), "repeats read nothing");
            assert_eq!(
                r.block_in(&request, 32).await.unwrap_err(),
                ArchiveError::NotArchived { block: 32, highest: Some(31) },
                "the range still holds"
            );
        })
        .await;
    }

    /// A request begun within the head TTL of a fresh one starts from its head without a store
    /// call. A block in a segment published since is `NotArchived` in it (the handle reruns
    /// such a request from a fresh head), and a hash located there is still found; the next
    /// fresh head is shared again.
    #[tokio::test(flavor = "multi_thread")]
    async fn cached_head_skips_the_marker_read_and_finds_newer_segments() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-head/", &config).await;
            publish_through(&archive, &fixture, config, 3).await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let limits = ReaderLimits { head_ttl: Duration::from_secs(3600), ..Default::default() };
            let r = reader_with(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
                limits,
            )
            .await;
            let first = r.begin().await.unwrap();
            assert!(!first.cached_head, "the first request reads the head");
            assert_eq!(faulty.take_ranges(), vec![ArchiveKey::marker(0)], "one marker read");
            let second = r.begin().await.unwrap();
            assert!(second.cached_head, "the next request starts from it");
            assert_eq!(faulty.take_ranges(), Vec::<Bytes>::new(), "without a store call");
            assert_eq!(second.snapshot, first.snapshot, "at the same head");

            publish_through(&archive, &fixture, config, 4).await;
            let stale = r.begin().await.unwrap();
            assert_eq!(
                r.block_in(&stale, 33).await.unwrap_err(),
                ArchiveError::NotArchived { block: 33, highest: Some(31) },
                "a block published since is above the cached head"
            );
            let tx_hash = fixture.blocks[33].body.transactions[1].tx_hash();
            assert_eq!(
                r.locate_transaction_in(&stale, tx_hash).await,
                Ok(Some((33, 1))),
                "a locator published since is found"
            );
            let fresh = r.begin_fresh().await.unwrap();
            assert_eq!(
                r.block_in(&fresh, 33).await.map(|b| b.hash),
                Ok(fixture.blocks[33].hash()),
                "a fresh head serves it"
            );
            let next = r.begin().await.unwrap();
            assert!(
                next.cached_head && next.snapshot == fresh.snapshot,
                "the fresh head is shared"
            );
        })
        .await;
    }

    /// The reader cache never answers past what a request may see, and never serves a value
    /// other than the one first verified:
    ///
    /// - A request whose archive head is below what the cache covers (a store replica that lags,
    ///   or a head that moved backward) answers exactly as the point path at its own head: cached
    ///   postings past that head are ignored and keys unchanged up to it go to the node there.
    /// - A changeset row, posting or header rewritten in the store after the cache read it is not
    ///   re-read, and the answer stays the value published and verified first.
    /// - A new reader (a restart, or another store) starts with an empty cache.
    #[tokio::test(flavor = "multi_thread")]
    async fn cached_answers_follow_the_request_head_and_published_rows() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-cache-stale/", &config).await;
            publish_through(&archive, &fixture, config, 4).await;
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            let (contract, absent) = (fixture.contracts[1], Address::with_last_byte(0x99));
            let read = async |request: &ArchiveRequest<ExowareSession>, base: u64| {
                let state = ExecutionState::unprefetched(base);
                let cached = (
                    r.storage_at_cached(request, &state, contract, SPARSE_SLOT).await,
                    r.account_at_cached(request, &state, fixture.sparse).await,
                    r.account_at_cached(request, &state, absent).await,
                    r.header_hash_cached(request, base).await,
                );
                let point = (
                    r.storage_at_in(request, contract, SPARSE_SLOT, base).await,
                    r.account_at_in(request, fixture.sparse, base).await,
                    r.account_at_in(request, absent, base).await,
                    r.header_in(request, base).await.map(|(_, hash)| hash),
                );
                assert_eq!(cached, point, "base {base}: the point path at the request's head");
                cached
            };
            // Warm the cache at H = 39: the sparse slot and account change at 31 and 32.
            let request = r.begin().await.unwrap();
            for base in [13, 31, 33] {
                let (slot, ..) = read(&request, base).await;
                slot.expect("warm read");
            }
            // The same reads in a request that sees H = 31 only (segment 3).
            let mut behind = r.begin().await.unwrap();
            let marker = ExowareArchive::<ExowareStore>::marker(&behind.session, 3)
                .await
                .unwrap()
                .expect("marker 3");
            behind.snapshot =
                Some(ArchiveSnapshot { highest_segment: 3, marker, earliest_segment: 0 });
            let (slot, account, missing, _) = read(&behind, 31).await;
            assert_eq!(
                slot.unwrap(),
                fixture.states[31].storage[&(contract, SPARSE_SLOT)],
                "the change at 32 is past this head: the node's value at 31"
            );
            assert_eq!(account.unwrap(), fixture.states[31].accounts.get(&fixture.sparse).copied());
            assert_eq!(missing.unwrap(), None);
            assert_eq!(
                read(&behind, 33).await.0,
                Err(ArchiveError::NotArchived { block: 33, highest: Some(31) }),
                "a base past this head is refused, cached or not"
            );
            // Rewrite every row the cached answers came from; the cache keeps the published ones.
            let sparse = StateKey::storage(contract, SPARSE_SLOT);
            archive
                .store
                .put(&[
                    (ArchiveKey::block(Family::StorageChanges, 31), Bytes::from_static(b"bad")),
                    (ArchiveKey::block(Family::AccountChanges, 31), Bytes::from_static(b"bad")),
                    (ArchiveKey::state(&sparse, 3), Bytes::from_static(b"bad")),
                    (
                        ArchiveKey::state(&StateKey::account(absent), 4),
                        OffsetSet::from_offsets([0]).encode().into(),
                    ),
                    (ArchiveKey::block(Family::Header, 13), Bytes::from_static(b"bad")),
                ])
                .await
                .unwrap();
            let request = r.begin().await.unwrap();
            let state = ExecutionState::unprefetched(13);
            assert_eq!(
                r.storage_at_cached(&request, &state, contract, SPARSE_SLOT).await.unwrap(),
                fixture.states[13].storage[&(contract, SPARSE_SLOT)],
                "the cached posting and row give the published value"
            );
            assert_eq!(
                r.account_at_cached(&request, &state, fixture.sparse).await.unwrap(),
                fixture.states[13].accounts.get(&fixture.sparse).copied()
            );
            assert_eq!(r.account_at_cached(&request, &state, absent).await.unwrap(), None);
            assert_eq!(
                r.header_hash_cached(&request, 13).await.unwrap(),
                fixture.blocks[13].header.hash_slow(),
                "the cached header hash is the verified one"
            );
            // A new reader has none of it: it reads the rewritten rows and refuses them.
            let fresh = reader(archive, FixtureNode::new(Arc::clone(&fixture))).await;
            let request = fresh.begin().await.unwrap();
            let state = ExecutionState::unprefetched(13);
            assert!(
                matches!(
                    fresh.storage_at_cached(&request, &state, contract, SPARSE_SLOT).await,
                    Err(ArchiveError::Unavailable { family: Family::StateHistory, .. })
                ),
                "a fresh reader reads the rewritten posting and refuses it"
            );
            assert!(fresh.header_hash_cached(&request, 13).await.is_err(), "and the header");
        })
        .await;
    }

    /// The reader cache evicts the least recently used entries past its byte budget, refuses
    /// an entry larger than the budget, and a budget of 0 caches nothing.
    #[test]
    fn read_cache_evicts_past_its_budget() {
        let cache = ReadCache::new(300);
        let hash = |n: u8| CacheEntry::HeaderHash(B256::repeat_byte(n));
        cache.insert(CacheKey::HeaderHash(1), hash(1), 100);
        cache.insert(CacheKey::HeaderHash(2), hash(2), 100);
        cache.insert(CacheKey::HeaderHash(3), hash(3), 100);
        assert!(cache.get(&CacheKey::HeaderHash(1)).is_some(), "1 is now the most recent");
        cache.insert(CacheKey::HeaderHash(4), hash(4), 100);
        assert!(cache.get(&CacheKey::HeaderHash(2)).is_none(), "the least recent is evicted");
        assert!(cache.get(&CacheKey::HeaderHash(1)).is_some(), "a recently read entry stays");
        cache.insert(CacheKey::HeaderHash(5), hash(5), 301);
        assert!(cache.get(&CacheKey::HeaderHash(5)).is_none(), "over budget is not stored");
        assert_eq!(cache.entries.lock().unwrap().bytes, 300, "bytes stay within the budget");
        let off = ReadCache::new(0);
        off.insert(CacheKey::HeaderHash(1), hash(1), 1);
        assert!(off.get(&CacheKey::HeaderHash(1)).is_none(), "budget 0 caches nothing");
    }

    /// E1 / E4: a corrupt, missing or over-budget row ends the window without failing the
    /// execution. Keys it might hold take the point path and see exactly the point path's
    /// answer or error; unrelated keys are still answered.
    #[tokio::test(flavor = "multi_thread")]
    async fn bad_speculative_rows_end_the_window() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-prefetch-bad/").await;
            // Copy every row but block 5's account changes into a second namespace, and corrupt
            // block 4's storage changes there.
            let missing = sim.store("t-prefetch-missing/");
            let rows: Vec<(Bytes, Bytes)> = dump(archive.store.as_ref())
                .await
                .into_iter()
                .filter(|(key, _)| *key != ArchiveKey::block(Family::AccountChanges, 5))
                .map(|(key, value)| {
                    if key == ArchiveKey::block(Family::StorageChanges, 4) {
                        (key, Bytes::from_static(b"corrupt"))
                    } else {
                        (key, value)
                    }
                })
                .collect();
            for chunk in rows.chunks(64) {
                missing.put(chunk).await.unwrap();
            }
            let r =
                reader(ExowareArchive::new(missing), FixtureNode::new(Arc::clone(&fixture))).await;
            let request = r.begin().await.unwrap();
            let state = r.prefetch_in(&request, 2, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(
                state.accounts.frontier, 4,
                "the missing row of block 5 ends the account window"
            );
            assert_eq!(
                state.storage.frontier, 3,
                "the corrupt row of block 4 ends the storage window"
            );
            // The recipient changes at 3, inside the window; the depositor too.
            assert_eq!(
                r.account_at_cached(&request, &state, fixture.recipient).await.unwrap(),
                fixture.states[2].accounts.get(&fixture.recipient).copied(),
                "a key in the admitted prefix is answered"
            );
            // Base 4: the depositor's first change is block 5, whose row is missing.
            let state = r.prefetch_in(&request, 4, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(state.accounts.frontier, 4, "nothing past the missing row is admitted");
            let cached = r.account_at_cached(&request, &state, fixture.depositor).await;
            let point = r.account_at_in(&request, fixture.depositor, 4).await;
            assert_eq!(
                cached,
                Err(ArchiveError::unavailable(
                    Family::AccountChanges,
                    "row for block 5 is missing"
                )),
                "a key whose change row is missing fails as on the point path"
            );
            assert_eq!(cached, point, "identical to the point path");
            let slot = (fixture.contracts[0], B256::from(U256::from(4u64 % 3)));
            let state = r.prefetch_in(&request, 3, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(
                state.storage.frontier, 3,
                "the corrupt row ends the storage window at once"
            );
            let cached = r.storage_at_cached(&request, &state, slot.0, slot.1).await;
            assert!(
                matches!(
                    &cached,
                    Err(ArchiveError::Unavailable { family: Family::StorageChanges, .. })
                ),
                "a key whose change row is corrupt fails, got {cached:?}"
            );
            assert_eq!(
                cached,
                r.storage_at_in(&request, slot.0, slot.1, 3).await,
                "identical to the point path"
            );

            let (fixture, archive) = published(&sim, "t-prefetch-budget/").await;
            let r = reader(archive, FixtureNode::new(Arc::clone(&fixture))).await;
            let request = r.begin().await.unwrap();
            let none = r.prefetch_in(&request, 2, 0).await;
            assert_eq!(
                (none.accounts.frontier, none.storage.frontier),
                (2, 2),
                "budget 0 prefetches nothing"
            );
            let full = r.prefetch_in(&request, 2, DEFAULT_PREFETCH_BYTES).await;
            let budget = full.window_bytes() / 2;
            let small = r.prefetch_in(&request, 2, budget).await;
            assert!(
                small.accounts.frontier + small.storage.frontier < 2 * 10,
                "half the bytes of the full window admit fewer blocks"
            );
            assert!(
                small.window_bytes() <= budget,
                "the window stays within its budget ({} > {budget})",
                small.window_bytes()
            );
            let (accounts, slots) = every_key(&fixture);
            for address in &accounts {
                assert_eq!(
                    r.account_at_cached(&request, &small, *address).await.unwrap(),
                    fixture.states[2].accounts.get(address).copied(),
                    "small window: account {address}"
                );
            }
            for (address, slot) in &slots {
                assert_eq!(
                    r.storage_at_cached(&request, &small, *address, *slot).await.unwrap(),
                    fixture.states[2].storage.get(&(*address, *slot)).copied().unwrap_or_default(),
                    "small window: slot {address} {slot}"
                );
            }
        })
        .await;
    }

    /// E5: with retention, a row the execution cached is still refused once the window moved
    /// past it, while the row still exists physically: the read is served from the cache, and
    /// `conclude` rereads the marker and fails with `Pruned`.
    #[tokio::test(flavor = "multi_thread")]
    async fn cached_rows_are_refused_once_logically_pruned() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, Some(2));
            let archive = sim.archive("t-prefetch-pruned/", &config).await;
            let p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            for segment in 0..2 {
                p.publish_segment(segment).await.unwrap();
            }
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let request = r.begin().await.unwrap();
            let state = ExecutionState::unprefetched(9);
            let first = r.account_at_cached(&request, &state, fixture.depositor).await.unwrap();
            assert_eq!(
                first,
                fixture.states[9].accounts.get(&fixture.depositor).copied(),
                "read before the move"
            );
            for segment in 2..4 {
                p.publish_segment(segment).await.unwrap();
            }
            let row = ArchiveKey::block(Family::AccountChanges, 10);
            assert!(
                archive.store.session().get(&row).await.unwrap().is_some(),
                "the row still exists physically"
            );
            faulty.take_gets();
            let again = r.account_at_cached(&request, &state, fixture.depositor).await.unwrap();
            assert_eq!(again, first, "the cached row still answers");
            assert_eq!(faulty.take_gets(), Vec::<Bytes>::new(), "served from the cache");
            assert_eq!(
                r.conclude(&request, Ok(again)).await,
                Err(ArchiveError::Pruned { block: 9, earliest: 16 }),
                "the logically pruned answer is refused at conclude"
            );
        })
        .await;
    }
}
