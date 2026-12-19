//! Classification of validity transactions against the dormancy tip: which ones are known to
//! satisfy their conditions there, which are not yet classified, and what changed since.

use core::ops::Bound::{Excluded, Included};
use std::collections::{BTreeMap, VecDeque};

use alloy_primitives::{
    Address, TxHash, U256,
    map::{AddressMap, AddressSet, B256Map, B256Set, HashMap, HashSet, IndexSet, U256Map},
};
use revm::{database::TransitionState, state::EvmState};

use crate::{
    AccountWrite, MAX_ORDERED_BUCKET_MASKS, ValidityConditions, ValidityOperator,
    ValidityPredicate, ValidityPredicateKey,
};

/// Tip moves remembered to check a classification computed on an earlier tip. A classifier
/// round runs for well under a block, so a few blocks of history suffice; an older result is
/// simply classified again.
pub const CLASSIFICATION_HISTORY: usize = 64;

/// The state locations a tip move changed.
#[derive(Debug, Default, Clone)]
pub struct WrittenKeys {
    keys: HashSet<ValidityPredicateKey>,
    destroyed: AddressSet,
}

impl WrittenKeys {
    /// The locations `writes` change.
    pub fn of(writes: &[AccountWrite]) -> Self {
        let mut written = Self::default();
        for write in writes {
            if write.old_nonce != write.new_nonce {
                written.keys.insert(ValidityPredicateKey::Nonce(write.address));
            }
            if write.old_balance != write.new_balance {
                written.keys.insert(ValidityPredicateKey::Balance(write.address));
            }
            if write.storage_destroyed {
                written.destroyed.insert(write.address);
            }
            for (slot, old, new) in &write.slots {
                if old != new {
                    written.keys.insert(ValidityPredicateKey::Storage(write.address, *slot));
                }
            }
        }
        written
    }

    /// Whether the move may have changed `key`.
    pub fn touches(&self, key: &ValidityPredicateKey) -> bool {
        match key {
            ValidityPredicateKey::Storage(address, _) => {
                self.destroyed.contains(address) || self.keys.contains(key)
            }
            ValidityPredicateKey::BlockNumber => false,
            _ => self.keys.contains(key),
        }
    }
}

/// One remembered tip move: the generation it started and what it changed. A move that lowered
/// the height may change any block-number bound.
#[derive(Debug)]
struct TipMove {
    generation: u64,
    written: WrittenKeys,
    lowered_height: bool,
}

/// The eligible transactions watching one location, grouped by comparison so a write finds only
/// those whose predicate held at the old value and may fail at the new one. A predicate that
/// always holds, such as `balance >= 0`, is never found.
#[derive(Debug, Default)]
struct WatcherBucket {
    /// `<` and `>=` comparisons, and `<=` and `>` normalized to them, by mask then threshold: a
    /// write changes them when it crosses the threshold.
    thresholds: U256Map<BTreeMap<U256, B256Set>>,
    /// `==` comparisons by mask then value: a write fails them when it leaves the value.
    equal: U256Map<U256Map<B256Set>>,
    /// `!=` comparisons by mask then value: a write fails them when it reaches the value.
    not_equal: U256Map<U256Map<B256Set>>,
    /// Comparisons beyond [`MAX_ORDERED_BUCKET_MASKS`] masks, which every write may fail.
    overflow: B256Set,
}

/// A watched comparison as the bucket files it.
enum Watched {
    Threshold(U256, U256),
    Equal(U256, U256),
    NotEqual(U256, U256),
    /// Holds at every value, so no write can fail it.
    Always,
}

impl Watched {
    fn of(predicate: &ValidityPredicate) -> Option<Self> {
        let (mask, op, value) = match predicate {
            ValidityPredicate::Balance { op, value, .. }
            | ValidityPredicate::Nonce { op, value, .. } => (U256::MAX, *op, *value),
            ValidityPredicate::Storage { mask, op, value, .. } => (*mask, *op, *value),
            ValidityPredicate::BlockNumber { .. } | ValidityPredicate::FlashblockIndex { .. } => {
                return None;
            }
        };
        Some(match op {
            ValidityOperator::LessThan | ValidityOperator::GreaterThanOrEqual => {
                Self::Threshold(mask, value)
            }
            // `<= MAX` always holds, and `> MAX` never does, so no eligible one is affected.
            ValidityOperator::LessThanOrEqual | ValidityOperator::GreaterThan => value
                .checked_add(U256::ONE)
                .map_or(Self::Always, |value| Self::Threshold(mask, value)),
            ValidityOperator::Equal => Self::Equal(mask, value),
            ValidityOperator::NotEqual => Self::NotEqual(mask, value),
        })
    }
}

