//! State provider for an active [`BaseProofsBatchSession`] enabling reads to observe
//! uncommitted writes performed earlier in the same session.

use std::fmt::Debug;

use alloy_primitives::{
    Address, B256, BlockNumber, Bytes, StorageValue, keccak256,
    map::{B256Map, HashMap},
};
use evm2::block::BundleState;
use reth_primitives_traits::{Account, Bytecode};
use reth_provider::{
    AccountReader, BlockHashReader, BytecodeReader, HashedPostStateProvider, ProviderError,
    ProviderResult, StateProofProvider, StateProvider, StateRootProvider, StorageRootProvider,
};
use reth_trie::{
    StateRoot, StorageRoot, TrieType,
    hashed_cursor::{HashedCursor, HashedPostStateCursorFactory, zero_destroyed_account_storage},
    metrics::TrieRootMetrics,
    proof,
    proof_v2::MultiProofCalculator,
    trie_cursor::InMemoryTrieCursorFactory,
    witness::TrieWitness,
};
use reth_trie_common::{
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState,
    HashedPostStateSorted, HashedStorage, KeccakKeyHasher, MultiProof, MultiProofTargets,
    MultiProofTargetsV2, StorageMultiProof, StorageProof, TrieInputSorted, updates::TrieUpdates,
};

use crate::{
    BaseProofsBatchHashedAccountCursorFactory, BaseProofsBatchTrieCursorFactory,
    api::BaseProofsBatchSession,
    metrics::{StateMetrics, StateSeekKind},
};

/// State provider that reads through an active [`BaseProofsBatchSession`]'s transaction.
pub struct BaseProofsBatchStateProviderRef<'a, S: BaseProofsBatchSession> {
    latest: Box<dyn StateProvider + Send + 'a>,
    session: &'a S,
    block_number: BlockNumber,
}

impl<'a, S: BaseProofsBatchSession> BaseProofsBatchStateProviderRef<'a, S> {
    /// Creates a new [`BaseProofsBatchStateProviderRef`].
    pub const fn new(
        latest: Box<dyn StateProvider + Send + 'a>,
        session: &'a S,
        block_number: BlockNumber,
    ) -> Self {
        Self { latest, session, block_number }
    }
}

impl<S> Debug for BaseProofsBatchStateProviderRef<'_, S>
where
    S: BaseProofsBatchSession,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BaseProofsBatchStateProviderRef")
            .field("session", &self.session)
            .field("block_number", &self.block_number)
            .finish()
    }
}

impl<'a, S: BaseProofsBatchSession> BaseProofsBatchStateProviderRef<'a, S> {
    const fn factories(
        &self,
    ) -> (BaseProofsBatchTrieCursorFactory<'a, S>, BaseProofsBatchHashedAccountCursorFactory<'a, S>)
    {
        (
            BaseProofsBatchTrieCursorFactory::new(self.session, self.block_number),
            BaseProofsBatchHashedAccountCursorFactory::new(self.session, self.block_number),
        )
    }
}

impl<S: BaseProofsBatchSession> BlockHashReader for BaseProofsBatchStateProviderRef<'_, S> {
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        self.latest.block_hash(number)
    }

    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        self.latest.canonical_hashes_range(start, end)
    }
}

impl<S: BaseProofsBatchSession> StateRootProvider for BaseProofsBatchStateProviderRef<'_, S> {
    fn state_root(&self, state: HashedPostState) -> ProviderResult<B256> {
        let prefix_sets = state.construct_prefix_sets().freeze();
        let state_sorted = state.into_sorted();
        let (trie_factory, hashed_factory) = self.factories();
        StateRoot::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets(prefix_sets)
        .root()
        .map_err(ProviderError::from)
    }

    fn state_root_with_updates(
        &self,
        state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        let prefix_sets = state.construct_prefix_sets().freeze();
        let state_sorted = state.into_sorted();
        let (trie_factory, hashed_factory) = self.factories();
        StateRoot::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets(prefix_sets)
        .root_with_updates()
        .map_err(ProviderError::from)
    }

    fn state_root_from_nodes_with_updates(
        &self,
        input: TrieInputSorted,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        let state_sorted = input.state;
        let nodes_sorted = input.nodes;
        let (trie_factory, hashed_factory) = self.factories();
        StateRoot::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets(input.prefix_sets.freeze())
        .root_with_updates()
        .map_err(ProviderError::from)
    }
}

