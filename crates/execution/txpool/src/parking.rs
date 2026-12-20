//! Lane-aware parking over an existing best-transactions iterator.

use std::{
    collections::{BinaryHeap, VecDeque},
    sync::Arc,
};

use alloy_primitives::{
    Address, B256, TxHash, U256,
    map::{HashMap, hash_map::Entry},
};
use reth_transaction_pool::{
    BestTransactions, BestTransactionsAttributes, EthPoolTransaction, PoolTransaction,
    TransactionOrdering, TransactionPool, ValidPoolTransaction, error::InvalidPoolTransactionError,
    noop::NoopTransactionPool,
};
use revm::{database::TransitionState, state::EvmState};

use crate::{
    BasePooledTx, BestTransactionPriority, DEFAULT_VALIDITY_BUDGET_CUTOFF, DormancyBuild,
    UnifiedTipOrdering, ValidityBudget, ValidityBudgetHandle,
    best::{CommitGate, MergeBestTransactions},
};

/// A sequential transaction lane whose members must execute in nonce order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BestTransactionLane {
    /// Transaction sender whose nonces define the lane.
    pub sender: Address,
    /// Nonce channel key, with zero representing the protocol nonce lane.
    pub nonce_key: U256,
}

/// Iteration-local state for a sequential transaction lane.
#[derive(Debug)]
pub enum BestTransactionLaneState<T>
where
    T: PoolTransaction,
{
    /// The lane has an unresolved head and buffers any descendants yielded by the source.
    Occupied(VecDeque<Arc<ValidPoolTransaction<T>>>),
    /// The lane's head is held and none of its descendants has been pulled yet.
    Held,
    /// The lane was terminally invalidated and is excluded for the remainder of the iterator.
    Invalid,
}

impl BestTransactionLane {
    /// Returns the sequential lane for a transaction, or `None` for an independent nonce-free
    /// Base transaction.
    pub fn for_transaction<T>(transaction: &Arc<ValidPoolTransaction<T>>) -> Option<Self>
    where
        T: BasePooledTx,
    {
        let nonce_key = transaction.transaction.base_tx_nonce_channel_key();
        if nonce_key.is_none() && transaction.transaction.is_base_tx_nonce_free() {
            return None;
        }
        Some(Self { sender: transaction.sender(), nonce_key: nonce_key.unwrap_or_default() })
    }
}

/// Extra lifecycle operations required to temporarily park best transactions.
pub trait ParkableBestTransactions<T>:
    BestTransactions<Item = Arc<ValidPoolTransaction<T>>>
where
    T: PoolTransaction,
{
    /// Temporarily parks a transaction that was yielded by this iterator.
    fn park(&mut self, transaction: &Arc<ValidPoolTransaction<T>>);

    /// Makes a parked transaction eligible to compete by priority again.
    fn promote(&mut self, transaction_hash: TxHash) -> bool;

    /// Invalidates a parked transaction for the remainder of this iterator.
    fn discard_parked(
        &mut self,
        transaction_hash: TxHash,
        kind: InvalidPoolTransactionError,
    ) -> bool;

    /// Records that a yielded transaction committed and releases its lane successor.
    fn mark_committed(&mut self, transaction: &Arc<ValidPoolTransaction<T>>);

    /// Offers the dormant transactions a committed transaction's `state` may satisfy, each
    /// followed by the rest of its lane, and returns whether it offered any. The default keeps no
    /// dormancy index and wakes nothing.
    fn wake_by_state(&mut self, _state: &EvmState) -> bool {
        false
    }
}

/// A woken dormant transaction followed by the rest of its lane, in nonce order.
pub type WokenLane<T> = (Arc<ValidPoolTransaction<T>>, Vec<Arc<ValidPoolTransaction<T>>>);

/// Wakes the dormant transactions a commit that wrote the given state may satisfy.
pub type DormancyWake<T> = Box<dyn Fn(&EvmState) -> Vec<WokenLane<T>> + Send + Sync>;

/// A transaction pool that can create lane-aware parkable best iterators.
pub trait ParkableTransactionPool: TransactionPool
where
    Self::Transaction: BasePooledTx,
{
    /// Returns a parkable best iterator using the supplied fee attributes. For the build that
    /// owns the dormancy index, `dormancy`, it leaves dormant transactions out and offers them
    /// again when a commit wakes them.
    ///
    /// The iterator is a snapshot of every store taken when it is created:
    /// transactions added afterwards are not yielded, so a block build only
    /// sees transactions that arrived before it started. The exception is a
    /// lane a commit wakes from dormancy, which rejoins with its current run.
    /// Each attempt to acquire the validity store's snapshot read lock waits at most
    /// `validity_budget.lock_acquire_cap()` and charges its elapsed wait to
    /// `validity_budget`; iteration charges `validity_budget` and stops offering
    /// validity transactions once it is exhausted.
    fn best_transactions_with_attributes_and_parking(
        &self,
        attributes: BestTransactionsAttributes,
        dormancy: Option<&DormancyBuild>,
        validity_budget: ValidityBudgetHandle,
    ) -> Box<dyn ParkableBestTransactions<Self::Transaction>>;

    /// Starts a build of block `block_number` on `parent` against the pool's dormancy index,
    /// after the build applied `pre_selection` writes such as system calls and deposits, and
    /// before it takes its snapshot. Waiting for the index is bounded by `budget`'s lock cap and
    /// charged to `budget`; deferred finishes and the wakes the start runs use a fresh lifecycle
    /// budget capped at the default cutoff, so they cannot spend the build's selection budget.
    /// Wakes the lifecycle budget cannot afford are left to the next build, as a missed commit
    /// wake is. Returns `None` if `budget` is exhausted, the pool has no index or another build
    /// owns it, the index is not acquired within `budget`'s lock cap, or a discard the start owes
    /// the index runs out of its lifecycle budget before emptying it.
    fn begin_dormancy_build(
        &self,
        _parent: B256,
        _block_number: u64,
        _pre_selection: Option<&TransitionState>,
        _budget: &ValidityBudgetHandle,
    ) -> Option<DormancyBuild> {
        None
    }
}

