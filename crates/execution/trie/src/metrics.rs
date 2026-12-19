//! Storage wrapper that records metrics for all operations.

use std::{
    fmt::Debug,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_eips::{BlockNumHash, eip1898::BlockWithParent};
use alloy_primitives::{B256, U256};
use reth_db::DatabaseError;
use reth_primitives_traits::Account;
use reth_trie::{
    hashed_cursor::{HashedCursor, HashedStorageCursor},
    trie_cursor::{TrieCursor, TrieStorageCursor},
};
use reth_trie_common::{BranchNodeCompact, Nibbles};

use crate::{
    BaseProofsStorageResult, BaseProofsStore, BlockStateDiff,
    api::{
        BaseProofsBatchStore, BaseProofsInitialStateStore, InitialStateAnchor, OperationDurations,
        WriteCounts,
    },
    cursor,
};

/// Alias for [`BaseProofsStorageWithMetrics`].
pub type BaseProofsStorage<S> = BaseProofsStorageWithMetrics<S>;

/// Alias for [`TrieCursor`](cursor::BaseProofsTrieCursor) with metrics layer.
pub type BaseProofsTrieCursor<C> = cursor::BaseProofsTrieCursor<BaseProofsTrieCursorWithMetrics<C>>;

/// Alias for [`BaseProofsHashedAccountCursor`](cursor::BaseProofsHashedAccountCursor) with metrics
/// layer.
pub type BaseProofsHashedAccountCursor<C> =
    cursor::BaseProofsHashedAccountCursor<BaseProofsHashedCursorWithMetrics<C>>;

/// Alias for [`BaseProofsHashedStorageCursor`](cursor::BaseProofsHashedStorageCursor) with metrics
/// layer.
pub type BaseProofsHashedStorageCursor<C> =
    cursor::BaseProofsHashedStorageCursor<BaseProofsHashedCursorWithMetrics<C>>;

/// Types of storage operations that can be tracked.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum StorageOperation {
    /// Store account trie branch
    StoreAccountBranch,
    /// Store storage trie branch
    StoreStorageBranch,
    /// Store hashed account
    StoreHashedAccount,
    /// Store hashed storage
    StoreHashedStorage,
    /// Trie cursor seek exact operation
    TrieCursorSeekExact,
    /// Trie cursor seek
    TrieCursorSeek,
    /// Trie cursor next
    TrieCursorNext,
    /// Trie cursor current
    TrieCursorCurrent,
    /// Hashed cursor seek
    HashedCursorSeek,
    /// Hashed account or storage point lookup
    HashedCursorSeekExact,
    /// Hashed cursor next
    HashedCursorNext,
}

impl StorageOperation {
    /// Returns the operation as a string for metrics labels.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::StoreAccountBranch => "store_account_branch",
            Self::StoreStorageBranch => "store_storage_branch",
            Self::StoreHashedAccount => "store_hashed_account",
            Self::StoreHashedStorage => "store_hashed_storage",
            Self::TrieCursorSeekExact => "trie_cursor_seek_exact",
            Self::TrieCursorSeek => "trie_cursor_seek",
            Self::TrieCursorNext => "trie_cursor_next",
            Self::TrieCursorCurrent => "trie_cursor_current",
            Self::HashedCursorSeek => "hashed_cursor_seek",
            Self::HashedCursorSeekExact => "hashed_cursor_seek_exact",
            Self::HashedCursorNext => "hashed_cursor_next",
        }
    }
}

base_metrics::define_metrics! {
    base_trie.storage.operation,
    struct = OperationMetrics,
    #[describe("Duration of storage operations in seconds")]
    #[label(operation)]
    duration_seconds: histogram,
}

