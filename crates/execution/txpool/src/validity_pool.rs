//! Protocol nonce lanes and best-transaction iteration for the validity pool.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet},
    ops::Bound,
    sync::Arc,
    time::Instant,
};

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    Address, B256, TxHash, U256,
    map::{AddressMap, B256Map, HashMap, IndexSet},
};
use evm2::{TxStateChanges, block::bundle_state::TransitionState};
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use reth_transaction_pool::{
    AddedTransactionOutcome, BestTransactions, LocalTransactionConfig, PoolConfig, PoolResult,
    PoolSize, PriceBumpConfig, SubPoolLimit, TransactionOrdering, ValidPoolTransaction,
    error::{InvalidPoolTransactionError, PoolError, PoolErrorKind},
    identifier::{SenderId, TransactionId},
    pool::{AddedTransactionState, QueuedReason},
};

use crate::{
    BasePooledTx, BestTransactionPriority, BuildParks, ValidityPoolFullReason, ValidityPoolMetrics,
    ValidityPredicate,
    best::MergeSource,
    dormancy::{Dormancy, DormantSlot},
};

/// The account whose protocol nonce sequences a lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub(crate) enum LaneId {
    Protocol(Address),
}

/// Batches of balance updates kept so a validation that overlapped them still
/// learns its sender's newer balance. About one batch lands per canonical
/// block, and a validation spanning more than this many is left with an unknown
/// balance and rejected; the sender can resubmit.
pub(crate) const RECENT_BALANCE_BATCHES: usize = 8;

/// Where a lane's cursor stands relative to canonical state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaneCursor {
    /// The account nonce as validation or canonical maintenance last observed it.
    pub state_nonce: u64,
    /// The first nonce this lane can execute. Equal to `state_nonce` unless
    /// another store holds the pending run from `state_nonce` up to here.
    pub next_nonce: u64,
    /// The [`Bid`] of that other store's run, which executes before this
    /// lane; `None` when no run sits in front.
    pub run_bid: Option<Bid>,
}

