//! Implements [`TrieCursorFactory`] and [`HashedCursorFactory`] for [`BaseProofsStore`] types.
//!
//! Both factories borrow one read-only [`BaseProofsStore::Tx`] for their entire lifetime
//! and route every cursor allocation through the `*_with_tx` fast path. This mirrors
//! reth's own `DatabaseTrieCursorFactory` / `DatabaseHashedCursorFactory` pattern and is
//! what lets proof, state-root, and witness requests acquire exactly one MDBX
//! transaction.

use alloy_primitives::{B256, U256};
use reth_db::DatabaseError;
use reth_primitives_traits::Account;
use reth_trie::{
    hashed_cursor::{
        HashedCursor, HashedCursorFactory, HashedPostStateCursor, HashedPostStateCursorValue,
        HashedStorageCursor,
    },
    trie_cursor::TrieCursorFactory,
};
use reth_trie_common::HashedPostStateSorted;

use crate::{
    BaseProofsHashedAccountCursor, BaseProofsHashedStorageCursor, BaseProofsStorage,
    BaseProofsStore, BaseProofsTrieCursor,
    api::BaseProofsBatchSession,
    cursor::{
        BaseProofsHashedAccountCursor as RawHashedAccountCursor,
        BaseProofsHashedStorageCursor as RawHashedStorageCursor,
        BaseProofsTrieCursor as RawTrieCursor,
    },
};

/// Request-scoped factory that opens trie cursors against a shared read-only transaction.
///
/// Holds a borrow of the transaction so every cursor allocation reuses the same MDBX
/// reader slot. See [`BaseProofsStore::Tx`] for the underlying contention story.
#[derive(Debug, Clone)]
pub struct BaseProofsTrieCursorFactory<'tx, 'db, S: BaseProofsStore> {
    storage: &'db BaseProofsStorage<S>,
    tx: &'tx <BaseProofsStorage<S> as BaseProofsStore>::Tx<'db>,
    block_number: u64,
}

impl<'tx, 'db, S: BaseProofsStore> BaseProofsTrieCursorFactory<'tx, 'db, S> {
    /// Initializes a request-scoped trie cursor factory bound to `tx`.
    pub const fn new(
        storage: &'db BaseProofsStorage<S>,
        tx: &'tx <BaseProofsStorage<S> as BaseProofsStore>::Tx<'db>,
        block_number: u64,
    ) -> Self {
        Self { storage, tx, block_number }
    }
}

impl<'tx, 'db, S> TrieCursorFactory for BaseProofsTrieCursorFactory<'tx, 'db, S>
where
    for<'a> S: BaseProofsStore + 'db,
    'db: 'tx,
{
    type AccountTrieCursor<'a>
        = BaseProofsTrieCursor<S::AccountTrieCursor<'a>>
    where
        Self: 'a;
    type StorageTrieCursor<'a>
        = BaseProofsTrieCursor<S::StorageTrieCursor<'a>>
    where
        Self: 'a;

    fn account_trie_cursor(&self) -> Result<Self::AccountTrieCursor<'_>, DatabaseError> {
        Ok(BaseProofsTrieCursor::new(
            self.storage.account_trie_cursor_with_tx(self.tx, self.block_number)?,
        ))
    }

    fn storage_trie_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageTrieCursor<'_>, DatabaseError> {
        Ok(BaseProofsTrieCursor::new(self.storage.storage_trie_cursor_with_tx(
            self.tx,
            hashed_address,
            self.block_number,
        )?))
    }
}

/// Request-scoped factory that opens hashed cursors against a shared read-only transaction.
///
/// Mirror of [`BaseProofsTrieCursorFactory`] for the hashed account/storage tries.
#[derive(Debug, Clone)]
pub struct BaseProofsHashedAccountCursorFactory<'tx, 'db, S: BaseProofsStore> {
    storage: &'db BaseProofsStorage<S>,
    tx: &'tx <BaseProofsStorage<S> as BaseProofsStore>::Tx<'db>,
    block_number: u64,
}

impl<'tx, 'db, S: BaseProofsStore> BaseProofsHashedAccountCursorFactory<'tx, 'db, S> {
    /// Initializes a request-scoped hashed cursor factory bound to `tx`.
    pub const fn new(
        storage: &'db BaseProofsStorage<S>,
        tx: &'tx <BaseProofsStorage<S> as BaseProofsStore>::Tx<'db>,
        block_number: u64,
    ) -> Self {
        Self { storage, tx, block_number }
    }
}