impl<S: BaseProofsBatchSession> StorageRootProvider for BaseProofsBatchStateProviderRef<'_, S> {
    fn storage_root(&self, address: Address, storage: HashedStorage) -> ProviderResult<B256> {
        let prefix_set = storage.construct_prefix_set().freeze();
        let state_sorted =
            HashedPostState::from_hashed_storage(keccak256(address), storage).into_sorted();
        let (trie_factory, hashed_factory) = self.factories();
        StorageRoot::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
            address,
            prefix_set,
            TrieRootMetrics::new(TrieType::Custom("base_historical_proofs_storage_batch")),
        )
        .root()
        .map_err(|err| ProviderError::Database(err.into()))
    }

    fn storage_proof(
        &self,
        address: Address,
        slot: B256,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        let hashed_address = keccak256(address);
        let prefix_set = hashed_storage.construct_prefix_set();
        let state_sorted = HashedPostStateSorted::new(
            Default::default(),
            HashMap::from_iter([(hashed_address, hashed_storage.into_sorted())]),
        );
        let (trie_factory, hashed_factory) = self.factories();
        proof::StorageProof::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
            address,
        )
        .with_prefix_set_mut(prefix_set)
        .storage_proof(slot)
        .map_err(ProviderError::from)
    }

    fn storage_multiproof(
        &self,
        address: Address,
        slots: &[B256],
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        let hashed_address = keccak256(address);
        let targets = slots.iter().map(keccak256).collect();
        let prefix_set = hashed_storage.construct_prefix_set();
        let state_sorted = HashedPostStateSorted::new(
            Default::default(),
            HashMap::from_iter([(hashed_address, hashed_storage.into_sorted())]),
        );
        let (trie_factory, hashed_factory) = self.factories();
        proof::StorageProof::new(
            trie_factory,
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
            address,
        )
        .with_prefix_set_mut(prefix_set)
        .storage_multiproof(targets)
        .map_err(ProviderError::from)
    }
}

impl<S: BaseProofsBatchSession> StateProofProvider for BaseProofsBatchStateProviderRef<'_, S> {
    fn proof(&self, address: Address, slots: &[B256]) -> ProviderResult<AccountProof> {
        self.overlay_proof(TrieInputSorted::default(), address, slots)
    }

    fn witness(
        &self,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        // Reth omits the root for empty canonical witnesses and orders nodes by bytes.
        if mode.is_canonical() && target.is_empty() {
            return Ok(Vec::new());
        }
        let mut values = self.overlay_witness(TrieInputSorted::default(), target, mode)?;
        if mode.is_canonical() {
            values.sort_unstable();
        }
        Ok(values)
    }

    fn multiproof_v2(
        &self,
        targets: MultiProofTargetsV2,
        _requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2> {
        // The stored trie at `block_number` matches its hashed state, so masks are exact.
        let (trie_factory, hashed_factory) = self.factories();
        MultiProofCalculator::new(
            trie_factory,
            hashed_factory,
            Default::default(),
            Default::default(),
        )
        .multiproof(targets)
        .map_err(ProviderError::from)
    }
}

