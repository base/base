//! Provides proof operation implementations for [`BaseProofsStorage`].

use alloy_primitives::{
    Address, B256, Bytes, keccak256,
    map::{B256Map, B256Set, HashMap},
};
use rayon::{iter::ParallelIterator, prelude::IntoParallelRefIterator, slice::ParallelSlice};
use reth_db::DatabaseError;
use reth_execution_errors::{StateProofError, StateRootError, StorageRootError, TrieWitnessError};
use reth_trie::{
    StateRoot, StorageRoot, TrieType,
    hashed_cursor::{HashedCursorFactory, HashedPostStateCursorFactory},
    metrics::TrieRootMetrics,
    prefix_set::{TriePrefixSets, TriePrefixSetsMut},
    proof::{self, Proof},
    proof_v2::MultiProofCalculator,
    trie_cursor::{InMemoryTrieCursorFactory, TrieCursorFactory},
    witness::TrieWitness,
};
use reth_trie_common::{
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState,
    HashedPostStateSorted, HashedStorage, MultiProof, MultiProofTargets, MultiProofTargetsV2,
    StorageMultiProof, StorageProof, TrieInput, updates::TrieUpdates,
};

use crate::{
    BaseProofsHashedAccountCursorFactory, BaseProofsStorage, BaseProofsStore,
    BaseProofsTrieCursorFactory, CachedHashedCursorFactory, CachedTrieCursorFactory,
    CursorResultCache, ScopedStorageHashedCursorFactory,
};

/// Witness prewarm jobs per rayon thread. More than one keeps work stealing effective when a few
/// accounts dominate the prewarm cost; fewer, larger jobs walk shared trie paths fewer times.
const PREWARM_JOBS_PER_THREAD: usize = 4;

/// Build the trie + hashed cursor factories sharing one read transaction at the given block.
const fn from_tx<'tx, 'db, S>(
    storage: &'db BaseProofsStorage<S>,
    tx: &'tx <BaseProofsStorage<S> as BaseProofsStore>::Tx<'db>,
    block_number: u64,
) -> (BaseProofsTrieCursorFactory<'tx, 'db, S>, BaseProofsHashedAccountCursorFactory<'tx, 'db, S>)
where
    S: BaseProofsStore + 'db,
    'db: 'tx,
{
    (
        BaseProofsTrieCursorFactory::new(storage, tx, block_number),
        BaseProofsHashedAccountCursorFactory::new(storage, tx, block_number),
    )
}

/// Extends [`Proof`] with operations specific for working with [`BaseProofsStorage`].
pub trait DatabaseProof<'tx, S: BaseProofsStore + 'tx> {
    /// Generates the state proof for target account based on [`TrieInput`].
    fn overlay_account_proof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
        address: Address,
        slots: &[B256],
    ) -> Result<AccountProof, StateProofError>;

    /// Generates the state [`MultiProof`] for target hashed account and storage keys.
    fn overlay_multiproof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
        targets: MultiProofTargets,
    ) -> Result<MultiProof, StateProofError>;

    /// Generates a decoded V2 multiproof for hashed account and storage targets.
    fn multiproof_v2(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        targets: MultiProofTargetsV2,
    ) -> Result<DecodedMultiProofV2, StateProofError>;
}

impl<'tx, S> DatabaseProof<'tx, S>
    for Proof<
        BaseProofsTrieCursorFactory<'tx, 'tx, S>,
        BaseProofsHashedAccountCursorFactory<'tx, 'tx, S>,
    >
where
    S: BaseProofsStore + 'tx + Clone,
{
    fn overlay_account_proof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
        address: Address,
        slots: &[B256],
    ) -> Result<AccountProof, StateProofError> {
        let nodes_sorted = input.nodes.into_sorted();
        let state_sorted = input.state.into_sorted();
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        Proof::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets_mut(input.prefix_sets)
        .account_proof(address, slots)
    }

    fn overlay_multiproof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
        targets: MultiProofTargets,
    ) -> Result<MultiProof, StateProofError> {
        let nodes_sorted = input.nodes.into_sorted();
        let state_sorted = input.state.into_sorted();
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        Proof::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets_mut(input.prefix_sets)
        .multiproof(targets)
    }

    fn multiproof_v2(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        targets: MultiProofTargetsV2,
    ) -> Result<DecodedMultiProofV2, StateProofError> {
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        MultiProofCalculator::new(
            trie_factory,
            hashed_factory,
            Default::default(),
            Default::default(),
        )
        .multiproof(targets)
    }
}