impl<'tx, 'db, S> HashedCursorFactory for BaseProofsHashedAccountCursorFactory<'tx, 'db, S>
where
    for<'a> S: BaseProofsStore + 'db,
    'db: 'tx,
{
    type AccountCursor<'a>
        = BaseProofsHashedAccountCursor<S::AccountHashedCursor<'a>>
    where
        Self: 'a;
    type StorageCursor<'a>
        = BaseProofsHashedStorageCursor<S::StorageCursor<'a>>
    where
        Self: 'a;

    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        Ok(BaseProofsHashedAccountCursor::new(
            self.storage.account_hashed_cursor_with_tx(self.tx, self.block_number)?,
        ))
    }

    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        Ok(BaseProofsHashedStorageCursor::new(self.storage.storage_hashed_cursor_with_tx(
            self.tx,
            hashed_address,
            self.block_number,
        )?))
    }
}

/// Session-scoped trie cursor factory backed by a [`BaseProofsBatchSession`].
///
/// Cursors read from the session's active transaction and therefore observe writes
/// from earlier `store_trie_updates` calls in the same session.
#[derive(Debug)]
pub struct BaseProofsBatchTrieCursorFactory<'a, S: BaseProofsBatchSession> {
    session: &'a S,
    block_number: u64,
}

impl<S: BaseProofsBatchSession> Clone for BaseProofsBatchTrieCursorFactory<'_, S> {
    fn clone(&self) -> Self {
        Self { session: self.session, block_number: self.block_number }
    }
}

impl<'a, S: BaseProofsBatchSession> BaseProofsBatchTrieCursorFactory<'a, S> {
    /// Initializes a session-scoped trie cursor factory.
    pub const fn new(session: &'a S, block_number: u64) -> Self {
        Self { session, block_number }
    }
}

impl<S> TrieCursorFactory for BaseProofsBatchTrieCursorFactory<'_, S>
where
    S: BaseProofsBatchSession,
{
    type AccountTrieCursor<'a>
        = RawTrieCursor<S::AccountTrieCursor<'a>>
    where
        Self: 'a;
    type StorageTrieCursor<'a>
        = RawTrieCursor<S::StorageTrieCursor<'a>>
    where
        Self: 'a;

    fn account_trie_cursor(&self) -> Result<Self::AccountTrieCursor<'_>, DatabaseError> {
        Ok(RawTrieCursor::new(self.session.account_trie_cursor(self.block_number)?))
    }

    fn storage_trie_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageTrieCursor<'_>, DatabaseError> {
        Ok(RawTrieCursor::new(self.session.storage_trie_cursor(hashed_address, self.block_number)?))
    }
}

/// Session-scoped hashed cursor factory backed by a [`BaseProofsBatchSession`].
#[derive(Debug)]
pub struct BaseProofsBatchHashedAccountCursorFactory<'a, S: BaseProofsBatchSession> {
    session: &'a S,
    block_number: u64,
}

impl<S: BaseProofsBatchSession> Clone for BaseProofsBatchHashedAccountCursorFactory<'_, S> {
    fn clone(&self) -> Self {
        Self { session: self.session, block_number: self.block_number }
    }
}

impl<'a, S: BaseProofsBatchSession> BaseProofsBatchHashedAccountCursorFactory<'a, S> {
    /// Initializes a session-scoped hashed cursor factory.
    pub const fn new(session: &'a S, block_number: u64) -> Self {
        Self { session, block_number }
    }
}

impl<S> HashedCursorFactory for BaseProofsBatchHashedAccountCursorFactory<'_, S>
where
    S: BaseProofsBatchSession,
{
    type AccountCursor<'a>
        = RawHashedAccountCursor<S::AccountHashedCursor<'a>>
    where
        Self: 'a;
    type StorageCursor<'a>
        = RawHashedStorageCursor<S::StorageCursor<'a>>
    where
        Self: 'a;

    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        Ok(RawHashedAccountCursor::new(self.session.account_hashed_cursor(self.block_number)?))
    }

    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        Ok(RawHashedStorageCursor::new(
            self.session.storage_hashed_cursor(hashed_address, self.block_number)?,
        ))
    }
}

/// Wraps a [`HashedCursorFactory`] with a [`HashedPostStateSorted`] overlay only when that overlay
/// contains updates for the cursor kind being opened.
///
/// Bypassing `HashedPostStateCursorFactory` when there are no storage overlay entries avoids
/// [`HashedPostStateCursor::is_storage_empty`] falling back to `seek(B256::ZERO)`, so read-only
/// historical proofs and witnesses hit [`CursorResultCache`](crate::CursorResultCache) and the
/// underlying storage cursor's `is_storage_empty()` directly.
#[derive(Debug, Clone)]
pub struct OptionalHashedPostStateCursorFactory<'a, CF> {
    factory: CF,
    post_state: &'a HashedPostStateSorted,
    has_storage_overlay: bool,
}

