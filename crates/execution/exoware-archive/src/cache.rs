//! Cross-request verified read cache and execution-local state prefetch windows.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
    future::Future,
    hash::Hash,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use alloy_primitives::{Address, B256, U256};
use bytes::Bytes;
use lru::LruCache;
use tokio::sync::OnceCell;

use crate::{
    AccountChange, AccountInfo, ArchiveConfig, ArchiveError, ArchivedBlock, BlockCodec, Family,
    NodeState, OffsetSet, StateKey, StorageChange,
};

/// Estimated bookkeeping bytes of one reader cache entry (LRU node, key, and value header).
pub const CACHE_ENTRY_OVERHEAD: usize = 128;

/// One lookup per key, shared by every reader of the key within an execution.
pub type ReadMemo<K, V> = Mutex<HashMap<K, Arc<OnceCell<V>>>>;

/// Key of an entry in the reader's cross-request cache. Every entry describes finalized
/// published segments, which are immutable, so entries never go stale and are only evicted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheKey {
    /// What a state key's posting rows say about a range of segments.
    Postings(StateKey),
    /// Decoded account changeset row of a block.
    AccountChanges(u64),
    /// Decoded storage changeset row of a block.
    StorageChanges(u64),
    /// Verified canonical header hash of a block.
    HeaderHash(u64),
    /// Locator row of a hash in a locator family, as stored; callers verify what it points at.
    Locator(Family, B256),
    /// A block read and verified by [`crate::ArchiveReader::block_in`].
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
    /// See [`CacheKey::Locator`]: the locator's segment and raw value.
    Locator(u64, Bytes),
    /// See [`CacheKey::Block`].
    Block(Arc<ArchivedBlock>),
}

/// A decoded changeset row type: the account or storage changes of one block, sorted by key.
pub trait ChangeRow: Sized + Send + Sync + 'static {
    /// Archive family holding rows of this type.
    const FAMILY: Family;

    /// Lookup key identifying a row entry (address, or address + slot).
    type Key: Copy + Eq + Hash + Ord + Send + Sync;

    /// Value stored before the change in this block.
    type Value: Copy + Send + Sync;

    /// Decodes one block's changeset row.
    fn decode(raw: &[u8]) -> Result<Vec<Self>, ArchiveError>;

    /// Cache key for block `block`'s row.
    fn cache_key(block: u64) -> CacheKey;

    /// Wraps a decoded row for [`ReadCache`].
    fn entry(row: Arc<Vec<Self>>) -> CacheEntry;

    /// Extracts a row from a [`CacheEntry`] of this family.
    fn from_entry(entry: CacheEntry) -> Option<Arc<Vec<Self>>>;

    /// State-history posting key for `key`.
    fn state_key(key: Self::Key) -> StateKey;

    /// Orders this entry's key against `key` for binary search.
    fn cmp_key(&self, key: &Self::Key) -> Ordering;

    /// Returns the before-value recorded by this entry.
    fn before(&self) -> Self::Value;

    /// Formats `key` for error diagnostics.
    fn describe_key(key: &Self::Key) -> String;

    /// Returns this family's prefetched window from `state`.
    fn window(state: &ExecutionState) -> &ChangesetWindow<Self>;

    /// Returns this family's per-execution lookup memo from `state`.
    fn memo(state: &ExecutionState) -> &ReadMemo<Self::Key, Self::Value>;

    /// Reads `key` at `block` from `node` when unchanged through the archive head.
    fn read_node<'a, N: NodeState + ?Sized>(
        node: &'a N,
        block: u64,
        key: Self::Key,
    ) -> Pin<Box<dyn Future<Output = Result<Self::Value, ArchiveError>> + Send + 'a>>;

    /// Estimated resident bytes of `row`, including its cache entry overhead.
    fn bytes(row: &[Self]) -> usize {
        row.len().saturating_mul(size_of::<Self>()).saturating_add(CACHE_ENTRY_OVERHEAD)
    }
}

impl ChangeRow for AccountChange {
    const FAMILY: Family = Family::AccountChanges;
    type Key = Address;
    type Value = Option<AccountInfo>;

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

    fn state_key(key: Self::Key) -> StateKey {
        StateKey::account(key)
    }

    fn cmp_key(&self, key: &Self::Key) -> Ordering {
        self.address.cmp(key)
    }

    fn before(&self) -> Self::Value {
        self.before
    }

    fn describe_key(key: &Self::Key) -> String {
        key.to_string()
    }

    fn window(state: &ExecutionState) -> &ChangesetWindow<Self> {
        &state.accounts
    }

    fn memo(state: &ExecutionState) -> &ReadMemo<Self::Key, Self::Value> {
        &state.accounts_read
    }