base_metrics::define_metrics! {
    base_trie.block,
    struct = BlockMetrics,
    #[describe("Total time to process a block (end-to-end) in seconds")]
    total_duration_seconds: histogram,
    #[describe("Time spent executing the block (EVM) in seconds")]
    execution_duration_seconds: histogram,
    #[describe("Time spent calculating state root in seconds")]
    state_root_duration_seconds: histogram,
    #[describe("Time spent writing trie updates to storage in seconds")]
    write_duration_seconds: histogram,
    #[describe("Number of trie updates written")]
    account_trie_updates_written_total: counter,
    #[describe("Number of storage trie updates written")]
    storage_trie_updates_written_total: counter,
    #[describe("Number of hashed accounts written")]
    hashed_accounts_written_total: counter,
    #[describe("Number of hashed storages written")]
    hashed_storages_written_total: counter,
    #[describe("Earliest block number that the proofs storage has stored")]
    earliest_number: gauge,
    #[describe("Latest block number that the proofs storage has stored")]
    latest_number: gauge,
}

/// Which state cursor a point read used.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum StateSeekKind {
    /// Account lookup.
    Account,
    /// Storage slot lookup.
    Storage,
}

impl StateSeekKind {
    /// Metric label for this seek. The only values are `account` and `storage`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Storage => "storage",
        }
    }
}

base_metrics::define_metrics! {
    base_trie.state,
    struct = StateMetrics,
    #[describe("Account and storage seeks")]
    #[label(name = "kind", default = ["account", "storage"])]
    reads: counter,
    #[describe("Seeks whose returned key was not the key requested")]
    #[label(name = "kind", default = ["account", "storage"])]
    misses: counter,
    #[describe("Time spent in account and storage seeks, in seconds")]
    #[label(name = "kind", default = ["account", "storage"])]
    seek_duration_seconds: histogram,
}

impl StateMetrics {
    /// Times one account or storage seek and counts it, including a seek that returns an error.
    /// A successful seek where `hit` returns `false` counts as a miss.
    pub fn record_seek<T, E>(
        kind: StateSeekKind,
        seek: impl FnOnce() -> Result<T, E>,
        hit: impl FnOnce(&T) -> bool,
    ) -> Result<T, E> {
        let label = kind.as_str();
        let result = {
            let _timer = base_metrics::timed!(Self::seek_duration_seconds(label));
            seek()
        };

        Self::reads(label).increment(1);
        if result.as_ref().is_ok_and(|value| !hit(value)) {
            Self::misses(label).increment(1);
        }
        result
    }
}

impl BlockMetrics {
    /// Record operation durations for the processing of a block.
    pub fn record_operation_durations(durations: &OperationDurations) {
        Self::total_duration_seconds().record(durations.total_duration_seconds);
        Self::execution_duration_seconds().record(durations.execution_duration_seconds);
        Self::state_root_duration_seconds().record(durations.state_root_duration_seconds);
        Self::write_duration_seconds().record(durations.write_duration_seconds);
    }

    /// Increment write counts of historical trie updates for a single block.
    pub fn increment_write_counts(counts: &WriteCounts) {
        Self::account_trie_updates_written_total()
            .increment(counts.account_trie_updates_written_total);
        Self::storage_trie_updates_written_total()
            .increment(counts.storage_trie_updates_written_total);
        Self::hashed_accounts_written_total().increment(counts.hashed_accounts_written_total);
        Self::hashed_storages_written_total().increment(counts.hashed_storages_written_total);
    }
}

/// Metrics for storage operations.
#[derive(Debug, Default, Clone)]
pub struct StorageMetrics;

impl StorageMetrics {
    /// Record a storage operation with timing.
    pub fn record_operation<R>(&self, operation: StorageOperation, f: impl FnOnce() -> R) -> R {
        base_metrics::time!(OperationMetrics::duration_seconds(operation.as_str()), { f() })
    }

    /// Record multiple items with the same duration.
    pub fn record_duration_per_item(
        &self,
        operation: StorageOperation,
        duration: Duration,
        count: usize,
    ) {
        if count > 0
            && let Some(count_u32) = u32::try_from(count).ok()
        {
            OperationMetrics::duration_seconds(operation.as_str())
                .record_many(duration / count_u32, count);
        }
    }
}

/// Wrapper for [`TrieCursor`] that records metrics.
#[derive(Debug, Clone)]
pub struct BaseProofsTrieCursorWithMetrics<C> {
    cursor: C,
    metrics: Arc<StorageMetrics>,
}

