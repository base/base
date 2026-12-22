//! Lane storage and iteration for transactions kept outside the protocol
//! pool: the Base transaction sidecar (finite nonce channels and nonce-free
//! transactions) and the validity pool, which also holds protocol-nonce lanes.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet, VecDeque},
    ops::{Bound, Range},
    sync::{Arc, atomic::AtomicU64},
    time::{Duration, Instant},
};

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    Address, B256, TxHash, U64, U256, U512, Uint,
    map::{AddressMap, B256Map, HashMap, IndexSet},
};
use base_common_consensus::TxBaseConstants;
use rayon::prelude::*;
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use reth_transaction_pool::{
    AddedTransactionOutcome, BestTransactions, LocalTransactionConfig, PoolConfig, PoolResult,
    PoolSize, PriceBumpConfig, SubPoolLimit, TransactionOrdering, ValidPoolTransaction,
    error::{InvalidPoolTransactionError, PoolError, PoolErrorKind},
    identifier::{SenderId, TransactionId},
    pool::{AddedTransactionState, QueuedReason},
};
use revm::{database::TransitionState, state::EvmState};

use crate::{
    AccountWrite, BasePooledTx, BestTransactionPriority, BuildParks, Classification,
    DormancyAdvance, PARALLEL_OFFER_MIN, SealedBuild, UnifiedTipPriority, ValidityClock,
    ValidityPoolFullReason, ValidityPoolMetrics, ValidityPredicate, ValidityPredicateEvaluation,
    best::MergeSource,
    dormancy::{Dormancy, DormantSlot},
    ready_index::{ReadyId, ReadyIndex, ReadyIndexBest, ReadyRun},
};

/// A finite channel: `(sender, nonce_key)`.
pub(crate) type LaneId = (Address, U256);

/// Batches of balance updates kept so a validation that overlapped them still
/// learns its sender's newer balance. About one batch lands per canonical
/// block, and a validation spanning more than this many is left with an unknown
/// balance and rejected; the sender can resubmit.
pub(crate) const RECENT_BALANCE_BATCHES: usize = 8;

/// Validity transactions woken, or pulled from the validity store, between
/// two reads of the build's validity clock. A loop over validity transactions
/// overruns the clock by at most one batch of them.
pub(crate) const WAKE_BATCH: usize = 64;

/// Where a lane's cursor stands relative to canonical state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaneCursor {
    /// The channel nonce as validation or canonical maintenance last observed it.
    pub state_nonce: u64,
    /// The first nonce this lane can execute. Equal to `state_nonce` unless
    /// another store holds the pending run from `state_nonce` up to here.
    pub next_nonce: u64,
    /// The [`Bid`] of that other store's run, which executes before this
    /// lane; `None` when no run sits in front.
    pub run_bid: Option<Bid>,
}

impl LaneCursor {
    /// A cursor sitting at the canonical nonce.
    pub(crate) const fn at(state_nonce: u64) -> Self {
        Self { state_nonce, next_nonce: state_nonce, run_bid: None }
    }
}

#[derive(Debug)]
struct NonceLane<T: BasePooledTx> {
    /// Canonical nonce the lane was last anchored to.
    state_nonce: u64,
    /// First executable nonce; see [`LaneCursor::next_nonce`].
    next_nonce: u64,
    /// See [`LaneCursor::run_bid`].
    run_bid: Option<Bid>,
    /// Length of the consecutive pending run from `next_nonce`. Kept in step
    /// by every mutation, so pending and queued splits never walk the lane.
    pending_len: u64,
    /// Whether the owner found a fee-blocked standard transaction at this
    /// lane's anchor that a pending-base-fee drop can move.
    fee_drop_recheck_eligible: bool,
    transactions: BTreeMap<u64, Arc<ValidPoolTransaction<T>>>,
}

impl<T: BasePooledTx> NonceLane<T> {
    /// A lane at `cursor` holding the members of `transactions` at or past
    /// its executable cursor; members below it are dropped. No member sits
    /// below `next_nonce` afterwards either: insertion rejects such nonces and
    /// [`Self::set_next_nonce`] drops them.
    fn new(
        cursor: LaneCursor,
        mut transactions: BTreeMap<u64, Arc<ValidPoolTransaction<T>>>,
    ) -> Self {
        let transactions = transactions.split_off(&cursor.next_nonce);
        let mut lane = Self {
            state_nonce: cursor.state_nonce,
            next_nonce: cursor.next_nonce,
            run_bid: cursor.run_bid,
            pending_len: 0,
            fee_drop_recheck_eligible: false,
            transactions,
        };
        lane.extend_pending_run();
        lane
    }

    /// The nonce `offset` places past `next_nonce`, unless that overflows.
    const fn nonce_at(&self, offset: u64) -> Option<u64> {
        self.next_nonce.checked_add(offset)
    }

    /// Grows the pending run over every member directly following it.
    fn extend_pending_run(&mut self) {
        while self
            .nonce_at(self.pending_len)
            .is_some_and(|nonce| self.transactions.contains_key(&nonce))
        {
            self.pending_len += 1;
        }
    }

    fn is_pending(&self, nonce: u64) -> bool {
        nonce.checked_sub(self.next_nonce).is_some_and(|offset| offset < self.pending_len)
    }

    fn insert(
        &mut self,
        nonce: u64,
        transaction: Arc<ValidPoolTransaction<T>>,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        let replaced = self.transactions.insert(nonce, transaction);
        if self.nonce_at(self.pending_len) == Some(nonce) {
            self.extend_pending_run();
        }
        replaced
    }

    fn remove(&mut self, nonce: u64) -> Option<Arc<ValidPoolTransaction<T>>> {
        let removed = self.transactions.remove(&nonce)?;
        if self.is_pending(nonce) {
            self.pending_len = nonce - self.next_nonce;
        }
        Some(removed)
    }

    /// Moves the executable cursor, returning the members left below it.
    fn set_next_nonce(&mut self, next_nonce: u64) -> BTreeMap<u64, Arc<ValidPoolTransaction<T>>> {
        let retained = self.transactions.split_off(&next_nonce);
        let stale = std::mem::replace(&mut self.transactions, retained);
        self.next_nonce = next_nonce;
        self.pending_len = 0;
        self.extend_pending_run();
        stale
    }

    /// Key bound of the first member at or past `next_nonce + offset`; empty
    /// when that lies past `u64::MAX`.
    fn offset_start(&self, offset: u64) -> Bound<u64> {
        self.nonce_at(offset).map_or(Bound::Excluded(u64::MAX), Bound::Included)
    }

    /// Key bound right after the consecutive pending run; open when the run
    /// reaches `u64::MAX`.
    fn run_end(&self) -> Bound<u64> {
        self.nonce_at(self.pending_len).map_or(Bound::Unbounded, Bound::Excluded)
    }

    fn live_transactions(&self) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> {
        self.transactions.range(self.next_nonce..).map(|(_, transaction)| transaction)
    }

    fn consecutive_pending_transactions(
        &self,
    ) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> {
        self.transactions
            .range((Bound::Included(self.next_nonce), self.run_end()))
            .map(|(_, transaction)| transaction)
    }

    const fn consecutive_pending_len(&self) -> usize {
        self.pending_len as usize
    }

    fn queued_transactions(&self) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> {
        self.transactions
            .range((self.offset_start(self.pending_len), Bound::Unbounded))
            .map(|(_, transaction)| transaction)
    }

    /// What the tail pays once included: the lowest bid among the members and
    /// the run in front of them, all of which are included before it.
    fn bid(&self) -> Option<Bid> {
        Bid::of_run(self.transactions.values()).into_iter().chain(self.run_bid).reduce(Bid::min)
    }

    /// Whether every live member is in the pending run.
    fn is_fully_pending(&self) -> bool {
        self.transactions.last_key_value().is_none_or(|(nonce, _)| self.is_pending(*nonce))
    }

    /// The nonce right after the lane's consecutive pending run, or `None`
    /// when nothing is pending.
    fn pending_end(&self) -> Option<u64> {
        (self.pending_len > 0).then(|| self.next_nonce.saturating_add(self.pending_len))
    }

    const fn cursor(&self) -> LaneCursor {
        LaneCursor {
            state_nonce: self.state_nonce,
            next_nonce: self.next_nonce,
            run_bid: self.run_bid,
        }
    }

    /// The first member of the pending run, when the run starts at the canonical nonce.
    fn anchored_root(&self) -> Option<&Arc<ValidPoolTransaction<T>>> {
        (self.next_nonce == self.state_nonce && self.pending_len > 0)
            .then(|| self.transactions.get(&self.next_nonce))
            .flatten()
    }
}

/// Transactions whose lane state changed when a lane cursor moved.
#[derive(Debug)]
pub(crate) struct LaneUpdate<T: BasePooledTx> {
    /// Removed because their nonce is below the new cursor and can never execute.
    pub discarded: Vec<Arc<ValidPoolTransaction<T>>>,
    /// Joined the lane's consecutive pending run.
    pub promoted: Vec<Arc<ValidPoolTransaction<T>>>,
    /// Left the lane's consecutive pending run because the cursor moved back
    /// behind a gap.
    pub queued: Vec<Arc<ValidPoolTransaction<T>>>,
}

impl<T: BasePooledTx> Default for LaneUpdate<T> {
    fn default() -> Self {
        Self { discarded: Vec::new(), promoted: Vec::new(), queued: Vec::new() }
    }
}

impl<T: BasePooledTx> LaneUpdate<T> {
    pub(crate) fn extend(&mut self, other: Self) {
        self.discarded.extend(other.discarded);
        self.promoted.extend(other.promoted);
        self.queued.extend(other.queued);
    }
}

/// Outcome returned after inserting into the 2D nonce sidecar.
#[derive(Debug)]
pub(crate) struct InsertOutcome<T: BasePooledTx> {
    pub outcome: AddedTransactionOutcome,
    pub replaced: Option<Arc<ValidPoolTransaction<T>>>,
    /// Lane changes from anchoring the cursor to the validation state. These
    /// stand even if the insertion is rolled back.
    pub anchor: LaneUpdate<T>,
    /// Queued successors the inserted transaction made pending.
    pub promoted: Vec<Arc<ValidPoolTransaction<T>>>,
}

/// Outcome returned after pruning mined transactions from the 2D nonce sidecar.
#[derive(Debug)]
pub(crate) struct PruneMinedOutcome<T: BasePooledTx> {
    pub removed: Vec<Arc<ValidPoolTransaction<T>>>,
    /// Lane changes caused by advancing cursors past the mined nonces.
    pub lanes: LaneUpdate<T>,
}

/// Admission and capacity limits for the sidecar, mirroring the protocol pool.
#[derive(Debug, Clone)]
pub(crate) struct SidecarLimits {
    /// Count and byte caps across all sidecar transactions.
    pub capacity: SubPoolLimit,
    /// Per-sender transaction slot cap; one existing lane head may exceed it.
    pub max_account_slots: usize,
    /// Minimum `max_fee_per_gas` accepted, in wei.
    pub minimal_protocol_basefee: u64,
    /// Senders and origins exempt from the per-sender slot cap.
    pub local_transactions: LocalTransactionConfig,
}

impl SidecarLimits {
    /// Applies the protocol pool's fee floor, slot cap and pending subpool cap.
    pub(crate) fn from_pool_config(config: &PoolConfig) -> Self {
        Self {
            capacity: config.pending_limit,
            max_account_slots: config.max_account_slots,
            minimal_protocol_basefee: config.minimal_protocol_basefee,
            local_transactions: config.local_transactions_config.clone(),
        }
    }

    /// Limits that never reject or evict.
    pub(crate) fn unlimited() -> Self {
        Self {
            capacity: SubPoolLimit::new(usize::MAX, usize::MAX),
            max_account_slots: usize::MAX,
            minimal_protocol_basefee: 0,
            local_transactions: LocalTransactionConfig::default(),
        }
    }
}

/// Running totals checked against [`SidecarLimits`], the sender ids held by
/// live transactions, and each sender's summed `cost()` against its balance for
/// coinbase tip backing.
#[derive(Debug, Default)]
struct SidecarUsage {
    size: usize,
    per_sender: HashMap<Address, usize>,
    sender_ids: SidecarSenderIds,
    /// Exact sum of each sender's `cost()`s. Fewer than 2^64 values below
    /// 2^256 cannot overflow 512 bits, so additions and removals never saturate.
    sender_costs: HashMap<Address, U512>,
    /// Each sender's balance, `None` when unknown, and the balance epoch it was
    /// recorded at. Kept only for senders with sidecar transactions; an unknown
    /// or missing balance backs nothing.
    sender_balances: HashMap<Address, (Option<U256>, u64)>,
    /// Advanced by every batch of balance updates, so a balance read during
    /// validation can be ordered against them.
    balance_epoch: u64,
    /// The latest balance and epoch of every address named in at least the
    /// last [`RECENT_BALANCE_BATCHES`] balance update batches, including
    /// senders that had no entry then. Pruned once every
    /// [`RECENT_BALANCE_BATCHES`] batches, so it holds at most twice that many.
    recent_balances: HashMap<Address, (U256, u64)>,
    /// The epoch of the last [`Self::forget_balances`] call. A validation that
    /// observed an earlier epoch may have missed balance updates, so its
    /// admission is never trusted.
    balances_forgotten_at: u64,
    /// Each sender's live transactions, so a change in the sender's backing
    /// reaches them without scanning the pool.
    sender_hashes: HashMap<Address, HashSet<TxHash>>,
    /// The backing last applied to each sender's transactions.
    applied_backing: HashMap<Address, bool>,
    /// Senders whose applied backing changed since
    /// [`TwoDNoncePool::take_backing_changes`] last took them. A lane in
    /// another store behind a sender's run ranks by that run's backed tips.
    backing_changes: HashSet<Address>,
}

impl SidecarUsage {
    fn add<T: BasePooledTx>(&mut self, transaction: &ValidPoolTransaction<T>) {
        self.size += transaction.transaction.size();
        let sender = transaction.sender();
        *self.per_sender.entry(sender).or_default() += 1;
        *self.sender_costs.entry(sender).or_default() +=
            U512::from(*transaction.transaction.cost());
        self.sender_hashes.entry(sender).or_default().insert(*transaction.hash());
    }

    fn remove<T: BasePooledTx>(&mut self, transaction: &ValidPoolTransaction<T>) {
        self.size = self.size.saturating_sub(transaction.transaction.size());
        let sender = transaction.sender();
        if let Some(cost) = self.sender_costs.get_mut(&sender) {
            *cost -= U512::from(*transaction.transaction.cost());
        }
        if let Some(hashes) = self.sender_hashes.get_mut(&sender) {
            hashes.remove(transaction.hash());
        }
        if let Some(count) = self.per_sender.get_mut(&sender) {
            *count -= 1;
            if *count == 0 {
                self.per_sender.remove(&sender);
                self.sender_costs.remove(&sender);
                self.sender_balances.remove(&sender);
                self.sender_hashes.remove(&sender);
                self.applied_backing.remove(&sender);
                self.backing_changes.remove(&sender);
            }
        }
        self.sender_ids.release(transaction.sender_id());
        for id in transaction.authority_ids.iter().flatten() {
            self.sender_ids.release(*id);
        }
    }

    /// Returns the senders whose balance was recorded.
    fn apply_balance_updates(
        &mut self,
        updates: impl IntoIterator<Item = (Address, U256)>,
    ) -> Vec<Address> {
        self.balance_epoch += 1;
        // An entry older than the window never answers a lookup, so pruning
        // only bounds memory and can be batched.
        if self.balance_epoch.is_multiple_of(RECENT_BALANCE_BATCHES as u64) {
            let oldest_retained = self.balance_epoch - RECENT_BALANCE_BATCHES as u64;
            self.recent_balances.retain(|_, (_, epoch)| *epoch > oldest_retained);
        }
        let mut recorded = Vec::new();
        for (sender, balance) in updates {
            self.recent_balances.insert(sender, (balance, self.balance_epoch));
            if self.per_sender.contains_key(&sender) {
                self.sender_balances.insert(sender, (Some(balance), self.balance_epoch));
                recorded.push(sender);
            }
        }
        recorded
    }

    /// Moves the epoch past the retained window and records it, so validity
    /// admissions validated before this call are rejected. Recorded balances
    /// keep backing pooled transactions' tips until an update names their
    /// sender. A validation from before this call can still replace a pooled
    /// sender's recorded balance, but only with one read no earlier than it.
    fn forget_balances(&mut self) {
        self.balance_epoch += RECENT_BALANCE_BATCHES as u64 + 1;
        self.balances_forgotten_at = self.balance_epoch;
        self.recent_balances.clear();
    }

    fn record_validated_balance(&mut self, sender: Address, balance: U256, epoch: u64) {
        if !self.per_sender.contains_key(&sender) {
            return;
        }
        let recorded = self.validated_balance(sender, balance, epoch);
        self.sender_balances.insert(sender, recorded);
    }

    fn validated_balance(&self, sender: Address, balance: U256, epoch: u64) -> (Option<U256>, u64) {
        match self.sender_balances.get(&sender) {
            Some(recorded) if recorded.1 > epoch => *recorded,
            Some(_) => (Some(balance), epoch),
            None => self.balance_since(sender, balance, epoch),
        }
    }

    /// `sender`'s current balance given `balance` read at epoch `epoch`: the
    /// newest update for `sender` since then, else `balance`. Unknown when
    /// batches since `epoch` are no longer retained.
    fn balance_since(&self, sender: Address, balance: U256, epoch: u64) -> (Option<U256>, u64) {
        if self.balance_epoch.saturating_sub(epoch) > RECENT_BALANCE_BATCHES as u64 {
            return (None, self.balance_epoch);
        }
        match self.recent_balances.get(&sender) {
            Some((recent, recent_epoch)) if *recent_epoch > epoch => (Some(*recent), *recent_epoch),
            _ => (Some(balance), epoch),
        }
    }

    /// Whether `sender`'s balance covers the summed `cost()` of all its sidecar
    /// transactions, which then all rank by their coinbase tips.
    fn tip_backed(&self, sender: &Address) -> bool {
        let cost = self.sender_costs.get(sender).copied().unwrap_or_default();
        self.sender_balances
            .get(sender)
            .and_then(|(balance, _)| *balance)
            .is_some_and(|balance| cost <= U512::from(balance))
    }

    fn sender_count(&self, sender: &Address) -> usize {
        self.per_sender.get(sender).copied().unwrap_or_default()
    }
}

/// Sender ids for sidecar transactions, counted by the live transactions that
/// reference each address as their sender or payer.
///
/// Reth's `SenderIdentifiers` never releases an id, so it would keep an entry
/// for every address the sidecar has ever seen. Here an id is released with
/// its last reference, and a returning address gets a fresh id.
#[derive(Debug, Default)]
pub struct SidecarSenderIds {
    next_id: u64,
    ids: AddressMap<(SenderId, usize)>,
    addresses: HashMap<SenderId, Address>,
}

impl SidecarSenderIds {
    /// Returns the id for `address` and records one more reference to it.
    pub fn acquire(&mut self, address: Address) -> SenderId {
        let (id, references) = self.ids.entry(address).or_insert_with(|| {
            let id = SenderId::from(self.next_id);
            self.next_id = self.next_id.wrapping_add(1);
            self.addresses.insert(id, address);
            (id, 0)
        });
        *references += 1;
        *id
    }

    /// Drops one reference to `id`, releasing the id with its last reference.
    pub fn release(&mut self, id: SenderId) {
        let Some(address) = self.addresses.get(&id).copied() else {
            return;
        };
        let Some((_, references)) = self.ids.get_mut(&address) else {
            return;
        };
        *references -= 1;
        if *references == 0 {
            self.ids.remove(&address);
            self.addresses.remove(&id);
        }
    }

    /// Returns the number of addresses that currently hold an id.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Returns `true` when no address holds an id.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}

/// What a candidate pays the block builder per gas, as [`crate::UnifiedTipOrdering`]
/// ranks it: nothing at a base fee above `fee_cap`, otherwise
/// `min(tip, tip_fee_cap - base_fee)`.
///
/// A backed coinbase tip over the gas limit does not depend on the base fee, so
/// it only sets `tip`. A priority fee is capped by what the fee cap leaves over
/// the base fee, so it sets both terms. A lane tail is included only after every
/// member ahead of it and the run another store holds in front of them, so it
/// bids the lowest of their bids ([`Self::min`]). Ranking by its own bid would
/// let a lane whose head never pays outrank, and push out, lanes that do. Equal
/// bids rank by validity predicate count, fewer higher, as the builder does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bid {
    /// The lowest fee cap: below it the candidate cannot be included.
    fee_cap: u128,
    /// The lowest tip per gas that does not depend on the base fee.
    tip: UnifiedTipPriority,
    /// The lowest fee cap that caps a tip at what it leaves over the base fee,
    /// held as a per-gas bid (`gas` 1) so it carries the validity predicate
    /// count that breaks a tie at it.
    tip_fee_cap: UnifiedTipPriority,
}

impl Bid {
    pub(crate) fn of<T: BasePooledTx>(transaction: &T) -> Self {
        Self::with_tip_backing(transaction, transaction.coinbase_tip_backed())
    }

    fn with_tip_backing<T: BasePooledTx>(transaction: &T, tip_backed: bool) -> Self {
        let fee_cap = transaction.max_fee_per_gas();
        let predicates = transaction.validity_conditions().len();
        if let Some(tip) = transaction.coinbase_tip().filter(|_| tip_backed) {
            return Self {
                fee_cap,
                tip: UnifiedTipPriority::new(tip, transaction.gas_limit(), predicates),
                tip_fee_cap: UnifiedTipPriority::new(U256::from(u128::MAX), 1, predicates),
            };
        }
        // A legacy gas price has no priority fee: all it leaves over the base fee tips.
        let tip = transaction.max_priority_fee_per_gas().map_or(U256::MAX, U256::from);
        Self {
            fee_cap,
            tip: UnifiedTipPriority::new(tip, 1, predicates),
            tip_fee_cap: UnifiedTipPriority::new(U256::from(fee_cap), 1, predicates),
        }
    }

    /// The bid of the last of a run of transactions, each included only after
    /// those before it; `None` for an empty run.
    pub(crate) fn of_run<'a, T: BasePooledTx + 'a>(
        run: impl IntoIterator<Item = &'a Arc<ValidPoolTransaction<T>>>,
    ) -> Option<Self> {
        run.into_iter().map(|transaction| Self::of(&transaction.transaction)).reduce(Self::min)
    }

    /// The bid of a candidate that pays only once both bidders are included.
    fn min(self, other: Self) -> Self {
        Self {
            fee_cap: self.fee_cap.min(other.fee_cap),
            tip: self.tip.min(other.tip),
            tip_fee_cap: self.tip_fee_cap.min(other.tip_fee_cap),
        }
    }

    /// What a fee cap leaves over `base_fee`, as a tip per gas with the fee
    /// cap's predicate count.
    fn tip_left(fee_cap: UnifiedTipPriority, base_fee: u64) -> UnifiedTipPriority {
        UnifiedTipPriority { tip: fee_cap.tip.saturating_sub(U256::from(base_fee)), ..fee_cap }
    }

    /// The smallest integer priority fee per gas that outranks `displaced`
    /// for a transaction carrying `predicates` validity predicates.
    ///
    /// A priority-fee bid has gas 1, so it ties `displaced` at the floor of
    /// its per-gas bid; fewer predicates win that tie, otherwise the next wei
    /// is needed. `None` when the fee exceeds `u128::MAX`.
    fn minimum_priority_fee(displaced: UnifiedTipPriority, predicates: usize) -> Option<u128> {
        let gas = U256::from(displaced.gas.max(1));
        let floor = displaced.tip / gas;
        let minimum = if UnifiedTipPriority::new(floor, 1, predicates) > displaced {
            floor
        } else {
            floor.checked_add(U256::from(1))?
        };
        u128::try_from(minimum).ok()
    }

    /// The smallest coinbase tip that outranks `displaced` for a transaction
    /// with `gas_limit` and `predicates` validity predicates.
    ///
    /// Ties `displaced` at the exact quotient of its per-gas bid over
    /// `gas_limit`; fewer predicates win that tie, otherwise the next wei is
    /// needed. `None` when the tip exceeds `U256::MAX`.
    fn minimum_coinbase_tip(
        displaced: UnifiedTipPriority,
        gas_limit: u64,
        predicates: usize,
    ) -> Option<U256> {
        let gas_limit = gas_limit.max(1);
        let product: Uint<320, 5> = displaced.tip.widening_mul(U64::from(gas_limit));
        let floor_320 = product / Uint::<320, 5>::from(displaced.gas.max(1));
        let limbs = floor_320.as_limbs();
        if limbs[4] != 0 {
            return None;
        }
        let floor = U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]]);
        if UnifiedTipPriority::new(floor, gas_limit, predicates) > displaced {
            Some(floor)
        } else {
            floor.checked_add(U256::from(1))
        }
    }
}

/// Eviction rank of a candidate (a lane tail or a nonce-free transaction); the
/// smallest is evicted first: unexecutable before executable, then non-local
/// before local, then the lowest fee cap when unexecutable or the lowest [`Bid`]
/// at the pending base fee when executable (the candidate the builder picks
/// last), then the most recently received.
///
/// `max_fee_per_gas` alone would rank a zero-tip transaction with an inflated
/// fee cap, which pays nothing while blocks are full, above transactions that
/// tip.
#[derive(Debug, Clone, Copy)]
struct EvictionKey {
    /// No nonce gap sits in front of the candidate.
    gapless: bool,
    local: bool,
    bid: Bid,
    received: Reverse<Instant>,
    hash: TxHash,
}

/// Which eviction candidate a threshold belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CandidateRef {
    Lane(LaneId),
    NonceFree(B256),
}

impl EvictionKey {
    /// The base fees at which the candidate's [`EvictionGroup`] can change: past its fee cap it
    /// becomes unexecutable, and past the largest base fee its tip fits under the fee cap's
    /// margin it ranks by fee cap. Its group is the same at any two base fees with none of these
    /// between them.
    fn thresholds(&self) -> impl Iterator<Item = u64> {
        let fee_cap = u64::try_from(self.bid.fee_cap).ok();
        let fits = |base_fee: u64| self.bid.tip <= Bid::tip_left(self.bid.tip_fee_cap, base_fee);
        // The tip fits at every base fee up to the largest one it fits at, since the margin only
        // shrinks.
        let tip = fits(0).then(|| {
            let mut fits_at = 0u64;
            if fits(u64::MAX) {
                return u64::MAX;
            }
            let mut high = u64::MAX;
            while high - fits_at > 1 {
                let middle = fits_at + (high - fits_at) / 2;
                if fits(middle) {
                    fits_at = middle;
                } else {
                    high = middle;
                }
            }
            fits_at
        });
        self.gapless.then_some(()).into_iter().flat_map(move |()| fee_cap.into_iter().chain(tip))
    }

    /// Where the candidate ranks at `base_fee`; see [`EvictionOrder`].
    fn group(&self, base_fee: u64) -> EvictionGroup {
        if !self.gapless || self.bid.fee_cap < u128::from(base_fee) {
            EvictionGroup::Unexecutable
        } else if self.bid.tip <= Bid::tip_left(self.bid.tip_fee_cap, base_fee) {
            EvictionGroup::Tip
        } else {
            EvictionGroup::FeeCap
        }
    }
}

/// The [`EvictionOrder`] set a candidate sits in at a given base fee.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvictionGroup {
    /// Behind a nonce gap, or with a fee cap below the base fee: ranked by fee cap.
    Unexecutable,
    /// Executable, bidding its base-fee-independent `tip`: ranked by it.
    Tip,
    /// Executable, bidding what `tip_fee_cap` leaves over the base fee: ranked
    /// by `tip_fee_cap`.
    FeeCap,
}

/// A candidate [`SimulatedCandidates`] holds, as the set of its [`EvictionGroup`]
/// orders it.
#[derive(Debug, Clone, Copy)]
enum SimulatedCandidate {
    /// Ranked by fee cap, as [`EvictionOrder`] ranks its unexecutable set.
    Unexecutable((bool, u128, Reverse<Instant>, TxHash)),
    /// Ranked by the tip the candidate bids at the pending base fee.
    Executable((bool, UnifiedTipPriority, Reverse<Instant>, TxHash)),
}

/// The candidates a simulated eviction walk exposes or re-ranks, which rank
/// alongside the pool's own [`EvictionOrder`] without changing it.
#[derive(Debug, Default)]
struct SimulatedCandidates {
    unexecutable: BTreeSet<(bool, u128, Reverse<Instant>, TxHash)>,
    executable: BTreeSet<(bool, UnifiedTipPriority, Reverse<Instant>, TxHash)>,
    /// Where each pushed transaction ranks, so re-ranking one replaces its
    /// entry without scanning the sets.
    ranked: HashMap<TxHash, SimulatedCandidate>,
}

impl SimulatedCandidates {
    /// Ranks `key` at `base_fee`, replacing any earlier ranking of the same
    /// transaction.
    fn push(&mut self, key: &EvictionKey, base_fee: u64) {
        let candidate = match key.group(base_fee) {
            EvictionGroup::Unexecutable => SimulatedCandidate::Unexecutable((
                key.local,
                key.bid.fee_cap,
                key.received,
                key.hash,
            )),
            EvictionGroup::Tip => {
                SimulatedCandidate::Executable((key.local, key.bid.tip, key.received, key.hash))
            }
            EvictionGroup::FeeCap => SimulatedCandidate::Executable((
                key.local,
                Bid::tip_left(key.bid.tip_fee_cap, base_fee),
                key.received,
                key.hash,
            )),
        };
        match self.ranked.insert(key.hash, candidate) {
            Some(SimulatedCandidate::Unexecutable(previous)) => {
                self.unexecutable.remove(&previous);
            }
            Some(SimulatedCandidate::Executable(previous)) => {
                self.executable.remove(&previous);
            }
            None => {}
        }
        match candidate {
            SimulatedCandidate::Unexecutable(candidate) => {
                self.unexecutable.insert(candidate);
            }
            SimulatedCandidate::Executable(candidate) => {
                self.executable.insert(candidate);
            }
        }
    }
}

/// Every eviction candidate, in the set of its [`EvictionGroup`] at the pending
/// base fee, each set ordered as [`EvictionKey`] ranks it.
///
/// A bid depends on the base fee, but within a group the order does not: every
/// `FeeCap` candidate's bid moves by the same amount. So a base fee change
/// moves only the candidates that change group, and eviction compares the
/// first of each set.
#[derive(Debug, Default)]
struct EvictionOrder {
    unexecutable: BTreeSet<(bool, u128, Reverse<Instant>, TxHash)>,
    by_tip: BTreeSet<(bool, UnifiedTipPriority, Reverse<Instant>, TxHash)>,
    by_fee_cap: BTreeSet<(bool, UnifiedTipPriority, Reverse<Instant>, TxHash)>,
}

impl EvictionOrder {
    fn insert(&mut self, key: &EvictionKey, group: EvictionGroup) {
        match group {
            EvictionGroup::Unexecutable => {
                self.unexecutable.insert((key.local, key.bid.fee_cap, key.received, key.hash))
            }
            EvictionGroup::Tip => {
                self.by_tip.insert((key.local, key.bid.tip, key.received, key.hash))
            }
            EvictionGroup::FeeCap => {
                self.by_fee_cap.insert((key.local, key.bid.tip_fee_cap, key.received, key.hash))
            }
        };
    }

