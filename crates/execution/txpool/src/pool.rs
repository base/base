//! Base transaction-pool wrapper that combines the reth protocol pool with a
//! Base transaction 2D nonce sidecar and a separate validity pool.

use std::{
    collections::HashMap,
    fmt, io,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self as std_mpsc, Receiver, SendError, Sender, SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use alloy_eips::{
    BlockNumHash,
    eip4844::{BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1},
    eip7594::{BlobCellMask, BlobTransactionSidecarVariant},
};
use alloy_primitives::{
    Address, B256, TxHash, U256,
    map::{AddressSet, B256Set},
};
use base_common_precompiles::NonceManagerStorage;
use base_execution_base_tx::{FeeCheck, IntrinsicGas};
use futures::StreamExt;
use parking_lot::{Mutex, MutexGuard, RwLock, RwLockWriteGuard};
use reth_eth_wire_types::HandleMempoolData;
use reth_execution_types::ChangedAccount;
use reth_primitives_traits::Recovered;
use reth_provider::ProviderResult;
use reth_revm::database::StateProviderDatabase;
use reth_storage_api::{BlockIdReader, StateProvider as _, StateProviderBox, StateProviderFactory};
use reth_transaction_pool::{
    AddedTransactionOutcome, AllPoolTransactions, AllTransactionsEvents, BestTransactions,
    BestTransactionsAttributes, BlobStore, BlobStoreError, BlockInfo, FullTransactionEvent,
    GetPooledTransactionLimit, NewBlobSidecar, NewTransactionEvent, Pool, PoolConfig, PoolResult,
    PoolSize, PoolTransaction, PoolUpdateKind, PropagatedTransactions, SubPool, TransactionEvents,
    TransactionListenerKind, TransactionOrigin, TransactionPool, TransactionPoolExt,
    TransactionValidationOutcome, TransactionValidationTaskExecutor, TransactionValidator,
    ValidPoolTransaction,
    error::{InvalidPoolTransactionError, PoolError, PoolErrorKind},
    pool::{AddedTransactionState, QueuedReason, TransactionEvent},
};
use revm::{
    database::{BundleState, TransitionState},
    state::EvmState,
};
use tokio::{
    spawn,
    sync::{
        Notify,
        mpsc::{self, error::TrySendError},
    },
};
use tracing::{debug, warn};

use crate::{
    Admission, BasePooledTx, BaseTransactionValidator, BaseTxPoolError, BuildParks,
    CodeChangeHistory, DORMANCY_CLASSIFICATION_CHUNK, DORMANCY_MERGE_CHUNK,
    DORMANCY_MERGE_WAIT_LIMIT, DormancyBuild, DormancyWake, FeeCaps, GuardLimits, GuardMetrics,
    InvalidationCause, InvalidationKey, LimitRejection, MempoolGuard, ParkableBestTransactions,
    ParkableTransactionPool, ParkedBestTransactions, PoolStore, PredicateContext,
    StateDiffInvalidation, UnixMillis, ValidityAuthorization, ValidityClock,
    ValidityPoolFullReason, ValidityPoolLimits, ValidityPoolMetrics, ValidityPredicateEvaluation,
    ValidityReadmissionGuard, WokenLane,
    best::{BridgedDescendants, MergeBestTransactions},
    dormancy::DormancyMergeGate,
    two_d_nonce_pool::{
        Bid, InsertOutcome, LaneCursor, LaneId, LaneUpdate, SidecarLimits, TwoDNoncePool,
        WAKE_BATCH,
    },
};

const SIDE_CAR_EVENT_CHANNEL_SIZE: usize = 1024;

/// Canonical tip jump beyond which the pool snapshots live validity hashes
/// into the isolated unverified-jump tier.
const DEEP_UPDATE_DEPTH: u64 = 64;

/// Fastest supported block cadence used to convert a millisecond validity
/// deadline into a finite block horizon for the readmission guard.
const MIN_BLOCK_INTERVAL_MILLIS: u64 = 200;
/// Finite block horizon used when a validity transaction has neither a block
/// bound nor a timestamp deadline.
const DEFAULT_VALIDITY_HORIZON_BLOCKS: u64 =
    crate::DEFAULT_MAX_VALIDITY_EXPIRY_SECS.saturating_mul(1_000) / MIN_BLOCK_INTERVAL_MILLIS;

/// Selects how the readmission guard records validity transactions removed by
/// a pool operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidityDeparture {
    /// Do not record the removal in the guard.
    None,
    /// Record the removal in the pending canonical-update tier.
    PendingMinedRace,
    /// The pool removed the transaction on its own (expiry, replacement, or
    /// capacity eviction). The guard remembers nothing new; a hash it already
    /// remembers keeps the later of its horizons.
    Local,
}

/// Guard records checked per canonical block by the rolling reconcile sweep, so
/// per-block cost stays bounded however many Base transactions are resident.
const GUARD_RECONCILE_BATCH: usize = 1024;

/// Error returned when a remembered validity hash is resubmitted without a
/// verified sender signature.
const VALIDITY_RESUBMISSION_REQUIRES_SIGNATURE: &str =
    "validity transaction resubmission requires a sender signature";

/// A per-account canonical state delta used for mempool invalidation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountStateDiff {
    /// Changed account (and contract address for storage slots).
    pub address: Address,
    /// New balance, when changed.
    pub balance: Option<U256>,
    /// New protocol nonce, when changed (`0` once the account is destroyed).
    pub nonce: Option<u64>,
    /// Whether the bytecode hash changed.
    pub code_changed: bool,
    /// Changed contract storage slots with their new values.
    pub changed_slots: Vec<(B256, U256)>,
}

impl AccountStateDiff {
    /// Creates an empty diff for `address`.
    #[must_use]
    pub fn new(address: Address) -> Self {
        Self { address, ..Default::default() }
    }

    /// Pushes the surfaces whose change invalidates every watcher. Nonce
    /// surfaces are excluded; see [`Self::push_nonce_advances`].
    fn push_exact_keys(&self, out: &mut Vec<InvalidationKey>) {
        if self.code_changed {
            out.push(InvalidationKey::CodeHash(self.address));
        }
        if self.address != NonceManagerStorage::ADDRESS {
            out.extend(
                self.changed_slots
                    .iter()
                    .map(|(slot, _)| InvalidationKey::Slot { address: self.address, slot: *slot }),
            );
        }
    }

    /// Pushes the nonce surfaces this diff advances, with their new values: the
    /// protocol nonce and every nonce manager slot. Including a lane head
    /// advances the nonce its successors are sequenced on, so these only
    /// invalidate the transactions left below the new value.
    fn push_nonce_advances(&self, out: &mut Vec<(InvalidationKey, u64)>) {
        if let Some(nonce) = self.nonce {
            out.push((InvalidationKey::ProtocolNonce(self.address), nonce));
        }
        if self.address == NonceManagerStorage::ADDRESS {
            out.extend(self.changed_slots.iter().map(|(slot, value)| {
                (
                    InvalidationKey::Slot { address: self.address, slot: *slot },
                    value.saturating_to(),
                )
            }));
        }
    }
}

/// Store epochs captured before validating a lane transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidationSnapshot {
    /// Store balance epoch at the start of validation.
    pub balance_epoch: u64,
    /// Validity store's code-change epoch; absent for the sidecar store.
    pub code_epoch: Option<u64>,
}

/// A lane store ([`TwoDNoncePool`]) together with the listeners following its
/// transactions. Lock order within a store is pool, then listeners, then the
/// guard; across stores the sidecar is locked before the validity pool.
struct LaneStore<T: BasePooledTx> {
    pool: Arc<RwLock<TwoDNoncePool<T>>>,
    listeners: Arc<RwLock<SidecarListeners<T>>>,
}

impl<T: BasePooledTx> LaneStore<T> {
    fn new(pool: TwoDNoncePool<T>) -> Self {
        Self {
            pool: Arc::new(RwLock::new(pool)),
            listeners: Arc::new(RwLock::new(SidecarListeners::default())),
        }
    }
}

impl<T: BasePooledTx> Clone for LaneStore<T> {
    fn clone(&self) -> Self {
        Self { pool: Arc::clone(&self.pool), listeners: Arc::clone(&self.listeners) }
    }
}

/// Handle to the one worker thread that classifies a validity pool's queued
/// transactions against its dormancy tip; see the crate README. Signals
/// coalesce in a single slot, and the worker exits once the handle drops. A
/// signal may carry a sender the worker answers once it has handled it.
#[derive(Clone)]
struct DormancyClassifier {
    signals: SyncSender<Option<Sender<()>>>,
    /// Set by canonical maintenance so the worker retries a tip whose state
    /// it found unavailable.
    canonical: Arc<AtomicBool>,
    /// Set once a signal found the worker gone.
    exited: Arc<AtomicBool>,
}

impl DormancyClassifier {
    /// Spawns the worker, which looks the tip's state up with `state_at`.
    fn spawn<T, F>(pool: Arc<RwLock<TwoDNoncePool<T>>>, state_at: F) -> io::Result<Self>
    where
        T: BasePooledTx + 'static,
        F: FnMut(B256) -> ProviderResult<StateProviderBox> + Send + 'static,
    {
        let (signals, received) = sync_channel(1);
        let canonical = Arc::new(AtomicBool::new(false));
        let retry = Arc::clone(&canonical);
        thread::Builder::new()
            .name("dormancy-classifier".to_owned())
            .spawn(move || Self::run(&pool, state_at, &received, &retry))?;
        Ok(Self { signals, canonical, exited: Arc::default() })
    }

    /// Runs the canary and classifies the queue on every signal, the queue
    /// [`DORMANCY_CLASSIFICATION_CHUNK`] at a time: each chunk is taken and installed under a short write lock
    /// and evaluated without one, until the queue is empty or the tip moves.
    /// Opens the tip's state provider for each wake and drops it before
    /// waiting again, and ignores a tip whose state was unavailable until
    /// canonical maintenance signals.
    fn run<T: BasePooledTx>(
        pool: &RwLock<TwoDNoncePool<T>>,
        mut state_at: impl FnMut(B256) -> ProviderResult<StateProviderBox>,
        signals: &Receiver<Option<Sender<()>>>,
        canonical: &AtomicBool,
    ) {
        let mut unavailable = None;
        while let Ok(signal) = signals.recv() {
            if canonical.swap(false, Ordering::AcqRel) {
                unavailable = None;
            }
            let tip = pool.read().classification_tip();
            if let Some(tip) = tip
                && unavailable != Some(tip.hash)
            {
                // Opened per wake and dropped before waiting, so a waiting worker holds no
                // database read transaction.
                match state_at(tip.hash) {
                    Ok(state) => Self::drain(pool, tip, &state),
                    Err(error) => {
                        debug!(error = %error, "tip state unavailable; dormancy classification skipped");
                        unavailable = Some(tip.hash);
                    }
                }
            }
            if let Some(reply) = signal {
                let _ = reply.send(());
            }
        }
    }

    /// Classifies the queue against `state`, the tip's, after first waking
    /// those of the canary's next
    /// [`DORMANCY_CANARY_BUDGET`](crate::DORMANCY_CANARY_BUDGET) dormant
    /// transactions not yet checked at the tip whose predicates all hold on
    /// top of it. The canary's sample is taken in the lock hold that takes
    /// the first chunk.
    fn drain<T: BasePooledTx>(
        pool: &RwLock<TwoDNoncePool<T>>,
        tip: BlockNumHash,
        state: &StateProviderBox,
    ) {
        let mut db = StateProviderDatabase::new(state.into_evm_state_provider());
        let context = PredicateContext { block_number: tip.number.saturating_add(1) };
        let (canary, mut taken) = {
            let mut validity = pool.write();
            (
                validity.take_canary(tip),
                validity.take_classification(tip, DORMANCY_CLASSIFICATION_CHUNK),
            )
        };
        let runnable: Vec<_> = canary
            .into_iter()
            .filter(|transaction| {
                matches!(
                    ValidityPredicateEvaluation::evaluate(
                        transaction.transaction.validity_conditions(),
                        &mut db,
                        &context,
                    ),
                    Ok(ValidityPredicateEvaluation::Matched)
                )
            })
            .collect();
        if !runnable.is_empty() {
            pool.write().wake_runnable(tip, &runnable);
        }
        while let Some(chunk) = taken {
            let dormant = chunk
                .iter()
                .filter_map(|transaction| {
                    match ValidityPredicateEvaluation::evaluate(
                        transaction.transaction.validity_conditions(),
                        &mut db,
                        &context,
                    ) {
                        Ok(ValidityPredicateEvaluation::Unsatisfied {
                            predicate,
                            expired: false,
                            ..
                        }) => Some((*transaction.hash(), predicate)),
                        _ => None,
                    }
                })
                .collect();
            pool.write().install_classification(tip, dormant);
            taken = pool.write().take_classification(tip, DORMANCY_CLASSIFICATION_CHUNK);
        }
    }

    /// Wakes the worker unless a signal is already pending. Warns once if
    /// the worker has exited, which leaves classification off.
    fn queued(&self) {
        if matches!(self.signals.try_send(None), Err(std_mpsc::TrySendError::Disconnected(_)))
            && !self.exited.swap(true, Ordering::Relaxed)
        {
            warn!("dormancy classifier exited; classification disabled");
        }
    }

    /// Wakes the worker to classify the queue, retrying the tip's state.
    fn canonical(&self) {
        self.canonical.store(true, Ordering::Release);
        self.queued();
    }

    /// Waits until the worker has handled a signal sent after everything
    /// queued so far.
    #[cfg(test)]
    fn drained(&self) {
        let (reply, replied) = std::sync::mpsc::channel();
        self.signals.send(Some(reply)).expect("classifier exited");
        replied.recv().expect("classifier exited");
    }
}

/// Work for the dormancy merger's thread.
type MergeJob = Box<dyn FnOnce() + Send>;

/// Handle to the one worker thread that merges sealed builds' parks into a
/// validity pool's dormancy index, off the build path, which needs no async
/// runtime. The worker exits once every handle drops.
#[derive(Clone)]
struct DormancyMerger {
    jobs: Sender<MergeJob>,
    exited: Arc<AtomicBool>,
}

impl DormancyMerger {
    fn spawn() -> io::Result<Self> {
        let (jobs, received) = std::sync::mpsc::channel::<MergeJob>();
        thread::Builder::new().name("dormancy-merger".to_owned()).spawn(move || {
            for job in received {
                job();
            }
        })?;
        Ok(Self { jobs, exited: Arc::default() })
    }

    /// Runs `job` on the worker, or here once the worker has exited.
    fn run(&self, job: MergeJob) {
        if let Err(SendError(job)) = self.jobs.send(job) {
            if !self.exited.swap(true, Ordering::Relaxed) {
                warn!("dormancy merger exited; merging parks inline");
            }
            job();
        }
    }
}

/// Merges a sealed build's parks into the validity pool's dormancy index,
/// [`DORMANCY_MERGE_CHUNK`] per write-lock hold, the build keeping the index
/// until the last chunk. However the merge ends, dropping it finishes the merge
/// on the gate, waking the builds waiting for it; a merge that never completed,
/// because it panicked or its worker exited before running it, discards the
/// index instead, ending the build's ownership.
struct SealMerge<T: BasePooledTx> {
    pool: Arc<RwLock<TwoDNoncePool<T>>>,
    /// `None` for a build that parked nothing, whose seal ends its ownership
    /// with no merge for a build starting to wait on.
    gate: Option<Arc<DormancyMergeGate>>,
    build: u64,
    parked: BuildParks,
    merged: bool,
}

impl<T: BasePooledTx> SealMerge<T> {
    /// Starts the merge of build `build`'s `parked`, on `gate` when given.
    fn start(
        pool: Arc<RwLock<TwoDNoncePool<T>>>,
        gate: Option<Arc<DormancyMergeGate>>,
        build: u64,
        parked: BuildParks,
    ) -> Self {
        if let Some(gate) = &gate {
            gate.start();
        }
        Self { pool, gate, build, parked, merged: false }
    }

    /// Seals `block_hash` and ends the ownership of a build that parked
    /// nothing, in one lock hold.
    fn seal_alone(mut self, block_hash: B256, written: &BundleState) {
        let mut pool = self.pool.write();
        pool.seal_build(self.build, block_hash, written);
        pool.release_build(self.build);
        drop(pool);
        self.merged = true;
    }

    fn run(mut self) {
        let mut parks = std::mem::take(&mut self.parked).into_iter();
        loop {
            let mut pool = self.pool.write();
            let merging =
                pool.merge_build_parks(self.build, parks.by_ref().take(DORMANCY_MERGE_CHUNK));
            if !merging || parks.len() == 0 {
                pool.release_build(self.build);
                break;
            }
            // A fair unlock hands the lock to waiting threads before the next chunk retakes it.
            RwLockWriteGuard::unlock_fair(pool);
        }
        self.merged = true;
    }
}

impl<T: BasePooledTx> Drop for SealMerge<T> {
    fn drop(&mut self) {
        if !self.merged {
            self.pool.write().abandon_build(self.build);
        }
        if let Some(gate) = &self.gate {
            gate.finish();
        }
    }
}

/// A transaction occupying the same `(sender, nonce key, nonce)` slot as a
/// newcomer, but held by a different store than the one the newcomer targets.
struct CrossStoreReplacement<T: BasePooledTx> {
    store: PoolStore,
    transaction: Arc<ValidPoolTransaction<T>>,
}

/// How [`BaseTransactionPool::remove_from_stores`] treats what it removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoveMode {
    /// Remove exactly the named transactions; the protocol pool parks their descendants.
    Exact,
    /// Remove the named transactions and every later one from the same sender.
    WithDescendants,
    /// The named transactions were mined: lane cursors advance past them.
    Mined,
}

/// Test hooks for pausing pool maintenance at deterministic points.
#[cfg(test)]
pub(crate) mod test_utils {
    use std::{
        sync::{Condvar, Mutex},
        time::{Duration, Instant},
    };

    /// Pauses a test-controlled pool operation until the test releases it.
    #[derive(Debug, Default)]
    pub struct FeeUpdatePause {
        state: Mutex<FeeUpdatePauseState>,
        wake: Condvar,
    }

    /// Phase of a [`FeeUpdatePause`].
    #[derive(Debug, Default)]
    pub struct FeeUpdatePauseState {
        armed: bool,
        reached: bool,
        release: bool,
    }

    impl FeeUpdatePause {
        /// Arms the pause for the next wait.
        pub fn arm(&self) {
            *self.state.lock().unwrap() = FeeUpdatePauseState { armed: true, ..Default::default() };
        }

        /// Waits when armed, signalling reach and blocking until released.
        pub fn wait_if_armed(&self) {
            let mut state = self.state.lock().unwrap();
            if !state.armed {
                return;
            }
            state.reached = true;
            self.wake.notify_all();
            while !state.release {
                state = self.wake.wait(state).unwrap();
            }
            *state = FeeUpdatePauseState::default();
        }

        /// Waits until an armed wait reaches the pause point.
        pub fn wait_until_reached(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut state = self.state.lock().unwrap();
            while !state.reached {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "fee update pause was not reached");
                let (guard, _timeout) = self.wake.wait_timeout(state, remaining).unwrap();
                state = guard;
            }
        }

        /// Releases a waiting pause.
        pub fn release(&self) {
            let mut state = self.state.lock().unwrap();
            state.release = true;
            self.wake.notify_all();
        }
    }
}

/// Wrapper around reth's transaction pool that adds a Base transaction 2D nonce
/// sidecar and a separate pool for transactions carrying validity predicates.
pub struct BaseTransactionPool<
    Client,
    S,
    Evm,
    T = crate::BasePooledTransaction,
    O = crate::BaseOrdering<T>,
> where
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    protocol_pool:
        Pool<TransactionValidationTaskExecutor<BaseTransactionValidator<Client, T, Evm>>, O, S>,
    ordering: O,
    /// Standard Base transactions on finite nonce channels or nonce-free.
    sidecar: LaneStore<T>,
    /// Every transaction carrying validity predicates, in lanes keyed by
    /// `(sender, nonce key)` with the protocol nonce as key zero.
    validity: LaneStore<T>,
    /// Code-change epoch and bounded history for validity-lane admissions.
    /// Locked under `protocol_admission_lock`, after `validity.pool` when both
    /// are held.
    validity_code_changes: Arc<RwLock<CodeChangeHistory>>,
    /// Shared admission and invalidation ledger for Base transactions.
    guard: Arc<RwLock<MempoolGuard>>,
    /// Block deadline index for validity transactions, including EIP-1559
    /// advanced submissions, drained as blocks commit.
    block_expiry: Arc<RwLock<crate::BlockExpiryIndex>>,
    /// Bounded readmission guard for validity hashes that left the pool.
    validity_readmission: Arc<RwLock<ValidityReadmissionGuard>>,
    /// Acquire-only fast-path flag mirroring whether the guard is non-empty.
    validity_readmission_non_empty: Arc<AtomicBool>,
    /// Serializes pool admission with deadline eviction, state-diff
    /// invalidation and guard maintenance, so a same-nonce submission cannot
    /// race a sweep. Validation itself remains outside this lock.
    ///
    /// It holds the hashes an in-flight canonical update has mined: their lane
    /// entries are pruned before reth's pool update, so a validation that
    /// predates the block must not re-admit them. The fence stays until the
    /// next canonical update replaces it.
    protocol_admission_lock: Arc<Mutex<B256Set>>,
    /// Gates validity admissions against reth's pending base-fee update.
    /// Maintenance holds it from pre-syncing the lane stores through reth's
    /// base-fee update and validity lane re-anchoring; validity admission takes
    /// it before `protocol_admission_lock` and holds it through eviction.
    /// Sidecar admissions skip it.
    protocol_fee_update_lock: Arc<Mutex<()>>,
    /// Wakes async validity admissions waiting for `protocol_fee_update_lock`
    /// instead of parking their tokio worker while maintenance holds it.
    protocol_fee_update_released: Arc<Notify>,
    /// Guard records the rolling reconcile sweep has yet to check, refilled
    /// from the guard once drained.
    reconcile_backlog: Arc<Mutex<Vec<TxHash>>>,
    /// Pending base fee at which the validity lanes were last re-anchored.
    /// Fee-drop recheck eligibility reads the larger of this and reth's
    /// pending fee so a lane stays flagged while a fee update is in flight.
    validity_base_fee: Arc<AtomicU64>,
    /// The dormancy classifier, started on the first validity admission or
    /// canonical block. `None` once the worker failed to start; builds then evaluate every
    /// admission themselves.
    dormancy_classifier: Arc<OnceLock<Option<DormancyClassifier>>>,
    /// Whether the last sealed build's parks are still being merged into the
    /// dormancy index, off the build path.
    dormancy_merge: Arc<DormancyMergeGate>,
    /// How long a build starting waits for that merge.
    dormancy_merge_wait: Duration,
    /// The dormancy merger, started by the first build. `None` once the worker
    /// failed to start; seals then merge their parks themselves.
    dormancy_merger: Arc<OnceLock<Option<DormancyMerger>>>,
    #[cfg(test)]
    fee_update_lanes_visited: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    fee_update_pause: Arc<test_utils::FeeUpdatePause>,
    #[cfg(test)]
    fee_sync_boundary_pause: Arc<test_utils::FeeUpdatePause>,
    #[cfg(test)]
    fee_check_pause: Arc<test_utils::FeeUpdatePause>,
}

impl<Client, S, Evm, T, O> fmt::Debug for BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BaseTransactionPool").finish_non_exhaustive()
    }
}

impl<Client, S, Evm, T, O> Clone for BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    fn clone(&self) -> Self {
        Self {
            protocol_pool: self.protocol_pool.clone(),
            ordering: self.ordering.clone(),
            sidecar: self.sidecar.clone(),
            validity: self.validity.clone(),
            validity_code_changes: Arc::clone(&self.validity_code_changes),
            guard: Arc::clone(&self.guard),
            block_expiry: Arc::clone(&self.block_expiry),
            validity_readmission: Arc::clone(&self.validity_readmission),
            validity_readmission_non_empty: Arc::clone(&self.validity_readmission_non_empty),
            protocol_admission_lock: Arc::clone(&self.protocol_admission_lock),
            protocol_fee_update_lock: Arc::clone(&self.protocol_fee_update_lock),
            protocol_fee_update_released: Arc::clone(&self.protocol_fee_update_released),
            reconcile_backlog: Arc::clone(&self.reconcile_backlog),
            validity_base_fee: Arc::clone(&self.validity_base_fee),
            dormancy_classifier: Arc::clone(&self.dormancy_classifier),
            dormancy_merge: Arc::clone(&self.dormancy_merge),
            dormancy_merge_wait: self.dormancy_merge_wait,
            dormancy_merger: Arc::clone(&self.dormancy_merger),
            #[cfg(test)]
            fee_update_lanes_visited: Arc::clone(&self.fee_update_lanes_visited),
            #[cfg(test)]
            fee_update_pause: Arc::clone(&self.fee_update_pause),
            #[cfg(test)]
            fee_sync_boundary_pause: Arc::clone(&self.fee_sync_boundary_pause),
            #[cfg(test)]
            fee_check_pause: Arc::clone(&self.fee_check_pause),
        }
    }
}

impl<Client, S, Evm, T, O> Unpin for BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
}

impl<Client, S, Evm, T, O> BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction + 'static,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    /// Creates a new wrapper around the reth protocol pool. The validity pool
    /// starts with [`ValidityPoolLimits::inherit`]; see
    /// [`Self::with_validity_pool_limits`].
    pub fn new(
        protocol_pool: Pool<
            TransactionValidationTaskExecutor<BaseTransactionValidator<Client, T, Evm>>,
            O,
            S,
        >,
        ordering: O,
    ) -> Self {
        let config = protocol_pool.config();
        let initial_base_fee = protocol_pool.block_info().pending_basefee;
        let sidecar = TwoDNoncePool::new(config.price_bumps)
            .with_limits(SidecarLimits::from_pool_config(config));
        let validity = Self::validity_pool(config, ValidityPoolLimits::inherit());
        let pool = Self {
            protocol_pool,
            ordering,
            sidecar: LaneStore::new(sidecar),
            validity: LaneStore::new(validity),
            validity_code_changes: Arc::new(RwLock::new(CodeChangeHistory::default())),
            guard: Arc::new(RwLock::new(MempoolGuard::unlimited())),
            block_expiry: Arc::new(RwLock::new(crate::BlockExpiryIndex::new())),
            validity_readmission: Arc::new(RwLock::new(ValidityReadmissionGuard::new())),
            validity_readmission_non_empty: Arc::new(AtomicBool::new(false)),
            protocol_admission_lock: Arc::new(Mutex::new(B256Set::default())),
            protocol_fee_update_lock: Arc::new(Mutex::new(())),
            protocol_fee_update_released: Arc::new(Notify::new()),
            reconcile_backlog: Arc::default(),
            validity_base_fee: Arc::new(AtomicU64::new(initial_base_fee)),
            dormancy_classifier: Arc::default(),
            dormancy_merge: Arc::default(),
            dormancy_merge_wait: DORMANCY_MERGE_WAIT_LIMIT,
            dormancy_merger: Arc::default(),
            #[cfg(test)]
            fee_update_lanes_visited: Arc::default(),
            #[cfg(test)]
            fee_update_pause: Arc::default(),
            #[cfg(test)]
            fee_sync_boundary_pause: Arc::default(),
            #[cfg(test)]
            fee_check_pause: Arc::default(),
        };
        {
            let _fee_guard = pool.protocol_fee_update_lock.lock();
            let _admission_guard = pool.protocol_admission_lock.lock();
            let base_fee = pool.protocol_pool.block_info().pending_basefee;
            pool.sync_base_fee(base_fee);
        }
        pool
    }

    fn validity_pool(config: &PoolConfig, limits: ValidityPoolLimits) -> TwoDNoncePool<T> {
        TwoDNoncePool::new(config.price_bumps)
            .with_limits(limits.resolve(config))
            .with_protocol_nonce_lanes()
    }

    /// Gives the lane stores `base_fee`, which ranks their eviction candidates.
    ///
    /// Runs under `protocol_fee_update_lock` and `protocol_admission_lock`
    /// before the protocol pool adopts the fee, so an admission never evicts
    /// against fee groups the pending block has replaced.
    fn sync_base_fee(&self, base_fee: u64) {
        debug_assert!(
            self.protocol_fee_update_lock.is_locked(),
            "base fee sync runs under the fee update lock"
        );
        debug_assert!(
            self.protocol_admission_lock.is_locked(),
            "base fee sync runs under the admission lock"
        );
        for store in self.lane_stores() {
            store.pool.write().set_base_fee(base_fee);
        }
    }

    /// Collects the indexed protocol-nonce validity lanes whose executable
    /// cursor a pending base-fee change can move: lanes ahead of state on any
    /// fee change, plus queued lanes flagged for a fee-drop recheck when the
    /// fee falls.
    fn fee_affected_validity_lanes(
        &self,
        pending_base_fee: u64,
        synced_base_fee: u64,
    ) -> Vec<(LaneId, Option<u64>)> {
        if pending_base_fee == synced_base_fee {
            return Vec::new();
        }
        let validity = self.validity.pool.read();
        let mut lanes: Vec<_> =
            validity.protocol_lanes_ahead_of_state().map(|lane_id| (lane_id, None)).collect();
        if pending_base_fee < synced_base_fee {
            lanes.extend(validity.lanes_awaiting_base_fee_recheck().map(|lane_id| (lane_id, None)));
        }
        lanes
    }

    /// Re-anchors the indexed protocol-nonce validity lanes whose standard run
    /// a pending base-fee change may have reshuffled, updates both lane stores'
    /// eviction base fee, and records the fee it synced.
    ///
    /// Runs under `protocol_fee_update_lock` and `protocol_admission_lock` with
    /// no lane-store lock held. Maintenance calls it after reth's update, when
    /// no account nonce moved with the fee; canonical updates fold the same
    /// lanes into their single account-nonce sync instead.
    fn reanchor_validity_lanes_for_pending_base_fee(&self) {
        debug_assert!(
            self.protocol_fee_update_lock.is_locked(),
            "base-fee lane re-anchoring runs under the fee update lock"
        );
        debug_assert!(
            self.protocol_admission_lock.is_locked(),
            "base-fee lane re-anchoring runs under the admission lock"
        );
        let synced_base_fee = self.validity_base_fee.load(Ordering::Acquire);
        let pending_base_fee = self.protocol_pool.block_info().pending_basefee;
        if pending_base_fee == synced_base_fee {
            return;
        }
        let lanes = self.fee_affected_validity_lanes(pending_base_fee, synced_base_fee);
        self.sync_base_fee(pending_base_fee);
        self.validity_base_fee.store(pending_base_fee, Ordering::Release);
        if !lanes.is_empty() {
            self.sync_validity_lanes(lanes, false);
        }
    }

    /// Configures Base transaction admission limits. Call before sharing the pool.
    #[must_use]
    pub fn with_guard_limits(self, limits: GuardLimits) -> Self {
        *self.guard.write() = MempoolGuard::new(limits);
        self
    }

    /// Configures the validity pool's capacity. Call before sharing the pool.
    #[must_use]
    pub fn with_validity_pool_limits(self, limits: ValidityPoolLimits) -> Self {
        let base_fee = self.protocol_pool.block_info().pending_basefee;
        *self.validity.pool.write() = Self::validity_pool(self.protocol_pool.config(), limits);
        {
            let _fee_guard = self.protocol_fee_update_lock.lock();
            let _admission_guard = self.protocol_admission_lock.lock();
            self.validity_code_changes.write().forget_code_changes();
            self.sync_base_fee(base_fee);
            self.validity_base_fee.store(base_fee, Ordering::Release);
        }
        self.protocol_fee_update_released.notify_waiters();
        self
    }

    /// Builds guard admission metadata carried by a validated Base transaction.
    pub fn admission_for(transaction: &T) -> Option<Admission> {
        transaction.as_base_tx()?;
        let watch_set = transaction.watch_set().cloned()?;
        let class = *transaction.limit_class()?;
        Some(Admission {
            hash: *transaction.hash(),
            sender: class.sender,
            payer: class.payer,
            payer_allowlisted: class.payer_allowlisted,
            payer_balance: class.payer_balance,
            max_cost: class.max_cost,
            fee_caps: FeeCaps {
                max_fee_per_gas: transaction.max_fee_per_gas(),
                max_priority_fee_per_gas: transaction.priority_fee_or_price(),
            },
            watch_set,
        })
    }

    /// Returns the wrapped reth pool.
    pub const fn protocol_pool(
        &self,
    ) -> &Pool<TransactionValidationTaskExecutor<BaseTransactionValidator<Client, T, Evm>>, O, S>
    {
        &self.protocol_pool
    }

    /// Returns the validator backing the wrapped reth pool.
    pub fn validator(
        &self,
    ) -> &TransactionValidationTaskExecutor<BaseTransactionValidator<Client, T, Evm>> {
        self.protocol_pool.validator()
    }

    /// Returns the number of transactions and their summed size held by the
    /// validity pool.
    pub fn validity_pool_occupancy(&self) -> (usize, usize) {
        let validity = self.validity.pool.read();
        (validity.len(), validity.size())
    }

    /// The lane store behind `store`, or `None` for the protocol pool.
    const fn lane_store(&self, store: PoolStore) -> Option<&LaneStore<T>> {
        match store {
            PoolStore::Protocol => None,
            PoolStore::Sidecar => Some(&self.sidecar),
            PoolStore::Validity => Some(&self.validity),
        }
    }

    /// Both lane stores, in lock order.
    const fn lane_stores(&self) -> [&LaneStore<T>; 2] {
        [&self.sidecar, &self.validity]
    }

    /// The lane a non-nonce-free transaction is sequenced in: its Base transaction
    /// channel, or nonce key zero for the account's protocol nonce.
    fn lane_id_of(transaction: &T) -> Option<LaneId> {
        if transaction.is_base_tx_nonce_free() {
            return None;
        }
        Some((transaction.sender(), transaction.base_tx_nonce_channel_key().unwrap_or(U256::ZERO)))
    }

    fn limit_rejection_error(hash: TxHash, rejection: LimitRejection) -> PoolError {
        GuardMetrics::admission_rejected(GuardMetrics::rejection_reason(rejection)).increment(1);
        let reason = match rejection {
            LimitRejection::PaymentLimit => "payer Base transaction payment limit reached",
            LimitRejection::PayerBalance => "payer cannot fund another Base transaction",
        };
        debug!(
            reason = GuardMetrics::rejection_reason(rejection),
            "Base transaction admission rejected"
        );
        PoolError::other(hash, reason)
    }

    /// Applies canonical state changes and evicts affected Base transactions.
    pub fn apply_state_diff(
        &self,
        diffs: &[AccountStateDiff],
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.apply_state_diff_at(diffs, None)
    }

    fn apply_state_diff_at(
        &self,
        diffs: &[AccountStateDiff],
        committed_block: Option<u64>,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        // Keep classification-generation changes atomic with protocol admission.
        let _admission_guard = self.protocol_admission_lock.lock();
        // Advance validator classification generation before dropping guard records.
        self.validator().validator().invalidate_limit_classes(diffs);
        let mut exact = Vec::new();
        let mut advances = Vec::new();
        for diff in diffs {
            diff.push_exact_keys(&mut exact);
            diff.push_nonce_advances(&mut advances);
        }
        let unaffordable = self.apply_lane_balances(
            diffs.iter().filter_map(|diff| Some((diff.address, diff.balance?))),
        );
        let (behind, lane_moves) = self.resolve_nonce_advances(&advances);
        // Move lane cursors before releasing what fell behind them, so a
        // successor that stays pending is not re-announced as promoted.
        let mut removed = Vec::new();
        let mut validity_lanes = Vec::new();
        if !lane_moves.is_empty() {
            let mut sidecar = self.sidecar.pool.write();
            let mut update = LaneUpdate::default();
            for (store, lane_id, nonce) in lane_moves {
                match store {
                    PoolStore::Sidecar => {
                        update.extend(sidecar.advance_lane_nonce(lane_id, nonce));
                        // A validity lane on the same channel follows the sidecar's run.
                        validity_lanes.push((lane_id, None));
                    }
                    PoolStore::Validity => validity_lanes.push((lane_id, Some(nonce))),
                    PoolStore::Protocol => {}
                }
            }
            self.publish_lane_update(&self.sidecar, &update);
            removed.extend(update.discarded);
        }
        // Protocol nonce advances re-anchor the validity lanes sequenced on them,
        // whether or not a guarded transaction watches that nonce.
        validity_lanes.extend(advances.iter().filter_map(|(key, nonce)| match key {
            InvalidationKey::ProtocolNonce(account) => Some(((*account, U256::ZERO), Some(*nonce))),
            _ => None,
        }));
        removed.extend(self.sync_validity_lanes_at(validity_lanes, false, committed_block));
        // An account's code changes when it gains or loses an EIP-7702
        // delegation. Delegated senders may not hold validity transactions, so a
        // sender delegated after admission (for example through an authorization
        // that was still pending then) loses them here.
        let delegated = {
            let validity = self.validity.pool.read();
            if diffs.iter().any(|diff| diff.code_changed) {
                self.validity_code_changes.write().apply_code_changes(
                    diffs.iter().filter(|diff| diff.code_changed).map(|diff| diff.address),
                );
            }
            diffs
                .iter()
                .filter(|diff| diff.code_changed)
                .flat_map(|diff| validity.sender_transaction_hashes(&diff.address))
                .collect::<Vec<_>>()
        };
        let base_fee = self.protocol_pool.block_info().pending_basefee;
        self.release_orphans_before_balance_eviction(
            diffs.iter().filter_map(|diff| Some((diff.address, diff.balance?))),
        );
        let dropped = {
            let mut guard = self.guard.write();
            let mut dropped = guard.invalidate_exact(exact);
            dropped.extend(behind.into_iter().filter(|hash| guard.release(hash)));
            for diff in diffs {
                if let Some(balance) = diff.balance {
                    dropped.extend(guard.on_balance_changed(diff.address, balance, base_fee));
                }
            }
            dropped.extend(delegated);
            dropped.extend(unaffordable);
            dropped
        };
        removed.extend(self.remove_from_stores_at(
            dropped,
            RemoveMode::Exact,
            ValidityDeparture::PendingMinedRace,
            committed_block,
        ));
        GuardMetrics::record_state_diff_invalidations(removed.len());
        if !removed.is_empty() {
            debug!(count = removed.len(), "Base transactions invalidated by state diff");
        }
        removed
    }

    /// Records `balances` in every lane store and returns the validity
    /// transactions whose sender can no longer pay for them. Callers hold
    /// `protocol_admission_lock`.
    fn apply_lane_balances(
        &self,
        balances: impl Iterator<Item = (Address, U256)> + Clone,
    ) -> Vec<TxHash> {
        for store in self.lane_stores() {
            store.pool.write().apply_balance_updates(balances.clone());
        }
        self.validity.pool.read().unaffordable_transactions(balances)
    }

    /// Clears every guarded transaction and the validity pool, attributing the
    /// flush to `cause` for metrics. Used for the two fail-safe bulk paths
    /// (reorg and feed gap).
    ///
    /// The readmission guard remembers every validity transaction the flush
    /// removes, as it does after any other removal the chain causes. An
    /// identical resubmission that carries the same sender-signed predicates is
    /// readmitted. One with unsigned predicates is refused until the sender
    /// signs them, and one without predicates is refused.
    pub fn invalidate_all_tracked_transactions(
        &self,
        cause: InvalidationCause,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        // Keep classification-generation changes atomic with protocol admission.
        let _admission_guard = self.protocol_admission_lock.lock();
        self.validator().validator().clear_limit_classes();
        if cause == InvalidationCause::FeedGap {
            self.snapshot_validity_feed_gap();
        }
        // The skipped updates may have changed balances.
        for store in self.lane_stores() {
            store.pool.write().forget_balances();
        }
        let dropped = {
            let validity = self.validity.pool.read();
            self.validity_code_changes.write().forget_code_changes();
            let mut dropped = self.guard.write().invalidate_all();
            // Flush the validity pool so pool state stays consistent after bulk invalidation.
            dropped.extend(validity.all_hashes());
            dropped
        };
        let removed = self.remove_from_stores(
            dropped,
            RemoveMode::Exact,
            ValidityDeparture::PendingMinedRace,
        );
        GuardMetrics::record_bulk_invalidations(removed.len(), cause);
        removed
    }

    /// Resolves the watchers of each nonce advance. A watcher survives only when
    /// it is a Base transaction sequenced on that nonce at or after the new
    /// value; every other watcher is returned to be invalidated, as an exact
    /// match would. Each surviving lane is returned with the store holding it
    /// and the nonce its cursor moves to. A nonce-free transaction watches the
    /// nonce manager slot recording its `replay_id`, so it never survives a
    /// write there: it means a transaction with that `replay_id` was mined.
    fn resolve_nonce_advances(
        &self,
        advances: &[(InvalidationKey, u64)],
    ) -> (Vec<TxHash>, Vec<(PoolStore, LaneId, u64)>) {
        let mut behind = Vec::new();
        let mut lane_moves = Vec::new();
        if advances.is_empty() {
            return (behind, lane_moves);
        }
        let watchers: Vec<_> = {
            let guard = self.guard.read();
            advances.iter().map(|(key, nonce)| (key, *nonce, guard.watchers(key))).collect()
        };
        let sidecar = self.sidecar.pool.read();
        let validity = self.validity.pool.read();
        for (key, nonce, hashes) in watchers {
            let mut moved: Vec<(PoolStore, LaneId)> = Vec::new();
            for hash in hashes {
                let (store, transaction) = sidecar
                    .get(&hash)
                    .map(|transaction| (Some(PoolStore::Sidecar), Some(transaction)))
                    .or_else(|| {
                        validity
                            .get(&hash)
                            .map(|transaction| (Some(PoolStore::Validity), Some(transaction)))
                    })
                    .unwrap_or_else(|| (None, self.protocol_pool.get(&hash)));
                let lane = transaction.and_then(|transaction| {
                    let tx = transaction.transaction.as_base_tx()?.tx();
                    let lane = (transaction.sender(), tx.nonce_key);
                    let sequenced_on_key = match key {
                        InvalidationKey::ProtocolNonce(account) => {
                            tx.nonce_key.is_zero() && lane.0 == *account
                        }
                        InvalidationKey::Slot { slot, .. } => {
                            NonceManagerStorage::nonce_slot(lane.0, tx.nonce_key)
                                .is_ok_and(|channel| B256::from(channel) == *slot)
                        }
                        _ => false,
                    };
                    (sequenced_on_key && tx.nonce_sequence >= nonce).then_some(lane)
                });
                match (lane, store) {
                    (Some(lane), Some(store)) => {
                        if !moved.contains(&(store, lane)) {
                            moved.push((store, lane));
                        }
                    }
                    (Some(_), None) => {}
                    (None, _) => behind.push(hash),
                }
            }
            lane_moves.extend(moved.into_iter().map(|(store, lane)| (store, lane, nonce)));
        }
        (behind, lane_moves)
    }

    /// Publishes a lane update of `store` and frees the guard capacity its
    /// discarded transactions held. Callers hold the store's pool lock so the
    /// events stay ordered with the lane change.
    fn publish_lane_update(&self, store: &LaneStore<T>, update: &LaneUpdate<T>) {
        if update.discarded.is_empty() && update.promoted.is_empty() && update.queued.is_empty() {
            return;
        }
        store.listeners.write().on_lane_update(update);
        self.release_from_guard(&update.discarded);
    }

    /// Re-anchors validity lanes after a standard store or canonical state
    /// moved. Each entry names a lane and, when known, the canonical nonce it
    /// now sits at; the executable cursor then follows the standard store's
    /// pending run from that anchor. Returns the transactions discarded for
    /// falling below a cursor.
    ///
    /// It also re-syncs every validity lane of the senders whose sidecar
    /// coinbase tip backing changed since the last call: a lane behind such a
    /// sender's sidecar run ranks by that run's bid, which the backing moves.
    ///
    /// Anchors only move forward unless `authoritative_account_nonces` is set:
    /// then the reported account nonces come from canonical state that may
    /// have moved back (a reorg, or reth's resync of drifted accounts), and a
    /// protocol-nonce lane anchors at the highest nonce reported for it, as
    /// reth does for the sender's standard transactions. Channel lanes and
    /// pre-canonical nonces always move forward only.
    ///
    /// Runs under `protocol_admission_lock`: the target is derived from the
    /// standard stores' state without holding the validity lock, so a
    /// concurrent admission anchoring the same lane could otherwise be
    /// overwritten by a stale cursor and lose its transaction.
    fn sync_validity_lanes(
        &self,
        lanes: impl IntoIterator<Item = (LaneId, Option<u64>)>,
        authoritative_account_nonces: bool,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.sync_validity_lanes_at(lanes, authoritative_account_nonces, None)
    }

    fn sync_validity_lanes_at(
        &self,
        lanes: impl IntoIterator<Item = (LaneId, Option<u64>)>,
        authoritative_account_nonces: bool,
        departure_block: Option<u64>,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        debug_assert!(
            self.protocol_admission_lock.is_locked(),
            "validity lanes are re-anchored under the admission lock"
        );
        let backing_changes = self.sidecar.pool.write().take_backing_changes();
        let rebid_lanes: Vec<_> = {
            let validity = self.validity.pool.read();
            backing_changes.iter().flat_map(|sender| validity.sender_lanes(sender)).collect()
        };
        let mut targets: HashMap<LaneId, Option<u64>> = HashMap::new();
        for (lane_id, nonce) in
            lanes.into_iter().chain(rebid_lanes.into_iter().map(|lane| (lane, None)))
        {
            let entry = targets.entry(lane_id).or_default();
            *entry = (*entry).max(nonce);
        }
        #[cfg(test)]
        self.fee_update_lanes_visited.fetch_add(targets.len(), Ordering::Relaxed);
        let mut discarded = Vec::new();
        for (lane_id, nonce) in targets {
            let (cursor, shared) = {
                let validity = self.validity.pool.read();
                let Some(cursor) = validity.lane_cursor(&lane_id) else { continue };
                (cursor, validity.is_shared_lane(&lane_id))
            };
            // Every change to a lane's standard run passes through here, so
            // this is where a shared flag is dropped once the standard store
            // holds nothing in the lane; the next admission in it re-flags.
            if shared && !self.standard_store_holds_lane(lane_id) {
                self.validity.pool.write().unmark_shared_lane(&lane_id);
            }
            let state_nonce = match nonce {
                Some(nonce) if authoritative_account_nonces && lane_id.1.is_zero() => nonce,
                Some(nonce) => nonce.max(cursor.state_nonce),
                None => cursor.state_nonce,
            };
            let target = self.validity_cursor(
                lane_id,
                state_nonce,
                self.standard_pending_end(lane_id, state_nonce),
            );
            if target == cursor {
                self.refresh_fee_drop_recheck_lane(lane_id);
                continue;
            }
            let mut validity = self.validity.pool.write();
            let update = validity.set_lane_cursor(lane_id, target);
            self.publish_lane_update(&self.validity, &update);
            if !update.discarded.is_empty() {
                let current_best = departure_block
                    .unwrap_or_else(|| self.protocol_pool.block_info().last_seen_block_number);
                self.record_validity_departures(
                    &update.discarded,
                    ValidityDeparture::PendingMinedRace,
                    current_best,
                );
            }
            drop(validity);
            discarded.extend(update.discarded);
            self.refresh_fee_drop_recheck_lane(lane_id);
        }
        discarded
    }

    /// Re-anchors validity lanes whose sidecar channel was touched by an
    /// insertion, replacement, or capacity eviction, as well as any senders
    /// whose sidecar tip backing changed.
    fn sync_sidecar_validity_lanes(
        &self,
        lane_id: Option<LaneId>,
        evicted: &[Arc<ValidPoolTransaction<T>>],
    ) {
        self.sync_validity_lanes(
            lane_id
                .into_iter()
                .chain(evicted.iter().filter_map(|evicted| Self::lane_id_of(&evicted.transaction)))
                .map(|lane_id| (lane_id, None)),
            false,
        );
    }

    /// The nonce right after the standard store's consecutive pending run that
    /// starts at `from` in `lane_id`, or `from` when no such run starts there.
    /// Validity transactions behind that run are executable; those behind a gap
    /// or a parked standard transaction are not.
    fn standard_pending_end(&self, lane_id: LaneId, from: u64) -> u64 {
        let (sender, nonce_key) = lane_id;
        if nonce_key.is_zero() {
            if self.protocol_pool.get_transaction_by_sender_and_nonce(sender, from).is_none() {
                return from;
            }
            let Some(head) =
                self.protocol_pool.get_highest_consecutive_transaction_by_sender(sender, from)
            else {
                return from;
            };
            // The run is executable only if its head is pending: a parked head
            // means a parked ancestor, a fee or balance shortfall, or a gap.
            let head_nonce = head.nonce();
            if self
                .protocol_pool
                .get_pending_transaction_by_sender_and_nonce(sender, head_nonce)
                .is_some()
            {
                head_nonce.saturating_add(1).max(from)
            } else {
                from
            }
        } else {
            let sidecar = self.sidecar.pool.read();
            if sidecar.lane_transaction(&lane_id, from).is_none() {
                return from;
            }
            sidecar.lane_pending_end(&lane_id).map_or(from, |end| end.max(from))
        }
    }

    /// Splits `hashes` by the store currently holding each, in [`PoolStore::ALL`]
    /// order. Unknown hashes are attributed to the protocol pool.
    fn partition_hashes_by_store(&self, hashes: Vec<TxHash>) -> [Vec<TxHash>; 3] {
        let sidecar = self.sidecar.pool.read();
        let validity = self.validity.pool.read();
        let mut partitioned: [Vec<TxHash>; 3] = Default::default();
        for hash in hashes {
            let store = if sidecar.contains(&hash) {
                PoolStore::Sidecar
            } else if validity.contains(&hash) {
                PoolStore::Validity
            } else {
                PoolStore::Protocol
            };
            partitioned[store.index()].push(hash);
        }
        partitioned
    }

    /// Removes `hashes` from whichever store holds each, publishes the matching
    /// listener events, frees guard capacity and re-anchors the validity lanes
    /// whose standard run changed. Returns everything removed, including
    /// validity transactions discarded by a lane re-anchor.
    fn remove_from_stores(
        &self,
        hashes: Vec<TxHash>,
        mode: RemoveMode,
        departure: ValidityDeparture,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.remove_from_stores_at(hashes, mode, departure, None)
    }

    fn remove_from_stores_at(
        &self,
        hashes: Vec<TxHash>,
        mode: RemoveMode,
        departure: ValidityDeparture,
        committed_block: Option<u64>,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        if hashes.is_empty() {
            return Vec::new();
        }
        let [protocol_hashes, sidecar_hashes, validity_hashes] =
            self.partition_hashes_by_store(hashes);
        let current_best = if validity_hashes.is_empty() {
            0
        } else {
            committed_block
                .unwrap_or_else(|| self.protocol_pool.block_info().last_seen_block_number)
        };
        let mut removed = if protocol_hashes.is_empty() {
            Vec::new()
        } else {
            match mode {
                RemoveMode::Exact => self.protocol_pool.remove_transactions(protocol_hashes),
                RemoveMode::WithDescendants => {
                    self.protocol_pool.remove_transactions_and_descendants(protocol_hashes)
                }
                RemoveMode::Mined => self.protocol_pool.prune_transactions(protocol_hashes),
            }
        };
        // A mined transaction proves its lane's canonical nonce moved past it;
        // any other removal leaves the anchor alone and only re-checks the run.
        let anchor = |transaction: &Arc<ValidPoolTransaction<T>>| {
            (mode == RemoveMode::Mined).then(|| transaction.nonce().saturating_add(1))
        };
        let mut touched_lanes: Vec<(LaneId, Option<u64>)> = removed
            .iter()
            .map(|transaction| ((transaction.sender(), U256::ZERO), anchor(transaction)))
            .collect();
        let sidecar_removed = self.remove_from_lane_store(
            &self.sidecar,
            &sidecar_hashes,
            mode,
            ValidityDeparture::None,
            current_best,
        );
        touched_lanes.extend(sidecar_removed.iter().filter_map(|transaction| {
            Self::lane_id_of(&transaction.transaction).map(|lane_id| (lane_id, anchor(transaction)))
        }));
        removed.extend(sidecar_removed);
        // `prune_transactions` names no block, and the pool's tip may not have reached the block
        // that mined them yet. The canonical update that carries them promotes them to `Mined`
        // with the real block hash.
        let validity_removed = self.remove_from_lane_store(
            &self.validity,
            &validity_hashes,
            mode,
            departure,
            current_best,
        );
        if mode == RemoveMode::Mined {
            // A mined validity transaction advanced its own lane's anchor; the
            // cursor must now also follow whatever standard run begins there.
            touched_lanes.extend(validity_removed.iter().filter_map(|transaction| {
                Self::lane_id_of(&transaction.transaction)
                    .map(|lane_id| (lane_id, anchor(transaction)))
            }));
        }
        removed.extend(validity_removed);
        self.release_from_guard(&removed);
        removed.extend(self.sync_validity_lanes_at(touched_lanes, false, committed_block));
        removed
    }

    /// Removes `hashes` from one lane store and publishes the listener events
    /// for what changed. Lane-cursor discards are included in the result.
    fn remove_from_lane_store(
        &self,
        store: &LaneStore<T>,
        hashes: &[TxHash],
        mode: RemoveMode,
        departure: ValidityDeparture,
        current_best: u64,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        if hashes.is_empty() {
            return Vec::new();
        }
        let mut pool = store.pool.write();
        match mode {
            RemoveMode::Exact => {
                let removed = pool.remove_transactions(hashes);
                if !removed.is_empty() {
                    store.listeners.write().on_discarded(&removed);
                    self.record_validity_departures(&removed, departure, current_best);
                }
                removed
            }
            RemoveMode::WithDescendants => {
                let removed = pool.remove_transactions_and_descendants(hashes);
                if !removed.is_empty() {
                    store.listeners.write().on_discarded(&removed);
                    self.record_validity_departures(&removed, departure, current_best);
                }
                removed
            }
            RemoveMode::Mined => {
                let mut pruned = pool.prune_mined(hashes);
                store.listeners.write().on_lane_update(&pruned.lanes);
                self.record_validity_departures(&pruned.removed, departure, current_best);
                self.record_validity_departures(&pruned.lanes.discarded, departure, current_best);
                pruned.removed.append(&mut pruned.lanes.discarded);
                pruned.removed
            }
        }
    }

    fn validity_horizon_at(
        block_bound: Option<u64>,
        deadline_ms: Option<u64>,
        now_ms: u64,
        current_block: u64,
    ) -> u64 {
        let timestamp_horizon = deadline_ms.map(|deadline| {
            let remaining_ms = deadline.saturating_sub(now_ms);
            let remaining_blocks = remaining_ms.div_ceil(MIN_BLOCK_INTERVAL_MILLIS);
            current_block.saturating_add(remaining_blocks)
        });
        match (block_bound, timestamp_horizon) {
            (Some(block), Some(timestamp)) => block.min(timestamp),
            (Some(block), None) => block,
            (None, Some(timestamp)) => timestamp,
            (None, None) => current_block.saturating_add(DEFAULT_VALIDITY_HORIZON_BLOCKS),
        }
    }

    /// Returns whether a previously remembered validity hash carries a valid
    /// sender authorization for its current predicates.
    ///
    /// A remembered hash may return to the validity store only when the sender
    /// re-authorized the attached predicates; this closes the unsigned
    /// resubmission path regardless of the node's ingress signature policy.
    fn has_verified_validity_signature(transaction: &T, hash: TxHash) -> bool {
        let Some(signature) = transaction.validity_signature() else {
            return false;
        };
        let predicates: Vec<_> = transaction.validity_conditions().submitted().cloned().collect();
        ValidityAuthorization::verify_signature(
            transaction.sender(),
            alloy_consensus::Transaction::chain_id(transaction),
            hash,
            &predicates,
            &signature,
        )
        .is_ok()
    }

    /// Returns whether `validated` is a remembered validity hash whose sender
    /// signature covers its current predicates.
    ///
    /// Validity admissions call this before they take `protocol_fee_update_lock`
    /// and `protocol_admission_lock`: it hashes the predicates and recovers the
    /// signer, and neither fee maintenance nor other admissions may wait on that
    /// work. Hashes the guard does not remember skip the recovery. A hash first
    /// remembered after this check is refused under the admission lock, and its
    /// retry is verified here.
    fn verified_validity_resubmission(&self, validated: &TransactionValidationOutcome<T>) -> bool {
        self.validity_readmission_non_empty.load(Ordering::Acquire)
            && validated.as_valid_transaction().is_some_and(|transaction| {
                let hash = *transaction.transaction().hash();
                // Bind the lookup so the guard's read lock is released before
                // the signer is recovered.
                let remembered = self.validity_readmission.read().contains(&hash);
                remembered && Self::has_verified_validity_signature(transaction.transaction(), hash)
            })
    }

    fn validity_horizon(
        &self,
        transaction: &Arc<ValidPoolTransaction<T>>,
        current_block: u64,
    ) -> u64 {
        let block_bound = transaction.transaction.validity_conditions().block().expiry_bound();
        let deadline_ms =
            transaction.transaction.as_base_tx().and_then(|signed| signed.tx().last_valid_ms());
        Self::validity_horizon_at(
            block_bound,
            deadline_ms,
            self.validator().validator().block_timestamp_ms(),
            current_block,
        )
    }

    /// Records validity departures in the guard while the caller holds the
    /// validity pool lock, so admission cannot observe a gap.
    ///
    /// A [`ValidityDeparture::Local`] departure only updates hashes the guard
    /// already remembers, so it skips the guard while nothing is remembered.
    fn record_validity_departures(
        &self,
        transactions: &[Arc<ValidPoolTransaction<T>>],
        departure: ValidityDeparture,
        current_best: u64,
    ) {
        if transactions.is_empty() || departure == ValidityDeparture::None {
            return;
        }
        let local = departure == ValidityDeparture::Local;
        if local && !self.validity_readmission_non_empty.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.validity_readmission.write();
        for transaction in transactions {
            let hash = *transaction.hash();
            if local && !guard.contains(&hash) {
                continue;
            }
            let horizon = self.validity_horizon(transaction, current_best);
            if local {
                guard.extend_horizon(hash, horizon);
            } else {
                guard.insert_pending_mined_race(hash, horizon, current_best);
            }
        }
        self.validity_readmission_non_empty.store(!guard.is_empty(), Ordering::Release);
    }

    /// Snapshots live validity transactions and pending race entries into the
    /// isolated unverified-jump tier on a deep jump.
    fn snapshot_validity_jump(&self, jump_tip: BlockNumHash) {
        let validity = self.validity.pool.read();
        if validity.is_empty() && !self.validity_readmission_non_empty.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.validity_readmission.write();
        guard.snapshot_unverified_jump(
            jump_tip,
            validity.all_transactions_iter().map(|transaction| {
                (*transaction.hash(), self.validity_horizon(transaction, jump_tip.number))
            }),
        );
        guard.reset_headers_to_tip(Some(jump_tip));
        self.validity_readmission_non_empty.store(!guard.is_empty(), Ordering::Release);
    }

    /// Fails closed after a canonical-state feed gap: live validity transactions
    /// and unsettled guard entries are remembered as abandoned rather than
    /// anchored to the pre-gap tip.
    ///
    /// The pool cannot tell which of them the skipped blocks mined, so their
    /// hashes stay remembered until they are seen mined or the tier's cap
    /// evicts them, not only until a horizon finalizes.
    fn snapshot_validity_feed_gap(&self) {
        let current_block = self.protocol_pool.block_info().last_seen_block_number;
        let validity = self.validity.pool.read();
        if validity.is_empty() && !self.validity_readmission_non_empty.load(Ordering::Acquire) {
            return;
        }
        let live: Vec<_> = validity
            .all_transactions_iter()
            .map(|transaction| {
                (*transaction.hash(), self.validity_horizon(transaction, current_block))
            })
            .collect();
        drop(validity);
        let mut guard = self.validity_readmission.write();
        guard.abandon_unsettled(live.into_iter());
        self.validity_readmission_non_empty.store(!guard.is_empty(), Ordering::Release);
    }

    fn release_from_guard(&self, removed: &[Arc<ValidPoolTransaction<T>>]) {
        if removed.is_empty() {
            return;
        }
        let mut guard = self.guard.write();
        for transaction in removed {
            guard.release(transaction.hash());
        }
    }

    /// Invalidates guarded transactions whose effective expiry has passed at
    /// `now`, the committed block's exact millisecond time.
    ///
    /// Driven from `on_canonical_state_change`, so a transaction is evicted at
    /// the first canonical block past its deadline and never before it. The
    /// builder's manifest precheck applies the same deadline to the block being
    /// built, so a transaction that expires between canonical blocks is not
    /// attempted. Eviction frees the `PayerBook` reservations and count-cap
    /// slots held by expired transactions.
    fn expire_due(&self, now: UnixMillis) {
        // Do not expire a protocol reservation between guard and reth insertion.
        let _admission_guard = self.protocol_admission_lock.lock();
        let (dropped, deadline_count) = self.guard.write().invalidate_expired(now);
        GuardMetrics::expiry_buckets_fired().increment(deadline_count as u64);
        let removed = self.remove_from_stores(dropped, RemoveMode::Exact, ValidityDeparture::Local);
        GuardMetrics::record_expiry_invalidations(removed.len());
        if !removed.is_empty() {
            debug!(count = removed.len(), "Base transactions invalidated by expiry");
        }
    }

    /// Returns the block-expiry bound for a validated transaction's validity
    /// predicates, or `None` when they impose no finite block bound.
    fn validity_block_expiry_bound(validated: &TransactionValidationOutcome<T>) -> Option<u64> {
        let transaction = validated.as_valid_transaction()?;
        transaction.transaction().validity_conditions().block().expiry_bound()
    }

    /// Rechecks a Base transaction against the pool's block gas limit, which can
    /// move after validation, as reth's protocol pool does for every transaction at
    /// insert. Execution reserves `gas_limit + payer_auth` against the block, and an
    /// unpriceable payer authentication never fits.
    fn ensure_base_tx_fits_block_gas_limit(
        &self,
        hash: TxHash,
        validated: &TransactionValidationOutcome<T>,
    ) -> PoolResult<()> {
        let Some(transaction) = validated.as_valid_transaction().map(|valid| valid.transaction())
        else {
            return Ok(());
        };
        let Some(signed) = transaction.as_base_tx() else {
            return Ok(());
        };
        let reserved_gas = FeeCheck::max_chargeable_gas(
            transaction.gas_limit(),
            IntrinsicGas::payer_auth_cost_of(signed),
        );
        let block_gas_limit = self.protocol_pool.block_info().block_gas_limit;
        if reserved_gas > block_gas_limit {
            return Err(PoolError::new(
                hash,
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::ExceedsGasLimit(
                    reserved_gas,
                    block_gas_limit,
                )),
            ));
        }
        Ok(())
    }

    /// Records a transaction's last valid block in the block-expiry index,
    /// dropping any replaced transaction's stale entry in the same pass so a
    /// fee-bump replacement does not orphan the old hash until its expiry block.
    /// Drops the block-expiry entries of transactions that left the pool by
    /// another path (eviction), so the index stays bounded by the live pool.
    /// Takes the index lock only when there is something to drop; call it with
    /// no store lock held.
    fn remove_block_expiry(&self, removed: &[Arc<ValidPoolTransaction<T>>]) {
        if removed.is_empty() {
            return;
        }
        let mut block_expiry = self.block_expiry.write();
        for transaction in removed {
            block_expiry.remove(transaction.hash());
        }
    }

    fn register_block_expiry(
        &self,
        hash: TxHash,
        last_valid_block: Option<u64>,
        replaced: Option<TxHash>,
    ) {
        if last_valid_block.is_none() && replaced.is_none() {
            return;
        }
        let mut block_expiry = self.block_expiry.write();
        if let Some(replaced) = replaced {
            block_expiry.remove(&replaced);
        }
        if let Some(last_valid_block) = last_valid_block {
            block_expiry.insert(hash, last_valid_block);
        }
    }

    /// Evicts validity-predicate transactions whose last valid block is at or
    /// before the newly committed `committed_block`, since the next block cannot include them.
    ///
    /// Entries removed through inclusion or replacement remain indexed until
    /// their deadline, bounding index growth to the furthest accepted block bound.
    fn expire_by_block(&self, committed_block: u64) {
        let _admission_guard = self.protocol_admission_lock.lock();
        let expired = self.block_expiry.write().drain_expired(committed_block);
        // `remove_from_stores` also frees any guard slot directly rather than
        // deferring to the reconciliation sweep: a Base transaction may
        // carry block_number validity predicates, so an evicted tx can also
        // hold guard capacity.
        let removed = self.remove_from_stores(expired, RemoveMode::Exact, ValidityDeparture::Local);
        if !removed.is_empty() {
            GuardMetrics::record_block_expiry_invalidations(removed.len());
            debug!(
                count = removed.len(),
                block = committed_block,
                "validity transactions invalidated by block expiry"
            );
        }
    }

    /// Releases guard records whose transaction left every store through a path
    /// the guard did not observe. Checks at most [`GUARD_RECONCILE_BATCH`]
    /// records per call, cycling through a snapshot of the guard, so every
    /// record is checked once per pass.
    fn reconcile_guard(&self) {
        let mut batch = {
            let mut backlog = self.reconcile_backlog.lock();
            if backlog.is_empty() {
                *backlog = self.guard.read().tracked_hashes();
            }
            let keep = backlog.len().saturating_sub(GUARD_RECONCILE_BATCH);
            backlog.split_off(keep)
        };
        // The snapshot can be several blocks old; skip hashes the guard has
        // since released through another path.
        let guard = self.guard.read();
        batch.retain(|hash| guard.contains(hash));
        drop(guard);
        if batch.is_empty() {
            return;
        }
        let stale = self.untracked_in_every_store(batch);
        if stale.is_empty() {
            return;
        }

        // Recheck only stale candidates under admission serialization. The
        // initial scan stays outside this critical section.
        let _admission_guard = self.protocol_admission_lock.lock();
        self.release_orphans(stale);
    }

    /// Releases the guard records among `candidates` whose transaction no store
    /// holds. Runs under `protocol_admission_lock`, so a reserved-before-insert
    /// transaction cannot be mistaken for an orphan.
    fn release_orphans(&self, candidates: Vec<TxHash>) {
        debug_assert!(
            self.protocol_admission_lock.is_locked(),
            "orphan release must run under the admission lock"
        );
        let stale = self.untracked_in_every_store(candidates);
        if stale.is_empty() {
            return;
        }
        let mut guard = self.guard.write();
        let released = stale.iter().filter(|hash| guard.release(hash)).count();
        drop(guard);
        GuardMetrics::record_reconcile_releases(released);
    }

    /// Releases the orphaned records of `admission`'s payer when its limits
    /// would otherwise reject `admission`. reth evicts over capacity without
    /// reporting the evicted transactions, and the rolling
    /// [`Self::reconcile_guard`] sweep can take many blocks to reach their
    /// records, so a payer at its limit is checked on demand. Runs under
    /// `protocol_admission_lock` with no store lock held.
    ///
    /// A payer is checked at most once per canonical update, so one that stays
    /// at its limit is rejected without store lookups on every retry; see
    /// [`MempoolGuard::payer_records_blocking`]. A reservation orphaned after
    /// that check is released by the first admission the payer's limits would
    /// reject after the next canonical update, unless the sweep reaches it
    /// first.
    fn release_payer_orphans(&self, admission: &Admission) {
        let blocking = self.guard.read().payer_records_blocking(admission);
        if blocking.is_empty() {
            return;
        }
        self.release_orphans(blocking);
        self.guard.write().mark_payer_checked(admission.payer);
    }

    /// Releases the orphaned records of every balance-bounded payer whose new
    /// balance in `balances` no longer covers its reservations, before
    /// [`MempoolGuard::on_balance_changed`] evicts for it. An orphan still
    /// counts toward the payer's reserved sum, so without this a pooled
    /// transaction could be evicted to cover one no store holds. Payers whose
    /// new balance covers their reservations cost one book lookup. Runs under
    /// `protocol_admission_lock` with no store lock held.
    fn release_orphans_before_balance_eviction(
        &self,
        balances: impl IntoIterator<Item = (Address, U256)>,
    ) {
        let exceeding: Vec<TxHash> = {
            let guard = self.guard.read();
            balances
                .into_iter()
                .flat_map(|(payer, balance)| guard.payer_records_exceeding(payer, balance))
                .collect()
        };
        if !exceeding.is_empty() {
            self.release_orphans(exceeding);
        }
    }

    /// Filters `hashes` down to those no store holds.
    fn untracked_in_every_store(&self, hashes: Vec<TxHash>) -> Vec<TxHash> {
        let sidecar = self.sidecar.pool.read();
        let validity = self.validity.pool.read();
        hashes
            .into_iter()
            .filter(|hash| {
                self.protocol_pool.get(hash).is_none()
                    && !sidecar.contains(hash)
                    && !validity.contains(hash)
            })
            .collect()
    }

    fn protocol_replacement_hash(&self, sender: Address, nonce: u64) -> Option<TxHash> {
        self.protocol_pool
            .get_transaction_by_sender_and_nonce(sender, nonce)
            .map(|existing| *existing.hash())
    }

    /// Finds the transaction another store holds in `transaction`'s slot, so a
    /// newcomer bound for `target` replaces it under the usual fee-bump rule
    /// instead of coexisting with it. The protocol pool and validity pool share
    /// protocol-nonce slots; the sidecar and validity pool share channel slots
    /// and nonce-free replay ids.
    fn cross_store_replacement(
        &self,
        target: PoolStore,
        transaction: &T,
    ) -> PoolResult<Option<CrossStoreReplacement<T>>> {
        let sender = transaction.sender();
        let nonce = transaction.nonce();
        let hash = *transaction.hash();
        let found = match target {
            PoolStore::Protocol | PoolStore::Sidecar => {
                let validity = self.validity.pool.read();
                if self.validity_readmission_non_empty.load(Ordering::Acquire)
                    && self.validity_readmission.read().contains(&hash)
                {
                    // A remembered hash the validity pool still holds is a
                    // duplicate submission, not a resubmission.
                    if validity.contains(&hash) {
                        return Err(PoolError::new(hash, PoolErrorKind::AlreadyImported));
                    }
                    return Err(PoolError::other(
                        hash,
                        "validity transaction resubmission refused",
                    ));
                }
                if target == PoolStore::Protocol {
                    validity.lane_transaction(&(sender, U256::ZERO), nonce)
                } else {
                    Self::lane_slot(&validity, transaction)
                }
                .map(|existing| (PoolStore::Validity, existing))
            }
            PoolStore::Validity => {
                if transaction.is_base_tx_sidecar_transaction() {
                    Self::lane_slot(&self.sidecar.pool.read(), transaction)
                        .map(|existing| (PoolStore::Sidecar, existing))
                } else {
                    self.protocol_pool
                        .get_transaction_by_sender_and_nonce(sender, nonce)
                        .map(|existing| (PoolStore::Protocol, existing))
                }
            }
        };
        let Some((store, existing)) = found else {
            return Ok(None);
        };
        if *existing.hash() == hash {
            return Err(PoolError::new(hash, PoolErrorKind::AlreadyImported));
        }
        let price_bumps = self.protocol_pool.config().price_bumps;
        if existing.transaction.is_replacement_underpriced(transaction, &price_bumps) {
            return Err(PoolError::new(hash, PoolErrorKind::ReplacementUnderpriced));
        }
        Ok(Some(CrossStoreReplacement { store, transaction: existing }))
    }

    /// The transaction `pool` holds in `transaction`'s slot: the same replay id
    /// for a nonce-free transaction, otherwise the same channel and nonce.
    fn lane_slot(pool: &TwoDNoncePool<T>, transaction: &T) -> Option<Arc<ValidPoolTransaction<T>>> {
        if let Some(replay_id) = transaction.base_tx_replay_id() {
            return pool.nonce_free_transaction(&replay_id);
        }
        let nonce_key = transaction.base_tx_nonce_channel_key()?;
        pool.lane_transaction(&(transaction.sender(), nonce_key), transaction.nonce())
    }

    /// Removes the transaction `replaced_by` superseded from the store that
    /// held it. Lane stores announce the replacement; the protocol pool
    /// announces a discard and parks the replaced transaction's descendants
    /// behind the newcomer.
    fn remove_cross_store_replaced(&self, cross: CrossStoreReplacement<T>, replaced_by: TxHash) {
        let hash = *cross.transaction.hash();
        match self.lane_store(cross.store) {
            None => {
                self.protocol_pool.remove_transactions(vec![hash]);
            }
            Some(store) => {
                let mut pool = store.pool.write();
                let removed = pool.remove_transactions(&[hash]);
                store.listeners.write().on_replaced(&removed, replaced_by);
                if cross.store == PoolStore::Validity {
                    let current_best = self.protocol_pool.block_info().last_seen_block_number;
                    self.record_validity_departures(
                        &removed,
                        ValidityDeparture::Local,
                        current_best,
                    );
                }
            }
        }
        self.guard.write().release(&hash);
        ValidityPoolMetrics::record_cross_store_replacement(cross.store != PoolStore::Validity);
    }

    fn stale_classification_error(hash: TxHash) -> PoolError {
        PoolError::other(
            hash,
            "Base transaction admission classification changed during validation",
        )
    }

    fn ensure_protocol_classification_current(
        &self,
        hash: TxHash,
        validated: &TransactionValidationOutcome<T>,
    ) -> PoolResult<()> {
        let current = validated.as_valid_transaction().is_none_or(|transaction| {
            transaction.transaction().limit_class().is_none_or(|class| {
                class.classification_generation
                    == self.validator().validator().limit_class_generation()
            })
        });
        if current { Ok(()) } else { Err(Self::stale_classification_error(hash)) }
    }

    fn pre_admit_protocol_transaction(
        &self,
        hash: TxHash,
        replaced: Option<TxHash>,
        validated: &TransactionValidationOutcome<T>,
    ) -> PoolResult<bool> {
        if self.guard.read().contains(&hash) {
            return Ok(false);
        }
        let Some(admission) = validated
            .as_valid_transaction()
            .and_then(|transaction| Self::admission_for(transaction.transaction()))
        else {
            return Ok(false);
        };
        self.release_payer_orphans(&admission);
        let mut guard = self.guard.write();
        if let Some(replaced) = replaced.filter(|replaced| guard.contains(replaced)) {
            // Rejecting here, before reth swaps the transactions, keeps the
            // replaced transaction pooled.
            guard
                .check_replacement(&replaced, &admission)
                .map_err(|rejection| Self::limit_rejection_error(hash, rejection))?;
            return Ok(false);
        }
        if let Err(rejection) = guard.try_admit(admission) {
            return Err(Self::limit_rejection_error(hash, rejection));
        }
        Ok(true)
    }

    /// Validates protocol-bound transactions together and admits them in order.
    ///
    /// Protocol validation reads canonical state, never pool contents. Every
    /// transaction is validated against one snapshot taken when the batch job
    /// starts and admitted in order only after the whole batch is validated, so
    /// outcomes match per-transaction adds unless the canonical head or the pool
    /// changes concurrently in that window.
    pub async fn add_protocol_batch(
        &self,
        transactions: Vec<(TransactionOrigin, T)>,
    ) -> Vec<PoolResult<AddedTransactionOutcome>> {
        let keys: Vec<_> = transactions
            .iter()
            .map(|(origin, tx)| (*origin, *tx.hash(), tx.sender(), tx.nonce()))
            .collect();
        let validated = self.validator().validate_transactions(transactions).await;
        keys.into_iter()
            .zip(validated)
            .map(|((origin, hash, sender, nonce), validated)| {
                self.add_validated_protocol_transaction(origin, hash, sender, nonce, validated)
            })
            .collect()
    }

    fn add_validated_protocol_transaction(
        &self,
        origin: TransactionOrigin,
        hash: TxHash,
        sender: Address,
        nonce: u64,
        validated: TransactionValidationOutcome<T>,
    ) -> PoolResult<AddedTransactionOutcome> {
        self.admit_protocol_transaction(hash, sender, nonce, validated, |validated| {
            let mut outcomes =
                self.protocol_pool.inner().add_transactions(origin, std::iter::once(validated));
            outcomes
                .pop()
                .unwrap_or_else(|| Err(PoolError::other(hash, "inner pool returned no outcome")))
        })
    }

    /// Admits a validated protocol-nonce transaction into the reth pool through
    /// `insert`, under the admission lock. Reserves guard capacity first,
    /// replaces a same-nonce transaction the validity pool holds, and
    /// re-anchors the sender's validity lane to the pending run the newcomer
    /// extends or, as a replacement, cuts short.
    fn admit_protocol_transaction<R>(
        &self,
        hash: TxHash,
        sender: Address,
        nonce: u64,
        validated: TransactionValidationOutcome<T>,
        insert: impl FnOnce(TransactionValidationOutcome<T>) -> PoolResult<R>,
    ) -> PoolResult<R> {
        let _admission_guard = self.protocol_admission_lock.lock();
        // Reject stale validation before reth can replace the currently pooled transaction.
        self.ensure_protocol_classification_current(hash, &validated)?;
        self.ensure_base_tx_fits_block_gas_limit(hash, &validated)?;
        let cross = match validated.as_valid_transaction() {
            Some(transaction) => {
                self.cross_store_replacement(PoolStore::Protocol, transaction.transaction())?
            }
            None => None,
        };
        let protocol_replaced = self.protocol_replacement_hash(sender, nonce);
        let replaced =
            protocol_replaced.or_else(|| cross.as_ref().map(|cross| *cross.transaction.hash()));
        // Reserve guard capacity before reth publishes insertion events. A
        // tracked replacement bypasses this check and is reaccounted after the
        // protocol pool atomically accepts the fee bump.
        let pre_admitted = self.pre_admit_protocol_transaction(hash, replaced, &validated)?;
        // Capture the block-expiry bounds before `validated` is consumed below.
        let block_expiry_bound = Self::validity_block_expiry_bound(&validated);
        let result = match insert(validated) {
            Ok(result) => result,
            Err(error) => {
                if pre_admitted {
                    self.guard.write().release(&hash);
                }
                if let Some(replaced) = protocol_replaced
                    && self.protocol_pool.get(&replaced).is_none()
                {
                    self.guard.write().release(&replaced);
                    self.sync_validity_lanes([((sender, U256::ZERO), None)], false);
                }
                return Err(error);
            }
        };
        if let Err(error) = self.gate_protocol_admission(hash, replaced, pre_admitted) {
            self.sync_validity_lanes([((sender, U256::ZERO), None)], false);
            return Err(error);
        }
        if let Some(cross) = cross {
            self.remove_cross_store_replaced(cross, hash);
        }
        self.register_block_expiry(hash, block_expiry_bound, replaced);
        self.share_validity_lane((sender, U256::ZERO));
        self.sync_validity_lanes([((sender, U256::ZERO), None)], false);
        Ok(result)
    }

    fn gate_protocol_admission(
        &self,
        hash: TxHash,
        replaced: Option<TxHash>,
        pre_admitted: bool,
    ) -> PoolResult<()> {
        let Some(transaction) = self.protocol_pool.get(&hash) else {
            let mut guard = self.guard.write();
            if pre_admitted {
                guard.release(&hash);
            } else if let Some(replaced) = replaced {
                guard.release(&replaced);
            }
            return Ok(());
        };
        let mut guard = self.guard.write();
        let replaced_was_tracked = replaced.is_some_and(|hash| guard.release(&hash));
        let Some(admission) = Self::admission_for(&transaction.transaction) else {
            debug_assert!(!pre_admitted, "non-Base transaction was pre-admitted");
            if pre_admitted {
                guard.release(&hash);
            }
            return Ok(());
        };
        let current = transaction.transaction.limit_class().is_some_and(|class| {
            class.classification_generation == self.validator().validator().limit_class_generation()
        });
        if !current {
            // All generation updates take `protocol_admission_lock`, which is
            // held from the pre-insertion freshness check through this gate.
            // Keep this conservative backstop for future callers that violate
            // that lock discipline rather than admitting stale bookkeeping.
            debug_assert!(current, "classification changed under protocol admission lock");
            if pre_admitted {
                guard.release(&hash);
            }
            drop(guard);
            self.protocol_pool.remove_transactions(vec![hash]);
            return Err(Self::stale_classification_error(hash));
        }
        if replaced_was_tracked {
            guard.insert_forced(admission);
            return Ok(());
        }
        if pre_admitted && !guard.contains(&hash) {
            // A reservation that vanished despite admission serialization was
            // explicitly invalidated or removed. Never recreate it from the
            // now-stale validation snapshot.
            drop(guard);
            self.protocol_pool.remove_transactions(vec![hash]);
            return Err(Self::stale_classification_error(hash));
        }
        if let Err(rejection) = guard.try_admit(admission) {
            drop(guard);
            self.protocol_pool.remove_transactions(vec![hash]);
            return Err(Self::limit_rejection_error(hash, rejection));
        }
        Ok(())
    }

    /// Acquires the fee-update lock without parking a tokio worker while
    /// maintenance holds it for reth's fee update and lane re-anchoring.
    async fn lock_protocol_fee_update(&self) -> MutexGuard<'_, ()> {
        loop {
            let released = self.protocol_fee_update_released.notified();
            tokio::pin!(released);
            let _ = released.as_mut().enable();
            if let Some(guard) = self.protocol_fee_update_lock.try_lock() {
                return guard;
            }
            released.as_mut().await;
        }
    }

    async fn add_lane_transaction(
        &self,
        store: PoolStore,
        origin: TransactionOrigin,
        transaction: T,
    ) -> PoolResult<AddedTransactionOutcome>
    where
        Client: StateProviderFactory,
    {
        let Some(snapshot) = self.validation_snapshot(store) else {
            return Err(PoolError::other(
                *transaction.hash(),
                "protocol-nonce transaction routed to a lane store",
            ));
        };
        let validated = self.validator().validate_transaction(origin, transaction).await;
        if store != PoolStore::Validity {
            return self.add_validated_lane_transaction_guarded(
                store, validated, origin, snapshot, false, None,
            );
        }
        let validity_signature_verified = self.verified_validity_resubmission(&validated);
        let fee_guard = self.lock_protocol_fee_update().await;
        let result = self.add_validated_lane_transaction_guarded(
            store,
            validated,
            origin,
            snapshot,
            validity_signature_verified,
            Some(fee_guard),
        );
        self.protocol_fee_update_released.notify_waiters();
        // Only a node with a dormancy tip ever queues, so others never start the worker.
        if result.is_ok()
            && self.validity.pool.read().classification_tip().is_some()
            && let Some(classifier) = self.dormancy_classifier()
        {
            classifier.queued();
        }
        result
    }

    /// Where a lane transaction entering `store` anchors its lane. Sidecar
    /// lanes sit at the validated channel nonce. Validity lanes additionally
    /// place their executable cursor behind the standard store's pending run,
    /// cut short at a same-slot transaction this insertion replaces.
    fn insert_cursor(
        &self,
        store: PoolStore,
        transaction: &T,
        state_nonce: u64,
        cross: Option<&CrossStoreReplacement<T>>,
    ) -> LaneCursor {
        if store != PoolStore::Validity {
            return LaneCursor::at(state_nonce);
        }
        let Some(lane_id) = Self::lane_id_of(transaction) else {
            return LaneCursor::at(state_nonce);
        };
        let mut next_nonce = self.standard_pending_end(lane_id, state_nonce);
        if let Some(cross) = cross {
            next_nonce = next_nonce.min(cross.transaction.nonce());
        }
        self.validity_cursor(lane_id, state_nonce, next_nonce.max(state_nonce))
    }

    /// A validity lane's cursor at `state_nonce` behind the standard store's
    /// run up to `next_nonce`, carrying that run's [`Bid`] so eviction ranks
    /// the lane by what blocks it.
    fn validity_cursor(&self, lane_id: LaneId, state_nonce: u64, next_nonce: u64) -> LaneCursor {
        let run = state_nonce..next_nonce;
        let run_bid = if run.is_empty() {
            None
        } else if lane_id.1.is_zero() {
            Bid::of_run(
                self.protocol_pool
                    .get_transactions_by_sender(lane_id.0)
                    .iter()
                    .filter(|transaction| run.contains(&transaction.nonce())),
            )
        } else {
            self.sidecar.pool.read().lane_run_bid(&lane_id, run)
        };
        LaneCursor { state_nonce, next_nonce, run_bid }
    }

    /// Computes the cross-store replacement and cursor for a validity
    /// admission against the fee snapshot its caller already serialized.
    ///
    /// Runs under `protocol_fee_update_lock` and `protocol_admission_lock`.
    fn validity_admission_snapshot(
        &self,
        transaction: &ValidPoolTransaction<T>,
        state_nonce: u64,
    ) -> PoolResult<(Option<CrossStoreReplacement<T>>, LaneCursor)> {
        debug_assert!(
            self.protocol_fee_update_lock.is_locked(),
            "validity admission snapshots run under the fee update lock"
        );
        debug_assert!(
            self.protocol_admission_lock.is_locked(),
            "validity admission snapshots run under the admission lock"
        );
        let cross = self.cross_store_replacement(PoolStore::Validity, &transaction.transaction)?;
        let cursor = self.insert_cursor(
            PoolStore::Validity,
            &transaction.transaction,
            state_nonce,
            cross.as_ref(),
        );
        Ok((cross, cursor))
    }

    /// Undoes a lane insertion that a post-insert check rejected: the
    /// transaction it replaced within the same store takes its slot back, and
    /// listeners see the newcomer discarded and the lane re-announced. A
    /// replacement across stores can cut the validity lane short at the
    /// incumbent, which stays pooled in its own store, so `restore` moves the
    /// lane back to its pre-insert cursor when that cursor is ahead of the
    /// insertion anchor, and listeners see only the net lane change.
    fn roll_back_lane_insert(
        pool: &mut TwoDNoncePool<T>,
        listeners: &mut SidecarListeners<T>,
        guard: &mut MempoolGuard,
        outcome: &InsertOutcome<T>,
        cursor: LaneCursor,
        restore: Option<(LaneId, LaneCursor)>,
    ) {
        let removed = pool.roll_back_insert(outcome, cursor);
        if outcome.replaced.is_none()
            && let Some((lane_id, restore)) = restore
        {
            // Restore the cursor the lane actually had before the insert, then
            // publish only the net pre-insert to final transition. A move the
            // anchor made and the restore reversed cancels out.
            let update = pool.set_lane_cursor(lane_id, restore);
            for transaction in &update.discarded {
                guard.release(transaction.hash());
            }
            listeners.on_discarded(removed.as_slice());
            listeners.on_discarded(&update.discarded);
            listeners.on_lane_moved(&Self::net_lane_update(&outcome.anchor, &update));
            return;
        }
        listeners.on_discarded(removed.as_slice());
        listeners.on_lane_moved(&outcome.anchor);
    }

    /// Captures the store epochs needed to order a lane validation against
    /// concurrent state changes.
    fn validation_snapshot(&self, store: PoolStore) -> Option<ValidationSnapshot> {
        let balance_epoch = self.lane_store(store)?.pool.read().balance_epoch();
        let code_epoch =
            (store == PoolStore::Validity).then(|| self.validity_code_changes.read().epoch());
        Some(ValidationSnapshot { balance_epoch, code_epoch })
    }

    /// Composes the lane moves from the insertion anchor and the cursor
    /// restore into the net change listeners should see. Opposite moves of the
    /// same transaction cancel; discarded transactions are published separately
    /// and never appear as moves.
    fn net_lane_update(anchor: &LaneUpdate<T>, restore: &LaneUpdate<T>) -> LaneUpdate<T> {
        let discarded: B256Set = restore.discarded.iter().map(|tx| *tx.hash()).collect();
        let anchor_queued: B256Set = anchor.queued.iter().map(|tx| *tx.hash()).collect();
        let anchor_promoted: B256Set = anchor.promoted.iter().map(|tx| *tx.hash()).collect();
        let restore_queued: B256Set = restore.queued.iter().map(|tx| *tx.hash()).collect();
        let restore_promoted: B256Set = restore.promoted.iter().map(|tx| *tx.hash()).collect();
        let mut net = LaneUpdate::default();
        let mut seen = B256Set::default();
        for transaction in anchor.queued.iter().chain(restore.queued.iter()) {
            let hash = *transaction.hash();
            if !anchor_promoted.contains(&hash)
                && !restore_promoted.contains(&hash)
                && !discarded.contains(&hash)
                && seen.insert(hash)
            {
                net.queued.push(Arc::clone(transaction));
            }
        }
        for transaction in anchor.promoted.iter().chain(restore.promoted.iter()) {
            let hash = *transaction.hash();
            if !anchor_queued.contains(&hash)
                && !restore_queued.contains(&hash)
                && !discarded.contains(&hash)
                && seen.insert(hash)
            {
                net.promoted.push(Arc::clone(transaction));
            }
        }
        net
    }

    /// Inserts a validated transaction into the lane store `store`.
    /// `snapshot` holds that store's epochs read before validation started.
    ///
    /// A validity transaction that opted in with
    /// [`BasePooledTx::pool_full_diagnosis`] has its capacity or per-sender slot
    /// rejection diagnosed under the store's lock, and the error carries the
    /// [`ValidityPoolFullReason`] instead of the bare capacity kind.
    #[cfg(test)]
    fn add_validated_lane_transaction(
        &self,
        store: PoolStore,
        validated: TransactionValidationOutcome<T>,
        origin: TransactionOrigin,
        snapshot: ValidationSnapshot,
    ) -> PoolResult<AddedTransactionOutcome>
    where
        Client: StateProviderFactory,
    {
        #[cfg(test)]
        if store == PoolStore::Validity {
            self.fee_check_pause.wait_if_armed();
        }
        // Validity admissions take the fee lock before the admission lock, so
        // waiting for reth's fee update never stalls other admissions. Sidecar
        // admissions do not read the protocol fee snapshot and skip it.
        let validity_signature_verified =
            store == PoolStore::Validity && self.verified_validity_resubmission(&validated);
        let fee_guard =
            (store == PoolStore::Validity).then(|| self.protocol_fee_update_lock.lock());
        let result = self.add_validated_lane_transaction_guarded(
            store,
            validated,
            origin,
            snapshot,
            validity_signature_verified,
            fee_guard,
        );
        if store == PoolStore::Validity {
            self.protocol_fee_update_released.notify_waiters();
        }
        result
    }

    /// Inserts a validated lane transaction while the caller holds the fee lock
    /// for validity admissions.
    ///
    /// `validity_signature_verified` is the caller's
    /// [`Self::verified_validity_resubmission`] result, computed before the fee
    /// lock was taken.
    fn add_validated_lane_transaction_guarded(
        &self,
        store: PoolStore,
        validated: TransactionValidationOutcome<T>,
        origin: TransactionOrigin,
        snapshot: ValidationSnapshot,
        validity_signature_verified: bool,
        fee_guard: Option<MutexGuard<'_, ()>>,
    ) -> PoolResult<AddedTransactionOutcome>
    where
        Client: StateProviderFactory,
    {
        // Capture the block-expiry bound before `validated` is consumed by the
        // match below, mirroring the protocol admission path. A transaction
        // carrying block-number validity predicates must be recorded in the
        // block-expiry index so it is evicted once its last valid block passes;
        // a finite 2D-nonce-channel transaction has no time-based expiry, so
        // without this it would linger indefinitely.
        let block_expiry_bound = Self::validity_block_expiry_bound(&validated);
        let admission_guard = self.protocol_admission_lock.lock();
        if let Some(transaction) = validated.as_valid_transaction() {
            let hash = *transaction.transaction().hash();
            // Its pooled entry was pruned as mined, but canonical maintenance has
            // not finished, so this validation may predate the block.
            if admission_guard.contains(&hash) {
                return Err(PoolError::new(hash, PoolErrorKind::AlreadyImported));
            }
            if store == PoolStore::Validity
                && !validity_signature_verified
                && self.validity_readmission_non_empty.load(Ordering::Acquire)
            {
                // Lock order: validity pool before the readmission guard.
                let validity = self.validity.pool.read();
                if self.validity_readmission.read().contains(&hash) {
                    // A remembered hash the validity pool still holds is a
                    // duplicate submission, not a resubmission.
                    if validity.contains(&hash) {
                        return Err(PoolError::new(hash, PoolErrorKind::AlreadyImported));
                    }
                    return Err(PoolError::other(hash, VALIDITY_RESUBMISSION_REQUIRES_SIGNATURE));
                }
            }
            if let Some(bound) = block_expiry_bound {
                let canonical_head = self
                    .validator()
                    .validator()
                    .client()
                    .best_block_number()
                    .map_err(|error| {
                        warn!(error = %error, "failed to read canonical head for validity expiry");
                        PoolError::new(
                            hash,
                            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::other(
                                BaseTxPoolError::TxBaseValidation {
                                    reason: "canonical head unavailable to validate validity block expiry",
                                },
                            )),
                        )
                    })?;
                if self.block_expiry.read().is_expired(bound, canonical_head) {
                    return Err(PoolError::new(
                        hash,
                        PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::other(
                            BaseTxPoolError::TxBaseValidation {
                                reason: "validity transaction block expiry passed before admission",
                            },
                        )),
                    ));
                }
            }
            self.ensure_base_tx_fits_block_gas_limit(hash, &validated)?;
        }
        match validated {
            TransactionValidationOutcome::Valid {
                balance,
                transaction,
                propagate,
                state_nonce,
                ..
            } => {
                let mut validated =
                    Self::validated_pool_transaction(transaction, origin, propagate);
                let hash = *validated.hash();
                let Some(lane_store) = self.lane_store(store) else {
                    return Err(PoolError::other(
                        hash,
                        "protocol-nonce transaction routed to a lane store",
                    ));
                };
                // Ensure the validity snapshot still matches recorded sender state.
                if store == PoolStore::Validity
                    && snapshot.code_epoch.is_none_or(|code_epoch| {
                        self.validity_code_changes
                            .read()
                            .sender_code_changed_since(validated.sender(), code_epoch)
                    })
                {
                    return Err(PoolError::other(hash, "stale validity admission snapshot"));
                }
                let diagnose_overflow =
                    store == PoolStore::Validity && validated.transaction.pool_full_diagnosis();
                // The validity branch already holds `protocol_fee_update_lock`
                // from before the admission lock, so its snapshot sees the fee
                // maintenance finished publishing. Sidecar cursors do not read
                // reth's fee snapshot.
                let (cross, cursor) = if store == PoolStore::Validity {
                    self.validity_admission_snapshot(&validated, state_nonce)?
                } else {
                    let cross = self.cross_store_replacement(store, &validated.transaction)?;
                    let cursor = self.insert_cursor(
                        store,
                        &validated.transaction,
                        state_nonce,
                        cross.as_ref(),
                    );
                    (cross, cursor)
                };
                let generation = validated
                    .transaction
                    .limit_class()
                    .map(|class| class.classification_generation);
                let admission = Self::admission_for(&validated.transaction);
                // Before taking this store's lock: the check reads every store.
                if let Some(admission) = &admission {
                    self.release_payer_orphans(admission);
                }
                let lane_id = Self::lane_id_of(&validated.transaction);
                let validity_predicates = validated.transaction.validity_conditions().len();
                let sender = validated.sender();
                // A balance update during validation is invisible to the state-diff
                // affordability scan, so an ordinary validity transaction is
                // rechecked against the newest balance this store recorded.
                let validity_cost = validated
                    .transaction
                    .as_base_tx()
                    .is_none()
                    .then(|| *validated.transaction.cost());
                // Keep the lock order consistent everywhere: pool before listeners.
                let mut pool = lane_store.pool.write();
                // A refused cross-store replacement moves the validity lane back
                // to its pre-insert cursor, but only when that cursor is ahead
                // of the insertion anchor. A forward anchor has already
                // discarded the nonces below it, so moving back behind them
                // would open a gap and queue surviving successors. Sidecar
                // cursors sit at the canonical nonce and never cut for a
                // cross-store replacement.
                let restore = if store == PoolStore::Validity {
                    cross.as_ref().and(lane_id).and_then(|lane_id| {
                        let pre_insert = pool.lane_cursor(&lane_id)?;
                        (pre_insert.next_nonce > cursor.next_nonce
                            || (pre_insert.next_nonce == cursor.next_nonce
                                && pre_insert.state_nonce > cursor.state_nonce))
                            .then_some((lane_id, pre_insert))
                    })
                } else {
                    None
                };
                // Stamp under the store lock, as reth does: a build reads bridged
                // descendants by `timestamp <= snapshot_at`, and that cutoff only
                // excludes later insertions if stamping and insertion are atomic.
                validated.timestamp = Instant::now();
                let mut listeners = lane_store.listeners.write();
                // Classification changes are serialized by the admission lock.
                // A stale classification still follows the existing rollback and
                // listener path and takes precedence over the balance check.
                let current = generation.is_none_or(|generation| {
                    generation == self.validator().validator().limit_class_generation()
                });
                // Replacing a dormant root drops its wake registration, which
                // rolling back the lane contents alone cannot restore.
                let mut outcome = match pool.insert_validated_at(validated, cursor, |pool| {
                    if current
                        && validity_cost.is_some_and(|cost| {
                            !pool.balance_covers(sender, cost, balance, snapshot.balance_epoch)
                        })
                    {
                        return Err(PoolError::other(
                            hash,
                            "sender balance may have changed during validation",
                        ));
                    }
                    Ok(())
                }) {
                    Ok(outcome) => outcome,
                    Err(PoolError {
                        hash,
                        kind: PoolErrorKind::SpammerExceededCapacity(sender),
                    }) if diagnose_overflow => {
                        return Err(ValidityPoolFullReason::SenderSlotLimitReached {
                            sender,
                            max_account_slots: pool.max_account_slots(),
                        }
                        .into_pool_error(hash));
                    }
                    Err(error) => return Err(error),
                };
                pool.record_validated_balance(sender, balance, snapshot.balance_epoch);
                if store == PoolStore::Validity && !outcome.anchor.discarded.is_empty() {
                    let current_best = self.protocol_pool.block_info().last_seen_block_number;
                    self.record_validity_departures(
                        &outcome.anchor.discarded,
                        ValidityDeparture::PendingMinedRace,
                        current_best,
                    );
                }
                // The pool serializes lane replacement. Never acquire it while holding guard.
                let mut guard = self.guard.write();
                // Transactions below the anchored lane cursor are gone whether or
                // not this insertion is kept.
                for transaction in &outcome.anchor.discarded {
                    guard.release(transaction.hash());
                }
                listeners.on_discarded(&outcome.anchor.discarded);
                let replaced_hash = outcome
                    .replaced
                    .as_ref()
                    .map(|replaced| *replaced.hash())
                    .or_else(|| cross.as_ref().map(|cross| *cross.transaction.hash()));
                // A tracked replacement is reaccounted by force once the lane
                // accepted the fee bump; an untracked one admits the newcomer
                // under the regular limits.
                let tracked_replaced = replaced_hash.filter(|replaced| guard.contains(replaced));
                let rejection = if !current {
                    Some(Self::stale_classification_error(hash))
                } else if let (Some(replaced), Some(admission)) = (tracked_replaced, &admission) {
                    guard
                        .check_replacement(&replaced, admission)
                        .err()
                        .map(|rejection| Self::limit_rejection_error(hash, rejection))
                } else {
                    None
                };
                if let Some(error) = rejection {
                    Self::roll_back_lane_insert(
                        &mut pool,
                        &mut listeners,
                        &mut guard,
                        &outcome,
                        cursor,
                        restore,
                    );
                    return Err(error);
                }
                // An incumbent from another store stays pooled there until the
                // newcomer survives eviction below, so its reservation is only
                // released then. Defer the newcomer's forced admission to the
                // same point so the released reservation frees its balance-book
                // headroom before `insert_forced` reserves the newcomer.
                let cross_store_incumbent = tracked_replaced.filter(|_| outcome.replaced.is_none());
                let deferred_cross_store_admission = match (tracked_replaced, admission) {
                    (Some(replaced), Some(admission)) => {
                        if cross_store_incumbent.is_some() {
                            Some(admission)
                        } else {
                            guard.release(&replaced);
                            guard.insert_forced(admission);
                            None
                        }
                    }
                    (Some(replaced), None) => {
                        if cross_store_incumbent.is_none() {
                            guard.release(&replaced);
                        }
                        None
                    }
                    (None, Some(admission)) => {
                        if let Err(rejection) = guard.try_admit(admission) {
                            Self::roll_back_lane_insert(
                                &mut pool,
                                &mut listeners,
                                &mut guard,
                                &outcome,
                                cursor,
                                restore,
                            );
                            return Err(Self::limit_rejection_error(hash, rejection));
                        }
                        None
                    }
                    (None, None) => None,
                };
                let mut evicted = pool.evict_over_capacity();
                drop(fee_guard);
                if store == PoolStore::Validity {
                    self.protocol_fee_update_released.notify_waiters();
                }
                for transaction in &evicted {
                    guard.release(transaction.hash());
                }
                let inserted_hash = outcome.outcome.hash;
                let discarded_tx = evicted
                    .iter()
                    .find(|transaction| *transaction.hash() == inserted_hash)
                    .cloned();
                let discarded_on_insert = discarded_tx.is_some();
                if !discarded_on_insert && let Some(incumbent) = cross_store_incumbent {
                    guard.release(&incumbent);
                    if let Some(admission) = deferred_cross_store_admission {
                        guard.insert_forced(admission);
                    }
                }
                drop(guard);
                if store == PoolStore::Validity
                    && self.validity_readmission_non_empty.load(Ordering::Acquire)
                {
                    let current_best = self.protocol_pool.block_info().last_seen_block_number;
                    for departed in [evicted.as_slice(), outcome.replaced.as_slice()] {
                        self.record_validity_departures(
                            departed,
                            ValidityDeparture::Local,
                            current_best,
                        );
                    }
                }
                let survived = |moved: &Arc<ValidPoolTransaction<T>>| {
                    !evicted.iter().any(|transaction| transaction.hash() == moved.hash())
                };
                outcome.anchor.promoted.retain(survived);
                outcome.anchor.queued.retain(survived);
                outcome.promoted.retain(survived);
                if store == PoolStore::Validity {
                    ValidityPoolMetrics::record_evictions(evicted.len());
                }
                if let Some(discarded) = discarded_tx {
                    evicted.retain(|transaction| *transaction.hash() != inserted_hash);
                    evicted.extend(outcome.replaced);
                    listeners.on_discarded(&evicted);
                    listeners.on_lane_moved(&outcome.anchor);
                    drop(listeners);
                    if store == PoolStore::Sidecar {
                        drop(pool);
                        self.remove_block_expiry(&evicted);
                        // A discarded sidecar insertion may still have removed its
                        // replaced incumbent, evicted other lanes, or updated tip
                        // backing; re-anchor validity lanes to the sidecar's new
                        // pending runs.
                        self.sync_sidecar_validity_lanes(lane_id, &evicted);
                        return Err(PoolError::new(
                            inserted_hash,
                            PoolErrorKind::DiscardedOnInsert,
                        ));
                    }
                    // The diagnosis only reads the pool. Downgrading keeps the state it explains
                    // (no writer can land in between) while letting readers such as the block
                    // builder's best-transactions snapshot and dormancy wakes proceed.
                    let pool = RwLockWriteGuard::downgrade(pool);
                    // Finish the admission-side bookkeeping, then release the node-wide admission
                    // lock so other admissions and pool maintenance only wait for the walk if they
                    // need to write this store. Every block-expiry access holds the admission
                    // lock, so updating the index under this read guard cannot invert lock order.
                    self.remove_block_expiry(&evicted);
                    drop(admission_guard);
                    let overflow_reason =
                        diagnose_overflow.then(|| pool.diagnose_discard(&discarded, cursor));
                    drop(pool);
                    return Err(overflow_reason.map_or_else(
                        || PoolError::new(inserted_hash, PoolErrorKind::DiscardedOnInsert),
                        |reason| reason.into_pool_error(inserted_hash),
                    ));
                }
                listeners.on_discarded(&evicted);
                listeners.on_inserted(&pool, &outcome);
                if store == PoolStore::Validity {
                    ValidityPoolMetrics::record_admission(
                        replaced_hash.is_some(),
                        validity_predicates,
                    );
                }
                // Release this store's locks before touching any other store or
                // the block-expiry index.
                drop(listeners);
                drop(pool);
                self.remove_block_expiry(&evicted);
                if let Some(cross) = cross {
                    self.remove_cross_store_replaced(cross, inserted_hash);
                }
                self.register_block_expiry(inserted_hash, block_expiry_bound, replaced_hash);
                match store {
                    PoolStore::Sidecar => {
                        if let Some(lane_id) = lane_id {
                            self.share_validity_lane(lane_id);
                        }
                    }
                    PoolStore::Validity => {
                        if let Some(lane_id) = lane_id {
                            if self.standard_store_holds_lane(lane_id) {
                                self.validity.pool.write().mark_shared_lane(lane_id);
                            }
                            self.refresh_fee_drop_recheck_lane(lane_id);
                        }
                    }
                    PoolStore::Protocol => {}
                }
                if store == PoolStore::Sidecar {
                    // Validity lanes on the channels this insertion extended or
                    // the eviction shortened follow the sidecar's pending run.
                    self.sync_sidecar_validity_lanes(lane_id, &evicted);
                }
                Ok(outcome.outcome)
            }
            TransactionValidationOutcome::Invalid(transaction, error) => {
                Err(PoolError::new(*transaction.hash(), PoolErrorKind::InvalidTransaction(error)))
            }
            TransactionValidationOutcome::Error(hash, error) => {
                Err(PoolError::other(hash, error.to_string()))
            }
        }
    }

    /// Wraps a validated lane transaction. Its sender and authority ids are
    /// placeholders until [`TwoDNoncePool::insert_validated`] assigns them.
    fn validated_pool_transaction(
        transaction: reth_transaction_pool::validate::ValidTransaction<T>,
        origin: TransactionOrigin,
        propagate: bool,
    ) -> ValidPoolTransaction<T> {
        let transaction = transaction.into_transaction();
        ValidPoolTransaction {
            transaction_id: reth_transaction_pool::identifier::TransactionId::new(
                0u64.into(),
                transaction.nonce(),
            ),
            transaction,
            propagate,
            timestamp: Instant::now(),
            origin,
            authority_ids: None,
        }
    }

    fn merged_pending_listener(&self, kind: TransactionListenerKind) -> mpsc::Receiver<TxHash> {
        let protocol = self.protocol_pool.pending_transactions_listener_for(kind);
        let sidecar = self.sidecar.listeners.write().subscribe_pending(kind);
        let validity = self.validity.listeners.write().subscribe_pending(kind);
        merge_receivers(protocol, merge_receivers(sidecar, validity))
    }

    fn merged_new_transactions_listener(
        &self,
        kind: TransactionListenerKind,
    ) -> mpsc::Receiver<NewTransactionEvent<T>> {
        let protocol = self.protocol_pool.new_transactions_listener_for(kind);
        let sidecar = self.sidecar.listeners.write().subscribe_new_transactions(kind);
        let validity = self.validity.listeners.write().subscribe_new_transactions(kind);
        merge_receivers(protocol, merge_receivers(sidecar, validity))
    }

    fn merged_all_transactions_listener(&self) -> AllTransactionsEvents<T> {
        let protocol = self.protocol_pool.all_transactions_event_listener();
        let sidecar = self.sidecar.listeners.write().subscribe_all();
        let validity = self.validity.listeners.write().subscribe_all();
        let mut merged = futures::stream::select_all([protocol, sidecar, validity]);
        let (tx, rx) = mpsc::channel(SIDE_CAR_EVENT_CHANNEL_SIZE);
        spawn(async move {
            while let Some(event) = merged.next().await {
                if tx.send(event).await.is_err() {
                    break;
                }
            }
        });
        AllTransactionsEvents::new(rx)
    }

    /// Snapshots the merged best transactions; with `skip_dormant`, as the
    /// build owning the dormancy index takes it, without the dormant ones.
    ///
    /// Standard runs queued behind validity heads are bridged only for the
    /// builder's parking snapshot (`bridge_descendants`), which evaluates each
    /// head's predicates and parks it when they fail. Plain snapshots cannot
    /// evaluate predicates, so they leave those queued runs out; the forwarding
    /// reader sees only plain snapshots and does not resend a queued run while
    /// its validity head waits.
    fn merged_best_transactions(
        &self,
        attributes: BestTransactionsAttributes,
        skip_dormant: bool,
        bridge_descendants: bool,
    ) -> MergeBestTransactions<T, O> {
        let base_fee = attributes.basefee;
        // The lane bookkeeping the merge relies on (anchors, shared lanes) and
        // the lane stores' iterators are snapshotted under one pair of read
        // guards, taken in lock order (sidecar before validity), so an admission
        // cannot land between them and hand the merge a head whose lane it does
        // not know is ahead of state. Only reth's snapshot is taken separately,
        // and a stale one leaves a validity head waiting, never released early.
        // The bookkeeping comes from the validity pool's incremental indexes,
        // so this costs the lanes that straddle stores, not the pool sizes:
        // bridged runs are read member by member as the merge reaches them.
        let (sidecar, validity, anchors, bridged_next, snapshot_at) = {
            let sidecar = self.sidecar.pool.read();
            let validity = self.validity.pool.read();
            (
                sidecar.best_transactions(self.ordering.clone(), base_fee, false),
                validity.best_transactions(self.ordering.clone(), base_fee, skip_dormant),
                validity.lanes_ahead_of_state().clone(),
                if bridge_descendants {
                    validity.shared_lanes_pending_end().collect()
                } else {
                    HashMap::default()
                },
                Instant::now(),
            )
        };
        // Reth hands back a boxed iterator of a private type, so it is boxed
        // once more as a `MergeSource`: one allocation per build.
        let protocol = self.protocol_pool.best_transactions_with_attributes(attributes);
        let mut merged = MergeBestTransactions::new(
            Box::new(protocol),
            Box::new(sidecar),
            Box::new(validity),
            self.ordering.clone(),
            base_fee,
        )
        .with_external_anchors(anchors);
        if bridge_descendants {
            // A member admitted after the snapshot waits for the next build, as in every store.
            let (protocol_pool, sidecar_store) = (self.protocol_pool.clone(), self.sidecar.clone());
            let read = move |lane_id: LaneId, nonce| {
                let (sender, nonce_key) = lane_id;
                if nonce_key.is_zero() {
                    protocol_pool.get_transaction_by_sender_and_nonce(sender, nonce)
                } else {
                    sidecar_store.pool.read().lane_transaction(&lane_id, nonce)
                }
                .filter(|transaction| transaction.timestamp <= snapshot_at)
            };
            merged = merged.with_bridged_descendants(BridgedDescendants {
                next: bridged_next,
                read: Box::new(read),
            });
        }
        merged
    }

    /// Wakes the dormant transactions a commit of build `build` that wrote
    /// `state` may satisfy, each followed by the rest of its lane's pending
    /// run and the standard transactions bridged behind it as the pool holds
    /// them now. Only a commit that may wake something takes the validity
    /// pool's write lock. The wake stops once `budget` has passed: what it
    /// leaves dormant, and what it woke but had no time to offer, waits for
    /// the build's seal and the next build. Returns whether it woke any and
    /// the lanes to offer, without those the build's snapshot may hold.
    fn wake_dormant(
        &self,
        build: u64,
        state: &EvmState,
        budget: Duration,
    ) -> (bool, Vec<WokenLane<T>>) {
        let start = Instant::now();
        let affected = self.validity.pool.read().observe_commit(build, state);
        if affected.is_empty() {
            return (false, Vec::new());
        }
        let (woke, to_offer) =
            self.validity.pool.write().wake_for_commit(build, &affected, start, budget);
        let sidecar = self.sidecar.pool.read();
        let validity = self.validity.pool.read();
        let mut lanes = Vec::with_capacity(to_offer.len());
        for (offered, root) in to_offer.into_iter().enumerate() {
            if offered > 0 && offered % WAKE_BATCH == 0 && start.elapsed() >= budget {
                break;
            }
            lanes.extend(self.woken_lane(&sidecar, &validity, root));
        }
        (woke, lanes)
    }

    /// A woken `root` with the rest of its lane, or `None` when it no longer
    /// heads its lane's pending run.
    fn woken_lane(
        &self,
        sidecar: &TwoDNoncePool<T>,
        validity: &TwoDNoncePool<T>,
        root: Arc<ValidPoolTransaction<T>>,
    ) -> Option<WokenLane<T>> {
        let Some(lane_id) = Self::lane_id_of(&root.transaction) else {
            return Some((root, Vec::new()));
        };
        let validity_run = validity.pending_run_behind(&lane_id, &root)?;
        let end = root.nonce().checked_add(1)?.checked_add(validity_run.len() as u64)?;
        let standard_run =
            (end..).map_while(|nonce| self.standard_transaction(sidecar, lane_id, nonce));
        let run = validity_run.into_iter().chain(standard_run).collect();
        Some((root, run))
    }

    /// The pool's dormancy classifier, started on first use. Classification is
    /// an optimization, so a worker that fails to start leaves it off rather than failing the caller.
    fn dormancy_classifier(&self) -> Option<&DormancyClassifier>
    where
        Client: StateProviderFactory,
    {
        self.dormancy_classifier
            .get_or_init(|| {
                let validator = Arc::clone(&self.validator().validator);
                DormancyClassifier::spawn(Arc::clone(&self.validity.pool), move |hash| {
                    validator.client().state_by_block_hash(hash)
                })
                .inspect_err(|error| {
                    warn!(error = %error, "dormancy classifier failed to start; classification disabled");
                })
                .ok()
            })
            .as_ref()
    }

    /// The pool's dormancy merger, started on first use. A worker that fails to
    /// start leaves seals merging their parks themselves.
    fn dormancy_merger(&self) -> Option<&DormancyMerger> {
        self.dormancy_merger
            .get_or_init(|| {
                DormancyMerger::spawn()
                    .inspect_err(|error| {
                        warn!(error = %error, "dormancy merger failed to start; seals merge inline");
                    })
                    .ok()
            })
            .as_ref()
    }

    /// Waits until the dormancy classifier has handled everything queued so far.
    #[cfg(test)]
    fn drain_dormancy_queue(&self)
    where
        Client: StateProviderFactory,
    {
        self.dormancy_classifier().expect("the dormancy classifier started").drained();
    }

    /// The transaction the standard store owning `lane_id` holds at `nonce`,
    /// pending or queued.
    fn standard_transaction(
        &self,
        sidecar: &TwoDNoncePool<T>,
        lane_id: LaneId,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        let (sender, nonce_key) = lane_id;
        if nonce_key.is_zero() {
            self.protocol_pool.get_transaction_by_sender_and_nonce(sender, nonce)
        } else {
            sidecar.lane_transaction(&lane_id, nonce)
        }
    }

    /// Records that `lane_id` now has transactions in both the validity pool
    /// and its standard store, so builds look for standard descendants behind
    /// the validity run. Called from both stores' admission paths, so the two
    /// meet whichever arrives second; `sync_validity_lanes` clears the flag
    /// once the standard store has emptied the lane again.
    fn share_validity_lane(&self, lane_id: LaneId) {
        if self.validity.pool.read().lane_cursor(&lane_id).is_none() {
            return;
        }
        self.validity.pool.write().mark_shared_lane(lane_id);
    }

    /// Recomputes whether `lane_id` belongs in the fee-drop recheck index:
    /// its validity lane is queued-only at `cursor.state_nonce`, and the
    /// standard store holds a consecutive run from there whose lowest fee cap
    /// is below the fee bound. Runs under `protocol_admission_lock`, and skips
    /// lanes that currently have pending transactions or an ahead cursor.
    fn refresh_fee_drop_recheck_lane(&self, lane_id: LaneId) {
        if !lane_id.1.is_zero() {
            return;
        }
        let candidate = self.validity.pool.read().fee_drop_recheck_candidate(&lane_id);
        let Some((state_nonce, eligible)) = candidate else {
            return;
        };
        let fee_bound = self
            .protocol_pool
            .block_info()
            .pending_basefee
            .max(self.validity_base_fee.load(Ordering::Acquire));
        let eligible_now = self
            .standard_lane_min_fee_cap(lane_id.0, state_nonce)
            .is_some_and(|min_fee_cap| min_fee_cap < u128::from(fee_bound));
        if eligible_now == eligible {
            return;
        }
        self.validity.pool.write().set_fee_drop_recheck_eligible(&lane_id, eligible_now);
    }

    /// The lowest fee cap among the standard store's consecutive transactions
    /// starting at `from`, or `None` when it holds no transaction at `from`.
    fn standard_lane_min_fee_cap(&self, sender: Address, from: u64) -> Option<u128> {
        let mut expected = from;
        let mut min_fee_cap = u128::MAX;
        let mut found = false;
        for transaction in self.protocol_pool.get_transactions_by_sender(sender) {
            if transaction.nonce() < expected {
                continue;
            }
            if transaction.nonce() != expected {
                break;
            }
            min_fee_cap = min_fee_cap.min(transaction.max_fee_per_gas());
            found = true;
            let Some(next) = expected.checked_add(1) else {
                break;
            };
            expected = next;
        }
        found.then_some(min_fee_cap)
    }

    #[cfg(test)]
    fn reset_fee_update_lanes_visited(&self) {
        self.fee_update_lanes_visited.store(0, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn fee_update_lanes_visited(&self) -> usize {
        self.fee_update_lanes_visited.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn reset_base_fee_candidate_visits(&self) {
        self.sidecar.pool.read().reset_base_fee_candidate_visits();
        self.validity.pool.read().reset_base_fee_candidate_visits();
    }

    #[cfg(test)]
    fn base_fee_candidate_visits(&self) -> usize {
        let sidecar = self.sidecar.pool.read().base_fee_candidate_visits();
        let validity = self.validity.pool.read().base_fee_candidate_visits();
        sidecar + validity
    }

    /// Whether the standard store owning `lane_id` holds any transaction in it.
    fn standard_store_holds_lane(&self, lane_id: LaneId) -> bool {
        let (sender, nonce_key) = lane_id;
        if nonce_key.is_zero() {
            self.protocol_pool.get_highest_transaction_by_sender(sender).is_some()
        } else {
            self.sidecar.pool.read().lane_cursor(&lane_id).is_some()
        }
    }
}

impl<Client, S, Evm, T, O> BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: BlockIdReader + 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction + 'static,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    /// Advances hash-anchored finality settlement for the bounded guard.
    fn settle_validity_finality(&self) {
        if !self.validity_readmission_non_empty.load(Ordering::Acquire) {
            return;
        }
        let client = self.validator().validator().client();
        let Ok(Some(finalized)) = client.finalized_block_num_hash() else {
            return;
        };
        let (outcome, tip, lookups, safe_finalized) = {
            let mut guard = self.validity_readmission.write();
            let outcome = guard.settle_fast(finalized);
            let tip = guard.tip();
            let lookups = if outcome.applied && !outcome.pending {
                Vec::new()
            } else {
                guard.fallback_block_numbers(finalized.number)
            };
            let safe_finalized = guard.safe_finalized();
            self.validity_readmission_non_empty.store(!guard.is_empty(), Ordering::Release);
            drop(guard);
            (outcome, tip, lookups, safe_finalized)
        };
        if outcome.applied && !outcome.pending {
            return;
        }
        if lookups.is_empty() {
            if safe_finalized.is_none_or(|safe| finalized.number > safe) {
                let mut guard = self.validity_readmission.write();
                guard.apply_fallback_lookups(finalized.number, &[]);
                self.validity_readmission_non_empty.store(!guard.is_empty(), Ordering::Release);
            }
            return;
        }
        let Some(tip) = tip else {
            return;
        };
        if tip.number < finalized.number {
            return;
        }
        if client.block_hash(tip.number).ok().flatten() != Some(tip.hash) {
            return;
        }
        // The finality tracker and the canonical chain are separate reads, so only settle
        // against a canonical chain that holds the finalized block.
        let finalized_canonical = if finalized.number == tip.number {
            finalized.hash == tip.hash
        } else {
            client.block_hash(finalized.number).ok().flatten() == Some(finalized.hash)
        };
        if !finalized_canonical {
            return;
        }
        let mut resolved = Vec::with_capacity(lookups.len());
        for number in lookups {
            let hash = if number == tip.number {
                Some(tip.hash)
            } else if number == finalized.number {
                Some(finalized.hash)
            } else {
                client.block_hash(number).ok().flatten()
            };
            resolved.push((number, hash));
        }
        let mut guard = self.validity_readmission.write();
        guard.apply_fallback_lookups(finalized.number, &resolved);
        self.validity_readmission_non_empty.store(!guard.is_empty(), Ordering::Release);
    }
}

impl<Client, S, Evm, T, O> StateDiffInvalidation for BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction + 'static,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    fn invalidate_from_state_diff(
        &self,
        diffs: &[AccountStateDiff],
        committed_block: u64,
    ) -> usize {
        self.apply_state_diff_at(diffs, Some(committed_block)).len()
    }

    fn invalidate_all_tracked(&self, cause: InvalidationCause) -> usize {
        self.invalidate_all_tracked_transactions(cause).len()
    }

    fn deep_feed_active(&self) -> bool {
        self.validity_readmission_non_empty.load(Ordering::Acquire)
            || !self.validity.pool.read().is_empty()
    }

    fn record_deep_commit_mined<'a>(
        &self,
        block_number: u64,
        block_hash: B256,
        tx_hashes: impl Iterator<Item = &'a TxHash>,
    ) {
        let validity = self.validity.pool.read();
        if validity.is_empty() && !self.validity_readmission_non_empty.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.validity_readmission.write();
        let mut changed = false;
        for hash in tx_hashes {
            if guard.contains(hash) || validity.contains(hash) {
                guard.insert_mined(*hash, block_number, block_hash);
                changed = true;
            }
        }
        if changed {
            self.validity_readmission_non_empty.store(!guard.is_empty(), Ordering::Release);
        }
    }

    fn note_deep_commit_tip(&self, block_number: u64, block_hash: B256) {
        let mut guard = self.validity_readmission.write();
        if guard.tip().is_some_and(|tip| block_number <= tip.number) {
            return;
        }
        guard.reset_headers_to_tip(Some(BlockNumHash::new(block_number, block_hash)));
        guard.demote_pending_through(block_number);
        self.validity_readmission_non_empty.store(!guard.is_empty(), Ordering::Release);
    }
}

impl<Client, S, Evm, T, O> TransactionPool for BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: StateProviderFactory + 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction + 'static,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    type Transaction = T;

    fn pool_size(&self) -> PoolSize {
        let mut size = self.protocol_pool.pool_size();
        for store in self.lane_stores() {
            let store_size = store.pool.read().pool_size();
            size.pending += store_size.pending;
            size.pending_size += store_size.pending_size;
            size.queued += store_size.queued;
            size.queued_size += store_size.queued_size;
            size.total += store_size.total;
        }
        size
    }

    fn block_info(&self) -> BlockInfo {
        self.protocol_pool.block_info()
    }

    async fn add_transaction_and_subscribe(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> PoolResult<TransactionEvents> {
        let store = PoolStore::of(&transaction);
        let hash = *transaction.hash();
        let Some(lane_store) = self.lane_store(store) else {
            let sender = transaction.sender();
            let nonce = transaction.nonce();
            let validated = self.validator().validate_transaction(origin, transaction).await;
            return self.admit_protocol_transaction(hash, sender, nonce, validated, |validated| {
                self.protocol_pool.inner().add_transaction_and_subscribe(origin, validated)
            });
        };

        let (events, listener) = lane_store.listeners.write().subscribe_hash(hash);
        if let Err(error) = self.add_lane_transaction(store, origin, transaction).await {
            lane_store.listeners.write().unsubscribe_hash_listener(&hash, &listener);
            return Err(error);
        }
        Ok(events)
    }

    async fn add_transaction(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> PoolResult<AddedTransactionOutcome> {
        match PoolStore::of(&transaction) {
            PoolStore::Protocol => {
                let hash = *transaction.hash();
                let sender = transaction.sender();
                let nonce = transaction.nonce();
                let validated = self.validator().validate_transaction(origin, transaction).await;
                self.add_validated_protocol_transaction(origin, hash, sender, nonce, validated)
            }
            store => self.add_lane_transaction(store, origin, transaction).await,
        }
    }

    async fn add_transactions(
        &self,
        origin: TransactionOrigin,
        transactions: Vec<Self::Transaction>,
    ) -> Vec<PoolResult<AddedTransactionOutcome>> {
        self.add_transactions_with_origins(
            transactions.into_iter().map(|transaction| (origin, transaction)).collect(),
        )
        .await
    }

    async fn add_transactions_with_origins(
        &self,
        transactions: Vec<(TransactionOrigin, Self::Transaction)>,
    ) -> Vec<PoolResult<AddedTransactionOutcome>> {
        // Senders with a transaction bound for a lane store keep their whole
        // batch on the per-transaction path, in submission order, because their
        // lane and cross-store replacement outcomes depend on that order. Every
        // other transaction is protocol-bound and validated as one batch, which
        // is admitted first: a batch promises no order across senders.
        let lane_senders: AddressSet = transactions
            .iter()
            .filter(|(_, transaction)| PoolStore::of(transaction).is_lane_store())
            .map(|(_, transaction)| transaction.sender())
            .collect();
        if lane_senders.is_empty() {
            return self.add_protocol_batch(transactions).await;
        }

        let mut results: Vec<Option<PoolResult<AddedTransactionOutcome>>> =
            (0..transactions.len()).map(|_| None).collect();
        let mut batched = Vec::new();
        let mut batched_indexes = Vec::new();
        let mut one_by_one = Vec::new();
        for (index, (origin, transaction)) in transactions.into_iter().enumerate() {
            if lane_senders.contains(&transaction.sender()) {
                one_by_one.push((index, origin, transaction));
            } else {
                batched_indexes.push(index);
                batched.push((origin, transaction));
            }
        }
        if !batched.is_empty() {
            for (index, result) in
                batched_indexes.into_iter().zip(self.add_protocol_batch(batched).await)
            {
                results[index] = Some(result);
            }
        }
        for (index, origin, transaction) in one_by_one {
            results[index] = Some(self.add_transaction(origin, transaction).await);
        }
        results.into_iter().map(|result| result.expect("every transaction is admitted")).collect()
    }

    fn transaction_event_listener(&self, tx_hash: TxHash) -> Option<TransactionEvents> {
        self.protocol_pool.transaction_event_listener(tx_hash).or_else(|| {
            self.lane_stores().into_iter().find_map(|store| {
                store
                    .pool
                    .read()
                    .contains(&tx_hash)
                    .then(|| store.listeners.write().subscribe_hash(tx_hash).0)
            })
        })
    }

    fn all_transactions_event_listener(&self) -> AllTransactionsEvents<Self::Transaction> {
        self.merged_all_transactions_listener()
    }

    fn pending_transactions_listener_for(
        &self,
        kind: TransactionListenerKind,
    ) -> mpsc::Receiver<TxHash> {
        self.merged_pending_listener(kind)
    }

    fn blob_transaction_sidecars_listener(&self) -> mpsc::Receiver<NewBlobSidecar> {
        self.protocol_pool.blob_transaction_sidecars_listener()
    }

    fn new_transactions_listener_for(
        &self,
        kind: TransactionListenerKind,
    ) -> mpsc::Receiver<NewTransactionEvent<Self::Transaction>> {
        self.merged_new_transactions_listener(kind)
    }

    fn pooled_transaction_hashes(&self) -> Vec<TxHash> {
        let mut hashes = self.protocol_pool.pooled_transaction_hashes();
        for store in self.lane_stores() {
            hashes.extend(
                store
                    .pool
                    .read()
                    .all_transactions()
                    .into_iter()
                    .filter(|transaction| transaction.propagate)
                    .map(|transaction| *transaction.hash()),
            );
        }
        hashes
    }

    fn pooled_transaction_hashes_max(&self, max: usize) -> Vec<TxHash> {
        let mut hashes = self.protocol_pool.pooled_transaction_hashes_max(max);
        for store in self.lane_stores() {
            if hashes.len() >= max {
                break;
            }
            let remaining = max - hashes.len();
            hashes.extend(
                store
                    .pool
                    .read()
                    .all_transactions_iter()
                    .filter(|transaction| transaction.propagate)
                    .map(|transaction| *transaction.hash())
                    .take(remaining),
            );
        }
        hashes
    }

    fn pooled_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.pooled_transactions();
        for store in self.lane_stores() {
            transactions.extend(
                store
                    .pool
                    .read()
                    .all_transactions()
                    .into_iter()
                    .filter(|transaction| transaction.propagate),
            );
        }
        transactions
    }

    fn pooled_transactions_max(
        &self,
        max: usize,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.pooled_transactions_max(max);
        for store in self.lane_stores() {
            if transactions.len() >= max {
                break;
            }
            let remaining = max - transactions.len();
            transactions.extend(
                store
                    .pool
                    .read()
                    .all_transactions_iter()
                    .filter(|transaction| transaction.propagate)
                    .take(remaining)
                    .cloned(),
            );
        }
        transactions
    }

    fn get_pooled_transaction_elements(
        &self,
        tx_hashes: Vec<TxHash>,
        limit: GetPooledTransactionLimit,
    ) -> Vec<<Self::Transaction as PoolTransaction>::Pooled> {
        let mut pooled = Vec::new();
        self.append_pooled_transaction_elements(&tx_hashes, limit, &mut pooled);
        pooled
    }

    fn append_pooled_transaction_elements(
        &self,
        tx_hashes: &[TxHash],
        limit: GetPooledTransactionLimit,
        out: &mut Vec<<Self::Transaction as PoolTransaction>::Pooled>,
    ) {
        let mut current_size = 0;
        for hash in tx_hashes {
            let Some(transaction) = self.get(hash) else {
                continue;
            };
            let Some((pooled, encoded_length)) = pooled_element(&transaction) else {
                continue;
            };
            current_size += encoded_length;
            if limit.exceeds(current_size) {
                break;
            }
            out.push(pooled);
        }
    }

    fn get_pooled_transaction_element(
        &self,
        tx_hash: TxHash,
    ) -> Option<Recovered<<Self::Transaction as PoolTransaction>::Pooled>> {
        self.protocol_pool.get_pooled_transaction_element(tx_hash).or_else(|| {
            self.lane_stores().into_iter().find_map(|store| {
                store
                    .pool
                    .read()
                    .get(&tx_hash)
                    .and_then(|transaction| transaction.transaction.clone().try_into_pooled().ok())
            })
        })
    }

    fn best_transactions(
        &self,
    ) -> Box<dyn BestTransactions<Item = Arc<ValidPoolTransaction<Self::Transaction>>>> {
        let block_info = self.protocol_pool.block_info();
        let best_transactions_attributes = BestTransactionsAttributes::new(
            block_info.pending_basefee,
            block_info.pending_blob_fee.map(|fee| u64::try_from(fee).unwrap_or(u64::MAX)),
        );
        Box::new(self.merged_best_transactions(best_transactions_attributes, false, false))
    }

    fn best_transactions_with_attributes(
        &self,
        best_transactions_attributes: BestTransactionsAttributes,
    ) -> Box<dyn BestTransactions<Item = Arc<ValidPoolTransaction<Self::Transaction>>>> {
        Box::new(self.merged_best_transactions(best_transactions_attributes, false, false))
    }

    fn pending_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.pending_transactions();
        for store in self.lane_stores() {
            transactions.extend(store.pool.read().pending_transactions());
        }
        transactions
    }

    fn get_pending_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        // Channelized nonce sequences and nonce-free replay ids live in separate
        // namespaces from account nonces, so this sender+nonce lookup covers the
        // protocol pool and the validity pool's protocol-nonce lanes only.
        self.protocol_pool.get_pending_transaction_by_sender_and_nonce(sender, nonce).or_else(
            || self.validity.pool.read().lane_pending_transaction(&(sender, U256::ZERO), nonce),
        )
    }

    fn pending_transactions_max(
        &self,
        max: usize,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.pending_transactions_max(max);
        for store in self.lane_stores() {
            if transactions.len() >= max {
                break;
            }
            let remaining = max - transactions.len();
            transactions
                .extend(store.pool.read().pending_transactions_iter().take(remaining).cloned());
        }
        transactions
    }

    fn queued_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.queued_transactions();
        for store in self.lane_stores() {
            transactions.extend(store.pool.read().queued_transactions());
        }
        transactions
    }

    fn pending_and_queued_txn_count(&self) -> (usize, usize) {
        let (mut pending, mut queued) = self.protocol_pool.pending_and_queued_txn_count();
        for store in self.lane_stores() {
            let (store_pending, store_queued) = store.pool.read().pending_and_queued_txn_count();
            pending += store_pending;
            queued += store_queued;
        }
        (pending, queued)
    }

    fn all_transactions(&self) -> AllPoolTransactions<Self::Transaction> {
        let mut transactions = self.protocol_pool.all_transactions();
        for store in self.lane_stores() {
            let pool = store.pool.read();
            transactions.pending.extend(pool.pending_transactions());
            transactions.queued.extend(pool.queued_transactions());
        }
        transactions
    }

    fn all_transaction_hashes(&self) -> Vec<TxHash> {
        let mut hashes = self.protocol_pool.all_transaction_hashes();
        for store in self.lane_stores() {
            hashes.extend(store.pool.read().all_hashes());
        }
        hashes
    }

    fn all_transactions_by_sender(
        &self,
        sender: Address,
    ) -> AllPoolTransactions<Self::Transaction> {
        let mut transactions = self.protocol_pool.all_transactions_by_sender(sender);
        for store in self.lane_stores() {
            let pool = store.pool.read();
            transactions.pending.extend(pool.pending_transactions_by_sender(sender));
            transactions.queued.extend(pool.queued_transactions_by_sender(sender));
        }
        transactions
    }

    fn remove_transactions(
        &self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        // Removals re-anchor validity lanes from the standard stores' state, so
        // they are serialized with admission like every other re-anchoring path.
        let _admission_guard = self.protocol_admission_lock.lock();
        self.remove_from_stores(hashes, RemoveMode::Exact, ValidityDeparture::PendingMinedRace)
    }

    fn remove_transactions_and_descendants(
        &self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let _admission_guard = self.protocol_admission_lock.lock();
        self.remove_from_stores(
            hashes,
            RemoveMode::WithDescendants,
            ValidityDeparture::PendingMinedRace,
        )
    }

    fn remove_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let _admission_guard = self.protocol_admission_lock.lock();
        let mut removed = self.protocol_pool.remove_transactions_by_sender(sender);
        for store in self.lane_stores() {
            let mut pool = store.pool.write();
            let store_removed = pool.remove_transactions_by_sender(sender);
            if !store_removed.is_empty() {
                store.listeners.write().on_discarded(&store_removed);
                if std::ptr::eq(store, &self.validity) {
                    let current_best = self.protocol_pool.block_info().last_seen_block_number;
                    self.record_validity_departures(
                        &store_removed,
                        ValidityDeparture::PendingMinedRace,
                        current_best,
                    );
                }
            }
            removed.extend(store_removed);
        }
        // The sender's validity lanes went with the rest, so nothing is left to re-anchor.
        self.release_from_guard(&removed);
        removed
    }

    fn prune_transactions(
        &self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let _admission_guard = self.protocol_admission_lock.lock();
        self.remove_from_stores(hashes, RemoveMode::Mined, ValidityDeparture::PendingMinedRace)
    }

    fn retain_unknown<A>(&self, announcement: &mut A)
    where
        A: HandleMempoolData,
    {
        self.protocol_pool.retain_unknown(announcement);
        if announcement.is_empty() {
            return;
        }

        let sidecar = self.sidecar.pool.read();
        let validity = self.validity.pool.read();
        announcement.retain_by_hash(|hash| !sidecar.contains(hash) && !validity.contains(hash));
    }

    fn retain_contains<A>(&self, announcement: &mut A)
    where
        A: HandleMempoolData,
    {
        let sidecar = self.sidecar.pool.read();
        let validity = self.validity.pool.read();
        announcement.retain_by_hash(|hash| {
            self.protocol_pool.get(hash).is_some()
                || sidecar.contains(hash)
                || validity.contains(hash)
        });
    }

    fn get(&self, tx_hash: &TxHash) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.protocol_pool.get(tx_hash).or_else(|| {
            self.lane_stores().into_iter().find_map(|store| store.pool.read().get(tx_hash))
        })
    }

    fn get_all(&self, txs: Vec<TxHash>) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let sidecar = self.sidecar.pool.read();
        let validity = self.validity.pool.read();
        txs.into_iter()
            .filter_map(|tx| {
                self.protocol_pool
                    .get(&tx)
                    .or_else(|| sidecar.get(&tx))
                    .or_else(|| validity.get(&tx))
            })
            .collect()
    }

    fn on_propagated(&self, txs: PropagatedTransactions) {
        let sidecar = self.sidecar.pool.read();
        let validity = self.validity.pool.read();
        let protocol_txs = PropagatedTransactions(
            txs.0
                .into_iter()
                .filter(|(hash, _)| !sidecar.contains(hash) && !validity.contains(hash))
                .collect(),
        );
        drop(validity);
        drop(sidecar);
        self.protocol_pool.on_propagated(protocol_txs)
    }

    fn get_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_transactions_by_sender(sender);
        for store in self.lane_stores() {
            transactions.extend(store.pool.read().transactions_by_sender(sender));
        }
        transactions
    }

    fn get_pending_transactions_with_predicate(
        &self,
        mut predicate: impl FnMut(&ValidPoolTransaction<Self::Transaction>) -> bool,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions =
            self.protocol_pool.get_pending_transactions_with_predicate(&mut predicate);
        for store in self.lane_stores() {
            transactions.extend(
                store
                    .pool
                    .read()
                    .pending_transactions()
                    .into_iter()
                    .filter(|transaction| predicate(transaction)),
            );
        }
        transactions
    }

    fn get_pending_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_pending_transactions_by_sender(sender);
        for store in self.lane_stores() {
            transactions.extend(store.pool.read().pending_transactions_by_sender(sender));
        }
        transactions
    }

    fn get_queued_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_queued_transactions_by_sender(sender);
        for store in self.lane_stores() {
            transactions.extend(store.pool.read().queued_transactions_by_sender(sender));
        }
        transactions
    }

    fn get_highest_transaction_by_sender(
        &self,
        sender: Address,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let protocol = self.protocol_pool.get_highest_transaction_by_sender(sender);
        let validity = self.validity.pool.read().lane_highest_transaction(&(sender, U256::ZERO));
        match (protocol, validity) {
            (Some(protocol), Some(validity)) => {
                Some(if validity.nonce() > protocol.nonce() { validity } else { protocol })
            }
            (protocol, validity) => protocol.or(validity),
        }
    }

    fn get_highest_consecutive_transaction_by_sender(
        &self,
        sender: Address,
        on_chain_nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        // The run may alternate between the protocol pool and the validity
        // pool's protocol-nonce lane, so follow it across both until neither
        // holds the next nonce.
        let validity = self.validity.pool.read();
        let lane_id = (sender, U256::ZERO);
        let mut next = on_chain_nonce;
        let mut last = None;
        loop {
            let mut advanced = false;
            if let Some(transaction) =
                self.protocol_pool.get_highest_consecutive_transaction_by_sender(sender, next)
                && transaction.nonce() >= next
            {
                next = transaction.nonce().checked_add(1)?;
                last = Some(transaction);
                advanced = true;
            }
            if let Some(transaction) = validity.highest_consecutive_from(&lane_id, next) {
                next = transaction.nonce().checked_add(1)?;
                last = Some(transaction);
                advanced = true;
            }
            if !advanced {
                return last;
            }
        }
    }

    fn get_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.protocol_pool
            .get_transaction_by_sender_and_nonce(sender, nonce)
            .or_else(|| self.validity.pool.read().lane_transaction(&(sender, U256::ZERO), nonce))
    }

    fn get_transactions_by_origin(
        &self,
        origin: TransactionOrigin,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_transactions_by_origin(origin);
        for store in self.lane_stores() {
            transactions.extend(
                store
                    .pool
                    .read()
                    .all_transactions()
                    .into_iter()
                    .filter(|transaction| transaction.origin == origin),
            );
        }
        transactions
    }

    fn get_pending_transactions_by_origin(
        &self,
        origin: TransactionOrigin,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_pending_transactions_by_origin(origin);
        for store in self.lane_stores() {
            transactions.extend(
                store
                    .pool
                    .read()
                    .pending_transactions()
                    .into_iter()
                    .filter(|transaction| transaction.origin == origin),
            );
        }
        transactions
    }

    fn unique_senders(&self) -> AddressSet {
        let mut senders = self.protocol_pool.unique_senders();
        for store in self.lane_stores() {
            senders.extend(store.pool.read().unique_senders());
        }
        senders
    }

    fn get_blob(
        &self,
        tx_hash: TxHash,
    ) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        self.protocol_pool.get_blob(tx_hash)
    }

    fn get_all_blobs(
        &self,
        tx_hashes: Vec<TxHash>,
    ) -> Result<Vec<(TxHash, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError> {
        self.protocol_pool.get_all_blobs(tx_hashes)
    }

    fn get_all_blobs_exact(
        &self,
        tx_hashes: Vec<TxHash>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        self.protocol_pool.get_all_blobs_exact(tx_hashes)
    }

    fn get_blobs_for_versioned_hashes_v1(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV1>>, BlobStoreError> {
        self.protocol_pool.get_blobs_for_versioned_hashes_v1(versioned_hashes)
    }

    fn get_blobs_for_versioned_hashes_v2(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Option<Vec<BlobAndProofV2>>, BlobStoreError> {
        self.protocol_pool.get_blobs_for_versioned_hashes_v2(versioned_hashes)
    }

    fn get_blobs_for_versioned_hashes_v3(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV2>>, BlobStoreError> {
        self.protocol_pool.get_blobs_for_versioned_hashes_v3(versioned_hashes)
    }

    fn get_blobs_for_versioned_hashes_v4(
        &self,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError> {
        self.protocol_pool.get_blobs_for_versioned_hashes_v4(versioned_hashes, cell_mask)
    }

    fn has_blobs_for_versioned_hashes(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<bool>, BlobStoreError> {
        self.protocol_pool.has_blobs_for_versioned_hashes(versioned_hashes)
    }

    fn blob_store(&self) -> Box<dyn BlobStore> {
        Box::new(self.protocol_pool.blob_store().clone())
    }
}

impl<Client, S, Evm, T, O> ParkableTransactionPool for BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: StateProviderFactory + 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction + 'static,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    fn best_transactions_with_attributes_and_parking(
        &self,
        attributes: BestTransactionsAttributes,
        dormancy: Option<&DormancyBuild>,
    ) -> Box<dyn ParkableBestTransactions<Self::Transaction>> {
        let base_fee = attributes.basefee;
        let mut merged = self.merged_best_transactions(attributes, dormancy.is_some(), true);
        // Snapshot every store, reth's included, so a transaction that arrives
        // mid-build waits for the next build instead of joining this one, unless
        // it follows a dormant transaction a commit wakes.
        merged.no_updates();
        let wake = dormancy.map(|dormancy| {
            let (pool, build) = (self.clone(), dormancy.id());
            Box::new(move |state: &EvmState, budget: Duration| {
                pool.wake_dormant(build, state, budget)
            }) as DormancyWake<T>
        });
        Box::new(
            ParkedBestTransactions::new(merged, self.ordering.clone(), base_fee)
                .with_dormancy_wake(wake)
                .with_source_validity_clock(MergeBestTransactions::set_validity_clock),
        )
    }

    fn begin_dormancy_build(
        &self,
        parent: B256,
        block_number: u64,
        pre_selection: Option<&TransitionState>,
        cutoff: Duration,
    ) -> Option<DormancyBuild> {
        if let Some(wait) = self.dormancy_merge.wait(self.dormancy_merge_wait) {
            ValidityPoolMetrics::dormancy_merge_wait().record(wait.waited.as_secs_f64());
            if !wait.ended {
                // The sealing build still owns the index, and its merge may
                // hold the lock, so run without the index rather than wait.
                return None;
            }
        }
        let clock = ValidityClock::new(cutoff);
        let build =
            self.validity.pool.write().begin_build(parent, block_number, pre_selection, &clock)?;
        let (pool, gate) = (Arc::clone(&self.validity.pool), Arc::clone(&self.dormancy_merge));
        let merger = self.dormancy_merger().cloned();
        let classifier = self.dormancy_classifier().cloned();
        // Ending the build's ownership restarts the canary on its tip.
        let signal = move || {
            if let Some(classifier) = &classifier {
                classifier.queued();
            }
        };
        Some(DormancyBuild::new(build, clock, move |sealed| {
            let Some((block_hash, written, parked)) = sealed else {
                pool.write().abandon_build(build);
                return;
            };
            if parked.is_empty() {
                SealMerge::start(pool, None, build, parked).seal_alone(block_hash, written);
                signal();
                return;
            }
            // The seal settles the entries the build carried and moves the
            // tip, so no entry the block may satisfy outlives it. The parks
            // merge afterwards on the merger's thread, the build keeping the
            // index until then, so the next build waits on the gate rather
            // than seeing it half merged. The merge starts before the seal, so
            // a seal that panics still ends the build's ownership.
            let merge = SealMerge::start(Arc::clone(&pool), Some(gate), build, parked);
            pool.write().seal_build(build, block_hash, written);
            match merger {
                Some(merger) => merger.run(Box::new(move || {
                    merge.run();
                    signal();
                })),
                None => {
                    merge.run();
                    signal();
                }
            }
        }))
    }
}

impl<Client, S, Evm, T, O> BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: StateProviderFactory + 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction + 'static,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    /// Applies the latest-state balances of `addresses` to the lane stores and
    /// returns the validity transactions they no longer cover. Reorg and drift
    /// reload balances are loaded at an older block than one the state-diff
    /// listener may already have applied, so they are re-read here. If the read
    /// fails, validations in flight are distrusted and the given `accounts`
    /// balances still remove the validity transactions they no longer cover.
    fn apply_latest_lane_balances(
        &self,
        accounts: impl Iterator<Item = (Address, U256)> + Clone,
    ) -> Vec<TxHash> {
        let balances = self.validator().validator().client().latest().and_then(|state| {
            accounts
                .clone()
                .map(|(address, _)| {
                    Ok((address, state.account_balance(&address)?.unwrap_or_default()))
                })
                .collect::<Result<Vec<_>, _>>()
        });
        match balances {
            Ok(balances) => self.apply_lane_balances(balances.into_iter()),
            Err(error) => {
                warn!(error = %error, "failed to read latest balances, distrusting in-flight validations");
                for store in self.lane_stores() {
                    store.pool.write().forget_balances();
                }
                self.validity.pool.read().unaffordable_transactions(accounts)
            }
        }
    }
}

impl<Client, S, Evm, T, O> TransactionPoolExt for BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: StateProviderFactory + 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction + 'static,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    type Block = <TransactionValidationTaskExecutor<BaseTransactionValidator<Client, T, Evm>> as TransactionValidator>::Block;

    fn set_block_info(&self, info: BlockInfo) {
        let fee_guard = self.protocol_fee_update_lock.lock();
        let previous = self.protocol_pool.block_info();
        let jump = info.last_seen_block_number.abs_diff(previous.last_seen_block_number)
            > DEEP_UPDATE_DEPTH;
        let jump_tip = BlockNumHash::new(info.last_seen_block_number, info.last_seen_block_hash);
        let pending_basefee = info.pending_basefee;
        {
            let _admission_guard = self.protocol_admission_lock.lock();
            self.sync_base_fee(pending_basefee);
        }
        #[cfg(test)]
        self.fee_sync_boundary_pause.wait_if_armed();
        self.protocol_pool.set_block_info(info);
        #[cfg(test)]
        self.fee_update_pause.wait_if_armed();
        {
            let _admission_guard = self.protocol_admission_lock.lock();
            self.reanchor_validity_lanes_for_pending_base_fee();
        }
        drop(fee_guard);
        self.protocol_fee_update_released.notify_waiters();
        if jump {
            self.snapshot_validity_jump(jump_tip);
        }
    }

    fn on_canonical_state_change(
        &self,
        update: reth_transaction_pool::CanonicalStateUpdate<'_, Self::Block>,
    ) {
        let block_hash = update.hash();
        let block_number = update.number();
        let parent_hash = alloy_consensus::BlockHeader::parent_hash(update.new_tip.header());
        let mined_transactions = update.mined_transactions.clone();
        let reorg = update.update_kind == PoolUpdateKind::Reorg;
        let previous_block = self.protocol_pool.block_info();
        let non_contiguous_commit = !reorg
            && block_number > previous_block.last_seen_block_number
            && block_number.saturating_sub(previous_block.last_seen_block_number)
                <= DEEP_UPDATE_DEPTH
            && (block_number != previous_block.last_seen_block_number.saturating_add(1)
                || parent_hash != previous_block.last_seen_block_hash);
        let changed_nonces: Vec<(Address, u64)> = update
            .changed_accounts
            .iter()
            .map(|account| (account.address, account.nonce))
            .collect();
        // Acquire the fee-update lock before any other maintenance lock so the
        // order matches validity admission.
        let fee_guard = self.protocol_fee_update_lock.lock();
        // Free mined capacity atomically with admission before the heavier pool
        // maintenance. A mined transaction is already canonical, so it must not
        // hold an admission slot or lane-store capacity that a concurrent
        // admission could count when deciding what to evict. The hashes stay
        // fenced from admission until the next canonical update replaces the fence.
        let mut touched_lanes = Vec::new();
        {
            let mut mined_fence = self.protocol_admission_lock.lock();
            if reorg {
                // Reset the retained window so validity snapshots stay consistent across the reorg.
                self.validity_code_changes.write().forget_code_changes();
            }
            mined_fence.clear();
            mined_fence.extend(mined_transactions.iter().copied());
            for store in self.lane_stores() {
                let mut pool = store.pool.write();
                let pruned = pool.prune_mined(&mined_transactions);
                let mut listeners = store.listeners.write();
                if !pruned.removed.is_empty() {
                    listeners.on_mined(&pruned.removed, block_hash);
                }
                listeners.on_lane_update(&pruned.lanes);
                if std::ptr::eq(store, &self.validity)
                    && (!pruned.removed.is_empty() || !pruned.lanes.discarded.is_empty())
                {
                    let mut validity_guard = self.validity_readmission.write();
                    let mut changed = false;
                    for transaction in &pruned.removed {
                        validity_guard.insert_mined(*transaction.hash(), block_number, block_hash);
                        changed = true;
                    }
                    for transaction in &pruned.lanes.discarded {
                        validity_guard.insert_pending_mined_race(
                            *transaction.hash(),
                            self.validity_horizon(transaction, block_number),
                            block_number,
                        );
                        changed = true;
                    }
                    if changed {
                        self.validity_readmission_non_empty
                            .store(!validity_guard.is_empty(), Ordering::Release);
                    }
                }
                // Lane-store maintenance lock order is pool -> listeners -> guard.
                // Mined hashes are released from the guard below.
                let mut guard = self.guard.write();
                for transaction in &pruned.lanes.discarded {
                    guard.release(transaction.hash());
                }
                // Mined lane transactions moved their channel's canonical nonce past
                // them; a validity lane on the same channel follows that move.
                touched_lanes.extend(pruned.removed.iter().filter_map(|transaction| {
                    Self::lane_id_of(&transaction.transaction)
                        .map(|lane_id| (lane_id, Some(transaction.nonce().saturating_add(1))))
                }));
            }
            // A reorg skips the state-diff listener, so its balances reach the
            // lane stores only here, before any admission can use the old ones.
            // Mined transactions are pruned above and stay out of the removal.
            if reorg {
                let mut unaffordable = self.apply_latest_lane_balances(
                    update
                        .changed_accounts
                        .iter()
                        .map(|account| (account.address, account.balance)),
                );
                unaffordable.retain(|hash| !mined_transactions.contains(hash));
                self.remove_from_stores(
                    unaffordable,
                    RemoveMode::Exact,
                    ValidityDeparture::PendingMinedRace,
                );
            }
            // Channel lanes follow only the sidecar, which is pruned already, so
            // re-anchor them before releasing the lock: a concurrent admission
            // syncing one would otherwise rebase it on the stale cursor and demote
            // its executable transactions. Protocol-nonce lanes follow reth's pool
            // and are re-anchored once its update below has finished, together
            // with that update's account nonces.
            self.sync_validity_lanes(
                touched_lanes.iter().copied().filter(|(lane_id, _)| !lane_id.1.is_zero()),
                false,
            );
            {
                let mut guard = self.guard.write();
                for hash in &mined_transactions {
                    guard.release(hash);
                }
            }
            {
                let mut block_expiry = self.block_expiry.write();
                for hash in &mined_transactions {
                    block_expiry.remove(hash);
                }
            }
            self.sync_base_fee(update.pending_block_base_fee);
        }
        #[cfg(test)]
        self.fee_sync_boundary_pause.wait_if_armed();
        self.protocol_pool.on_canonical_state_change(update);
        let now_ms = {
            let _admission_guard = self.protocol_admission_lock.lock();
            #[cfg(test)]
            self.fee_update_pause.wait_if_armed();
            self.validity
                .pool
                .write()
                .observe_canonical(BlockNumHash::new(block_number, block_hash), reorg);
            // `protocol_pool.on_canonical_state_change` has already advanced the
            // validator's head clock to this block.
            let now_ms = self.validator().validator().block_timestamp_ms();
            // Collect the live snapshot under admission serialization so a
            // concurrent admission cannot land between the snapshot and the
            // guard update.
            let validity_live = self.validity.pool.read();
            let has_live_snapshot = non_contiguous_commit && !validity_live.is_empty();
            if self.validity_readmission_non_empty.load(Ordering::Acquire) || has_live_snapshot {
                let mut validity_guard = self.validity_readmission.write();
                if reorg {
                    validity_guard
                        .reset_headers_to_tip(Some(BlockNumHash::new(block_number, block_hash)));
                } else if non_contiguous_commit {
                    // The snapshotted transactions stay pooled. One that later
                    // leaves on its own stays remembered, because a local
                    // departure keeps an existing entry.
                    let jump_tip = BlockNumHash::new(block_number, block_hash);
                    validity_guard.snapshot_unverified_jump(
                        jump_tip,
                        validity_live.all_transactions_iter().map(|transaction| {
                            (*transaction.hash(), self.validity_horizon(transaction, block_number))
                        }),
                    );
                    validity_guard.reset_headers_to_tip(Some(jump_tip));
                } else {
                    validity_guard.note_commit_header(block_number, block_hash, parent_hash);
                }
                for hash in &mined_transactions {
                    if validity_guard.contains(hash) {
                        validity_guard.insert_mined(*hash, block_number, block_hash);
                    }
                }
                validity_guard.demote_pending_through(block_number);
                self.validity_readmission_non_empty
                    .store(!validity_guard.is_empty(), Ordering::Release);
            }
            drop(validity_live);
            // Expire nonce-free transactions only after the snapshot above, so a
            // non-contiguous commit remembers the validity transactions it
            // expires, as it does those `expire_due` and `expire_by_block` drop.
            for store in self.lane_stores() {
                let mut pool = store.pool.write();
                let expired = pool.remove_expired_nonce_free(now_ms);
                if expired.is_empty() {
                    continue;
                }
                store.listeners.write().on_discarded(&expired);
                if std::ptr::eq(store, &self.validity) {
                    self.record_validity_departures(
                        &expired,
                        ValidityDeparture::Local,
                        block_number,
                    );
                }
                // Lane-store maintenance lock order is pool -> listeners -> guard.
                let mut guard = self.guard.write();
                for transaction in &expired {
                    guard.release(transaction.hash());
                }
            }
            // Reth's update is done and may have dropped transactions without
            // reporting them, so payers at a limit are checked for orphans again.
            self.guard.write().reset_payer_checks();
            let synced_base_fee = self.validity_base_fee.load(Ordering::Acquire);
            let pending_base_fee = self.protocol_pool.block_info().pending_basefee;
            if pending_base_fee != synced_base_fee {
                // Every lane ahead of state is added just below; only fee-drop
                // recheck lanes add to that set here.
                if pending_base_fee < synced_base_fee {
                    let validity = self.validity.pool.read();
                    touched_lanes.extend(
                        validity.lanes_awaiting_base_fee_recheck().map(|lane_id| (lane_id, None)),
                    );
                }
                self.sync_base_fee(pending_base_fee);
                self.validity_base_fee.store(pending_base_fee, Ordering::Release);
            }
            // Re-anchor protocol-nonce validity lanes to the new account nonces,
            // and re-check every lane that relied on a standard pending run the
            // protocol pool may have reshuffled on its own. Fold in the lanes a
            // pending base-fee change can move in the same sync so a commit mixes
            // both targets with max instead of demoting and re-promoting.
            let account_lanes = changed_nonces
                .into_iter()
                .map(|(address, nonce)| ((address, U256::ZERO), Some(nonce)));
            touched_lanes.extend(
                self.validity.pool.read().lanes_ahead_of_state().keys().map(|lane| (*lane, None)),
            );
            if reorg {
                self.sync_validity_lanes(touched_lanes, false);
                self.sync_validity_lanes(account_lanes, true);
            } else {
                touched_lanes.extend(account_lanes);
                self.sync_validity_lanes(touched_lanes, false);
            }
            now_ms
        };
        drop(fee_guard);
        self.protocol_fee_update_released.notify_waiters();
        // Discards on the build path only set the index aside; its
        // transactions become ready again here, outside the admission locks,
        // a chunk per write-lock hold, and the set-aside index is freed once
        // the lock is released. Each chunk unlocks fairly so waiting builds
        // and admissions take the lock before the next chunk.
        let mut restored = None;
        loop {
            let mut validity = self.validity.pool.write();
            if !validity.restore_dormancy(&mut restored) {
                break;
            }
            RwLockWriteGuard::unlock_fair(validity);
        }
        drop(restored);
        self.expire_due(UnixMillis::from_millis(now_ms));
        self.expire_by_block(block_number);
        self.reconcile_guard();
        if !reorg {
            self.settle_validity_finality();
        }
        GuardMetrics::tracked().set(self.guard.read().len() as f64);
        let (validity_transactions, validity_bytes) = self.validity_pool_occupancy();
        ValidityPoolMetrics::record_occupancy(validity_transactions, validity_bytes);
        if self.validity.pool.read().classification_tip().is_some()
            && let Some(classifier) = self.dormancy_classifier()
        {
            classifier.canonical();
        }
    }

    fn update_accounts(&self, accounts: Vec<ChangedAccount>) {
        // Serialize balance invalidation with protocol pre-admission so a
        // dropped reservation cannot be recreated from an older validation
        // snapshot after reth publishes the transaction.
        let _admission_guard = self.protocol_admission_lock.lock();
        let mut dropped = self.apply_latest_lane_balances(
            accounts.iter().map(|account| (account.address, account.balance)),
        );
        let base_fee = self.protocol_pool.block_info().pending_basefee;
        self.release_orphans_before_balance_eviction(
            accounts.iter().map(|account| (account.address, account.balance)),
        );
        {
            let mut guard = self.guard.write();
            for account in &accounts {
                dropped.extend(guard.on_balance_changed(
                    account.address,
                    account.balance,
                    base_fee,
                ));
            }
        }
        let invalidated = self.remove_from_stores(
            dropped,
            RemoveMode::Exact,
            ValidityDeparture::PendingMinedRace,
        );
        GuardMetrics::record_balance_update_invalidations(invalidated.len());
        if !invalidated.is_empty() {
            debug!(count = invalidated.len(), "Base transactions invalidated by balance change");
        }
        let discard_candidates: Vec<_> = accounts
            .iter()
            .flat_map(|account| self.protocol_pool.get_transactions_by_sender(account.address))
            .map(|transaction| *transaction.hash())
            .collect();
        let validity_lanes: Vec<_> = accounts
            .iter()
            .map(|account| ((account.address, U256::ZERO), Some(account.nonce)))
            .collect();
        self.protocol_pool.update_accounts(accounts);
        let discarded: Vec<_> = discard_candidates
            .into_iter()
            .filter(|hash| self.protocol_pool.get(hash).is_none())
            .collect();
        let mut guard = self.guard.write();
        for hash in discarded {
            guard.release(&hash);
        }
        drop(guard);
        // The protocol pool re-sorted these senders' runs and took their
        // reported nonces as-is; validity lanes behind them follow.
        self.sync_validity_lanes(validity_lanes, true);
    }

    fn delete_blob(&self, tx: B256) {
        self.protocol_pool.delete_blob(tx)
    }

    fn delete_blobs(&self, txs: Vec<B256>) {
        self.protocol_pool.delete_blobs(txs)
    }

    fn cleanup_blobs(&self) {
        self.protocol_pool.cleanup_blobs()
    }
}

#[derive(Debug)]
/// Event listeners for transactions in a lane store.
///
/// Bounded listeners follow reth's listener semantics: a listener whose channel is full misses
/// that event but stays subscribed, and is removed only once its receiver is dropped.
struct SidecarListeners<T: BasePooledTx> {
    by_hash: HashMap<TxHash, Vec<mpsc::UnboundedSender<TransactionEvent>>>,
    all_events: Vec<mpsc::Sender<FullTransactionEvent<T>>>,
    pending_all: Vec<mpsc::Sender<TxHash>>,
    pending_propagate: Vec<mpsc::Sender<TxHash>>,
    new_all: Vec<mpsc::Sender<NewTransactionEvent<T>>>,
    new_propagate: Vec<mpsc::Sender<NewTransactionEvent<T>>>,
}

impl<T: BasePooledTx> Default for SidecarListeners<T> {
    fn default() -> Self {
        Self {
            by_hash: HashMap::new(),
            all_events: Vec::new(),
            pending_all: Vec::new(),
            pending_propagate: Vec::new(),
            new_all: Vec::new(),
            new_propagate: Vec::new(),
        }
    }
}

impl<T: BasePooledTx> SidecarListeners<T> {
    fn subscribe_hash(
        &mut self,
        tx_hash: TxHash,
    ) -> (TransactionEvents, mpsc::UnboundedSender<TransactionEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        self.by_hash.entry(tx_hash).or_default().push(tx.clone());
        (TransactionEvents::new(tx_hash, rx), tx)
    }

    fn unsubscribe_hash_listener(
        &mut self,
        tx_hash: &TxHash,
        listener: &mpsc::UnboundedSender<TransactionEvent>,
    ) {
        let Some(listeners) = self.by_hash.get_mut(tx_hash) else {
            return;
        };
        listeners.retain(|candidate| !candidate.same_channel(listener));
        if listeners.is_empty() {
            self.by_hash.remove(tx_hash);
        }
    }

    fn subscribe_all(&mut self) -> AllTransactionsEvents<T> {
        let (tx, rx) = mpsc::channel(SIDE_CAR_EVENT_CHANNEL_SIZE);
        self.all_events.push(tx);
        AllTransactionsEvents::new(rx)
    }

    fn subscribe_pending(&mut self, kind: TransactionListenerKind) -> mpsc::Receiver<TxHash> {
        let (tx, rx) = mpsc::channel(SIDE_CAR_EVENT_CHANNEL_SIZE);
        if kind.is_propagate_only() {
            self.pending_propagate.push(tx);
        } else {
            self.pending_all.push(tx);
        }
        rx
    }

    fn subscribe_new_transactions(
        &mut self,
        kind: TransactionListenerKind,
    ) -> mpsc::Receiver<NewTransactionEvent<T>> {
        let (tx, rx) = mpsc::channel(SIDE_CAR_EVENT_CHANNEL_SIZE);
        if kind.is_propagate_only() {
            self.new_propagate.push(tx);
        } else {
            self.new_all.push(tx);
        }
        rx
    }

    fn on_inserted(&mut self, pool: &TwoDNoncePool<T>, outcome: &InsertOutcome<T>) {
        let hash = outcome.outcome.hash;
        let Some(transaction) = pool.get(&hash) else {
            return;
        };

        if let Some(replaced) = &outcome.replaced {
            self.on_replaced(std::slice::from_ref(replaced), hash);
        }

        match &outcome.outcome.state {
            AddedTransactionState::Pending => {
                self.broadcast_pending_transaction(&transaction);
            }
            AddedTransactionState::Queued(reason) => {
                self.broadcast_hash_event(&hash, TransactionEvent::Queued);
                self.broadcast_all(FullTransactionEvent::Queued(hash, Some(reason.clone())));
                self.broadcast_new(NewTransactionEvent { subpool: SubPool::Queued, transaction });
            }
        }

        self.on_lane_moved(&outcome.anchor);
        for promoted in &outcome.promoted {
            self.broadcast_pending_transaction(promoted);
        }
    }

    /// Publishes that `replaced_by` superseded each of `transactions`.
    fn on_replaced(&mut self, transactions: &[Arc<ValidPoolTransaction<T>>], replaced_by: TxHash) {
        for transaction in transactions {
            self.broadcast_hash_event(transaction.hash(), TransactionEvent::Replaced(replaced_by));
            self.broadcast_all(FullTransactionEvent::Replaced {
                transaction: Arc::clone(transaction),
                replaced_by,
            });
        }
    }

    /// Publishes a lane cursor move: removed transactions are discarded, and
    /// the rest of the lane is re-announced where its subpool changed.
    fn on_lane_update(&mut self, update: &LaneUpdate<T>) {
        self.on_discarded(&update.discarded);
        self.on_lane_moved(update);
    }

    fn on_lane_moved(&mut self, update: &LaneUpdate<T>) {
        for promoted in &update.promoted {
            self.broadcast_pending_transaction(promoted);
        }
        for queued in &update.queued {
            let hash = *queued.hash();
            self.broadcast_hash_event(&hash, TransactionEvent::Queued);
            self.broadcast_all(FullTransactionEvent::Queued(hash, Some(QueuedReason::NonceGap)));
        }
    }

    fn on_mined(&mut self, transactions: &[Arc<ValidPoolTransaction<T>>], block_hash: B256) {
        for transaction in transactions {
            let hash = *transaction.hash();
            self.broadcast_hash_event(&hash, TransactionEvent::Mined(block_hash));
            self.broadcast_all(FullTransactionEvent::Mined { tx_hash: hash, block_hash });
        }
    }

    fn on_discarded(&mut self, transactions: &[Arc<ValidPoolTransaction<T>>]) {
        for transaction in transactions {
            let hash = *transaction.hash();
            self.broadcast_hash_event(&hash, TransactionEvent::Discarded);
            self.broadcast_all(FullTransactionEvent::Discarded(hash));
        }
    }

    fn broadcast_hash_event(&mut self, tx_hash: &TxHash, event: TransactionEvent) {
        let Some(listeners) = self.by_hash.get_mut(tx_hash) else {
            return;
        };
        listeners.retain(|listener| listener.send(event.clone()).is_ok() && !event.is_final());
        if listeners.is_empty() {
            self.by_hash.remove(tx_hash);
        }
    }

    fn broadcast_all(&mut self, event: FullTransactionEvent<T>) {
        Self::send_to_open(&mut self.all_events, &event);
    }

    fn broadcast_pending_transaction(&mut self, transaction: &Arc<ValidPoolTransaction<T>>) {
        let hash = *transaction.hash();
        self.broadcast_hash_event(&hash, TransactionEvent::Pending);
        self.broadcast_all(FullTransactionEvent::Pending(hash));
        self.broadcast_pending(transaction);
        self.broadcast_new(NewTransactionEvent::pending(Arc::clone(transaction)));
    }

    fn broadcast_pending(&mut self, transaction: &Arc<ValidPoolTransaction<T>>) {
        let hash = *transaction.hash();
        Self::send_to_open(&mut self.pending_all, &hash);
        if transaction.propagate {
            Self::send_to_open(&mut self.pending_propagate, &hash);
        }
    }

    fn broadcast_new(&mut self, event: NewTransactionEvent<T>) {
        Self::send_to_open(&mut self.new_all, &event);
        if event.transaction.propagate {
            Self::send_to_open(&mut self.new_propagate, &event);
        }
    }

    /// Sends `item` to every listener without waiting, dropping only listeners whose receiver is
    /// gone.
    ///
    /// A full channel drops the item but keeps the listener: a consumer that falls behind for a
    /// while must not lose its subscription for good, since a merged listener stays open on the
    /// protocol side and the consumer would never learn that sidecar events stopped.
    fn send_to_open<I: Clone>(listeners: &mut Vec<mpsc::Sender<I>>, item: &I) {
        listeners.retain(|listener| {
            !matches!(listener.try_send(item.clone()), Err(TrySendError::Closed(_)))
        });
    }
}

fn merge_receivers<T: Send + 'static>(
    mut left: mpsc::Receiver<T>,
    mut right: mpsc::Receiver<T>,
) -> mpsc::Receiver<T> {
    let (tx, rx) = mpsc::channel(SIDE_CAR_EVENT_CHANNEL_SIZE);
    spawn(async move {
        let mut left_open = true;
        let mut right_open = true;
        while left_open || right_open {
            tokio::select! {
                item = left.recv(), if left_open => match item {
                    Some(item) => {
                        if tx.send(item).await.is_err() {
                            break;
                        }
                    }
                    None => left_open = false,
                },
                item = right.recv(), if right_open => match item {
                    Some(item) => {
                        if tx.send(item).await.is_err() {
                            break;
                        }
                    }
                    None => right_open = false,
                }
            }
        }
    });
    rx
}

fn pooled_element<T: BasePooledTx>(
    transaction: &Arc<ValidPoolTransaction<T>>,
) -> Option<(<T as PoolTransaction>::Pooled, usize)> {
    transaction
        .transaction
        .clone()
        .try_into_pooled()
        .ok()
        .map(|recovered| recovered.into_parts().0)
        .map(|pooled| (pooled, transaction.encoded_length()))
}

#[cfg(test)]
pub use tests::{FinalizedIntegrationPool, FinalizedMockProvider, MockProvider};

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        ops::{RangeBounds, RangeInclusive},
        time::{Duration, Instant},
    };

    use alloy_consensus::{
        SignableTransaction, Transaction, TxEip1559, TxEip7702,
        transaction::{Recovered, SignerRecoverable},
    };
    use alloy_eips::{
        BlockHashOrNumber, BlockId, BlockNumHash, BlockNumberOrTag,
        eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M, eip2718::Encodable2718, eip7702::Authorization,
    };
    use alloy_primitives::{Bytes, TxKind, U256};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_chains::ChainConfig;
    use base_common_consensus::{
        AccountChange, BaseBlock, BasePooledTransaction as ConsensusPooledTransaction,
        BasePrimitives, BaseTransactionSigned, BaseTxEnvelope, Call, Delegation, Predeploys,
        TxBase, TxBaseConstants, TxBaseSigned, TxDeposit,
    };
    use base_common_evm::BaseSpecId;
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_observability_events::{TransactionEventCapture, TransactionEventType};
    use base_test_utils::build_test_genesis_everest;
    use futures::{FutureExt, StreamExt, future::join_all};
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use reth_chain_state::ExecutedBlock;
    use reth_chainspec::ChainInfo;
    use reth_db_api::models::StoredBlockBodyIndices;
    use reth_execution_types::RecoveredBlockAndExecutionOutput;
    use reth_primitives_traits::{
        InMemorySize, RecoveredBlock, SealedBlock, SealedHeader,
        transaction::error::InvalidTransactionError,
    };
    use reth_provider::{
        BlockBodyIndicesProvider, BlockHashReader, BlockIdReader, BlockNumReader, BlockReader,
        BlockReaderIdExt, BlockSource, ChainSpecProvider, HeaderProvider, ProviderResult,
        ReceiptProvider, ReceiptProviderIdExt, StateProviderBox, StateProviderFactory,
        TransactionVariant, TransactionsProvider,
        test_utils::{ExtendedAccount, MockEthProvider},
    };
    use reth_storage_api::AccountReader;
    use reth_tasks::Runtime;
    use reth_transaction_pool::{
        BatchTxProcessor, BatchTxRequest, CanonicalStateUpdate, PoolConfig, PoolUpdateKind,
        PriceBumpConfig, SubPoolLimit, TransactionOrigin,
        blobstore::InMemoryBlobStore,
        error::{Eip7702PoolTransactionError, InvalidPoolTransactionError, PoolErrorKind},
        identifier::TransactionId,
        validate::EthTransactionValidatorBuilder,
    };
    use tokio::sync::oneshot;

    use super::*;
    use crate::{
        BaseL1BlockInfo, BaseOrdering, BasePooledTransaction, BuilderApiImpl, BuilderApiServer,
        BuilderBuildTarget, BuilderHead, BuilderHeadError, DEFAULT_MAX_VALIDITY_PREDICATES,
        LimitClass, MockBuilderHead, NoExtensions, TransactionValidity, ValidatedTransaction,
        ValidityOperator, ValidityPredicate, WatchSet, is_already_imported_rejection,
        two_d_nonce_pool::RECENT_BALANCE_BATCHES,
    };

    fn test_chain_id() -> u64 {
        ChainConfig::mainnet().chain_id
    }

    fn signer() -> PrivateKeySigner {
        PrivateKeySigner::random()
    }

    #[test]
    fn account_state_diff_derives_only_exact_invalidation_keys() {
        let address = Address::repeat_byte(7);
        let slot = B256::repeat_byte(8);
        let diff = AccountStateDiff {
            address,
            balance: Some(U256::from(1)),
            nonce: Some(3),
            code_changed: true,
            changed_slots: vec![(slot, U256::from(9))],
        };
        let (mut keys, mut advances) = (Vec::new(), Vec::new());
        diff.push_exact_keys(&mut keys);
        diff.push_nonce_advances(&mut advances);
        assert_eq!(
            keys,
            vec![InvalidationKey::CodeHash(address), InvalidationKey::Slot { address, slot }]
        );
        assert_eq!(advances, vec![(InvalidationKey::ProtocolNonce(address), 3)]);

        let nonce_manager = AccountStateDiff {
            address: NonceManagerStorage::ADDRESS,
            changed_slots: vec![(slot, U256::from(9))],
            ..Default::default()
        };
        let (mut keys, mut advances) = (Vec::new(), Vec::new());
        nonce_manager.push_exact_keys(&mut keys);
        nonce_manager.push_nonce_advances(&mut advances);
        assert!(keys.is_empty());
        assert_eq!(
            advances,
            vec![(InvalidationKey::Slot { address: NonceManagerStorage::ADDRESS, slot }, 9)]
        );
    }

    #[test]
    fn nonce_free_sidecar_builds_guard_admission() {
        let signer = signer();
        let transaction = signed_nonce_free_tx(&signer, 10, 1_000);
        let address = signer.address();
        transaction.set_watch_set(WatchSet::new().watch(InvalidationKey::ProtocolNonce(address)));
        transaction.set_limit_class(LimitClass {
            sender: address,
            payer: address,
            classification_generation: 0,
            payer_allowlisted: false,
            payer_balance: U256::from(1_000_000),
            max_cost: U256::from(1_000),
        });

        let admission =
            IntegrationPool::admission_for(&transaction).expect("Base transaction admission");
        assert_eq!(admission.hash, *transaction.hash());
        assert_eq!(admission.sender, address);
    }

    fn signed_channel_tx(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce_sequence: u64,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        signed_base_tx(signer, nonce_key, nonce_sequence, 0, max_fee_per_gas, 50_000)
    }

    /// Tips its whole fee cap, so a full store evicts the lowest fee cap first.
    fn signed_base_tx(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce_sequence: u64,
        valid_before: u64,
        max_fee_per_gas: u128,
        gas_limit: u64,
    ) -> BasePooledTransaction {
        let tx = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key,
            nonce_sequence,
            valid_after: 0,
            valid_before,
            max_priority_fee_per_gas: max_fee_per_gas,
            max_fee_per_gas,
            gas_limit,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: None,
        };
        sign_eoa_base_tx(signer, tx)
    }

    fn sign_eoa_base_tx(signer: &PrivateKeySigner, tx: TxBase) -> BasePooledTransaction {
        let signature = signer.sign_hash_sync(&tx.sender_signature_hash()).unwrap();
        let signed =
            TxBaseSigned::new(tx, Bytes::from(signature.as_bytes().to_vec()), Bytes::new());
        let pooled = ConsensusPooledTransaction::Base(signed);
        BasePooledTransaction::from_pooled(Recovered::new_unchecked(pooled, signer.address()))
    }

    fn sponsored_eoa_base_tx(
        signer: &PrivateKeySigner,
        payer: &PrivateKeySigner,
        nonce_key: U256,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        let tx = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key,
            nonce_sequence: 0,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas,
            gas_limit: 1_000_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: Some(payer.address()),
        };
        sign_sponsored_base_tx(signer, payer, tx)
    }

    fn sign_sponsored_base_tx(
        signer: &PrivateKeySigner,
        payer: &PrivateKeySigner,
        tx: TxBase,
    ) -> BasePooledTransaction {
        let sender_auth = signer.sign_hash_sync(&tx.sender_signature_hash()).unwrap();
        let payer_sig = payer.sign_hash_sync(&tx.payer_signature_hash(signer.address())).unwrap();
        let mut payer_auth = TxBaseConstants::K1_AUTHENTICATOR.to_vec();
        payer_auth.extend_from_slice(&payer_sig.as_bytes());
        let signed = TxBaseSigned::new(
            tx,
            Bytes::from(sender_auth.as_bytes().to_vec()),
            Bytes::from(payer_auth),
        );
        let pooled = ConsensusPooledTransaction::Base(signed);
        BasePooledTransaction::from_pooled(Recovered::new_unchecked(pooled, signer.address()))
    }

    fn signed_nonce_free_tx(
        signer: &PrivateKeySigner,
        expiry: u64,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        signed_base_tx(signer, TxBaseConstants::NONCE_KEY_MAX, 0, expiry, max_fee_per_gas, 50_000)
    }

    fn valid_pool_transaction(
        transaction: BasePooledTransaction,
    ) -> ValidPoolTransaction<BasePooledTransaction> {
        ValidPoolTransaction {
            transaction_id: TransactionId::new(0u64.into(), transaction.nonce()),
            transaction,
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        }
    }

    #[tokio::test]
    async fn hash_subscriber_receives_initial_pending_event_for_new_sidecar_transaction() {
        let mut nonce_pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let mut listeners = SidecarListeners::default();
        let signer = signer();

        let transaction =
            valid_pool_transaction(signed_channel_tx(&signer, U256::from(1), 0, 1_000));
        let hash = *transaction.hash();

        let mut events = listeners.subscribe_hash(hash).0;
        let outcome = nonce_pool.insert_validated(transaction, 0).unwrap();
        listeners.on_inserted(&nonce_pool, &outcome);

        assert!(matches!(events.next().await, Some(TransactionEvent::Pending)));
    }

    #[tokio::test]
    async fn gap_fill_broadcasts_pending_for_promoted_sidecar_transaction() {
        let mut nonce_pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let mut listeners = SidecarListeners::default();
        let signer = signer();

        let first = valid_pool_transaction(signed_channel_tx(&signer, U256::from(1), 0, 1_000));
        let queued = valid_pool_transaction(signed_channel_tx(&signer, U256::from(1), 2, 800));
        let queued_hash = *queued.hash();
        let middle = valid_pool_transaction(signed_channel_tx(&signer, U256::from(1), 1, 900));
        let middle_hash = *middle.hash();

        nonce_pool.insert_validated(first, 0).unwrap();
        nonce_pool.insert_validated(queued, 0).unwrap();

        let mut pending = listeners.subscribe_pending(TransactionListenerKind::All);
        let mut queued_events = listeners.subscribe_hash(queued_hash).0;

        let outcome = nonce_pool.insert_validated(middle, 0).unwrap();
        listeners.on_inserted(&nonce_pool, &outcome);

        assert_eq!(pending.recv().await, Some(middle_hash));
        assert_eq!(pending.recv().await, Some(queued_hash));
        assert!(matches!(queued_events.next().await, Some(TransactionEvent::Pending)));
    }

    #[tokio::test]
    async fn discarded_sidecar_transaction_broadcasts_terminal_events() {
        let mut listeners = SidecarListeners::default();
        let signer = signer();
        let transaction =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(2), 0, 1_000)));
        let hash = *transaction.hash();

        let mut hash_events = listeners.subscribe_hash(hash).0;
        let mut all_events = listeners.subscribe_all();

        listeners.on_discarded(&[transaction]);

        assert!(matches!(hash_events.next().await, Some(TransactionEvent::Discarded)));
        assert!(
            matches!(all_events.next().await, Some(FullTransactionEvent::Discarded(event_hash)) if event_hash == hash)
        );
    }

    #[tokio::test]
    async fn nonce_free_replacement_notifies_old_hash_and_keeps_new_pending() {
        let mut nonce_pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let mut listeners = SidecarListeners::default();
        let signer = signer();
        let original = valid_pool_transaction(signed_nonce_free_tx(&signer, 10, 1_000));
        let replacement = valid_pool_transaction(signed_nonce_free_tx(&signer, 10, 1_250));
        let original_hash = *original.hash();
        let replacement_hash = *replacement.hash();
        let mut original_events = listeners.subscribe_hash(original_hash).0;
        let mut replacement_events = listeners.subscribe_hash(replacement_hash).0;

        let original_outcome = nonce_pool.insert_validated(original, 0).unwrap();
        listeners.on_inserted(&nonce_pool, &original_outcome);
        assert!(matches!(original_events.next().await, Some(TransactionEvent::Pending)));

        let replacement_outcome = nonce_pool.insert_validated(replacement, 0).unwrap();
        listeners.on_inserted(&nonce_pool, &replacement_outcome);

        assert!(
            matches!(original_events.next().await, Some(TransactionEvent::Replaced(hash)) if hash == replacement_hash)
        );
        assert!(matches!(replacement_events.next().await, Some(TransactionEvent::Pending)));
        assert!(nonce_pool.get(&original_hash).is_none());
        assert!(nonce_pool.get(&replacement_hash).is_some());
    }

    type IntegrationPool = BaseTransactionPool<
        MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
        InMemoryBlobStore,
        BaseEvmConfig,
    >;

    /// Realistic wall clock the integration pool starts at (Unix seconds), so
    /// millisecond `valid_before` bounds are compared against a representative
    /// `block.timestamp * 1000` rather than the epoch.
    const INTEGRATION_POOL_NOW_SECS: u64 = 1_700_000_000;
    /// [`INTEGRATION_POOL_NOW_SECS`] expressed in milliseconds.
    const INTEGRATION_POOL_NOW_MS: u64 = INTEGRATION_POOL_NOW_SECS * 1_000;

    fn build_integration_pool()
    -> (IntegrationPool, MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>) {
        build_integration_pool_at(PoolConfig::default(), false)
    }

    fn build_integration_pool_with_config(
        config: PoolConfig,
    ) -> (IntegrationPool, MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>) {
        build_integration_pool_at(config, false)
    }

    /// [`build_integration_pool`] charging the L1 data and operator fees of
    /// [`ISTHMUS_L1_INFO_CALLDATA`].
    fn build_integration_pool_with_l1_fees()
    -> (IntegrationPool, MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>) {
        build_integration_pool_at(PoolConfig::default(), true)
    }

    /// Operator pool policies the node passes to the validator.
    struct PoolPolicies {
        block_gas_limit: u64,
        max_tx_gas_limit: Option<u64>,
        minimum_priority_fee: Option<u128>,
        tx_fee_cap: u128,
        allowlisted_payers: Vec<Address>,
    }

    impl Default for PoolPolicies {
        /// The validator builder's defaults.
        fn default() -> Self {
            Self {
                block_gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                max_tx_gas_limit: None,
                minimum_priority_fee: None,
                tx_fee_cap: 1_000_000_000_000_000_000,
                allowlisted_payers: Vec::new(),
            }
        }
    }

    /// [`build_integration_pool`] with the given operator pool policies.
    fn build_integration_pool_with_policies(
        policies: PoolPolicies,
    ) -> (IntegrationPool, MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>) {
        build_integration_pool_full(PoolConfig::default(), false, policies)
    }

    fn build_integration_pool_at(
        config: PoolConfig,
        l1_fees: bool,
    ) -> (IntegrationPool, MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>) {
        build_integration_pool_full(config, l1_fees, PoolPolicies::default())
    }

    fn build_integration_pool_full(
        config: PoolConfig,
        l1_fees: bool,
        policies: PoolPolicies,
    ) -> (IntegrationPool, MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>) {
        let mut genesis = build_test_genesis_everest();
        genesis.config.chain_id = test_chain_id();
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis));
        let client = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_genesis_block();
        let evm_config = BaseEvmConfig::base(Arc::clone(&chain_spec));
        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(client.clone(), evm_config)
            .no_shanghai()
            .no_cancun()
            .set_block_gas_limit(policies.block_gas_limit)
            .with_max_tx_gas_limit(policies.max_tx_gas_limit)
            .with_minimum_priority_fee(policies.minimum_priority_fee)
            .set_tx_fee_cap(policies.tx_fee_cap)
            .build_with_tasks(Runtime::test(), blob_store.clone())
            .map(|inner| {
                // Seed a realistic wall clock so millisecond-scale nonce-free
                // `valid_before` bounds evaluate against a representative `now`
                // (default is timestamp 0, where no future ms bound is reachable).
                // Reuse the same seam the live head uses: `update_l1_block_info`
                // with no transactions stores only the header timestamp and leaves the
                // L1 block info untouched, so the harness shares the one admission
                // clock writer rather than a second, unsynchronized setter.
                let validator =
                    BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default())
                        .require_l1_data_gas_fee(l1_fees)
                        .with_max_tx_gas_limit(policies.max_tx_gas_limit)
                        .with_allowlisted_payers(policies.allowlisted_payers.iter().copied());
                let header = alloy_consensus::Header {
                    timestamp: INTEGRATION_POOL_NOW_SECS,
                    ..Default::default()
                };
                if l1_fees {
                    validator.update_l1_block_info(&header, &[l1_info_deposit()]);
                } else {
                    validator.update_l1_block_info::<_, TxEip1559>(&header, &[]);
                }
                validator
            });
        let ordering = BaseOrdering::default();
        let pool = Pool::new(validator, ordering.clone(), blob_store, config);
        (BaseTransactionPool::new(pool, ordering).with_guard_limits(GuardLimits::default()), client)
    }

    /// Mock execution provider backing integration test fixtures.
    pub type MockProvider = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;

    /// [`MockEthProvider`] with a configurable finalized block for testing hash-anchored
    /// finality settlement through the pool's public canonical-update path.
    #[derive(Clone, Debug)]
    pub struct FinalizedMockProvider {
        inner: MockProvider,
        finalized: Arc<parking_lot::RwLock<Option<BlockNumHash>>>,
        block_hash_lookups: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FinalizedMockProvider {
        fn new(inner: MockProvider) -> Self {
            Self {
                inner,
                finalized: Arc::new(parking_lot::RwLock::new(None)),
                block_hash_lookups: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }

        fn inner(&self) -> &MockProvider {
            &self.inner
        }

        fn set_finalized(&self, finalized: BlockNumHash) {
            *self.finalized.write() = Some(finalized);
        }

        fn block_hash_lookups(&self) -> usize {
            self.block_hash_lookups.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl BlockHashReader for FinalizedMockProvider {
        fn block_hash(&self, number: u64) -> ProviderResult<Option<B256>> {
            self.block_hash_lookups.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.block_hash(number)
        }

        fn canonical_hashes_range(&self, start: u64, end: u64) -> ProviderResult<Vec<B256>> {
            self.inner.canonical_hashes_range(start, end)
        }
    }

    impl BlockNumReader for FinalizedMockProvider {
        fn chain_info(&self) -> ProviderResult<ChainInfo> {
            self.inner.chain_info()
        }

        fn best_block_number(&self) -> ProviderResult<u64> {
            self.inner.best_block_number()
        }

        fn last_block_number(&self) -> ProviderResult<u64> {
            self.inner.last_block_number()
        }

        fn block_number(&self, hash: B256) -> ProviderResult<Option<u64>> {
            self.inner.block_number(hash)
        }
    }

    impl BlockIdReader for FinalizedMockProvider {
        fn pending_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
            self.inner.pending_block_num_hash()
        }

        fn safe_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
            self.inner.safe_block_num_hash()
        }

        fn finalized_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
            Ok(*self.finalized.read())
        }
    }

    impl ChainSpecProvider for FinalizedMockProvider {
        type ChainSpec = Arc<BaseChainSpec>;

        fn chain_spec(&self) -> Arc<Self::ChainSpec> {
            self.inner.chain_spec()
        }
    }

    impl HeaderProvider for FinalizedMockProvider {
        type Header = <MockProvider as HeaderProvider>::Header;

        fn header(&self, block_hash: B256) -> ProviderResult<Option<Self::Header>> {
            self.inner.header(block_hash)
        }

        fn header_by_number(&self, num: u64) -> ProviderResult<Option<Self::Header>> {
            self.inner.header_by_number(num)
        }

        fn headers_range(&self, range: impl RangeBounds<u64>) -> ProviderResult<Vec<Self::Header>> {
            self.inner.headers_range(range)
        }

        fn sealed_header(&self, number: u64) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
            self.inner.sealed_header(number)
        }

        fn sealed_headers_while(
            &self,
            range: impl RangeBounds<u64>,
            predicate: impl FnMut(&SealedHeader<Self::Header>) -> bool,
        ) -> ProviderResult<Vec<SealedHeader<Self::Header>>> {
            self.inner.sealed_headers_while(range, predicate)
        }
    }

    impl BlockBodyIndicesProvider for FinalizedMockProvider {
        fn block_body_indices(&self, num: u64) -> ProviderResult<Option<StoredBlockBodyIndices>> {
            self.inner.block_body_indices(num)
        }

        fn block_body_indices_range(
            &self,
            range: RangeInclusive<u64>,
        ) -> ProviderResult<Vec<StoredBlockBodyIndices>> {
            self.inner.block_body_indices_range(range)
        }
    }

    impl TransactionsProvider for FinalizedMockProvider {
        type Transaction = <MockProvider as TransactionsProvider>::Transaction;

        fn transaction_id(&self, tx_hash: TxHash) -> ProviderResult<Option<u64>> {
            self.inner.transaction_id(tx_hash)
        }

        fn transaction_by_id(&self, id: u64) -> ProviderResult<Option<Self::Transaction>> {
            self.inner.transaction_by_id(id)
        }

        fn transaction_by_id_unhashed(&self, id: u64) -> ProviderResult<Option<Self::Transaction>> {
            self.inner.transaction_by_id_unhashed(id)
        }

        fn transaction_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Transaction>> {
            self.inner.transaction_by_hash(hash)
        }

        fn transaction_by_hash_with_meta(
            &self,
            hash: TxHash,
        ) -> ProviderResult<
            Option<(Self::Transaction, alloy_consensus::transaction::TransactionMeta)>,
        > {
            self.inner.transaction_by_hash_with_meta(hash)
        }

        fn transactions_by_block(
            &self,
            id: BlockHashOrNumber,
        ) -> ProviderResult<Option<Vec<Self::Transaction>>> {
            self.inner.transactions_by_block(id)
        }

        fn transactions_by_block_range(
            &self,
            range: impl RangeBounds<u64>,
        ) -> ProviderResult<Vec<Vec<Self::Transaction>>> {
            self.inner.transactions_by_block_range(range)
        }

        fn transactions_by_tx_range(
            &self,
            range: impl RangeBounds<u64>,
        ) -> ProviderResult<Vec<Self::Transaction>> {
            self.inner.transactions_by_tx_range(range)
        }

        fn senders_by_tx_range(
            &self,
            range: impl RangeBounds<u64>,
        ) -> ProviderResult<Vec<Address>> {
            self.inner.senders_by_tx_range(range)
        }

        fn transaction_sender(&self, id: u64) -> ProviderResult<Option<Address>> {
            self.inner.transaction_sender(id)
        }
    }

    impl ReceiptProvider for FinalizedMockProvider {
        type Receipt = <MockProvider as ReceiptProvider>::Receipt;

        fn receipt(&self, id: u64) -> ProviderResult<Option<Self::Receipt>> {
            self.inner.receipt(id)
        }

        fn receipt_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Receipt>> {
            self.inner.receipt_by_hash(hash)
        }

        fn receipts_by_block(
            &self,
            block: BlockHashOrNumber,
        ) -> ProviderResult<Option<Vec<Self::Receipt>>> {
            self.inner.receipts_by_block(block)
        }

        fn receipts_by_tx_range(
            &self,
            range: impl RangeBounds<u64>,
        ) -> ProviderResult<Vec<Self::Receipt>> {
            self.inner.receipts_by_tx_range(range)
        }

        fn receipts_by_block_range(
            &self,
            block_range: RangeInclusive<u64>,
        ) -> ProviderResult<Vec<Vec<Self::Receipt>>> {
            self.inner.receipts_by_block_range(block_range)
        }
    }

    impl ReceiptProviderIdExt for FinalizedMockProvider {}

    impl BlockReader for FinalizedMockProvider {
        type Block = <MockProvider as BlockReader>::Block;

        fn find_block_by_hash(
            &self,
            hash: B256,
            source: BlockSource,
        ) -> ProviderResult<Option<Self::Block>> {
            self.inner.find_block_by_hash(hash, source)
        }

        fn block(&self, id: BlockHashOrNumber) -> ProviderResult<Option<Self::Block>> {
            self.inner.block(id)
        }

        fn pending_block(&self) -> ProviderResult<Option<Arc<RecoveredBlock<Self::Block>>>> {
            self.inner.pending_block()
        }

        fn pending_block_and_receipts(
            &self,
        ) -> ProviderResult<Option<RecoveredBlockAndExecutionOutput<Self::Block, Self::Receipt>>>
        {
            self.inner.pending_block_and_receipts()
        }

        fn recovered_block(
            &self,
            id: BlockHashOrNumber,
            transaction_kind: TransactionVariant,
        ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
            self.inner.recovered_block(id, transaction_kind)
        }

        fn sealed_block_with_senders(
            &self,
            id: BlockHashOrNumber,
            transaction_kind: TransactionVariant,
        ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
            self.inner.sealed_block_with_senders(id, transaction_kind)
        }

        fn block_range(&self, range: RangeInclusive<u64>) -> ProviderResult<Vec<Self::Block>> {
            self.inner.block_range(range)
        }

        fn block_with_senders_range(
            &self,
            range: RangeInclusive<u64>,
        ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
            self.inner.block_with_senders_range(range)
        }

        fn recovered_block_range(
            &self,
            range: RangeInclusive<u64>,
        ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
            self.inner.recovered_block_range(range)
        }

        fn block_by_transaction_id(&self, id: u64) -> ProviderResult<Option<u64>> {
            self.inner.block_by_transaction_id(id)
        }
    }

    impl BlockReaderIdExt for FinalizedMockProvider {
        fn block_by_id(&self, id: BlockId) -> ProviderResult<Option<Self::Block>> {
            self.inner.block_by_id(id)
        }

        fn sealed_header_by_id(
            &self,
            id: BlockId,
        ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
            self.inner.sealed_header_by_id(id)
        }

        fn header_by_id(&self, id: BlockId) -> ProviderResult<Option<Self::Header>> {
            self.inner.header_by_id(id)
        }
    }

    impl StateProviderFactory for FinalizedMockProvider {
        type Primitives = BasePrimitives;

        fn latest(&self) -> ProviderResult<StateProviderBox> {
            self.inner.latest()
        }

        fn state_with_block_appended(
            &self,
            parent_hash: B256,
            block: ExecutedBlock<BasePrimitives>,
        ) -> ProviderResult<StateProviderBox> {
            self.inner.state_with_block_appended(parent_hash, block)
        }

        fn state_by_block_number_or_tag(
            &self,
            number_or_tag: BlockNumberOrTag,
        ) -> ProviderResult<StateProviderBox> {
            self.inner.state_by_block_number_or_tag(number_or_tag)
        }

        fn history_by_block_number(&self, block: u64) -> ProviderResult<StateProviderBox> {
            self.inner.history_by_block_number(block)
        }

        fn history_by_block_hash(&self, block: B256) -> ProviderResult<StateProviderBox> {
            self.inner.history_by_block_hash(block)
        }

        fn state_by_block_hash(&self, block: B256) -> ProviderResult<StateProviderBox> {
            self.inner.state_by_block_hash(block)
        }

        fn pending(&self) -> ProviderResult<StateProviderBox> {
            self.inner.pending()
        }

        fn pending_state_by_hash(
            &self,
            block_hash: B256,
        ) -> ProviderResult<Option<StateProviderBox>> {
            self.inner.pending_state_by_hash(block_hash)
        }

        fn maybe_pending(&self) -> ProviderResult<Option<StateProviderBox>> {
            self.inner.maybe_pending()
        }
    }

    /// Pool fixture backed by [`FinalizedMockProvider`] for canonical-update tests.
    pub type FinalizedIntegrationPool =
        BaseTransactionPool<FinalizedMockProvider, InMemoryBlobStore, BaseEvmConfig>;

    fn build_finalized_integration_pool() -> (FinalizedIntegrationPool, FinalizedMockProvider) {
        let mut genesis = build_test_genesis_everest();
        genesis.config.chain_id = test_chain_id();
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis));
        let inner = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_genesis_block();
        let client = FinalizedMockProvider::new(inner);
        let evm_config = BaseEvmConfig::base(Arc::clone(&chain_spec));
        let blob_store = InMemoryBlobStore::default();
        let policies = PoolPolicies::default();
        let validator = EthTransactionValidatorBuilder::new(client.clone(), evm_config)
            .no_shanghai()
            .no_cancun()
            .set_block_gas_limit(policies.block_gas_limit)
            .with_max_tx_gas_limit(policies.max_tx_gas_limit)
            .with_minimum_priority_fee(policies.minimum_priority_fee)
            .set_tx_fee_cap(policies.tx_fee_cap)
            .build_with_tasks(Runtime::test(), blob_store.clone())
            .map(|inner| {
                let validator =
                    BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default())
                        .require_l1_data_gas_fee(false)
                        .with_max_tx_gas_limit(policies.max_tx_gas_limit);
                let header = alloy_consensus::Header {
                    timestamp: INTEGRATION_POOL_NOW_SECS,
                    ..Default::default()
                };
                validator.update_l1_block_info::<_, TxEip1559>(&header, &[]);
                validator
            });
        let ordering = BaseOrdering::default();
        let pool = Pool::new(validator, ordering.clone(), blob_store, PoolConfig::default());
        (BaseTransactionPool::new(pool, ordering).with_guard_limits(GuardLimits::default()), client)
    }

    fn fund(client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>, account: Address) {
        client.add_account(
            account,
            ExtendedAccount::new(0, U256::from(1_000_000_000_000_000_000u64)),
        );
    }

    fn signed_1559(signer: &PrivateKeySigner, nonce: u64) -> BasePooledTransaction {
        signed_1559_with_fees(signer, nonce, 1_000, 0)
    }

    fn signed_1559_with_fees(
        signer: &PrivateKeySigner,
        nonce: u64,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        let tx = TxEip1559 {
            chain_id: test_chain_id(),
            nonce,
            gas_limit: 50_000,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: TxKind::Call(Address::repeat_byte(0xEE)),
            value: U256::ZERO,
            access_list: Default::default(),
            input: Bytes::new(),
        };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(signature));
        let recovered = envelope.clone().try_into_recovered().unwrap();
        BasePooledTransaction::new(recovered, envelope.encode_2718_len())
    }

    fn signed_legacy_with_gas_price(
        signer: &PrivateKeySigner,
        nonce: u64,
        gas_price: u128,
    ) -> BasePooledTransaction {
        let tx = alloy_consensus::TxLegacy {
            chain_id: Some(test_chain_id()),
            nonce,
            gas_price,
            gas_limit: 50_000,
            to: TxKind::Call(Address::repeat_byte(0xEE)),
            value: U256::ZERO,
            input: Bytes::new(),
        };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let envelope = BaseTxEnvelope::Legacy(tx.into_signed(signature));
        let recovered = envelope.clone().try_into_recovered().unwrap();
        BasePooledTransaction::new(recovered, envelope.encode_2718_len())
    }

    fn self_paid_eoa_base_tx(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce_sequence: u64,
        expiry: u64,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        signed_base_tx(signer, nonce_key, nonce_sequence, expiry, max_fee_per_gas, 1_000_000)
    }

    /// Returns the cost Base admission requires for `transaction`, including L1 data and operator
    /// fees, from the `InsufficientFunds` error reported when the sender holds only the L2 cost.
    async fn full_admission_cost(
        pool: &IntegrationPool,
        client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
        transaction: BasePooledTransaction,
    ) -> U256 {
        client.add_account(transaction.sender(), ExtendedAccount::new(0, *transaction.cost()));
        match pool.validator().validate_transaction(TransactionOrigin::External, transaction).await
        {
            TransactionValidationOutcome::Invalid(
                _,
                InvalidPoolTransactionError::Consensus(InvalidTransactionError::InsufficientFunds(
                    got_expected,
                )),
            ) => got_expected.expected,
            other => panic!("expected InsufficientFunds, got {other:?}"),
        }
    }

    /// Each nonce is affordable alone, but the sender cannot pay both nonces' L1 data and operator
    /// fees. The pool must queue nonce 1 instead of marking it pending.
    #[tokio::test]
    async fn queues_descendant_that_cannot_cover_l1_and_operator_fees() {
        let (pool, client) = build_integration_pool_with_l1_fees();

        let signer = signer();
        let tx0 = signed_1559(&signer, 0);
        let tx1 = signed_1559(&signer, 1);
        let (hash0, hash1) = (*tx0.hash(), *tx1.hash());
        let l2_cost = *tx0.cost();
        let full0 = full_admission_cost(&pool, &client, tx0.clone()).await;
        let full1 = full_admission_cost(&pool, &client, tx1.clone()).await;
        assert!(full0 > l2_cost, "fixture must charge L1 data and operator fees");

        let balance = full0 + l2_cost + (full1 - l2_cost) / U256::from(2);
        assert!(balance >= full1 && l2_cost + l2_cost <= balance && full0 + full1 > balance);
        client.add_account(signer.address(), ExtendedAccount::new(0, balance));

        pool.add_transaction(TransactionOrigin::External, tx0).await.unwrap();
        pool.add_transaction(TransactionOrigin::External, tx1).await.unwrap();

        let pending: Vec<_> = pool.pending_transactions().iter().map(|tx| *tx.hash()).collect();
        let queued: Vec<_> = pool.queued_transactions().iter().map(|tx| *tx.hash()).collect();
        assert_eq!(pending, vec![hash0]);
        assert_eq!(queued, vec![hash1]);
    }

    #[tokio::test]
    async fn sender_snapshot_includes_both_nonce_lanes_and_filters_other_senders() {
        let (pool, client) = build_integration_pool();
        let sender = signer();
        let other = signer();
        fund(&client, sender.address());
        fund(&client, other.address());

        let protocol_pending = signed_1559(&sender, 0);
        let protocol_queued = signed_1559(&sender, 2);
        let sidecar_pending = signed_channel_tx(&sender, U256::from(1), 0, 1_000);
        let sidecar_queued = signed_channel_tx(&sender, U256::from(1), 2, 1_000);
        let mut expected_pending = vec![*protocol_pending.hash(), *sidecar_pending.hash()];
        let mut expected_queued = vec![*protocol_queued.hash(), *sidecar_queued.hash()];

        for transaction in [
            protocol_pending,
            protocol_queued,
            sidecar_pending,
            sidecar_queued,
            signed_1559(&other, 0),
        ] {
            pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        }

        let snapshot = pool.all_transactions_by_sender(sender.address());
        let mut pending =
            snapshot.pending.iter().map(|transaction| *transaction.hash()).collect::<Vec<_>>();
        let mut queued =
            snapshot.queued.iter().map(|transaction| *transaction.hash()).collect::<Vec<_>>();
        pending.sort_unstable();
        queued.sort_unstable();
        expected_pending.sort_unstable();
        expected_queued.sort_unstable();
        assert_eq!(pending, expected_pending);
        assert_eq!(queued, expected_queued);
    }

    #[tokio::test]
    async fn batch_add_matches_sequential_add() {
        let (funded, unfunded) = (signer(), signer());
        let batch = [
            signed_1559(&funded, 0),
            signed_1559(&funded, 1),
            signed_1559(&funded, 0),
            signed_1559(&funded, 3),
            signed_1559(&unfunded, 0),
            signed_1559(&funded, 2),
        ];
        let batch = batch.map(|tx| (TransactionOrigin::Local, tx)).to_vec();
        let (batched, pool) = assert_batch_matches_sequential(batch, &[funded.address()]).await;
        assert!(
            matches!(batched[4], Err(ref e) if matches!(e.kind, PoolErrorKind::InvalidTransaction(_)))
        );
        assert_eq!(pool.pool_size().pending, 4);
    }

    #[tokio::test]
    async fn batch_add_matches_sequential_add_for_in_batch_replacements() {
        let sender = signer();
        let replacement = signed_1559_with_fees(&sender, 0, 2_000, 0);
        let replacement_hash = *replacement.hash();
        // A 5% bump over the replacement is below the pool's 10% price bump.
        let batch = [
            signed_1559_with_fees(&sender, 0, 1_000, 0),
            replacement,
            signed_1559_with_fees(&sender, 0, 2_100, 0),
        ];
        let batch = batch.map(|tx| (TransactionOrigin::Local, tx)).to_vec();
        let (batched, pool) = assert_batch_matches_sequential(batch, &[sender.address()]).await;
        assert!(batched[1].is_ok());
        assert!(
            matches!(batched[2], Err(ref e) if matches!(e.kind, PoolErrorKind::ReplacementUnderpriced))
        );
        assert!(pool.get(&replacement_hash).is_some());
    }

    #[tokio::test]
    async fn batch_add_matches_sequential_add_with_mixed_origins() {
        let (first, second) = (signer(), signer());
        let batch = vec![
            (TransactionOrigin::Local, signed_1559(&first, 0)),
            (TransactionOrigin::External, signed_1559(&second, 0)),
            (TransactionOrigin::Private, signed_1559(&first, 1)),
        ];
        let expected: Vec<_> = batch.iter().map(|(origin, tx)| (*tx.hash(), *origin)).collect();
        let (batched, pool) =
            assert_batch_matches_sequential(batch, &[first.address(), second.address()]).await;
        assert!(batched.iter().all(Result::is_ok));
        for (hash, origin) in expected {
            assert_eq!(pool.get(&hash).expect("pooled").origin, origin);
        }
    }

    #[tokio::test]
    async fn batch_with_a_sidecar_transaction_matches_sequential_add() {
        let sender = signer();
        let sidecar = self_paid_eoa_base_tx(&sender, U256::from(2), 0, 0, 1_000);
        let sidecar_hash = *sidecar.hash();
        let batch = vec![
            (TransactionOrigin::Local, signed_1559(&sender, 0)),
            (TransactionOrigin::Local, sidecar),
            (TransactionOrigin::Local, signed_1559(&sender, 1)),
        ];
        let (batched, pool) = assert_batch_matches_sequential(batch, &[sender.address()]).await;
        assert!(batched.iter().all(Result::is_ok));
        assert!(pool.sidecar.pool.read().contains(&sidecar_hash));
    }

    /// Adds `batch` one transaction at a time to one fresh pool and as one
    /// batch to another, both funding `funded`, and asserts the same outcome
    /// per transaction and the same pool size. Returns the batched outcomes
    /// and pool.
    async fn assert_batch_matches_sequential(
        batch: Vec<(TransactionOrigin, BasePooledTransaction)>,
        funded: &[Address],
    ) -> (Vec<PoolResult<AddedTransactionOutcome>>, IntegrationPool) {
        // `PoolErrorKind` is not `PartialEq`; compare errors by hash and message.
        let comparable = |results: &[PoolResult<AddedTransactionOutcome>]| {
            results
                .iter()
                .map(|result| match result {
                    Ok(outcome) => Ok(outcome.clone()),
                    Err(error) => Err((error.hash, error.kind.to_string())),
                })
                .collect::<Vec<_>>()
        };
        let (sequential_pool, client) = build_integration_pool();
        funded.iter().for_each(|account| fund(&client, *account));
        let mut sequential = Vec::new();
        for (origin, transaction) in batch.clone() {
            sequential.push(sequential_pool.add_transaction(origin, transaction).await);
        }

        let (batch_pool, client) = build_integration_pool();
        funded.iter().for_each(|account| fund(&client, *account));
        let batched = batch_pool.add_transactions_with_origins(batch).await;

        assert_eq!(comparable(&batched), comparable(&sequential));
        let size = |pool: &IntegrationPool| (pool.pool_size().pending, pool.pool_size().queued);
        assert_eq!(size(&batch_pool), size(&sequential_pool));
        (batched, batch_pool)
    }

    #[tokio::test]
    async fn rpc_batch_insert_matches_single_inserts() {
        let (funded, unfunded) = (signer(), signer());
        let wire = |tx: BasePooledTransaction| {
            let recovered = tx.clone_into_consensus();
            ValidatedTransaction {
                sender: recovered.signer(),
                raw: recovered.inner().encoded_2718().into(),
                metering: None,
                extensions: NoExtensions::default(),
            }
        };
        let mut undecodable = wire(signed_1559(&funded, 4));
        undecodable.raw = Bytes::from_static(&[0x02, 0xff]);
        let batch = vec![
            wire(signed_1559(&funded, 0)),
            wire(signed_1559(&funded, 1)),
            wire(signed_1559(&funded, 0)),
            undecodable,
            wire(signed_1559(&unfunded, 0)),
            wire(signed_1559(&funded, 2)),
        ];

        let (single_pool, client) = build_integration_pool();
        fund(&client, funded.address());
        let single = BuilderApiImpl::new(single_pool.clone());
        let mut expected = Vec::new();
        for tx in batch.clone() {
            expected.push(single.insert_validated_transaction(tx).await.err());
        }

        let (batch_pool, client) = build_integration_pool();
        fund(&client, funded.address());
        let batched =
            BuilderApiImpl::new(batch_pool.clone()).insert_validated_transactions(batch).await;

        assert_eq!(batched.unwrap(), expected);
        assert_eq!(
            expected.iter().map(Option::is_none).collect::<Vec<_>>(),
            [true, true, false, false, false, true]
        );
        let size = |pool: &IntegrationPool| (pool.pool_size().pending, pool.pool_size().queued);
        assert_eq!(size(&batch_pool), size(&single_pool));
        assert_eq!(size(&batch_pool), (3, 0));
    }

    #[tokio::test]
    async fn rpc_insert_reports_pooled_duplicates_as_already_imported() {
        let (pool, client) = build_integration_pool();
        let sender = signer();
        fund(&client, sender.address());
        let tx = signed_1559(&sender, 0);
        let recovered = tx.clone_into_consensus();
        let wire = ValidatedTransaction {
            sender: recovered.signer(),
            raw: recovered.inner().encoded_2718().into(),
            metering: None,
            extensions: NoExtensions::default(),
        };
        let handler = BuilderApiImpl::new(pool.clone());
        assert_eq!(handler.insert_validated_transaction(wire.clone()).await, Ok(()));

        // Validating the duplicate now would fail for lack of funds.
        client.add_account(sender.address(), ExtendedAccount::new(0, U256::ZERO));
        let expected = format!(
            "pool rejected transaction: {}",
            reth_transaction_pool::error::PoolError::new(
                *tx.hash(),
                PoolErrorKind::AlreadyImported
            )
        );
        let single = handler.insert_validated_transaction(wire.clone()).await.unwrap_err();
        let batched = handler.insert_validated_transactions(vec![wire]).await.unwrap();

        assert_eq!(single.message(), expected);
        assert_eq!(batched, vec![Some(single)]);
        assert_eq!(pool.pool_size().pending, 1);
    }

    /// A resent transaction the builder's pool rejected is answered with that rejection without
    /// being validated again, through both insert methods. The same transaction forwarded with
    /// predicates is a different insert and is validated.
    #[tokio::test]
    async fn rpc_insert_answers_a_resent_rejection_without_validating_it() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let underpriced = signed_1559_with_fees(&signer, 0, 1_050, 0);
        let wire = |validity| forwarded(&underpriced, validity);
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let handler = validity_handler(&pool);
        let first = handler.insert_validated_transaction(wire(Vec::new())).await.unwrap_err();
        let expected = format!(
            "pool rejected transaction: {}",
            PoolError::new(*underpriced.hash(), PoolErrorKind::ReplacementUnderpriced)
        );
        assert_eq!(first.message(), expected);

        // Validating the transaction now would fail for lack of funds.
        client.add_account(signer.address(), ExtendedAccount::new(0, U256::ZERO));
        let single = handler.insert_validated_transaction(wire(Vec::new())).await.unwrap_err();
        let batched = handler.insert_validated_transactions(vec![wire(Vec::new())]).await.unwrap();
        assert_eq!(single, first);
        assert_eq!(batched, vec![Some(first)]);

        let validity = handler.insert_validated_transaction(wire(expiry_predicates())).await;
        let validity = validity.unwrap_err();
        assert_ne!(validity.message(), expected);

        let snapshot = snapshotter.snapshot().into_vec();
        let underpriced_rejections = snapshot.iter().find_map(|(key, _, _, value)| {
            (key.key().name() == "txpool.builder_rpc.txs_rejected"
                && key.key().labels().any(|l| l.value() == "replacement_underpriced"))
            .then_some(value)
        });
        assert_eq!(underpriced_rejections, Some(&DebugValue::Counter(3)));
    }

    /// `tx` as a mempool node forwards it to the builder, with `validity` predicates.
    fn forwarded(
        tx: &BasePooledTransaction,
        validity: Vec<ValidityPredicate>,
    ) -> ValidatedTransaction<TransactionValidity> {
        let recovered = tx.clone_into_consensus();
        ValidatedTransaction {
            sender: recovered.signer(),
            raw: recovered.inner().encoded_2718().into(),
            metering: None,
            extensions: TransactionValidity { validity, validity_signature: None },
        }
    }

    fn fixed_head(block_number: u64) -> Arc<dyn BuilderHead> {
        let mut head = MockBuilderHead::new();
        head.expect_build_target().returning(move || Ok(BuilderBuildTarget::new(block_number)));
        Arc::new(head)
    }

    fn failing_head() -> Arc<dyn BuilderHead> {
        let mut head = MockBuilderHead::new();
        head.expect_build_target().returning(|| {
            Err(BuilderHeadError::Provider(reth_errors::ProviderError::BestBlockNotFound))
        });
        Arc::new(head)
    }

    fn unavailable_head() -> Arc<dyn BuilderHead> {
        let mut head = MockBuilderHead::new();
        head.expect_build_target().returning(|| Err(BuilderHeadError::Unavailable));
        Arc::new(head)
    }

    fn validity_handler(
        pool: &IntegrationPool,
    ) -> BuilderApiImpl<IntegrationPool, TransactionValidity> {
        BuilderApiImpl::with_extensions(pool.clone(), true, DEFAULT_MAX_VALIDITY_PREDICATES)
            .with_price_bumps(pool.protocol_pool().config().price_bumps)
            .with_builder_head(fixed_head(VALIDITY_EXPIRY_BLOCK))
    }

    /// Builds the builder RPC handler with a fixed builder head.
    fn validity_handler_at_head(
        pool: &IntegrationPool,
        current_block: u64,
    ) -> BuilderApiImpl<IntegrationPool, TransactionValidity> {
        validity_handler(pool).with_builder_head(fixed_head(current_block))
    }

    fn validity_bound(block: u64) -> ValidityPredicate {
        ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(block),
        }
    }

    fn one_validity_slot_pool()
    -> (IntegrationPool, MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>) {
        let one_pending =
            PoolConfig { pending_limit: SubPoolLimit::new(1, usize::MAX), ..PoolConfig::default() };
        build_integration_pool_with_config(one_pending)
    }

    /// A stale forwarded validity transaction is rejected against the builder's own head and
    /// cannot evict a live lower-ranked transaction from the full validity pool.
    #[tokio::test]
    async fn rpc_insert_rejects_validity_expired_at_builder_head() {
        let (pool, client) = one_validity_slot_pool();
        let victim_signer = funded_signer(&client);
        let attacker_signer = funded_signer(&client);
        let victim = validity_1559(&victim_signer, 0, 1_000);
        let victim_hash = *victim.hash();
        add(&pool, victim).await;
        let attacker = signed_1559_with_fees(&attacker_signer, 0, 2_000, 2_000);
        let attacker_hash = *attacker.hash();
        let handler = validity_handler_at_head(&pool, 100);

        let rejected = handler
            .insert_validated_transaction(forwarded(&attacker, vec![validity_bound(99)]))
            .await;

        let error = rejected.expect_err("stale validity transaction must be rejected");
        assert!(error.message().contains("expired"), "unexpected error: {error}");
        assert!(in_validity_pool(&pool, victim_hash), "live victim must stay pooled");
        assert!(!in_validity_pool(&pool, attacker_hash), "stale attacker must not enter");
        assert_eq!(pool.validity_pool_occupancy().0, 1);
    }

    /// The batch builder insert applies the same destination-head expiry check before eviction.
    #[tokio::test]
    async fn rpc_batch_insert_rejects_validity_expired_at_builder_head() {
        let (pool, client) = one_validity_slot_pool();
        let victim_signer = funded_signer(&client);
        let attacker_signer = funded_signer(&client);
        let victim = validity_1559(&victim_signer, 0, 1_000);
        let victim_hash = *victim.hash();
        add(&pool, victim).await;
        let attacker = signed_1559_with_fees(&attacker_signer, 0, 2_000, 2_000);
        let attacker_hash = *attacker.hash();
        let handler = validity_handler_at_head(&pool, 100);

        let results = handler
            .insert_validated_transactions(vec![forwarded(&attacker, vec![validity_bound(99)])])
            .await
            .unwrap();

        assert_eq!(results.len(), 1);
        let error = results[0].as_ref().expect("stale batch entry must be rejected");
        assert!(error.message().contains("expired"), "unexpected error: {error}");
        assert!(in_validity_pool(&pool, victim_hash), "live victim must stay pooled");
        assert!(!in_validity_pool(&pool, attacker_hash), "stale attacker must not enter");
        assert_eq!(pool.validity_pool_occupancy().0, 1);
    }

    /// A validity bound within the forwarder's configured window must not be rejected by a
    /// builder whose own head lags behind.
    #[tokio::test]
    async fn rpc_insert_accepts_validity_bound_past_a_lagging_builders_legacy_window() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let tx = signed_1559_with_fees(&signer, 0, 1_000, 0);
        let hash = *tx.hash();
        // The forwarder's 60-second window at a 2-second cadence accepts bound 130 from head
        // 100; a lagging builder at head 90 must not reject it with its own cadence window.
        let handler = validity_handler_at_head(&pool, 90);

        handler
            .insert_validated_transaction(forwarded(&tx, vec![validity_bound(130)]))
            .await
            .expect("a future bound beyond a lagging builder's legacy window must be accepted");

        assert!(in_validity_pool(&pool, hash));
    }

    /// A configured head source reporting no canonical head must fail closed on single insert.
    #[tokio::test]
    async fn rpc_insert_rejects_validity_transaction_when_configured_head_is_unavailable() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let tx = signed_1559_with_fees(&signer, 0, 1_000, 0);
        let hash = *tx.hash();
        let handler = validity_handler(&pool).with_builder_head(unavailable_head());

        let error = handler
            .insert_validated_transaction(forwarded(&tx, expiry_predicates()))
            .await
            .expect_err("configured head reporting no canonical head must fail closed");

        assert_eq!(error.code(), jsonrpsee::types::ErrorCode::InternalError.code());
        assert!(
            error.message().contains("canonical head is unavailable"),
            "unexpected error: {error}"
        );
        assert!(!in_validity_pool(&pool, hash));
    }

    /// A configured head source reporting no canonical head must fail closed per batch entry.
    #[tokio::test]
    async fn rpc_batch_insert_rejects_validity_transaction_when_configured_head_is_unavailable() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let tx = signed_1559_with_fees(&signer, 0, 1_000, 0);
        let hash = *tx.hash();
        let handler = validity_handler(&pool).with_builder_head(unavailable_head());

        let results = handler
            .insert_validated_transactions(vec![forwarded(&tx, expiry_predicates())])
            .await
            .unwrap();

        assert_eq!(results.len(), 1);
        let error = results[0]
            .as_ref()
            .expect("configured head reporting no canonical head must fail closed");
        assert_eq!(error.code(), jsonrpsee::types::ErrorCode::InternalError.code());
        assert!(
            error.message().contains("canonical head is unavailable"),
            "unexpected error: {error}"
        );
        assert!(!in_validity_pool(&pool, hash));
    }

    /// A head-resolution failure stays on each validity entry and ordinary entries still admit.
    #[tokio::test]
    async fn rpc_batch_head_error_is_per_entry_and_admits_ordinary_transaction() {
        let (pool, client) = build_integration_pool();
        let validity_signer = funded_signer(&client);
        let ordinary_signer = funded_signer(&client);
        let validity_tx = signed_1559_with_fees(&validity_signer, 0, 1_000, 0);
        let ordinary_tx = signed_1559_with_fees(&ordinary_signer, 0, 1_000, 0);
        let validity_hash = *validity_tx.hash();
        let ordinary_hash = *ordinary_tx.hash();
        let handler = validity_handler(&pool).with_builder_head(failing_head());

        let results = handler
            .insert_validated_transactions(vec![
                forwarded(&validity_tx, expiry_predicates()),
                forwarded(&ordinary_tx, Vec::new()),
            ])
            .await
            .expect("head resolution failure must not fail the whole batch");

        assert_eq!(results.len(), 2);
        let error = results[0].as_ref().expect("validity entry must carry the head error");
        assert_eq!(error.code(), jsonrpsee::types::ErrorCode::InternalError.code());
        assert!(error.message().contains("best block does not exist"), "unexpected error: {error}");
        assert!(results[1].is_none(), "ordinary entry must succeed");
        assert!(!in_validity_pool(&pool, validity_hash));
        assert!(pool.get(&ordinary_hash).is_some(), "ordinary transaction must be pooled");
    }

    /// A validated validity transaction delayed past the maintenance that drained its deadline
    /// must not enter the pool or displace a live lower-ranked transaction.
    #[tokio::test]
    async fn delayed_validity_admission_rejects_bound_expired_by_maintenance() {
        let (pool, client) = one_validity_slot_pool();
        let victim_signer = funded_signer(&client);
        let attacker_signer = funded_signer(&client);
        let victim = validity_1559(&victim_signer, 0, 1_000);
        let victim_hash = *victim.hash();
        add(&pool, victim).await;
        let attacker = signed_1559_with_fees(&attacker_signer, 0, 2_000, 2_000)
            .with_validity_predicates(vec![validity_bound(10)]);
        let attacker_hash = *attacker.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let stale =
            pool.validator().validate_transaction(TransactionOrigin::External, attacker).await;
        assert!(stale.is_valid());

        // Canonical maintenance drains deadlines through block 10 before admission runs.
        pool.expire_by_block(10);
        // The canonical head has also advanced through block 10.
        client.add_header(
            B256::repeat_byte(0xA),
            alloy_consensus::Header {
                number: 10,
                timestamp: INTEGRATION_POOL_NOW_SECS,
                ..Default::default()
            },
        );
        assert_eq!(client.best_block_number().unwrap(), 10);
        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Validity,
                stale,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("delayed expired validity insert must be rejected");

        assert!(matches!(error.kind, PoolErrorKind::InvalidTransaction(_)), "{error:?}");
        assert!(in_validity_pool(&pool, victim_hash), "live victim must stay pooled");
        assert!(!in_validity_pool(&pool, attacker_hash), "expired attacker must not enter");
        assert_eq!(pool.validity_pool_occupancy().0, 1);
    }

    /// A transaction validated before the canonical head reaches its deadline is rejected at
    /// admission even when block-expiry maintenance has not drained that deadline yet.
    #[tokio::test]
    async fn delayed_validity_admission_rejects_bound_expired_at_live_canonical_head() {
        let (pool, client) = one_validity_slot_pool();
        let victim_signer = funded_signer(&client);
        let attacker_signer = funded_signer(&client);
        let victim = validity_1559(&victim_signer, 0, 1_000);
        let victim_hash = *victim.hash();
        add(&pool, victim).await;
        let attacker = signed_1559_with_fees(&attacker_signer, 0, 2_000, 2_000)
            .with_validity_predicates(vec![validity_bound(10)]);
        let attacker_hash = *attacker.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let stale =
            pool.validator().validate_transaction(TransactionOrigin::External, attacker).await;
        assert!(stale.is_valid());

        // The canonical head advances through block 10 before maintenance drains expiry.
        client.add_header(
            B256::repeat_byte(0xA),
            alloy_consensus::Header {
                number: 10,
                timestamp: INTEGRATION_POOL_NOW_SECS,
                ..Default::default()
            },
        );
        assert_eq!(client.best_block_number().unwrap(), 10);

        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Validity,
                stale,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("admission must reject a bound passed by the canonical head");

        assert!(matches!(error.kind, PoolErrorKind::InvalidTransaction(_)), "{error:?}");
        assert!(in_validity_pool(&pool, victim_hash), "live victim must stay pooled");
        assert!(!in_validity_pool(&pool, attacker_hash), "expired attacker must not enter");
        assert_eq!(pool.validity_pool_occupancy().0, 1);
    }

    /// A reorg that leaves the canonical head below a previously drained deadline must not
    /// reject an admission whose bound is still ahead of the live head.
    #[tokio::test]
    async fn delayed_validity_admission_accepts_bound_above_lowered_canonical_head() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let candidate = signed_1559_with_fees(&signer, 0, 2_000, 2_000)
            .with_validity_predicates(vec![validity_bound(10)]);
        let candidate_hash = *candidate.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, candidate).await;
        assert!(validated.is_valid());

        // Maintenance drained deadlines through block 10 before a reorg lowered the canonical
        // head to block 8. The candidate's deadline is 10, so it can still be included by 10.
        pool.expire_by_block(10);
        client.add_header(
            B256::repeat_byte(0x8),
            alloy_consensus::Header {
                number: 8,
                timestamp: INTEGRATION_POOL_NOW_SECS,
                ..Default::default()
            },
        );
        assert_eq!(client.best_block_number().unwrap(), 8);

        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect("a bound above the lowered canonical head must still admit");

        assert!(in_validity_pool(&pool, candidate_hash));
    }

    /// A remembered rejection expires a fixed time after the pool gave it, however often a resend
    /// is answered from it in between, so a transaction whose rejection would now differ is not
    /// held back for as long as resends keep arriving.
    #[tokio::test]
    async fn rpc_insert_remembers_a_rejection_until_it_expires_despite_resends() {
        const TTL: Duration = Duration::from_secs(1);
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let underpriced = signed_1559_with_fees(&signer, 0, 1_050, 0);
        let handler = validity_handler(&pool).with_rejected_insert_limits(100, TTL);

        let rejected_at = Instant::now();
        let first = handler.insert_validated_transaction(forwarded(&underpriced, Vec::new()));
        let first = first.await.unwrap_err();
        // Validating the transaction now would fail for lack of funds.
        client.add_account(signer.address(), ExtendedAccount::new(0, U256::ZERO));

        tokio::time::sleep(TTL / 2).await;
        let resend = handler.insert_validated_transaction(forwarded(&underpriced, Vec::new()));
        assert_eq!(resend.await, Err(first.clone()));
        assert!(rejected_at.elapsed() < TTL, "the resend must land before expiry");

        // Past the original expiry, but before an expiry counted from the resend.
        tokio::time::sleep_until((rejected_at + TTL * 6 / 5).into()).await;
        let resend = handler.insert_validated_transaction(forwarded(&underpriced, Vec::new()));
        assert_ne!(resend.await, Err(first));
    }

    #[tokio::test]
    async fn rpc_insert_rechecks_configured_bump_when_slot_changes_before_recording() {
        let mut config = PoolConfig::default();
        config.price_bumps.default_price_bump = 3;
        let (pool, client) = build_integration_pool_with_config(config);
        let handler = validity_handler(&pool);
        let signer = funded_signer(&client);
        let incumbent = add(&pool, validity_1559(&signer, 0, 1_100)).await;
        let replacement = signed_1559_with_fees(&signer, 0, 1_050, 0);
        let result = pool.add_transaction(TransactionOrigin::External, replacement.clone()).await;
        assert!(matches!(
            &result.as_ref().unwrap_err().kind,
            PoolErrorKind::ReplacementUnderpriced
        ));

        // The recorded occupant admits a 5% bump under this pool's 3% rule, but not the default.
        pool.remove_transactions(vec![incumbent]);
        add(&pool, signed_1559_with_fees(&signer, 0, 1_000, 0)).await;
        handler.finish_external_insert(&replacement, result).unwrap_err();
        handler.insert_validated_transaction(forwarded(&replacement, Vec::new())).await.unwrap();
        assert_store(&pool, *replacement.hash(), PoolStore::Protocol);
    }

    #[tokio::test]
    async fn rpc_insert_revalidates_replacements_without_price_bumps() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let tx = signed_1559_with_fees(&signer, 0, 1_050, 0);
        let handler =
            BuilderApiImpl::with_extensions(pool.clone(), true, DEFAULT_MAX_VALIDITY_PREDICATES);
        let first =
            handler.insert_validated_transaction(forwarded(&tx, Vec::new())).await.unwrap_err();
        client.add_account(signer.address(), ExtendedAccount::new(0, U256::ZERO));
        let resend =
            handler.insert_validated_transaction(forwarded(&tx, Vec::new())).await.unwrap_err();
        assert_ne!(first, resend);
    }

    /// An underpriced replacement is answered from its remembered rejection only while the
    /// incumbent holds the sender's nonce slot. Once the incumbent leaves the pool without being
    /// mined, the next resend is validated and admitted.
    #[tokio::test]
    async fn rpc_insert_admits_a_rejected_replacement_once_its_incumbent_leaves() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let incumbent = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let underpriced = signed_1559_with_fees(&signer, 0, 1_050, 0);
        let handler = validity_handler(&pool);
        let first = handler.insert_validated_transaction(forwarded(&underpriced, Vec::new()));
        first.await.unwrap_err();

        pool.remove_transactions(vec![incumbent]);
        let resend = handler.insert_validated_transaction(forwarded(&underpriced, Vec::new()));
        assert_eq!(resend.await, Ok(()));
        assert_store(&pool, *underpriced.hash(), PoolStore::Protocol);
    }

    /// An underpriced replacement is answered from its remembered rejection only while the
    /// incumbent it was priced against holds the slot. When a cheaper transaction has taken the
    /// slot instead, the resend is validated against it and admitted.
    #[tokio::test]
    async fn rpc_insert_admits_a_rejected_replacement_once_a_cheaper_incumbent_takes_the_slot() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let incumbent = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let replacement = signed_1559_with_fees(&signer, 0, 1_050, 0);
        let handler = validity_handler(&pool);
        let first = handler.insert_validated_transaction(forwarded(&replacement, Vec::new()));
        first.await.unwrap_err();

        pool.remove_transactions(vec![incumbent]);
        add(&pool, signed_1559_with_fees(&signer, 0, 900, 0)).await;
        let resend = handler.insert_validated_transaction(forwarded(&replacement, Vec::new()));
        assert_eq!(resend.await, Ok(()));
        assert_store(&pool, *replacement.hash(), PoolStore::Protocol);
    }

    /// A Base sidecar transaction's replacement slot is its nonce channel, not the protocol nonce
    /// slot, so a protocol transaction at the same nonce does not keep its remembered
    /// underpriced replacement alive once the channel incumbent leaves.
    #[tokio::test]
    async fn rpc_insert_admits_a_rejected_channel_replacement_once_its_incumbent_leaves() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let channel = U256::from(1);
        add(&pool, signed_1559(&signer, 0)).await;
        let incumbent = add(&pool, self_paid_eoa_base_tx(&signer, channel, 0, 0, 1_000)).await;
        let underpriced = self_paid_eoa_base_tx(&signer, channel, 0, 0, 1_001);
        let handler = validity_handler(&pool);
        let first = handler.insert_validated_transaction(forwarded(&underpriced, Vec::new()));
        assert_eq!(
            first.await.unwrap_err().message(),
            format!(
                "pool rejected transaction: {}",
                PoolError::new(*underpriced.hash(), PoolErrorKind::ReplacementUnderpriced)
            )
        );

        pool.remove_transactions(vec![incumbent]);
        let resend = handler.insert_validated_transaction(forwarded(&underpriced, Vec::new()));
        assert_eq!(resend.await, Ok(()));
        assert_store(&pool, *underpriced.hash(), PoolStore::Sidecar);
    }

    /// The builder remembers at most its capacity of rejections. Within it every resend is
    /// answered from memory; past it, a rejection the cache did not keep reaches the pool again.
    #[rstest::rstest]
    #[case::at_capacity(2, 0)]
    #[case::over_capacity(3, 1)]
    #[tokio::test]
    async fn rpc_insert_remembers_rejections_up_to_its_capacity(
        #[case] rejections: usize,
        #[case] revalidated: usize,
    ) {
        let (pool, client) = build_integration_pool();
        let handler =
            validity_handler(&pool).with_rejected_insert_limits(2, Duration::from_secs(60));
        let mut rejected = Vec::new();
        for _ in 0..rejections {
            let signer = funded_signer(&client);
            add(&pool, validity_1559(&signer, 0, 1_000)).await;
            let tx = signed_1559_with_fees(&signer, 0, 1_050, 0);
            let first = handler.insert_validated_transaction(forwarded(&tx, Vec::new())).await;
            rejected.push((signer, tx, first.unwrap_err()));
        }
        handler.run_rejected_insert_maintenance();

        // Validating any of them now would fail for lack of funds.
        for (signer, ..) in &rejected {
            client.add_account(signer.address(), ExtendedAccount::new(0, U256::ZERO));
        }
        let mut validated = 0;
        for (_, tx, first) in &rejected {
            let resend = handler.insert_validated_transaction(forwarded(tx, Vec::new())).await;
            if resend.as_ref().err() != Some(first) {
                validated += 1;
            }
        }
        assert_eq!(validated, revalidated);
    }

    /// A batch records each lasting extension-free rejection it gets from the pool against that
    /// transaction, so resends are answered with it even once state would reject them
    /// differently. A per-sender slot limit frees up as the sender's transactions are mined, so
    /// its resend is validated again, as is a transaction first forwarded with predicates.
    #[tokio::test]
    async fn rpc_insert_batch_remembers_each_lasting_rejection() {
        let one_slot = PoolConfig { max_account_slots: 1, ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(one_slot);
        let (parked, spammer) = (funded_signer(&client), funded_signer(&client));
        add(&pool, validity_1559(&parked, 0, 1_000)).await;
        add(&pool, signed_1559(&spammer, 0)).await;
        let accepted = signed_1559(&funded_signer(&client), 0);
        let underpriced = signed_1559_with_fees(&parked, 0, 1_050, 0);
        let over_slots = signed_1559(&spammer, 1);
        let with_predicates = signed_1559_with_fees(&parked, 0, 900, 900);
        let handler = validity_handler(&pool);

        let results = handler
            .insert_validated_transactions(vec![
                forwarded(&accepted, Vec::new()),
                forwarded(&underpriced, Vec::new()),
                forwarded(&over_slots, Vec::new()),
                forwarded(&with_predicates, expiry_predicates()),
            ])
            .await
            .unwrap();
        let rejection = |tx: &BasePooledTransaction, kind: PoolErrorKind| {
            format!("pool rejected transaction: {}", PoolError::new(*tx.hash(), kind))
        };
        let messages: Vec<_> =
            results.iter().map(|r| r.as_ref().map(|e| e.message().to_owned())).collect();
        assert_eq!(
            messages,
            vec![
                None,
                Some(rejection(&underpriced, PoolErrorKind::ReplacementUnderpriced)),
                Some(rejection(
                    &over_slots,
                    PoolErrorKind::SpammerExceededCapacity(spammer.address())
                )),
                Some(rejection(&with_predicates, PoolErrorKind::ReplacementUnderpriced)),
            ]
        );

        // Validating any of them now would fail for lack of funds.
        for signer in [&parked, &spammer] {
            client.add_account(signer.address(), ExtendedAccount::new(0, U256::ZERO));
        }
        let resend = handler.insert_validated_transaction(forwarded(&underpriced, Vec::new()));
        assert_eq!(resend.await.err(), results[1]);
        for (tx, batched) in [(&over_slots, &messages[2]), (&with_predicates, &messages[3])] {
            let resend = handler.insert_validated_transaction(forwarded(tx, Vec::new())).await;
            assert_ne!(resend.err().map(|e| e.message().to_owned()), *batched);
        }
    }

    /// A fee cap below the protocol floor is answered from the remembered rejection on resend.
    #[tokio::test]
    async fn rpc_insert_answers_a_resent_fee_cap_rejection_without_validating_it() {
        let config = PoolConfig { minimal_protocol_basefee: 1_001, ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(config);
        let signer = funded_signer(&client);
        let tx = signed_1559_with_fees(&signer, 0, 1_000, 0);
        let handler = validity_handler(&pool);
        let first = handler.insert_validated_transaction(forwarded(&tx, Vec::new())).await;
        let first = first.unwrap_err();
        assert_eq!(
            first.message(),
            format!(
                "pool rejected transaction: {}",
                PoolError::new(*tx.hash(), PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(1_000))
            )
        );

        // Validating the transaction now would fail for lack of funds.
        client.add_account(signer.address(), ExtendedAccount::new(0, U256::ZERO));
        let resend = handler.insert_validated_transaction(forwarded(&tx, Vec::new())).await;
        assert_eq!(resend, Err(first));
    }

    /// A capacity discard reflects the pool's occupancy, not the transaction, so a resend is
    /// admitted as soon as space opens.
    #[tokio::test]
    async fn rpc_insert_retries_a_capacity_discard_once_space_opens() {
        let (pool, [incumbent, newcomer], _) = pool_with_full_store(PoolStore::Protocol);
        let handler = validity_handler(&pool);
        add(&pool, incumbent.clone()).await;
        let discarded = handler.insert_validated_transaction(forwarded(&newcomer, Vec::new()));
        assert_eq!(
            discarded.await.unwrap_err().message(),
            format!(
                "pool rejected transaction: {}",
                PoolError::new(*newcomer.hash(), PoolErrorKind::DiscardedOnInsert)
            )
        );

        pool.remove_transactions(vec![*incumbent.hash()]);
        let resend = handler.insert_validated_transaction(forwarded(&newcomer, Vec::new()));
        assert_eq!(resend.await, Ok(()));
    }

    /// A pool whose stores hold one transaction each, with a transaction that fills `store`,
    /// a cheaper one `store` then discards on arrival, and the predicates both are forwarded
    /// with.
    fn pool_with_full_store(
        store: PoolStore,
    ) -> (IntegrationPool, [BasePooledTransaction; 2], Vec<ValidityPredicate>) {
        let one_pending =
            PoolConfig { pending_limit: SubPoolLimit::new(1, usize::MAX), ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(one_pending);
        let transaction = |max_fee_per_gas: u128| {
            let signer = funded_signer(&client);
            match store {
                PoolStore::Protocol | PoolStore::Validity => {
                    signed_1559_with_fees(&signer, 0, max_fee_per_gas, 0)
                }
                PoolStore::Sidecar => {
                    self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, max_fee_per_gas)
                }
            }
        };
        let predicates =
            if store == PoolStore::Validity { expiry_predicates() } else { Vec::new() };
        (pool, [transaction(2_000), transaction(1_000)], predicates)
    }

    /// The builder counts a capacity discard without journaling it, whichever store is full.
    /// The duplicate the same handler rejects next is still journaled.
    #[rstest::rstest]
    #[case::standard(PoolStore::Protocol)]
    #[case::base_tx_sidecar(PoolStore::Sidecar)]
    #[case::validity(PoolStore::Validity)]
    #[tokio::test]
    async fn rpc_insert_journals_every_rejection_except_a_capacity_discard(
        #[case] store: PoolStore,
    ) {
        let (pool, [incumbent, newcomer], predicates) = pool_with_full_store(store);
        let (incumbent_hash, newcomer_hash) = (*incumbent.hash(), *newcomer.hash());
        let wire = |tx: BasePooledTransaction| {
            let recovered = tx.clone_into_consensus();
            ValidatedTransaction {
                sender: recovered.signer(),
                raw: recovered.inner().encoded_2718().into(),
                metering: None,
                extensions: TransactionValidity {
                    validity: predicates.clone(),
                    validity_signature: None,
                },
            }
        };
        let capture = TransactionEventCapture::install();
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let handler = BuilderApiImpl::<_, TransactionValidity>::with_extensions(
            pool.clone(),
            true,
            DEFAULT_MAX_VALIDITY_PREDICATES,
        )
        .with_builder_head(fixed_head(VALIDITY_EXPIRY_BLOCK));

        assert_eq!(handler.insert_validated_transaction(wire(incumbent.clone())).await, Ok(()));
        let discarded = handler.insert_validated_transaction(wire(newcomer)).await.unwrap_err();
        let duplicate = handler.insert_validated_transaction(wire(incumbent)).await.unwrap_err();

        assert_eq!(
            discarded.message(),
            format!(
                "pool rejected transaction: {}",
                PoolError::new(newcomer_hash, PoolErrorKind::DiscardedOnInsert)
            )
        );
        assert!(is_already_imported_rejection(&duplicate), "{duplicate}");
        assert_store(&pool, incumbent_hash, store);

        let journal = |hash: TxHash| {
            capture
                .events()
                .into_iter()
                .filter(|event| event.tx_hash == Some(hash))
                .map(|event| event.event_type)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            journal(incumbent_hash),
            [
                TransactionEventType::TxpoolValidatedInsertAccepted,
                TransactionEventType::TxpoolValidatedInsertRejected,
            ]
        );
        assert_eq!(journal(newcomer_hash), []);

        let snapshot = snapshotter.snapshot().into_vec();
        let rejected = |reason: &str| {
            snapshot.iter().find_map(|(key, _, _, value)| {
                (key.key().name() == "txpool.builder_rpc.txs_rejected"
                    && key.key().labels().any(|l| l.key() == "reason" && l.value() == reason))
                .then_some(value)
            })
        };
        assert_eq!(rejected("discarded_on_insert"), Some(&DebugValue::Counter(1)));
        assert_eq!(rejected("already_imported"), Some(&DebugValue::Counter(1)));
    }

    #[tokio::test]
    async fn standard_transactions_are_not_base_tx_gated() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());

        let count = u64::from(GuardLimits::default().payment_limit) + 2;
        for nonce in 0..count {
            let result =
                pool.add_transaction(TransactionOrigin::Local, signed_1559(&signer, nonce)).await;
            assert!(result.is_ok(), "standard transaction {nonce} was guard-rejected: {result:?}");
        }
        assert!(pool.guard.read().is_empty());
    }

    #[tokio::test]
    async fn protocol_base_tx_validity_replacement_requires_the_price_bump() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let predicate =
            ValidityPredicate::BlockNumber { op: ValidityOperator::LessThan, value: U256::from(2) };
        let original = self_paid_eoa_base_tx(&signer, U256::ZERO, 0, 0, 1_000)
            .with_validity_predicates(vec![predicate.clone()]);
        let original_hash = *original.hash();
        pool.add_transaction(TransactionOrigin::Local, original).await.unwrap();

        let underpriced = self_paid_eoa_base_tx(&signer, U256::ZERO, 0, 0, 1_001)
            .with_validity_predicates(vec![predicate.clone()]);
        let err = pool
            .add_transaction(TransactionOrigin::Local, underpriced)
            .await
            .expect_err("a Base transaction validity replacement still needs the price bump");
        assert!(matches!(err.kind, PoolErrorKind::ReplacementUnderpriced), "got {err:?}");

        let replacement = self_paid_eoa_base_tx(&signer, U256::ZERO, 0, 0, 1_100)
            .with_validity_predicates(vec![predicate]);
        let replacement_hash = *replacement.hash();
        pool.add_transaction(TransactionOrigin::Local, replacement)
            .await
            .expect("a bumped Base transaction validity replacement is accepted");

        assert!(pool.get(&original_hash).is_none());
        assert!(pool.get(&replacement_hash).is_some());
    }

    #[tokio::test]
    async fn protocol_and_sidecar_base_tx_routes_enforce_payment_limit() {
        const CAP: u32 = 4;
        let cap = u64::from(CAP);
        let limits = GuardLimits { payment_limit: CAP, ..GuardLimits::default() };

        let (protocol_pool, protocol_client) = build_integration_pool();
        let protocol_pool = protocol_pool.with_guard_limits(limits);
        let protocol_signer = signer();
        fund(&protocol_client, protocol_signer.address());
        for sequence in 0..cap {
            let transaction =
                self_paid_eoa_base_tx(&protocol_signer, U256::ZERO, sequence, 0, 1_000);
            assert!(
                protocol_pool.add_transaction(TransactionOrigin::Local, transaction).await.is_ok()
            );
        }
        let mut protocol_events = protocol_pool.all_transactions_event_listener();
        let over = self_paid_eoa_base_tx(&protocol_signer, U256::ZERO, cap, 0, 1_000);
        let over_hash = *over.hash();
        let error = protocol_pool
            .add_transaction(TransactionOrigin::Local, over)
            .await
            .expect_err("protocol-resident transaction above the cap must be rejected");
        assert!(error.to_string().contains("payer Base transaction payment limit"));
        assert!(protocol_pool.get(&over_hash).is_none());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), protocol_events.next()).await.is_err(),
            "guard-rejected protocol transaction must not publish pool events"
        );

        let (sidecar_pool, sidecar_client) = build_integration_pool();
        let sidecar_pool = sidecar_pool.with_guard_limits(limits);
        let sidecar_signer = signer();
        fund(&sidecar_client, sidecar_signer.address());
        for key in 1..=cap {
            let transaction = self_paid_eoa_base_tx(&sidecar_signer, U256::from(key), 0, 0, 1_000);
            assert!(
                sidecar_pool.add_transaction(TransactionOrigin::Local, transaction).await.is_ok()
            );
        }
        let over = self_paid_eoa_base_tx(&sidecar_signer, U256::from(cap + 1), 0, 0, 1_000);
        let over_hash = *over.hash();
        let mut over_events = sidecar_pool.sidecar.listeners.write().subscribe_hash(over_hash).0;
        let error = sidecar_pool
            .add_transaction(TransactionOrigin::Local, over)
            .await
            .expect_err("sidecar transaction above the cap must be rejected");
        assert!(error.to_string().contains("payer Base transaction payment limit"));
        assert!(sidecar_pool.get(&over_hash).is_none());
        assert!(matches!(over_events.next().await, Some(TransactionEvent::Discarded)));
    }

    #[tokio::test]
    async fn nonce_free_sidecar_members_are_guarded_independently() {
        const CAP: u32 = 4;
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_guard_limits(GuardLimits { payment_limit: CAP, ..GuardLimits::default() });
        let signer = signer();
        fund(&client, signer.address());
        let cap = u64::from(CAP);

        // Distinct millisecond `valid_before` bounds, each inside the nonce-free
        // admission window `(now_ms, now_ms + NONCE_FREE_MAX_EXPIRY_WINDOW]`, so
        // each is a separately-tracked sidecar member; `cap` stays far below the
        // 20_000 ms window.
        let mut admitted = Vec::new();
        for offset in 0..cap {
            let transaction = self_paid_eoa_base_tx(
                &signer,
                TxBaseConstants::NONCE_KEY_MAX,
                0,
                INTEGRATION_POOL_NOW_MS + offset + 1,
                1_000,
            );
            admitted.push(*transaction.hash());
            assert!(pool.add_transaction(TransactionOrigin::Local, transaction).await.is_ok());
        }
        assert!(admitted.iter().all(|hash| pool.sidecar.pool.read().contains(hash)));

        let over = self_paid_eoa_base_tx(
            &signer,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            INTEGRATION_POOL_NOW_MS + cap + 1,
            1_000,
        );
        let over_hash = *over.hash();
        assert!(pool.add_transaction(TransactionOrigin::Local, over).await.is_err());
        assert!(pool.get(&over_hash).is_none());

        let removed = pool.remove_transactions(vec![admitted[0]]);
        assert_eq!(removed.len(), 1);
        let replacement = self_paid_eoa_base_tx(
            &signer,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            INTEGRATION_POOL_NOW_MS + cap + 2,
            1_000,
        );
        assert!(pool.add_transaction(TransactionOrigin::Local, replacement).await.is_ok());
    }

    #[tokio::test]
    async fn protocol_replacement_at_limit_is_forced_and_reaccounted() {
        const CAP: u32 = 4;
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_guard_limits(GuardLimits { payment_limit: CAP, ..GuardLimits::default() });
        let signer = signer();
        fund(&client, signer.address());
        let cap = u64::from(CAP);

        let original = self_paid_eoa_base_tx(&signer, U256::ZERO, 0, 0, 1_000);
        let original_hash = *original.hash();
        pool.add_transaction(TransactionOrigin::Local, original).await.unwrap();
        for sequence in 1..cap {
            pool.add_transaction(
                TransactionOrigin::Local,
                self_paid_eoa_base_tx(&signer, U256::ZERO, sequence, 0, 1_000),
            )
            .await
            .unwrap();
        }

        let replacement = self_paid_eoa_base_tx(&signer, U256::ZERO, 0, 0, 1_250);
        let replacement_hash = *replacement.hash();
        pool.add_transaction(TransactionOrigin::Local, replacement)
            .await
            .expect("fee bump must remain possible at the admission cap");

        assert!(pool.get(&original_hash).is_none());
        assert!(pool.get(&replacement_hash).is_some());
        assert!(!pool.guard.read().contains(&original_hash));
        assert!(pool.guard.read().contains(&replacement_hash));
        assert_eq!(pool.guard.read().len(), cap as usize);
    }

    /// A fee bump that names a new payer is held to that payer's payment cap,
    /// on both the protocol (key 0) and sidecar (2D channel) routes. A rejected
    /// rotation keeps the original transaction pooled and tracked.
    #[tokio::test]
    async fn replacement_cannot_rotate_to_a_payer_at_its_payment_cap() {
        for nonce_key in [U256::ZERO, U256::from(1)] {
            let (pool, client) = build_integration_pool();
            let pool =
                pool.with_guard_limits(GuardLimits { payment_limit: 1, ..GuardLimits::default() });
            let [sender, other, full, original_payer, open] = std::array::from_fn(|_| signer());
            for account in [&sender, &other, &full, &original_payer, &open] {
                fund(&client, account.address());
            }
            pool.add_transaction(
                TransactionOrigin::Local,
                sponsored_eoa_base_tx(&other, &full, nonce_key, 1_000),
            )
            .await
            .unwrap();
            let original = sponsored_eoa_base_tx(&sender, &original_payer, nonce_key, 1_000);
            let original_hash = *original.hash();
            pool.add_transaction(TransactionOrigin::Local, original).await.unwrap();

            let rotated = sponsored_eoa_base_tx(&sender, &full, nonce_key, 1_250);
            let rotated_hash = *rotated.hash();
            let error = pool
                .add_transaction(TransactionOrigin::Local, rotated)
                .await
                .expect_err("rotating to a payer at its cap must be rejected");
            assert!(error.to_string().contains("payment limit"), "{nonce_key}: {error}");
            assert!(pool.get(&rotated_hash).is_none());
            assert!(pool.get(&original_hash).is_some());
            assert!(pool.guard.read().contains(&original_hash));

            let bumped = sponsored_eoa_base_tx(&sender, &open, nonce_key, 1_250);
            let bumped_hash = *bumped.hash();
            pool.add_transaction(TransactionOrigin::Local, bumped)
                .await
                .expect("rotating to a payer with room is allowed");
            assert!(pool.get(&original_hash).is_none());
            assert!(pool.guard.read().contains(&bumped_hash));
        }
    }

    #[test]
    fn guard_reconcile_checks_a_bounded_batch_per_block_and_releases_every_orphan() {
        let (pool, _) = build_integration_pool();
        // Records whose transactions are in no store, as if the protocol pool
        // dropped them without the guard observing it.
        let orphans = GUARD_RECONCILE_BATCH * 2 + 1;
        for index in 0..orphans {
            let account = Address::from_word(B256::from(U256::from(index + 1)));
            pool.guard
                .write()
                .try_admit(Admission {
                    hash: B256::from(U256::from(index + 1)),
                    sender: account,
                    payer: account,
                    payer_allowlisted: false,
                    payer_balance: U256::from(1_000),
                    max_cost: U256::from(1),
                    fee_caps: FeeCaps::default(),
                    watch_set: WatchSet::new(),
                })
                .unwrap();
        }

        commit_block(&pool, 1, vec![], vec![]);
        assert_eq!(pool.guard.read().len(), orphans - GUARD_RECONCILE_BATCH);
        commit_block(&pool, 2, vec![], vec![]);
        assert_eq!(pool.guard.read().len(), 1);
        commit_block(&pool, 3, vec![], vec![]);
        assert!(pool.guard.read().is_empty());
    }

    /// Adds `count` live transactions through the pool, spread round-robin
    /// across the protocol pool, sidecar and validity store, and returns each
    /// hash with the store that holds it.
    async fn fill_live_records(
        pool: &IntegrationPool,
        client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
        count: usize,
    ) -> Vec<(TxHash, PoolStore)> {
        let mut records = Vec::with_capacity(count);
        let mut signer = funded_signer(client);
        let mut sequence = 0;
        for index in 0..count {
            // Rotate signers before a self-paid payer reaches its payment limit.
            if index % 15 == 0 && index > 0 {
                signer = funded_signer(client);
                sequence = 0;
            }
            sequence += 1;
            let (transaction, store) = match index % 3 {
                0 => (
                    self_paid_eoa_base_tx(&signer, U256::ZERO, sequence - 1, 0, 1_000),
                    PoolStore::Protocol,
                ),
                1 => (
                    self_paid_eoa_base_tx(&signer, U256::from(sequence), 0, 0, 1_000),
                    PoolStore::Sidecar,
                ),
                _ => (
                    validity_base_tx(&signer, U256::from(1_000 + sequence), 0, 1_000),
                    PoolStore::Validity,
                ),
            };
            records.push((add(pool, transaction).await, store));
        }
        records
    }

    #[tokio::test]
    async fn guard_reconcile_keeps_live_records_and_checks_one_batch_per_block() {
        for live in [GUARD_RECONCILE_BATCH, GUARD_RECONCILE_BATCH + 1] {
            let (pool, client) = build_integration_pool();
            let records = fill_live_records(&pool, &client, live).await;
            assert_eq!(pool.guard.read().len(), live);

            commit_block(&pool, 1, vec![], vec![]);
            assert_eq!(
                pool.reconcile_backlog.lock().len(),
                live - GUARD_RECONCILE_BATCH,
                "{live}: one block checks exactly one batch"
            );
            commit_block(&pool, 2, vec![], vec![]);
            assert!(
                pool.reconcile_backlog.lock().is_empty(),
                "{live}: the second block finishes its pass"
            );

            assert_eq!(pool.guard.read().len(), live, "{live}: no live record is released");
            for (hash, store) in records {
                assert_store(&pool, hash, store);
                assert!(pool.guard.read().contains(&hash), "{live}: {store:?} {hash}");
            }
        }
    }

    #[tokio::test]
    async fn guard_reconcile_releases_a_record_orphaned_after_it_was_checked() {
        let (pool, client) = build_integration_pool();
        let payer = funded_signer(&client);
        let orphan = add(&pool, self_paid_eoa_base_tx(&payer, U256::ZERO, 0, 0, 1_000)).await;
        fill_live_records(&pool, &client, GUARD_RECONCILE_BATCH).await;
        let records = GUARD_RECONCILE_BATCH + 1;

        // Finish one full pass so every record, including the payer's, has
        // been checked while still live.
        commit_block(&pool, 1, vec![], vec![]);
        commit_block(&pool, 2, vec![], vec![]);
        assert!(pool.reconcile_backlog.lock().is_empty());
        assert_eq!(pool.guard.read().len(), records);

        // The protocol pool drops the transaction without the guard observing it.
        pool.protocol_pool.remove_transactions(vec![orphan]);
        assert!(pool.get(&orphan).is_none());
        assert!(pool.guard.read().contains(&orphan));

        // The next pass spans two blocks driven by different handles, which
        // share one backlog.
        let (first, second) = (pool.clone(), pool.clone());
        commit_block(&first, 3, vec![], vec![]);
        assert_eq!(pool.reconcile_backlog.lock().len(), records - GUARD_RECONCILE_BATCH);
        commit_block(&second, 4, vec![], vec![]);
        assert!(pool.reconcile_backlog.lock().is_empty());

        assert!(!pool.guard.read().contains(&orphan));
        assert_eq!(pool.guard.read().len(), records - 1);
    }

    /// reth evicts over capacity without telling the guard, which leaves the
    /// evicted transaction's reservation behind. Its payer must not be turned
    /// away for it: the next submission, to any store, is admitted before a
    /// canonical update runs, while payers of live transactions stay limited.
    #[tokio::test]
    async fn capacity_evicted_payer_reuses_its_slot_before_the_next_canonical_update() {
        for store in [PoolStore::Protocol, PoolStore::Sidecar, PoolStore::Validity] {
            let two_pending = PoolConfig {
                pending_limit: SubPoolLimit::new(2, usize::MAX),
                ..PoolConfig::default()
            };
            let (pool, client) = build_integration_pool_with_config(two_pending);
            let pool =
                pool.with_guard_limits(GuardLimits { payment_limit: 1, ..GuardLimits::default() });
            let [evicted_payer, high_payer, mid_payer] =
                std::array::from_fn(|_| funded_signer(&client));
            let protocol_tx = |signer: &PrivateKeySigner, max_fee_per_gas: u128| {
                self_paid_eoa_base_tx(signer, U256::ZERO, 0, 0, max_fee_per_gas)
            };

            let evicted = add(&pool, protocol_tx(&evicted_payer, 1_000)).await;
            let high = add(&pool, protocol_tx(&high_payer, 3_000)).await;
            let mid = add(&pool, protocol_tx(&mid_payer, 2_000)).await;
            assert!(!in_protocol_pool(&pool, evicted), "{store:?}: reth evicts the lowest fee");
            assert!(pool.get(&evicted).is_none(), "{store:?}: no store holds the evicted tx");
            assert_store(&pool, high, PoolStore::Protocol);
            assert_store(&pool, mid, PoolStore::Protocol);

            // A payer whose only transaction is still pooled stays at its limit.
            let error = pool
                .add_transaction(
                    TransactionOrigin::External,
                    self_paid_eoa_base_tx(&high_payer, U256::from(1), 0, 0, 1_000),
                )
                .await
                .expect_err("a live reservation keeps its payer at the limit");
            assert!(error.to_string().contains("payment limit"), "{store:?}: {error}");
            assert!(pool.guard.read().contains(&high) && pool.guard.read().contains(&mid));

            let next = match store {
                PoolStore::Protocol => protocol_tx(&evicted_payer, 5_000),
                PoolStore::Sidecar => {
                    self_paid_eoa_base_tx(&evicted_payer, U256::from(1), 0, 0, 5_000)
                }
                PoolStore::Validity => validity_base_tx(&evicted_payer, U256::from(1), 0, 5_000),
            };
            let reused = add(&pool, next).await;
            assert_store(&pool, reused, store);
            assert!(pool.guard.read().contains(&reused), "{store:?}");
            assert!(!pool.guard.read().contains(&evicted), "{store:?}: the orphan is released");
            assert!(pool.guard.read().contains(&high), "{store:?}: a live reservation is kept");
        }
    }

    /// An allowlisted payer is also bounded by its balance. A reservation whose
    /// transaction left the protocol pool unobserved must not make the payer
    /// look unable to fund its next transaction, while one whose transaction is
    /// pooled does.
    #[tokio::test]
    async fn orphaned_reservation_does_not_block_an_allowlisted_payers_balance() {
        let payer = signer();
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            allowlisted_payers: vec![payer.address()],
            ..PoolPolicies::default()
        });
        let [first_sender, second_sender, third_sender] =
            std::array::from_fn(|_| funded_signer(&client));
        let sponsored =
            |sender: &PrivateKeySigner| sponsored_eoa_base_tx(sender, &payer, U256::ZERO, 1_000);
        // The payer can fund one sponsored transaction, not two.
        let max_cost = *sponsored(&first_sender).cost();
        client.add_account(
            payer.address(),
            ExtendedAccount::new(0, max_cost * U256::from(3) / U256::from(2)),
        );

        let orphan = add(&pool, sponsored(&first_sender)).await;
        pool.protocol_pool.remove_transactions(vec![orphan]);
        assert!(pool.get(&orphan).is_none());
        assert!(pool.guard.read().contains(&orphan));

        let funded = add(&pool, sponsored(&second_sender)).await;
        assert_store(&pool, funded, PoolStore::Protocol);
        assert!(!pool.guard.read().contains(&orphan));

        let error = pool
            .add_transaction(TransactionOrigin::External, sponsored(&third_sender))
            .await
            .expect_err("a live reservation uses up the payer's balance");
        assert!(error.to_string().contains("cannot fund"), "{error}");
        assert!(pool.guard.read().contains(&funded));
    }

    /// A payer that stays at its limit is checked against the stores once per
    /// canonical update, not on every retry. A reservation orphaned after that
    /// check keeps counting until the next canonical update, and the payer's
    /// first submission after it releases the reservation, before the reconcile
    /// sweep reaches it.
    #[tokio::test]
    async fn at_limit_payer_is_checked_for_orphans_once_per_canonical_update() {
        let two_pending =
            PoolConfig { pending_limit: SubPoolLimit::new(2, usize::MAX), ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(two_pending);
        let pool =
            pool.with_guard_limits(GuardLimits { payment_limit: 1, ..GuardLimits::default() });
        // Two sweep batches of records in no store, so the pass that starts at
        // block 1 is still running at block 2 on a snapshot that predates the
        // payer's transaction.
        for index in 0..GUARD_RECONCILE_BATCH * 2 {
            let account = Address::from_word(B256::from(U256::from(index + 1)));
            pool.guard
                .write()
                .try_admit(Admission {
                    hash: B256::from(U256::from(index + 1)),
                    sender: account,
                    payer: account,
                    payer_allowlisted: false,
                    payer_balance: U256::from(1_000),
                    max_cost: U256::from(1),
                    fee_caps: FeeCaps::default(),
                    watch_set: WatchSet::new(),
                })
                .unwrap();
        }
        commit_block(&pool, 1, vec![], vec![]);

        let [payer, high_payer, mid_payer] = std::array::from_fn(|_| funded_signer(&client));
        let protocol_tx = |signer: &PrivateKeySigner, max_fee_per_gas: u128| {
            self_paid_eoa_base_tx(signer, U256::ZERO, 0, 0, max_fee_per_gas)
        };
        let retry = || self_paid_eoa_base_tx(&payer, U256::from(1), 0, 0, 5_000);
        let rejected_at_limit = |error: PoolError| {
            assert!(error.to_string().contains("payment limit"), "{error}");
        };

        // The payer's only transaction is pooled: it is at its limit, and the
        // check finds nothing to release.
        let first = add(&pool, protocol_tx(&payer, 1_000)).await;
        rejected_at_limit(
            pool.add_transaction(TransactionOrigin::External, retry()).await.unwrap_err(),
        );

        // reth then evicts that transaction over capacity, in the same block.
        add(&pool, protocol_tx(&high_payer, 3_000)).await;
        add(&pool, protocol_tx(&mid_payer, 2_000)).await;
        assert!(pool.get(&first).is_none(), "reth evicts the lowest fee");
        rejected_at_limit(
            pool.add_transaction(TransactionOrigin::External, retry()).await.unwrap_err(),
        );
        assert!(pool.guard.read().contains(&first), "the payer is not checked again this block");

        commit_block(&pool, 2, vec![], vec![]);
        assert!(pool.guard.read().contains(&first), "the sweep has not reached the orphan");
        let reused = add(&pool, retry()).await;
        assert_store(&pool, reused, PoolStore::Sidecar);
        assert!(pool.guard.read().contains(&reused));
        assert!(!pool.guard.read().contains(&first), "the orphan is released");
    }

    /// A canonical balance drop makes a balance-bounded payer shed reservations
    /// until the rest fit. A reservation whose transaction reth evicted over
    /// capacity is shed first: the pooled transactions it sponsors stay, even
    /// though they tip less than the evicted one did.
    #[tokio::test]
    async fn balance_drop_releases_an_orphaned_reservation_before_evicting_pooled_transactions() {
        for through_state_diff in [true, false] {
            let payer = signer();
            let two_pending = PoolConfig {
                pending_limit: SubPoolLimit::new(2, usize::MAX),
                ..PoolConfig::default()
            };
            let (pool, client) = build_integration_pool_full(
                two_pending,
                false,
                PoolPolicies {
                    allowlisted_payers: vec![payer.address()],
                    ..PoolPolicies::default()
                },
            );
            let [orphan_sender, low_sender, mid_sender, high_payer, mid_payer] =
                std::array::from_fn(|_| funded_signer(&client));
            let sponsored = |sender: &PrivateKeySigner, nonce_key: U256, tip: u128| {
                sign_sponsored_base_tx(
                    sender,
                    &payer,
                    TxBase {
                        chain_id: test_chain_id(),
                        sender: None,
                        nonce_key,
                        nonce_sequence: 0,
                        valid_after: 0,
                        valid_before: 0,
                        max_priority_fee_per_gas: tip,
                        max_fee_per_gas: 1_000,
                        gas_limit: 1_000_000,
                        account_changes: Vec::new(),
                        calls: Vec::new(),
                        metadata: Bytes::new(),
                        payer: Some(payer.address()),
                    },
                )
            };
            let protocol_tx = |signer: &PrivateKeySigner, max_fee_per_gas: u128| {
                self_paid_eoa_base_tx(signer, U256::ZERO, 0, 0, max_fee_per_gas)
            };
            let reserved = |hash: TxHash| {
                let transaction = pool.get(&hash).unwrap();
                transaction.transaction.limit_class().unwrap().max_cost
            };
            fund(&client, payer.address());

            let orphan = add(&pool, sponsored(&orphan_sender, U256::ZERO, 5)).await;
            let low = add(&pool, sponsored(&low_sender, U256::from(1), 1)).await;
            let mid = add(&pool, sponsored(&mid_sender, U256::from(1), 2)).await;
            // Every sponsored transaction reserves the same amount.
            let max_cost = reserved(orphan);
            assert_eq!([reserved(low), reserved(mid)], [max_cost; 2]);
            add(&pool, protocol_tx(&high_payer, 3_000)).await;
            add(&pool, protocol_tx(&mid_payer, 2_000)).await;
            assert!(pool.get(&orphan).is_none(), "reth evicts the lowest protocol tip");
            assert!(pool.guard.read().contains(&orphan), "its reservation is left behind");
            assert_store(&pool, low, PoolStore::Sidecar);
            assert_store(&pool, mid, PoolStore::Sidecar);

            // The payer can now fund two of its three reservations.
            let balance = max_cost * U256::from(2);
            if through_state_diff {
                let removed = pool.apply_state_diff(&[AccountStateDiff {
                    address: payer.address(),
                    balance: Some(balance),
                    ..AccountStateDiff::new(payer.address())
                }]);
                assert!(removed.is_empty(), "no pooled transaction is evicted");
            } else {
                pool.update_accounts(vec![ChangedAccount {
                    address: payer.address(),
                    nonce: 0,
                    balance,
                }]);
            }

            assert!(
                !pool.guard.read().contains(&orphan),
                "{through_state_diff}: the orphan is released"
            );
            for live in [low, mid] {
                assert_store(&pool, live, PoolStore::Sidecar);
                assert!(pool.guard.read().contains(&live), "{through_state_diff}: {live}");
            }
        }
    }

    #[tokio::test]
    async fn guard_reconcile_does_not_count_records_released_after_the_snapshot() {
        let (pool, client) = build_integration_pool();
        fill_live_records(&pool, &client, GUARD_RECONCILE_BATCH + 1).await;
        commit_block(&pool, 1, vec![], vec![]);
        let pending = pool.reconcile_backlog.lock().clone();
        assert_eq!(pending.len(), 1);

        // The one hash still waiting in the backlog leaves the pool through an
        // observed path, which releases its guard record.
        pool.remove_transactions(pending.clone());
        assert!(!pool.guard.read().contains(&pending[0]));

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || commit_block(&pool, 2, vec![], vec![]));
        let reconciled =
            snapshotter.snapshot().into_vec().into_iter().find_map(|(key, _, _, value)| {
                let is_reconcile = key.key().name() == "txpool.guard.invalidated"
                    && key
                        .key()
                        .labels()
                        .any(|label| label.key() == "cause" && label.value() == "reconcile");
                match (is_reconcile, value) {
                    (true, DebugValue::Counter(count)) => Some(count),
                    _ => None,
                }
            });
        assert_eq!(reconciled.unwrap_or_default(), 0);
        assert!(pool.reconcile_backlog.lock().is_empty());
        assert_eq!(pool.guard.read().len(), GUARD_RECONCILE_BATCH);
    }

    #[tokio::test]
    async fn concurrent_protocol_replacements_leave_no_stale_guard_records() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let transactions = (0..16)
            .map(|index| self_paid_eoa_base_tx(&signer, U256::ZERO, 0, 0, 1_000 + index * 250))
            .collect::<Vec<_>>();

        let outcomes = join_all(
            transactions
                .into_iter()
                .map(|transaction| pool.add_transaction(TransactionOrigin::Local, transaction)),
        )
        .await;

        assert!(outcomes.iter().any(Result::is_ok));
        let tracked = pool.guard.read().tracked_hashes();
        assert_eq!(tracked.len(), 1, "same-nonce replacements must consume one guard slot");
        assert!(
            tracked.iter().all(|hash| pool.protocol_pool.get(hash).is_some()),
            "every guard record must still have a protocol-pool transaction"
        );
    }

    #[tokio::test]
    async fn stale_protocol_replacement_keeps_original_transaction() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());

        let original = self_paid_eoa_base_tx(&signer, U256::ZERO, 0, 0, 1_000);
        let original_hash = *original.hash();
        pool.add_transaction(TransactionOrigin::Local, original).await.unwrap();

        let replacement = self_paid_eoa_base_tx(&signer, U256::ZERO, 0, 0, 1_250);
        let replacement_hash = *replacement.hash();
        let replacement_sender = replacement.sender();
        let replacement_nonce = replacement.nonce();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::Local, replacement).await;
        pool.validator().validator().clear_limit_classes();

        let error = pool
            .add_validated_protocol_transaction(
                TransactionOrigin::Local,
                replacement_hash,
                replacement_sender,
                replacement_nonce,
                validated,
            )
            .expect_err("stale classification must reject before replacing the pooled transaction");

        assert!(error.to_string().contains("classification changed during validation"));
        assert!(pool.get(&replacement_hash).is_none());
        assert!(pool.get(&original_hash).is_some());
        assert!(pool.guard.read().contains(&original_hash));
        assert!(!pool.guard.read().contains(&replacement_hash));
    }

    #[tokio::test]
    async fn full_sidecar_evicts_the_cheapest_channel_transaction() {
        let config =
            PoolConfig { pending_limit: SubPoolLimit::new(1, usize::MAX), ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(config);
        let incumbent_signer = signer();
        let cheap_signer = signer();
        let rich_signer = signer();
        for signer in [&incumbent_signer, &cheap_signer, &rich_signer] {
            fund(&client, signer.address());
        }

        let incumbent = self_paid_eoa_base_tx(&incumbent_signer, U256::from(1), 0, 0, 2_000);
        let incumbent_hash = *incumbent.hash();
        pool.add_transaction(TransactionOrigin::External, incumbent).await.unwrap();
        let mut incumbent_events = pool.sidecar.listeners.write().subscribe_hash(incumbent_hash).0;

        let cheap = self_paid_eoa_base_tx(&cheap_signer, U256::from(1), 0, 0, 1_000);
        let cheap_hash = *cheap.hash();
        let error = pool
            .add_transaction(TransactionOrigin::External, cheap)
            .await
            .expect_err("a full sidecar must not admit a cheaper transaction");
        assert!(matches!(error.kind, PoolErrorKind::DiscardedOnInsert));
        assert!(pool.get(&cheap_hash).is_none());
        assert!(!pool.guard.read().contains(&cheap_hash));
        assert!(pool.get(&incumbent_hash).is_some());

        let rich = self_paid_eoa_base_tx(&rich_signer, U256::from(1), 0, 0, 3_000);
        let rich_hash = *rich.hash();
        pool.add_transaction(TransactionOrigin::External, rich).await.unwrap();
        assert!(pool.get(&rich_hash).is_some());
        assert!(pool.get(&incumbent_hash).is_none());
        assert!(!pool.guard.read().contains(&incumbent_hash));
        assert!(matches!(incumbent_events.next().await, Some(TransactionEvent::Discarded)));
    }

    #[tokio::test]
    async fn sidecar_lanes_below_the_pending_base_fee_rank_with_gapped_lanes() {
        let config =
            PoolConfig { pending_limit: SubPoolLimit::new(1, usize::MAX), ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(config);
        let gapped_signer = signer();
        let underpriced_signer = signer();
        for signer in [&gapped_signer, &underpriced_signer] {
            fund(&client, signer.address());
        }
        let gapped = self_paid_eoa_base_tx(&gapped_signer, U256::from(1), 1, 0, 1_000_000);
        let gapped_hash = *gapped.hash();
        pool.add_transaction(TransactionOrigin::External, gapped).await.unwrap();
        pool.set_block_info(BlockInfo { pending_basefee: 3_000, ..pool.block_info() });

        let underpriced = self_paid_eoa_base_tx(&underpriced_signer, U256::from(1), 0, 0, 2_000);
        let error = pool
            .add_transaction(TransactionOrigin::External, underpriced)
            .await
            .expect_err("a lane below the pending base fee cannot push out a gapped lane");
        assert!(matches!(error.kind, PoolErrorKind::DiscardedOnInsert));
        assert!(pool.get(&gapped_hash).is_some());
    }

    #[tokio::test]
    async fn sidecar_pool_size_reports_in_memory_size() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let transaction = self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, 1_000);
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        let pooled = pool.get(&hash).expect("sidecar holds the transaction");

        let reported = pool.pool_size();
        assert_eq!(reported.pending, 1);
        assert_eq!(reported.pending_size, pooled.transaction.size());
        assert_ne!(reported.pending_size, pooled.encoded_length());
    }

    #[tokio::test]
    async fn promoted_transaction_evicted_on_insert_is_not_announced_pending() {
        let config =
            PoolConfig { pending_limit: SubPoolLimit::new(2, usize::MAX), ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(config);
        let lane_signer = signer();
        let other_signer = signer();
        fund(&client, lane_signer.address());
        fund(&client, other_signer.address());

        let cheap_queued = self_paid_eoa_base_tx(&lane_signer, U256::from(1), 1, 0, 1_000);
        let cheap_queued_hash = *cheap_queued.hash();
        pool.add_transaction(TransactionOrigin::External, cheap_queued).await.unwrap();
        let other = self_paid_eoa_base_tx(&other_signer, U256::from(1), 0, 0, 5_000);
        pool.add_transaction(TransactionOrigin::External, other).await.unwrap();
        let mut pending =
            pool.sidecar.listeners.write().subscribe_pending(TransactionListenerKind::All);

        let gap_filler = self_paid_eoa_base_tx(&lane_signer, U256::from(1), 0, 0, 5_000);
        let gap_filler_hash = *gap_filler.hash();
        pool.add_transaction(TransactionOrigin::External, gap_filler).await.unwrap();

        assert!(pool.get(&cheap_queued_hash).is_none());
        let mut announced = Vec::new();
        while let Ok(hash) = pending.try_recv() {
            announced.push(hash);
        }
        assert_eq!(announced, vec![gap_filler_hash]);
    }

    #[tokio::test]
    async fn sidecar_rejects_fee_cap_below_the_protocol_floor() {
        let config = PoolConfig { minimal_protocol_basefee: 1_001, ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(config);
        let signer = signer();
        fund(&client, signer.address());

        let transaction = self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, 1_000);
        let error = pool
            .add_transaction(TransactionOrigin::External, transaction)
            .await
            .expect_err("the sidecar must apply the protocol fee floor");
        assert!(matches!(error.kind, PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(1_000)));
    }

    /// Gas limit of the transactions in the operator pool policy tests.
    const POLICY_GAS_LIMIT: u64 = 100_000;
    /// `max_fee_per_gas` of the transactions in the operator pool policy tests.
    const POLICY_MAX_FEE: u128 = 1_000;
    /// The protocol lane (nonce key zero) and a 2D nonce sidecar channel.
    const BASE_TX_ROUTES: [U256; 2] = [U256::ZERO, U256::from_limbs([1, 0, 0, 0])];

    fn policy_tx(nonce_key: U256) -> TxBase {
        TxBase {
            chain_id: test_chain_id(),
            nonce_key,
            max_fee_per_gas: POLICY_MAX_FEE,
            gas_limit: POLICY_GAS_LIMIT,
            ..Default::default()
        }
    }

    /// A [`policy_tx`] sponsored by `payer` whose `gas_limit + payer_auth` is
    /// exactly `reserved_gas`. `payer_auth` prices the payer signature's zero
    /// bytes, which change with every re-signing, so this re-signs with the
    /// previous `payer_auth` until the sum lands; varying the tip keeps
    /// deterministic signing from cycling between two prices.
    fn sponsored_policy_tx(
        signer: &PrivateKeySigner,
        payer: &PrivateKeySigner,
        nonce_key: U256,
        reserved_gas: u64,
    ) -> BasePooledTransaction {
        let mut gas_limit = POLICY_GAS_LIMIT;
        for max_priority_fee_per_gas in 0..32 {
            let tx = TxBase {
                gas_limit,
                max_priority_fee_per_gas,
                payer: Some(payer.address()),
                ..policy_tx(nonce_key)
            };
            let transaction = sign_sponsored_base_tx(signer, payer, tx);
            let signed = transaction.as_base_tx().expect("Base transaction");
            let payer_auth = IntrinsicGas::payer_auth_cost_of(signed);
            assert!(payer_auth > 0);
            if gas_limit + payer_auth == reserved_gas {
                return transaction;
            }
            gas_limit = reserved_gas - payer_auth;
        }
        panic!("payer_auth did not settle for reserved gas {reserved_gas}");
    }

    fn invalid_kind(
        error: &reth_transaction_pool::error::PoolError,
    ) -> &InvalidPoolTransactionError {
        match &error.kind {
            PoolErrorKind::InvalidTransaction(kind) => kind,
            other => panic!("expected an invalid transaction, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn base_tx_routes_enforce_the_minimum_priority_fee() {
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            minimum_priority_fee: Some(10),
            ..Default::default()
        });
        let signer = signer();
        fund(&client, signer.address());

        for nonce_key in BASE_TX_ROUTES {
            let with_tip = |max_priority_fee_per_gas| {
                sign_eoa_base_tx(
                    &signer,
                    TxBase { max_priority_fee_per_gas, ..policy_tx(nonce_key) },
                )
            };
            let error = pool
                .add_transaction(TransactionOrigin::External, with_tip(9))
                .await
                .expect_err("a tip below the minimum is rejected");
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::PriorityFeeBelowMinimum {
                        minimum_priority_fee: 10
                    }
                ),
                "nonce key {nonce_key}: {error:?}"
            );
            pool.add_transaction(TransactionOrigin::External, with_tip(10))
                .await
                .expect("a tip at the minimum is admitted");
        }
    }

    /// Reth applies the minimum priority fee to local submissions too, so a local
    /// Base transaction is rejected exactly as a local EIP-1559 one is.
    #[tokio::test]
    async fn minimum_priority_fee_applies_to_local_submissions_of_every_type() {
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            minimum_priority_fee: Some(10),
            ..Default::default()
        });
        let signer = signer();
        fund(&client, signer.address());

        let eip1559 = signed_1559_with_fees(&signer, 0, POLICY_MAX_FEE, 9);
        let mut transactions = vec![eip1559];
        transactions.extend(BASE_TX_ROUTES.map(|nonce_key| {
            sign_eoa_base_tx(
                &signer,
                TxBase { max_priority_fee_per_gas: 9, ..policy_tx(nonce_key) },
            )
        }));
        for transaction in transactions {
            let hash = *transaction.hash();
            let error = pool
                .add_transaction(TransactionOrigin::Local, transaction)
                .await
                .expect_err("a local tip below the minimum is rejected");
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::PriorityFeeBelowMinimum {
                        minimum_priority_fee: 10
                    }
                ),
                "transaction {hash}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn base_tx_routes_enforce_the_block_gas_limit() {
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            block_gas_limit: POLICY_GAS_LIMIT,
            ..Default::default()
        });
        let signer = signer();
        fund(&client, signer.address());

        for nonce_key in BASE_TX_ROUTES {
            let with_gas =
                |gas_limit| sign_eoa_base_tx(&signer, TxBase { gas_limit, ..policy_tx(nonce_key) });
            let error = pool
                .add_transaction(TransactionOrigin::External, with_gas(POLICY_GAS_LIMIT + 1))
                .await
                .expect_err("gas above the block gas limit is rejected");
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::ExceedsGasLimit(gas, limit)
                        if *gas == POLICY_GAS_LIMIT + 1 && *limit == POLICY_GAS_LIMIT
                ),
                "nonce key {nonce_key}: {error:?}"
            );
            pool.add_transaction(TransactionOrigin::External, with_gas(POLICY_GAS_LIMIT))
                .await
                .expect("gas at the block gas limit is admitted");
        }
    }

    /// Execution reserves `gas_limit + payer_auth` against the block, so a
    /// sponsored transaction whose `gas_limit` alone fits is still rejected.
    #[tokio::test]
    async fn base_tx_block_gas_limit_includes_payer_authentication() {
        const SPONSORED_GAS_LIMIT: u64 = 1_000_000;
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            block_gas_limit: SPONSORED_GAS_LIMIT,
            ..Default::default()
        });
        let (signer, payer) = (signer(), signer());
        fund(&client, signer.address());
        fund(&client, payer.address());

        for nonce_key in BASE_TX_ROUTES {
            let transaction = sponsored_eoa_base_tx(&signer, &payer, nonce_key, POLICY_MAX_FEE);
            let signed = transaction.as_base_tx().expect("Base transaction");
            assert_eq!(signed.tx().gas_limit, SPONSORED_GAS_LIMIT);
            let payer_auth = IntrinsicGas::payer_auth_cost_of(signed);
            assert!(payer_auth > 0);

            let error = pool
                .add_transaction(TransactionOrigin::External, transaction)
                .await
                .expect_err("gas_limit plus payer authentication exceeds the block gas limit");
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::ExceedsGasLimit(gas, limit)
                        if *gas == SPONSORED_GAS_LIMIT + payer_auth
                            && *limit == SPONSORED_GAS_LIMIT
                ),
                "nonce key {nonce_key}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn base_tx_routes_enforce_the_max_tx_gas_limit() {
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            max_tx_gas_limit: Some(POLICY_GAS_LIMIT - 1),
            ..Default::default()
        });
        let signer = signer();
        fund(&client, signer.address());

        for nonce_key in BASE_TX_ROUTES {
            let error = pool
                .add_transaction(
                    TransactionOrigin::External,
                    sign_eoa_base_tx(&signer, policy_tx(nonce_key)),
                )
                .await
                .expect_err("gas above the operator cap is rejected");
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::MaxTxGasLimitExceeded(gas, cap)
                        if *gas == POLICY_GAS_LIMIT && *cap == POLICY_GAS_LIMIT - 1
                ),
                "nonce key {nonce_key}: {error:?}"
            );
        }
    }

    /// The operator cap bounds `gas_limit + payer_auth`, so a sponsored
    /// transaction whose `gas_limit` alone fits is still rejected.
    #[tokio::test]
    async fn base_tx_max_tx_gas_limit_includes_payer_authentication() {
        const CAP: u64 = POLICY_GAS_LIMIT;
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            max_tx_gas_limit: Some(CAP),
            ..Default::default()
        });
        let (signer, payer) = (signer(), signer());
        fund(&client, payer.address());

        for nonce_key in BASE_TX_ROUTES {
            let transaction = sponsored_policy_tx(&signer, &payer, nonce_key, CAP + 1);
            let error = pool
                .add_transaction(TransactionOrigin::External, transaction)
                .await
                .expect_err("gas_limit plus payer authentication exceeds the operator cap");
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::MaxTxGasLimitExceeded(gas, cap)
                        if *gas == CAP + 1 && *cap == CAP
                ),
                "nonce key {nonce_key}: {error:?}"
            );
            let transaction = sponsored_policy_tx(&signer, &payer, nonce_key, CAP);
            pool.add_transaction(TransactionOrigin::External, transaction)
                .await
                .expect("gas_limit plus payer authentication at the operator cap is admitted");
        }
    }

    /// The fee cap bounds `(gas_limit + payer_auth) * max_fee_per_gas`, so a
    /// sponsored transaction whose `gas_limit` alone fits is still rejected.
    #[tokio::test]
    async fn base_tx_fee_cap_includes_payer_authentication() {
        let tx_fee_cap = u128::from(POLICY_GAS_LIMIT) * POLICY_MAX_FEE;
        let (pool, client) =
            build_integration_pool_with_policies(PoolPolicies { tx_fee_cap, ..Default::default() });
        let (signer, payer) = (signer(), signer());
        fund(&client, payer.address());

        for nonce_key in BASE_TX_ROUTES {
            let transaction = sponsored_policy_tx(&signer, &payer, nonce_key, POLICY_GAS_LIMIT + 1);
            let error = pool
                .add_transaction(TransactionOrigin::Local, transaction)
                .await
                .expect_err("the payer's maximum gas charge exceeds the fee cap");
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::ExceedsFeeCap { max_tx_fee_wei, tx_fee_cap_wei }
                        if *max_tx_fee_wei == tx_fee_cap + POLICY_MAX_FEE
                            && *tx_fee_cap_wei == tx_fee_cap
                ),
                "nonce key {nonce_key}: {error:?}"
            );
            let transaction = sponsored_policy_tx(&signer, &payer, nonce_key, POLICY_GAS_LIMIT);
            pool.add_transaction(TransactionOrigin::Local, transaction)
                .await
                .expect("the payer's maximum gas charge at the fee cap is admitted");
        }
    }

    /// The RPC fee cap bounds the payer's maximum gas charge, and only for
    /// local submissions.
    #[tokio::test]
    async fn base_tx_routes_enforce_the_fee_cap_for_local_submissions() {
        let max_tx_fee = u128::from(POLICY_GAS_LIMIT) * POLICY_MAX_FEE;
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            tx_fee_cap: max_tx_fee - 1,
            ..Default::default()
        });
        let signer = signer();
        fund(&client, signer.address());

        for nonce_key in BASE_TX_ROUTES {
            let transaction = sign_eoa_base_tx(&signer, policy_tx(nonce_key));
            let error = pool
                .add_transaction(TransactionOrigin::Local, transaction.clone())
                .await
                .expect_err("a local submission above the fee cap is rejected");
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::ExceedsFeeCap { max_tx_fee_wei, tx_fee_cap_wei }
                        if *max_tx_fee_wei == max_tx_fee && *tx_fee_cap_wei == max_tx_fee - 1
                ),
                "nonce key {nonce_key}: {error:?}"
            );
            pool.add_transaction(TransactionOrigin::External, transaction)
                .await
                .expect("the fee cap does not apply to external transactions");
        }
    }

    /// Both routes recheck the block gas limit at insert against the pool's
    /// block info, which can move after validation.
    #[tokio::test]
    async fn base_tx_routes_recheck_the_block_gas_limit_at_insert() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        pool.set_block_info(BlockInfo {
            block_gas_limit: POLICY_GAS_LIMIT - 1,
            ..pool.block_info()
        });

        for nonce_key in BASE_TX_ROUTES {
            let error = pool
                .add_transaction(
                    TransactionOrigin::External,
                    sign_eoa_base_tx(&signer, policy_tx(nonce_key)),
                )
                .await
                .expect_err("gas above the pool's block gas limit is rejected at insert");
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::ExceedsGasLimit(gas, limit)
                        if *gas == POLICY_GAS_LIMIT && *limit == POLICY_GAS_LIMIT - 1
                ),
                "nonce key {nonce_key}: {error:?}"
            );
        }
    }

    /// The insert-time recheck bounds `gas_limit + payer_auth`, as validation does,
    /// so a sponsored transaction whose `gas_limit` alone fits the moved block gas
    /// limit is still rejected.
    #[tokio::test]
    async fn base_tx_insert_recheck_includes_payer_authentication() {
        let (pool, client) = build_integration_pool();
        let (signer, payer) = (signer(), signer());
        fund(&client, payer.address());
        pool.set_block_info(BlockInfo { block_gas_limit: POLICY_GAS_LIMIT, ..pool.block_info() });

        for nonce_key in BASE_TX_ROUTES {
            let transaction = sponsored_policy_tx(&signer, &payer, nonce_key, POLICY_GAS_LIMIT + 1);
            let error =
                pool.add_transaction(TransactionOrigin::External, transaction).await.expect_err(
                    "gas_limit plus payer authentication exceeds the pool's block gas limit",
                );
            assert!(
                matches!(
                    invalid_kind(&error),
                    InvalidPoolTransactionError::ExceedsGasLimit(gas, limit)
                        if *gas == POLICY_GAS_LIMIT + 1 && *limit == POLICY_GAS_LIMIT
                ),
                "nonce key {nonce_key}: {error:?}"
            );
            let transaction = sponsored_policy_tx(&signer, &payer, nonce_key, POLICY_GAS_LIMIT);
            pool.add_transaction(TransactionOrigin::External, transaction)
                .await
                .expect("gas_limit plus payer authentication at the block gas limit is admitted");
        }
    }

    #[tokio::test]
    async fn stale_sidecar_replacement_restores_original_transaction() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());

        let original = self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, 1_000);
        let original_hash = *original.hash();
        pool.add_transaction(TransactionOrigin::Local, original).await.unwrap();

        let replacement = self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, 1_250);
        let replacement_hash = *replacement.hash();
        let mut replacement_events =
            pool.sidecar.listeners.write().subscribe_hash(replacement_hash).0;
        let snapshot = pool.validation_snapshot(PoolStore::Sidecar).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::Local, replacement).await;
        pool.validator().validator().clear_limit_classes();

        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Sidecar,
                validated,
                TransactionOrigin::Local,
                snapshot,
            )
            .expect_err("stale classification must reject the replacement");
        assert!(error.to_string().contains("classification changed during validation"));
        assert!(pool.get(&replacement_hash).is_none());
        assert!(pool.get(&original_hash).is_some());
        assert!(pool.guard.read().contains(&original_hash));
        assert!(!pool.guard.read().contains(&replacement_hash));
        assert!(matches!(replacement_events.next().await, Some(TransactionEvent::Discarded)));
    }

    #[tokio::test]
    async fn rolled_back_insert_still_announces_the_anchored_lane() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());

        let queued = self_paid_eoa_base_tx(&signer, U256::from(1), 1, 0, 1_000);
        let queued_hash = *queued.hash();
        pool.add_transaction(TransactionOrigin::Local, queued).await.unwrap();
        let mut queued_events = pool.sidecar.listeners.write().subscribe_hash(queued_hash).0;

        let successor = self_paid_eoa_base_tx(&signer, U256::from(1), 2, 0, 1_000);
        let snapshot = pool.validation_snapshot(PoolStore::Sidecar).unwrap();
        let validated = match pool
            .validator()
            .validate_transaction(TransactionOrigin::Local, successor)
            .await
        {
            TransactionValidationOutcome::Valid {
                balance,
                bytecode_hash,
                transaction,
                propagate,
                authorities,
                ..
            } => TransactionValidationOutcome::Valid {
                balance,
                state_nonce: 1,
                bytecode_hash,
                transaction,
                propagate,
                authorities,
            },
            other => panic!("successor must validate: {other:?}"),
        };
        pool.validator().validator().clear_limit_classes();

        pool.add_validated_lane_transaction(
            PoolStore::Sidecar,
            validated,
            TransactionOrigin::Local,
            snapshot,
        )
        .expect_err("stale classification must roll back the insert");

        let pending = pool.sidecar.pool.read().pending_transactions();
        assert!(pending.iter().any(|transaction| *transaction.hash() == queued_hash));
        assert!(matches!(
            queued_events.next().now_or_never(),
            Some(Some(TransactionEvent::Pending))
        ));
    }

    #[tokio::test]
    async fn insert_discarded_by_eviction_still_announces_the_anchored_lane() {
        let config =
            PoolConfig { pending_limit: SubPoolLimit::new(2, usize::MAX), ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(config);
        let lane_signer = signer();
        let other_signer = signer();
        fund(&client, lane_signer.address());
        fund(&client, other_signer.address());

        let queued = self_paid_eoa_base_tx(&lane_signer, U256::from(1), 1, 0, 1_000);
        let queued_hash = *queued.hash();
        pool.add_transaction(TransactionOrigin::External, queued).await.unwrap();
        let other = self_paid_eoa_base_tx(&other_signer, U256::from(1), 0, 0, 5_000);
        pool.add_transaction(TransactionOrigin::External, other).await.unwrap();
        let mut queued_events = pool.sidecar.listeners.write().subscribe_hash(queued_hash).0;

        let successor = self_paid_eoa_base_tx(&lane_signer, U256::from(1), 2, 0, 1_000);
        let snapshot = pool.validation_snapshot(PoolStore::Sidecar).unwrap();
        let validated = match pool
            .validator()
            .validate_transaction(TransactionOrigin::External, successor)
            .await
        {
            TransactionValidationOutcome::Valid {
                balance,
                bytecode_hash,
                transaction,
                propagate,
                authorities,
                ..
            } => TransactionValidationOutcome::Valid {
                balance,
                state_nonce: 1,
                bytecode_hash,
                transaction,
                propagate,
                authorities,
            },
            other => panic!("successor must validate: {other:?}"),
        };

        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Sidecar,
                validated,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("the cheapest tail is the inserted transaction");
        assert!(matches!(error.kind, PoolErrorKind::DiscardedOnInsert));

        let pending = pool.sidecar.pool.read().pending_transactions();
        assert!(pending.iter().any(|transaction| *transaction.hash() == queued_hash));
        assert!(matches!(
            queued_events.next().now_or_never(),
            Some(Some(TransactionEvent::Pending))
        ));
    }

    #[tokio::test]
    async fn exact_state_diff_and_feed_gap_remove_sidecar_members() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());

        let keyed = self_paid_eoa_base_tx(&signer, U256::from(2), 0, 0, 1_000);
        let keyed_hash = *keyed.hash();
        pool.add_transaction(TransactionOrigin::Local, keyed).await.unwrap();
        let pooled = pool.get(&keyed_hash).unwrap();
        let (address, slot) = pooled
            .transaction
            .watch_set()
            .unwrap()
            .iter()
            .find_map(|key| match key {
                InvalidationKey::Slot { address, slot } => Some((*address, *slot)),
                _ => None,
            })
            .expect("a 2D nonce channel must expose an exact nonce-slot dependency");

        let removed = pool.apply_state_diff(&[AccountStateDiff {
            address,
            changed_slots: vec![(slot, U256::from(1))],
            ..Default::default()
        }]);
        assert_eq!(removed.len(), 1);
        assert_eq!(*removed[0].hash(), keyed_hash);
        assert!(pool.get(&keyed_hash).is_none());
        assert!(!pool.guard.read().contains(&keyed_hash));

        let channel = self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, 1_000);
        let channel_hash = *channel.hash();
        pool.add_transaction(TransactionOrigin::Local, channel).await.unwrap();
        assert!(pool.guard.read().contains(&channel_hash));

        let removed = pool.invalidate_all_tracked_transactions(InvalidationCause::Reorg);
        assert_eq!(removed.len(), 1);
        assert_eq!(*removed[0].hash(), channel_hash);
        assert!(pool.get(&channel_hash).is_none());
        assert!(pool.guard.read().is_empty());
    }

    /// Including a lane head advances the nonce its successors watch. Canonical
    /// invalidation drops only what the advance leaves behind, on both the
    /// sidecar (2D channel slot) and protocol (key-0 account nonce) routes.
    #[tokio::test]
    async fn canonical_nonce_advance_keeps_lane_successors() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let channel = U256::from(2);
        let lane: Vec<_> = (0..2)
            .map(|sequence| self_paid_eoa_base_tx(&signer, channel, sequence, 0, 1_000))
            .collect();
        let protocol: Vec<_> = (0..2)
            .map(|sequence| self_paid_eoa_base_tx(&signer, U256::ZERO, sequence, 0, 1_000))
            .collect();
        for transaction in lane.iter().chain(&protocol) {
            pool.add_transaction(TransactionOrigin::Local, transaction.clone()).await.unwrap();
        }
        let mut successor_events = pool.sidecar.listeners.write().subscribe_hash(*lane[1].hash()).0;
        let slot = NonceManagerStorage::nonce_slot(signer.address(), channel).unwrap();

        let removed = pool.apply_state_diff(&[
            AccountStateDiff {
                address: NonceManagerStorage::ADDRESS,
                changed_slots: vec![(B256::from(slot), U256::from(1))],
                ..Default::default()
            },
            AccountStateDiff { address: signer.address(), nonce: Some(1), ..Default::default() },
        ]);

        let mut removed: Vec<_> = removed.iter().map(|transaction| *transaction.hash()).collect();
        removed.sort_unstable();
        let mut expected = vec![*lane[0].hash(), *protocol[0].hash()];
        expected.sort_unstable();
        assert_eq!(removed, expected);
        for kept in [&lane[1], &protocol[1]] {
            assert!(pool.get(kept.hash()).is_some());
            assert!(pool.guard.read().contains(kept.hash()));
        }
        let pending: Vec<_> = pool
            .sidecar
            .pool
            .read()
            .pending_transactions()
            .iter()
            .map(|transaction| *transaction.hash())
            .collect();
        assert!(pending.contains(lane[1].hash()));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), successor_events.next()).await.is_err(),
            "a successor that stays pending is not re-announced"
        );
    }

    #[tokio::test]
    async fn stale_nonce_diff_does_not_rewind_a_lane() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let channel = U256::from(2);
        let lane: Vec<_> = (0..3)
            .map(|sequence| self_paid_eoa_base_tx(&signer, channel, sequence, 0, 1_000))
            .collect();
        for transaction in &lane {
            pool.add_transaction(TransactionOrigin::Local, transaction.clone()).await.unwrap();
        }
        let slot = B256::from(NonceManagerStorage::nonce_slot(signer.address(), channel).unwrap());
        let nonce_diff = |value: u64| AccountStateDiff {
            address: NonceManagerStorage::ADDRESS,
            changed_slots: vec![(slot, U256::from(value))],
            ..Default::default()
        };
        pool.apply_state_diff(&[nonce_diff(2)]);
        let mut head_events = pool.sidecar.listeners.write().subscribe_hash(*lane[2].hash()).0;

        let removed = pool.apply_state_diff(&[nonce_diff(1)]);

        assert!(removed.is_empty());
        let pending: Vec<_> = pool
            .sidecar
            .pool
            .read()
            .pending_transactions()
            .iter()
            .map(|transaction| *transaction.hash())
            .collect();
        assert_eq!(pending, vec![*lane[2].hash()]);
        assert!(head_events.next().now_or_never().is_none(), "the head must not be re-queued");
    }

    #[tokio::test]
    async fn canonical_maintenance_prunes_mined_nonce_free_and_releases_guard() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let transaction = self_paid_eoa_base_tx(
            &signer,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            INTEGRATION_POOL_NOW_MS + TxBaseConstants::NONCE_FREE_MAX_EXPIRY_WINDOW,
            1_000,
        );
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::Local, transaction).await.unwrap();
        assert!(pool.sidecar.pool.read().contains(&hash));
        assert!(pool.guard.read().contains(&hash));

        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header { timestamp: 1, ..Default::default() },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 0,
            pending_block_blob_fee: None,
            changed_accounts: Vec::new(),
            mined_transactions: vec![hash],
            update_kind: PoolUpdateKind::Commit,
        });

        assert!(pool.get(&hash).is_none());
        assert!(!pool.sidecar.pool.read().contains(&hash));
        assert!(!pool.guard.read().contains(&hash));
    }

    #[tokio::test]
    async fn mined_replay_id_twin_evicts_nonce_free_transaction() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let expiry = INTEGRATION_POOL_NOW_MS + TxBaseConstants::NONCE_FREE_MAX_EXPIRY_WINDOW;
        let nonce_free = |expiry, max_fee_per_gas| {
            self_paid_eoa_base_tx(
                &signer,
                TxBaseConstants::NONCE_KEY_MAX,
                0,
                expiry,
                max_fee_per_gas,
            )
        };
        let pooled = nonce_free(expiry, 1_000);
        // A fee bump this node never saw: another hash, the same `replay_id`.
        let twin = nonce_free(expiry, 1_100);
        let unrelated = nonce_free(expiry - 1, 1_000);
        let replay_id = pooled.base_tx_replay_id().unwrap();
        assert_ne!(twin.hash(), pooled.hash());
        assert_eq!(twin.base_tx_replay_id(), Some(replay_id));
        for transaction in [&pooled, &unrelated] {
            pool.add_transaction(TransactionOrigin::Local, transaction.clone()).await.unwrap();
        }

        // Mining the twin records its `replay_id` with its `valid_before`.
        let removed = pool.apply_state_diff(&[AccountStateDiff {
            address: NonceManagerStorage::ADDRESS,
            changed_slots: vec![(
                B256::from(NonceManagerStorage::expiring_nonce_seen_slot(replay_id)),
                U256::from(expiry),
            )],
            ..Default::default()
        }]);

        assert_eq!(removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(), [*pooled.hash()]);
        assert!(pool.get(pooled.hash()).is_none());
        assert!(!pool.sidecar.pool.read().contains(pooled.hash()));
        assert!(!pool.guard.read().contains(pooled.hash()));
        assert!(pool.sidecar.pool.read().contains(unrelated.hash()));
        assert!(pool.guard.read().contains(unrelated.hash()));
    }

    #[tokio::test]
    async fn mined_original_evicts_its_pooled_replacement() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let expiry = INTEGRATION_POOL_NOW_MS + TxBaseConstants::NONCE_FREE_MAX_EXPIRY_WINDOW;
        let nonce_free = |max_fee_per_gas| {
            self_paid_eoa_base_tx(
                &signer,
                TxBaseConstants::NONCE_KEY_MAX,
                0,
                expiry,
                max_fee_per_gas,
            )
        };
        let original = nonce_free(1_000);
        let replacement = nonce_free(2_000);
        let replay_id = original.base_tx_replay_id().unwrap();
        pool.add_transaction(TransactionOrigin::Local, original.clone()).await.unwrap();
        pool.add_transaction(TransactionOrigin::Local, replacement.clone()).await.unwrap();
        assert!(pool.get(original.hash()).is_none());
        assert!(pool.guard.read().contains(replacement.hash()));

        // The original is mined anyway: pruning by mined hash misses the replacement.
        canonical_update(&pool, 1, Vec::new(), vec![*original.hash()], PoolUpdateKind::Commit);
        assert!(pool.sidecar.pool.read().contains(replacement.hash()));

        // Its execution records the shared `replay_id`, which evicts the replacement.
        let removed = pool.apply_state_diff(&[AccountStateDiff {
            address: NonceManagerStorage::ADDRESS,
            changed_slots: vec![(
                B256::from(NonceManagerStorage::expiring_nonce_seen_slot(replay_id)),
                U256::from(expiry),
            )],
            ..Default::default()
        }]);

        assert_eq!(removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(), [*replacement.hash()]);
        assert!(pool.get(replacement.hash()).is_none());
        assert!(!pool.sidecar.pool.read().contains(replacement.hash()));
        assert!(!pool.guard.read().contains(replacement.hash()));
    }

    #[tokio::test]
    async fn account_update_releases_guard_for_protocol_discard() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let transaction = self_paid_eoa_base_tx(&signer, U256::ZERO, 0, 0, 1_000);
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::Local, transaction).await.unwrap();
        assert!(pool.guard.read().contains(&hash));

        pool.update_accounts(vec![ChangedAccount {
            address: signer.address(),
            nonce: 1,
            balance: U256::MAX,
        }]);

        assert!(pool.get(&hash).is_none());
        assert!(!pool.guard.read().contains(&hash));
    }

    fn is_pending(pool: &IntegrationPool, hash: TxHash) -> bool {
        pool.pending_transactions().iter().any(|transaction| *transaction.hash() == hash)
    }

    #[tokio::test]
    async fn sponsored_key0_transaction_is_not_demoted_by_sender_account_changes() {
        let (pool, client) = build_integration_pool();
        let [sender, payer] = std::array::from_fn(|_| signer());
        fund(&client, payer.address());
        let transaction = sponsored_eoa_base_tx(&sender, &payer, U256::ZERO, 1_000);
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        assert!(is_pending(&pool, hash));

        pool.update_accounts(vec![ChangedAccount {
            address: sender.address(),
            nonce: 0,
            balance: U256::from(1),
        }]);
        assert!(is_pending(&pool, hash), "the unfunded sender does not pay for a sponsored tx");
        assert!(pool.best_transactions().any(|transaction| *transaction.hash() == hash));

        pool.update_accounts(vec![ChangedAccount {
            address: payer.address(),
            nonce: 0,
            balance: U256::from(1),
        }]);
        assert!(pool.get(&hash).is_none(), "the payer's balance still bounds a sponsored tx");
    }

    /// More of a payer's own transactions than reth's EIP-7702 delegation
    /// slot limit allows a delegated account.
    fn over_delegation_slot_limit() -> u64 {
        PoolConfig::default().max_inflight_delegated_slot_limit as u64 + 1
    }

    #[tokio::test]
    async fn sponsoring_a_key0_transaction_does_not_limit_the_payers_own_transactions() {
        let (pool, client) = build_integration_pool();
        let [sender, payer] = std::array::from_fn(|_| signer());
        fund(&client, payer.address());
        let sponsored = sponsored_eoa_base_tx(&sender, &payer, U256::ZERO, 1_000);
        pool.add_transaction(TransactionOrigin::External, sponsored).await.unwrap();

        for nonce in 0..over_delegation_slot_limit() {
            let result =
                pool.add_transaction(TransactionOrigin::External, signed_1559(&payer, nonce)).await;
            assert!(result.is_ok(), "payer transaction {nonce} was rejected: {result:?}");
        }
    }

    #[tokio::test]
    async fn a_payer_with_pending_transactions_can_sponsor_a_key0_transaction() {
        let (pool, client) = build_integration_pool();
        let [sender, payer] = std::array::from_fn(|_| signer());
        fund(&client, payer.address());
        for nonce in 0..over_delegation_slot_limit() {
            pool.add_transaction(TransactionOrigin::External, signed_1559(&payer, nonce))
                .await
                .unwrap();
        }

        let sponsored = sponsored_eoa_base_tx(&sender, &payer, U256::ZERO, 1_000);
        let hash = *sponsored.hash();
        let result = pool.add_transaction(TransactionOrigin::External, sponsored).await;
        assert!(result.is_ok(), "the sponsored transaction was rejected: {result:?}");
        assert!(is_pending(&pool, hash));
    }

    #[tokio::test]
    async fn self_paid_key0_transaction_leaves_pending_when_sender_balance_drops() {
        let (pool, client) = build_integration_pool();
        let sender = signer();
        fund(&client, sender.address());
        let transaction = self_paid_eoa_base_tx(&sender, U256::ZERO, 0, 0, 1_000);
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        assert!(is_pending(&pool, hash));

        pool.update_accounts(vec![ChangedAccount {
            address: sender.address(),
            nonce: 0,
            balance: U256::from(1),
        }]);
        assert!(!is_pending(&pool, hash));
        assert!(pool.best_transactions().all(|transaction| *transaction.hash() != hash));
    }

    const TIPPING_MAX_FEE_PER_GAS: u128 = 1_000;
    const TIPPING_GAS_LIMIT: u64 = 1_000_000;
    const TIPPING_NONCE_KEY: U256 = U256::from_limbs([7, 0, 0, 0]);

    /// The most a [`tipping_eoa_base_tx`] transaction can charge in fees.
    fn tipping_fees() -> U256 {
        U256::from(TIPPING_GAS_LIMIT) * U256::from(TIPPING_MAX_FEE_PER_GAS)
    }

    /// A key-0 Base transaction declaring `tip` to the sequencer fee vault.
    fn tipping_eoa_base_tx(
        signer: &PrivateKeySigner,
        payer: Option<&PrivateKeySigner>,
        nonce_sequence: u64,
        tip: U256,
    ) -> BasePooledTransaction {
        tipping_base_tx(signer, payer, U256::ZERO, nonce_sequence, 0, tip)
    }

    /// A tipping finite-channel sidecar transaction on [`TIPPING_NONCE_KEY`].
    fn tipping_channel_base_tx(
        signer: &PrivateKeySigner,
        payer: Option<&PrivateKeySigner>,
        nonce_sequence: u64,
        tip: U256,
    ) -> BasePooledTransaction {
        tipping_base_tx(signer, payer, TIPPING_NONCE_KEY, nonce_sequence, 0, tip)
    }

    /// A tipping nonce-free sidecar transaction; `expiry_offset_ms` keeps
    /// each one a distinct sidecar member.
    fn tipping_nonce_free_base_tx(
        signer: &PrivateKeySigner,
        expiry_offset_ms: u64,
        tip: U256,
    ) -> BasePooledTransaction {
        tipping_base_tx(
            signer,
            None,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            INTEGRATION_POOL_NOW_MS + expiry_offset_ms + 1,
            tip,
        )
    }

    fn tipping_base_tx(
        signer: &PrivateKeySigner,
        payer: Option<&PrivateKeySigner>,
        nonce_key: U256,
        nonce_sequence: u64,
        valid_before: u64,
        tip: U256,
    ) -> BasePooledTransaction {
        tipping_base_tx_with_fees(
            signer,
            payer,
            nonce_key,
            nonce_sequence,
            valid_before,
            tip,
            (0, TIPPING_MAX_FEE_PER_GAS),
        )
    }

    /// [`tipping_base_tx`] with explicit `(max_priority_fee_per_gas, max_fee_per_gas)`.
    fn tipping_base_tx_with_fees(
        signer: &PrivateKeySigner,
        payer: Option<&PrivateKeySigner>,
        nonce_key: U256,
        nonce_sequence: u64,
        valid_before: u64,
        tip: U256,
        (max_priority_fee_per_gas, max_fee_per_gas): (u128, u128),
    ) -> BasePooledTransaction {
        let tx = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key,
            nonce_sequence,
            valid_after: 0,
            valid_before,
            max_priority_fee_per_gas,
            max_fee_per_gas,
            gas_limit: TIPPING_GAS_LIMIT,
            account_changes: Vec::new(),
            calls: vec![vec![Call {
                to: Predeploys::SEQUENCER_FEE_VAULT,
                value: tip,
                data: Bytes::new(),
            }]],
            metadata: Bytes::new(),
            payer: payer.map(PrivateKeySigner::address),
        };
        let sender_auth = signer.sign_hash_sync(&tx.sender_signature_hash()).unwrap();
        let payer_auth = payer.map_or_else(Vec::new, |payer| {
            let payer_sig =
                payer.sign_hash_sync(&tx.payer_signature_hash(signer.address())).unwrap();
            let mut payer_auth = TxBaseConstants::K1_AUTHENTICATOR.to_vec();
            payer_auth.extend_from_slice(&payer_sig.as_bytes());
            payer_auth
        });
        let signed = TxBaseSigned::new(
            tx,
            Bytes::from(sender_auth.as_bytes().to_vec()),
            Bytes::from(payer_auth),
        );
        let pooled = ConsensusPooledTransaction::Base(signed);
        BasePooledTransaction::from_pooled(Recovered::new_unchecked(pooled, signer.address()))
    }

    /// Sets `address`'s balance in the provider, then passes it on the way a
    /// drift reload does, so the pool reads the same balance back.
    fn set_balance(pool: &IntegrationPool, address: Address, balance: U256) {
        let client = pool.validator().validator().client();
        let nonce =
            client.basic_account(&address).ok().flatten().map_or(0, |account| account.nonce);
        client.add_account(address, ExtendedAccount::new(nonce, balance));
        pool.update_accounts(vec![ChangedAccount { address, nonce: 0, balance }]);
    }

    fn is_best(pool: &IntegrationPool, hash: TxHash) -> bool {
        pool.best_transactions().any(|transaction| *transaction.hash() == hash)
    }

    #[tokio::test]
    async fn one_balance_backs_only_one_full_balance_coinbase_tip() {
        let mut config = PoolConfig::default();
        config.pending_limit.max_txs = 2;
        let (pool, client) = build_integration_pool_with_config(config);
        let [attacker, honest] = std::array::from_fn(|_| signer());
        let balance = U256::from(10) * tipping_fees();
        client.add_account(attacker.address(), ExtendedAccount::new(0, balance));
        fund(&client, honest.address());

        let honest_tx = signed_1559_with_fees(&honest, 0, 1_000, 1);
        let honest_hash = *honest_tx.hash();
        pool.add_transaction(TransactionOrigin::External, honest_tx).await.unwrap();

        let full_balance_tip = balance - tipping_fees();
        let mut hashes = Vec::new();
        for nonce in 0..4 {
            let transaction = tipping_eoa_base_tx(&attacker, None, nonce, full_balance_tip);
            hashes.push(*transaction.hash());
            let _ = pool.add_transaction(TransactionOrigin::External, transaction).await;
        }

        assert!(is_pending(&pool, honest_hash), "unbacked tips must not evict an honest tx");
        assert!(is_best(&pool, honest_hash));
        assert!(is_pending(&pool, hashes[0]), "the balance backs the first tip");
        for hash in &hashes[1..] {
            assert!(!is_pending(&pool, *hash), "an over-committed tip must not rank");
            assert!(!is_best(&pool, *hash));
        }
    }

    #[tokio::test]
    async fn only_the_backed_prefix_of_coinbase_tips_is_pending() {
        let (pool, client) = build_integration_pool();
        let sender = signer();
        // The balance covers all three transactions' fees but only the first tip.
        let tip = U256::from(2) * tipping_fees();
        client.add_account(
            sender.address(),
            ExtendedAccount::new(0, U256::from(3) * tipping_fees() + tip),
        );

        let mut hashes = Vec::new();
        for nonce in 0..3 {
            let transaction = tipping_eoa_base_tx(&sender, None, nonce, tip);
            hashes.push(*transaction.hash());
            pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        }

        assert!(is_pending(&pool, hashes[0]));
        for hash in &hashes[1..] {
            assert!(pool.get(hash).is_some());
            assert!(!is_pending(&pool, *hash));
        }
    }

    #[tokio::test]
    async fn coinbase_tip_ranks_only_while_the_sender_balance_backs_it() {
        let (pool, client) = build_integration_pool();
        let sender = signer();
        let tip = tipping_fees();
        let backed = tipping_fees() + tip;
        client.add_account(sender.address(), ExtendedAccount::new(0, backed));
        let transaction = tipping_eoa_base_tx(&sender, None, 0, tip);
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        assert!(is_pending(&pool, hash));

        set_balance(&pool, sender.address(), backed - U256::from(1));
        assert!(pool.get(&hash).is_some(), "the fees are still covered");
        assert!(!is_pending(&pool, hash));
        assert!(!is_best(&pool, hash));

        set_balance(&pool, sender.address(), backed);
        assert!(is_pending(&pool, hash));
    }

    /// Isthmus L1 attributes calldata with non-zero L1 data and operator fee
    /// parameters.
    const ISTHMUS_L1_INFO_CALLDATA: [u8; 176] = alloy_primitives::hex!(
        "098999be00000558000c5fc500000000000000030000000067a9f765"
        "0000000000000029000000000000000000000000000000000000000000000000"
        "00000000006a6d090000000000000000000000000000000000000000000000000000000000000001"
        "72fcc8e8886636bdbe96ba0e4baab67ea7e7811633f52b52e8cf7a5123213b6f"
        "000000000000000000000000d3f2c5afb2d76f5579f326b0cd7da5f5a4126c35"
        "00004e2000000000000001f4"
    );

    fn l1_info_deposit() -> BaseTransactionSigned {
        TxDeposit {
            to: TxKind::Create,
            input: Bytes::from_static(&ISTHMUS_L1_INFO_CALLDATA),
            ..Default::default()
        }
        .into()
    }

    /// The L1 data and operator fees a self-paid transaction prepays under
    /// [`ISTHMUS_L1_INFO_CALLDATA`].
    fn l1_and_operator_fees(pool: &IntegrationPool, transaction: &BasePooledTransaction) -> U256 {
        let mut l1_block_info = base_execution_evm::parse_l1_info(&ISTHMUS_L1_INFO_CALLDATA)
            .expect("valid L1 info fixture");
        let spec = BaseSpecId::from_timestamp(
            pool.validator().validator().chain_spec(),
            INTEGRATION_POOL_NOW_SECS,
        );
        l1_block_info.tx_cost(transaction.encoded_2718(), U256::from(transaction.gas_limit()), spec)
    }

    /// A self-paid tip is prepaid after the L1 data and operator fees, so a
    /// balance of exactly gas plus the tip does not back it.
    #[tokio::test]
    async fn self_paid_coinbase_tip_is_backed_only_after_l1_and_operator_fees() {
        let (pool, client) = build_integration_pool_with_l1_fees();
        let [short, funded] = std::array::from_fn(|_| signer());
        let tip = U256::from(10u64).pow(U256::from(18u64));

        let short_tx = tipping_eoa_base_tx(&short, None, 0, tip);
        let short_hash = *short_tx.hash();
        assert!(!l1_and_operator_fees(&pool, &short_tx).is_zero(), "fixture must charge fees");
        client.add_account(short.address(), ExtendedAccount::new(0, tipping_fees() + tip));
        pool.add_transaction(TransactionOrigin::External, short_tx).await.unwrap();
        assert!(pool.get(&short_hash).is_some(), "the balance still covers the fees");
        assert!(!is_pending(&pool, short_hash), "gas plus the tip must not back the tip");
        assert!(!is_best(&pool, short_hash));

        let funded_tx = tipping_eoa_base_tx(&funded, None, 0, tip);
        let funded_hash = *funded_tx.hash();
        let balance = tipping_fees() + l1_and_operator_fees(&pool, &funded_tx) + tip;
        client.add_account(funded.address(), ExtendedAccount::new(0, balance));
        pool.add_transaction(TransactionOrigin::External, funded_tx).await.unwrap();
        assert!(is_pending(&pool, funded_hash));
    }

    #[tokio::test]
    async fn sponsored_coinbase_tip_is_backed_by_the_sender() {
        let (pool, client) = build_integration_pool();
        let [unfunded, funded, payer] = std::array::from_fn(|_| signer());
        fund(&client, payer.address());
        let tip = tipping_fees();
        client.add_account(funded.address(), ExtendedAccount::new(0, tip));

        let unbacked = tipping_eoa_base_tx(&unfunded, Some(&payer), 0, tip);
        let unbacked_hash = *unbacked.hash();
        pool.add_transaction(TransactionOrigin::External, unbacked).await.unwrap();
        assert!(pool.get(&unbacked_hash).is_some());
        assert!(!is_pending(&pool, unbacked_hash), "the payer does not back the sender's tip");

        let backed = tipping_eoa_base_tx(&funded, Some(&payer), 0, tip);
        let backed_hash = *backed.hash();
        pool.add_transaction(TransactionOrigin::External, backed).await.unwrap();
        assert!(is_pending(&pool, backed_hash));

        set_balance(&pool, funded.address(), tip - U256::from(1));
        assert!(!is_pending(&pool, backed_hash));
        assert!(!is_best(&pool, backed_hash));
    }

    /// Adds a backed self-paid tx0 below the honest transaction's rank, then
    /// tx1 declaring `tx1_tip(c0)` where `c0` is tx0's cost, and asserts tx1
    /// neither pends nor outranks the honest transaction.
    async fn assert_tip_cannot_wrap_cumulative_cost(tx1_tip: impl FnOnce(U256) -> U256) {
        let (pool, client) = build_integration_pool();
        let attacker = signer();
        let (honest_hash, _) = setup_tip_race(&pool, &client, &attacker).await;
        let tx0_tip = U256::from(3);
        let tx0 = tipping_eoa_base_tx(&attacker, None, 0, tx0_tip);
        let tx0_hash = *tx0.hash();
        pool.add_transaction(TransactionOrigin::External, tx0).await.unwrap();
        assert!(is_pending(&pool, tx0_hash));

        let tx1 = tipping_eoa_base_tx(&attacker, None, 1, tx1_tip(tipping_fees() + tx0_tip));
        let tx1_hash = *tx1.hash();
        let _ = pool.add_transaction(TransactionOrigin::External, tx1).await;

        assert!(!is_pending(&pool, tx1_hash), "an unbacked tip must not wrap into pending");
        assert!(!is_best(&pool, tx1_hash));
        assert_eq!(best_hashes(&pool).first(), Some(&honest_hash));
    }

    #[tokio::test]
    async fn maximal_coinbase_tip_cannot_wrap_the_cumulative_cost() {
        assert_tip_cannot_wrap_cumulative_cost(|_| U256::MAX).await;
    }

    #[tokio::test]
    async fn exact_wrapping_coinbase_tip_cannot_wrap_the_cumulative_cost() {
        assert_tip_cannot_wrap_cumulative_cost(|c0| U256::ZERO.wrapping_sub(c0) + U256::from(1))
            .await;
    }

    fn best_hashes(pool: &IntegrationPool) -> Vec<TxHash> {
        pool.best_transactions().map(|transaction| *transaction.hash()).collect()
    }

    /// The builder's parking snapshot, committing each transaction as the build
    /// loop commits it so a predicate-passing head releases its lane successors.
    fn builder_best_hashes(pool: &IntegrationPool) -> Vec<TxHash> {
        let mut best = pool.best_transactions_with_attributes_and_parking(
            BestTransactionsAttributes::new(0, None),
            None,
        );
        let mut hashes = Vec::new();
        while let Some(transaction) = best.next() {
            best.mark_committed(&transaction);
            hashes.push(*transaction.hash());
        }
        hashes
    }

    /// Funds `attacker` with ten times the tipping fees, adds an honest
    /// EIP-1559 transaction with priority fee 1, and returns its hash and the
    /// attacker's balance.
    async fn setup_tip_race(
        pool: &IntegrationPool,
        client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
        attacker: &PrivateKeySigner,
    ) -> (TxHash, U256) {
        let honest = signer();
        fund(client, honest.address());
        let balance = U256::from(10) * tipping_fees();
        client.add_account(attacker.address(), ExtendedAccount::new(0, balance));
        let honest_tx = signed_1559_with_fees(&honest, 0, 1_000, 1);
        let honest_hash = *honest_tx.hash();
        pool.add_transaction(TransactionOrigin::External, honest_tx).await.unwrap();
        (honest_hash, balance)
    }

    #[tokio::test]
    async fn sidecar_lane_balance_backs_only_one_full_balance_coinbase_tip() {
        let (pool, client) = build_integration_pool();
        let attacker = signer();
        let (honest_hash, balance) = setup_tip_race(&pool, &client, &attacker).await;
        let full_balance_tip = balance - tipping_fees();

        let backed = tipping_channel_base_tx(&attacker, None, 0, full_balance_tip);
        let backed_hash = *backed.hash();
        pool.add_transaction(TransactionOrigin::External, backed).await.unwrap();
        assert_eq!(best_hashes(&pool)[0], backed_hash, "a backed tip ranks by the tip");

        for nonce in 1..3 {
            let transaction = tipping_channel_base_tx(&attacker, None, nonce, full_balance_tip);
            pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        }
        assert!(is_pending(&pool, backed_hash));
        assert_eq!(best_hashes(&pool)[0], honest_hash, "over-committed tips rank by priority fee");
    }

    #[tokio::test]
    async fn nonce_free_balance_backs_only_one_full_balance_coinbase_tip() {
        let (pool, client) = build_integration_pool();
        let attacker = signer();
        let (honest_hash, balance) = setup_tip_race(&pool, &client, &attacker).await;
        let full_balance_tip = balance - tipping_fees();

        let backed = tipping_nonce_free_base_tx(&attacker, 0, full_balance_tip);
        let backed_hash = *backed.hash();
        pool.add_transaction(TransactionOrigin::External, backed).await.unwrap();
        assert_eq!(best_hashes(&pool)[0], backed_hash, "a backed tip ranks by the tip");

        for offset in 1..3 {
            let transaction = tipping_nonce_free_base_tx(&attacker, offset, full_balance_tip);
            pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        }
        assert!(is_pending(&pool, backed_hash));
        assert_eq!(best_hashes(&pool)[0], honest_hash, "over-committed tips rank by priority fee");
    }

    #[tokio::test]
    async fn sidecar_coinbase_tip_backing_follows_sender_balance_updates() {
        let (pool, client) = build_integration_pool();
        let attacker = signer();
        let (honest_hash, balance) = setup_tip_race(&pool, &client, &attacker).await;
        let tip = balance - tipping_fees();
        let transaction = tipping_channel_base_tx(&attacker, None, 0, tip);
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        assert_eq!(best_hashes(&pool)[0], hash);

        set_balance(&pool, attacker.address(), balance - U256::from(1));
        assert!(pool.get(&hash).is_some(), "the fees are still covered");
        assert_eq!(best_hashes(&pool)[0], honest_hash, "a balance drop un-backs the tip");

        pool.apply_state_diff(&[AccountStateDiff {
            balance: Some(balance),
            ..AccountStateDiff::new(attacker.address())
        }]);
        assert_eq!(best_hashes(&pool)[0], hash, "a canonical balance restore re-backs the tip");
    }

    #[tokio::test]
    async fn sidecar_coinbase_tip_backing_survives_a_failed_balance_read() {
        let (pool, client) = build_integration_pool();
        let sender = signer();
        let (_, balance) = setup_tip_race(&pool, &client, &sender).await;
        let transaction = tipping_channel_base_tx(&sender, None, 0, balance - tipping_fees());
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();

        client.set_snap_state_reads_fail(true);
        pool.update_accounts(vec![account_at(Address::repeat_byte(0x42), 0)]);

        assert_eq!(best_hashes(&pool)[0], hash, "the tip stays backed by the recorded balance");
    }

    /// Validates `transaction`, applies `balance` for its sender as a newer
    /// account update, then inserts the validated transaction.
    async fn insert_after_balance_drop(
        pool: &IntegrationPool,
        transaction: BasePooledTransaction,
        balance: U256,
    ) {
        let sender = transaction.sender();
        let snapshot = pool.validation_snapshot(PoolStore::Sidecar).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;
        set_balance(pool, sender, balance);
        pool.add_validated_lane_transaction(
            PoolStore::Sidecar,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn balance_drop_during_validation_of_a_first_sidecar_tip_is_not_overwritten() {
        let (pool, client) = build_integration_pool();
        let attacker = signer();
        let (honest_hash, balance) = setup_tip_race(&pool, &client, &attacker).await;
        let tip = balance - tipping_fees();

        let transaction = tipping_channel_base_tx(&attacker, None, 0, tip);
        let hash = *transaction.hash();
        insert_after_balance_drop(&pool, transaction, balance - U256::from(1)).await;
        assert!(is_pending(&pool, hash));
        assert_eq!(best_hashes(&pool)[0], honest_hash, "the stale balance must not back the tip");
    }

    #[tokio::test]
    async fn balance_drop_during_validation_of_a_further_sidecar_tip_is_not_overwritten() {
        let (pool, client) = build_integration_pool();
        let attacker = signer();
        let (honest_hash, balance) = setup_tip_race(&pool, &client, &attacker).await;
        let untipped = tipping_nonce_free_base_tx(&attacker, 0, U256::ZERO);
        pool.add_transaction(TransactionOrigin::External, untipped).await.unwrap();
        let tip = balance - U256::from(2) * tipping_fees();

        let transaction = tipping_channel_base_tx(&attacker, None, 0, tip);
        let hash = *transaction.hash();
        insert_after_balance_drop(&pool, transaction, balance - U256::from(1)).await;
        assert!(is_pending(&pool, hash));
        assert_eq!(best_hashes(&pool)[0], honest_hash, "the stale balance must not back the tip");

        set_balance(&pool, attacker.address(), balance);
        assert_eq!(best_hashes(&pool)[0], hash, "a current balance backs the tip again");
    }

    #[tokio::test]
    async fn replacing_an_oversized_sidecar_tip_keeps_it_unbacked() {
        let (pool, client) = build_integration_pool();
        let attacker = signer();
        let (honest_hash, _) = setup_tip_race(&pool, &client, &attacker).await;
        let original = tipping_channel_base_tx(&attacker, None, 0, U256::MAX);
        pool.add_transaction(TransactionOrigin::External, original).await.unwrap();

        let bumped_fees = (0, TIPPING_MAX_FEE_PER_GAS * 2);
        let replacement = tipping_base_tx_with_fees(
            &attacker,
            None,
            TIPPING_NONCE_KEY,
            0,
            0,
            U256::MAX,
            bumped_fees,
        );
        let replacement_hash = *replacement.hash();
        let outcome = pool.add_transaction(TransactionOrigin::External, replacement).await.unwrap();
        assert_eq!(outcome.hash, replacement_hash);
        assert!(is_pending(&pool, replacement_hash));
        assert_eq!(best_hashes(&pool)[0], honest_hash, "an impossible tip must not rank");
    }

    #[tokio::test]
    async fn removing_one_of_two_oversized_sidecar_tips_keeps_the_other_unbacked() {
        let (pool, client) = build_integration_pool();
        let attacker = signer();
        let (honest_hash, _) = setup_tip_race(&pool, &client, &attacker).await;
        let [kept, removed] =
            [0, 1].map(|offset| tipping_nonce_free_base_tx(&attacker, offset, U256::MAX));
        let removed_hash = *removed.hash();
        pool.add_transaction(TransactionOrigin::External, kept).await.unwrap();
        pool.add_transaction(TransactionOrigin::External, removed).await.unwrap();

        assert_eq!(pool.remove_transactions(vec![removed_hash]).len(), 1);
        assert_eq!(best_hashes(&pool)[0], honest_hash, "an impossible tip must not rank");
    }

    #[tokio::test]
    async fn sponsored_tip_validated_before_its_sender_is_drained_is_unbacked() {
        let (pool, client) = build_integration_pool();
        let [sender, payer] = std::array::from_fn(|_| signer());
        let (honest_hash, _) = setup_tip_race(&pool, &client, &signer()).await;
        fund(&client, payer.address());
        let tip = tipping_fees();
        client.add_account(sender.address(), ExtendedAccount::new(0, U256::from(2) * tip));
        let first = tipping_channel_base_tx(&sender, Some(&payer), 0, tip);
        pool.add_transaction(TransactionOrigin::External, first).await.unwrap();

        let second = tipping_channel_base_tx(&sender, Some(&payer), 1, tip);
        insert_after_balance_drop(&pool, second, U256::ZERO).await;
        let best = best_hashes(&pool);
        assert_eq!(best[0], honest_hash, "neither of the drained sender's tips may rank");
        assert_eq!(best.len(), 3);
    }

    #[tokio::test]
    async fn sponsored_sidecar_coinbase_tip_from_an_unfunded_sender_is_unbacked() {
        let (pool, client) = build_integration_pool();
        let [unfunded, payer] = std::array::from_fn(|_| signer());
        let (honest_hash, _) = setup_tip_race(&pool, &client, &signer()).await;
        fund(&client, payer.address());

        let transaction = tipping_channel_base_tx(&unfunded, Some(&payer), 0, tipping_fees());
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        assert!(is_pending(&pool, hash), "the payer still funds the transaction");
        assert_eq!(best_hashes(&pool)[0], honest_hash, "the payer does not back the sender's tip");
    }

    #[test]
    fn sidecar_balance_updates_are_payer_keyed_without_a_pool_scan() {
        let (pool, _) = build_integration_pool();
        let signer = signer();
        let payer = Address::repeat_byte(0xA5);
        let transaction = self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, 1_000);
        transaction.set_watch_set(WatchSet::new().watch(InvalidationKey::Balance(payer)));
        transaction.set_limit_class(LimitClass {
            sender: signer.address(),
            payer,
            classification_generation: 0,
            payer_allowlisted: false,
            payer_balance: U256::from(1_000),
            max_cost: U256::from(1_000),
        });
        let hash = *transaction.hash();
        let admission = IntegrationPool::admission_for(&transaction).unwrap();
        pool.sidecar.pool.write().insert_validated(valid_pool_transaction(transaction), 0).unwrap();
        pool.guard.write().try_admit(admission).unwrap();

        pool.update_accounts(vec![ChangedAccount {
            address: signer.address(),
            nonce: 0,
            balance: U256::ZERO,
        }]);
        assert!(
            pool.get(&hash).is_some(),
            "a sponsored sidecar transaction must not be scanned against sender balance"
        );

        pool.update_accounts(vec![ChangedAccount {
            address: payer,
            nonce: 0,
            balance: U256::from(999),
        }]);
        assert!(pool.get(&hash).is_none());
        assert!(!pool.guard.read().contains(&hash));
    }

    #[test]
    fn register_block_expiry_drops_the_replaced_entry() {
        let (pool, _) = build_integration_pool();
        let replaced = TxHash::repeat_byte(0x11);
        let new_hash = TxHash::repeat_byte(0x22);

        // Seed the index with the soon-to-be-replaced transaction.
        pool.register_block_expiry(replaced, Some(100), None);
        assert_eq!(pool.block_expiry.read().len(), 1);

        // A fee-bump replacement must evict the stale entry rather than
        // accumulate it, so the index does not grow per replacement.
        pool.register_block_expiry(new_hash, Some(200), Some(replaced));
        assert_eq!(pool.block_expiry.read().len(), 1);

        // Only the new hash remains, tracked at its own bound.
        let mut index = pool.block_expiry.write();
        assert!(index.drain_expired(150).is_empty());
        assert_eq!(index.drain_expired(200), vec![new_hash]);
    }

    #[test]
    fn register_block_expiry_drops_a_replaced_entry_without_a_new_bound() {
        let (pool, _) = build_integration_pool();
        let replaced = TxHash::repeat_byte(0x33);
        let new_hash = TxHash::repeat_byte(0x44);

        pool.register_block_expiry(replaced, Some(100), None);
        assert_eq!(pool.block_expiry.read().len(), 1);

        // An unbounded replacement still clears the replaced hash's stale entry.
        pool.register_block_expiry(new_hash, None, Some(replaced));
        assert!(pool.block_expiry.read().is_empty());
    }

    #[tokio::test]
    async fn flashblock_predicates_reject_at_admission_and_block_deadlines_expire_on_commit() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let flashblock = self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, 1_000)
            .with_validity_predicates(vec![
                ValidityPredicate::BlockNumber {
                    op: ValidityOperator::LessThanOrEqual,
                    value: U256::from(100),
                },
                ValidityPredicate::FlashblockIndex {
                    op: ValidityOperator::LessThanOrEqual,
                    value: U256::from(1),
                },
            ]);
        let flashblock_hash = *flashblock.hash();
        let error = pool
            .add_transaction(TransactionOrigin::Local, flashblock)
            .await
            .expect_err("flashblock-index predicate is expired at admission");
        assert!(matches!(error.kind, PoolErrorKind::InvalidTransaction(_)), "{error:?}");
        assert!(!pool.guard.read().contains(&flashblock_hash));

        let sidecar = self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, 1_000)
            .with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(100),
            }]);
        let sidecar_hash = *sidecar.hash();
        pool.add_transaction(TransactionOrigin::Local, sidecar).await.unwrap();
        let block_only = signed_1559(&signer, 0).with_validity_predicates(vec![
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(100),
            },
        ]);
        let block_only_hash = *block_only.hash();
        pool.add_transaction(TransactionOrigin::Local, block_only).await.unwrap();

        // The plain block deadline stays live until its block commits.
        pool.expire_by_block(0);
        assert!(pool.get(&sidecar_hash).is_some());
        assert!(pool.get(&block_only_hash).is_some());

        pool.expire_by_block(100);
        assert!(pool.get(&sidecar_hash).is_none());
        assert!(!pool.guard.read().contains(&sidecar_hash));
        assert!(pool.get(&block_only_hash).is_none());

        // The freed channel slot admits the continuation.
        let continuation = signed_channel_tx(&signer, U256::from(1), 0, 1_000);
        let continuation_hash = *continuation.hash();
        pool.add_transaction(TransactionOrigin::Local, continuation).await.unwrap();
        assert!(pool.get(&continuation_hash).is_some());
    }

    #[tokio::test]
    async fn sidecar_validity_transaction_registers_block_expiry() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());

        // A finite 2D-nonce-channel Base transaction sidecar carrying a block-number
        // upper-bound predicate. Such a transaction has no time-based expiry, so
        // block-expiry registration is the only thing that prevents it from
        // lingering in the pool forever once it can no longer be included.
        let transaction = self_paid_eoa_base_tx(&signer, U256::from(1), 0, 0, 1_000)
            .with_validity_predicates(vec![crate::ValidityPredicate::BlockNumber {
                op: crate::ValidityOperator::LessThanOrEqual,
                value: U256::from(100),
            }]);
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::Local, transaction).await.unwrap();

        // The sidecar admission path must record the tx's last valid block.
        assert_eq!(pool.block_expiry.read().len(), 1);
        assert!(pool.get(&hash).is_some());

        // Exercise canonical maintenance at the inclusive last-valid-block boundary.
        for (committed_block, remains_live) in [(99, true), (100, false)] {
            let block = SealedBlock::seal_slow(BaseBlock {
                header: alloy_consensus::Header { number: committed_block, ..Default::default() },
                body: Default::default(),
            });
            pool.on_canonical_state_change(CanonicalStateUpdate {
                new_tip: &block,
                pending_block_base_fee: 0,
                pending_block_blob_fee: None,
                changed_accounts: Vec::new(),
                mined_transactions: Vec::new(),
                update_kind: PoolUpdateKind::Commit,
            });
            assert_eq!(pool.get(&hash).is_some(), remains_live);
            assert_eq!(pool.guard.read().contains(&hash), remains_live);
        }
    }

    fn sidecar_channel_tx(channel: u64) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        Arc::new(valid_pool_transaction(signed_channel_tx(
            &signer(),
            U256::from(channel),
            0,
            1_000,
        )))
    }

    /// A consumer of the merged pending listener that stops draining for longer than the channels
    /// can buffer must still be woken by sidecar transactions once it catches up. The merged
    /// receiver stays open on the protocol side, so a dropped sidecar listener would go unnoticed.
    #[tokio::test]
    async fn merged_pending_listener_keeps_sidecar_wakeups_after_consumer_stalls() {
        let mut listeners = SidecarListeners::<BasePooledTransaction>::default();
        let (_protocol_tx, protocol_rx) = mpsc::channel::<TxHash>(16);
        let sidecar_rx = listeners.subscribe_pending(TransactionListenerKind::All);
        let mut merged = merge_receivers(protocol_rx, sidecar_rx);

        // The forwarder fills the merged channel, blocks on it, and then the sidecar channel fills.
        let stalled = sidecar_channel_tx(1);
        for _ in 0..3 * SIDE_CAR_EVENT_CHANNEL_SIZE {
            listeners.broadcast_pending(&stalled);
            tokio::task::yield_now().await;
        }
        while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(20), merged.recv()).await
        {
        }

        let next = sidecar_channel_tx(2);
        listeners.broadcast_pending(&next);
        let woken = tokio::time::timeout(Duration::from_secs(1), merged.recv()).await;
        assert_eq!(woken.ok().flatten(), Some(*next.hash()));
    }

    #[tokio::test]
    async fn new_and_all_event_listeners_survive_full_channels() {
        let mut listeners = SidecarListeners::<BasePooledTransaction>::default();
        let mut new_events = listeners.subscribe_new_transactions(TransactionListenerKind::All);
        let mut all_events = listeners.subscribe_all();

        let stalled = sidecar_channel_tx(1);
        for _ in 0..=SIDE_CAR_EVENT_CHANNEL_SIZE {
            listeners.broadcast_pending_transaction(&stalled);
        }
        for _ in 0..SIDE_CAR_EVENT_CHANNEL_SIZE {
            new_events.recv().await.unwrap();
            all_events.next().await.unwrap();
        }

        let next = sidecar_channel_tx(2);
        listeners.broadcast_pending_transaction(&next);
        assert_eq!(
            new_events.recv().await.map(|event| *event.transaction.hash()),
            Some(*next.hash())
        );
        assert!(
            matches!(all_events.next().await, Some(FullTransactionEvent::Pending(hash)) if hash == *next.hash())
        );
    }

    #[tokio::test]
    async fn listeners_with_dropped_receivers_are_removed() {
        let mut listeners = SidecarListeners::<BasePooledTransaction>::default();
        drop(listeners.subscribe_pending(TransactionListenerKind::All));
        drop(listeners.subscribe_pending(TransactionListenerKind::PropagateOnly));
        drop(listeners.subscribe_new_transactions(TransactionListenerKind::All));
        drop(listeners.subscribe_new_transactions(TransactionListenerKind::PropagateOnly));
        drop(listeners.subscribe_all());

        listeners.broadcast_pending_transaction(&sidecar_channel_tx(1));

        assert!(listeners.pending_all.is_empty());
        assert!(listeners.pending_propagate.is_empty());
        assert!(listeners.new_all.is_empty());
        assert!(listeners.new_propagate.is_empty());
        assert!(listeners.all_events.is_empty());
    }
    // ----- Validity pool isolation -----

    /// A block bound none of these tests reach, so the transaction rests until
    /// something else removes it.
    const VALIDITY_EXPIRY_BLOCK: u64 = 1_000;

    fn expiry_predicates() -> Vec<ValidityPredicate> {
        vec![ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(VALIDITY_EXPIRY_BLOCK),
        }]
    }

    /// Expiry plus `extra` satisfiable storage predicates, so a transaction's
    /// validity predicate count can differ from another's.
    fn expiry_predicates_with_extra(extra: u64) -> Vec<ValidityPredicate> {
        let mut predicates = expiry_predicates();
        for slot in 0..extra {
            predicates.push(ValidityPredicate::Storage {
                address: Address::repeat_byte(0xab),
                slot: U256::from(slot),
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            });
        }
        predicates
    }

    /// Tips its whole fee cap, so a full store evicts the lowest fee cap first.
    fn validity_1559(
        signer: &PrivateKeySigner,
        nonce: u64,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        validity_1559_with_fees(signer, nonce, max_fee_per_gas, max_fee_per_gas)
    }

    fn validity_1559_with_fees(
        signer: &PrivateKeySigner,
        nonce: u64,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        signed_1559_with_fees(signer, nonce, max_fee_per_gas, max_priority_fee_per_gas)
            .with_validity_predicates(expiry_predicates())
    }

    fn validity_base_tx(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce_sequence: u64,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        self_paid_eoa_base_tx(signer, nonce_key, nonce_sequence, 0, max_fee_per_gas)
            .with_validity_predicates(expiry_predicates())
    }

    fn funded_signer(
        client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
    ) -> PrivateKeySigner {
        let signer = signer();
        fund(client, signer.address());
        signer
    }

    fn in_protocol_pool(pool: &IntegrationPool, hash: TxHash) -> bool {
        pool.protocol_pool.get(&hash).is_some()
    }

    fn in_sidecar_pool(pool: &IntegrationPool, hash: TxHash) -> bool {
        pool.sidecar.pool.read().contains(&hash)
    }

    fn in_validity_pool(pool: &IntegrationPool, hash: TxHash) -> bool {
        pool.validity.pool.read().contains(&hash)
    }

    fn is_queued(pool: &IntegrationPool, hash: TxHash) -> bool {
        pool.queued_transactions().iter().any(|transaction| *transaction.hash() == hash)
    }

    /// Asserts `hash` is held by exactly `store` and nothing else.
    fn assert_store(pool: &IntegrationPool, hash: TxHash, store: PoolStore) {
        assert_eq!(in_protocol_pool(pool, hash), store == PoolStore::Protocol, "protocol {hash}");
        assert_eq!(in_sidecar_pool(pool, hash), store == PoolStore::Sidecar, "sidecar {hash}");
        assert_eq!(in_validity_pool(pool, hash), store == PoolStore::Validity, "validity {hash}");
        assert!(pool.get(&hash).is_some(), "lookup {hash}");
    }

    fn assert_gone(pool: &IntegrationPool, hash: TxHash) {
        assert!(pool.get(&hash).is_none(), "{hash} is still pooled");
        assert!(!in_protocol_pool(pool, hash) && !in_sidecar_pool(pool, hash));
        assert!(!in_validity_pool(pool, hash));
        assert!(!pool.guard.read().contains(&hash));
    }

    async fn add(pool: &IntegrationPool, transaction: BasePooledTransaction) -> TxHash {
        let hash = *transaction.hash();
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        hash
    }

    async fn add_err(pool: &IntegrationPool, transaction: BasePooledTransaction) -> PoolErrorKind {
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap_err().kind
    }

    fn commit_block(
        pool: &IntegrationPool,
        number: u64,
        changed_accounts: Vec<ChangedAccount>,
        mined_transactions: Vec<TxHash>,
    ) {
        canonical_update(
            pool,
            number,
            changed_accounts,
            mined_transactions,
            PoolUpdateKind::Commit,
        );
    }

    /// Makes block `number` canonical and returns its hash.
    fn canonical_update(
        pool: &IntegrationPool,
        number: u64,
        changed_accounts: Vec<ChangedAccount>,
        mined_transactions: Vec<TxHash>,
        update_kind: PoolUpdateKind,
    ) -> B256 {
        let block = canonical_block(pool, number);
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 0,
            pending_block_blob_fee: None,
            changed_accounts,
            mined_transactions,
            update_kind,
        });
        block.hash()
    }

    /// The block [`canonical_update`] makes canonical at `number`.
    fn canonical_block(pool: &IntegrationPool, number: u64) -> SealedBlock<BaseBlock> {
        SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + number * 2,
                ..Default::default()
            },
            body: Default::default(),
        })
    }

    fn account_at(address: Address, nonce: u64) -> ChangedAccount {
        ChangedAccount { address, nonce, balance: U256::from(1_000_000_000_000_000_000u64) }
    }

    /// A held validity head buffers only its direct standard successor: the merge drops the rest
    /// of the queued run instead of handing every member to the parking iterator. The sender's
    /// other nonce channels are separate lanes and are still yielded.
    #[tokio::test]
    async fn held_validity_head_drops_its_queued_run_beyond_the_successor() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let other = funded_signer(&client);
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 1_000, 900)).await;
        let standard2 = add(&pool, signed_1559_with_fees(&signer, 2, 1_000, 950)).await;
        let unrelated = add(&pool, signed_1559_with_fees(&other, 0, 1_000, 500)).await;
        let channel = add(&pool, self_paid_eoa_base_tx(&signer, U256::from(7), 0, 0, 700)).await;
        assert!(is_queued(&pool, standard1) && is_queued(&pool, standard2));

        let attributes = BestTransactionsAttributes::new(0, None);
        let mut best = pool.best_transactions_with_attributes_and_parking(attributes, None);
        let head = best.next().unwrap();
        assert_eq!(*head.hash(), validity0);
        best.park(&head);
        let commit_all = |best: &mut Box<dyn ParkableBestTransactions<BasePooledTransaction>>| {
            let mut yielded = Vec::new();
            while let Some(transaction) = best.next() {
                best.mark_committed(&transaction);
                yielded.push(*transaction.hash());
            }
            yielded
        };
        assert_eq!(commit_all(&mut best), vec![channel, unrelated]);

        assert!(best.promote(validity0));
        assert_eq!(commit_all(&mut best), vec![validity0, standard1], "the rest of the run waits");
        drop(best);

        // The trimming is local to that build: once the block lands, the next build yields the
        // rest of the run.
        commit_block(&pool, 1, vec![account_at(signer.address(), 2)], vec![validity0, standard1]);
        let mut best = pool.best_transactions_with_attributes(attributes);
        assert_eq!(best.next().map(|transaction| *transaction.hash()), Some(standard2));
    }

    #[tokio::test]
    async fn every_validity_transaction_kind_lands_in_the_validity_pool() {
        let (pool, client) = build_integration_pool();
        let signers: Vec<_> = (0..7).map(|_| funded_signer(&client)).collect();
        let nonce_free_expiry = INTEGRATION_POOL_NOW_MS + 5_000;

        let eip1559 = add(&pool, validity_1559(&signers[0], 0, 1_000)).await;
        let key0 = add(&pool, validity_base_tx(&signers[1], U256::ZERO, 0, 1_000)).await;
        let channel = add(&pool, validity_base_tx(&signers[2], U256::from(7), 0, 1_000)).await;
        let nonce_free = add(
            &pool,
            signed_nonce_free_tx(&signers[3], nonce_free_expiry, 1_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        let plain_1559 = add(&pool, signed_1559(&signers[4], 0)).await;
        let plain_channel =
            add(&pool, self_paid_eoa_base_tx(&signers[5], U256::from(7), 0, 0, 1_000)).await;
        let plain_nonce_free =
            add(&pool, signed_nonce_free_tx(&signers[6], nonce_free_expiry, 1_000)).await;

        for hash in [eip1559, key0, channel, nonce_free] {
            assert_store(&pool, hash, PoolStore::Validity);
            assert!(is_pending(&pool, hash), "{hash} should be pending");
        }
        assert_store(&pool, plain_1559, PoolStore::Protocol);
        assert_store(&pool, plain_channel, PoolStore::Sidecar);
        assert_store(&pool, plain_nonce_free, PoolStore::Sidecar);

        let expected_bytes: usize = [eip1559, key0, channel, nonce_free]
            .iter()
            .map(|hash| pool.get(hash).unwrap().transaction.size())
            .sum();
        assert_eq!(pool.validity_pool_occupancy(), (4, expected_bytes));
        let size = pool.pool_size();
        assert_eq!((size.pending, size.queued, size.total), (7, 0, 7));
        assert_eq!(pool.all_transactions().pending.len(), 7);
        assert_eq!(best_hashes(&pool).len(), 7);
    }

    #[tokio::test]
    async fn validity_transaction_extends_the_pending_standard_run() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 2_000, 0)).await;
        let validity2 = add(&pool, validity_1559(&signer, 2, 1_000)).await;
        let validity3 = add(&pool, validity_1559(&signer, 3, 1_000)).await;

        assert_store(&pool, validity2, PoolStore::Validity);
        assert!(is_pending(&pool, validity2) && is_pending(&pool, validity3));
        assert_eq!(
            pool.validity.pool.read().lane_cursor(&(signer.address(), U256::ZERO)),
            Some(LaneCursor {
                state_nonce: 0,
                next_nonce: 2,
                run_bid: Bid::of_run(
                    [standard0, standard1]
                        .map(|hash| pool.protocol_pool.get(&hash).unwrap())
                        .iter()
                ),
            }),
            "the lane carries the bid of the standard run in front of it"
        );
        assert_eq!(best_hashes(&pool), vec![standard0, standard1, validity2, validity3]);
        assert_eq!(
            pool.get_highest_consecutive_transaction_by_sender(signer.address(), 0)
                .map(|transaction| *transaction.hash()),
            Some(validity3)
        );
        assert_eq!(
            pool.get_highest_transaction_by_sender(signer.address()).map(|tx| *tx.hash()),
            Some(validity3)
        );
        assert_eq!(
            pool.get_transaction_by_sender_and_nonce(signer.address(), 2).map(|tx| *tx.hash()),
            Some(validity2)
        );
        assert_eq!(
            pool.get_pending_transaction_by_sender_and_nonce(signer.address(), 3)
                .map(|tx| *tx.hash()),
            Some(validity3)
        );
        assert_eq!(pool.get_transactions_by_sender(signer.address()).len(), 4);
        assert_eq!(pool.get_pending_transactions_by_sender(signer.address()).len(), 4);
    }

    #[tokio::test]
    async fn validity_transaction_behind_a_gap_waits_for_the_standard_run() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity2 = validity_1559(&signer, 2, 1_000);
        let validity2_hash = *validity2.hash();
        let mut events = pool
            .add_transaction_and_subscribe(TransactionOrigin::External, validity2)
            .await
            .unwrap();
        assert!(matches!(events.next().await, Some(TransactionEvent::Queued)));
        assert!(is_queued(&pool, validity2_hash) && !is_pending(&pool, validity2_hash));
        assert!(best_hashes(&pool).is_empty());
        assert!(pool.get_highest_consecutive_transaction_by_sender(signer.address(), 0).is_none());

        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        assert!(is_queued(&pool, validity2_hash), "nonce 1 is still missing");
        assert_eq!(best_hashes(&pool), vec![standard0]);

        let standard1 = add(&pool, signed_1559(&signer, 1)).await;
        assert!(matches!(events.next().await, Some(TransactionEvent::Pending)));
        assert!(is_pending(&pool, validity2_hash));
        assert_eq!(best_hashes(&pool), vec![standard0, standard1, validity2_hash]);
        assert_eq!(
            pool.get_highest_consecutive_transaction_by_sender(signer.address(), 0)
                .map(|tx| *tx.hash()),
            Some(validity2_hash)
        );
    }

    #[tokio::test]
    async fn validity_lane_fills_its_own_gap() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        assert!(is_queued(&pool, validity1));
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        assert!(is_pending(&pool, validity0) && is_pending(&pool, validity1));
        assert_eq!(best_hashes(&pool), vec![validity0, validity1]);
        let size = pool.pool_size();
        assert_eq!((size.pending, size.queued), (2, 0));
    }

    #[tokio::test]
    async fn standard_transaction_behind_a_pending_validity_transaction_stays_queued() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let standard1 = add(&pool, signed_1559(&signer, 1)).await;

        assert_store(&pool, standard1, PoolStore::Protocol);
        assert!(is_queued(&pool, standard1), "the protocol pool sees a nonce gap");
        let size = pool.pool_size();
        assert_eq!((size.pending, size.queued), (1, 1));
        // The plain snapshot leaves the queued run out; the builder's parking
        // snapshot bridges it behind the validity head once that head commits.
        assert_eq!(best_hashes(&pool), vec![validity0]);
        assert_eq!(builder_best_hashes(&pool), vec![validity0, standard1]);

        // Dropping the validity transaction leaves the standard one gapped.
        pool.remove_transactions(vec![validity0]);
        assert_gone(&pool, validity0);
        assert!(is_queued(&pool, standard1));

        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        assert_eq!(best_hashes(&pool), vec![standard0, standard1]);
    }

    #[tokio::test]
    async fn mining_the_standard_prefix_keeps_the_validity_successor_pending() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        let validity2 = add(&pool, validity_1559(&signer, 2, 1_000)).await;
        assert!(is_pending(&pool, validity1));

        commit_block(&pool, 1, vec![account_at(signer.address(), 1)], vec![standard0]);
        assert_gone(&pool, standard0);
        assert!(is_pending(&pool, validity1) && is_pending(&pool, validity2));
        assert_eq!(
            pool.validity.pool.read().lane_cursor(&(signer.address(), U256::ZERO)),
            Some(LaneCursor::at(1))
        );
        assert_eq!(best_hashes(&pool), vec![validity1, validity2]);

        // Mining a validity transaction prunes it and advances its own lane.
        commit_block(&pool, 2, vec![account_at(signer.address(), 2)], vec![validity1]);
        assert_gone(&pool, validity1);
        assert!(is_pending(&pool, validity2));
        assert_eq!(pool.validity_pool_occupancy().0, 1);

        // A canonical nonce past the lane drops what it left behind.
        commit_block(&pool, 3, vec![account_at(signer.address(), 3)], Vec::new());
        assert_gone(&pool, validity2);
        assert_eq!(pool.validity_pool_occupancy(), (0, 0));
    }

    #[tokio::test]
    async fn dropping_the_standard_prefix_queues_the_validity_successor() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        let validity1 = validity_1559(&signer, 1, 1_000);
        let validity1_hash = *validity1.hash();
        let mut events = pool
            .add_transaction_and_subscribe(TransactionOrigin::External, validity1)
            .await
            .unwrap();
        assert!(matches!(events.next().await, Some(TransactionEvent::Pending)));

        pool.remove_transactions(vec![standard0]);
        assert!(matches!(events.next().await, Some(TransactionEvent::Queued)));
        assert!(is_queued(&pool, validity1_hash) && !is_pending(&pool, validity1_hash));
        assert!(best_hashes(&pool).is_empty());

        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        assert!(matches!(events.next().await, Some(TransactionEvent::Pending)));
        assert_eq!(best_hashes(&pool), vec![standard0, validity1_hash]);
    }

    /// The payload builder prunes a transaction whose nonce is already used. Unlike an exact
    /// removal, pruning leaves the sender's later transactions pending.
    #[tokio::test]
    async fn pruning_a_used_nonce_keeps_later_transactions_pending() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let stale = add(&pool, signed_1559(&signer, 0)).await;
        let next = add(&pool, signed_1559(&signer, 1)).await;
        let validity = add(&pool, validity_1559(&signer, 2, 1_000)).await;

        pool.prune_transactions(vec![stale]);
        assert_gone(&pool, stale);
        assert!(is_pending(&pool, next) && is_pending(&pool, validity));
        assert_eq!(best_hashes(&pool), vec![next, validity]);
    }

    #[tokio::test]
    async fn removing_standard_descendants_queues_but_keeps_validity_successors() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        let standard2 = add(&pool, signed_1559(&signer, 2)).await;
        assert!(is_queued(&pool, standard2), "reth sees a gap at nonce 1");
        assert_eq!(best_hashes(&pool), vec![standard0, validity1]);
        assert_eq!(builder_best_hashes(&pool), vec![standard0, validity1, standard2]);

        let removed: Vec<_> = pool
            .remove_transactions_and_descendants(vec![standard0])
            .iter()
            .map(|tx| *tx.hash())
            .collect();
        assert_eq!(removed, vec![standard0, standard2]);
        assert_store(&pool, validity1, PoolStore::Validity);
        assert!(is_queued(&pool, validity1));

        // Removing a validity transaction with descendants cascades within its lane.
        let validity2 = add(&pool, validity_1559(&signer, 2, 1_000)).await;
        let removed: Vec<_> = pool
            .remove_transactions_and_descendants(vec![validity1])
            .iter()
            .map(|tx| *tx.hash())
            .collect();
        assert_eq!(removed, vec![validity1, validity2]);
        assert_eq!(pool.validity_pool_occupancy(), (0, 0));
    }

    #[tokio::test]
    async fn balance_drop_that_parks_the_standard_run_queues_validity_successors() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 500)).await;
        assert_eq!(best_hashes(&pool), vec![standard0, validity1]);

        let validity_cost = *pool.get(&validity1).unwrap().transaction.cost();
        set_balance(&pool, signer.address(), validity_cost);
        assert!(is_queued(&pool, standard0), "reth parks the insolvent standard transaction");
        assert!(is_queued(&pool, validity1), "the validity successor follows it");
        assert!(best_hashes(&pool).is_empty());

        set_balance(&pool, signer.address(), U256::from(1_000_000_000_000_000_000u64));
        assert_eq!(best_hashes(&pool), vec![standard0, validity1]);
    }

    /// Adds a standard transaction that reth parks below a pending base fee of
    /// 3,000 and a validity successor behind it, returning both hashes.
    async fn parked_standard_run_with_validity_successor(
        pool: &IntegrationPool,
        signer: &PrivateKeySigner,
    ) -> (TxHash, TxHash) {
        pool.set_block_info(BlockInfo { pending_basefee: 3_000, ..pool.block_info() });
        let standard0 = add(pool, signed_1559_with_fees(signer, 0, 2_000, 2_000)).await;
        let validity1 = add(pool, validity_1559(signer, 1, 10_000)).await;
        assert!(
            is_queued(pool, standard0),
            "reth parks the standard transaction below the base fee"
        );
        assert!(is_queued(pool, validity1), "the validity successor follows it");
        (standard0, validity1)
    }

    #[tokio::test]
    async fn base_fee_drop_in_a_canonical_update_promotes_validity_successors() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let (standard0, validity1) =
            parked_standard_run_with_validity_successor(&pool, &signer).await;

        // The update's pending base fee of zero promotes the standard transaction
        // without changing the account.
        canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
        assert!(is_pending(&pool, standard0));
        assert!(is_pending(&pool, validity1), "the validity successor follows it");
        assert_eq!(best_hashes(&pool), vec![standard0, validity1]);
    }

    #[tokio::test]
    async fn base_fee_drop_in_block_info_promotes_validity_successors() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let (standard0, validity1) =
            parked_standard_run_with_validity_successor(&pool, &signer).await;

        pool.set_block_info(BlockInfo { pending_basefee: 100, ..pool.block_info() });
        assert!(is_pending(&pool, standard0));
        assert!(is_pending(&pool, validity1), "the validity successor follows it");
        assert_eq!(best_hashes(&pool), vec![standard0, validity1]);
    }

    #[tokio::test]
    async fn base_fee_drop_keeps_unaffected_validity_lanes_unchanged() {
        let (pool, client) = build_integration_pool();
        let parked = funded_signer(&client);
        let (standard0, promoted_validity) =
            parked_standard_run_with_validity_successor(&pool, &parked).await;
        let gapped = funded_signer(&client);
        let gapped_validity = add(&pool, validity_1559(&gapped, 1, 10_000)).await;
        assert!(is_queued(&pool, gapped_validity));

        pool.set_block_info(BlockInfo { pending_basefee: 100, ..pool.block_info() });
        assert!(is_pending(&pool, standard0));
        assert!(is_pending(&pool, promoted_validity));
        assert!(is_queued(&pool, gapped_validity));
    }

    #[tokio::test]
    async fn base_fee_update_rechecks_only_affected_lanes() {
        let (pool, client) = build_integration_pool();
        let parked = funded_signer(&client);
        let (standard0, promoted_validity) =
            parked_standard_run_with_validity_successor(&pool, &parked).await;
        let mut gapped = Vec::new();
        for _ in 0..8 {
            let signer = funded_signer(&client);
            gapped.push(add(&pool, validity_1559(&signer, 1, 10_000)).await);
        }
        for hash in &gapped {
            assert!(is_queued(&pool, *hash));
        }
        let mut channels = Vec::new();
        for i in 0..8 {
            let signer = funded_signer(&client);
            let channel = U256::from(i + 1);
            add(&pool, self_paid_eoa_base_tx(&signer, channel, 0, 0, 10_000)).await;
            channels.push(add(&pool, validity_base_tx(&signer, channel, 1, 10_000)).await);
        }
        for hash in &channels {
            assert!(is_pending(&pool, *hash));
        }

        pool.reset_fee_update_lanes_visited();
        pool.set_block_info(BlockInfo { pending_basefee: 100, ..pool.block_info() });
        assert!(is_pending(&pool, standard0));
        assert!(is_pending(&pool, promoted_validity));
        for hash in &gapped {
            assert!(is_queued(&pool, *hash));
        }
        for hash in &channels {
            assert!(is_pending(&pool, *hash));
        }
        assert_eq!(pool.fee_update_lanes_visited(), 1);
    }

    #[tokio::test]
    async fn base_fee_change_syncs_lane_evictions_once() {
        let (pool, client) = build_integration_pool();
        let sidecar_signer = funded_signer(&client);
        add(&pool, self_paid_eoa_base_tx(&sidecar_signer, U256::from(3), 0, 0, 10_000)).await;
        let validity_signer = funded_signer(&client);
        add(&pool, validity_1559(&validity_signer, 0, 10_000)).await;

        pool.reset_base_fee_candidate_visits();
        pool.set_block_info(BlockInfo { pending_basefee: 2_000, ..pool.block_info() });
        assert_eq!(pool.base_fee_candidate_visits(), 2);
    }

    #[tokio::test]
    async fn base_fee_update_keeps_validity_lane_consistent_with_multi_transaction_standard_run() {
        let (pool, client) = build_integration_pool();
        pool.set_block_info(BlockInfo { pending_basefee: 3_000, ..pool.block_info() });
        let signer = funded_signer(&client);
        let standard0 = add(&pool, signed_1559_with_fees(&signer, 0, 2_000, 2_000)).await;
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 10_000, 10_000)).await;
        let validity2 = add(&pool, validity_1559(&signer, 2, 10_000)).await;
        assert!(is_queued(&pool, standard0));
        assert!(is_queued(&pool, standard1));
        assert!(is_queued(&pool, validity2));

        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number: 1,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + 2,
                ..Default::default()
            },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 100,
            pending_block_blob_fee: None,
            changed_accounts: Vec::new(),
            mined_transactions: Vec::new(),
            update_kind: PoolUpdateKind::Commit,
        });
        assert!(is_pending(&pool, standard0));
        assert!(is_pending(&pool, standard1));
        assert!(is_pending(&pool, validity2));
    }

    #[tokio::test]
    async fn canonical_fee_change_with_mined_predecessors_does_not_demote_validity_successor() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        pool.set_block_info(BlockInfo { pending_basefee: 1_000, ..pool.block_info() });
        let standard0 = add(&pool, signed_1559_with_fees(&signer, 0, 2_000, 2_000)).await;
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 2_000, 2_000)).await;
        assert!(is_pending(&pool, standard0) && is_pending(&pool, standard1));
        let validity2 = validity_1559(&signer, 2, 2_000);
        let validity2_hash = *validity2.hash();
        let mut events = pool
            .add_transaction_and_subscribe(TransactionOrigin::External, validity2)
            .await
            .unwrap();
        assert!(matches!(events.next().await, Some(TransactionEvent::Pending)));
        assert_eq!(best_hashes(&pool), vec![standard0, standard1, validity2_hash]);

        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number: 1,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + 2,
                ..Default::default()
            },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 100,
            pending_block_blob_fee: None,
            changed_accounts: vec![account_at(signer.address(), 2)],
            mined_transactions: vec![standard0, standard1],
            update_kind: PoolUpdateKind::Commit,
        });

        assert!(is_pending(&pool, validity2_hash));
        assert_eq!(best_hashes(&pool), vec![validity2_hash]);
        assert_eq!(
            pool.validity.pool.read().lane_cursor(&(signer.address(), U256::ZERO)),
            Some(LaneCursor::at(2))
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.next()).await.is_err(),
            "the validity successor must not be demoted and re-promoted"
        );
    }

    #[tokio::test]
    async fn base_fee_drop_ranks_a_promoted_validity_successor_by_its_bid_for_eviction() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let victim = funded_signer(&client);
        let (_, victim_validity) =
            parked_standard_run_with_validity_successor(&pool, &victim).await;
        let honest = add(&pool, validity_1559(&funded_signer(&client), 0, 5_000)).await;
        canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Commit);

        // The newcomer bids below every executable member of the full pool, so
        // it is the one evicted.
        let error = add_err(&pool, validity_1559(&funded_signer(&client), 0, 1_000)).await;
        assert!(matches!(error, PoolErrorKind::DiscardedOnInsert), "{error:?}");
        assert_store(&pool, victim_validity, PoolStore::Validity);
        assert_store(&pool, honest, PoolStore::Validity);
    }

    /// Spawns a pool update on another thread and waits until it pauses after
    /// reth's fee state update while maintenance holds the fee-update lock.
    fn spawn_paused_fee_update(
        pool: &IntegrationPool,
        update: impl FnOnce(IntegrationPool) + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        pool.fee_update_pause.arm();
        let updating = pool.clone();
        let maintenance = std::thread::spawn(move || update(updating));
        pool.fee_update_pause.wait_until_reached();
        maintenance
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn async_fee_update_wait_does_not_block_tokio_worker() {
        let (pool, _client) = build_integration_pool();
        let maintenance = spawn_paused_fee_update(&pool, |pool| {
            pool.set_block_info(BlockInfo { pending_basefee: 2_000, ..pool.block_info() });
        });
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let release_pool = pool.clone();
        let watchdog = std::thread::spawn(move || {
            if done_rx.recv_timeout(Duration::from_secs(2)).is_err() {
                release_pool.fee_update_pause.release();
            }
        });
        let waiting_pool = pool.clone();
        let waiter = tokio::spawn(async move {
            let _fee_guard = waiting_pool.lock_protocol_fee_update().await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "maintenance must still hold the fee lock");
        let progress = tokio::time::timeout(Duration::from_secs(1), tokio::spawn(async { 7_u8 }))
            .await
            .expect("a one-worker runtime must progress while admission awaits the fee lock")
            .unwrap();
        assert_eq!(progress, 7);
        pool.fee_update_pause.release();
        let _ = done_tx.send(());
        waiter.await.unwrap();
        watchdog.join().unwrap();
        maintenance.join().unwrap();
    }

    /// Starts `update` paused after reth adopts its new fee and runs a
    /// pre-validated validity admission while the update still holds the fee
    /// lock. Returns the admission result.
    async fn validity_admission_while_fee_update_paused(
        pool: &IntegrationPool,
        transaction: BasePooledTransaction,
        update: impl FnOnce(IntegrationPool) + Send + 'static,
    ) -> PoolResult<AddedTransactionOutcome> {
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;
        assert!(validated.is_valid(), "the newcomer must validate before the fee update");

        let maintenance = spawn_paused_fee_update(pool, update);
        pool.fee_check_pause.arm();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let admission = {
            let pool = pool.clone();
            std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                pool.add_validated_lane_transaction(
                    PoolStore::Validity,
                    validated,
                    TransactionOrigin::External,
                    snapshot,
                )
            })
        };
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        pool.fee_check_pause.wait_until_reached();
        pool.fee_check_pause.release();
        std::thread::sleep(Duration::from_millis(20));
        assert!(!admission.is_finished(), "the admission must wait for the fee update");
        pool.fee_update_pause.release();
        let result = admission.join().unwrap();
        maintenance.join().unwrap();
        result
    }

    async fn validity_admission_during_paused_fee_drop(
        update: impl FnOnce(IntegrationPool) + Send + 'static,
    ) {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let victim = funded_signer(&client);
        let (_, victim_validity) =
            parked_standard_run_with_validity_successor(&pool, &victim).await;
        let honest = add(&pool, validity_1559(&funded_signer(&client), 0, 5_000)).await;

        // Executable before the drop and after it, but bidding less than the
        // promoted validity successor once its standard predecessor is pending.
        let newcomer = validity_1559_with_fees(&funded_signer(&client), 0, 3_500, 100);
        let result = validity_admission_while_fee_update_paused(&pool, newcomer, update).await;

        match result {
            Ok(outcome) => panic!("the lower-bidding newcomer must be discarded, got {outcome:?}"),
            Err(error) => {
                assert!(matches!(error.kind, PoolErrorKind::DiscardedOnInsert), "{error:?}");
            }
        }
        assert_store(&pool, victim_validity, PoolStore::Validity);
        assert_store(&pool, honest, PoolStore::Validity);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validity_admission_reanchors_before_eviction_after_block_info_fee_drop() {
        validity_admission_during_paused_fee_drop(|pool| {
            pool.set_block_info(BlockInfo { pending_basefee: 100, ..pool.block_info() });
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validity_admission_reanchors_before_eviction_after_canonical_fee_drop() {
        validity_admission_during_paused_fee_drop(|pool| {
            canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validity_admission_waits_for_fee_update_without_holding_admission_lock() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity = validity_1559(&signer, 0, 10_000);
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, validity).await;
        assert!(validated.is_valid());

        pool.fee_sync_boundary_pause.arm();
        let info = BlockInfo { pending_basefee: FEE_SYNC_NEW_BASE_FEE, ..pool.block_info() };
        let updating = pool.clone();
        let maintenance = std::thread::spawn(move || updating.set_block_info(info));
        pool.fee_sync_boundary_pause.wait_until_reached();

        pool.fee_check_pause.arm();
        let admission = {
            let pool = pool.clone();
            std::thread::spawn(move || {
                pool.add_validated_lane_transaction(
                    PoolStore::Validity,
                    validated,
                    TransactionOrigin::External,
                    snapshot,
                )
            })
        };
        pool.fee_check_pause.wait_until_reached();
        pool.fee_check_pause.release();
        std::thread::sleep(Duration::from_millis(20));
        assert!(!admission.is_finished(), "the validity admission must wait for the fee update");
        assert!(
            !pool.protocol_admission_lock.is_locked(),
            "waiting for the fee update must not hold the admission lock"
        );

        // Sidecar admissions do not read the protocol fee snapshot, so they must
        // still make progress while the validity admission waits on the fee lock.
        let sidecar_signer = funded_signer(&client);
        let sidecar = self_paid_eoa_base_tx(&sidecar_signer, U256::from(4), 0, 0, 10_000);
        tokio::time::timeout(
            Duration::from_secs(5),
            pool.add_transaction(TransactionOrigin::External, sidecar),
        )
        .await
        .expect("a sidecar admission must not stall behind the fee update")
        .expect("the sidecar transaction must be admitted");

        pool.fee_sync_boundary_pause.release();
        admission
            .join()
            .unwrap()
            .expect("the validity admission must proceed after the fee update");
        maintenance.join().unwrap();
    }

    /// Pauses a validity admission before it takes the fee lock, runs a fee
    /// update, then resumes the admission against the published fee.
    async fn validity_admission_serialized_with_fee_update(
        update: impl FnOnce(IntegrationPool) + Send + 'static,
    ) {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let victim = funded_signer(&client);
        let (_, victim_validity) =
            parked_standard_run_with_validity_successor(&pool, &victim).await;
        let honest = add(&pool, validity_1559(&funded_signer(&client), 0, 5_000)).await;
        let newcomer = validity_1559_with_fees(&funded_signer(&client), 0, 3_500, 100);
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, newcomer).await;
        assert!(validated.is_valid(), "the newcomer must validate before the race");

        pool.fee_sync_boundary_pause.arm();
        let updating = pool.clone();
        let maintenance = std::thread::spawn(move || update(updating));
        pool.fee_sync_boundary_pause.wait_until_reached();

        pool.fee_check_pause.arm();
        let admission = {
            let pool = pool.clone();
            std::thread::spawn(move || {
                pool.add_validated_lane_transaction(
                    PoolStore::Validity,
                    validated,
                    TransactionOrigin::External,
                    snapshot,
                )
            })
        };
        pool.fee_check_pause.wait_until_reached();

        pool.fee_sync_boundary_pause.release();
        let deadline = Instant::now() + Duration::from_secs(10);
        while pool.protocol_pool.block_info().pending_basefee >= 3_000 {
            assert!(Instant::now() < deadline, "reth fee update did not finish");
            std::thread::yield_now();
        }
        pool.fee_check_pause.release();
        let result = admission.join().unwrap();
        maintenance.join().unwrap();

        match result {
            Ok(outcome) => panic!("the lower-bidding newcomer must be discarded, got {outcome:?}"),
            Err(error) => {
                assert!(matches!(error.kind, PoolErrorKind::DiscardedOnInsert), "{error:?}");
            }
        }
        assert_store(&pool, victim_validity, PoolStore::Validity);
        assert_store(&pool, honest, PoolStore::Validity);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validity_admission_consistent_with_concurrent_block_info_fee_update() {
        validity_admission_serialized_with_fee_update(|pool| {
            pool.set_block_info(BlockInfo { pending_basefee: 100, ..pool.block_info() });
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validity_admission_consistent_with_concurrent_canonical_fee_update() {
        validity_admission_serialized_with_fee_update(|pool| {
            canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
        })
        .await;
    }

    #[tokio::test]
    async fn protocol_nonce_slot_is_exclusive_across_stores_under_the_price_bump() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity = signed_1559_with_fees(&signer, 0, 1_000, 0)
            .with_validity_predicates(expiry_predicates());
        let validity_hash = *validity.hash();
        let mut validity_events = pool
            .add_transaction_and_subscribe(TransactionOrigin::External, validity)
            .await
            .unwrap();
        assert!(matches!(validity_events.next().await, Some(TransactionEvent::Pending)));

        // The unbumped standard copy is the same signed transaction, so it is a
        // duplicate rather than a replacement.
        let error = add_err(&pool, signed_1559_with_fees(&signer, 0, 1_000, 0)).await;
        assert!(matches!(error, PoolErrorKind::AlreadyImported), "{error:?}");
        for underpriced in [1_001, 1_099] {
            let error = add_err(&pool, signed_1559_with_fees(&signer, 0, underpriced, 0)).await;
            assert!(matches!(error, PoolErrorKind::ReplacementUnderpriced), "{error:?}");
            assert_store(&pool, validity_hash, PoolStore::Validity);
        }

        let standard = add(&pool, signed_1559_with_fees(&signer, 0, 1_100, 0)).await;
        assert_store(&pool, standard, PoolStore::Protocol);
        assert_gone(&pool, validity_hash);
        assert!(matches!(
            validity_events.next().await,
            Some(TransactionEvent::Replaced(replaced_by)) if replaced_by == standard
        ));
        assert_eq!(pool.block_expiry.read().len(), 0, "the replaced expiry entry is dropped");

        let error = add_err(&pool, validity_1559(&signer, 0, 1_200)).await;
        assert!(matches!(error, PoolErrorKind::ReplacementUnderpriced), "{error:?}");
        assert_store(&pool, standard, PoolStore::Protocol);

        let bumped = add(&pool, validity_1559(&signer, 0, 1_210)).await;
        assert_store(&pool, bumped, PoolStore::Validity);
        assert_gone(&pool, standard);
        assert_eq!(pool.block_expiry.read().len(), 1);
        assert_eq!(best_hashes(&pool), vec![bumped]);

        let error = add_err(&pool, validity_1559(&signer, 0, 1_210)).await;
        assert!(matches!(error, PoolErrorKind::AlreadyImported), "{error:?}");
        let error = add_err(&pool, signed_1559_with_fees(&signer, 0, 1_100, 0)).await;
        assert!(matches!(error, PoolErrorKind::ReplacementUnderpriced), "{error:?}");
        let size = pool.pool_size();
        assert_eq!((size.pending, size.total), (1, 1));
    }

    #[tokio::test]
    async fn cross_store_replacement_cuts_the_validity_lane_behind_the_newcomer() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        let validity2 = add(&pool, validity_1559(&signer, 2, 1_000)).await;
        assert_eq!(best_hashes(&pool), vec![standard0, validity1, validity2]);

        // A standard transaction replacing validity nonce 1 leaves nonce 2 pending
        // behind the new standard run.
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 1_100, 0)).await;
        assert_gone(&pool, validity1);
        assert!(is_pending(&pool, validity2));
        assert_eq!(best_hashes(&pool), vec![standard0, standard1, validity2]);

        // A validity transaction replacing standard nonce 0 parks standard nonce 1
        // in reth and, with it, validity nonce 2. The plain snapshot yields only the
        // validity head; the builder's parking snapshot bridges the standard
        // transaction behind it, while validity nonce 2 waits for the next
        // canonical update.
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_100)).await;
        assert_gone(&pool, standard0);
        assert!(is_queued(&pool, standard1));
        assert!(is_queued(&pool, validity2));
        assert_eq!(best_hashes(&pool), vec![validity0]);
        assert_eq!(builder_best_hashes(&pool), vec![validity0, standard1]);
    }

    #[tokio::test]
    async fn a_refused_cross_store_replacement_leaves_the_validity_lane_as_it_was() {
        const CAP: u32 = 2;
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_guard_limits(GuardLimits { payment_limit: CAP, ..GuardLimits::default() });
        let payer = funded_signer(&client);
        for key in 1..=u64::from(CAP) {
            let account = funded_signer(&client);
            add(&pool, sponsored_eoa_base_tx(&account, &payer, U256::from(key), 1_000)).await;
        }
        let signer = funded_signer(&client);
        let lane = (signer.address(), U256::ZERO);
        let standard0 = add(&pool, signed_1559_with_fees(&signer, 0, 1_000, 1_000)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        let cursor = pool.validity.pool.read().lane_cursor(&lane);
        assert!(is_pending(&pool, validity1));

        let mut all_events = pool.all_transactions_event_listener();
        let mut pending_transactions = pool.pending_transactions_listener();
        let mut new_transactions = pool.new_transactions_listener();
        let mut validity1_events =
            pool.transaction_event_listener(validity1).expect("validity1 is pooled");

        // A validity fee bump of standard nonce 0 enters the validity lane, then
        // the guard refuses it because its payer has no payment slot left.
        let bump = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key: U256::ZERO,
            nonce_sequence: 0,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 2_000,
            max_fee_per_gas: 2_000,
            gas_limit: 1_000_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: Some(payer.address()),
        };
        let bump = sign_sponsored_base_tx(&signer, &payer, bump)
            .with_validity_predicates(expiry_predicates());
        let bump_hash = *bump.hash();
        let error = pool.add_transaction(TransactionOrigin::External, bump).await.unwrap_err();
        assert!(error.to_string().contains("payer Base transaction payment limit"), "{error}");

        assert_gone(&pool, bump_hash);
        assert_store(&pool, standard0, PoolStore::Protocol);
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane), cursor);
        assert!(is_pending(&pool, validity1));
        assert!(best_hashes(&pool).contains(&validity1));

        let event = tokio::time::timeout(Duration::from_secs(1), all_events.next())
            .await
            .expect("the refused newcomer must be announced as discarded")
            .expect("the all-events listener stays open");
        assert!(
            matches!(event, FullTransactionEvent::Discarded(hash) if hash == bump_hash),
            "expected only the refused newcomer's discard"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), all_events.next()).await.is_err(),
            "the restored lane must not re-announce validity1"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pending_transactions.recv())
                .await
                .is_err(),
            "the restored lane must not publish a pending transaction"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), new_transactions.recv()).await.is_err(),
            "the restored lane must not publish a new transaction"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), validity1_events.next()).await.is_err(),
            "validity1 must receive no events"
        );
    }

    #[tokio::test]
    async fn delayed_validation_rollback_restores_reanchored_validity_lane() {
        const CAP: u32 = 2;
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_guard_limits(GuardLimits { payment_limit: CAP, ..GuardLimits::default() });
        let payer = funded_signer(&client);
        for key in 1..=u64::from(CAP) {
            let account = funded_signer(&client);
            add(&pool, sponsored_eoa_base_tx(&account, &payer, U256::from(key), 1_000)).await;
        }
        let signer = funded_signer(&client);
        let lane = (signer.address(), U256::ZERO);
        let standard0 = add(&pool, signed_1559_with_fees(&signer, 0, 1_000, 0)).await;
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 1_000, 0)).await;
        let validity2 = add(&pool, validity_1559(&signer, 2, 1_000)).await;
        assert!(is_pending(&pool, validity2));

        // The bump replacing standard nonce 1 validates while state still reports nonce 0.
        let bump = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key: U256::ZERO,
            nonce_sequence: 1,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 2_000,
            max_fee_per_gas: 2_000,
            gas_limit: 1_000_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: Some(payer.address()),
        };
        let bump = sign_sponsored_base_tx(&signer, &payer, bump)
            .with_validity_predicates(expiry_predicates());
        let bump_hash = *bump.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, bump).await;
        assert!(
            matches!(&validated, TransactionValidationOutcome::Valid { state_nonce, .. } if *state_nonce == 0),
            "the bump must validate against the pre-block nonce"
        );

        // Nonce 0 commits before admission, re-anchoring the validity lane behind standard nonce 1.
        canonical_update(
            &pool,
            1,
            vec![account_at(signer.address(), 1)],
            vec![standard0],
            PoolUpdateKind::Commit,
        );
        let pre_insert_cursor = pool.validity.pool.read().lane_cursor(&lane);
        assert_eq!(
            pre_insert_cursor.map(|cursor| (cursor.state_nonce, cursor.next_nonce)),
            Some((1, 2)),
            "the lane must follow standard nonce 1"
        );
        assert!(is_pending(&pool, validity2));
        assert_store(&pool, standard1, PoolStore::Protocol);
        assert_gone(&pool, standard0);

        let mut all_events = pool.all_transactions_event_listener();
        let mut pending_transactions = pool.pending_transactions_listener();
        let mut new_transactions = pool.new_transactions_listener();
        let mut validity2_events =
            pool.transaction_event_listener(validity2).expect("validity2 is pooled");

        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Validity,
                validated,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("stale validation must be refused by the payer guard");
        assert!(error.to_string().contains("payer Base transaction payment limit"), "{error}");

        assert_gone(&pool, bump_hash);
        assert_store(&pool, standard1, PoolStore::Protocol);
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane), pre_insert_cursor);
        assert!(is_pending(&pool, validity2));
        assert!(best_hashes(&pool).contains(&validity2));

        let event = tokio::time::timeout(Duration::from_secs(1), all_events.next())
            .await
            .expect("the refused newcomer must be announced as discarded")
            .expect("the all-events listener stays open");
        assert!(
            matches!(event, FullTransactionEvent::Discarded(hash) if hash == bump_hash),
            "expected only the refused newcomer's discard"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), all_events.next()).await.is_err(),
            "the restored lane must not re-announce validity2"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pending_transactions.recv())
                .await
                .is_err(),
            "the restored lane must not publish a pending transaction"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), new_transactions.recv()).await.is_err(),
            "the restored lane must not publish a new transaction"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), validity2_events.next()).await.is_err(),
            "validity2 must receive no events"
        );
    }

    #[tokio::test]
    async fn refused_cross_store_replacement_with_unchanged_lane_emits_only_discard() {
        const CAP: u32 = 2;
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_guard_limits(GuardLimits { payment_limit: CAP, ..GuardLimits::default() });
        let payer = funded_signer(&client);
        for key in 1..=u64::from(CAP) {
            let account = funded_signer(&client);
            add(&pool, sponsored_eoa_base_tx(&account, &payer, U256::from(key), 1_000)).await;
        }
        let signer = funded_signer(&client);
        let lane = (signer.address(), U256::ZERO);
        let standard0 = add(&pool, signed_1559_with_fees(&signer, 0, 1_000, 0)).await;
        let validity2 = add(&pool, validity_1559(&signer, 2, 1_000)).await;
        assert!(is_queued(&pool, validity2));
        let cut_cursor =
            pool.validity.pool.read().lane_cursor(&lane).expect("the validity lane exists");

        // A second standard transaction extends the run past the cut cursor; reset
        // the lane to the cursor it had when cut behind nonce 1.
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 1_000, 0)).await;
        assert!(is_pending(&pool, validity2));
        let reset = pool.validity.pool.write().set_lane_cursor(lane, cut_cursor);
        assert!(reset.discarded.is_empty() && reset.promoted.is_empty());
        assert!(reset.queued.iter().any(|transaction| *transaction.hash() == validity2));
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane), Some(cut_cursor));
        assert!(is_queued(&pool, validity2));

        let mut all_events = pool.all_transactions_event_listener();
        let mut pending_transactions = pool.pending_transactions_listener();
        let mut new_transactions = pool.new_transactions_listener();
        let mut validity2_events =
            pool.transaction_event_listener(validity2).expect("validity2 is pooled");

        let bump = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key: U256::ZERO,
            nonce_sequence: 1,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 2_000,
            max_fee_per_gas: 2_000,
            gas_limit: 1_000_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: Some(payer.address()),
        };
        let bump = sign_sponsored_base_tx(&signer, &payer, bump)
            .with_validity_predicates(expiry_predicates());
        let bump_hash = *bump.hash();
        let error = pool.add_transaction(TransactionOrigin::External, bump).await.unwrap_err();
        assert!(error.to_string().contains("payer Base transaction payment limit"), "{error}");

        assert_gone(&pool, bump_hash);
        assert_store(&pool, standard0, PoolStore::Protocol);
        assert_store(&pool, standard1, PoolStore::Protocol);
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane), Some(cut_cursor));
        assert!(is_queued(&pool, validity2));
        assert!(!is_pending(&pool, validity2));

        let event = tokio::time::timeout(Duration::from_secs(1), all_events.next())
            .await
            .expect("the refused newcomer must be announced as discarded")
            .expect("the all-events listener stays open");
        assert!(
            matches!(event, FullTransactionEvent::Discarded(hash) if hash == bump_hash),
            "expected only the refused newcomer's discard"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), all_events.next()).await.is_err(),
            "an unchanged lane must not announce a move"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pending_transactions.recv())
                .await
                .is_err(),
            "an unchanged lane must not publish a pending transaction"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), new_transactions.recv()).await.is_err(),
            "an unchanged lane must not publish a new transaction"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), validity2_events.next()).await.is_err(),
            "validity2 must receive no events"
        );
    }

    /// A refused cross-store replacement whose insertion anchored the validity
    /// lane past a mined predecessor must keep that forward anchor: rolling the
    /// cursor back behind the discarded nonce would gap the lane and queue its
    /// surviving pending successor.
    #[tokio::test]
    async fn refused_cross_store_replacement_keeps_a_forward_validity_lane_anchor() {
        const CAP: u32 = 2;
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_guard_limits(GuardLimits { payment_limit: CAP, ..GuardLimits::default() });
        let payer = funded_signer(&client);
        for key in 1..=u64::from(CAP) {
            let account = funded_signer(&client);
            add(&pool, sponsored_eoa_base_tx(&account, &payer, U256::from(key), 1_000)).await;
        }
        let signer = funded_signer(&client);
        let lane = (signer.address(), U256::ZERO);
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        let standard2 = add(&pool, signed_1559_with_fees(&signer, 2, 1_000, 0)).await;
        assert_store(&pool, standard2, PoolStore::Protocol);
        assert!(is_pending(&pool, validity0) && is_pending(&pool, validity1));
        assert_eq!(
            pool.validity
                .pool
                .read()
                .lane_cursor(&lane)
                .map(|cursor| (cursor.state_nonce, cursor.next_nonce)),
            Some((0, 0))
        );

        // Nonce 0 mines in canonical state before canonical maintenance reaches
        // the pool, so the next insertion anchors the stale lane forward.
        client.add_account(
            signer.address(),
            ExtendedAccount::new(1, U256::from(1_000_000_000_000_000_000u64)),
        );

        let mut all_events = pool.all_transactions_event_listener();
        let mut pending_transactions = pool.pending_transactions_listener();
        let mut new_transactions = pool.new_transactions_listener();
        let mut validity1_events =
            pool.transaction_event_listener(validity1).expect("validity1 is pooled");

        let bump = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key: U256::ZERO,
            nonce_sequence: 2,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 2_000,
            max_fee_per_gas: 2_000,
            gas_limit: 1_000_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: Some(payer.address()),
        };
        let bump = sign_sponsored_base_tx(&signer, &payer, bump)
            .with_validity_predicates(expiry_predicates());
        let bump_hash = *bump.hash();
        let error = pool.add_transaction(TransactionOrigin::External, bump).await.unwrap_err();
        assert!(error.to_string().contains("payer Base transaction payment limit"), "{error}");

        assert_gone(&pool, bump_hash);
        assert_gone(&pool, validity0);
        assert_eq!(
            pool.validity
                .pool
                .read()
                .lane_cursor(&lane)
                .map(|cursor| (cursor.state_nonce, cursor.next_nonce)),
            Some((1, 1)),
            "rollback must not move next_nonce behind the discarded nonce"
        );
        assert!(is_pending(&pool, validity1));
        assert!(best_hashes(&pool).contains(&validity1));

        let event = tokio::time::timeout(Duration::from_secs(1), all_events.next())
            .await
            .expect("the mined predecessor must be announced as discarded")
            .expect("the all-events listener stays open");
        assert!(
            matches!(event, FullTransactionEvent::Discarded(hash) if hash == validity0),
            "expected the mined predecessor's discard"
        );
        let event = tokio::time::timeout(Duration::from_secs(1), all_events.next())
            .await
            .expect("the refused newcomer must be announced as discarded")
            .expect("the all-events listener stays open");
        assert!(
            matches!(event, FullTransactionEvent::Discarded(hash) if hash == bump_hash),
            "expected the refused newcomer's discard"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), all_events.next()).await.is_err(),
            "the forward anchor must not announce a lane move"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pending_transactions.recv())
                .await
                .is_err(),
            "the surviving pending successor must not be re-announced"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), new_transactions.recv()).await.is_err(),
            "the refused newcomer must not publish a new transaction"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), validity1_events.next()).await.is_err(),
            "validity1 must receive no events"
        );
    }

    /// The same forward-anchor rule holds on a sidecar lane, whose cursor never
    /// cuts for a cross-store replacement: a refused replacement must not roll
    /// `next_nonce` back behind a discarded channel transaction.
    #[tokio::test]
    async fn refused_cross_store_replacement_keeps_a_forward_sidecar_lane_anchor() {
        // Three self-paid Base transactions from the signer (sidecar0,
        // sidecar1, validity2) consume payment slots; raise CAP so setup fits
        // while the CAP sponsored transactions still fill the payer's limit.
        const CAP: u32 = 3;
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_guard_limits(GuardLimits { payment_limit: CAP, ..GuardLimits::default() });
        let payer = funded_signer(&client);
        for key in 1..=u64::from(CAP) {
            let account = funded_signer(&client);
            add(&pool, sponsored_eoa_base_tx(&account, &payer, U256::from(key), 1_000)).await;
        }
        let signer = funded_signer(&client);
        let channel = U256::from(3);
        let lane = (signer.address(), channel);
        let sidecar0 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 0, 0, 1_000)).await;
        let sidecar1 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 1, 0, 1_000)).await;
        let validity2 = add(&pool, validity_base_tx(&signer, channel, 2, 1_000)).await;
        assert_store(&pool, validity2, PoolStore::Validity);
        assert!(is_pending(&pool, sidecar1) && is_pending(&pool, validity2));
        assert_eq!(
            pool.sidecar
                .pool
                .read()
                .lane_cursor(&lane)
                .map(|cursor| (cursor.state_nonce, cursor.next_nonce)),
            Some((0, 0))
        );

        let mut all_events = pool.all_transactions_event_listener();
        let mut pending_transactions = pool.pending_transactions_listener();
        let mut new_transactions = pool.new_transactions_listener();
        let mut sidecar1_events =
            pool.transaction_event_listener(sidecar1).expect("sidecar1 is pooled");

        let newcomer = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key: channel,
            nonce_sequence: 2,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 2_000,
            max_fee_per_gas: 2_000,
            gas_limit: 1_000_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: Some(payer.address()),
        };
        let newcomer = sign_sponsored_base_tx(&signer, &payer, newcomer);
        let newcomer_hash = *newcomer.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Sidecar).unwrap();
        let validated = match pool
            .validator()
            .validate_transaction(TransactionOrigin::External, newcomer)
            .await
        {
            TransactionValidationOutcome::Valid {
                balance,
                bytecode_hash,
                transaction,
                propagate,
                authorities,
                ..
            } => TransactionValidationOutcome::Valid {
                balance,
                state_nonce: 1,
                bytecode_hash,
                transaction,
                propagate,
                authorities,
            },
            other => panic!("the cross-store replacement must validate: {other:?}"),
        };
        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Sidecar,
                validated,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("the payer has no payment slot left");
        assert!(error.to_string().contains("payer Base transaction payment limit"), "{error}");

        assert_gone(&pool, newcomer_hash);
        assert_gone(&pool, sidecar0);
        assert_store(&pool, validity2, PoolStore::Validity);
        assert_eq!(
            pool.sidecar
                .pool
                .read()
                .lane_cursor(&lane)
                .map(|cursor| (cursor.state_nonce, cursor.next_nonce)),
            Some((1, 1)),
            "rollback must not move next_nonce behind the discarded nonce"
        );
        assert!(is_pending(&pool, sidecar1));
        assert!(best_hashes(&pool).contains(&sidecar1));

        let event = tokio::time::timeout(Duration::from_secs(1), all_events.next())
            .await
            .expect("the mined predecessor must be announced as discarded")
            .expect("the all-events listener stays open");
        assert!(
            matches!(event, FullTransactionEvent::Discarded(hash) if hash == sidecar0),
            "expected the mined predecessor's discard"
        );
        let event = tokio::time::timeout(Duration::from_secs(1), all_events.next())
            .await
            .expect("the refused newcomer must be announced as discarded")
            .expect("the all-events listener stays open");
        assert!(
            matches!(event, FullTransactionEvent::Discarded(hash) if hash == newcomer_hash),
            "expected the refused newcomer's discard"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), all_events.next()).await.is_err(),
            "the forward anchor must not announce a lane move"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pending_transactions.recv())
                .await
                .is_err(),
            "the surviving pending successor must not be re-announced"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), new_transactions.recv()).await.is_err(),
            "the refused newcomer must not publish a new transaction"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), sidecar1_events.next()).await.is_err(),
            "sidecar1 must receive no events"
        );
    }

    #[test]
    fn net_lane_update_cancels_only_round_trips() {
        let signer = signer();
        let channel = U256::from(1);
        let transaction = |sequence| {
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, channel, sequence, 1_000)))
        };
        let round_trip_queued = transaction(1);
        let round_trip_promoted = transaction(2);
        let remaining_queued = transaction(3);
        let discarded = transaction(4);
        let anchor = LaneUpdate {
            discarded: Vec::new(),
            promoted: vec![Arc::clone(&round_trip_promoted)],
            queued: vec![
                Arc::clone(&round_trip_queued),
                Arc::clone(&remaining_queued),
                Arc::clone(&discarded),
            ],
        };
        let restore = LaneUpdate {
            discarded: vec![Arc::clone(&discarded)],
            promoted: vec![Arc::clone(&round_trip_queued)],
            queued: vec![Arc::clone(&round_trip_promoted)],
        };

        let net = IntegrationPool::net_lane_update(&anchor, &restore);

        assert!(net.discarded.is_empty());
        assert!(net.promoted.is_empty(), "opposite moves must cancel");
        assert_eq!(
            net.queued.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(),
            vec![*remaining_queued.hash()],
            "only the uncancelled queued move survives"
        );
    }

    #[tokio::test]
    async fn channel_validity_transactions_follow_the_sidecar_run() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let channel = U256::from(3);
        let lane = (signer.address(), channel);

        let sidecar0 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 0, 0, 1_000)).await;
        let validity1 = add(&pool, validity_base_tx(&signer, channel, 1, 1_000)).await;
        assert_store(&pool, sidecar0, PoolStore::Sidecar);
        assert_store(&pool, validity1, PoolStore::Validity);
        assert!(is_pending(&pool, validity1));
        assert_eq!(
            pool.validity.pool.read().lane_cursor(&lane),
            Some(LaneCursor {
                state_nonce: 0,
                next_nonce: 1,
                run_bid: Bid::of_run(pool.sidecar.pool.read().get(&sidecar0).as_ref()),
            })
        );

        // A sidecar successor behind the validity transaction is gapped.
        let sidecar2 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 2, 0, 1_000)).await;
        assert!(is_queued(&pool, sidecar2));
        assert_eq!(best_hashes(&pool), vec![sidecar0, validity1]);
        assert_eq!(builder_best_hashes(&pool), vec![sidecar0, validity1, sidecar2]);

        // Same-slot admission across the sidecar boundary follows the price bump.
        let error = add_err(&pool, self_paid_eoa_base_tx(&signer, channel, 1, 0, 1_050)).await;
        assert!(matches!(error, PoolErrorKind::ReplacementUnderpriced), "{error:?}");
        let sidecar1 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 1, 0, 1_100)).await;
        assert_gone(&pool, validity1);
        assert_eq!(best_hashes(&pool), vec![sidecar0, sidecar1, sidecar2]);
        assert!(pool.validity.pool.read().lane_cursor(&lane).is_none());

        // And back: a validity transaction takes the sidecar head.
        let validity0 = add(&pool, validity_base_tx(&signer, channel, 0, 1_100)).await;
        assert_gone(&pool, sidecar0);
        assert_store(&pool, validity0, PoolStore::Validity);
        assert!(is_queued(&pool, sidecar1) && is_queued(&pool, sidecar2));
        assert_eq!(best_hashes(&pool), vec![validity0]);
        assert_eq!(builder_best_hashes(&pool), vec![validity0, sidecar1, sidecar2]);
    }

    #[tokio::test]
    async fn a_cross_store_replacement_evicted_on_insert_keeps_the_incumbent_reserved() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let signer = funded_signer(&client);
        let channel = U256::from(3);
        let incumbent = add(&pool, self_paid_eoa_base_tx(&signer, channel, 0, 0, 1_000)).await;
        assert!(pool.guard.read().contains(&incumbent));
        let resident = add(&pool, validity_1559(&funded_signer(&client), 0, 5_000)).await;

        // The bumped validity copy outbids the sidecar incumbent but is the
        // cheapest member of the full validity pool, so it is evicted on insert.
        let newcomer = validity_base_tx(&signer, channel, 0, 1_100);
        let newcomer_hash = *newcomer.hash();
        let error = add_err(&pool, newcomer).await;
        assert!(matches!(error, PoolErrorKind::DiscardedOnInsert), "{error:?}");
        assert_store(&pool, incumbent, PoolStore::Sidecar);
        assert_store(&pool, resident, PoolStore::Validity);
        assert!(pool.guard.read().contains(&incumbent), "the incumbent keeps its reservation");
        assert!(!pool.guard.read().contains(&newcomer_hash));

        // A replacement that survives eviction takes over the reservation.
        let replacement = add(&pool, validity_base_tx(&signer, channel, 0, 6_000)).await;
        assert_store(&pool, replacement, PoolStore::Validity);
        assert_gone(&pool, incumbent);
        assert!(pool.guard.read().contains(&replacement));
        assert!(!pool.guard.read().contains(&incumbent));
    }

    #[tokio::test]
    async fn cross_store_same_payer_replacement_stays_booked_in_payer_balance_book() {
        let signer = signer();
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            allowlisted_payers: vec![signer.address()],
            ..Default::default()
        });
        let channel = U256::from(3);
        let incumbent_tx = self_paid_eoa_base_tx(&signer, channel, 0, 0, 1_000);
        let replacement_tx = validity_base_tx(&signer, channel, 0, 1_200);
        let over_budget_tx = self_paid_eoa_base_tx(&signer, U256::from(4), 0, 0, 1_000);
        // Balance fits either incumbent (1.0B) or replacement (1.2B), but not both together, and
        // not replacement plus a second 1.0B transaction on another channel.
        let balance = *replacement_tx.cost() + U256::from(300_000_000u64);
        client.add_account(signer.address(), ExtendedAccount::new(0, balance));

        let incumbent = add(&pool, incumbent_tx).await;
        assert_store(&pool, incumbent, PoolStore::Sidecar);

        let replacement = add(&pool, replacement_tx).await;
        assert_store(&pool, replacement, PoolStore::Validity);
        assert_gone(&pool, incumbent);

        let error = add_err(&pool, over_budget_tx).await;
        assert!(
            matches!(error, PoolErrorKind::Other(_))
                && error.to_string().contains("payer cannot fund another Base transaction"),
            "{error:?}"
        );
        assert!(pool.guard.read().contains(&replacement));
    }

    #[tokio::test]
    async fn allowlisted_payer_balance_drop_evicts_by_effective_tip_at_the_pending_base_fee() {
        let signer = signer();
        let (pool, client) = build_integration_pool_with_policies(PoolPolicies {
            allowlisted_payers: vec![signer.address()],
            ..Default::default()
        });
        let with_fees = |nonce_key: u64, max_fee_per_gas, max_priority_fee_per_gas| {
            let tx = TxBase {
                nonce_key: U256::from(nonce_key),
                max_fee_per_gas,
                max_priority_fee_per_gas,
                gas_limit: 1_000_000,
                ..policy_tx(U256::ZERO)
            };
            sign_eoa_base_tx(&signer, tx).with_validity_predicates(expiry_predicates())
        };
        // The higher declared priority fee sits under a fee cap that the pending
        // base fee will exceed.
        let capped_tx = with_fees(1, 2_999, 2_999);
        let executable_tx = with_fees(2, 4_000, 1);
        let balance = *capped_tx.cost() + *executable_tx.cost();
        client.add_account(signer.address(), ExtendedAccount::new(0, balance));
        let capped = add(&pool, capped_tx).await;
        let executable = add(&pool, executable_tx).await;

        pool.set_block_info(BlockInfo { pending_basefee: 3_000, ..pool.block_info() });
        // The new balance covers either transaction alone, but not both.
        let removed = pool.apply_state_diff(&[AccountStateDiff {
            address: signer.address(),
            balance: Some(balance - U256::from(1)),
            ..Default::default()
        }]);

        assert_eq!(removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(), vec![capped]);
        assert!(pool.guard.read().contains(&executable));
        assert!(pool.get(&executable).is_some());
    }

    #[tokio::test]
    async fn mined_sidecar_head_promotes_the_validity_successor_on_its_channel() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let channel = U256::from(3);
        let sidecar0 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 0, 0, 1_000)).await;
        let validity1 = add(&pool, validity_base_tx(&signer, channel, 1, 1_000)).await;
        let validity2 = add(&pool, validity_base_tx(&signer, channel, 2, 1_000)).await;

        commit_block(&pool, 1, vec![account_at(signer.address(), 0)], vec![sidecar0]);
        assert_gone(&pool, sidecar0);
        assert!(is_pending(&pool, validity1) && is_pending(&pool, validity2));
        assert_eq!(
            pool.validity.pool.read().lane_cursor(&(signer.address(), channel)),
            Some(LaneCursor::at(1))
        );

        // A nonce-manager state diff advancing the channel past nonce 1 drops it.
        let slot = NonceManagerStorage::nonce_slot(signer.address(), channel).unwrap();
        let removed = pool.apply_state_diff(&[AccountStateDiff {
            address: NonceManagerStorage::ADDRESS,
            changed_slots: vec![(B256::from(slot), U256::from(2))],
            ..Default::default()
        }]);
        assert_eq!(removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(), vec![validity1]);
        assert!(is_pending(&pool, validity2));
        assert!(pool.guard.read().contains(&validity2));
    }

    #[tokio::test]
    async fn nonce_free_validity_transactions_are_isolated_and_expire() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let expiry = INTEGRATION_POOL_NOW_MS + 5_000;
        let validity = signed_nonce_free_tx(&signer, expiry, 1_000)
            .with_validity_predicates(expiry_predicates());
        let validity_hash = *validity.hash();
        let mut events = pool
            .add_transaction_and_subscribe(TransactionOrigin::External, validity)
            .await
            .unwrap();
        assert!(matches!(events.next().await, Some(TransactionEvent::Pending)));
        assert_store(&pool, validity_hash, PoolStore::Validity);
        assert!(pool.guard.read().contains(&validity_hash));
        assert_eq!(best_hashes(&pool), vec![validity_hash]);

        // Resubmission is rejected from the validity pool, not duplicated in the sidecar.
        let error = add_err(
            &pool,
            signed_nonce_free_tx(&signer, expiry, 1_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        assert!(matches!(error, PoolErrorKind::AlreadyImported), "{error:?}");

        // The same replay id without predicates is the sidecar's slot: it must
        // bump the validity pool's copy, which it then replaces.
        let error = add_err(&pool, signed_nonce_free_tx(&signer, expiry, 1_050)).await;
        assert!(matches!(error, PoolErrorKind::ReplacementUnderpriced), "{error:?}");
        let plain = add(&pool, signed_nonce_free_tx(&signer, expiry, 1_100)).await;
        assert!(matches!(
            events.next().await,
            Some(TransactionEvent::Replaced(replaced_by)) if replaced_by == plain
        ));
        assert_gone(&pool, validity_hash);
        assert_store(&pool, plain, PoolStore::Sidecar);

        // And back into the validity pool under the same rule.
        let bumped = signed_nonce_free_tx(&signer, expiry, 1_210)
            .with_validity_predicates(expiry_predicates());
        let bumped_hash = *bumped.hash();
        let mut events =
            pool.add_transaction_and_subscribe(TransactionOrigin::External, bumped).await.unwrap();
        assert!(matches!(events.next().await, Some(TransactionEvent::Pending)));
        assert_gone(&pool, plain);
        assert_store(&pool, bumped_hash, PoolStore::Validity);

        // Time passes beyond `valid_before`: canonical maintenance expires it.
        commit_block(&pool, 5, Vec::new(), Vec::new());
        assert!(matches!(events.next().await, Some(TransactionEvent::Discarded)));
        assert_gone(&pool, bumped_hash);
        assert_eq!(pool.validity_pool_occupancy(), (0, 0));
    }

    #[tokio::test]
    async fn a_standard_flood_cannot_evict_validity_transactions() {
        let config =
            PoolConfig { pending_limit: SubPoolLimit::new(2, usize::MAX), ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(config);
        let mut validity = Vec::new();
        for _ in 0..2 {
            let signer = funded_signer(&client);
            validity.push(add(&pool, validity_1559(&signer, 0, 1_000)).await);
        }

        let mut standard = Vec::new();
        for _ in 0..6 {
            let signer = funded_signer(&client);
            let transaction = signed_1559_with_fees(&signer, 0, 10_000, 5_000);
            standard.push(*transaction.hash());
            // reth discards the worst standard transaction, which may be the newcomer.
            let _ = pool.add_transaction(TransactionOrigin::External, transaction).await;
        }

        for hash in &validity {
            assert_store(&pool, *hash, PoolStore::Validity);
            assert!(is_pending(&pool, *hash));
        }
        let surviving_standard =
            standard.iter().filter(|hash| in_protocol_pool(&pool, **hash)).count();
        assert!(surviving_standard <= 2, "reth enforces its own pending limit");
        assert_eq!(pool.validity_pool_occupancy().0, 2);
    }

    #[tokio::test]
    async fn a_mixed_batch_keeps_each_senders_submission_order() {
        let (pool, client) = build_integration_pool();
        let standalone = funded_signer(&client);
        let bridged = funded_signer(&client);
        let replaced = funded_signer(&client);
        let batch = vec![
            signed_1559(&standalone, 0),
            validity_1559(&bridged, 0, 1_000),
            signed_1559(&bridged, 1),
            validity_1559(&replaced, 0, 1_000),
            // Replaces the validity transaction before it only if admitted after it.
            signed_1559_with_fees(&replaced, 0, 2_000, 0),
        ];
        let hashes: Vec<_> = batch.iter().map(|transaction| *transaction.hash()).collect();

        let results = pool.add_transactions(TransactionOrigin::External, batch).await;
        let admitted: Vec<_> =
            results.into_iter().map(|result| result.expect("admitted").hash).collect();
        assert_eq!(admitted, hashes, "results follow the submission order");

        assert_store(&pool, hashes[0], PoolStore::Protocol);
        assert!(is_pending(&pool, hashes[0]));
        assert_store(&pool, hashes[1], PoolStore::Validity);
        assert_store(&pool, hashes[2], PoolStore::Protocol);
        assert!(is_queued(&pool, hashes[2]));
        assert_gone(&pool, hashes[3]);
        assert_store(&pool, hashes[4], PoolStore::Protocol);
    }

    #[tokio::test]
    async fn a_validity_flood_cannot_evict_standard_transactions() {
        let config =
            PoolConfig { pending_limit: SubPoolLimit::new(2, usize::MAX), ..PoolConfig::default() };
        let (pool, client) = build_integration_pool_with_config(config);
        let mut standard = Vec::new();
        for _ in 0..2 {
            let signer = funded_signer(&client);
            standard.push(add(&pool, signed_1559(&signer, 0)).await);
        }

        let mut validity = Vec::new();
        for fee in [5_000, 6_000, 7_000, 8_000] {
            let signer = funded_signer(&client);
            validity.push(add(&pool, validity_1559(&signer, 0, fee)).await);
        }
        // A newcomer cheaper than everything already in the pool is refused outright.
        let cheap_signer = funded_signer(&client);
        let error = add_err(&pool, validity_1559(&cheap_signer, 0, 1_000)).await;
        assert!(matches!(error, PoolErrorKind::DiscardedOnInsert), "{error:?}");

        for hash in &standard {
            assert_store(&pool, *hash, PoolStore::Protocol);
            assert!(is_pending(&pool, *hash));
        }
        assert_eq!(pool.validity_pool_occupancy().0, 2);
        assert!(!in_validity_pool(&pool, validity[0]) && !in_validity_pool(&pool, validity[1]));
        assert!(in_validity_pool(&pool, validity[2]) && in_validity_pool(&pool, validity[3]));
        assert_gone(&pool, validity[0]);
        let size = pool.pool_size();
        assert_eq!((size.pending, size.total), (4, 4));
    }

    #[tokio::test]
    async fn validity_pool_limits_override_the_inherited_pending_limit() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let incumbent_signer = funded_signer(&client);
        let incumbent = add(&pool, validity_1559(&incumbent_signer, 0, 2_000)).await;

        let cheap_signer = funded_signer(&client);
        let error = add_err(&pool, validity_1559(&cheap_signer, 0, 1_000)).await;
        assert!(matches!(error, PoolErrorKind::DiscardedOnInsert), "{error:?}");
        assert_store(&pool, incumbent, PoolStore::Validity);

        let rich_signer = funded_signer(&client);
        let rich = add(&pool, validity_1559(&rich_signer, 0, 3_000)).await;
        assert_store(&pool, rich, PoolStore::Validity);
        assert_gone(&pool, incumbent);
        assert_eq!(pool.validity_pool_occupancy().0, 1);

        // The protocol pool keeps its own, much larger, limit.
        for _ in 0..3 {
            let signer = funded_signer(&client);
            add(&pool, signed_1559(&signer, 0)).await;
        }
        assert_eq!(pool.pool_size().pending, 4);
    }

    #[tokio::test]
    async fn validity_pool_byte_limit_evicts_the_cheapest_transaction() {
        let (pool, client) = build_integration_pool();
        let cheap_signer =
            PrivateKeySigner::from_slice(&U256::from(27).to_be_bytes::<32>()).unwrap();
        let rich_signer =
            PrivateKeySigner::from_slice(&U256::from(4_123).to_be_bytes::<32>()).unwrap();
        fund(&client, cheap_signer.address());
        fund(&client, rich_signer.address());
        let cheap_transaction = validity_1559(&cheap_signer, 0, 1_000);
        let rich_transaction = validity_1559(&rich_signer, 0, 2_000);
        let cheap_size = cheap_transaction.size();
        let rich_size = rich_transaction.size();
        let byte_limit = cheap_size.max(rich_size);
        assert!(cheap_size + rich_size > byte_limit);
        let pool =
            pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_size(byte_limit));
        let cheap = add(&pool, cheap_transaction).await;
        let rich = add(&pool, rich_transaction).await;
        assert_gone(&pool, cheap);
        assert_store(&pool, rich, PoolStore::Validity);
        assert_eq!(pool.validity_pool_occupancy(), (1, rich_size));
    }

    #[tokio::test]
    async fn validity_pool_account_slots_cap_transactions_per_sender() {
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_account_slots(2));
        let signer = funded_signer(&client);
        add(&pool, validity_1559(&signer, 1, 1_000)).await;
        add(&pool, validity_1559(&signer, 2, 1_000)).await;
        let error = add_err(&pool, validity_1559(&signer, 3, 1_000)).await;
        assert!(
            matches!(error, PoolErrorKind::SpammerExceededCapacity(address) if address == signer.address()),
            "{error:?}"
        );
        // Filling the lane head is exempt, as it is in reth: it unblocks what is held.
        let head = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        assert!(is_pending(&pool, head));
        assert_eq!(pool.validity_pool_occupancy().0, 3);
        assert_eq!(pool.pool_size().pending, 3);
    }

    #[tokio::test]
    async fn validity_pool_account_slots_bound_sequential_head_inserts() {
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_account_slots(2));
        let signer = funded_signer(&client);
        let channel = U256::from(3);
        add(&pool, validity_base_tx(&signer, channel, 3, 1_000)).await;
        add(&pool, validity_base_tx(&signer, U256::from(4), 3, 1_000)).await;
        let now = INTEGRATION_POOL_NOW_MS;
        for (nonce, expiry) in [(0, now + 5_000), (1, now + 3_000), (2, now + 1_000)] {
            add(&pool, self_paid_eoa_base_tx(&signer, channel, nonce, expiry, 1_000)).await;
        }

        commit_block(&pool, 1, Vec::new(), Vec::new());
        add(&pool, validity_base_tx(&signer, channel, 2, 1_000)).await;
        commit_block(&pool, 2, Vec::new(), Vec::new());
        let error = add_err(&pool, validity_base_tx(&signer, channel, 1, 1_000)).await;
        assert!(
            matches!(error, PoolErrorKind::SpammerExceededCapacity(address) if address == signer.address()),
            "{error:?}"
        );
        assert_eq!(pool.validity_pool_occupancy().0, 3);
    }

    #[tokio::test]
    async fn validity_pool_account_slots_allow_one_lane_head_per_sender() {
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_account_slots(2));
        let signer = funded_signer(&client);
        let (lane_a, lane_b) = (U256::from(3), U256::from(4));
        add(&pool, validity_base_tx(&signer, lane_a, 1, 1_000)).await;
        add(&pool, validity_base_tx(&signer, lane_b, 1, 1_000)).await;
        let head_a = add(&pool, validity_base_tx(&signer, lane_a, 0, 1_000)).await;

        let error = add_err(&pool, validity_base_tx(&signer, lane_b, 0, 1_000)).await;
        assert!(
            matches!(error, PoolErrorKind::SpammerExceededCapacity(address) if address == signer.address()),
            "{error:?}"
        );
        commit_block(&pool, 1, Vec::new(), Vec::new());
        assert_store(&pool, head_a, PoolStore::Validity);
        let error = add_err(&pool, validity_base_tx(&signer, lane_b, 0, 1_001)).await;
        assert!(
            matches!(error, PoolErrorKind::SpammerExceededCapacity(address) if address == signer.address()),
            "{error:?}"
        );
        assert_eq!(pool.validity_pool_occupancy().0, 3);
    }

    #[tokio::test]
    async fn validity_pool_account_slots_count_cross_store_head_inserts() {
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_account_slots(2));
        let signer = funded_signer(&client);
        let (lane_a, lane_b) = (U256::from(3), U256::from(4));
        let sidecar_b0 = add(&pool, self_paid_eoa_base_tx(&signer, lane_b, 0, 0, 1_000)).await;
        add(&pool, validity_base_tx(&signer, lane_b, 1, 1_000)).await;
        add(&pool, validity_base_tx(&signer, lane_a, 1, 1_000)).await;
        add(&pool, validity_base_tx(&signer, lane_a, 0, 1_000)).await;

        let error = add_err(&pool, validity_base_tx(&signer, lane_b, 0, 1_100)).await;
        assert!(
            matches!(error, PoolErrorKind::SpammerExceededCapacity(address) if address == signer.address()),
            "{error:?}"
        );
        assert_store(&pool, sidecar_b0, PoolStore::Sidecar);
        assert_eq!(pool.validity_pool_occupancy().0, 3);
    }

    #[tokio::test]
    async fn validity_pool_account_slots_bound_repeated_cross_store_inserts() {
        let (pool, client) = build_integration_pool();
        let pool =
            pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_account_slots(2));
        let signer = funded_signer(&client);
        let (lane_a, lane_b) = (U256::from(3), U256::from(4));
        add(&pool, validity_base_tx(&signer, lane_a, 5, 1_000)).await;
        add(&pool, validity_base_tx(&signer, lane_b, 5, 1_000)).await;
        add(&pool, self_paid_eoa_base_tx(&signer, lane_a, 0, 0, 1_000)).await;
        add(&pool, self_paid_eoa_base_tx(&signer, lane_a, 1, 0, 1_000)).await;
        let inserted = add(&pool, validity_base_tx(&signer, lane_a, 1, 2_000)).await;
        assert_store(&pool, inserted, PoolStore::Validity);
        assert_eq!(pool.validity_pool_occupancy().0, 3);

        let error = add_err(&pool, validity_base_tx(&signer, lane_a, 0, 2_000)).await;
        assert!(
            matches!(error, PoolErrorKind::SpammerExceededCapacity(address) if address == signer.address()),
            "{error:?}"
        );
        assert_eq!(pool.validity_pool_occupancy().0, 3);
    }

    #[tokio::test]
    async fn validity_lanes_behind_an_unexecutable_sidecar_head_are_evicted_first() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let attacker = funded_signer(&client);
        let channel = U256::from(1);
        let head = add(&pool, self_paid_eoa_base_tx(&attacker, channel, 0, 0, 7)).await;
        let spam1 = add(&pool, validity_base_tx(&attacker, channel, 1, 1_000_000)).await;
        let spam2 = add(&pool, validity_base_tx(&attacker, channel, 2, 1_000_000)).await;
        assert!(is_pending(&pool, spam2), "the sidecar head makes the lane executable");

        let honest = add(&pool, validity_base_tx(&funded_signer(&client), channel, 0, 1_000)).await;

        assert_store(&pool, honest, PoolStore::Validity);
        assert_gone(&pool, spam2);
        assert_store(&pool, spam1, PoolStore::Validity);
        assert_store(&pool, head, PoolStore::Sidecar);
    }

    #[tokio::test]
    async fn validity_lanes_behind_a_zero_tip_standard_run_are_evicted_first() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let idle = funded_signer(&client);
        // Its inflated fee cap tips nothing, so the builder never picks it while blocks are full.
        let head = add(&pool, signed_1559_with_fees(&idle, 0, 1_000_000, 0)).await;
        let behind_idle = add(&pool, validity_1559(&idle, 1, 1_000_000)).await;
        assert!(is_pending(&pool, behind_idle), "the standard head makes the lane executable");

        let tipping = add(&pool, validity_1559(&funded_signer(&client), 0, 2_000)).await;

        assert_store(&pool, tipping, PoolStore::Validity);
        assert_gone(&pool, behind_idle);
        assert!(in_protocol_pool(&pool, head));
    }

    #[tokio::test]
    async fn a_validity_lane_is_re_ranked_when_the_sidecar_run_in_front_loses_its_tip_backing() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let tipper = signer();
        let balance = U256::from(100) * tipping_fees();
        client.add_account(tipper.address(), ExtendedAccount::new(0, balance));
        // The balance backs the head's tip, so the lane behind it bids its own 2_000.
        let head =
            tipping_channel_base_tx(&tipper, None, 0, balance - U256::from(50) * tipping_fees());
        let head = add(&pool, head).await;
        let behind_head = tipping_base_tx_with_fees(
            &tipper,
            None,
            TIPPING_NONCE_KEY,
            1,
            0,
            U256::ZERO,
            (2_000, 2_000),
        )
        .with_validity_predicates(expiry_predicates());
        let behind_head = add(&pool, behind_head).await;
        assert!(is_pending(&pool, behind_head), "the sidecar head makes the lane executable");

        // A nonce-free tip over-commits the balance: the head now tips nothing.
        add(&pool, tipping_nonce_free_base_tx(&tipper, 0, U256::from(49) * tipping_fees())).await;
        let honest = add(&pool, validity_1559(&funded_signer(&client), 0, 1_500)).await;

        assert_store(&pool, honest, PoolStore::Validity);
        assert_gone(&pool, behind_head);
        assert_store(&pool, head, PoolStore::Sidecar);
    }

    fn sized_self_paid_eoa_base_tx(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce_sequence: u64,
        max_fee_per_gas: u128,
        metadata_len: usize,
    ) -> BasePooledTransaction {
        let tx = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key,
            nonce_sequence,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: max_fee_per_gas,
            max_fee_per_gas,
            gas_limit: 1_000_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::from(vec![0u8; metadata_len]),
            payer: None,
        };
        sign_eoa_base_tx(signer, tx)
    }

    #[tokio::test]
    async fn discarded_sidecar_replacement_re_anchors_validity_lane() {
        let filler_a = signer();
        let filler_b = signer();
        let sender_a = signer();
        let sender_b = signer();
        let sender_c = signer();
        let channel = U256::from(7);
        let lane = (sender_a.address(), channel);

        let filler_tx_a = sized_self_paid_eoa_base_tx(&filler_a, channel, 0, 10_000, 4_096);
        let filler_tx_b = sized_self_paid_eoa_base_tx(&filler_b, channel, 0, 10_000, 4_096);
        let incumbent_tx = sized_self_paid_eoa_base_tx(&sender_a, channel, 0, 5_000, 0);
        let oversized_replacement =
            sized_self_paid_eoa_base_tx(&sender_a, channel, 0, 6_000, 4_096);
        let sidecar_byte_limit =
            filler_tx_a.size() + filler_tx_b.size() + incumbent_tx.size() + 2_048;
        assert!(
            filler_tx_a.size() + filler_tx_b.size() + oversized_replacement.size()
                > sidecar_byte_limit,
            "oversized replacement must exceed the sidecar byte cap"
        );

        let config = PoolConfig {
            pending_limit: SubPoolLimit::new(100, sidecar_byte_limit),
            ..PoolConfig::default()
        };
        let (pool, client) = build_integration_pool_with_config(config);
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        for account in [&filler_a, &filler_b, &sender_a, &sender_b, &sender_c] {
            fund(&client, account.address());
        }

        add(&pool, filler_tx_a).await;
        add(&pool, filler_tx_b).await;
        let head = add(&pool, incumbent_tx).await;
        let behind_head = add(&pool, validity_base_tx(&sender_a, channel, 1, 5_000)).await;
        let executable_b = add(&pool, validity_1559(&sender_b, 0, 3_000)).await;
        assert!(is_pending(&pool, behind_head), "sidecar head makes the validity lane executable");
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane).map(|c| c.next_nonce), Some(1));

        let error = add_err(&pool, oversized_replacement).await;
        assert!(matches!(error, PoolErrorKind::DiscardedOnInsert), "{error:?}");
        assert_gone(&pool, head);
        assert!(is_queued(&pool, behind_head), "discarded replacement must re-anchor the lane");
        assert!(!is_pending(&pool, behind_head));
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane), Some(LaneCursor::at(0)));
        assert!(!pool.validity.pool.read().is_shared_lane(&lane));

        let executable_c = add(&pool, validity_1559(&sender_c, 0, 4_000)).await;
        assert_store(&pool, executable_c, PoolStore::Validity);
        assert_store(&pool, executable_b, PoolStore::Validity);
        assert_gone(&pool, behind_head);
    }

    #[tokio::test]
    async fn discarded_protocol_replacement_re_anchors_validity_lane() {
        let filler_a = signer();
        let filler_b = signer();
        let sender_a = signer();
        let sender_b = signer();
        let sender_c = signer();
        let lane = (sender_a.address(), U256::ZERO);

        let filler_tx_a = sized_self_paid_eoa_base_tx(&filler_a, U256::ZERO, 0, 10_000, 4_096);
        let filler_tx_b = sized_self_paid_eoa_base_tx(&filler_b, U256::ZERO, 0, 10_000, 4_096);
        let incumbent_tx = sized_self_paid_eoa_base_tx(&sender_a, U256::ZERO, 0, 5_000, 0);
        let oversized_replacement =
            sized_self_paid_eoa_base_tx(&sender_a, U256::ZERO, 0, 6_000, 4_096);
        let pending_byte_limit =
            filler_tx_a.size() + filler_tx_b.size() + incumbent_tx.size() + 2_048;
        assert!(
            filler_tx_a.size() + filler_tx_b.size() + oversized_replacement.size()
                > pending_byte_limit,
            "oversized replacement must exceed the protocol pending byte cap"
        );

        let config = PoolConfig {
            pending_limit: SubPoolLimit::new(100, pending_byte_limit),
            ..PoolConfig::default()
        };
        let (pool, client) = build_integration_pool_with_config(config);
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        for account in [&filler_a, &filler_b, &sender_a, &sender_b, &sender_c] {
            fund(&client, account.address());
        }

        add(&pool, filler_tx_a).await;
        add(&pool, filler_tx_b).await;
        let head = add(&pool, incumbent_tx).await;
        assert!(pool.guard.read().contains(&head));
        let behind_head = add(&pool, validity_1559(&sender_a, 1, 5_000)).await;
        let executable_b = add(&pool, validity_1559(&sender_b, 0, 3_000)).await;
        assert!(is_pending(&pool, behind_head), "protocol head makes the validity lane executable");
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane).map(|c| c.next_nonce), Some(1));

        let error = add_err(&pool, oversized_replacement).await;
        assert!(matches!(error, PoolErrorKind::DiscardedOnInsert), "{error:?}");
        assert_gone(&pool, head);
        assert!(is_queued(&pool, behind_head), "discarded replacement must re-anchor the lane");
        assert!(!is_pending(&pool, behind_head));
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane), Some(LaneCursor::at(0)));
        assert!(!pool.validity.pool.read().is_shared_lane(&lane));

        let executable_c = add(&pool, validity_1559(&sender_c, 0, 4_000)).await;
        assert_store(&pool, executable_c, PoolStore::Validity);
        assert_store(&pool, executable_b, PoolStore::Validity);
        assert_gone(&pool, behind_head);
    }

    #[tokio::test]
    async fn discarded_sidecar_insert_re_anchors_other_evicted_validity_lane() {
        let filler = signer();
        let other = signer();
        let newcomer_sender = signer();
        let channel = U256::from(8);
        let other_lane = (other.address(), channel);

        let filler_tx = sized_self_paid_eoa_base_tx(&filler, channel, 0, 10_000, 4_096);
        let other_head = sized_self_paid_eoa_base_tx(&other, channel, 0, 4_000, 0);
        let oversized_newcomer =
            sized_self_paid_eoa_base_tx(&newcomer_sender, channel, 0, 5_000, 4_096);
        let sidecar_byte_limit = filler_tx.size() + other_head.size() + 2_048;
        assert!(filler_tx.size() + oversized_newcomer.size() > sidecar_byte_limit);

        let config = PoolConfig {
            pending_limit: SubPoolLimit::new(100, sidecar_byte_limit),
            ..PoolConfig::default()
        };
        let (pool, client) = build_integration_pool_with_config(config);
        for account in [&filler, &other, &newcomer_sender] {
            fund(&client, account.address());
        }

        add(&pool, filler_tx).await;
        let head = add(&pool, other_head).await;
        let behind_head = add(&pool, validity_base_tx(&other, channel, 1, 5_000)).await;
        assert!(is_pending(&pool, behind_head));

        let error = add_err(&pool, oversized_newcomer).await;
        assert!(matches!(error, PoolErrorKind::DiscardedOnInsert), "{error:?}");
        assert_gone(&pool, head);
        assert!(is_queued(&pool, behind_head));
        assert!(!is_pending(&pool, behind_head));
        assert_eq!(pool.validity.pool.read().lane_cursor(&other_lane), Some(LaneCursor::at(0)));
        assert!(!pool.validity.pool.read().is_shared_lane(&other_lane));
    }

    #[tokio::test]
    async fn validity_pool_eviction_drops_the_block_expiry_entry() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let mut previous = None;
        for fee in 1..=5u128 {
            let signer = funded_signer(&client);
            let hash = add(&pool, validity_1559(&signer, 0, fee * 1_000)).await;
            if let Some(previous) = previous {
                assert_gone(&pool, previous);
            }
            previous = Some(hash);
            assert_eq!(pool.validity_pool_occupancy().0, 1);
            assert_eq!(pool.block_expiry.read().len(), 1, "evicted entries leave the index");
        }

        // A newcomer discarded on insert leaves no entry behind either.
        let cheap_signer = funded_signer(&client);
        let error = add_err(&pool, validity_1559(&cheap_signer, 0, 500)).await;
        assert!(matches!(error, PoolErrorKind::DiscardedOnInsert), "{error:?}");
        assert_eq!(pool.block_expiry.read().len(), 1);
    }

    #[tokio::test]
    async fn block_expiry_frees_the_validity_pool_slot() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity = signed_1559(&signer, 0).with_validity_predicates(vec![
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(5),
            },
        ]);
        let validity_hash = *validity.hash();
        let mut events = pool
            .add_transaction_and_subscribe(TransactionOrigin::External, validity)
            .await
            .unwrap();
        assert!(matches!(events.next().await, Some(TransactionEvent::Pending)));
        assert_store(&pool, validity_hash, PoolStore::Validity);
        assert_eq!(pool.block_expiry.read().len(), 1);

        commit_block(&pool, 4, Vec::new(), Vec::new());
        assert_store(&pool, validity_hash, PoolStore::Validity);
        commit_block(&pool, 5, Vec::new(), Vec::new());
        assert!(matches!(events.next().await, Some(TransactionEvent::Discarded)));
        assert_gone(&pool, validity_hash);
        assert_eq!(pool.block_expiry.read().len(), 0);
        assert_eq!(pool.validity_pool_occupancy(), (0, 0));

        // The freed slot admits a distinct unbumped standard transaction.
        let standard = add(&pool, signed_1559_with_fees(&signer, 0, 2_000, 0)).await;
        assert_store(&pool, standard, PoolStore::Protocol);
    }

    #[tokio::test]
    async fn account_nonce_state_diff_advances_the_validity_lane() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;

        let removed = pool.apply_state_diff(&[AccountStateDiff {
            address: signer.address(),
            nonce: Some(1),
            ..Default::default()
        }]);
        assert_eq!(removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(), vec![validity0]);
        assert_gone(&pool, validity0);
        assert!(is_pending(&pool, validity1));
        assert_eq!(
            pool.validity.pool.read().lane_cursor(&(signer.address(), U256::ZERO)),
            Some(LaneCursor::at(1))
        );
    }

    #[tokio::test]
    async fn a_balance_drop_removes_validity_transactions_the_sender_can_no_longer_pay() {
        let (pool, client) = build_integration_pool();
        let drained = funded_signer(&client);
        let funded = funded_signer(&client);
        let unaffordable = add(&pool, validity_1559(&drained, 0, 1_000)).await;
        let affordable = add(&pool, validity_1559(&funded, 0, 1_000)).await;
        let cost = *pool.get(&unaffordable).unwrap().transaction.cost();

        let removed = pool.apply_state_diff(&[
            AccountStateDiff {
                address: drained.address(),
                balance: Some(cost - U256::from(1)),
                ..Default::default()
            },
            AccountStateDiff {
                address: funded.address(),
                balance: Some(cost),
                ..Default::default()
            },
        ]);

        assert_eq!(removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(), vec![unaffordable]);
        assert_gone(&pool, unaffordable);
        assert_store(&pool, affordable, PoolStore::Validity);

        set_balance(&pool, funded.address(), cost - U256::from(1));
        assert_gone(&pool, affordable);
        assert_eq!(pool.validity_pool_occupancy(), (0, 0));
    }

    #[tokio::test]
    async fn a_validity_admission_rejects_a_sender_drained_during_validation() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let resident = add(&pool, validity_1559(&funded_signer(&client), 0, 1_000)).await;
        let drained = funded_signer(&client);
        // Outbids the resident, so admitting it would evict the resident from the full store.
        let transaction = validity_1559(&drained, 0, 2_000);
        let hash = *transaction.hash();
        let cost = *transaction.cost();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        pool.apply_state_diff(&[AccountStateDiff {
            address: drained.address(),
            balance: Some(cost - U256::from(1)),
            ..Default::default()
        }]);
        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Validity,
                validated,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("the drained sender can no longer pay");

        assert!(error.to_string().contains("sender balance may have changed during validation"));
        assert_gone(&pool, hash);
        assert_store(&pool, resident, PoolStore::Validity);
    }

    #[tokio::test]
    async fn a_validity_admission_ignores_balance_updates_for_other_accounts() {
        let (pool, client) = build_integration_pool();
        let sender = funded_signer(&client);
        let transaction = validity_1559(&sender, 0, 1_000);
        let hash = *transaction.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        set_balance(&pool, Address::repeat_byte(0x42), U256::ZERO);
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect("the sender's balance did not change");

        assert_store(&pool, hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn a_validity_admission_spanning_more_than_the_retained_balance_batches_is_rejected() {
        let (pool, client) = build_integration_pool();
        let admit_after = |batches: usize| {
            let pool = &pool;
            let transaction = validity_1559(&funded_signer(&client), 0, 1_000);
            async move {
                let hash = *transaction.hash();
                let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
                let validated = pool
                    .validator()
                    .validate_transaction(TransactionOrigin::External, transaction)
                    .await;
                for _ in 0..batches {
                    set_balance(pool, Address::repeat_byte(0x42), U256::ZERO);
                }
                let result = pool.add_validated_lane_transaction(
                    PoolStore::Validity,
                    validated,
                    TransactionOrigin::External,
                    snapshot,
                );
                (hash, result)
            }
        };

        let (kept, result) = admit_after(RECENT_BALANCE_BATCHES).await;
        result.expect("every batch since validation is still retained");
        assert_store(&pool, kept, PoolStore::Validity);

        let (rejected, result) = admit_after(RECENT_BALANCE_BATCHES + 1).await;
        result.expect_err("the sender's balance is unknown once a batch ages out");
        assert_gone(&pool, rejected);
    }

    #[rstest::rstest]
    #[case::first_transaction(false)]
    #[case::pooled_sender(true)]
    #[tokio::test]
    async fn a_validity_admission_spanning_a_feed_gap_is_rejected(#[case] pooled: bool) {
        let (pool, client) = build_integration_pool();
        let sender = funded_signer(&client);
        if pooled {
            add(&pool, validity_1559(&sender, 0, 1_000)).await;
        }
        let transaction = validity_1559(&sender, u64::from(pooled), 1_000);
        let hash = *transaction.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        pool.invalidate_all_tracked_transactions(InvalidationCause::FeedGap);
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect_err("balance updates may have been missed during validation");

        assert_gone(&pool, hash);
    }

    #[tokio::test]
    async fn a_validity_admission_keeps_a_sender_still_affordable_after_a_balance_drop() {
        let (pool, client) = build_integration_pool();
        let sender = funded_signer(&client);
        let pooled = add(&pool, validity_1559(&sender, 0, 1_000)).await;
        let transaction = validity_1559(&sender, 1, 1_000);
        let hash = *transaction.hash();
        let cost = *transaction.cost();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        pool.apply_state_diff(&[AccountStateDiff {
            address: sender.address(),
            balance: Some(cost),
            ..Default::default()
        }]);
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect("the recorded balance still covers the cost");

        assert_store(&pool, pooled, PoolStore::Validity);
        assert_store(&pool, hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn a_rejected_validity_replacement_restores_the_incumbent() {
        let (pool, client) = build_integration_pool();
        let sender = funded_signer(&client);
        let incumbent = add(&pool, validity_1559(&sender, 0, 1_000)).await;
        let incumbent_cost = *pool.get(&incumbent).unwrap().transaction.cost();
        let replacement = validity_1559(&sender, 0, 2_000);
        let hash = *replacement.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, replacement).await;

        // Still covers the incumbent, but not its fee bump.
        set_balance(&pool, sender.address(), incumbent_cost);
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect_err("the sender can no longer pay for the replacement");

        assert_gone(&pool, hash);
        assert_store(&pool, incumbent, PoolStore::Validity);
        assert!(is_pending(&pool, incumbent));
    }

    #[tokio::test]
    async fn a_reorg_balance_drop_removes_unaffordable_validity_transactions() {
        let (pool, client) = build_integration_pool();
        let drained = funded_signer(&client);
        let refunded = funded_signer(&client);
        let unaffordable = add(&pool, validity_1559(&drained, 0, 1_000)).await;
        let affordable = add(&pool, validity_1559(&refunded, 0, 1_000)).await;
        let cost = *pool.get(&unaffordable).unwrap().transaction.cost();
        client.add_account(drained.address(), ExtendedAccount::new(0, cost - U256::from(1)));
        client.add_account(refunded.address(), ExtendedAccount::new(0, cost));

        // The update was loaded before a newer block reached the latest state,
        // so its balances are the reverse of the current ones. The new branch
        // leaves both nonces unchanged.
        canonical_update(
            &pool,
            1,
            vec![
                ChangedAccount { address: drained.address(), nonce: 0, balance: cost },
                ChangedAccount {
                    address: refunded.address(),
                    nonce: 0,
                    balance: cost - U256::from(1),
                },
            ],
            vec![],
            PoolUpdateKind::Reorg,
        );

        assert_gone(&pool, unaffordable);
        assert_store(&pool, affordable, PoolStore::Validity);
    }

    #[tokio::test]
    async fn a_reorg_treats_an_account_missing_from_the_latest_state_as_empty() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        client.accounts.lock().remove(&signer.address());

        canonical_update(
            &pool,
            1,
            vec![account_at(signer.address(), 0)],
            vec![],
            PoolUpdateKind::Reorg,
        );

        assert_gone(&pool, hash);
    }

    #[tokio::test]
    async fn a_validity_transaction_mined_by_a_reorg_emits_mined() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let transaction = validity_1559(&signer, 0, 1_000);
        let hash = *transaction.hash();
        let cost = *transaction.cost();
        let mut events = pool
            .add_transaction_and_subscribe(TransactionOrigin::External, transaction)
            .await
            .unwrap();
        assert!(matches!(events.next().await, Some(TransactionEvent::Pending)));

        // Paying for the mined transaction leaves less than its cost.
        client.add_account(signer.address(), ExtendedAccount::new(1, cost - U256::from(1)));
        let block_hash = canonical_update(
            &pool,
            1,
            vec![ChangedAccount {
                address: signer.address(),
                nonce: 1,
                balance: cost - U256::from(1),
            }],
            vec![hash],
            PoolUpdateKind::Reorg,
        );

        assert!(
            matches!(events.next().await, Some(TransactionEvent::Mined(mined)) if mined == block_hash)
        );
        assert_gone(&pool, hash);
    }

    #[tokio::test]
    async fn a_validity_admission_rejects_a_sender_drained_by_a_reorg_during_validation() {
        let (pool, client) = build_integration_pool();
        let drained = funded_signer(&client);
        let transaction = validity_1559(&drained, 0, 1_000);
        let hash = *transaction.hash();
        let cost = *transaction.cost();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        client.add_account(drained.address(), ExtendedAccount::new(0, cost - U256::from(1)));
        canonical_update(
            &pool,
            1,
            vec![ChangedAccount {
                address: drained.address(),
                nonce: 0,
                balance: cost - U256::from(1),
            }],
            vec![],
            PoolUpdateKind::Reorg,
        );
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect_err("the reorg drained the sender");

        assert_gone(&pool, hash);
    }

    #[tokio::test]
    async fn a_drift_reload_cannot_restore_a_balance_a_newer_block_drained() {
        let (pool, client) = build_integration_pool();
        let drained = funded_signer(&client);
        let transaction = validity_1559(&drained, 0, 1_000);
        let hash = *transaction.hash();
        let cost = *transaction.cost();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        client.add_account(drained.address(), ExtendedAccount::new(0, cost - U256::from(1)));
        pool.apply_state_diff(&[AccountStateDiff {
            address: drained.address(),
            balance: Some(cost - U256::from(1)),
            ..Default::default()
        }]);
        // Loaded before the block above, so it still carries the funded balance.
        pool.update_accounts(vec![account_at(drained.address(), 0)]);
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect_err("the newer block drained the sender");

        assert_gone(&pool, hash);
    }

    #[tokio::test]
    async fn a_failed_balance_read_still_removes_unaffordable_transactions_and_rejects_admissions()
    {
        let (pool, client) = build_integration_pool();
        let drained = funded_signer(&client);
        let pooled = validity_1559(&drained, 0, 1_000);
        let pooled_cost = *pooled.cost();
        let pooled = add(&pool, pooled).await;
        let transaction = validity_1559(&funded_signer(&client), 0, 1_000);
        let hash = *transaction.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        client.set_snap_state_reads_fail(true);
        pool.update_accounts(vec![ChangedAccount {
            address: drained.address(),
            nonce: 0,
            balance: pooled_cost - U256::from(1),
        }]);
        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Validity,
                validated,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("no balance is known after the failed read");

        assert!(error.to_string().contains("sender balance may have changed during validation"));
        assert_gone(&pool, pooled);
        assert_gone(&pool, hash);
    }

    #[tokio::test]
    async fn a_sponsored_validity_transaction_is_bounded_by_its_payer_not_its_sender() {
        let (pool, client) = build_integration_pool();
        let [sender, payer] = std::array::from_fn(|_| funded_signer(&client));
        let tip = tipping_fees();
        let transaction = tipping_eoa_base_tx(&sender, Some(&payer), 0, tip)
            .with_validity_predicates(expiry_predicates());
        let hash = *transaction.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        // The sender can no longer back its tip, but the payer still covers the fees.
        set_balance(&pool, sender.address(), tip - U256::from(1));
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect("the sender's balance does not bound a sponsored transaction");
        assert_store(&pool, hash, PoolStore::Validity);

        set_balance(&pool, sender.address(), U256::ZERO);
        assert_store(&pool, hash, PoolStore::Validity);

        set_balance(&pool, payer.address(), U256::from(1));
        assert_gone(&pool, hash);
    }

    #[tokio::test]
    async fn update_accounts_re_anchors_validity_lanes_to_the_new_nonce() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        let standard2 = add(&pool, signed_1559(&signer, 2)).await;
        assert!(is_queued(&pool, standard2));

        pool.update_accounts(vec![account_at(signer.address(), 1)]);
        assert_gone(&pool, validity0);
        assert!(is_pending(&pool, validity1));
        assert!(is_queued(&pool, standard2));

        pool.update_accounts(vec![account_at(signer.address(), 2)]);
        assert_gone(&pool, validity1);
        assert_eq!(best_hashes(&pool), vec![standard2]);
        assert_eq!(pool.validity_pool_occupancy(), (0, 0));
    }

    #[tokio::test]
    async fn remove_transactions_by_sender_clears_every_store() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let other = funded_signer(&client);
        let standard = add(&pool, signed_1559(&signer, 0)).await;
        let validity = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        let channel_validity = add(&pool, validity_base_tx(&signer, U256::from(9), 0, 1_000)).await;
        let sidecar = add(&pool, self_paid_eoa_base_tx(&signer, U256::from(8), 0, 0, 1_000)).await;
        let others_validity = add(&pool, validity_1559(&other, 0, 1_000)).await;

        let removed: HashSet<_> = pool
            .remove_transactions_by_sender(signer.address())
            .iter()
            .map(|tx| *tx.hash())
            .collect();
        assert_eq!(removed, HashSet::from([standard, validity, channel_validity, sidecar]));
        for hash in [standard, validity, channel_validity, sidecar] {
            assert_gone(&pool, hash);
        }
        assert_store(&pool, others_validity, PoolStore::Validity);
        assert_eq!(pool.validity_pool_occupancy().0, 1);
    }

    #[tokio::test]
    async fn best_transactions_merge_ranks_across_stores_and_parks_invalid_lanes() {
        let (pool, client) = build_integration_pool();
        let standard_signer = funded_signer(&client);
        let validity_signer = funded_signer(&client);
        let cheap_standard = add(&pool, signed_1559_with_fees(&standard_signer, 0, 1_000, 1)).await;
        let rich_validity = add(&pool, validity_1559(&validity_signer, 0, 1_000)).await;
        let validity_successor = add(&pool, validity_1559(&validity_signer, 1, 1_000)).await;
        // `validity_1559` carries no priority fee, so the ordering ranks it below
        // a tipping standard transaction only when the tip is higher.
        let tipping_standard =
            add(&pool, signed_1559_with_fees(&standard_signer, 1, 1_000, 500)).await;

        let order = best_hashes(&pool);
        assert_eq!(order.len(), 4);
        assert!(
            order.iter().position(|hash| *hash == cheap_standard)
                < order.iter().position(|hash| *hash == tipping_standard),
            "nonce order within a sender is preserved: {order:?}"
        );
        assert!(
            order.iter().position(|hash| *hash == rich_validity)
                < order.iter().position(|hash| *hash == validity_successor)
        );

        // Marking a validity transaction invalid parks the rest of its lane.
        let mut best = pool.best_transactions();
        let mut yielded = Vec::new();
        while let Some(transaction) = best.next() {
            if *transaction.hash() == rich_validity {
                best.mark_invalid(
                    &transaction,
                    InvalidPoolTransactionError::Consensus(
                        reth_primitives_traits::transaction::error::InvalidTransactionError::TxTypeNotSupported,
                    ),
                );
            }
            yielded.push(*transaction.hash());
        }
        assert!(yielded.contains(&rich_validity));
        assert!(!yielded.contains(&validity_successor));
        assert!(yielded.contains(&cheap_standard) && yielded.contains(&tipping_standard));
    }

    /// The builder walks the pool as it stood when the build started: a
    /// transaction that arrives mid-build waits for the next build in every
    /// store, however much it outbids what the snapshot holds.
    #[tokio::test]
    async fn parking_iterator_snapshots_every_store_at_build_start() {
        let (pool, client) = build_integration_pool();
        let signers: [_; 6] = std::array::from_fn(|_| funded_signer(&client));
        let resident = HashSet::from([
            add(&pool, signed_1559_with_fees(&signers[0], 0, 1_000, 1)).await,
            add(&pool, validity_1559(&signers[1], 0, 1_000)).await,
            add(&pool, self_paid_eoa_base_tx(&signers[2], U256::from(7), 0, 0, 1_000)).await,
        ]);
        let attributes = BestTransactionsAttributes::new(0, None);

        let mut build = pool.best_transactions_with_attributes_and_parking(attributes, None);
        let late = [
            add(&pool, signed_1559_with_fees(&signers[3], 0, 1_000, 900)).await,
            add(
                &pool,
                signed_1559_with_fees(&signers[4], 0, 1_000, 900)
                    .with_validity_predicates(expiry_predicates()),
            )
            .await,
            add(&pool, self_paid_eoa_base_tx(&signers[5], U256::from(7), 0, 0, 1_000)).await,
        ];
        for (hash, store) in
            late.into_iter().zip([PoolStore::Protocol, PoolStore::Validity, PoolStore::Sidecar])
        {
            assert_store(&pool, hash, store);
        }

        let yielded: HashSet<_> =
            std::iter::from_fn(|| build.next()).map(|transaction| *transaction.hash()).collect();
        assert_eq!(yielded, resident, "mid-build arrivals must not join the build");

        let next: HashSet<_> = pool
            .best_transactions_with_attributes_and_parking(attributes, None)
            .map(|transaction| *transaction.hash())
            .collect();
        assert_eq!(next, resident.into_iter().chain(late).collect(), "the next build takes them");
    }

    /// The reviewer's case: a validity successor that outbids the standard
    /// transaction in front of it must still come out behind it.
    #[tokio::test]
    async fn validity_successor_outbidding_the_standard_run_waits_for_it() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let other = funded_signer(&client);
        let standard0 = add(&pool, signed_1559_with_fees(&signer, 0, 1_000, 1)).await;
        let rich_validity1 = add(
            &pool,
            signed_1559_with_fees(&signer, 1, 1_000, 900)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        let rich_validity2 = add(
            &pool,
            signed_1559_with_fees(&signer, 2, 1_000, 800)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        let unrelated = add(&pool, signed_1559_with_fees(&other, 0, 1_000, 500)).await;
        assert!(is_pending(&pool, rich_validity1) && is_pending(&pool, rich_validity2));

        // Priority alone would rank the validity transactions first.
        assert_eq!(
            best_hashes(&pool),
            vec![unrelated, standard0, rich_validity1, rich_validity2],
            "the standard predecessor is released before its validity successors"
        );

        // Once the builder drops the standard predecessor, its successors stay parked.
        let mut best = pool.best_transactions();
        let mut yielded = Vec::new();
        while let Some(transaction) = best.next() {
            if *transaction.hash() == standard0 {
                best.mark_invalid(&transaction, InvalidPoolTransactionError::Underpriced);
            }
            yielded.push(*transaction.hash());
        }
        assert_eq!(yielded, vec![unrelated, standard0]);

        // Lanes anchored at canonical state need no predecessor and keep their own order.
        pool.remove_transactions(vec![standard0]);
        let validity0 = add(
            &pool,
            signed_1559_with_fees(&signer, 0, 1_000, 1)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        assert_eq!(best_hashes(&pool), vec![unrelated, validity0, rich_validity1, rich_validity2]);
    }

    /// The builder's case: a predicate-delayed validity transaction must not
    /// keep the user's standard successors out of the block once it executes.
    #[tokio::test]
    async fn standard_descendants_behind_a_validity_run_are_released_after_it() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let other = funded_signer(&client);
        let validity0 = add(
            &pool,
            signed_1559_with_fees(&signer, 0, 1_000, 100)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 1_000, 900)).await;
        let standard2 = add(&pool, signed_1559_with_fees(&signer, 2, 1_000, 950)).await;
        // Nonce 3 is missing: nonce 4 is not part of the bridged run.
        let standard4 = add(&pool, signed_1559_with_fees(&signer, 4, 1_000, 999)).await;
        let unrelated = add(&pool, signed_1559_with_fees(&other, 0, 1_000, 500)).await;
        assert!(is_queued(&pool, standard1) && is_queued(&pool, standard2));

        assert_eq!(best_hashes(&pool), vec![unrelated, validity0]);
        assert_eq!(builder_best_hashes(&pool), vec![unrelated, validity0, standard1, standard2]);

        // A dropped validity head takes its standard descendants with it.
        let mut best = pool.best_transactions_with_attributes_and_parking(
            BestTransactionsAttributes::new(0, None),
            None,
        );
        let mut yielded = Vec::new();
        while let Some(transaction) = best.next() {
            if *transaction.hash() == validity0 {
                best.mark_invalid(&transaction, InvalidPoolTransactionError::Underpriced);
            } else {
                best.mark_committed(&transaction);
            }
            yielded.push(*transaction.hash());
        }
        assert_eq!(yielded, vec![unrelated, validity0]);

        // A validity run that is itself gapped releases nothing behind it.
        pool.remove_transactions(vec![validity0]);
        let validity3 = add(&pool, validity_1559(&signer, 3, 1_000)).await;
        assert!(is_queued(&pool, validity3) && is_queued(&pool, standard4));
        assert_eq!(builder_best_hashes(&pool), vec![unrelated]);
    }

    /// Forwarding readers take the plain `best_transactions()` snapshot and cannot
    /// evaluate a validity head's predicates. The merge must therefore not release
    /// standard runs queued behind unevaluated validity heads there; the builder's
    /// parking snapshot still bridges them once the head is yielded.
    #[tokio::test]
    async fn plain_best_transactions_hold_back_standard_runs_behind_validity_heads() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let other = funded_signer(&client);
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let standard1 = add(&pool, signed_1559(&signer, 1)).await;
        let standard2 = add(&pool, signed_1559(&signer, 2)).await;
        let unrelated = add(&pool, signed_1559_with_fees(&other, 0, 1_000, 500)).await;
        assert!(is_queued(&pool, standard1) && is_queued(&pool, standard2));

        // Plain snapshot: the head is present, its queued run is not.
        assert_eq!(best_hashes(&pool), vec![validity0, unrelated]);

        // The builder's parking snapshot still bridges the run behind the head.
        assert_eq!(builder_best_hashes(&pool), vec![validity0, unrelated, standard1, standard2]);

        // Once the head lands, the run becomes pending and is released normally.
        commit_block(&pool, 1, vec![account_at(signer.address(), 1)], vec![validity0]);
        assert_eq!(best_hashes(&pool), vec![unrelated, standard1, standard2]);
    }

    /// The same hold applies to a Base nonce channel whose standard successors
    /// are queued behind an unevaluated validity head in the sidecar store.
    #[tokio::test]
    async fn plain_best_transactions_hold_back_sidecar_runs_behind_validity_heads() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let channel = U256::from(3);
        let validity0 = add(&pool, validity_base_tx(&signer, channel, 0, 1_000)).await;
        let standard1 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 1, 0, 1_000)).await;
        let standard2 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 2, 0, 1_000)).await;
        assert!(is_queued(&pool, standard1) && is_queued(&pool, standard2));

        assert_eq!(best_hashes(&pool), vec![validity0]);

        assert_eq!(builder_best_hashes(&pool), vec![validity0, standard1, standard2]);
    }

    /// A build reads a bridged run only as far as it yields: creating the
    /// iterator holds none of the run, and a descendant admitted mid-build
    /// waits for the next build.
    #[tokio::test]
    async fn best_transactions_snapshot_does_not_hold_unreached_bridged_runs() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let mut run = Vec::new();
        for nonce in 1..=8 {
            run.push(add(&pool, signed_1559(&signer, nonce)).await);
        }
        let queued: Vec<_> = run.iter().map(|hash| pool.get(hash).expect("queued")).collect();
        let held = |queued: &[Arc<ValidPoolTransaction<_>>]| {
            queued.iter().map(Arc::strong_count).collect::<Vec<_>>()
        };
        let before = held(&queued);

        let mut best = pool.best_transactions_with_attributes_and_parking(
            BestTransactionsAttributes::new(0, None),
            None,
        );
        assert_eq!(held(&queued), before, "the snapshot holds none of the queued run");

        let late = add(&pool, signed_1559(&signer, 9)).await;
        let mut yielded = Vec::new();
        while let Some(transaction) = best.next() {
            best.mark_committed(&transaction);
            yielded.push(*transaction.hash());
        }
        assert_eq!(
            yielded,
            std::iter::once(validity0).chain(run.iter().copied()).collect::<Vec<_>>()
        );
        assert!(!yielded.contains(&late), "a mid-build arrival waits for the next build");
        assert!(builder_best_hashes(&pool).contains(&late));
    }

    /// Replaces the unread `run[1]` with `replacement` after a build snapshots, then drains it:
    /// the build stops at the replaced slot without skipping to `run[2]`, and the next build
    /// yields the replacement and the rest of the run in nonce order.
    async fn assert_mid_build_replacement_waits(
        pool: &IntegrationPool,
        head: TxHash,
        run: [TxHash; 3],
        replacement: BasePooledTransaction,
    ) {
        let mut best = pool.best_transactions_with_attributes_and_parking(
            BestTransactionsAttributes::new(0, None),
            None,
        );
        let replacement = add(pool, replacement).await;
        assert_gone(pool, run[1]);
        let mut yielded = Vec::new();
        while let Some(transaction) = best.next() {
            best.mark_committed(&transaction);
            yielded.push(*transaction.hash());
        }
        assert_eq!(yielded, vec![head, run[0]]);
        assert_eq!(builder_best_hashes(pool), vec![head, run[0], replacement, run[2]]);
    }

    #[tokio::test]
    async fn a_protocol_member_replaced_mid_build_waits_for_the_next_build() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let head = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let mut run = [TxHash::ZERO; 3];
        for (index, nonce) in (1..=3).enumerate() {
            run[index] = add(&pool, signed_1559_with_fees(&signer, nonce, 1_000, 100)).await;
        }
        let replacement = signed_1559_with_fees(&signer, 2, 2_000, 200);
        assert_mid_build_replacement_waits(&pool, head, run, replacement).await;
    }

    #[tokio::test]
    async fn a_sidecar_member_replaced_mid_build_waits_for_the_next_build() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let channel = U256::from(3);
        let head = add(&pool, validity_base_tx(&signer, channel, 0, 1_000)).await;
        let mut run = [TxHash::ZERO; 3];
        for (index, nonce) in (1..=3).enumerate() {
            run[index] = add(&pool, self_paid_eoa_base_tx(&signer, channel, nonce, 0, 1_000)).await;
        }
        let replacement = self_paid_eoa_base_tx(&signer, channel, 2, 0, 2_000);
        assert_mid_build_replacement_waits(&pool, head, run, replacement).await;
    }

    /// A sidecar admission racing a build's snapshot: holding the validity pool pauses the
    /// admission inside its cross-store lookup, after validation, and the build after it has
    /// taken the sidecar guard, so the build snapshots before the newcomer is inserted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sidecar_member_admitted_while_a_build_snapshots_waits_for_the_next_build() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let channel = U256::from(3);
        let head = add(&pool, validity_base_tx(&signer, channel, 0, 1_000)).await;
        let member = add(&pool, self_paid_eoa_base_tx(&signer, channel, 1, 0, 1_000)).await;
        let late = self_paid_eoa_base_tx(&signer, channel, 2, 0, 1_000);
        let late_hash = *late.hash();

        let validity = pool.validity.pool.write();
        let admission = tokio::spawn({
            let pool = pool.clone();
            async move { add(&pool, late).await }
        });
        std::thread::sleep(Duration::from_millis(200));
        let (drain, drain_signal) = std::sync::mpsc::channel::<()>();
        let build = std::thread::spawn({
            let pool = pool.clone();
            move || {
                let mut best = pool.best_transactions_with_attributes_and_parking(
                    BestTransactionsAttributes::new(0, None),
                    None,
                );
                drain_signal.recv().unwrap();
                let mut yielded = Vec::new();
                while let Some(transaction) = best.next() {
                    best.mark_committed(&transaction);
                    yielded.push(*transaction.hash());
                }
                yielded
            }
        });
        // The build holds the sidecar guard while it waits for the validity pool.
        while pool.sidecar.pool.try_write().is_some() {
            std::thread::yield_now();
        }
        drop(validity);
        admission.await.unwrap();
        drain.send(()).unwrap();

        assert_eq!(build.join().unwrap(), vec![head, member]);
        assert_eq!(builder_best_hashes(&pool), vec![head, member, late_hash]);
    }

    /// The reviewer's second case: a waiting validity head must not starve
    /// the validity transactions of every other sender.
    #[tokio::test]
    async fn a_waiting_validity_head_does_not_starve_other_validity_senders() {
        let (pool, client) = build_integration_pool();
        let waiting = funded_signer(&client);
        let others: Vec<_> = (0..3).map(|_| funded_signer(&client)).collect();
        let standard0 = add(&pool, signed_1559_with_fees(&waiting, 0, 1_000, 1)).await;
        let waiting_validity = add(
            &pool,
            signed_1559_with_fees(&waiting, 1, 1_000, 900)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        let mut other_validity = Vec::new();
        for (index, other) in others.iter().enumerate() {
            other_validity.push(
                add(
                    &pool,
                    signed_1559_with_fees(other, 0, 1_000, 500 - index as u128)
                        .with_validity_predicates(expiry_predicates()),
                )
                .await,
            );
        }

        let mut expected = other_validity.clone();
        expected.extend([standard0, waiting_validity]);
        assert_eq!(best_hashes(&pool), expected);

        // A builder that stops before the low-tip predecessor still gets every other lane.
        let first_three: Vec<_> =
            pool.best_transactions().take(3).map(|transaction| *transaction.hash()).collect();
        assert_eq!(first_three, other_validity);
    }

    /// The standard descendants may be in their store before the validity
    /// transaction arrives, and the validity lane may come and go.
    #[tokio::test]
    async fn standard_descendants_admitted_before_the_validity_run_are_bridged_too() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let standard1 = add(&pool, signed_1559(&signer, 1)).await;
        let standard2 = add(&pool, signed_1559(&signer, 2)).await;
        assert!(best_hashes(&pool).is_empty());

        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        assert_eq!(best_hashes(&pool), vec![validity0]);
        assert_eq!(builder_best_hashes(&pool), vec![validity0, standard1, standard2]);

        // A fresh validity lane meets the waiting descendants again.
        pool.remove_transactions(vec![validity0]);
        assert!(best_hashes(&pool).is_empty());
        assert!(builder_best_hashes(&pool).is_empty());
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_100)).await;
        assert_eq!(best_hashes(&pool), vec![validity0]);
        assert_eq!(builder_best_hashes(&pool), vec![validity0, standard1, standard2]);

        // The shared flag follows the standard store's hold on the lane: it is
        // dropped once nothing standard is left and set again by the next admission.
        let lane = (signer.address(), U256::ZERO);
        assert!(pool.validity.pool.read().is_shared_lane(&lane));
        pool.remove_transactions(vec![standard1, standard2]);
        assert!(!pool.validity.pool.read().is_shared_lane(&lane));
        assert_eq!(best_hashes(&pool), vec![validity0]);
        let standard1 = add(&pool, signed_1559(&signer, 1)).await;
        let standard2 = add(&pool, signed_1559(&signer, 2)).await;
        assert!(pool.validity.pool.read().is_shared_lane(&lane));
        assert_eq!(best_hashes(&pool), vec![validity0]);
        assert_eq!(builder_best_hashes(&pool), vec![validity0, standard1, standard2]);

        // Mining the validity transaction promotes the descendants in reth itself.
        commit_block(&pool, 1, vec![account_at(signer.address(), 1)], vec![validity0]);
        assert_gone(&pool, validity0);
        assert!(is_pending(&pool, standard1) && is_pending(&pool, standard2));
        assert_eq!(best_hashes(&pool), vec![standard1, standard2]);
    }

    #[tokio::test]
    async fn channel_validity_successor_waits_for_the_sidecar_head() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let channel = U256::from(4);
        let sidecar0 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 0, 0, 1_000)).await;
        let rich_validity1 = add(
            &pool,
            signed_base_tx(&signer, channel, 1, 0, 1_000, 1_000_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        // Give the validity successor the higher priority through a tip.
        let rich_validity1 = {
            pool.remove_transactions(vec![rich_validity1]);
            let tipped = TxBase {
                chain_id: test_chain_id(),
                sender: None,
                nonce_key: channel,
                nonce_sequence: 1,
                valid_after: 0,
                valid_before: 0,
                max_priority_fee_per_gas: 900,
                max_fee_per_gas: 1_000,
                gas_limit: 1_000_000,
                account_changes: Vec::new(),
                calls: Vec::new(),
                metadata: Bytes::new(),
                payer: None,
            };
            add(
                &pool,
                sign_eoa_base_tx(&signer, tipped).with_validity_predicates(expiry_predicates()),
            )
            .await
        };
        assert!(is_pending(&pool, rich_validity1));
        assert_eq!(best_hashes(&pool), vec![sidecar0, rich_validity1]);
    }

    #[tokio::test]
    async fn pending_listener_announces_validity_transactions() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let mut pending = pool.pending_transactions_listener();
        let mut new_transactions = pool.new_transactions_listener();
        let validity = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        assert_eq!(pending.recv().await, Some(validity));
        let event = new_transactions.recv().await.unwrap();
        assert_eq!(*event.transaction.hash(), validity);
        assert!(matches!(event.subpool, SubPool::Pending));
    }

    #[tokio::test]
    async fn reorg_mined_validity_transaction_is_pruned_and_lane_follows() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;

        canonical_update(
            &pool,
            1,
            vec![account_at(signer.address(), 1)],
            vec![validity0],
            PoolUpdateKind::Reorg,
        );
        assert_gone(&pool, validity0);
        assert!(is_pending(&pool, validity1));
    }

    #[tokio::test]
    async fn a_reorg_lowering_the_account_nonce_moves_the_validity_lane_back() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let lane = (signer.address(), U256::ZERO);
        let validity2 = add(&pool, validity_1559(&signer, 2, 1_000)).await;
        canonical_update(
            &pool,
            1,
            vec![account_at(signer.address(), 2)],
            vec![],
            PoolUpdateKind::Commit,
        );
        assert!(is_pending(&pool, validity2));

        // A commit never moves the anchor back.
        canonical_update(
            &pool,
            2,
            vec![account_at(signer.address(), 1)],
            vec![],
            PoolUpdateKind::Commit,
        );
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane), Some(LaneCursor::at(2)));

        // The new branch never mined nonces 0 and 1: the lane waits behind the gap.
        canonical_update(
            &pool,
            1,
            vec![account_at(signer.address(), 0)],
            vec![],
            PoolUpdateKind::Reorg,
        );
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane), Some(LaneCursor::at(0)));
        assert!(is_queued(&pool, validity2));
        assert!(best_hashes(&pool).is_empty());

        // Re-injected standard transactions close the gap.
        let standard0 = add(&pool, signed_1559(&signer, 0)).await;
        let standard1 = add(&pool, signed_1559(&signer, 1)).await;
        assert!(is_pending(&pool, validity2));
        assert_eq!(best_hashes(&pool), vec![standard0, standard1, validity2]);
    }

    #[tokio::test]
    async fn an_account_resync_lowering_the_nonce_moves_the_validity_lane_back() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let lane = (signer.address(), U256::ZERO);
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        pool.update_accounts(vec![account_at(signer.address(), 1)]);
        assert!(is_pending(&pool, validity1));

        pool.update_accounts(vec![account_at(signer.address(), 0)]);
        assert_eq!(pool.validity.pool.read().lane_cursor(&lane), Some(LaneCursor::at(0)));
        assert!(is_queued(&pool, validity1));
    }

    /// Funds `signer` as an EIP-7702 delegated account (its code is the
    /// `0xef0100 || target` delegation designator).
    fn delegate(
        client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
        signer: &PrivateKeySigner,
    ) {
        let mut designator = vec![0xef, 0x01, 0x00];
        designator.extend_from_slice(Address::repeat_byte(0xDE).as_slice());
        client.add_account(
            signer.address(),
            ExtendedAccount::new(0, U256::from(1_000_000_000_000_000_000u64))
                .with_bytecode(Bytes::from(designator)),
        );
    }

    fn signed_7702(signer: &PrivateKeySigner, nonce: u64) -> BasePooledTransaction {
        let authorization = Authorization {
            chain_id: U256::from(test_chain_id()),
            address: Address::repeat_byte(0xDE),
            nonce: nonce + 1,
        };
        let auth_signature = signer.sign_hash_sync(&authorization.signature_hash()).unwrap();
        let tx = TxEip7702 {
            chain_id: test_chain_id(),
            nonce,
            gas_limit: 100_000,
            max_fee_per_gas: 1_000,
            max_priority_fee_per_gas: 0,
            to: Address::repeat_byte(0xEE),
            value: U256::ZERO,
            access_list: Default::default(),
            authorization_list: vec![authorization.into_signed(auth_signature)],
            input: Bytes::new(),
        };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let envelope = BaseTxEnvelope::Eip7702(tx.into_signed(signature));
        let recovered = envelope.clone().try_into_recovered().unwrap();
        BasePooledTransaction::new(recovered, envelope.encode_2718_len())
    }

    /// A self-paid Base transaction on the protocol nonce that delegates its sender.
    fn delegation_base_tx(signer: &PrivateKeySigner, nonce: u64) -> BasePooledTransaction {
        let tx = TxBase {
            chain_id: test_chain_id(),
            sender: None,
            nonce_key: U256::ZERO,
            nonce_sequence: nonce,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1_000,
            gas_limit: 1_000_000,
            account_changes: vec![AccountChange::Delegation(Delegation {
                target: Address::repeat_byte(0xDE),
            })],
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: None,
        };
        sign_eoa_base_tx(signer, tx)
    }

    fn is_delegated_validity_rejection(error: &PoolErrorKind) -> bool {
        matches!(error, PoolErrorKind::InvalidTransaction(_))
            && format!("{error:?}").contains("DelegatedValidityTransaction")
    }

    #[tokio::test]
    async fn a_delegated_sender_cannot_submit_validity_transactions() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        delegate(&client, &signer);

        let error = add_err(&pool, validity_1559(&signer, 0, 1_000)).await;
        assert!(is_delegated_validity_rejection(&error), "{error:?}");
        assert_eq!(pool.validity_pool_occupancy().0, 0);

        // Its standard transactions still go to reth under the delegated-account limits.
        let standard = add(&pool, signed_1559(&signer, 0)).await;
        assert_store(&pool, standard, PoolStore::Protocol);
    }

    #[tokio::test]
    async fn an_eip7702_transaction_cannot_carry_validity_predicates() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let transaction = signed_7702(&signer, 0).with_validity_predicates(expiry_predicates());

        let error = add_err(&pool, transaction).await;
        assert!(is_delegated_validity_rejection(&error), "{error:?}");
        assert_eq!(pool.validity_pool_occupancy().0, 0);
    }

    #[tokio::test]
    async fn a_base_tx_delegation_cannot_carry_validity_predicates() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let transaction =
            delegation_base_tx(&signer, 0).with_validity_predicates(expiry_predicates());

        let error = add_err(&pool, transaction).await;
        assert!(is_delegated_validity_rejection(&error), "{error:?}");
        assert_eq!(pool.validity_pool_occupancy().0, 0);
    }

    /// Reth limits an account with a pending delegation to one in-flight
    /// transaction. A Base transaction delegation reserves its sender as an EIP-7702
    /// authorization does.
    #[tokio::test]
    async fn a_base_tx_delegation_reserves_its_sender_like_an_eip7702_authorization() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let delegation = add(&pool, delegation_base_tx(&signer, 0)).await;
        assert_store(&pool, delegation, PoolStore::Protocol);

        let error = add_err(&pool, signed_1559(&signer, 1)).await;
        assert!(
            matches!(
                error,
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip7702(
                    Eip7702PoolTransactionError::InflightTxLimitReached
                ))
            ),
            "{error:?}"
        );

        // Without a delegation entry the same sender may stack transactions.
        let other = funded_signer(&client);
        add(&pool, self_paid_eoa_base_tx(&other, U256::ZERO, 0, 0, 1_000)).await;
        add(&pool, signed_1559(&other, 1)).await;
    }

    #[tokio::test]
    async fn a_sender_delegated_after_admission_loses_its_validity_transactions() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let other = funded_signer(&client);
        let standard = add(&pool, signed_1559(&signer, 0)).await;
        let validity1 = add(&pool, validity_1559(&signer, 1, 1_000)).await;
        let validity2 = add(&pool, validity_1559(&signer, 2, 1_000)).await;
        let unrelated = add(&pool, validity_1559(&other, 0, 1_000)).await;

        let removed = pool.apply_state_diff(&[AccountStateDiff {
            address: signer.address(),
            code_changed: true,
            ..Default::default()
        }]);
        let mut removed: Vec<_> = removed.iter().map(|tx| *tx.hash()).collect();
        removed.sort();
        let mut expected = vec![validity1, validity2];
        expected.sort();
        assert_eq!(removed, expected);
        assert_gone(&pool, validity1);
        assert_gone(&pool, validity2);
        assert_store(&pool, standard, PoolStore::Protocol);
        assert_store(&pool, unrelated, PoolStore::Validity);

        // Once delegated, the sender cannot submit new ones either.
        delegate(&client, &signer);
        let error = add_err(&pool, validity_1559(&signer, 1, 1_000)).await;
        assert!(is_delegated_validity_rejection(&error), "{error:?}");
    }

    #[tokio::test]
    async fn validity_admission_rejects_stale_sender_snapshot() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let transaction = validity_1559(&signer, 0, 1_000);
        let hash = *transaction.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        delegate(&client, &signer);
        let removed = pool.apply_state_diff(&[AccountStateDiff {
            address: signer.address(),
            code_changed: true,
            ..Default::default()
        }]);
        assert!(removed.is_empty());

        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Validity,
                validated,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("stale snapshot should be rejected");

        assert!(error.to_string().contains("stale validity admission snapshot"));
        assert_gone(&pool, hash);
        assert_eq!(pool.validity_pool_occupancy().0, 0);
    }

    #[tokio::test]
    async fn a_validity_admission_ignores_code_changes_for_other_accounts() {
        let (pool, client) = build_integration_pool();
        let sender = funded_signer(&client);
        let transaction = validity_1559(&sender, 0, 1_000);
        let hash = *transaction.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        pool.apply_state_diff(&[AccountStateDiff {
            address: Address::repeat_byte(0x42),
            code_changed: true,
            ..Default::default()
        }]);
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect("another account's code change does not affect the sender");

        assert_store(&pool, hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn a_validity_admission_spanning_the_retained_code_change_window_is_rejected() {
        let (pool, client) = build_integration_pool();
        let sender = funded_signer(&client);
        let transaction = validity_1559(&sender, 0, 1_000);
        let hash = *transaction.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        for _ in 0..=crate::RECENT_CODE_CHANGE_BATCHES {
            pool.apply_state_diff(&[AccountStateDiff {
                address: Address::repeat_byte(0x42),
                code_changed: true,
                ..Default::default()
            }]);
        }
        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Validity,
                validated,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("code changes since validation are no longer retained");

        assert!(error.to_string().contains("stale validity admission snapshot"));
        assert_gone(&pool, hash);
        assert_eq!(pool.validity_pool_occupancy().0, 0);
    }

    #[tokio::test]
    async fn a_validity_admission_rejects_after_invalidation_forgets_code_changes() {
        let (pool, client) = build_integration_pool();
        let sender = funded_signer(&client);
        let transaction = validity_1559(&sender, 0, 1_000);
        let hash = *transaction.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        pool.invalidate_all_tracked_transactions(InvalidationCause::Reorg);
        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Validity,
                validated,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("an unrecorded code change must reject the snapshot");

        assert!(error.to_string().contains("stale validity admission snapshot"));
        assert_gone(&pool, hash);
        assert_eq!(pool.validity_pool_occupancy().0, 0);
    }

    async fn assert_exceptional_invalidation_flushes_validity_tx(cause: InvalidationCause) {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        assert_store(&pool, validity, PoolStore::Validity);
        assert!(!pool.guard.read().contains(&validity));
        delegate(&client, &signer);
        let removed = pool.invalidate_all_tracked_transactions(cause);
        assert_eq!(removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(), vec![validity]);
        assert_gone(&pool, validity);
        assert_eq!(pool.validity_pool_occupancy().0, 0);
    }

    #[tokio::test]
    async fn a_feed_gap_flushes_ordinary_validity_transactions() {
        assert_exceptional_invalidation_flushes_validity_tx(InvalidationCause::FeedGap).await;
    }

    #[tokio::test]
    async fn a_reorg_flushes_ordinary_validity_transactions() {
        assert_exceptional_invalidation_flushes_validity_tx(InvalidationCause::Reorg).await;
    }

    #[tokio::test]
    async fn reorg_invalidates_prior_validity_snapshot() {
        let (pool, client) = build_integration_pool();
        let committed_sender = funded_signer(&client);
        let committed = validity_1559(&committed_sender, 0, 1_000);
        let committed_hash = *committed.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, committed).await;
        canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            snapshot,
        )
        .expect("a commit leaves the validity snapshot usable");
        assert_store(&pool, committed_hash, PoolStore::Validity);

        let reorged_sender = funded_signer(&client);
        let reorged = validity_1559(&reorged_sender, 0, 1_000);
        let reorged_hash = *reorged.hash();
        let snapshot = pool.validation_snapshot(PoolStore::Validity).unwrap();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, reorged).await;
        canonical_update(&pool, 2, Vec::new(), Vec::new(), PoolUpdateKind::Reorg);
        let error = pool
            .add_validated_lane_transaction(
                PoolStore::Validity,
                validated,
                TransactionOrigin::External,
                snapshot,
            )
            .expect_err("reorg snapshot should be rejected");
        assert!(error.to_string().contains("stale validity admission snapshot"));
        assert_gone(&pool, reorged_hash);
        assert_eq!(pool.validity_pool_occupancy().0, 1);
    }

    #[tokio::test]
    async fn creating_a_sponsored_senders_account_keeps_its_validity_transactions() {
        let (pool, client) = build_integration_pool();
        // A sponsored sender needs no account in state.
        let sender = signer();
        let payer = funded_signer(&client);
        let channel = add(
            &pool,
            sponsored_eoa_base_tx(&sender, &payer, U256::from(7), 1_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        assert_store(&pool, channel, PoolStore::Validity);

        // A canonical block funds the sender, creating its account without code.
        let mut bundle = revm::database::BundleState::default();
        bundle.state.insert(
            sender.address(),
            revm::database::BundleAccount {
                info: Some(revm::state::AccountInfo {
                    balance: U256::from(1),
                    ..Default::default()
                }),
                original_info: None,
                storage: Default::default(),
                status: revm::database::AccountStatus::InMemoryChange,
            },
        );
        let removed = pool.apply_state_diff(&AccountStateDiff::collect(&bundle));

        assert!(removed.is_empty(), "{removed:?}");
        assert_store(&pool, channel, PoolStore::Validity);
    }

    mod dormancy {
        use std::{cell::RefCell, sync::atomic::AtomicUsize};

        use reth_provider::ProviderError;
        use revm::{
            database::{
                AccountStatus, BundleAccount, BundleState, TransitionAccount, states::StorageSlot,
            },
            state::{Account, AccountInfo, EvmStorageSlot},
        };
        use rstest::rstest;

        use super::*;

        /// A validity time budget no test reaches.
        const NO_CUTOFF: Duration = Duration::MAX;
        const CONTRACT: Address = Address::repeat_byte(0xc0);
        const SLOT: U256 = U256::from_limbs([1, 0, 0, 0]);
        const OTHER_SLOT: U256 = U256::from_limbs([2, 0, 0, 0]);

        /// Fails until `CONTRACT`'s `SLOT` holds one.
        fn slot_is_one() -> ValidityPredicate {
            ValidityPredicate::Storage {
                address: CONTRACT,
                slot: SLOT,
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::from(1),
            }
        }

        /// Fails until `CONTRACT`'s `OTHER_SLOT` holds one.
        fn other_slot_is_one() -> ValidityPredicate {
            ValidityPredicate::Storage {
                address: CONTRACT,
                slot: OTHER_SLOT,
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::from(1),
            }
        }

        fn gated(
            transaction: BasePooledTransaction,
            blocker: ValidityPredicate,
        ) -> BasePooledTransaction {
            transaction.with_validity_predicates(
                expiry_predicates().into_iter().chain([blocker]).collect(),
            )
        }

        /// Attaches valid predicates and a sender signature so the transaction
        /// can return after a departure.
        fn signed_gated(
            signer: &PrivateKeySigner,
            transaction: BasePooledTransaction,
            blocker: ValidityPredicate,
        ) -> BasePooledTransaction {
            let predicates: Vec<_> = expiry_predicates().into_iter().chain([blocker]).collect();
            let unsigned = transaction.with_validity_predicates(predicates.clone());
            let signature = signer
                .sign_hash_sync(&ValidityAuthorization::signing_hash(
                    unsigned.chain_id().unwrap(),
                    *unsigned.hash(),
                    &predicates,
                ))
                .unwrap();
            unsigned.with_validity(TransactionValidity {
                validity: predicates,
                validity_signature: Some(signature),
            })
        }

        /// An integration pool where a build starting waits up to 10 s for the previous build's
        /// parks to merge, so a slow test thread does not outwait a merge it expects to finish.
        fn dormancy_pool() -> (IntegrationPool, MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>)
        {
            let (mut pool, client) = build_integration_pool();
            pool.dormancy_merge_wait = Duration::from_secs(10);
            (pool, client)
        }

        /// The hash this node gives block `number`.
        fn block_hash(number: u64) -> B256 {
            B256::from(U256::from(number))
        }

        /// Starts the owning build of block `number` on block `number - 1`.
        fn begin(pool: &IntegrationPool, number: u64) -> DormancyBuild {
            let no_writes = TransitionState::default();
            pool.begin_dormancy_build(block_hash(number - 1), number, Some(&no_writes), NO_CUTOFF)
                .expect("no other build owns the index")
        }

        /// Builds and seals block `number`, leaving `parked` parked, and waits for the parks to
        /// merge.
        fn seal(pool: &IntegrationPool, number: u64, parked: &[(TxHash, ValidityPredicate)]) {
            let mut build = begin(pool, number);
            for (hash, predicate) in parked {
                build.park(*hash, predicate.clone());
            }
            build.seal(block_hash(number), &BundleState::default());
            pool.dormancy_merge.wait(Duration::from_secs(10));
        }

        /// Puts back into snapshots what discards set aside, as canonical maintenance does.
        fn restore(pool: &IntegrationPool) {
            while pool.validity.pool.write().restore_dormancy(&mut None) {}
        }

        /// Occupies the merger's thread until the returned sender sends or drops, so merges queue
        /// behind it; `then` runs on that thread afterwards.
        fn hold_merger(
            pool: &IntegrationPool,
            then: impl FnOnce() + Send + 'static,
        ) -> std::sync::mpsc::Sender<()> {
            let (release, held) = std::sync::mpsc::channel::<()>();
            pool.dormancy_merger().expect("the merger runs").run(Box::new(move || {
                let _ = held.recv();
                then();
            }));
            release
        }

        /// Builds block `number`, parks `parked` in it and seals it from a thread without an async
        /// runtime, as the payload builder seals; panics unless the seal returns promptly.
        fn seal_without_runtime(pool: &IntegrationPool, number: u64, parked: &[TxHash]) {
            let mut build = begin(pool, number);
            for hash in parked {
                build.park(*hash, slot_is_one());
            }
            let (sealed, returned) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                build.seal(block_hash(number), &BundleState::default());
                let _ = sealed.send(());
            });
            returned.recv_timeout(Duration::from_secs(5)).expect("the seal returns");
        }

        /// The snapshot of the build `build` owns, as the native builder takes it.
        fn snapshot(
            pool: &IntegrationPool,
            build: &DormancyBuild,
        ) -> Box<dyn ParkableBestTransactions<BasePooledTransaction>> {
            pool.best_transactions_with_attributes_and_parking(
                BestTransactionsAttributes::new(0, None),
                Some(build),
            )
        }

        fn offered(pool: &IntegrationPool, build: &DormancyBuild) -> Vec<TxHash> {
            snapshot(pool, build).map(|transaction| *transaction.hash()).collect()
        }

        /// Yields everything left, committing each transaction as the build loop does.
        fn commit_all(
            best: &mut Box<dyn ParkableBestTransactions<BasePooledTransaction>>,
        ) -> Vec<TxHash> {
            let mut committed = Vec::new();
            while let Some(transaction) = best.next() {
                best.mark_committed(&transaction);
                committed.push(*transaction.hash());
            }
            committed
        }
        /// The writes made before selection when a system call moves `CONTRACT`'s `SLOT` to one.
        fn slot_set_before_selection() -> TransitionState {
            TransitionState::single(
                CONTRACT,
                TransitionAccount {
                    info: Some(AccountInfo::default()),
                    status: AccountStatus::Changed,
                    previous_info: Some(AccountInfo::default()),
                    previous_status: AccountStatus::Loaded,
                    storage: [(SLOT, StorageSlot::new_changed(U256::ZERO, U256::from(1)))]
                        .into_iter()
                        .collect(),
                    storage_was_destroyed: false,
                },
            )
        }

        /// Seals block 1 under the hash canonical block 1 has, so it becomes the tip that
        /// [`commit_block`] of block 1 reaches.
        fn seal_canonical_tip(pool: &IntegrationPool) -> B256 {
            let tip = canonical_block(pool, 1).hash();
            let no_writes = TransitionState::default();
            pool.begin_dormancy_build(block_hash(0), 1, Some(&no_writes), NO_CUTOFF)
                .unwrap()
                .seal(tip, &BundleState::default());
            tip
        }

        /// A transaction of a fresh signer: nonce-free, or a lane root.
        fn transaction(
            client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
            nonce_free: bool,
        ) -> BasePooledTransaction {
            let signer = funded_signer(client);
            if nonce_free {
                signed_nonce_free_tx(&signer, INTEGRATION_POOL_NOW_MS + 5_000, 1_000)
            } else {
                signed_1559(&signer, 0)
            }
        }

        /// Admits a nonce-free transaction failing [`slot_is_one`] and waits for the pass it starts.
        async fn admit_classified(
            pool: &IntegrationPool,
            client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
        ) -> TxHash {
            let admitted = add(pool, gated(transaction(client, true), slot_is_one())).await;
            pool.drain_dormancy_queue();
            admitted
        }

        /// Gives `pool` a classifier that waits for the tip's state until the returned sender
        /// drops, so nothing is classified before then. Also returns how often it looked the
        /// state up, which it does once per pass.
        fn gate_classifier(
            pool: &IntegrationPool,
            client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
        ) -> (Sender<()>, Arc<AtomicUsize>) {
            let (gate, opened) = std_mpsc::channel();
            let lookups = Arc::new(AtomicUsize::new(0));
            let (counted, state) = (Arc::clone(&lookups), client.clone());
            let classifier =
                DormancyClassifier::spawn(Arc::clone(&pool.validity.pool), move |hash| {
                    counted.fetch_add(1, Ordering::Relaxed);
                    let _ = opened.recv();
                    state.state_by_block_hash(hash)
                })
                .unwrap();
            assert!(pool.dormancy_classifier.set(Some(classifier)).is_ok());
            (gate, lookups)
        }

        /// The state a commit leaves after moving `CONTRACT`'s `slot` to one.
        fn slot_written(slot: U256) -> EvmState {
            let mut account = Account::default();
            account.storage.insert(
                slot,
                EvmStorageSlot::new_changed(U256::ZERO, U256::from(1), Default::default()),
            );
            account.mark_touch();
            EvmState::from_iter([(CONTRACT, account)])
        }

        #[rstest]
        #[case::lane_root(false)]
        #[case::nonce_free(true)]
        #[tokio::test]
        async fn a_sealed_park_is_left_out_only_by_the_next_owning_build(#[case] nonce_free: bool) {
            let (pool, client) = dormancy_pool();
            let parked = add(&pool, gated(transaction(&client, nonce_free), slot_is_one())).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);

            let build = begin(&pool, 2);
            assert!(!offered(&pool, &build).contains(&parked));
            assert!(best_hashes(&pool).contains(&parked), "other snapshots offer it");

            let concurrent = pool.begin_dormancy_build(
                block_hash(1),
                2,
                Some(&TransitionState::default()),
                NO_CUTOFF,
            );
            assert!(concurrent.is_none());
            let mut best = pool.best_transactions_with_attributes_and_parking(
                BestTransactionsAttributes::new(0, None),
                concurrent.as_ref(),
            );
            assert!(
                commit_all(&mut best).contains(&parked),
                "a concurrent build evaluates the full snapshot"
            );
        }

        #[rstest]
        #[case::unaffordable(2_000, false)]
        #[case::underpriced(999, true)]
        #[tokio::test]
        async fn rejected_replacement_keeps_the_incumbent_dormant_until_its_slot_changes(
            #[case] fee: u128,
            #[case] underpriced: bool,
        ) {
            let (pool, client) = dormancy_pool();
            let signer = funded_signer(&client);
            let incumbent = gated(signed_1559_with_fees(&signer, 0, 1_000, 1_000), slot_is_one());
            let cost = *incumbent.cost();
            let parked = add(&pool, incumbent).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);
            let validation = pool.validation_snapshot(PoolStore::Validity).unwrap();
            let replacement = validity_1559(&signer, 0, fee);
            let hash = *replacement.hash();
            let validated = pool
                .validator()
                .validate_transaction(TransactionOrigin::External, replacement)
                .await;
            if underpriced {
                // A gap also invalidates this balance read, but the price error wins.
                pool.validity.pool.write().forget_balances();
            } else {
                set_balance(&pool, signer.address(), cost);
            }
            let error = pool
                .add_validated_lane_transaction(
                    PoolStore::Validity,
                    validated,
                    TransactionOrigin::External,
                    validation,
                )
                .unwrap_err();
            if underpriced {
                assert!(matches!(error.kind, PoolErrorKind::ReplacementUnderpriced));
            } else {
                assert!(
                    error.to_string().contains("sender balance may have changed during validation")
                );
            }
            assert_gone(&pool, hash);
            assert_store(&pool, parked, PoolStore::Validity);
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);
            assert!(commit_all(&mut best).is_empty());
            best.wake_by_state(&slot_written(OTHER_SLOT));
            assert!(commit_all(&mut best).is_empty());
            best.wake_by_state(&slot_written(SLOT));
            assert_eq!(commit_all(&mut best), vec![parked]);
        }

        #[tokio::test]
        async fn a_commit_wakes_a_dormant_transaction_into_the_running_build() {
            let (pool, client) = dormancy_pool();
            let signer = funded_signer(&client);
            let nonce_free = signed_nonce_free_tx(&signer, INTEGRATION_POOL_NOW_MS + 5_000, 1_000);
            let parked = add(&pool, gated(nonce_free, slot_is_one())).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);

            assert!(!best.wake_by_state(&slot_written(OTHER_SLOT)));
            assert!(commit_all(&mut best).is_empty(), "an unrelated write wakes nothing");
            assert!(best.wake_by_state(&slot_written(SLOT)));
            assert_eq!(commit_all(&mut best), vec![parked]);
        }

        /// A dormant root keeps the rest of its lane and the standard transaction bridged
        /// behind it out of the snapshot; woken, it is offered with them in nonce order.
        #[tokio::test]
        async fn lane_successors_wait_behind_a_dormant_root() {
            let (pool, client) = dormancy_pool();
            let signer = funded_signer(&client);
            let root = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            let tail = add(&pool, validity_1559(&signer, 1, 1_000)).await;
            let bridged = add(&pool, signed_1559(&signer, 2)).await;
            seal(&pool, 1, &[(root, slot_is_one())]);
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);

            assert!(commit_all(&mut best).is_empty());
            best.wake_by_state(&slot_written(SLOT));
            assert_eq!(commit_all(&mut best), vec![root, tail, bridged]);
        }

        /// Admissions validated before a block can leave a validity transaction pending below
        /// the canonical nonce, with the sender's next standard transaction queued behind it.
        /// The builder skips that validity transaction without pruning it, so a descendant one
        /// build had no room for is offered behind it again in the next.
        #[tokio::test]
        async fn a_stale_validity_head_bridges_its_standard_descendant_in_every_build() {
            let (pool, client) = dormancy_pool();
            let signer = funded_signer(&client);
            // The canonical nonce moves to 1 while the validator's state still reads 0.
            commit_block(&pool, 1, vec![account_at(signer.address(), 1)], Vec::new());
            let descendant = add(&pool, signed_1559(&signer, 1)).await;
            let stale = add(&pool, validity_1559(&signer, 0, 1_000)).await;
            assert!(is_queued(&pool, descendant));

            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);
            let head = best.next().expect("the stale validity head is offered");
            assert_eq!(*head.hash(), stale);
            // Nonce too low: skipped as committed, so the lane behind it stays in the build.
            best.mark_committed(&head);
            let bridged = best.next().expect("the standard descendant is bridged");
            assert_eq!(*bridged.hash(), descendant);
            // The block has no room left for it.
            let no_room = InvalidPoolTransactionError::ExceedsGasLimit(
                bridged.gas_limit(),
                bridged.gas_limit() - 1,
            );
            best.mark_invalid(&bridged, no_room);
            assert!(best.next().is_none());
            drop(best);
            build.seal(block_hash(2), &BundleState::default());

            let build = begin(&pool, 3);
            assert_eq!(commit_all(&mut snapshot(&pool, &build)), vec![stale, descendant]);
        }

        #[rstest]
        #[case::validity(true)]
        #[case::bridged_standard(false)]
        #[tokio::test]
        async fn a_woken_lane_offers_what_arrived_after_the_snapshot(#[case] validity: bool) {
            let (pool, client) = dormancy_pool();
            let signer = funded_signer(&client);
            let root = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            seal(&pool, 1, &[(root, slot_is_one())]);
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);

            let arrival =
                if validity { validity_1559(&signer, 1, 1_000) } else { signed_1559(&signer, 1) };
            let arrival = add(&pool, arrival).await;
            best.wake_by_state(&slot_written(SLOT));
            assert_eq!(commit_all(&mut best), vec![root, arrival]);
        }

        /// A discard while a build owns the index leaves that build's wakes in place; its seal sets
        /// what it carried aside, and its own parks wait for classification after the restore.
        #[rstest]
        #[case::reorg(PoolUpdateKind::Reorg)]
        #[case::canonical_block_off_the_tip(PoolUpdateKind::Commit)]
        #[tokio::test]
        async fn a_discard_mid_build_keeps_the_running_builds_wakes(#[case] kind: PoolUpdateKind) {
            let (pool, client) = dormancy_pool();
            let (_gate, _) = gate_classifier(&pool, &client);
            let later = ValidityPredicate::BlockNumber {
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(100),
            };
            let woken = gated(signed_1559(&funded_signer(&client), 0), slot_is_one());
            let woken = add(&pool, woken).await;
            let carried = add(&pool, gated(signed_1559(&funded_signer(&client), 0), later.clone()));
            let carried = carried.await;
            seal(&pool, 1, &[(woken, slot_is_one()), (carried, later)]);
            let mut build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);

            canonical_update(&pool, 1, Vec::new(), Vec::new(), kind);
            best.wake_by_state(&slot_written(SLOT));
            assert_eq!(commit_all(&mut best), vec![woken]);

            build.park(woken, slot_is_one());
            build.seal(block_hash(2), &BundleState::default());
            pool.dormancy_merge.wait(Duration::from_secs(10));
            restore(&pool);
            let next = offered(&pool, &begin(&pool, 3));
            assert!(next.contains(&woken), "the build's own park waits for classification");
            assert!(next.contains(&carried), "what it carried is ready again");
        }

        /// A discard on the build path sets the index aside, so a build that owns the index offers
        /// every transaction, each once, until canonical maintenance makes them ready again.
        #[tokio::test]
        async fn a_build_after_a_build_path_discard_offers_each_transaction_once() {
            let (pool, client) = dormancy_pool();
            let root = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            seal(&pool, 1, &[(root, slot_is_one())]);
            let no_writes = TransitionState::default();
            let other_parent = B256::repeat_byte(0xff);
            let mut build =
                pool.begin_dormancy_build(other_parent, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            build.park(root, slot_is_one());
            build.seal(block_hash(2), &BundleState::default());
            pool.dormancy_merge.wait(Duration::from_secs(10));

            let build = begin(&pool, 3);
            let mut best = snapshot(&pool, &build);
            best.wake_by_state(&slot_written(SLOT));
            assert_eq!(commit_all(&mut best), vec![root]);
        }

        /// Builds on parents other than the tip, each parking the same transaction, discard the
        /// index at most once before canonical maintenance restores it: nothing they park becomes
        /// dormant meanwhile. Restored transactions stay ready until reclassification.
        #[tokio::test]
        async fn repeated_discards_before_a_restore_hide_nothing() {
            let (pool, client) = dormancy_pool();
            let (_gate, _) = gate_classifier(&pool, &client);
            let parked = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);
            let no_writes = TransitionState::default();
            for number in 2..5 {
                let other_parent = B256::repeat_byte(0xf0 | number as u8);
                let mut build = pool
                    .begin_dormancy_build(other_parent, number, Some(&no_writes), NO_CUTOFF)
                    .unwrap();
                assert!(offered(&pool, &build).contains(&parked), "block {number}");
                build.park(parked, slot_is_one());
                build.seal(block_hash(number), &BundleState::default());
                pool.dormancy_merge.wait(Duration::from_secs(10));
            }

            restore(&pool);
            assert!(offered(&pool, &begin(&pool, 5)).contains(&parked));
        }

        /// While an index is set aside, no commit wakes what it held and no seal settles it. A
        /// transaction the block's writes satisfied meanwhile is still offered to the next build,
        /// before canonical maintenance restores the index and after.
        #[rstest]
        #[case::before_the_restore(false)]
        #[case::after_the_restore(true)]
        #[tokio::test]
        async fn a_write_while_an_index_is_set_aside_hides_nothing(#[case] restored: bool) {
            let (pool, client) = dormancy_pool();
            let (_gate, _) = gate_classifier(&pool, &client);
            let waiting = dormant_on(&pool, &client, 1, &slot_is_one()).await[0];
            let no_writes = TransitionState::default();
            let other_parent = B256::repeat_byte(0xff);
            let build =
                pool.begin_dormancy_build(other_parent, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            let mut best = snapshot(&pool, &build);
            assert!(!best.wake_by_state(&slot_written(SLOT)));
            drop(best);
            build.seal(block_hash(2), &block_wrote(SLOT));
            if restored {
                restore(&pool);
            }

            assert_eq!(offered(&pool, &begin(&pool, 3)), vec![waiting]);
        }

        /// Transactions a discard made ready are classified again once the index has a tip.
        #[tokio::test]
        async fn a_discarded_transaction_is_classified_against_the_next_tip() {
            let (pool, client) = dormancy_pool();
            seal_canonical_tip(&pool);
            let admitted = admit_classified(&pool, &client).await;
            let no_writes = TransitionState::default();
            let other_parent = B256::repeat_byte(0xff);
            let build =
                pool.begin_dormancy_build(other_parent, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            let next_tip = canonical_block(&pool, 2).hash();
            build.seal(next_tip, &BundleState::default());

            commit_block(&pool, 2, Vec::new(), Vec::new());
            pool.drain_dormancy_queue();
            let build =
                pool.begin_dormancy_build(next_tip, 3, Some(&no_writes), NO_CUTOFF).unwrap();
            assert!(!offered(&pool, &build).contains(&admitted));
        }

        /// A seal returns before its parks merge, without an async runtime; a build starting
        /// meanwhile waits for the merge, records the wait, and then owns the index with the parks
        /// dormant.
        #[tokio::test]
        async fn a_build_starting_during_a_merge_waits_for_it() {
            let (pool, client) = dormancy_pool();
            let parked = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            let release = hold_merger(&pool, || {});
            seal_without_runtime(&pool, 1, &[parked]);

            let starter = {
                let pool = pool.clone();
                std::thread::spawn(move || {
                    let recorder = DebuggingRecorder::new();
                    let build = metrics::with_local_recorder(&recorder, || begin(&pool, 2));
                    let waited = recorder.snapshotter().snapshot().into_vec().into_iter().any(
                        |(key, _, _, value)| {
                            key.key().name() == "txpool.validity.dormancy_merge_wait"
                                && matches!(value, DebugValue::Histogram(samples) if !samples.is_empty())
                        },
                    );
                    (build, waited)
                })
            };
            while !pool.dormancy_merge.has_waiters() && !starter.is_finished() {
                std::thread::yield_now();
            }

            release.send(()).unwrap();
            let (build, waited) = starter.join().unwrap();
            assert!(waited, "the build waited for the merge");
            assert!(!offered(&pool, &build).contains(&parked), "it starts from the merged parks");
        }

        /// A build that outwaits a running merge runs without the index, without waiting for the
        /// lock the merge needs.
        #[tokio::test]
        async fn a_build_outwaiting_a_merge_runs_without_the_index() {
            let (mut pool, client) = dormancy_pool();
            pool.dormancy_merge_wait = Duration::from_millis(10);
            let parked = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            let (running, merge_runs) = std::sync::mpsc::channel();
            let release = hold_merger(&pool, move || {
                let _ = running.send(());
            });
            seal_without_runtime(&pool, 1, &[parked]);
            let held = pool.validity.pool.read();
            release.send(()).unwrap();
            merge_runs.recv().unwrap();

            let (started, start_returned) = std::sync::mpsc::channel();
            let starter = pool.clone();
            std::thread::spawn(move || {
                let no_writes = TransitionState::default();
                let build =
                    starter.begin_dormancy_build(block_hash(1), 2, Some(&no_writes), NO_CUTOFF);
                let _ = started.send(build.is_some());
            });
            let owned = start_returned.recv_timeout(Duration::from_secs(5));
            drop(held);
            assert_eq!(owned, Ok(false), "the sealing build still owns the index");
        }

        /// A seal that hands parks to the merger still settles what the build carried, before the
        /// merge runs: the next build, which starts during the merge and waits for it, is offered
        /// the transaction whose wake a spent clock skipped, and not the park.
        #[tokio::test]
        async fn a_build_starting_during_a_merge_is_offered_a_skipped_wake() {
            let (pool, client) = dormancy_pool();
            let skipped = dormant_on(&pool, &client, 1, &slot_is_one()).await[0];
            let blocker = other_slot_is_one();
            let parked = add(&pool, gated(transaction(&client, false), blocker.clone())).await;
            let mut build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);
            let clock = tight_clock();
            best.set_validity_clock(clock.clone());
            clock.charge(Duration::ZERO);
            assert!(!best.wake_by_state(&slot_written(SLOT)));
            drop(best);
            build.park(parked, blocker);
            let release = hold_merger(&pool, || {});
            build.seal(block_hash(2), &block_wrote(SLOT));

            let starter = {
                let pool = pool.clone();
                std::thread::spawn(move || begin(&pool, 3))
            };
            while !pool.dormancy_merge.has_waiters() && !starter.is_finished() {
                std::thread::yield_now();
            }
            release.send(()).unwrap();
            let build = starter.join().unwrap();
            let mut best = snapshot(&pool, &build);
            assert_eq!(commit_all(&mut best), vec![skipped]);
            assert!(best.wake_by_state(&slot_written(OTHER_SLOT)), "the park is in the index");
            assert_eq!(commit_all(&mut best), vec![parked]);
        }

        /// A build that outwaits a merge runs without the index, so its commits wake nothing in
        /// it and its seal settles nothing. The build on top of it is offered every park, whether
        /// the merge ended before that build started or only while it waited.
        #[rstest]
        #[case::merge_ends_first(true)]
        #[case::merge_ends_while_the_build_waits(false)]
        #[tokio::test]
        async fn a_park_a_build_without_the_index_satisfied_is_offered_on_top_of_it(
            #[case] merge_ends_first: bool,
        ) {
            let (mut pool, client) = dormancy_pool();
            let parked = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            let release = hold_merger(&pool, || {});
            seal_without_runtime(&pool, 1, &[parked]);
            pool.dormancy_merge_wait = Duration::from_millis(10);
            let no_writes = TransitionState::default();
            let start = |pool: &IntegrationPool, number: u64| {
                let parent = block_hash(number - 1);
                pool.begin_dormancy_build(parent, number, Some(&no_writes), NO_CUTOFF)
            };
            assert!(start(&pool, 2).is_none());
            let mut best = pool.best_transactions_with_attributes_and_parking(
                BestTransactionsAttributes::new(0, None),
                None,
            );
            let head = best.next().expect("a build without the index is offered the park");
            assert_eq!(*head.hash(), parked);
            best.park(&head);
            best.wake_by_state(&slot_written(SLOT));
            drop(best);

            // Block 2 wrote the slot the park waits for; block 3 builds on it.
            pool.dormancy_merge_wait = Duration::from_secs(10);
            if merge_ends_first {
                release.send(()).unwrap();
                pool.dormancy_merge.wait(Duration::from_secs(10));
            }
            let build = std::thread::scope(|scope| {
                let starter = scope.spawn(|| start(&pool, 3));
                if !merge_ends_first {
                    while !pool.dormancy_merge.has_waiters() && !starter.is_finished() {
                        std::thread::yield_now();
                    }
                    release.send(()).unwrap();
                }
                starter.join().unwrap()
            });
            let build = build.expect("the merge ended the sealing build's ownership");
            assert!(offered(&pool, &build).contains(&parked));
        }

        /// The canonical block that is the tip can land while its parks merge. A park it mined
        /// does not become dormant, so the rest of its lane is offered to the next build.
        #[tokio::test]
        async fn a_tip_landing_during_its_merge_keeps_a_mined_parks_successor_offered() {
            let (pool, client) = dormancy_pool();
            let signer = funded_signer(&client);
            let root = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            let successor = add(&pool, validity_1559(&signer, 1, 1_000)).await;
            let waiting = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            let release = hold_merger(&pool, || {});
            let mut build = begin(&pool, 1);
            build.park(root, slot_is_one());
            build.park(waiting, slot_is_one());
            let tip = canonical_block(&pool, 1).hash();
            build.seal(tip, &BundleState::default());

            commit_block(&pool, 1, vec![account_at(signer.address(), 1)], vec![root]);
            release.send(()).unwrap();
            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            assert_eq!(offered(&pool, &build), vec![successor]);
        }

        /// A seal with nothing parked leaves no merge for the next build to wait on.
        #[tokio::test]
        async fn a_seal_without_parks_leaves_no_merge_pending() {
            let (mut pool, _client) = dormancy_pool();
            pool.dormancy_merge_wait = Duration::from_millis(10);
            let _release = hold_merger(&pool, || {});
            seal_without_runtime(&pool, 1, &[]);

            let no_writes = TransitionState::default();
            assert!(
                pool.begin_dormancy_build(block_hash(1), 2, Some(&no_writes), NO_CUTOFF).is_some()
            );
        }

        /// A merge takes the lock chunk by chunk and merges every park.
        #[tokio::test]
        async fn a_merge_larger_than_a_chunk_merges_every_park() {
            let (pool, client) = dormancy_pool();
            let mut parked = Vec::new();
            for _ in 0..=DORMANCY_MERGE_CHUNK {
                parked.push(add(&pool, gated(transaction(&client, true), slot_is_one())).await);
            }
            let parks: Vec<_> = parked.iter().map(|hash| (*hash, slot_is_one())).collect();
            seal(&pool, 1, &parks);

            let offered = offered(&pool, &begin(&pool, 2));
            assert!(parked.iter().all(|hash| !offered.contains(hash)));
        }

        /// A merge its worker never runs, because the worker panicked first, discards the index
        /// and ends the sealing build's ownership.
        #[tokio::test]
        async fn a_merge_that_never_runs_discards_the_index_and_ends_ownership() {
            let (pool, client) = dormancy_pool();
            let carried = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            let parked = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            seal(&pool, 1, &[(carried, slot_is_one())]);
            let release = hold_merger(&pool, || panic!("the merger stops"));

            seal_without_runtime(&pool, 2, &[parked]);
            release.send(()).unwrap();
            pool.dormancy_merge.wait(Duration::from_secs(10));

            let offered = offered(&pool, &begin(&pool, 3));
            assert!(offered.contains(&carried) && offered.contains(&parked));
        }

        #[tokio::test]
        async fn a_reorg_onto_the_tip_keeps_the_index() {
            let (pool, client) = dormancy_pool();
            let signer = funded_signer(&client);
            let parked = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            let tip = canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
            let no_writes = TransitionState::default();
            let mut build =
                pool.begin_dormancy_build(block_hash(0), 1, Some(&no_writes), NO_CUTOFF).unwrap();
            build.park(parked, slot_is_one());
            build.seal(tip, &BundleState::default());

            canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Reorg);
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            assert!(!offered(&pool, &build).contains(&parked));
        }

        #[derive(Debug, Clone, Copy)]
        enum Discard {
            BuildOnAnotherParent,
            AbandonedBuild,
            CanonicalBlockOffTheTip,
            Reorg,
        }

        #[rstest]
        #[case::build_on_another_parent(Discard::BuildOnAnotherParent)]
        #[case::abandoned_build(Discard::AbandonedBuild)]
        #[case::canonical_block_off_the_tip(Discard::CanonicalBlockOffTheTip)]
        #[case::reorg(Discard::Reorg)]
        #[tokio::test]
        async fn leaving_the_tip_wakes_every_dormant_transaction(#[case] discard: Discard) {
            let (pool, client) = dormancy_pool();
            let signer = funded_signer(&client);
            let parked = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);

            match discard {
                Discard::BuildOnAnotherParent => {
                    let no_writes = TransitionState::default();
                    let other_parent = B256::repeat_byte(0xff);
                    let build =
                        pool.begin_dormancy_build(other_parent, 2, Some(&no_writes), NO_CUTOFF);
                    build.unwrap().seal(block_hash(2), &BundleState::default());
                }
                Discard::AbandonedBuild => drop(begin(&pool, 2)),
                Discard::CanonicalBlockOffTheTip => commit_block(&pool, 1, Vec::new(), Vec::new()),
                Discard::Reorg => {
                    canonical_update(&pool, 0, Vec::new(), Vec::new(), PoolUpdateKind::Reorg);
                }
            }

            let next = if matches!(discard, Discard::BuildOnAnotherParent) { 3 } else { 2 };
            let build = begin(&pool, next);
            assert!(offered(&pool, &build).contains(&parked));
        }

        #[rstest]
        #[case::block_number(
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(3),
            },
            3,
            TransitionState::default(),
        )]
        #[case::pre_selection_write(slot_is_one(), 2, slot_set_before_selection())]
        #[tokio::test]
        async fn a_build_start_wakes_what_its_height_or_pre_selection_writes_satisfy(
            #[case] blocker: ValidityPredicate,
            #[case] number: u64,
            #[case] pre_selection: TransitionState,
        ) {
            let (pool, client) = dormancy_pool();
            let signer = funded_signer(&client);
            let parked = add(&pool, gated(signed_1559(&signer, 0), blocker.clone())).await;
            seal(&pool, 1, &[(parked, blocker)]);
            for unsatisfied in 2..number {
                let build = begin(&pool, unsatisfied);
                assert!(!offered(&pool, &build).contains(&parked), "block {unsatisfied}");
                build.seal(block_hash(unsatisfied), &BundleState::default());
            }

            let parent = block_hash(number - 1);
            let build =
                pool.begin_dormancy_build(parent, number, Some(&pre_selection), NO_CUTOFF).unwrap();
            assert!(offered(&pool, &build).contains(&parked));
        }

        /// The tip's state stays unavailable, so classification cannot make the readmitted
        /// transaction dormant again.
        #[tokio::test]
        async fn a_removed_dormant_transaction_leaves_the_index() {
            let (pool, client) = dormancy_pool();
            let never_available =
                DormancyClassifier::spawn(Arc::clone(&pool.validity.pool), |hash| {
                    Err(ProviderError::BlockHashNotFound(hash))
                })
                .unwrap();
            assert!(pool.dormancy_classifier.set(Some(never_available)).is_ok());
            let signer = funded_signer(&client);
            let transaction = signed_gated(&signer, signed_1559(&signer, 0), slot_is_one());
            let parked = add(&pool, transaction.clone()).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);

            pool.remove_transactions(vec![parked]);
            add(&pool, transaction).await;

            let build = begin(&pool, 2);
            assert!(offered(&pool, &build).contains(&parked));
        }

        #[rstest]
        #[case::unsatisfiable_lane_root(false, slot_is_one(), false)]
        #[case::unsatisfiable_nonce_free(true, slot_is_one(), false)]
        #[case::satisfiable(false, expiry_predicates()[0].clone(), true)]
        #[tokio::test]
        async fn an_admission_at_the_tip_is_classified_before_a_build_sees_it(
            #[case] nonce_free: bool,
            #[case] blocker: ValidityPredicate,
            #[case] ready: bool,
        ) {
            let (pool, client) = dormancy_pool();
            let tip = seal_canonical_tip(&pool);
            let admitted = add(&pool, gated(transaction(&client, nonce_free), blocker)).await;

            pool.drain_dormancy_queue();
            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            assert_eq!(offered(&pool, &build).contains(&admitted), ready);
        }

        /// The classifier has handled the seal's signal before the admission, and nothing else
        /// signals it here, so the lookup is the admission's doing.
        #[tokio::test]
        async fn an_admission_at_the_tip_starts_a_classification_pass() {
            let (pool, client) = build_integration_pool();
            let admitted = gated(transaction(&client, true), slot_is_one());
            let (started, passes) = std_mpsc::channel();
            let classifier =
                DormancyClassifier::spawn(Arc::clone(&pool.validity.pool), move |hash| {
                    let _ = started.send(hash);
                    client.state_by_block_hash(hash)
                });
            assert!(pool.dormancy_classifier.set(classifier.ok()).is_ok());
            let tip = seal_canonical_tip(&pool);
            pool.drain_dormancy_queue();

            add(&pool, admitted).await;

            assert_eq!(passes.recv_timeout(Duration::from_secs(10)), Ok(tip));
        }

        /// A dormant transaction whose predicates all hold on top of the tip, as a missed wake
        /// leaves one, is woken by the next classification pass.
        #[tokio::test]
        async fn a_classification_pass_wakes_a_wrongly_dormant_transaction() {
            let (pool, client) = dormancy_pool();
            let slot_is_zero = ValidityPredicate::Storage {
                address: CONTRACT,
                slot: SLOT,
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            };
            let wrongly = add(&pool, gated(transaction(&client, true), slot_is_zero.clone())).await;
            let tip = canonical_block(&pool, 1).hash();
            let no_writes = TransitionState::default();
            let mut build =
                pool.begin_dormancy_build(block_hash(0), 1, Some(&no_writes), NO_CUTOFF).unwrap();
            build.park(wrongly, slot_is_zero);
            build.seal(tip, &BundleState::default());
            pool.dormancy_merge.wait(Duration::from_secs(10));

            // Nothing is admitted: the merge's end alone has the classifier run the canary.
            let deadline = Instant::now() + Duration::from_secs(10);
            while pool.validity.pool.read().is_dormant(&wrongly) {
                assert!(Instant::now() < deadline, "the canary did not wake it");
                std::thread::yield_now();
            }
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            assert!(offered(&pool, &build).contains(&wrongly));
        }

        #[tokio::test]
        async fn an_admission_without_a_tip_is_not_classified() {
            let (pool, client) = dormancy_pool();
            let admitted = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            let tip = seal_canonical_tip(&pool);
            commit_block(&pool, 1, Vec::new(), Vec::new());
            pool.drain_dormancy_queue();

            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            assert!(offered(&pool, &build).contains(&admitted));
        }

        /// Only a node that seals blocks has a dormancy tip, so others admit and follow the chain
        /// without starting the classifier's thread.
        #[tokio::test]
        async fn a_node_without_a_dormancy_tip_never_starts_the_classifier() {
            let (pool, client) = build_integration_pool();
            add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            commit_block(&pool, 1, Vec::new(), Vec::new());
            assert!(pool.dormancy_classifier.get().is_none());
        }

        /// A sealed tip's state is unavailable until the engine inserts it, so admissions stop
        /// looking it up after the first miss and leave the queue for canonical maintenance.
        #[tokio::test]
        async fn admissions_skip_an_unavailable_tip_until_a_canonical_block() {
            let (pool, client) = dormancy_pool();
            let lookups = Arc::new(AtomicUsize::new(0));
            let available = Arc::new(AtomicBool::new(false));
            let (counted, inserted, state) =
                (Arc::clone(&lookups), Arc::clone(&available), client.clone());
            let classifier =
                DormancyClassifier::spawn(Arc::clone(&pool.validity.pool), move |hash| {
                    counted.fetch_add(1, Ordering::Relaxed);
                    if !inserted.load(Ordering::Relaxed) {
                        return Err(ProviderError::BlockHashNotFound(hash));
                    }
                    state.state_by_block_hash(hash)
                })
                .unwrap();
            assert!(pool.dormancy_classifier.set(Some(classifier)).is_ok());
            let tip = seal_canonical_tip(&pool);

            let first = admit_classified(&pool, &client).await;
            let second = admit_classified(&pool, &client).await;
            assert_eq!(lookups.load(Ordering::Relaxed), 1);

            available.store(true, Ordering::Relaxed);
            commit_block(&pool, 1, Vec::new(), Vec::new());
            pool.drain_dormancy_queue();
            assert_eq!(lookups.load(Ordering::Relaxed), 2);
            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            let offered = offered(&pool, &build);
            assert!(!offered.contains(&first) && !offered.contains(&second));
        }

        /// A waiting worker holds no state provider, and with it no database read transaction, so
        /// each wake at the same tip opens the tip's state again.
        #[tokio::test]
        async fn a_waiting_classifier_holds_no_tip_state() {
            let (pool, client) = build_integration_pool();
            let lookups = Arc::new(AtomicUsize::new(0));
            let (counted, state) = (Arc::clone(&lookups), client.clone());
            let classifier =
                DormancyClassifier::spawn(Arc::clone(&pool.validity.pool), move |hash| {
                    counted.fetch_add(1, Ordering::Relaxed);
                    state.state_by_block_hash(hash)
                })
                .unwrap();
            assert!(pool.dormancy_classifier.set(Some(classifier)).is_ok());
            seal_canonical_tip(&pool);

            admit_classified(&pool, &client).await;
            admit_classified(&pool, &client).await;
            assert_eq!(lookups.load(Ordering::Relaxed), 2);
        }

        /// A classification against the tip's state misses what the owning build wrote on top of
        /// it, so a write to the location the predicate reads keeps the transaction ready.
        #[rstest]
        #[case::pre_selection(true)]
        #[case::commit(false)]
        #[tokio::test]
        async fn a_write_by_the_owning_build_voids_a_later_classification(
            #[case] pre_selection: bool,
        ) {
            let (pool, client) = dormancy_pool();
            let tip = seal_canonical_tip(&pool);
            let writes = if pre_selection {
                slot_set_before_selection()
            } else {
                TransitionState::default()
            };
            let build = pool.begin_dormancy_build(tip, 2, Some(&writes), NO_CUTOFF).unwrap();
            let mut best = snapshot(&pool, &build);
            if !pre_selection {
                best.wake_by_state(&slot_written(SLOT));
            }

            let admitted = admit_classified(&pool, &client).await;

            build.seal(block_hash(2), &BundleState::default());
            assert!(offered(&pool, &begin(&pool, 3)).contains(&admitted));
        }

        #[tokio::test]
        async fn a_commit_offers_a_transaction_classified_before_the_snapshot() {
            let (pool, client) = dormancy_pool();
            let tip = seal_canonical_tip(&pool);
            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            let admitted = admit_classified(&pool, &client).await;
            let mut best = snapshot(&pool, &build);

            assert!(commit_all(&mut best).is_empty(), "the snapshot leaves it out");
            assert!(best.wake_by_state(&slot_written(SLOT)));
            assert_eq!(commit_all(&mut best), vec![admitted]);
        }

        /// The snapshot already holds a transaction classified after it, so a commit that wakes
        /// it offers nothing more, yet reports the wake for the builder to charge.
        #[tokio::test]
        async fn a_commit_reports_waking_a_transaction_classified_after_the_snapshot() {
            let (pool, client) = build_integration_pool();
            let (gate, _) = gate_classifier(&pool, &client);
            let tip = seal_canonical_tip(&pool);
            let admitted = add(&pool, gated(transaction(&client, true), slot_is_one())).await;
            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            let mut best = snapshot(&pool, &build);
            drop(gate);
            pool.drain_dormancy_queue();

            assert!(!best.wake_by_state(&slot_written(OTHER_SLOT)));
            assert!(best.wake_by_state(&slot_written(SLOT)));
            assert!(!best.wake_by_state(&slot_written(SLOT)), "it is no longer dormant");
            assert_eq!(commit_all(&mut best), vec![admitted], "offered once, by the snapshot");
        }

        #[tokio::test]
        async fn the_wakes_that_start_a_build_charge_what_the_build_before_classified() {
            let (pool, client) = build_integration_pool();
            let tip = seal_canonical_tip(&pool);
            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            let _ = snapshot(&pool, &build);
            let admitted = admit_classified(&pool, &client).await;
            build.seal(block_hash(2), &BundleState::default());

            let writes = slot_set_before_selection();
            let build =
                pool.begin_dormancy_build(block_hash(2), 3, Some(&writes), NO_CUTOFF).unwrap();
            assert!(build.clock().charged().is_some());
            assert_eq!(offered(&pool, &build), vec![admitted]);
        }

        /// The next build starts on the sealed block before canonical maintenance reaches it, so
        /// it relies on classifications made during the build before.
        #[tokio::test]
        async fn an_admission_mid_build_is_dormant_in_the_next_build_before_canonical_catches_up() {
            let (pool, client) = dormancy_pool();
            let tip = seal_canonical_tip(&pool);
            commit_block(&pool, 1, Vec::new(), Vec::new());
            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            let _ = snapshot(&pool, &build);
            let admitted = admit_classified(&pool, &client).await;

            let next_tip = canonical_block(&pool, 2).hash();
            build.seal(next_tip, &BundleState::default());
            let build =
                pool.begin_dormancy_build(next_tip, 3, Some(&no_writes), NO_CUTOFF).unwrap();
            assert!(!offered(&pool, &build).contains(&admitted));
        }

        #[tokio::test]
        async fn the_next_build_offers_what_a_commit_wakes_however_it_was_classified() {
            let (pool, client) = dormancy_pool();
            let (gate, _) = gate_classifier(&pool, &client);
            let tip = seal_canonical_tip(&pool);
            let mid_build = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            assert_eq!(offered(&pool, &build), vec![mid_build], "not classified yet");
            drop(gate);
            pool.drain_dormancy_queue();
            let next_tip = canonical_block(&pool, 2).hash();
            build.seal(next_tip, &BundleState::default());
            let between_builds =
                add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            commit_block(&pool, 2, Vec::new(), Vec::new());
            pool.drain_dormancy_queue();

            let build =
                pool.begin_dormancy_build(next_tip, 3, Some(&no_writes), NO_CUTOFF).unwrap();
            let mut best = snapshot(&pool, &build);
            assert!(commit_all(&mut best).is_empty(), "the snapshot leaves both out");
            assert!(best.wake_by_state(&slot_written(SLOT)));
            assert_eq!(sorted(commit_all(&mut best)), sorted(vec![mid_build, between_builds]));
        }

        /// One pass takes the whole queue chunk by chunk, past a first chunk it makes dormant or
        /// one of nothing but lane roots a gap left unable to be dormant. The gate holds the pass
        /// until all are queued.
        #[rstest]
        #[case::it_makes_dormant(false)]
        #[case::it_drops(true)]
        #[tokio::test]
        async fn a_pass_reaches_an_admission_queued_behind_a_chunk(#[case] gapped: bool) {
            let (pool, client) = dormancy_pool();
            let (gate, passes) = gate_classifier(&pool, &client);
            let tip = seal_canonical_tip(&pool);
            let behind = add(&pool, gated(transaction(&client, false), slot_is_one())).await;
            for _ in 0..DORMANCY_CLASSIFICATION_CHUNK {
                let signer = funded_signer(&client);
                let balance = U256::from(1_000_000_000_000_000_000u64);
                client.add_account(signer.address(), ExtendedAccount::new(1, balance));
                add(&pool, gated(signed_1559(&signer, 1), slot_is_one())).await;
                if gapped {
                    let lane_id = (signer.address(), U256::ZERO);
                    pool.validity.pool.write().set_lane_cursor(lane_id, LaneCursor::at(0));
                }
            }
            drop(gate);
            pool.drain_dormancy_queue();

            assert_eq!(passes.load(Ordering::Relaxed), 1);
            let no_writes = TransitionState::default();
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes), NO_CUTOFF).unwrap();
            assert!(!offered(&pool, &build).contains(&behind));
        }

        /// The net writes of a block that moved `CONTRACT`'s `slot` to one.
        fn block_wrote(slot: U256) -> BundleState {
            let mut written = BundleState::default();
            written.state.insert(
                CONTRACT,
                BundleAccount {
                    info: Some(AccountInfo::default()),
                    original_info: Some(AccountInfo::default()),
                    storage: [(slot, StorageSlot::new_changed(U256::ZERO, U256::from(1)))]
                        .into_iter()
                        .collect(),
                    status: AccountStatus::Changed,
                },
            );
            written
        }

        /// Adds `count` transactions from distinct senders and leaves each dormant on `blocker`
        /// on top of block 1.
        async fn dormant_on(
            pool: &IntegrationPool,
            client: &MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
            count: usize,
            blocker: &ValidityPredicate,
        ) -> Vec<TxHash> {
            let mut parked = Vec::with_capacity(count);
            for _ in 0..count {
                let transaction = gated(signed_1559(&funded_signer(client), 0), blocker.clone());
                parked.push(add(pool, transaction).await);
            }
            let parks = parked.iter().map(|hash| (*hash, blocker.clone())).collect::<Vec<_>>();
            seal(pool, 1, &parks);
            parked
        }

        fn sorted(mut hashes: Vec<TxHash>) -> Vec<TxHash> {
            hashes.sort();
            hashes
        }

        /// A validity clock that the first charge spends.
        fn tight_clock() -> ValidityClock {
            ValidityClock::new(Duration::ZERO)
        }

        thread_local! {
            /// The times [`scripted_time`] has yet to return. The last one repeats.
            static SCRIPTED_TIMES: RefCell<Vec<Instant>> = const { RefCell::new(Vec::new()) };
        }

        /// The next scripted time.
        fn scripted_time() -> Instant {
            SCRIPTED_TIMES
                .with_borrow_mut(|times| if times.len() > 1 { times.remove(0) } else { times[0] })
        }

        /// Scripts the time the validity store reads while it wakes dormant transactions at the
        /// start of a build: each of `seconds` is the time of one read, counted from the first.
        fn script_build_start_time(pool: &IntegrationPool, seconds: &[u64]) {
            let first = Instant::now();
            SCRIPTED_TIMES
                .set(seconds.iter().map(|offset| first + Duration::from_secs(*offset)).collect());
            pool.validity.pool.write().set_now(scripted_time);
        }

        /// Fails until block 2.
        fn from_block_two() -> ValidityPredicate {
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(2),
            }
        }

        /// Once a build's validity clock is spent, its snapshot offers no validity transaction,
        /// whether the pool still holds it or the snapshot had already buffered it behind a
        /// yielded lane head, and it offers no standard transaction sequenced behind one.
        /// Standard transactions in other lanes are still offered. Pulling the first validity
        /// transaction is charged, so it is what spends the clock here.
        #[rstest]
        #[case::owning_build(true)]
        #[case::other_build(false)]
        #[tokio::test]
        async fn a_snapshot_offers_no_validity_transaction_once_the_clock_is_spent(
            #[case] owner: bool,
        ) {
            let (pool, client) = build_integration_pool();
            let lane = funded_signer(&client);
            let head = add(&pool, validity_1559(&lane, 0, 3_000)).await;
            add(&pool, validity_1559(&lane, 1, 3_000)).await;
            add(&pool, signed_1559(&lane, 2)).await;
            for _ in 0..4 {
                add(&pool, validity_1559(&funded_signer(&client), 0, 2_000)).await;
            }
            let standard = add(&pool, signed_1559(&funded_signer(&client), 0)).await;
            let build = owner.then(|| begin(&pool, 1));
            let mut best = pool.best_transactions_with_attributes_and_parking(
                BestTransactionsAttributes::new(0, None),
                build.as_ref(),
            );

            let clock = tight_clock();
            best.set_validity_clock(clock.clone());

            let first = best.next().expect("the highest-priority transaction is offered");
            assert_eq!(*first.hash(), head);
            assert!(clock.is_spent());
            best.mark_committed(&first);

            assert_eq!(commit_all(&mut best), vec![standard]);
        }

        /// A build whose validity clock is spent wakes no dormant transaction. Its seal settles
        /// the wake instead: a transaction the block's writes may satisfy is offered to the next
        /// build, and one they cannot satisfy stays dormant.
        #[rstest]
        #[case::watched_slot_written(SLOT, true)]
        #[case::other_slot_written(OTHER_SLOT, false)]
        #[tokio::test]
        async fn a_seal_settles_the_wake_a_spent_clock_skipped(
            #[case] slot: U256,
            #[case] offered_next: bool,
        ) {
            let (pool, client) = build_integration_pool();
            let parked = dormant_on(&pool, &client, 1, &slot_is_one()).await[0];
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);
            let clock = tight_clock();
            best.set_validity_clock(clock.clone());

            clock.charge(Duration::ZERO);
            assert!(!best.wake_by_state(&slot_written(slot)));
            assert!(commit_all(&mut best).is_empty());
            drop(best);
            build.seal(block_hash(2), &block_wrote(slot));

            assert_eq!(offered(&pool, &begin(&pool, 3)).contains(&parked), offered_next);
        }

        /// A dormant transaction a wake offered before the build's validity clock was spent is
        /// not offered afterwards. It is no longer dormant, so the next build offers it.
        #[tokio::test]
        async fn a_spent_clock_withholds_what_a_wake_already_offered() {
            let (pool, client) = build_integration_pool();
            let parked = dormant_on(&pool, &client, 2, &slot_is_one()).await;
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);

            let clock = tight_clock();
            best.set_validity_clock(clock.clone());

            assert!(best.wake_by_state(&slot_written(SLOT)));
            clock.charge(Duration::ZERO);
            assert!(commit_all(&mut best).is_empty());
            drop(best);
            build.seal(block_hash(2), &BundleState::default());

            assert_eq!(sorted(offered(&pool, &begin(&pool, 3))), sorted(parked));
        }

        /// A commit wake that runs out of time wakes one batch and leaves the rest dormant for
        /// the rest of the build. The seal then wakes them, so the next build offers them all.
        #[tokio::test]
        async fn a_commit_wake_cut_short_is_settled_at_seal() {
            let (pool, client) = build_integration_pool();
            let parked = dormant_on(&pool, &client, WAKE_BATCH + 3, &slot_is_one()).await;
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);

            // An open clock with nothing left: the wake runs one batch.
            best.set_validity_clock(tight_clock());

            assert!(best.wake_by_state(&slot_written(SLOT)));
            assert_eq!(commit_all(&mut best).len(), WAKE_BATCH);
            assert!(!best.wake_by_state(&slot_written(OTHER_SLOT)));
            assert!(commit_all(&mut best).is_empty(), "the rest stay dormant in this build");
            drop(best);
            build.seal(block_hash(2), &block_wrote(SLOT));

            assert_eq!(sorted(offered(&pool, &begin(&pool, 3))), sorted(parked));
        }

        /// The wakes that start a build are charged at most half of its validity budget. Here
        /// they wake one batch, and by the time it is done more than the whole budget has passed.
        /// They stop there and are charged their half and no more, so selection still offers
        /// validity transactions, the woken batch among them. The transactions left dormant are
        /// woken when the build seals, by the block's height or its writes, so the next build
        /// offers them all. A build that wakes nothing charges nothing.
        #[rstest]
        #[case::block_number(from_block_two(), TransitionState::default(), BundleState::default())]
        #[case::pre_selection_write(slot_is_one(), slot_set_before_selection(), block_wrote(SLOT))]
        #[tokio::test]
        async fn a_build_start_wake_over_its_share_leaves_selection_the_rest(
            #[case] blocker: ValidityPredicate,
            #[case] pre_selection: TransitionState,
            #[case] written: BundleState,
        ) {
            let (pool, client) = build_integration_pool();
            let idle = begin(&pool, 1);
            assert_eq!(idle.clock().charged(), None);
            drop(idle);
            let parked = dormant_on(&pool, &client, 2 * WAKE_BATCH + 3, &blocker).await;
            let ready = add(&pool, validity_1559(&funded_signer(&client), 0, 2_000)).await;
            script_build_start_time(&pool, &[0, 1, 30]);

            let build = pool
                .begin_dormancy_build(
                    block_hash(1),
                    2,
                    Some(&pre_selection),
                    Duration::from_secs(10),
                )
                .expect("no other build owns the index");
            assert_eq!(build.clock().charged(), Some(Duration::from_secs(5)));
            let mut best = snapshot(&pool, &build);
            best.set_validity_clock(build.clock());
            let selected = commit_all(&mut best);
            assert_eq!(selected.len(), WAKE_BATCH + 1);
            assert!(selected.contains(&ready));
            drop(best);
            build.seal(block_hash(2), &written);

            let pooled = parked.into_iter().chain([ready]).collect();
            assert_eq!(sorted(offered(&pool, &begin(&pool, 3))), sorted(pooled));
        }

        /// The wakes that start a build wake nothing when their share of the validity budget
        /// has passed before the first batch, or when the build has no budget to share.
        /// Selection still offers a validity transaction, and the seal wakes what stayed
        /// dormant, so the next build offers it all.
        #[rstest]
        #[case::share_already_used(Duration::from_secs(10))]
        #[case::no_budget(Duration::ZERO)]
        #[tokio::test]
        async fn a_build_start_wake_with_no_time_wakes_nothing(#[case] cutoff: Duration) {
            let (pool, client) = build_integration_pool();
            let parked = dormant_on(&pool, &client, WAKE_BATCH + 3, &from_block_two()).await;
            let ready = add(&pool, validity_1559(&funded_signer(&client), 0, 2_000)).await;
            script_build_start_time(&pool, &[0, 30]);

            let no_writes = TransitionState::default();
            let build = pool
                .begin_dormancy_build(block_hash(1), 2, Some(&no_writes), cutoff)
                .expect("no other build owns the index");
            assert!(!build.clock().is_spent());
            let mut best = snapshot(&pool, &build);
            best.set_validity_clock(build.clock());
            assert_eq!(commit_all(&mut best), vec![ready]);
            drop(best);
            build.seal(block_hash(2), &BundleState::default());

            let pooled = parked.into_iter().chain([ready]).collect();
            assert_eq!(sorted(offered(&pool, &begin(&pool, 3))), sorted(pooled));
        }
    }

    /// The diagnosed reason a validity transaction opted into with
    /// [`BasePooledTransaction::with_pool_full_diagnosis`] was rejected for.
    fn pool_full_reason(error: &PoolError) -> ValidityPoolFullReason {
        ValidityPoolFullReason::from_pool_error(error)
            .unwrap_or_else(|| panic!("expected a diagnosed pool-full rejection, got {error:?}"))
    }

    #[tokio::test]
    async fn validity_admission_priority_fee_floor_on_count_cap_admits_at_reported_wei() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let low_incumbent_signer = funded_signer(&client);
        let high_incumbent_signer = funded_signer(&client);
        let low_incumbent = add(
            &pool,
            signed_1559_with_fees(&low_incumbent_signer, 0, 10_000_000_000, 1_000_000_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        let high_incumbent = add(
            &pool,
            signed_1559_with_fees(&high_incumbent_signer, 0, 10_000_000_000, 2_000_000_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;

        let challenger = funded_signer(&client);
        let under_floor = pool
            .add_transaction(
                TransactionOrigin::Private,
                signed_1559_with_fees(&challenger, 0, 10_000_000_000, 500_000_000)
                    .with_validity_predicates(expiry_predicates())
                    .with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        let reason = pool_full_reason(&under_floor);
        assert_eq!(
            reason,
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 1_000_000_001 }
        );

        // Tying the incumbent still loses because newer arrivals evict before older residents.
        let tied = pool
            .add_transaction(
                TransactionOrigin::Private,
                signed_1559_with_fees(&challenger, 0, 10_000_000_000, 1_000_000_000)
                    .with_validity_predicates(expiry_predicates())
                    .with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            pool_full_reason(&tied),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 1_000_000_001 }
        ));
        assert_store(&pool, low_incumbent, PoolStore::Validity);

        // Submitting at the exact reported priority fee evicts the lowest incumbent and enters.
        let admitted_tx = signed_1559_with_fees(&challenger, 0, 10_000_000_000, 1_000_000_001)
            .with_validity_predicates(expiry_predicates());
        let admitted_hash = *admitted_tx.hash();
        pool.add_transaction(TransactionOrigin::Private, admitted_tx.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, low_incumbent);
        assert_store(&pool, high_incumbent, PoolStore::Validity);
        assert_store(&pool, admitted_hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_byte_cap_accounts_for_multi_entry_and_multi_tx_lane_eviction() {
        let (pool, client) = build_integration_pool();
        let signer_b = funded_signer(&client);
        let signer_c = funded_signer(&client);
        let signer_d = funded_signer(&client);
        let b0 = signed_1559_with_fees(&signer_b, 0, 50_000, 10_000)
            .with_validity_predicates(expiry_predicates());
        let b1 = signed_1559_with_fees(&signer_b, 1, 50_000, 4_000)
            .with_validity_predicates(expiry_predicates());
        let c0 = signed_1559_with_fees(&signer_c, 0, 50_000, 5_000)
            .with_validity_predicates(expiry_predicates());
        let d0 = signed_1559_with_fees(&signer_d, 0, 50_000, 8_000)
            .with_validity_predicates(expiry_predicates());
        let small_total = b0.size() + b1.size() + c0.size() + d0.size();
        let pool = pool
            .with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_size(small_total));
        let b0_hash = add(&pool, b0).await;
        let b1_hash = add(&pool, b1).await;
        let c0_hash = add(&pool, c0).await;
        let d0_hash = add(&pool, d0).await;

        let mut large_predicates = expiry_predicates();
        for slot in 0..8u64 {
            large_predicates.push(ValidityPredicate::Storage {
                address: Address::repeat_byte(0xab),
                slot: U256::from(slot),
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            });
        }
        let challenger = funded_signer(&client);
        let low_large = signed_1559_with_fees(&challenger, 0, 50_000, 2_000)
            .with_validity_predicates(large_predicates.clone());
        assert!(low_large.size() > pool.get(&b1_hash).unwrap().transaction.size());
        assert!(
            low_large.size()
                <= pool.get(&b1_hash).unwrap().transaction.size()
                    + pool.get(&c0_hash).unwrap().transaction.size()
        );

        // Evicting `b1` (4_000) exposes `b0` (10_000), so the second victim needed for bytes is `c0` (5_000).
        let err = pool
            .add_transaction(TransactionOrigin::Private, low_large.with_pool_full_diagnosis())
            .await
            .unwrap_err();
        assert!(matches!(
            pool_full_reason(&err),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 5_001 }
        ));

        // Below 5_001 (`4_500` beats `b1` alone, not `c0`) still fails to fit.
        let below_second = signed_1559_with_fees(&challenger, 0, 50_000, 4_500)
            .with_validity_predicates(large_predicates.clone());
        let err = pool
            .add_transaction(TransactionOrigin::Private, below_second.with_pool_full_diagnosis())
            .await
            .unwrap_err();
        assert!(matches!(
            pool_full_reason(&err),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 5_001 }
        ));
        assert_gone(&pool, b1_hash);
        assert_store(&pool, c0_hash, PoolStore::Validity);

        // At 5_001 wei, `c0` is displaced and the large transaction fits alongside `b0` and `d0`.
        let at_reported = signed_1559_with_fees(&challenger, 0, 50_000, 5_001)
            .with_validity_predicates(large_predicates);
        let admitted_hash = *at_reported.hash();
        pool.add_transaction(TransactionOrigin::Private, at_reported.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, c0_hash);
        assert_store(&pool, b0_hash, PoolStore::Validity);
        assert_store(&pool, d0_hash, PoolStore::Validity);
        assert_store(&pool, admitted_hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_reports_fee_cap_too_low_when_priority_fee_already_meets_floor() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number: 1,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + 2,
                ..Default::default()
            },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 1_500,
            pending_block_blob_fee: None,
            changed_accounts: Vec::new(),
            mined_transactions: Vec::new(),
            update_kind: PoolUpdateKind::Commit,
        });
        let incumbent_signer = funded_signer(&client);
        let incumbent = add(
            &pool,
            signed_1559_with_fees(&incumbent_signer, 0, 5_000, 1_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;

        let challenger = funded_signer(&client);
        let capped = signed_1559_with_fees(&challenger, 0, 2_200, 2_000)
            .with_validity_predicates(expiry_predicates());
        let err = pool
            .add_transaction(TransactionOrigin::Private, capped.with_pool_full_diagnosis())
            .await
            .unwrap_err();
        assert!(matches!(
            pool_full_reason(&err),
            ValidityPoolFullReason::FeeCapTooLow {
                min_max_fee_per_gas: 2_501,
                base_fee_per_gas: 1_500,
                required_priority_fee_per_gas: 1_001,
            }
        ));
        assert_store(&pool, incumbent, PoolStore::Validity);

        let below_min_cap = signed_1559_with_fees(&challenger, 0, 2_500, 2_000)
            .with_validity_predicates(expiry_predicates());
        assert!(
            pool.add_transaction(
                TransactionOrigin::Private,
                below_min_cap.with_pool_full_diagnosis()
            )
            .await
            .is_err()
        );

        let sufficient_cap = signed_1559_with_fees(&challenger, 0, 2_501, 2_000)
            .with_validity_predicates(expiry_predicates());
        let admitted_hash = *sufficient_cap.hash();
        pool.add_transaction(TransactionOrigin::Private, sufficient_cap.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, incumbent);
        assert_store(&pool, admitted_hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_diagnoses_non_fee_blockers() {
        // 1. Per-sender slot limit reached.
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(
            ValidityPoolLimits::inherit().with_max_txs(10).with_max_account_slots(1),
        );
        let slot_limited = funded_signer(&client);
        add(&pool, validity_1559(&slot_limited, 0, 10_000)).await;
        let err = pool
            .add_transaction(
                TransactionOrigin::Private,
                validity_1559(&slot_limited, 1, 50_000).with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            pool_full_reason(&err),
            ValidityPoolFullReason::SenderSlotLimitReached { sender, max_account_slots: 1 } if sender == slot_limited.address()
        ));

        // 2. Nonce gap behind missing nonce.
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let incumbent = funded_signer(&client);
        add(&pool, validity_1559(&incumbent, 0, 5_000)).await;
        let gapped = funded_signer(&client);
        let err = pool
            .add_transaction(
                TransactionOrigin::Private,
                validity_1559(&gapped, 2, 100_000).with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            pool_full_reason(&err),
            ValidityPoolFullReason::NonceGap { expected_nonce: 0, tx_nonce: 2 }
        ));

        // 3. Earlier transaction in same sender lane caps the lane's effective priority fee.
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let chained = funded_signer(&client);
        let rival = funded_signer(&client);
        add(&pool, validity_1559(&chained, 0, 3_000)).await;
        add(&pool, validity_1559(&rival, 0, 5_000)).await;
        let err = pool
            .add_transaction(
                TransactionOrigin::Private,
                validity_1559(&chained, 1, 100_000).with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            pool_full_reason(&err),
            ValidityPoolFullReason::AncestorUnderpriced {
                ancestor_priority_fee_per_gas: 3_000,
                required_priority_fee_per_gas: 5_001,
            }
        ));

        // 4. Earlier transaction in same sender lane sits below pending base fee.
        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number: 1,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + 2,
                ..Default::default()
            },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 4_000,
            pending_block_blob_fee: None,
            changed_accounts: Vec::new(),
            mined_transactions: Vec::new(),
            update_kind: PoolUpdateKind::Commit,
        });
        let err = pool
            .add_transaction(
                TransactionOrigin::Private,
                validity_1559(&chained, 1, 100_000).with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            pool_full_reason(&err),
            ValidityPoolFullReason::AncestorFeeCapBelowBaseFee {
                ancestor_max_fee_per_gas: 3_000,
                base_fee_per_gas: 4_000,
            }
        ));

        // 5. Transaction size exceeds total pool capacity.
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_size(64));
        let oversized_signer = funded_signer(&client);
        let err = pool
            .add_transaction(
                TransactionOrigin::Private,
                validity_1559(&oversized_signer, 0, 50_000).with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert!(matches!(pool_full_reason(&err), ValidityPoolFullReason::InsufficientCapacity));
    }

    #[tokio::test]
    async fn validity_admission_fractional_coinbase_tip_resident_rounds_to_exact_wei() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let incumbent_signer = funded_signer(&client);
        let probe = tipping_eoa_base_tx(&incumbent_signer, None, 0, U256::from(1));
        let gas_limit = probe.gas_limit();
        // 7 wei/gas plus 5 wei remainder: 7 wei/gas loses, 8 wei/gas strictly beats it.
        let fractional_tip = U256::from(gas_limit) * U256::from(7) + U256::from(5);
        let incumbent = add(
            &pool,
            tipping_eoa_base_tx(&incumbent_signer, None, 0, fractional_tip)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;

        let challenger = funded_signer(&client);
        let err = pool
            .add_transaction(
                TransactionOrigin::Private,
                signed_1559_with_fees(&challenger, 0, 1_000, 5)
                    .with_validity_predicates(expiry_predicates())
                    .with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            pool_full_reason(&err),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 8 }
        ));

        let below = signed_1559_with_fees(&challenger, 0, 1_000, 7)
            .with_validity_predicates(expiry_predicates());
        assert!(
            pool.add_transaction(TransactionOrigin::Private, below.with_pool_full_diagnosis())
                .await
                .is_err()
        );
        assert_store(&pool, incumbent, PoolStore::Validity);

        let exact = signed_1559_with_fees(&challenger, 0, 1_000, 8)
            .with_validity_predicates(expiry_predicates());
        let exact_hash = *exact.hash();
        pool.add_transaction(TransactionOrigin::Private, exact.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, incumbent);
        assert_store(&pool, exact_hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_coinbase_tip_below_floor_reports_coinbase_tip_remedy() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let incumbent_signer = funded_signer(&client);
        let incumbent = add(
            &pool,
            signed_1559_with_fees(&incumbent_signer, 0, 1_000, 100)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;

        let challenger = funded_signer(&client);
        let low_coinbase = tipping_eoa_base_tx(
            &challenger,
            None,
            0,
            U256::from(50) * U256::from(TIPPING_GAS_LIMIT),
        )
        .with_validity_predicates(expiry_predicates());
        let err = pool
            .add_transaction(TransactionOrigin::Private, low_coinbase.with_pool_full_diagnosis())
            .await
            .unwrap_err();
        let expected_min_tip = U256::from(100) * U256::from(TIPPING_GAS_LIMIT) + U256::from(1);
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::CoinbaseTipTooLow {
                min_coinbase_tip: expected_min_tip,
                gas_limit: TIPPING_GAS_LIMIT,
                min_max_fee_per_gas: 0,
                required_priority_fee_per_gas: 101,
            }
        );

        let tied_coinbase =
            tipping_eoa_base_tx(&challenger, None, 0, expected_min_tip - U256::from(1))
                .with_validity_predicates(expiry_predicates());
        assert!(
            pool.add_transaction(
                TransactionOrigin::Private,
                tied_coinbase.with_pool_full_diagnosis()
            )
            .await
            .is_err()
        );
        assert_store(&pool, incumbent, PoolStore::Validity);

        let winning_coinbase = tipping_eoa_base_tx(&challenger, None, 0, expected_min_tip)
            .with_validity_predicates(expiry_predicates());
        let winning_hash = *winning_coinbase.hash();
        pool.add_transaction(
            TransactionOrigin::Private,
            winning_coinbase.with_pool_full_diagnosis(),
        )
        .await
        .unwrap();
        assert_gone(&pool, incumbent);
        assert_store(&pool, winning_hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_priority_fee_floor_honors_fewer_predicates_at_equal_tip() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let resident_signer = funded_signer(&client);
        let resident = add(
            &pool,
            signed_1559_with_fees(&resident_signer, 0, 100, 5)
                .with_validity_predicates(expiry_predicates_with_extra(1)),
        )
        .await;

        let challenger = funded_signer(&client);
        let err = pool
            .add_transaction(
                TransactionOrigin::Private,
                signed_1559_with_fees(&challenger, 0, 100, 4)
                    .with_validity_predicates(expiry_predicates())
                    .with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 5 }
        );
        assert_store(&pool, resident, PoolStore::Validity);

        let at_floor = signed_1559_with_fees(&challenger, 0, 100, 5)
            .with_validity_predicates(expiry_predicates());
        let admitted = *at_floor.hash();
        pool.add_transaction(TransactionOrigin::Private, at_floor.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, resident);
        assert_store(&pool, admitted, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_fee_cap_floor_honors_fewer_predicates_at_equal_bid() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number: 1,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + 2,
                ..Default::default()
            },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 10,
            pending_block_blob_fee: None,
            changed_accounts: Vec::new(),
            mined_transactions: Vec::new(),
            update_kind: PoolUpdateKind::Commit,
        });
        let resident_signer = funded_signer(&client);
        // Above the 10 wei/gas base fee, the resident's 15 wei/gas fee cap leaves
        // 5 wei/gas for its tip, capping what it actually bids.
        let resident = add(
            &pool,
            signed_1559_with_fees(&resident_signer, 0, 15, 14)
                .with_validity_predicates(expiry_predicates_with_extra(1)),
        )
        .await;

        let challenger = funded_signer(&client);
        let below_floor = signed_1559_with_fees(&challenger, 0, 14, 5)
            .with_validity_predicates(expiry_predicates())
            .with_pool_full_diagnosis();
        let err = pool.add_transaction(TransactionOrigin::Private, below_floor).await.unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::FeeCapTooLow {
                min_max_fee_per_gas: 15,
                base_fee_per_gas: 10,
                required_priority_fee_per_gas: 5,
            }
        );
        assert_store(&pool, resident, PoolStore::Validity);

        let at_floor = signed_1559_with_fees(&challenger, 0, 15, 5)
            .with_validity_predicates(expiry_predicates());
        let admitted = *at_floor.hash();
        pool.add_transaction(TransactionOrigin::Private, at_floor.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, resident);
        assert_store(&pool, admitted, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_coinbase_tip_floor_honors_fewer_predicates_at_equal_bid() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let resident_signer = funded_signer(&client);
        let resident = add(
            &pool,
            signed_1559_with_fees(&resident_signer, 0, 1_000, 100)
                .with_validity_predicates(expiry_predicates_with_extra(1)),
        )
        .await;

        let challenger = funded_signer(&client);
        let min_tip = U256::from(100) * U256::from(TIPPING_GAS_LIMIT);
        let low_coinbase = tipping_eoa_base_tx(&challenger, None, 0, min_tip / U256::from(2))
            .with_validity_predicates(expiry_predicates())
            .with_pool_full_diagnosis();
        let err = pool.add_transaction(TransactionOrigin::Private, low_coinbase).await.unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::CoinbaseTipTooLow {
                min_coinbase_tip: min_tip,
                gas_limit: TIPPING_GAS_LIMIT,
                min_max_fee_per_gas: 0,
                required_priority_fee_per_gas: 100,
            }
        );
        assert_store(&pool, resident, PoolStore::Validity);

        let below = tipping_eoa_base_tx(&challenger, None, 0, min_tip - U256::from(1))
            .with_validity_predicates(expiry_predicates());
        let err = pool
            .add_transaction(TransactionOrigin::Private, below.with_pool_full_diagnosis())
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::CoinbaseTipTooLow {
                min_coinbase_tip: min_tip,
                gas_limit: TIPPING_GAS_LIMIT,
                min_max_fee_per_gas: 0,
                required_priority_fee_per_gas: 100,
            }
        );
        assert_store(&pool, resident, PoolStore::Validity);

        let at_floor = tipping_eoa_base_tx(&challenger, None, 0, min_tip)
            .with_validity_predicates(expiry_predicates());
        let admitted = *at_floor.hash();
        pool.add_transaction(TransactionOrigin::Private, at_floor.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, resident);
        assert_store(&pool, admitted, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_priority_fee_floor_honors_fewer_predicates_against_coinbase_bid() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let resident_signer = funded_signer(&client);
        let resident = add(
            &pool,
            tipping_eoa_base_tx(
                &resident_signer,
                None,
                0,
                U256::from(100) * U256::from(TIPPING_GAS_LIMIT),
            )
            .with_validity_predicates(expiry_predicates_with_extra(1)),
        )
        .await;

        let challenger = funded_signer(&client);
        let under_floor = signed_1559_with_fees(&challenger, 0, 1_000, 99)
            .with_validity_predicates(expiry_predicates())
            .with_pool_full_diagnosis();
        let err = pool.add_transaction(TransactionOrigin::Private, under_floor).await.unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 100 }
        );
        assert_store(&pool, resident, PoolStore::Validity);

        let at_floor = signed_1559_with_fees(&challenger, 0, 1_000, 100)
            .with_validity_predicates(expiry_predicates());
        let admitted = *at_floor.hash();
        pool.add_transaction(TransactionOrigin::Private, at_floor.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, resident);
        assert_store(&pool, admitted, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_ancestor_underpriced_reports_tie_aware_floor() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let chained = funded_signer(&client);
        let rival = funded_signer(&client);
        let ancestor = add(
            &pool,
            signed_1559_with_fees(&chained, 0, 3_000, 3_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        let blocker = add(
            &pool,
            signed_1559_with_fees(&rival, 0, 5_000, 5_000)
                .with_validity_predicates(expiry_predicates_with_extra(1)),
        )
        .await;

        let err = pool
            .add_transaction(
                TransactionOrigin::Private,
                signed_1559_with_fees(&chained, 1, 100_000, 100_000)
                    .with_validity_predicates(expiry_predicates())
                    .with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::AncestorUnderpriced {
                ancestor_priority_fee_per_gas: 3_000,
                required_priority_fee_per_gas: 5_000,
            }
        );
        assert_store(&pool, ancestor, PoolStore::Validity);
        assert_store(&pool, blocker, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_ancestor_tie_breaks_by_predicates_before_rejecting() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let chained = funded_signer(&client);
        let rival = funded_signer(&client);
        let ancestor = add(
            &pool,
            signed_1559_with_fees(&chained, 0, 5_000, 5_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;
        let rival_hash = add(
            &pool,
            signed_1559_with_fees(&rival, 0, 5_000, 5_000)
                .with_validity_predicates(expiry_predicates_with_extra(1)),
        )
        .await;

        let under_floor = signed_1559_with_fees(&chained, 1, 5_000, 4_000)
            .with_validity_predicates(expiry_predicates())
            .with_pool_full_diagnosis();
        let err = pool.add_transaction(TransactionOrigin::Private, under_floor).await.unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 5_000 }
        );
        assert_store(&pool, ancestor, PoolStore::Validity);
        assert_store(&pool, rival_hash, PoolStore::Validity);

        let at_floor = signed_1559_with_fees(&chained, 1, 5_000, 5_000)
            .with_validity_predicates(expiry_predicates());
        let admitted = *at_floor.hash();
        pool.add_transaction(TransactionOrigin::Private, at_floor.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, rival_hash);
        assert_store(&pool, ancestor, PoolStore::Validity);
        assert_store(&pool, admitted, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_backed_coinbase_tip_below_base_fee_reports_zero_priority_fee() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number: 1,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + 2,
                ..Default::default()
            },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 1_500,
            pending_block_blob_fee: None,
            changed_accounts: Vec::new(),
            mined_transactions: Vec::new(),
            update_kind: PoolUpdateKind::Commit,
        });
        let incumbent_signer = funded_signer(&client);
        add(
            &pool,
            signed_1559_with_fees(&incumbent_signer, 0, 5_000, 100)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;

        // `TIPPING_MAX_FEE_PER_GAS` is 1_000 (< base_fee 1_500), while 500 wei/gas coinbase tip beats 100.
        let challenger = funded_signer(&client);
        let below_base = tipping_eoa_base_tx(
            &challenger,
            None,
            0,
            U256::from(500) * U256::from(TIPPING_GAS_LIMIT),
        )
        .with_validity_predicates(expiry_predicates());
        let err = pool
            .add_transaction(TransactionOrigin::Private, below_base.with_pool_full_diagnosis())
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::FeeCapTooLow {
                min_max_fee_per_gas: 1_500,
                base_fee_per_gas: 1_500,
                required_priority_fee_per_gas: 0,
            }
        );
    }

    #[tokio::test]
    async fn validity_admission_low_coinbase_tip_below_base_fee_reports_the_fee_cap_it_also_needs()
    {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number: 1,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + 2,
                ..Default::default()
            },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 1_500,
            pending_block_blob_fee: None,
            changed_accounts: Vec::new(),
            mined_transactions: Vec::new(),
            update_kind: PoolUpdateKind::Commit,
        });
        let incumbent = add(
            &pool,
            signed_1559_with_fees(&funded_signer(&client), 0, 5_000, 100)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;

        // A 50 wei/gas coinbase tip loses to the 100 wei/gas resident, and
        // `TIPPING_MAX_FEE_PER_GAS` (1_000) is under the 1_500 base fee as well.
        let challenger = funded_signer(&client);
        let coinbase_tip = |per_gas: u64, max_fee_per_gas: u128| {
            tipping_base_tx_with_fees(
                &challenger,
                None,
                U256::ZERO,
                0,
                0,
                U256::from(per_gas) * U256::from(TIPPING_GAS_LIMIT),
                (0, max_fee_per_gas),
            )
            .with_validity_predicates(expiry_predicates())
            .with_pool_full_diagnosis()
        };
        let err = pool
            .add_transaction(TransactionOrigin::Private, coinbase_tip(50, TIPPING_MAX_FEE_PER_GAS))
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::CoinbaseTipTooLow {
                min_coinbase_tip: U256::from(100) * U256::from(TIPPING_GAS_LIMIT) + U256::from(1),
                gas_limit: TIPPING_GAS_LIMIT,
                min_max_fee_per_gas: 1_500,
                required_priority_fee_per_gas: 101,
            }
        );

        // The coinbase tip alone is not enough: the fee cap still cannot pay the base fee.
        let err = pool
            .add_transaction(TransactionOrigin::Private, coinbase_tip(101, TIPPING_MAX_FEE_PER_GAS))
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::FeeCapTooLow {
                min_max_fee_per_gas: 1_500,
                base_fee_per_gas: 1_500,
                required_priority_fee_per_gas: 0,
            }
        );
        assert_store(&pool, incumbent, PoolStore::Validity);

        // Both reported minimums together admit.
        let admitted = coinbase_tip(101, 1_500);
        let admitted_hash = *admitted.hash();
        pool.add_transaction(TransactionOrigin::Private, admitted).await.unwrap();
        assert_gone(&pool, incumbent);
        assert_store(&pool, admitted_hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_byte_cap_reranks_coinbase_tip_restored_by_first_eviction() {
        let (pool, client) = build_integration_pool();
        let overcommitted = signer();
        let tip_amount = U256::from(600) * U256::from(TIPPING_GAS_LIMIT);
        // Covers `2 * tipping_fees()` for guard admission and `1 * (tipping_fees() + tip_amount)` once one leaves,
        // but not `2 * (tipping_fees() + tip_amount)` while both are resident.
        let balance = U256::from(2) * tipping_fees() + tip_amount / U256::from(2);
        client.add_account(overcommitted.address(), ExtendedAccount::new(0, balance));

        let first = tipping_base_tx(&overcommitted, None, U256::from(1), 0, 0, tip_amount)
            .with_validity_predicates(expiry_predicates());
        let second = tipping_base_tx(&overcommitted, None, U256::from(2), 0, 0, tip_amount)
            .with_validity_predicates(expiry_predicates());
        let validated_first_size = pool
            .validator()
            .validate_transaction(TransactionOrigin::External, first.clone())
            .await
            .as_valid_transaction()
            .unwrap()
            .transaction()
            .size();
        let validated_second_size = pool
            .validator()
            .validate_transaction(TransactionOrigin::External, second.clone())
            .await
            .as_valid_transaction()
            .unwrap()
            .transaction()
            .size();
        let pool = pool.with_validity_pool_limits(
            ValidityPoolLimits::inherit()
                .with_max_size(validated_first_size + validated_second_size),
        );
        let first_hash = add(&pool, first).await;
        let second_hash = add(&pool, second).await;

        let mut large_predicates = expiry_predicates();
        for slot in 0..20u64 {
            large_predicates.push(ValidityPredicate::Storage {
                address: Address::repeat_byte(0xab),
                slot: U256::from(slot),
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            });
        }
        let challenger = funded_signer(&client);
        let zero_large = signed_1559_with_fees(&challenger, 0, 50_000, 0)
            .with_validity_predicates(large_predicates.clone());
        assert!(zero_large.size() > pool.get(&first_hash).unwrap().transaction.size());
        assert!(zero_large.size() <= pool.validity_pool_occupancy().1);

        // At 0 wei/gas, `zero_large` evicts first so both unbacked txs stay pooled; simulation must see
        // that evicting the first restores the second's 600 wei/gas coinbase tip, requiring 601 wei/gas.
        let err = pool
            .add_transaction(TransactionOrigin::Private, zero_large.with_pool_full_diagnosis())
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 601 }
        );
        assert_store(&pool, first_hash, PoolStore::Validity);
        assert_store(&pool, second_hash, PoolStore::Validity);

        // 600 wei/gas evicts one of the pair, restoring 600 wei/gas on the survivor, and loses the tie.
        let at_600 = signed_1559_with_fees(&challenger, 0, 50_000, 600)
            .with_validity_predicates(large_predicates.clone());
        assert!(
            pool.add_transaction(TransactionOrigin::Private, at_600.with_pool_full_diagnosis())
                .await
                .is_err()
        );

        // 601 wei/gas outranks the restored 600 wei/gas survivor and enters the pool.
        let at_601 = signed_1559_with_fees(&challenger, 0, 50_000, 601)
            .with_validity_predicates(large_predicates);
        let admitted_hash = *at_601.hash();
        pool.add_transaction(TransactionOrigin::Private, at_601.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_store(&pool, admitted_hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_byte_cap_keeps_max_displaced_tip_when_restored_backing_lowers_bid()
    {
        let (pool, client) = build_integration_pool();
        let overcommitted = signer();
        let low_coinbase_tip = U256::from(50) * U256::from(TIPPING_GAS_LIMIT);
        // Covers `2 * tipping_fees()` for guard admission and `1 * (tipping_fees() + low_coinbase_tip)` once one leaves,
        // but not `2 * (tipping_fees() + low_coinbase_tip)` while both are resident.
        let balance = U256::from(2) * tipping_fees() + low_coinbase_tip / U256::from(2);
        client.add_account(overcommitted.address(), ExtendedAccount::new(0, balance));

        // While unbacked, both bid `max_priority_fee_per_gas = 100`; once one is evicted, the survivor's
        // coinbase tip becomes backed and lowers its bid to `50` wei/gas.
        let first = tipping_base_tx_with_fees(
            &overcommitted,
            None,
            U256::from(1),
            0,
            0,
            low_coinbase_tip,
            (100, TIPPING_MAX_FEE_PER_GAS),
        )
        .with_validity_predicates(expiry_predicates());
        let second = tipping_base_tx_with_fees(
            &overcommitted,
            None,
            U256::from(2),
            0,
            0,
            low_coinbase_tip,
            (100, TIPPING_MAX_FEE_PER_GAS),
        )
        .with_validity_predicates(expiry_predicates());
        let validated_first_size = pool
            .validator()
            .validate_transaction(TransactionOrigin::External, first.clone())
            .await
            .as_valid_transaction()
            .unwrap()
            .transaction()
            .size();
        let validated_second_size = pool
            .validator()
            .validate_transaction(TransactionOrigin::External, second.clone())
            .await
            .as_valid_transaction()
            .unwrap()
            .transaction()
            .size();
        let pool = pool.with_validity_pool_limits(
            ValidityPoolLimits::inherit()
                .with_max_size(validated_first_size + validated_second_size),
        );
        add(&pool, first).await;
        add(&pool, second).await;

        let mut large_predicates = expiry_predicates();
        for slot in 0..20u64 {
            large_predicates.push(ValidityPredicate::Storage {
                address: Address::repeat_byte(0xab),
                slot: U256::from(slot),
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            });
        }
        let challenger = funded_signer(&client);
        let zero_large = signed_1559_with_fees(&challenger, 0, 50_000, 0)
            .with_validity_predicates(large_predicates.clone());
        let err = pool
            .add_transaction(TransactionOrigin::Private, zero_large.with_pool_full_diagnosis())
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 101 }
        );

        // 51 wei/gas (and even 100 wei/gas) loses on the first eviction before backing is restored.
        let at_100 = signed_1559_with_fees(&challenger, 0, 50_000, 100)
            .with_validity_predicates(large_predicates.clone());
        assert!(
            pool.add_transaction(TransactionOrigin::Private, at_100.with_pool_full_diagnosis())
                .await
                .is_err()
        );

        // 101 wei/gas beats the first 100-wei entry and the re-ranked 50-wei survivor.
        let at_101 = signed_1559_with_fees(&challenger, 0, 50_000, 101)
            .with_validity_predicates(large_predicates);
        let admitted_hash = *at_101.hash();
        pool.add_transaction(TransactionOrigin::Private, at_101.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_store(&pool, admitted_hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_admission_legacy_tx_reports_fee_cap_too_low_at_nonzero_base_fee() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number: 1,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + 2,
                ..Default::default()
            },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 1_500,
            pending_block_blob_fee: None,
            changed_accounts: Vec::new(),
            mined_transactions: Vec::new(),
            update_kind: PoolUpdateKind::Commit,
        });
        let incumbent_signer = funded_signer(&client);
        let incumbent = add(
            &pool,
            signed_1559_with_fees(&incumbent_signer, 0, 5_000, 1_000)
                .with_validity_predicates(expiry_predicates()),
        )
        .await;

        let challenger = funded_signer(&client);
        let legacy_low = signed_legacy_with_gas_price(&challenger, 0, 2_000)
            .with_validity_predicates(expiry_predicates());
        let err = pool
            .add_transaction(TransactionOrigin::Private, legacy_low.with_pool_full_diagnosis())
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&err),
            ValidityPoolFullReason::FeeCapTooLow {
                min_max_fee_per_gas: 2_501,
                base_fee_per_gas: 1_500,
                required_priority_fee_per_gas: 1_001,
            }
        );

        let below_min = signed_legacy_with_gas_price(&challenger, 0, 2_500)
            .with_validity_predicates(expiry_predicates());
        assert!(
            pool.add_transaction(TransactionOrigin::Private, below_min.with_pool_full_diagnosis())
                .await
                .is_err()
        );
        assert_store(&pool, incumbent, PoolStore::Validity);

        let at_min = signed_legacy_with_gas_price(&challenger, 0, 2_501)
            .with_validity_predicates(expiry_predicates());
        let admitted_hash = *at_min.hash();
        pool.add_transaction(TransactionOrigin::Private, at_min.with_pool_full_diagnosis())
            .await
            .unwrap();
        assert_gone(&pool, incumbent);
        assert_store(&pool, admitted_hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_overflow_keeps_the_bare_capacity_kind_unless_diagnosis_is_requested() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(
            ValidityPoolLimits::inherit().with_max_txs(1).with_max_account_slots(1),
        );
        let incumbent_signer = funded_signer(&client);
        let incumbent = add(&pool, validity_1559(&incumbent_signer, 0, 10_000)).await;

        // Builder inserts and every other caller that does not opt in keep the kinds they
        // already classify capacity discards by.
        let outbid = funded_signer(&client);
        let error = pool
            .add_transaction(TransactionOrigin::Private, validity_1559(&outbid, 0, 1_000))
            .await
            .unwrap_err();
        assert!(matches!(error.kind, PoolErrorKind::DiscardedOnInsert), "{error:?}");
        assert_eq!(ValidityPoolFullReason::from_pool_error(&error), None);
        let error = pool
            .add_transaction(TransactionOrigin::Private, validity_1559(&incumbent_signer, 1, 1_000))
            .await
            .unwrap_err();
        assert!(
            matches!(error.kind, PoolErrorKind::SpammerExceededCapacity(sender) if sender == incumbent_signer.address()),
            "{error:?}"
        );
        assert_eq!(ValidityPoolFullReason::from_pool_error(&error), None);

        let error = pool
            .add_transaction(
                TransactionOrigin::Private,
                validity_1559(&outbid, 0, 1_000).with_pool_full_diagnosis(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            pool_full_reason(&error),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 10_001 }
        );
        assert_store(&pool, incumbent, PoolStore::Validity);
    }

    const FEE_SYNC_OLD_BASE_FEE: u64 = 3_000;
    const FEE_SYNC_NEW_BASE_FEE: u64 = 1_000;

    /// Builds a two-slot validity pool holding a gapless fee-capped victim and a
    /// nonce-gapped higher-fee entry, both queued at the old pending base fee.
    async fn validity_pool_with_fee_capped_victim_and_gapped_entry()
    -> (IntegrationPool, MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>, TxHash, TxHash) {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let victim_signer = funded_signer(&client);
        let gapped_signer = funded_signer(&client);
        let victim = add(&pool, validity_1559(&victim_signer, 0, 2_000)).await;
        let gapped = add(&pool, validity_1559(&gapped_signer, 1, 9_000)).await;
        pool.set_block_info(BlockInfo {
            pending_basefee: FEE_SYNC_OLD_BASE_FEE,
            ..pool.block_info()
        });
        assert_store(&pool, victim, PoolStore::Validity);
        assert_store(&pool, gapped, PoolStore::Validity);
        (pool, client, victim, gapped)
    }

    /// Regression test for the fee-sync race: a validity admission that
    /// validates before a canonical fee drop must rank its newcomer against the
    /// updated lane stores.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canonical_base_fee_sync_serializes_validity_admission() {
        let (pool, client, victim, gapped) =
            validity_pool_with_fee_capped_victim_and_gapped_entry().await;
        let mined_signer = funded_signer(&client);
        let mined =
            add(&pool, self_paid_eoa_base_tx(&mined_signer, U256::from(1), 0, 0, 10_000)).await;
        assert!(in_sidecar_pool(&pool, mined));
        let newcomer = validity_1559(&funded_signer(&client), 0, 10_000);
        let newcomer_hash = *newcomer.hash();
        let result = validity_admission_while_fee_update_paused(&pool, newcomer, move |pool| {
            canonical_update(&pool, 1, Vec::new(), vec![mined], PoolUpdateKind::Commit);
        })
        .await;
        result.expect("the newcomer must be admitted");
        assert_gone(&pool, mined);
        assert_store(&pool, victim, PoolStore::Validity);
        assert_gone(&pool, gapped);
        assert_store(&pool, newcomer_hash, PoolStore::Validity);
    }

    /// Regression test for the same fee-sync race in `set_block_info`: a
    /// validity admission must rank against the updated lane stores.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_info_base_fee_sync_serializes_validity_admission() {
        let (pool, client, victim, gapped) =
            validity_pool_with_fee_capped_victim_and_gapped_entry().await;
        let newcomer = validity_1559(&funded_signer(&client), 0, 10_000);
        let newcomer_hash = *newcomer.hash();
        let info = BlockInfo { pending_basefee: FEE_SYNC_NEW_BASE_FEE, ..pool.block_info() };
        let result = validity_admission_while_fee_update_paused(&pool, newcomer, move |pool| {
            pool.set_block_info(info);
        })
        .await;
        result.expect("the newcomer must be admitted");
        assert_store(&pool, victim, PoolStore::Validity);
        assert_gone(&pool, gapped);
        assert_store(&pool, newcomer_hash, PoolStore::Validity);
    }

    /// Commits block 1 mining `mined` while canonical maintenance is stalled inside reth's own
    /// pool update, and spawns `admit` inside that window. Returns the admission's result.
    ///
    /// Holding reth's pool lock stalls that update, so whatever maintenance does before it is
    /// observable as a stable state. `admit` is spawned only after `mined` has left the lane
    /// stores and maintenance has released the admission lock, which it does not take again
    /// until reth's update returns. A validity admission waits on the fee-update lock before
    /// taking the admission lock, while a sidecar admission takes the admission lock and
    /// rejects the retained mined fence.
    async fn admit_during_stalled_maintenance<R: Send + 'static>(
        pool: &IntegrationPool,
        changed_accounts: Vec<ChangedAccount>,
        mined: TxHash,
        admit: impl FnOnce() -> tokio::task::JoinHandle<R>,
    ) -> R {
        let deadline = Instant::now() + Duration::from_secs(10);
        let admission = {
            let reth_pool = pool.protocol_pool.inner().get_pool_data();
            let maintenance = {
                let pool = pool.clone();
                std::thread::spawn(move || commit_block(&pool, 1, changed_accounts, vec![mined]))
            };
            while in_sidecar_pool(pool, mined) || in_validity_pool(pool, mined) {
                assert!(
                    Instant::now() < deadline,
                    "mined capacity was not freed before reth's pool update"
                );
                std::thread::yield_now();
            }
            // Pruning runs under the admission lock, so taking it waits out the prune. From
            // here on, maintenance is held at reth's pool lock until `reth_pool` is dropped.
            drop(pool.protocol_admission_lock.lock());
            let admission = admit();
            drop(reth_pool);
            maintenance.join().unwrap();
            admission
        };
        admission.await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canonical_prune_frees_validity_capacity_before_a_concurrent_admission() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(2));
        let mined_signer = funded_signer(&client);
        let mined = add(&pool, validity_1559(&mined_signer, 0, 10_000)).await;
        let resident = add(&pool, validity_1559(&funded_signer(&client), 0, 1_000)).await;
        let newcomer_tx = validity_1559(&funded_signer(&client), 0, 5_000);
        let newcomer = *newcomer_tx.hash();

        let changed_accounts = vec![account_at(mined_signer.address(), 1)];
        admit_during_stalled_maintenance(&pool, changed_accounts, mined, || {
            let pool = pool.clone();
            tokio::spawn(async move {
                pool.add_transaction(TransactionOrigin::External, newcomer_tx).await
            })
        })
        .await
        .unwrap();

        assert_gone(&pool, mined);
        assert_store(&pool, resident, PoolStore::Validity);
        assert_store(&pool, newcomer, PoolStore::Validity);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canonical_prune_rejects_a_mined_transaction_validated_before_its_block() {
        let (pool, client) = build_integration_pool();
        let transaction = self_paid_eoa_base_tx(
            &funded_signer(&client),
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            INTEGRATION_POOL_NOW_MS + TxBaseConstants::NONCE_FREE_MAX_EXPIRY_WINDOW,
            1_000,
        );
        let mined = add(&pool, transaction.clone()).await;
        // A second submission validated against the pre-block state still passes validation.
        let snapshot = pool.validation_snapshot(PoolStore::Sidecar).unwrap();
        let stale =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;
        assert!(stale.is_valid());

        let readmission = admit_during_stalled_maintenance(&pool, Vec::new(), mined, || {
            let pool = pool.clone();
            tokio::task::spawn_blocking(move || {
                pool.add_validated_lane_transaction(
                    PoolStore::Sidecar,
                    stale,
                    TransactionOrigin::External,
                    snapshot,
                )
                .map(|_| ())
            })
        })
        .await;

        let error = readmission.unwrap_err().kind;
        assert!(matches!(error, PoolErrorKind::AlreadyImported), "{error:?}");
        assert_gone(&pool, mined);
    }

    /// Mining a sidecar head moves the validity successor on its channel to the front of the
    /// channel. A concurrent admission that re-syncs the channel while reth's update is still
    /// running must see that move; re-anchoring on the pre-block cursor would put the successor
    /// behind a gap, where validity-pool eviction ranks it below every executable transaction.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canonical_prune_reanchors_channel_validity_lanes_before_reth_update() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let channel = U256::from(3);
        let lane = (signer.address(), channel);
        let sidecar0 = add(&pool, self_paid_eoa_base_tx(&signer, channel, 0, 0, 1_000)).await;
        let successor = add(&pool, validity_base_tx(&signer, channel, 1, 1_000)).await;
        assert!(is_pending(&pool, successor));

        let deadline = Instant::now() + Duration::from_secs(10);
        let reth_pool = pool.protocol_pool.inner().get_pool_data();
        let maintenance = {
            let pool = pool.clone();
            std::thread::spawn(move || commit_block(&pool, 1, Vec::new(), vec![sidecar0]))
        };
        while in_sidecar_pool(&pool, sidecar0) {
            assert!(Instant::now() < deadline, "the sidecar head was not pruned");
            std::thread::yield_now();
        }
        {
            // Maintenance is now held at reth's pool lock. Taking the admission lock waits out
            // the early locked section, then re-syncs the channel as a sidecar admission on it
            // would.
            let _admission = pool.protocol_admission_lock.lock();
            pool.sync_validity_lanes([(lane, None)], false);
            let validity = pool.validity.pool.read();
            assert_eq!(validity.lane_cursor(&lane).map(|cursor| cursor.state_nonce), Some(1));
            assert!(
                validity.pending_transactions().iter().any(|tx| *tx.hash() == successor),
                "the successor fell behind a gap"
            );
        }
        drop(reth_pool);
        maintenance.join().unwrap();

        assert_gone(&pool, sidecar0);
        assert_store(&pool, successor, PoolStore::Validity);
        assert!(is_pending(&pool, successor));
    }

    #[tokio::test]
    async fn validity_pool_full_reason_survives_the_shared_insertion_sender() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let incumbent = add(&pool, validity_1559(&funded_signer(&client), 0, 10_000)).await;
        let (processor, sender) = BatchTxProcessor::new(pool.clone(), 8);
        tokio::spawn(processor);

        // One batch holds a diagnosed and an undiagnosed rejection: each keeps its own error.
        let (diagnosed_tx, diagnosed_rx) = oneshot::channel();
        let (bare_tx, bare_rx) = oneshot::channel();
        sender
            .send(BatchTxRequest::new(
                TransactionOrigin::Private,
                validity_1559(&funded_signer(&client), 0, 1_000).with_pool_full_diagnosis(),
                diagnosed_tx,
            ))
            .unwrap();
        sender
            .send(BatchTxRequest::new(
                TransactionOrigin::Private,
                validity_1559(&funded_signer(&client), 0, 1_000),
                bare_tx,
            ))
            .unwrap();

        let diagnosed = diagnosed_rx.await.unwrap().unwrap_err();
        assert_eq!(
            pool_full_reason(&diagnosed),
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 10_001 }
        );
        let bare = bare_rx.await.unwrap().unwrap_err();
        assert!(matches!(bare.kind, PoolErrorKind::DiscardedOnInsert), "{bare:?}");
        assert_store(&pool, incumbent, PoolStore::Validity);
    }

    /// Deterministic generator for [`FloorCase`]: the cases, and so the reasons the pool
    /// reports for them, are the same on every run.
    struct CaseRng(u64);

    impl CaseRng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// A value in `0..bound`.
        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }

        fn signer(&mut self) -> PrivateKeySigner {
            PrivateKeySigner::from_bytes(&B256::from(U256::from(self.next() | 1))).unwrap()
        }
    }

    /// Fee shape of a generated transaction.
    #[derive(Clone, Copy, Debug)]
    enum FloorTxKind {
        Eip1559,
        Legacy,
    }

    /// A full validity pool and a transaction it rejects, rebuilt from scratch for every
    /// submission so that each probe meets exactly the state the diagnosis described.
    ///
    /// A transaction's pooled size includes its encoded length. Every fee is a three-byte
    /// quantity, so a probe that changes a fee keeps that length and with it the room the pool
    /// must make.
    struct FloorCase {
        base_fee: u64,
        limits: ValidityPoolLimits,
        /// Every sender and its balance.
        senders: Vec<(Address, U256)>,
        residents: Vec<BasePooledTransaction>,
        challenger: PrivateKeySigner,
        challenger_nonce: u64,
        challenger_kind: FloorTxKind,
        challenger_tip: u128,
        /// Calldata bytes of the challenger. Residents carry none, so under a byte cap a
        /// challenger with calldata must displace several of them.
        challenger_input: usize,
        /// Whether an EIP-1559 challenger sets its priority fee to its whole fee cap, so that
        /// above a non-zero base fee the cap, not the priority fee, is what falls short.
        challenger_tips_whole_cap: bool,
    }

    impl FloorCase {
        /// Fee cap that covers any tip a probe pays, so only the tip decides admission.
        const AMPLE_FEE_CAP: u128 = 10_000_000;
        /// Tip no resident comes close to.
        const AMPLE_TIP: u128 = 1_000_000;
        /// Lowest tip a resident pays.
        const MIN_RESIDENT_TIP: u128 = 100_000;
        /// Gas limit of every generated transaction: enough for the largest challenger.
        const GAS_LIMIT: u64 = 50_000;
        /// Balance that backs every transaction a sender can pool.
        const AMPLE_BALANCE: u64 = 1_000_000_000_000_000_000;

        fn transaction(
            kind: FloorTxKind,
            signer: &PrivateKeySigner,
            nonce: u64,
            (fee_cap, tip): (u128, u128),
            input: usize,
        ) -> BasePooledTransaction {
            let to = TxKind::Call(Address::repeat_byte(0xEE));
            let input = Bytes::from(vec![0; input]);
            let envelope = match kind {
                FloorTxKind::Eip1559 => {
                    let tx = TxEip1559 {
                        chain_id: test_chain_id(),
                        nonce,
                        gas_limit: Self::GAS_LIMIT,
                        max_fee_per_gas: fee_cap,
                        max_priority_fee_per_gas: tip,
                        to,
                        value: U256::ZERO,
                        access_list: Default::default(),
                        input,
                    };
                    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
                    BaseTxEnvelope::Eip1559(tx.into_signed(signature))
                }
                FloorTxKind::Legacy => {
                    let tx = alloy_consensus::TxLegacy {
                        chain_id: Some(test_chain_id()),
                        nonce,
                        gas_price: fee_cap,
                        gas_limit: Self::GAS_LIMIT,
                        to,
                        value: U256::ZERO,
                        input,
                    };
                    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
                    BaseTxEnvelope::Legacy(tx.into_signed(signature))
                }
            };
            let recovered = envelope.clone().try_into_recovered().unwrap();
            BasePooledTransaction::new(recovered, envelope.encode_2718_len())
                .with_validity_predicates(expiry_predicates())
        }

        /// `in_lane` puts the challenger behind an existing sender's lane instead of on a
        /// fresh sender.
        fn generate(seed: u64, in_lane: bool, challenger_kind: FloorTxKind) -> Self {
            let mut rng = CaseRng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let base_fee = [0, 70_000, 150_000][rng.below(3) as usize];
            let mut residents = Vec::new();
            let mut lanes = Vec::new();
            for _ in 0..2 + rng.below(4) {
                let signer = rng.signer();
                let length = 1 + rng.below(3);
                let mut dearest_fee_cap = 0;
                for nonce in 0..length {
                    // Half the residents share a tip, so ties are common.
                    let tip = Self::MIN_RESIDENT_TIP
                        + match rng.below(4) {
                            0 => 0,
                            1 => 100_000,
                            _ => u128::from(rng.below(200_000)),
                        };
                    let kind =
                        if rng.below(4) == 0 { FloorTxKind::Legacy } else { FloorTxKind::Eip1559 };
                    // One resident in eight cannot pay the base fee, which strands its lane.
                    let fee_cap = if base_fee > 0 && rng.below(8) == 0 {
                        u128::from(base_fee) - 1
                    } else {
                        u128::from(base_fee) + tip + u128::from(rng.below(2)) * 50_000
                    };
                    dearest_fee_cap = dearest_fee_cap.max(fee_cap);
                    residents.push(Self::transaction(
                        kind,
                        &signer,
                        nonce,
                        (fee_cap, tip.min(fee_cap)),
                        0,
                    ));
                }
                lanes.push((signer, length, dearest_fee_cap));
            }
            // The pool has room for no more than was offered, so it is full: exactly full half
            // the time, which keeps every lane whole, and overfull otherwise, which evicts down
            // to the best-paying residents and leaves gaps behind.
            let kept = if rng.below(2) == 0 {
                residents.len()
            } else {
                1 + rng.below(residents.len() as u64 - 1) as usize
            };
            let limits = if rng.below(2) == 0 {
                ValidityPoolLimits::inherit().with_max_txs(kept)
            } else {
                ValidityPoolLimits::inherit()
                    .with_max_size(residents.iter().take(kept).map(InMemorySize::size).sum())
            };
            let (challenger, challenger_nonce) = if in_lane {
                let (challenger, length, _) =
                    lanes.swap_remove(rng.below(lanes.len() as u64) as usize);
                (challenger, length)
            } else {
                (rng.signer(), 0)
            };
            let mut senders = vec![(challenger.address(), U256::from(Self::AMPLE_BALANCE))];
            for (signer, length, dearest_fee_cap) in lanes {
                // Half the other multi-transaction senders can pay for any one of their
                // transactions but not for all of them, which leaves their lanes unbacked.
                let balance = if length > 1 && rng.below(2) == 0 {
                    U256::from(u128::from(Self::GAS_LIMIT) * dearest_fee_cap)
                } else {
                    U256::from(Self::AMPLE_BALANCE)
                };
                senders.push((signer.address(), balance));
            }
            Self {
                base_fee,
                limits,
                senders,
                residents,
                challenger,
                challenger_nonce,
                challenger_kind,
                // Mostly under the residents, so most cases are rejections.
                challenger_tip: 70_000 + u128::from(rng.below(90_000)),
                challenger_input: [0, 0, 1_000, 2_000][rng.below(4) as usize],
                challenger_tips_whole_cap: rng.below(2) == 0,
            }
        }

        /// The challenger paying `tip` under `fee_cap`. A legacy transaction pays `fee_cap`.
        fn challenger(&self, fee_cap: u128, tip: u128) -> BasePooledTransaction {
            Self::transaction(
                self.challenger_kind,
                &self.challenger,
                self.challenger_nonce,
                (fee_cap, tip),
                self.challenger_input,
            )
        }

        /// Submits `transaction` to a fresh copy of the full pool, as validity ingress does.
        async fn submit(&self, transaction: BasePooledTransaction) -> PoolResult<()> {
            let (pool, client) = build_integration_pool();
            let pool = pool.with_validity_pool_limits(self.limits);
            for (sender, balance) in &self.senders {
                client.add_account(*sender, ExtendedAccount::new(0, *balance));
            }
            if self.base_fee > 0 {
                let block = SealedBlock::seal_slow(BaseBlock {
                    header: alloy_consensus::Header {
                        number: 1,
                        gas_limit: pool.block_info().block_gas_limit,
                        timestamp: INTEGRATION_POOL_NOW_SECS + 2,
                        ..Default::default()
                    },
                    body: Default::default(),
                });
                pool.on_canonical_state_change(CanonicalStateUpdate {
                    new_tip: &block,
                    pending_block_base_fee: self.base_fee,
                    pending_block_blob_fee: None,
                    changed_accounts: Vec::new(),
                    mined_transactions: Vec::new(),
                    update_kind: PoolUpdateKind::Commit,
                });
            }
            for resident in &self.residents {
                // Filling past the cap rejects or evicts some residents: that is the point.
                let _ = pool.add_transaction(TransactionOrigin::Private, resident.clone()).await;
            }
            pool.add_transaction(TransactionOrigin::Private, transaction.with_pool_full_diagnosis())
                .await
                .map(drop)
        }

        /// Checks the reason the pool reports for this case against what the pool then does,
        /// returning that reason, or `None` when there was nothing to check: the challenger
        /// was admitted outright, or a probe came out a different size.
        async fn check(&self) -> Option<ValidityPoolFullReason> {
            let base_fee = u128::from(self.base_fee);
            let fee_cap = base_fee + self.challenger_tip;
            let tip = if self.challenger_tips_whole_cap { fee_cap } else { self.challenger_tip };
            let rejected = self.challenger(fee_cap, tip);
            let size = rejected.size();
            let error = self.submit(rejected).await.err()?;
            let reason = ValidityPoolFullReason::from_pool_error(&error)?;
            // A probe is signed anew, and a signature now and then encodes a byte shorter. That
            // changes the room the pool must make, so such a probe shows nothing either way.
            let probe = |fee_cap, tip| {
                Some(self.challenger(fee_cap, tip)).filter(|probe| probe.size() == size)
            };
            match reason {
                ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: floor } => {
                    let (below, at) = (
                        probe(Self::AMPLE_FEE_CAP, floor - 1)?,
                        probe(Self::AMPLE_FEE_CAP, floor)?,
                    );
                    assert_eq!(
                        ValidityPoolFullReason::from_pool_error(
                            &self.submit(below).await.unwrap_err()
                        ),
                        Some(reason),
                        "one wei under the reported floor must meet the same floor"
                    );
                    self.submit(at).await.expect("the reported priority fee floor must admit");
                }
                ValidityPoolFullReason::FeeCapTooLow {
                    min_max_fee_per_gas,
                    base_fee_per_gas,
                    required_priority_fee_per_gas: tip,
                } => {
                    assert_eq!(base_fee_per_gas, self.base_fee);
                    assert_eq!(min_max_fee_per_gas, base_fee + tip);
                    let (below, at) =
                        (probe(min_max_fee_per_gas - 1, tip)?, probe(min_max_fee_per_gas, tip)?);
                    assert_eq!(
                        ValidityPoolFullReason::from_pool_error(
                            &self.submit(below).await.unwrap_err()
                        ),
                        Some(reason),
                        "one wei under the reported fee cap must meet the same fee cap"
                    );
                    self.submit(at).await.expect("the reported fee cap must admit");
                }
                ValidityPoolFullReason::NonceGap { .. }
                | ValidityPoolFullReason::AncestorUnderpriced { .. }
                | ValidityPoolFullReason::AncestorFeeCapBelowBaseFee { .. }
                | ValidityPoolFullReason::SenderSlotLimitReached { .. }
                | ValidityPoolFullReason::InsufficientCapacity => {
                    let outbidding =
                        self.submit(probe(Self::AMPLE_FEE_CAP, Self::AMPLE_TIP)?).await;
                    assert_eq!(
                        ValidityPoolFullReason::from_pool_error(&outbidding.unwrap_err()),
                        Some(reason),
                        "a blocker the transaction's own fee cannot lift must not move with it"
                    );
                }
                ValidityPoolFullReason::CoinbaseTipTooLow { .. } => {
                    panic!("no generated transaction pays a coinbase tip: {reason:?}")
                }
            }
            Some(reason)
        }
    }

    /// The pool-full diagnosis re-derives the eviction order instead of running it, so this
    /// holds it to the pool's real behavior: every reported floor is the exact minimum, and
    /// every reported blocker really is beyond the transaction's own fee.
    #[rstest::rstest]
    #[tokio::test]
    async fn validity_pool_full_reason_matches_what_the_pool_then_admits(
        #[values(false, true)] in_lane: bool,
        #[values(FloorTxKind::Eip1559, FloorTxKind::Legacy)] challenger_kind: FloorTxKind,
    ) {
        let (mut floors, mut blockers) = (0, 0);
        for seed in 1..=24 {
            match FloorCase::generate(seed, in_lane, challenger_kind).check().await {
                Some(
                    ValidityPoolFullReason::PriorityFeeTooLow { .. }
                    | ValidityPoolFullReason::FeeCapTooLow { .. },
                ) => floors += 1,
                Some(_) => blockers += 1,
                None => {}
            }
        }
        // The generator must keep producing the rejections this test exists to check: fee
        // floors for a fresh sender, and lane blockers behind an existing lane.
        let (checked, kind) =
            if in_lane { (blockers, "lane blockers") } else { (floors, "fee floors") };
        assert!(checked >= 8, "only {checked} {kind} were checked");
    }

    #[tokio::test]
    async fn reorg_reinjected_validity_transaction_is_refused() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity = validity_1559(&signer, 0, 1_000);
        let hash = *validity.hash();
        add(&pool, validity).await;

        commit_block(&pool, 1, Vec::new(), vec![hash]);
        assert!(!in_validity_pool(&pool, hash));
        canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Reorg);

        let resubmission = signed_1559_with_fees(&signer, 0, 1_000, 1_000);
        assert_eq!(*resubmission.hash(), hash);
        let result = pool.add_transaction(TransactionOrigin::External, resubmission).await;
        assert!(result.is_err(), "validity tx {hash} was admitted after reorg");
        assert!(pool.get(&hash).is_none());
    }

    #[tokio::test]
    async fn state_diff_discarded_validity_transaction_refuses_resubmission() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity = validity_1559(&signer, 0, 1_000);
        let hash = *validity.hash();
        add(&pool, validity).await;

        let removed = pool.apply_state_diff(&[AccountStateDiff {
            address: signer.address(),
            nonce: Some(1),
            ..Default::default()
        }]);
        assert_eq!(removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(), vec![hash]);
        assert!(pool.get(&hash).is_none());

        let resubmission = signed_1559_with_fees(&signer, 0, 1_000, 1_000);
        assert_eq!(*resubmission.hash(), hash);
        let result = pool.add_transaction(TransactionOrigin::External, resubmission).await;
        assert!(result.is_err(), "validity tx {hash} was admitted after state diff");
        assert!(pool.get(&hash).is_none());
    }

    #[tokio::test]
    async fn jump_snapshot_survives_replacement_and_refuses_resubmission() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity = validity_1559(&signer, 0, 1_000);
        let hash = *validity.hash();
        add(&pool, validity).await;

        let jump_tip = B256::repeat_byte(0x64);
        pool.set_block_info(BlockInfo {
            last_seen_block_number: 100,
            last_seen_block_hash: jump_tip,
            ..pool.block_info()
        });

        let replacement = validity_1559(&signer, 0, 2_000);
        let replacement_hash = *replacement.hash();
        add(&pool, replacement).await;
        assert!(pool.get(&hash).is_none());
        commit_block(&pool, 101, Vec::new(), vec![replacement_hash]);
        assert!(pool.get(&replacement_hash).is_none());

        let resubmission = signed_1559_with_fees(&signer, 0, 1_000, 1_000);
        assert_eq!(*resubmission.hash(), hash);
        let result = pool.add_transaction(TransactionOrigin::External, resubmission).await;
        assert!(result.is_err(), "validity tx {hash} was admitted after jump");
        assert!(pool.get(&hash).is_none());
    }

    #[tokio::test]
    async fn jump_snapshot_settles_to_tier2_then_competing_mining_refuses_resubmission() {
        let (pool, client) = build_finalized_integration_pool();
        let signer = signer();
        fund(client.inner(), signer.address());
        let validity =
            signed_1559_with_fees(&signer, 0, 1_000, 1_000).with_validity_predicates(vec![
                ValidityPredicate::BlockNumber {
                    op: ValidityOperator::LessThanOrEqual,
                    value: U256::from(110),
                },
            ]);
        let hash = *validity.hash();
        pool.add_transaction(TransactionOrigin::External, validity).await.unwrap();

        let jump_block = finalized_block(&pool, 100);
        let jump_tip = jump_block.hash();
        client.set_finalized(BlockNumHash::new(100, jump_tip));
        pool.set_block_info(BlockInfo {
            last_seen_block_number: 100,
            last_seen_block_hash: jump_tip,
            ..pool.block_info()
        });

        let replacement = validity_1559(&signer, 0, 2_000);
        let replacement_hash = *replacement.hash();
        pool.add_transaction(TransactionOrigin::External, replacement).await.unwrap();
        assert!(!pool.validity.pool.read().contains(&hash));
        assert_eq!(pool.remove_transactions(vec![replacement_hash]).len(), 1);

        finalized_canonical_update(
            &pool,
            &client,
            &jump_block,
            Vec::new(),
            Vec::new(),
            PoolUpdateKind::Commit,
        );

        let resubmission = signed_1559_with_fees(&signer, 0, 1_000, 1_000);
        assert_eq!(*resubmission.hash(), hash);
        assert!(
            pool.add_transaction(TransactionOrigin::External, resubmission).await.is_err(),
            "validity tx {hash} was admitted after jump settlement"
        );
        assert!(pool.get(&hash).is_none());

        let competing = finalized_block(&pool, 101);
        finalized_canonical_update(
            &pool,
            &client,
            &competing,
            Vec::new(),
            vec![hash],
            PoolUpdateKind::Commit,
        );
        finalized_canonical_update(
            &pool,
            &client,
            &competing,
            Vec::new(),
            Vec::new(),
            PoolUpdateKind::Reorg,
        );

        let resubmission = signed_1559_with_fees(&signer, 0, 1_000, 1_000);
        assert_eq!(*resubmission.hash(), hash);
        assert!(
            pool.add_transaction(TransactionOrigin::External, resubmission).await.is_err(),
            "validity tx {hash} was admitted after reorg"
        );
        assert!(pool.get(&hash).is_none());
    }

    fn finalized_block(pool: &FinalizedIntegrationPool, number: u64) -> SealedBlock<BaseBlock> {
        SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + number * 2,
                ..Default::default()
            },
            body: Default::default(),
        })
    }

    fn finalized_canonical_update(
        pool: &FinalizedIntegrationPool,
        client: &FinalizedMockProvider,
        block: &SealedBlock<BaseBlock>,
        changed_accounts: Vec<ChangedAccount>,
        mined_transactions: Vec<TxHash>,
        update_kind: PoolUpdateKind,
    ) {
        client.inner().add_block(block.hash(), block.clone().unseal());
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: block,
            pending_block_base_fee: 0,
            pending_block_blob_fee: None,
            changed_accounts,
            mined_transactions,
            update_kind,
        });
    }

    #[tokio::test]
    async fn extended_horizon_survives_jump_finality_and_refuses_resubmission() {
        let (pool, client) = build_finalized_integration_pool();
        let signer = signer();
        fund(client.inner(), signer.address());
        let signed_transaction = || signed_1559_with_fees(&signer, 0, 1_000, 1_000);
        let horizon = |block: u64| {
            vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(block),
            }]
        };
        let initial = signed_transaction().with_validity_predicates(horizon(100));
        let hash = *initial.hash();
        pool.add_transaction(TransactionOrigin::External, initial).await.unwrap();

        let jump_block = finalized_block(&pool, 100);
        let jump_tip = jump_block.hash();
        client.set_finalized(BlockNumHash::new(100, jump_tip));
        pool.set_block_info(BlockInfo {
            last_seen_block_number: 100,
            last_seen_block_hash: jump_tip,
            ..pool.block_info()
        });

        let first_replacement = validity_1559(&signer, 0, 2_000);
        let first_replacement_hash = *first_replacement.hash();
        pool.add_transaction(TransactionOrigin::External, first_replacement).await.unwrap();
        assert!(!pool.validity.pool.read().contains(&hash));
        assert_eq!(pool.remove_transactions(vec![first_replacement_hash]).len(), 1);

        let predicates = horizon(110);
        let unsigned = signed_transaction().with_validity_predicates(predicates.clone());
        assert_eq!(*unsigned.hash(), hash);
        let signature = signer
            .sign_hash_sync(&ValidityAuthorization::signing_hash(
                unsigned.chain_id().unwrap(),
                *unsigned.hash(),
                &predicates,
            ))
            .unwrap();
        let readmission = unsigned.with_validity(TransactionValidity {
            validity: predicates,
            validity_signature: Some(signature),
        });
        pool.add_transaction(TransactionOrigin::External, readmission).await.unwrap();
        assert!(pool.validity.pool.read().contains(&hash));

        let second_replacement = validity_1559(&signer, 0, 3_000);
        let second_replacement_hash = *second_replacement.hash();
        pool.add_transaction(TransactionOrigin::External, second_replacement).await.unwrap();
        assert!(!pool.validity.pool.read().contains(&hash));
        assert_eq!(pool.remove_transactions(vec![second_replacement_hash]).len(), 1);

        finalized_canonical_update(
            &pool,
            &client,
            &jump_block,
            Vec::new(),
            Vec::new(),
            PoolUpdateKind::Commit,
        );

        let resubmission = signed_transaction();
        assert_eq!(*resubmission.hash(), hash);
        let result = pool.add_transaction(TransactionOrigin::External, resubmission).await;
        assert!(result.is_err(), "validity tx {hash} was admitted after jump settlement");
        assert!(pool.get(&hash).is_none());

        let competing = finalized_block(&pool, 101);
        finalized_canonical_update(
            &pool,
            &client,
            &competing,
            Vec::new(),
            vec![hash],
            PoolUpdateKind::Commit,
        );
        finalized_canonical_update(
            &pool,
            &client,
            &competing,
            Vec::new(),
            Vec::new(),
            PoolUpdateKind::Reorg,
        );
        let resubmission = signed_transaction();
        let result = pool.add_transaction(TransactionOrigin::External, resubmission).await;
        assert!(result.is_err(), "validity tx {hash} was admitted after reorg of competing block");
        assert!(pool.get(&hash).is_none());
    }

    #[tokio::test]
    async fn fallback_settlement_requires_canonical_finalized_hash() {
        let (pool, client) = build_finalized_integration_pool();
        let block_10 = finalized_block(&pool, 10);
        let block_11 = finalized_block(&pool, 11);
        client.inner().add_block(block_10.hash(), block_10.clone().unseal());
        client.inner().add_block(block_11.hash(), block_11.clone().unseal());
        let mined = B256::repeat_byte(0x33);
        {
            let mut guard = pool.validity_readmission.write();
            guard.insert_mined(mined, 10, block_10.hash());
            guard.reset_headers_to_tip(Some(BlockNumHash::new(11, block_11.hash())));
        }
        pool.validity_readmission_non_empty.store(true, Ordering::Release);
        // The finality tracker reports a block 11 the canonical chain does not hold.
        client.set_finalized(BlockNumHash::new(11, B256::repeat_byte(0xee)));

        pool.settle_validity_finality();
        assert_eq!(pool.validity_readmission.read().tier_of(&mined), Some(crate::Tier::Mined));
    }

    #[tokio::test]
    async fn pruned_validity_transaction_waits_for_its_canonical_block() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;

        assert_eq!(pool.prune_transactions(vec![hash]).len(), 1);
        assert_eq!(
            pool.validity_readmission.read().tier_of(&hash),
            Some(crate::Tier::PendingMinedRace)
        );
    }

    #[tokio::test]
    async fn pool_guard_extended_horizon_survives_both_settlement_paths() {
        let (pool, _client) = build_integration_pool();
        let jump_tip = B256::repeat_byte(0x64);
        let jump = BlockNumHash::new(100, jump_tip);
        let fast = B256::repeat_byte(0x11);
        let fallback = B256::repeat_byte(0x22);

        {
            let mut guard = pool.validity_readmission.write();
            guard.snapshot_unverified_jump(jump, [(fast, 100)].into_iter());
            guard.extend_horizon(fast, 110);
            guard.note_commit_header(100, jump_tip, B256::ZERO);
        }
        let outcome = pool.validity_readmission.write().settle_fast(jump);
        assert!(outcome.applied);
        assert_eq!(
            pool.validity_readmission.read().tier_of(&fast),
            Some(crate::Tier::Tier2Unmined)
        );
        assert_eq!(pool.validity_readmission.read().horizon_of(&fast), Some(110));

        {
            let mut guard = pool.validity_readmission.write();
            guard.snapshot_unverified_jump(jump, [(fallback, 100)].into_iter());
            guard.extend_horizon(fallback, 110);
        }
        pool.validity_readmission.write().apply_fallback_lookups(100, &[(100, Some(jump_tip))]);
        assert_eq!(
            pool.validity_readmission.read().tier_of(&fallback),
            Some(crate::Tier::Tier2Unmined)
        );
        assert_eq!(pool.validity_readmission.read().horizon_of(&fallback), Some(110));
    }

    #[test]
    fn validity_horizon_is_finite_for_timestamp_and_unbounded_transactions() {
        let now_ms = 10_000;
        assert_eq!(
            BaseTransactionPool::<MockProvider, InMemoryBlobStore, BaseEvmConfig>::validity_horizon_at(
                None,
                Some(now_ms + 1_000),
                now_ms,
                100,
            ),
            105
        );
        assert_eq!(
            BaseTransactionPool::<MockProvider, InMemoryBlobStore, BaseEvmConfig>::validity_horizon_at(
                None,
                None,
                now_ms,
                100,
            ),
            100 + DEFAULT_VALIDITY_HORIZON_BLOCKS
        );
        assert_eq!(
            BaseTransactionPool::<MockProvider, InMemoryBlobStore, BaseEvmConfig>::validity_horizon_at(
                Some(150),
                Some(now_ms + 1_000),
                now_ms,
                100,
            ),
            105
        );
    }

    #[tokio::test]
    async fn feed_gap_abandons_live_validity_transaction() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        pool.invalidate_all_tracked_transactions(InvalidationCause::FeedGap);
        assert_eq!(pool.validity_readmission.read().tier_of(&hash), Some(crate::Tier::Abandoned));
    }

    /// Flushes a pooled validity transaction for `cause`, then checks which
    /// resubmissions of it the pool readmits.
    async fn assert_flush_readmits_only_signed_resubmission(cause: InvalidationCause) {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        assert_eq!(pool.invalidate_all_tracked_transactions(cause).len(), 1);
        assert_readmits_only_signed_resubmission(&pool, &signer, hash).await;
    }

    /// Resubmits the remembered validity transaction `hash`, which the pool no
    /// longer holds, without predicates, with unsigned predicates, and with
    /// sender-signed predicates. Only the last is readmitted.
    async fn assert_readmits_only_signed_resubmission(
        pool: &IntegrationPool,
        signer: &PrivateKeySigner,
        hash: TxHash,
    ) {
        assert_gone(pool, hash);

        let resubmission = || signed_1559_with_fees(signer, 0, 1_000, 1_000);
        assert_eq!(*resubmission().hash(), hash);
        let error = pool
            .add_transaction(TransactionOrigin::External, resubmission())
            .await
            .expect_err("a remembered validity hash must not return without predicates");
        assert!(error.to_string().contains("resubmission refused"), "{error:?}");

        let predicates = expiry_predicates();
        let unsigned = resubmission().with_validity_predicates(predicates.clone());
        let error = pool
            .add_transaction(TransactionOrigin::External, unsigned)
            .await
            .expect_err("a remembered validity hash must not return with unsigned predicates");
        assert!(error.to_string().contains("requires a sender signature"), "{error:?}");
        assert_gone(pool, hash);

        let signing_hash = ValidityAuthorization::signing_hash(test_chain_id(), hash, &predicates);
        let signed = resubmission().with_validity(TransactionValidity {
            validity: predicates,
            validity_signature: Some(signer.sign_hash_sync(&signing_hash).unwrap()),
        });
        assert_eq!(add(pool, signed).await, hash);
        assert_store(pool, hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn feed_gap_flush_readmits_only_signed_resubmission() {
        assert_flush_readmits_only_signed_resubmission(InvalidationCause::FeedGap).await;
    }

    #[tokio::test]
    async fn reorg_flush_readmits_only_signed_resubmission() {
        assert_flush_readmits_only_signed_resubmission(InvalidationCause::Reorg).await;
    }

    #[tokio::test]
    async fn non_contiguous_commit_then_expiry_readmits_only_signed_resubmission() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        // A non-contiguous commit remembers the transaction while it stays pooled.
        canonical_update(&pool, 2, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
        assert_store(&pool, hash, PoolStore::Validity);
        // The pool then drops the transaction on its own.
        pool.expire_by_block(VALIDITY_EXPIRY_BLOCK);
        assert_readmits_only_signed_resubmission(&pool, &signer, hash).await;
    }

    #[tokio::test]
    async fn pooled_remembered_validity_transaction_reports_already_imported() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        // A non-contiguous commit remembers the transaction while it stays pooled.
        canonical_update(&pool, 2, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
        assert!(pool.validity_readmission.read().contains(&hash));
        assert_store(&pool, hash, PoolStore::Validity);

        let error = add_err(&pool, validity_1559(&signer, 0, 1_000)).await;
        assert!(matches!(error, PoolErrorKind::AlreadyImported), "{error:?}");
        let error = add_err(&pool, signed_1559_with_fees(&signer, 0, 1_000, 1_000)).await;
        assert!(matches!(error, PoolErrorKind::AlreadyImported), "{error:?}");
        assert_store(&pool, hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn validity_store_resubmission_is_refused() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        assert_eq!(pool.remove_transactions(vec![hash]).len(), 1);
        let resubmission = signed_1559_with_fees(&signer, 0, 1_000, 1_000)
            .with_validity_predicates(expiry_predicates());
        assert_eq!(*resubmission.hash(), hash);
        let error = pool
            .add_transaction(TransactionOrigin::External, resubmission)
            .await
            .expect_err("a remembered validity hash must be refused");
        assert!(error.to_string().contains("requires a sender signature"), "{error:?}");
        assert_gone(&pool, hash);

        let predicates = expiry_predicates();
        let unsigned = signed_1559_with_fees(&signer, 0, 1_000, 1_000)
            .with_validity_predicates(predicates.clone());
        let wrong_signer = PrivateKeySigner::random();
        let signature = wrong_signer
            .sign_hash_sync(&ValidityAuthorization::signing_hash(
                test_chain_id(),
                *unsigned.hash(),
                &predicates,
            ))
            .unwrap();
        let mislabeled = unsigned.with_validity(TransactionValidity {
            validity: predicates,
            validity_signature: Some(signature),
        });
        let error = pool
            .add_transaction(TransactionOrigin::External, mislabeled)
            .await
            .expect_err("a remembered validity hash requires its sender's signature");
        assert!(error.to_string().contains("requires a sender signature"), "{error:?}");
        assert_gone(&pool, hash);
    }

    #[tokio::test]
    async fn full_readmission_guard_does_not_stall_unrelated_admission() {
        let (pool, client) = build_integration_pool();
        let sender = funded_signer(&client);
        let other = PrivateKeySigner::random();
        fund(&client, other.address());
        {
            let mut guard = pool.validity_readmission.write();
            for i in 0..crate::MAX_TIER2_UNMINED as u64 - 1 {
                let mut bytes = [0u8; 32];
                bytes[..8].copy_from_slice(&(i + 1).to_be_bytes());
                guard.insert_demoted(TxHash::from(bytes), 1_000_000);
            }
        }
        pool.validity_readmission_non_empty.store(true, Ordering::Release);

        let first = add(&pool, validity_1559(&sender, 0, 1_000)).await;
        let second_tx = validity_1559(&other, 0, 1_000);
        let second = *second_tx.hash();
        pool.add_transaction(TransactionOrigin::External, second_tx).await.unwrap();
        assert_store(&pool, first, PoolStore::Validity);
        assert_store(&pool, second, PoolStore::Validity);
    }

    #[tokio::test]
    async fn expired_validity_transaction_is_not_remembered() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        pool.expire_by_block(VALIDITY_EXPIRY_BLOCK);
        assert_gone(&pool, hash);
        assert!(pool.validity_readmission.read().is_empty());
        assert!(!pool.validity_readmission_non_empty.load(Ordering::Acquire));

        // Nothing was remembered, so the retry needs no sender signature.
        assert_eq!(add(&pool, validity_1559(&signer, 0, 1_000)).await, hash);
        assert_store(&pool, hash, PoolStore::Validity);
    }

    #[tokio::test]
    async fn replaced_validity_transactions_are_not_remembered() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let original = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let bumped = add(&pool, validity_1559(&signer, 0, 2_000)).await;
        assert_gone(&pool, original);
        let standard = add(&pool, signed_1559_with_fees(&signer, 0, 4_000, 4_000)).await;
        assert_store(&pool, standard, PoolStore::Protocol);
        assert_gone(&pool, bumped);
        assert!(pool.validity_readmission.read().is_empty());
        assert!(!pool.validity_readmission_non_empty.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn expiry_extends_the_horizon_of_a_remembered_hash() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let jump_tip = BlockNumHash::new(100, B256::repeat_byte(0x64));
        pool.validity_readmission
            .write()
            .snapshot_unverified_jump(jump_tip, [(hash, 100)].into_iter());
        pool.validity_readmission_non_empty.store(true, Ordering::Release);

        pool.expire_by_block(VALIDITY_EXPIRY_BLOCK);
        assert_gone(&pool, hash);
        let guard = pool.validity_readmission.read();
        assert_eq!(guard.tier_of(&hash), Some(crate::Tier::UnverifiedJump));
        assert_eq!(guard.horizon_of(&hash), Some(VALIDITY_EXPIRY_BLOCK));
        assert_eq!(guard.len(), 1);
    }

    #[tokio::test]
    async fn saturated_abandoned_tier_keeps_new_feed_gap_departures() {
        let (pool, client) = build_integration_pool();
        let numbered = |i: u64| {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&i.to_be_bytes());
            TxHash::from(bytes)
        };
        {
            let mut guard = pool.validity_readmission.write();
            guard
                .abandon_unsettled((1..=crate::MAX_ABANDONED as u64).map(|i| (numbered(i), 1_000)));
        }
        pool.validity_readmission_non_empty.store(true, Ordering::Release);
        let signer = funded_signer(&client);
        let live = add(&pool, validity_1559(&signer, 0, 1_000)).await;

        pool.invalidate_all_tracked_transactions(InvalidationCause::FeedGap);
        let guard = pool.validity_readmission.read();
        assert_eq!(guard.tier_of(&live), Some(crate::Tier::Abandoned));
        assert_eq!(guard.tier_len(crate::Tier::Abandoned), crate::MAX_ABANDONED);
        assert!(!guard.contains(&numbered(1)));
    }

    #[tokio::test]
    async fn state_diff_commit_tip_delays_pending_demotion() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let tx = validity_1559(&signer, 0, 1_000);
        let hash = *tx.hash();
        pool.set_block_info(BlockInfo {
            last_seen_block_number: 10,
            last_seen_block_hash: B256::repeat_byte(0x0a),
            ..pool.block_info()
        });
        assert_eq!(
            pool.add_transaction(TransactionOrigin::External, tx).await.map(|_| hash).unwrap(),
            hash
        );
        let diffs = [AccountStateDiff {
            address: signer.address(),
            balance: Some(U256::ZERO),
            ..Default::default()
        }];
        assert_eq!(StateDiffInvalidation::invalidate_from_state_diff(&pool, &diffs, 12), 1);
        assert_eq!(
            pool.validity_readmission.read().tier_of(&hash),
            Some(crate::Tier::PendingMinedRace)
        );
        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number: 11,
                parent_hash: B256::repeat_byte(0x0a),
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + 22,
                ..Default::default()
            },
            body: Default::default(),
        });
        pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: 0,
            pending_block_blob_fee: None,
            changed_accounts: Vec::new(),
            mined_transactions: Vec::new(),
            update_kind: PoolUpdateKind::Commit,
        });
        assert_eq!(
            pool.validity_readmission.read().tier_of(&hash),
            Some(crate::Tier::PendingMinedRace)
        );
    }

    #[tokio::test]
    async fn non_contiguous_commit_snapshots_live_validity() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        canonical_update(&pool, 2, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
        assert_eq!(
            pool.validity_readmission.read().tier_of(&hash),
            Some(crate::Tier::UnverifiedJump)
        );
    }

    #[tokio::test]
    async fn non_contiguous_commit_remembers_expiring_nonce_free_validity() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let validity = signed_nonce_free_tx(&signer, INTEGRATION_POOL_NOW_MS + 5_000, 1_000)
            .with_validity_predicates(expiry_predicates());
        let hash = add(&pool, validity).await;
        // Block 3 skips two blocks and is timestamped past the transaction's expiry.
        canonical_update(&pool, 3, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
        assert_gone(&pool, hash);
        assert!(pool.validity_readmission.read().contains(&hash));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_contiguous_commit_snapshot_waits_for_admission_lock() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let mined_signer = PrivateKeySigner::random();
        fund(&client, mined_signer.address());
        let mined = add(&pool, validity_1559(&mined_signer, 0, 1_000)).await;
        let hash = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let deadline = Instant::now() + Duration::from_secs(10);
        let reth_pool = pool.protocol_pool.inner().get_pool_data();
        let maintenance = {
            let pool = pool.clone();
            std::thread::spawn(move || {
                canonical_update(&pool, 2, Vec::new(), vec![mined], PoolUpdateKind::Commit)
            })
        };
        while in_validity_pool(&pool, mined) {
            assert!(
                Instant::now() < deadline,
                "the canonical update did not prune its mined transaction"
            );
            std::thread::yield_now();
        }
        while pool.protocol_admission_lock.is_locked() {
            assert!(Instant::now() < deadline, "the early canonical section did not finish");
            std::thread::yield_now();
        }
        let admission = pool.protocol_admission_lock.lock();
        drop(reth_pool);
        while pool.validator().validator().block_timestamp_ms() <= INTEGRATION_POOL_NOW_MS + 1_000 {
            assert!(Instant::now() < deadline, "the canonical update did not publish block 2");
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            pool.validity_readmission.read().tier_of(&hash),
            None,
            "the live snapshot must wait for admission serialization"
        );
        drop(admission);
        maintenance.join().unwrap();
        assert_eq!(
            pool.validity_readmission.read().tier_of(&hash),
            Some(crate::Tier::UnverifiedJump)
        );
    }

    #[tokio::test]
    async fn note_deep_commit_tip_does_not_roll_back_or_clear_headers() {
        let (pool, _) = build_integration_pool();
        let block_hash = B256::repeat_byte(0x20);
        {
            let mut guard = pool.validity_readmission.write();
            guard.insert_mined(B256::repeat_byte(0x01), 20, block_hash);
            guard.note_commit_header(20, block_hash, B256::ZERO);
        }
        pool.validity_readmission_non_empty.store(true, Ordering::Release);
        StateDiffInvalidation::note_deep_commit_tip(&pool, 19, B256::repeat_byte(0x19));
        let guard = pool.validity_readmission.read();
        assert_eq!(guard.tip(), Some(BlockNumHash::new(20, block_hash)));
        assert!(guard.has_headers());
    }

    #[tokio::test]
    async fn settlement_clears_non_empty_flag_when_guard_empties() {
        let (pool, client) = build_finalized_integration_pool();
        client.set_finalized(BlockNumHash::new(10, B256::repeat_byte(0x0a)));
        {
            let mut guard = pool.validity_readmission.write();
            guard.insert_demoted(B256::repeat_byte(0x05), 1);
        }
        pool.validity_readmission_non_empty.store(true, Ordering::Release);
        pool.settle_validity_finality();
        assert!(pool.validity_readmission.read().is_empty());
        assert!(!pool.validity_readmission_non_empty.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn settlement_without_candidates_skips_provider_block_hash_lookups() {
        let (pool, client) = build_finalized_integration_pool();
        client.set_finalized(BlockNumHash::new(10, B256::repeat_byte(0x0a)));
        {
            let mut guard = pool.validity_readmission.write();
            guard.insert_demoted(B256::repeat_byte(0x05), 1_000);
            guard.reset_headers_to_tip(Some(BlockNumHash::new(100, B256::repeat_byte(0x64))));
        }
        pool.validity_readmission_non_empty.store(true, Ordering::Release);
        pool.settle_validity_finality();
        assert_eq!(client.block_hash_lookups(), 0);
        assert_eq!(pool.validity_readmission.read().safe_finalized(), Some(10));
    }
}
