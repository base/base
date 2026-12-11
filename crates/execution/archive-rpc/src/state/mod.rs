//! reth [`StateProvider`] for the end of an archived block, used by the node's own EVM.
//!
//! - [`mod@speculation`]: speculative read-ahead ([`Speculation`], [`SpeculativeRead`], [`Guess`],
//!   [`ArchiveSpeculator`]) with bounded queue and per-execution key caps (T6).

use std::{
    fmt,
    sync::{Arc, Mutex, PoisonError},
    time::Instant,
};

use alloy_consensus::constants::KECCAK_EMPTY;
use alloy_primitives::{Address, B256, BlockNumber, Bytes, StorageKey, StorageValue};
use base_archive::{AccountInfo, ArchiveError, ArchiveStateSession};
use reth_primitives_traits::{Account, Bytecode};
use reth_storage_api::{
    AccountReader, BlockHashReader, BytecodeReader, HashedPostStateProvider, StateProofProvider,
    StateProvider, StateRootProvider, StorageRootProvider,
    errors::provider::{ProviderError, ProviderResult},
};
use reth_trie_common::{
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState, HashedStorage,
    KeccakKeyHasher, MultiProof, MultiProofTargets, MultiProofTargetsV2, StorageMultiProof,
    StorageProof, TrieInput, updates::TrieUpdates,
};
use revm::database::BundleState;

use crate::{ArchiveExecutor, ArchiveProvider};

mod speculation;
pub use speculation::{ArchiveSpeculator, Guess, Speculation, SpeculativeRead};

/// First archive failure of an execution, shared between [`ArchiveStateProvider`] and the
/// execution's `conclude` future so swallowed EVM/inspector errors still fail with EIP-4444.
#[derive(Debug, Clone, Default)]
pub struct ExecutionFailure {
    /// First recorded failure, if any.
    pub first: Arc<Mutex<Option<ArchiveError>>>,
}

impl ExecutionFailure {
    /// Records `err` unless an earlier failure is already recorded.
    pub fn record(&self, err: ArchiveError) {
        self.first.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(err);
    }

    /// Returns the recorded failure, if any.
    pub fn get(&self) -> Option<ArchiveError> {
        self.first.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// [`ArchiveStateSession`] until `deadline`. Accounts and storage come from the archive; bytecode
/// and block hashes (never pruned) come from the node. Trie operations are unsupported.
pub struct ArchiveStateProvider<P> {
    /// Block whose post-state this provider serves.
    pub number: u64,
    /// Pinned backend state session spanning the entire execution.
    pub session: Arc<dyn ArchiveStateSession>,
    /// Local provider for bytecode and block hashes.
    pub provider: P,
    /// Dedicated runtime for synchronous EVM reads.
    pub executor: Arc<ArchiveExecutor>,
    /// Execution deadline.
    pub deadline: Instant,
    /// Shared first failure record.
    pub failure: ExecutionFailure,
    /// Present on speculative pass providers created via [`Self::speculative`].
    pub guess: Option<Guess>,
}

impl<P> fmt::Debug for ArchiveStateProvider<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveStateProvider")
            .field("number", &self.number)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

impl<P: ArchiveProvider> ArchiveStateProvider<P> {
    /// Converts an archived [`AccountInfo`] into reth's [`Account`].
    pub fn account(info: AccountInfo) -> Account {
        let code = info.code_hash != KECCAK_EMPTY && info.code_hash != B256::ZERO;
        Account {
            nonce: info.nonce,
            balance: info.balance,
            bytecode_hash: code.then_some(info.code_hash),
        }
    }

    /// Records `err` and returns the error visible to the EVM.
    pub fn fail(&self, err: ArchiveError) -> ProviderError {
        self.failure.record(err);
        ProviderError::StateAtBlockPruned(self.number)
    }

    /// Fails an unsupported trie operation over archived state.
    pub fn unsupported(&self, op: &str) -> ProviderError {
        self.fail(ArchiveError::Local {
            reason: format!("{op} is not served over archived state (block {})", self.number),
        })
    }

    /// Runs an archive read on [`ArchiveExecutor`] bounded by `deadline`, short-circuiting if
    /// an earlier read in this execution already failed.
    pub fn read<T, Fut>(
        &self,
        read: impl FnOnce(Arc<dyn ArchiveStateSession>) -> Fut,
    ) -> ProviderResult<T>
    where
        T: Send + 'static,
        Fut: Future<Output = Result<T, ArchiveError>> + Send + 'static,
    {
        if let Some(err) = self.failure.get() {
            return Err(self.fail(err));
        }
        let fut = read(Arc::clone(&self.session));
        self.executor.run(fut, self.deadline).map_err(|err| self.fail(err))
    }
}

impl<P: ArchiveProvider> AccountReader for ArchiveStateProvider<P> {
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        if let Some(guess) = &self.guess {
            // Abort in-flight speculative pass once the real execution concludes or times out.
            if guess.speculation.is_stopped() || Instant::now() >= self.deadline {
                return Err(ProviderError::StateAtBlockPruned(self.number));
            }
            if let Some(known) = self.session.known_account(*address) {
                return Ok(known.map(Self::account));
            }
            self.read_ahead(guess, *address, None);
            return guess
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .basic_account(address);
        }
        let address = *address;
        self.read(move |session| async move { session.account(address).await })
            .map(|info| info.map(Self::account))
    }
}

impl<P: ArchiveProvider> StateProvider for ArchiveStateProvider<P> {
    fn storage(
        &self,
        account: Address,
        storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        if let Some(guess) = &self.guess {
            // Abort in-flight speculative pass once the real execution concludes or times out.
            if guess.speculation.is_stopped() || Instant::now() >= self.deadline {
                return Err(ProviderError::StateAtBlockPruned(self.number));
            }
            if let Some(known) = self.session.known_storage(account, storage_key) {
                return Ok(Some(known));
            }
            self.read_ahead(guess, account, Some(storage_key));
            return guess
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .storage(account, storage_key);
        }
        self.read(move |session| async move { session.storage(account, storage_key).await })
            .map(Some)
    }
}

impl<P: ArchiveProvider> BytecodeReader for ArchiveStateProvider<P> {
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        if let Some(guess) = &self.guess
            && (guess.speculation.is_stopped() || Instant::now() >= self.deadline)
        {
            return Err(ProviderError::StateAtBlockPruned(self.number));
        }
        if *code_hash == KECCAK_EMPTY {
            return Ok(None);
        }
        let code = self
            .provider
            .latest()
            .and_then(|state| state.bytecode_by_hash(code_hash))
            .map_err(|err| self.fail(ArchiveError::Local { reason: err.to_string() }))?;
        if code.is_none() {
            return Err(self.fail(ArchiveError::Local {
                reason: format!("bytecode {code_hash} is missing on the node"),
            }));
        }
        Ok(code)
    }
}