impl<'a, CF> OptionalHashedPostStateCursorFactory<'a, CF> {
    /// Creates an optional overlay factory over `factory` and `post_state`.
    pub fn new(factory: CF, post_state: &'a HashedPostStateSorted) -> Self {
        let has_storage_overlay = post_state.storages.values().any(|storage| !storage.is_empty());
        Self { factory, post_state, has_storage_overlay }
    }
}

impl<'a, CF> HashedCursorFactory for OptionalHashedPostStateCursorFactory<'a, CF>
where
    CF: HashedCursorFactory,
{
    type AccountCursor<'cursor>
        = OptionalHashedCursor<'a, CF::AccountCursor<'cursor>, Option<Account>>
    where
        Self: 'cursor;
    type StorageCursor<'cursor>
        = OptionalHashedCursor<'a, CF::StorageCursor<'cursor>, U256>
    where
        Self: 'cursor;

    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        let cursor = self.factory.hashed_account_cursor()?;
        if self.post_state.accounts.is_empty() {
            Ok(OptionalHashedCursor::Direct(cursor))
        } else {
            Ok(OptionalHashedCursor::Overlay(HashedPostStateCursor::new_account(
                cursor,
                self.post_state,
            )))
        }
    }

    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        let cursor = self.factory.hashed_storage_cursor(hashed_address)?;
        if self.has_storage_overlay {
            Ok(OptionalHashedCursor::Overlay(HashedPostStateCursor::new_storage(
                cursor,
                self.post_state,
                hashed_address,
            )))
        } else {
            Ok(OptionalHashedCursor::Direct(cursor))
        }
    }
}

/// Cursor returned by [`OptionalHashedPostStateCursorFactory`]: either the underlying cursor
/// directly or wrapped in [`HashedPostStateCursor`].
#[derive(Debug)]
pub enum OptionalHashedCursor<'a, C, V: HashedPostStateCursorValue> {
    /// No overlay entries; read directly from the underlying cursor.
    Direct(C),
    /// Overlay entries present; merge overlay over the underlying cursor.
    Overlay(HashedPostStateCursor<'a, C, V>),
}

impl<C, V> HashedCursor for OptionalHashedCursor<'_, C, V>
where
    C: HashedCursor<Value = V::NonZero>,
    V: HashedPostStateCursorValue,
{
    type Value = V::NonZero;

    fn seek(&mut self, key: B256) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        match self {
            Self::Direct(cursor) => cursor.seek(key),
            Self::Overlay(cursor) => cursor.seek(key),
        }
    }

    fn next(&mut self) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        match self {
            Self::Direct(cursor) => cursor.next(),
            Self::Overlay(cursor) => cursor.next(),
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Direct(cursor) => cursor.reset(),
            Self::Overlay(cursor) => cursor.reset(),
        }
    }
}

