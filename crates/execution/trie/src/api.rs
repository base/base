//! Storage API for external storage of intermediary trie nodes.

use std::{fmt::Debug, time::Duration};

use alloy_eips::{BlockNumHash, eip1898::BlockWithParent};
use alloy_primitives::{B256, U256};
use auto_impl::auto_impl;
use derive_more::AddAssign;
use reth_primitives_traits::Account;
use reth_trie::{
    hashed_cursor::{HashedCursor, HashedStorageCursor},
    trie_cursor::{TrieCursor, TrieStorageCursor},
};
use reth_trie_common::{
    BranchNodeCompact, HashedPostStateSorted, Nibbles, StoredNibbles, updates::TrieUpdatesSorted,
};

use crate::{
    BaseProofsStorageResult,
    db::{HashedStorageKey, StorageTrieKey},
};

/// Type alias for bulk storage branch entries: a list of (hashed address, storage nodes) pairs.
pub type StorageBranchEntries = Vec<(B256, Vec<(Nibbles, Option<BranchNodeCompact>)>)>;

/// Diff of trie updates and post state for a block.
#[derive(Debug, Clone, Default)]
pub struct BlockStateDiff {
    /// Trie updates for branch nodes
    pub sorted_trie_updates: TrieUpdatesSorted,
    /// Post state for leaf nodes (accounts and storage)
    pub sorted_post_state: HashedPostStateSorted,
}

impl BlockStateDiff {
    /// Extend the [` BlockStateDiff`] from other latest [`BlockStateDiff`]
    pub fn extend_ref(&mut self, other: &Self) {
        self.sorted_trie_updates.extend_ref_and_sort(&other.sorted_trie_updates);
        self.sorted_post_state.extend_ref_and_sort(&other.sorted_post_state);
    }
}

/// Counts of trie updates written to storage.
#[derive(Debug, Clone, Default, AddAssign, Eq, PartialEq)]
pub struct WriteCounts {
    /// Number of account trie updates written
    pub account_trie_updates_written_total: u64,
    /// Number of storage trie updates written
    pub storage_trie_updates_written_total: u64,
    /// Number of hashed accounts written
    pub hashed_accounts_written_total: u64,
    /// Number of hashed storages written
    pub hashed_storages_written_total: u64,
}

impl WriteCounts {
    /// Creates a new [`WriteCounts`].
    pub const fn new(
        account_trie_updates_written_total: u64,
        storage_trie_updates_written_total: u64,
        hashed_accounts_written_total: u64,
        hashed_storages_written_total: u64,
    ) -> Self {
        Self {
            account_trie_updates_written_total,
            storage_trie_updates_written_total,
            hashed_accounts_written_total,
            hashed_storages_written_total,
        }
    }
}

/// Duration metrics for block processing.
#[derive(Debug, Default, Clone)]
pub struct OperationDurations {
    /// Total time to process a block (end-to-end) in seconds
    pub total_duration_seconds: Duration,
    /// Time spent executing the block (EVM) in seconds
    pub execution_duration_seconds: Duration,
    /// Time spent calculating state root in seconds
    pub state_root_duration_seconds: Duration,
    /// Time spent writing trie updates to storage in seconds
    pub write_duration_seconds: Duration,
}

/// Trait for reading trie nodes from the database.
///
/// Only leaf nodes and some branch nodes are stored. The bottom layer of branch nodes
/// are not stored to reduce write amplification. This matches Reth's non-historical trie storage.
#[auto_impl(Arc)]
pub trait BaseProofsStore: Send + Sync + Debug {
    /// Cursor for iterating over trie branches.
    type StorageTrieCursor<'tx>: TrieStorageCursor + 'tx
    where
        Self: 'tx;

    /// Cursor for iterating over account trie branches.
    type AccountTrieCursor<'tx>: TrieCursor + 'tx
    where
        Self: 'tx;

    /// Cursor for iterating over storage leaves.
    type StorageCursor<'tx>: HashedStorageCursor<Value = U256> + Send + Sync + 'tx
    where
        Self: 'tx;

    /// Cursor for iterating over account leaves.
    type AccountHashedCursor<'tx>: HashedCursor<Value = Account> + Send + Sync + 'tx
    where
        Self: 'tx;

    /// Transaction type used by request-scoped cursor factories.
    type Tx<'tx>: Debug + Send + Sync
    where
        Self: 'tx;

    /// Default number of blocks pruned per commit by background pruning tasks.
    const DEFAULT_PRUNE_BATCH_SIZE: u64 = 2_000;

    /// Get the earliest block number and hash that has been stored
    ///
    /// This is used to determine the block number of trie nodes with block number 0.
    /// All earliest block numbers are stored in 0 to reduce updates required to prune trie nodes.
    fn get_earliest_block_number(&self) -> BaseProofsStorageResult<Option<(u64, B256)>>;