impl<P: ArchiveProvider> BlockHashReader for ArchiveStateProvider<P> {
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        if let Some(guess) = &self.guess
            && (guess.speculation.is_stopped() || Instant::now() >= self.deadline)
        {
            return Err(ProviderError::StateAtBlockPruned(self.number));
        }
        self.provider.block_hash(number)
    }

    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        self.provider.canonical_hashes_range(start, end)
    }
}

/// Archived state does not carry historical MPT trie nodes, so state-root computation
/// (including `eth_simulateV1` when `compute_state_root_for_eth_simulate` is enabled) is
/// unsupported and fails closed with EIP-4444.
impl<P: ArchiveProvider> StateRootProvider for ArchiveStateProvider<P> {
    fn state_root(&self, _hashed_state: HashedPostState) -> ProviderResult<B256> {
        Err(self.unsupported("state_root"))
    }

    fn state_root_from_nodes(&self, _input: TrieInput) -> ProviderResult<B256> {
        Err(self.unsupported("state_root_from_nodes"))
    }

    fn state_root_with_updates(
        &self,
        _hashed_state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Err(self.unsupported("state_root_with_updates"))
    }

    fn state_root_from_nodes_with_updates(
        &self,
        _input: TrieInput,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Err(self.unsupported("state_root_from_nodes_with_updates"))
    }
}

impl<P: ArchiveProvider> StorageRootProvider for ArchiveStateProvider<P> {
    fn storage_root(
        &self,
        _address: Address,
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<B256> {
        Err(self.unsupported("storage_root"))
    }

    fn storage_proof(
        &self,
        _address: Address,
        _slot: B256,
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        Err(self.unsupported("storage_proof"))
    }

    fn storage_multiproof(
        &self,
        _address: Address,
        _slots: &[B256],
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        Err(self.unsupported("storage_multiproof"))
    }
}

impl<P: ArchiveProvider> StateProofProvider for ArchiveStateProvider<P> {
    fn proof(
        &self,
        _input: TrieInput,
        _address: Address,
        _slots: &[B256],
    ) -> ProviderResult<AccountProof> {
        Err(self.unsupported("proof"))
    }

    fn multiproof(
        &self,
        _input: TrieInput,
        _targets: MultiProofTargets,
    ) -> ProviderResult<MultiProof> {
        Err(self.unsupported("multiproof"))
    }

    fn multiproof_v2(
        &self,
        _targets: MultiProofTargetsV2,
        _requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2> {
        Err(self.unsupported("multiproof_v2"))
    }

    fn witness(
        &self,
        _input: TrieInput,
        _target: HashedPostState,
        _mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        Err(self.unsupported("witness"))
    }
}

impl<P: ArchiveProvider> HashedPostStateProvider for ArchiveStateProvider<P> {
    fn hashed_post_state(&self, bundle_state: &BundleState) -> ProviderResult<HashedPostState> {
        if bundle_state.state().values().any(|account| account.was_destroyed()) {
            return Err(self.unsupported("hashed_post_state of a destroyed account"));
        }
        Ok(HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle_state.state()))
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;

    use super::*;

    #[test]
    fn execution_failure_keeps_first_error_and_account_maps_empty_code() {
        let failure = ExecutionFailure::default();
        assert_eq!(failure.get(), None);
        let shared = failure.clone();
        shared.record(ArchiveError::store("get", "first"));
        failure.record(ArchiveError::store("get", "second"));
        assert_eq!(failure.get(), Some(ArchiveError::store("get", "first")));

        type Provider = ArchiveStateProvider<base_node_runner::BaseProvider>;
        let eoa = AccountInfo { nonce: 3, balance: U256::from(9), code_hash: KECCAK_EMPTY };
        assert_eq!(Provider::account(eoa).bytecode_hash, None);
        let code = B256::repeat_byte(7);
        assert_eq!(
            Provider::account(AccountInfo { code_hash: code, ..eoa }).bytecode_hash,
            Some(code)
        );
    }
}
