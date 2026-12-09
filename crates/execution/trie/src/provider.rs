//! Provider for external proofs storage

use std::fmt::Debug;

use alloy_primitives::keccak256;
use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
use reth_primitives_traits::{Account, Bytecode};
use reth_provider::{
    AccountReader, BlockHashReader, BytecodeReader, HashedPostStateProvider, ProviderError,
    ProviderResult, StateProofProvider, StateProvider, StateRootProvider, StorageRootProvider,
};
use reth_revm::{
    db::BundleState,
    primitives::{Address, B256, Bytes, StorageValue, alloy_primitives::BlockNumber},
};
use reth_trie::{
    StateRoot, StorageRoot,
    hashed_cursor::zero_destroyed_account_storage,
    proof::{self, Proof},
    witness::TrieWitness,
};
use reth_trie_common::{
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState, HashedStorage,
    KeccakKeyHasher, MultiProof, MultiProofTargets, MultiProofTargetsV2, StorageMultiProof,
    StorageProof, TrieInput, updates::TrieUpdates,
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

    /// Optional read-only transaction pinned at provider construction time.
    ///
    /// When set (via [`Self::new_with_tx`] or [`Self::try_new_in_window`]), every state, proof,
    /// root, and witness read executes inside this snapshot so retention-window validation and
    /// subsequent reads observe the same atomic database view.
    pinned_tx: Option<Storage::Tx<'a>>,

    /// Lazily acquired read-only transaction shared across all EVM state reads.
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
        Self { latest, storage, block_number, pinned_tx: None, lazy_tx: Mutex::new(None) }
    }

    /// Creates a new state provider pinned to an already-opened read-only transaction.
    ///
    /// All state, proof, root, and witness reads on the returned provider reuse `tx`.
    pub fn new_with_tx(
        latest: Box<dyn StateProvider + Send + 'a>,
        storage: &'a BaseProofsStorage<Storage>,
        block_number: BlockNumber,
        tx: Storage::Tx<'a>,
    ) -> Self {
        Self { latest, storage, block_number, pinned_tx: Some(tx), lazy_tx: Mutex::new(None) }
    }

    /// Creates a new state provider pinned to a fresh read-only transaction after checking that
    /// `block_number` lies within the storage's retained `[earliest, latest]` window in that
    /// same transaction.
    ///
    /// Returns [`ProviderError::StateForNumberNotFound`] when storage has no retained blocks or
    /// `block_number` is outside the retained window visible in the pinned snapshot.
    pub fn try_new_in_window(
        latest: Box<dyn StateProvider + Send + 'a>,
        storage: &'a BaseProofsStorage<Storage>,
        block_number: BlockNumber,
    ) -> ProviderResult<Self> {
        let tx = storage.ro_tx().map_err(|e| ProviderError::Database(e.into()))?;

        let (Some((latest_block_number, _)), Some((earliest_block_number, _))) = (
            storage
                .get_latest_block_number_with_tx(&tx)
                .map_err(|e| ProviderError::Database(e.into()))?,
            storage
                .get_earliest_block_number_with_tx(&tx)
                .map_err(|e| ProviderError::Database(e.into()))?,
        ) else {
            return Err(ProviderError::StateForNumberNotFound(block_number));
        };

        if block_number < earliest_block_number || block_number > latest_block_number {
            return Err(ProviderError::StateForNumberNotFound(block_number));
        }

        Ok(Self::new_with_tx(latest, storage, block_number, tx))
    }

    fn ensure_tx(&self) -> ProviderResult<MappedMutexGuard<'_, Storage::Tx<'a>>> {
        let mut guard = self.lazy_tx.lock();
        if guard.is_none() {
            *guard = Some(self.storage.ro_tx().map_err(Into::<ProviderError>::into)?);
        }

        Ok(MutexGuard::map(guard, |tx| tx.as_mut().expect("read-only transaction initialized")))
    }

    fn with_state_tx<R>(
        &self,
        f: impl FnOnce(&Storage::Tx<'a>) -> ProviderResult<R>,
    ) -> ProviderResult<R> {
        match &self.pinned_tx {
            Some(tx) => f(tx),
            None => {
                let tx = self.ensure_tx()?;
                f(&tx)
            }
        }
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
        self.with_state_tx(|tx| {
            let hashed_address = keccak256(address.0);
            Ok(StateMetrics::record_seek(
                StateSeekKind::Storage,
                || {
                    self.storage.hashed_storage_with_tx(
                        tx,
                        hashed_address,
                        hashed_key,
                        self.block_number,
                    )
                },
                Option::is_some,
            )?)
        })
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
        Ok(match &self.pinned_tx {
            Some(tx) => {
                StateRoot::overlay_root_with_tx(self.storage, tx, self.block_number, state)?
            }
            None => StateRoot::overlay_root(self.storage, self.block_number, state)?,
        })
    }

    fn state_root_from_nodes(&self, input: TrieInput) -> ProviderResult<B256> {
        Ok(match &self.pinned_tx {
            Some(tx) => StateRoot::overlay_root_from_nodes_with_tx(
                self.storage,
                tx,
                self.block_number,
                input,
            )?,
            None => StateRoot::overlay_root_from_nodes(self.storage, self.block_number, input)?,
        })
    }

    fn state_root_with_updates(
        &self,
        state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Ok(match &self.pinned_tx {
            Some(tx) => StateRoot::overlay_root_with_updates_with_tx(
                self.storage,
                tx,
                self.block_number,
                state,
            )?,
            None => StateRoot::overlay_root_with_updates(self.storage, self.block_number, state)?,
        })
    }

    fn state_root_from_nodes_with_updates(
        &self,
        input: TrieInput,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Ok(match &self.pinned_tx {
            Some(tx) => StateRoot::overlay_root_from_nodes_with_updates_with_tx(
                self.storage,
                tx,
                self.block_number,
                input,
            )?,
            None => StateRoot::overlay_root_from_nodes_with_updates(
                self.storage,
                self.block_number,
                input,
            )?,
        })
    }
}

