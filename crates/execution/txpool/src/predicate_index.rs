//! Validity-predicate evaluation and indexing by the state location that blocks a transaction.

use core::ops::Bound::{Excluded, Included};
use std::collections::BTreeMap;

use alloy_primitives::{
    Address, KECCAK256_EMPTY, TxHash, U256,
    map::{AddressMap, B256Map, B256Set, HashMap, U256Map, U256Set},
};
use evm2::evm::{AccountChanges, AccountInfo, Database};
use reth_evm::BundleState;
use reth_execution_types::StateUpdate;

use crate::{PredicateContext, ValidityConditions, ValidityOperator, ValidityPredicate};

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

    /// Returns parked transactions and index-bucket wakeups triggered by `changes`, one
    /// transaction's account changes.
    pub fn affected_by_state<'a>(
        &self,
        changes: impl IntoIterator<Item = AccountChanges<'a>>,
    ) -> StateChangeEffects {
        let mut effects = StateChangeEffects::default();
        for account in changes {
            let destroyed = account.selfdestructed;
            // An account created in this transaction had no storage before it, so destroying it
            // cannot change a storage predicate. EIP-6780 only destroys such accounts.
            let storage_destroyed = destroyed && !account.created;
            // Deleted accounts read as nonce and balance zero, regardless of the retained account
            // info. An account the EVM keeps with a balance is no longer marked as destroyed.
            let (new_nonce, new_balance) = if destroyed {
                (0, U256::ZERO)
            } else {
                account.current.map_or((0, U256::ZERO), |info| (info.nonce, info.balance))
            };
            self.wake_account(
                &mut effects,
                account.address,
                AccountChange {
                    old_nonce: account.original.map_or(0, |info| info.nonce),
                    new_nonce,
                    old_balance: account.original.map_or(U256::ZERO, |info| info.balance),
                    new_balance,
                    storage_destroyed,
                },
                account
                    .storage
                    .changed_slots()
                    .filter(|_| !destroyed)
                    .map(|(slot, value)| (*slot, value.original, value.current)),
            );
        }
        effects
    }

    /// Returns parked transactions and index-bucket wakeups triggered by the net changes of
    /// `updates`, consecutive commits applied on top of one state.
    ///
    /// Builders use it for writes made outside the selection loop, such as pre-execution system
    /// calls and deposits, which never pass through [`Self::affected_by_state`]. A location
    /// changed and later restored by these commits wakes nothing.
    pub fn affected_by_updates(&self, updates: &[StateUpdate]) -> StateChangeEffects {
        let mut net = AddressMap::<NetAccountChange<'_>>::default();
        for account in updates.iter().flat_map(|update| &update.accounts) {
            let change = net.entry(account.address).or_insert_with(|| NetAccountChange {
                original: account.original.as_ref(),
                current: None,
                storage_destroyed: false,
                storage: U256Map::default(),
            });
            change.current = account.current.as_ref();
            if account.wiped || account.current.is_none() {
                change.storage_destroyed = true;
                for (_, present) in change.storage.values_mut() {
                    *present = U256::ZERO;
                }
            }
            for (key, slot) in &account.storage {
                change
                    .storage
                    .entry(*key)
                    .or_insert((slot.previous_or_original_value, slot.present_value))
                    .1 = slot.present_value;
            }
        }

        let mut effects = StateChangeEffects::default();
        for (address, change) in net {
            self.wake_account(
                &mut effects,
                address,
                AccountChange {
                    old_nonce: change.original.map_or(0, |info| info.nonce),
                    new_nonce: change.current.map_or(0, |info| info.nonce),
                    old_balance: change.original.map_or(U256::ZERO, |info| info.balance),
                    new_balance: change.current.map_or(U256::ZERO, |info| info.balance),
                    // Storage can exist only on an account that had code or a nonce before.
                    storage_destroyed: change.storage_destroyed
                        && change.original.is_some_and(|info| {
                            info.nonce != 0 || info.code_hash != KECCAK256_EMPTY
                        }),
                },
                change
                    .storage
                    .into_iter()
                    .filter(|(_, (original, present))| original != present)
                    .map(|(key, (original, present))| (key, original, present)),
            );
        }
        effects
    }

    /// Returns parked transactions and index-bucket wakeups triggered by the net changes a block's
    /// [`BundleState`] holds relative to the block's parent state.
    ///
    /// A transaction that still failed its predicate on the parent state and is not returned here
    /// still fails it on the block: no key its blocking predicate reads has a different value.
    pub fn affected_by_bundle(&self, bundle: &BundleState) -> StateChangeEffects {
        let mut effects = StateChangeEffects::default();
        for (address, account) in &bundle.state {
            let old = account.original_info.as_ref();
            let new = account.info.as_ref();
            self.wake_account(
                &mut effects,
                *address,
                AccountChange {
                    old_nonce: old.map_or(0, |info| info.nonce),
                    new_nonce: new.map_or(0, |info| info.nonce),
                    old_balance: old.map_or(U256::ZERO, |info| info.balance),
                    new_balance: new.map_or(U256::ZERO, |info| info.balance),
                    // Storage can exist only on an account that had code or a nonce before.
                    storage_destroyed: account.status.was_destroyed()
                        && old.is_some_and(|info| {
                            info.nonce != 0 || info.code_hash != KECCAK256_EMPTY
                        }),
                },
                account
                    .storage
                    .iter()
                    .filter(|(_, slot)| slot.is_changed())
                    .map(|(key, slot)| (*key, slot.previous_or_original_value, slot.present_value)),
            );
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
        changed_slots: impl Iterator<Item = (U256, U256, U256)>,
    ) {
        if change.new_nonce != change.old_nonce {
            self.wake_bucket(
                effects,
                ValidityPredicateKey::Nonce(address),
                U256::from(change.old_nonce),
                U256::from(change.new_nonce),
            );
        }
        if change.new_balance != change.old_balance {
            self.wake_bucket(
                effects,
                ValidityPredicateKey::Balance(address),
                change.old_balance,
                change.new_balance,
            );
        }
        if change.storage_destroyed {
            for bucket in
                self.storage_slots.get(&address).into_iter().flatten().filter_map(|slot| {
                    self.blockers.get(&ValidityPredicateKey::Storage(address, *slot))
                })
            {
                bucket.extend_all(&mut effects.affected_transactions);
                effects.woken_buckets += 1;
            }
        } else if self.storage_slots.contains_key(&address) {
            // An account with no storage blocker has no bucket a slot could wake, so its
            // changed slots are not visited.
            for (slot, old, new) in changed_slots {
                self.wake_bucket(effects, ValidityPredicateKey::Storage(address, slot), old, new);
            }
        }
    }

    fn wake_bucket(
        &self,
        effects: &mut StateChangeEffects,
        key: ValidityPredicateKey,
        old: U256,
        new: U256,
    ) {
        let Some(bucket) = self.blockers.get(&key) else { return };
        bucket.extend_affected(old, new, &mut effects.affected_transactions);
        effects.woken_buckets += 1;
    }
}

