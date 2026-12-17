//! Provider for external proofs storage

use std::fmt::Debug;

use alloy_primitives::{Address, B256, BlockNumber, Bytes, StorageValue, keccak256};
use evm2::block::BundleState;
use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
use reth_primitives_traits::{Account, Bytecode};
use reth_provider::{
    AccountReader, BlockHashReader, BytecodeReader, HashedPostStateProvider, ProviderError,
    ProviderResult, StateProofProvider, StateProvider, StateRootProvider, StorageRootProvider,
};
use reth_trie::{
    StateRoot, StorageRoot, hashed_cursor::zero_destroyed_account_storage,
    proof_v2::MultiProofCalculator, witness::TrieWitness,
};
use reth_trie_common::{
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState, HashedStorage,
    KeccakKeyHasher, MultiProofTargetsV2, StorageMultiProof, StorageProof, TrieInputSorted,
    updates::TrieUpdates,
};

use crate::{
    BaseProofsHashedAccountCursorFactory, BaseProofsStorage, BaseProofsStorageError,
    BaseProofsStore,
    metrics::{StateMetrics, StateSeekKind},
    proof::{
        DatabaseProof, DatabaseStateRoot, DatabaseStorageProof, DatabaseStorageRoot,
        DatabaseTrieWitness,
    },
};

/// State provider for external proofs storage.
pub struct BaseProofsStateProviderRef<'a, Storage: BaseProofsStore> {
    /// Historical state provider for non-state related tasks.
    latest: Box<dyn StateProvider + Send + 'a>,

    /// Storage provider for state lookups.
    storage: &'a BaseProofsStorage<Storage>,

    /// Max block number that can be used for state lookups.
    block_number: BlockNumber,

    /// Lazily-acquired read-only transaction shared across all EVM state reads.
    ///
    /// Acquired once on the first [`basic_account`](AccountReader::basic_account) or
    /// [`storage`](StateProvider::storage) call and reused for the lifetime of this provider,
    /// so that all EVM state reads within a single execution context share one database snapshot
    /// and avoid per-call transaction-acquisition contention.
    lazy_tx: Mutex<Option<Storage::Tx<'a>>>,
}

impl<'a, Storage: BaseProofsStore> BaseProofsStateProviderRef<'a, Storage> {
    /// Creates a new state provider.
    pub fn new(
        latest: Box<dyn StateProvider + Send + 'a>,
        storage: &'a BaseProofsStorage<Storage>,
        block_number: BlockNumber,
    ) -> Self {
        Self { latest, storage, block_number, lazy_tx: Mutex::new(None) }
    }

    fn ensure_tx(&self) -> ProviderResult<MappedMutexGuard<'_, Storage::Tx<'a>>> {
        let mut guard = self.lazy_tx.lock();
        if guard.is_none() {
            *guard = Some(self.storage.ro_tx().map_err(Into::<ProviderError>::into)?);
        }

        Ok(MutexGuard::map(guard, |tx| tx.as_mut().expect("read-only transaction initialized")))
    }
}

impl<'a, Storage> Debug for BaseProofsStateProviderRef<'a, Storage>
where
    Storage: BaseProofsStore + 'a + Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BaseProofsStateProviderRef")
            .field("storage", &self.storage)
            .field("block_number", &self.block_number)
            .finish()
    }
}

impl<'a, Storage: BaseProofsStore + Clone> BaseProofsStateProviderRef<'a, Storage> {
    fn storage_by_hashed_key(
        &self,
        address: Address,
        hashed_key: B256,
    ) -> ProviderResult<Option<StorageValue>> {
        let tx = self.ensure_tx()?;
        let hashed_address = keccak256(address.0);
        Ok(StateMetrics::record_seek(
            StateSeekKind::Storage,
            || {
                self.storage.hashed_storage_with_tx(
                    &tx,
                    hashed_address,
                    hashed_key,
                    self.block_number,
                )
            },
            Option::is_some,
        )?)
    }
}

impl From<BaseProofsStorageError> for ProviderError {
    fn from(error: BaseProofsStorageError) -> Self {
        Self::other(error)
    }
}