impl<'a, Storage: BaseProofsStore + Clone> StorageRootProvider
    for BaseProofsStateProviderRef<'a, Storage>
{
    fn storage_root(&self, address: Address, storage: HashedStorage) -> ProviderResult<B256> {
        match &self.pinned_tx {
            Some(tx) => StorageRoot::overlay_root_with_tx(
                self.storage,
                tx,
                self.block_number,
                address,
                storage,
            ),
            None => StorageRoot::overlay_root(self.storage, self.block_number, address, storage),
        }
        .map_err(|err| ProviderError::Database(err.into()))
    }

    fn storage_proof(
        &self,
        address: Address,
        slot: B256,
        storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        match &self.pinned_tx {
            Some(tx) => proof::StorageProof::overlay_storage_proof_with_tx(
                self.storage,
                tx,
                self.block_number,
                address,
                slot,
                storage,
            ),
            None => proof::StorageProof::overlay_storage_proof(
                self.storage,
                self.block_number,
                address,
                slot,
                storage,
            ),
        }
        .map_err(ProviderError::from)
    }

    fn storage_multiproof(
        &self,
        address: Address,
        slots: &[B256],
        storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        match &self.pinned_tx {
            Some(tx) => proof::StorageProof::overlay_storage_multiproof_with_tx(
                self.storage,
                tx,
                self.block_number,
                address,
                slots,
                storage,
            ),
            None => proof::StorageProof::overlay_storage_multiproof(
                self.storage,
                self.block_number,
                address,
                slots,
                storage,
            ),
        }
        .map_err(ProviderError::from)
    }
}

impl<'a, Storage: BaseProofsStore + Clone> StateProofProvider
    for BaseProofsStateProviderRef<'a, Storage>
{
    fn proof(
        &self,
        input: TrieInput,
        address: Address,
        slots: &[B256],
    ) -> ProviderResult<AccountProof> {
        match &self.pinned_tx {
            Some(tx) => Proof::overlay_account_proof_with_tx(
                self.storage,
                tx,
                self.block_number,
                input,
                address,
                slots,
            ),
            None => {
                Proof::overlay_account_proof(self.storage, self.block_number, input, address, slots)
            }
        }
        .map_err(ProviderError::from)
    }

    fn multiproof(
        &self,
        input: TrieInput,
        targets: MultiProofTargets,
    ) -> ProviderResult<MultiProof> {
        match &self.pinned_tx {
            Some(tx) => Proof::overlay_multiproof_with_tx(
                self.storage,
                tx,
                self.block_number,
                input,
                targets,
            ),
            None => Proof::overlay_multiproof(self.storage, self.block_number, input, targets),
        }
        .map_err(ProviderError::from)
    }

    fn witness(
        &self,
        input: TrieInput,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        match &self.pinned_tx {
            Some(tx) => TrieWitness::overlay_witness_with_tx(
                self.storage,
                tx,
                self.block_number,
                input,
                target,
                mode,
            ),
            None => {
                TrieWitness::overlay_witness(self.storage, self.block_number, input, target, mode)
            }
        }
        .map_err(ProviderError::from)
        .map(|hm| hm.into_values().collect())
    }

    fn multiproof_v2(
        &self,
        targets: MultiProofTargetsV2,
        _requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2> {
        // The stored trie at `block_number` matches its hashed state, so masks are exact.
        match &self.pinned_tx {
            Some(tx) => Proof::multiproof_v2_with_tx(self.storage, tx, self.block_number, targets),
            None => Proof::multiproof_v2(self.storage, self.block_number, targets),
        }
        .map_err(ProviderError::from)
    }
}

impl<'a, Storage: BaseProofsStore> HashedPostStateProvider
    for BaseProofsStateProviderRef<'a, Storage>
{
    fn hashed_post_state(&self, bundle_state: &BundleState) -> ProviderResult<HashedPostState> {
        let mut hashed_state =
            HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle_state.state());
        self.with_state_tx(|tx| {
            zero_destroyed_account_storage(
                &BaseProofsHashedAccountCursorFactory::new(self.storage, tx, self.block_number),
                bundle_state.state(),
                &mut hashed_state,
            )?;
            Ok(())
        })?;
        Ok(hashed_state)
    }
}

impl<'a, Storage: BaseProofsStore> AccountReader for BaseProofsStateProviderRef<'a, Storage> {
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        let hashed_key = keccak256(address.0);
        self.with_state_tx(|tx| {
            Ok(StateMetrics::record_seek(
                StateSeekKind::Account,
                || self.storage.hashed_account_with_tx(tx, hashed_key, self.block_number),
                Option::is_some,
            )?)
        })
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