/// A ready transaction paired with its optional lane state.
pub type ReadyEntry<T> = (Arc<ValidPoolTransaction<T>>, Option<BestTransactionLane>);

/// Priority-ordered ready transactions with their lane state.
#[derive(Debug)]
pub struct ReadyBucket<T: BasePooledTx, P: Ord + Clone> {
    map: HashMap<TxHash, ReadyEntry<T>>,
    heap: BinaryHeap<(BestTransactionPriority<P>, TxHash)>,
}

impl<T: BasePooledTx, P: Ord + Clone> Default for ReadyBucket<T, P> {
    fn default() -> Self {
        Self { map: HashMap::default(), heap: BinaryHeap::new() }
    }
}

impl<T: BasePooledTx, P: Ord + Clone> ReadyBucket<T, P> {
    fn contains(&self, hash: &TxHash) -> bool {
        self.map.contains_key(hash)
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn insert(&mut self, hash: TxHash, entry: ReadyEntry<T>, priority: BestTransactionPriority<P>) {
        self.map.insert(hash, entry);
        self.heap.push((priority, hash));
    }

    fn peek_priority(
        &mut self,
        lanes: &HashMap<BestTransactionLane, BestTransactionLaneState<T>>,
    ) -> Option<&BestTransactionPriority<P>> {
        while let Some(&(_, hash)) = self.heap.peek() {
            let live = self.map.get(&hash).map(|(_, lane)| !lane_is_invalid(lanes, *lane));
            if live == Some(true) {
                break;
            }
            if live == Some(false) {
                self.map.remove(&hash);
            }
            self.heap.pop();
        }
        self.heap.peek().map(|(priority, _)| priority)
    }

    fn pop(
        &mut self,
        lanes: &HashMap<BestTransactionLane, BestTransactionLaneState<T>>,
    ) -> Option<ReadyEntry<T>> {
        loop {
            let (_, hash) = self.heap.pop()?;
            if let Some(entry) = self.map.remove(&hash)
                && !lane_is_invalid(lanes, entry.1)
            {
                return Some(entry);
            }
        }
    }
}

fn lane_is_invalid<T: BasePooledTx>(
    lanes: &HashMap<BestTransactionLane, BestTransactionLaneState<T>>,
    lane: Option<BestTransactionLane>,
) -> bool {
    lane.is_some_and(|lane| matches!(lanes.get(&lane), Some(BestTransactionLaneState::Invalid)))
}

/// Lane-aware parking over an existing best-transactions iterator.
///
/// The inner iterator remains responsible for nonce contiguity and source ordering. This adapter
/// buffers descendants that the inner iterator unlocks while an earlier member of their lane is
/// parked or waiting for an execution outcome, and offers dormant transactions a commit wakes.
pub struct ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    inner: I,
    ordering: O,
    base_fee: u64,
    source_head: Option<ReadyEntry<T>>,
    lanes: HashMap<BestTransactionLane, BestTransactionLaneState<T>>,
    parked: HashMap<TxHash, ReadyEntry<T>>,
    standard_ready: ReadyBucket<T, O::PriorityValue>,
    validity_ready: ReadyBucket<T, O::PriorityValue>,
    wake: Option<DormancyWake<T>>,
    validity_budget: ValidityBudgetHandle,
    commit_gate: Option<CommitGate>,
}

impl<T, I, O> std::fmt::Debug for ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParkedBestTransactions")
            .field("lanes", &self.lanes.len())
            .field("parked", &self.parked.len())
            .field("ready", &(self.standard_ready.len() + self.validity_ready.len()))
            .field("wake", &self.wake.is_some())
            .finish_non_exhaustive()
    }
}

