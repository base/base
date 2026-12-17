//! Combines the reth protocol pool with a separate validity pool.

use std::{collections::HashMap, fmt, sync::Arc, time::Instant};

use alloy_eips::{
    BlockNumHash,
    eip4844::{BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1},
    eip7594::{BlobCellMask, BlobTransactionSidecarVariant},
};
use alloy_primitives::{
    Address, B256, TxHash, U256,
    map::{AddressSet, B256Set},
};
use evm2::{TxStateChanges, block::bundle_state::TransitionState};
use futures::StreamExt;
use parking_lot::{Mutex, RwLock, RwLockWriteGuard};
use reth_eth_wire_types::HandleMempoolData;
use reth_execution_types::ChangedAccount;
use reth_primitives_traits::Recovered;
use reth_storage_api::StateProviderFactory;
use reth_transaction_pool::{
    AddedTransactionOutcome, AllPoolTransactions, AllTransactionsEvents, BestTransactions,
    BestTransactionsAttributes, BlobStore, BlobStoreError, BlockInfo, FullTransactionEvent,
    GetPooledTransactionLimit, NewBlobSidecar, NewTransactionEvent, Pool, PoolConfig, PoolResult,
    PoolSize, PoolTransaction, PoolUpdateKind, PropagatedTransactions, SubPool, TransactionEvents,
    TransactionListenerKind, TransactionOrigin, TransactionPool, TransactionPoolExt,
    TransactionValidationOutcome, TransactionValidationTaskExecutor, TransactionValidator,
    ValidPoolTransaction,
    error::{PoolError, PoolErrorKind},
    pool::{AddedTransactionState, QueuedReason, TransactionEvent},
};
use tokio::{
    spawn,
    sync::mpsc::{self, error::TrySendError},
};
use tracing::{debug, warn};

use crate::{
    BasePooledTx, BaseTransactionValidator, DormancyBuild, DormancyWake, ParkableBestTransactions,
    ParkableTransactionPool, ParkedBestTransactions, PoolStore, StateDiffInvalidation,
    ValidityPoolFullReason, ValidityPoolLimits, ValidityPoolMetrics, WokenLane,
    best::{BridgedDescendants, MergeBestTransactions},
    validity_pool::{Bid, InsertOutcome, LaneCursor, LaneId, LaneUpdate, ValidityPool},
};

const VALIDITY_EVENT_CHANNEL_SIZE: usize = 1024;

/// A per-account canonical state delta used for mempool invalidation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountStateDiff {
    /// Changed account.
    pub address: Address,
    /// New balance, when changed.
    pub balance: Option<U256>,
    /// New protocol nonce, when changed (`0` once the account is destroyed).
    pub nonce: Option<u64>,
    /// Whether the bytecode hash changed.
    pub code_changed: bool,
}

impl AccountStateDiff {
    /// Creates an empty diff for `address`.
    #[must_use]
    pub fn new(address: Address) -> Self {
        Self { address, ..Default::default() }
    }
}

/// Lock the validity pool before its event listeners.
struct LaneStore<T: BasePooledTx> {
    pool: Arc<RwLock<ValidityPool<T>>>,
    listeners: Arc<RwLock<ValidityListeners<T>>>,
}

impl<T: BasePooledTx> LaneStore<T> {
    fn new(pool: ValidityPool<T>) -> Self {
        Self {
            pool: Arc::new(RwLock::new(pool)),
            listeners: Arc::new(RwLock::new(ValidityListeners::default())),
        }
    }
}

impl<T: BasePooledTx> Clone for LaneStore<T> {
    fn clone(&self) -> Self {
        Self { pool: Arc::clone(&self.pool), listeners: Arc::clone(&self.listeners) }
    }
}

/// A transaction occupying the same `(sender, nonce)` slot as a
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

