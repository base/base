//! Hashed cursors that expose the storage of a fixed set of accounts only.
//!
//! [`ScopedStorageHashedCursorFactory`] wraps a hashed cursor factory so storage cursors read
//! every account outside its scope as having empty storage. The witness prewarm uses it to limit
//! account jobs to account-trie reads without recomputing storage roots.

use alloy_primitives::{B256, U256, map::B256Set};
use reth_db::DatabaseError;
use reth_trie::hashed_cursor::{HashedCursor, HashedCursorFactory, HashedStorageCursor};

/// [`HashedCursorFactory`] whose storage cursors read accounts outside `accounts` as empty.
///
/// Wrap this **outside** any shared cursor-result cache. Otherwise synthetic empty results can
/// be replayed by an unscoped reader of the same cache.
#[derive(Debug, Clone)]
pub struct ScopedStorageHashedCursorFactory<'s, F> {
    inner: F,
    accounts: &'s B256Set,
}

impl<'s, F> ScopedStorageHashedCursorFactory<'s, F> {
    /// Wraps `inner` so only the storage of `accounts` is visible.
    pub const fn new(inner: F, accounts: &'s B256Set) -> Self {
        Self { inner, accounts }
    }
}

impl<'s, F: HashedCursorFactory> HashedCursorFactory for ScopedStorageHashedCursorFactory<'s, F> {
    type AccountCursor<'a>
        = F::AccountCursor<'a>
    where
        Self: 'a;
    type StorageCursor<'a>
        = ScopedStorageHashedCursor<'s, F::StorageCursor<'a>>
    where
        Self: 'a;

    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        self.inner.hashed_account_cursor()
    }

    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        Ok(ScopedStorageHashedCursor {
            inner: self.inner.hashed_storage_cursor(hashed_address)?,
            accounts: self.accounts,
            in_scope: self.accounts.contains(&hashed_address),
        })
    }
}

/// [`HashedStorageCursor`] that reads as empty while targeting an account outside its scope.
#[derive(Debug)]
pub struct ScopedStorageHashedCursor<'s, C> {
    inner: C,
    accounts: &'s B256Set,
    in_scope: bool,
}

impl<C: HashedStorageCursor<Value = U256>> HashedCursor for ScopedStorageHashedCursor<'_, C> {
    type Value = U256;

    fn seek(&mut self, key: B256) -> Result<Option<(B256, U256)>, DatabaseError> {
        if self.in_scope { self.inner.seek(key) } else { Ok(None) }
    }

    fn next(&mut self) -> Result<Option<(B256, U256)>, DatabaseError> {
        if self.in_scope { self.inner.next() } else { Ok(None) }
    }

    fn reset(&mut self) {
        if self.in_scope {
            self.inner.reset();
        }
    }
}

impl<C: HashedStorageCursor<Value = U256>> HashedStorageCursor
    for ScopedStorageHashedCursor<'_, C>
{
    fn is_storage_empty(&mut self) -> Result<bool, DatabaseError> {
        if self.in_scope { self.inner.is_storage_empty() } else { Ok(true) }
    }

    fn set_hashed_address(&mut self, hashed_address: B256) {
        self.in_scope = self.accounts.contains(&hashed_address);
        if self.in_scope {
            self.inner.set_hashed_address(hashed_address);
        }
    }
}