/// Extends [`StorageProof`] with operations specific for working with [`BaseProofsStorage`].
pub trait DatabaseStorageProof<'tx, S: BaseProofsStore + 'tx> {
    /// Generates the storage proof for target slot based on [`TrieInput`].
    fn overlay_storage_proof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        address: Address,
        slot: B256,
        storage: HashedStorage,
    ) -> Result<StorageProof, StateProofError>;

    /// Generates the storage multiproof for target slots based on [`TrieInput`].
    fn overlay_storage_multiproof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        address: Address,
        slots: &[B256],
        storage: HashedStorage,
    ) -> Result<StorageMultiProof, StateProofError>;
}

impl<'tx, S> DatabaseStorageProof<'tx, S>
    for proof::StorageProof<
        BaseProofsTrieCursorFactory<'tx, 'tx, S>,
        BaseProofsHashedAccountCursorFactory<'tx, 'tx, S>,
    >
where
    S: BaseProofsStore + 'tx + Clone,
{
    fn overlay_storage_proof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        address: Address,
        slot: B256,
        hashed_storage: HashedStorage,
    ) -> Result<StorageProof, StateProofError> {
        let hashed_address = keccak256(address);
        let prefix_set = hashed_storage.construct_prefix_set();
        let state_sorted = HashedPostStateSorted::new(
            Default::default(),
            HashMap::from_iter([(hashed_address, hashed_storage.into_sorted())]),
        );
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        proof::StorageProof::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
            address,
        )
        .with_prefix_set_mut(prefix_set)
        .storage_proof(slot)
    }

    fn overlay_storage_multiproof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        address: Address,
        slots: &[B256],
        hashed_storage: HashedStorage,
    ) -> Result<StorageMultiProof, StateProofError> {
        let hashed_address = keccak256(address);
        let targets = slots.iter().map(keccak256).collect();
        let prefix_set = hashed_storage.construct_prefix_set();
        let state_sorted = HashedPostStateSorted::new(
            Default::default(),
            HashMap::from_iter([(hashed_address, hashed_storage.into_sorted())]),
        );
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        proof::StorageProof::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
            address,
        )
        .with_prefix_set_mut(prefix_set)
        .storage_multiproof(targets)
    }
}

/// Extends [`StateRoot`] with operations specific for working with [`BaseProofsStorage`].
pub trait DatabaseStateRoot<'tx, S: BaseProofsStore + 'tx + Clone>: Sized {
    /// Calculate the state root for this [`HashedPostState`].
    /// Internally, this method retrieves prefixsets and uses them
    /// to calculate incremental state root.
    ///
    /// # Returns
    ///
    /// The state root for this [`HashedPostState`].
    fn overlay_root(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        post_state: HashedPostState,
    ) -> Result<B256, StateRootError>;

    /// Calculates the state root for this [`HashedPostState`] and returns it alongside trie
    /// updates. See [`Self::overlay_root`] for more info.
    fn overlay_root_with_updates(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        post_state: HashedPostState,
    ) -> Result<(B256, TrieUpdates), StateRootError>;

    /// Calculates the state root for provided [`HashedPostState`] using cached intermediate nodes.
    fn overlay_root_from_nodes(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
    ) -> Result<B256, StateRootError>;

    /// Calculates the state root and trie updates for provided [`HashedPostState`] using
    /// cached intermediate nodes.
    fn overlay_root_from_nodes_with_updates(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
    ) -> Result<(B256, TrieUpdates), StateRootError>;
}

impl<'tx, S> DatabaseStateRoot<'tx, S>
    for StateRoot<
        BaseProofsTrieCursorFactory<'tx, 'tx, S>,
        BaseProofsHashedAccountCursorFactory<'tx, 'tx, S>,
    >