    fn remove(&mut self, key: &EvictionKey, group: EvictionGroup) {
        match group {
            EvictionGroup::Unexecutable => {
                self.unexecutable.remove(&(key.local, key.bid.fee_cap, key.received, key.hash))
            }
            EvictionGroup::Tip => {
                self.by_tip.remove(&(key.local, key.bid.tip, key.received, key.hash))
            }
            EvictionGroup::FeeCap => {
                self.by_fee_cap.remove(&(key.local, key.bid.tip_fee_cap, key.received, key.hash))
            }
        };
    }

    /// The candidate to evict first at `base_fee`.
    fn first(&self, base_fee: u64) -> Option<TxHash> {
        if let Some(&(_, _, _, hash)) = self.unexecutable.first() {
            return Some(hash);
        }
        let by_fee_cap = self.by_fee_cap.first().map(|&(local, fee_cap, received, hash)| {
            (local, Bid::tip_left(fee_cap, base_fee), received, hash)
        });
        self.by_tip.first().copied().into_iter().chain(by_fee_cap).min().map(|(.., hash)| hash)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.unexecutable.is_empty() && self.by_tip.is_empty() && self.by_fee_cap.is_empty()
    }

    #[cfg(test)]
    fn contains(&self, key: &EvictionKey, group: EvictionGroup) -> bool {
        match group {
            EvictionGroup::Unexecutable => {
                self.unexecutable.contains(&(key.local, key.bid.fee_cap, key.received, key.hash))
            }
            EvictionGroup::Tip => {
                self.by_tip.contains(&(key.local, key.bid.tip, key.received, key.hash))
            }
            EvictionGroup::FeeCap => {
                self.by_fee_cap.contains(&(key.local, key.bid.tip_fee_cap, key.received, key.hash))
            }
        }
    }
}

/// Base transaction sidecar for finite non-zero nonce channels and nonce-free transactions.
///
/// Finite channels are kept in ordered `(sender, nonce_key)` lanes. Nonce-free
/// transactions have no sequencing relationship, so they are stored separately
/// by replay id and compete independently in the best-transactions iterator.
#[derive(Debug)]
pub(crate) struct TwoDNoncePool<T: BasePooledTx> {
    lanes: HashMap<LaneId, NonceLane<T>>,
    nonce_free: B256Map<Arc<ValidPoolTransaction<T>>>,
    hashes: B256Map<Arc<ValidPoolTransaction<T>>>,
    price_bump_config: PriceBumpConfig,
    limits: SidecarLimits,
    usage: SidecarUsage,
    /// Whether transactions sequenced on the account's protocol nonce (nonce
    /// key zero, including non-Base types) are stored in `(sender, 0)`
    /// lanes. The Base transaction sidecar rejects them; the validity pool accepts them.
    protocol_nonce_lanes: bool,
    /// Every eviction candidate. Kept in step with `lanes` and `nonce_free`
    /// so eviction never scans the pool.
    eviction_order: EvictionOrder,
    /// The key each lane's tail currently holds in `eviction_order`.
    lane_candidates: HashMap<LaneId, EvictionKey>,
    /// The key each nonce-free transaction, by replay id, currently holds in
    /// `eviction_order`.
    nonce_free_candidates: B256Map<EvictionKey>,
    /// Every candidate by the base fees at which its group can change; see
    /// [`EvictionKey::thresholds`].
    candidate_thresholds: BTreeSet<(u64, CandidateRef)>,
    /// The pending block's base fee.
    base_fee: u64,
    /// The base fee `eviction_order` ranks its candidates at. Eviction is the order's only
    /// reader, so a base fee change re-ranks the candidates it moves only before the next
    /// eviction, and changes that cancel out cost nothing; see [`Self::sync_eviction_order`].
    eviction_base_fee: u64,
    #[cfg(test)]
    base_fee_candidate_visits: Arc<std::sync::atomic::AtomicUsize>,
    /// Lanes whose executable cursor sits past their canonical anchor, with
    /// that anchor. Kept in step with `lanes` so a build never scans them.
    ahead_of_state: HashMap<LaneId, u64>,
    /// Protocol-nonce lanes ahead of state. Only these ahead lanes depend on
    /// the protocol pending base fee, so a fee update iterates this index
    /// instead of every ahead lane.
    protocol_ahead_of_state: IndexSet<LaneId>,
    /// Protocol-nonce lanes whose queued members sit behind a cursor at the
    /// canonical anchor with no pending run and whose owner flagged a
    /// fee-blocked standard transaction at that anchor. Kept in step with
    /// `lanes` so a fee change never scans queued transactions.
    fee_drop_recheck_lanes: IndexSet<LaneId>,
    /// Lanes another store also holds transactions in, flagged by the owner
    /// when the two meet. Cleared with the lane; a flag may outlive the other
    /// store's transactions, so readers verify before relying on it.
    shared_lanes: HashSet<LaneId>,
    /// Lanes with a pending run whose root is not dormant, so the snapshot of the build owning
    /// the dormancy index costs the lanes it offers. An `IndexSet` iterates its live entries
    /// densely, where a hash set walks its whole table, which keeps its size after lanes go
    /// dormant.
    ready_lanes: IndexSet<LaneId>,
    /// Replay ids of the nonce-free transactions that are not dormant.
    ready_nonce_free: IndexSet<B256>,
    dormancy: Dormancy,
    /// Every pending wake in the order it was added, from `pending_log_start` on, so an offer
    /// ordered ahead of a build learns what was woken since; see [`Self::pending_since`].
    pending_log: VecDeque<TxHash>,
    /// The position of the first entry of `pending_log` among every wake ever logged.
    pending_log_start: u64,
    /// Moves whenever the priority of a pooled validity transaction may have changed: the tip
    /// backing of a sender with a coinbase tip changed. An offer ordered on another epoch is
    /// stale.
    offer_epoch: u64,
    /// The block whose canonical update set `base_fee`, the base fee of the block after it.
    base_fee_block: Option<B256>,
    /// Set from [`Self::seal_build`] to [`Self::end_seal`], while a seal applies in chunks.
    seal_in_progress: bool,
    /// The base fee of the block after the last sealed one, as its builder computed it.
    next_base_fee: Option<(B256, u64)>,
    /// What is known about each ready root on the dormancy tip; `None` unless enabled with
    /// [`Self::with_classification`].
    classification: Option<Classification>,
    /// The ready root of each lane, as classification tracks it.
    classified_lanes: HashMap<LaneId, Arc<ValidPoolTransaction<T>>>,
    /// The ready nonce-free transactions, by replay id, as classification tracks them.
    classified_nonce_free: B256Map<Arc<ValidPoolTransaction<T>>>,
    /// Every ready run in priority order, for snapshots that cost nothing per transaction;
    /// `None` unless enabled with [`Self::with_ready_index`].
    ready_index: Option<ReadyIndex<T>>,
    /// Each lane's totals, as of its last refresh.
    lane_totals: HashMap<LaneId, LaneTotals>,
    /// The sum of `lane_totals`.
    lanes_total: LaneTotals,
    /// Summed size of the nonce-free transactions.
    nonce_free_size: usize,
    /// Nonce-free transactions with a last valid millisecond, by it, so expiry visits only those
    /// that expired.
    nonce_free_expiry: BTreeSet<(u64, B256)>,
    /// Reads the time for the wakes that start a build. Tests replace it to
    /// script how long those wakes take.
    now: fn() -> Instant,
}

/// The most pending wakes [`TwoDNoncePool`] logs; older entries are dropped, and an offer ordered
/// before them is rebuilt.
pub const PENDING_LOG_LIMIT: usize = 1 << 21;

/// What [`TwoDNoncePool::begin_build`] hands the owning build: its id, the classification
/// generation of the tip it starts on, and the eligibility the writes before selection cleared,
/// with the generation each was eligible from.
pub(crate) type BuildStart = (u64, u64, Vec<(TxHash, u64)>);

/// A lane's pending and queued counts and summed sizes, kept so pool size reads are constant time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LaneTotals {
    pending: usize,
    pending_size: usize,
    queued: usize,
    queued_size: usize,
}

impl LaneTotals {
    fn of<T: BasePooledTx>(lane: &NonceLane<T>) -> Self {
        let mut totals = Self::default();
        for transaction in lane.transactions.values() {
            let size = transaction.transaction.size();
            if lane.is_pending(transaction.nonce()) {
                totals.pending += 1;
                totals.pending_size += size;
            } else {
                totals.queued += 1;
                totals.queued_size += size;
            }
        }
        totals
    }

    const fn add(&mut self, other: Self) {
        self.pending += other.pending;
        self.pending_size += other.pending_size;
        self.queued += other.queued;
        self.queued_size += other.queued_size;
    }

    const fn subtract(&mut self, other: Self) {
        self.pending -= other.pending;
        self.pending_size -= other.pending_size;
        self.queued -= other.queued;
        self.queued_size -= other.queued_size;
    }
}

/// A batch of unclassified transactions for the classifier, with the tip and generation it is
/// classified against.
#[derive(Debug)]
pub(crate) struct ClassificationBatch<T: BasePooledTx> {
    /// The dormancy tip whose state the batch is evaluated on.
    pub tip: BlockNumHash,
    /// The classification generation of that tip.
    pub generation: u64,
    /// The transactions to classify.
    pub transactions: Vec<Arc<ValidPoolTransaction<T>>>,
}

/// What the classifier found for one transaction; `None` when its state could not be read.
pub(crate) type ClassificationResult<T> =
    (Arc<ValidPoolTransaction<T>>, Option<ValidityPredicateEvaluation>);

impl<T: BasePooledTx> TwoDNoncePool<T> {
    /// Creates a new 2D nonce sidecar pool without admission limits.
    pub(crate) fn new(price_bump_config: PriceBumpConfig) -> Self {
        Self {
            lanes: HashMap::default(),
            nonce_free: B256Map::default(),
            hashes: B256Map::default(),
            price_bump_config,
            limits: SidecarLimits::unlimited(),
            usage: SidecarUsage::default(),
            protocol_nonce_lanes: false,
            eviction_order: EvictionOrder::default(),
            lane_candidates: HashMap::default(),
            nonce_free_candidates: B256Map::default(),
            candidate_thresholds: BTreeSet::new(),
            eviction_base_fee: 0,
            base_fee: 0,
            #[cfg(test)]
            base_fee_candidate_visits: Arc::default(),
            ahead_of_state: HashMap::default(),
            protocol_ahead_of_state: IndexSet::default(),
            fee_drop_recheck_lanes: IndexSet::default(),
            shared_lanes: HashSet::default(),
            ready_lanes: IndexSet::default(),
            ready_nonce_free: IndexSet::default(),
            dormancy: Dormancy::default(),
            pending_log: VecDeque::new(),
            pending_log_start: 0,
            offer_epoch: 0,
            base_fee_block: None,
            seal_in_progress: false,
            next_base_fee: None,
            classification: None,
            classified_lanes: HashMap::default(),
            classified_nonce_free: B256Map::default(),
            ready_index: None,
            lane_totals: HashMap::default(),
            lanes_total: LaneTotals::default(),
            nonce_free_size: 0,
            nonce_free_expiry: BTreeSet::new(),
            now: Instant::now,
        }
    }

    /// Replaces the time source of the wakes that start a build.
    #[cfg(test)]
    pub(crate) const fn set_now(&mut self, now: fn() -> Instant) {
        self.now = now;
    }

    /// Applies admission and capacity limits. Call before inserting.
    #[must_use]
    pub(crate) fn with_limits(mut self, limits: SidecarLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Classifies every ready root on the dormancy tip; see [`Classification`]. Call before
    /// inserting.
    #[must_use]
    pub(crate) fn with_classification(mut self) -> Self {
        self.classification = Some(Classification::default());
        self
    }

    /// Keeps every ready run in a [`ReadyIndex`], which the owning build's snapshot walks under
    /// [`BaseOrdering::CoinbaseTip`]. Call before inserting.
    #[must_use]
    pub(crate) fn with_ready_index(mut self) -> Self {
        self.ready_index = Some(ReadyIndex::default());
        self
    }

    /// Also stores transactions sequenced on the account's protocol nonce, in
    /// `(sender, 0)` lanes. Call before inserting.
    #[must_use]
    pub(crate) const fn with_protocol_nonce_lanes(mut self) -> Self {
        self.protocol_nonce_lanes = true;
        self
    }

    /// The nonce key of the lane `transaction` is sequenced in: its Base transaction
    /// channel, or zero for a protocol-nonce transaction when this pool stores
    /// those. `None` for nonce-free transactions and for protocol-nonce
    /// transactions the pool does not accept.
    fn lane_key(&self, transaction: &T) -> Option<U256> {
        if transaction.is_base_tx_nonce_free() {
            return None;
        }
        transaction
            .base_tx_nonce_channel_key()
            .or_else(|| self.protocol_nonce_lanes.then_some(U256::ZERO))
    }

    /// Returns the summed `size()` of every pooled transaction.
    pub(crate) const fn size(&self) -> usize {
        self.usage.size
    }

    /// Returns the number of pooled transactions.
    pub(crate) fn len(&self) -> usize {
        self.hashes.len()
    }

    /// Returns whether the pool holds no transactions.
    pub(crate) fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    /// Returns the configured per-sender transaction slot cap.
    pub(crate) const fn max_account_slots(&self) -> usize {
        self.limits.max_account_slots
    }

    /// Rejects a new transaction the protocol pool would refuse: a fee cap below
    /// the protocol floor, or a transaction from a non-local sender that already
    /// fills its slots. Replacements never add a slot.
    ///
    /// Reth exempts an account's next nonce from the slot cap, which lets an
    /// account hold one transaction past it. A sender can open any number of
    /// lanes, each with its own head, so only the head of a lane already
    /// holding queued transactions is exempt, a head on a fresh lane counts
    /// against the cap, and the exemption admits one transaction past the cap
    /// per sender rather than one per lane.
    fn ensure_admissible(
        &self,
        transaction: &ValidPoolTransaction<T>,
        is_replacement: bool,
        fills_existing_lane_head: bool,
    ) -> PoolResult<()> {
        let hash = *transaction.hash();
        let fee_cap = transaction.max_fee_per_gas();
        if fee_cap < u128::from(self.limits.minimal_protocol_basefee) {
            return Err(PoolError::new(
                hash,
                PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(fee_cap),
            ));
        }
        let sender = transaction.sender();
        let local = &self.limits.local_transactions;
        if !is_replacement && !local.is_local(transaction.origin, &sender) {
            let limit = if fills_existing_lane_head {
                self.limits.max_account_slots.saturating_add(1)
            } else {
                self.limits.max_account_slots
            };
            if self.usage.sender_count(&sender) >= limit {
                return Err(PoolError::new(hash, PoolErrorKind::SpammerExceededCapacity(sender)));
            }
        }
        Ok(())
    }

    /// Evicts the lowest-priority transactions until the sidecar fits its
    /// capacity, returning them so callers can release their guard slots.
    ///
    /// Only lane tails and nonce-free transactions are candidates, so eviction
    /// never opens a nonce gap. Candidates that cannot execute (behind a nonce
    /// gap, or with a fee cap below the pending base fee) go first: they cost
    /// nothing to hold, so ranking them by fee alone would let such spam push
    /// out executable transactions. Executable candidates go in the reverse of
    /// the order the builder picks them in. See [`EvictionKey`] for the full
    /// order. Each eviction is `O(m + log n)`, where `m` is the
    /// evicted lane's length: re-ranking the lane walks it for its [`Bid`].
    pub(crate) fn evict_over_capacity(&mut self) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut evicted = Vec::new();
        while self.limits.capacity.is_exceeded(self.hashes.len(), self.usage.size)
            && let Some(hash) = self.eviction_candidate()
            && let Some(transaction) = self.remove_hash(hash)
        {
            evicted.push(transaction);
        }
        evicted
    }

    /// Diagnoses why `discarded`, which [`Self::evict_over_capacity`] just removed, could not fit
    /// in the pool, returning either the exact minimum priority fee per gas that would have kept
    /// it or the structural blocker that prevented priority fee alone from admitting it.
    pub(crate) fn diagnose_discard(
        &self,
        discarded: &ValidPoolTransaction<T>,
        cursor: LaneCursor,
    ) -> ValidityPoolFullReason {
        let lane_id =
            self.lane_key(&discarded.transaction).map(|nonce_key| (discarded.sender(), nonce_key));
        if let Some(lane_id) = lane_id {
            let (fully_pending, expected_nonce) =
                self.lanes.get(&lane_id).map_or((true, cursor.next_nonce), |lane| {
                    (lane.is_fully_pending(), lane.pending_end().unwrap_or(lane.next_nonce))
                });
            let tx_nonce = discarded.nonce();
            if !fully_pending || tx_nonce != expected_nonce {
                return ValidityPoolFullReason::NonceGap { expected_nonce, tx_nonce };
            }
        }

        let initial_predecessor_bid =
            lane_id.and_then(|id| self.lanes.get(&id).and_then(NonceLane::bid).or(cursor.run_bid));
        if let Some(pred) = initial_predecessor_bid
            && pred.fee_cap < u128::from(self.base_fee)
        {
            return ValidityPoolFullReason::AncestorFeeCapBelowBaseFee {
                ancestor_max_fee_per_gas: pred.fee_cap,
                base_fee_per_gas: self.base_fee,
            };
        }

        let mut sim_len = self.hashes.len() + 1;
        let mut sim_size = self.usage.size + discarded.transaction.size();
        let inserted_is_local =
            self.limits.local_transactions.is_local(discarded.origin, &discarded.sender());
        let own_lane_tail =
            lane_id.and_then(|id| self.lane_candidates.get(&id).map(|key| key.hash));

        debug_assert_eq!(self.eviction_base_fee, self.base_fee, "eviction synced the order");
        let mut unexec_iter = self.eviction_order.unexecutable.iter().peekable();
        let mut tip_iter = self.eviction_order.by_tip.iter().peekable();
        let mut feecap_iter = self.eviction_order.by_fee_cap.iter().peekable();
        let mut extra = SimulatedCandidates::default();
        let mut lane_remaining: HashMap<LaneId, usize> = HashMap::default();
        let mut evicted_hashes: HashSet<TxHash> = HashSet::default();
        let mut sim_sender_costs: HashMap<Address, U512> = HashMap::default();
        let mut flipped_backed_senders: HashSet<Address> = HashSet::default();
        let mut superseded_hashes: HashSet<TxHash> = HashSet::default();
        let mut displaced_exec_tip: Option<UnifiedTipPriority> = None;

        while self.limits.capacity.is_exceeded(sim_len, sim_size) {
            while unexec_iter.peek().is_some_and(|&&(.., hash)| {
                Some(hash) == own_lane_tail || superseded_hashes.contains(&hash)
            }) {
                unexec_iter.next();
            }
            while tip_iter.peek().is_some_and(|&&(.., hash)| {
                Some(hash) == own_lane_tail || superseded_hashes.contains(&hash)
            }) {
                tip_iter.next();
            }
            while feecap_iter.peek().is_some_and(|&&(.., hash)| {
                Some(hash) == own_lane_tail || superseded_hashes.contains(&hash)
            }) {
                feecap_iter.next();
            }

            let next_hash = if let Some(unexec_key) = unexec_iter
                .peek()
                .copied()
                .copied()
                .into_iter()
                .chain(extra.unexecutable.first().copied())
                .min()
            {
                if unexec_iter.peek().is_some_and(|&&key| key == unexec_key) {
                    unexec_iter.next();
                } else {
                    extra.unexecutable.pop_first();
                }
                unexec_key.3
            } else {
                let from_tip = tip_iter.peek().copied().copied();
                let from_feecap = feecap_iter.peek().map(|&&(local, fee_cap, received, hash)| {
                    (local, Bid::tip_left(fee_cap, self.base_fee), received, hash)
                });
                let from_extra = extra.executable.first().copied();
                let Some(exec_key) =
                    from_tip.into_iter().chain(from_feecap).chain(from_extra).min()
                else {
                    return ValidityPoolFullReason::InsufficientCapacity;
                };
                let (candidate_local, candidate_tip, _, hash) = exec_key;
                if candidate_local && !inserted_is_local {
                    return ValidityPoolFullReason::InsufficientCapacity;
                }
                if tip_iter.peek().is_some_and(|&&(.., h)| h == hash) {
                    tip_iter.next();
                } else if feecap_iter.peek().is_some_and(|&&(.., h)| h == hash) {
                    feecap_iter.next();
                } else {
                    extra.executable.pop_first();
                }
                if candidate_local == inserted_is_local {
                    displaced_exec_tip = Some(
                        displaced_exec_tip.map_or(candidate_tip, |prev| prev.max(candidate_tip)),
                    );
                }
                hash
            };

            let Some(evicted_tx) = self.hashes.get(&next_hash) else {
                continue;
            };
            sim_len -= 1;
            sim_size = sim_size.saturating_sub(evicted_tx.transaction.size());
            if !self.limits.capacity.is_exceeded(sim_len, sim_size) {
                break;
            }
            evicted_hashes.insert(next_hash);
            let evicted_sender = evicted_tx.sender();
            let evicted_lane_id =
                self.lane_key(&evicted_tx.transaction).map(|nonce_key| (evicted_sender, nonce_key));
            if let Some(evicted_lane_id) = evicted_lane_id
                && let Some(lane) = self.lanes.get(&evicted_lane_id)
            {
                let remaining = lane_remaining
                    .entry(evicted_lane_id)
                    .or_insert_with(|| lane.transactions.len());
                *remaining = remaining.saturating_sub(1);
            }
            let mut sender_just_flipped = false;
            if self.usage.applied_backing.get(&evicted_sender) == Some(&false)
                && !flipped_backed_senders.contains(&evicted_sender)
            {
                let cost_entry = sim_sender_costs.entry(evicted_sender).or_insert_with(|| {
                    self.usage.sender_costs.get(&evicted_sender).copied().unwrap_or_default()
                });
                *cost_entry -= U512::from(*evicted_tx.transaction.cost());
                if self
                    .usage
                    .sender_balances
                    .get(&evicted_sender)
                    .and_then(|(balance, _)| *balance)
                    .is_some_and(|balance| *cost_entry <= U512::from(balance))
                {
                    flipped_backed_senders.insert(evicted_sender);
                    sender_just_flipped = true;
                    let mut touched_lanes: HashSet<LaneId> = HashSet::default();
                    for &hash in self.usage.sender_hashes.get(&evicted_sender).into_iter().flatten()
                    {
                        if evicted_hashes.contains(&hash) {
                            continue;
                        }
                        let Some(tx) = self.hashes.get(&hash) else { continue };
                        if tx.transaction.base_tx_replay_id().is_some() {
                            superseded_hashes.insert(hash);
                            let key = self.eviction_key(
                                tx,
                                Bid::with_tip_backing(&tx.transaction, true),
                                true,
                                Reverse(tx.timestamp),
                            );
                            extra.push(&key, self.base_fee);
                        } else if let Some(nonce_key) = self.lane_key(&tx.transaction) {
                            let id = (evicted_sender, nonce_key);
                            if Some(id) != lane_id {
                                touched_lanes.insert(id);
                            }
                        }
                    }
                    for id in touched_lanes {
                        let Some(lane) = self.lanes.get(&id) else { continue };
                        let remaining =
                            lane_remaining.get(&id).copied().unwrap_or(lane.transactions.len());
                        if remaining > 0
                            && let Some(tail) = lane.transactions.values().nth(remaining - 1)
                            && let Some(prefix_bid) = lane
                                .transactions
                                .values()
                                .take(remaining)
                                .map(|tx| Bid::with_tip_backing(&tx.transaction, true))
                                .chain(lane.run_bid)
                                .reduce(Bid::min)
                            && let Some(received) = Self::bottleneck_since(lane, remaining, |tx| {
                                Bid::with_tip_backing(&tx.transaction, true)
                            })
                        {
                            if let Some(orig) = self.lane_candidates.get(&id) {
                                superseded_hashes.insert(orig.hash);
                            }
                            let gapless = remaining <= lane.consecutive_pending_len();
                            let key = self.eviction_key(tail, prefix_bid, gapless, received);
                            extra.push(&key, self.base_fee);
                        }
                    }
                }
            }
            if !sender_just_flipped
                && let Some(evicted_lane_id) = evicted_lane_id
                && let Some(lane) = self.lanes.get(&evicted_lane_id)
            {
                let remaining = lane_remaining
                    .get(&evicted_lane_id)
                    .copied()
                    .unwrap_or(lane.transactions.len());
                let sender_backed = flipped_backed_senders.contains(&evicted_sender);
                if remaining > 0
                    && let Some(prev_tx) = lane.transactions.values().nth(remaining - 1)
                    && let Some(prefix_bid) = lane
                        .transactions
                        .values()
                        .take(remaining)
                        .map(|tx| {
                            Bid::with_tip_backing(
                                &tx.transaction,
                                tx.transaction.coinbase_tip_backed() || sender_backed,
                            )
                        })
                        .chain(lane.run_bid)
                        .reduce(Bid::min)
                    && let Some(received) = Self::bottleneck_since(lane, remaining, |tx| {
                        Bid::with_tip_backing(
                            &tx.transaction,
                            tx.transaction.coinbase_tip_backed() || sender_backed,
                        )
                    })
                {
                    let prefix_gapless = remaining <= lane.consecutive_pending_len();
                    let prev_key = self.eviction_key(prev_tx, prefix_bid, prefix_gapless, received);
                    extra.push(&prev_key, self.base_fee);
                }
            }
        }

        let incoming_predicates = discarded.transaction.validity_conditions().len();
        let required_priority_fee = match displaced_exec_tip {
            Some(displaced) => {
                let Some(min_wei) = Bid::minimum_priority_fee(displaced, incoming_predicates)
                else {
                    return ValidityPoolFullReason::InsufficientCapacity;
                };
                min_wei
            }
            None => 0,
        };

        let discarded_sender = discarded.sender();
        let discarded_would_be_backed = if self.usage.per_sender.contains_key(&discarded_sender) {
            let rem_cost = sim_sender_costs.get(&discarded_sender).copied().unwrap_or_else(|| {
                self.usage.sender_costs.get(&discarded_sender).copied().unwrap_or_default()
            });
            self.usage
                .sender_balances
                .get(&discarded_sender)
                .and_then(|(balance, _)| *balance)
                .is_some_and(|balance| {
                    rem_cost + U512::from(*discarded.transaction.cost()) <= U512::from(balance)
                })
        } else {
            discarded.transaction.coinbase_tip_backed()
        };

        let predecessor_bid = lane_id.and_then(|id| {
            let lane_bid = self.lanes.get(&id).and_then(|lane| {
                lane.transactions
                    .values()
                    .map(|tx| Bid::with_tip_backing(&tx.transaction, discarded_would_be_backed))
                    .chain(lane.run_bid)
                    .reduce(Bid::min)
            });
            lane_bid.or(cursor.run_bid)
        });
        if let Some(pred) = predecessor_bid {
            let pred_effective = pred.tip.min(Bid::tip_left(pred.tip_fee_cap, self.base_fee));
            if let Some(displaced) = displaced_exec_tip
                && pred_effective <= displaced
            {
                let ancestor_wei =
                    u128::try_from(pred_effective.tip / U256::from(pred_effective.gas.max(1)))
                        .unwrap_or(u128::MAX);
                return ValidityPoolFullReason::AncestorUnderpriced {
                    ancestor_priority_fee_per_gas: ancestor_wei,
                    required_priority_fee_per_gas: required_priority_fee,
                };
            }
        }

        let tx = &discarded.transaction;
        let fee_cap = tx.max_fee_per_gas();
        let base_fee_u128 = u128::from(self.base_fee);
        let Some(min_max_fee_per_gas) = base_fee_u128.checked_add(required_priority_fee) else {
            return ValidityPoolFullReason::InsufficientCapacity;
        };

        if fee_cap < base_fee_u128 && required_priority_fee == 0 {
            return ValidityPoolFullReason::FeeCapTooLow {
                min_max_fee_per_gas,
                base_fee_per_gas: self.base_fee,
                required_priority_fee_per_gas: 0,
            };
        }

        if let Some(tip) = tx.coinbase_tip().filter(|_| discarded_would_be_backed) {
            let coinbase_priority =
                UnifiedTipPriority::new(tip, tx.gas_limit(), incoming_predicates);
            if fee_cap < base_fee_u128
                && displaced_exec_tip.is_none_or(|displaced| coinbase_priority > displaced)
            {
                return ValidityPoolFullReason::FeeCapTooLow {
                    min_max_fee_per_gas: base_fee_u128,
                    base_fee_per_gas: self.base_fee,
                    required_priority_fee_per_gas: 0,
                };
            }
            let Some(displaced) = displaced_exec_tip else {
                return ValidityPoolFullReason::InsufficientCapacity;
            };
            let gas_limit = tx.gas_limit();
            let Some(min_coinbase_tip) =
                Bid::minimum_coinbase_tip(displaced, gas_limit, incoming_predicates)
            else {
                return ValidityPoolFullReason::InsufficientCapacity;
            };
            return ValidityPoolFullReason::CoinbaseTipTooLow {
                min_coinbase_tip,
                gas_limit,
                min_max_fee_per_gas: base_fee_u128,
                required_priority_fee_per_gas: required_priority_fee,
            };
        }

        if tx
            .max_priority_fee_per_gas()
            .is_none_or(|priority_fee| priority_fee >= required_priority_fee)
            && fee_cap < min_max_fee_per_gas
        {
            return ValidityPoolFullReason::FeeCapTooLow {
                min_max_fee_per_gas,
                base_fee_per_gas: self.base_fee,
                required_priority_fee_per_gas: required_priority_fee,
            };
        }

        ValidityPoolFullReason::PriorityFeeTooLow {
            min_priority_fee_per_gas: required_priority_fee,
        }
    }

    fn eviction_candidate(&mut self) -> Option<TxHash> {
        self.sync_eviction_order();
        self.eviction_order.first(self.base_fee)
    }