impl<'a, Storage: BaseProofsStore> BlockHashReader for BaseProofsStateProviderRef<'a, Storage> {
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

impl<'a, Storage: BaseProofsStore + Clone> StateRootProvider
    for BaseProofsStateProviderRef<'a, Storage>
{
    fn state_root(&self, state: HashedPostState) -> ProviderResult<B256> {
        Ok(StateRoot::overlay_root(self.storage, self.block_number, state)?)
    }

    fn state_root_with_updates(
        &self,
        state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Ok(StateRoot::overlay_root_with_updates(self.storage, self.block_number, state)?)
    }

    fn state_root_from_nodes_with_updates(
        &self,
        input: TrieInputSorted,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Ok(StateRoot::overlay_root_from_nodes_with_updates(self.storage, self.block_number, input)?)
    }
}

impl<'a, Storage: BaseProofsStore + Clone> StorageRootProvider
    for BaseProofsStateProviderRef<'a, Storage>
{
    fn storage_root(&self, address: Address, storage: HashedStorage) -> ProviderResult<B256> {
        StorageRoot::overlay_root(self.storage, self.block_number, address, storage)
            .map_err(|err| ProviderError::Database(err.into()))
    }

    fn storage_proof(
        &self,
        address: Address,
        slot: B256,
        storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        MultiProofCalculator::overlay_storage_proof(
            self.storage,
            self.block_number,
            address,
            slot,
            storage,
        )
        .map_err(ProviderError::from)
    }

    fn storage_multiproof(
        &self,
        address: Address,
        slots: &[B256],
        storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        MultiProofCalculator::overlay_storage_multiproof(
            self.storage,
            self.block_number,
            address,
            slots,
            storage,
        )
        .map_err(ProviderError::from)
    }
}

impl<'a, Storage: BaseProofsStore + Clone> StateProofProvider
    for BaseProofsStateProviderRef<'a, Storage>
{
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
        MultiProofCalculator::multiproof_v2(self.storage, self.block_number, targets)
            .map_err(ProviderError::from)
    }
}

impl<Storage: BaseProofsStore + Clone> BaseProofsStateProviderRef<'_, Storage> {
    /// Calculates a root using cached nodes without collecting updates.
    pub fn state_root_from_nodes(&self, input: TrieInputSorted) -> ProviderResult<B256> {
        Ok(StateRoot::overlay_root_from_nodes(self.storage, self.block_number, input)?)
    }

    /// Computes an account proof on top of sorted overlay state.
    pub fn overlay_proof(
        &self,
        input: TrieInputSorted,
        address: Address,
        slots: &[B256],
    ) -> ProviderResult<AccountProof> {
        MultiProofCalculator::overlay_account_proof(
            self.storage,
            self.block_number,
            input,
            address,
            slots,
        )
        .map_err(ProviderError::from)
    }

    /// Computes a multiproof on top of sorted overlay state.
    pub fn multiproof(
        &self,
        input: TrieInputSorted,
        targets: MultiProofTargetsV2,
    ) -> ProviderResult<DecodedMultiProofV2> {
        MultiProofCalculator::overlay_multiproof(self.storage, self.block_number, input, targets)
            .map_err(ProviderError::from)
    }

    /// Builds an execution witness on top of sorted overlay state.
    pub fn overlay_witness(
        &self,
        input: TrieInputSorted,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        TrieWitness::overlay_witness(self.storage, self.block_number, input, target, mode)
            .map_err(ProviderError::from)
            .map(|hm| hm.into_values().collect())
    }
}

impl<'a, Storage: BaseProofsStore> HashedPostStateProvider
    for BaseProofsStateProviderRef<'a, Storage>
{
    fn hashed_post_state(&self, bundle_state: &BundleState) -> ProviderResult<HashedPostState> {
        let mut hashed_state =
            HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle_state.state());
        let tx = self.ensure_tx()?;
        zero_destroyed_account_storage(
            &BaseProofsHashedAccountCursorFactory::new(self.storage, &tx, self.block_number),
            bundle_state.state(),
            &mut hashed_state,
        )?;
        Ok(hashed_state)
    }
}

impl<'a, Storage: BaseProofsStore> AccountReader for BaseProofsStateProviderRef<'a, Storage> {
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        let hashed_key = keccak256(address.0);
        let tx = self.ensure_tx()?;
        Ok(StateMetrics::record_seek(
            StateSeekKind::Account,
            || self.storage.hashed_account_with_tx(&tx, hashed_key, self.block_number),
            Option::is_some,
        )?)
    }
}

impl<'a, Storage> StateProvider for BaseProofsStateProviderRef<'a, Storage>
where
    Storage: BaseProofsStore + Clone,
{
    fn storage(&self, address: Address, storage_key: B256) -> ProviderResult<Option<StorageValue>> {
        let hashed_key = keccak256(storage_key);
        self.storage_by_hashed_key(address, hashed_key)
    }
}

impl<'a, Storage: BaseProofsStore> BytecodeReader for BaseProofsStateProviderRef<'a, Storage> {
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        self.latest.bytecode_by_hash(code_hash)
    }
}

#[cfg(all(test, not(feature = "metrics")))]
mod tests {
    use alloy_primitives::U256;
    use reth_provider::noop::NoopProvider;

    use super::*;
    use crate::{BaseProofsInitialStateStore, InMemoryProofsStorage};

    #[test]
    fn basic_account_reads_from_proofs_storage() {
        let address = Address::repeat_byte(0x42);
        let account = Account { nonce: 7, balance: U256::from(1_000), bytecode_hash: None };
        let storage = InMemoryProofsStorage::new();
        storage.store_hashed_accounts(vec![(keccak256(address), Some(account))]).unwrap();

        let latest: Box<dyn StateProvider + Send> = Box::<NoopProvider>::default();
        let provider = BaseProofsStateProviderRef::new(latest, &storage, 42);

        assert_eq!(provider.basic_account(&address).unwrap(), Some(account));
        assert_eq!(provider.basic_account(&Address::repeat_byte(0x43)).unwrap(), None);
    }
}