where
    S: BaseProofsStore + 'tx + Clone,
{
    fn overlay_root(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        post_state: HashedPostState,
    ) -> Result<B256, StateRootError> {
        let prefix_sets = post_state.construct_prefix_sets().freeze();
        let state_sorted = post_state.into_sorted();
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        StateRoot::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets(prefix_sets)
        .root()
    }

    fn overlay_root_with_updates(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        post_state: HashedPostState,
    ) -> Result<(B256, TrieUpdates), StateRootError> {
        let prefix_sets = post_state.construct_prefix_sets().freeze();
        let state_sorted = post_state.into_sorted();
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        StateRoot::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets(prefix_sets)
        .root_with_updates()
    }

    fn overlay_root_from_nodes(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
    ) -> Result<B256, StateRootError> {
        let state_sorted = input.state.into_sorted();
        let nodes_sorted = input.nodes.into_sorted();
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        StateRoot::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets(input.prefix_sets.freeze())
        .root()
    }

    fn overlay_root_from_nodes_with_updates(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
    ) -> Result<(B256, TrieUpdates), StateRootError> {
        let state_sorted = input.state.into_sorted();
        let nodes_sorted = input.nodes.into_sorted();
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        StateRoot::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets(input.prefix_sets.freeze())
        .root_with_updates()
    }
}

/// Extends [`StorageRoot`] with operations specific for working with [`BaseProofsStorage`].
pub trait DatabaseStorageRoot<'tx, S: BaseProofsStore + 'tx + Clone> {
    /// Calculates the storage root for provided [`HashedStorage`].
    fn overlay_root(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        address: Address,
        hashed_storage: HashedStorage,
    ) -> Result<B256, StorageRootError>;
}

impl<'tx, S> DatabaseStorageRoot<'tx, S>
    for StorageRoot<
        BaseProofsTrieCursorFactory<'tx, 'tx, S>,
        BaseProofsHashedAccountCursorFactory<'tx, 'tx, S>,
    >
where
    S: BaseProofsStore + 'tx + Clone,
{
    fn overlay_root(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        address: Address,
        hashed_storage: HashedStorage,
    ) -> Result<B256, StorageRootError> {
        let prefix_set = hashed_storage.construct_prefix_set().freeze();
        let state_sorted =
            HashedPostState::from_hashed_storage(keccak256(address), hashed_storage).into_sorted();
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        StorageRoot::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
            address,
            prefix_set,
            TrieRootMetrics::new(TrieType::Custom("base_historical_proofs_storage")),
        )
        .root()
    }
}

/// Parallel prewarm of the cursor reads of a [`TrieWitness`] computed over the same factories.
///
/// The prewarm uses the witness's proof algorithm, overlay, and prefix sets to populate a shared
/// [`CursorResultCache`] for the serial [`TrieWitness`] walk. It discards proofs and leaves error
/// reporting to the witness itself.
///
/// Account jobs share paths within sorted chunks and deliberately skip all real storage reads.
/// Each target account has its own storage job so contiguous expensive targets can run on separate
/// workers. The scoped account pass never writes synthetic storage results to the shared cache.
#[derive(Debug)]
pub struct WitnessPrewarm<'f, T, H> {
    trie_cursor_factory: &'f T,
    hashed_cursor_factory: &'f H,
}