impl<C> BaseProofsTrieCursorWithMetrics<C> {
    /// Creates a new [`BaseProofsTrieCursorWithMetrics`].
    pub const fn new(cursor: C, metrics: Arc<StorageMetrics>) -> Self {
        Self { cursor, metrics }
    }
}

impl<C: TrieCursor> TrieCursor for BaseProofsTrieCursorWithMetrics<C> {
    #[inline]
    fn seek_exact(
        &mut self,
        path: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.metrics.record_operation(StorageOperation::TrieCursorSeekExact, || {
            self.cursor.seek_exact(path)
        })
    }

    #[inline]
    fn seek(
        &mut self,
        path: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.metrics.record_operation(StorageOperation::TrieCursorSeek, || self.cursor.seek(path))
    }

    #[inline]
    fn next(&mut self) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.metrics.record_operation(StorageOperation::TrieCursorNext, || self.cursor.next())
    }

    #[inline]
    fn current(&mut self) -> Result<Option<Nibbles>, DatabaseError> {
        self.metrics.record_operation(StorageOperation::TrieCursorCurrent, || self.cursor.current())
    }

    #[inline]
    fn reset(&mut self) {
        self.cursor.reset()
    }
}

impl<C: TrieStorageCursor> TrieStorageCursor for BaseProofsTrieCursorWithMetrics<C> {
    #[inline]
    fn set_hashed_address(&mut self, _hashed_address: B256) {
        self.cursor.set_hashed_address(_hashed_address)
    }
}

/// Wrapper for [`HashedCursor`] type that records metrics.
#[derive(Debug, Clone)]
pub struct BaseProofsHashedCursorWithMetrics<C> {
    cursor: C,
    metrics: Arc<StorageMetrics>,
}

impl<C> BaseProofsHashedCursorWithMetrics<C> {
    /// Creates a new [`BaseProofsHashedCursorWithMetrics`].
    pub const fn new(cursor: C, metrics: Arc<StorageMetrics>) -> Self {
        Self { cursor, metrics }
    }
}

impl<C: HashedCursor> HashedCursor for BaseProofsHashedCursorWithMetrics<C> {
    type Value = C::Value;

    #[inline]
    fn seek(&mut self, key: B256) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        self.metrics.record_operation(StorageOperation::HashedCursorSeek, || self.cursor.seek(key))
    }

    #[inline]
    fn next(&mut self) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        self.metrics.record_operation(StorageOperation::HashedCursorNext, || self.cursor.next())
    }

    #[inline]
    fn reset(&mut self) {
        self.cursor.reset()
    }
}

impl<C: HashedStorageCursor> HashedStorageCursor for BaseProofsHashedCursorWithMetrics<C> {
    #[inline]
    fn is_storage_empty(&mut self) -> Result<bool, DatabaseError> {
        self.cursor.is_storage_empty()
    }

    #[inline]
    fn set_hashed_address(&mut self, _hashed_address: B256) {
        self.cursor.set_hashed_address(_hashed_address)
    }
}

/// Wrapper around [`BaseProofsStore`] type that records metrics for all operations.
#[derive(Debug, Clone)]
pub struct BaseProofsStorageWithMetrics<S> {
    storage: S,
    metrics: Arc<StorageMetrics>,
    tx_acquisitions: Arc<AtomicU64>,
}