    fn read_node<'a, N: NodeState + ?Sized>(
        node: &'a N,
        block: u64,
        key: Self::Key,
    ) -> Pin<Box<dyn Future<Output = Result<Self::Value, ArchiveError>> + Send + 'a>> {
        node.account_at(block, key)
    }
}

impl ChangeRow for StorageChange {
    const FAMILY: Family = Family::StorageChanges;
    type Key = (Address, B256);
    type Value = U256;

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

    fn state_key(key: Self::Key) -> StateKey {
        StateKey::storage(key.0, key.1)
    }

    fn cmp_key(&self, key: &Self::Key) -> Ordering {
        (self.address, self.slot).cmp(key)
    }

    fn before(&self) -> Self::Value {
        self.before
    }

    fn describe_key(key: &Self::Key) -> String {
        format!("{} {}", key.0, key.1)
    }

    fn window(state: &ExecutionState) -> &ChangesetWindow<Self> {
        &state.storage
    }

    fn memo(state: &ExecutionState) -> &ReadMemo<Self::Key, Self::Value> {
        &state.storage_read
    }

    fn read_node<'a, N: NodeState + ?Sized>(
        node: &'a N,
        block: u64,
        key: Self::Key,
    ) -> Pin<Box<dyn Future<Output = Result<Self::Value, ArchiveError>> + Send + 'a>> {
        node.storage_at(block, key.0, key.1)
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
    pub fn find(&self, probe: impl Fn(&T) -> Ordering) -> Option<&T> {
        self.rows.iter().find_map(|row| row.binary_search_by(&probe).ok().map(|index| &row[index]))
    }
}

/// A state key's postings over segments `from..=to`: the key changed in exactly the blocks of
/// `postings` there, and in no other block of those segments. A segment without a posting row
/// is absent. Published segments never change, so this stays true for later requests; a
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

    /// Estimated resident bytes, including the cache entry overhead.
    pub fn bytes(&self) -> usize {
        self.postings.iter().fold(CACHE_ENTRY_OVERHEAD, |sum, (_, set)| {
            sum.saturating_add(size_of::<(u64, OffsetSet)>() + set.bits.serialized_size())
        })
    }
}

/// The reader cache's entries and their estimated resident bytes.
#[derive(Debug)]
pub struct CacheEntries {
    /// Entries with their estimated bytes, least recently used first out.
    pub lru: LruCache<CacheKey, (CacheEntry, usize)>,
    /// Sum of the entries' estimated bytes.
    pub bytes: usize,
}

/// The reader's cross-request cache of decoded changeset rows, state postings, verified
/// header hashes, locators, and verified blocks, bounded by estimated bytes and evicted
/// least recently used first. Budget `0` caches nothing.
#[derive(Debug)]
pub struct ReadCache {
    /// Byte budget.
    pub budget: usize,
    /// The cached entries.
    pub entries: Mutex<CacheEntries>,
}

impl ReadCache {
    /// Creates an empty cache of `budget` bytes.
    pub fn new(budget: usize) -> Self {
        Self { budget, entries: Mutex::new(CacheEntries { lru: LruCache::unbounded(), bytes: 0 }) }
    }

    /// Returns the entry at `key`, marking it as recently used.
    pub fn get(&self, key: &CacheKey) -> Option<CacheEntry> {
        if self.budget == 0 {
            return None;
        }
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.lru.get(key).map(|(entry, _)| entry.clone())
    }