#[cfg(test)]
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

    /// Members queued behind the pending run. Insertion rejects nonces below
    /// `next_nonce` and moving it drops them, so every member is live.
    fn queued_len(&self) -> usize {
        self.transactions.len() - self.consecutive_pending_len()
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

/// Outcome returned after inserting into the validity pool.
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

/// Outcome returned after pruning mined transactions from the validity pool.
#[derive(Debug)]
pub(crate) struct PruneMinedOutcome<T: BasePooledTx> {
    pub removed: Vec<Arc<ValidPoolTransaction<T>>>,
    /// Lane changes caused by advancing cursors past the mined nonces.
    pub lanes: LaneUpdate<T>,
}

/// Admission and capacity limits for the validity pool, mirroring the protocol pool.
#[derive(Debug, Clone)]
pub(crate) struct SidecarLimits {
    /// Count and byte caps across all validity transactions.
    pub capacity: SubPoolLimit,
    /// Transactions one non-local sender may hold beyond its lane head.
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

/// Admission counters, sender ids and balances for validation.
#[derive(Debug, Default)]
struct SidecarUsage {
    size: usize,
    per_sender: HashMap<Address, usize>,
    sender_ids: SidecarSenderIds,
    /// Each sender's balance, `None` when unknown, and the balance epoch it was
    /// recorded at. Kept only for senders with validity transactions.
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
    /// Each sender's live transaction hashes.
    sender_hashes: HashMap<Address, HashSet<TxHash>>,
}

impl SidecarUsage {
    fn add<T: BasePooledTx>(&mut self, transaction: &ValidPoolTransaction<T>) {
        self.size += transaction.transaction.size();
        let sender = transaction.sender();
        *self.per_sender.entry(sender).or_default() += 1;
        self.sender_hashes.entry(sender).or_default().insert(*transaction.hash());
    }

    fn remove<T: BasePooledTx>(&mut self, transaction: &ValidPoolTransaction<T>) {
        self.size = self.size.saturating_sub(transaction.transaction.size());
        let sender = transaction.sender();
        if let Some(hashes) = self.sender_hashes.get_mut(&sender) {
            hashes.remove(transaction.hash());
        }
        if let Some(count) = self.per_sender.get_mut(&sender) {
            *count -= 1;
            if *count == 0 {
                self.per_sender.remove(&sender);
                self.sender_balances.remove(&sender);
                self.sender_hashes.remove(&sender);
            }
        }
        self.sender_ids.release(transaction.sender_id());
    }

    fn apply_balance_updates(&mut self, updates: impl IntoIterator<Item = (Address, U256)>) {
        self.balance_epoch += 1;
        // An entry older than the window never answers a lookup, so pruning
        // only bounds memory and can be batched.
        if self.balance_epoch.is_multiple_of(RECENT_BALANCE_BATCHES as u64) {
            let oldest_retained = self.balance_epoch - RECENT_BALANCE_BATCHES as u64;
            self.recent_balances.retain(|_, (_, epoch)| *epoch > oldest_retained);
        }
        for (sender, balance) in updates {
            self.recent_balances.insert(sender, (balance, self.balance_epoch));
            if self.per_sender.contains_key(&sender) {
                self.sender_balances.insert(sender, (Some(balance), self.balance_epoch));
            }
        }
    }

    /// Moves the epoch past the retained window and records it, so validity
    /// admissions validated before this call are rejected.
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

    fn sender_count(&self, sender: &Address) -> usize {
        self.per_sender.get(sender).copied().unwrap_or_default()
    }
}

/// Sender ids for validity transactions, counted by the live transactions that
/// reference each address as their sender.
///
/// Reth's `SenderIdentifiers` never releases an id, so it would keep an entry
/// for every address the validity pool has ever seen. Here an id is released with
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
/// `min(tip, fee_cap - base_fee)`.
///
/// A lane tail is included only after every
/// member ahead of it and the run another store holds in front of them, so it
/// bids the lowest of their bids ([`Self::min`]). Ranking by its own bid would
/// let a lane whose head never pays outrank, and push out, lanes that do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bid {
    /// The lowest fee cap: below it the candidate cannot be included.
    fee_cap: u128,
    /// The lowest tip per gas that does not depend on the base fee.
    tip: u128,
}

impl Bid {
    pub(crate) fn of<T: BasePooledTx>(transaction: &T) -> Self {
        let fee_cap = transaction.max_fee_per_gas();
        let tip = transaction.max_priority_fee_per_gas().unwrap_or(u128::MAX);
        Self { fee_cap, tip }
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
        Self { fee_cap: self.fee_cap.min(other.fee_cap), tip: self.tip.min(other.tip) }
    }

    /// What `fee_cap` leaves over `base_fee`, as a tip per gas.
    fn tip_left(fee_cap: u128, base_fee: u64) -> u128 {
        fee_cap.saturating_sub(u128::from(base_fee))
    }
}

/// Eviction rank of a lane tail; the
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

impl EvictionKey {
    /// Where the candidate ranks at `base_fee`; see [`EvictionOrder`].
    fn group(&self, base_fee: u64) -> EvictionGroup {
        if !self.gapless || self.bid.fee_cap < u128::from(base_fee) {
            EvictionGroup::Unexecutable
        } else if self.bid.tip <= Bid::tip_left(self.bid.fee_cap, base_fee) {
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
    /// Executable, bidding what `fee_cap` leaves over the base fee: ranked
    /// by `fee_cap`.
    FeeCap,
}

/// Newly exposed lane tails in the simulated eviction walk.
#[derive(Debug, Default)]
struct SimulatedCandidates {
    unexecutable: BTreeSet<(bool, u128, Reverse<Instant>, TxHash)>,
    executable: BTreeSet<(bool, u128, Reverse<Instant>, TxHash)>,
}

impl SimulatedCandidates {
    fn push(&mut self, key: &EvictionKey, base_fee: u64) {
        if key.group(base_fee) == EvictionGroup::Unexecutable {
            self.unexecutable.insert((key.local, key.bid.fee_cap, key.received, key.hash));
        } else {
            let tip = key.bid.tip.min(Bid::tip_left(key.bid.fee_cap, base_fee));
            self.executable.insert((key.local, tip, key.received, key.hash));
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
    by_tip: BTreeSet<(bool, u128, Reverse<Instant>, TxHash)>,
    by_fee_cap: BTreeSet<(bool, u128, Reverse<Instant>, TxHash)>,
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
                self.by_fee_cap.insert((key.local, key.bid.fee_cap, key.received, key.hash))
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
                self.by_fee_cap.remove(&(key.local, key.bid.fee_cap, key.received, key.hash))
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
}

/// Validity pool with one protocol nonce lane per sender.
#[derive(Debug)]
pub(crate) struct ValidityPool<T: BasePooledTx> {
    lanes: HashMap<LaneId, NonceLane<T>>,
    hashes: B256Map<Arc<ValidPoolTransaction<T>>>,
    price_bump_config: PriceBumpConfig,
    limits: SidecarLimits,
    usage: SidecarUsage,
    /// Lane tails indexed for eviction without scanning the pool.
    eviction_order: EvictionOrder,
    /// The key each lane's tail currently holds in `eviction_order`.
    lane_candidates: HashMap<LaneId, EvictionKey>,
    /// The pending block's base fee, which ranks the candidates in
    /// `eviction_order`. See [`Self::set_base_fee`].
    base_fee: u64,
    /// Lanes whose executable cursor sits past their canonical anchor, with
    /// that anchor. Kept in step with `lanes` so a build never scans them.
    ahead_of_state: HashMap<LaneId, u64>,
    /// Lanes another store also holds transactions in, flagged by the owner
    /// when the two meet. Cleared with the lane; a flag may outlive the other
    /// store's transactions, so readers verify before relying on it.
    shared_lanes: HashSet<LaneId>,
    /// Lanes with a pending run whose root is not dormant, so the snapshot of the build owning
    /// the dormancy index costs the lanes it offers. An `IndexSet` iterates its live entries
    /// densely, where a hash set walks its whole table, which keeps its size after lanes go
    /// dormant.
    ready_lanes: IndexSet<LaneId>,
    dormancy: Dormancy,
}

impl<T: BasePooledTx> ValidityPool<T> {
    /// Creates a new validity pool without admission limits.
    pub(crate) fn new(price_bump_config: PriceBumpConfig) -> Self {
        Self {
            lanes: HashMap::default(),
            hashes: B256Map::default(),
            price_bump_config,
            limits: SidecarLimits::unlimited(),
            usage: SidecarUsage::default(),
            eviction_order: EvictionOrder::default(),
            lane_candidates: HashMap::default(),
            base_fee: 0,
            ahead_of_state: HashMap::default(),
            shared_lanes: HashSet::default(),
            ready_lanes: IndexSet::default(),
            dormancy: Dormancy::default(),
        }
    }

    /// Applies admission and capacity limits. Call before inserting.
    #[must_use]
    pub(crate) fn with_limits(mut self, limits: SidecarLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Returns the summed `size()` of every pooled transaction.
    pub(crate) const fn size(&self) -> usize {
        self.usage.size
    }

    /// Returns the number of pooled transactions.
    pub(crate) fn len(&self) -> usize {
        self.hashes.len()
    }

    /// Returns the configured per-sender transaction slot cap.
    pub(crate) const fn max_account_slots(&self) -> usize {
        self.limits.max_account_slots
    }

    /// Rejects a new transaction the protocol pool would refuse: a fee cap below
    /// the protocol floor, or a transaction from a non-local sender that already
    /// fills its slots. Replacements never add a slot.
    ///
    /// Exempt the account's next nonce when it fills a gap before queued transactions.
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
        if !is_replacement
            && !fills_existing_lane_head
            && !self.limits.local_transactions.is_local(transaction.origin, &sender)
            && self.usage.sender_count(&sender) >= self.limits.max_account_slots
        {
            return Err(PoolError::new(hash, PoolErrorKind::SpammerExceededCapacity(sender)));
        }
        Ok(())
    }

    /// Evicts the lowest-priority transactions until the validity pool fits its
    /// capacity and returns the evicted transactions.
    ///
    /// Only lane tails are candidates, so eviction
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
        let lane_id = LaneId::Protocol(discarded.sender());
        let (fully_pending, expected_nonce) =
            self.lanes.get(&lane_id).map_or((true, cursor.next_nonce), |lane| {
                (lane.is_fully_pending(), lane.pending_end().unwrap_or(lane.next_nonce))
            });
        let tx_nonce = discarded.nonce();
        if !fully_pending || tx_nonce != expected_nonce {
            return ValidityPoolFullReason::NonceGap { expected_nonce, tx_nonce };
        }

        let predecessor_bid = self.lanes.get(&lane_id).and_then(NonceLane::bid).or(cursor.run_bid);
        if let Some(pred) = predecessor_bid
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
        let own_lane_tail = self.lane_candidates.get(&lane_id).map(|key| key.hash);

        let mut unexec_iter = self.eviction_order.unexecutable.iter().peekable();
        let mut tip_iter = self.eviction_order.by_tip.iter().peekable();
        let mut feecap_iter = self.eviction_order.by_fee_cap.iter().peekable();
        let mut extra = SimulatedCandidates::default();
        let mut lane_remaining: HashMap<LaneId, usize> = HashMap::default();
        let mut displaced_exec_tip: Option<u128> = None;

        while self.limits.capacity.is_exceeded(sim_len, sim_size) {
            while unexec_iter.peek().is_some_and(|&&(.., hash)| Some(hash) == own_lane_tail) {
                unexec_iter.next();
            }
            while tip_iter.peek().is_some_and(|&&(.., hash)| Some(hash) == own_lane_tail) {
                tip_iter.next();
            }
            while feecap_iter.peek().is_some_and(|&&(.., hash)| Some(hash) == own_lane_tail) {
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
            let evicted_lane_id = LaneId::Protocol(evicted_tx.sender());
            if let Some(lane) = self.lanes.get(&evicted_lane_id) {
                let remaining = lane_remaining
                    .entry(evicted_lane_id)
                    .or_insert_with(|| lane.transactions.len());
                *remaining = remaining.saturating_sub(1);
                let remaining = *remaining;
                if remaining > 0
                    && let Some(prev_tx) = lane.transactions.values().nth(remaining - 1)
                    && let Some(prefix_bid) = lane
                        .transactions
                        .values()
                        .take(remaining)
                        .map(|tx| Bid::of(&tx.transaction))
                        .chain(lane.run_bid)
                        .reduce(Bid::min)
                    && let Some(received) = Self::bottleneck_since(lane, remaining)
                {
                    let prefix_gapless = remaining <= lane.consecutive_pending_len();
                    let prev_key = self.eviction_key(prev_tx, prefix_bid, prefix_gapless, received);
                    extra.push(&prev_key, self.base_fee);
                }
            }
        }

        let required_priority_fee = match displaced_exec_tip {
            Some(displaced) => {
                let Some(min_wei) = displaced.checked_add(1) else {
                    return ValidityPoolFullReason::InsufficientCapacity;
                };
                min_wei
            }
            None => 0,
        };

        if let Some(pred) = predecessor_bid {
            let pred_effective = pred.tip.min(Bid::tip_left(pred.fee_cap, self.base_fee));
            if let Some(displaced) = displaced_exec_tip
                && pred_effective <= displaced
            {
                return ValidityPoolFullReason::AncestorUnderpriced {
                    ancestor_priority_fee_per_gas: pred_effective,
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

    fn eviction_candidate(&self) -> Option<TxHash> {
        self.eviction_order.first(self.base_fee)
    }

    /// The seniority a lane's eviction candidate dates from. The builder
    /// reaches the tail only after every member in front of it, and a member
    /// holding the minimum of the component that ranks the lane's bottleneck
    /// bid — what its members plus the run in front of them pay — must first
    /// win the builder's arrival-time tie at that bid. So each component
    /// dates from the latest arrival among the members that hold its
    /// minimum, and the candidate from the latest of the two: a lane whose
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
    /// with the base fee. Dating from the latest of the two minima can only
    /// make a candidate younger than its binding component alone, and every
    /// member of a lane is the same sender, so the added youth is
    /// self-inflicted: it can never outrank another sender's earlier
    /// equal-bid transaction.
    fn bottleneck_since(lane: &NonceLane<T>, remaining: usize) -> Option<Reverse<Instant>> {
        let members = lane.transactions.values().take(remaining);
        let head = members.clone().next()?;
        let head_bid = Bid::of(&head.transaction);
        // When each component of the minimum was last bid: the latest receive
        // time among the members that hold it.
        let mut min = head_bid;
        let mut setters = [Some(head.timestamp); 2];
        // The candidate arrives no earlier than its own tail, whatever the
        // lane's bottleneck predates: dating an old head's arrival would rank
        // a late tail senior to a standalone transaction of equal bid that
        // arrived between them.
        let mut tail = head.timestamp;
        for member in members {
            tail = member.timestamp;
            let bid = Bid::of(&member.transaction);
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

    fn insert_candidate(&mut self, key: &EvictionKey) {
        self.eviction_order.insert(key, key.group(self.base_fee));
    }

    fn remove_candidate(&mut self, key: &EvictionKey) {
        self.eviction_order.remove(key, key.group(self.base_fee));
    }

    /// Sets the pending block's base fee and moves the candidates whose
    /// [`EvictionGroup`] it changes. Scans the candidates once, re-sorting none.
    pub(crate) fn set_base_fee(&mut self, base_fee: u64) {
        let previous = std::mem::replace(&mut self.base_fee, base_fee);
        for key in self.lane_candidates.values() {
            let (from, to) = (key.group(previous), key.group(base_fee));
            if from != to {
                self.eviction_order.remove(key, from);
                self.eviction_order.insert(key, to);
            }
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
            self.remove_candidate(&previous);
        }
        let dormant_root = self.dormancy.lane_root(&lane_id);
        let Some(lane) = self.lanes.get(&lane_id) else {
            self.ahead_of_state.remove(&lane_id);
            self.shared_lanes.remove(&lane_id);
            self.ready_lanes.swap_remove(&lane_id);
            if let Some(root) = dormant_root {
                self.dormancy.remove(root);
            }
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
        } else {
            self.ahead_of_state.remove(&lane_id);
        }
        if let Some((_, tail)) = lane.transactions.last_key_value()
            && let Some(bid) = lane.bid()
        {
            let received = Self::bottleneck_since(lane, usize::MAX);
            if let Some(received) = received {
                let key = self.eviction_key(tail, bid, lane.is_fully_pending(), received);
                self.insert_candidate(&key);
                self.lane_candidates.insert(lane_id, key);
            }
        }
    }

    /// Returns true if the validity pool already contains the hash.
    pub(crate) fn contains(&self, hash: &TxHash) -> bool {
        self.hashes.contains_key(hash)
    }

    /// Returns the number of pending and queued transactions.
    pub(crate) fn pending_and_queued_txn_count(&self) -> (usize, usize) {
        self.lanes.values().fold((0, 0), |(pending, queued), lane| {
            (pending + lane.consecutive_pending_len(), queued + lane.queued_len())
        })
    }

    /// Counts and byte sizes of the pending and queued sets, in one pass over
    /// the transactions and without cloning anything.
    pub(crate) fn pool_size(&self) -> PoolSize {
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
        size.total = size.pending + size.queued;
        size
    }

    /// Every pending transaction.
    pub(crate) fn pending_transactions_iter(
        &self,
    ) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> {
        self.lanes.values().flat_map(NonceLane::consecutive_pending_transactions)
    }

    /// Every queued transaction.
    pub(crate) fn queued_transactions_iter(
        &self,
    ) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> {
        self.lanes.values().flat_map(NonceLane::queued_transactions)
    }

    /// Every transaction.
    pub(crate) fn all_transactions_iter(
        &self,
    ) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> {
        self.lanes.values().flat_map(NonceLane::live_transactions)
    }

    /// Returns all pending transactions.
    pub(crate) fn pending_transactions(&self) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.pending_transactions_iter().cloned().collect()
    }

    /// Returns all queued transactions.
    pub(crate) fn queued_transactions(&self) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.queued_transactions_iter().cloned().collect()
    }

    /// Returns all transactions in the validity pool.
    pub(crate) fn all_transactions(&self) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.all_transactions_iter().cloned().collect()
    }

    /// Returns all transaction hashes in the validity pool.
    pub(crate) fn all_hashes(&self) -> Vec<TxHash> {
        let mut hashes = Vec::new();
        for lane in self.lanes.values() {
            hashes.extend(lane.live_transactions().map(|transaction| *transaction.hash()));
        }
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
    /// `balances` no longer covers their `cost()`.
    pub(crate) fn unaffordable_transactions(
        &self,
        balances: impl IntoIterator<Item = (Address, U256)>,
    ) -> Vec<TxHash> {
        balances
            .into_iter()
            .flat_map(|(sender, balance)| {
                self.usage.sender_hashes.get(&sender).into_iter().flatten().filter(move |hash| {
                    self.hashes
                        .get(*hash)
                        .is_some_and(|transaction| *transaction.transaction.cost() > balance)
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

    /// Returns transactions for the given sender.
    pub(crate) fn transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.lanes
            .get(&LaneId::Protocol(sender))
            .into_iter()
            .flat_map(NonceLane::live_transactions)
            .cloned()
            .collect()
    }

    /// Returns pending transactions for the given sender.
    pub(crate) fn pending_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.lanes
            .get(&LaneId::Protocol(sender))
            .into_iter()
            .flat_map(NonceLane::consecutive_pending_transactions)
            .cloned()
            .collect()
    }

    /// Returns queued transactions for the given sender.
    pub(crate) fn queued_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        self.lanes
            .get(&LaneId::Protocol(sender))
            .into_iter()
            .flat_map(NonceLane::queued_transactions)
            .cloned()
            .collect()
    }

    /// Returns all senders present in the validity pool.
    pub(crate) fn unique_senders(&self) -> HashSet<Address> {
        self.lanes.keys().map(|LaneId::Protocol(sender)| *sender).collect()
    }

    /// Assigns a sender id for the lifetime of this transaction.
    fn acquire_sender_id(&mut self, transaction: &mut ValidPoolTransaction<T>) {
        let sender = transaction.sender();
        let sender_id = self.usage.sender_ids.acquire(sender);
        transaction.transaction_id = TransactionId::new(sender_id, transaction.nonce());
        transaction.authority_ids = None;
    }

    /// Inserts a validated transaction, anchoring its lane at `state_nonce`.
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

        let lane_id = LaneId::Protocol(transaction.sender());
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
        self.acquire_sender_id(&mut transaction);
        let transaction = Arc::new(transaction);

        // Keep the lane anchored to the state view used by validation. This may
        // move backward after a reorg lowers the on-chain account nonce, allowing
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

        self.refresh_lane_indexes(lane_id);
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
        update
    }

    /// Returns where `lane_id`'s cursor stands, or `None` when the lane is empty.
    pub(crate) fn lane_cursor(&self, lane_id: &LaneId) -> Option<LaneCursor> {
        self.lanes.get(lane_id).map(NonceLane::cursor)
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

    /// Lanes whose executable cursor sits past their canonical anchor, i.e.
    /// those relying on another store's pending run, with that anchor.
    pub(crate) const fn lanes_ahead_of_state(&self) -> &HashMap<LaneId, u64> {
        &self.ahead_of_state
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
            let Some(transaction) = self.hashes.get(hash) else {
                continue;
            };
            let lane_id = LaneId::Protocol(transaction.sender());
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
        let mut ordered_hashes: Vec<_> = hashes
            .iter()
            .filter_map(|hash| {
                let transaction = self.hashes.get(hash)?;
                Some((transaction.sender(), transaction.nonce(), *hash))
            })
            .collect();
        ordered_hashes.sort_unstable();

        // Mined nonces are consecutive per sender even where this pool holds
        // none of the intermediate hashes, so each lane resumes after its
        // highest mined nonce.
        let mut mined_heads: HashMap<LaneId, u64> = HashMap::default();
        for (sender, nonce, _) in &ordered_hashes {
            mined_heads.insert(LaneId::Protocol(*sender), *nonce);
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

    /// Records current account balances and advances the balance epoch.
    pub(crate) fn apply_balance_updates(
        &mut self,
        updates: impl IntoIterator<Item = (Address, U256)>,
    ) {
        self.usage.apply_balance_updates(updates);
    }

    /// Distrusts every validation in flight, for when balance updates may have
    /// been missed: their admissions are rejected.
    pub(crate) fn forget_balances(&mut self) {
        self.usage.forget_balances();
    }

    /// Records the sender balance a validation read after observing balance
    /// epoch `epoch`.
    ///
    /// A balance recorded by a later update wins. A sender with no recorded
    /// balance takes the newest retained update since `epoch`, or the
    /// validation's balance when none names it; if updates since `epoch` are
    /// no longer retained, its balance is unknown, until the
    /// next update or validation.
    pub(crate) fn record_validated_balance(&mut self, sender: Address, balance: U256, epoch: u64) {
        self.usage.record_validated_balance(sender, balance, epoch);
    }

    /// Returns a best-transactions iterator snapshot.
    /// With `skip_dormant`, the snapshot walks only ready lanes.
    pub(crate) fn best_transactions<O>(
        &self,
        ordering: O,
        base_fee: u64,
        skip_dormant: bool,
    ) -> BestTwoDTransactions<T, O>
    where
        O: TransactionOrdering<Transaction = T>,
    {
        if !skip_dormant {
            return BestTwoDTransactions::new(
                self.lanes.iter().map(|(id, lane)| (*id, lane)),
                ordering,
                base_fee,
            );
        }
        BestTwoDTransactions::new(
            self.ready_lanes.iter().filter_map(|id| Some((*id, self.lanes.get(id)?))),
            ordering,
            base_fee,
        )
    }

    /// Starts build `block_number` on `parent` and returns its id; the build
    /// owns the dormancy index until it seals or is abandoned. `None` while
    /// another build owns it. The index is kept only when `parent` is the tip
    /// and `pre_selection`, the writes made before selection, is known; those
    /// writes and the block's height then wake what they may satisfy.
    /// Otherwise it is discarded.
    pub(crate) fn begin_build(
        &mut self,
        parent: B256,
        block_number: u64,
        pre_selection: Option<&TransitionState>,
    ) -> Option<u64> {
        if self.dormancy.owner.is_some() {
            return None;
        }
        let on_tip = self.dormancy.tip.is_some_and(|tip| tip.hash == parent);
        match pre_selection.filter(|_| on_tip) {
            Some(transitions) => {
                let mut woken = self.dormancy.released_by(block_number);
                woken.extend(self.dormancy.affected_by_transitions(transitions));
                for hash in woken {
                    self.wake(hash);
                }
            }
            None => self.discard_dormancy(),
        }
        self.dormancy.builds += 1;
        self.dormancy.owner = Some(self.dormancy.builds);
        self.dormancy.height = block_number;
        self.dormancy.owner
    }

    /// Ends build `build`, which sealed `block_hash`: the block becomes the
    /// tip, and each of `parked` that is still pooled with the predicate it
    /// failed, as the root of a lane anchored at
    /// canonical state, becomes dormant. What the build carried is discarded
    /// first when the index lost its tip mid-build. Ignored unless `build`
    /// owns the index.
    pub(crate) fn seal_build(&mut self, build: u64, block_hash: B256, parked: BuildParks) {
        if self.dormancy.owner != Some(build) {
            return;
        }
        self.dormancy.owner = None;
        if self.dormancy.tip.is_none() {
            self.discard_dormancy();
        }
        self.dormancy.tip = Some(BlockNumHash::new(self.dormancy.height, block_hash));
        for (hash, predicate) in parked {
            let Some(slot) = self.dormant_slot(hash, &predicate) else { continue };
            self.dormancy.park(hash, slot, predicate);
            self.refresh_slot(slot);
        }
        ValidityPoolMetrics::dormant_transactions().set(self.dormancy.len() as f64);
    }

    /// Where `hash` would be dormant blocked on `predicate`: a pooled
    /// lane root anchored at canonical state, whose
    /// conditions hold `predicate`. A hash readmitted with other predicates
    /// does not qualify, because submitted predicates are not covered by it.
    fn dormant_slot(&self, hash: TxHash, predicate: &ValidityPredicate) -> Option<DormantSlot> {
        let transaction = self.hashes.get(&hash)?;
        if !transaction.transaction.validity_conditions().contains(predicate) {
            return None;
        }
        let lane_id = LaneId::Protocol(transaction.sender());
        let root = self.lanes.get(&lane_id)?.anchored_root()?;
        (*root.hash() == hash).then_some(DormantSlot::Lane(lane_id))
    }

    /// Discards the dormancy index when build `build` ends without sealing.
    pub(crate) fn abandon_build(&mut self, build: u64) {
        if self.dormancy.owner == Some(build) {
            self.dormancy.owner = None;
            self.discard_dormancy();
        }
    }

    /// Discards the dormancy index when canonical `block` is not the tip and
    /// comes from a reorg or is at or past the tip's height. A reorg onto the
    /// tip keeps it: the tip's hash fixes the state its entries failed on.
    pub(crate) fn observe_canonical(&mut self, block: BlockNumHash, reorg: bool) {
        if self
            .dormancy
            .tip
            .is_some_and(|tip| block != tip && (reorg || block.number >= tip.number))
        {
            self.discard_dormancy();
        }
    }

    /// Forgets the tip and makes every dormant transaction ready. While a
    /// build owns the index it only forgets the tip: the owner left the
    /// dormant transactions out of its snapshot and still needs their entries
    /// to wake them, so its seal or abandonment empties the index.
    fn discard_dormancy(&mut self) {
        self.dormancy.tip = None;
        if self.dormancy.owner.is_some() || self.dormancy.is_empty() {
            return;
        }
        for slot in self.dormancy.take_slots() {
            self.refresh_slot(slot);
        }
        ValidityPoolMetrics::dormancy_discards().increment(1);
        ValidityPoolMetrics::dormant_transactions().set(0.0);
    }

    /// The dormant transactions a commit that wrote `state` may satisfy.
    pub(crate) fn dormant_affected_by(&self, state: &TxStateChanges<'_>) -> Vec<TxHash> {
        if self.dormancy.is_empty() {
            return Vec::new();
        }
        self.dormancy.affected_by_state(state)
    }

    /// Wakes `hashes`, which a commit of build `build` may satisfy, returning
    /// those that were dormant. Wakes nothing unless `build` owns the index.
    pub(crate) fn wake_for_commit(
        &mut self,
        build: u64,
        hashes: &[TxHash],
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        if self.dormancy.owner != Some(build) {
            return Vec::new();
        }
        hashes.iter().filter_map(|hash| self.wake(*hash)).collect()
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
        self.refresh_slot(slot);
        self.hashes.get(&hash).cloned()
    }

    /// Updates snapshot eligibility after a dormancy change.
    fn refresh_slot(&mut self, slot: DormantSlot) {
        let DormantSlot::Lane(lane_id) = slot;
        self.refresh_lane_indexes(lane_id);
    }

    fn remove_hash(&mut self, hash: TxHash) -> Option<Arc<ValidPoolTransaction<T>>> {
        let transaction = self.hashes.get(&hash)?;
        let lane_id = LaneId::Protocol(transaction.sender());
        let nonce = transaction.nonce();
        let transaction = self.lanes.get_mut(&lane_id)?.remove(nonce)?;

        if self.lanes.get(&lane_id).is_some_and(|lane| lane.transactions.is_empty()) {
            self.lanes.remove(&lane_id);
        }
        self.hashes.remove(&hash);
        self.usage.remove(&transaction);
        self.refresh_lane_indexes(lane_id);
        Some(transaction)
    }
}

/// Snapshot iterator over the validity pool's pending runs.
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
        ordering: O,
        base_fee: u64,
    ) -> Self
    where
        T: 'a,
    {
        let capacity = |(lower, upper): (usize, Option<usize>)| upper.unwrap_or(lower);
        let mut snapshot = Vec::with_capacity(capacity(lanes.size_hint()));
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
        let candidates = BinaryHeap::from(
            snapshot
                .iter()
                .enumerate()
                .map(|(index, lane)| {
                    (BestTransactionPriority::new(&ordering, &lane.head, base_fee), index)
                })
                .collect::<Vec<_>>(),
        );
        Self { lanes: snapshot, candidates, lane_indexes, ordering, base_fee }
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
    /// iterator yielded: a lane of one
    /// has nothing left once yielded, so it is not indexed and this is a no-op.
    fn mark_invalid(&mut self, transaction: &Self::Item, _kind: InvalidPoolTransactionError) {
        if let Some(index) = self.lane_indexes.get(&LaneId::Protocol(transaction.sender())).copied()
        {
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
        time::Instant,
    };

    use alloy_consensus::{
        SignableTransaction, Transaction, TxEip1559, transaction::SignerRecoverable,
    };
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::TxKind;
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_chains::ChainConfig;
    use base_common_consensus::BaseTxEnvelope;
    use reth_transaction_pool::{PriceBumpConfig, Priority, TransactionOrigin};

    use super::*;
    use crate::{BaseOrdering, BasePooledTransaction, ValidityOperator, ValidityPredicate};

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

    fn signed_tx(signer: &PrivateKeySigner, nonce: u64, fee: u128) -> BasePooledTransaction {
        signed_tx_with_tip(signer, nonce, fee, fee)
    }

    fn signed_tx_with_tip(
        signer: &PrivateKeySigner,
        nonce: u64,
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> BasePooledTransaction {
        let tx = TxEip1559 {
            chain_id: test_chain_id(),
            nonce,
            gas_limit: 50_000,
            max_priority_fee_per_gas,
            max_fee_per_gas,
            to: TxKind::Call(Address::repeat_byte(0xEE)),
            ..Default::default()
        };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(signature));
        let recovered = envelope.clone().try_into_recovered().unwrap();
        BasePooledTransaction::new(recovered, envelope.encode_2718_len())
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
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        for index in 1..=lane_count {
            let transaction = valid_pool_transaction(signed_tx(&signer(), 0, index as u128));
            pool.insert_validated(transaction, 0).unwrap();
        }

        let ordering = CountingOrdering::default();
        let priority_evaluations = Arc::clone(&ordering.priority_evaluations);
        let yielded = pool.best_transactions(ordering, 0, false).count();

        assert_eq!(yielded, lane_count);
        priority_evaluations.load(Ordering::Relaxed)
    }

    fn run_best_transactions_wall_clock(lane_count: usize) {
        let signer = signer();
        let transaction = Arc::new(valid_pool_transaction(signed_tx(&signer, 0, 1_000)));

        let setup_started = Instant::now();
        let lanes: HashMap<LaneId, NonceLane<BasePooledTransaction>> = (1..=lane_count)
            .map(|index| {
                (
                    LaneId::Protocol(Address::left_padding_from(&index.to_be_bytes())),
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
    fn validity_replacement_requires_a_strictly_higher_fee_cap() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let predicate = ValidityPredicate::Balance {
            address: Address::ZERO,
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };
        let original = signed_tx_with_tip(&signer, 0, 10, 100)
            .with_validity_predicates(vec![predicate.clone()]);
        let original = valid_pool_transaction(original);
        let underpriced = signed_tx_with_tip(&signer, 0, 11, 100)
            .with_validity_predicates(vec![predicate.clone()]);
        let replacement =
            signed_tx_with_tip(&signer, 0, 0, 101).with_validity_predicates(vec![predicate]);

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
    fn pruning_mined_head_promotes_next_sequence_in_lane() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();

        let head = valid_pool_transaction(signed_tx(&signer, 0, 1_000));
        let head_hash = *head.hash();
        let queued = valid_pool_transaction(signed_tx(&signer, 1, 900));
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
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let stale: Vec<_> =
            (0..2).map(|nonce| valid_pool_transaction(signed_tx(&signer, nonce, 1_000))).collect();
        let stale_hashes: Vec<_> = stale.iter().map(|transaction| *transaction.hash()).collect();
        for transaction in stale {
            pool.insert_validated(transaction, 0).unwrap();
        }

        let next = valid_pool_transaction(signed_tx(&signer, 2, 1_000));
        let outcome = pool.insert_validated(next, 2).unwrap();

        assert_eq!(hashes(&outcome.anchor.discarded), stale_hashes);
        assert!(stale_hashes.iter().all(|hash| !pool.contains(hash)));
        assert_eq!(pool.all_hashes(), vec![outcome.outcome.hash]);
    }

    #[test]
    fn rejected_insert_leaves_the_lane_cursor_unchanged() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let head = valid_pool_transaction(signed_tx(&signer, 0, 1_000));
        let head_hash = *head.hash();
        pool.insert_validated(head, 0).unwrap();

        let too_low = valid_pool_transaction(signed_tx(&signer, 1, 1_000));
        assert!(pool.insert_validated(too_low, 2).is_err());
        assert!(pool.contains(&head_hash));
    }

    #[test]
    fn mined_nonce_past_a_gap_advances_the_cursor() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let [head, mined, next] =
            [0, 2, 3].map(|nonce| valid_pool_transaction(signed_tx(&signer, nonce, 1_000)));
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
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let [mined, other, next, successor] =
            [0, 1, 2, 3].map(|nonce| valid_pool_transaction(signed_tx(&signer, nonce, 1_000)));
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
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let pending: Vec<_> =
            (2..4).map(|nonce| valid_pool_transaction(signed_tx(&signer, nonce, 1_000))).collect();
        let pending_hashes: Vec<_> =
            pending.iter().map(|transaction| *transaction.hash()).collect();
        for transaction in pending {
            pool.insert_validated(transaction, 2).unwrap();
        }

        // A reorg rewinds the lane to 1; nonce 1 is not pooled.
        let later = valid_pool_transaction(signed_tx(&signer, 5, 1_000));
        let outcome = pool.insert_validated(later, 1).unwrap();

        assert_eq!(hashes(&outcome.anchor.queued), pending_hashes);
        assert!(outcome.anchor.discarded.is_empty());
        assert!(pool.pending_transactions().is_empty());
    }

    #[test]
    fn contiguous_lane_counts_full_run_as_pending() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();

        let first = valid_pool_transaction(signed_tx(&signer, 0, 1_000));
        let second = valid_pool_transaction(signed_tx(&signer, 1, 900));
        let third = valid_pool_transaction(signed_tx(&signer, 2, 800));
        let gap = valid_pool_transaction(signed_tx(&signer, 4, 700));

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
        let stale = Arc::new(valid_pool_transaction(signed_tx(&signer, 3, 1_000)));
        let first_pending = Arc::new(valid_pool_transaction(signed_tx(&signer, 5, 900)));
        let second_pending = Arc::new(valid_pool_transaction(signed_tx(&signer, 6, 800)));
        let queued = Arc::new(valid_pool_transaction(signed_tx(&signer, 10, 700)));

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
        let transaction = Arc::new(valid_pool_transaction(signed_tx(&signer, u64::MAX, 1_000)));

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
        let stale = Arc::new(valid_pool_transaction(signed_tx(&signer, 3, 1_000)));
        let pending = Arc::new(valid_pool_transaction(signed_tx(&signer, 5, 900)));
        let queued = Arc::new(valid_pool_transaction(signed_tx(&signer, 7, 800)));
        let lane_id = LaneId::Protocol(signer.address());

        let mut pool = ValidityPool::new(PriceBumpConfig::default());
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
        let transaction = Arc::new(valid_pool_transaction(signed_tx(&signer, u64::MAX, 1_000)));
        let lane_id = LaneId::Protocol(signer.address());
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
            BaseOrdering::coinbase_tip(),
            0,
        );
        assert_eq!(best.next().map(|transaction| *transaction.hash()), Some(*transaction.hash()));
        assert!(best.next().is_none());
    }

    #[test]
    fn insert_validated_classifies_u64_max_head_as_pending_without_overflow() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let transaction = valid_pool_transaction(signed_tx(&signer, u64::MAX, 1_000));

        let lane_id = LaneId::Protocol(signer.address());
        pool.lanes.insert(lane_id, NonceLane::new(LaneCursor::at(u64::MAX), BTreeMap::new()));

        let outcome = pool.insert_validated(transaction, u64::MAX).unwrap();

        assert!(matches!(outcome.outcome.state, AddedTransactionState::Pending));
    }

    #[test]
    fn prune_mined_does_not_wrap_lane_head_after_u64_max() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let head = Arc::new(valid_pool_transaction(signed_tx(&signer, u64::MAX, 1_000)));
        let head_hash = *head.hash();
        let lane_id = LaneId::Protocol(signer.address());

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
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();

        let first = valid_pool_transaction(signed_tx(&signer, 0, 1_000));
        let gap = valid_pool_transaction(signed_tx(&signer, 2, 800));
        let middle = valid_pool_transaction(signed_tx(&signer, 1, 900));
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
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();

        let first = valid_pool_transaction(signed_tx(&signer, 0, 1_000));
        let first_hash = *first.hash();
        let second = valid_pool_transaction(signed_tx(&signer, 1, 900));
        let second_hash = *second.hash();
        let third = valid_pool_transaction(signed_tx(&signer, 2, 800));
        let third_hash = *third.hash();
        let queued = valid_pool_transaction(signed_tx(&signer, 4, 700));

        pool.insert_validated(first, 0).unwrap();
        pool.insert_validated(second, 0).unwrap();
        pool.insert_validated(third, 0).unwrap();
        pool.insert_validated(queued, 0).unwrap();

        pool.prune_mined(&[third_hash, first_hash, second_hash]);

        let replacement = valid_pool_transaction(signed_tx(&signer, 2, 850));
        let error = pool.insert_validated(replacement, 3).unwrap_err();
        assert!(matches!(error.kind, PoolErrorKind::InvalidTransaction(_)));
    }

    #[test]
    fn mark_invalid_only_invalidates_matching_lane() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();

        let first_lane_head = valid_pool_transaction(signed_tx(&signer, 0, 1_000));
        let first_lane_head_hash = *first_lane_head.hash();
        let first_lane_next = valid_pool_transaction(signed_tx(&signer, 1, 900));
        let second_lane_head =
            valid_pool_transaction(signed_tx(&PrivateKeySigner::random(), 0, 950));
        let second_lane_head_hash = *second_lane_head.hash();

        pool.insert_validated(first_lane_head, 0).unwrap();
        pool.insert_validated(first_lane_next, 0).unwrap();
        pool.insert_validated(second_lane_head, 0).unwrap();

        let lane_to_invalidate = pool.get(&first_lane_head_hash).unwrap();
        let mut best = pool.best_transactions(BaseOrdering::coinbase_tip(), 0, false);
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
        let head = Arc::new(valid_pool_transaction(signed_tx(&signer, 0, 1_000)));
        let last = Arc::new(valid_pool_transaction(signed_tx(&signer, u64::MAX, 1_000)));
        let lane = NonceLane::new(
            LaneCursor::at(0),
            BTreeMap::from([(0, Arc::clone(&head)), (u64::MAX, Arc::clone(&last))]),
        );

        assert_eq!(lane.consecutive_pending_len(), 1);
        assert_eq!(lane.queued_len(), 1);
        assert_eq!(
            lane.queued_transactions().map(|transaction| *transaction.hash()).collect::<Vec<_>>(),
            vec![*last.hash()]
        );
    }

    #[test]
    fn a_held_lane_is_skipped_until_released() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let held_lane = LaneId::Protocol(signer.address());
        let rich: Vec<_> = (0..3)
            .map(|sequence| valid_pool_transaction(signed_tx(&signer, sequence, 1_000)))
            .collect();
        let poor = valid_pool_transaction(signed_tx(&PrivateKeySigner::random(), 0, 100));
        let rich_hashes: Vec<_> = rich.iter().map(|tx| *tx.hash()).collect();
        let poor_hash = *poor.hash();
        for transaction in rich {
            pool.insert_validated(transaction, 0).unwrap();
        }
        pool.insert_validated(poor, 0).unwrap();

        let mut best = pool.best_transactions(BaseOrdering::coinbase_tip(), 0, false);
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
    fn best_transactions_uses_effective_tip_across_validity_lanes() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();

        let low_tip_high_cap = valid_pool_transaction(signed_tx_with_tip(&signer, 0, 1, 100));
        let high_tip_lower_cap =
            valid_pool_transaction(signed_tx_with_tip(&PrivateKeySigner::random(), 0, 50, 50));
        let high_tip_hash = *high_tip_lower_cap.hash();

        pool.insert_validated(low_tip_high_cap, 0).unwrap();
        pool.insert_validated(high_tip_lower_cap, 0).unwrap();

        let mut best = pool.best_transactions(BaseOrdering::coinbase_tip(), 10, false);
        assert_eq!(best.next().map(|transaction| *transaction.hash()), Some(high_tip_hash));
    }

    #[test]
    fn equal_priority_prefers_earlier_submission_timestamp_across_validity_lanes() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let signer = signer();
        let now = Instant::now();

        let older = valid_pool_transaction_at(signed_tx_with_tip(&signer, 0, 10, 100), now);
        let older_hash = *older.hash();
        let newer = valid_pool_transaction_at(
            signed_tx_with_tip(&PrivateKeySigner::random(), 0, 10, 100),
            now + std::time::Duration::from_secs(1),
        );

        pool.insert_validated(older, 0).unwrap();
        pool.insert_validated(newer, 0).unwrap();

        let mut best = pool.best_transactions(BaseOrdering::coinbase_tip(), 10, false);
        assert_eq!(best.next().map(|transaction| *transaction.hash()), Some(older_hash));
    }

    #[test]
    fn sender_slot_cap_allows_gap_filling_heads_and_replacements() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default())
            .with_limits(SidecarLimits { max_account_slots: 2, ..SidecarLimits::unlimited() });
        let signer = signer();
        for nonce in 1..=2 {
            let queued = signed_tx(&signer, nonce, 1_000);
            pool.insert_validated(valid_pool_transaction(queued), 0).unwrap();
        }

        let over_cap = signed_tx(&signer, 3, 1_000);
        let error = pool.insert_validated(valid_pool_transaction(over_cap), 0).unwrap_err();
        assert!(matches!(error.kind, PoolErrorKind::SpammerExceededCapacity(_)));
        let gap_filling_head = signed_tx(&signer, 0, 1_000);
        pool.insert_validated(valid_pool_transaction(gap_filling_head), 0).unwrap();
        let replacement = signed_tx(&signer, 1, 2_000);
        let outcome = pool.insert_validated(valid_pool_transaction(replacement), 0).unwrap();
        assert!(outcome.replaced.is_some());
    }

    #[test]
    fn slots_are_released_when_a_cursor_advance_discards_transactions() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default())
            .with_limits(SidecarLimits { max_account_slots: 2, ..SidecarLimits::unlimited() });
        let signer = signer();
        for sequence in 0..2 {
            let transaction = signed_tx(&signer, sequence, 1_000);
            pool.insert_validated(valid_pool_transaction(transaction), 0).unwrap();
        }

        let update = pool.advance_lane_nonce(LaneId::Protocol(signer.address()), 2);
        assert_eq!(update.discarded.len(), 2);

        for sequence in 2..4 {
            let transaction = signed_tx(&signer, sequence, 1_000);
            pool.insert_validated(valid_pool_transaction(transaction), 2).unwrap();
        }
    }

    #[test]
    fn eviction_ranks_a_lane_by_its_cheapest_member_and_takes_its_tail() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let lane_signer = signer();
        let cheap_head = valid_pool_transaction(signed_tx(&lane_signer, 0, 50));
        let cheap_head_hash = *cheap_head.hash();
        let rich_tail = valid_pool_transaction(signed_tx(&lane_signer, 1, 5_000));
        let rich_tail_hash = *rich_tail.hash();
        let other = valid_pool_transaction(signed_tx(&signer(), 0, 1_000));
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
        let mut pool = ValidityPool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let now = Instant::now();
        let lane_signer = signer();

        // A high-bid tail lands first; a same-bid standalone candidate arrives
        // next; the lane's low-bid head, which gates the tail, arrives last.
        // The builder picks the standalone before the lane's tail, so the
        // lane, whose bottleneck bid is the newest, must evict its tail first.
        let rich_tail = valid_pool_transaction_at(signed_tx(&lane_signer, 1, 5_000), now);
        let rich_tail_hash = *rich_tail.hash();
        let honest = valid_pool_transaction_at(
            signed_tx(&signer(), 0, 100),
            now + std::time::Duration::from_secs(1),
        );
        let honest_hash = *honest.hash();
        let cheap_head = valid_pool_transaction_at(
            signed_tx(&lane_signer, 0, 100),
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
        let mut pool = ValidityPool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let now = Instant::now();
        let lane_signer = signer();

        // The tail, not the dearer head, sets the lane's bid, and it arrived
        // before the equally cheap standalone candidate. The lane dates from
        // when its bottleneck bid arrived — with the tail — so it outranks the
        // newer standalone and survives the capacity eviction.
        let head = valid_pool_transaction_at(signed_tx(&lane_signer, 0, 5_000), now);
        let head_hash = *head.hash();
        let tail = valid_pool_transaction_at(
            signed_tx(&lane_signer, 1, 100),
            now + std::time::Duration::from_secs(1),
        );
        let tail_hash = *tail.hash();
        let other = valid_pool_transaction_at(
            signed_tx(&signer(), 0, 100),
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
        let run_bid = run_cap.map(|cap| Bid::of(&signed_tx_with_tip(&sender, 0, 100, cap)));
        let first = u64::from(run_bid.is_some());
        let cursor = LaneCursor { state_nonce: 0, next_nonce: first, run_bid };
        let tail = valid_pool_transaction_at(signed_tx_with_tip(&sender, first + 1, 100, 500), now);
        let other = valid_pool_transaction_at(
            signed_tx_with_tip(&signer(), 0, 100, 500),
            now + std::time::Duration::from_secs(1),
        );
        let head = valid_pool_transaction_at(
            signed_tx_with_tip(&sender, first, head_tip, head_cap),
            now + std::time::Duration::from_secs(2),
        );
        // A cheaper last nonce is evicted first, so the remaining prefix must
        // be ranked afresh against the standalone transaction's tip of 100.
        // A head tying the tail on one component alone still dates the lane:
        // which component ranks it changes with the base fee.
        let last = valid_pool_transaction_at(
            signed_tx(&sender, first + 2, 50),
            now + std::time::Duration::from_secs(3),
        );
        let expected = [*last.hash(), if evict_lane { *tail.hash() } else { *other.hash() }];
        pool.insert_validated_at(tail, cursor, |_| Ok(())).unwrap();
        pool.insert_validated(other, 0).unwrap();
        pool.insert_validated_at(head, cursor, |_| Ok(())).unwrap();
        pool.insert_validated_at(last, cursor, |_| Ok(())).unwrap();

        assert_eq!(evicted_hashes(&mut pool), expected);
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

        // The late head differs from its older tail and from the standalone
        // on a bid component the builder does not rank by at this base fee,
        // and ties them on the one it does. The builder breaks that tie by
        // arrival, so it picks the earlier standalone before the head, and
        // the lane's tail is its last pick.
        let tail = valid_pool_transaction_at(signed_tx_with_tip(&lane_signer, 1, 100, 500), now);
        let tail_hash = *tail.hash();
        let standalone = valid_pool_transaction_at(
            signed_tx_with_tip(&signer(), 0, 100, 500),
            now + std::time::Duration::from_secs(1),
        );
        let standalone_hash = *standalone.hash();
        let head = valid_pool_transaction_at(
            signed_tx_with_tip(&lane_signer, 0, head_tip, head_cap),
            now + std::time::Duration::from_secs(2),
        );
        let head_hash = *head.hash();
        pool.insert_validated(tail, 0).unwrap();
        pool.insert_validated(standalone, 0).unwrap();
        pool.insert_validated(head, 0).unwrap();

        let built: Vec<_> = pool
            .best_transactions(BaseOrdering::coinbase_tip(), base_fee, false)
            .map(|transaction| *transaction.hash())
            .collect();
        assert_eq!(built, [standalone_hash, head_hash, tail_hash]);
        assert_eq!(evicted_hashes(&mut pool), [tail_hash]);
    }

    #[test]
    fn a_late_equal_bid_tail_never_outranks_an_earlier_standalone() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let now = Instant::now();
        let lane_signer = signer();

        // The lane's cheap head, a standalone of equal bid, and the lane's
        // tail of that same bid all arrive in that order. Dating the lane from
        // the head would rank its tail senior to the standalone, which arrived
        // before it; the tail is the newest equal-bid candidate and evicts.
        let cheap_head = valid_pool_transaction_at(signed_tx(&lane_signer, 0, 100), now);
        let cheap_head_hash = *cheap_head.hash();
        let standalone = valid_pool_transaction_at(
            signed_tx(&signer(), 0, 100),
            now + std::time::Duration::from_secs(1),
        );
        let standalone_hash = *standalone.hash();
        let equal_bid_tail = valid_pool_transaction_at(
            signed_tx(&lane_signer, 1, 100),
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
    fn full_validity_pool_of_queued_spam_still_admits_a_cheaper_pending_head() {
        let mut pool = ValidityPool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(2, usize::MAX),
            ..SidecarLimits::unlimited()
        });
        let spam: Vec<_> = (0..2)
            .map(|_| {
                let gapped = valid_pool_transaction(signed_tx(&signer(), 1, 1_000_000));
                let hash = *gapped.hash();
                pool.insert_validated(gapped, 0).unwrap();
                hash
            })
            .collect();
        assert_eq!(pool.pending_and_queued_txn_count(), (0, 2));
        let honest = valid_pool_transaction(signed_tx(&signer(), 0, 100));
        let honest_hash = *honest.hash();
        pool.insert_validated(honest, 0).unwrap();

        let evicted: Vec<_> =
            pool.evict_over_capacity().iter().map(|transaction| *transaction.hash()).collect();

        assert_eq!(evicted.len(), 1);
        assert!(spam.contains(&evicted[0]), "a queued transaction is evicted first");
        assert!(pool.contains(&honest_hash), "the pending head survives");
    }

    fn capped_pool(capacity: usize) -> ValidityPool<BasePooledTransaction> {
        ValidityPool::new(PriceBumpConfig::default()).with_limits(SidecarLimits {
            capacity: SubPoolLimit::new(capacity, usize::MAX),
            ..SidecarLimits::unlimited()
        })
    }

    fn evicted_hashes(pool: &mut ValidityPool<BasePooledTransaction>) -> Vec<TxHash> {
        pool.evict_over_capacity().iter().map(|transaction| *transaction.hash()).collect()
    }

    #[test]
    fn filling_a_gap_ranks_the_lane_tail_as_pending() {
        let mut pool = capped_pool(2);
        let lane_signer = signer();
        let gapped = valid_pool_transaction(signed_tx(&lane_signer, 1, 1_000_000));
        let gapped_hash = *gapped.hash();
        let cheap = valid_pool_transaction(signed_tx(&signer(), 0, 100));
        let cheap_hash = *cheap.hash();
        pool.insert_validated(gapped, 0).unwrap();
        pool.insert_validated(cheap, 0).unwrap();
        pool.insert_validated(valid_pool_transaction(signed_tx(&lane_signer, 0, 2_000)), 0)
            .unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![cheap_hash]);
        assert!(pool.contains(&gapped_hash));
    }

    #[test]
    fn moving_a_cursor_behind_a_gap_ranks_the_lane_tail_as_queued() {
        let mut pool = capped_pool(2);
        let lane_signer = signer();
        let rich = valid_pool_transaction(signed_tx(&lane_signer, 5, 1_000_000));
        let rich_hash = *rich.hash();
        pool.insert_validated(rich, 5).unwrap();
        pool.set_lane_nonce(LaneId::Protocol(lane_signer.address()), 4);
        let cheap = valid_pool_transaction(signed_tx(&signer(), 0, 100));
        let cheap_hash = *cheap.hash();
        pool.insert_validated(cheap, 0).unwrap();
        pool.insert_validated(valid_pool_transaction(signed_tx(&signer(), 0, 200)), 0).unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![rich_hash]);
        assert!(pool.contains(&cheap_hash));
    }

    #[test]
    fn evicting_a_lane_tail_exposes_the_next_one() {
        let mut pool = capped_pool(0);
        let lane_signer = signer();
        let head = valid_pool_transaction(signed_tx(&lane_signer, 0, 100));
        let head_hash = *head.hash();
        let tail = valid_pool_transaction(signed_tx(&lane_signer, 1, 100));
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
                let transaction = valid_pool_transaction(signed_tx(&attacker, nonce, fee));
                spam.push(*transaction.hash());
                pool.insert_validated(transaction, 0).unwrap();
            }
        }

        let mut honest = Vec::new();
        for _ in 0..4 {
            let transaction = valid_pool_transaction(signed_tx(&signer(), 0, 1_000));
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
    fn lanes_below_the_base_fee_rank_with_gapped_lanes() {
        let mut pool = capped_pool(2);
        pool.set_base_fee(1_000);
        let underpriced = valid_pool_transaction(signed_tx(&signer(), 0, 500));
        let underpriced_hash = *underpriced.hash();
        let gapped = valid_pool_transaction(signed_tx(&signer(), 1, 2_000));
        let gapped_hash = *gapped.hash();
        let honest = valid_pool_transaction(signed_tx(&signer(), 0, 1_000));
        let honest_hash = *honest.hash();
        for transaction in [underpriced, gapped, honest] {
            pool.insert_validated(transaction, 0).unwrap();
        }

        assert_eq!(evicted_hashes(&mut pool), vec![underpriced_hash]);
        assert!(pool.contains(&gapped_hash) && pool.contains(&honest_hash));
    }

    #[test]
    fn executable_candidates_are_evicted_by_tip_not_fee_cap() {
        let mut pool = capped_pool(1);
        pool.set_base_fee(10);
        let inflated_cap = valid_pool_transaction(signed_tx_with_tip(&signer(), 0, 0, 100));
        let inflated_cap_hash = *inflated_cap.hash();
        let tipping = valid_pool_transaction(signed_tx_with_tip(&signer(), 0, 1, 50));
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
        let thin_cap = valid_pool_transaction(signed_tx_with_tip(&signer(), 0, 1_000, 11));
        let thin_cap_hash = *thin_cap.hash();
        let tipping = valid_pool_transaction(signed_tx_with_tip(&signer(), 0, 5, 100));
        let tipping_hash = *tipping.hash();
        pool.insert_validated(thin_cap, 0).unwrap();
        pool.insert_validated(tipping, 0).unwrap();

        assert_eq!(evicted_hashes(&mut pool), vec![thin_cap_hash]);
        assert!(pool.contains(&tipping_hash));
    }

    #[test]
    fn a_base_fee_change_can_flip_the_eviction_order() {
        let mut pool = capped_pool(0);
        let high_cap = valid_pool_transaction(signed_tx_with_tip(&signer(), 0, 2, 100));
        let high_cap_hash = *high_cap.hash();
        let low_cap = valid_pool_transaction(signed_tx_with_tip(&signer(), 0, 5, 12));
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
    fn a_cursor_ahead_of_state_makes_the_run_behind_it_executable() {
        let signer = signer();
        let lane = LaneId::Protocol(signer.address());
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let run_bid = Some(Bid::of(&signed_tx_with_tip(&signer, 1, 0, 1_000)));
        let cursor = LaneCursor { state_nonce: 0, next_nonce: 2, run_bid };

        let behind = valid_pool_transaction(signed_tx_with_tip(&signer, 1, 0, 1_000));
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

        let head = valid_pool_transaction(signed_tx_with_tip(&signer, 2, 0, 1_000));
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
    fn set_lane_cursor_moves_the_executable_cursor_in_both_directions() {
        let signer = signer();
        let lane = LaneId::Protocol(signer.address());
        let mut pool = ValidityPool::new(PriceBumpConfig::default());
        let run_bid = Some(Bid::of(&signed_tx_with_tip(&signer, 1, 0, 1_000)));
        let ahead = LaneCursor { state_nonce: 0, next_nonce: 2, run_bid };
        let [second, third] = [2, 3]
            .map(|nonce| valid_pool_transaction(signed_tx_with_tip(&signer, nonce, 0, 1_000)));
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
}