impl<'f, T, H> WitnessPrewarm<'f, T, H>
where
    T: TrieCursorFactory + Clone + Sync,
    H: HashedCursorFactory + Clone + Sync,
{
    /// Creates a prewarm over the factories the witness walk will use.
    pub const fn new(trie_cursor_factory: &'f T, hashed_cursor_factory: &'f H) -> Self {
        Self { trie_cursor_factory, hashed_cursor_factory }
    }

    /// Runs the prewarm for the witness of `target` with `prefix_sets`.
    pub fn run(&self, prefix_sets: &TriePrefixSetsMut, target: &HashedPostState) {
        let threads = rayon::current_num_threads();
        // Without parallelism the serial witness already reads the same cache on demand.
        if threads <= 1 || target.is_empty() {
            return;
        }
        let mut accounts = target.multi_proof_targets().into_iter().collect::<Vec<_>>();
        accounts.sort_unstable_by_key(|(address, _)| *address);
        let jobs = PREWARM_JOBS_PER_THREAD * threads;
        let account_prefix_set = prefix_sets.account_prefix_set.clone().freeze();
        let scope = B256Set::default();
        rayon::join(
            || {
                accounts.par_chunks(accounts.len().div_ceil(jobs).max(1)).for_each(|chunk| {
                    let targets = MultiProofTargetsV2 {
                        account_targets: chunk
                            .iter()
                            .map(|(address, _)| (*address).into())
                            .collect(),
                        ..Default::default()
                    };
                    let _ = MultiProofCalculator::new(
                        self.trie_cursor_factory.clone(),
                        ScopedStorageHashedCursorFactory::new(
                            self.hashed_cursor_factory.clone(),
                            &scope,
                        ),
                        TriePrefixSets {
                            account_prefix_set: account_prefix_set.clone(),
                            ..Default::default()
                        },
                        Default::default(),
                    )
                    .multiproof(targets);
                });
            },
            || {
                accounts.par_iter().for_each(|(address, slots)| {
                    let targets = MultiProofTargetsV2 {
                        storage_targets: B256Map::from_iter([(
                            *address,
                            slots.iter().copied().map(Into::into).collect(),
                        )]),
                        ..Default::default()
                    };
                    let storage_prefix_sets = prefix_sets
                        .storage_prefix_sets
                        .get(address)
                        .map(|prefix| (*address, prefix.clone().freeze()))
                        .into_iter()
                        .collect();
                    let _ = MultiProofCalculator::new(
                        self.trie_cursor_factory.clone(),
                        self.hashed_cursor_factory.clone(),
                        TriePrefixSets { storage_prefix_sets, ..Default::default() },
                        Default::default(),
                    )
                    .multiproof(targets);
                });
            },
        );
    }
}