impl WatcherBucket {
    fn insert(&mut self, hash: TxHash, predicate: &ValidityPredicate) {
        let group =
            match Watched::of(predicate) {
                Some(Watched::Threshold(mask, value)) => Self::group(&mut self.thresholds, mask)
                    .map(|group| group.entry(value).or_default()),
                Some(Watched::Equal(mask, value)) => {
                    Self::group(&mut self.equal, mask).map(|group| group.entry(value).or_default())
                }
                Some(Watched::NotEqual(mask, value)) => Self::group(&mut self.not_equal, mask)
                    .map(|group| group.entry(value).or_default()),
                Some(Watched::Always) | None => return,
            };
        group.unwrap_or(&mut self.overflow).insert(hash);
    }

    fn remove(&mut self, hash: TxHash, predicate: &ValidityPredicate) {
        let removed = match Watched::of(predicate) {
            Some(Watched::Threshold(mask, value)) => {
                Self::remove_from(&mut self.thresholds, mask, value, hash)
            }
            Some(Watched::Equal(mask, value)) => {
                Self::remove_from(&mut self.equal, mask, value, hash)
            }
            Some(Watched::NotEqual(mask, value)) => {
                Self::remove_from(&mut self.not_equal, mask, value, hash)
            }
            Some(Watched::Always) | None => return,
        };
        if !removed {
            self.overflow.remove(&hash);
        }
    }

    fn is_empty(&self) -> bool {
        self.thresholds.is_empty()
            && self.equal.is_empty()
            && self.not_equal.is_empty()
            && self.overflow.is_empty()
    }

    /// The group for `mask`, or `None` once the map holds [`MAX_ORDERED_BUCKET_MASKS`] others.
    fn group<M: Default>(groups: &mut U256Map<M>, mask: U256) -> Option<&mut M> {
        if groups.len() >= MAX_ORDERED_BUCKET_MASKS && !groups.contains_key(&mask) {
            return None;
        }
        Some(groups.entry(mask).or_default())
    }

    fn remove_from<M>(groups: &mut U256Map<M>, mask: U256, value: U256, hash: TxHash) -> bool
    where
        M: ValueSets,
    {
        let Some(group) = groups.get_mut(&mask) else { return false };
        let removed = group.remove_value(value, hash);
        if group.is_empty() {
            groups.remove(&mask);
        }
        removed
    }

    /// The watchers a write from `old` to `new` may fail.
    fn affected(&self, old: U256, new: U256, target: &mut Vec<TxHash>) {
        if old == new {
            return;
        }
        target.extend(self.overflow.iter().copied());
        for (mask, thresholds) in &self.thresholds {
            let (old, new) = (old & *mask, new & *mask);
            if old != new {
                let (low, high) = if old < new { (old, new) } else { (new, old) };
                for hashes in thresholds.range((Excluded(low), Included(high))).map(|(_, set)| set)
                {
                    target.extend(hashes.iter().copied());
                }
            }
        }
        for (mask, equal) in &self.equal {
            let (old, new) = (old & *mask, new & *mask);
            if old != new
                && let Some(hashes) = equal.get(&old)
            {
                target.extend(hashes.iter().copied());
            }
        }
        for (mask, not_equal) in &self.not_equal {
            let (old, new) = (old & *mask, new & *mask);
            if old != new
                && let Some(hashes) = not_equal.get(&new)
            {
                target.extend(hashes.iter().copied());
            }
        }
    }

