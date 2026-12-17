//! Provides proof operation implementations for [`BaseProofsStorage`].

use alloy_primitives::{Address, B256, Bytes, keccak256, map::B256Map};
use rayon::{iter::ParallelIterator, slice::ParallelSlice};
use reth_db::DatabaseError;
use reth_execution_errors::{StateProofError, StateRootError, StorageRootError, TrieWitnessError};
use reth_trie::{
    StateRoot, StorageRoot, hashed_cursor::HashedPostStateCursorFactory,
    proof_v2::MultiProofCalculator, trie_cursor::InMemoryTrieCursorFactory, witness::TrieWitness,
};
use reth_trie_common::{
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState, HashedStorage,
    MultiProofTargetsV2, StorageMultiProof, StorageProof, TrieInputSorted, updates::TrieUpdates,
};

use crate::{
    BaseProofsHashedAccountCursorFactory, BaseProofsStorage, BaseProofsStore,
    BaseProofsTrieCursorFactory, CachedHashedCursorFactory, CachedTrieCursorFactory,
    CursorResultCache,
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

/// Extends [`MultiProofCalculator`] with operations specific for working with [`BaseProofsStorage`].
pub trait DatabaseProof<'tx, S: BaseProofsStore + 'tx> {
    /// Generates the state proof for target account based on [`TrieInputSorted`].
    fn overlay_account_proof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInputSorted,
        address: Address,
        slots: &[B256],
    ) -> Result<AccountProof, StateProofError>;

    /// Generates the state [`DecodedMultiProofV2`] for target hashed account and storage keys.
    fn overlay_multiproof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInputSorted,
        targets: MultiProofTargetsV2,
    ) -> Result<DecodedMultiProofV2, StateProofError>;

    /// Generates a decoded V2 multiproof for hashed account and storage targets.
    fn multiproof_v2(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        targets: MultiProofTargetsV2,
    ) -> Result<DecodedMultiProofV2, StateProofError>;
}

impl<'tx, S> DatabaseProof<'tx, S>
    for MultiProofCalculator<
        'tx,
        BaseProofsTrieCursorFactory<'tx, 'tx, S>,
        BaseProofsHashedAccountCursorFactory<'tx, 'tx, S>,
    >
where
    S: BaseProofsStore + 'tx + Clone,
{
    fn overlay_account_proof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInputSorted,
        address: Address,
        slots: &[B256],
    ) -> Result<AccountProof, StateProofError> {
        let nodes_sorted = input.nodes;
        let state_sorted = input.state;
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        MultiProofCalculator::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
            input.prefix_sets.freeze(),
            Default::default(),
        )
        .account_proof(address, slots)
    }

    fn overlay_multiproof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInputSorted,
        targets: MultiProofTargetsV2,
    ) -> Result<DecodedMultiProofV2, StateProofError> {
        let nodes_sorted = input.nodes;
        let state_sorted = input.state;
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        MultiProofCalculator::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
            input.prefix_sets.freeze(),
            Default::default(),
        )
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

/// Extends [`MultiProofCalculator`] with operations specific for working with [`BaseProofsStorage`].
pub trait DatabaseStorageProof<'tx, S: BaseProofsStore + 'tx> {
    /// Generates the storage proof for target slot based on [`TrieInputSorted`].
    fn overlay_storage_proof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        address: Address,
        slot: B256,
        storage: HashedStorage,
    ) -> Result<StorageProof, StateProofError>;

    /// Generates the storage multiproof for target slots based on [`TrieInputSorted`].
    fn overlay_storage_multiproof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        address: Address,
        slots: &[B256],
        storage: HashedStorage,
    ) -> Result<StorageMultiProof, StateProofError>;
}