/// Extends [`TrieWitness`] with operations specific for working with [`BaseProofsStorage`].
pub trait DatabaseTrieWitness<'tx, S: BaseProofsStore + 'tx + Clone> {
    /// Generates the trie witness for the target state based on [`TrieInput`].
    fn overlay_witness(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> Result<B256Map<Bytes>, TrieWitnessError>;

    /// Generates the trie witness for the target state, reusing `tx`.
    fn overlay_witness_with_tx<'cursor>(
        storage: &'tx BaseProofsStorage<S>,
        tx: &'cursor <BaseProofsStorage<S> as BaseProofsStore>::Tx<'tx>,
        block_number: u64,
        input: TrieInput,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> Result<B256Map<Bytes>, TrieWitnessError>
    where
        'tx: 'cursor;
}

impl<'tx, S> DatabaseTrieWitness<'tx, S>
    for TrieWitness<
        BaseProofsTrieCursorFactory<'tx, 'tx, S>,
        BaseProofsHashedAccountCursorFactory<'tx, 'tx, S>,
    >
where
    S: BaseProofsStore + 'tx + Clone,
{
    fn overlay_witness(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInput,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> Result<B256Map<Bytes>, TrieWitnessError> {
        let tx = storage.ro_tx().map_err(|error| {
            let error = Into::<DatabaseError>::into(error);
            StateProofError::from(error)
        })?;
        Self::overlay_witness_with_tx(storage, &tx, block_number, input, target, mode)
    }

    fn overlay_witness_with_tx<'cursor>(
        storage: &'tx BaseProofsStorage<S>,
        tx: &'cursor <BaseProofsStorage<S> as BaseProofsStore>::Tx<'tx>,
        block_number: u64,
        input: TrieInput,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> Result<B256Map<Bytes>, TrieWitnessError>
    where
        'tx: 'cursor,
    {
        let nodes_sorted = input.nodes.into_sorted();
        let state_sorted = input.state.into_sorted();
        let (trie_factory, hashed_factory) = from_tx(storage, tx, block_number);
        // Every cursor below reads the same snapshot at the same block, so their results are
        // shared through one cache for the whole request.
        let cache = CursorResultCache::default();
        let trie_factory = CachedTrieCursorFactory::new(trie_factory, &cache);
        let hashed_factory = CachedHashedCursorFactory::new(hashed_factory, &cache);
        let overlay_trie_factory =
            InMemoryTrieCursorFactory::new(trie_factory.clone(), &nodes_sorted);
        let overlay_hashed_factory =
            HashedPostStateCursorFactory::new(hashed_factory.clone(), &state_sorted);
        // The witness walk below reads the trie serially. Prewarm the cache in parallel first so
        // the serial walk replays cached results.
        tracing::info_span!("witness_prewarm").in_scope(|| {
            WitnessPrewarm::new(&overlay_trie_factory, &overlay_hashed_factory)
                .run(&input.prefix_sets, &target);
        });
        let (prewarm_hits, prewarm_misses) = (cache.hits(), cache.misses());
        let witness = TrieWitness::new(overlay_trie_factory, overlay_hashed_factory)
            .with_prefix_sets_mut(input.prefix_sets)
            .always_include_root_node()
            .with_execution_witness_mode(mode)
            .compute(target);
        tracing::debug!(
            prewarm_hits,
            prewarm_misses,
            witness_hits = cache.hits() - prewarm_hits,
            witness_misses = cache.misses() - prewarm_misses,
            "witness cursor cache"
        );
        witness
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use alloy_primitives::U256;
    use dashmap::DashMap;
    use reth_primitives_traits::Account;
    use reth_trie::{
        hashed_cursor::{HashedCursor, HashedStorageCursor, noop::NoopHashedCursorFactory},
        trie_cursor::noop::NoopTrieCursorFactory,
    };

    use super::*;

    /// Prefix shared by the contracts and the witness targets, so they sit under one account-trie
    /// branch.
    const BRANCH_PREFIX: u8 = 0xaa;
    /// Contracts with storage under [`BRANCH_PREFIX`].
    const CONTRACTS: u8 = 6;
    /// Storage slots per contract.
    const SLOTS: u64 = 32;
    /// Absent accounts under [`BRANCH_PREFIX`] touched by the witness.
    const TARGETS: u8 = 64;
    /// Rayon threads running the prewarm.
    const THREADS: usize = 4;

    /// Counts storage computations per account: every storage root or storage proof
    /// calculation starts with one `is_storage_empty` call for the account. Hand-rolled because
    /// it must forward every cursor call to a real factory while counting.
    #[derive(Debug, Clone)]
    struct StorageWalkCounter<'c, F> {
        inner: F,
        walks: &'c DashMap<B256, usize>,
    }

    impl<'c, F: HashedCursorFactory> HashedCursorFactory for StorageWalkCounter<'c, F> {
        type AccountCursor<'a>
            = F::AccountCursor<'a>
        where
            Self: 'a;
        type StorageCursor<'a>
            = StorageWalkCounterCursor<'c, F::StorageCursor<'a>>
        where
            Self: 'a;

        fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
            self.inner.hashed_account_cursor()
        }

        fn hashed_storage_cursor(
            &self,
            hashed_address: B256,
        ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
            Ok(StorageWalkCounterCursor {
                inner: self.inner.hashed_storage_cursor(hashed_address)?,
                walks: self.walks,
                hashed_address,
            })
        }
    }

    /// Storage cursor of [`StorageWalkCounter`].
    #[derive(Debug)]
    struct StorageWalkCounterCursor<'c, C> {
        inner: C,
        walks: &'c DashMap<B256, usize>,
        hashed_address: B256,
    }

    impl<C: HashedStorageCursor<Value = U256>> HashedCursor for StorageWalkCounterCursor<'_, C> {
        type Value = U256;

        fn seek(&mut self, key: B256) -> Result<Option<(B256, U256)>, DatabaseError> {
            self.inner.seek(key)
        }

        fn next(&mut self) -> Result<Option<(B256, U256)>, DatabaseError> {
            self.inner.next()
        }