impl<T, I, O> ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    /// Creates a lane-aware parking adapter.
    pub fn new(inner: I, ordering: O, base_fee: u64) -> Self {
        Self {
            inner,
            ordering,
            base_fee,
            source_head: None,
            lanes: HashMap::default(),
            parked: HashMap::default(),
            standard_ready: ReadyBucket::default(),
            validity_ready: ReadyBucket::default(),
            wake: None,
            validity_budget: ValidityBudget::shared(DEFAULT_VALIDITY_BUDGET_CUTOFF),
            commit_gate: None,
        }
    }

    /// Offers the dormant transactions `wake` returns for each commit.
    pub fn with_dormancy_wake(mut self, wake: Option<DormancyWake<T>>) -> Self {
        self.wake = wake;
        self
    }

    /// Charges validity scanning to `budget` and stops offering validity candidates when it is
    /// exhausted.
    pub fn with_validity_budget(mut self, budget: ValidityBudgetHandle) -> Self {
        self.validity_budget = budget;
        self
    }

    /// Reports committed slots to the merge iterator through `gate`.
    pub(crate) fn with_commit_gate(mut self, gate: CommitGate) -> Self {
        self.commit_gate = Some(gate);
        self
    }

    /// Offers a transaction the source never yielded, followed in its lane by `run`, as if it had
    /// been parked and promoted. Skipped when the iterator already holds a member of its lane.
    pub fn inject(
        &mut self,
        transaction: Arc<ValidPoolTransaction<T>>,
        run: Vec<Arc<ValidPoolTransaction<T>>>,
    ) {
        let lane = BestTransactionLane::for_transaction(&transaction);
        if let Some(lane) = lane {
            match self.lanes.entry(lane) {
                Entry::Occupied(_) => return,
                Entry::Vacant(vacant) => {
                    vacant.insert(BestTransactionLaneState::Occupied(run.into()));
                }
            }
        }
        self.push_ready(transaction, lane);
    }

    /// Returns a complete priority key for a transaction.
    pub fn priority(
        &self,
        transaction: &Arc<ValidPoolTransaction<T>>,
    ) -> BestTransactionPriority<O::PriorityValue> {
        BestTransactionPriority::new(&self.ordering, transaction, self.base_fee)
    }

    /// Adds a transaction and its sequential lane to the priority-ordered ready set.
    pub fn push_ready(
        &mut self,
        transaction: Arc<ValidPoolTransaction<T>>,
        lane: Option<BestTransactionLane>,
    ) {
        let hash = *transaction.hash();
        if self.standard_ready.contains(&hash) || self.validity_ready.contains(&hash) {
            return;
        }
        let priority = self.priority(&transaction);
        if transaction.transaction.validity_conditions().is_empty() {
            self.standard_ready.insert(hash, (transaction, lane), priority);
        } else {
            self.validity_ready.insert(hash, (transaction, lane), priority);
        }
    }

    /// Releases the next buffered transaction in a committed lane.
    pub fn release_lane(&mut self, lane: BestTransactionLane) {
        let next = match self.lanes.entry(lane) {
            Entry::Occupied(mut entry) => match entry.get_mut() {
                BestTransactionLaneState::Occupied(buffered) => {
                    let next = buffered.pop_front();
                    if next.is_none() {
                        entry.remove();
                    }
                    next
                }
                BestTransactionLaneState::Held => {
                    entry.remove();
                    return;
                }
                BestTransactionLaneState::Invalid => return,
            },
            Entry::Vacant(_) => return,
        };
        if let Some(next) = next {
            self.push_ready(next, Some(lane));
        }
    }

    /// Terminally invalidates a lane for the remainder of this iterator.
    ///
    /// Buffered descendants have already been consumed from `inner`. Invalidating the yielded lane
    /// head notifies `inner`, whose lane bookkeeping excludes its remaining descendants.
    ///
    /// Parked and ready members of the lane are not removed here: the build loop invalidates a
    /// lane on every rejection, and scanning both maps each time costs O(parked + ready) per
    /// rejection. [`BestTransactionLaneState::Invalid`] is terminal, so `promote`, `discard_parked`,
    /// [`Self::ready_priority`], and [`Self::pop_ready`] drop those members when they next touch
    /// them.
    pub fn invalidate_lane(&mut self, lane: BestTransactionLane) {
        self.lanes.insert(lane, BestTransactionLaneState::Invalid);
        if self.source_head.as_ref().is_some_and(|(_, head_lane)| *head_lane == Some(lane)) {
            self.source_head = None;
        }
    }

    /// Returns whether `lane` was terminally invalidated during this iteration.
    pub fn is_lane_invalid(&self, lane: Option<BestTransactionLane>) -> bool {
        lane.is_some_and(|lane| {
            matches!(self.lanes.get(&lane), Some(BestTransactionLaneState::Invalid))
        })
    }

    /// Pulls through blocked descendants until the next source candidate is lane-eligible.
    ///
    /// Consuming occupied-lane descendants is the intentionally naive BASE-253 implementation:
    /// the source only exposes other lanes after these transactions are pulled and buffered. The
    /// `Invalid` arm is defensive because terminal invalidation is already forwarded to `inner`,
    /// whose [`BestTransactions`] contract excludes the invalid transaction's descendants.
    ///
    /// A held head's lane buffers only the head's direct successor, which is marked invalid in
    /// `inner` so the source drops the rest of the lane instead of handing it over member by
    /// member. The head can still commit with its successor in this build; later members wait for
    /// the next one.
    pub fn fill_source_head(&mut self) {
        if self.validity_budget.is_exhausted()
            && self.source_head.as_ref().is_some_and(|(transaction, _)| {
                !transaction.transaction.validity_conditions().is_empty()
            })
        {
            self.source_head = None;
        }
        loop {
            while self.source_head.is_none() {
                let Some(transaction) = self.inner.next() else {
                    break;
                };
                let is_validity = !transaction.transaction.validity_conditions().is_empty();
                if is_validity {
                    if self.validity_budget.is_exhausted() {
                        continue;
                    }
                    if !self.validity_budget.charge_inner_scan() {
                        self.validity_budget.disable();
                        continue;
                    }
                }
                let lane = BestTransactionLane::for_transaction(&transaction);
                if let Some(state) = lane.and_then(|lane| self.lanes.get_mut(&lane)) {
                    match state {
                        BestTransactionLaneState::Invalid => continue,
                        BestTransactionLaneState::Occupied(buffered) => {
                            buffered.push_back(transaction)
                        }
                        BestTransactionLaneState::Held => {
                            let kind = MergeBestTransactions::<T, O>::predecessor_invalid(
                                transaction.nonce(),
                            );
                            self.inner.mark_invalid(&transaction, kind);
                            *state =
                                BestTransactionLaneState::Occupied(VecDeque::from([transaction]));
                        }
                    }
                    continue;
                }
                self.source_head = Some((transaction, lane));
            }
            if self.validity_budget.is_exhausted() {
                self.validity_budget.disable();
                if self.source_head.as_ref().is_some_and(|(transaction, _)| {
                    !transaction.transaction.validity_conditions().is_empty()
                }) {
                    self.source_head = None;
                    // Drop only the exhausted validity head; keep pulling until the
                    // source yields a standard candidate or is exhausted.
                    continue;
                }
            }
            break;
        }
    }

    /// Removes stale and invalid-lane heap entries and returns the highest-priority ready key.
    pub fn ready_priority(&mut self) -> Option<&BestTransactionPriority<O::PriorityValue>> {
        let standard = self.standard_ready.peek_priority(&self.lanes).cloned();
        let validity = if self.validity_budget.is_exhausted() {
            None
        } else {
            self.validity_ready.peek_priority(&self.lanes).cloned()
        };
        let take_validity = match (&standard, &validity) {
            (Some(standard), Some(validity)) => validity > standard,
            (None, Some(_)) => true,
            _ => false,
        };
        if take_validity {
            self.validity_ready.peek_priority(&self.lanes)
        } else {
            self.standard_ready.peek_priority(&self.lanes)
        }
    }

    /// Pops the highest-priority ready transaction and its sequential lane, skipping stale heap
    /// entries and members of invalidated lanes.
    pub fn pop_ready(
        &mut self,
    ) -> Option<(Arc<ValidPoolTransaction<T>>, Option<BestTransactionLane>)> {
        let standard = self.standard_ready.peek_priority(&self.lanes).cloned();
        let validity = if self.validity_budget.is_exhausted() {
            None
        } else {
            self.validity_ready.peek_priority(&self.lanes).cloned()
        };
        let take_validity = match (&standard, &validity) {
            (Some(standard), Some(validity)) => validity > standard,
            (None, Some(_)) => true,
            _ => false,
        };
        if take_validity {
            self.validity_ready.pop(&self.lanes)
        } else {
            self.standard_ready.pop(&self.lanes)
        }
    }

    /// Records a transaction as yielded and occupies its sequential lane.
    pub fn record_yielded(
        &mut self,
        transaction: Arc<ValidPoolTransaction<T>>,
        lane: Option<BestTransactionLane>,
    ) -> Arc<ValidPoolTransaction<T>> {
        if let Some(lane) = lane {
            self.lanes
                .entry(lane)
                .or_insert_with(|| BestTransactionLaneState::Occupied(VecDeque::new()));
        }
        transaction
    }
}