    /// The seniority a lane's eviction candidate dates from. The builder
    /// reaches the tail only after every member in front of it, and a member
    /// holding the minimum of the component that ranks the lane's bottleneck
    /// bid — what its members plus the run in front of them pay — must first
    /// win the builder's arrival-time tie at that bid. So each component
    /// dates from the latest arrival among the members that hold its
    /// minimum, and the candidate from the latest of the three: a lane whose
    /// cheap head arrived last dates from the head, not from its older tail,
    /// even when the head matches the tail on one component alone. A
    /// component held strictly cheaper by the external run in front of the
    /// lane predates every member, so it does not date the candidate; when
    /// the run holds every component cheaper, the builder reaches the lane
    /// through its head, which dates it. The candidate dates no earlier than
    /// its own tail, whatever its members or the run predate.
    ///
    /// The dating is taken over the whole bid, not just the component that
    /// binds the candidate's eviction group, because that component changes
    /// with the base fee. Dating from the latest of the three minima can only
    /// make a candidate younger than its binding component alone, and every
    /// member of a lane is the same sender, so the added youth is
    /// self-inflicted: it can never outrank another sender's earlier
    /// equal-bid transaction.
    ///
    /// `member_bid` supplies each member's bid; the caller passes the same
    /// bid constructor it ranks by, so the candidate is dated at exactly the
    /// bids it ranks at. Callers that take the run's cheaper components into
    /// account fold them in on their side.
    fn bottleneck_since(
        lane: &NonceLane<T>,
        remaining: usize,
        member_bid: impl Fn(&ValidPoolTransaction<T>) -> Bid,
    ) -> Option<Reverse<Instant>> {
        let members = lane.transactions.values().take(remaining);
        let head = members.clone().next()?;
        let head_bid = member_bid(head);
        // When each component of the minimum was last bid: the latest receive
        // time among the members that hold it.
        let mut min = head_bid;
        let mut setters = [Some(head.timestamp); 3];
        // The candidate arrives no earlier than its own tail, whatever the
        // lane's bottleneck predates: dating an old head's arrival would rank
        // a late tail senior to a standalone transaction of equal bid that
        // arrived between them.
        let mut tail = head.timestamp;
        for member in members {
            tail = member.timestamp;
            let bid = member_bid(member);
            if bid.fee_cap < min.fee_cap {
                min.fee_cap = bid.fee_cap;
                setters[0] = Some(member.timestamp);
            } else if bid.fee_cap == min.fee_cap {
                setters[0] = setters[0].map(|at| at.max(member.timestamp));
            }
            if bid.tip < min.tip {
                min.tip = bid.tip;
                setters[1] = Some(member.timestamp);
            } else if bid.tip == min.tip {
                setters[1] = setters[1].map(|at| at.max(member.timestamp));
            }
            if bid.tip_fee_cap < min.tip_fee_cap {
                min.tip_fee_cap = bid.tip_fee_cap;
                setters[2] = Some(member.timestamp);
            } else if bid.tip_fee_cap == min.tip_fee_cap {
                setters[2] = setters[2].map(|at| at.max(member.timestamp));
            }
        }
        // The run in front of the lane holds a component cheaper than every
        // member: that component predates the lane, so it does not date the
        // candidate.
        if let Some(run) = lane.run_bid {
            if run.fee_cap < min.fee_cap {
                setters[0] = None;
            }
            if run.tip < min.tip {
                setters[1] = None;
            }
            if run.tip_fee_cap < min.tip_fee_cap {
                setters[2] = None;
            }
        }
        let since = setters.into_iter().flatten().max().unwrap_or(head.timestamp);
        Some(Reverse(since.max(tail)))
    }

    /// Ranks `transaction` by `bid`, what it pays once included; `gapless`
    /// when no nonce gap sits in front of it. `received`, its seniority, need
    /// not be the tail's own: a lane's candidate is first reached at the
    /// bottleneck bid, so the lane dates from when that bid arrived, not from
    /// when its tail did.
    fn eviction_key(
        &self,
        transaction: &ValidPoolTransaction<T>,
        bid: Bid,
        gapless: bool,
        received: Reverse<Instant>,
    ) -> EvictionKey {
        EvictionKey {
            gapless,
            local: self
                .limits
                .local_transactions
                .is_local(transaction.origin, &transaction.sender()),
            bid,
            received,
            hash: *transaction.hash(),
        }
    }

    fn insert_candidate(&mut self, key: &EvictionKey, candidate: CandidateRef) {
        self.eviction_order.insert(key, key.group(self.eviction_base_fee));
        for threshold in key.thresholds() {
            self.candidate_thresholds.insert((threshold, candidate));
        }
    }

    fn remove_candidate(&mut self, key: &EvictionKey, candidate: CandidateRef) {
        self.eviction_order.remove(key, key.group(self.eviction_base_fee));
        for threshold in key.thresholds() {
            self.candidate_thresholds.remove(&(threshold, candidate));
        }
    }

    /// Sets the pending block's base fee, re-placing the ready runs it moves between the ready
    /// index's tiers. The eviction order follows before the next eviction, so a fee update scans
    /// no eviction candidate.
    pub(crate) fn set_base_fee(&mut self, base_fee: u64) {
        if let Some(index) = self.ready_index.as_mut() {
            index.set_base_fee(base_fee);
        }
        self.base_fee = base_fee;
    }

    /// Re-ranks the eviction candidates whose [`EvictionGroup`] differs between the base fee the
    /// order ranks at and the pending one: those with a threshold between the two, found from the
    /// threshold index without scanning the others.
    fn sync_eviction_order(&mut self) {
        let (previous, base_fee) = (self.eviction_base_fee, self.base_fee);
        if previous == base_fee {
            return;
        }
        self.eviction_base_fee = base_fee;
        let (low, high) = (previous.min(base_fee), previous.max(base_fee));
        let lowest = CandidateRef::Lane((Address::ZERO, U256::ZERO));
        let highest = CandidateRef::NonceFree(B256::repeat_byte(0xff));
        let crossing: BTreeSet<CandidateRef> = self
            .candidate_thresholds
            .range((low, lowest)..=(high, highest))
            .map(|(_, candidate)| *candidate)
            .collect();
        for candidate in crossing {
            let key = match candidate {
                CandidateRef::Lane(lane_id) => self.lane_candidates.get(&lane_id),
                CandidateRef::NonceFree(replay_id) => self.nonce_free_candidates.get(&replay_id),
            };
            let Some(key) = key else { continue };
            #[cfg(test)]
            self.base_fee_candidate_visits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (from, to) = (key.group(previous), key.group(base_fee));
            if from != to {
                self.eviction_order.remove(key, from);
                self.eviction_order.insert(key, to);
            }
        }
        #[cfg(test)]
        for key in self.lane_candidates.values().chain(self.nonce_free_candidates.values()) {
            assert!(
                self.eviction_order.contains(key, key.group(base_fee)),
                "a group change between {previous} and {base_fee} was missed"
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn base_fee_candidate_visits(&self) -> usize {
        self.base_fee_candidate_visits.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn reset_base_fee_candidate_visits(&self) {
        self.base_fee_candidate_visits.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Re-ranks the nonce-free transaction stored under `replay_id` after it
    /// was inserted, replaced or removed, or its tip backing changed.
    fn refresh_nonce_free_candidate(&mut self, replay_id: B256) {
        self.sync_ready_nonce_free(replay_id);
        if let Some(previous) = self.nonce_free_candidates.remove(&replay_id) {
            self.remove_candidate(&previous, CandidateRef::NonceFree(replay_id));
        }
        if let Some(transaction) = self.nonce_free.get(&replay_id) {
            let key = self.eviction_key(
                transaction,
                Bid::of(&transaction.transaction),
                true,
                Reverse(transaction.timestamp),
            );
            self.insert_candidate(&key, CandidateRef::NonceFree(replay_id));
            self.nonce_free_candidates.insert(replay_id, key);
        }
    }

    /// Re-ranks `lane_id`'s tail after the lane changed. Must follow every lane
    /// mutation: the tail, and whether it is executable, depend on the whole lane.
    /// Brings every per-lane index in line with `lane_id` after it changed:
    /// its eviction candidate, its ahead-of-state anchor, its shared flag, its
    /// dormant root, which a lane whose root changed loses, and whether it is
    /// ready.
    fn refresh_lane_indexes(&mut self, lane_id: LaneId) {
        if let Some(previous) = self.lane_candidates.remove(&lane_id) {
            self.remove_candidate(&previous, CandidateRef::Lane(lane_id));
        }
        let totals = self.lanes.get(&lane_id).map(LaneTotals::of).unwrap_or_default();
        let previous = if totals == LaneTotals::default() {
            self.lane_totals.remove(&lane_id)
        } else {
            self.lane_totals.insert(lane_id, totals)
        };
        self.lanes_total.subtract(previous.unwrap_or_default());
        self.lanes_total.add(totals);
        let dormant_root = self.dormancy.lane_root(&lane_id);
        let Some(lane) = self.lanes.get(&lane_id) else {
            self.ahead_of_state.remove(&lane_id);
            self.protocol_ahead_of_state.swap_remove(&lane_id);
            self.fee_drop_recheck_lanes.swap_remove(&lane_id);
            self.shared_lanes.remove(&lane_id);
            self.ready_lanes.swap_remove(&lane_id);
            if let Some(root) = dormant_root {
                self.dormancy.remove(root);
            }
            self.sync_lane_classification(lane_id);
            self.sync_ready_lane(lane_id);
            return;
        };
        let dormant = dormant_root
            .filter(|root| lane.anchored_root().is_some_and(|anchored| anchored.hash() == root));
        if let Some(root) = dormant_root.filter(|_| dormant.is_none()) {
            self.dormancy.remove(root);
        }
        if lane.pending_len > 0 && dormant.is_none() {
            self.ready_lanes.insert(lane_id);
        } else {
            self.ready_lanes.swap_remove(&lane_id);
        }
        if lane.next_nonce > lane.state_nonce {
            self.ahead_of_state.insert(lane_id, lane.state_nonce);
            if self.protocol_nonce_lanes && lane_id.1.is_zero() {
                self.protocol_ahead_of_state.insert(lane_id);
            } else {
                self.protocol_ahead_of_state.swap_remove(&lane_id);
            }
        } else {
            self.ahead_of_state.remove(&lane_id);
            self.protocol_ahead_of_state.swap_remove(&lane_id);
        }
        let fee_drop_recheck = self.protocol_nonce_lanes
            && lane_id.1.is_zero()
            && lane.fee_drop_recheck_eligible
            && lane.pending_len == 0
            && lane.next_nonce == lane.state_nonce;
        if fee_drop_recheck {
            self.fee_drop_recheck_lanes.insert(lane_id);
        } else {
            self.fee_drop_recheck_lanes.swap_remove(&lane_id);
        }
        if let Some((_, tail)) = lane.transactions.last_key_value()
            && let Some(bid) = lane.bid()
        {
            // Backing is per sender, so every member of the lane shares the
            // backing of its first member.
            let backed = lane
                .transactions
                .values()
                .next()
                .is_some_and(|member| member.transaction.coinbase_tip_backed());
            let received = Self::bottleneck_since(lane, usize::MAX, |tx| {
                Bid::with_tip_backing(&tx.transaction, backed)
            });
            if let Some(received) = received {
                let key = self.eviction_key(tail, bid, lane.is_fully_pending(), received);
                self.insert_candidate(&key, CandidateRef::Lane(lane_id));
                self.lane_candidates.insert(lane_id, key);
            }
        }
        self.sync_lane_classification(lane_id);
        self.sync_ready_lane(lane_id);
    }

    /// Mirrors `lane_id`'s pending run into the ready index while the lane is ready.
    fn sync_ready_lane(&mut self, lane_id: LaneId) {
        let Some(index) = self.ready_index.as_mut() else { return };
        let id = ReadyId::Lane(lane_id);
        let run = self
            .ready_lanes
            .contains(&lane_id)
            .then(|| self.lanes.get(&lane_id))
            .flatten()
            .and_then(|lane| {
                let mut members = lane.consecutive_pending_transactions();
                let head = Arc::clone(members.next()?);
                Some(ReadyRun { id, head, tail: members.cloned().collect() })
            });
        match run {
            Some(run) => index.set(run),
            None => index.remove(&id),
        }
    }

    /// Mirrors the nonce-free transaction under `replay_id` into the ready index while it is
    /// ready.
    fn sync_ready_nonce_free(&mut self, replay_id: B256) {
        let Some(index) = self.ready_index.as_mut() else { return };
        let id = ReadyId::NonceFree(replay_id);
        let head = self
            .ready_nonce_free
            .contains(&replay_id)
            .then(|| self.nonce_free.get(&replay_id))
            .flatten();
        match head {
            Some(head) => index.set(ReadyRun { id, head: Arc::clone(head), tail: Vec::new() }),
            None => index.remove(&id),
        }
    }

    /// Brings `lane_id`'s readiness in line after only its dormancy changed: whether it is ready,
    /// what classification tracks, and its ready index entry. Its members, and so its eviction
    /// candidate, totals and anchors, are unchanged, so those are left alone.
    fn refresh_lane_readiness(&mut self, lane_id: LaneId) {
        let Some(lane) = self.lanes.get(&lane_id) else {
            return self.refresh_lane_indexes(lane_id);
        };
        let dormant_root = self.dormancy.lane_root(&lane_id);
        let dormant = dormant_root
            .filter(|root| lane.anchored_root().is_some_and(|anchored| anchored.hash() == root));
        let ready = lane.pending_len > 0 && dormant.is_none();
        if let Some(root) = dormant_root.filter(|_| dormant.is_none()) {
            self.dormancy.remove(root);
        }
        if ready {
            self.ready_lanes.insert(lane_id);
        } else {
            self.ready_lanes.swap_remove(&lane_id);
        }
        self.sync_lane_classification(lane_id);
        self.sync_ready_lane(lane_id);
    }

    /// Tracks the root `lane_id` offers to snapshots for classification: a ready lane's root
    /// anchored at canonical state. A new root is queued for the classifier; one that stopped
    /// being the ready root is forgotten.
    fn sync_lane_classification(&mut self, lane_id: LaneId) {
        if self.classification.is_none() {
            return;
        }
        let root = self
            .ready_lanes
            .contains(&lane_id)
            .then(|| self.lanes.get(&lane_id).and_then(NonceLane::anchored_root).cloned())
            .flatten();
        let current = self.classified_lanes.get(&lane_id);
        if current.map(Arc::as_ptr) == root.as_ref().map(Arc::as_ptr) {
            return;
        }
        if let Some(previous) = self.classified_lanes.remove(&lane_id) {
            self.forget_classification(&previous);
        }
        if let Some(root) = root {
            self.track_classification(&root);
            self.classified_lanes.insert(lane_id, root);
        }
    }

    /// Tracks the nonce-free transaction under `replay_id` for classification while it is ready.
    fn sync_nonce_free_classification(&mut self, replay_id: B256) {
        if self.classification.is_none() {
            return;
        }
        let ready = self
            .ready_nonce_free
            .contains(&replay_id)
            .then(|| self.nonce_free.get(&replay_id).cloned())
            .flatten();
        let current = self.classified_nonce_free.get(&replay_id);
        if current.map(Arc::as_ptr) == ready.as_ref().map(Arc::as_ptr) {
            return;
        }
        if let Some(previous) = self.classified_nonce_free.remove(&replay_id) {
            self.forget_classification(&previous);
        }
        if let Some(ready) = ready {
            self.track_classification(&ready);
            self.classified_nonce_free.insert(replay_id, ready);
        }
    }

    fn track_classification(&mut self, transaction: &Arc<ValidPoolTransaction<T>>) {
        if let Some(classification) = self.classification.as_mut() {
            classification.enqueue(*transaction.hash());
        }
    }

    fn forget_classification(&mut self, transaction: &Arc<ValidPoolTransaction<T>>) {
        let was_eligible = self.classification.as_mut().is_some_and(|classification| {
            classification
                .forget(*transaction.hash(), transaction.transaction.validity_conditions())
        });
        let marked = transaction
            .transaction
            .validity_classification()
            .is_some_and(|marker| marker.eligible_since() != 0);
        if let Some(marker) = transaction.transaction.validity_classification() {
            marker.set_eligible_since(0);
        }
        // A build may have cleared the marker already, which leaves the run where it was.
        if was_eligible || marked {
            self.sync_ready_of(transaction);
        }
    }

    /// Re-places `transaction`'s run in the ready index after its classification changed.
    fn sync_ready_of(&mut self, transaction: &Arc<ValidPoolTransaction<T>>) {
        match transaction.transaction.base_tx_replay_id() {
            Some(replay_id) => self.sync_ready_nonce_free(replay_id),
            None => {
                if let Some(nonce_key) = self.lane_key(&transaction.transaction) {
                    self.sync_ready_lane((transaction.sender(), nonce_key));
                }
            }
        }
    }

    /// The tracked ready root with `hash`, if classification tracks one.
    fn classified(&self, hash: &TxHash) -> Option<&Arc<ValidPoolTransaction<T>>> {
        let transaction = self.hashes.get(hash)?;
        let tracked = match transaction.transaction.base_tx_replay_id() {
            Some(replay_id) => self.classified_nonce_free.get(&replay_id),
            None => {
                let lane_id = (transaction.sender(), self.lane_key(&transaction.transaction)?);
                self.classified_lanes.get(&lane_id)
            }
        }?;
        Arc::ptr_eq(tracked, transaction).then_some(tracked)
    }

    /// Demotes eligible `hashes` back to unknown after a tip move may have changed them.
    fn demote(&mut self, hashes: Vec<TxHash>) {
        // Only the cheap part happens here, so a tip move that affects hundreds of thousands
        // stays short: each is dropped from the eligible set and its marker cleared, which every
        // later build and snapshot sees. Its watcher entries, ready index placement and queueing
        // are settled by the classifier in bounded batches.
        let Some(classification) = self.classification.as_mut() else { return };
        for hash in hashes {
            if classification.demote(hash)
                && let Some(marker) =
                    self.hashes.get(&hash).and_then(|tx| tx.transaction.validity_classification())
            {
                marker.set_eligible_since(0);
            }
        }
    }

    /// Settles up to `max` demotions: removes their watcher entries, moves them to the ready
    /// index's unclassified maps and queues them for the classifier. Returns how many it took.
    pub(crate) fn settle_demotions(&mut self, max: usize) -> usize {
        let Some(classification) = self.classification.as_mut() else { return 0 };
        let batch = classification.unsettled(max);
        let count = batch.len();
        for (hash, flip) in batch {
            let Some(transaction) = self.classified(&hash).cloned() else { continue };
            let conditions = transaction.transaction.validity_conditions();
            let queued = self
                .classification
                .as_mut()
                .is_some_and(|classification| classification.settle(hash, conditions, flip));
            if queued {
                self.sync_ready_of(&transaction);
            }
        }
        count
    }

    /// Records a tip move that changed `writes` for classification, moving the next build's
    /// height from `old_height` to `new_height`.
    fn classify_tip_move(&mut self, writes: &[AccountWrite], old_height: u64, new_height: u64) {
        let Some(classification) = self.classification.as_mut() else { return };
        let demoted = classification.on_tip_move(writes, old_height, new_height);
        self.demote(demoted);
    }

    /// Up to `max` transactions waiting for the classifier, or `None` when there are none, no tip
    /// is known, or a build owns the index.
    pub(crate) fn classification_batch(&self, max: usize) -> Option<ClassificationBatch<T>> {
        let classification = self.classification.as_ref()?;
        let tip = self.dormancy.tip?;
        if self.is_building() || classification.unknown_len() == 0 {
            return None;
        }
        let transactions = classification
            .batch(max)
            .iter()
            .filter_map(|hash| self.hashes.get(hash).cloned())
            .collect();
        Some(ClassificationBatch { tip, generation: classification.generation(), transactions })
    }

    /// Applies classifier `results` computed on generation `generation`. A result that may no
    /// longer hold on the tip leaves its transaction queued; dormant results wait while a build
    /// owns the index, since that build's writes are not yet part of the tip.
    pub(crate) fn merge_classification(
        &mut self,
        generation: u64,
        results: Vec<ClassificationResult<T>>,
    ) {
        let Some(tip) = self.dormancy.tip else { return };
        let height = tip.number.saturating_add(1);
        let building = self.is_building();
        for (transaction, evaluation) in results {
            let hash = *transaction.hash();
            if !self.classified(&hash).is_some_and(|tracked| Arc::ptr_eq(tracked, &transaction)) {
                continue;
            }
            let conditions = transaction.transaction.validity_conditions();
            let Some(classification) = self.classification.as_mut() else { return };
            if classification.is_stale(generation, Classification::keys(conditions)) {
                continue;
            }
            // A height change since the batch is fine for state reads; the bounds are rechecked
            // at the current height.
            let block_unsatisfied = conditions.block().first_unsatisfied(U256::from(height));
            // While a build owns the index its commits are not part of the tip, and they clear
            // only transactions that were eligible when they ran: a result is held back until the
            // build ends, so it never marks eligible a transaction such a commit failed.
            match evaluation {
                Some(ValidityPredicateEvaluation::Matched)
                    if block_unsatisfied.is_none() && !building =>
                {
                    classification.mark_eligible(hash, conditions, height);
                    if let Some(marker) = transaction.transaction.validity_classification() {
                        marker.set_eligible_since(classification.generation());
                    }
                    self.sync_ready_of(&transaction);
                }
                Some(ValidityPredicateEvaluation::Unsatisfied {
                    predicate,
                    expired: false,
                    ..
                // A block-number failure stands only if the bound still fails at the current
                // height; one the tip's height moved past is classified again, since the
                // predicates after it were not evaluated.
                }) if !building
                    && block_unsatisfied.is_some()
                        == matches!(predicate, ValidityPredicate::BlockNumber { .. }) =>
                {
                    let predicate = match block_unsatisfied {
                        Some((op, value)) => ValidityPredicate::BlockNumber { op, value },
                        None => predicate,
                    };
                    let Some(slot) = self.dormant_slot(hash, &predicate) else { continue };
                    self.dormancy.park(hash, slot, predicate, height);
                    match slot {
                        DormantSlot::Lane(lane_id) => self.refresh_lane_readiness(lane_id),
                        DormantSlot::NonceFree(replay_id) => {
                            self.ready_nonce_free.swap_remove(&replay_id);
                            self.sync_nonce_free_classification(replay_id);
                            self.sync_ready_nonce_free(replay_id);
                        }
                    }
                }
                Some(ValidityPredicateEvaluation::Unsatisfied { expired: true, .. }) | None => {
                    // Expired or unreadable: left ready for the builder, which skips it, and not
                    // classified again until it changes.
                    classification.forget(hash, conditions);
                }
                // Changed since the batch or waiting for the build: classified again.
                Some(_) => {}
            }
        }
        ValidityPoolMetrics::dormant_transactions().set(self.dormancy.len() as f64);
    }

    /// Adopts `tip` as the dormancy tip when there is none, no build owns the index and nothing
    /// is dormant, so the classifier can work on a fresh pool before its first build.
    pub(crate) fn adopt_dormancy_tip(&mut self, tip: BlockNumHash) {
        if self.dormancy.tip.is_some() || self.dormancy.owner.is_some() || !self.dormancy.is_empty()
        {
            return;
        }
        self.dormancy.tip = Some(tip);
        self.dormancy.height = tip.number;
        if let Some(classification) = self.classification.as_mut() {
            let demoted = classification.discard();
            self.demote(demoted);
        }
    }

    /// The classification of the pool, when enabled.
    pub(crate) const fn classification(&self) -> Option<&Classification> {
        self.classification.as_ref()
    }

    /// Returns true if the sidecar already contains the hash.
    pub(crate) fn contains(&self, hash: &TxHash) -> bool {
        self.hashes.contains_key(hash)
    }

    /// Returns the number of pending and queued transactions.
    pub(crate) fn pending_and_queued_txn_count(&self) -> (usize, usize) {
        #[cfg(test)]
        let _ = self.pool_size();
        (self.lanes_total.pending + self.nonce_free.len(), self.lanes_total.queued)
    }

    /// Counts and byte sizes of the pending and queued sets, in one pass over
    /// the transactions and without cloning anything.
    pub(crate) fn pool_size(&self) -> PoolSize {
        let mut size = PoolSize {
            pending: self.lanes_total.pending + self.nonce_free.len(),
            pending_size: self.lanes_total.pending_size + self.nonce_free_size,
            queued: self.lanes_total.queued,
            queued_size: self.lanes_total.queued_size,
            ..PoolSize::default()
        };
        size.total = size.pending + size.queued;
        #[cfg(test)]
        {
            let scanned = self.pool_size_scan();
            assert_eq!(
                (size.pending, size.pending_size, size.queued, size.queued_size),
                (scanned.pending, scanned.pending_size, scanned.queued, scanned.queued_size),
                "constant-time totals drifted from the pool"
            );
        }
        size
    }

    /// [`Self::pool_size`] counted from every transaction, which the constant-time totals must
    /// match.
    #[cfg(test)]
    fn pool_size_scan(&self) -> PoolSize {
        let mut size = PoolSize::default();
        for lane in self.lanes.values() {
            for transaction in lane.transactions.values() {
                if lane.is_pending(transaction.nonce()) {
                    size.pending += 1;
                    size.pending_size += transaction.transaction.size();
                } else {
                    size.queued += 1;
                    size.queued_size += transaction.transaction.size();
                }
            }
        }
        for transaction in self.nonce_free.values() {
            size.pending += 1;
            size.pending_size += transaction.transaction.size();
        }
        size.total = size.pending + size.queued;
        size
    }

    /// Every pending transaction, lane runs first and nonce-free ones last.
    pub(crate) fn pending_transactions_iter(
        &self,
    ) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> {
        self.lanes
            .values()
            .flat_map(NonceLane::consecutive_pending_transactions)
            .chain(self.nonce_free.values())
    }

    /// Every queued transaction.
    pub(crate) fn queued_transactions_iter(
        &self,
    ) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> {
        self.lanes.values().flat_map(NonceLane::queued_transactions)
    }

    /// Every transaction, lane members first and nonce-free ones last.
    pub(crate) fn all_transactions_iter(
        &self,
    ) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> {
        self.lanes.values().flat_map(NonceLane::live_transactions).chain(self.nonce_free.values())
    }

    /// Returns all pending transactions.
    pub(crate) fn pending_transactions(&self) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.pending_transactions_iter().cloned().collect()
    }

    /// Returns all queued transactions.
    pub(crate) fn queued_transactions(&self) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.queued_transactions_iter().cloned().collect()
    }

    /// Returns all transactions in the sidecar.
    pub(crate) fn all_transactions(&self) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.all_transactions_iter().cloned().collect()
    }

    /// Returns all transaction hashes in the sidecar.
    pub(crate) fn all_hashes(&self) -> Vec<TxHash> {
        let mut hashes = Vec::new();
        for lane in self.lanes.values() {
            hashes.extend(lane.live_transactions().map(|transaction| *transaction.hash()));
        }
        hashes.extend(self.nonce_free.values().map(|transaction| *transaction.hash()));
        hashes
    }

    /// Returns the transaction for the given hash.
    pub(crate) fn get(&self, hash: &TxHash) -> Option<Arc<ValidPoolTransaction<T>>> {
        self.hashes.get(hash).cloned()
    }

    /// Returns the hashes of `sender`'s transactions, from the per-sender index
    /// rather than a pool scan.
    pub(crate) fn sender_transaction_hashes(&self, sender: &Address) -> Vec<TxHash> {
        self.usage
            .sender_hashes
            .get(sender)
            .map_or_else(Vec::new, |hashes| hashes.iter().copied().collect())
    }

    /// Returns the hashes of the transactions whose sender's balance in
    /// `balances` no longer covers their `cost()`. Base transactions are
    /// skipped; the mempool guard tracks their payers' balances.
    pub(crate) fn unaffordable_transactions(
        &self,
        balances: impl IntoIterator<Item = (Address, U256)>,
    ) -> Vec<TxHash> {
        balances
            .into_iter()
            .flat_map(|(sender, balance)| {
                self.usage.sender_hashes.get(&sender).into_iter().flatten().filter(move |hash| {
                    self.hashes.get(*hash).is_some_and(|transaction| {
                        transaction.transaction.as_base_tx().is_none()
                            && *transaction.transaction.cost() > balance
                    })
                })
            })
            .copied()
            .collect()
    }

    /// Checks the balance that would be recorded on admission, without changing
    /// the lane or its dormant root. A gap in updates invalidates older reads.
    pub(crate) fn balance_covers(
        &self,
        sender: Address,
        cost: U256,
        balance: U256,
        epoch: u64,
    ) -> bool {
        epoch >= self.usage.balances_forgotten_at
            && self
                .usage
                .validated_balance(sender, balance, epoch)
                .0
                .is_some_and(|available| cost <= available)
    }

    /// Returns the lanes holding `sender`'s transactions, from the per-sender
    /// index rather than a pool scan.
    pub(crate) fn sender_lanes(&self, sender: &Address) -> HashSet<LaneId> {
        self.usage
            .sender_hashes
            .get(sender)
            .into_iter()
            .flatten()
            .filter_map(|hash| self.lane_key(&self.hashes.get(hash)?.transaction))
            .map(|nonce_key| (*sender, nonce_key))
            .collect()
    }

    /// Takes the senders whose coinbase tip backing changed since the last
    /// call, so the owner can re-rank the lanes another store holds behind
    /// their runs. A sender leaves the set with its last transaction.
    pub(crate) fn take_backing_changes(&mut self) -> HashSet<Address> {
        std::mem::take(&mut self.usage.backing_changes)
    }

    /// Returns transactions for the given sender.
    pub(crate) fn transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut transactions = Vec::new();
        for ((lane_sender, _), lane) in &self.lanes {
            if *lane_sender == sender {
                transactions.extend(lane.live_transactions().cloned());
            }
        }
        transactions.extend(
            self.nonce_free.values().filter(|transaction| transaction.sender() == sender).cloned(),
        );
        transactions
    }

    /// Returns pending transactions for the given sender.
    pub(crate) fn pending_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut transactions: Vec<_> = self
            .lanes
            .iter()
            .filter(|((lane_sender, _), _)| *lane_sender == sender)
            .flat_map(|(_, lane)| lane.consecutive_pending_transactions())
            .cloned()
            .collect();
        transactions.extend(
            self.nonce_free.values().filter(|transaction| transaction.sender() == sender).cloned(),
        );
        transactions
    }

