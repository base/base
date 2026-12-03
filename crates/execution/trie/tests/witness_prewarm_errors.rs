//! Isolated test of the error contract of witness prewarming.

use alloy_primitives::{B256, U256, map::B256Set};
use base_execution_trie::{
    CachedHashedCursorFactory, CursorResultCache, ScopedStorageHashedCursorFactory,
    proof::WitnessPrewarm,
};
use reth_db::DatabaseError;
use reth_execution_errors::{StateProofError, TrieWitnessError};
use reth_primitives_traits::Account;
use reth_trie::{
    hashed_cursor::{
        HashedCursor, HashedCursorFactory, HashedPostStateCursorFactory, HashedStorageCursor,
        noop::NoopHashedCursorFactory,
    },
    trie_cursor::noop::NoopTrieCursorFactory,
    witness::TrieWitness,
};
use reth_trie_common::{HashedPostState, HashedStorage, prefix_set::TriePrefixSetsMut};

// Delegate account reads to real cursors, but return a typed fixture error from all storage reads.
#[derive(Debug, Clone)]
struct FailingFactory<F>(F);

#[derive(Debug)]
struct FailingStorage;

impl HashedCursor for FailingStorage {
    type Value = U256;

    fn seek(&mut self, _: B256) -> Result<Option<(B256, U256)>, DatabaseError> {
        Err(DatabaseError::Decode)
    }

    fn next(&mut self) -> Result<Option<(B256, U256)>, DatabaseError> {
        Err(DatabaseError::Decode)
    }

    fn reset(&mut self) {}
}

impl HashedStorageCursor for FailingStorage {
    fn is_storage_empty(&mut self) -> Result<bool, DatabaseError> {
        Err(DatabaseError::Decode)
    }

    fn set_hashed_address(&mut self, address: B256) {
        assert_ne!(address, B256::repeat_byte(2), "out-of-scope reset reached backend");
    }
}

impl<F: HashedCursorFactory> HashedCursorFactory for FailingFactory<F> {
    type AccountCursor<'a>
        = F::AccountCursor<'a>
    where
        Self: 'a;
    type StorageCursor<'a>
        = FailingStorage
    where
        Self: 'a;

    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        self.0.hashed_account_cursor()
    }

    fn hashed_storage_cursor(
        &self,
        _address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        Ok(FailingStorage)
    }
}

#[test]
fn scoped_and_serial_error_contract() {
    let target_key = B256::repeat_byte(1);
    let other_key = B256::repeat_byte(2);
    let mut state = HashedPostState::default();
    state.accounts.insert(target_key, Some(Account { nonce: 1, ..Default::default() }));
    let state = state.into_sorted();
    let inner = HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), &state);
    let failing = FailingFactory(inner);
    let scope = B256Set::from_iter([target_key]);
    let scoped = ScopedStorageHashedCursorFactory::new(failing.clone(), &scope);
    let mut cursor = scoped.hashed_storage_cursor(other_key).expect("cursor");
    assert!(cursor.is_storage_empty().expect("out of scope"));
    assert_eq!(cursor.seek(B256::ZERO).expect("out of scope"), None);
    cursor.set_hashed_address(target_key);
    assert!(matches!(cursor.is_storage_empty(), Err(DatabaseError::Decode)));
    assert!(matches!(cursor.seek(B256::ZERO), Err(DatabaseError::Decode)));
    cursor.set_hashed_address(other_key);
    assert_eq!(cursor.next().expect("out of scope again"), None);

    cursor.set_hashed_address(target_key);
    assert!(matches!(cursor.is_storage_empty(), Err(DatabaseError::Decode)));

    let trie = NoopTrieCursorFactory::default();
    let mut target = HashedPostState::default();
    target.storages.insert(target_key, HashedStorage::from_iter([(B256::ZERO, U256::from(2))]));
    for threads in [1, 4] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().expect("pool");
        pool.install(|| {
            WitnessPrewarm::new(&trie, &failing).run(&TriePrefixSetsMut::default(), &target);
            let result = TrieWitness::new(trie.clone(), failing.clone()).compute(target.clone());
            assert!(matches!(
                result,
                Err(TrieWitnessError::Proof(StateProofError::Database(DatabaseError::Decode)))
            ));
        });
    }
}

#[test]
fn scoped_cursor_does_not_cache_empty_or_reuse_the_previous_address() {
    let first = B256::repeat_byte(1);
    let excluded = B256::repeat_byte(2);
    let last = B256::repeat_byte(3);
    let slot = B256::ZERO;
    let mut state = HashedPostState::default();
    for (address, value) in [(first, 1), (excluded, 2), (last, 3)] {
        state.storages.insert(address, HashedStorage::from_iter([(slot, U256::from(value))]));
    }
    let state = state.into_sorted();
    let cache = CursorResultCache::default();
    let inner = HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), &state);
    let cached = CachedHashedCursorFactory::new(inner, &cache);
    let scope = B256Set::from_iter([first, last]);
    let scoped = ScopedStorageHashedCursorFactory::new(cached.clone(), &scope);
    let mut cursor = scoped.hashed_storage_cursor(first).expect("cursor");
    assert_eq!(cursor.seek(slot).expect("first"), Some((slot, U256::from(1))));
    cursor.set_hashed_address(excluded);
    cursor.reset();
    assert!(cursor.is_storage_empty().expect("excluded storage"));
    assert_eq!(cursor.seek(slot).expect("excluded seek"), None);
    assert_eq!(cursor.next().expect("excluded next"), None);
    assert!(
        !cached
            .hashed_storage_cursor(excluded)
            .expect("unscoped cursor")
            .is_storage_empty()
            .expect("real storage")
    );
    cursor.set_hashed_address(last);
    assert_eq!(cursor.seek(slot).expect("last"), Some((slot, U256::from(3))));
}