    /// Every watcher, for a destroyed account's storage.
    fn all(&self, target: &mut Vec<TxHash>) {
        target.extend(self.overflow.iter().copied());
        let sets = self
            .thresholds
            .values()
            .flat_map(BTreeMap::values)
            .chain(self.equal.values().flat_map(U256Map::values))
            .chain(self.not_equal.values().flat_map(U256Map::values));
        for hashes in sets {
            target.extend(hashes.iter().copied());
        }
    }
}

/// Value-keyed sets of hashes, as a watcher group holds them.
trait ValueSets {
    fn remove_value(&mut self, value: U256, hash: TxHash) -> bool;
    fn is_empty(&self) -> bool;
}

impl ValueSets for BTreeMap<U256, B256Set> {
    fn remove_value(&mut self, value: U256, hash: TxHash) -> bool {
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

impl ValueSets for U256Map<B256Set> {
    fn remove_value(&mut self, value: U256, hash: TxHash) -> bool {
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

/// What the validity pool knows about each classifiable transaction (a nonce-free transaction or
/// the root of a lane anchored at canonical state) on the dormancy tip, besides dormancy.
///
/// A transaction is either eligible, unknown, or neither (dormant, expired or unreadable).
/// Eligible ones satisfy every condition on the tip at the height after it; they are indexed by
/// every state location their conditions read and by the next height at which a block-number
/// bound changes, so each tip move demotes exactly those it may affect. Unknown ones wait for the
/// classifier.
///
/// Each tip move starts a new generation. A classification computed on generation `g` is valid
/// on the current tip unless a move since `g` touched a location it read, which
/// [`Self::is_stale`] checks from the remembered moves.
#[derive(Debug, Default)]
pub struct Classification {
    /// Eligible transactions with the height at which a block-number bound next changes.
    eligible: B256Map<Option<u64>>,
    /// Eligible transactions by every state location their conditions read, grouped by how
    /// a write can fail them. Entries of demoted transactions linger until settled; they are
    /// ignored, since only eligible transactions count.
    watchers: HashMap<ValidityPredicateKey, WatcherBucket>,
    /// Watched storage slots per account, for a destroyed account's storage.
    storage_slots: AddressMap<HashSet<U256>>,
    /// Eligible transactions by the height at which a block-number bound changes.
    flips: BTreeMap<u64, B256Set>,
    /// Transactions waiting for the classifier.
    unknown: IndexSet<TxHash>,
    /// Demoted transactions whose watcher entries and readiness still need settling, with the
    /// height their block-number bound would have changed at.
    unsettled: Vec<(TxHash, Option<u64>)>,
    /// Recent tip moves, oldest first.
    moves: VecDeque<TipMove>,
    /// Tip moves so far; zero means none, which no classification uses.
    generation: u64,
}

impl Classification {
    /// The current generation, which starts at one.
    pub const fn generation(&self) -> u64 {
        self.generation.saturating_add(1)
    }

    /// The number of eligible transactions.
    pub fn eligible_len(&self) -> usize {
        self.eligible.len()
    }

    /// The number of transactions waiting for the classifier.
    pub fn unknown_len(&self) -> usize {
        self.unknown.len()
    }

    /// Whether `hash` is eligible.
    pub fn is_eligible(&self, hash: &TxHash) -> bool {
        self.eligible.contains_key(hash)
    }

    /// Queues `hash` for the classifier unless it is already eligible.
    pub fn enqueue(&mut self, hash: TxHash) {
        if !self.eligible.contains_key(&hash) {
            self.unknown.insert(hash);
        }
    }

    /// Up to `max` transactions waiting for the classifier. They stay queued until
    /// [`Self::mark_eligible`] or [`Self::forget`] settles them.
    pub fn batch(&self, max: usize) -> Vec<TxHash> {
        self.unknown.iter().take(max).copied().collect()
    }

    /// Stops tracking `hash`, whose `conditions` are those it was classified with. Returns
    /// whether it was eligible.
    pub fn forget(&mut self, hash: TxHash, conditions: &ValidityConditions) -> bool {
        self.unknown.swap_remove(&hash);
        let flip = self.eligible.remove(&hash);
        self.remove_watchers(hash, conditions, flip.flatten());
        flip.is_some()
    }

    /// Removes `hash`'s watcher entries and its block-number flip at `flip`.
    fn remove_watchers(
        &mut self,
        hash: TxHash,
        conditions: &ValidityConditions,
        flip: Option<u64>,
    ) {
        for predicate in conditions.state_predicates() {
            let key = ValidityPredicateKey::for_predicate(predicate);
            let Some(bucket) = self.watchers.get_mut(&key) else { continue };
            bucket.remove(hash, predicate);
            if bucket.is_empty() {
                self.watchers.remove(&key);
                if let ValidityPredicateKey::Storage(address, slot) = key
                    && let Some(slots) = self.storage_slots.get_mut(&address)
                {
                    slots.remove(&slot);
                    if slots.is_empty() {
                        self.storage_slots.remove(&address);
                    }
                }
            }
        }
        if let Some(height) = flip
            && let Some(hashes) = self.flips.get_mut(&height)
        {
            hashes.remove(&hash);
            if hashes.is_empty() {
                self.flips.remove(&height);
            }
        }
    }

    /// Demotes eligible `hash` at once, leaving its watcher entries for [`Self::settle`]: the
    /// cheap part of a demotion, which a tip move does for every transaction it affects.
    /// Returns whether it was eligible.
    pub fn demote(&mut self, hash: TxHash) -> bool {
        let Some(flip) = self.eligible.remove(&hash) else { return false };
        self.unsettled.push((hash, flip));
        true
    }

    /// Takes up to `max` demoted transactions to settle, with their flip heights.
    pub fn unsettled(&mut self, max: usize) -> Vec<(TxHash, Option<u64>)> {
        let count = max.min(self.unsettled.len());
        self.unsettled.drain(..count).collect()
    }

    /// The number of demoted transactions not yet settled.
    pub const fn unsettled_len(&self) -> usize {
        self.unsettled.len()
    }

    /// Settles demoted `hash`, whose `conditions` it was eligible with: removes its watcher
    /// entries and queues it for the classifier, unless it was classified eligible again since.
    /// Returns whether it was queued.
    pub fn settle(
        &mut self,
        hash: TxHash,
        conditions: &ValidityConditions,
        flip: Option<u64>,
    ) -> bool {
        if self.eligible.contains_key(&hash) {
            return false;
        }
        self.remove_watchers(hash, conditions, flip);
        self.unknown.insert(hash);
        true
    }

    /// Records `hash`, whose `conditions` hold on the tip at height `height`, as eligible.
    pub fn mark_eligible(&mut self, hash: TxHash, conditions: &ValidityConditions, height: u64) {
        self.unknown.swap_remove(&hash);
        let flip = Self::next_flip(conditions, height);
        if self.eligible.insert(hash, flip).is_some() {
            return;
        }
        for predicate in conditions.state_predicates() {
            let key = ValidityPredicateKey::for_predicate(predicate);
            if let ValidityPredicateKey::Storage(address, slot) = key {
                self.storage_slots.entry(address).or_default().insert(slot);
            }
            self.watchers.entry(key).or_default().insert(hash, predicate);
        }
        if let Some(flip) = flip {
            self.flips.entry(flip).or_default().insert(hash);
        }
    }

    /// Starts a new generation for a tip move that changed `writes` and moved the next build's
    /// height from `old_height` to `new_height`. Returns the eligible transactions it may affect,
    /// which the caller demotes with [`Self::forget`] and [`Self::enqueue`].
    pub fn on_tip_move(
        &mut self,
        writes: &[AccountWrite],
        old_height: u64,
        new_height: u64,
    ) -> Vec<TxHash> {
        let written = WrittenKeys::of(writes);
        let lowered_height = new_height < old_height;
        let mut affected = B256Set::default();
        if lowered_height {
            affected.extend(self.eligible.keys().copied());
        } else {
            let due = self.flips.split_off(&new_height.saturating_add(1));
            for hashes in std::mem::replace(&mut self.flips, due).into_values() {
                affected.extend(hashes);
            }
            let mut found = Vec::new();
            for write in writes {
                self.affected_by_account(
                    &mut found,
                    write.address,
                    (U256::from(write.old_nonce), U256::from(write.new_nonce)),
                    (write.old_balance, write.new_balance),
                    write.storage_destroyed,
                    write.slots.iter().copied(),
                );
            }
            affected.extend(found);
        }
        self.generation += 1;
        self.moves.push_back(TipMove { generation: self.generation(), written, lowered_height });
        while self.moves.len() > CLASSIFICATION_HISTORY {
            self.moves.pop_front();
        }
        affected.into_iter().collect()
    }

    /// Starts a new generation after the tip was discarded: nothing computed before it can be
    /// checked against the new tip. Returns every eligible transaction, which the caller
    /// demotes.
    pub fn discard(&mut self) -> Vec<TxHash> {
        self.generation += 1;
        self.moves.clear();
        self.eligible.keys().copied().collect()
    }

    /// Whether a classification computed on generation `generation` may no longer hold on the
    /// current tip for a transaction reading `keys`: a later move touched one of them, lowered
    /// the height for one reading the block number, or is no longer remembered.
    pub fn is_stale(
        &self,
        generation: u64,
        keys: impl Iterator<Item = ValidityPredicateKey> + Clone,
    ) -> bool {
        if generation == self.generation() {
            return false;
        }
        // The oldest remembered move must be the one right after `generation`.
        if self.moves.front().is_none_or(|first| first.generation > generation + 1) {
            return true;
        }
        self.moves.iter().filter(|movement| movement.generation > generation).any(|movement| {
            keys.clone().any(|key| {
                movement.written.touches(&key)
                    || (movement.lowered_height && key == ValidityPredicateKey::BlockNumber)
            })
        })
    }

    /// Every location `conditions` read: each state predicate's, and the block number when they
    /// bound it.
    pub fn keys(
        conditions: &ValidityConditions,
    ) -> impl Iterator<Item = ValidityPredicateKey> + Clone + '_ {
        conditions
            .state_predicates()
            .map(ValidityPredicateKey::for_predicate)
            .chain(conditions.block().has_bounds().then_some(ValidityPredicateKey::BlockNumber))
    }

    /// The eligible watchers a change of one account may fail: its nonce and balance moving
    /// between the given values, its storage destroyed, or its slots moving as `slots` lists.
    fn affected_by_account(
        &self,
        target: &mut Vec<TxHash>,
        address: Address,
        nonce: (U256, U256),
        balance: (U256, U256),
        storage_destroyed: bool,
        slots: impl Iterator<Item = (U256, U256, U256)>,
    ) {
        let mut visit = |key: ValidityPredicateKey, old: U256, new: U256| {
            if let Some(bucket) = self.watchers.get(&key) {
                bucket.affected(old, new, target);
            }
        };
        visit(ValidityPredicateKey::Nonce(address), nonce.0, nonce.1);
        visit(ValidityPredicateKey::Balance(address), balance.0, balance.1);
        if storage_destroyed {
            for slot in self.storage_slots.get(&address).into_iter().flatten() {
                if let Some(bucket) =
                    self.watchers.get(&ValidityPredicateKey::Storage(address, *slot))
                {
                    bucket.all(target);
                }
            }
        } else {
            for (slot, old, new) in slots {
                visit(ValidityPredicateKey::Storage(address, slot), old, new);
            }
        }
    }

    /// The eligible transactions a commit that wrote `state` may fail.
    pub fn affected_by_commit(&self, state: &EvmState) -> Vec<TxHash> {
        let mut affected = Vec::new();
        for (address, account) in state {
            let destroyed = account.is_selfdestructed();
            let (nonce, balance) = if destroyed {
                (0, U256::ZERO)
            } else {
                (account.info.nonce, account.info.balance)
            };
            self.affected_by_account(
                &mut affected,
                *address,
                (U256::from(account.original_info().nonce), U256::from(nonce)),
                (account.original_info().balance, balance),
                destroyed && !account.is_created(),
                account
                    .storage
                    .iter()
                    .filter(|(_, value)| !destroyed && value.is_changed())
                    .map(|(slot, value)| (*slot, value.original_value(), value.present_value())),
            );
        }
        affected
    }

    /// The eligible transactions the writes `transitions` hold may fail, relative to the state
    /// they started from.
    pub fn affected_by_transitions(&self, transitions: &TransitionState) -> Vec<TxHash> {
        let mut affected = Vec::new();
        for (address, transition) in &transitions.transitions {
            let fields = |info: Option<&revm::state::AccountInfo>| {
                info.map_or((U256::ZERO, U256::ZERO), |info| (U256::from(info.nonce), info.balance))
            };
            let (old_nonce, old_balance) = fields(transition.previous_info.as_ref());
            let (new_nonce, new_balance) = fields(transition.info.as_ref());
            self.affected_by_account(
                &mut affected,
                *address,
                (old_nonce, new_nonce),
                (old_balance, new_balance),
                transition.storage_was_destroyed || transition.status.was_destroyed(),
                transition
                    .storage
                    .iter()
                    .filter(|(_, slot)| slot.is_changed())
                    .map(|(key, slot)| (*key, slot.previous_or_original_value, slot.present_value)),
            );
        }
        affected
    }

    /// The first height after `height` at which `conditions`' block-number bounds change.
    fn next_flip(conditions: &ValidityConditions, height: u64) -> Option<u64> {
        let block = conditions.block();
        let past_max =
            block.max().and_then(|max| u64::try_from(max).ok()).and_then(|max| max.checked_add(1));
        let excluded = block
            .excluded()
            .iter()
            .filter_map(|value| u64::try_from(*value).ok())
            .filter(|value| *value > height)
            .min();
        match (past_max.filter(|flip| *flip > height), excluded) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, B256};

    use super::*;
    use crate::{ValidityOperator, ValidityPredicate};

    const A: Address = Address::repeat_byte(0xa);

    fn conditions(predicates: Vec<ValidityPredicate>) -> ValidityConditions {
        ValidityConditions::new(predicates)
    }

    fn balance_at_least(value: u64) -> ValidityPredicate {
        ValidityPredicate::Balance {
            address: A,
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::from(value),
        }
    }

    fn until(height: u64) -> ValidityPredicate {
        ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(height),
        }
    }

    fn balance_write(old: u64, new: u64) -> AccountWrite {
        AccountWrite {
            address: A,
            old_nonce: 0,
            new_nonce: 0,
            old_balance: U256::from(old),
            new_balance: U256::from(new),
            storage_destroyed: false,
            slots: Vec::new(),
        }
    }

    #[test]
    fn a_write_demotes_only_watchers_it_can_fail() {
        let mut classification = Classification::default();
        let at_least_one = conditions(vec![balance_at_least(1), until(100)]);
        let other = conditions(vec![until(100)]);
        let (first, second) = (B256::repeat_byte(1), B256::repeat_byte(2));
        classification.mark_eligible(first, &at_least_one, 10);
        classification.mark_eligible(second, &other, 10);

        assert!(
            classification.on_tip_move(&[balance_write(5, 6)], 10, 11).is_empty(),
            "still holds"
        );
        assert_eq!(classification.on_tip_move(&[balance_write(5, 0)], 11, 12), vec![first]);
        assert!(classification.on_tip_move(&[], 12, 13).is_empty());
    }

    #[test]
    fn equality_watchers_fail_when_the_value_leaves_or_reaches_theirs() {
        let mut classification = Classification::default();
        let equal = ValidityPredicate::Balance {
            address: A,
            op: ValidityOperator::Equal,
            value: U256::from(5),
        };
        let not_three = ValidityPredicate::Balance {
            address: A,
            op: ValidityOperator::NotEqual,
            value: U256::from(3),
        };
        let (is_five, not_three_hash) = (B256::repeat_byte(1), B256::repeat_byte(2));
        classification.mark_eligible(is_five, &conditions(vec![equal]), 10);
        classification.mark_eligible(not_three_hash, &conditions(vec![not_three]), 10);

        assert!(
            classification.on_tip_move(&[balance_write(4, 6)], 10, 11).is_empty(),
            "neither fails"
        );
        assert_eq!(classification.on_tip_move(&[balance_write(5, 6)], 11, 12), vec![is_five]);
        assert_eq!(
            classification.on_tip_move(&[balance_write(6, 3)], 12, 13),
            vec![not_three_hash]
        );
    }

    #[test]
    fn a_block_number_bound_demotes_at_the_height_it_changes() {
        let mut classification = Classification::default();
        let hash = B256::repeat_byte(1);
        classification.mark_eligible(hash, &conditions(vec![until(12)]), 10);
        assert!(classification.on_tip_move(&[], 10, 12).is_empty(), "still within the bound");
        assert_eq!(classification.on_tip_move(&[], 12, 13), vec![hash]);
    }

    #[test]
    fn a_lower_height_demotes_every_eligible_transaction() {
        let mut classification = Classification::default();
        let hash = B256::repeat_byte(1);
        classification.mark_eligible(hash, &conditions(vec![balance_at_least(1)]), 10);
        assert_eq!(classification.on_tip_move(&[], 10, 9), vec![hash]);
    }

    #[test]
    fn a_classification_is_stale_once_a_move_touches_what_it_read() {
        let mut classification = Classification::default();
        let watching = conditions(vec![balance_at_least(1), until(100)]);
        let other = conditions(vec![until(100)]);
        let start = classification.generation();
        assert!(!classification.is_stale(start, Classification::keys(&watching)));

        classification.on_tip_move(&[balance_write(5, 6)], 10, 11);
        assert!(classification.is_stale(start, Classification::keys(&watching)));
        assert!(!classification.is_stale(start, Classification::keys(&other)));

        classification.on_tip_move(&[], 11, 10);
        assert!(classification.is_stale(start, Classification::keys(&other)), "height lowered");
    }

    #[test]
    fn a_classification_older_than_the_history_is_stale() {
        let mut classification = Classification::default();
        let other = conditions(vec![balance_at_least(1)]);
        let start = classification.generation();
        for height in 0..=CLASSIFICATION_HISTORY as u64 {
            classification.on_tip_move(&[], height, height + 1);
        }
        assert!(classification.is_stale(start, Classification::keys(&other)));
    }

    /// Differential check of precise demotion against direct evaluation: random predicates that
    /// hold on a random value are classified eligible, the value moves at random, and every
    /// predicate that no longer holds must be among those demoted.
    #[test]
    fn a_random_write_demotes_every_predicate_it_fails() {
        let operators = [
            ValidityOperator::LessThan,
            ValidityOperator::LessThanOrEqual,
            ValidityOperator::Equal,
            ValidityOperator::NotEqual,
            ValidityOperator::GreaterThan,
            ValidityOperator::GreaterThanOrEqual,
        ];
        let mut state = 0x9e3779b97f4a7c15u64;
        let mut next = |bound: u64| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) % bound
        };
        for _ in 0..400 {
            let old = U256::from(next(8));
            let new = U256::from(next(8));
            let mut classification = Classification::default();
            let mut eligible = Vec::new();
            for id in 0..32u64 {
                let mask = [U256::MAX, U256::from(3), U256::from(6)][next(3) as usize];
                let predicate = ValidityPredicate::Storage {
                    address: A,
                    slot: U256::ZERO,
                    mask,
                    op: operators[next(6) as usize],
                    value: U256::from(next(9)),
                };
                let holds = |value: U256| match &predicate {
                    ValidityPredicate::Storage { mask, op, value: expected, .. } => {
                        op.matches(value & *mask, *expected)
                    }
                    _ => unreachable!(),
                };
                if holds(old) {
                    let hash = B256::from(U256::from(id));
                    classification.mark_eligible(hash, &conditions(vec![predicate.clone()]), 1);
                    eligible.push((hash, holds(new)));
                }
            }
            let write = AccountWrite {
                address: A,
                old_nonce: 0,
                new_nonce: 0,
                old_balance: U256::ZERO,
                new_balance: U256::ZERO,
                storage_destroyed: false,
                slots: vec![(U256::ZERO, old, new)],
            };
            let demoted: B256Set = classification.on_tip_move(&[write], 1, 2).into_iter().collect();
            for (hash, still_holds) in eligible {
                assert!(still_holds || demoted.contains(&hash), "{old} -> {new} missed {hash}");
            }
        }
    }
}
