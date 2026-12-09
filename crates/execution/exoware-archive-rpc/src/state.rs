//! reth [`StateProvider`] for the end of an archived block, used by the node's own EVM.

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
use base_execution_rpc::Speculator;
use base_exoware_archive::{
    AccountInfo, ArchiveError, ArchiveMetrics, ArchiveRequest, ExecutionState, ExowareSession,
};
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
use tokio::{sync::Semaphore, task::AbortHandle};

use crate::{ArchiveExecutor, ArchiveHandle, ArchiveProvider};

/// The first archive failure of one execution, shared by its state provider and its
/// conclusion. The EVM and some inspectors turn a database error into a result or swallow
/// it, so the execution is judged by this record, not by what it returned.
#[derive(Debug, Clone, Default)]
pub struct ExecutionFailure {
    /// First failure, if any.
    pub first: Arc<Mutex<Option<ArchiveError>>>,
}

impl ExecutionFailure {
    /// Records `err` unless an earlier failure is recorded.
    pub fn record(&self, err: ArchiveError) {
        self.first.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(err);
    }

    /// The recorded failure, if any.
    pub fn get(&self) -> Option<ArchiveError> {
        self.first.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// Default of the node-wide cap on speculative store reads in flight.
pub const DEFAULT_SPECULATIVE_READS: usize = 32;

/// The archive reads one execution's speculative passes started (see [`Guess`]).
#[derive(Debug)]
pub struct Speculation {
    /// Node-wide permits for speculative reads in flight, shared by every execution, so their
    /// extra store load stays bounded however many executions run. Reads the executions wait
    /// on take no permit; a speculative read waits for one and is dropped if its execution
    /// resolved the key meanwhile.
    pub permits: Arc<Semaphore>,
    /// Keys whose read a pass started: an account (no slot) or a slot.
    pub started: Mutex<HashSet<(Address, Option<B256>)>>,
    /// Reads still running.
    pub in_flight: AtomicUsize,
    /// Notified when the last running read ends.
    pub idle: tokio::sync::Notify,
    /// Set when the execution concludes; no read starts after it.
    pub stopped: AtomicBool,
    /// The reads started, aborted when the execution concludes.
    pub tasks: Mutex<Vec<AbortHandle>>,
}

impl Speculation {
    /// Speculation drawing on the node-wide `permits`.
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

    /// Ends speculation for a concluded execution: no read starts and running ones stop.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        for task in self.tasks.lock().unwrap_or_else(PoisonError::into_inner).drain(..) {
            task.abort();
        }
    }

    /// Claims the read of `key`: true when no pass started it yet and the execution runs on.
    pub fn claim(&self, key: (Address, Option<B256>)) -> bool {
        !self.stopped.load(Ordering::Relaxed)
            && self.started.lock().unwrap_or_else(PoisonError::into_inner).insert(key)
    }

