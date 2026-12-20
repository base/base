//! Validity-predicate evaluation and indexing by the state location that blocks a transaction.

use core::ops::Bound::{Excluded, Included};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use alloy_primitives::{
    Address, TxHash, U256,
    map::{AddressMap, B256Map, B256Set, HashMap, U256Map, U256Set},
};
use revm::{Database, database::TransitionState, state::EvmState};

use crate::{
    MAX_KEYS_AND_MASKS_SCANNED, MAX_ROOTS_WOKEN, MAX_WAKE_DESCENDANTS, MAX_WAKE_SCAN_STEPS,
    MAX_WAKE_WORK, PredicateContext, ValidityBudget, ValidityConditions, ValidityOperator,
    ValidityPredicate,
};

/// The number of parked predicates at which a flat bucket becomes ordered by default.
///
/// A flat bucket wakes every member on any write to its location, so the default orders state
/// buckets once they hold a second member. A single flat member costs at most one wake per
/// write, and keeps the common one-member bucket off the larger ordered representation.
pub const DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD: usize = 2;

/// The number of distinct masks an ordered bucket indexes per comparison kind. Predicates with
/// any further mask share one set that every write to the bucket's location wakes, so the groups a
/// write walks do not grow with the number of parked masks.
pub const MAX_ORDERED_BUCKET_MASKS: usize = 16;

/// Default wall-clock budget for a validity wakeup outside a build.
const DEFAULT_WAKE_WORK_CUTOFF: Duration = Duration::from_millis(10);

/// Per-wake allowance for one commit's state scan and wakeup.
///
/// Invariant: every commit wake creates a fresh `WakeBudget` with its own
/// `MAX_WAKE_WORK` deadline, so its scan-step, key/mask, root, descendant and
/// wall-clock allowances reset for the next commit. A wake that reaches a cap or
/// its deadline is cut short and marks only that wake missed; it cannot saturate a
/// shared counter or disable wakes for later commits. Bounded scans instead charge
/// the build's shared selection budget and exhaust it on overflow.
#[derive(Debug)]
pub struct WakeBudget<'a> {
    budget: &'a ValidityBudget,
    after_exhaustion: bool,
    deadline: Instant,
    ops: u32,
    scan_steps: u32,
    keys_and_masks: u32,
    roots: u32,
    descendants: u32,
}

impl<'a> WakeBudget<'a> {
    /// Creates a scan bounded by the build's selection budget.
    pub fn bounded(budget: &'a ValidityBudget) -> Self {
        Self::new(budget, false)
    }

    /// Creates a fresh per-commit wake allowance that keeps running after
    /// selection exhaustion. Its caps and deadline apply to this wake only.
    pub fn for_commit(budget: &'a ValidityBudget) -> Self {
        Self::new(budget, true)
    }

    fn new(budget: &'a ValidityBudget, after_exhaustion: bool) -> Self {
        // A commit wake gets its own `MAX_WAKE_WORK` deadline independent of the
        // selection cutoff; the selection cutoff bounds candidate evaluation, not
        // the post-exhaustion wakes that keep parked transactions reachable.
        let allowance = if after_exhaustion {
            MAX_WAKE_WORK
        } else {
            budget.cutoff().saturating_sub(budget.spent())
        };
        Self {
            budget,
            after_exhaustion,
            deadline: Instant::now() + allowance,
            ops: 0,
            scan_steps: 0,
            keys_and_masks: 0,
            roots: 0,
            descendants: 0,
        }
    }

    /// The wall-clock deadline for this wake.
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Longest a lock acquisition inside this wake may wait.
    pub fn lock_acquire_cap(&self) -> Duration {
        self.budget.lock_acquire_cap()
    }

    /// Returns whether a bounded scan has exhausted the build's selection budget.
    pub fn is_exhausted(&self) -> bool {
        !self.after_exhaustion && self.budget.is_exhausted()
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Checks selection exhaustion and, periodically, this wake's deadline. A
    /// commit wake deadline cuts only this wake short; a bounded scan exhausts
    /// the selection budget instead.
    pub fn can_continue(&mut self) -> bool {
        if self.is_exhausted() {
            return false;
        }
        self.ops = self.ops.wrapping_add(1);
        if self.ops % 64 == 1 && self.expired() {
            if !self.after_exhaustion {
                self.budget.exhaust();
            }
            return false;
        }
        true
    }

    /// Charges one raw account or storage entry inspected by the scan.
    pub fn charge_scan_step(&mut self) -> bool {
        self.charge_scan_steps(1)
    }

    /// Charges `count` raw account or storage entries inspected by the scan.
    pub fn charge_scan_steps(&mut self, count: u32) -> bool {
        if !self.can_continue() {
            return false;
        }
        if self.after_exhaustion {
            self.scan_steps = self.scan_steps.saturating_add(count);
            self.scan_steps <= MAX_WAKE_SCAN_STEPS
        } else {
            self.budget.charge_scan_step(count)
        }
    }

    /// Charges `count` watched account/slot/mask buckets inspected by the scan.
    pub fn charge_keys_and_masks(&mut self, count: u32) -> bool {
        if !self.can_continue() {
            return false;
        }
        if self.after_exhaustion {
            self.keys_and_masks = self.keys_and_masks.saturating_add(count);
            self.keys_and_masks <= MAX_KEYS_AND_MASKS_SCANNED
        } else {
            self.budget.charge_keys_and_masks(count)
        }
    }

    /// Charges `count` validity roots woken by the scan.
    pub fn charge_roots(&mut self, count: u32) -> bool {
        if !self.can_continue() {
            return false;
        }
        if self.after_exhaustion {
            self.roots = self.roots.saturating_add(count);
            self.roots <= MAX_ROOTS_WOKEN
        } else {
            self.budget.charge_roots(count)
        }
    }

    /// Charges one lane descendant reconstructed by a commit wake.
    pub fn charge_descendant(&mut self) -> bool {
        self.charge_descendants(1)
    }

    /// Charges `count` lane descendants reconstructed by one commit wake.
    pub fn charge_descendants(&mut self, count: u32) -> bool {
        if !self.can_continue() {
            return false;
        }
        self.descendants = self.descendants.saturating_add(count);
        self.descendants <= MAX_WAKE_DESCENDANTS
    }
}

/// Location that currently blocks a parked validity predicate.
///
/// State keys ([`Self::Balance`], [`Self::Nonce`], [`Self::Storage`]) are woken by
/// [`ParkedPredicateIndex::affected_by_state`]. [`Self::BlockNumber`] stays parked
/// until the iterator is rebuilt with an updated context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValidityPredicateKey {
    /// Account balance.
    Balance(Address),
    /// Account protocol nonce.
    Nonce(Address),
    /// Contract storage slot.
    Storage(Address, U256),
    /// Number of the block currently being built.
    BlockNumber,
}

impl ValidityPredicateKey {
    /// Returns the location read by a predicate.
    pub const fn for_predicate(predicate: &ValidityPredicate) -> Self {
        match predicate {
            ValidityPredicate::Balance { address, .. } => Self::Balance(*address),
            ValidityPredicate::Nonce { address, .. } => Self::Nonce(*address),
            ValidityPredicate::Storage { address, slot, .. } => Self::Storage(*address, *slot),
            // `ValidityConditions` compiles a flashblock index into a block bound that never
            // holds.
            ValidityPredicate::BlockNumber { .. } | ValidityPredicate::FlashblockIndex { .. } => {
                Self::BlockNumber
            }
        }
    }

    /// Returns the first unsatisfied normalized predicate and its state or context key.
    ///
    /// State predicates are borrowed during evaluation and cloned only when unsatisfied.
    pub fn first_unsatisfied<DB: Database>(
        predicates: &ValidityConditions,
        db: &mut DB,
        context: &PredicateContext,
    ) -> Result<Option<(ValidityPredicate, Self)>, DB::Error> {
        if let Some((op, value)) =
            predicates.block().first_unsatisfied(U256::from(context.block_number))
        {
            return Ok(Some((ValidityPredicate::BlockNumber { op, value }, Self::BlockNumber)));
        }
        for predicate in predicates.state_predicates() {
            if !predicate.matches(db, context)? {
                return Ok(Some((predicate.clone(), Self::for_predicate(predicate))));
            }
        }
        Ok(None)
    }
}

/// Result of evaluating a transaction's validity predicates at one build position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidityPredicateEvaluation {
    /// Every predicate is satisfied.
    Matched,
    /// The transaction is blocked by its first unsatisfied predicate.
    Unsatisfied {
        /// State or position key that currently blocks the transaction.
        blocker: ValidityPredicateKey,
        /// Failed condition, returned directly so parking does not rescan the batch.
        predicate: ValidityPredicate,
        /// Whether the predicate batch can never be satisfied at a later build position.
        expired: bool,
    },
}

impl ValidityPredicateEvaluation {
    /// Evaluates predicates against the current state and build position.
    pub fn evaluate<DB: Database>(
        predicates: &ValidityConditions,
        db: &mut DB,
        context: &PredicateContext,
    ) -> Result<Self, DB::Error> {
        let Some((predicate, blocker)) =
            ValidityPredicateKey::first_unsatisfied(predicates, db, context)?
        else {
            return Ok(Self::Matched);
        };
        Ok(Self::Unsatisfied { blocker, predicate, expired: predicates.is_expired(context) })
    }
}