        fn reset(&mut self) {
            self.inner.reset();
        }
    }

    impl<C: HashedStorageCursor<Value = U256>> HashedStorageCursor for StorageWalkCounterCursor<'_, C> {
        fn is_storage_empty(&mut self) -> Result<bool, DatabaseError> {
            *self.walks.entry(self.hashed_address).or_default() += 1;
            self.inner.is_storage_empty()
        }

        fn set_hashed_address(&mut self, hashed_address: B256) {
            self.inner.set_hashed_address(hashed_address);
            self.hashed_address = hashed_address;
        }
    }

    fn under_branch(index: u8, tag: u8) -> B256 {
        let mut key = B256::repeat_byte(tag);
        key[0] = BRANCH_PREFIX;
        key[1] = index;
        key
    }

    /// One target contract and absent targets share a branch with non-target contracts, with no
    /// stored branch nodes. Scope must not leak synthetic values into the cache the witness uses.
    #[test]
    fn witness_prewarm_caches_reads_without_duplicate_storage_walks() {
        let contracts = (0..CONTRACTS).map(|index| under_branch(index, 0x11)).collect::<Vec<_>>();
        let mut db = HashedPostState::default();
        for (index, hashed_address) in contracts.iter().enumerate() {
            let account = Account { nonce: index as u64 + 1, ..Default::default() };
            db.accounts.insert(*hashed_address, Some(account));
            let slots =
                (1..=SLOTS).map(|slot| (keccak256(B256::from(U256::from(slot))), U256::from(slot)));
            db.storages.insert(*hashed_address, HashedStorage::from_iter(slots));
        }
        db.accounts.insert(B256::repeat_byte(0x22), Some(Account::default()));
        let db = db.into_sorted();

        let mut target = HashedPostState::default();
        for index in 0..TARGETS {
            target.accounts.insert(under_branch(index, 0x33), None);
        }

        let target_contract = contracts[0];
        target.accounts.insert(target_contract, Some(Account { nonce: 1, ..Default::default() }));
        target.storages.insert(
            target_contract,
            HashedStorage::from_iter([(keccak256(B256::from(U256::from(1))), U256::from(99))]),
        );

        let trie_factory = NoopTrieCursorFactory::default();
        let hashed_factory =
            HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), &db);
        let mode = ExecutionWitnessMode::Legacy;
        let expected = TrieWitness::new(trie_factory.clone(), hashed_factory.clone())
            .always_include_root_node()
            .with_execution_witness_mode(mode)
            .compute(target.clone())
            .expect("reference witness");

        let mut cold_serial_misses = 0;
        for threads in [1, THREADS] {
            let cache = CursorResultCache::default();
            let trie_factory = CachedTrieCursorFactory::new(trie_factory.clone(), &cache);
            let walks = DashMap::default();
            let counting_factory = StorageWalkCounter {
                inner: CachedHashedCursorFactory::new(hashed_factory.clone(), &cache),
                walks: &walks,
            };
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().expect("pool");
            pool.install(|| {
                WitnessPrewarm::new(&trie_factory, &counting_factory)
                    .run(&TriePrefixSetsMut::default(), &target);
            });
            for &address in &contracts {
                let count = walks.get(&address).map_or(0, |count| *count);
                assert_eq!(count, usize::from(threads > 1 && address == target_contract));
            }
            let prewarm_hits = cache.hits();
            let prewarm_misses = cache.misses();
            if threads == 1 {
                assert_eq!(prewarm_hits + cache.misses(), 0);
            }
            let actual = TrieWitness::new(trie_factory, counting_factory)
                .always_include_root_node()
                .with_execution_witness_mode(mode)
                .compute(target.clone())
                .expect("prewarmed witness");
            assert_eq!(BTreeMap::from_iter(actual), BTreeMap::from_iter(expected.clone()));
            let serial_misses = cache.misses() - prewarm_misses;
            if threads > 1 {
                assert!(cache.hits() > prewarm_hits);
                assert!(serial_misses < cold_serial_misses);
            } else {
                cold_serial_misses = serial_misses;
            }
            for address in &contracts[1..] {
                let count = walks.get(address).map_or(0, |count| *count);
                assert_eq!(count, 1, "storage of {address} walked {count} times");
            }
        }
    }
}