    /// Returns queued transactions for the given sender.
    pub(crate) fn queued_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.lanes
            .iter()
            .filter(|((lane_sender, _), _)| *lane_sender == sender)
            .flat_map(|(_, lane)| lane.queued_transactions())
            .cloned()
            .collect()
    }

    /// Returns all senders present in the sidecar.
    pub(crate) fn unique_senders(&self) -> HashSet<Address> {
        self.lanes
            .keys()
            .map(|(sender, _)| *sender)
            .chain(self.nonce_free.values().map(|transaction| transaction.sender()))
            .collect()
    }

    /// Assigns the transaction's sender id and, for a sponsored transaction,
    /// its payer's authority id, each holding a reference until the transaction
    /// leaves the sidecar.
    ///
    /// The payer is the one admission resolved. Ids already on the transaction
    /// are replaced, so a re-inserted transaction never carries ids that were
    /// released.
    fn acquire_ids(&mut self, transaction: &mut ValidPoolTransaction<T>) {
        let sender = transaction.sender();
        let sender_id = self.usage.sender_ids.acquire(sender);
        transaction.transaction_id = TransactionId::new(sender_id, transaction.nonce());
        transaction.authority_ids = transaction
            .transaction
            .limit_class()
            .filter(|class| class.payer != sender)
            .map(|class| vec![self.usage.sender_ids.acquire(class.payer)]);
    }

    /// Inserts a validated transaction, anchoring its lane at `state_nonce`.
    ///
    /// Nonce-free transactions replace only another transaction with the same
    /// replay id. Lane transactions retain their lane-local sequence
    /// replacement semantics. The pool assigns the transaction's sender and
    /// authority ids.
    #[cfg(test)]
    pub(crate) fn insert_validated(
        &mut self,
        transaction: ValidPoolTransaction<T>,
        state_nonce: u64,
    ) -> PoolResult<InsertOutcome<T>> {
        self.insert_validated_at(transaction, LaneCursor::at(state_nonce), |_| Ok(()))
    }

    /// [`Self::insert_validated`] with the lane anchored at `cursor`, whose
    /// `next_nonce` may sit past `state_nonce` when another store holds the
    /// pending run in between. A lane transaction below `cursor.next_nonce`
    /// is rejected as already executed. Run `before_place` after lane checks
    /// so duplicate, capacity and price errors retain precedence.
    pub(crate) fn insert_validated_at(
        &mut self,
        transaction: ValidPoolTransaction<T>,
        cursor: LaneCursor,
        before_place: impl FnOnce(&Self) -> PoolResult<()>,
    ) -> PoolResult<InsertOutcome<T>> {
        let hash = *transaction.hash();
        if self.contains(&hash) {
            return Err(PoolError::new(hash, PoolErrorKind::AlreadyImported));
        }

        if let Some(replay_id) = transaction.transaction.base_tx_replay_id() {
            self.ensure_admissible(&transaction, self.nonce_free.contains_key(&replay_id), false)?;
            let replaced = if let Some(existing) = self.nonce_free.get(&replay_id) {
                if existing.is_replacement_underpriced(&transaction, &self.price_bump_config) {
                    return Err(PoolError::new(hash, PoolErrorKind::ReplacementUnderpriced));
                }
                Some(Arc::clone(existing))
            } else {
                None
            };
            before_place(self)?;
            return Ok(self.place_nonce_free(replay_id, transaction, replaced));
        }

        let sender = transaction.sender();
        let nonce_key = self.lane_key(&transaction.transaction).ok_or_else(|| {
            PoolError::other(hash, "2D nonce pool only accepts channelized Base transactions")
        })?;

        let lane_id = (sender, nonce_key);
        let nonce = transaction.nonce();
        let existing_lane = self.lanes.get(&lane_id).filter(|lane| !lane.transactions.is_empty());
        let is_replacement =
            existing_lane.is_some_and(|lane| lane.transactions.contains_key(&nonce));
        let fills_existing_lane_head = existing_lane.is_some() && nonce == cursor.next_nonce;
        self.ensure_admissible(&transaction, is_replacement, fills_existing_lane_head)?;
        if nonce < cursor.next_nonce {
            return Err(PoolError::new(
                hash,
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Consensus(
                    InvalidTransactionError::NonceNotConsistent {
                        tx: nonce,
                        state: cursor.next_nonce,
                    },
                )),
            ));
        }
        let replaced = self
            .lanes
            .get(&lane_id)
            .and_then(|lane| lane.transactions.get(&nonce))
            .map(|existing| {
                if existing.is_replacement_underpriced(&transaction, &self.price_bump_config) {
                    Err(PoolError::new(hash, PoolErrorKind::ReplacementUnderpriced))
                } else {
                    Ok(Arc::clone(existing))
                }
            })
            .transpose()?;
        before_place(self)?;
        Ok(self.place_in_lane(lane_id, transaction, cursor, replaced))
    }

    /// Undoes the insertion `outcome` reports, which a post-insert check
    /// rejected, and returns the inserted transaction. The transaction it
    /// replaced takes its slot back; lane changes from anchoring the cursor
    /// stand.
    pub(crate) fn roll_back_insert(
        &mut self,
        outcome: &InsertOutcome<T>,
        cursor: LaneCursor,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        let hash = outcome.outcome.hash;
        let Some(replaced) = &outcome.replaced else {
            return self.remove_hash(hash);
        };
        let inserted = self.hashes.get(&hash).cloned();
        let restored = ValidPoolTransaction {
            transaction_id: replaced.transaction_id,
            transaction: replaced.transaction.clone(),
            propagate: replaced.propagate,
            timestamp: replaced.timestamp,
            origin: replaced.origin,
            authority_ids: replaced.authority_ids.clone(),
        };
        let outcome = if let Some(replay_id) = restored.transaction.base_tx_replay_id() {
            self.place_nonce_free(replay_id, restored, inserted)
        } else {
            let lane_id = (restored.sender(), self.lane_key(&restored.transaction)?);
            self.place_in_lane(lane_id, restored, cursor, inserted)
        };
        outcome.replaced
    }

    /// The last millisecond a nonce-free transaction is valid at, if it has one.
    fn last_valid_ms(transaction: &ValidPoolTransaction<T>) -> Option<u64> {
        transaction.transaction.as_base_tx()?.tx().last_valid_ms()
    }

    /// Puts an admitted nonce-free transaction under `replay_id`, in place of
    /// `replaced`, the one holding it.
    ///
    /// The transaction is added to the usage totals before `replaced` leaves
    /// them, so a sender whose only transaction is replaced keeps its known
    /// balance.
    fn place_nonce_free(
        &mut self,
        replay_id: B256,
        mut transaction: ValidPoolTransaction<T>,
        replaced: Option<Arc<ValidPoolTransaction<T>>>,
    ) -> InsertOutcome<T> {
        let hash = *transaction.hash();
        self.acquire_ids(&mut transaction);
        let transaction = Arc::new(transaction);
        self.nonce_free.insert(replay_id, Arc::clone(&transaction));
        self.nonce_free_size += transaction.transaction.size();
        self.ready_nonce_free.insert(replay_id);
        self.usage.add(&transaction);
        if let Some(existing) = &replaced {
            if let Some(last_valid) = Self::last_valid_ms(existing) {
                self.nonce_free_expiry.remove(&(last_valid, replay_id));
            }
            self.nonce_free_size -= existing.transaction.size();
            self.hashes.remove(existing.hash());
            self.usage.remove(existing);
            self.dormancy.remove(*existing.hash());
        }
        if let Some(last_valid) = Self::last_valid_ms(&transaction) {
            self.nonce_free_expiry.insert((last_valid, replay_id));
        }
        self.sync_nonce_free_classification(replay_id);
        self.sync_ready_nonce_free(replay_id);
        let sender = transaction.sender();
        transaction.transaction.set_coinbase_tip_backed(self.usage.tip_backed(&sender));
        self.refresh_nonce_free_candidate(replay_id);
        self.hashes.insert(hash, Arc::clone(&transaction));
        self.refresh_tip_backing(sender);
        InsertOutcome {
            outcome: AddedTransactionOutcome { hash, state: AddedTransactionState::Pending },
            replaced,
            anchor: LaneUpdate::default(),
            promoted: Vec::new(),
        }
    }

    /// Puts an admitted lane transaction in `lane_id`, anchored at `cursor`,
    /// in place of `replaced`, the one holding its nonce.
    ///
    /// The transaction is added to the usage totals before `replaced` leaves
    /// them, so a sender whose only transaction is replaced keeps its known
    /// balance.
    fn place_in_lane(
        &mut self,
        lane_id: LaneId,
        mut transaction: ValidPoolTransaction<T>,
        cursor: LaneCursor,
        replaced: Option<Arc<ValidPoolTransaction<T>>>,
    ) -> InsertOutcome<T> {
        let hash = *transaction.hash();
        let nonce = transaction.nonce();
        self.acquire_ids(&mut transaction);
        let transaction = Arc::new(transaction);

        // Keep the lane anchored to the state view used by validation. This may
        // move backward after a reorg lowers the on-chain channel nonce, allowing
        // now-valid transactions to be accepted instead of treating them as
        // already executed under the pre-reorg lane cursor.
        let anchor = self.set_lane_cursor(lane_id, cursor);
        let lane =
            self.lanes.entry(lane_id).or_insert_with(|| NonceLane::new(cursor, BTreeMap::new()));
        let pending_len_before = lane.pending_len;

        lane.insert(nonce, Arc::clone(&transaction));
        self.hashes.insert(hash, Arc::clone(&transaction));
        self.usage.add(&transaction);

        if let Some(replaced) = &replaced {
            let replaced_hash = *replaced.hash();
            self.hashes.remove(&replaced_hash);
            self.usage.remove(replaced);
        }

        let state = if lane.is_pending(nonce) {
            AddedTransactionState::Pending
        } else {
            AddedTransactionState::Queued(QueuedReason::NonceGap)
        };

        // Members the newcomer closed a gap in front of join the pending run with it.
        let promoted = lane
            .transactions
            .range((lane.offset_start(pending_len_before), lane.run_end()))
            .map(|(_, candidate)| candidate)
            .filter(|candidate| *candidate.hash() != hash)
            .cloned()
            .collect();

        transaction.transaction.set_coinbase_tip_backed(self.usage.tip_backed(&lane_id.0));
        self.refresh_lane_indexes(lane_id);
        self.refresh_tip_backing(lane_id.0);
        InsertOutcome {
            outcome: AddedTransactionOutcome { hash, state },
            replaced,
            anchor,
            promoted,
        }
    }

    /// Moves a lane's canonical anchor forward to `nonce`, leaving it alone
    /// when the anchor is already there or past it. The executable cursor
    /// never moves back below where it stood.
    ///
    /// Canonical maintenance runs independently of validation, so a late update
    /// for an older block can report a nonce an insert has already anchored
    /// past. Only validation anchoring and authoritative account nonces (a
    /// reorg or reth's account resync) move a cursor backward, through
    /// [`Self::set_lane_cursor`].
    pub(crate) fn advance_lane_nonce(&mut self, lane_id: LaneId, nonce: u64) -> LaneUpdate<T> {
        match self.lanes.get(&lane_id) {
            Some(lane) if lane.state_nonce < nonce => self.set_lane_cursor(
                lane_id,
                LaneCursor {
                    state_nonce: nonce,
                    next_nonce: lane.next_nonce.max(nonce),
                    run_bid: lane.run_bid.filter(|_| lane.next_nonce > nonce),
                },
            ),
            _ => LaneUpdate::default(),
        }
    }

    /// Moves a lane's cursor to its canonical `nonce`, as validation or a
    /// canonical state change observed it.
    #[cfg(test)]
    pub(crate) fn set_lane_nonce(&mut self, lane_id: LaneId, nonce: u64) -> LaneUpdate<T> {
        self.set_lane_cursor(lane_id, LaneCursor::at(nonce))
    }

    /// Moves a lane to `cursor`, in either direction.
    ///
    /// Transactions below the new executable cursor can never execute here, so
    /// they are removed. The returned update also lists the transactions that
    /// joined the consecutive pending run and those that left it because the
    /// cursor moved back behind a gap, so listeners can follow the lane's state.
    pub(crate) fn set_lane_cursor(&mut self, lane_id: LaneId, cursor: LaneCursor) -> LaneUpdate<T> {
        let mut update = LaneUpdate::default();
        let Some(lane) = self.lanes.get_mut(&lane_id) else {
            return update;
        };
        if lane.cursor() == cursor {
            return update;
        }
        lane.state_nonce = cursor.state_nonce;
        lane.run_bid = cursor.run_bid;
        if lane.next_nonce == cursor.next_nonce {
            self.refresh_lane_indexes(lane_id);
            return update;
        }
        // A pending run is a contiguous nonce range, so only members between
        // the two runs' starts or between their ends can have changed state;
        // the shared middle stays pending and is never visited. Where the two
        // spans overlap, the runs are disjoint and the overlap lies in the gap
        // between them, so nothing there is reported.
        let (old_next_nonce, old_pending_len) = (lane.next_nonce, lane.pending_len);
        let old_end = lane.run_end();
        let was_pending = |nonce: u64| {
            nonce.checked_sub(old_next_nonce).is_some_and(|offset| offset < old_pending_len)
        };
        let stale = lane.set_next_nonce(cursor.next_nonce);
        for transaction in stale.into_values() {
            self.hashes.remove(transaction.hash());
            self.usage.remove(&transaction);
            update.discarded.push(transaction);
        }
        let new_end = lane.run_end();
        let starts = old_next_nonce.min(lane.next_nonce)..old_next_nonce.max(lane.next_nonce);
        let ends = match (old_end, new_end) {
            (Bound::Excluded(a), Bound::Excluded(b)) => {
                Some((Bound::Included(a.min(b)), Bound::Excluded(a.max(b))))
            }
            (Bound::Excluded(end), Bound::Unbounded) | (Bound::Unbounded, Bound::Excluded(end)) => {
                Some((Bound::Included(end), Bound::Unbounded))
            }
            _ => None,
        };
        let changed = lane
            .transactions
            .range(starts)
            .chain(ends.into_iter().flat_map(|ends| lane.transactions.range(ends)));
        for (nonce, transaction) in changed {
            match (was_pending(*nonce), lane.is_pending(*nonce)) {
                (false, true) => update.promoted.push(Arc::clone(transaction)),
                (true, false) => update.queued.push(Arc::clone(transaction)),
                _ => {}
            }
        }
        if lane.transactions.is_empty() {
            self.lanes.remove(&lane_id);
        }
        self.refresh_lane_indexes(lane_id);
        if !update.discarded.is_empty() {
            self.refresh_tip_backing(lane_id.0);
        }
        update
    }

    /// Returns where `lane_id`'s cursor stands, or `None` when the lane is empty.
    pub(crate) fn lane_cursor(&self, lane_id: &LaneId) -> Option<LaneCursor> {
        self.lanes.get(lane_id).map(NonceLane::cursor)
    }

    /// Returns the nonce right after `lane_id`'s consecutive pending run, or
    /// `None` when the lane has nothing pending.
    pub(crate) fn lane_pending_end(&self, lane_id: &LaneId) -> Option<u64> {
        self.lanes.get(lane_id).and_then(NonceLane::pending_end)
    }

    /// Returns the [`Bid`] of `lane_id`'s run over `nonces`.
    pub(crate) fn lane_run_bid(&self, lane_id: &LaneId, nonces: Range<u64>) -> Option<Bid> {
        Bid::of_run(self.lanes.get(lane_id)?.transactions.range(nonces).map(|(_, tx)| tx))
    }

    /// Returns the live transaction at `nonce` in `lane_id`.
    pub(crate) fn lane_transaction(
        &self,
        lane_id: &LaneId,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        let lane = self.lanes.get(lane_id)?;
        (nonce >= lane.next_nonce).then(|| lane.transactions.get(&nonce).cloned())?
    }

    /// Returns the transaction at `nonce` in `lane_id` if it sits in the lane's
    /// consecutive pending run.
    pub(crate) fn lane_pending_transaction(
        &self,
        lane_id: &LaneId,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        let lane = self.lanes.get(lane_id)?;
        let pending_end = lane.pending_end()?;
        (lane.next_nonce..pending_end)
            .contains(&nonce)
            .then(|| lane.transactions.get(&nonce).cloned())?
    }

    /// Returns the live transaction with the highest nonce in `lane_id`.
    pub(crate) fn lane_highest_transaction(
        &self,
        lane_id: &LaneId,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        self.lanes.get(lane_id)?.live_transactions().last().cloned()
    }

    /// Returns the last transaction of the consecutive run that starts at
    /// `from` in `lane_id`, if `from` itself is live there.
    pub(crate) fn highest_consecutive_from(
        &self,
        lane_id: &LaneId,
        from: u64,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        let lane = self.lanes.get(lane_id)?;
        if from < lane.next_nonce {
            return None;
        }
        let mut expected = from;
        let mut last = None;
        for (nonce, transaction) in lane.transactions.range(from..) {
            if *nonce != expected {
                break;
            }
            last = Some(Arc::clone(transaction));
            expected = expected.checked_add(1)?;
        }
        last
    }

    /// Returns the nonce-free transaction stored under `replay_id`.
    pub(crate) fn nonce_free_transaction(
        &self,
        replay_id: &B256,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        self.nonce_free.get(replay_id).cloned()
    }

    /// Lanes whose executable cursor sits past their canonical anchor, i.e.
    /// those relying on another store's pending run, with that anchor.
    pub(crate) const fn lanes_ahead_of_state(&self) -> &HashMap<LaneId, u64> {
        &self.ahead_of_state
    }

    /// Protocol-nonce lanes ahead of state. Their cursor follows the protocol
    /// store's pending run, which a pending base-fee change can move.
    pub(crate) fn protocol_lanes_ahead_of_state(&self) -> impl Iterator<Item = LaneId> + '_ {
        self.protocol_ahead_of_state.iter().copied()
    }

    /// Protocol-nonce lanes whose queued members wait behind a cursor at the
    /// canonical anchor with no pending run and whose owner flagged a
    /// fee-blocked standard transaction at that anchor. A fee drop rechecks
    /// these lanes instead of scanning queued transactions.
    pub(crate) fn lanes_awaiting_base_fee_recheck(&self) -> impl Iterator<Item = LaneId> + '_ {
        self.fee_drop_recheck_lanes.iter().copied()
    }

    /// Returns the lane's anchor nonce and current fee-drop flag when the lane
    /// is queued-only: no pending transactions and its executable cursor at
    /// the anchor. Lanes with a pending run or an ahead cursor cannot enter
    /// the fee-drop index until their cursor moves back and sync refreshes it.
    pub(crate) fn fee_drop_recheck_candidate(&self, lane_id: &LaneId) -> Option<(u64, bool)> {
        let lane = self.lanes.get(lane_id)?;
        (lane.pending_len == 0 && lane.next_nonce == lane.state_nonce)
            .then_some((lane.state_nonce, lane.fee_drop_recheck_eligible))
    }

    /// Flags whether a fee-blocked standard transaction sits at `lane_id`'s
    /// anchor. Only a lane that is also queued-only enters the fee-drop index.
    pub(crate) fn set_fee_drop_recheck_eligible(&mut self, lane_id: &LaneId, eligible: bool) {
        let recheck = {
            let Some(lane) = self.lanes.get_mut(lane_id) else { return };
            if lane.fee_drop_recheck_eligible == eligible {
                return;
            }
            lane.fee_drop_recheck_eligible = eligible;
            self.protocol_nonce_lanes
                && lane_id.1.is_zero()
                && eligible
                && lane.pending_len == 0
                && lane.next_nonce == lane.state_nonce
        };
        if recheck {
            self.fee_drop_recheck_lanes.insert(*lane_id);
        } else {
            self.fee_drop_recheck_lanes.swap_remove(lane_id);
        }
    }

    /// Flags `lane_id` as one another store also holds transactions in. No-op
    /// for a lane this pool does not hold.
    pub(crate) fn mark_shared_lane(&mut self, lane_id: LaneId) {
        if self.lanes.contains_key(&lane_id) {
            self.shared_lanes.insert(lane_id);
        }
    }

    /// Clears the shared flag once the other store holds nothing in `lane_id`.
    pub(crate) fn unmark_shared_lane(&mut self, lane_id: &LaneId) {
        self.shared_lanes.remove(lane_id);
    }

    /// Whether `lane_id` is flagged as shared with another store.
    pub(crate) fn is_shared_lane(&self, lane_id: &LaneId) -> bool {
        self.shared_lanes.contains(lane_id)
    }

    /// The shared lanes that currently have a pending run, with the nonce
    /// right after that run.
    pub(crate) fn shared_lanes_pending_end(&self) -> impl Iterator<Item = (LaneId, u64)> + '_ {
        self.shared_lanes.iter().filter_map(|lane_id| {
            self.lanes.get(lane_id).and_then(NonceLane::pending_end).map(|end| (*lane_id, end))
        })
    }

    /// Removes the exact transactions by hash without advancing lane state.
    pub(crate) fn remove_transactions(
        &mut self,
        hashes: &[TxHash],
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut removed = Vec::new();
        for hash in hashes {
            if let Some(transaction) = self.remove_hash(*hash) {
                removed.push(transaction);
            }
        }
        removed
    }

    /// Removes transactions and their descendants for each hash.
    pub(crate) fn remove_transactions_and_descendants(
        &mut self,
        hashes: &[TxHash],
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut removed = Vec::new();
        for hash in hashes {
            if self
                .hashes
                .get(hash)
                .is_some_and(|transaction| transaction.transaction.is_base_tx_nonce_free())
            {
                if let Some(transaction) = self.remove_hash(*hash) {
                    removed.push(transaction);
                }
                continue;
            }
            let Some(transaction) = self.hashes.get(hash) else {
                continue;
            };
            let Some(nonce_key) = self.lane_key(&transaction.transaction) else {
                continue;
            };
            let lane_id = (transaction.sender(), nonce_key);
            let nonce = transaction.nonce();
            let Some(lane) = self.lanes.get(&lane_id) else {
                continue;
            };

            let descendant_hashes: Vec<_> = lane
                .transactions
                .range(nonce..)
                .map(|(_, transaction)| *transaction.hash())
                .collect();
            removed.extend(self.remove_transactions(&descendant_hashes));
        }
        removed
    }

    /// Prunes mined transactions and advances the matching lane heads.
    pub(crate) fn prune_mined(&mut self, hashes: &[TxHash]) -> PruneMinedOutcome<T> {
        let mut removed = Vec::new();
        for hash in hashes {
            if self
                .hashes
                .get(hash)
                .is_some_and(|transaction| transaction.transaction.is_base_tx_nonce_free())
                && let Some(transaction) = self.remove_hash(*hash)
            {
                removed.push(transaction);
            }
        }
        let mut ordered_hashes: Vec<_> = hashes
            .iter()
            .filter_map(|hash| {
                let transaction = self.hashes.get(hash)?;
                let nonce_key = self.lane_key(&transaction.transaction)?;
                Some((transaction.sender(), nonce_key, transaction.nonce(), *hash))
            })
            .collect();
        ordered_hashes.sort_unstable();

        // Mined nonces are consecutive per channel even where this pool holds
        // none of the intermediate hashes, so each lane resumes after its
        // highest mined nonce.
        let mut mined_heads: HashMap<LaneId, u64> = HashMap::default();
        for (sender, nonce_key, nonce, _) in &ordered_hashes {
            mined_heads.insert((*sender, *nonce_key), *nonce);
        }
        let mined: HashSet<TxHash> = ordered_hashes.iter().map(|(.., hash)| *hash).collect();
        let mut lanes = LaneUpdate::default();
        for (lane_id, nonce) in mined_heads {
            if let Some(next_nonce) = nonce.checked_add(1) {
                let mut update = self.advance_lane_nonce(lane_id, next_nonce);
                let (lane_mined, discarded) = update
                    .discarded
                    .into_iter()
                    .partition(|transaction| mined.contains(transaction.hash()));
                update.discarded = discarded;
                removed.extend::<Vec<_>>(lane_mined);
                lanes.extend(update);
            }
        }
        // Mined hashes at or past an already-advanced cursor.
        for (.., hash) in ordered_hashes {
            if let Some(transaction) = self.remove_hash(hash) {
                removed.push(transaction);
            }
        }

        PruneMinedOutcome { removed, lanes }
    }

    /// Removes nonce-free transactions whose `valid_before` has passed at
    /// `now_ms`, the block's exact millisecond time (see
    /// `TxBase::is_expired_at`).
    ///
    /// Finite channels are unaffected; the guard's expiry index evicts them.
    pub(crate) fn remove_expired_nonce_free(
        &mut self,
        now_ms: u64,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        // Expired once `now_ms` passes the last valid millisecond.
        let expired: Vec<TxHash> = self
            .nonce_free_expiry
            .range(..(now_ms, B256::ZERO))
            .filter_map(|(_, replay_id)| self.nonce_free.get(replay_id).map(|tx| *tx.hash()))
            .collect();
        #[cfg(test)]
        {
            let scanned: HashSet<TxHash> = self
                .nonce_free
                .values()
                .filter(|transaction| {
                    transaction
                        .transaction
                        .as_base_tx()
                        .is_some_and(|signed| signed.tx().is_expired_at(now_ms))
                })
                .map(|transaction| *transaction.hash())
                .collect();
            assert_eq!(
                expired.iter().copied().collect::<HashSet<_>>(),
                scanned,
                "expiry index drifted"
            );
        }
        self.remove_transactions(&expired)
    }

    /// Removes all transactions for the given sender.
    pub(crate) fn remove_transactions_by_sender(
        &mut self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let hashes: Vec<_> =
            self.hashes.values().filter(|tx| tx.sender() == sender).map(|tx| *tx.hash()).collect();
        self.remove_transactions(&hashes)
    }

    /// Returns the current balance epoch. Read it before validating a
    /// transaction and pass it to [`Self::record_validated_balance`].
    pub(crate) const fn balance_epoch(&self) -> u64 {
        self.usage.balance_epoch
    }

    /// Records a batch of current account balances, which back the coinbase
    /// tips of the senders' sidecar transactions, and advances the balance
    /// epoch. Every sender is kept in the recent batches, but only senders with
    /// sidecar transactions get a recorded balance.
    pub(crate) fn apply_balance_updates(
        &mut self,
        updates: impl IntoIterator<Item = (Address, U256)>,
    ) {
        for sender in self.usage.apply_balance_updates(updates) {
            self.refresh_tip_backing(sender);
        }
    }

    /// Distrusts every validation in flight, for when balance updates may have
    /// been missed: their admissions are rejected. Recorded balances keep
    /// backing pooled transactions' tips.
    pub(crate) fn forget_balances(&mut self) {
        self.usage.forget_balances();
    }

    /// Records the sender balance a validation read after observing balance
    /// epoch `epoch`.
    ///
    /// A balance recorded by a later update wins. A sender with no recorded
    /// balance takes the newest retained update since `epoch`, or the
    /// validation's balance when none names it; if updates since `epoch` are
    /// no longer retained, its balance is unknown, and backs nothing, until the
    /// next update or validation.
    pub(crate) fn record_validated_balance(&mut self, sender: Address, balance: U256, epoch: u64) {
        self.usage.record_validated_balance(sender, balance, epoch);
        self.refresh_tip_backing(sender);
    }

    /// Returns a best-transactions iterator snapshot.
    ///
    /// Unlike the protocol pool, the sidecar never queues a transaction on its
    /// sender's balance, so a sender's coinbase tips rank its transactions only
    /// while its balance covers the summed `cost()` of all its sidecar
    /// transactions. That backing is kept on the transactions as costs and
    /// balances change (see `refresh_tip_backing`), so the snapshot costs the
    /// pending lanes, not every transaction. With `skip_dormant`, as the build
    /// owning the dormancy index takes it, the snapshot walks only the ready
    /// lanes and nonce-free transactions.
    pub(crate) fn best_transactions<O>(
        &self,
        ordering: O,
        base_fee: u64,
        skip_dormant: bool,
        gas_left: Option<Arc<AtomicU64>>,
    ) -> ValidityBest<T, O>
    where
        O: TransactionOrdering<Transaction = T>,
    {
        if !skip_dormant {
            return ValidityBest::Snapshot(BestTwoDTransactions::new(
                self.lanes.iter().map(|(id, lane)| (*id, lane)),
                self.nonce_free.values(),
                self.protocol_nonce_lanes,
                ordering,
                base_fee,
            ));
        }
        // The index places runs at the pool's base fee; a walk at another one, as a build on a
        // parent the pool has not seen yet, takes the full snapshot.
        if let Some(index) = &self.ready_index
            && index.base_fee() == base_fee
            && ReadyIndex::<T>::indexes(&ordering)
        {
            return ValidityBest::Indexed(Box::new(index.best(base_fee, gas_left)));
        }
        ValidityBest::Snapshot(BestTwoDTransactions::new(
            self.ready_lanes.iter().filter_map(|id| Some((*id, self.lanes.get(id)?))),
            self.ready_nonce_free.iter().filter_map(|replay_id| self.nonce_free.get(replay_id)),
            self.protocol_nonce_lanes,
            ordering,
            base_fee,
        ))
    }

    /// Starts build `block_number` on `parent` and returns its id; the build
    /// owns the dormancy index until it seals or is abandoned. `None` while
    /// another build owns it. The index is kept only when `parent` is the tip
    /// and `pre_selection`, the writes made before selection, is known; those
    /// writes and the block's height then wake what they may satisfy, until
    /// `clock`'s build-start allowance has passed. What they leave dormant is
    /// settled when the build seals. Otherwise the index is discarded.
    pub(crate) fn begin_build(
        &mut self,
        parent: B256,
        block_number: u64,
        pre_selection: Option<&TransitionState>,
        clock: &ValidityClock,
    ) -> Option<BuildStart> {
        if self.is_building() {
            return None;
        }
        let on_tip = self.is_dormancy_tip(parent);
        match pre_selection.filter(|_| on_tip) {
            Some(transitions) => self.wake_at_build_start(block_number, transitions, clock),
            None => self.discard_dormancy(),
        }
        self.dormancy.builds += 1;
        self.dormancy.owner = Some(self.dormancy.builds);
        self.dormancy.height = block_number;
        self.dormancy.build_parent = Some(parent);
        let generation = self.classification.as_ref().map_or(0, Classification::generation);
        // The writes made before selection may fail eligible transactions too.
        let cleared = match (pre_selection.filter(|_| on_tip), self.classification.as_ref()) {
            (Some(transitions), Some(classification)) => {
                self.clear_eligibility(classification.affected_by_transitions(transitions))
            }
            _ => Vec::new(),
        };
        Some((self.dormancy.builds, generation, cleared))
    }

    /// Marks pending the dormant transactions the height of build `block_number` or its
    /// `pre_selection` writes may satisfy, a batch at a time, and charges the time to `clock`.
    ///
    /// `clock`'s build-start allowance caps what the wakes are charged, not how long they take.
    /// No batch starts once that much time has passed, and no more than it is charged, so the
    /// wakes cannot spend the clock before selection. The time they take beyond it, collecting
    /// what to wake and finishing a batch, is not charged. With no allowance nothing is woken or
    /// charged. What they leave dormant is settled when the build seals.
    fn wake_at_build_start(
        &mut self,
        block_number: u64,
        pre_selection: &TransitionState,
        clock: &ValidityClock,
    ) {
        let allowance = clock.build_start_allowance();
        if allowance.is_zero() || self.dormancy.is_empty() {
            return;
        }
        let start = (self.now)();
        let mut satisfied = self.dormancy.released_by(block_number);
        satisfied.extend(self.dormancy.affected_by_transitions(pre_selection));
        if satisfied.is_empty() {
            return;
        }
        let mut elapsed = (self.now)().saturating_duration_since(start);
        for batch in satisfied.chunks(WAKE_BATCH) {
            if elapsed >= allowance {
                break;
            }
            self.add_pending(batch.iter().copied());
            elapsed = (self.now)().saturating_duration_since(start);
        }
        clock.charge(elapsed.min(allowance));
    }

    /// Whether a build on `parent` can keep the dormancy index: `parent` is its tip, or there is no
    /// tip and nothing is dormant.
    pub(crate) fn is_dormancy_tip(&self, parent: B256) -> bool {
        self.dormancy.tip.map_or(self.dormancy.is_empty(), |tip| tip.hash == parent)
    }

    /// Moves the dormancy tip along the canonical chain by `advance`, waking every dormant
    /// transaction whose blocking predicate its writes can flip. Every other dormant transaction
    /// still fails on the new tip, so the index stays valid there.
    ///
    /// Returns whether the tip now is `advance.to`. An advance that does not start at the tip is
    /// ignored: the index then stays at its tip, and a build on another parent discards it.
    /// While a build owns the index the advance still applies; that build's own parks are then
    /// dropped at its seal, since they failed on a block the tip no longer follows.
    pub(crate) fn advance_dormancy(&mut self, advance: &DormancyAdvance) -> bool {
        let Some(tip) = self.dormancy.tip else {
            return false;
        };
        if tip.hash == advance.to.hash {
            return true;
        }
        if tip.hash != advance.from {
            return false;
        }
        let woken = self.dormancy.affected_by_advance(advance);
        self.add_pending(woken);
        self.dormancy.tip = Some(advance.to);
        self.classify_tip_move(&advance.writes, tip.number + 1, advance.to.number + 1);
        ValidityPoolMetrics::dormant_transactions().set(self.dormancy.len() as f64);
        true
    }

    /// Ends build `build`, which sealed `block_hash`: the block becomes the tip, and the build's
    /// parks are returned with it for [`Self::park_sealed`], which a close build may have tens of
    /// thousands of. What the build carried is discarded first when the index lost its tip
    /// mid-build, and then nothing is returned. Ignored unless `build` owns the index.
    pub(crate) fn seal_build(
        &mut self,
        build: u64,
        sealed: SealedBuild,
    ) -> Option<(B256, BuildParks)> {
        let SealedBuild { block_hash, parked, writes, next_base_fee } = sealed;
        if self.dormancy.owner != Some(build) {
            return None;
        }
        self.dormancy.owner = None;
        self.seal_in_progress = true;
        let parent = self.dormancy.build_parent.take();
        match self.dormancy.tip {
            // The tip followed the canonical chain away from this build's parent: its parks
            // failed on a block that is not the tip, so they stay ready.
            Some(tip) if Some(tip.hash) != parent => {
                ValidityPoolMetrics::dormant_transactions().set(self.dormancy.len() as f64);
                return None;
            }
            Some(_) => {}
            None => self.discard_dormancy(),
        }
        let old_height = self.dormancy.tip.map_or(self.dormancy.height, |tip| tip.number + 1);
        // The build offered what its commits woke without making it ready. Every entry the block's
        // height or writes may satisfy on the new tip is woken for good, whether or not the build
        // reached it before its clock ran out, so each entry left failed on the new tip.
        if !self.dormancy.is_empty() {
            let start = Instant::now();
            let pending = self.dormancy.pending.len();
            let mut woken = self.dormancy.released_by(self.dormancy.height);
            woken.extend(self.dormancy.affected_by_writes(&writes));
            self.add_pending(woken);
            ValidityPoolMetrics::dormancy_settle_seconds().record(start.elapsed().as_secs_f64());
            ValidityPoolMetrics::dormancy_settle_wakes()
                .record((self.dormancy.pending.len() - pending) as f64);
        }
        self.dormancy.tip = Some(BlockNumHash::new(self.dormancy.height, block_hash));
        self.next_base_fee = next_base_fee.map(|base_fee| (block_hash, base_fee));
        self.classify_tip_move(&writes, old_height, self.dormancy.height + 1);
        Some((block_hash, parked))
    }

    /// Makes dormant each of `parks`, which the build that sealed tip `tip` left, that is still
    /// pooled with the predicate it failed, as a nonce-free transaction or the root of a lane
    /// anchored at canonical state. Ignored once the tip moved past `tip`.
    pub(crate) fn park_sealed(&mut self, tip: B256, parks: BuildParks) {
        if self.dormancy_tip_hash() != Some(tip) {
            return;
        }
        for (hash, predicate) in parks {
            let Some(slot) = self.dormant_slot(hash, &predicate) else { continue };
            let height = self.dormancy.height;
            self.dormancy.park(hash, slot, predicate, height);
            match slot {
                DormantSlot::Lane(lane_id) => self.refresh_lane_readiness(lane_id),
                DormantSlot::NonceFree(replay_id) => {
                    self.ready_nonce_free.swap_remove(&replay_id);
                    self.sync_nonce_free_classification(replay_id);
                    self.sync_ready_nonce_free(replay_id);
                }
            }
        }
        ValidityPoolMetrics::dormant_transactions().set(self.dormancy.len() as f64);
    }

    /// Where `hash` would be dormant blocked on `predicate`: a pooled
    /// nonce-free transaction or lane root anchored at canonical state, whose
    /// conditions hold `predicate`. A hash readmitted with other predicates
    /// does not qualify, because sidecar predicates are not covered by it.
    fn dormant_slot(&self, hash: TxHash, predicate: &ValidityPredicate) -> Option<DormantSlot> {
        let transaction = self.hashes.get(&hash)?;
        if !transaction.transaction.validity_conditions().contains(predicate) {
            return None;
        }
        if let Some(replay_id) = transaction.transaction.base_tx_replay_id() {
            return Some(DormantSlot::NonceFree(replay_id));
        }
        let lane_id = (transaction.sender(), self.lane_key(&transaction.transaction)?);
        let root = self.lanes.get(&lane_id)?.anchored_root()?;
        (*root.hash() == hash).then_some(DormantSlot::Lane(lane_id))
    }

    /// Releases the index when build `build` ends without sealing. The index stays at its tip:
    /// what the build woke is ready, and its parks are dropped.
    pub(crate) fn abandon_build(&mut self, build: u64) {
        if self.dormancy.owner == Some(build) {
            self.dormancy.owner = None;
            self.dormancy.build_parent = None;
        }
    }

    /// Forgets the tip and makes every dormant transaction ready. While a
    /// build owns the index it only forgets the tip: the owner left the
    /// dormant transactions out of its snapshot and still needs their entries
    /// to wake them, so its seal or abandonment empties the index.
    fn discard_dormancy(&mut self) {
        self.dormancy.tip = None;
        if let Some(classification) = self.classification.as_mut() {
            let demoted = classification.discard();
            self.demote(demoted);
        }
        if self.dormancy.owner.is_some() || self.dormancy.is_empty() {
            return;
        }
        self.offer_epoch += 1;
        for slot in self.dormancy.take_slots() {
            self.make_ready(slot);
        }
        ValidityPoolMetrics::dormancy_discards().increment(1);
        ValidityPoolMetrics::dormant_transactions().set(0.0);
    }

    /// The dormant transactions a commit that wrote `state` may satisfy.
    pub(crate) fn dormant_affected_by(&self, state: &EvmState) -> Vec<TxHash> {
        if self.dormancy.is_empty() {
            return Vec::new();
        }
        self.dormancy.affected_by_state(state)
    }

    /// The dormant transactions a commit of build `build` that wrote `state` may satisfy, which
    /// the build offers, resolved a batch at a time until `budget` has passed since `start`. The
    /// first batch always runs. Nothing changes in the pool: the build's seal wakes those its
    /// block's writes may satisfy, including those a wake cut short left out. Empty unless
    /// `build` owns the index.
    pub(crate) fn woken_by_commit(
        &self,
        build: u64,
        state: &EvmState,
        start: Instant,
        budget: Duration,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        if self.dormancy.owner != Some(build) {
            return Vec::new();
        }
        let affected = self.dormant_affected_by(state);
        // A commit can wake hundreds of thousands at once, which are resolved in parallel, a
        // chunk at a time; a smaller wake is resolved a batch at a time.
        let chunk =
            if affected.len() >= PARALLEL_OFFER_MIN { PARALLEL_OFFER_MIN } else { WAKE_BATCH };
        let mut woken = Vec::new();
        for hashes in affected.chunks(chunk) {
            if !woken.is_empty() && start.elapsed() >= budget {
                break;
            }
            if chunk == PARALLEL_OFFER_MIN {
                woken.par_extend(
                    hashes.par_iter().filter_map(|hash| self.hashes.get(hash).cloned()),
                );
            } else {
                woken.extend(hashes.iter().filter_map(|hash| self.hashes.get(hash).cloned()));
            }
        }
        woken
    }

    /// Clears the eligibility of the eligible transactions a commit of build `build` that wrote
    /// `state` may fail, and returns each with the generation it was eligible from. The build
    /// then treats them as unclassified, and once it evaluates no more predicates, leaves them
    /// out without visiting each. Only the markers change, through their atomics;
    /// [`Self::restore_eligibility`] restores those the next tip still holds eligible.
    pub(crate) fn clear_eligibility_by_commit(
        &self,
        build: u64,
        state: &EvmState,
    ) -> Vec<(TxHash, u64)> {
        let Some(classification) = self.classification.as_ref() else { return Vec::new() };
        if self.dormancy.owner != Some(build) {
            return Vec::new();
        }
        self.clear_eligibility(classification.affected_by_commit(state))
    }

    /// Clears the eligibility markers of `hashes`, returning those it cleared with the generation
    /// each was eligible from.
    fn clear_eligibility(&self, hashes: Vec<TxHash>) -> Vec<(TxHash, u64)> {
        let clear = |hash: TxHash| {
            let marker = self.hashes.get(&hash)?.transaction.validity_classification()?;
            let since = marker.eligible_since();
            (since != 0).then(|| {
                marker.set_eligible_since(0);
                (hash, since)
            })
        };
        // A write to a location a burst's transactions all read clears hundreds of thousands.
        if hashes.len() >= PARALLEL_OFFER_MIN {
            hashes.into_par_iter().filter_map(clear).collect()
        } else {
            hashes.into_iter().filter_map(clear).collect()
        }
    }

    /// Restores the eligibility a build cleared for transactions classification still holds
    /// eligible: after a seal, the tip move has demoted those whose locations it changed, so the
    /// rest still hold on the new tip; after an abandoned build, the tip did not move.
    /// The ready index is re-placed for each, since an update of its lane during the build placed
    /// it by the cleared marker.
    pub(crate) fn restore_eligibility(&mut self, cleared: Vec<(TxHash, u64)>) {
        let Some(classification) = self.classification.as_ref() else { return };
        let mut restored = Vec::new();
        for (hash, since) in cleared {
            if classification.is_eligible(&hash)
                && let Some(transaction) = self.hashes.get(&hash)
                && let Some(marker) = transaction.transaction.validity_classification()
            {
                marker.set_eligible_since(since);
                restored.push(Arc::clone(transaction));
            }
        }
        for transaction in restored {
            self.sync_ready_of(&transaction);
        }
    }

    /// Marks `hashes` as woken and waiting to be made ready, logging each newly pending one.
    fn add_pending(&mut self, hashes: impl IntoIterator<Item = TxHash>) {
        for hash in hashes {
            if self.dormancy.pending.insert(hash) {
                self.pending_log.push_back(hash);
            }
        }
        let excess = self.pending_log.len().saturating_sub(PENDING_LOG_LIMIT);
        if excess > 0 {
            self.pending_log.drain(..excess);
            self.pending_log_start += excess as u64;
        }
    }

    /// Where the pending log ends: the position the next logged wake takes.
    pub(crate) fn pending_log_end(&self) -> u64 {
        self.pending_log_start + self.pending_log.len() as u64
    }

    /// The pending wakes logged from position `from` on that are still pending, or `None` when
    /// the log no longer reaches back that far.
    pub(crate) fn pending_since(&self, from: u64) -> Option<Vec<Arc<ValidPoolTransaction<T>>>> {
        let skip = usize::try_from(from.checked_sub(self.pending_log_start)?).ok()?;
        Some(
            self.pending_log
                .iter()
                .skip(skip)
                .filter(|hash| self.is_pending_wake(hash))
                .filter_map(|hash| self.hashes.get(hash).cloned())
                .collect(),
        )
    }

    /// Whether `root` is pooled as it is, dormant, woken and waiting to be made ready. A
    /// transaction removed and readmitted under the same hash, possibly with other sidecar
    /// predicates, is a different admission.
    pub(crate) fn is_pending_root(&self, root: &Arc<ValidPoolTransaction<T>>) -> bool {
        self.is_pending_wake(root.hash())
            && self.hashes.get(root.hash()).is_some_and(|pooled| Arc::ptr_eq(pooled, root))
    }

    /// Whether `hash` is dormant, woken and waiting to be made ready.
    pub(crate) fn is_pending_wake(&self, hash: &TxHash) -> bool {
        self.dormancy.pending.contains(hash) && self.dormancy.contains(hash)
    }

    /// The epoch of pooled priorities, which moves whenever a coinbase tip's backing changes.
    pub(crate) const fn offer_epoch(&self) -> u64 {
        self.offer_epoch
    }

    /// The hash of the dormancy tip.
    pub(crate) fn dormancy_tip_hash(&self) -> Option<B256> {
        self.dormancy.tip.map(|tip| tip.hash)
    }

    /// Records that `block`'s canonical update set the base fee.
    pub(crate) const fn set_base_fee_block(&mut self, block: B256) {
        self.base_fee_block = Some(block);
    }

    /// The base fee builds on the dormancy tip price at: the pool's, once the tip's canonical
    /// update set it, or else the one the tip's builder computed for the block after it.
    pub(crate) fn tip_base_fee(&self) -> Option<u64> {
        let tip = self.dormancy.tip?.hash;
        if self.base_fee_block == Some(tip) {
            return Some(self.base_fee);
        }
        self.next_base_fee.filter(|(block, _)| *block == tip).map(|(_, base_fee)| base_fee)
    }

    /// The dormant transactions woken and waiting to be made ready, which the owning build offers.
    pub(crate) fn pending_wakes(&self) -> Vec<Arc<ValidPoolTransaction<T>>> {
        // A burst can leave hundreds of thousands pending, so they are resolved in parallel.
        let pending: Vec<TxHash> = self.dormancy.pending.iter().copied().collect();
        pending
            .par_iter()
            .filter(|hash| self.dormancy.contains(hash))
            .filter_map(|hash| self.hashes.get(hash).cloned())
            .collect()
    }

    /// Makes up to `max` pending wakes ready, oldest first, and returns how many it took. Runs off
    /// the build path; until then, the owning build offers them as woken.
    pub(crate) fn drain_pending_wakes(&mut self, max: usize) -> usize {
        if self.is_building() {
            return 0;
        }
        let batch: Vec<TxHash> = self.dormancy.pending.iter().take(max).copied().collect();
        let count = batch.len();
        for hash in &batch {
            self.dormancy.pending.remove(hash);
        }
        for hash in batch {
            self.wake(hash);
        }
        if count > 0 {
            ValidityPoolMetrics::dormant_transactions().set(self.dormancy.len() as f64);
            ValidityPoolMetrics::dormancy_pending_wakes().set(self.pending_wakes_len() as f64);
        }
        count
    }

    /// Whether a build owns the dormancy index, or the seal of the last one is still applying.
    pub(crate) const fn is_building(&self) -> bool {
        self.dormancy.owner.is_some() || self.seal_in_progress
    }

    /// Ends the seal [`Self::seal_build`] started, once its parks and restored eligibility are
    /// applied: until then no build can take the index and no classifier result merges.
    pub(crate) const fn end_seal(&mut self) {
        self.seal_in_progress = false;
    }

    /// The number of dormant transactions waiting to be made ready, counting stale entries.
    pub(crate) fn pending_wakes_len(&self) -> usize {
        self.dormancy.pending.len()
    }

    /// The rest of the pending run `root` heads in `lane_id`, or `None` when
    /// `root` does not head it.
    pub(crate) fn pending_run_behind(
        &self,
        lane_id: &LaneId,
        root: &Arc<ValidPoolTransaction<T>>,
    ) -> Option<Vec<Arc<ValidPoolTransaction<T>>>> {
        let mut run = self.lanes.get(lane_id)?.consecutive_pending_transactions();
        run.next().is_some_and(|head| Arc::ptr_eq(head, root)).then(|| run.cloned().collect())
    }

    /// Makes dormant `hash` ready, returning it, or `None` when it was not dormant.
    fn wake(&mut self, hash: TxHash) -> Option<Arc<ValidPoolTransaction<T>>> {
        let slot = self.dormancy.remove(hash)?;
        self.make_ready(slot);
        self.hashes.get(&hash).cloned()
    }

    /// Puts what was dormant in `slot`, which the index no longer holds, back
    /// into snapshots. Dormancy changes whether a lane is ready and none of
    /// its other indexes, so the lane is not re-indexed.
    fn make_ready(&mut self, slot: DormantSlot) {
        match slot {
            DormantSlot::Lane(lane_id) => self.refresh_lane_readiness(lane_id),
            DormantSlot::NonceFree(replay_id) => {
                if self.nonce_free.contains_key(&replay_id) {
                    self.ready_nonce_free.insert(replay_id);
                }
                self.sync_nonce_free_classification(replay_id);
                self.sync_ready_nonce_free(replay_id);
            }
        }
    }

    fn remove_hash(&mut self, hash: TxHash) -> Option<Arc<ValidPoolTransaction<T>>> {
        if let Some(transaction) = self.hashes.get(&hash)
            && let Some(replay_id) = transaction.transaction.base_tx_replay_id()
        {
            let transaction = self.nonce_free.remove(&replay_id)?;
            if let Some(last_valid) = Self::last_valid_ms(&transaction) {
                self.nonce_free_expiry.remove(&(last_valid, replay_id));
            }
            self.nonce_free_size -= transaction.transaction.size();
            self.ready_nonce_free.swap_remove(&replay_id);
            self.sync_nonce_free_classification(replay_id);
            self.sync_ready_nonce_free(replay_id);
            self.dormancy.remove(hash);
            self.hashes.remove(&hash);
            self.usage.remove(&transaction);
            self.refresh_nonce_free_candidate(replay_id);
            self.refresh_tip_backing(transaction.sender());
            return Some(transaction);
        }
        let transaction = self.hashes.get(&hash)?;
        let nonce_key = self.lane_key(&transaction.transaction)?;
        let lane_id = (transaction.sender(), nonce_key);
        let nonce = transaction.nonce();
        let transaction = self.lanes.get_mut(&lane_id)?.remove(nonce)?;

        if self.lanes.get(&lane_id).is_some_and(|lane| lane.transactions.is_empty()) {
            self.lanes.remove(&lane_id);
        }
        self.hashes.remove(&hash);
        self.usage.remove(&transaction);
        self.refresh_lane_indexes(lane_id);
        self.refresh_tip_backing(lane_id.0);
        Some(transaction)
    }

    /// Re-derives whether `sender`'s balance backs its coinbase tips and, when
    /// that changed, records it on every live transaction of the sender and
    /// re-ranks the sender's eviction candidates, whose bids it moves, and
    /// reports the sender through [`Self::take_backing_changes`].
    /// Called after each change to the sender's summed cost or balance, so
    /// [`Self::best_transactions`] never has to walk the pool for it.
    fn refresh_tip_backing(&mut self, sender: Address) {
        if !self.usage.per_sender.contains_key(&sender) {
            return;
        }
        let backed = self.usage.tip_backed(&sender);
        if self.usage.applied_backing.insert(sender, backed) == Some(backed) {
            return;
        }
        self.usage.backing_changes.insert(sender);
        let mut lanes = HashSet::new();
        let mut replay_ids = Vec::new();
        let mut reprices = false;
        for hash in self.usage.sender_hashes.get(&sender).into_iter().flatten() {
            if let Some(transaction) = self.hashes.get(hash) {
                transaction.transaction.set_coinbase_tip_backed(backed);
                // Backing prices only a coinbase tip.
                reprices |= transaction.transaction.coinbase_tip().is_some();
                if let Some(replay_id) = transaction.transaction.base_tx_replay_id() {
                    replay_ids.push(replay_id);
                } else if let Some(nonce_key) = self.lane_key(&transaction.transaction) {
                    lanes.insert((sender, nonce_key));
                }
            }
        }
        if reprices {
            self.offer_epoch += 1;
        }
        for lane_id in lanes {
            self.refresh_lane_indexes(lane_id);
        }
        for replay_id in replay_ids {
            self.refresh_nonce_free_candidate(replay_id);
        }
    }
}