impl<S> BaseProofsStorageWithMetrics<S> {
    /// Initializes new [`StorageMetrics`] and wraps given storage instance.
    pub fn new(storage: S) -> Self {
        Self {
            storage,
            metrics: Arc::new(StorageMetrics),
            tx_acquisitions: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Read-only transactions acquired since this wrapper was created. Used by
    /// integration tests to verify request-scoped transaction sharing.
    pub fn tx_acquisitions(&self) -> u64 {
        self.tx_acquisitions.load(Ordering::Relaxed)
    }
}

impl<S> BaseProofsStore for BaseProofsStorageWithMetrics<S>
where
    S: BaseProofsStore,
{
    type StorageTrieCursor<'tx>
        = BaseProofsTrieCursorWithMetrics<S::StorageTrieCursor<'tx>>
    where
        Self: 'tx;
    type AccountTrieCursor<'tx>
        = BaseProofsTrieCursorWithMetrics<S::AccountTrieCursor<'tx>>
    where
        Self: 'tx;
    type StorageCursor<'tx>
        = BaseProofsHashedCursorWithMetrics<S::StorageCursor<'tx>>
    where
        Self: 'tx;
    type AccountHashedCursor<'tx>
        = BaseProofsHashedCursorWithMetrics<S::AccountHashedCursor<'tx>>
    where
        Self: 'tx;
    type Tx<'tx>
        = S::Tx<'tx>
    where
        Self: 'tx;

    const DEFAULT_PRUNE_BATCH_SIZE: u64 = S::DEFAULT_PRUNE_BATCH_SIZE;

    #[inline]
    fn get_earliest_block_number(&self) -> BaseProofsStorageResult<Option<(u64, B256)>> {
        self.storage.get_earliest_block_number()
    }

    #[inline]
    fn get_earliest_block_number_with_tx<'db>(
        &self,
        tx: &Self::Tx<'db>,
    ) -> BaseProofsStorageResult<Option<(u64, B256)>>
    where
        Self: 'db,
    {
        self.storage.get_earliest_block_number_with_tx(tx)
    }

    #[inline]
    fn get_latest_block_number(&self) -> BaseProofsStorageResult<Option<(u64, B256)>> {
        self.storage.get_latest_block_number()
    }

    #[inline]
    fn get_latest_block_number_with_tx<'db>(
        &self,
        tx: &Self::Tx<'db>,
    ) -> BaseProofsStorageResult<Option<(u64, B256)>>
    where
        Self: 'db,
    {
        self.storage.get_latest_block_number_with_tx(tx)
    }

    #[inline]
    fn storage_trie_cursor<'tx>(
        &'tx self,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageTrieCursor<'tx>> {
        let cursor = self.storage.storage_trie_cursor(hashed_address, max_block_number)?;
        Ok(BaseProofsTrieCursorWithMetrics::new(cursor, Arc::clone(&self.metrics)))
    }

    #[inline]
    fn account_trie_cursor<'tx>(
        &'tx self,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountTrieCursor<'tx>> {
        let cursor = self.storage.account_trie_cursor(max_block_number)?;
        Ok(BaseProofsTrieCursorWithMetrics::new(cursor, Arc::clone(&self.metrics)))
    }

    #[inline]
    fn storage_hashed_cursor<'tx>(
        &'tx self,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageCursor<'tx>> {
        let cursor = self.storage.storage_hashed_cursor(hashed_address, max_block_number)?;
        Ok(BaseProofsHashedCursorWithMetrics::new(cursor, Arc::clone(&self.metrics)))
    }

    #[inline]
    fn account_hashed_cursor<'tx>(
        &'tx self,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountHashedCursor<'tx>> {
        let cursor = self.storage.account_hashed_cursor(max_block_number)?;
        Ok(BaseProofsHashedCursorWithMetrics::new(cursor, Arc::clone(&self.metrics)))
    }

