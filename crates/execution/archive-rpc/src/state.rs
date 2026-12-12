//! reth [`StateProvider`] and speculative read-ahead for the end of an archived block, used by the
//! node's own EVM.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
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
    /// Node-wide permits bounding queued and running speculative read tasks before spawning.
    pub queue: Arc<Semaphore>,
    /// Maximum distinct state keys this execution may claim for speculative read-ahead.
    pub max_keys: usize,
    /// Keys whose read a pass already claimed: `(address, None)` for account, `(address, Some(slot))`
    /// for storage.
    pub started: Mutex<HashSet<(Address, Option<B256>)>>,
    /// Speculative reads currently queued or running.
    pub in_flight: AtomicUsize,
    /// Notified when `in_flight` drops to 0 or [`Self::stop`] runs.
    pub idle: tokio::sync::Notify,
    /// Set once the real execution concludes; stops both future claims and in-progress passes.
    pub stopped: Arc<AtomicBool>,
    /// Monotonic ID generator for active task registrations.
    pub next_task_id: AtomicU64,
    /// Active background task abort handles keyed by task ID; entries are removed as tasks
    /// finish and drained on [`Self::stop`].
    pub tasks: Mutex<HashMap<u64, Option<AbortHandle>>>,
}

impl Speculation {
    /// Creates a speculation coordinator drawing on node-wide concurrency `permits`, node-wide
    /// `queue` capacity, and per-execution distinct key cap `max_keys`.
    pub fn new(permits: Arc<Semaphore>, queue: Arc<Semaphore>, max_keys: usize) -> Self {
        Self {
            permits,
            queue,
            max_keys,
            started: Mutex::default(),
            in_flight: AtomicUsize::new(0),
            idle: tokio::sync::Notify::new(),
            stopped: Arc::new(AtomicBool::new(false)),
            next_task_id: AtomicU64::new(0),
            tasks: Mutex::default(),
        }
    }

    /// Returns true once [`Self::stop`] has been called.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Stops speculation on execution completion and aborts all spawned read tasks.
    pub fn stop(&self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        self.stopped.store(true, Ordering::Release);
        for (_, task) in tasks.drain() {
            if let Some(task) = task {
                task.abort();
            }
        }
        drop(tasks);
        self.idle.notify_waiters();
    }

    /// Reserves a tracking slot in [`Self::tasks`] before spawning, returning `None` if already
    /// stopped.
    pub fn reserve(&self) -> Option<u64> {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_stopped() {
            return None;
        }
        let id = self.next_task_id.fetch_add(1, Ordering::Relaxed);
        tasks.insert(id, None);
        Some(id)
    }