/// Predicate-parked transactions indexed by one currently unsatisfied state location.
///
/// Buckets start as compact hash sets. Once a state bucket reaches `ordered_threshold`, it is
/// converted for the rest of the build into an ordered representation. The latter wakes only
/// false predicates whose comparison can become true for the observed old/new state transition,
/// except predicates beyond [`MAX_ORDERED_BUCKET_MASKS`], which every write wakes.
#[derive(Debug)]
pub struct ParkedPredicateIndex<T> {
    blockers: HashMap<ValidityPredicateKey, PredicateBucket>,
    storage_slots: AddressMap<U256Set>,
    transactions: B256Map<ParkedTransaction<T>>,
    ordered_threshold: usize,
}

#[derive(Debug)]
struct ParkedTransaction<T> {
    transaction: T,
    blocker: ValidityPredicateKey,
    predicate: ValidityPredicate,
}

#[derive(Debug)]
enum PredicateBucket {
    Flat(B256Set),
    Ordered(OrderedPredicateBucket),
}

#[derive(Debug, Default)]
struct OrderedPredicateBucket {
    thresholds: U256Map<BTreeMap<U256, B256Set>>,
    equal: U256Map<U256Map<B256Set>>,
    not_equal: U256Map<B256Set>,
    never: B256Set,
    overflow: B256Set,
    len: usize,
}

#[derive(Debug, Clone, Copy)]
enum OrderedPredicateKind {
    Threshold(U256),
    Equal(U256),
    NotEqual,
    Never,
}

impl<T> Default for ParkedPredicateIndex<T> {
    fn default() -> Self {
        Self::new(DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD)
    }
}

impl<T> ParkedPredicateIndex<T> {
    /// Creates an index that converts state buckets at `ordered_threshold` entries.
    ///
    /// A zero threshold is treated as one, so every state bucket uses the ordered form.
    pub fn new(ordered_threshold: usize) -> Self {
        Self {
            blockers: HashMap::default(),
            storage_slots: AddressMap::default(),
            transactions: B256Map::default(),
            ordered_threshold: ordered_threshold.max(1),
        }
    }

    /// Returns whether no transactions are indexed.
    pub fn is_empty(&self) -> bool {
        self.transactions.is_empty()
    }

    /// Adds a parked transaction under its currently unsatisfied predicate.
    pub fn park(&mut self, transaction_hash: TxHash, transaction: T, predicate: ValidityPredicate) {
        self.remove(transaction_hash);
        let blocker = ValidityPredicateKey::for_predicate(&predicate);
        self.transactions
            .insert(transaction_hash, ParkedTransaction { transaction, blocker, predicate });
        self.insert_into_bucket(transaction_hash);
    }

    /// Returns an indexed parked transaction.
    pub fn transaction(&self, transaction_hash: TxHash) -> Option<&T> {
        self.transactions.get(&transaction_hash).map(|entry| &entry.transaction)
    }

    /// Returns each indexed transaction's hash with the predicate it is parked under.
    pub fn parked(&self) -> impl Iterator<Item = (TxHash, &ValidityPredicate)> + '_ {
        self.transactions.iter().map(|(hash, entry)| (*hash, &entry.predicate))
    }

    /// Replaces a parked transaction's currently unsatisfied predicate.
    pub fn reindex(&mut self, transaction_hash: TxHash, predicate: ValidityPredicate) -> bool {
        let Some(previous) = self.transactions.get(&transaction_hash) else {
            return false;
        };
        let old_blocker = previous.blocker;
        let old_predicate = previous.predicate.clone();
        self.remove_from_bucket(transaction_hash, old_blocker, &old_predicate);
        let blocker = ValidityPredicateKey::for_predicate(&predicate);
        let entry = self.transactions.get_mut(&transaction_hash).expect("entry was checked above");
        entry.blocker = blocker;
        entry.predicate = predicate;
        self.insert_into_bucket(transaction_hash);
        true
    }

    /// Removes and returns an indexed parked transaction.
    pub fn remove(&mut self, transaction_hash: TxHash) -> Option<T> {
        let entry = self.transactions.remove(&transaction_hash)?;
        self.remove_from_bucket(transaction_hash, entry.blocker, &entry.predicate);
        Some(entry.transaction)
    }

    /// Returns parked transactions and index-bucket wakeups triggered by `state`.
    pub fn affected_by_state(&self, state: &EvmState) -> StateChangeEffects {
        let budget = ValidityBudget::new(DEFAULT_WAKE_WORK_CUTOFF);
        self.affected_by_state_with_budget(state, &budget)
    }

    /// Bounded variant of [`Self::affected_by_state`] that stops when `budget` is exhausted.
    pub fn affected_by_state_with_budget(
        &self,
        state: &EvmState,
        budget: &ValidityBudget,
    ) -> StateChangeEffects {
        let mut wake = WakeBudget::bounded(budget);
        self.affected_by_state_inner(state, &mut wake).0
    }

    /// Scans `state` for a commit wake that keeps running after selection exhaustion.
    /// Each call uses a fresh per-wake allowance; the boolean is false when a cap or
    /// the wake deadline cut the scan short.
    pub fn affected_by_state_for_commit(
        &self,
        state: &EvmState,
        budget: &ValidityBudget,
    ) -> (StateChangeEffects, bool) {
        let mut wake = WakeBudget::for_commit(budget);
        self.affected_by_state_with_wake(state, &mut wake)
    }

    /// Scans `state` using `wake`'s per-wake allowance. The boolean is false when a
    /// cap or the wake deadline cut the scan short.
    pub fn affected_by_state_with_wake(
        &self,
        state: &EvmState,
        wake: &mut WakeBudget<'_>,
    ) -> (StateChangeEffects, bool) {
        self.affected_by_state_inner(state, wake)
    }

    fn affected_by_state_inner(
        &self,
        state: &EvmState,
        budget: &mut WakeBudget<'_>,
    ) -> (StateChangeEffects, bool) {
        let mut effects = StateChangeEffects::default();
        for (address, account) in state {
            if !budget.charge_scan_step() {
                return (effects, false);
            }
            let destroyed = account.is_selfdestructed();
            // An account created in this transaction had no storage before it, so destroying it
            // cannot change a storage predicate. EIP-6780 only destroys such accounts.
            let storage_destroyed = destroyed && !account.is_created();
            // Deleted accounts read as nonce and balance zero, regardless of the retained account
            // info. An account the EVM keeps with a balance is no longer marked as destroyed.
            let (new_nonce, new_balance) = if destroyed {
                (0, U256::ZERO)
            } else {
                (account.info.nonce, account.info.balance)
            };
            if !self.wake_account(
                &mut effects,
                *address,
                AccountChange {
                    old_nonce: account.original_info().nonce,
                    new_nonce,
                    old_balance: account.original_info().balance,
                    new_balance,
                    storage_destroyed,
                },
                budget,
            ) {
                return (effects, false);
            }
            if !storage_destroyed && let Some(slots) = self.storage_slots.get(address) {
                if slots.len() <= account.storage.len() {
                    for slot in slots {
                        if !budget.charge_scan_step() {
                            return (effects, false);
                        }
                        let Some(value) = account.storage.get(slot) else { continue };
                        if destroyed || !value.is_changed() {
                            continue;
                        }
                        if !self.wake_bucket(
                            &mut effects,
                            ValidityPredicateKey::Storage(*address, *slot),
                            value.original_value(),
                            value.present_value(),
                            budget,
                        ) {
                            return (effects, false);
                        }
                    }
                } else {
                    for (slot, value) in &account.storage {
                        if !budget.charge_scan_step() {
                            return (effects, false);
                        }
                        if !slots.contains(slot) || destroyed || !value.is_changed() {
                            continue;
                        }
                        if !self.wake_bucket(
                            &mut effects,
                            ValidityPredicateKey::Storage(*address, *slot),
                            value.original_value(),
                            value.present_value(),
                            budget,
                        ) {
                            return (effects, false);
                        }
                    }
                }
            }
        }
        (effects, true)
    }

    /// Returns parked transactions and index-bucket wakeups triggered by the net changes a
    /// [`TransitionState`] holds relative to the state it started from.
    ///
    /// Builders use it for writes made outside the selection loop, such as pre-execution system
    /// calls and deposits, which never pass through [`Self::affected_by_state`].
    pub fn affected_by_transitions(&self, transitions: &TransitionState) -> StateChangeEffects {
        let budget = ValidityBudget::new(DEFAULT_WAKE_WORK_CUTOFF);
        self.affected_by_transitions_with_budget(transitions, &budget)
    }

    /// Bounded variant of [`Self::affected_by_transitions`] that stops when `budget` is
    /// exhausted.
    pub fn affected_by_transitions_with_budget(
        &self,
        transitions: &TransitionState,
        budget: &ValidityBudget,
    ) -> StateChangeEffects {
        let mut wake = WakeBudget::bounded(budget);
        let mut effects = StateChangeEffects::default();
        for (address, transition) in &transitions.transitions {
            if !wake.charge_scan_step() {
                break;
            }
            let old = transition.previous_info.as_ref();
            let new = transition.info.as_ref();
            let storage_destroyed = (transition.storage_was_destroyed
                || transition.status.was_destroyed())
                && old.is_some_and(|info| !info.has_no_code_and_nonce());
            if !self.wake_account(
                &mut effects,
                *address,
                AccountChange {
                    old_nonce: old.map_or(0, |info| info.nonce),
                    new_nonce: new.map_or(0, |info| info.nonce),
                    old_balance: old.map_or(U256::ZERO, |info| info.balance),
                    new_balance: new.map_or(U256::ZERO, |info| info.balance),
                    storage_destroyed,
                },
                &mut wake,
            ) {
                break;
            }
            if !storage_destroyed && let Some(slots) = self.storage_slots.get(address) {
                let mut completed = true;
                if slots.len() <= transition.storage.len() {
                    for slot in slots {
                        if !wake.charge_scan_step() {
                            completed = false;
                            break;
                        }
                        let Some(value) = transition.storage.get(slot) else { continue };
                        if !value.is_changed() {
                            continue;
                        }
                        if !self.wake_bucket(
                            &mut effects,
                            ValidityPredicateKey::Storage(*address, *slot),
                            value.previous_or_original_value,
                            value.present_value,
                            &mut wake,
                        ) {
                            completed = false;
                            break;
                        }
                    }
                } else {
                    for (slot, value) in &transition.storage {
                        if !wake.charge_scan_step() {
                            completed = false;
                            break;
                        }
                        if !slots.contains(slot) || !value.is_changed() {
                            continue;
                        }
                        if !self.wake_bucket(
                            &mut effects,
                            ValidityPredicateKey::Storage(*address, *slot),
                            value.previous_or_original_value,
                            value.present_value,
                            &mut wake,
                        ) {
                            completed = false;
                            break;
                        }
                    }
                }
                if !completed {
                    break;
                }
            }
        }
        effects
    }

    /// Returns the number of indexed transactions.
    pub fn len(&self) -> usize {
        self.transactions.len()
    }

    /// Returns the number of distinct index buckets and the depth of the deepest one.
    pub fn bucket_stats(&self) -> (usize, usize) {
        (self.blockers.len(), self.blockers.values().map(PredicateBucket::len).max().unwrap_or(0))
    }

    fn insert_into_bucket(&mut self, hash: TxHash) {
        let entry = self.transactions.get(&hash).expect("inserted transaction must exist");
        let blocker = entry.blocker;
        let predicate = &entry.predicate;
        if let ValidityPredicateKey::Storage(address, slot) = blocker {
            self.storage_slots.entry(address).or_default().insert(slot);
        }
        let bucket = self
            .blockers
            .entry(blocker)
            .or_insert_with(|| PredicateBucket::Flat(B256Set::default()));
        bucket.insert(hash, predicate);
        if bucket.is_flat() && blocker.is_state() && bucket.len() >= self.ordered_threshold {
            let hashes = bucket.take_flat().expect("bucket was checked as flat");
            let mut ordered = OrderedPredicateBucket::default();
            for hash in hashes {
                let predicate =
                    &self.transactions.get(&hash).expect("bucket entry must exist").predicate;
                ordered.insert(hash, predicate);
            }
            *bucket = PredicateBucket::Ordered(ordered);
        }
    }

    fn remove_from_bucket(
        &mut self,
        hash: TxHash,
        blocker: ValidityPredicateKey,
        predicate: &ValidityPredicate,
    ) {
        let Some(bucket) = self.blockers.get_mut(&blocker) else { return };
        bucket.remove(hash, predicate);
        if !bucket.is_empty() {
            return;
        }
        self.blockers.remove(&blocker);
        if let ValidityPredicateKey::Storage(address, slot) = blocker
            && let Some(slots) = self.storage_slots.get_mut(&address)
        {
            slots.remove(&slot);
            if slots.is_empty() {
                self.storage_slots.remove(&address);
            }
        }
    }

    fn wake_account(
        &self,
        effects: &mut StateChangeEffects,
        address: Address,
        change: AccountChange,
        budget: &mut WakeBudget<'_>,
    ) -> bool {
        if change.new_nonce != change.old_nonce
            && !self.wake_bucket(
                effects,
                ValidityPredicateKey::Nonce(address),
                U256::from(change.old_nonce),
                U256::from(change.new_nonce),
                budget,
            )
        {
            return false;
        }
        if change.new_balance != change.old_balance
            && !self.wake_bucket(
                effects,
                ValidityPredicateKey::Balance(address),
                change.old_balance,
                change.new_balance,
                budget,
            )
        {
            return false;
        }
        if change.storage_destroyed {
            for slot in self.storage_slots.get(&address).into_iter().flatten() {
                if !budget.charge_scan_step() {
                    return false;
                }
                let key = ValidityPredicateKey::Storage(address, *slot);
                let Some(bucket) = self.blockers.get(&key) else { continue };
                if !budget.charge_keys_and_masks(1) {
                    return false;
                }
                if !bucket.extend_all_with_budget(&mut effects.affected_transactions, budget) {
                    return false;
                }
                effects.woken_buckets += 1;
            }
        }
        true
    }

    fn wake_bucket(
        &self,
        effects: &mut StateChangeEffects,
        key: ValidityPredicateKey,
        old: U256,
        new: U256,
        budget: &mut WakeBudget<'_>,
    ) -> bool {
        let Some(bucket) = self.blockers.get(&key) else { return true };
        if !budget.charge_keys_and_masks(1) {
            return false;
        }
        if !bucket.extend_affected_with_budget(old, new, &mut effects.affected_transactions, budget)
        {
            return false;
        }
        effects.woken_buckets += 1;
        true
    }
}