impl<'tx, S> DatabaseStorageProof<'tx, S>
    for MultiProofCalculator<
        'tx,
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
        Ok(Self::overlay_storage_multiproof(
            storage,
            block_number,
            address,
            &[slot],
            hashed_storage,
        )?
        .storage_proof(slot)?)
    }

    fn overlay_storage_multiproof(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        address: Address,
        slots: &[B256],
        hashed_storage: HashedStorage,
    ) -> Result<StorageMultiProof, StateProofError> {
        let hashed_address = keccak256(address);
        let input = TrieInputSorted::from_state(
            HashedPostState::from_hashed_storage(hashed_address, hashed_storage).into_sorted(),
        );
        let tx = storage.ro_tx().map_err(Into::<DatabaseError>::into)?;
        let (trie_factory, hashed_factory) = from_tx(storage, &tx, block_number);
        MultiProofCalculator::new(
            InMemoryTrieCursorFactory::new(trie_factory, &input.nodes),
            HashedPostStateCursorFactory::new(hashed_factory, &input.state),
            input.prefix_sets.freeze(),
            Default::default(),
        )
        .storage_multiproof(hashed_address, slots.iter().map(keccak256))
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
        input: TrieInputSorted,
    ) -> Result<B256, StateRootError>;

    /// Calculates the state root and trie updates for provided [`HashedPostState`] using
    /// cached intermediate nodes.
    fn overlay_root_from_nodes_with_updates(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInputSorted,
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
        input: TrieInputSorted,
    ) -> Result<B256, StateRootError> {
        let state_sorted = input.state;
        let nodes_sorted = input.nodes;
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
        input: TrieInputSorted,
    ) -> Result<(B256, TrieUpdates), StateRootError> {
        let state_sorted = input.state;
        let nodes_sorted = input.nodes;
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
        )
        .root()
    }
}

/// Extends [`TrieWitness`] with operations specific for working with [`BaseProofsStorage`].
pub trait DatabaseTrieWitness<'tx, S: BaseProofsStore + 'tx + Clone> {
    /// Generates the trie witness for the target state based on [`TrieInputSorted`].
    fn overlay_witness(
        storage: &'tx BaseProofsStorage<S>,
        block_number: u64,
        input: TrieInputSorted,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> Result<B256Map<Bytes>, TrieWitnessError>;

    /// Generates the trie witness for the target state, reusing `tx`.
    fn overlay_witness_with_tx<'cursor>(
        storage: &'tx BaseProofsStorage<S>,
        tx: &'cursor <BaseProofsStorage<S> as BaseProofsStore>::Tx<'tx>,
        block_number: u64,
        input: TrieInputSorted,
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
        input: TrieInputSorted,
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
        input: TrieInputSorted,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> Result<B256Map<Bytes>, TrieWitnessError>
    where
        'tx: 'cursor,
    {
        let nodes_sorted = input.nodes;
        let state_sorted = input.state;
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
        // The witness walk below reads the trie serially. Compute its initial multiproof in
        // parallel first, with the same proof algorithm, overlay, and prefix sets, so the serial
        // walk issues the same cursor operations and replays cached results; proofs are discarded
        // and any error resurfaces from the witness itself. Each job proves a contiguous run of
        // sorted accounts so the trie paths they share are walked once per job.
        tracing::info_span!("witness_prewarm").in_scope(|| {
            let mut accounts =
                target.accounts.keys().chain(target.storages.keys()).copied().collect::<Vec<_>>();
            accounts.sort_unstable();
            accounts.dedup();
            let jobs = PREWARM_JOBS_PER_THREAD * rayon::current_num_threads();
            accounts.par_chunks(accounts.len().div_ceil(jobs).max(1)).for_each(|chunk| {
                let mut targets = MultiProofTargetsV2::default();
                for hashed_address in chunk {
                    targets.account_targets.push((*hashed_address).into());
                    if let Some(storage) =
                        target.storages.get(hashed_address).filter(|s| !s.storage.is_empty())
                    {
                        targets.storage_targets.insert(
                            *hashed_address,
                            storage.storage.keys().copied().map(Into::into).collect(),
                        );
                    }
                }
                let _ = MultiProofCalculator::new(
                    overlay_trie_factory.clone(),
                    overlay_hashed_factory.clone(),
                    input.prefix_sets.clone().freeze(),
                    Default::default(),
                )
                .multiproof(targets);
            });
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
