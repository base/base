//! reth [`StateProvider`] and speculative read-ahead for the end of an archived block, used by the
//! node's own EVM.

use std::{
    collections::HashSet,
    fmt,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

use alloy_consensus::constants::KECCAK_EMPTY;
use alloy_primitives::{Address, B256, BlockNumber, Bytes, StorageKey, StorageValue};
use base_archive::{AccountInfo, ArchiveError, ArchiveStateSession};
use base_execution_rpc::Speculator;
use reth_primitives_traits::{Account, Bytecode};
use reth_storage_api::{
    AccountReader, BlockHashReader, BytecodeReader, HashedPostStateProvider, StateProofProvider,
    StateProvider, StateProviderBox, StateRootProvider, StorageRootProvider,
    errors::provider::{ProviderError, ProviderResult},
};
use reth_trie_common::{
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState, HashedStorage,
    KeccakKeyHasher, MultiProof, MultiProofTargets, MultiProofTargetsV2, StorageMultiProof,
    StorageProof, TrieInput, updates::TrieUpdates,
};
use revm::database::BundleState;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::AbortHandle,
};

use crate::{ArchiveExecutor, ArchiveProvider};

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

/// Tracks background archive reads started by speculative passes of one execution.
#[derive(Debug)]
pub struct Speculation {
    /// Node-wide permits bounding concurrent speculative archive reads.
    pub permits: Arc<Semaphore>,
    /// Keys whose read a pass already claimed: `(address, None)` for account, `(address, Some(slot))`
    /// for storage.
    pub started: Mutex<HashSet<(Address, Option<B256>)>>,
    /// Speculative reads currently running.
    pub in_flight: AtomicUsize,
    /// Notified when `in_flight` drops to 0.
    pub idle: tokio::sync::Notify,
    /// Set once the real execution concludes; stops both future claims and in-progress passes.
    pub stopped: AtomicBool,
    /// Background task abort handles drained on [`Self::stop`].
    pub tasks: Mutex<Vec<AbortHandle>>,
}

impl Speculation {
    /// Creates a speculation coordinator drawing on node-wide `permits`.
    pub fn new(permits: Arc<Semaphore>) -> Self {
        Self {
            permits,
            started: Mutex::default(),
            in_flight: AtomicUsize::new(0),
            idle: tokio::sync::Notify::new(),
            stopped: AtomicBool::new(false),
            tasks: Mutex::default(),
        }
    }

    /// Stops speculation on execution completion and aborts all spawned read tasks.
    pub fn stop(&self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        self.stopped.store(true, Ordering::Release);
        for task in tasks.drain(..) {
            task.abort();
        }
    }

    /// Registers `task` to abort on [`Self::stop`], or aborts it immediately if already stopped.
    pub fn register(&self, task: AbortHandle) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.stopped.load(Ordering::Acquire) {
            drop(tasks);
            task.abort();
        } else {
            tasks.push(task);
        }
    }

    /// Returns `true` if `key` has not yet been claimed and speculation is still active.
    pub fn claim(&self, key: (Address, Option<B256>)) -> bool {
        !self.stopped.load(Ordering::Acquire)
            && self.started.lock().unwrap_or_else(PoisonError::into_inner).insert(key)
    }

    /// Number of distinct keys claimed so far.
    pub fn claimed(&self) -> usize {
        self.started.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Resolves when all currently claimed reads have finished.
    pub async fn settled(&self) {
        loop {
            let idle = self.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.in_flight.load(Ordering::Acquire) == 0 {
                return;
            }
            idle.await;
        }
    }
}

/// RAII guard tracking one active speculative read task.
#[derive(Debug)]
pub struct SpeculativeRead(pub Arc<Speculation>);

impl SpeculativeRead {
    /// Increments the active read counter.
    pub fn new(speculation: Arc<Speculation>) -> Self {
        speculation.in_flight.fetch_add(1, Ordering::AcqRel);
        Self(speculation)
    }
}

impl Drop for SpeculativeRead {
    fn drop(&mut self) {
        if self.0.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

/// Turns an [`ArchiveStateProvider`] into a speculative pass provider answering unresolved keys
/// from the node's latest state while launching their real archive reads in the background.
pub struct Guess {
    /// Node's latest state; mutex only provides `Sync` for single-pass reads.
    pub state: Mutex<StateProviderBox>,
    /// Execution's speculative read tracker.
    pub speculation: Arc<Speculation>,
}

impl fmt::Debug for Guess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guess").field("speculation", &self.speculation).finish_non_exhaustive()
    }
}

/// [`Speculator`] driving up to `passes` speculative passes against the node's latest state.
#[derive(Debug)]
pub struct ArchiveSpeculator<P> {
    /// Detached template sharing the pinned backend state session.
    pub template: ArchiveStateProvider<P>,
    /// Shared speculation coordinator.
    pub speculation: Arc<Speculation>,
    /// Maximum passes to run.
    pub passes: usize,
    /// `(passes_started, keys_claimed_at_pass_start)`.
    pub progress: Mutex<(usize, usize)>,
    /// Node-wide runner slot held until the speculative thread drops this speculator.
    pub runner_permit: OwnedSemaphorePermit,
}