impl<T, I, O> Iterator for ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    type Item = Arc<ValidPoolTransaction<T>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.fill_source_head();

        let ready_priority = self.ready_priority().cloned();
        let source_priority = self.source_head.as_ref().map(|(source, _)| self.priority(source));
        let take_ready = match (source_priority, ready_priority) {
            (Some(source), Some(ready)) => ready >= source,
            (None, Some(_)) => true,
            (Some(_), None) => false,
            (None, None) => return None,
        };

        let (transaction, lane) = if take_ready {
            self.pop_ready().expect("ready priority requires a ready transaction")
        } else {
            self.source_head.take().expect("source priority requires a source transaction")
        };
        Some(self.record_yielded(transaction, lane))
    }
}

impl<T, I, O> BestTransactions for ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    fn mark_invalid(&mut self, transaction: &Self::Item, kind: InvalidPoolTransactionError) {
        if let Some(lane) = BestTransactionLane::for_transaction(transaction) {
            self.invalidate_lane(lane);
        }
        self.inner.mark_invalid(transaction, kind);
    }

    fn no_updates(&mut self) {
        self.inner.no_updates();
    }

    fn set_skip_blobs(&mut self, skip_blobs: bool) {
        self.inner.set_skip_blobs(skip_blobs);
    }
}

impl<T, I, O> ParkableBestTransactions<T> for ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    fn park(&mut self, transaction: &Arc<ValidPoolTransaction<T>>) {
        let lane = BestTransactionLane::for_transaction(transaction);
        // A parked head with nothing buffered yet is held like one parked at the source.
        if let Some(state) = lane.and_then(|lane| self.lanes.get_mut(&lane))
            && matches!(state, BestTransactionLaneState::Occupied(buffered) if buffered.is_empty())
        {
            *state = BestTransactionLaneState::Held;
        }
        self.parked.insert(*transaction.hash(), (Arc::clone(transaction), lane));
    }

    fn promote(&mut self, transaction_hash: TxHash) -> bool {
        let Some((transaction, lane)) = self.parked.remove(&transaction_hash) else {
            return false;
        };
        if self.is_lane_invalid(lane) {
            return false;
        }
        self.push_ready(transaction, lane);
        true
    }

    fn discard_parked(
        &mut self,
        transaction_hash: TxHash,
        kind: InvalidPoolTransactionError,
    ) -> bool {
        let Some((transaction, lane)) = self.parked.remove(&transaction_hash) else {
            return false;
        };
        if self.is_lane_invalid(lane) {
            return false;
        }
        if let Some(lane) = lane {
            self.invalidate_lane(lane);
        }
        self.inner.mark_invalid(&transaction, kind);
        true
    }

    fn mark_committed(&mut self, transaction: &Arc<ValidPoolTransaction<T>>) {
        if let Some(lane) = BestTransactionLane::for_transaction(transaction) {
            self.release_lane(lane);
        }
        if let Some(gate) = &self.commit_gate {
            gate.commit(transaction);
            // A commit in a lane with bridged descendants can release successors that `inner`
            // holds until its next poll. A source head pulled before this commit would otherwise
            // be yielded ahead of them, so it competes from the ready heap instead and `inner` is
            // polled. Other commits leave the source head in place.
            if let Some(committed_lane) = BestTransactionLane::for_transaction(transaction)
                && gate.has_bridged_lane((committed_lane.sender, committed_lane.nonce_key))
                && let Some((head, lane)) = self.source_head.take()
            {
                if let Some(lane) = lane {
                    self.lanes
                        .entry(lane)
                        .or_insert_with(|| BestTransactionLaneState::Occupied(VecDeque::new()));
                }
                self.push_ready(head, lane);
            }
        }
    }

    fn wake_by_state(&mut self, state: &EvmState) -> bool {
        let Some(wake) = &self.wake else { return false };
        let woken = wake(state);
        let any = !woken.is_empty();
        for (transaction, run) in woken {
            self.inject(transaction, run);
        }
        any
    }
}