impl<S: BaseProofsBatchSession> BaseProofsBatchStateProviderRef<'_, S> {
    /// Calculates a root using cached nodes without collecting updates.
    pub fn state_root_from_nodes(&self, input: TrieInputSorted) -> ProviderResult<B256> {
        let state_sorted = input.state;
        let nodes_sorted = input.nodes;
        let (trie_factory, hashed_factory) = self.factories();
        StateRoot::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets(input.prefix_sets.freeze())
        .root()
        .map_err(ProviderError::from)
    }

    /// Computes an account proof on top of sorted overlay state.
    pub fn overlay_proof(
        &self,
        input: TrieInputSorted,
        address: Address,
        slots: &[B256],
    ) -> ProviderResult<AccountProof> {
        let nodes_sorted = input.nodes;
        let state_sorted = input.state;
        let (trie_factory, hashed_factory) = self.factories();
        proof::Proof::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets_mut(input.prefix_sets)
        .account_proof(address, slots)
        .map_err(ProviderError::from)
    }

    /// Computes a multiproof on top of sorted overlay state.
    pub fn multiproof(
        &self,
        input: TrieInputSorted,
        targets: MultiProofTargets,
    ) -> ProviderResult<MultiProof> {
        let nodes_sorted = input.nodes;
        let state_sorted = input.state;
        let (trie_factory, hashed_factory) = self.factories();
        proof::Proof::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets_mut(input.prefix_sets)
        .multiproof(targets)
        .map_err(ProviderError::from)
    }

    /// Builds an execution witness on top of sorted overlay state.
    pub fn overlay_witness(
        &self,
        input: TrieInputSorted,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        let nodes_sorted = input.nodes;
        let state_sorted = input.state;
        let (trie_factory, hashed_factory) = self.factories();
        let result: B256Map<Bytes> = TrieWitness::new(
            InMemoryTrieCursorFactory::new(trie_factory, &nodes_sorted),
            HashedPostStateCursorFactory::new(hashed_factory, &state_sorted),
        )
        .with_prefix_sets_mut(input.prefix_sets)
        .with_execution_witness_mode(mode)
        .always_include_root_node()
        .compute(target)
        .map_err(ProviderError::from)?;
        Ok(result.into_values().collect())
    }
}

impl<S: BaseProofsBatchSession> HashedPostStateProvider for BaseProofsBatchStateProviderRef<'_, S> {
    fn hashed_post_state(&self, bundle_state: &BundleState) -> ProviderResult<HashedPostState> {
        let mut hashed_state =
            HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle_state.state());
        zero_destroyed_account_storage(
            &self.factories().1,
            bundle_state.state(),
            &mut hashed_state,
        )?;
        Ok(hashed_state)
    }
}

impl<S: BaseProofsBatchSession> AccountReader for BaseProofsBatchStateProviderRef<'_, S> {
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        let hashed_key = keccak256(address.0);
        let mut cursor = self
            .session
            .account_hashed_cursor(self.block_number)
            .map_err(Into::<ProviderError>::into)?;
        let found = StateMetrics::record_seek(
            StateSeekKind::Account,
            || cursor.seek(hashed_key).map_err(Into::<ProviderError>::into),
            |found| found.as_ref().is_some_and(|(key, _)| *key == hashed_key),
        )?;
        Ok(found.and_then(|(key, account)| (key == hashed_key).then_some(account)))
    }
}

impl<S: BaseProofsBatchSession> StateProvider for BaseProofsBatchStateProviderRef<'_, S> {
    fn storage(&self, address: Address, storage_key: B256) -> ProviderResult<Option<StorageValue>> {
        let hashed_key = keccak256(storage_key);
        let mut cursor = self
            .session
            .storage_hashed_cursor(keccak256(address.0), self.block_number)
            .map_err(Into::<ProviderError>::into)?;
        let found = StateMetrics::record_seek(
            StateSeekKind::Storage,
            || cursor.seek(hashed_key).map_err(Into::<ProviderError>::into),
            |found| found.as_ref().is_some_and(|(key, _)| *key == hashed_key),
        )?;
        Ok(found.and_then(|(key, storage)| (key == hashed_key).then_some(storage)))
    }
}

impl<S: BaseProofsBatchSession> BytecodeReader for BaseProofsBatchStateProviderRef<'_, S> {
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        self.latest.bytecode_by_hash(code_hash)
    }
}