/// Adds a separate pool for transactions carrying validity predicates to the reth pool.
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
    /// Transactions carrying validity predicates, sequenced by sender.
    validity: LaneStore<T>,
    /// Block deadline index for validity transactions.
    block_expiry: Arc<RwLock<crate::BlockExpiryIndex>>,
    /// Serializes pool admission with deadline eviction, state-diff
    /// invalidation, so a same-nonce submission cannot
    /// race a sweep. Validation itself remains outside this lock.
    ///
    /// It holds the hashes an in-flight canonical update has mined: their lane
    /// entries are pruned before reth's pool update, so until that update
    /// finishes, a validation that predates the block must not re-admit them.
    protocol_admission_lock: Arc<Mutex<B256Set>>,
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
            validity: self.validity.clone(),
            block_expiry: Arc::clone(&self.block_expiry),
            protocol_admission_lock: Arc::clone(&self.protocol_admission_lock),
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
        let validity = Self::validity_pool(config, ValidityPoolLimits::inherit());
        let pool = Self {
            protocol_pool,
            ordering,
            validity: LaneStore::new(validity),
            block_expiry: Arc::new(RwLock::new(crate::BlockExpiryIndex::new())),
            protocol_admission_lock: Arc::new(Mutex::new(B256Set::default())),
        };
        pool.sync_base_fee();
        pool
    }

    fn validity_pool(config: &PoolConfig, limits: ValidityPoolLimits) -> ValidityPool<T> {
        ValidityPool::new(config.price_bumps).with_limits(limits.resolve(config))
    }

    /// Gives the validity pool the protocol pool's pending base fee, which ranks
    /// its eviction candidates.
    fn sync_base_fee(&self) {
        let base_fee = self.protocol_pool.block_info().pending_basefee;
        self.validity.pool.write().set_base_fee(base_fee);
    }

    /// Configures the validity pool's capacity. Call before sharing the pool.
    #[must_use]
    pub fn with_validity_pool_limits(self, limits: ValidityPoolLimits) -> Self {
        *self.validity.pool.write() = Self::validity_pool(self.protocol_pool.config(), limits);
        self.sync_base_fee();
        self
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
            PoolStore::Validity => Some(&self.validity),
        }
    }

    /// Applies canonical state changes and evicts affected validity transactions.
    pub fn apply_state_diff(
        &self,
        diffs: &[AccountStateDiff],
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let _admission_guard = self.protocol_admission_lock.lock();
        let unaffordable = self.apply_lane_balances(
            diffs.iter().filter_map(|diff| Some((diff.address, diff.balance?))),
        );
        let lanes = diffs
            .iter()
            .filter_map(|diff| Some((LaneId::Protocol(diff.address), Some(diff.nonce?))));
        let mut removed = self.sync_validity_lanes(lanes, false);
        // An account's code changes when it gains or loses an EIP-7702
        // delegation. Delegated senders may not hold validity transactions, so a
        // sender delegated after admission (for example through an authorization
        // that was still pending then) loses them here.
        let delegated = {
            let validity = self.validity.pool.read();
            diffs
                .iter()
                .filter(|diff| diff.code_changed)
                .flat_map(|diff| validity.sender_transaction_hashes(&diff.address))
                .collect::<Vec<_>>()
        };
        let mut dropped = delegated;
        dropped.extend(unaffordable);
        removed.extend(self.remove_from_stores(dropped, RemoveMode::Exact));
        if !removed.is_empty() {
            debug!(count = removed.len(), "validity transactions invalidated by state diff");
        }
        removed
    }

    /// Records `balances` in the validity pool and returns the validity
    /// transactions whose sender can no longer pay for them. Callers hold
    /// `protocol_admission_lock`.
    fn apply_lane_balances(
        &self,
        balances: impl Iterator<Item = (Address, U256)> + Clone,
    ) -> Vec<TxHash> {
        self.validity.pool.write().apply_balance_updates(balances.clone());
        self.validity.pool.read().unaffordable_transactions(balances)
    }

    /// Discards cached balance information after a reorg or feed gap.
    pub fn forget_validity_balances(&self) {
        let _admission_guard = self.protocol_admission_lock.lock();
        self.validity.pool.write().forget_balances();
    }

    fn publish_lane_update(&self, store: &LaneStore<T>, update: &LaneUpdate<T>) {
        if update.discarded.is_empty() && update.promoted.is_empty() && update.queued.is_empty() {
            return;
        }
        store.listeners.write().on_lane_update(update);
    }

    /// Re-anchors validity lanes after a standard store or canonical state
    /// moved. Each entry names a lane and, when known, the canonical nonce it
    /// now sits at; the executable cursor then follows the standard store's
    /// pending run from that anchor. Returns the transactions discarded for
    /// falling below a cursor.
    ///
    /// Anchors only move forward unless `authoritative_account_nonces` is set:
    /// then the reported account nonces come from canonical state that may
    /// have moved back (a reorg, or reth's resync of drifted accounts), and a
    /// protocol-nonce lane anchors at the highest nonce reported for it, as
    /// reth does for the sender's standard transactions.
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
        debug_assert!(
            self.protocol_admission_lock.is_locked(),
            "validity lanes are re-anchored under the admission lock"
        );
        let mut targets: HashMap<LaneId, Option<u64>> = HashMap::new();
        for (lane_id, nonce) in lanes {
            let entry = targets.entry(lane_id).or_default();
            *entry = (*entry).max(nonce);
        }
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
                Some(nonce) if authoritative_account_nonces => nonce,
                Some(nonce) => nonce.max(cursor.state_nonce),
                None => cursor.state_nonce,
            };
            let target = self.validity_cursor(
                lane_id,
                state_nonce,
                self.standard_pending_end(lane_id, state_nonce),
            );
            if target == cursor {
                continue;
            }
            let mut validity = self.validity.pool.write();
            let update = validity.set_lane_cursor(lane_id, target);
            self.publish_lane_update(&self.validity, &update);
            drop(validity);
            discarded.extend(update.discarded);
        }
        discarded
    }

    /// The nonce right after the standard store's consecutive pending run that
    /// starts at `from` in `lane_id`, or `from` when no such run starts there.
    /// Validity transactions behind that run are executable; those behind a gap
    /// or a parked standard transaction are not.
    fn standard_pending_end(&self, lane_id: LaneId, from: u64) -> u64 {
        let LaneId::Protocol(sender) = lane_id;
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
    }

    /// Splits `hashes` by the store currently holding each, in [`PoolStore::ALL`]
    /// order. Unknown hashes are attributed to the protocol pool.
    fn partition_hashes_by_store(&self, hashes: Vec<TxHash>) -> [Vec<TxHash>; 2] {
        let validity = self.validity.pool.read();
        let mut partitioned: [Vec<TxHash>; 2] = Default::default();
        for hash in hashes {
            let store =
                if validity.contains(&hash) { PoolStore::Validity } else { PoolStore::Protocol };
            partitioned[store.index()].push(hash);
        }
        partitioned
    }

    /// Removes `hashes` from whichever store holds each, publishes the matching
    /// listener events and re-anchors the validity lanes
    /// whose standard run changed. Returns everything removed, including
    /// validity transactions discarded by a lane re-anchor.
    fn remove_from_stores(
        &self,
        hashes: Vec<TxHash>,
        mode: RemoveMode,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        if hashes.is_empty() {
            return Vec::new();
        }
        let [protocol_hashes, validity_hashes] = self.partition_hashes_by_store(hashes);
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
            .map(|transaction| (LaneId::Protocol(transaction.sender()), anchor(transaction)))
            .collect();
        let validity_removed = self.remove_from_lane_store(&self.validity, &validity_hashes, mode);
        if mode == RemoveMode::Mined {
            // A mined validity transaction advanced its own lane's anchor; the
            // cursor must now also follow whatever standard run begins there.
            touched_lanes.extend(
                validity_removed.iter().map(|tx| (LaneId::Protocol(tx.sender()), anchor(tx))),
            );
        }
        removed.extend(validity_removed);
        removed.extend(self.sync_validity_lanes(touched_lanes, false));
        removed
    }

    /// Removes `hashes` from one lane store and publishes the listener events
    /// for what changed. Lane-cursor discards are included in the result.
    fn remove_from_lane_store(
        &self,
        store: &LaneStore<T>,
        hashes: &[TxHash],
        mode: RemoveMode,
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
                }
                removed
            }
            RemoveMode::WithDescendants => {
                let removed = pool.remove_transactions_and_descendants(hashes);
                if !removed.is_empty() {
                    store.listeners.write().on_discarded(&removed);
                }
                removed
            }
            RemoveMode::Mined => {
                let mut pruned = pool.prune_mined(hashes);
                store.listeners.write().on_lane_update(&pruned.lanes);
                pruned.removed.append(&mut pruned.lanes.discarded);
                pruned.removed
            }
        }
    }

    /// Returns the block-expiry bound for a validated transaction's validity
    /// predicates, or `None` when they impose no finite block bound.
    fn validity_block_expiry_bound(validated: &TransactionValidationOutcome<T>) -> Option<u64> {
        let transaction = validated.as_valid_transaction()?;
        transaction.transaction().validity_conditions().block().expiry_bound()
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
        let removed = self.remove_from_stores(expired, RemoveMode::Exact);
        if !removed.is_empty() {
            debug!(
                count = removed.len(),
                block = committed_block,
                "validity transactions invalidated by block expiry"
            );
        }
    }

    fn protocol_replacement_hash(&self, sender: Address, nonce: u64) -> Option<TxHash> {
        self.protocol_pool
            .get_transaction_by_sender_and_nonce(sender, nonce)
            .map(|existing| *existing.hash())
    }

    /// Finds the transaction another store holds in `transaction`'s slot, so a
    /// newcomer bound for `target` replaces it under the usual fee-bump rule
    /// instead of coexisting with it. The protocol pool and validity pool share
    /// protocol-nonce slots.
    fn cross_store_replacement(
        &self,
        target: PoolStore,
        transaction: &T,
    ) -> PoolResult<Option<CrossStoreReplacement<T>>> {
        let sender = transaction.sender();
        let nonce = transaction.nonce();
        let found = match target {
            PoolStore::Protocol => self
                .validity
                .pool
                .read()
                .lane_transaction(&LaneId::Protocol(sender), nonce)
                .map(|existing| (PoolStore::Validity, existing)),
            PoolStore::Validity => self
                .protocol_pool
                .get_transaction_by_sender_and_nonce(sender, nonce)
                .map(|existing| (PoolStore::Protocol, existing)),
        };
        let Some((store, existing)) = found else {
            return Ok(None);
        };
        let hash = *transaction.hash();
        if *existing.hash() == hash {
            return Err(PoolError::new(hash, PoolErrorKind::AlreadyImported));
        }
        let price_bumps = self.protocol_pool.config().price_bumps;
        if existing.transaction.is_replacement_underpriced(transaction, &price_bumps) {
            return Err(PoolError::new(hash, PoolErrorKind::ReplacementUnderpriced));
        }
        Ok(Some(CrossStoreReplacement { store, transaction: existing }))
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
            }
        }
        ValidityPoolMetrics::record_cross_store_replacement(cross.store != PoolStore::Validity);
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
    /// `insert`, under the admission lock. Replaces a same-nonce transaction the validity pool holds and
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
        let cross = match validated.as_valid_transaction() {
            Some(transaction) => {
                self.cross_store_replacement(PoolStore::Protocol, transaction.transaction())?
            }
            None => None,
        };
        let protocol_replaced = self.protocol_replacement_hash(sender, nonce);
        let replaced =
            protocol_replaced.or_else(|| cross.as_ref().map(|cross| *cross.transaction.hash()));
        // Capture the block-expiry bounds before `validated` is consumed below.
        let block_expiry_bound = Self::validity_block_expiry_bound(&validated);
        let result = match insert(validated) {
            Ok(result) => result,
            Err(error) => {
                if let Some(replaced) = protocol_replaced
                    && self.protocol_pool.get(&replaced).is_none()
                {
                    self.sync_validity_lanes([(LaneId::Protocol(sender), None)], false);
                }
                return Err(error);
            }
        };
        if let Some(cross) = cross {
            self.remove_cross_store_replaced(cross, hash);
        }
        self.register_block_expiry(hash, block_expiry_bound, replaced);
        self.share_validity_lane(LaneId::Protocol(sender));
        self.sync_validity_lanes([(LaneId::Protocol(sender), None)], false);
        Ok(result)
    }

    async fn add_lane_transaction(
        &self,
        store: PoolStore,
        origin: TransactionOrigin,
        transaction: T,
    ) -> PoolResult<AddedTransactionOutcome> {
        let balance_epoch = match self.lane_store(store) {
            Some(lane_store) => lane_store.pool.read().balance_epoch(),
            None => {
                return Err(PoolError::other(
                    *transaction.hash(),
                    "protocol-nonce transaction routed to a lane store",
                ));
            }
        };
        let validated = self.validator().validate_transaction(origin, transaction).await;
        self.add_validated_lane_transaction(store, validated, origin, balance_epoch)
    }

    /// Place the validity cursor behind the standard pending run,
    /// cut short at a same-slot transaction this insertion replaces.
    fn insert_cursor(
        &self,
        transaction: &T,
        state_nonce: u64,
        cross: Option<&CrossStoreReplacement<T>>,
    ) -> LaneCursor {
        let lane_id = LaneId::Protocol(transaction.sender());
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
        let LaneId::Protocol(sender) = lane_id;
        let run = state_nonce..next_nonce;
        let run_bid = if run.is_empty() {
            None
        } else {
            Bid::of_run(
                self.protocol_pool
                    .get_transactions_by_sender(sender)
                    .iter()
                    .filter(|transaction| run.contains(&transaction.nonce())),
            )
        };
        LaneCursor { state_nonce, next_nonce, run_bid }
    }

    /// Inserts a validated transaction into the lane store `store`.
    /// `balance_epoch` is that store's balance epoch read before validation
    /// started.
    ///
    /// A validity transaction that opted in with
    /// [`BasePooledTx::pool_full_diagnosis`] has its capacity or per-sender slot
    /// rejection diagnosed under the store's lock, and the error carries the
    /// [`ValidityPoolFullReason`] instead of the bare capacity kind.
    fn add_validated_lane_transaction(
        &self,
        store: PoolStore,
        validated: TransactionValidationOutcome<T>,
        origin: TransactionOrigin,
        balance_epoch: u64,
    ) -> PoolResult<AddedTransactionOutcome> {
        let block_expiry_bound = Self::validity_block_expiry_bound(&validated);
        let admission_guard = self.protocol_admission_lock.lock();
        if let Some(transaction) = validated.as_valid_transaction() {
            let hash = *transaction.transaction().hash();
            // Its pooled entry was pruned as mined, but canonical maintenance has
            // not finished, so this validation may predate the block.
            if admission_guard.contains(&hash) {
                return Err(PoolError::new(hash, PoolErrorKind::AlreadyImported));
            }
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
                let diagnose_overflow =
                    store == PoolStore::Validity && validated.transaction.pool_full_diagnosis();
                let cross = self.cross_store_replacement(store, &validated.transaction)?;
                let cursor =
                    self.insert_cursor(&validated.transaction, state_nonce, cross.as_ref());
                let validity_predicates = validated.transaction.validity_conditions().len();
                let sender = validated.sender();
                // A balance update during validation is invisible to the state-diff
                // affordability scan, so an ordinary validity transaction is
                // rechecked against the newest balance this store recorded.
                let validity_cost = *validated.transaction.cost();
                // Keep the lock order consistent everywhere: pool before listeners.
                let mut pool = lane_store.pool.write();
                // Stamp under the store lock, as reth does: a build reads bridged
                // descendants by `timestamp <= snapshot_at`, and that cutoff only
                // excludes later insertions if stamping and insertion are atomic.
                validated.timestamp = Instant::now();
                let mut listeners = lane_store.listeners.write();
                // Replacing a dormant root drops its wake registration, which
                // rolling back the lane contents alone cannot restore.
                let mut outcome = match pool.insert_validated_at(validated, cursor, |pool| {
                    if !pool.balance_covers(sender, validity_cost, balance, balance_epoch) {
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
                pool.record_validated_balance(sender, balance, balance_epoch);
                listeners.on_discarded(&outcome.anchor.discarded);
                let replaced_hash = outcome
                    .replaced
                    .as_ref()
                    .map(|replaced| *replaced.hash())
                    .or_else(|| cross.as_ref().map(|cross| *cross.transaction.hash()));
                let mut evicted = pool.evict_over_capacity();
                let inserted_hash = outcome.outcome.hash;
                let discarded_tx = evicted
                    .iter()
                    .find(|transaction| *transaction.hash() == inserted_hash)
                    .cloned();
                let survived = |moved: &Arc<ValidPoolTransaction<T>>| {
                    !evicted.iter().any(|transaction| transaction.hash() == moved.hash())
                };
                outcome.anchor.promoted.retain(survived);
                outcome.anchor.queued.retain(survived);
                outcome.promoted.retain(survived);
                ValidityPoolMetrics::record_evictions(evicted.len());
                if let Some(discarded) = discarded_tx {
                    evicted.retain(|transaction| *transaction.hash() != inserted_hash);
                    evicted.extend(outcome.replaced);
                    listeners.on_discarded(&evicted);
                    listeners.on_lane_moved(&outcome.anchor);
                    drop(listeners);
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
                ValidityPoolMetrics::record_admission(replaced_hash.is_some(), validity_predicates);
                // Release this store's locks before touching any other store or
                // the block-expiry index.
                drop(listeners);
                drop(pool);
                self.remove_block_expiry(&evicted);
                if let Some(cross) = cross {
                    self.remove_cross_store_replaced(cross, inserted_hash);
                }
                self.register_block_expiry(inserted_hash, block_expiry_bound, replaced_hash);
                if self.standard_store_holds_lane(LaneId::Protocol(sender)) {
                    self.validity.pool.write().mark_shared_lane(LaneId::Protocol(sender));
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
    /// placeholders until [`ValidityPool::insert_validated`] assigns them.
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
        let validity = self.validity.listeners.write().subscribe_pending(kind);
        merge_receivers(protocol, validity)
    }

    fn merged_new_transactions_listener(
        &self,
        kind: TransactionListenerKind,
    ) -> mpsc::Receiver<NewTransactionEvent<T>> {
        let protocol = self.protocol_pool.new_transactions_listener_for(kind);
        let validity = self.validity.listeners.write().subscribe_new_transactions(kind);
        merge_receivers(protocol, validity)
    }

    fn merged_all_transactions_listener(&self) -> AllTransactionsEvents<T> {
        let protocol = self.protocol_pool.all_transactions_event_listener();
        let validity = self.validity.listeners.write().subscribe_all();
        let mut merged = futures::stream::select_all([protocol, validity]);
        let (tx, rx) = mpsc::channel(VALIDITY_EVENT_CHANNEL_SIZE);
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
    fn merged_best_transactions(
        &self,
        attributes: BestTransactionsAttributes,
        skip_dormant: bool,
    ) -> MergeBestTransactions<T, O> {
        let base_fee = attributes.basefee;
        // The lane bookkeeping the merge relies on (anchors, shared lanes) and
        // validity iterator are snapshotted under one read lock, so an admission
        // cannot land between them and hand the merge a head whose lane it does
        // not know is ahead of state. Only reth's snapshot is taken separately,
        // and a stale one leaves a validity head waiting, never released early.
        // The bookkeeping comes from the validity pool's incremental indexes,
        // so this costs the lanes that straddle stores, not the pool sizes:
        // bridged runs are read member by member as the merge reaches them.
        let (validity, anchors, bridged_next, snapshot_at) = {
            let validity = self.validity.pool.read();
            (
                validity.best_transactions(self.ordering.clone(), base_fee, skip_dormant),
                validity.lanes_ahead_of_state().clone(),
                validity.shared_lanes_pending_end().collect(),
                Instant::now(),
            )
        };
        // A member admitted after the snapshot waits for the next build, as in every store.
        let protocol_pool = self.protocol_pool.clone();
        let read = move |LaneId::Protocol(sender), nonce| {
            protocol_pool
                .get_transaction_by_sender_and_nonce(sender, nonce)
                .filter(|transaction| transaction.timestamp <= snapshot_at)
        };
        // Reth hands back a boxed iterator of a private type, so it is boxed
        // once more as a `MergeSource`: one allocation per build.
        let protocol = self.protocol_pool.best_transactions_with_attributes(attributes);
        MergeBestTransactions::new(
            Box::new(protocol),
            Box::new(validity),
            self.ordering.clone(),
            base_fee,
        )
        .with_external_anchors(anchors)
        .with_bridged_descendants(BridgedDescendants { next: bridged_next, read: Box::new(read) })
    }

    /// Wakes the dormant transactions a commit of build `build` that wrote
    /// `state` may satisfy, each followed by the rest of its lane's pending
    /// run and the standard transactions bridged behind it as the pool holds
    /// them now. Only a commit that may wake something takes the validity
    /// pool's write lock.
    fn wake_dormant(&self, build: u64, state: &TxStateChanges<'_>) -> Vec<WokenLane<T>> {
        let affected = self.validity.pool.read().dormant_affected_by(state);
        if affected.is_empty() {
            return Vec::new();
        }
        let woken = self.validity.pool.write().wake_for_commit(build, &affected);
        let validity = self.validity.pool.read();
        woken
            .into_iter()
            .filter_map(|root| {
                let lane_id = LaneId::Protocol(root.sender());
                let validity_run = validity.pending_run_behind(&lane_id, &root)?;
                let end = root.nonce().checked_add(1)?.checked_add(validity_run.len() as u64)?;
                let standard_run = (end..).map_while(|nonce| {
                    self.protocol_pool.get_transaction_by_sender_and_nonce(root.sender(), nonce)
                });
                let run = validity_run.into_iter().chain(standard_run).collect();
                Some((root, run))
            })
            .collect()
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

    /// Whether the standard store owning `lane_id` holds any transaction in it.
    fn standard_store_holds_lane(&self, lane_id: LaneId) -> bool {
        let LaneId::Protocol(sender) = lane_id;
        self.protocol_pool.get_highest_transaction_by_sender(sender).is_some()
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
    fn invalidate_from_state_diff(&self, diffs: &[AccountStateDiff]) -> usize {
        self.apply_state_diff(diffs).len()
    }

    fn forget_balances(&self) {
        self.forget_validity_balances();
    }
}

impl<Client, S, Evm, T, O> TransactionPool for BaseTransactionPool<Client, S, Evm, T, O>
where
    Client: 'static,
    Evm: 'static,
    BaseTransactionValidator<Client, T, Evm>: TransactionValidator<Transaction = T>,
    T: BasePooledTx + reth_transaction_pool::EthPoolTransaction + 'static,
    O: reth_transaction_pool::TransactionOrdering<Transaction = T> + Clone,
    S: BlobStore + Clone,
{
    type Transaction = T;

    fn pool_size(&self) -> PoolSize {
        let mut size = self.protocol_pool.pool_size();
        let store_size = self.validity.pool.read().pool_size();
        size.pending += store_size.pending;
        size.pending_size += store_size.pending_size;
        size.queued += store_size.queued;
        size.queued_size += store_size.queued_size;
        size.total += store_size.total;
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
            self.validity
                .pool
                .read()
                .contains(&tx_hash)
                .then(|| self.validity.listeners.write().subscribe_hash(tx_hash).0)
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
        hashes.extend(
            self.validity
                .pool
                .read()
                .all_transactions()
                .into_iter()
                .filter(|transaction| transaction.propagate)
                .map(|transaction| *transaction.hash()),
        );
        hashes
    }

    fn pooled_transaction_hashes_max(&self, max: usize) -> Vec<TxHash> {
        let mut hashes = self.protocol_pool.pooled_transaction_hashes_max(max);
        if hashes.len() >= max {
            return hashes;
        }
        let remaining = max - hashes.len();
        hashes.extend(
            self.validity
                .pool
                .read()
                .all_transactions_iter()
                .filter(|transaction| transaction.propagate)
                .map(|transaction| *transaction.hash())
                .take(remaining),
        );
        hashes
    }

    fn pooled_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.pooled_transactions();
        transactions.extend(
            self.validity
                .pool
                .read()
                .all_transactions()
                .into_iter()
                .filter(|transaction| transaction.propagate),
        );
        transactions
    }

    fn pooled_transactions_max(
        &self,
        max: usize,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.pooled_transactions_max(max);
        if transactions.len() >= max {
            return transactions;
        }
        let remaining = max - transactions.len();
        transactions.extend(
            self.validity
                .pool
                .read()
                .all_transactions_iter()
                .filter(|transaction| transaction.propagate)
                .take(remaining)
                .cloned(),
        );
        transactions
    }

    fn max_tx_input_bytes(&self) -> usize {
        self.protocol_pool.max_tx_input_bytes()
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
            self.validity
                .pool
                .read()
                .get(&tx_hash)
                .and_then(|transaction| transaction.transaction.clone().try_into_pooled().ok())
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
        Box::new(self.merged_best_transactions(best_transactions_attributes, false))
    }

    fn best_transactions_with_attributes(
        &self,
        best_transactions_attributes: BestTransactionsAttributes,
    ) -> Box<dyn BestTransactions<Item = Arc<ValidPoolTransaction<Self::Transaction>>>> {
        Box::new(self.merged_best_transactions(best_transactions_attributes, false))
    }

    fn pending_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.pending_transactions();
        transactions.extend(self.validity.pool.read().pending_transactions());
        transactions
    }

    fn get_pending_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.protocol_pool.get_pending_transaction_by_sender_and_nonce(sender, nonce).or_else(
            || self.validity.pool.read().lane_pending_transaction(&LaneId::Protocol(sender), nonce),
        )
    }

    fn pending_transactions_max(
        &self,
        max: usize,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.pending_transactions_max(max);
        if transactions.len() >= max {
            return transactions;
        }
        let remaining = max - transactions.len();
        transactions
            .extend(self.validity.pool.read().pending_transactions_iter().take(remaining).cloned());
        transactions
    }

    fn queued_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.queued_transactions();
        transactions.extend(self.validity.pool.read().queued_transactions());
        transactions
    }

    fn pending_and_queued_txn_count(&self) -> (usize, usize) {
        let (mut pending, mut queued) = self.protocol_pool.pending_and_queued_txn_count();
        let (store_pending, store_queued) =
            self.validity.pool.read().pending_and_queued_txn_count();
        pending += store_pending;
        queued += store_queued;
        (pending, queued)
    }

    fn all_transactions(&self) -> AllPoolTransactions<Self::Transaction> {
        let mut transactions = self.protocol_pool.all_transactions();
        let pool = self.validity.pool.read();
        transactions.pending.extend(pool.pending_transactions());
        transactions.queued.extend(pool.queued_transactions());
        transactions
    }

    fn all_transaction_hashes(&self) -> Vec<TxHash> {
        let mut hashes = self.protocol_pool.all_transaction_hashes();
        hashes.extend(self.validity.pool.read().all_hashes());
        hashes
    }

    fn all_transactions_by_sender(
        &self,
        sender: Address,
    ) -> AllPoolTransactions<Self::Transaction> {
        let mut transactions = self.protocol_pool.all_transactions_by_sender(sender);
        let pool = self.validity.pool.read();
        transactions.pending.extend(pool.pending_transactions_by_sender(sender));
        transactions.queued.extend(pool.queued_transactions_by_sender(sender));
        transactions
    }

    fn remove_transactions(
        &self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        // Removals re-anchor validity lanes from the standard stores' state, so
        // they are serialized with admission like every other re-anchoring path.
        let _admission_guard = self.protocol_admission_lock.lock();
        self.remove_from_stores(hashes, RemoveMode::Exact)
    }

    fn remove_transactions_and_descendants(
        &self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let _admission_guard = self.protocol_admission_lock.lock();
        self.remove_from_stores(hashes, RemoveMode::WithDescendants)
    }

    fn remove_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let _admission_guard = self.protocol_admission_lock.lock();
        let mut removed = self.protocol_pool.remove_transactions_by_sender(sender);
        let mut pool = self.validity.pool.write();
        let store_removed = pool.remove_transactions_by_sender(sender);
        if !store_removed.is_empty() {
            self.validity.listeners.write().on_discarded(&store_removed);
        }
        removed.extend(store_removed);
        // The sender's validity lanes went with the rest, so nothing is left to re-anchor.
        removed
    }

    fn prune_transactions(
        &self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let _admission_guard = self.protocol_admission_lock.lock();
        self.remove_from_stores(hashes, RemoveMode::Mined)
    }

    fn retain_unknown<A>(&self, announcement: &mut A)
    where
        A: HandleMempoolData,
    {
        self.protocol_pool.retain_unknown(announcement);
        if announcement.is_empty() {
            return;
        }

        let validity = self.validity.pool.read();
        announcement.retain_by_hash(|hash| !validity.contains(hash));
    }

    fn retain_contains<A>(&self, announcement: &mut A)
    where
        A: HandleMempoolData,
    {
        let validity = self.validity.pool.read();
        announcement.retain_by_hash(|hash| {
            self.protocol_pool.get(hash).is_some() || validity.contains(hash)
        });
    }

    fn get(&self, tx_hash: &TxHash) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.protocol_pool.get(tx_hash).or_else(|| self.validity.pool.read().get(tx_hash))
    }

    fn get_all(&self, txs: Vec<TxHash>) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let validity = self.validity.pool.read();
        txs.into_iter()
            .filter_map(|tx| self.protocol_pool.get(&tx).or_else(|| validity.get(&tx)))
            .collect()
    }

    fn on_propagated(&self, txs: PropagatedTransactions) {
        let validity = self.validity.pool.read();
        let protocol_txs = PropagatedTransactions(
            txs.0.into_iter().filter(|(hash, _)| !validity.contains(hash)).collect(),
        );
        drop(validity);
        self.protocol_pool.on_propagated(protocol_txs)
    }

    fn get_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_transactions_by_sender(sender);
        transactions.extend(self.validity.pool.read().transactions_by_sender(sender));
        transactions
    }

    fn get_pending_transactions_with_predicate(
        &self,
        mut predicate: impl FnMut(&ValidPoolTransaction<Self::Transaction>) -> bool,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions =
            self.protocol_pool.get_pending_transactions_with_predicate(&mut predicate);
        transactions.extend(
            self.validity
                .pool
                .read()
                .pending_transactions()
                .into_iter()
                .filter(|transaction| predicate(transaction)),
        );
        transactions
    }

    fn get_pending_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_pending_transactions_by_sender(sender);
        transactions.extend(self.validity.pool.read().pending_transactions_by_sender(sender));
        transactions
    }

    fn get_queued_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_queued_transactions_by_sender(sender);
        transactions.extend(self.validity.pool.read().queued_transactions_by_sender(sender));
        transactions
    }

    fn get_highest_transaction_by_sender(
        &self,
        sender: Address,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let protocol = self.protocol_pool.get_highest_transaction_by_sender(sender);
        let validity =
            self.validity.pool.read().lane_highest_transaction(&LaneId::Protocol(sender));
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
        let lane_id = LaneId::Protocol(sender);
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
        self.protocol_pool.get_transaction_by_sender_and_nonce(sender, nonce).or_else(|| {
            self.validity.pool.read().lane_transaction(&LaneId::Protocol(sender), nonce)
        })
    }

    fn get_transactions_by_origin(
        &self,
        origin: TransactionOrigin,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_transactions_by_origin(origin);
        transactions.extend(
            self.validity
                .pool
                .read()
                .all_transactions()
                .into_iter()
                .filter(|transaction| transaction.origin == origin),
        );
        transactions
    }

    fn get_pending_transactions_by_origin(
        &self,
        origin: TransactionOrigin,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        let mut transactions = self.protocol_pool.get_pending_transactions_by_origin(origin);
        transactions.extend(
            self.validity
                .pool
                .read()
                .pending_transactions()
                .into_iter()
                .filter(|transaction| transaction.origin == origin),
        );
        transactions
    }

    fn unique_senders(&self) -> AddressSet {
        let mut senders = self.protocol_pool.unique_senders();
        senders.extend(self.validity.pool.read().unique_senders());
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
    Client: 'static,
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
        let mut merged = self.merged_best_transactions(attributes, dormancy.is_some());
        // Snapshot every store, reth's included, so a transaction that arrives
        // mid-build waits for the next build instead of joining this one, unless
        // it follows a dormant transaction a commit wakes.
        merged.no_updates();
        let wake = dormancy.map(|dormancy| {
            let (pool, build) = (self.clone(), dormancy.id());
            Box::new(move |state: &TxStateChanges<'_>| pool.wake_dormant(build, state))
                as DormancyWake<T>
        });
        Box::new(
            ParkedBestTransactions::new(merged, self.ordering.clone(), base_fee)
                .with_dormancy_wake(wake),
        )
    }

    fn begin_dormancy_build(
        &self,
        parent: B256,
        block_number: u64,
        pre_selection: Option<&TransitionState>,
    ) -> Option<DormancyBuild> {
        let build = self.validity.pool.write().begin_build(parent, block_number, pre_selection)?;
        let pool = Arc::clone(&self.validity.pool);
        Some(DormancyBuild::new(build, move |sealed| match sealed {
            Some((block_hash, parked)) => pool.write().seal_build(build, block_hash, parked),
            None => pool.write().abandon_build(build),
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
    /// Applies the latest-state balances of `addresses` to the validity pool and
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
                self.validity.pool.write().forget_balances();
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
        self.protocol_pool.set_block_info(info);
        self.sync_base_fee();
    }

    async fn revalidate_frame_transactions(&self) {
        self.protocol_pool.revalidate_frame_transactions().await;
    }

    fn on_canonical_state_change(
        &self,
        update: reth_transaction_pool::CanonicalStateUpdate<'_, Self::Block>,
    ) {
        let block_hash = update.hash();
        let block_number = update.number();
        let mined_transactions = update.mined_transactions.clone();
        let reorg = update.update_kind == PoolUpdateKind::Reorg;
        let changed_nonces: Vec<(Address, u64)> = update
            .changed_accounts
            .iter()
            .map(|account| (account.address, account.nonce))
            .collect();
        // Free mined capacity atomically with admission before the heavier pool
        // maintenance. A mined transaction is already canonical, so it must not
        // hold an admission slot or lane-store capacity that a concurrent
        // admission could count when deciding what to evict. The hashes stay
        // fenced from admission until reth's update below has finished.
        let mut touched_lanes = Vec::new();
        {
            let mut mined_fence = self.protocol_admission_lock.lock();
            mined_fence.extend(mined_transactions.iter().copied());
            {
                let mut pool = self.validity.pool.write();
                let pruned = pool.prune_mined(&mined_transactions);
                let mut listeners = self.validity.listeners.write();
                if !pruned.removed.is_empty() {
                    listeners.on_mined(&pruned.removed, block_hash);
                }
                listeners.on_lane_update(&pruned.lanes);
                touched_lanes.extend(
                    pruned.removed.iter().map(|tx| {
                        (LaneId::Protocol(tx.sender()), Some(tx.nonce().saturating_add(1)))
                    }),
                );
            }
            // A reorg skips the state-diff listener, so its balances reach the
            // validity pool only here, before any admission can use the old ones.
            // Mined transactions are pruned above and stay out of the removal.
            if reorg {
                let mut unaffordable = self.apply_latest_lane_balances(
                    update
                        .changed_accounts
                        .iter()
                        .map(|account| (account.address, account.balance)),
                );
                unaffordable.retain(|hash| !mined_transactions.contains(hash));
                self.remove_from_stores(unaffordable, RemoveMode::Exact);
            }
            let mut block_expiry = self.block_expiry.write();
            for hash in &mined_transactions {
                block_expiry.remove(hash);
            }
        }
        self.protocol_pool.on_canonical_state_change(update);
        self.sync_base_fee();
        self.validity
            .pool
            .write()
            .observe_canonical(BlockNumHash::new(block_number, block_hash), reorg);
        {
            let mut mined_fence = self.protocol_admission_lock.lock();
            // Reth's update is done, so lift this update's fence. Mined hashes are
            // not remembered past it: a reorg may make them admissible again.
            for hash in &mined_transactions {
                mined_fence.remove(hash);
            }
            // Re-anchor protocol-nonce validity lanes to the new account nonces,
            // and re-check every lane that relied on a standard pending run the
            // protocol pool may have reshuffled on its own. On a reorg only the
            // reported account nonces may move an anchor back; the mined
            // transactions' nonces are lower bounds and stay forward-only.
            let account_lanes = changed_nonces
                .into_iter()
                .map(|(address, nonce)| (LaneId::Protocol(address), Some(nonce)));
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
        }
        self.expire_by_block(block_number);
        let (validity_transactions, validity_bytes) = self.validity_pool_occupancy();
        ValidityPoolMetrics::record_occupancy(validity_transactions, validity_bytes);
    }

    fn update_accounts(&self, accounts: Vec<ChangedAccount>) {
        let _admission_guard = self.protocol_admission_lock.lock();
        let dropped = self.apply_latest_lane_balances(
            accounts.iter().map(|account| (account.address, account.balance)),
        );
        let invalidated = self.remove_from_stores(dropped, RemoveMode::Exact);
        if !invalidated.is_empty() {
            debug!(
                count = invalidated.len(),
                "validity transactions invalidated by balance change"
            );
        }
        let validity_lanes: Vec<_> = accounts
            .iter()
            .map(|account| (LaneId::Protocol(account.address), Some(account.nonce)))
            .collect();
        self.protocol_pool.update_accounts(accounts);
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
struct ValidityListeners<T: BasePooledTx> {
    by_hash: HashMap<TxHash, Vec<mpsc::UnboundedSender<TransactionEvent>>>,
    all_events: Vec<mpsc::Sender<FullTransactionEvent<T>>>,
    pending_all: Vec<mpsc::Sender<TxHash>>,
    pending_propagate: Vec<mpsc::Sender<TxHash>>,
    new_all: Vec<mpsc::Sender<NewTransactionEvent<T>>>,
    new_propagate: Vec<mpsc::Sender<NewTransactionEvent<T>>>,
}

impl<T: BasePooledTx> Default for ValidityListeners<T> {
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

impl<T: BasePooledTx> ValidityListeners<T> {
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
        let (tx, rx) = mpsc::channel(VALIDITY_EVENT_CHANNEL_SIZE);
        self.all_events.push(tx);
        AllTransactionsEvents::new(rx)
    }

    fn subscribe_pending(&mut self, kind: TransactionListenerKind) -> mpsc::Receiver<TxHash> {
        let (tx, rx) = mpsc::channel(VALIDITY_EVENT_CHANNEL_SIZE);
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
        let (tx, rx) = mpsc::channel(VALIDITY_EVENT_CHANNEL_SIZE);
        if kind.is_propagate_only() {
            self.new_propagate.push(tx);
        } else {
            self.new_all.push(tx);
        }
        rx
    }

    fn on_inserted(&mut self, pool: &ValidityPool<T>, outcome: &InsertOutcome<T>) {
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
    /// protocol side and the consumer would never learn that validity events stopped.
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
    let (tx, rx) = mpsc::channel(VALIDITY_EVENT_CHANNEL_SIZE);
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
mod tests {
    use std::{
        collections::HashSet,
        time::{Duration, Instant},
    };

    use alloy_consensus::{
        SignableTransaction, Transaction, TxEip1559, TxEip7702, transaction::SignerRecoverable,
    };
    use alloy_eips::{
        eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M, eip2718::Encodable2718, eip7702::Authorization,
    };
    use alloy_primitives::{Bytes, TxKind, U256};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_chains::ChainConfig;
    use base_common_consensus::{
        BaseBlock, BasePrimitives, BaseTransactionSigned, BaseTxEnvelope, TxDeposit,
    };
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_observability_events::{TransactionEventCapture, TransactionEventType};
    use base_test_utils::build_test_genesis_everest;
    use futures::StreamExt;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use reth_primitives_traits::{
        InMemorySize, SealedBlock, transaction::error::InvalidTransactionError,
    };
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_storage_api::AccountReader;
    use reth_tasks::Runtime;
    use reth_transaction_pool::{
        BatchTxProcessor, BatchTxRequest, CanonicalStateUpdate, PoolConfig, PoolUpdateKind,
        SubPoolLimit, TransactionOrigin,
        blobstore::InMemoryBlobStore,
        error::{InvalidPoolTransactionError, PoolErrorKind},
        identifier::TransactionId,
        validate::EthTransactionValidatorBuilder,
    };
    use tokio::sync::oneshot;

    use super::*;
    use crate::{
        BaseL1BlockInfo, BaseOrdering, BasePooledTransaction, BuilderApiImpl, BuilderApiServer,
        DEFAULT_MAX_VALIDITY_PREDICATES, NoExtensions, TransactionValidity, ValidatedTransaction,
        ValidityOperator, ValidityPredicate, is_already_imported_rejection,
        validity_pool::RECENT_BALANCE_BATCHES,
    };

    fn test_chain_id() -> u64 {
        ChainConfig::mainnet().chain_id
    }

    fn signer() -> PrivateKeySigner {
        PrivateKeySigner::random()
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

    type IntegrationPool = BaseTransactionPool<
        MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>,
        InMemoryBlobStore,
        BaseEvmConfig,
    >;

    const INTEGRATION_POOL_NOW_SECS: u64 = 1_700_000_000;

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

    fn build_integration_pool_at(
        config: PoolConfig,
        l1_fees: bool,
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
            .set_block_gas_limit(ETHEREUM_BLOCK_GAS_LIMIT_30M)
            .build_with_tasks(Runtime::test(), blob_store.clone())
            .map(|inner| {
                let validator =
                    BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default())
                        .require_l1_data_gas_fee(l1_fees);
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
        (BaseTransactionPool::new(pool, ordering), client)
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
        signed_1559_with_input(
            signer,
            nonce,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            Bytes::new(),
        )
    }

    fn signed_1559_with_input(
        signer: &PrivateKeySigner,
        nonce: u64,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
        input: Bytes,
    ) -> BasePooledTransaction {
        let tx = TxEip1559 {
            chain_id: test_chain_id(),
            nonce,
            gas_limit: 50_000 + 64 * input.len() as u64,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: TxKind::Call(Address::repeat_byte(0xEE)),
            value: U256::ZERO,
            access_list: Default::default(),
            input,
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

    fn validity_handler(
        pool: &IntegrationPool,
    ) -> BuilderApiImpl<IntegrationPool, TransactionValidity> {
        BuilderApiImpl::with_extensions(pool.clone(), true, DEFAULT_MAX_VALIDITY_PREDICATES)
            .with_price_bumps(pool.protocol_pool().config().price_bumps)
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
            signed_1559_with_fees(&signer, 0, max_fee_per_gas, 0)
        };
        let predicates =
            if store == PoolStore::Validity { expiry_predicates() } else { Vec::new() };
        (pool, [transaction(2_000), transaction(1_000)], predicates)
    }

    /// The builder counts a capacity discard without journaling it, whichever store is full.
    /// The duplicate the same handler rejects next is still journaled.
    #[rstest::rstest]
    #[case::standard(PoolStore::Protocol)]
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
        );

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
        assert!(is_already_imported_rejection(duplicate.message()), "{duplicate}");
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

    fn is_pending(pool: &IntegrationPool, hash: TxHash) -> bool {
        pool.pending_transactions().iter().any(|transaction| *transaction.hash() == hash)
    }

    fn set_balance(pool: &IntegrationPool, address: Address, balance: U256) {
        let client = pool.validator().validator().client();
        let nonce =
            client.basic_account(&address).ok().flatten().map_or(0, |account| account.nonce);
        client.add_account(address, ExtendedAccount::new(nonce, balance));
        pool.update_accounts(vec![ChangedAccount { address, nonce: 0, balance }]);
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

    fn best_hashes(pool: &IntegrationPool) -> Vec<TxHash> {
        pool.best_transactions().map(|transaction| *transaction.hash()).collect()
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
    async fn flashblock_index_conditions_expire_at_the_next_block_commit() {
        let (pool, client) = build_integration_pool();
        let signer = signer();
        fund(&client, signer.address());
        let gated = signed_1559(&signer, 1).with_validity_predicates(vec![
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(100),
            },
            ValidityPredicate::FlashblockIndex {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(1),
            },
        ]);
        let gated_hash = *gated.hash();
        pool.add_transaction(TransactionOrigin::Local, gated).await.unwrap();
        let block_only = signed_1559(&signer, 0).with_validity_predicates(vec![
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(100),
            },
        ]);
        let block_only_hash = *block_only.hash();
        pool.add_transaction(TransactionOrigin::Local, block_only).await.unwrap();

        // A flashblock-index predicate that bypasses ingress never holds, so the next commit
        // evicts it while a plain block deadline stays live.
        pool.expire_by_block(0);
        assert!(pool.get(&gated_hash).is_none());
        assert!(pool.get(&block_only_hash).is_some());

        pool.expire_by_block(100);
        assert!(pool.get(&block_only_hash).is_none());
    }

    fn listener_tx(nonce: u64) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        Arc::new(valid_pool_transaction(validity_1559(&signer(), nonce, 1000)))
    }

    /// A consumer of the merged pending listener that stops draining for longer than the channels
    /// can buffer must still be woken by validity transactions once it catches up. The merged
    /// receiver stays open on the protocol side, so a dropped validity listener would go unnoticed.
    #[tokio::test]
    async fn merged_pending_listener_keeps_validity_wakeups_after_consumer_stalls() {
        let mut listeners = ValidityListeners::<BasePooledTransaction>::default();
        let (_protocol_tx, protocol_rx) = mpsc::channel::<TxHash>(16);
        let validity_rx = listeners.subscribe_pending(TransactionListenerKind::All);
        let mut merged = merge_receivers(protocol_rx, validity_rx);

        // The forwarder fills the merged channel, blocks on it, and then the validity channel fills.
        let stalled = listener_tx(1);
        for _ in 0..3 * VALIDITY_EVENT_CHANNEL_SIZE {
            listeners.broadcast_pending(&stalled);
            tokio::task::yield_now().await;
        }
        while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(20), merged.recv()).await
        {
        }

        let next = listener_tx(2);
        listeners.broadcast_pending(&next);
        let woken = tokio::time::timeout(Duration::from_secs(1), merged.recv()).await;
        assert_eq!(woken.ok().flatten(), Some(*next.hash()));
    }

    #[tokio::test]
    async fn new_and_all_event_listeners_survive_full_channels() {
        let mut listeners = ValidityListeners::<BasePooledTransaction>::default();
        let mut new_events = listeners.subscribe_new_transactions(TransactionListenerKind::All);
        let mut all_events = listeners.subscribe_all();

        let stalled = listener_tx(1);
        for _ in 0..=VALIDITY_EVENT_CHANNEL_SIZE {
            listeners.broadcast_pending_transaction(&stalled);
        }
        for _ in 0..VALIDITY_EVENT_CHANNEL_SIZE {
            new_events.recv().await.unwrap();
            all_events.next().await.unwrap();
        }

        let next = listener_tx(2);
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
        let mut listeners = ValidityListeners::<BasePooledTransaction>::default();
        drop(listeners.subscribe_pending(TransactionListenerKind::All));
        drop(listeners.subscribe_pending(TransactionListenerKind::PropagateOnly));
        drop(listeners.subscribe_new_transactions(TransactionListenerKind::All));
        drop(listeners.subscribe_new_transactions(TransactionListenerKind::PropagateOnly));
        drop(listeners.subscribe_all());

        listeners.broadcast_pending_transaction(&listener_tx(1));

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

    /// Tips its whole fee cap, so a full store evicts the lowest fee cap first.
    fn validity_1559(
        signer: &PrivateKeySigner,
        nonce: u64,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        signed_1559_with_fees(signer, nonce, max_fee_per_gas, max_fee_per_gas)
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

    fn in_validity_pool(pool: &IntegrationPool, hash: TxHash) -> bool {
        pool.validity.pool.read().contains(&hash)
    }

    fn is_queued(pool: &IntegrationPool, hash: TxHash) -> bool {
        pool.queued_transactions().iter().any(|transaction| *transaction.hash() == hash)
    }

    /// Asserts `hash` is held by exactly `store` and nothing else.
    fn assert_store(pool: &IntegrationPool, hash: TxHash, store: PoolStore) {
        assert_eq!(in_protocol_pool(pool, hash), store == PoolStore::Protocol, "protocol {hash}");
        assert_eq!(in_validity_pool(pool, hash), store == PoolStore::Validity, "validity {hash}");
        assert!(pool.get(&hash).is_some(), "lookup {hash}");
    }

    fn assert_gone(pool: &IntegrationPool, hash: TxHash) {
        assert!(pool.get(&hash).is_none(), "{hash} is still pooled");
        assert!(!in_protocol_pool(pool, hash));
        assert!(!in_validity_pool(pool, hash));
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
        let block = SealedBlock::seal_slow(BaseBlock {
            header: alloy_consensus::Header {
                number,
                gas_limit: pool.block_info().block_gas_limit,
                timestamp: INTEGRATION_POOL_NOW_SECS + number * 2,
                ..Default::default()
            },
            body: Default::default(),
        });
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

    fn account_at(address: Address, nonce: u64) -> ChangedAccount {
        ChangedAccount { address, nonce, balance: U256::from(1_000_000_000_000_000_000u64) }
    }

    /// A held validity head buffers only its direct standard successor: the merge drops the rest
    /// of the queued run instead of handing every member to the parking iterator.
    #[tokio::test]
    async fn held_validity_head_drops_its_queued_run_beyond_the_successor() {
        let (pool, client) = build_integration_pool();
        let signer = funded_signer(&client);
        let other = funded_signer(&client);
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_000)).await;
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 1_000, 900)).await;
        let standard2 = add(&pool, signed_1559_with_fees(&signer, 2, 1_000, 950)).await;
        let unrelated = add(&pool, signed_1559_with_fees(&other, 0, 1_000, 500)).await;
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
        assert_eq!(commit_all(&mut best), vec![unrelated]);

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
            pool.validity.pool.read().lane_cursor(&LaneId::Protocol(signer.address())),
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
        // The merge still releases it, right behind the validity run it waits for.
        assert_eq!(best_hashes(&pool), vec![validity0, standard1]);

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
            pool.validity.pool.read().lane_cursor(&LaneId::Protocol(signer.address())),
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
        assert_eq!(best_hashes(&pool), vec![standard0, validity1, standard2]);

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
        let standard1 = add(&pool, signed_1559_with_fees(&signer, 1, 1_100, 1_100)).await;
        assert_gone(&pool, validity1);
        assert!(is_pending(&pool, validity2));
        assert_eq!(best_hashes(&pool), vec![standard0, standard1, validity2]);

        // A validity transaction replacing standard nonce 0 parks standard nonce 1
        // in reth and, with it, validity nonce 2. The merge still bridges the
        // standard transaction behind the validity head; validity nonce 2 waits
        // for the next canonical update.
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_100)).await;
        assert_gone(&pool, standard0);
        assert!(is_queued(&pool, standard1));
        assert!(is_queued(&pool, validity2));
        assert_eq!(best_hashes(&pool), vec![validity0, standard1]);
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
            signed_1559_with_fees(&replaced, 0, 2_000, 1_100),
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
    async fn discarded_protocol_replacement_re_anchors_validity_lane() {
        let filler_a = signer();
        let filler_b = signer();
        let sender_a = signer();
        let sender_b = signer();
        let sender_c = signer();
        let lane = LaneId::Protocol(sender_a.address());

        let filler_tx_a =
            signed_1559_with_input(&filler_a, 0, 10_000, 10_000, Bytes::from(vec![0; 4_096]));
        let filler_tx_b =
            signed_1559_with_input(&filler_b, 0, 10_000, 10_000, Bytes::from(vec![0; 4_096]));
        let incumbent_tx =
            signed_1559_with_input(&sender_a, 0, 5_000, 5_000, Bytes::from(vec![0; 0]));
        let oversized_replacement =
            signed_1559_with_input(&sender_a, 0, 6_000, 6_000, Bytes::from(vec![0; 4_096]));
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

        // The freed slot admits an unbumped standard transaction.
        let standard = add(&pool, signed_1559(&signer, 0)).await;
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
            pool.validity.pool.read().lane_cursor(&LaneId::Protocol(signer.address())),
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
        let balance_epoch = pool.validity.pool.read().balance_epoch();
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
                balance_epoch,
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
        let balance_epoch = pool.validity.pool.read().balance_epoch();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        set_balance(&pool, Address::repeat_byte(0x42), U256::ZERO);
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            balance_epoch,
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
                let balance_epoch = pool.validity.pool.read().balance_epoch();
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
                    balance_epoch,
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
        let balance_epoch = pool.validity.pool.read().balance_epoch();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;

        pool.forget_validity_balances();
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            balance_epoch,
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
        let balance_epoch = pool.validity.pool.read().balance_epoch();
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
            balance_epoch,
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
        let balance_epoch = pool.validity.pool.read().balance_epoch();
        let validated =
            pool.validator().validate_transaction(TransactionOrigin::External, replacement).await;

        // Still covers the incumbent, but not its fee bump.
        set_balance(&pool, sender.address(), incumbent_cost);
        pool.add_validated_lane_transaction(
            PoolStore::Validity,
            validated,
            TransactionOrigin::External,
            balance_epoch,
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
        let balance_epoch = pool.validity.pool.read().balance_epoch();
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
            balance_epoch,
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
        let balance_epoch = pool.validity.pool.read().balance_epoch();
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
            balance_epoch,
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
        let balance_epoch = pool.validity.pool.read().balance_epoch();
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
                balance_epoch,
            )
            .expect_err("no balance is known after the failed read");

        assert!(error.to_string().contains("sender balance may have changed during validation"));
        assert_gone(&pool, pooled);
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
        let others_validity = add(&pool, validity_1559(&other, 0, 1_000)).await;

        let removed: HashSet<_> = pool
            .remove_transactions_by_sender(signer.address())
            .iter()
            .map(|tx| *tx.hash())
            .collect();
        assert_eq!(removed, HashSet::from([standard, validity]));
        for hash in [standard, validity] {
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
        let signers: [_; 4] = std::array::from_fn(|_| funded_signer(&client));
        let resident = HashSet::from([
            add(&pool, signed_1559_with_fees(&signers[0], 0, 1_000, 1)).await,
            add(&pool, validity_1559(&signers[1], 0, 1_000)).await,
        ]);
        let attributes = BestTransactionsAttributes::new(0, None);

        let mut build = pool.best_transactions_with_attributes_and_parking(attributes, None);
        let late = [
            add(&pool, signed_1559_with_fees(&signers[2], 0, 1_000, 900)).await,
            add(
                &pool,
                signed_1559_with_fees(&signers[3], 0, 1_000, 900)
                    .with_validity_predicates(expiry_predicates()),
            )
            .await,
        ];
        for (hash, store) in late.into_iter().zip([PoolStore::Protocol, PoolStore::Validity]) {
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

        assert_eq!(best_hashes(&pool), vec![unrelated, validity0, standard1, standard2]);

        // A dropped validity head takes its standard descendants with it.
        let mut best = pool.best_transactions();
        let mut yielded = Vec::new();
        while let Some(transaction) = best.next() {
            if *transaction.hash() == validity0 {
                best.mark_invalid(&transaction, InvalidPoolTransactionError::Underpriced);
            }
            yielded.push(*transaction.hash());
        }
        assert_eq!(yielded, vec![unrelated, validity0]);

        // A validity run that is itself gapped releases nothing behind it.
        pool.remove_transactions(vec![validity0]);
        let validity3 = add(&pool, validity_1559(&signer, 3, 1_000)).await;
        assert!(is_queued(&pool, validity3) && is_queued(&pool, standard4));
        assert_eq!(best_hashes(&pool), vec![unrelated]);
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

        let mut best = pool.best_transactions();
        assert_eq!(held(&queued), before, "the snapshot holds none of the queued run");

        let late = add(&pool, signed_1559(&signer, 9)).await;
        let yielded: Vec<_> =
            std::iter::from_fn(|| best.next()).map(|transaction| *transaction.hash()).collect();
        assert_eq!(
            yielded,
            std::iter::once(validity0).chain(run.iter().copied()).collect::<Vec<_>>()
        );
        assert!(!yielded.contains(&late), "a mid-build arrival waits for the next build");
        assert!(best_hashes(&pool).contains(&late));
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
        let mut best = pool.best_transactions();
        let replacement = add(pool, replacement).await;
        assert_gone(pool, run[1]);
        let yielded: Vec<_> =
            std::iter::from_fn(|| best.next()).map(|transaction| *transaction.hash()).collect();
        assert_eq!(yielded, vec![head, run[0]]);
        assert_eq!(best_hashes(pool), vec![head, run[0], replacement, run[2]]);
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
        assert_eq!(best_hashes(&pool), vec![validity0, standard1, standard2]);

        // A fresh validity lane meets the waiting descendants again.
        pool.remove_transactions(vec![validity0]);
        assert!(best_hashes(&pool).is_empty());
        let validity0 = add(&pool, validity_1559(&signer, 0, 1_100)).await;
        assert_eq!(best_hashes(&pool), vec![validity0, standard1, standard2]);

        // The shared flag follows the standard store's hold on the lane: it is
        // dropped once nothing standard is left and set again by the next admission.
        let lane = LaneId::Protocol(signer.address());
        assert!(pool.validity.pool.read().is_shared_lane(&lane));
        pool.remove_transactions(vec![standard1, standard2]);
        assert!(!pool.validity.pool.read().is_shared_lane(&lane));
        assert_eq!(best_hashes(&pool), vec![validity0]);
        let standard1 = add(&pool, signed_1559(&signer, 1)).await;
        let standard2 = add(&pool, signed_1559(&signer, 2)).await;
        assert!(pool.validity.pool.read().is_shared_lane(&lane));
        assert_eq!(best_hashes(&pool), vec![validity0, standard1, standard2]);

        // Mining the validity transaction promotes the descendants in reth itself.
        commit_block(&pool, 1, vec![account_at(signer.address(), 1)], vec![validity0]);
        assert_gone(&pool, validity0);
        assert!(is_pending(&pool, standard1) && is_pending(&pool, standard2));
        assert_eq!(best_hashes(&pool), vec![standard1, standard2]);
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
        let lane = LaneId::Protocol(signer.address());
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
        let lane = LaneId::Protocol(signer.address());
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

    mod dormancy {
        use evm2::{
            AccountInfo,
            block::bundle_state::{AccountStatus, StorageSlot, TransitionAccount},
        };
        use rstest::rstest;

        use super::*;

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

        fn gated(
            transaction: BasePooledTransaction,
            blocker: ValidityPredicate,
        ) -> BasePooledTransaction {
            transaction.with_validity_predicates(
                expiry_predicates().into_iter().chain([blocker]).collect(),
            )
        }

        /// The hash this node gives block `number`.
        fn block_hash(number: u64) -> B256 {
            B256::from(U256::from(number))
        }

        /// Starts the owning build of block `number` on block `number - 1`.
        fn begin(pool: &IntegrationPool, number: u64) -> DormancyBuild {
            let no_writes = TransitionState::default();
            pool.begin_dormancy_build(block_hash(number - 1), number, Some(&no_writes))
                .expect("no other build owns the index")
        }

        /// Builds and seals block `number`, leaving `parked` parked.
        fn seal(pool: &IntegrationPool, number: u64, parked: &[(TxHash, ValidityPredicate)]) {
            let mut build = begin(pool, number);
            for (hash, predicate) in parked {
                build.park(*hash, predicate.clone());
            }
            build.seal(block_hash(number));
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

        /// The state a commit leaves after moving `CONTRACT`'s `slot` to one.
        fn slot_written(slot: U256) -> evm2::PendingState {
            let mut state = evm2::PendingState::default();
            state.insert_account(
                CONTRACT,
                Some(AccountInfo::default()),
                Some(AccountInfo::default()),
            );
            state.insert_storage(CONTRACT, slot, U256::ZERO, U256::from(1));
            state
        }

        #[tokio::test]
        async fn a_sealed_park_is_left_out_only_by_the_next_owning_build() {
            let (pool, client) = build_integration_pool();
            let signer = funded_signer(&client);
            let transaction = signed_1559(&signer, 0);
            let parked = add(&pool, gated(transaction, slot_is_one())).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);

            let build = begin(&pool, 2);
            assert!(!offered(&pool, &build).contains(&parked));
            assert!(best_hashes(&pool).contains(&parked), "other snapshots offer it");

            let concurrent =
                pool.begin_dormancy_build(block_hash(1), 2, Some(&TransitionState::default()));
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
            let (pool, client) = build_integration_pool();
            let signer = funded_signer(&client);
            let incumbent = gated(signed_1559_with_fees(&signer, 0, 1_000, 1_000), slot_is_one());
            let cost = *incumbent.cost();
            let parked = add(&pool, incumbent).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);
            let epoch = pool.validity.pool.read().balance_epoch();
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
                    epoch,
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
            best.wake_by_state(&slot_written(OTHER_SLOT).changes());
            assert!(commit_all(&mut best).is_empty());
            best.wake_by_state(&slot_written(SLOT).changes());
            assert_eq!(commit_all(&mut best), vec![parked]);
        }

        #[tokio::test]
        async fn a_commit_wakes_a_dormant_transaction_into_the_running_build() {
            let (pool, client) = build_integration_pool();
            let signer = funded_signer(&client);
            let parked = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);

            assert!(!best.wake_by_state(&slot_written(OTHER_SLOT).changes()));
            assert!(commit_all(&mut best).is_empty(), "an unrelated write wakes nothing");
            assert!(best.wake_by_state(&slot_written(SLOT).changes()));
            assert_eq!(commit_all(&mut best), vec![parked]);
        }

        /// A dormant root keeps the rest of its lane and the standard transaction bridged
        /// behind it out of the snapshot; woken, it is offered with them in nonce order.
        #[tokio::test]
        async fn lane_successors_wait_behind_a_dormant_root() {
            let (pool, client) = build_integration_pool();
            let signer = funded_signer(&client);
            let root = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            let tail = add(&pool, validity_1559(&signer, 1, 1_000)).await;
            let bridged = add(&pool, signed_1559(&signer, 2)).await;
            seal(&pool, 1, &[(root, slot_is_one())]);
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);

            assert!(commit_all(&mut best).is_empty());
            best.wake_by_state(&slot_written(SLOT).changes());
            assert_eq!(commit_all(&mut best), vec![root, tail, bridged]);
        }

        /// Admissions validated before a block can leave a validity transaction pending below
        /// the canonical nonce, with the sender's next standard transaction queued behind it.
        /// The builder skips that validity transaction without pruning it, so a descendant one
        /// build had no room for is offered behind it again in the next.
        #[tokio::test]
        async fn a_stale_validity_head_bridges_its_standard_descendant_in_every_build() {
            let (pool, client) = build_integration_pool();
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
            build.seal(block_hash(2));

            let build = begin(&pool, 3);
            assert_eq!(commit_all(&mut snapshot(&pool, &build)), vec![stale, descendant]);
        }

        #[rstest]
        #[case::validity(true)]
        #[case::bridged_standard(false)]
        #[tokio::test]
        async fn a_woken_lane_offers_what_arrived_after_the_snapshot(#[case] validity: bool) {
            let (pool, client) = build_integration_pool();
            let signer = funded_signer(&client);
            let root = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            seal(&pool, 1, &[(root, slot_is_one())]);
            let build = begin(&pool, 2);
            let mut best = snapshot(&pool, &build);

            let arrival =
                if validity { validity_1559(&signer, 1, 1_000) } else { signed_1559(&signer, 1) };
            let arrival = add(&pool, arrival).await;
            best.wake_by_state(&slot_written(SLOT).changes());
            assert_eq!(commit_all(&mut best), vec![root, arrival]);
        }

        /// A discard while a build owns the index leaves that build's wakes in place; its seal
        /// makes its own parks dormant, not what it carried from before the discard.
        #[rstest]
        #[case::reorg(PoolUpdateKind::Reorg)]
        #[case::canonical_block_off_the_tip(PoolUpdateKind::Commit)]
        #[tokio::test]
        async fn a_discard_mid_build_keeps_the_running_builds_wakes(#[case] kind: PoolUpdateKind) {
            let (pool, client) = build_integration_pool();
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
            best.wake_by_state(&slot_written(SLOT).changes());
            assert_eq!(commit_all(&mut best), vec![woken]);

            build.park(woken, slot_is_one());
            build.seal(block_hash(2));
            let next = offered(&pool, &begin(&pool, 3));
            assert!(!next.contains(&woken), "the build's own park is dormant");
            assert!(next.contains(&carried), "what it carried is not");
        }

        #[tokio::test]
        async fn a_reorg_onto_the_tip_keeps_the_index() {
            let (pool, client) = build_integration_pool();
            let signer = funded_signer(&client);
            let parked = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            let tip = canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Commit);
            let no_writes = TransitionState::default();
            let mut build = pool.begin_dormancy_build(block_hash(0), 1, Some(&no_writes)).unwrap();
            build.park(parked, slot_is_one());
            build.seal(tip);

            canonical_update(&pool, 1, Vec::new(), Vec::new(), PoolUpdateKind::Reorg);
            let build = pool.begin_dormancy_build(tip, 2, Some(&no_writes)).unwrap();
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
            let (pool, client) = build_integration_pool();
            let signer = funded_signer(&client);
            let parked = add(&pool, gated(signed_1559(&signer, 0), slot_is_one())).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);

            match discard {
                Discard::BuildOnAnotherParent => {
                    let no_writes = TransitionState::default();
                    let other_parent = B256::repeat_byte(0xff);
                    let build = pool.begin_dormancy_build(other_parent, 2, Some(&no_writes));
                    build.unwrap().seal(block_hash(2));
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
        #[case::pre_selection_write(slot_is_one(), 2, TransitionState::single(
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
        ))]
        #[tokio::test]
        async fn a_build_start_wakes_what_its_height_or_pre_selection_writes_satisfy(
            #[case] blocker: ValidityPredicate,
            #[case] number: u64,
            #[case] pre_selection: TransitionState,
        ) {
            let (pool, client) = build_integration_pool();
            let signer = funded_signer(&client);
            let parked = add(&pool, gated(signed_1559(&signer, 0), blocker.clone())).await;
            seal(&pool, 1, &[(parked, blocker)]);
            for unsatisfied in 2..number {
                let build = begin(&pool, unsatisfied);
                assert!(!offered(&pool, &build).contains(&parked), "block {unsatisfied}");
                build.seal(block_hash(unsatisfied));
            }

            let parent = block_hash(number - 1);
            let build = pool.begin_dormancy_build(parent, number, Some(&pre_selection)).unwrap();
            assert!(offered(&pool, &build).contains(&parked));
        }

        #[tokio::test]
        async fn a_removed_dormant_transaction_leaves_the_index() {
            let (pool, client) = build_integration_pool();
            let signer = funded_signer(&client);
            let transaction = gated(signed_1559(&signer, 0), slot_is_one());
            let parked = add(&pool, transaction.clone()).await;
            seal(&pool, 1, &[(parked, slot_is_one())]);

            pool.remove_transactions(vec![parked]);
            add(&pool, transaction).await;

            let build = begin(&pool, 2);
            assert!(offered(&pool, &build).contains(&parked));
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
        for slot in 0..2u64 {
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

    /// Commits block 1 mining `mined` while canonical maintenance is stalled inside reth's own
    /// pool update, and spawns `admit` inside that window. Returns the admission's result.
    ///
    /// Holding reth's pool lock stalls that update, so whatever maintenance does before it is
    /// observable as a stable state. `admit` is spawned only after `mined` has left the lane
    /// stores and maintenance has released the admission lock, which it does not take again
    /// until reth's update returns. Maintenance completes only once the admission holds that
    /// lock or has finished.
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
            while in_validity_pool(pool, mined) {
                assert!(
                    Instant::now() < deadline,
                    "mined capacity was not freed before reth's pool update"
                );
                std::thread::yield_now();
            }
            // Pruning runs under the admission lock, so taking it waits out the prune. From
            // here on, maintenance is held at reth's pool lock and any holder of the admission
            // lock is the admission spawned below.
            drop(pool.protocol_admission_lock.lock());
            let admission = admit();
            while !(admission.is_finished() || pool.protocol_admission_lock.is_locked()) {
                assert!(Instant::now() < deadline, "admission never reached the admission lock");
                std::thread::yield_now();
            }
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
        let transaction = validity_1559(&funded_signer(&client), 0, 1000);
        let mined = add(&pool, transaction.clone()).await;
        // A second submission validated against the pre-block state still passes validation.
        let balance_epoch = pool.validity.pool.read().balance_epoch();
        let stale =
            pool.validator().validate_transaction(TransactionOrigin::External, transaction).await;
        assert!(stale.is_valid());

        let readmission = admit_during_stalled_maintenance(&pool, Vec::new(), mined, || {
            let pool = pool.clone();
            tokio::task::spawn_blocking(move || {
                pool.add_validated_lane_transaction(
                    PoolStore::Validity,
                    stale,
                    TransactionOrigin::External,
                    balance_epoch,
                )
                .map(|_| ())
            })
        })
        .await;

        let error = readmission.unwrap_err().kind;
        assert!(matches!(error, PoolErrorKind::AlreadyImported), "{error:?}");
        assert_gone(&pool, mined);
    }

    #[tokio::test]
    async fn validity_pool_full_reason_survives_the_shared_insertion_sender() {
        let (pool, client) = build_integration_pool();
        let pool = pool.with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        let incumbent = add(&pool, validity_1559(&funded_signer(&client), 0, 10_000)).await;
        let (processor, sender) = BatchTxProcessor::new(pool.clone(), 8, Default::default());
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
        const GAS_LIMIT: u64 = 50_000 + 64 * 2_000;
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
}