/// A noop pool holds no transactions, so parking over its empty best iterator is vacuous.
impl<T> ParkableTransactionPool for NoopTransactionPool<T>
where
    T: BasePooledTx + EthPoolTransaction,
{
    fn best_transactions_with_attributes_and_parking(
        &self,
        attributes: BestTransactionsAttributes,
        _dormancy: Option<&DormancyBuild>,
        _validity_budget: ValidityBudgetHandle,
    ) -> Box<dyn ParkableBestTransactions<Self::Transaction>> {
        Box::new(ParkedBestTransactions::new(
            std::iter::empty(),
            UnifiedTipOrdering::default(),
            attributes.basefee,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        time::{Duration, Instant},
    };

    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::Bytes;
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_chains::ChainConfig;
    use base_common_consensus::{
        BasePooledTransaction as ConsensusPooledTransaction, TxBase, TxBaseConstants, TxBaseSigned,
    };
    use reth_primitives_traits::Recovered;
    use reth_transaction_pool::{TransactionOrigin, identifier::TransactionId};

    use super::*;
    use crate::{BaseOrdering, BasePooledTransaction, ValidityOperator, ValidityPredicate};

    #[derive(Debug)]
    struct StaticBestTransactions {
        transactions: VecDeque<Arc<ValidPoolTransaction<BasePooledTransaction>>>,
        pulls: usize,
        delay: Option<Duration>,
    }

    impl StaticBestTransactions {
        fn new(transactions: Vec<Arc<ValidPoolTransaction<BasePooledTransaction>>>) -> Self {
            Self { transactions: transactions.into(), pulls: 0, delay: None }
        }

        fn delayed(
            transactions: Vec<Arc<ValidPoolTransaction<BasePooledTransaction>>>,
            delay: Duration,
        ) -> Self {
            Self { transactions: transactions.into(), pulls: 0, delay: Some(delay) }
        }
    }

    impl crate::best::MergeSource<BasePooledTransaction> for StaticBestTransactions {}

    impl Iterator for StaticBestTransactions {
        type Item = Arc<ValidPoolTransaction<BasePooledTransaction>>;

        fn next(&mut self) -> Option<Self::Item> {
            self.pulls += 1;
            if let Some(delay) = self.delay {
                std::thread::sleep(delay);
            }
            self.transactions.pop_front()
        }
    }

    impl BestTransactions for StaticBestTransactions {
        fn mark_invalid(&mut self, transaction: &Self::Item, _kind: InvalidPoolTransactionError) {
            let lane = BestTransactionLane::for_transaction(transaction);
            self.transactions.retain(|candidate| {
                BestTransactionLane::for_transaction(candidate) != lane || lane.is_none()
            });
        }

        fn no_updates(&mut self) {}

        fn set_skip_blobs(&mut self, _skip_blobs: bool) {}
    }

    fn transaction(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce: u64,
        priority_fee: u128,
    ) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        transaction_with_predicates(signer, nonce_key, nonce, priority_fee, Vec::new())
    }

    fn balance_predicate() -> ValidityPredicate {
        ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(1_000),
        }
    }

    fn validity_transaction(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce: u64,
        priority_fee: u128,
        predicates: Vec<ValidityPredicate>,
    ) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        transaction_with_predicates(signer, nonce_key, nonce, priority_fee, predicates)
    }

    fn transaction_with_predicates(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce: u64,
        priority_fee: u128,
        predicates: Vec<ValidityPredicate>,
    ) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let tx = TxBase {
            chain_id: ChainConfig::mainnet().chain_id,
            sender: None,
            nonce_key,
            nonce_sequence: nonce,
            valid_after: 0,
            valid_before: u64::from(nonce_key == TxBaseConstants::NONCE_KEY_MAX),
            max_priority_fee_per_gas: priority_fee,
            max_fee_per_gas: priority_fee + 10,
            gas_limit: 50_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: None,
        };
        let signature = signer.sign_hash_sync(&tx.sender_signature_hash()).unwrap();
        let signed = TxBaseSigned::new(tx, Bytes::from(signature.as_bytes()), Bytes::new());
        let pooled = ConsensusPooledTransaction::Base(signed);
        let encoded_length = pooled.encode_2718_len();
        let transaction = BasePooledTransaction::new(
            Recovered::new_unchecked(pooled.into(), signer.address()),
            encoded_length,
        )
        .with_validity_predicates(predicates);
        Arc::new(ValidPoolTransaction {
            transaction_id: TransactionId::new(0u64.into(), nonce),
            transaction,
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    #[test]
    fn parked_protocol_parent_releases_buffered_descendant_after_commit() {
        let parent_signer = PrivateKeySigner::random();
        let trigger_signer = PrivateKeySigner::random();
        let low_signer = PrivateKeySigner::random();
        let parent = transaction(&parent_signer, U256::ZERO, 0, 100);
        let child = transaction(&parent_signer, U256::ZERO, 1, 90);
        let trigger = transaction(&trigger_signer, U256::ZERO, 0, 50);
        let low = transaction(&low_signer, U256::ZERO, 0, 1);
        let parent_hash = *parent.hash();

        let inner = StaticBestTransactions::new(vec![
            Arc::clone(&parent),
            Arc::clone(&child),
            Arc::clone(&trigger),
            Arc::clone(&low),
        ]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.park(&parent);
        assert_eq!(best.next().unwrap().hash(), trigger.hash());
        best.mark_committed(&trigger);
        assert!(best.promote(parent_hash));
        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.mark_committed(&parent);
        assert_eq!(best.next().unwrap().hash(), child.hash());
        best.mark_committed(&child);
        assert_eq!(best.next().unwrap().hash(), low.hash());
    }

    #[test]
    fn finite_channels_and_nonce_free_transactions_are_independent() {
        let signer = PrivateKeySigner::random();
        let channel_one = U256::from(1);
        let channel_two = U256::from(2);
        let parent = transaction(&signer, channel_one, 0, 100);
        let child = transaction(&signer, channel_one, 1, 90);
        let other_channel = transaction(&signer, channel_two, 0, 50);
        let nonce_free = transaction(&signer, TxBaseConstants::NONCE_KEY_MAX, 0, 40);
        let parent_hash = *parent.hash();

        let inner = StaticBestTransactions::new(vec![
            Arc::clone(&parent),
            Arc::clone(&child),
            Arc::clone(&other_channel),
            Arc::clone(&nonce_free),
        ]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.park(&parent);
        assert_eq!(best.next().unwrap().hash(), other_channel.hash());
        best.mark_committed(&other_channel);
        assert_eq!(best.next().unwrap().hash(), nonce_free.hash());
        best.mark_committed(&nonce_free);
        assert!(best.promote(parent_hash));
        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.mark_committed(&parent);
        assert_eq!(best.next().unwrap().hash(), child.hash());
    }

    #[test]
    fn discarding_parked_head_excludes_its_lane_for_the_iteration() {
        let parent_signer = PrivateKeySigner::random();
        let other_signer = PrivateKeySigner::random();
        let parent = transaction(&parent_signer, U256::ZERO, 0, 100);
        let child = transaction(&parent_signer, U256::ZERO, 1, 90);
        let other = transaction(&other_signer, U256::ZERO, 0, 1);
        let parent_hash = *parent.hash();
        let inner =
            StaticBestTransactions::new(vec![Arc::clone(&parent), child, Arc::clone(&other)]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.park(&parent);
        assert!(best.discard_parked(parent_hash, InvalidPoolTransactionError::Underpriced));
        assert_eq!(best.next().unwrap().hash(), other.hash());
        assert!(best.next().is_none());
    }

    #[test]
    fn invalidating_lane_excludes_its_ready_transactions() {
        let signer = PrivateKeySigner::random();
        let transaction = transaction(&signer, U256::from(1), 0, 100);
        let lane = BestTransactionLane::for_transaction(&transaction).unwrap();
        let inner = StaticBestTransactions::new(Vec::new());
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        best.push_ready(transaction, Some(lane));
        best.invalidate_lane(lane);

        assert!(best.ready_priority().is_none());
        assert!(best.next().is_none());
    }

    #[test]
    fn invalidated_ready_transaction_is_skipped_in_priority_order() {
        let invalid_signer = PrivateKeySigner::random();
        let high_signer = PrivateKeySigner::random();
        let low_signer = PrivateKeySigner::random();
        let invalid = transaction(&invalid_signer, U256::ZERO, 0, 100);
        let high = transaction(&high_signer, U256::ZERO, 0, 90);
        let low = transaction(&low_signer, U256::ZERO, 0, 10);
        let invalid_lane = BestTransactionLane::for_transaction(&invalid).unwrap();
        let inner = StaticBestTransactions::new(Vec::new());
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        for transaction in [&invalid, &high, &low] {
            let lane = BestTransactionLane::for_transaction(transaction);
            best.push_ready(Arc::clone(transaction), lane);
        }
        best.invalidate_lane(invalid_lane);

        assert_eq!(best.next().unwrap().hash(), high.hash());
        assert_eq!(best.next().unwrap().hash(), low.hash());
        assert!(best.next().is_none());
    }

    #[test]
    fn discarding_parked_member_of_invalidated_lane_is_a_no_op() {
        let signer = PrivateKeySigner::random();
        let parked = transaction(&signer, U256::from(1), 0, 100);
        let lane = BestTransactionLane::for_transaction(&parked).unwrap();
        let inner = StaticBestTransactions::new(vec![Arc::clone(&parked)]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        let yielded = best.next().unwrap();
        best.park(&yielded);
        best.invalidate_lane(lane);

        assert!(!best.discard_parked(*parked.hash(), InvalidPoolTransactionError::Underpriced));
        assert!(!best.promote(*parked.hash()));
    }

    #[test]
    fn invalidating_lane_discards_only_its_parked_transactions() {
        let invalid_signer = PrivateKeySigner::random();
        let other_signer = PrivateKeySigner::random();
        let invalid_parked = transaction(&invalid_signer, U256::from(1), 0, 100);
        let other_parked = transaction(&other_signer, U256::ZERO, 0, 90);
        let invalid_lane = BestTransactionLane::for_transaction(&invalid_parked).unwrap();
        let inner = StaticBestTransactions::new(vec![
            Arc::clone(&invalid_parked),
            Arc::clone(&other_parked),
        ]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        let first = best.next().unwrap();
        best.park(&first);
        let second = best.next().unwrap();
        best.park(&second);
        best.invalidate_lane(invalid_lane);

        assert!(!best.promote(*invalid_parked.hash()));
        assert!(best.promote(*other_parked.hash()));
        assert_eq!(best.next().unwrap().hash(), other_parked.hash());
        assert!(best.next().is_none());
    }

    #[test]
    fn parked_yielded_head_buffers_only_its_successor_before_other_lanes() {
        let parked_signer = PrivateKeySigner::random();
        let other_signer = PrivateKeySigner::random();
        let head = transaction(&parked_signer, U256::ZERO, 0, 100);
        let children: Vec<_> =
            (1..=5).map(|nonce| transaction(&parked_signer, U256::ZERO, nonce, 90)).collect();
        let other = transaction(&other_signer, U256::ZERO, 0, 50);
        let mut source = vec![Arc::clone(&head)];
        source.extend(children.iter().cloned());
        source.push(Arc::clone(&other));
        let mut best = ParkedBestTransactions::new(
            StaticBestTransactions::new(source),
            BaseOrdering::coinbase_tip(),
            0,
        );

        assert_eq!(best.next().unwrap().hash(), head.hash());
        best.park(&head);
        // Reaching the other lane pulls only the parked head's successor.
        assert_eq!(best.next().unwrap().hash(), other.hash());
        assert_eq!(best.inner.pulls, 3);
        best.mark_committed(&other);

        assert!(best.promote(*head.hash()));
        assert_eq!(best.next().unwrap().hash(), head.hash());
        best.mark_committed(&head);
        assert_eq!(best.next().unwrap().hash(), children[0].hash());
        best.mark_committed(&children[0]);
        assert!(best.next().is_none());
    }

    #[test]
    fn parked_head_committed_before_its_successor_is_pulled_frees_its_lane() {
        let held_signer = PrivateKeySigner::random();
        let other_signer = PrivateKeySigner::random();
        let late_signer = PrivateKeySigner::random();
        let held = transaction(&held_signer, U256::ZERO, 0, 100);
        let other = transaction(&other_signer, U256::ZERO, 0, 50);
        let late = transaction(&late_signer, U256::ZERO, 0, 10);
        let children: Vec<_> =
            (1..=2).map(|nonce| transaction(&held_signer, U256::ZERO, nonce, 5)).collect();
        let mut source = vec![Arc::clone(&held), Arc::clone(&other), Arc::clone(&late)];
        source.extend(children.iter().cloned());
        let mut best = ParkedBestTransactions::new(
            StaticBestTransactions::new(source),
            BaseOrdering::coinbase_tip(),
            0,
        );
        assert_eq!(best.next().unwrap().hash(), held.hash());
        best.park(&held);

        assert_eq!(best.next().unwrap().hash(), other.hash());
        best.mark_committed(&other);
        // The promoted head outranks the waiting source head, so it commits before any of its
        // descendants is pulled, and its whole lane then follows from the source.
        assert!(best.promote(*held.hash()));
        assert_eq!(best.next().unwrap().hash(), held.hash());
        best.mark_committed(&held);
        let rest: Vec<_> = std::iter::from_fn(|| {
            let transaction = best.next()?;
            best.mark_committed(&transaction);
            Some(*transaction.hash())
        })
        .collect();
        assert_eq!(rest, vec![*late.hash(), *children[0].hash(), *children[1].hash()]);
    }

    fn bridged_descendants(
        runs: impl IntoIterator<
            Item = (
                crate::two_d_nonce_pool::LaneId,
                Vec<Arc<ValidPoolTransaction<BasePooledTransaction>>>,
            ),
        >,
    ) -> crate::best::BridgedDescendants<BasePooledTransaction> {
        let mut next = HashMap::default();
        let mut slots: HashMap<
            (crate::two_d_nonce_pool::LaneId, u64),
            Arc<ValidPoolTransaction<BasePooledTransaction>>,
        > = HashMap::default();
        for (lane, members) in runs {
            if let Some(first) = members.first() {
                next.insert(lane, first.nonce());
            }
            for member in members {
                slots.insert((lane, member.nonce()), member);
            }
        }
        crate::best::BridgedDescendants {
            next,
            read: Box::new(move |lane, nonce| slots.get(&(lane, nonce)).cloned()),
        }
    }

    #[test]
    fn committed_promoted_head_releases_bridged_successor_before_lower_source_head() {
        let lane_signer = PrivateKeySigner::random();
        let other_signer = PrivateKeySigner::random();
        let head =
            validity_transaction(&lane_signer, U256::ZERO, 0, 1_000, vec![balance_predicate()]);
        let successor = transaction(&lane_signer, U256::ZERO, 1, 900);
        let low = transaction(&other_signer, U256::ZERO, 0, 1);
        let merged = MergeBestTransactions::new(
            Box::new(StaticBestTransactions::new(vec![Arc::clone(&low)])),
            Box::new(StaticBestTransactions::new(Vec::new())),
            Box::new(StaticBestTransactions::new(vec![Arc::clone(&head)])),
            BaseOrdering::coinbase_tip(),
            0,
        )
        .with_bridged_descendants(bridged_descendants([(
            (lane_signer.address(), U256::ZERO),
            vec![Arc::clone(&successor)],
        )]))
        .with_bridged_commit_gating();
        let gate = merged.commit_gate();
        let mut best = ParkedBestTransactions::new(merged, BaseOrdering::coinbase_tip(), 0)
            .with_commit_gate(gate);

        // The head waits on its predicate, then is promoted while the lower head is buffered.
        assert_eq!(best.next().unwrap().hash(), head.hash());
        best.park(&head);
        assert!(best.promote(*head.hash()));
        assert_eq!(best.next().unwrap().hash(), head.hash());
        best.mark_committed(&head);

        assert_eq!(best.next().unwrap().hash(), successor.hash());
        assert_eq!(best.next().unwrap().hash(), low.hash());
        assert!(best.next().is_none());
    }

    #[test]
    fn committed_bridged_successor_releases_next_successor_before_lower_source_head() {
        let lane_signer = PrivateKeySigner::random();
        let other_lane_signer = PrivateKeySigner::random();
        let mid_signer = PrivateKeySigner::random();
        let low_signer = PrivateKeySigner::random();
        let head =
            validity_transaction(&lane_signer, U256::ZERO, 0, 1_000, vec![balance_predicate()]);
        let first = transaction(&lane_signer, U256::ZERO, 1, 900);
        let second = transaction(&lane_signer, U256::ZERO, 2, 800);
        let other_head =
            validity_transaction(&other_lane_signer, U256::ZERO, 0, 950, vec![balance_predicate()]);
        let mid = transaction(&mid_signer, U256::ZERO, 0, 100);
        let low = transaction(&low_signer, U256::ZERO, 0, 1);
        let merged = MergeBestTransactions::new(
            Box::new(StaticBestTransactions::new(vec![Arc::clone(&mid), Arc::clone(&low)])),
            Box::new(StaticBestTransactions::new(Vec::new())),
            Box::new(StaticBestTransactions::new(vec![Arc::clone(&head), Arc::clone(&other_head)])),
            BaseOrdering::coinbase_tip(),
            0,
        )
        .with_bridged_descendants(bridged_descendants([(
            (lane_signer.address(), U256::ZERO),
            vec![Arc::clone(&first), Arc::clone(&second)],
        )]))
        .with_bridged_commit_gating();
        let gate = merged.commit_gate();
        let mut best = ParkedBestTransactions::new(merged, BaseOrdering::coinbase_tip(), 0)
            .with_commit_gate(gate);

        // Both validity heads wait on their predicates, then are promoted.
        assert_eq!(best.next().unwrap().hash(), head.hash());
        best.park(&head);
        assert_eq!(best.next().unwrap().hash(), other_head.hash());
        best.park(&other_head);
        assert!(best.promote(*head.hash()));
        assert!(best.promote(*other_head.hash()));

        // Committing `head` releases `first`, which is pulled as the source head and then moved
        // to the ready heap when `other_head` commits.
        assert_eq!(best.next().unwrap().hash(), head.hash());
        best.mark_committed(&head);
        assert_eq!(best.next().unwrap().hash(), other_head.hash());
        best.mark_committed(&other_head);

        // `first` wins from the ready heap while a lower standard head is buffered; committing it
        // releases `second`, which must still outrank both lower standard transactions.
        assert_eq!(best.next().unwrap().hash(), first.hash());
        best.mark_committed(&first);
        assert_eq!(best.next().unwrap().hash(), second.hash());
        best.mark_committed(&second);
        assert_eq!(best.next().unwrap().hash(), mid.hash());
        assert_eq!(best.next().unwrap().hash(), low.hash());
        assert!(best.next().is_none());
    }

    #[test]
    fn exhausted_budget_skips_validity_ready_entries() {
        let validity_signer = PrivateKeySigner::random();
        let standard_signer = PrivateKeySigner::random();
        let validity =
            validity_transaction(&validity_signer, U256::ZERO, 0, 1_000, vec![balance_predicate()]);
        let standard = transaction(&standard_signer, U256::ZERO, 0, 1);
        let budget = ValidityBudget::shared(DEFAULT_VALIDITY_BUDGET_CUTOFF);
        let mut best = ParkedBestTransactions::new(
            StaticBestTransactions::new(Vec::new()),
            BaseOrdering::coinbase_tip(),
            0,
        )
        .with_validity_budget(Arc::clone(&budget));
        best.push_ready(Arc::clone(&validity), None);
        best.push_ready(Arc::clone(&standard), None);
        budget.exhaust();

        assert_eq!(best.next().unwrap().hash(), standard.hash());
        assert!(best.next().is_none(), "validity ready entry is withheld");
    }

    #[test]
    fn slow_standard_source_does_not_charge_validity_budget() {
        let validity_signer = PrivateKeySigner::random();
        let standard_signer = PrivateKeySigner::random();
        let validity =
            validity_transaction(&validity_signer, U256::ZERO, 0, 1_000, vec![balance_predicate()]);
        let standard = transaction(&standard_signer, U256::ZERO, 0, 1);
        let budget = ValidityBudget::shared(Duration::from_millis(1));
        let merged = MergeBestTransactions::new(
            Box::new(StaticBestTransactions::delayed(
                vec![Arc::clone(&standard)],
                Duration::from_millis(5),
            )),
            Box::new(StaticBestTransactions::new(Vec::new())),
            Box::new(StaticBestTransactions::new(vec![Arc::clone(&validity)])),
            BaseOrdering::coinbase_tip(),
            0,
        )
        .with_validity_budget(Arc::clone(&budget));
        let mut best = ParkedBestTransactions::new(merged, BaseOrdering::coinbase_tip(), 0)
            .with_validity_budget(Arc::clone(&budget));

        assert_eq!(
            best.next().unwrap().hash(),
            validity.hash(),
            "time spent in a standard source must not exhaust the validity budget"
        );
        assert!(!budget.is_exhausted());
        assert_eq!(best.next().unwrap().hash(), standard.hash());
        assert!(best.next().is_none());
    }

    #[test]
    fn slow_standard_inner_iterator_does_not_charge_validity_budget() {
        let standard_signer = PrivateKeySigner::random();
        let standard = transaction(&standard_signer, U256::ZERO, 0, 1);
        let budget = ValidityBudget::shared(Duration::from_millis(1));
        let inner =
            StaticBestTransactions::delayed(vec![Arc::clone(&standard)], Duration::from_millis(5));
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0)
            .with_validity_budget(Arc::clone(&budget));

        assert_eq!(best.next().unwrap().hash(), standard.hash());
        assert!(
            !budget.is_exhausted(),
            "standard-only iteration must not spend the validity budget"
        );
        assert!(best.next().is_none());
    }

    #[test]
    fn merged_iterator_yields_standard_after_validity_head_exhausts_budget() {
        let validity_signer = PrivateKeySigner::random();
        let standard_signer = PrivateKeySigner::random();
        let validity =
            validity_transaction(&validity_signer, U256::ZERO, 0, 1_000, vec![balance_predicate()]);
        let standard = transaction(&standard_signer, U256::ZERO, 0, 1);
        let budget = ValidityBudget::shared(Duration::from_millis(1));
        let merged = MergeBestTransactions::new(
            Box::new(StaticBestTransactions::new(vec![Arc::clone(&standard)])),
            Box::new(StaticBestTransactions::new(Vec::new())),
            Box::new(StaticBestTransactions::delayed(
                vec![Arc::clone(&validity)],
                Duration::from_millis(5),
            )),
            BaseOrdering::coinbase_tip(),
            0,
        )
        .with_validity_budget(Arc::clone(&budget));
        let mut best = ParkedBestTransactions::new(merged, BaseOrdering::coinbase_tip(), 0)
            .with_validity_budget(Arc::clone(&budget));

        assert_eq!(
            best.next().unwrap().hash(),
            standard.hash(),
            "an exhausted validity head must not hide a buffered standard head"
        );
        assert!(budget.is_exhausted(), "slow validity head charges the budget");
        assert!(best.next().is_none(), "validity stays withheld after budget exhaustion");
    }
}