/// Account fields that validity predicates read, before and after a state change.
#[derive(Debug, Clone, Copy)]
struct AccountChange {
    old_nonce: u64,
    new_nonce: u64,
    old_balance: U256,
    new_balance: U256,
    /// Whether every storage slot of the account may have changed.
    storage_destroyed: bool,
}

impl ValidityPredicateKey {
    const fn is_state(self) -> bool {
        matches!(self, Self::Balance(_) | Self::Nonce(_) | Self::Storage(_, _))
    }
}

impl PredicateBucket {
    fn insert(&mut self, hash: TxHash, predicate: &ValidityPredicate) {
        match self {
            Self::Flat(hashes) => {
                hashes.insert(hash);
            }
            Self::Ordered(bucket) => bucket.insert(hash, predicate),
        }
    }

    fn remove(&mut self, hash: TxHash, predicate: &ValidityPredicate) {
        match self {
            Self::Flat(hashes) => {
                hashes.remove(&hash);
            }
            Self::Ordered(bucket) => bucket.remove(hash, predicate),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Flat(hashes) => hashes.len(),
            Self::Ordered(bucket) => bucket.len,
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    const fn is_flat(&self) -> bool {
        matches!(self, Self::Flat(_))
    }
    fn take_flat(&mut self) -> Option<B256Set> {
        match self {
            Self::Flat(hashes) => Some(core::mem::take(hashes)),
            Self::Ordered(_) => None,
        }
    }

    fn extend_all_with_budget(
        &self,
        target: &mut Vec<TxHash>,
        budget: &mut WakeBudget<'_>,
    ) -> bool {
        match self {
            Self::Flat(hashes) => extend_hashes_with_budget(hashes.iter(), target, budget),
            Self::Ordered(bucket) => bucket.extend_all_with_budget(target, budget),
        }
    }

    fn extend_affected_with_budget(
        &self,
        old: U256,
        new: U256,
        target: &mut Vec<TxHash>,
        budget: &mut WakeBudget<'_>,
    ) -> bool {
        match self {
            Self::Flat(hashes) => extend_hashes_with_budget(hashes.iter(), target, budget),
            Self::Ordered(bucket) => bucket.extend_affected_with_budget(old, new, target, budget),
        }
    }
}

impl OrderedPredicateBucket {
    fn insert(&mut self, hash: TxHash, predicate: &ValidityPredicate) {
        let Some((mask, kind)) = ordered_predicate(predicate) else { return };
        let hashes = match kind {
            OrderedPredicateKind::Threshold(value) => {
                match mask_group(&mut self.thresholds, mask) {
                    Some(group) => group.entry(value).or_default(),
                    None => &mut self.overflow,
                }
            }
            OrderedPredicateKind::Equal(value) => match mask_group(&mut self.equal, mask) {
                Some(group) => group.entry(value).or_default(),
                None => &mut self.overflow,
            },
            OrderedPredicateKind::NotEqual => {
                mask_group(&mut self.not_equal, mask).unwrap_or(&mut self.overflow)
            }
            OrderedPredicateKind::Never => &mut self.never,
        };
        self.len += usize::from(hashes.insert(hash));
    }

    fn remove(&mut self, hash: TxHash, predicate: &ValidityPredicate) {
        let Some((mask, kind)) = ordered_predicate(predicate) else { return };
        let removed = match kind {
            OrderedPredicateKind::Threshold(value) => {
                remove_hash(&mut self.thresholds, mask, Some(value), hash)
            }
            OrderedPredicateKind::Equal(value) => {
                remove_hash(&mut self.equal, mask, Some(value), hash)
            }
            OrderedPredicateKind::NotEqual => remove_hash(&mut self.not_equal, mask, None, hash),
            OrderedPredicateKind::Never => self.never.remove(&hash),
        } || self.overflow.remove(&hash);
        self.len -= usize::from(removed);
    }

    fn extend_all_with_budget(
        &self,
        target: &mut Vec<TxHash>,
        budget: &mut WakeBudget<'_>,
    ) -> bool {
        let groups = self
            .thresholds
            .values()
            .flat_map(BTreeMap::values)
            .chain(self.equal.values().flat_map(U256Map::values))
            .chain(self.not_equal.values())
            .chain([&self.never, &self.overflow]);
        for hashes in groups {
            if !budget.charge_keys_and_masks(1)
                || !extend_hashes_with_budget(hashes.iter(), target, budget)
            {
                return false;
            }
        }
        true
    }

    fn extend_affected_with_budget(
        &self,
        old: U256,
        new: U256,
        target: &mut Vec<TxHash>,
        budget: &mut WakeBudget<'_>,
    ) -> bool {
        if !budget.charge_keys_and_masks(1)
            || !extend_hashes_with_budget(self.overflow.iter(), target, budget)
        {
            return false;
        }
        for (mask, thresholds) in &self.thresholds {
            if !budget.charge_keys_and_masks(1) {
                return false;
            }
            let old = old & *mask;
            let new = new & *mask;
            if old != new {
                let (lower, upper) = if old < new { (old, new) } else { (new, old) };
                for (_, hashes) in thresholds.range((Excluded(lower), Included(upper))) {
                    if !extend_hashes_with_budget(hashes.iter(), target, budget) {
                        return false;
                    }
                }
            }
        }
        for (mask, equal) in &self.equal {
            if !budget.charge_keys_and_masks(1) {
                return false;
            }
            if let Some(hashes) = equal.get(&(new & *mask))
                && !extend_hashes_with_budget(hashes.iter(), target, budget)
            {
                return false;
            }
        }
        for (mask, hashes) in &self.not_equal {
            if !budget.charge_keys_and_masks(1) {
                return false;
            }
            if (old & *mask) != (new & *mask)
                && !extend_hashes_with_budget(hashes.iter(), target, budget)
            {
                return false;
            }
        }
        true
    }
}

fn ordered_predicate(predicate: &ValidityPredicate) -> Option<(U256, OrderedPredicateKind)> {
    let (mask, op, value) = match predicate {
        ValidityPredicate::Balance { op, value, .. }
        | ValidityPredicate::Nonce { op, value, .. } => (U256::MAX, *op, *value),
        ValidityPredicate::Storage { mask, op, value, .. } => (*mask, *op, *value),
        ValidityPredicate::BlockNumber { .. } | ValidityPredicate::FlashblockIndex { .. } => {
            return None;
        }
    };
    let kind = match op {
        ValidityOperator::LessThan | ValidityOperator::GreaterThanOrEqual => {
            OrderedPredicateKind::Threshold(value)
        }
        ValidityOperator::LessThanOrEqual | ValidityOperator::GreaterThan => value
            .checked_add(U256::ONE)
            .map_or(OrderedPredicateKind::Never, OrderedPredicateKind::Threshold),
        ValidityOperator::Equal => OrderedPredicateKind::Equal(value),
        ValidityOperator::NotEqual => OrderedPredicateKind::NotEqual,
    };
    Some((mask, kind))
}

/// Appends up to the budget's remaining root allowance from `hashes`, returning whether the
/// whole iterator fit.
fn extend_hashes_with_budget<'a>(
    hashes: impl Iterator<Item = &'a TxHash>,
    target: &mut Vec<TxHash>,
    budget: &mut WakeBudget<'_>,
) -> bool {
    for hash in hashes {
        if !budget.charge_roots(1) {
            return false;
        }
        target.push(*hash);
    }
    true
}

/// Returns the `mask` group, or `None` when it is absent and `groups` already holds
/// [`MAX_ORDERED_BUCKET_MASKS`] masks.
fn mask_group<M: Default>(groups: &mut U256Map<M>, mask: U256) -> Option<&mut M> {
    if groups.len() >= MAX_ORDERED_BUCKET_MASKS && !groups.contains_key(&mask) {
        return None;
    }
    Some(groups.entry(mask).or_default())
}

/// Removes `hash` from the `mask` group, pruning the group once it is empty, and returns whether
/// `hash` was present.
fn remove_hash<M>(map: &mut U256Map<M>, mask: U256, value: Option<U256>, hash: TxHash) -> bool
where
    M: BucketMap,
{
    let Some(bucket) = map.get_mut(&mask) else { return false };
    let removed = bucket.remove_hash(value, hash);
    if bucket.is_empty() {
        map.remove(&mask);
    }
    removed
}

trait BucketMap {
    /// Removes `hash` and returns whether it was present.
    fn remove_hash(&mut self, value: Option<U256>, hash: TxHash) -> bool;