/// One account's net change across consecutive [`StateUpdate`]s: the account and slot values
/// before the first update and after the last.
#[derive(Debug)]
struct NetAccountChange<'a> {
    original: Option<&'a AccountInfo>,
    current: Option<&'a AccountInfo>,
    storage_destroyed: bool,
    storage: U256Map<(U256, U256)>,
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

    fn extend_all(&self, target: &mut Vec<TxHash>) {
        match self {
            Self::Flat(hashes) => target.extend(hashes.iter().copied()),
            Self::Ordered(bucket) => bucket.extend_all(target),
        }
    }

    fn extend_affected(&self, old: U256, new: U256, target: &mut Vec<TxHash>) {
        match self {
            Self::Flat(hashes) => target.extend(hashes.iter().copied()),
            Self::Ordered(bucket) => bucket.extend_affected(old, new, target),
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

    fn extend_all(&self, target: &mut Vec<TxHash>) {
        target.extend(
            self.thresholds
                .values()
                .flat_map(BTreeMap::values)
                .chain(self.equal.values().flat_map(U256Map::values))
                .chain(self.not_equal.values())
                .chain([&self.never, &self.overflow])
                .flat_map(|hashes| hashes.iter().copied()),
        );
    }

    fn extend_affected(&self, old: U256, new: U256, target: &mut Vec<TxHash>) {
        target.extend(self.overflow.iter().copied());
        for (mask, thresholds) in &self.thresholds {
            let old = old & *mask;
            let new = new & *mask;
            if old != new {
                let (lower, upper) = if old < new { (old, new) } else { (new, old) };
                for hashes in
                    thresholds.range((Excluded(lower), Included(upper))).map(|(_, hashes)| hashes)
                {
                    target.extend(hashes.iter().copied());
                }
            }
        }
        for (mask, equal) in &self.equal {
            if let Some(hashes) = equal.get(&(new & *mask)) {
                target.extend(hashes.iter().copied());
            }
        }
        for (mask, hashes) in &self.not_equal {
            if (old & *mask) != (new & *mask) {
                target.extend(hashes.iter().copied());
            }
        }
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

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils {
    //! Hand-rolled evaluation database for a single ordered log spanning account and
    //! storage reads, including reads that fail. Separate method mocks cannot express
    //! this cross-method log. Also builds transaction account changes, whose evm2 overlay
    //! types are produced only by execution.

    use alloy_primitives::{Address, B256, U256};
    use evm2::{
        bytecode::Bytecode,
        evm::{
            AccountChanges, AccountInfo, Database, InMemoryDB, StorageOverlay, StorageSlot, Tracked,
        },
        interpreter::Word,
    };

    /// A scripted account or storage read failure.
    #[derive(Debug, PartialEq, Eq, thiserror::Error)]
    #[error("scripted state read failure")]
    pub struct ReadError;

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

        fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
            self.reads.push((*address, None));
            if self.fail_on == Some(self.reads.len()) {
                return Err(ReadError);
            }
            Ok(self.inner.get_account(address).unwrap())
        }

        fn get_storage(&mut self, address: &Address, slot: &Word) -> Result<Word, Self::Error> {
            self.reads.push((*address, Some(*slot)));
            if self.fail_on == Some(self.reads.len()) {
                return Err(ReadError);
            }
            Ok(self.inner.get_storage(address, slot).unwrap())
        }

        fn get_code_by_hash(&mut self, _: &B256) -> Result<Bytecode, Self::Error> {
            panic!("validity predicates must not load bytecode");
        }

        fn get_block_hash(&mut self, _: &Word) -> Result<B256, Self::Error> {
            panic!("validity predicates must not load block hashes");
        }
    }

    /// One account's changes in a transaction, owned so tests can lend them as
    /// [`AccountChanges`].
    #[derive(Debug, Clone, Default)]
    pub struct ChangedAccount {
        /// Account at the start of the transaction.
        pub original: AccountInfo,
        /// Account after the transaction.
        pub current: AccountInfo,
        /// Whether the transaction created the account.
        pub created: bool,
        /// Whether the transaction touched the account.
        pub touched: bool,
        /// Whether the transaction selfdestructed the account.
        pub selfdestructed: bool,
        /// Storage slots the transaction loaded or wrote.
        pub storage: StorageOverlay,
    }

    impl ChangedAccount {
        /// An account whose balance changed from `old` to `new`.
        pub fn balance(old: u64, new: u64) -> Self {
            Self {
                original: AccountInfo::default().with_balance(U256::from(old)),
                current: AccountInfo::default().with_balance(U256::from(new)),
                ..Default::default()
            }
        }

        /// An account whose nonce changed from `old` to `new`.
        pub fn nonce(old: u64, new: u64) -> Self {
            Self {
                original: AccountInfo::default().with_nonce(old),
                current: AccountInfo::default().with_nonce(new),
                ..Default::default()
            }
        }

        /// Adds `slot`, holding `original` at the start of the transaction and `present` after.
        pub fn with_slot(mut self, slot: U256, original: U256, present: U256) -> Self {
            self.storage.slots.insert(
                slot,
                StorageSlot {
                    value: Tracked::from_parts(original, present),
                    is_warm: false,
                    _non_exhaustive: (),
                },
            );
            self
        }

        /// Marks the account created.
        pub const fn created(mut self) -> Self {
            self.created = true;
            self
        }

        /// Marks the account touched.
        pub const fn touched(mut self) -> Self {
            self.touched = true;
            self
        }

        /// Marks the account selfdestructed.
        pub const fn selfdestructed(mut self) -> Self {
            self.selfdestructed = true;
            self
        }

        /// Lends these changes as the account at `address`.
        pub fn changes(&self, address: Address) -> AccountChanges<'_> {
            AccountChanges {
                address,
                original: Some(&self.original),
                current: (!self.selfdestructed).then_some(&self.current),
                created: self.created,
                selfdestructed: self.selfdestructed,
                touched: self.touched,
                code: None,
                storage: &self.storage,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, B256, U256, map::B256Set};
    use evm2::evm::{AccountInfo, InMemoryDB};
    use reth_execution_types::{AccountUpdate, StateUpdate};
    use reth_trie_common::bundle_state::{AccountStatus, BundleAccount, BundleState, StorageSlot};
    use rstest::rstest;

    use super::{
        MAX_ORDERED_BUCKET_MASKS, ParkedPredicateIndex, StateChangeEffects,
        ValidityPredicateEvaluation, ValidityPredicateKey,
        test_utils::{ChangedAccount, ReadError, RecordingDatabase},
    };
    use crate::{PredicateContext, ValidityConditions, ValidityOperator, ValidityPredicate};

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
                0 => db
                    .inner
                    .insert_account_info(&first, AccountInfo::default().with_balance(U256::ONE)),
                1 => db.inner.insert_account_info(
                    &second,
                    AccountInfo::default().with_balance(U256::from(2)),
                ),
                2 => db
                    .inner
                    .insert_account_info(&nonce_address, AccountInfo::default().with_nonce(3)),
                _ => db.inner.insert_account_storage(
                    &storage_address,
                    &U256::from(7),
                    &U256::from(0x104),
                ),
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
            db.insert_account_info(&address, AccountInfo::default().with_nonce(initial_nonce));
            assert_eq!(
                ValidityPredicateEvaluation::evaluate(&predicates, &mut db, &context).unwrap(),
                ValidityPredicateEvaluation::Matched,
            );
            db.insert_account_info(&address, AccountInfo::default().with_nonce(4));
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
            let account = ChangedAccount::nonce(0, 1).selfdestructed();
            assert_eq!(
                index.affected_by_state([account.changes(address)]),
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
                index.affected_by_state([ChangedAccount::balance(9, 10).changes(address)]),
                StateChangeEffects::default(),
            );
            assert_eq!(
                index.affected_by_state([ChangedAccount::nonce(9, 10).changes(address)]),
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
            assert_eq!(
                index
                    .affected_by_state([ChangedAccount::nonce(old, new).changes(address)])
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
        let account = ChangedAccount::nonce(9, 10);
        assert!(
            index.affected_by_state([account.changes(address)]).affected_transactions.is_empty()
        );
        let account = account.selfdestructed();
        assert_eq!(
            index.affected_by_state([account.changes(address)]).affected_transactions,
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
                .affected_by_state([ChangedAccount::default()
                    .with_slot(U256::from(7), U256::from(1), U256::from(2))
                    .changes(address)])
                .affected_transactions
                .is_empty()
        );
        assert_eq!(
            index
                .affected_by_state([ChangedAccount::default()
                    .with_slot(U256::from(7), U256::from(2), U256::from(3))
                    .changes(address)])
                .affected_transactions
                .len(),
            usize::from(members)
        );
    }

    #[rstest]
    fn wakes_follow_committed_account_state(#[values(1, 32)] threshold: usize) {
        let address = Address::with_last_byte(1);
        let hash = B256::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(threshold);
        index.park(hash, (), balance(address, ValidityOperator::Equal, 0));
        let account = ChangedAccount { selfdestructed: true, ..ChangedAccount::balance(1, 1) };
        assert_eq!(
            index.affected_by_state([account.changes(address)]).affected_transactions,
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
        let account = ChangedAccount { selfdestructed: true, ..ChangedAccount::balance(0, 5) };
        assert_eq!(
            index.affected_by_state([account.changes(address)]),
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
        let effects = index.affected_by_state([ChangedAccount::balance(1, 2).changes(address)]);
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
                .affected_by_state([ChangedAccount::balance(1, 9).changes(address)])
                .affected_transactions
                .is_empty()
        );
        assert_eq!(
            index
                .affected_by_state([ChangedAccount::balance(9, 12).changes(address)])
                .affected_transactions,
            vec![first]
        );
        assert_eq!(
            index
                .affected_by_state([ChangedAccount::balance(12, 25).changes(address)])
                .affected_transactions,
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
                index
                    .affected_by_state([ChangedAccount::balance(old, new).changes(address)])
                    .affected_transactions,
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
            index
                .affected_by_state([ChangedAccount::default()
                    .with_slot(U256::from(7), U256::from(0x109), U256::from(0x20a))
                    .changes(address)])
                .affected_transactions,
            vec![equal]
        );

        let mut index = ParkedPredicateIndex::new(1);
        index.park(not_equal, (), storage(address, mask, ValidityOperator::NotEqual, 10));
        assert_eq!(
            index
                .affected_by_state([ChangedAccount::default()
                    .with_slot(U256::from(7), U256::from(0x10a), U256::from(0x20b))
                    .changes(address)])
                .affected_transactions,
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
                .affected_by_state([ChangedAccount::balance(9, 11).changes(address)])
                .affected_transactions
                .is_empty()
        );
        assert_eq!(index.remove(hash), Some(7));
        assert_eq!(
            index.affected_by_state([ChangedAccount::balance(19, 21).changes(address)]),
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
                .affected_by_state([ChangedAccount::balance(0, 1).changes(address)])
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
                index
                    .affected_by_state([ChangedAccount::default()
                        .with_slot(U256::from(7), U256::ZERO, U256::from(new))
                        .changes(address)])
                    .affected_transactions,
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
    #[case::destroyed_storage(Some((true, true, nonce_only())))]
    #[case::destroyed_status(Some((false, false, code_only())))]
    fn destroyed_accounts_wake_only_their_own_storage_blockers(
        #[values(1, 32)] threshold: usize,
        #[case] update: Option<(bool, bool, AccountInfo)>,
    ) {
        let destroyed = Address::with_last_byte(1);
        let other = Address::with_last_byte(2);
        let hashes = |bytes: &[u8]| bytes.iter().copied().map(B256::with_last_byte).collect();
        let destroy = |index: &ParkedPredicateIndex<()>| -> B256Set {
            let effects = match &update {
                None => {
                    let account = ChangedAccount::default().selfdestructed();
                    index.affected_by_state([account.changes(destroyed)])
                }
                Some((wiped, keep_current, original)) => {
                    index.affected_by_updates(&[StateUpdate {
                        accounts: vec![AccountUpdate {
                            address: destroyed,
                            original: Some(original.clone()),
                            current: keep_current.then(AccountInfo::default),
                            created: false,
                            wiped: *wiped,
                            storage: Vec::new(),
                        }],
                    }])
                }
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
    #[case::funded_account(Some(Some(AccountInfo::default().with_balance(U256::from(1)))))]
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
                let account = ChangedAccount::default().created().selfdestructed().with_slot(
                    U256::ZERO,
                    U256::ZERO,
                    U256::from(11),
                );
                index.affected_by_state([account.changes(address)])
            },
            |previous_info| {
                index.affected_by_updates(&[StateUpdate {
                    accounts: vec![AccountUpdate {
                        address,
                        original: previous_info,
                        current: None,
                        created: true,
                        wiped: true,
                        storage: Vec::new(),
                    }],
                }])
            },
        );
        assert_eq!(effects, StateChangeEffects::default());
    }

    #[rstest]
    #[case::new_account(None)]
    #[case::funded_account(Some(AccountInfo::default().with_balance(U256::from(1))))]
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
        let effects = index.affected_by_updates(&[StateUpdate {
            accounts: vec![AccountUpdate {
                address,
                original: previous_info,
                current: Some(AccountInfo { nonce: 1, ..Default::default() }),
                created: false,
                wiped: true,
                storage: vec![(U256::ZERO, StorageSlot::new_changed(U256::ZERO, U256::from(11)))],
            }],
        }]);
        assert_eq!(effects.affected_transactions, vec![B256::with_last_byte(0)]);
    }

    fn nonce(address: Address, op: ValidityOperator, value: u64) -> ValidityPredicate {
        ValidityPredicate::Nonce { address, op, value: U256::from(value) }
    }

    /// A block's net writes: `info` replacing `original_info`, and slot 7 moving from
    /// `slot.0` to `slot.1`.
    fn block_wrote(
        address: Address,
        original_info: Option<AccountInfo>,
        info: Option<AccountInfo>,
        slot: (u64, u64),
        status: AccountStatus,
    ) -> BundleState {
        let mut bundle = BundleState::default();
        bundle.state.insert(
            address,
            BundleAccount {
                info,
                original_info,
                storage: [(
                    U256::from(7),
                    StorageSlot::new_changed(U256::from(slot.0), U256::from(slot.1)),
                )]
                .into_iter()
                .collect(),
                status,
            },
        );
        bundle
    }

    #[rstest]
    fn block_writes_wake_the_blockers_whose_key_changed(#[values(1, 32)] threshold: usize) {
        let written = Address::with_last_byte(1);
        let untouched = Address::with_last_byte(2);
        let mut index = ParkedPredicateIndex::new(threshold);
        let equals_one = |address| storage(address, U256::MAX, ValidityOperator::Equal, 1);
        index.park(B256::with_last_byte(0), (), equals_one(written));
        index.park(B256::with_last_byte(1), (), balance(written, ValidityOperator::Equal, 5));
        index.park(B256::with_last_byte(2), (), nonce(written, ValidityOperator::Equal, 3));
        index.park(B256::with_last_byte(3), (), equals_one(untouched));
        index.park(B256::with_last_byte(4), (), balance(untouched, ValidityOperator::Equal, 5));
        let before = AccountInfo { nonce: 2, ..Default::default() };
        let after = AccountInfo { nonce: 3, balance: U256::from(5), ..Default::default() };

        let effects = index.affected_by_bundle(&block_wrote(
            written,
            Some(before),
            Some(after),
            (0, 1),
            AccountStatus::Changed,
        ));

        let woken: B256Set = effects.affected_transactions.into_iter().collect();
        assert_eq!(woken, [0, 1, 2].into_iter().map(B256::with_last_byte).collect::<B256Set>());
    }

    /// How a state change reaches the index.
    #[derive(Debug, Clone, Copy)]
    enum Scan {
        Commit,
        PreSelection,
        Block,
    }

    /// The transactions woken when `address`'s slot 7 moves from zero to one.
    fn woken_by_slot_write(
        index: &ParkedPredicateIndex<()>,
        scan: Scan,
        address: Address,
    ) -> Vec<B256> {
        let effects = match scan {
            Scan::Commit => {
                let account =
                    ChangedAccount::default().with_slot(U256::from(7), U256::ZERO, U256::from(1));
                index.affected_by_state([account.changes(address)])
            }
            Scan::PreSelection => index.affected_by_updates(&[StateUpdate {
                accounts: vec![AccountUpdate {
                    address,
                    original: Some(AccountInfo::default()),
                    current: Some(AccountInfo::default()),
                    created: false,
                    wiped: false,
                    storage: vec![(
                        U256::from(7),
                        StorageSlot::new_changed(U256::ZERO, U256::from(1)),
                    )],
                }],
            }]),
            Scan::Block => index.affected_by_bundle(&block_wrote(
                address,
                Some(AccountInfo::default()),
                Some(AccountInfo::default()),
                (0, 1),
                AccountStatus::Changed,
            )),
        };
        effects.affected_transactions
    }

    /// A storage write wakes the blockers on the slot it changed and nothing on an account that
    /// has no storage blocker, and it follows an account's storage blockers as they leave and
    /// join the index.
    #[rstest]
    #[case::commit(Scan::Commit)]
    #[case::pre_selection(Scan::PreSelection)]
    #[case::block(Scan::Block)]
    fn storage_writes_wake_only_accounts_with_a_storage_blocker(
        #[values(1, 32)] threshold: usize,
        #[case] scan: Scan,
    ) {
        let watched = Address::with_last_byte(1);
        let other = Address::with_last_byte(2);
        let equals_one = |address| storage(address, U256::MAX, ValidityOperator::Equal, 1);
        let mut index = ParkedPredicateIndex::new(threshold);
        index.park(B256::with_last_byte(0), (), equals_one(watched));
        index.park(B256::with_last_byte(1), (), balance(other, ValidityOperator::Equal, 5));
        let on_another_slot = ValidityPredicate::Storage {
            address: watched,
            slot: U256::from(8),
            mask: U256::MAX,
            op: ValidityOperator::Equal,
            value: U256::from(1),
        };
        index.park(B256::with_last_byte(2), (), on_another_slot);

        assert!(index.remove(B256::with_last_byte(2)).is_some());
        assert_eq!(woken_by_slot_write(&index, scan, watched), vec![B256::with_last_byte(0)]);
        assert!(woken_by_slot_write(&index, scan, other).is_empty());

        assert!(index.remove(B256::with_last_byte(0)).is_some());
        assert!(woken_by_slot_write(&index, scan, watched).is_empty());

        index.park(B256::with_last_byte(3), (), equals_one(other));
        assert_eq!(woken_by_slot_write(&index, scan, other), vec![B256::with_last_byte(3)]);
    }

    /// A key the block touched but left at its starting value satisfies nothing that failed on
    /// the parent state, so its blockers stay parked.
    #[rstest]
    fn block_writes_that_restore_a_value_wake_nothing(#[values(1, 32)] threshold: usize) {
        let address = Address::with_last_byte(1);
        let mut index = ParkedPredicateIndex::new(threshold);
        index.park(
            B256::with_last_byte(0),
            (),
            storage(address, U256::MAX, ValidityOperator::Equal, 1),
        );
        index.park(B256::with_last_byte(1), (), balance(address, ValidityOperator::Equal, 5));
        index.park(B256::with_last_byte(2), (), nonce(address, ValidityOperator::Equal, 3));
        let unchanged = AccountInfo { nonce: 2, balance: U256::from(4), ..Default::default() };

        let effects = index.affected_by_bundle(&block_wrote(
            address,
            Some(unchanged.clone()),
            Some(unchanged),
            (0, 0),
            AccountStatus::Changed,
        ));

        assert!(effects.affected_transactions.is_empty());
    }

    /// A block that destroyed an account cleared storage its bundle does not list, so every
    /// storage blocker on that account is woken.
    #[rstest]
    #[case::destroyed(AccountStatus::Destroyed)]
    #[case::destroyed_changed(AccountStatus::DestroyedChanged)]
    #[case::destroyed_again(AccountStatus::DestroyedAgain)]
    fn a_block_that_destroyed_an_account_wakes_its_storage_blockers(
        #[values(1, 32)] threshold: usize,
        #[case] status: AccountStatus,
    ) {
        let destroyed = Address::with_last_byte(1);
        let other = Address::with_last_byte(2);
        let mut index = ParkedPredicateIndex::new(threshold);
        for (byte, (address, slot)) in (0..).zip([(destroyed, 7), (destroyed, 8), (other, 8)]) {
            let predicate = ValidityPredicate::Storage {
                address,
                slot: U256::from(slot),
                mask: U256::MAX,
                op: ValidityOperator::GreaterThan,
                value: U256::from(10),
            };
            index.park(B256::with_last_byte(byte), (), predicate);
        }

        let effects = index.affected_by_bundle(&block_wrote(
            destroyed,
            Some(nonce_only()),
            None,
            (0, 0),
            status,
        ));

        let woken: B256Set = effects.affected_transactions.into_iter().collect();
        assert_eq!(woken, [0, 1].into_iter().map(B256::with_last_byte).collect::<B256Set>());
    }

    #[test]
    fn affected_by_updates_clears_pre_wipe_slot_writes_on_new_account() {
        let address = Address::repeat_byte(0xAA);
        let mut index = ParkedPredicateIndex::new(16);
        index.park(
            B256::with_last_byte(1),
            (),
            ValidityPredicate::Storage {
                address,
                slot: U256::ZERO,
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::from(11),
            },
        );

        let effects = index.affected_by_updates(&[
            StateUpdate {
                accounts: vec![AccountUpdate {
                    address,
                    original: None,
                    current: Some(AccountInfo { nonce: 1, ..Default::default() }),
                    created: true,
                    wiped: false,
                    storage: vec![(
                        U256::ZERO,
                        StorageSlot::new_changed(U256::ZERO, U256::from(11)),
                    )],
                }],
            },
            StateUpdate {
                accounts: vec![AccountUpdate {
                    address,
                    original: Some(AccountInfo { nonce: 1, ..Default::default() }),
                    current: None,
                    created: false,
                    wiped: true,
                    storage: vec![],
                }],
            },
        ]);
        assert!(effects.affected_transactions.is_empty());
    }
}