    /// Keys claimed so far.
    pub fn claimed(&self) -> usize {
        self.started.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Resolves once no claimed read is running.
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

/// Counts one running speculative read for as long as it lives.
#[derive(Debug)]
pub struct SpeculativeRead(pub Arc<Speculation>);

impl SpeculativeRead {
    /// Starts counting a read.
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

/// What turns an [`ArchiveStateProvider`] into a speculative one: a pass over it never waits
/// on the store. A key the execution's state already holds (prefetched or resolved) is
/// answered exactly; any other key starts its archive read in the background, once per
/// execution, and is answered at once from `state`, the node's latest state, which most keys
/// still match. A pass thus walks close to the real execution's path at local speed and puts
/// the reads that execution will make in flight together, where the execution itself would
/// make them one after another. The reads resolve into the execution's shared state, where the
/// real execution finds them (see [`ExecutionState::known_account`]).
pub struct Guess {
    /// The node's latest state; the lock only makes it `Sync`, as one pass reads it at a time.
    pub state: Mutex<StateProviderBox>,
    /// The execution's speculative reads.
    pub speculation: Arc<Speculation>,
}

impl fmt::Debug for Guess {
    /// The reads; the state is opaque.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guess").field("speculation", &self.speculation).finish_non_exhaustive()
    }
}

/// Most speculative passes one execution runs.
pub const DEFAULT_SPECULATIVE_PASSES: usize = 4;

/// The [`Speculator`] of one execution over archived state: each pass gets a fresh
/// speculative [`ArchiveStateProvider`] guessing from the node's latest state. Passes run
/// until one starts no new read, the execution concludes, or `passes` ran; each
/// waits for the reads the previous one started, so it walks further along the real path.
#[derive(Debug)]
pub struct ArchiveSpeculator<P> {
    /// The execution's state provider, detached.
    pub template: ArchiveStateProvider<P>,
    /// The execution's speculative reads.
    pub speculation: Arc<Speculation>,
    /// Most passes to run.
    pub passes: usize,
    /// Passes run, and the reads claimed when the last one started.
    pub progress: Mutex<(usize, usize)>,
}

impl<P: ArchiveProvider> ArchiveSpeculator<P> {
    /// A speculator for the execution over `state`, running at most `passes` passes, its
    /// reads drawing on the node-wide `permits`.
    pub fn new(state: &ArchiveStateProvider<P>, passes: usize, permits: Arc<Semaphore>) -> Self {
        Self {
            template: state.detached(),
            speculation: Arc::new(Speculation::new(permits)),
            passes,
            progress: Mutex::default(),
        }
    }
}

impl<P: ArchiveProvider> Speculator for ArchiveSpeculator<P> {
    fn next_pass(&self) -> Option<StateProviderBox> {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        let (passes, claimed) = *progress;
        let stopped = || self.speculation.stopped.load(Ordering::Relaxed);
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

/// State at the end of archived block `number`, read through one [`ArchiveRequest`] (so
/// every read sees the same segment set) until `deadline`. Accounts and slots come from the
/// archive; bytecode and block hashes, never pruned, from the node. Trie operations are not
/// served. Every failure is recorded in `failure` and reported to the EVM as
/// [`ProviderError::StateAtBlockPruned`].
pub struct ArchiveStateProvider<P> {
    /// Block whose post-state this is.
    pub number: u64,
    /// Archive reader.
    pub archive: Arc<ArchiveHandle<P>>,
    /// The request every read of the execution runs in.
    pub request: Arc<ArchiveRequest<ExowareSession>>,
    /// Node provider for bytecode and block hashes.
    pub provider: P,
    /// Runtime the reads run on.
    pub executor: Arc<ArchiveExecutor>,
    /// End of the whole execution's store budget.
    pub deadline: Instant,
    /// First failure of the execution.
    pub failure: ExecutionFailure,
    /// Changeset prefetch budget; 0 reads every key by the point path, without the reader
    /// cache.
    pub prefetch_bytes: usize,
    /// The execution's prefetched changesets, built on its first state read.
    pub prefetched: Arc<tokio::sync::OnceCell<ExecutionState>>,
    /// Set on a speculative copy ([`Self::speculative`]).
    pub guess: Option<Guess>,
}

impl<P> fmt::Debug for ArchiveStateProvider<P> {
    /// The block and deadline; the reader and provider are opaque.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveStateProvider")
            .field("number", &self.number)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

impl<P: ArchiveProvider> ArchiveStateProvider<P> {
    /// reth's account for an archived one: no code is `None`, as the node stores it.
    pub fn account(info: AccountInfo) -> Account {
        let code = info.code_hash != KECCAK_EMPTY && info.code_hash != B256::ZERO;
        Account {
            nonce: info.nonce,
            balance: info.balance,
            bytecode_hash: code.then_some(info.code_hash),
        }
    }

    /// A speculative copy over the same request and execution state, guessing from `state`
    /// (see [`Guess`]). Its failures are its own.
    pub fn speculative(&self, state: StateProviderBox, speculation: Arc<Speculation>) -> Self {
        Self { guess: Some(Guess { state: Mutex::new(state), speculation }), ..self.detached() }
    }

    /// A copy over the same request and execution state that records its failures apart and
    /// does not guess.
    pub fn detached(&self) -> Self {
        Self {
            number: self.number,
            archive: Arc::clone(&self.archive),
            request: Arc::clone(&self.request),
            provider: self.provider.clone(),
            executor: Arc::clone(&self.executor),
            deadline: self.deadline,
            failure: ExecutionFailure::default(),
            prefetch_bytes: self.prefetch_bytes,
            prefetched: Arc::clone(&self.prefetched),
            guess: None,
        }
    }

    /// Starts, in the background, the archive read of an account (`slot` `None`) or slot a
    /// speculative pass met, unless a pass already started it. The read waits for one of the
    /// node-wide permits (see [`Speculation::permits`]) and is dropped if the execution
    /// resolved the key meanwhile.
    pub fn read_ahead(&self, guess: &Guess, address: Address, slot: Option<B256>) {
        if !guess.speculation.claim((address, slot)) {
            return;
        }
        let running = SpeculativeRead::new(Arc::clone(&guess.speculation));
        let permits = Arc::clone(&guess.speculation.permits);
        let (archive, request) = (Arc::clone(&self.archive), Arc::clone(&self.request));
        let prefetched = Arc::clone(&self.prefetched);
        let (number, budget) = (self.number, self.prefetch_bytes);
        let task = self.executor.spawn_until(
            async move {
                let _running = running;
                let Ok(_permit) = permits.acquire_owned().await else { return };
                let Ok(reader) = archive.reader().await else { return };
                let state =
                    prefetched.get_or_init(|| reader.prefetch_in(&request, number, budget)).await;
                let known = slot.map_or_else(
                    || state.known_account(address).is_some(),
                    |slot| state.known_storage(address, slot).is_some(),
                );
                if known {
                    ArchiveMetrics::speculative_reads_unneeded().increment(1);
                    return;
                }
                ArchiveMetrics::speculative_reads().increment(1);
                let _ = match slot {
                    None => reader.account_at_cached(&request, state, address).await.map(drop),
                    Some(slot) => {
                        reader.storage_at_cached(&request, state, address, slot).await.map(drop)
                    }
                };
            },
            self.deadline,
        );
        if let Some(task) = task {
            guess.speculation.tasks.lock().unwrap_or_else(PoisonError::into_inner).push(task);
        }
    }

    /// Records `err` and returns the error the EVM sees.
    pub fn fail(&self, err: ArchiveError) -> ProviderError {
        self.failure.record(err);
        ProviderError::StateAtBlockPruned(self.number)
    }

    /// The error for a trie operation, which the archive does not serve.
    pub fn unsupported(&self, op: &str) -> ProviderError {
        self.fail(ArchiveError::Local {
            reason: format!("{op} is not served over archived state (block {})", self.number),
        })
    }

    /// Runs one archive read (`read` gets the reader handle and the execution's request) on
    /// the executor within the execution's deadline.
    pub fn read<T, Fut>(
        &self,
        read: impl FnOnce(Arc<ArchiveHandle<P>>, Arc<ArchiveRequest<ExowareSession>>) -> Fut,
    ) -> ProviderResult<T>
    where
        T: Send + 'static,
        Fut: Future<Output = Result<T, ArchiveError>> + Send + 'static,
    {
        if let Some(err) = self.failure.get() {
            // The execution already failed; later reads are not worth a store call.
            return Err(self.fail(err));
        }
        let fut = read(Arc::clone(&self.archive), Arc::clone(&self.request));
        self.executor.run(fut, self.deadline).map_err(|err| self.fail(err))
    }
}

impl<P: ArchiveProvider> AccountReader for ArchiveStateProvider<P> {
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        if let Some(guess) = &self.guess {
            if let Some(known) = self.prefetched.get().and_then(|s| s.known_account(*address)) {
                return Ok(known.map(Self::account));
            }
            self.read_ahead(guess, *address, None);
            return guess
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .basic_account(address);
        }
        let (address, number) = (*address, self.number);
        let (budget, prefetched) = (self.prefetch_bytes, Arc::clone(&self.prefetched));
        self.read(move |archive, request| async move {
            let reader = archive.reader().await?;
            if let Some(state) = prefetched.get() {
                return reader.account_at_cached(&request, state, address).await;
            }
            if budget == 0 {
                return reader.account_at_in(&request, address, number).await;
            }
            // The first read builds the prefetch while it looks its own key up without the
            // window, which is exact on its own, so the prefetch adds no round trip.
            let alone = ExecutionState::unprefetched(number);
            let (_, read) = tokio::join!(
                prefetched.get_or_init(|| reader.prefetch_in(&request, number, budget)),
                reader.account_at_cached(&request, &alone, address)
            );
            read
        })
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
            if let Some(known) =
                self.prefetched.get().and_then(|s| s.known_storage(account, storage_key))
            {
                return Ok(Some(known));
            }
            self.read_ahead(guess, account, Some(storage_key));
            return guess
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .storage(account, storage_key);
        }
        let number = self.number;
        let (budget, prefetched) = (self.prefetch_bytes, Arc::clone(&self.prefetched));
        self.read(move |archive, request| async move {
            let reader = archive.reader().await?;
            if let Some(state) = prefetched.get() {
                return reader.storage_at_cached(&request, state, account, storage_key).await;
            }
            if budget == 0 {
                return reader.storage_at_in(&request, account, storage_key, number).await;
            }
            // As for accounts: the first read looks its key up without the window.
            let alone = ExecutionState::unprefetched(number);
            let (_, read) = tokio::join!(
                prefetched.get_or_init(|| reader.prefetch_in(&request, number, budget)),
                reader.storage_at_cached(&request, &alone, account, storage_key)
            );
            read
        })
        .map(Some)
    }
}

impl<P: ArchiveProvider> BytecodeReader for ArchiveStateProvider<P> {
    /// A non-empty code hash the node has no bytecode for is an error, never empty code.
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
    /// The pure hashed transform of `bundle_state`. A destroyed account would also need its
    /// archived storage cleared, which the archive cannot enumerate, so that case is refused.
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

    /// The first failure is kept; later ones do not replace it.
    #[test]
    fn execution_failure_keeps_the_first_error() {
        let failure = ExecutionFailure::default();
        assert_eq!(failure.get(), None, "a new execution has no failure");
        let shared = failure.clone();
        shared.record(ArchiveError::store("get", "first"));
        failure.record(ArchiveError::store("get", "second"));
        assert_eq!(
            failure.get(),
            Some(ArchiveError::store("get", "first")),
            "clones share one record and the first failure wins"
        );
    }

    /// Archive accounts map to the node's representation: no code is `None`.
    #[test]
    fn accounts_without_code_have_no_code_hash() {
        type Provider = ArchiveStateProvider<base_node_runner::BaseProvider>;
        let eoa = AccountInfo {
            nonce: 3,
            balance: alloy_primitives::U256::from(9),
            code_hash: KECCAK_EMPTY,
        };
        assert_eq!(
            Provider::account(eoa),
            Account { nonce: 3, balance: alloy_primitives::U256::from(9), bytecode_hash: None },
            "an EOA has no code hash"
        );
        let code = B256::repeat_byte(7);
        assert_eq!(
            Provider::account(AccountInfo { code_hash: code, ..eoa }).bytecode_hash,
            Some(code),
            "a contract keeps its code hash"
        );
    }
}