    fn is_empty(&self) -> bool;
}

impl BucketMap for BTreeMap<U256, B256Set> {
    fn remove_hash(&mut self, value: Option<U256>, hash: TxHash) -> bool {
        let value = value.expect("threshold index has a value");
        let Some(hashes) = self.get_mut(&value) else { return false };
        let removed = hashes.remove(&hash);
        if hashes.is_empty() {
            self.remove(&value);
        }
        removed
    }

    fn is_empty(&self) -> bool {
        Self::is_empty(self)
    }
}

impl BucketMap for U256Map<B256Set> {
    fn remove_hash(&mut self, value: Option<U256>, hash: TxHash) -> bool {
        let value = value.expect("point index has a value");
        let Some(hashes) = self.get_mut(&value) else { return false };
        let removed = hashes.remove(&hash);
        if hashes.is_empty() {
            self.remove(&value);
        }
        removed
    }

    fn is_empty(&self) -> bool {
        Self::is_empty(self)
    }
}

impl BucketMap for B256Set {
    fn remove_hash(&mut self, _: Option<U256>, hash: TxHash) -> bool {
        self.remove(&hash)
    }

    fn is_empty(&self) -> bool {
        Self::is_empty(self)
    }
}

/// Parked transactions and index-bucket wakeups triggered by one state change.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StateChangeEffects {
    /// Parked transactions whose blocking predicate may have changed and need re-evaluation.
    pub affected_transactions: Vec<TxHash>,
    /// Number of distinct index buckets that were woken.
    pub woken_buckets: usize,
}

#[cfg(test)]
pub mod test_utils {
    //! Hand-rolled evaluation database for a single ordered log spanning account and
    //! storage reads, including reads that fail. Separate method mocks cannot express
    //! this cross-method log.

    use alloy_primitives::{Address, B256, U256};
    use revm::{
        Database,
        database::InMemoryDB,
        database_interface::DBErrorMarker,
        state::{AccountInfo, Bytecode},
    };

    /// A scripted account or storage read failure.
    #[derive(Debug, PartialEq, Eq, thiserror::Error)]
    #[error("scripted state read failure")]
    pub struct ReadError;

    impl DBErrorMarker for ReadError {}

    /// In-memory state with ordered account/slot reads and optional error injection.
    #[derive(Debug, Default)]
    pub struct RecordingDatabase {
        /// State returned by successful reads.
        pub inner: InMemoryDB,
        /// Account reads have no slot; storage reads retain their slot.
        pub reads: Vec<(Address, Option<U256>)>,
        /// One-based read index at which to return an error.
        pub fail_on: Option<usize>,
    }

    impl Database for RecordingDatabase {
        type Error = ReadError;

        fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
            self.reads.push((address, None));
            if self.fail_on == Some(self.reads.len()) {
                return Err(ReadError);
            }
            Ok(self.inner.basic(address).unwrap())
        }

        fn storage(&mut self, address: Address, slot: U256) -> Result<U256, Self::Error> {
            self.reads.push((address, Some(slot)));
            if self.fail_on == Some(self.reads.len()) {
                return Err(ReadError);
            }
            Ok(self.inner.storage(address, slot).unwrap())
        }

        fn code_by_hash(&mut self, _: B256) -> Result<Bytecode, Self::Error> {
            panic!("validity predicates must not load bytecode");
        }

        fn block_hash(&mut self, _: u64) -> Result<B256, Self::Error> {
            panic!("validity predicates must not load block hashes");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alloy_primitives::{Address, B256, U256, map::B256Set};
    use revm::{
        database::{
            AccountStatus, InMemoryDB, TransitionAccount, TransitionState, states::StorageSlot,
        },
        state::{Account, AccountInfo, EvmState, EvmStorageSlot},
    };
    use rstest::rstest;

    use super::{
        MAX_ORDERED_BUCKET_MASKS, ParkedPredicateIndex, StateChangeEffects,
        ValidityPredicateEvaluation, ValidityPredicateKey, WakeBudget,
        test_utils::{ReadError, RecordingDatabase},
    };
    use crate::{
        MAX_KEYS_AND_MASKS_SCANNED, MAX_ROOTS_WOKEN, MAX_WAKE_DESCENDANTS, MAX_WAKE_SCAN_STEPS,
        PredicateContext, ValidityBudget, ValidityConditions, ValidityOperator, ValidityPredicate,
    };

    #[test]
    fn unchanged_storage_slots_do_not_charge_keys_and_masks() {
        let address = Address::with_last_byte(1);
        let slot_count = MAX_KEYS_AND_MASKS_SCANNED as usize + 1;
        let mut account = Account::default();
        for slot in 0..slot_count {
            account.storage.insert(
                U256::from(slot),
                EvmStorageSlot::new(U256::from(slot), Default::default()),
            );
        }
        let state_budget = ValidityBudget::new(Duration::from_secs(60));
        let index = ParkedPredicateIndex::<()>::new(1);
        assert!(
            index
                .affected_by_state_with_budget(
                    &EvmState::from_iter([(address, account)]),
                    &state_budget,
                )
                .affected_transactions
                .is_empty()
        );
        assert!(
            !state_budget.is_exhausted(),
            "read-only state slots are not index work for this account"
        );

        let mut transition =
            TransitionAccount::<revm::database::StorageWithOriginalValues>::default();
        for slot in 0..slot_count {
            transition.storage.insert(U256::from(slot), StorageSlot::new(U256::from(slot)));
        }
        let transition_budget = ValidityBudget::new(Duration::from_secs(60));
        assert!(
            index
                .affected_by_transitions_with_budget(
                    &TransitionState::single(address, transition),
                    &transition_budget,
                )
                .affected_transactions
                .is_empty()
        );
        assert!(
            !transition_budget.is_exhausted(),
            "read-only transition slots are not index work for this account"
        );
    }

    #[test]
    fn ordered_bucket_masks_are_charged_to_keys_and_masks() {
        let address = Address::with_last_byte(2);
        let hash = B256::with_last_byte(2);
        let mut index = ParkedPredicateIndex::new(1);
        let predicate = ValidityPredicate::Storage {
            address,
            slot: U256::ONE,
            mask: U256::MAX,
            op: ValidityOperator::GreaterThan,
            value: U256::from(5),
        };
        index.park(hash, (), predicate.clone());
        index.park(B256::with_last_byte(3), (), predicate);
        let mut account = Account::default();
        account.storage.insert(
            U256::ONE,
            EvmStorageSlot::new_changed(U256::from(10), U256::from(1), Default::default()),
        );
        let budget = ValidityBudget::new(Duration::from_secs(60));
        // The watched slot key and the overflow group leave one unit for the
        // threshold mask, so the threshold mask charge exhausts the budget.
        assert!(budget.charge_keys_and_masks(MAX_KEYS_AND_MASKS_SCANNED - 2));
        let effects = index
            .affected_by_state_with_budget(&EvmState::from_iter([(address, account)]), &budget);
        assert!(effects.affected_transactions.is_empty());
        assert!(budget.is_exhausted(), "inspecting the ordered bucket mask is charged");
    }

    #[test]
    fn exhausted_budget_scans_no_keys_or_masks() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(hash, (), balance(address, ValidityOperator::Equal, 5));
        let budget = ValidityBudget::new(Duration::from_secs(60));
        budget.exhaust();
        assert!(
            index
                .affected_by_state_with_budget(&changed_balance(address, 0, 5), &budget)
                .affected_transactions
                .is_empty()
        );
    }