    /// Stores `entry` of estimated `bytes` at `key`, evicting the least recently used entries
    /// past the budget. An entry larger than the whole budget is not stored, and a zero-budget
    /// cache stores nothing.
    pub fn insert(&self, key: CacheKey, entry: CacheEntry, bytes: usize) {
        if self.budget == 0 {
            return;
        }
        // Charge at least 1 byte so zero-weight entries cannot accumulate past the byte budget
        // without ever being evicted (T5/T6).
        let bytes = bytes.max(1);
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
/// and the accounts/slots it resolved. Built by [`crate::ArchiveReader::prefetch_in`].
#[derive(Debug)]
pub struct ExecutionState {
    /// Block whose post-state the execution reads.
    pub base: u64,
    /// Prefetched account changes.
    pub accounts: ChangesetWindow<AccountChange>,
    /// Prefetched storage changes.
    pub storage: ChangesetWindow<StorageChange>,
    /// The archive head once the node's hash at it matched the marker.
    pub node_head: OnceLock<u64>,
    /// Accounts read outside the window, shared across readers in the execution.
    pub accounts_read: ReadMemo<Address, Option<AccountInfo>>,
    /// Slots read outside the window, shared across readers in the execution.
    pub storage_read: ReadMemo<(Address, B256), U256>,
}

impl ExecutionState {
    /// State with no prefetched window.
    pub fn unprefetched(base: u64) -> Self {
        Self {
            base,
            accounts: ChangesetWindow::empty(base),
            storage: ChangesetWindow::empty(base),
            node_head: OnceLock::new(),
            accounts_read: Mutex::default(),
            storage_read: Mutex::default(),
        }
    }

    /// Looks up a resolved or prefetched value in `window` or `memo` without a store read.
    pub fn known<K, V, T>(
        window: &ChangesetWindow<T>,
        memo: &ReadMemo<K, V>,
        key: &K,
        probe: impl Fn(&T) -> Ordering,
        extract: impl Fn(&T) -> V,
    ) -> Option<V>
    where
        K: Eq + std::hash::Hash,
        V: Copy,
    {
        if let Some(change) = window.find(probe) {
            return Some(extract(change));
        }
        let read = memo.lock().unwrap_or_else(PoisonError::into_inner);
        read.get(key).and_then(|cell| cell.get().copied())
    }

    /// The account at `base` if this state already holds it (in the window or resolved),
    /// without a store read.
    pub fn known_account(&self, address: Address) -> Option<Option<AccountInfo>> {
        Self::known(
            &self.accounts,
            &self.accounts_read,
            &address,
            |c| c.address.cmp(&address),
            |c| c.before,
        )
    }

    /// The slot at `base` if this state already holds it, without a store read.
    pub fn known_storage(&self, address: Address, slot: B256) -> Option<U256> {
        Self::known(
            &self.storage,
            &self.storage_read,
            &(address, slot),
            |c| (c.address, c.slot).cmp(&(address, slot)),
            |c| c.before,
        )
    }

    /// Estimated resident bytes of both prefetched windows' rows.
    pub fn window_bytes(&self) -> usize {
        let accounts = self.accounts.rows.iter().map(|row| AccountChange::bytes(row));
        let storage = self.storage.rows.iter().map(|row| StorageChange::bytes(row));
        accounts.chain(storage).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_cache_evicts_past_its_budget() {
        let cache = ReadCache::new(250);
        let entry = CacheEntry::HeaderHash(B256::repeat_byte(1));
        cache.insert(CacheKey::HeaderHash(1), entry.clone(), 100);
        cache.insert(CacheKey::HeaderHash(2), entry.clone(), 100);
        // Touch key 1 so key 2 becomes LRU.
        assert!(cache.get(&CacheKey::HeaderHash(1)).is_some());
        cache.insert(CacheKey::HeaderHash(3), entry.clone(), 100);
        assert!(cache.get(&CacheKey::HeaderHash(1)).is_some(), "recently used kept");
        assert!(cache.get(&CacheKey::HeaderHash(2)).is_none(), "lru evicted");
        assert!(cache.get(&CacheKey::HeaderHash(3)).is_some(), "new entry kept");

        // Entry larger than the whole budget is not stored and does not evict existing entries.
        cache.insert(CacheKey::HeaderHash(4), entry.clone(), 300);
        assert!(cache.get(&CacheKey::HeaderHash(4)).is_none());
        assert!(cache.get(&CacheKey::HeaderHash(1)).is_some());

        // Budget 0 caches nothing, even for zero-byte entries.
        let zero = ReadCache::new(0);
        zero.insert(CacheKey::HeaderHash(1), entry.clone(), 1);
        zero.insert(CacheKey::HeaderHash(2), entry.clone(), 0);
        assert!(zero.get(&CacheKey::HeaderHash(1)).is_none());
        assert_eq!(zero.entries.lock().unwrap().lru.len(), 0, "zero-budget cache stays empty");

        // Zero-weight entries on a positive budget still count at least 1 byte and evict properly.
        let small = ReadCache::new(2);
        for n in 0..5u64 {
            small.insert(CacheKey::HeaderHash(n), entry.clone(), 0);
        }
        assert_eq!(small.entries.lock().unwrap().lru.len(), 2, "zero-weight entries bounded");
    }

    #[test]
    fn key_postings_merge_contiguous_and_replace_disjoint() {
        let a = KeyPostings { from: 0, to: 2, postings: vec![(1, OffsetSet::from_offsets([3]))] };
        let b = KeyPostings { from: 3, to: 5, postings: vec![(4, OffsetSet::from_offsets([0]))] };
        let merged = a.merge(b);
        assert_eq!(merged.from, 0);
        assert_eq!(merged.to, 5);
        assert_eq!(merged.postings.len(), 2);

        let disjoint = KeyPostings { from: 10, to: 12, postings: vec![] };
        let replaced = merged.merge(disjoint.clone());
        assert_eq!(replaced, disjoint);
    }
}