impl<C> HashedStorageCursor for OptionalHashedCursor<'_, C, U256>
where
    C: HashedStorageCursor<Value = U256>,
{
    fn is_storage_empty(&mut self) -> Result<bool, DatabaseError> {
        match self {
            Self::Direct(cursor) => cursor.is_storage_empty(),
            Self::Overlay(cursor) => cursor.is_storage_empty(),
        }
    }

    fn set_hashed_address(&mut self, hashed_address: B256) {
        match self {
            Self::Direct(cursor) => cursor.set_hashed_address(hashed_address),
            Self::Overlay(cursor) => cursor.set_hashed_address(hashed_address),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use alloy_primitives::{B256, U256};
    use reth_db::DatabaseError;
    use reth_primitives_traits::Account;
    use reth_trie::hashed_cursor::{HashedCursor, HashedCursorFactory, HashedStorageCursor};
    use reth_trie_common::{HashedPostState, HashedStorage};

    use super::*;
    use crate::{CachedHashedCursorFactory, CursorResultCache};

    #[derive(Debug, Clone)]
    struct CountingStorageFactory {
        is_empty_calls: Arc<AtomicUsize>,
        seek_calls: Arc<AtomicUsize>,
        entries: Vec<(B256, U256)>,
    }

    #[derive(Debug)]
    struct CountingAccountCursor;

    impl HashedCursor for CountingAccountCursor {
        type Value = Account;

        fn seek(&mut self, _key: B256) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
            Ok(None)
        }

        fn next(&mut self) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
            Ok(None)
        }

        fn reset(&mut self) {}
    }

    #[derive(Debug)]
    struct CountingStorageCursor {
        is_empty_calls: Arc<AtomicUsize>,
        seek_calls: Arc<AtomicUsize>,
        entries: Vec<(B256, U256)>,
        idx: usize,
    }

    impl HashedCursor for CountingStorageCursor {
        type Value = U256;

        fn seek(&mut self, key: B256) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
            self.seek_calls.fetch_add(1, Ordering::Relaxed);
            self.idx = self.entries.partition_point(|(k, _)| *k < key);
            Ok(self.entries.get(self.idx).copied())
        }

        fn next(&mut self) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
            self.idx += 1;
            Ok(self.entries.get(self.idx).copied())
        }

        fn reset(&mut self) {
            self.idx = 0;
        }
    }

    impl HashedStorageCursor for CountingStorageCursor {
        fn is_storage_empty(&mut self) -> Result<bool, DatabaseError> {
            self.is_empty_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.entries.is_empty())
        }

        fn set_hashed_address(&mut self, _hashed_address: B256) {
            self.idx = 0;
        }
    }

    impl HashedCursorFactory for CountingStorageFactory {
        type AccountCursor<'a> = CountingAccountCursor;
        type StorageCursor<'a> = CountingStorageCursor;

        fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
            Ok(CountingAccountCursor)
        }

        fn hashed_storage_cursor(
            &self,
            _hashed_address: B256,
        ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
            Ok(CountingStorageCursor {
                is_empty_calls: Arc::clone(&self.is_empty_calls),
                seek_calls: Arc::clone(&self.seek_calls),
                entries: self.entries.clone(),
                idx: 0,
            })
        }
    }

    #[test]
    fn empty_overlay_delegates_is_storage_empty_and_populates_cursor_cache() {
        let addr = B256::repeat_byte(0x11);
        let is_empty_calls = Arc::new(AtomicUsize::new(0));
        let seek_calls = Arc::new(AtomicUsize::new(0));
        let base = CountingStorageFactory {
            is_empty_calls: Arc::clone(&is_empty_calls),
            seek_calls: Arc::clone(&seek_calls),
            entries: vec![],
        };
        let cache = CursorResultCache::default();
        let cached = CachedHashedCursorFactory::new(base, &cache);

        // Both an empty HashedPostState and one containing only an empty HashedStorage entry
        // must bypass HashedPostStateCursor and delegate directly to the cached storage cursor.
        let mut state_with_empty_storage = HashedPostState::default();
        state_with_empty_storage.storages.insert(addr, HashedStorage::default());
        let sorted_empty = HashedPostState::default().into_sorted();
        let sorted_empty_storage = state_with_empty_storage.into_sorted();

        for sorted in [&sorted_empty, &sorted_empty_storage] {
            let overlay = OptionalHashedPostStateCursorFactory::new(cached.clone(), sorted);
            let mut cursor = overlay.hashed_storage_cursor(addr).unwrap();
            assert!(cursor.is_storage_empty().unwrap());
            drop(cursor);
        }

        assert_eq!(seek_calls.load(Ordering::Relaxed), 0, "must not fall back to seek(B256::ZERO)");
        assert_eq!(
            is_empty_calls.load(Ordering::Relaxed),
            1,
            "second call should hit CursorResultCache::empty_storages"
        );
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 1);
    }

    #[test]
    fn non_empty_storage_overlay_merges_additions_and_deletions() {
        let addr = B256::repeat_byte(0x22);
        let slot = B256::repeat_byte(0x33);
        let is_empty_calls = Arc::new(AtomicUsize::new(0));
        let seek_calls = Arc::new(AtomicUsize::new(0));
        let base = CountingStorageFactory {
            is_empty_calls,
            seek_calls,
            entries: vec![(slot, U256::from(7u64))],
        };

        // Overlay zeroes the only DB slot -> storage is now empty.
        let mut wipe_state = HashedPostState::default();
        wipe_state.storages.insert(addr, HashedStorage::from_iter([(slot, U256::ZERO)]));
        let wipe_sorted = wipe_state.into_sorted();
        let wipe_factory = OptionalHashedPostStateCursorFactory::new(base.clone(), &wipe_sorted);
        let mut wipe_cursor = wipe_factory.hashed_storage_cursor(addr).unwrap();
        assert!(wipe_cursor.is_storage_empty().unwrap());

        // Overlay writes a non-zero slot on top of empty DB -> storage is non-empty.
        let empty_base = CountingStorageFactory { entries: vec![], ..base };
        let mut write_state = HashedPostState::default();
        write_state.storages.insert(addr, HashedStorage::from_iter([(slot, U256::from(1u64))]));
        let write_sorted = write_state.into_sorted();
        let write_factory = OptionalHashedPostStateCursorFactory::new(empty_base, &write_sorted);
        let mut write_cursor = write_factory.hashed_storage_cursor(addr).unwrap();
        assert!(!write_cursor.is_storage_empty().unwrap());
    }
}