    #[test]
    fn commit_wake_scan_continues_after_budget_exhaustion() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(hash, (), balance(address, ValidityOperator::Equal, 5));
        let budget = ValidityBudget::new(Duration::from_secs(60));
        budget.exhaust();
        let (effects, complete) =
            index.affected_by_state_for_commit(&changed_balance(address, 0, 5), &budget);
        assert!(complete);
        assert_eq!(effects.affected_transactions, vec![hash]);
    }

    #[test]
    fn commit_wake_deadline_ignores_tiny_selection_cutoff() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(hash, (), balance(address, ValidityOperator::Equal, 5));
        let budget = ValidityBudget::new(Duration::from_nanos(1));
        budget.exhaust();
        let (effects, complete) =
            index.affected_by_state_for_commit(&changed_balance(address, 0, 5), &budget);
        assert!(complete, "selection cutoff must not shorten the per-wake deadline");
        assert_eq!(effects.affected_transactions, vec![hash]);
    }

    #[test]
    fn commit_wake_scan_reports_when_the_root_cap_cuts_it_short() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(hash, (), balance(address, ValidityOperator::Equal, 5));
        let budget = ValidityBudget::new(Duration::from_secs(60));
        let mut wake = WakeBudget::for_commit(&budget);
        assert!(wake.charge_roots(MAX_ROOTS_WOKEN));
        let (effects, complete) =
            index.affected_by_state_with_wake(&changed_balance(address, 0, 5), &mut wake);
        assert!(!complete);
        assert!(effects.affected_transactions.is_empty());
        assert!(
            !budget.is_exhausted(),
            "a root cap cuts the wake short without exhausting selection"
        );
        assert!(budget.charge_candidate_pop());
    }

    #[test]
    fn fresh_commit_wake_allowance_resets_after_saturated_selection_and_wake() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(hash, (), balance(address, ValidityOperator::Equal, 5));
        let budget = ValidityBudget::new(Duration::from_secs(60));
        assert!(budget.charge_roots(MAX_ROOTS_WOKEN));
        assert!(budget.charge_keys_and_masks(MAX_KEYS_AND_MASKS_SCANNED));

        let (effects, complete) =
            index.affected_by_state_for_commit(&changed_balance(address, 0, 5), &budget);
        assert!(complete, "a fresh per-commit wake allowance must not inherit saturation");
        assert_eq!(effects.affected_transactions, vec![hash]);
        assert!(!budget.is_exhausted());
    }

    #[test]
    fn commit_wake_scan_charges_only_watched_keys() {
        let watched = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(2);
        index.park(hash, (), balance(watched, ValidityOperator::Equal, 5));

        let mut unrelated = Account::default();
        unrelated.info.balance = U256::from(9);
        unrelated.original_info_mut().balance = U256::ZERO;
        unrelated.info.nonce = 2;
        unrelated.original_info_mut().nonce = 1;
        let budget = ValidityBudget::new(Duration::from_secs(60));
        let mut wake = WakeBudget::for_commit(&budget);
        assert!(wake.charge_keys_and_masks(MAX_KEYS_AND_MASKS_SCANNED - 1));
        let (effects, complete) = index.affected_by_state_with_wake(
            &EvmState::from_iter([(Address::with_last_byte(2), unrelated)]),
            &mut wake,
        );
        assert!(complete);
        assert!(effects.affected_transactions.is_empty());
        assert!(!budget.is_exhausted());
        assert!(
            wake.charge_keys_and_masks(1),
            "unwatched accounts and fields must not charge keys_and_masks"
        );

        let mut wake = WakeBudget::for_commit(&budget);
        assert!(wake.charge_keys_and_masks(MAX_KEYS_AND_MASKS_SCANNED - 1));
        let (effects, complete) =
            index.affected_by_state_with_wake(&changed_balance(watched, 0, 5), &mut wake);
        assert!(complete);
        assert_eq!(effects.affected_transactions, vec![hash]);
        assert!(!budget.is_exhausted());
        assert!(!wake.charge_keys_and_masks(1));

        let mut wake = WakeBudget::for_commit(&budget);
        assert!(wake.charge_keys_and_masks(MAX_KEYS_AND_MASKS_SCANNED));
        let (effects, complete) =
            index.affected_by_state_with_wake(&changed_balance(watched, 0, 5), &mut wake);
        assert!(!complete);
        assert!(effects.affected_transactions.is_empty());
        assert!(
            !budget.is_exhausted(),
            "a wake key cap overflow cuts the scan short without exhausting selection"
        );
        assert!(budget.charge_candidate_pop());
    }

    #[test]
    fn commit_wake_scan_caps_unwatched_accounts() {
        let watched = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(hash, (), balance(watched, ValidityOperator::Equal, 5));
        let budget = ValidityBudget::new(Duration::from_secs(60));
        let mut wake = WakeBudget::for_commit(&budget);
        assert!(wake.charge_scan_steps(MAX_WAKE_SCAN_STEPS - 1));
        let mut first = Account::default();
        first.info.balance = U256::from(1);
        first.original_info_mut().balance = U256::ZERO;
        let mut second = first.clone();
        second.info.balance = U256::from(2);
        let (effects, complete) = index.affected_by_state_with_wake(
            &EvmState::from_iter([
                (Address::with_last_byte(2), first),
                (Address::with_last_byte(3), second),
            ]),
            &mut wake,
        );
        assert!(!complete, "unwatched account scans must charge scan steps");
        assert!(effects.affected_transactions.is_empty());
        assert!(!budget.is_exhausted());
        assert!(budget.charge_candidate_pop());
    }

    #[test]
    fn commit_wake_scan_stops_at_its_deadline() {
        let watched = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(hash, (), balance(watched, ValidityOperator::Equal, 5));
        let budget = ValidityBudget::new(Duration::from_millis(10));
        let mut wake = WakeBudget::for_commit(&budget);
        for _ in 0..64 {
            assert!(wake.charge_scan_step());
        }
        std::thread::sleep(Duration::from_millis(20));
        let (effects, complete) =
            index.affected_by_state_with_wake(&changed_balance(watched, 0, 5), &mut wake);
        assert!(!complete);
        assert!(effects.affected_transactions.is_empty());
        assert!(!budget.is_exhausted(), "a wake deadline does not exhaust selection");
        assert!(budget.charge_candidate_pop());
    }

    #[test]
    fn bounded_scan_stops_at_its_deadline_and_exhausts_selection() {
        let budget = ValidityBudget::new(Duration::from_millis(10));
        let mut wake = WakeBudget::bounded(&budget);
        for _ in 0..64 {
            assert!(wake.charge_scan_step());
        }
        std::thread::sleep(Duration::from_millis(20));
        assert!(!wake.charge_scan_step());
        assert!(budget.is_exhausted());
    }

    #[test]
    fn hot_slot_commit_rehits_do_not_saturate_wake_roots() {
        let address = Address::with_last_byte(1);
        let predicate = ValidityPredicate::Storage {
            address,
            slot: U256::from(7),
            mask: U256::MAX,
            op: ValidityOperator::NotEqual,
            value: U256::ZERO,
        };
        let mut index = ParkedPredicateIndex::new(2);
        for byte in 1u8..=64 {
            index.park(B256::with_last_byte(byte), (), predicate.clone());
        }
        let budget = ValidityBudget::new(Duration::from_secs(60));
        for commit in 0..65u64 {
            let state = changed_storage(address, commit, commit + 1);
            let (effects, complete) = index.affected_by_state_for_commit(&state, &budget);
            assert!(complete, "commit {commit} exceeded a fresh wake allowance");
            assert_eq!(effects.affected_transactions.len(), 64);
            for hash in effects.affected_transactions {
                assert!(index.reindex(hash, predicate.clone()));
            }
        }
        assert_eq!(index.len(), 64);
        assert!(!budget.is_exhausted());
    }

    #[test]
    fn wake_descendant_allowance_resets_per_wake() {
        let budget = ValidityBudget::new(Duration::from_secs(60));
        let mut wake = WakeBudget::for_commit(&budget);
        assert!(wake.charge_descendants(MAX_WAKE_DESCENDANTS - 1));
        assert!(wake.charge_descendant());
        assert!(!wake.charge_descendant());
        assert!(!budget.is_exhausted());

        let mut next = WakeBudget::for_commit(&budget);
        assert!(next.charge_descendants(MAX_WAKE_DESCENDANTS));
        assert!(!next.charge_descendant());
        assert!(!budget.is_exhausted());
    }

    fn balance(address: Address, op: ValidityOperator, value: u64) -> ValidityPredicate {
        ValidityPredicate::Balance { address, op, value: U256::from(value) }
    }

    fn storage(
        address: Address,
        mask: U256,
        op: ValidityOperator,
        value: u64,
    ) -> ValidityPredicate {
        ValidityPredicate::Storage {
            address,
            slot: U256::from(7),
            mask,
            op,
            value: U256::from(value),
        }
    }

    fn changed_balance(address: Address, old: u64, new: u64) -> EvmState {
        let mut account = Account::default();
        account.info.balance = U256::from(new);
        account.original_info_mut().balance = U256::from(old);
        EvmState::from_iter([(address, account)])
    }

    fn changed_storage(address: Address, old: u64, new: u64) -> EvmState {
        let mut account = Account::default();
        account.storage.insert(
            U256::from(7),
            EvmStorageSlot::new_changed(U256::from(old), U256::from(new), Default::default()),
        );
        EvmState::from_iter([(address, account)])
    }

    #[test]
    fn state_partition_order_short_circuits_failures_and_propagates_errors() {
        let first = Address::with_last_byte(1);
        let second = Address::with_last_byte(2);
        let nonce_address = Address::with_last_byte(3);
        let storage_address = Address::with_last_byte(4);
        let ordered = [
            balance(first, ValidityOperator::Equal, 1),
            balance(second, ValidityOperator::Equal, 2),
            ValidityPredicate::Nonce {
                address: nonce_address,
                op: ValidityOperator::Equal,
                value: U256::from(3),
            },
            storage(storage_address, U256::from(0xff), ValidityOperator::Equal, 4),
        ];
        let conditions = ValidityConditions::new(vec![
            ordered[3].clone(),
            ordered[2].clone(),
            ordered[0].clone(),
            ordered[1].clone(),
        ]);
        let context = PredicateContext { block_number: 100 };
        let expected_reads = [
            (first, None),
            (second, None),
            (nonce_address, None),
            (storage_address, Some(U256::from(7))),
        ];
        let mut db = RecordingDatabase::default();
        for (index, predicate) in ordered.iter().enumerate() {
            db.reads.clear();
            let blocker = match index {
                0 => ValidityPredicateKey::Balance(first),
                1 => ValidityPredicateKey::Balance(second),
                2 => ValidityPredicateKey::Nonce(nonce_address),
                _ => ValidityPredicateKey::Storage(storage_address, U256::from(7)),
            };
            assert_eq!(
                ValidityPredicateEvaluation::evaluate(&conditions, &mut db, &context),
                Ok(ValidityPredicateEvaluation::Unsatisfied {
                    blocker,
                    predicate: predicate.clone(),
                    expired: false
                })
            );
            assert!(conditions.contains(predicate));
            assert_eq!(db.reads, expected_reads[..=index]);
            match index {
                0 => db.inner.insert_account_info(
                    first,
                    AccountInfo { balance: U256::ONE, ..Default::default() },
                ),
                1 => db.inner.insert_account_info(
                    second,
                    AccountInfo { balance: U256::from(2), ..Default::default() },
                ),
                2 => db.inner.insert_account_info(
                    nonce_address,
                    AccountInfo { nonce: 3, ..Default::default() },
                ),
                _ => db
                    .inner
                    .insert_account_storage(storage_address, U256::from(7), U256::from(0x104))
                    .unwrap(),
            }
        }
        db.reads.clear();
        assert_eq!(
            ValidityPredicateEvaluation::evaluate(&conditions, &mut db, &context),
            Ok(ValidityPredicateEvaluation::Matched)
        );
        assert_eq!(db.reads, expected_reads);
        for failing_read in 1..=4 {
            db.reads.clear();
            db.fail_on = Some(failing_read);
            assert_eq!(
                ValidityPredicateEvaluation::evaluate(&conditions, &mut db, &context),
                Err(ReadError)
            );
            assert_eq!(db.reads, expected_reads[..failing_read]);
        }
    }

    #[test]
    fn timing_blockers_are_normalized_and_gate_even_failing_state_reads() {
        let state = balance(Address::ZERO, ValidityOperator::Equal, 1);
        let conditions = ValidityConditions::new(vec![
            state,
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::GreaterThan,
                value: U256::from(9),
            },
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThan,
                value: U256::from(21),
            },
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::NotEqual,
                value: U256::from(15),
            },
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::NotEqual,
                value: U256::from(15),
            },
        ]);
        for (block_number, op, value, expired) in [
            (9, ValidityOperator::GreaterThanOrEqual, 10, false),
            (15, ValidityOperator::NotEqual, 15, false),
            (21, ValidityOperator::LessThanOrEqual, 20, true),
        ] {
            let context = PredicateContext { block_number };
            let blocker = ValidityPredicateKey::BlockNumber;
            let predicate = ValidityPredicate::BlockNumber { op, value: U256::from(value) };
            let mut db = RecordingDatabase { fail_on: Some(1), ..Default::default() };
            assert_eq!(
                ValidityPredicateEvaluation::evaluate(&conditions, &mut db, &context),
                Ok(ValidityPredicateEvaluation::Unsatisfied {
                    blocker,
                    predicate: predicate.clone(),
                    expired
                })
            );
            assert!(conditions.contains(&predicate));
            assert!(db.reads.is_empty());
        }
        let mut db = RecordingDatabase { fail_on: Some(1), ..Default::default() };
        let context = PredicateContext { block_number: 11 };
        assert_eq!(
            ValidityPredicateEvaluation::evaluate(&conditions, &mut db, &context),
            Err(ReadError)
        );
        assert_eq!(db.reads, [(Address::ZERO, None)]);
        db.reads.clear();
        assert_eq!(
            ValidityPredicateEvaluation::evaluate(ValidityConditions::empty(), &mut db, &context),
            Ok(ValidityPredicateEvaluation::Matched)
        );
        assert!(db.reads.is_empty());
    }

    #[test]
    fn timing_mismatch_parks_without_reading_state() {
        let address = Address::with_last_byte(1);
        let conditions = ValidityConditions::new(vec![
            balance(address, ValidityOperator::GreaterThan, 0),
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(101),
            },
        ]);
        let context = PredicateContext { block_number: 100 };
        let mut db = InMemoryDB::default();
        assert_eq!(
            ValidityPredicateEvaluation::evaluate(&conditions, &mut db, &context).unwrap(),
            ValidityPredicateEvaluation::Unsatisfied {
                blocker: ValidityPredicateKey::BlockNumber,
                predicate: ValidityPredicate::BlockNumber {
                    op: ValidityOperator::GreaterThanOrEqual,
                    value: U256::from(101)
                },
                expired: false,
            },
        );
        assert!(db.cache.accounts.is_empty(), "timing gate must not load account state");
        let next = PredicateContext { block_number: 101 };
        let evaluation =
            ValidityPredicateEvaluation::evaluate(&conditions, &mut db, &next).unwrap();
        assert!(
            matches!(evaluation, ValidityPredicateEvaluation::Unsatisfied { blocker: ValidityPredicateKey::Balance(found), .. } if found == address)
        );
        assert!(db.cache.accounts.contains_key(&address));
    }

    #[test]
    fn passed_nonce_upper_bounds_remain_ineligible_until_block_expiry() {
        let address = Address::with_last_byte(1);
        let context = PredicateContext { block_number: 100 };
        for (op, initial_nonce) in [
            (ValidityOperator::Equal, 3),
            (ValidityOperator::LessThan, 2),
            (ValidityOperator::LessThanOrEqual, 3),
        ] {
            let predicates = [
                ValidityPredicate::Nonce { address, op, value: U256::from(3) },
                ValidityPredicate::BlockNumber {
                    op: ValidityOperator::LessThanOrEqual,
                    value: U256::from(102),
                },
            ];
            let predicates = ValidityConditions::new(predicates.to_vec());
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                address,
                AccountInfo { nonce: initial_nonce, ..Default::default() },
            );
            assert_eq!(
                ValidityPredicateEvaluation::evaluate(&predicates, &mut db, &context).unwrap(),
                ValidityPredicateEvaluation::Matched,
            );
            db.insert_account_info(address, AccountInfo { nonce: 4, ..Default::default() });
            assert_eq!(
                ValidityPredicateEvaluation::evaluate(&predicates, &mut db, &context).unwrap(),
                ValidityPredicateEvaluation::Unsatisfied {
                    blocker: ValidityPredicateKey::Nonce(address),
                    predicate: ValidityPredicate::Nonce { address, op, value: U256::from(3) },
                    expired: false,
                },
            );
            let expired_context = PredicateContext { block_number: 103 };
            assert_eq!(
                ValidityPredicateEvaluation::evaluate(&predicates, &mut db, &expired_context)
                    .unwrap(),
                ValidityPredicateEvaluation::Unsatisfied {
                    blocker: ValidityPredicateKey::BlockNumber,
                    predicate: ValidityPredicate::BlockNumber {
                        op: ValidityOperator::LessThanOrEqual,
                        value: U256::from(102)
                    },
                    expired: true,
                },
            );
        }
    }

    #[test]
    fn deleted_accounts_with_zero_original_nonce_do_not_wake_riders() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        for threshold in [1, 32] {
            let mut index = ParkedPredicateIndex::new(threshold);
            index.park(
                hash,
                (),
                ValidityPredicate::Nonce {
                    address,
                    op: ValidityOperator::GreaterThanOrEqual,
                    value: U256::ONE,
                },
            );
            let mut account = Account::default();
            account.info.nonce = 1;
            account.mark_selfdestruct();
            assert_eq!(
                index.affected_by_state(&EvmState::from_iter([(address, account)])),
                StateChangeEffects::default(),
            );
        }
    }

    #[test]
    fn nonce_buckets_wake_on_nonce_changes_only() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        for threshold in [1, 32] {
            let mut index = ParkedPredicateIndex::new(threshold);
            index.park(
                hash,
                (),
                ValidityPredicate::Nonce {
                    address,
                    op: ValidityOperator::GreaterThanOrEqual,
                    value: U256::from(10),
                },
            );
            assert_eq!(
                index.affected_by_state(&changed_balance(address, 9, 10)),
                StateChangeEffects::default(),
            );
            let mut account = Account::default();
            account.original_info_mut().nonce = 9;
            account.info.nonce = 10;
            assert_eq!(
                index.affected_by_state(&EvmState::from_iter([(address, account)])),
                StateChangeEffects { affected_transactions: vec![hash], woken_buckets: 1 },
            );
            assert_eq!(index.remove(hash), Some(()));
            assert!(index.is_empty());
        }
    }

    #[test]
    fn ordered_nonce_buckets_wake_each_operator_at_its_boundary() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        for (op, old, new) in [
            (ValidityOperator::LessThan, 10, 9),
            (ValidityOperator::LessThanOrEqual, 11, 10),
            (ValidityOperator::Equal, 9, 10),
            (ValidityOperator::NotEqual, 10, 11),
            (ValidityOperator::GreaterThan, 10, 11),
            (ValidityOperator::GreaterThanOrEqual, 9, 10),
        ] {
            let mut index = ParkedPredicateIndex::new(1);
            index.park(hash, (), ValidityPredicate::Nonce { address, op, value: U256::from(10) });
            let mut account = Account::default();
            account.original_info_mut().nonce = old;
            account.info.nonce = new;
            assert_eq!(
                index
                    .affected_by_state(&EvmState::from_iter([(address, account)]))
                    .affected_transactions,
                vec![hash],
            );
        }
    }

    #[test]
    fn ordered_nonce_bucket_skips_uncrossed_threshold_and_wakes_on_deletion() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(
            hash,
            (),
            ValidityPredicate::Nonce { address, op: ValidityOperator::Equal, value: U256::ZERO },
        );
        index.park(
            B256::with_last_byte(2),
            (),
            ValidityPredicate::Nonce { address, op: ValidityOperator::Equal, value: U256::from(5) },
        );
        let mut account = Account::default();
        account.original_info_mut().nonce = 9;
        account.info.nonce = 10;
        assert!(
            index
                .affected_by_state(&EvmState::from_iter([(address, account.clone())]))
                .affected_transactions
                .is_empty()
        );
        account.mark_selfdestruct();
        assert_eq!(
            index
                .affected_by_state(&EvmState::from_iter([(address, account)]))
                .affected_transactions,
            vec![hash],
        );
    }

    #[rstest]
    fn default_index_skips_writes_that_satisfy_no_parked_predicate(
        #[values(2, 3, 16)] members: u8,
    ) {
        let address = Address::with_last_byte(1);
        let mut index = ParkedPredicateIndex::default();
        for byte in 0..members {
            index.park(
                B256::with_last_byte(byte),
                (),
                storage(address, U256::MAX, ValidityOperator::Equal, 3),
            );
        }
        assert!(
            index
                .affected_by_state(&changed_storage(address, 1, 2))
                .affected_transactions
                .is_empty()
        );
        assert_eq!(
            index.affected_by_state(&changed_storage(address, 2, 3)).affected_transactions.len(),
            usize::from(members)
        );
    }

    #[rstest]
    fn wakes_follow_committed_account_state(#[values(1, 32)] threshold: usize) {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(threshold);
        index.park(hash, (), balance(address, ValidityOperator::Equal, 0));
        let mut account = Account::default();
        account.original_info_mut().balance = U256::ONE;
        account.info.balance = U256::ONE;
        account.mark_selfdestruct();
        assert_eq!(
            index
                .affected_by_state(&EvmState::from_iter([(address, account)]))
                .affected_transactions,
            vec![hash],
        );
    }

    #[rstest]
    fn wakes_skip_unchanged_committed_account_state(#[values(1, 32)] threshold: usize) {
        let address = Address::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(threshold);
        index.park(
            B256::with_last_byte(1),
            (),
            balance(address, ValidityOperator::GreaterThanOrEqual, 1),
        );
        let mut account = Account::default();
        account.info.balance = U256::from(5);
        account.mark_selfdestruct();
        assert_eq!(
            index.affected_by_state(&EvmState::from_iter([(address, account)])),
            StateChangeEffects::default(),
        );
    }

    #[test]
    fn flat_bucket_wakes_every_rider() {
        let address = Address::with_last_byte(1);
        let hashes = [B256::with_last_byte(1), B256::with_last_byte(2)];
        let mut index = ParkedPredicateIndex::new(3);
        for hash in hashes {
            index.park(hash, (), balance(address, ValidityOperator::GreaterThan, 10));
        }
        let effects = index.affected_by_state(&changed_balance(address, 1, 2));
        assert_eq!(effects.woken_buckets, 1);
        assert_eq!(
            effects.affected_transactions.into_iter().collect::<B256Set>(),
            B256Set::from_iter(hashes)
        );
    }

    #[test]
    fn ordered_bucket_skips_uncrossed_thresholds_and_wakes_crossed_ones() {
        let address = Address::with_last_byte(1);
        let first = B256::with_last_byte(1);
        let second = B256::with_last_byte(2);
        let mut index = ParkedPredicateIndex::new(2);
        index.park(first, (), balance(address, ValidityOperator::GreaterThanOrEqual, 10));
        index.park(second, (), balance(address, ValidityOperator::GreaterThanOrEqual, 20));
        assert!(
            index
                .affected_by_state(&changed_balance(address, 1, 9))
                .affected_transactions
                .is_empty()
        );
        assert_eq!(
            index.affected_by_state(&changed_balance(address, 9, 12)).affected_transactions,
            vec![first]
        );
        assert_eq!(
            index.affected_by_state(&changed_balance(address, 12, 25)).affected_transactions,
            vec![second]
        );
    }

    #[test]
    fn ordered_bucket_wakes_each_threshold_operator_at_its_boundary() {
        let address = Address::with_last_byte(1);
        for (hash, op, old, new) in [
            (B256::with_last_byte(1), ValidityOperator::LessThan, 10, 9),
            (B256::with_last_byte(2), ValidityOperator::LessThanOrEqual, 11, 10),
            (B256::with_last_byte(3), ValidityOperator::GreaterThan, 10, 11),
        ] {
            let mut index = ParkedPredicateIndex::new(1);
            index.park(hash, (), balance(address, op, 10));
            assert_eq!(
                index.affected_by_state(&changed_balance(address, old, new)).affected_transactions,
                vec![hash]
            );
        }
    }

    #[test]
    fn ordered_bucket_wakes_masked_storage_point_operators() {
        let address = Address::with_last_byte(1);
        let equal = B256::with_last_byte(1);
        let not_equal = B256::with_last_byte(2);
        let mask = U256::from(0xff);

        let mut index = ParkedPredicateIndex::new(1);
        index.park(equal, (), storage(address, mask, ValidityOperator::Equal, 10));
        assert_eq!(
            index.affected_by_state(&changed_storage(address, 0x109, 0x20a)).affected_transactions,
            vec![equal]
        );

        let mut index = ParkedPredicateIndex::new(1);
        index.park(not_equal, (), storage(address, mask, ValidityOperator::NotEqual, 10));
        assert_eq!(
            index.affected_by_state(&changed_storage(address, 0x10a, 0x20b)).affected_transactions,
            vec![not_equal]
        );
    }

    #[test]
    fn reindex_and_remove_update_ordered_buckets() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(hash, 7, balance(address, ValidityOperator::GreaterThan, 10));
        assert!(index.reindex(hash, balance(address, ValidityOperator::GreaterThan, 20)));
        assert!(
            index
                .affected_by_state(&changed_balance(address, 9, 11))
                .affected_transactions
                .is_empty()
        );
        assert_eq!(index.remove(hash), Some(7));
        assert_eq!(
            index.affected_by_state(&changed_balance(address, 19, 21)),
            StateChangeEffects::default()
        );
    }

    #[test]
    fn ordered_bucket_retains_never_satisfied_predicates() {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(1);
        index.park(
            hash,
            7,
            ValidityPredicate::Balance {
                address,
                op: ValidityOperator::GreaterThan,
                value: U256::MAX,
            },
        );
        assert_eq!(index.bucket_stats(), (1, 1));
        assert!(
            index
                .affected_by_state(&changed_balance(address, 0, 1))
                .affected_transactions
                .is_empty()
        );
        assert_eq!(index.remove(hash), Some(7));
        assert!(index.is_empty());
    }

    #[test]
    fn ordered_bucket_wakes_predicates_beyond_the_mask_cap_on_every_write() {
        let address = Address::with_last_byte(1);
        let hashes: Vec<B256> =
            (0..=MAX_ORDERED_BUCKET_MASKS as u8).map(B256::with_last_byte).collect();
        let mut index = ParkedPredicateIndex::new(1);
        // Each predicate waits for its own bit, so each has a distinct mask.
        for (bit, hash) in hashes.iter().enumerate() {
            let mask = 1 << bit;
            index.park(
                *hash,
                (),
                storage(address, U256::from(mask), ValidityOperator::Equal, mask),
            );
        }
        let overflowed = hashes[MAX_ORDERED_BUCKET_MASKS];
        let woken = |index: &ParkedPredicateIndex<()>, new: u64| {
            B256Set::from_iter(
                index.affected_by_state(&changed_storage(address, 0, new)).affected_transactions,
            )
        };

        assert_eq!(woken(&index, 1 << 20), B256Set::from_iter([overflowed]));
        assert_eq!(woken(&index, 1 << 3), B256Set::from_iter([hashes[3], overflowed]));
        assert_eq!(index.remove(overflowed), Some(()));
        assert!(woken(&index, 1 << 20).is_empty());
        assert_eq!(index.bucket_stats(), (1, MAX_ORDERED_BUCKET_MASKS));
    }

    #[test]
    fn ordered_bucket_stats_track_park_reindex_and_remove() {
        let address = Address::with_last_byte(1);
        let other_address = Address::with_last_byte(2);
        let hashes: Vec<B256> = (1..=6).map(B256::with_last_byte).collect();
        let mut index = ParkedPredicateIndex::new(1);
        for (hash, op, value) in [
            (hashes[0], ValidityOperator::GreaterThanOrEqual, 10),
            (hashes[1], ValidityOperator::GreaterThanOrEqual, 10),
            (hashes[2], ValidityOperator::LessThan, 20),
            (hashes[3], ValidityOperator::Equal, 30),
            (hashes[4], ValidityOperator::NotEqual, 40),
            (hashes[5], ValidityOperator::GreaterThan, u64::MAX),
        ] {
            index.park(hash, (), balance(address, op, value));
        }
        index.park(
            hashes[5],
            (),
            ValidityPredicate::Balance {
                address,
                op: ValidityOperator::GreaterThan,
                value: U256::MAX,
            },
        );
        assert_eq!(index.bucket_stats(), (1, 6));

        assert!(index.reindex(hashes[0], balance(address, ValidityOperator::Equal, 50)));
        assert!(index.reindex(hashes[3], balance(address, ValidityOperator::Equal, 30)));
        assert_eq!(index.bucket_stats(), (1, 6));

        assert!(index.reindex(hashes[1], balance(other_address, ValidityOperator::Equal, 1)));
        assert_eq!(index.bucket_stats(), (2, 5));

        for hash in &hashes[2..] {
            assert_eq!(index.remove(*hash), Some(()));
        }
        assert_eq!(index.remove(hashes[2]), None);
        assert_eq!(index.bucket_stats(), (2, 1));

        assert_eq!(index.remove(hashes[0]), Some(()));
        assert_eq!(index.remove(hashes[1]), Some(()));
        assert!(index.is_empty());
        assert_eq!(index.bucket_stats(), (0, 0));
    }

    fn nonce_only() -> AccountInfo {
        AccountInfo { nonce: 1, ..Default::default() }
    }

    /// A deployed contract that never sent a transaction keeps nonce zero but can hold storage.
    fn code_only() -> AccountInfo {
        AccountInfo { code_hash: B256::with_last_byte(1), ..Default::default() }
    }

    #[rstest]
    #[case::state(None)]
    #[case::destroyed_storage(Some((true, AccountStatus::Changed, nonce_only())))]
    #[case::destroyed_status(Some((false, AccountStatus::Destroyed, nonce_only())))]
    #[case::destroyed_code_only(Some((false, AccountStatus::Destroyed, code_only())))]
    #[case::destroyed_again(Some((false, AccountStatus::DestroyedAgain, nonce_only())))]
    #[case::destroyed_changed(Some((true, AccountStatus::DestroyedChanged, nonce_only())))]
    fn destroyed_accounts_wake_only_their_own_storage_blockers(
        #[values(1, 32)] threshold: usize,
        #[case] transition: Option<(bool, AccountStatus, AccountInfo)>,
    ) {
        let destroyed = Address::with_last_byte(1);
        let other = Address::with_last_byte(2);
        let hashes = |bytes: &[u8]| bytes.iter().copied().map(B256::with_last_byte).collect();
        let destroy = |index: &ParkedPredicateIndex<()>| -> B256Set {
            let effects = match &transition {
                None => {
                    let mut account = Account::default();
                    account.mark_selfdestruct();
                    index.affected_by_state(&EvmState::from_iter([(destroyed, account)]))
                }
                Some((storage_was_destroyed, status, previous_info)) => index
                    .affected_by_transitions(&TransitionState::single(
                        destroyed,
                        TransitionAccount {
                            status: *status,
                            storage_was_destroyed: *storage_was_destroyed,
                            previous_info: Some(previous_info.clone()),
                            ..Default::default()
                        },
                    )),
            };
            effects.affected_transactions.into_iter().collect()
        };
        let mut index = ParkedPredicateIndex::new(threshold);
        for (byte, (address, slot)) in
            (0..).zip([(destroyed, 0), (destroyed, 0), (destroyed, 1), (other, 0)])
        {
            let predicate = ValidityPredicate::Storage {
                address,
                slot: U256::from(slot),
                mask: U256::MAX,
                op: ValidityOperator::GreaterThan,
                value: U256::from(10),
            };
            index.park(B256::with_last_byte(byte), (), predicate);
        }
        index.park(B256::with_last_byte(4), (), balance(destroyed, ValidityOperator::Equal, 1));
        assert_eq!(destroy(&index), hashes(&[0, 1, 2]));
        index.remove(B256::with_last_byte(0));
        assert!(index.reindex(B256::with_last_byte(2), balance(other, ValidityOperator::Equal, 1)));
        assert_eq!(destroy(&index), hashes(&[1]));
        index.remove(B256::with_last_byte(1));
        index.remove(B256::with_last_byte(3));
        assert!(index.storage_slots.is_empty());
    }

    #[rstest]
    #[case::state(None)]
    #[case::new_account(Some(None))]
    #[case::funded_account(Some(Some(AccountInfo::from_balance(U256::from(1)))))]
    fn accounts_created_and_destroyed_in_one_change_wake_no_storage_blockers(
        #[values(1, 32)] threshold: usize,
        #[case] previous_info: Option<Option<AccountInfo>>,
    ) {
        let address = Address::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(threshold);
        for slot in [0, 1] {
            let predicate = ValidityPredicate::Storage {
                address,
                slot: U256::from(slot),
                mask: U256::MAX,
                op: ValidityOperator::GreaterThan,
                value: U256::from(10),
            };
            index.park(B256::with_last_byte(slot), (), predicate);
        }

        let effects = previous_info.map_or_else(
            || {
                // The transaction wrote slot 0 before destroying the account it created.
                let mut account = Account::default();
                account.mark_created();
                account.mark_selfdestruct();
                account.storage.insert(
                    U256::ZERO,
                    EvmStorageSlot::new_changed(U256::ZERO, U256::from(11), Default::default()),
                );
                index.affected_by_state(&EvmState::from_iter([(address, account)]))
            },
            |previous_info| {
                index.affected_by_transitions(&TransitionState::single(
                    address,
                    TransitionAccount {
                        status: AccountStatus::Destroyed,
                        storage_was_destroyed: true,
                        previous_info,
                        ..Default::default()
                    },
                ))
            },
        );
        assert_eq!(effects, StateChangeEffects::default());
    }

    #[rstest]
    #[case::new_account(None)]
    #[case::funded_account(Some(AccountInfo::from_balance(U256::from(1))))]
    fn recreated_accounts_wake_only_their_written_storage_blockers(
        #[values(1, 32)] threshold: usize,
        #[case] previous_info: Option<AccountInfo>,
    ) {
        let address = Address::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(threshold);
        for slot in [0, 1] {
            let predicate = ValidityPredicate::Storage {
                address,
                slot: U256::from(slot),
                mask: U256::MAX,
                op: ValidityOperator::GreaterThan,
                value: U256::from(10),
            };
            index.park(B256::with_last_byte(slot), (), predicate);
        }

        // Pre-execution destroyed the account, then re-created it and wrote slot 0.
        let effects = index.affected_by_transitions(&TransitionState::single(
            address,
            TransitionAccount {
                status: AccountStatus::DestroyedChanged,
                storage_was_destroyed: true,
                previous_info,
                info: Some(AccountInfo { nonce: 1, ..Default::default() }),
                storage: [(U256::ZERO, StorageSlot::new_changed(U256::ZERO, U256::from(11)))]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        ));
        assert_eq!(effects.affected_transactions, vec![B256::with_last_byte(0)]);
    }
}