/// A store's best-transactions snapshot: a full copy of its ready lanes, or a walk of the
/// validity pool's [`ReadyIndex`].
#[derive(Debug)]
pub(crate) enum ValidityBest<T: BasePooledTx, O>
where
    O: TransactionOrdering<Transaction = T>,
{
    /// Every ready lane copied into a heap.
    Snapshot(BestTwoDTransactions<T, O>),
    /// The ready index, walked lazily.
    Indexed(Box<ReadyIndexBest<T>>),
}

impl<T: BasePooledTx, O> Iterator for ValidityBest<T, O>
where
    O: TransactionOrdering<Transaction = T>,
{
    type Item = Arc<ValidPoolTransaction<T>>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Snapshot(best) => best.next(),
            Self::Indexed(best) => best.next(),
        }
    }
}

impl<T: BasePooledTx, O> BestTransactions for ValidityBest<T, O>
where
    O: TransactionOrdering<Transaction = T>,
{
    fn mark_invalid(&mut self, transaction: &Self::Item, kind: InvalidPoolTransactionError) {
        match self {
            Self::Snapshot(best) => best.mark_invalid(transaction, kind),
            Self::Indexed(best) => best.mark_invalid(transaction, kind),
        }
    }

    fn no_updates(&mut self) {}

    fn set_skip_blobs(&mut self, _skip_blobs: bool) {}
}

impl<T: BasePooledTx, O> MergeSource<T> for ValidityBest<T, O>
where
    O: TransactionOrdering<Transaction = T>,
{
    fn hold_lane(&mut self, lane_id: &LaneId) {
        match self {
            Self::Snapshot(best) => best.hold_lane(lane_id),
            Self::Indexed(best) => best.hold_lane(lane_id),
        }
    }

    fn release_lane(&mut self, lane_id: &LaneId) {
        match self {
            Self::Snapshot(best) => best.release_lane(lane_id),
            Self::Indexed(best) => best.release_lane(lane_id),
        }
    }
}

/// Snapshot iterator over the current best transactions of the Base transaction sidecar.
///
/// Each finite channel contributes its contiguous head and each nonce-free
/// transaction contributes an independent one-item candidate.
#[derive(Debug)]
pub(crate) struct BestTwoDTransactions<T: BasePooledTx, O>
where
    O: TransactionOrdering<Transaction = T>,
{
    lanes: Vec<LaneIterator<T>>,
    /// Lane heads by priority. The priority names the transaction it was
    /// computed for, so an entry that no longer matches its lane's current
    /// member (the lane moved on, or was re-offered after a hold) is skipped.
    candidates: BinaryHeap<(BestTransactionPriority<O::PriorityValue>, usize)>,
    /// Only lanes with more than one member: invalidating or holding a lane
    /// after its single member was yielded has nothing left to act on.
    lane_indexes: HashMap<LaneId, usize>,
    /// Mirrors the pool's protocol-nonce lane mode for lane lookups.
    protocol_nonce_lanes: bool,
    ordering: O,
    base_fee: u64,
}

/// One lane's pending run as the snapshot walks it.
#[derive(Debug)]
struct LaneIterator<T: BasePooledTx> {
    id: LaneId,
    head: Arc<ValidPoolTransaction<T>>,
    /// Members after `head`, in nonce order. Empty for a one-member lane, so
    /// most lanes cost no allocation beyond the head's reference.
    tail: Vec<Arc<ValidPoolTransaction<T>>>,
    /// Members yielded so far: `0` means `head` is next, `n` means `tail[n - 1]`.
    index: usize,
    invalidated: bool,
    /// Held by the merge until its waiting head is yielded; see `MergeSource`.
    held: bool,
}

impl<T: BasePooledTx> LaneIterator<T> {
    const fn new(
        id: LaneId,
        head: Arc<ValidPoolTransaction<T>>,
        tail: Vec<Arc<ValidPoolTransaction<T>>>,
    ) -> Self {
        Self { id, head, tail, index: 0, invalidated: false, held: false }
    }

    fn current(&self) -> Option<&Arc<ValidPoolTransaction<T>>> {
        match self.index {
            0 => Some(&self.head),
            n => self.tail.get(n - 1),
        }
    }
}

impl<T: BasePooledTx, O> BestTwoDTransactions<T, O>
where
    O: TransactionOrdering<Transaction = T>,
{
    fn new<'a>(
        lanes: impl Iterator<Item = (LaneId, &'a NonceLane<T>)>,
        nonce_free: impl Iterator<Item = &'a Arc<ValidPoolTransaction<T>>>,
        protocol_nonce_lanes: bool,
        ordering: O,
        base_fee: u64,
    ) -> Self
    where
        T: 'a,
    {
        let capacity = |(lower, upper): (usize, Option<usize>)| upper.unwrap_or(lower);
        let mut snapshot =
            Vec::with_capacity(capacity(lanes.size_hint()) + capacity(nonce_free.size_hint()));
        snapshot.extend(lanes.filter_map(|(id, lane)| {
            let mut pending = lane.consecutive_pending_transactions();
            let head = Arc::clone(pending.next()?);
            let mut tail = Vec::with_capacity(lane.consecutive_pending_len() - 1);
            tail.extend(pending.cloned());
            Some(LaneIterator::new(id, head, tail))
        }));
        let lane_indexes = snapshot
            .iter()
            .enumerate()
            .filter(|(_, lane)| !lane.tail.is_empty())
            .map(|(index, lane)| (lane.id, index))
            .collect();
        snapshot.extend(nonce_free.map(|transaction| {
            let id = (transaction.sender(), TxBaseConstants::NONCE_KEY_MAX);
            LaneIterator::new(id, Arc::clone(transaction), Vec::new())
        }));
        let candidates = BinaryHeap::from(
            snapshot
                .iter()
                .enumerate()
                .map(|(index, lane)| {
                    (BestTransactionPriority::new(&ordering, &lane.head, base_fee), index)
                })
                .collect::<Vec<_>>(),
        );
        Self { lanes: snapshot, candidates, lane_indexes, protocol_nonce_lanes, ordering, base_fee }
    }

    fn push_lane_head(&mut self, index: usize) {
        let lane = &self.lanes[index];
        if lane.invalidated || lane.held {
            return;
        }
        if let Some(current) = lane.current() {
            let priority = BestTransactionPriority::new(&self.ordering, current, self.base_fee);
            self.candidates.push((priority, index));
        }
    }
}

impl<T: BasePooledTx, O> Iterator for BestTwoDTransactions<T, O>
where
    O: TransactionOrdering<Transaction = T>,
{
    type Item = Arc<ValidPoolTransaction<T>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (priority, best_index) = self.candidates.pop()?;
            let lane = &mut self.lanes[best_index];
            let Some(current) = lane.current() else { continue };
            if lane.invalidated || lane.held || current.hash() != priority.hash() {
                continue;
            }
            let transaction = Arc::clone(current);
            lane.index += 1;
            self.push_lane_head(best_index);
            return Some(transaction);
        }
    }
}

impl<T: BasePooledTx, O> BestTransactions for BestTwoDTransactions<T, O>
where
    O: TransactionOrdering<Transaction = T>,
{
    /// Parks the rest of `transaction`'s lane. Callers pass a transaction this
    /// iterator yielded: a lane of one (every nonce-free transaction included)
    /// has nothing left once yielded, so it is not indexed and this is a no-op.
    fn mark_invalid(&mut self, transaction: &Self::Item, _kind: InvalidPoolTransactionError) {
        let Some(nonce_key) = transaction
            .transaction
            .base_tx_nonce_channel_key()
            .or_else(|| self.protocol_nonce_lanes.then_some(U256::ZERO))
            .filter(|_| !transaction.transaction.is_base_tx_nonce_free())
        else {
            return;
        };
        if let Some(index) = self.lane_indexes.get(&(transaction.sender(), nonce_key)).copied() {
            self.lanes[index].invalidated = true;
        }
    }

    fn no_updates(&mut self) {}

    fn set_skip_blobs(&mut self, _skip_blobs: bool) {}
}