impl<P: ArchiveProvider> ArchiveSpeculator<P> {
    /// Creates a speculator for `state` capped at `passes`, sharing node-wide `permits` for
    /// archive reads and holding `runner_permit` for the lifetime of the speculative runner thread.
    pub fn new(
        state: &ArchiveStateProvider<P>,
        passes: usize,
        permits: Arc<Semaphore>,
        runner_permit: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            template: state.detached(),
            speculation: Arc::new(Speculation::new(permits)),
            passes,
            progress: Mutex::default(),
            runner_permit,
        }
    }
}

impl<P: ArchiveProvider> Speculator for ArchiveSpeculator<P> {
    fn next_pass(&self) -> Option<StateProviderBox> {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        let (passes, claimed) = *progress;
        let stopped = || self.speculation.stopped.load(Ordering::Acquire);
        if passes >= self.passes || stopped() {
            return None;
        }
        if passes > 0 {
            if self.speculation.claimed() == claimed {
                return None;
            }
            let speculation = Arc::clone(&self.speculation);
            let settled = async move {
                speculation.settled().await;
                Ok(())
            };
            self.template.executor.run(settled, self.template.deadline).ok()?;
            if stopped() {
                return None;
            }
        }
        *progress = (passes + 1, self.speculation.claimed());
        let latest = self.template.provider.latest().ok()?;
        Some(Box::new(self.template.speculative(latest, Arc::clone(&self.speculation))))
    }
}

/// State at the end of archived block `number`, served through one backend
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

    /// Returns a speculative copy over the same session guessing unresolved keys from `state`.
    pub fn speculative(&self, state: StateProviderBox, speculation: Arc<Speculation>) -> Self {
        Self { guess: Some(Guess { state: Mutex::new(state), speculation }), ..self.detached() }
    }

    /// Returns a non-guessing copy sharing the backend session with an isolated failure slot.
    pub fn detached(&self) -> Self {
        Self {
            number: self.number,
            session: Arc::clone(&self.session),
            provider: self.provider.clone(),
            executor: Arc::clone(&self.executor),
            deadline: self.deadline,
            failure: ExecutionFailure::default(),
            guess: None,
        }
    }

    /// Launches a background archive warm read for `(address, slot)` if not yet claimed. Waits on
    /// the node-wide speculative permit semaphore inside the spawned task so large passes still
    /// pipeline reads concurrently; once a permit opens, `warm_key` skips keys the main execution
    /// already resolved, and `Speculation::stop` aborts queued tasks immediately on completion.
    pub fn read_ahead(&self, guess: &Guess, address: Address, slot: Option<B256>) {
        if !guess.speculation.claim((address, slot)) {
            return;
        }
        let running = SpeculativeRead::new(Arc::clone(&guess.speculation));
        let permits = Arc::clone(&guess.speculation.permits);
        let session = Arc::clone(&self.session);
        let task = self.executor.spawn_until(
            async move {
                let _running = running;
                let Ok(_permit) = permits.acquire_owned().await else { return };
                session.warm_key(address, slot).await;
            },
            self.deadline,
        );
        if let Some(task) = task {
            guess.speculation.register(task);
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
            // Abort in-flight speculative pass immediately once the real execution concludes.
            if guess.speculation.stopped.load(Ordering::Acquire) {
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
            // Abort in-flight speculative pass immediately once the real execution concludes.
            if guess.speculation.stopped.load(Ordering::Acquire) {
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
        let eoa = AccountInfo {
            nonce: 3,
            balance: alloy_primitives::U256::from(9),
            code_hash: KECCAK_EMPTY,
        };
        assert_eq!(Provider::account(eoa).bytecode_hash, None);
        let code = B256::repeat_byte(7);
        assert_eq!(
            Provider::account(AccountInfo { code_hash: code, ..eoa }).bytecode_hash,
            Some(code)
        );
    }

    #[tokio::test]
    async fn speculation_deduplicates_claims_and_stops_cleanly() {
        let spec = Arc::new(Speculation::new(Arc::new(Semaphore::new(4))));
        let key = (Address::repeat_byte(0x11), None);
        assert!(spec.claim(key));
        assert!(!spec.claim(key), "duplicate claim rejected");
        assert_eq!(spec.claimed(), 1);

        let guard = SpeculativeRead::new(Arc::clone(&spec));
        assert_eq!(spec.in_flight.load(Ordering::Acquire), 1);
        drop(guard);
        spec.settled().await;

        let before = tokio::spawn(std::future::pending::<()>());
        spec.register(before.abort_handle());
        spec.stop();
        assert!(!spec.claim((Address::repeat_byte(0x22), None)), "stopped rejects new claims");
        assert!(before.await.unwrap_err().is_cancelled(), "stop aborts registered tasks");

        // A read_ahead racing stop() cannot leak an unaborted task handle.
        let late = tokio::spawn(std::future::pending::<()>());
        spec.register(late.abort_handle());
        assert!(late.await.unwrap_err().is_cancelled(), "register after stop aborts immediately");
    }
}