    /// Get the earliest block number and hash that has been stored, reusing `tx`.
    fn get_earliest_block_number_with_tx<'db>(
        &self,
        tx: &Self::Tx<'db>,
    ) -> BaseProofsStorageResult<Option<(u64, B256)>>
    where
        Self: 'db;

    /// Get the latest block number and hash that has been stored
    fn get_latest_block_number(&self) -> BaseProofsStorageResult<Option<(u64, B256)>>;

    /// Get the latest block number and hash that has been stored, reusing `tx`.
    fn get_latest_block_number_with_tx<'db>(
        &self,
        tx: &Self::Tx<'db>,
    ) -> BaseProofsStorageResult<Option<(u64, B256)>>
    where
        Self: 'db;

    /// Get a trie cursor for the storage backend
    fn storage_trie_cursor<'tx>(
        &'tx self,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageTrieCursor<'tx>>;

    /// Get a trie cursor for the account backend
    fn account_trie_cursor<'tx>(
        &'tx self,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountTrieCursor<'tx>>;

    /// Get a storage cursor for the storage backend
    fn storage_hashed_cursor<'tx>(
        &'tx self,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageCursor<'tx>>;

    /// Get an account hashed cursor for the storage backend
    fn account_hashed_cursor<'tx>(
        &'tx self,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountHashedCursor<'tx>>;

    /// Open a transaction for a request-scoped cursor factory.
    fn ro_tx<'tx>(&'tx self) -> BaseProofsStorageResult<Self::Tx<'tx>>;

    /// Storage trie cursor reusing `tx`.
    fn storage_trie_cursor_with_tx<'tx, 'db>(
        &self,
        tx: &'tx Self::Tx<'db>,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageTrieCursor<'tx>>
    where
        Self: 'db,
        'db: 'tx;

    /// Account trie cursor reusing `tx`.
    fn account_trie_cursor_with_tx<'tx, 'db>(
        &self,
        tx: &'tx Self::Tx<'db>,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountTrieCursor<'tx>>
    where
        Self: 'db,
        'db: 'tx;

    /// Storage hashed cursor reusing `tx`.
    fn storage_hashed_cursor_with_tx<'tx, 'db>(
        &self,
        tx: &'tx Self::Tx<'db>,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageCursor<'tx>>
    where
        Self: 'db,
        'db: 'tx;

    /// Account hashed cursor reusing `tx`.
    fn account_hashed_cursor_with_tx<'tx, 'db>(
        &self,
        tx: &'tx Self::Tx<'db>,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountHashedCursor<'tx>>
    where
        Self: 'db,
        'db: 'tx;

    /// Point lookup of the account at exactly `hashed_address`, reusing `tx`.
    ///
    /// Returns the newest version with block number <= `max_block_number`, or `None` if the key
    /// is absent or that version is a tombstone. Unlike seeking an
    /// [`AccountHashedCursor`](Self::AccountHashedCursor), this never scans neighboring keys.
    fn hashed_account_with_tx<'db>(
        &self,
        tx: &Self::Tx<'db>,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Option<Account>>
    where
        Self: 'db;

    /// Point lookup of storage slot `hashed_slot` of `hashed_address`, reusing `tx`.
    ///
    /// Returns the newest version with block number <= `max_block_number`, or `None` if the slot
    /// is absent, tombstoned, or zero. Unlike seeking a
    /// [`StorageCursor`](Self::StorageCursor), this never scans neighboring slots.
    fn hashed_storage_with_tx<'db>(
        &self,
        tx: &Self::Tx<'db>,
        hashed_address: B256,
        hashed_slot: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Option<U256>>
    where
        Self: 'db;

    /// Store a batch of trie updates.
    ///
    /// Storage deletions are represented by zero-valued slots and removed trie nodes.
    fn store_trie_updates(
        &self,
        block_ref: BlockWithParent,
        block_state_diff: BlockStateDiff,
    ) -> BaseProofsStorageResult<WriteCounts>;

    /// Fetch all updates for a given block number.
    fn fetch_trie_updates(&self, block_number: u64) -> BaseProofsStorageResult<BlockStateDiff>;

    /// Applies [`BlockStateDiff`] to the earliest state (updating/deleting nodes) and updates the
    /// earliest block number.
    fn prune_earliest_state(
        &self,
        new_earliest_block_ref: BlockWithParent,
    ) -> BaseProofsStorageResult<WriteCounts>;

    /// Remove account, storage and trie updates from historical storage for all blocks till
    /// the specified block (inclusive).
    fn unwind_history(&self, to: BlockWithParent) -> BaseProofsStorageResult<()>;

    /// Deletes all updates > `latest_common_block` and replaces them with the new updates.
    fn replace_updates(
        &self,
        latest_common_block: BlockNumHash,
        blocks_to_add: Vec<(BlockWithParent, BlockStateDiff)>,
    ) -> BaseProofsStorageResult<()>;

    /// Set the earliest block number and hash that has been stored
    fn set_earliest_block_number(
        &self,
        block_number: u64,
        hash: B256,
    ) -> BaseProofsStorageResult<()>;
}

/// Session-scoped store of trie updates that amortizes write overhead across multiple
/// block writes within a single batch.
///
/// Reads through the session observe writes from earlier [`BaseProofsBatchSession::store_trie_updates`]
/// calls in the same session, enabling cold catch-up where `block N+1` is computed against
/// `block N` written earlier in the same session.
///
/// All cursor methods mirror [`BaseProofsStore`] but read through the session's active view.
#[auto_impl(&mut)]
pub trait BaseProofsBatchSession: Send + Sync + Debug {
    /// Cursor for iterating over storage trie branches in the active session.
    type StorageTrieCursor<'a>: TrieStorageCursor + 'a
    where
        Self: 'a;

    /// Cursor for iterating over account trie branches in the active session.
    type AccountTrieCursor<'a>: TrieCursor + 'a
    where
        Self: 'a;

    /// Cursor for iterating over storage leaves in the active session.
    type StorageCursor<'a>: HashedStorageCursor<Value = U256> + Send + Sync + 'a
    where
        Self: 'a;

    /// Cursor for iterating over account leaves in the active session.
    type AccountHashedCursor<'a>: HashedCursor<Value = Account> + Send + Sync + 'a
    where
        Self: 'a;

    /// Earliest stored block number/hash visible to the active transaction.
    fn get_earliest_block_number(&self) -> BaseProofsStorageResult<Option<(u64, B256)>>;

    /// Latest stored block number/hash visible to this session (including writes from
    /// earlier [`store_trie_updates`] calls in this session).
    fn get_latest_block_number(&self) -> BaseProofsStorageResult<Option<(u64, B256)>>;

    /// Storage trie cursor reading through the active transaction.
    fn storage_trie_cursor(
        &self,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageTrieCursor<'_>>;

    /// Account trie cursor reading through the active transaction.
    fn account_trie_cursor(
        &self,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountTrieCursor<'_>>;

    /// Storage hashed cursor reading through the active transaction.
    fn storage_hashed_cursor(
        &self,
        hashed_address: B256,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::StorageCursor<'_>>;

    /// Account hashed cursor reading through the active transaction.
    fn account_hashed_cursor(
        &self,
        max_block_number: u64,
    ) -> BaseProofsStorageResult<Self::AccountHashedCursor<'_>>;

    /// Append-only write of `block_state_diff` for `block_ref` to the active session.
    /// Subsequent reads through this session observe the new state immediately.
    /// Durability semantics are backend-dependent; see [`BaseProofsBatchStore`].
    fn store_trie_updates(
        &mut self,
        block_ref: BlockWithParent,
        block_state_diff: BlockStateDiff,
    ) -> BaseProofsStorageResult<WriteCounts>;
}

/// Storage that can open a [`BaseProofsBatchSession`] for amortized multi-block writes.
///
/// **Atomicity is backend-dependent.** Callers must not rely on rollback:
/// - `MDBX`: commits atomically on `Ok`, rolls back on `Err`.
/// - `RocksDB`: each [`BaseProofsBatchSession::store_trie_updates`] call commits immediately;
///   if the closure returns `Err` after writing N blocks, those N blocks remain durable.
/// - In-memory (test double): no transactional rollback; partial writes remain visible.
///
/// The invariant all backends guarantee is **write ordering**: blocks are stored in strictly
/// ascending order of block number. Callers that need crash recovery must unwind to the last
/// consistent block rather than relying on atomic rollback.
pub trait BaseProofsBatchStore: BaseProofsStore {
    /// Session type for this backend.
    type BatchSession<'a>: BaseProofsBatchSession + 'a
    where
        Self: 'a;

    /// Run `f` inside one batch session. Atomicity and error-recovery semantics are
    /// backend-dependent; see the trait-level documentation.
    fn with_batch_session<R, F>(&self, f: F) -> BaseProofsStorageResult<R>
    where
        F: FnOnce(&mut Self::BatchSession<'_>) -> BaseProofsStorageResult<R>;
}

impl<T: BaseProofsBatchStore + 'static> BaseProofsBatchStore for std::sync::Arc<T> {
    type BatchSession<'a>
        = T::BatchSession<'a>
    where
        Self: 'a;

    fn with_batch_session<R, F>(&self, f: F) -> BaseProofsStorageResult<R>
    where
        F: FnOnce(&mut Self::BatchSession<'_>) -> BaseProofsStorageResult<R>,
    {
        (**self).with_batch_session(f)
    }
}

/// Status of the initial state anchor.
#[derive(Debug, Clone, Copy, Default)]
pub enum InitialStateStatus {
    /// Init isn't yet started
    #[default]
    NotStarted,
    /// Init is in progress (some tables may already be populated)
    InProgress,
    /// Init completed successfully (all tables done + earliest block set)
    Completed,
}

/// Anchor for the initial state.
#[derive(Debug, Clone, Default)]
pub struct InitialStateAnchor {
    /// The block for which the initial state is being initialized. None if initialization is not
    /// yet started.
    pub block: Option<BlockNumHash>,
    /// Whether initialization is still running or completed.
    pub status: InitialStateStatus,
    /// The latest key stored for `AccountTrieHistory`.
    pub latest_account_trie_key: Option<StoredNibbles>,
    /// The latest key stored for `StorageTrieHistory`.
    pub latest_storage_trie_key: Option<StorageTrieKey>,
    /// The latest key stored for `HashedAccountHistory`.
    pub latest_hashed_account_key: Option<B256>,
    /// The latest key stored for `HashedStorageHistory`.
    pub latest_hashed_storage_key: Option<HashedStorageKey>,
}

/// Trait for storing and retrieving the initial state anchor.
#[auto_impl(Arc)]
pub trait BaseProofsInitialStateStore: Send + Sync + Debug {
    /// Read the current anchor.
    fn initial_state_anchor(&self) -> BaseProofsStorageResult<InitialStateAnchor>;

    /// Create the anchor if it doesn't exist.
    /// Returns `Err` if an anchor already exists (prevents accidental overwrite).
    fn set_initial_state_anchor(&self, anchor: BlockNumHash) -> BaseProofsStorageResult<()>;

    /// Store a batch of account trie branches. Used for saving existing state. For live state
    /// capture, use [store_trie_updates](BaseProofsStore::store_trie_updates).
    fn store_account_branches(
        &self,
        account_nodes: Vec<(Nibbles, Option<BranchNodeCompact>)>,
    ) -> BaseProofsStorageResult<()>;

    /// Store a batch of storage trie branches. Used for saving existing state.
    fn store_storage_branches(
        &self,
        hashed_address: B256,
        storage_nodes: Vec<(Nibbles, Option<BranchNodeCompact>)>,
    ) -> BaseProofsStorageResult<()>;

    /// Store storage trie branches for multiple addresses in a single batch operation.
    ///
    /// The default implementation calls [`Self::store_storage_branches`] per address in ascending
    /// address order, so a crash mid-batch leaves only addresses above the resume key unwritten.
    /// Override this method on backends that can merge all writes into one durable commit (e.g.
    /// a single `RocksDB` `WriteBatch`) to avoid the per-address fsync cost during initialization.
    fn store_storage_branches_bulk(
        &self,
        mut entries: StorageBranchEntries,
    ) -> BaseProofsStorageResult<()> {
        entries.sort_by_key(|(hashed_address, _)| *hashed_address);
        for (hashed_address, nodes) in entries {
            self.store_storage_branches(hashed_address, nodes)?;
        }
        Ok(())
    }

    /// Store a batch of account trie leaf nodes. Used for saving existing state.
    fn store_hashed_accounts(
        &self,
        accounts: Vec<(B256, Option<Account>)>,
    ) -> BaseProofsStorageResult<()>;

    /// Store a batch of storage trie leaf nodes. Used for saving existing state.
    fn store_hashed_storages(
        &self,
        hashed_address: B256,
        storages: Vec<(B256, U256)>,
    ) -> BaseProofsStorageResult<()>;

    /// Store hashed storage slots for multiple addresses in a single batch operation.
    ///
    /// The default implementation calls [`Self::store_hashed_storages`] per address in ascending
    /// address order, so a crash mid-batch leaves only addresses above the resume key unwritten.
    /// Override this method on backends that can merge all writes into one durable commit (e.g.
    /// a single `RocksDB` `WriteBatch`) to avoid the per-address fsync cost during initialization.
    fn store_hashed_storages_bulk(
        &self,
        mut entries: Vec<(B256, Vec<(B256, U256)>)>,
    ) -> BaseProofsStorageResult<()> {
        entries.sort_by_key(|(hashed_address, _)| *hashed_address);
        for (hashed_address, storages) in entries {
            self.store_hashed_storages(hashed_address, storages)?;
        }
        Ok(())
    }

    /// Commit the initial state - mark the anchor as completed and also set the earliest block
    /// number to anchor.
    fn commit_initial_state(&self) -> BaseProofsStorageResult<BlockNumHash>;
}