    #[inline]
    fn ro_tx<'tx>(&'tx self) -> BaseProofsStorageResult<Self::Tx<'tx>> {
        let tx = self.storage.ro_tx()?;
        self.tx_acquisitions.fetch_add(1, Ordering::Relaxed);
        Ok(tx)
    }

    #[inline]
    fn storage_trie_cursor_with_tx<'tx, 'db>(
        &self,
        tx: &'tx Self::Tx<'db>,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageTrieCursor<'tx>>
    where
        Self: 'db,
        'db: 'tx,
    {
        let cursor =
            self.storage.storage_trie_cursor_with_tx(tx, hashed_address, max_block_number)?;
        Ok(BaseProofsTrieCursorWithMetrics::new(cursor, Arc::clone(&self.metrics)))
    }

    #[inline]
    fn account_trie_cursor_with_tx<'tx, 'db>(
        &self,
        tx: &'tx Self::Tx<'db>,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountTrieCursor<'tx>>
    where
        Self: 'db,
        'db: 'tx,
    {
        let cursor = self.storage.account_trie_cursor_with_tx(tx, max_block_number)?;
        Ok(BaseProofsTrieCursorWithMetrics::new(cursor, Arc::clone(&self.metrics)))
    }

    #[inline]
    fn storage_hashed_cursor_with_tx<'tx, 'db>(
        &self,
        tx: &'tx Self::Tx<'db>,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageCursor<'tx>>
    where
        Self: 'db,
        'db: 'tx,
    {
        let cursor =
            self.storage.storage_hashed_cursor_with_tx(tx, hashed_address, max_block_number)?;
        Ok(BaseProofsHashedCursorWithMetrics::new(cursor, Arc::clone(&self.metrics)))
    }

    #[inline]
    fn account_hashed_cursor_with_tx<'tx, 'db>(
        &self,
        tx: &'tx Self::Tx<'db>,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountHashedCursor<'tx>>
    where
        Self: 'db,
        'db: 'tx,
    {
        let cursor = self.storage.account_hashed_cursor_with_tx(tx, max_block_number)?;
        Ok(BaseProofsHashedCursorWithMetrics::new(cursor, Arc::clone(&self.metrics)))
    }

    #[inline]
    fn hashed_account_with_tx<'db>(
        &self,
        tx: &Self::Tx<'db>,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Option<Account>>
    where
        Self: 'db,
    {
        self.metrics.record_operation(StorageOperation::HashedCursorSeekExact, || {
            self.storage.hashed_account_with_tx(tx, hashed_address, max_block_number)
        })
    }

    #[inline]
    fn hashed_storage_with_tx<'db>(
        &self,
        tx: &Self::Tx<'db>,
        hashed_address: B256,
        hashed_slot: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Option<U256>>
    where
        Self: 'db,
    {
        self.metrics.record_operation(StorageOperation::HashedCursorSeekExact, || {
            self.storage.hashed_storage_with_tx(tx, hashed_address, hashed_slot, max_block_number)
        })
    }

    #[inline]
    fn store_trie_updates(
        &self,
        block_ref: BlockWithParent,
        block_state_diff: BlockStateDiff,
    ) -> BaseProofsStorageResult<WriteCounts> {
        let result = self.storage.store_trie_updates(block_ref, block_state_diff)?;
        BlockMetrics::latest_number().set(block_ref.block.number as f64);
        Ok(result)
    }

    #[inline]
    fn fetch_trie_updates(&self, block_number: u64) -> BaseProofsStorageResult<BlockStateDiff> {
        self.storage.fetch_trie_updates(block_number)
    }
    #[inline]
    fn prune_earliest_state(
        &self,
        new_earliest_block_ref: BlockWithParent,
    ) -> BaseProofsStorageResult<WriteCounts> {
        let result = self.storage.prune_earliest_state(new_earliest_block_ref)?;
        BlockMetrics::earliest_number().set(new_earliest_block_ref.block.number as f64);
        Ok(result)
    }

    #[inline]
    fn unwind_history(&self, to: BlockWithParent) -> BaseProofsStorageResult<()> {
        self.storage.unwind_history(to)
    }

    #[inline]
    fn replace_updates(
        &self,
        latest_common_block: BlockNumHash,
        blocks_to_add: Vec<(BlockWithParent, BlockStateDiff)>,
    ) -> BaseProofsStorageResult<()> {
        self.storage.replace_updates(latest_common_block, blocks_to_add)
    }

    #[inline]
    fn set_earliest_block_number(
        &self,
        block_number: u64,
        hash: B256,
    ) -> BaseProofsStorageResult<()> {
        BlockMetrics::earliest_number().set(block_number as f64);
        self.storage.set_earliest_block_number(block_number, hash)
    }
}

impl<S> BaseProofsBatchStore for BaseProofsStorageWithMetrics<S>
where
    S: BaseProofsBatchStore + 'static,
{
    type BatchSession<'a>
        = S::BatchSession<'a>
    where
        Self: 'a;

    #[inline]
    fn with_batch_session<R, F>(&self, f: F) -> BaseProofsStorageResult<R>
    where
        F: FnOnce(&mut Self::BatchSession<'_>) -> BaseProofsStorageResult<R>,
    {
        self.storage.with_batch_session(f)
    }
}

impl<S> BaseProofsInitialStateStore for BaseProofsStorageWithMetrics<S>
where
    S: BaseProofsInitialStateStore,
{
    #[inline]
    fn initial_state_anchor(&self) -> BaseProofsStorageResult<InitialStateAnchor> {
        self.storage.initial_state_anchor()
    }

    #[inline]
    fn set_initial_state_anchor(&self, anchor: BlockNumHash) -> BaseProofsStorageResult<()> {
        self.storage.set_initial_state_anchor(anchor)
    }

    #[inline]
    fn store_account_branches(
        &self,
        account_nodes: Vec<(Nibbles, Option<BranchNodeCompact>)>,
    ) -> BaseProofsStorageResult<()> {
        let count = account_nodes.len();
        let start = Instant::now();
        let result = self.storage.store_account_branches(account_nodes);
        let duration = start.elapsed();

        if count > 0 {
            self.metrics.record_duration_per_item(
                StorageOperation::StoreAccountBranch,
                duration,
                count,
            );
        }

        result
    }

    #[inline]
    fn store_storage_branches(
        &self,
        hashed_address: B256,
        storage_nodes: Vec<(Nibbles, Option<BranchNodeCompact>)>,
    ) -> BaseProofsStorageResult<()> {
        let count = storage_nodes.len();
        let start = Instant::now();
        let result = self.storage.store_storage_branches(hashed_address, storage_nodes);
        let duration = start.elapsed();

        if count > 0 {
            self.metrics.record_duration_per_item(
                StorageOperation::StoreStorageBranch,
                duration,
                count,
            );
        }

        result
    }

    #[inline]
    fn store_storage_branches_bulk(
        &self,
        entries: Vec<(B256, Vec<(Nibbles, Option<BranchNodeCompact>)>)>,
    ) -> BaseProofsStorageResult<()> {
        let count: usize = entries.iter().map(|(_, v)| v.len()).sum();
        let start = Instant::now();
        let result = self.storage.store_storage_branches_bulk(entries);
        let duration = start.elapsed();

        if count > 0 {
            self.metrics.record_duration_per_item(
                StorageOperation::StoreStorageBranch,
                duration,
                count,
            );
        }

        result
    }

    #[inline]
    fn store_hashed_accounts(
        &self,
        accounts: Vec<(B256, Option<Account>)>,
    ) -> BaseProofsStorageResult<()> {
        let count = accounts.len();
        let start = Instant::now();
        let result = self.storage.store_hashed_accounts(accounts);
        let duration = start.elapsed();

        if count > 0 {
            self.metrics.record_duration_per_item(
                StorageOperation::StoreHashedAccount,
                duration,
                count,
            );
        }

        result
    }

    #[inline]
    fn store_hashed_storages(
        &self,
        hashed_address: B256,
        storages: Vec<(B256, U256)>,
    ) -> BaseProofsStorageResult<()> {
        let count = storages.len();
        let start = Instant::now();
        let result = self.storage.store_hashed_storages(hashed_address, storages);
        let duration = start.elapsed();

        if count > 0 {
            self.metrics.record_duration_per_item(
                StorageOperation::StoreHashedStorage,
                duration,
                count,
            );
        }

        result
    }

    #[inline]
    fn store_hashed_storages_bulk(
        &self,
        entries: Vec<(B256, Vec<(B256, U256)>)>,
    ) -> BaseProofsStorageResult<()> {
        let count: usize = entries.iter().map(|(_, v)| v.len()).sum();
        let start = Instant::now();
        let result = self.storage.store_hashed_storages_bulk(entries);
        let duration = start.elapsed();

        if count > 0 {
            self.metrics.record_duration_per_item(
                StorageOperation::StoreHashedStorage,
                duration,
                count,
            );
        }

        result
    }

    #[inline]
    fn commit_initial_state(&self) -> BaseProofsStorageResult<BlockNumHash> {
        let block = self.storage.commit_initial_state()?;
        BlockMetrics::earliest_number().set(block.number as f64);
        Ok(block)
    }
}

impl<S> From<S> for BaseProofsStorageWithMetrics<S>
where
    S: BaseProofsStore + Clone + 'static,
{
    fn from(storage: S) -> Self {
        Self::new(storage)
    }
}