impl<T: BasePooledTx, O> MergeSource<T> for BestTwoDTransactions<T, O>
where
    O: TransactionOrdering<Transaction = T>,
{
    fn hold_lane(&mut self, lane_id: &LaneId) {
        if let Some(index) = self.lane_indexes.get(lane_id).copied() {
            self.lanes[index].held = true;
        }
    }

    fn release_lane(&mut self, lane_id: &LaneId) {
        if let Some(index) = self.lane_indexes.get(lane_id).copied()
            && self.lanes[index].held
        {
            self.lanes[index].held = false;
            self.push_lane_head(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };

    use alloy_consensus::{
        SignableTransaction, Transaction, TxEip1559,
        transaction::{Recovered, SignerRecoverable},
    };
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Bytes, TxKind};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_chains::ChainConfig;
    use base_common_consensus::{
        BasePooledTransaction as ConsensusPooledTransaction, BaseTxEnvelope, Call, Predeploys,
        TxBase, TxBaseSigned,
    };
    use reth_primitives_traits::InMemorySize;
    use reth_transaction_pool::{PoolTransaction, PriceBumpConfig, Priority, TransactionOrigin};

    use super::*;
    use crate::{
        BaseOrdering, BasePooledTransaction, GAS_BUCKETS, LimitClass, ValidityOperator,
        ValidityPredicate,
    };

    #[derive(Clone, Debug, Default)]
    struct CountingOrdering {
        priority_evaluations: Arc<AtomicUsize>,
    }

    impl TransactionOrdering for CountingOrdering {
        type PriorityValue = u128;
        type Transaction = BasePooledTransaction;

        fn priority(
            &self,
            transaction: &Self::Transaction,
            base_fee: u64,
        ) -> Priority<Self::PriorityValue> {
            self.priority_evaluations.fetch_add(1, Ordering::Relaxed);
            transaction.effective_tip_per_gas(base_fee).into()
        }
    }

    fn test_chain_id() -> u64 {
        ChainConfig::mainnet().chain_id
    }

    fn signer() -> PrivateKeySigner {
        PrivateKeySigner::random()
    }

    /// A channel transaction that tips its whole fee cap.
    fn signed_channel_tx(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce_sequence: u64,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        signed_channel_tx_with_tip(
            signer,
            nonce_key,
            nonce_sequence,
            max_fee_per_gas,
            max_fee_per_gas,
        )
    }

    fn signed_channel_tx_with_tip(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce_sequence: u64,
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        signed_tx(signer, nonce_key, nonce_sequence, 0, max_priority_fee_per_gas, max_fee_per_gas)
    }

    fn signed_tx(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce_sequence: u64,
        valid_before: u64,
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        sign_tx(
            signer,
            TxBase {
                chain_id: test_chain_id(),
                nonce_key,
                nonce_sequence,
                valid_before,
                max_priority_fee_per_gas,
                max_fee_per_gas,
                gas_limit: 50_000,
                ..Default::default()
            },
        )
    }

    fn sign_tx(signer: &PrivateKeySigner, tx: TxBase) -> BasePooledTransaction {
        let signature = signer.sign_hash_sync(&tx.sender_signature_hash()).unwrap();
        let signed =
            TxBaseSigned::new(tx, Bytes::from(signature.as_bytes().to_vec()), Bytes::new());
        let pooled = ConsensusPooledTransaction::Base(signed);
        BasePooledTransaction::from_pooled(Recovered::new_unchecked(pooled, signer.address()))
    }

    fn signed_nonce_free_tx(
        signer: &PrivateKeySigner,
        valid_before: u64,
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        signed_tx(
            signer,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            valid_before,
            max_priority_fee_per_gas,
            max_fee_per_gas,
        )
    }

    fn valid_pool_transaction(
        transaction: BasePooledTransaction,
    ) -> ValidPoolTransaction<BasePooledTransaction> {
        valid_pool_transaction_at(transaction, Instant::now())
    }

    fn valid_pool_transaction_at(
        transaction: BasePooledTransaction,
        timestamp: Instant,
    ) -> ValidPoolTransaction<BasePooledTransaction> {
        ValidPoolTransaction {
            transaction_id: TransactionId::new(0u64.into(), transaction.nonce()),
            transaction,
            propagate: true,
            timestamp,
            origin: TransactionOrigin::External,
            authority_ids: None,
        }
    }

    fn best_transaction_priority_evaluations(lane_count: usize) -> usize {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        for nonce_key in 1..=lane_count {
            let transaction = valid_pool_transaction(signed_channel_tx(
                &signer,
                U256::from(nonce_key),
                0,
                nonce_key as u128,
            ));
            pool.insert_validated(transaction, 0).unwrap();
        }

        let ordering = CountingOrdering::default();
        let priority_evaluations = Arc::clone(&ordering.priority_evaluations);
        let yielded = pool.best_transactions(ordering, 0, false, None).count();

        assert_eq!(yielded, lane_count);
        priority_evaluations.load(Ordering::Relaxed)
    }

    fn run_best_transactions_wall_clock(lane_count: usize) {
        let signer = signer();
        let transaction =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(1), 0, 1_000)));

        let setup_started = Instant::now();
        let lanes: HashMap<LaneId, NonceLane<BasePooledTransaction>> = (1..=lane_count)
            .map(|nonce_key| {
                (
                    (signer.address(), U256::from(nonce_key)),
                    NonceLane::new(
                        LaneCursor::at(0),
                        BTreeMap::from([(0, Arc::clone(&transaction))]),
                    ),
                )
            })
            .collect();
        let setup_elapsed = setup_started.elapsed();

        let snapshot_started = Instant::now();
        let best = BestTwoDTransactions::new(
            lanes.iter().map(|(id, lane)| (*id, lane)),
            std::iter::empty(),
            false,
            BaseOrdering::coinbase_tip(),
            0,
        );
        let snapshot_elapsed = snapshot_started.elapsed();

        let drain_started = Instant::now();
        let yielded = best.count();
        let drain_elapsed = drain_started.elapsed();

        eprintln!(
            "{lane_count:>6} lanes: setup={setup_elapsed:?}, snapshot={snapshot_elapsed:?}, drain={drain_elapsed:?}"
        );
        assert_eq!(yielded, lane_count);
    }

    #[test]
    fn channelized_transactions_with_same_sequence_can_coexist() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();

        let first = valid_pool_transaction(signed_channel_tx(&signer, U256::from(1), 0, 1_000));
        let second = valid_pool_transaction(signed_channel_tx(&signer, U256::from(2), 0, 1_000));

        pool.insert_validated(first, 0).unwrap();
        pool.insert_validated(second, 0).unwrap();

        let (pending, queued) = pool.pending_and_queued_txn_count();
        assert_eq!(pending, 2);
        assert_eq!(queued, 0);
        assert_eq!(pool.all_transactions().len(), 2);
    }

    #[test]
    fn best_transactions_evaluates_each_lane_head_once() {
        const SMALL_LANE_COUNT: usize = 16;
        const LARGE_LANE_COUNT: usize = SMALL_LANE_COUNT * 2;

        let small_evaluations = best_transaction_priority_evaluations(SMALL_LANE_COUNT);
        let large_evaluations = best_transaction_priority_evaluations(LARGE_LANE_COUNT);

        assert_eq!(small_evaluations, SMALL_LANE_COUNT);
        assert_eq!(large_evaluations, LARGE_LANE_COUNT);
    }

    #[test]
    #[ignore = "wall-clock diagnostic; run explicitly in release mode with --ignored --nocapture"]
    fn best_transactions_wall_clock_1k_lanes() {
        run_best_transactions_wall_clock(1_000);
    }

    #[test]
    #[ignore = "wall-clock diagnostic; run explicitly in release mode with --ignored --nocapture"]
    fn best_transactions_wall_clock_10k_lanes() {
        run_best_transactions_wall_clock(10_000);
    }

    #[test]
    #[ignore = "wall-clock diagnostic; run explicitly in release mode with --ignored --nocapture"]
    fn best_transactions_wall_clock_100k_lanes() {
        run_best_transactions_wall_clock(100_000);
    }

    #[test]
    fn nonce_free_transactions_coexist_and_replace_atomically_by_replay_id() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let first = valid_pool_transaction(signed_nonce_free_tx(&signer, 1, 0, 1_000));
        let distinct = valid_pool_transaction(signed_nonce_free_tx(&signer, 2, 1, 1_000));
        pool.insert_validated(first, 0).unwrap();
        pool.insert_validated(distinct, 0).unwrap();
        assert_eq!(pool.pending_and_queued_txn_count(), (2, 0));

        let underpriced = valid_pool_transaction(signed_nonce_free_tx(&signer, 1, 0, 1_050));
        assert!(matches!(
            pool.insert_validated(underpriced, 0).unwrap_err().kind,
            PoolErrorKind::ReplacementUnderpriced
        ));
        let replacement = valid_pool_transaction(signed_nonce_free_tx(&signer, 1, 0, 1_250));
        assert!(pool.insert_validated(replacement, 0).unwrap().replaced.is_some());
        assert_eq!(pool.pending_and_queued_txn_count(), (2, 0));
    }

    #[test]
    fn validity_transaction_replacement_requires_the_price_bump() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let predicate = ValidityPredicate::Balance {
            address: Address::ZERO,
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };
        let original = signed_nonce_free_tx(&signer, 1, 10, 100)
            .with_validity_predicates(vec![predicate.clone()]);
        let original = valid_pool_transaction(original);
        let underpriced = signed_nonce_free_tx(&signer, 1, 0, 101)
            .with_validity_predicates(vec![predicate.clone()]);
        let replacement =
            signed_nonce_free_tx(&signer, 1, 11, 110).with_validity_predicates(vec![predicate]);

        pool.insert_validated(original, 0).unwrap();
        assert!(matches!(
            pool.insert_validated(valid_pool_transaction(underpriced), 0).unwrap_err().kind,
            PoolErrorKind::ReplacementUnderpriced
        ));
        assert!(
            pool.insert_validated(valid_pool_transaction(replacement), 0)
                .unwrap()
                .replaced
                .is_some()
        );
    }

    #[test]
    fn nonce_free_removal_and_iteration_are_independent() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let high = valid_pool_transaction(signed_nonce_free_tx(&signer, 1, 20, 1_000));
        let low = valid_pool_transaction(signed_nonce_free_tx(&signer, 2, 10, 1_000));
        let high_hash = *high.hash();
        let low_hash = *low.hash();
        pool.insert_validated(high, 0).unwrap();
        pool.insert_validated(low, 0).unwrap();

        let mut best = pool.best_transactions(BaseOrdering::coinbase_tip(), 0, false, None);
        let yielded = best.next().unwrap();
        assert_eq!(*yielded.hash(), high_hash);
        best.mark_invalid(&yielded, InvalidPoolTransactionError::Underpriced);
        assert_eq!(best.next().map(|tx| *tx.hash()), Some(low_hash));

        assert_eq!(pool.remove_transactions_and_descendants(&[high_hash]).len(), 1);
        assert!(pool.get(&low_hash).is_some());
        assert_eq!(pool.prune_mined(&[low_hash]).removed.len(), 1);
        assert!(pool.all_transactions().is_empty());
    }

    #[test]
    fn nonce_free_expiry_removes_due_transactions_and_keeps_future_entries() {
        // Millisecond-scale bounds (>= TIMESTAMP_MS_THRESHOLD) so normalization
        // is a no-op and `valid_before` is compared directly against the
        // millisecond `now`.
        const NOW_MS: u64 = 1_700_000_000_000;
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let due = valid_pool_transaction(signed_nonce_free_tx(&signer, NOW_MS, 20, 1_000));
        let future = valid_pool_transaction(signed_nonce_free_tx(&signer, NOW_MS + 1, 10, 1_000));
        let due_hash = *due.hash();
        let future_hash = *future.hash();
        pool.insert_validated(due, 0).unwrap();
        pool.insert_validated(future, 0).unwrap();

        let removed = pool.remove_expired_nonce_free(NOW_MS);

        assert_eq!(removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(), vec![due_hash]);
        assert!(pool.get(&due_hash).is_none());
        assert!(pool.get(&future_hash).is_some());
        assert_eq!(pool.pending_and_queued_txn_count(), (1, 0));
    }

    #[test]
    fn remove_by_sender_cleans_nonce_free_and_finite_channel_indexes() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let nonce_free = valid_pool_transaction(signed_nonce_free_tx(&signer, 10, 20, 1_000));
        let channel = valid_pool_transaction(signed_channel_tx(&signer, U256::from(7), 0, 1_000));
        let nonce_free_hash = *nonce_free.hash();
        let channel_hash = *channel.hash();
        pool.insert_validated(nonce_free, 0).unwrap();
        pool.insert_validated(channel, 0).unwrap();

        let removed = pool.remove_transactions_by_sender(signer.address());

        assert_eq!(removed.len(), 2);
        assert!(pool.get(&nonce_free_hash).is_none());
        assert!(pool.get(&channel_hash).is_none());
        assert!(pool.all_transactions().is_empty());
        assert!(pool.unique_senders().is_empty());
    }

    #[test]
    fn same_channel_sequence_replacement_is_lane_local() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();

        let original = valid_pool_transaction(signed_channel_tx(&signer, U256::from(7), 0, 1_000));
        let replacement =
            valid_pool_transaction(signed_channel_tx(&signer, U256::from(7), 0, 1_250));
        let original_hash = *original.hash();
        let replacement_hash = *replacement.hash();

        pool.insert_validated(original, 0).unwrap();
        let outcome = pool.insert_validated(replacement, 0).unwrap();

        assert_eq!(
            outcome.replaced.as_ref().map(|transaction| *transaction.hash()),
            Some(original_hash)
        );
        assert!(pool.get(&original_hash).is_none());
        assert!(pool.get(&replacement_hash).is_some());
        assert_eq!(pool.all_transactions().len(), 1);
    }

    #[test]
    fn pruning_mined_head_promotes_next_sequence_in_lane() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();

        let head = valid_pool_transaction(signed_channel_tx(&signer, U256::from(3), 0, 1_000));
        let head_hash = *head.hash();
        let queued = valid_pool_transaction(signed_channel_tx(&signer, U256::from(3), 1, 900));
        let queued_hash = *queued.hash();

        pool.insert_validated(head, 0).unwrap();
        pool.insert_validated(queued, 0).unwrap();

        let (pending, queued_count) = pool.pending_and_queued_txn_count();
        assert_eq!((pending, queued_count), (2, 0));
        assert_eq!(
            pool.pending_transactions().into_iter().map(|tx| *tx.hash()).collect::<Vec<_>>(),
            vec![head_hash, queued_hash]
        );

        let outcome = pool.prune_mined(&[head_hash]);
        assert_eq!(
            outcome.removed.iter().map(|tx| *tx.hash()).collect::<Vec<_>>(),
            vec![head_hash]
        );

        let (pending, queued_count) = pool.pending_and_queued_txn_count();
        assert_eq!((pending, queued_count), (1, 0));
        assert_eq!(
            pool.pending_transactions().into_iter().map(|tx| *tx.hash()).collect::<Vec<_>>(),
            vec![queued_hash]
        );
    }

    fn hashes(transactions: &[Arc<ValidPoolTransaction<BasePooledTransaction>>]) -> Vec<TxHash> {
        transactions.iter().map(|transaction| *transaction.hash()).collect()
    }

    #[test]
    fn higher_state_nonce_discards_transactions_below_the_cursor() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let key = U256::from(4);
        let stale: Vec<_> = (0..2)
            .map(|nonce| valid_pool_transaction(signed_channel_tx(&signer, key, nonce, 1_000)))
            .collect();
        let stale_hashes: Vec<_> = stale.iter().map(|transaction| *transaction.hash()).collect();
        for transaction in stale {
            pool.insert_validated(transaction, 0).unwrap();
        }

        let next = valid_pool_transaction(signed_channel_tx(&signer, key, 2, 1_000));
        let outcome = pool.insert_validated(next, 2).unwrap();

        assert_eq!(hashes(&outcome.anchor.discarded), stale_hashes);
        assert!(stale_hashes.iter().all(|hash| !pool.contains(hash)));
        assert_eq!(pool.all_hashes(), vec![outcome.outcome.hash]);
    }

    #[test]
    fn rejected_insert_leaves_the_lane_cursor_unchanged() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let key = U256::from(4);
        let head = valid_pool_transaction(signed_channel_tx(&signer, key, 0, 1_000));
        let head_hash = *head.hash();
        pool.insert_validated(head, 0).unwrap();

        let too_low = valid_pool_transaction(signed_channel_tx(&signer, key, 1, 1_000));
        assert!(pool.insert_validated(too_low, 2).is_err());
        assert!(pool.contains(&head_hash));
    }

    #[test]
    fn mined_nonce_past_a_gap_advances_the_cursor() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let key = U256::from(5);
        let [head, mined, next] = [0, 2, 3]
            .map(|nonce| valid_pool_transaction(signed_channel_tx(&signer, key, nonce, 1_000)));
        let (head_hash, mined_hash, next_hash) = (*head.hash(), *mined.hash(), *next.hash());
        for transaction in [head, mined, next] {
            pool.insert_validated(transaction, 0).unwrap();
        }

        // The block also mines nonce 1, whose hash this pool never held.
        let outcome = pool.prune_mined(&[head_hash, TxHash::repeat_byte(0x11), mined_hash]);

        assert_eq!(hashes(&outcome.removed), vec![head_hash, mined_hash]);
        assert_eq!(hashes(&outcome.lanes.promoted), vec![next_hash]);
        assert_eq!(hashes(&pool.pending_transactions()), vec![next_hash]);
    }

    #[test]
    fn mined_nonce_discards_a_different_hash_at_that_nonce() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let key = U256::from(6);
        let [mined, other, next, successor] = [0, 1, 2, 3]
            .map(|nonce| valid_pool_transaction(signed_channel_tx(&signer, key, nonce, 1_000)));
        let (mined_hash, other_hash, next_hash) = (*mined.hash(), *other.hash(), *next.hash());
        for transaction in [mined, other, next, successor] {
            pool.insert_validated(transaction, 0).unwrap();
        }

        // The block mines nonces 0 to 2, nonce 1 under a hash this pool does not hold.
        let outcome = pool.prune_mined(&[mined_hash, next_hash]);

        assert_eq!(hashes(&outcome.removed), vec![mined_hash, next_hash]);
        assert_eq!(hashes(&outcome.lanes.discarded), vec![other_hash]);
        assert!(!pool.contains(&other_hash));
    }

    #[test]
    fn lower_state_nonce_reports_transactions_left_behind_a_gap_as_queued() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let key = U256::from(7);
        let pending: Vec<_> = (2..4)
            .map(|nonce| valid_pool_transaction(signed_channel_tx(&signer, key, nonce, 1_000)))
            .collect();
        let pending_hashes: Vec<_> =
            pending.iter().map(|transaction| *transaction.hash()).collect();
        for transaction in pending {
            pool.insert_validated(transaction, 2).unwrap();
        }

        // A reorg rewinds the channel to 1; nonce 1 is not pooled.
        let later = valid_pool_transaction(signed_channel_tx(&signer, key, 5, 1_000));
        let outcome = pool.insert_validated(later, 1).unwrap();

        assert_eq!(hashes(&outcome.anchor.queued), pending_hashes);
        assert!(outcome.anchor.discarded.is_empty());
        assert!(pool.pending_transactions().is_empty());
    }

    #[test]
    fn contiguous_lane_counts_full_run_as_pending() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();

        let first = valid_pool_transaction(signed_channel_tx(&signer, U256::from(9), 0, 1_000));
        let second = valid_pool_transaction(signed_channel_tx(&signer, U256::from(9), 1, 900));
        let third = valid_pool_transaction(signed_channel_tx(&signer, U256::from(9), 2, 800));
        let gap = valid_pool_transaction(signed_channel_tx(&signer, U256::from(9), 4, 700));

        let first_hash = *first.hash();
        let second_hash = *second.hash();
        let third_hash = *third.hash();
        let gap_hash = *gap.hash();

        pool.insert_validated(first, 0).unwrap();
        pool.insert_validated(second, 0).unwrap();
        pool.insert_validated(third, 0).unwrap();
        pool.insert_validated(gap, 0).unwrap();

        let (pending, queued) = pool.pending_and_queued_txn_count();
        assert_eq!((pending, queued), (3, 1));
        assert_eq!(
            pool.pending_transactions().into_iter().map(|tx| *tx.hash()).collect::<Vec<_>>(),
            vec![first_hash, second_hash, third_hash]
        );
        assert_eq!(
            pool.queued_transactions().into_iter().map(|tx| *tx.hash()).collect::<Vec<_>>(),
            vec![gap_hash]
        );
    }

    #[test]
    fn queued_transactions_ignore_stale_nonces_below_lane_head() {
        let signer = signer();
        let stale =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(15), 3, 1_000)));
        let first_pending =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(15), 5, 900)));
        let second_pending =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(15), 6, 800)));
        let queued =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(15), 10, 700)));

        let lane = NonceLane::new(
            LaneCursor::at(5),
            BTreeMap::from([
                (3, Arc::clone(&stale)),
                (5, Arc::clone(&first_pending)),
                (6, Arc::clone(&second_pending)),
                (10, Arc::clone(&queued)),
            ]),
        );

        assert_eq!(
            lane.queued_transactions().map(|transaction| *transaction.hash()).collect::<Vec<_>>(),
            vec![*queued.hash()]
        );
    }

    #[test]
    fn consecutive_pending_handles_u64_max_nonce_without_overflow() {
        let signer = signer();
        let transaction = Arc::new(valid_pool_transaction(signed_channel_tx(
            &signer,
            U256::from(16),
            u64::MAX,
            1_000,
        )));

        let lane = NonceLane::new(
            LaneCursor::at(u64::MAX),
            BTreeMap::from([(u64::MAX, Arc::clone(&transaction))]),
        );

        assert_eq!(
            lane.consecutive_pending_transactions()
                .map(|transaction| *transaction.hash())
                .collect::<Vec<_>>(),
            vec![*transaction.hash()]
        );
        assert!(lane.queued_transactions().next().is_none());
    }

    #[test]
    fn all_transactions_and_hashes_skip_stale_entries_below_lane_head() {
        let signer = signer();
        let stale =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(23), 3, 1_000)));
        let pending =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(23), 5, 900)));
        let queued =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(23), 7, 800)));
        let lane_id = (signer.address(), U256::from(23));

        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        pool.hashes.insert(*stale.hash(), Arc::clone(&stale));
        pool.hashes.insert(*pending.hash(), Arc::clone(&pending));
        pool.hashes.insert(*queued.hash(), Arc::clone(&queued));
        pool.lanes.insert(
            lane_id,
            NonceLane::new(
                LaneCursor::at(5),
                BTreeMap::from([
                    (3, Arc::clone(&stale)),
                    (5, Arc::clone(&pending)),
                    (7, Arc::clone(&queued)),
                ]),
            ),
        );
        // Every lane mutation is followed by a refresh, which the manual insert stands in for.
        pool.refresh_lane_indexes(lane_id);

        assert_eq!(
            pool.all_transactions().into_iter().map(|tx| *tx.hash()).collect::<Vec<_>>(),
            vec![*pending.hash(), *queued.hash()]
        );
        assert_eq!(pool.all_hashes(), vec![*pending.hash(), *queued.hash()]);
        assert_eq!(
            pool.transactions_by_sender(signer.address())
                .into_iter()
                .map(|tx| *tx.hash())
                .collect::<Vec<_>>(),
            vec![*pending.hash(), *queued.hash()]
        );
        assert_eq!(pool.pending_and_queued_txn_count(), (1, 1));
        assert_eq!(pool.unique_senders(), HashSet::from([signer.address()]));
    }

    #[test]
    fn best_transactions_snapshot_handles_u64_max_nonce_without_wrapping() {
        let signer = signer();
        let transaction = Arc::new(valid_pool_transaction(signed_channel_tx(
            &signer,
            U256::from(17),
            u64::MAX,
            1_000,
        )));
        let lane_id = (signer.address(), U256::from(17));
        let lanes: HashMap<_, _> = [(
            lane_id,
            NonceLane::new(
                LaneCursor::at(u64::MAX),
                BTreeMap::from([(u64::MAX, Arc::clone(&transaction))]),
            ),
        )]
        .into_iter()
        .collect();

        let mut best = BestTwoDTransactions::new(
            lanes.iter().map(|(id, lane)| (*id, lane)),
            std::iter::empty(),
            false,
            BaseOrdering::coinbase_tip(),
            0,
        );
        assert_eq!(best.next().map(|transaction| *transaction.hash()), Some(*transaction.hash()));
        assert!(best.next().is_none());
    }

    #[test]
    fn insert_validated_classifies_u64_max_head_as_pending_without_overflow() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let transaction =
            valid_pool_transaction(signed_channel_tx(&signer, U256::from(18), u64::MAX, 1_000));

        let lane_id = (signer.address(), U256::from(18));
        pool.lanes.insert(lane_id, NonceLane::new(LaneCursor::at(u64::MAX), BTreeMap::new()));

        let outcome = pool.insert_validated(transaction, u64::MAX).unwrap();

        assert!(matches!(outcome.outcome.state, AddedTransactionState::Pending));
    }

    #[test]
    fn prune_mined_does_not_wrap_lane_head_after_u64_max() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let head = Arc::new(valid_pool_transaction(signed_channel_tx(
            &signer,
            U256::from(19),
            u64::MAX,
            1_000,
        )));
        let head_hash = *head.hash();
        let lane_id = (signer.address(), U256::from(19));

        pool.hashes.insert(head_hash, Arc::clone(&head));
        pool.lanes.insert(
            lane_id,
            NonceLane::new(LaneCursor::at(u64::MAX), BTreeMap::from([(u64::MAX, head)])),
        );

        let removed = pool.prune_mined(&[head_hash]).removed;

        // Mining the last possible nonce empties the lane; its cursor never
        // wraps back to a nonce that could accept a replay.
        assert_eq!(removed.len(), 1);
        assert!(pool.lanes.get(&lane_id).is_none_or(|lane| lane.next_nonce == u64::MAX));
    }

    #[test]
    fn gap_fill_reports_newly_promoted_transactions() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();

        let first = valid_pool_transaction(signed_channel_tx(&signer, U256::from(13), 0, 1_000));
        let gap = valid_pool_transaction(signed_channel_tx(&signer, U256::from(13), 2, 800));
        let middle = valid_pool_transaction(signed_channel_tx(&signer, U256::from(13), 1, 900));
        let gap_hash = *gap.hash();

        pool.insert_validated(first, 0).unwrap();
        pool.insert_validated(gap, 0).unwrap();

        let outcome = pool.insert_validated(middle, 0).unwrap();

        assert_eq!(
            outcome.promoted.iter().map(|transaction| *transaction.hash()).collect::<Vec<_>>(),
            vec![gap_hash]
        );
    }

    #[test]
    fn pruning_mined_sorts_hashes_within_lane() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();

        let first = valid_pool_transaction(signed_channel_tx(&signer, U256::from(11), 0, 1_000));
        let first_hash = *first.hash();
        let second = valid_pool_transaction(signed_channel_tx(&signer, U256::from(11), 1, 900));
        let second_hash = *second.hash();
        let third = valid_pool_transaction(signed_channel_tx(&signer, U256::from(11), 2, 800));
        let third_hash = *third.hash();
        let queued = valid_pool_transaction(signed_channel_tx(&signer, U256::from(11), 4, 700));

        pool.insert_validated(first, 0).unwrap();
        pool.insert_validated(second, 0).unwrap();
        pool.insert_validated(third, 0).unwrap();
        pool.insert_validated(queued, 0).unwrap();

        pool.prune_mined(&[third_hash, first_hash, second_hash]);

        let replacement =
            valid_pool_transaction(signed_channel_tx(&signer, U256::from(11), 2, 850));
        let error = pool.insert_validated(replacement, 3).unwrap_err();
        assert!(matches!(error.kind, PoolErrorKind::InvalidTransaction(_)));
    }

    #[test]
    fn inserting_non_channelized_transaction_returns_error() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let non_channelized =
            valid_pool_transaction(signed_channel_tx(&signer, U256::ZERO, 0, 1_000));

        let error = pool.insert_validated(non_channelized, 0).unwrap_err();
        assert!(matches!(error.kind, PoolErrorKind::Other(_)));
    }

    #[test]
    fn mark_invalid_only_invalidates_matching_lane() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();

        let first_lane_head =
            valid_pool_transaction(signed_channel_tx(&signer, U256::from(21), 0, 1_000));
        let first_lane_head_hash = *first_lane_head.hash();
        let first_lane_next =
            valid_pool_transaction(signed_channel_tx(&signer, U256::from(21), 1, 900));
        let second_lane_head =
            valid_pool_transaction(signed_channel_tx(&signer, U256::from(22), 0, 950));
        let second_lane_head_hash = *second_lane_head.hash();

        pool.insert_validated(first_lane_head, 0).unwrap();
        pool.insert_validated(first_lane_next, 0).unwrap();
        pool.insert_validated(second_lane_head, 0).unwrap();

        let lane_to_invalidate = pool.get(&first_lane_head_hash).unwrap();
        let mut best = pool.best_transactions(BaseOrdering::coinbase_tip(), 0, false, None);
        best.mark_invalid(
            &lane_to_invalidate,
            InvalidPoolTransactionError::Consensus(InvalidTransactionError::TxTypeNotSupported),
        );

        let yielded_hashes: Vec<_> = best.map(|transaction| *transaction.hash()).collect();
        assert_eq!(yielded_hashes.len(), 1);
        assert_eq!(yielded_hashes[0], second_lane_head_hash);
    }

    #[test]
    fn a_queued_member_at_u64_max_counts_as_queued() {
        let signer = signer();
        let head =
            Arc::new(valid_pool_transaction(signed_channel_tx(&signer, U256::from(43), 0, 1_000)));
        let last = Arc::new(valid_pool_transaction(signed_channel_tx(
            &signer,
            U256::from(43),
            u64::MAX,
            1_000,
        )));
        let lane = NonceLane::new(
            LaneCursor::at(0),
            BTreeMap::from([(0, Arc::clone(&head)), (u64::MAX, Arc::clone(&last))]),
        );

        assert_eq!(lane.consecutive_pending_len(), 1);
        assert_eq!(lane.queued_transactions().count(), 1);
        assert_eq!(
            lane.queued_transactions().map(|transaction| *transaction.hash()).collect::<Vec<_>>(),
            vec![*last.hash()]
        );
    }

    #[test]
    fn a_held_lane_is_skipped_until_released() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let held_lane = (signer.address(), U256::from(41));
        let rich: Vec<_> = (0..3)
            .map(|sequence| {
                valid_pool_transaction(signed_channel_tx(&signer, U256::from(41), sequence, 1_000))
            })
            .collect();
        let poor = valid_pool_transaction(signed_channel_tx(&signer, U256::from(42), 0, 100));
        let rich_hashes: Vec<_> = rich.iter().map(|tx| *tx.hash()).collect();
        let poor_hash = *poor.hash();
        for transaction in rich {
            pool.insert_validated(transaction, 0).unwrap();
        }
        pool.insert_validated(poor, 0).unwrap();

        let mut best = pool.best_transactions(BaseOrdering::coinbase_tip(), 0, false, None);
        assert_eq!(best.next().map(|tx| *tx.hash()), Some(rich_hashes[0]));
        // Holding the lane after its head was pulled leaves the rest of it
        // alone: the other lane is offered instead of the lane's next member.
        best.hold_lane(&held_lane);
        assert_eq!(best.next().map(|tx| *tx.hash()), Some(poor_hash));
        assert!(best.next().is_none());
        // Releasing picks the lane up where it stopped, in order.
        best.release_lane(&held_lane);
        assert_eq!(
            best.map(|tx| *tx.hash()).collect::<Vec<_>>(),
            vec![rich_hashes[1], rich_hashes[2]]
        );
    }

    #[test]
    fn best_transactions_uses_effective_tip_across_sidecar_lanes() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();

        let low_tip_high_cap =
            valid_pool_transaction(signed_channel_tx_with_tip(&signer, U256::from(31), 0, 1, 100));
        let high_tip_lower_cap =
            valid_pool_transaction(signed_channel_tx_with_tip(&signer, U256::from(32), 0, 50, 50));
        let high_tip_hash = *high_tip_lower_cap.hash();

        pool.insert_validated(low_tip_high_cap, 0).unwrap();
        pool.insert_validated(high_tip_lower_cap, 0).unwrap();

        let mut best = pool.best_transactions(BaseOrdering::coinbase_tip(), 10, false, None);
        assert_eq!(best.next().map(|transaction| *transaction.hash()), Some(high_tip_hash));
    }

    #[test]
    fn equal_priority_prefers_earlier_submission_timestamp_across_sidecar_lanes() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let signer = signer();
        let now = Instant::now();

        let older = valid_pool_transaction_at(
            signed_channel_tx_with_tip(&signer, U256::from(41), 0, 10, 100),
            now,
        );
        let older_hash = *older.hash();
        let newer = valid_pool_transaction_at(
            signed_channel_tx_with_tip(&signer, U256::from(42), 0, 10, 100),
            now + std::time::Duration::from_secs(1),
        );

        pool.insert_validated(older, 0).unwrap();
        pool.insert_validated(newer, 0).unwrap();

        let mut best = pool.best_transactions(BaseOrdering::coinbase_tip(), 10, false, None);
        assert_eq!(best.next().map(|transaction| *transaction.hash()), Some(older_hash));
    }

    #[test]
    fn sender_slot_cap_counts_fresh_lane_heads() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default())
            .with_limits(SidecarLimits { max_account_slots: 2, ..SidecarLimits::unlimited() });
        let signer = signer();
        for nonce_key in 1..=2 {
            let queued = signed_channel_tx(&signer, U256::from(nonce_key), 1, 1_000);
            pool.insert_validated(valid_pool_transaction(queued), 0).unwrap();
        }

        let over_cap = signed_channel_tx(&signer, U256::from(3), 1, 1_000);
        let error = pool.insert_validated(valid_pool_transaction(over_cap), 0).unwrap_err();
        assert!(matches!(error.kind, PoolErrorKind::SpammerExceededCapacity(_)));
        let fresh_lane_head = signed_channel_tx(&signer, U256::from(3), 0, 1_000);
        let error = pool.insert_validated(valid_pool_transaction(fresh_lane_head), 0).unwrap_err();
        assert!(matches!(error.kind, PoolErrorKind::SpammerExceededCapacity(_)));

        let gap_filling_head = signed_channel_tx(&signer, U256::from(1), 0, 1_000);
        pool.insert_validated(valid_pool_transaction(gap_filling_head), 0).unwrap();
        let replacement = signed_channel_tx(&signer, U256::from(1), 1, 2_000);
        let outcome = pool.insert_validated(valid_pool_transaction(replacement), 0).unwrap();
        assert!(outcome.replaced.is_some());
    }

    #[test]
    fn sender_slot_cap_admits_one_lane_head_past_the_cap() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default())
            .with_limits(SidecarLimits { max_account_slots: 2, ..SidecarLimits::unlimited() });
        let signer = signer();
        for nonce_key in 1..=2 {
            let queued = signed_channel_tx(&signer, U256::from(nonce_key), 1, 1_000);
            pool.insert_validated(valid_pool_transaction(queued), 0).unwrap();
        }

        let first_head = signed_channel_tx(&signer, U256::from(1), 0, 1_000);
        pool.insert_validated(valid_pool_transaction(first_head), 0).unwrap();
        let second_head = signed_channel_tx(&signer, U256::from(2), 0, 1_000);
        let error = pool.insert_validated(valid_pool_transaction(second_head), 0).unwrap_err();
        assert!(matches!(error.kind, PoolErrorKind::SpammerExceededCapacity(_)));
        assert_eq!(pool.len(), 3);
    }

    #[test]
    fn slots_are_released_when_a_cursor_advance_discards_transactions() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default())
            .with_limits(SidecarLimits { max_account_slots: 2, ..SidecarLimits::unlimited() });
        let signer = signer();
        let nonce_key = U256::from(1);
        for sequence in 0..2 {
            let transaction = signed_channel_tx(&signer, nonce_key, sequence, 1_000);
            pool.insert_validated(valid_pool_transaction(transaction), 0).unwrap();
        }

        let update = pool.advance_lane_nonce((signer.address(), nonce_key), 2);
        assert_eq!(update.discarded.len(), 2);

        for sequence in 2..4 {
            let transaction = signed_channel_tx(&signer, nonce_key, sequence, 1_000);
            pool.insert_validated(valid_pool_transaction(transaction), 2).unwrap();
        }
    }

    #[test]
    fn eviction_ranks_a_lane_by_its_cheapest_member_and_takes_its_tail() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let lane_signer = signer();
        let cheap_head =
            valid_pool_transaction(signed_channel_tx(&lane_signer, U256::from(1), 0, 50));
        let cheap_head_hash = *cheap_head.hash();
        let rich_tail =
            valid_pool_transaction(signed_channel_tx(&lane_signer, U256::from(1), 1, 5_000));
        let rich_tail_hash = *rich_tail.hash();
        let other = valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 1_000));
        let other_hash = *other.hash();
        pool.insert_validated(cheap_head, 0).unwrap();
        pool.insert_validated(rich_tail, 0).unwrap();
        pool.insert_validated(other, 0).unwrap();

        let evicted: Vec<_> =
            pool.evict_over_capacity().iter().map(|transaction| *transaction.hash()).collect();

        assert_eq!(evicted, vec![rich_tail_hash]);
        assert!(pool.contains(&cheap_head_hash), "eviction never opens a gap");
        assert!(pool.contains(&other_hash));
        assert!(pool.evict_over_capacity().is_empty());
    }

    #[test]
    fn a_lanes_eviction_seniority_dates_from_its_bottleneck_bid() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let now = Instant::now();
        let lane_signer = signer();

        // A high-bid tail lands first; a same-bid standalone candidate arrives
        // next; the lane's low-bid head, which gates the tail, arrives last.
        // The builder picks the standalone before the lane's tail, so the
        // lane, whose bottleneck bid is the newest, must evict its tail first.
        let rich_tail = valid_pool_transaction_at(
            signed_channel_tx(&lane_signer, U256::from(1), 1, 5_000),
            now,
        );
        let rich_tail_hash = *rich_tail.hash();
        let honest = valid_pool_transaction_at(
            signed_channel_tx(&signer(), U256::from(1), 0, 100),
            now + std::time::Duration::from_secs(1),
        );
        let honest_hash = *honest.hash();
        let cheap_head = valid_pool_transaction_at(
            signed_channel_tx(&lane_signer, U256::from(1), 0, 100),
            now + std::time::Duration::from_secs(2),
        );
        let cheap_head_hash = *cheap_head.hash();
        pool.insert_validated(rich_tail, 0).unwrap();
        pool.insert_validated(honest, 0).unwrap();
        pool.insert_validated(cheap_head, 0).unwrap();

        let evicted: Vec<_> =
            pool.evict_over_capacity().iter().map(|transaction| *transaction.hash()).collect();

        assert_eq!(evicted, vec![rich_tail_hash]);
        assert!(pool.contains(&honest_hash), "an equal bid that arrived earlier survives");
        assert!(pool.contains(&cheap_head_hash), "eviction never opens a gap");
    }

    #[test]
    fn a_lane_whose_tail_holds_its_own_bottleneck_keeps_the_tails_seniority() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let now = Instant::now();
        let lane_signer = signer();

        // The tail, not the dearer head, sets the lane's bid, and it arrived
        // before the equally cheap standalone candidate. The lane dates from
        // when its bottleneck bid arrived — with the tail — so it outranks the
        // newer standalone and survives the capacity eviction.
        let head = valid_pool_transaction_at(
            signed_channel_tx(&lane_signer, U256::from(1), 0, 5_000),
            now,
        );
        let head_hash = *head.hash();
        let tail = valid_pool_transaction_at(
            signed_channel_tx(&lane_signer, U256::from(1), 1, 100),
            now + std::time::Duration::from_secs(1),
        );
        let tail_hash = *tail.hash();
        let other = valid_pool_transaction_at(
            signed_channel_tx(&signer(), U256::from(1), 0, 100),
            now + std::time::Duration::from_secs(2),
        );
        let other_hash = *other.hash();
        pool.insert_validated(head, 0).unwrap();
        pool.insert_validated(tail, 0).unwrap();
        pool.insert_validated(other, 0).unwrap();

        let evicted: Vec<_> =
            pool.evict_over_capacity().iter().map(|transaction| *transaction.hash()).collect();

        assert_eq!(evicted, vec![other_hash]);
        assert!(pool.contains(&tail_hash), "a lane older than the victim survives");
        assert!(pool.contains(&head_hash), "eviction never opens a gap");
    }

    #[rstest::rstest]
    #[case::identical_bid(100, 500, None, true)]
    #[case::higher_bid(200, 600, None, false)]
    #[case::shared_cap_only(200, 500, None, true)]
    #[case::shared_tip_only(100, 600, None, true)]
    #[case::split_minima(200, 300, None, true)]
    #[case::run_sets_cap(100, 500, Some(300), true)]
    #[case::run_holds_shared_cap(200, 500, Some(300), false)]
    #[case::run_matches_bid(100, 500, Some(500), true)]
    fn late_head_seniority_after_tail_eviction(
        #[case] head_tip: u128,
        #[case] head_cap: u128,
        #[case] run_cap: Option<u128>,
        #[case] evict_lane: bool,
    ) {
        let mut pool = capped_pool(2);
        let now = Instant::now();
        let sender = signer();
        let key = U256::from(1);
        let run_bid =
            run_cap.map(|cap| Bid::of(&signed_channel_tx_with_tip(&sender, key, 0, 100, cap)));
        let first = u64::from(run_bid.is_some());
        let cursor = LaneCursor { state_nonce: 0, next_nonce: first, run_bid };
        let tail = valid_pool_transaction_at(
            signed_channel_tx_with_tip(&sender, key, first + 1, 100, 500),
            now,
        );
        let other = valid_pool_transaction_at(
            signed_channel_tx_with_tip(&signer(), key, 0, 100, 500),
            now + std::time::Duration::from_secs(1),
        );
        let head = valid_pool_transaction_at(
            signed_channel_tx_with_tip(&sender, key, first, head_tip, head_cap),
            now + std::time::Duration::from_secs(2),
        );
        // A cheaper last nonce is evicted first, so the remaining prefix must
        // be ranked afresh against the standalone transaction's tip of 100.
        // A head tying the tail on one component alone still dates the lane:
        // which component ranks it changes with the base fee.
        let last = valid_pool_transaction_at(
            signed_channel_tx(&sender, key, first + 2, 50),
            now + std::time::Duration::from_secs(3),
        );
        let expected = [*last.hash(), if evict_lane { *tail.hash() } else { *other.hash() }];
        pool.insert_validated_at(tail, cursor, |_| Ok(())).unwrap();
        pool.insert_validated(other, 0).unwrap();
        pool.insert_validated_at(head, cursor, |_| Ok(())).unwrap();
        pool.insert_validated_at(last, cursor, |_| Ok(())).unwrap();

        assert_eq!(evicted_hashes(&mut pool), expected);
    }

    #[test]
    fn backed_head_matching_only_tip_and_fee_cap_dates_the_lane() {
        let mut pool = capped_pool(2);
        let sender = signer();
        let key = U256::from(1);
        let now = Instant::now();
        let tail =
            valid_pool_transaction_at(signed_channel_tx_with_tip(&sender, key, 1, 100, 500), now);
        let other = valid_pool_transaction_at(
            signed_channel_tx_with_tip(&signer(), key, 0, 100, 500),
            now + std::time::Duration::from_secs(1),
        );
        let tail_hash = *tail.hash();
        let other_hash = *other.hash();
        // Once backed, the head also tips 100 per gas, but that tip is not
        // limited by the fee cap, unlike the tail's priority fee. The builder
        // still picks the earlier standalone before the head at that tip, so
        // the lane dates from its head.
        let head = valid_pool_transaction_at(
            signed_coinbase_tip_tx(&sender, key, 0, 5_000_000, 0, 500),
            now + std::time::Duration::from_secs(2),
        );
        let head_hash = *head.hash();
        pool.insert_validated(tail, 0).unwrap();
        pool.insert_validated(other, 0).unwrap();
        pool.insert_validated(head, 0).unwrap();
        pool.apply_balance_updates([(sender.address(), U256::MAX)]);

        let built: Vec<_> = pool
            .best_transactions(BaseOrdering::coinbase_tip(), 0, false, None)
            .map(|transaction| *transaction.hash())
            .collect();
        assert_eq!(built, [other_hash, head_hash, tail_hash]);
        assert_eq!(evicted_hashes(&mut pool), [tail_hash]);
    }

    #[rstest::rstest]
    #[case::one_more_wei_of_fee_cap(100, 501, 0)]
    #[case::higher_tip_capped_by_the_base_fee(200, 500, 450)]
    fn a_late_head_tying_its_tail_on_the_ranking_component_dates_the_lane(
        #[case] head_tip: u128,
        #[case] head_cap: u128,
        #[case] base_fee: u64,
    ) {
        let mut pool = capped_pool(2);
        pool.set_base_fee(base_fee);
        let now = Instant::now();
        let lane_signer = signer();
        let key = U256::from(1);

        // The late head differs from its older tail and from the standalone
        // on a bid component the builder does not rank by at this base fee,
        // and ties them on the one it does. The builder breaks that tie by
        // arrival, so it picks the earlier standalone before the head, and
        // the lane's tail is its last pick.
        let tail = valid_pool_transaction_at(
            signed_channel_tx_with_tip(&lane_signer, key, 1, 100, 500),
            now,
        );
        let tail_hash = *tail.hash();
        let standalone = valid_pool_transaction_at(
            signed_channel_tx_with_tip(&signer(), key, 0, 100, 500),
            now + std::time::Duration::from_secs(1),
        );
        let standalone_hash = *standalone.hash();
        let head = valid_pool_transaction_at(
            signed_channel_tx_with_tip(&lane_signer, key, 0, head_tip, head_cap),
            now + std::time::Duration::from_secs(2),
        );
        let head_hash = *head.hash();
        pool.insert_validated(tail, 0).unwrap();
        pool.insert_validated(standalone, 0).unwrap();
        pool.insert_validated(head, 0).unwrap();

        let built: Vec<_> = pool
            .best_transactions(BaseOrdering::coinbase_tip(), base_fee, false, None)
            .map(|transaction| *transaction.hash())
            .collect();
        assert_eq!(built, [standalone_hash, head_hash, tail_hash]);
        assert_eq!(evicted_hashes(&mut pool), [tail_hash]);
    }

    #[test]
    fn a_late_equal_bid_tail_never_outranks_an_earlier_standalone() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let now = Instant::now();
        let lane_signer = signer();

        // The lane's cheap head, a standalone of equal bid, and the lane's
        // tail of that same bid all arrive in that order. Dating the lane from
        // the head would rank its tail senior to the standalone, which arrived
        // before it; the tail is the newest equal-bid candidate and evicts.
        let cheap_head =
            valid_pool_transaction_at(signed_channel_tx(&lane_signer, U256::from(1), 0, 100), now);
        let cheap_head_hash = *cheap_head.hash();
        let standalone = valid_pool_transaction_at(
            signed_channel_tx(&signer(), U256::from(1), 0, 100),
            now + std::time::Duration::from_secs(1),
        );
        let standalone_hash = *standalone.hash();
        let equal_bid_tail = valid_pool_transaction_at(
            signed_channel_tx(&lane_signer, U256::from(1), 1, 100),
            now + std::time::Duration::from_secs(2),
        );
        let equal_bid_tail_hash = *equal_bid_tail.hash();
        pool.insert_validated(cheap_head, 0).unwrap();
        pool.insert_validated(standalone, 0).unwrap();
        pool.insert_validated(equal_bid_tail, 0).unwrap();

        let evicted: Vec<_> =
            pool.evict_over_capacity().iter().map(|transaction| *transaction.hash()).collect();

        assert_eq!(evicted, vec![equal_bid_tail_hash]);
        assert!(pool.contains(&standalone_hash), "an equal bid that arrived earlier survives");
        assert!(pool.contains(&cheap_head_hash), "eviction never opens a gap");
    }

    #[test]
    fn full_sidecar_of_queued_spam_still_admits_a_cheaper_pending_head() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let spam: Vec<_> = (0..2)
            .map(|_| {
                let gapped = valid_pool_transaction(signed_channel_tx(
                    &signer(),
                    U256::from(1),
                    1,
                    1_000_000,
                ));
                let hash = *gapped.hash();
                pool.insert_validated(gapped, 0).unwrap();
                hash
            })
            .collect();
        assert_eq!(pool.pending_and_queued_txn_count(), (0, 2));
        let honest = valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 100));
        let honest_hash = *honest.hash();
        pool.insert_validated(honest, 0).unwrap();

        let evicted: Vec<_> =
            pool.evict_over_capacity().iter().map(|transaction| *transaction.hash()).collect();

        assert_eq!(evicted.len(), 1);
        assert!(spam.contains(&evicted[0]), "a queued transaction is evicted first");
        assert!(pool.contains(&honest_hash), "the pending head survives");
    }

    fn capped_pool(capacity: usize) -> TwoDNoncePool<BasePooledTransaction> {
        TwoDNoncePool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(capacity, usize::MAX),
            ..SidecarLimits::unlimited()
        })
    }

    fn evicted_hashes(pool: &mut TwoDNoncePool<BasePooledTransaction>) -> Vec<TxHash> {
        pool.evict_over_capacity().iter().map(|transaction| *transaction.hash()).collect()
    }

    #[test]
    fn filling_a_gap_ranks_the_lane_tail_as_pending() {
        let mut pool = capped_pool(2);
        let lane_signer = signer();
        let gapped =
            valid_pool_transaction(signed_channel_tx(&lane_signer, U256::from(1), 1, 1_000_000));
        let gapped_hash = *gapped.hash();
        let cheap = valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 100));
        let cheap_hash = *cheap.hash();
        pool.insert_validated(gapped, 0).unwrap();
        pool.insert_validated(cheap, 0).unwrap();
        pool.insert_validated(
            valid_pool_transaction(signed_channel_tx(&lane_signer, U256::from(1), 0, 2_000)),
            0,
        )
        .unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![cheap_hash]);
        assert!(pool.contains(&gapped_hash));
    }

    #[test]
    fn moving_a_cursor_behind_a_gap_ranks_the_lane_tail_as_queued() {
        let mut pool = capped_pool(2);
        let lane_signer = signer();
        let rich =
            valid_pool_transaction(signed_channel_tx(&lane_signer, U256::from(1), 5, 1_000_000));
        let rich_hash = *rich.hash();
        pool.insert_validated(rich, 5).unwrap();
        pool.set_lane_nonce((lane_signer.address(), U256::from(1)), 4);
        let cheap = valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 100));
        let cheap_hash = *cheap.hash();
        pool.insert_validated(cheap, 0).unwrap();
        pool.insert_validated(
            valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 200)),
            0,
        )
        .unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![rich_hash]);
        assert!(pool.contains(&cheap_hash));
    }

    #[test]
    fn evicting_a_lane_tail_exposes_the_next_one() {
        let mut pool = capped_pool(0);
        let lane_signer = signer();
        let head = valid_pool_transaction(signed_channel_tx(&lane_signer, U256::from(1), 0, 100));
        let head_hash = *head.hash();
        let tail = valid_pool_transaction(signed_channel_tx(&lane_signer, U256::from(1), 1, 100));
        let tail_hash = *tail.hash();
        pool.insert_validated(head, 0).unwrap();
        pool.insert_validated(tail, 0).unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![tail_hash, head_hash]);
        assert_eq!(pool.pending_and_queued_txn_count(), (0, 0));
    }

    #[test]
    fn lanes_with_unexecutable_heads_cannot_push_out_executable_lanes() {
        const FEE_FLOOR: u128 = 7;
        let mut pool = capped_pool(4);
        let mut spam = Vec::new();
        for _ in 0..2 {
            let attacker = signer();
            for (nonce, fee) in [(0, FEE_FLOOR), (1, 1_000_000)] {
                let transaction =
                    valid_pool_transaction(signed_channel_tx(&attacker, U256::from(1), nonce, fee));
                spam.push(*transaction.hash());
                pool.insert_validated(transaction, 0).unwrap();
            }
        }

        let mut honest = Vec::new();
        for _ in 0..4 {
            let transaction =
                valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 1_000));
            honest.push(*transaction.hash());
            pool.insert_validated(transaction, 0).unwrap();
            for evicted in evicted_hashes(&mut pool) {
                assert!(spam.contains(&evicted), "only spam is evicted");
            }
        }

        assert!(honest.iter().all(|hash| pool.contains(hash)));
        assert!(spam.iter().all(|hash| !pool.contains(hash)));
    }

    #[test]
    fn large_descendants_behind_an_unexecutable_head_are_evicted_first() {
        let attacker = signer();
        let spam: Vec<_> = (0..4)
            .map(|nonce| {
                let (fee, metadata) =
                    if nonce == 0 { (7, Bytes::new()) } else { (1_000_000, vec![0; 4_096].into()) };
                valid_pool_transaction(sign_tx(
                    &attacker,
                    TxBase {
                        chain_id: test_chain_id(),
                        nonce_key: U256::from(1),
                        nonce_sequence: nonce,
                        max_priority_fee_per_gas: fee,
                        max_fee_per_gas: fee,
                        gas_limit: 50_000,
                        metadata,
                        ..Default::default()
                    },
                ))
            })
            .collect();
        let spam_size: usize = spam.iter().map(|transaction| transaction.transaction.size()).sum();
        let tail_hash = *spam[3].hash();
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(usize::MAX, spam_size),
            ..SidecarLimits::unlimited()
        });
        for transaction in spam {
            pool.insert_validated(transaction, 0).unwrap();
        }
        let honest = valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 1_000));
        let honest_hash = *honest.hash();
        pool.insert_validated(honest, 0).unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![tail_hash]);
        assert!(pool.contains(&honest_hash));
    }

    #[test]
    fn lanes_below_the_base_fee_rank_with_gapped_lanes() {
        let mut pool = capped_pool(2);
        pool.set_base_fee(1_000);
        let underpriced =
            valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 500));
        let underpriced_hash = *underpriced.hash();
        let gapped = valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 1, 2_000));
        let gapped_hash = *gapped.hash();
        let honest = valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 1_000));
        let honest_hash = *honest.hash();
        for transaction in [underpriced, gapped, honest] {
            pool.insert_validated(transaction, 0).unwrap();
        }

        assert_eq!(evicted_hashes(&mut pool), vec![underpriced_hash]);
        assert!(pool.contains(&gapped_hash) && pool.contains(&honest_hash));
    }

    #[test]
    fn base_fee_changes_re_rank_lanes_and_nonce_free_transactions() {
        let mut pool = capped_pool(0);
        let lane = valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 0, 500));
        let lane_hash = *lane.hash();
        let gapped = valid_pool_transaction(signed_channel_tx(&signer(), U256::from(1), 1, 2_000));
        let gapped_hash = *gapped.hash();
        let nonce_free = valid_pool_transaction(signed_nonce_free_tx(&signer(), 1, 0, 600));
        let nonce_free_hash = *nonce_free.hash();
        for transaction in [lane, gapped, nonce_free] {
            pool.insert_validated(transaction, 0).unwrap();
        }

        // Both cheap candidates drop below the base fee, then only the lane stays there.
        pool.set_base_fee(1_000);
        pool.set_base_fee(550);

        assert_eq!(evicted_hashes(&mut pool), vec![lane_hash, gapped_hash, nonce_free_hash]);
        assert!(pool.eviction_order.is_empty());
    }

    #[test]
    fn nonce_free_eviction_follows_replacement_and_removal() {
        let mut pool = capped_pool(0);
        let signer = signer();
        let replaced = valid_pool_transaction(signed_nonce_free_tx(&signer, 1, 100, 100));
        let replacement = valid_pool_transaction(signed_nonce_free_tx(&signer, 1, 5_000, 5_000));
        let replacement_hash = *replacement.hash();
        let removed = valid_pool_transaction(signed_nonce_free_tx(&signer, 2, 200, 200));
        let removed_hash = *removed.hash();
        let cheapest = valid_pool_transaction(signed_nonce_free_tx(&signer, 3, 300, 300));
        let cheapest_hash = *cheapest.hash();
        let richest = valid_pool_transaction(signed_nonce_free_tx(&signer, 4, 9_000, 9_000));
        let richest_hash = *richest.hash();
        for transaction in [replaced, replacement, removed, cheapest, richest] {
            pool.insert_validated(transaction, 0).unwrap();
        }
        assert_eq!(pool.remove_transactions(&[removed_hash]).len(), 1);

        assert_eq!(evicted_hashes(&mut pool), vec![cheapest_hash, replacement_hash, richest_hash]);
    }

    #[test]
    fn nonce_free_replacement_after_a_base_fee_change_leaves_no_stale_candidate() {
        let mut pool = capped_pool(0);
        let signer = signer();
        let replaced = valid_pool_transaction(signed_nonce_free_tx(&signer, 1, 0, 600));
        let underpriced = valid_pool_transaction(signed_nonce_free_tx(&signer, 2, 0, 800));
        let underpriced_hash = *underpriced.hash();
        pool.insert_validated(replaced, 0).unwrap();
        pool.insert_validated(underpriced, 0).unwrap();

        // The replaced transaction drops below the base fee before it is replaced.
        pool.set_base_fee(1_000);
        let replacement = valid_pool_transaction(signed_nonce_free_tx(&signer, 1, 5_000, 5_000));
        let replacement_hash = *replacement.hash();
        pool.insert_validated(replacement, 0).unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![underpriced_hash, replacement_hash]);
        assert!(pool.eviction_order.is_empty() && pool.nonce_free_candidates.is_empty());
    }

    /// A transaction that pays `coinbase_tip` to the fee vault.
    fn signed_coinbase_tip_tx(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce_sequence: u64,
        coinbase_tip: u64,
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        sign_tx(
            signer,
            TxBase {
                chain_id: test_chain_id(),
                nonce_key,
                nonce_sequence,
                valid_before: 1,
                max_priority_fee_per_gas,
                max_fee_per_gas,
                gas_limit: 50_000,
                calls: vec![vec![Call {
                    to: Predeploys::SEQUENCER_FEE_VAULT,
                    value: U256::from(coinbase_tip),
                    data: Bytes::new(),
                }]],
                ..Default::default()
            },
        )
    }

    #[test]
    fn executable_candidates_are_evicted_by_tip_not_fee_cap() {
        let mut pool = capped_pool(1);
        pool.set_base_fee(10);
        let inflated_cap =
            valid_pool_transaction(signed_channel_tx_with_tip(&signer(), U256::from(1), 0, 0, 100));
        let inflated_cap_hash = *inflated_cap.hash();
        let tipping =
            valid_pool_transaction(signed_channel_tx_with_tip(&signer(), U256::from(1), 0, 1, 50));
        let tipping_hash = *tipping.hash();
        pool.insert_validated(inflated_cap, 0).unwrap();
        pool.insert_validated(tipping, 0).unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![inflated_cap_hash]);
        assert!(pool.contains(&tipping_hash));
    }

    #[test]
    fn a_priority_fee_ranks_by_what_the_fee_cap_leaves_over_the_base_fee() {
        let mut pool = capped_pool(1);
        pool.set_base_fee(10);
        let thin_cap = valid_pool_transaction(signed_nonce_free_tx(&signer(), 1, 1_000, 11));
        let thin_cap_hash = *thin_cap.hash();
        let tipping = valid_pool_transaction(signed_nonce_free_tx(&signer(), 1, 5, 100));
        let tipping_hash = *tipping.hash();
        pool.insert_validated(thin_cap, 0).unwrap();
        pool.insert_validated(tipping, 0).unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![thin_cap_hash]);
        assert!(pool.contains(&tipping_hash));
    }

    #[test]
    fn at_an_equal_tip_eviction_drops_the_candidate_with_more_predicates() {
        let (mut pool, more, fewer) = equal_bids_with_more_predicates_first(5, 100);

        assert_eq!(evicted_hashes(&mut pool), vec![more]);
        assert!(pool.contains(&fewer));
    }

    #[test]
    fn at_an_equal_fee_cap_eviction_drops_the_candidate_with_more_predicates() {
        let (mut pool, more, fewer) = equal_bids_with_more_predicates_first(100, 15);

        assert_eq!(evicted_hashes(&mut pool), vec![more]);
        assert!(pool.contains(&fewer));
    }

    /// Eviction ranks by the default ordering's bid whatever ordering the
    /// builder runs: under the FIFO timestamp ordering the builder picks the
    /// older candidate first, yet at an equal bid eviction still drops it.
    #[test]
    fn eviction_breaks_equal_bids_by_predicates_under_timestamp_ordering_too() {
        let (mut pool, more, fewer) = equal_bids_with_more_predicates_first(5, 100);

        let picked: Vec<_> = pool
            .best_transactions(BaseOrdering::timestamp(), 10, false, None)
            .map(|tx| *tx.hash())
            .collect();
        assert_eq!(picked, vec![more, fewer]);
        assert_eq!(evicted_hashes(&mut pool), vec![more]);
    }

    /// A capacity-1 pool at base fee 10 holding two validity transactions at
    /// the same bid, with predicates that can all hold: one with two predicates
    /// received first, then one with one predicate. Returns the pool and their
    /// hashes, the two-predicate one first. A 5-of-100 bid ranks by its tip and
    /// a 100-of-15 bid by what its fee cap leaves over the base fee.
    fn equal_bids_with_more_predicates_first(
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> (TwoDNoncePool<BasePooledTransaction>, TxHash, TxHash) {
        let mut pool = capped_pool(1);
        pool.set_base_fee(10);
        let empty_balance = |address: Address| ValidityPredicate::Balance {
            address,
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };
        let candidate =
            |predicates: Vec<ValidityPredicate>, received_at: u128, timestamp: Instant| {
                let signed =
                    signed_nonce_free_tx(&signer(), 1, max_priority_fee_per_gas, max_fee_per_gas);
                let transaction = BasePooledTransaction::new_with_received_at(
                    signed.clone_into_consensus(),
                    signed.encoded_length(),
                    received_at,
                )
                .with_validity_predicates(predicates);
                valid_pool_transaction_at(transaction, timestamp)
            };
        let received = Instant::now();
        let more = candidate(
            vec![empty_balance(Address::ZERO), empty_balance(Address::with_last_byte(1))],
            1_000,
            received,
        );
        let fewer =
            candidate(vec![empty_balance(Address::ZERO)], 2_000, received + Duration::from_secs(1));
        let (more_hash, fewer_hash) = (*more.hash(), *fewer.hash());
        pool.insert_validated(more, 0).unwrap();
        pool.insert_validated(fewer, 0).unwrap();
        (pool, more_hash, fewer_hash)
    }

    #[test]
    fn a_base_fee_change_can_flip_the_eviction_order() {
        let mut pool = capped_pool(0);
        let high_cap = valid_pool_transaction(signed_nonce_free_tx(&signer(), 1, 2, 100));
        let high_cap_hash = *high_cap.hash();
        let low_cap = valid_pool_transaction(signed_nonce_free_tx(&signer(), 1, 5, 12));
        let low_cap_hash = *low_cap.hash();
        pool.insert_validated(high_cap, 0).unwrap();
        pool.insert_validated(low_cap, 0).unwrap();

        // At 9 the low cap tips 3 and the high cap 2; at 11 the low cap tips 1.
        pool.set_base_fee(9);
        assert_eq!(pool.eviction_candidate(), Some(high_cap_hash));
        pool.set_base_fee(11);
        assert_eq!(evicted_hashes(&mut pool), vec![low_cap_hash, high_cap_hash]);
    }

    #[test]
    fn a_coinbase_tip_ranks_a_candidate_only_while_its_balance_backs_it() {
        let mut pool = capped_pool(1);
        let tipper = signer();
        // 100 per gas once backed, nothing before.
        let coinbase = valid_pool_transaction(signed_coinbase_tip_tx(
            &tipper,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            5_000_000,
            0,
            1_000,
        ));
        let coinbase_hash = *coinbase.hash();
        let cost = *coinbase.transaction.cost();
        let priority = valid_pool_transaction(signed_nonce_free_tx(&signer(), 1, 10, 1_000));
        let priority_hash = *priority.hash();
        pool.insert_validated(coinbase, 0).unwrap();
        pool.insert_validated(priority, 0).unwrap();
        assert_eq!(pool.eviction_candidate(), Some(coinbase_hash));

        pool.apply_balance_updates([(tipper.address(), cost)]);

        assert_eq!(evicted_hashes(&mut pool), vec![priority_hash]);
        assert!(pool.contains(&coinbase_hash));
    }

    #[test]
    fn replacing_a_senders_only_transaction_keeps_its_known_balance() {
        let mut pool = capped_pool(1);
        let tipper = signer();
        // Same replay id: 100 per gas from the coinbase tip once backed, plus
        // a priority fee of 0, then 10.
        let original = valid_pool_transaction(signed_coinbase_tip_tx(
            &tipper,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            5_000_000,
            0,
            1_000,
        ));
        let replacement = valid_pool_transaction(signed_coinbase_tip_tx(
            &tipper,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            5_000_000,
            10,
            1_250,
        ));
        let replacement_hash = *replacement.hash();
        let balance = *replacement.transaction.cost();
        let priority = valid_pool_transaction(signed_nonce_free_tx(&signer(), 1, 50, 1_000));
        let priority_hash = *priority.hash();
        pool.insert_validated(original, 0).unwrap();
        pool.apply_balance_updates([(tipper.address(), balance)]);

        // A balance update lands while the replacement is being validated.
        let balance_epoch = pool.balance_epoch();
        pool.apply_balance_updates([(tipper.address(), balance)]);
        assert!(pool.insert_validated(replacement, 0).unwrap().replaced.is_some());
        pool.record_validated_balance(tipper.address(), balance, balance_epoch);
        pool.insert_validated(priority, 0).unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![priority_hash]);
        assert!(pool.contains(&replacement_hash));
    }

    #[test]
    fn rolling_back_a_replacement_keeps_the_senders_known_balance() {
        for nonce_key in [TxBaseConstants::NONCE_KEY_MAX, U256::from(1)] {
            let mut pool = capped_pool(1);
            let tipper = signer();
            // Same slot: 100 per gas from the coinbase tip once backed, plus a
            // priority fee of 0, then 10.
            let original = valid_pool_transaction(signed_coinbase_tip_tx(
                &tipper, nonce_key, 0, 5_000_000, 0, 1_000,
            ));
            let original_hash = *original.hash();
            let replacement = valid_pool_transaction(signed_coinbase_tip_tx(
                &tipper, nonce_key, 0, 5_000_000, 10, 1_250,
            ));
            let replacement_hash = *replacement.hash();
            let balance = *replacement.transaction.cost();
            let priority = valid_pool_transaction(signed_nonce_free_tx(&signer(), 1, 50, 1_000));
            let priority_hash = *priority.hash();
            pool.insert_validated(original, 0).unwrap();
            pool.apply_balance_updates([(tipper.address(), balance)]);

            // A balance update lands while the replacement is being validated,
            // and a post-insert check then rejects the replacement.
            let balance_epoch = pool.balance_epoch();
            pool.apply_balance_updates([(tipper.address(), balance)]);
            let outcome = pool.insert_validated(replacement, 0).unwrap();
            pool.record_validated_balance(tipper.address(), balance, balance_epoch);
            let removed = pool.roll_back_insert(&outcome, LaneCursor::at(0));
            pool.insert_validated(priority, 0).unwrap();

            assert_eq!(removed.map(|removed| *removed.hash()), Some(replacement_hash));
            assert_eq!(evicted_hashes(&mut pool), vec![priority_hash]);
            assert!(pool.contains(&original_hash));
            assert!(!pool.contains(&replacement_hash));
        }
    }

    #[test]
    fn a_lane_is_re_ranked_when_its_coinbase_tip_backing_changes() {
        let mut pool = capped_pool(2);
        let tipper = signer();
        let channel = U256::from(1);
        // 100 per gas once backed, nothing before; the member behind it tips 50.
        let head = valid_pool_transaction(signed_coinbase_tip_tx(
            &tipper, channel, 0, 5_000_000, 0, 1_000,
        ));
        let tail =
            valid_pool_transaction(signed_channel_tx_with_tip(&tipper, channel, 1, 50, 1_000));
        let lane_hashes = [*head.hash(), *tail.hash()];
        let cost = *head.transaction.cost() + *tail.transaction.cost();
        let priority = valid_pool_transaction(signed_nonce_free_tx(&signer(), 1, 10, 1_000));
        let priority_hash = *priority.hash();
        pool.insert_validated(head, 0).unwrap();
        pool.insert_validated(tail, 0).unwrap();
        pool.insert_validated(priority, 0).unwrap();
        assert_eq!(pool.eviction_candidate(), Some(lane_hashes[1]));

        // The lane now bids 50, its tail's tip, the lowest of its members.
        pool.apply_balance_updates([(tipper.address(), cost)]);

        assert_eq!(evicted_hashes(&mut pool), vec![priority_hash]);
        assert!(lane_hashes.iter().all(|hash| pool.contains(hash)));
    }

    #[test]
    fn eviction_order_is_the_reverse_of_the_build_order() {
        let tipper = signer();
        let now = Instant::now();
        let transactions: Vec<_> = [
            (0, 0, 100),
            (0, 1, 50),
            (0, 1_000, 12),
            (0, 5, 13),
            (0, 3, 1_000),
            (0, 7, 20),
            (2_500_000, 0, 30),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (coinbase_tip, priority_fee, fee_cap))| {
            let transaction = if coinbase_tip == 0 {
                signed_nonce_free_tx(&signer(), 1, priority_fee, fee_cap)
            } else {
                signed_coinbase_tip_tx(
                    &tipper,
                    TxBaseConstants::NONCE_KEY_MAX,
                    0,
                    coinbase_tip,
                    priority_fee,
                    fee_cap,
                )
            };
            (transaction, now + std::time::Duration::from_secs(index as u64))
        })
        .collect();

        for base_fee in [0, 10, 11, 15, 25] {
            let executable: HashSet<TxHash> = transactions
                .iter()
                .filter(|(transaction, _)| transaction.max_fee_per_gas() >= u128::from(base_fee))
                .map(|(transaction, _)| *transaction.hash())
                .collect();
            let mut pool = capped_pool(usize::MAX);
            pool.set_base_fee(base_fee);
            for (transaction, received) in &transactions {
                pool.insert_validated(valid_pool_transaction_at(transaction.clone(), *received), 0)
                    .unwrap();
            }
            pool.apply_balance_updates([(tipper.address(), U256::MAX)]);
            let mut built: Vec<_> = pool
                .best_transactions(BaseOrdering::coinbase_tip(), base_fee, false, None)
                .map(|transaction| *transaction.hash())
                .filter(|hash| executable.contains(hash))
                .collect();
            built.reverse();

            pool.limits.capacity = SubPoolLimit::new(0, usize::MAX);
            let mut evicted = evicted_hashes(&mut pool);
            evicted.retain(|hash| executable.contains(hash));

            assert_eq!(evicted, built, "base fee {base_fee}");
        }
    }

    fn sponsored_by(
        transaction: BasePooledTransaction,
        payer: Address,
    ) -> ValidPoolTransaction<BasePooledTransaction> {
        transaction.set_limit_class(LimitClass {
            sender: transaction.sender(),
            payer,
            classification_generation: 0,
            payer_allowlisted: false,
            payer_balance: U256::MAX,
            max_cost: U256::ZERO,
        });
        valid_pool_transaction(transaction)
    }

    #[test]
    fn sender_ids_are_released_when_transactions_are_removed_or_mined() {
        const NOW_MS: u64 = 1_700_000_000_000;
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let [removed, mined, expired] = std::array::from_fn(|_| signer());
        let payer = Address::repeat_byte(0xA5);
        pool.insert_validated(
            sponsored_by(signed_channel_tx(&removed, U256::from(1), 0, 1_000), payer),
            0,
        )
        .unwrap();
        let mined_tx = valid_pool_transaction(signed_channel_tx(&mined, U256::from(2), 0, 1_000));
        let mined_hash = *mined_tx.hash();
        pool.insert_validated(mined_tx, 0).unwrap();
        pool.insert_validated(
            valid_pool_transaction(signed_nonce_free_tx(&expired, NOW_MS, 0, 1_000)),
            0,
        )
        .unwrap();
        assert_eq!(pool.usage.sender_ids.len(), 4, "three senders and one payer");

        pool.remove_transactions_by_sender(removed.address());
        assert_eq!(pool.usage.sender_ids.len(), 2, "the sender and its payer are released");
        pool.prune_mined(&[mined_hash]);
        pool.remove_expired_nonce_free(NOW_MS);

        assert!(pool.all_transactions().is_empty());
        assert_eq!(pool.usage.sender_ids.len(), 0);
    }

    #[test]
    fn sender_ids_are_released_when_transactions_are_replaced_or_evicted() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(1, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let [sender, evicted] = std::array::from_fn(|_| signer());
        let [first_payer, second_payer] = [Address::repeat_byte(0xA1), Address::repeat_byte(0xA2)];
        pool.insert_validated(
            sponsored_by(signed_channel_tx(&sender, U256::from(1), 0, 1_000), first_payer),
            0,
        )
        .unwrap();
        pool.insert_validated(
            sponsored_by(signed_channel_tx(&sender, U256::from(1), 0, 2_000), second_payer),
            0,
        )
        .unwrap();
        assert_eq!(pool.usage.sender_ids.len(), 2, "the replaced transaction's payer is released");

        let underpriced = signed_channel_tx(&evicted, U256::from(1), 0, 1);
        pool.insert_validated(valid_pool_transaction(underpriced), 0).unwrap();
        pool.evict_over_capacity();
        assert_eq!(pool.usage.sender_ids.len(), 2, "the evicted sender is released");

        pool.set_lane_nonce((sender.address(), U256::from(1)), 1);
        assert!(pool.all_transactions().is_empty());
        assert_eq!(
            pool.usage.sender_ids.len(),
            0,
            "a transaction below the lane cursor is released"
        );
    }

    #[test]
    fn removal_releases_sender_ids_and_tip_backing_together() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let sender = signer();
        let payer = Address::repeat_byte(0xA5);
        let self_paid = valid_pool_transaction(signed_channel_tx(&sender, U256::from(1), 0, 1_000));
        let self_paid_hash = *self_paid.hash();
        let self_paid_cost = *self_paid.transaction.cost();
        pool.insert_validated(self_paid, 0).unwrap();
        let sponsored = sponsored_by(signed_channel_tx(&sender, U256::from(2), 0, 1_000), payer);
        let sponsored_hash = *sponsored.hash();
        pool.insert_validated(sponsored, 0).unwrap();
        pool.apply_balance_updates([(sender.address(), self_paid_cost - U256::from(1))]);
        assert!(!pool.usage.tip_backed(&sender.address()));

        pool.remove_transactions(&[self_paid_hash]);
        assert!(pool.usage.tip_backed(&sender.address()), "the removed cost is released");
        assert_eq!(pool.usage.sender_ids.len(), 2, "the sponsored transaction keeps both ids");

        pool.remove_transactions(&[sponsored_hash]);
        assert_eq!(pool.usage.sender_ids.len(), 0);
        let returning = valid_pool_transaction(signed_channel_tx(&sender, U256::from(1), 0, 1_000));
        pool.insert_validated(returning, 0).unwrap();
        assert!(
            !pool.usage.tip_backed(&sender.address()),
            "a returning sender does not inherit its released balance"
        );
    }

    #[test]
    fn rejected_insert_allocates_no_sender_id() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let [existing, rejected] = std::array::from_fn(|_| signer());
        pool.insert_validated(
            valid_pool_transaction(signed_channel_tx(&existing, U256::from(1), 0, 1_000)),
            0,
        )
        .unwrap();

        let below_cursor = signed_channel_tx(&rejected, U256::from(1), 0, 1_000);
        assert!(pool.insert_validated(valid_pool_transaction(below_cursor), 1).is_err());
        let underpriced = signed_channel_tx(&existing, U256::from(1), 0, 1_001);
        assert!(pool.insert_validated(valid_pool_transaction(underpriced), 0).is_err());

        assert_eq!(pool.usage.sender_ids.len(), 1);
    }

    fn signed_1559(signer: &PrivateKeySigner, nonce: u64, max_fee: u128) -> BasePooledTransaction {
        let tx = TxEip1559 {
            chain_id: test_chain_id(),
            nonce,
            gas_limit: 50_000,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: 0,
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

    fn protocol_lane_pool() -> TwoDNoncePool<BasePooledTransaction> {
        TwoDNoncePool::new(PriceBumpConfig::default()).with_protocol_nonce_lanes()
    }

    #[test]
    fn protocol_nonce_transactions_need_protocol_lanes() {
        let signer = signer();
        let mut channel_only = TwoDNoncePool::new(PriceBumpConfig::default());
        let rejected = valid_pool_transaction(signed_1559(&signer, 0, 1_000));
        let rejected_hash = *rejected.hash();
        let error = channel_only.insert_validated(rejected, 0).unwrap_err();
        assert_eq!(error.hash, rejected_hash);
        assert_eq!(channel_only.len(), 0);

        // EIP-1559 and key-0 Base transactions share the sender's lane 0.
        let mut pool = protocol_lane_pool();
        let eip1559 = valid_pool_transaction(signed_1559(&signer, 0, 1_000));
        let key0 = valid_pool_transaction(signed_channel_tx(&signer, U256::ZERO, 1, 1_000));
        let (eip1559_hash, key0_hash) = (*eip1559.hash(), *key0.hash());
        pool.insert_validated(eip1559, 0).unwrap();
        pool.insert_validated(key0, 0).unwrap();
        let lane = (signer.address(), U256::ZERO);
        assert_eq!(pool.lane_cursor(&lane), Some(LaneCursor::at(0)));
        assert_eq!(hashes(&pool.pending_transactions()), vec![eip1559_hash, key0_hash]);
        assert_eq!(pool.lane_pending_end(&lane), Some(2));
        assert_eq!(
            pool.highest_consecutive_from(&lane, 0).map(|transaction| *transaction.hash()),
            Some(key0_hash)
        );
        assert_eq!(pool.len(), 2);
        assert!(pool.size() > 0);
    }

    #[test]
    fn a_cursor_ahead_of_state_makes_the_run_behind_it_executable() {
        let signer = signer();
        let lane = (signer.address(), U256::ZERO);
        let mut pool = protocol_lane_pool();
        let run_bid = Some(Bid::of(&signed_1559(&signer, 1, 1_000)));
        let cursor = LaneCursor { state_nonce: 0, next_nonce: 2, run_bid };

        let behind = valid_pool_transaction(signed_1559(&signer, 1, 1_000));
        let error = pool.insert_validated_at(behind, cursor, |_| Ok(())).unwrap_err();
        assert!(
            matches!(
                error.kind,
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Consensus(
                    InvalidTransactionError::NonceNotConsistent { tx: 1, state: 2 }
                ))
            ),
            "{error:?}"
        );
        assert!(pool.lane_cursor(&lane).is_none(), "a rejected insert creates no lane");

        let head = valid_pool_transaction(signed_1559(&signer, 2, 1_000));
        let head_hash = *head.hash();
        let outcome = pool.insert_validated_at(head, cursor, |_| Ok(())).unwrap();
        assert!(matches!(outcome.outcome.state, AddedTransactionState::Pending));
        assert_eq!(pool.lane_cursor(&lane), Some(cursor));
        assert_eq!(*pool.lanes_ahead_of_state(), HashMap::from_iter([(lane, 0)]));
        assert_eq!(hashes(&pool.pending_transactions()), vec![head_hash]);
        assert!(pool.lane_pending_transaction(&lane, 2).is_some());
        assert!(pool.highest_consecutive_from(&lane, 1).is_none(), "below the cursor");
        assert_eq!(
            pool.highest_consecutive_from(&lane, 2).map(|transaction| *transaction.hash()),
            Some(head_hash)
        );
    }

    #[test]
    fn fee_drop_recheck_index_tracks_eligible_protocol_lanes() {
        let signer = signer();
        let protocol_lane = (signer.address(), U256::ZERO);
        let channel_lane = (signer.address(), U256::from(1));
        let mut pool = protocol_lane_pool();

        let queued_protocol = valid_pool_transaction(signed_1559(&signer, 1, 1_000));
        let queued_protocol_hash = *queued_protocol.hash();
        pool.insert_validated(queued_protocol, 0).unwrap();
        let queued_channel =
            valid_pool_transaction(signed_channel_tx(&signer, U256::from(1), 1, 1_000));
        pool.insert_validated(queued_channel, 0).unwrap();
        pool.insert_validated(
            valid_pool_transaction(signed_nonce_free_tx(&signer, 10_000, 0, 1_000)),
            0,
        )
        .unwrap();
        assert!(
            pool.lanes_awaiting_base_fee_recheck().next().is_none(),
            "a queued-only lane without a flagged standard predecessor is not indexed"
        );
        pool.set_fee_drop_recheck_eligible(&protocol_lane, true);
        assert_eq!(pool.lanes_awaiting_base_fee_recheck().collect::<Vec<_>>(), vec![protocol_lane]);
        assert!(!pool.lanes_awaiting_base_fee_recheck().any(|lane| lane == channel_lane));
        pool.set_fee_drop_recheck_eligible(&protocol_lane, false);
        assert!(pool.lanes_awaiting_base_fee_recheck().next().is_none());
        pool.set_fee_drop_recheck_eligible(&protocol_lane, true);

        // Filling the gap makes the lane pending, so it leaves the index.
        let head = valid_pool_transaction(signed_1559(&signer, 0, 1_000));
        let head_hash = *head.hash();
        pool.insert_validated(head, 0).unwrap();
        assert!(pool.queued_transactions_iter().all(|tx| *tx.hash() != queued_protocol_hash));
        assert!(pool.lanes_awaiting_base_fee_recheck().next().is_none());

        // Removing the pending head restores the queued-only lane and its entry.
        pool.remove_transactions(&[head_hash]);
        assert_eq!(pool.lanes_awaiting_base_fee_recheck().collect::<Vec<_>>(), vec![protocol_lane]);

        // A cursor ahead of state is tracked by its own index instead.
        let cursor = LaneCursor { state_nonce: 0, next_nonce: 1, run_bid: None };
        pool.set_lane_cursor(protocol_lane, cursor);
        assert!(pool.lanes_awaiting_base_fee_recheck().next().is_none());
        assert_eq!(*pool.lanes_ahead_of_state(), HashMap::from_iter([(protocol_lane, 0)]));

        // An emptied lane leaves both indexes.
        pool.remove_transactions(&[queued_protocol_hash]);
        assert!(pool.lanes_awaiting_base_fee_recheck().next().is_none());
        assert!(pool.lanes_ahead_of_state().is_empty());
    }

    #[test]
    fn set_lane_cursor_moves_the_executable_cursor_in_both_directions() {
        let signer = signer();
        let lane = (signer.address(), U256::ZERO);
        let mut pool = protocol_lane_pool();
        let run_bid = Some(Bid::of(&signed_1559(&signer, 1, 1_000)));
        let ahead = LaneCursor { state_nonce: 0, next_nonce: 2, run_bid };
        let [second, third] =
            [2, 3].map(|nonce| valid_pool_transaction(signed_1559(&signer, nonce, 1_000)));
        let (second_hash, third_hash) = (*second.hash(), *third.hash());
        pool.insert_validated_at(second, ahead, |_| Ok(())).unwrap();
        pool.insert_validated_at(third, ahead, |_| Ok(())).unwrap();

        // The run in front was mined up to the cursor: the lane no longer depends on it.
        pool.set_lane_cursor(lane, LaneCursor::at(2));
        assert!(pool.lanes_ahead_of_state().is_empty());
        pool.set_lane_cursor(lane, ahead);
        assert_eq!(*pool.lanes_ahead_of_state(), HashMap::from_iter([(lane, 0)]));

        // The standard run in front disappeared: nothing is executable, nothing is lost.
        let update = pool.set_lane_cursor(lane, LaneCursor::at(0));
        assert_eq!(hashes(&update.queued), vec![second_hash, third_hash]);
        assert!(update.discarded.is_empty() && update.promoted.is_empty());
        assert!(pool.pending_transactions().is_empty());
        assert!(pool.lanes_ahead_of_state().is_empty());
        assert_eq!(pool.lane_cursor(&lane), Some(LaneCursor::at(0)));

        // The run in front now reaches nonce 3: nonce 2 can never execute here.
        let update =
            pool.set_lane_cursor(lane, LaneCursor { state_nonce: 0, next_nonce: 3, run_bid });
        assert_eq!(hashes(&update.discarded), vec![second_hash]);
        assert_eq!(hashes(&update.promoted), vec![third_hash]);
        assert!(!pool.contains(&second_hash));

        // Canonical maintenance only moves the anchor forward and never below the cursor.
        assert!(pool.advance_lane_nonce(lane, 2).discarded.is_empty());
        assert_eq!(
            pool.lane_cursor(&lane),
            Some(LaneCursor { state_nonce: 2, next_nonce: 3, run_bid })
        );
        assert!(pool.advance_lane_nonce(lane, 1).discarded.is_empty());
        assert_eq!(
            pool.lane_cursor(&lane),
            Some(LaneCursor { state_nonce: 2, next_nonce: 3, run_bid })
        );

        // Past the lane's last transaction the lane is dropped entirely.
        let update = pool.advance_lane_nonce(lane, 4);
        assert_eq!(hashes(&update.discarded), vec![third_hash]);
        assert!(pool.lane_cursor(&lane).is_none());
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn nonce_free_transactions_are_found_by_replay_id() {
        let signer = signer();
        let mut pool = protocol_lane_pool();
        let transaction = valid_pool_transaction(signed_nonce_free_tx(&signer, 10_000, 0, 1_000));
        let replay_id = transaction.transaction.base_tx_replay_id().unwrap();
        let hash = *transaction.hash();
        pool.insert_validated(transaction, 0).unwrap();

        assert_eq!(pool.nonce_free_transaction(&replay_id).map(|tx| *tx.hash()), Some(hash));
        assert!(pool.lanes_ahead_of_state().is_empty(), "nonce-free transactions have no lane");
        pool.remove_transactions(&[hash]);
        assert!(pool.nonce_free_transaction(&replay_id).is_none());
        assert_eq!((pool.len(), pool.size()), (0, 0));
    }

    #[test]
    fn a_validated_balance_takes_the_newest_retained_update_for_its_sender() {
        let [sender, other] = [Address::repeat_byte(1), Address::repeat_byte(2)];
        let validated = U256::from(100);
        let mut usage = SidecarUsage::default();
        // An update from before the validation started does not win.
        usage.apply_balance_updates([(sender, U256::from(5))]);
        let epoch = usage.balance_epoch;

        // No batch since `epoch` names the sender: the validated balance stands.
        usage.apply_balance_updates([(other, U256::ZERO)]);
        assert_eq!(usage.balance_since(sender, validated, epoch).0, Some(validated));

        // The newest update naming the sender wins, within a batch and across batches.
        usage.apply_balance_updates([(sender, U256::from(7))]);
        usage.apply_balance_updates([(sender, U256::from(8)), (sender, U256::from(9))]);
        assert_eq!(usage.balance_since(sender, validated, epoch).0, Some(U256::from(9)));

        // Exactly the retained window since `epoch` is still answered...
        let mut usage = SidecarUsage::default();
        let epoch = usage.balance_epoch;
        usage.apply_balance_updates([(sender, U256::from(3))]);
        for _ in 1..RECENT_BALANCE_BATCHES {
            usage.apply_balance_updates([(other, U256::ZERO)]);
        }
        assert_eq!(usage.balance_since(sender, validated, epoch).0, Some(U256::from(3)));

        // ...but once the batch naming the sender is dropped, the balance is unknown.
        usage.apply_balance_updates([(other, U256::ZERO)]);
        assert_eq!(usage.balance_since(sender, validated, epoch).0, None);

        // Every validation epoch on either side of a prune gets the same answer
        // as a full history would give, while the map stays capped.
        let mut usage = SidecarUsage::default();
        let mut history = Vec::new();
        for batch in 0..4 * RECENT_BALANCE_BATCHES as u64 {
            let epoch = usage.balance_epoch;
            for validated_at in epoch.saturating_sub(RECENT_BALANCE_BATCHES as u64 + 1)..=epoch {
                let expected = if epoch - validated_at > RECENT_BALANCE_BATCHES as u64 {
                    None
                } else {
                    history
                        .iter()
                        .rev()
                        .find(|(at, address, _)| *at > validated_at && *address == sender)
                        .map_or(Some(validated), |(_, _, balance)| Some(*balance))
                };
                assert_eq!(usage.balance_since(sender, validated, validated_at).0, expected);
            }
            let fresh = Address::left_padding_from(&(batch + 3).to_be_bytes());
            let updates = if batch % 3 == 0 {
                vec![(sender, U256::from(batch)), (fresh, U256::ZERO)]
            } else {
                vec![(fresh, U256::ZERO)]
            };
            usage.apply_balance_updates(updates.iter().copied());
            history.extend(
                updates
                    .into_iter()
                    .map(|(address, balance)| (usage.balance_epoch, address, balance)),
            );
            assert!(usage.recent_balances.len() <= 2 * RECENT_BALANCE_BATCHES);
        }
    }

    /// A small deterministic generator so failures reproduce from the printed seed.
    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) % bound
        }
    }

    /// Differential check of the ready index against the full snapshot it replaces. Random lanes
    /// with random fee caps and tips, some arriving at the same instant and some placed at another
    /// pool base fee, are walked at several build base fees. Both iterators receive the same
    /// invalidations, holds and releases, keyed on what they yield, and must yield the same
    /// transactions in the same order.
    /// A sealed build's seal applies its parks in chunks; until it ends, no build takes the
    /// index and no classification merges, so none can interleave with it.
    #[test]
    fn no_build_starts_until_the_seal_ends() {
        let mut pool = TwoDNoncePool::<BasePooledTransaction>::new(PriceBumpConfig::default())
            .with_classification();
        let (build, _, _) = pool
            .begin_build(B256::ZERO, 1, None, &ValidityClock::new(Duration::MAX))
            .expect("no owner");
        let sealed = B256::repeat_byte(1);
        let parks = pool.seal_build(
            build,
            SealedBuild {
                block_hash: sealed,
                parked: Vec::new(),
                writes: Vec::new(),
                next_base_fee: None,
            },
        );
        assert!(parks.is_some(), "the seal moved the tip");
        assert!(pool.is_building());
        assert!(
            pool.begin_build(sealed, 2, None, &ValidityClock::new(Duration::MAX)).is_none(),
            "the seal still applies"
        );
        pool.end_seal();
        assert!(pool.begin_build(sealed, 2, None, &ValidityClock::new(Duration::MAX)).is_some());
    }

    #[test]
    fn only_a_coinbase_tip_backing_change_moves_the_offer_epoch() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default());
        let (plain, tipper) = (signer(), signer());
        let transfer = valid_pool_transaction(signed_nonce_free_tx(&plain, 1, 5, 100));
        let transfer_cost = *transfer.transaction.cost();
        let coinbase = valid_pool_transaction(signed_coinbase_tip_tx(
            &tipper,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            5_000_000,
            0,
            1_000,
        ));
        let coinbase_cost = *coinbase.transaction.cost();
        pool.insert_validated(transfer, 0).unwrap();
        pool.insert_validated(coinbase, 0).unwrap();
        let epoch = pool.offer_epoch();
        pool.apply_balance_updates([(plain.address(), transfer_cost)]);
        assert_eq!(pool.offer_epoch(), epoch, "a transfer's priority ignores backing");
        pool.apply_balance_updates([(tipper.address(), coinbase_cost)]);
        assert!(pool.offer_epoch() > epoch, "a coinbase tip's priority follows backing");
    }

    /// A backed coinbase tip is never capped, so it stays uncapped once a base fee as high as its
    /// fee cap leaves it no margin; it still pays that base fee, and the walk must reach it.
    #[test]
    fn a_backed_coinbase_tip_at_its_fee_cap_is_walked() {
        let mut pool = TwoDNoncePool::new(PriceBumpConfig::default()).with_ready_index();
        let tipper = signer();
        let coinbase = valid_pool_transaction(signed_coinbase_tip_tx(
            &tipper,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            5_000_000,
            0,
            50,
        ));
        let (hash, cost) = (*coinbase.hash(), *coinbase.transaction.cost());
        pool.insert_validated(coinbase, 0).unwrap();
        pool.apply_balance_updates([(tipper.address(), cost)]);
        for base_fee in [10, 50, 51] {
            pool.set_base_fee(base_fee);
            let walked: Vec<TxHash> = pool
                .best_transactions(BaseOrdering::default(), base_fee, true, None)
                .map(|transaction| *transaction.hash())
                .collect();
            let expected = if base_fee <= 50 { vec![hash] } else { Vec::new() };
            assert_eq!(walked, expected, "at base fee {base_fee}");
        }
    }

    #[test]
    fn ready_index_walk_matches_the_full_snapshot() {
        let mut with_nonce_free = 0;
        for seed in 0..60u64 {
            let mut rng = Lcg(seed);
            let mut pool = TwoDNoncePool::new(PriceBumpConfig::default()).with_ready_index();
            let start = Instant::now();
            for lane in 0..30u64 {
                if lane == 15 {
                    pool.set_base_fee(rng.below(60));
                }
                let signer = signer();
                let nonce_key = U256::from(1 + rng.below(3));
                for sequence in 0..1 + rng.below(4) {
                    let max_fee = u128::from(rng.below(100));
                    let tip = u128::from(rng.below(120)).min(max_fee + 10);
                    let gas_limit =
                        [15_000, 21_000, 30_000, 50_000, 200_000][rng.below(5) as usize];
                    let transaction = sign_tx(
                        &signer,
                        TxBase {
                            chain_id: test_chain_id(),
                            nonce_key,
                            nonce_sequence: sequence,
                            max_priority_fee_per_gas: tip,
                            max_fee_per_gas: max_fee,
                            gas_limit,
                            ..Default::default()
                        },
                    );
                    // About half are classified eligible, which the walk's order ignores.
                    if rng.below(2) == 0 {
                        transaction.validity_classification().unwrap().set_eligible_since(1);
                    }
                    // Several transactions share an arrival time, so ties fall to the hash.
                    let arrived = start + Duration::from_micros(rng.below(8));
                    let _ =
                        pool.insert_validated(valid_pool_transaction_at(transaction, arrived), 0);
                }
                if rng.below(3) == 0 {
                    let max_fee = u128::from(rng.below(100));
                    let tip = u128::from(rng.below(120)).min(max_fee + 10);
                    let transaction = signed_nonce_free_tx(&signer, 10_000, tip, max_fee);
                    let arrived = start + Duration::from_micros(rng.below(8));
                    let _ =
                        pool.insert_validated(valid_pool_transaction_at(transaction, arrived), 0);
                }
            }
            with_nonce_free += usize::from(!pool.nonce_free.is_empty());
            // Rising and falling, so runs cross tiers both ways.
            for build_base_fee in
                [rng.below(40), rng.below(80), 0, rng.below(60), 200, rng.below(30)]
            {
                pool.set_base_fee(build_base_fee);
                assert!(
                    matches!(
                        pool.best_transactions(
                            BaseOrdering::default(),
                            build_base_fee + 1,
                            true,
                            None
                        ),
                        ValidityBest::Snapshot(_)
                    ),
                    "a walk at another base fee takes the full snapshot"
                );
                // The block's gas left, which each yielded transaction consumes as if it committed.
                let gas_left =
                    Arc::new(AtomicU64::new([u64::MAX, 400_000, 90_000][rng.below(3) as usize]));
                let mut indexed = pool.best_transactions(
                    BaseOrdering::default(),
                    build_base_fee,
                    true,
                    Some(Arc::clone(&gas_left)),
                );
                let mut started = HashSet::new();
                assert!(
                    matches!(indexed, ValidityBest::Indexed(_)),
                    "the index serves owning builds"
                );
                let mut snapshot =
                    pool.best_transactions(BaseOrdering::default(), build_base_fee, false, None);
                let mut held = Vec::new();
                let mut step = 0u64;
                loop {
                    // The merge both feed drops underpriced transactions with their lanes, so
                    // both sides are compared after that filter.
                    let left = loop {
                        let next = indexed.next();
                        match &next {
                            Some(transaction)
                                if transaction.effective_tip_per_gas(build_base_fee).is_none() =>
                            {
                                indexed.mark_invalid(
                                    transaction,
                                    InvalidPoolTransactionError::Underpriced,
                                );
                            }
                            _ => break next,
                        }
                    };
                    // The index leaves out a lane whose head's gas bucket the block cannot fit;
                    // the full snapshot yields it, and the block would reject it.
                    let right = loop {
                        let next = snapshot.next();
                        let Some(transaction) = &next else { break next };
                        let lane = (
                            transaction.sender(),
                            transaction.transaction.base_tx_nonce_channel_key(),
                            transaction.transaction.base_tx_replay_id(),
                        );
                        let gas = gas_left.load(std::sync::atomic::Ordering::Relaxed);
                        if transaction.effective_tip_per_gas(build_base_fee).is_none() {
                            started.insert(lane);
                            snapshot.mark_invalid(
                                transaction,
                                InvalidPoolTransactionError::Underpriced,
                            );
                            continue;
                        }
                        if started.insert(lane)
                            && GAS_BUCKETS[crate::ready_index::gas_bucket(
                                transaction.transaction.gas_limit(),
                            )] > gas
                        {
                            snapshot.mark_invalid(
                                transaction,
                                InvalidPoolTransactionError::Underpriced,
                            );
                            continue;
                        }
                        break next;
                    };
                    assert_eq!(
                        left.as_ref().map(|tx| *tx.hash()),
                        right.as_ref().map(|tx| *tx.hash()),
                        "seed {seed} base fee {build_base_fee} step {step}"
                    );
                    let Some(transaction) = left else { break };
                    step += 1;
                    let gas = gas_left.load(std::sync::atomic::Ordering::Relaxed);
                    gas_left.store(
                        gas.saturating_sub(transaction.transaction.gas_limit()),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    let byte = transaction.hash()[0];
                    let lane_id = (
                        transaction.sender(),
                        transaction.transaction.base_tx_nonce_channel_key().unwrap_or_default(),
                    );
                    if byte % 7 == 0 {
                        indexed
                            .mark_invalid(&transaction, InvalidPoolTransactionError::Underpriced);
                        snapshot
                            .mark_invalid(&transaction, InvalidPoolTransactionError::Underpriced);
                    } else if byte % 5 == 0 {
                        indexed.hold_lane(&lane_id);
                        snapshot.hold_lane(&lane_id);
                        held.push((step + 3, lane_id));
                    }
                    for (_, lane_id) in held.iter().filter(|(release, _)| *release == step) {
                        indexed.release_lane(lane_id);
                        snapshot.release_lane(lane_id);
                    }
                }
            }
        }
        assert!(with_nonce_free > 0, "nonce-free transactions were admitted");
    }
}