    /// Registers `task` under reserved `id` to abort on [`Self::stop`]; aborts immediately if
    /// already stopped, and drops `task` if the task already finished before registration.
    pub fn register(&self, id: u64, task: AbortHandle) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_stopped() {
            drop(tasks);
            task.abort();
        } else if let Some(slot) = tasks.get_mut(&id) {
            *slot = Some(task);
        }
    }

    /// Removes completed task `id` from [`Self::tasks`] so finished abort handles are dropped
    /// immediately rather than retained until [`Self::stop`].
    pub fn finish(&self, id: u64) {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
    }

    /// Number of currently tracked (unfinished) task handles.
    pub fn active_tasks(&self) -> usize {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Returns `true` if `key` has not yet been claimed, speculation is active, and fewer than
    /// `max_keys` distinct keys have been claimed by this execution.
    pub fn claim(&self, key: (Address, Option<B256>)) -> bool {
        if self.is_stopped() {
            return false;
        }
        let mut started = self.started.lock().unwrap_or_else(PoisonError::into_inner);
        if started.len() >= self.max_keys {
            return false;
        }
        started.insert(key)
    }

    /// Number of distinct keys claimed so far.
    pub fn claimed(&self) -> usize {
        self.started.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Resolves when all currently claimed reads have finished or [`Self::stop`] runs.
    pub async fn settled(&self) {
        loop {
            let idle = self.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.is_stopped() || self.in_flight.load(Ordering::Acquire) == 0 {
                return;
            }
            idle.await;
        }
    }
}

/// RAII guard tracking one queued or active speculative read task.
#[derive(Debug)]
pub struct SpeculativeRead {
    /// Execution's speculation coordinator.
    pub speculation: Arc<Speculation>,
    /// Reserved task ID removed from [`Speculation::tasks`] when this read completes or aborts.
    pub task_id: u64,
    /// Node-wide queue permit released when this task finishes or aborts.
    pub queue_permit: OwnedSemaphorePermit,
}

impl SpeculativeRead {
    /// Increments the active read counter and holds `queue_permit` until drop.
    pub fn new(
        speculation: Arc<Speculation>,
        task_id: u64,
        queue_permit: OwnedSemaphorePermit,
    ) -> Self {
        speculation.in_flight.fetch_add(1, Ordering::AcqRel);
        Self { speculation, task_id, queue_permit }
    }
}

impl Drop for SpeculativeRead {
    fn drop(&mut self) {
        self.speculation.finish(self.task_id);
        if self.speculation.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.speculation.idle.notify_waiters();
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
    /// Creates a speculator for `state` capped at `passes`, sharing node-wide concurrency `permits`
    /// and `queue` capacity, capping distinct keys at `max_keys`, and holding `runner_permit` for
    /// the lifetime of the speculative runner thread.
    pub fn new(
        state: &ArchiveStateProvider<P>,
        passes: usize,
        permits: Arc<Semaphore>,
        queue: Arc<Semaphore>,
        max_keys: usize,
        runner_permit: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            template: state.detached(),
            speculation: Arc::new(Speculation::new(permits, queue, max_keys)),
            passes,
            progress: Mutex::default(),
            runner_permit,
        }
    }

    /// Returns true once the real execution concluded or this execution's deadline expired.
    pub fn is_cancelled(&self) -> bool {
        self.speculation.is_stopped() || Instant::now() >= self.template.deadline
    }
}

impl<P: ArchiveProvider> Speculator for ArchiveSpeculator<P> {
    fn next_pass(&self) -> Option<StateProviderBox> {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        let (passes, claimed) = *progress;
        if passes >= self.passes || self.is_cancelled() {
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
            if self.is_cancelled() {
                return None;
            }
        }
        *progress = (passes + 1, self.speculation.claimed());
        let latest = self.template.provider.latest().ok()?;
        Some(Box::new(self.template.speculative(latest, Arc::clone(&self.speculation))))
    }

    fn stopped(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.speculation.stopped)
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

    /// Launches a background archive warm read for `(address, slot)` if not yet claimed. Acquires
    /// a node-wide queue permit BEFORE spawning so saturated queues never spawn unbounded parked
    /// tasks while still allowing passes to pipeline reads past concurrency permit saturation;
    /// skipped keys stay unclaimed so a later pass can warm them once queued reads complete.
    pub fn read_ahead(&self, guess: &Guess, address: Address, slot: Option<B256>) {
        if guess.speculation.is_stopped() || Instant::now() >= self.deadline {
            return;
        }
        let Ok(queue_permit) = Arc::clone(&guess.speculation.queue).try_acquire_owned() else {
            return;
        };
        if !guess.speculation.claim((address, slot)) {
            return;
        }
        let Some(task_id) = guess.speculation.reserve() else {
            return;
        };
        let running = SpeculativeRead::new(Arc::clone(&guess.speculation), task_id, queue_permit);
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
            guess.speculation.register(task_id, task);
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
    use std::time::Duration;

    use alloy_primitives::U256;
    use async_trait::async_trait;
    use base_execution_chainspec::BaseChainSpec;
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use reth_provider::{
        providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_storage_api::StateProviderFactory;
    use tokio::sync::Notify;

    use super::*;

    #[derive(Debug)]
    struct GateSession {
        gate: Arc<Notify>,
        released: AtomicBool,
        warmed: Mutex<Vec<(Address, Option<B256>)>>,
    }

    impl GateSession {
        fn new() -> Self {
            Self {
                gate: Arc::new(Notify::new()),
                released: AtomicBool::new(false),
                warmed: Mutex::default(),
            }
        }

        fn release(&self) {
            self.released.store(true, Ordering::Release);
            self.gate.notify_waiters();
        }

        fn warmed(&self) -> Vec<(Address, Option<B256>)> {
            self.warmed.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }
    }

    #[async_trait]
    impl ArchiveStateSession for GateSession {
        async fn account(&self, _address: Address) -> Result<Option<AccountInfo>, ArchiveError> {
            Ok(None)
        }

        async fn storage(&self, _address: Address, _slot: B256) -> Result<U256, ArchiveError> {
            Ok(U256::ZERO)
        }

        fn supports_speculation(&self) -> bool {
            true
        }

        async fn warm_key(&self, address: Address, slot: Option<B256>) {
            while !self.released.load(Ordering::Acquire) {
                let notified = self.gate.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.released.load(Ordering::Acquire) {
                    break;
                }
                notified.await;
            }
            self.warmed.lock().unwrap_or_else(PoisonError::into_inner).push((address, slot));
        }

        async fn conclude(&self, outcome: Result<(), ArchiveError>) -> Result<(), ArchiveError> {
            outcome
        }

        fn record_aborted(&self, _failure: Option<&ArchiveError>) {}
    }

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

    #[tokio::test]
    async fn speculation_deduplicates_claims_and_stops_cleanly() {
        let queue = Arc::new(Semaphore::new(8));
        let spec = Arc::new(Speculation::new(Arc::new(Semaphore::new(4)), Arc::clone(&queue), 16));
        let key = (Address::repeat_byte(0x11), None);
        assert!(spec.claim(key));
        assert!(!spec.claim(key), "duplicate claim rejected");
        assert_eq!(spec.claimed(), 1);

        let id = spec.reserve().expect("reserved");
        let permit = Arc::clone(&queue).try_acquire_owned().expect("queue slot");
        let guard = SpeculativeRead::new(Arc::clone(&spec), id, permit);
        assert_eq!(spec.in_flight.load(Ordering::Acquire), 1);
        assert_eq!(spec.active_tasks(), 1);
        drop(guard);
        spec.settled().await;
        assert_eq!(spec.active_tasks(), 0, "completed read removes its task slot before stop");

        let before_id = spec.reserve().expect("reserved");
        let before = tokio::spawn(std::future::pending::<()>());
        spec.register(before_id, before.abort_handle());
        spec.stop();
        assert!(!spec.claim((Address::repeat_byte(0x22), None)), "stopped rejects new claims");
        assert!(spec.reserve().is_none(), "stopped rejects new reservations");
        assert!(before.await.unwrap_err().is_cancelled(), "stop aborts registered tasks");

        // A read_ahead racing stop() cannot leak an unaborted task handle.
        let late = tokio::spawn(std::future::pending::<()>());
        spec.register(999, late.abort_handle());
        assert!(late.await.unwrap_err().is_cancelled(), "register after stop aborts immediately");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn speculation_bounds_queue_before_spawning_drops_completed_handles_and_caps_keys() {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory = create_test_provider_factory_with_node_types::<BaseNode>(chain_spec);
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        let provider = BlockchainProvider::new(factory).expect("provider");
        let executor = Arc::new(ArchiveExecutor::new().expect("executor"));

        // 1 concurrency permit, 3 queue slots, 4 max distinct keys per execution.
        let permits = Arc::new(Semaphore::new(1));
        let queue = Arc::new(Semaphore::new(3));
        let session = Arc::new(GateSession::new());
        let speculation = Arc::new(Speculation::new(Arc::clone(&permits), Arc::clone(&queue), 4));
        let state = ArchiveStateProvider {
            number: 0,
            session: Arc::clone(&session) as Arc<dyn ArchiveStateSession>,
            provider: provider.clone(),
            executor: Arc::clone(&executor),
            deadline: Instant::now() + Duration::from_secs(30),
            failure: ExecutionFailure::default(),
            guess: None,
        };
        let guess = Guess {
            state: Mutex::new(provider.latest().expect("latest")),
            speculation: Arc::clone(&speculation),
        };

        // Even with only 1 concurrency permit (saturated by key 0), keys 0..3 queue up to the
        // queue capacity (3) without dropping hot reads; keys 3..6 are refused BEFORE spawning
        // and stay unclaimed so a later pass can warm them once queued tasks finish.
        for i in 0..6u8 {
            state.read_ahead(&guess, Address::repeat_byte(i + 1), None);
        }
        assert_eq!(
            speculation.claimed(),
            3,
            "queue cap must bound queued reads at 3 even when concurrency is 1"
        );
        assert_eq!(
            speculation.in_flight.load(Ordering::Acquire),
            3,
            "only 3 tasks must be spawned when queue capacity is 3"
        );
        assert_eq!(speculation.active_tasks(), 3, "active task map tracks only the 3 queued tasks");
        assert_eq!(queue.available_permits(), 0, "all 3 queue slots held while tasks are queued");

        // Release the gate so the 3 queued reads complete serially through the 1 concurrency permit.
        session.release();
        speculation.settled().await;
        assert_eq!(
            speculation.active_tasks(),
            0,
            "completed task abort handles must be dropped before stop()"
        );
        assert_eq!(queue.available_permits(), 3, "completed tasks release all queue slots");
        assert_eq!(session.warmed().len(), 3, "all 3 queued keys were warmed");

        // Next pass: skipped key 4 is still unclaimed and succeeds, hitting max_keys = 4; keys
        // 5 and 6 exceed max_keys and are refused without spawning tasks or growing `started`.
        for i in 3..6u8 {
            state.read_ahead(&guess, Address::repeat_byte(i + 1), None);
        }
        speculation.settled().await;
        assert_eq!(
            speculation.claimed(),
            4,
            "distinct keys claimed per execution must be capped at max_keys"
        );
        assert_eq!(session.warmed().len(), 4, "exactly max_keys keys warmed across passes");
        assert_eq!(speculation.active_tasks(), 0, "completed handles remain empty");
    }
}
