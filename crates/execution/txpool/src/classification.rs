//! Classification of validity transactions against the dormancy tip: which ones are known to
//! satisfy their conditions there, which are not yet classified, and what changed since.

use std::collections::{BTreeMap, VecDeque};

use alloy_primitives::{
    TxHash, U256,
    map::{AddressMap, AddressSet, B256Map, B256Set, HashMap, HashSet, IndexSet},
};
use revm::{database::TransitionState, state::EvmState};

use crate::{AccountWrite, ValidityConditions, ValidityPredicate, ValidityPredicateKey};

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
    /// Eligible transactions by every state location their conditions read.
    watchers: HashMap<ValidityPredicateKey, B256Set>,
    /// Watched storage slots per account, for a destroyed account's storage.
    storage_slots: AddressMap<HashSet<U256>>,
    /// Eligible transactions by the height at which a block-number bound changes.
    flips: BTreeMap<u64, B256Set>,
    /// Transactions waiting for the classifier.
    unknown: IndexSet<TxHash>,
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
        let Some(flip) = self.eligible.remove(&hash) else {
            return false;
        };
        for key in Self::keys(conditions) {
            let Some(watchers) = self.watchers.get_mut(&key) else { continue };
            watchers.remove(&hash);
            if watchers.is_empty() {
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
        true
    }

    /// Records `hash`, whose `conditions` hold on the tip at height `height`, as eligible.
    pub fn mark_eligible(&mut self, hash: TxHash, conditions: &ValidityConditions, height: u64) {
        self.unknown.swap_remove(&hash);
        let flip = Self::next_flip(conditions, height);
        if self.eligible.insert(hash, flip).is_some() {
            return;
        }
        for key in Self::keys(conditions) {
            if let ValidityPredicateKey::Storage(address, slot) = key {
                self.storage_slots.entry(address).or_default().insert(slot);
            }
            self.watchers.entry(key).or_default().insert(hash);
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
            for key in &written.keys {
                if let Some(watchers) = self.watchers.get(key) {
                    affected.extend(watchers.iter().copied());
                }
            }
            for address in &written.destroyed {
                for slot in self.storage_slots.get(address).into_iter().flatten() {
                    if let Some(watchers) =
                        self.watchers.get(&ValidityPredicateKey::Storage(*address, *slot))
                    {
                        affected.extend(watchers.iter().copied());
                    }
                }
            }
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

    /// The eligible transactions watching a location `state`, a commit's writes, changed, for the
    /// locations not in `seen`, which it extends with them. A build calls it per commit so it
    /// visits each location's watchers once.
    pub fn watchers_of_commit(
        &self,
        state: &EvmState,
        seen: &mut HashSet<ValidityPredicateKey>,
    ) -> Vec<TxHash> {
        let mut watchers = Vec::new();
        let mut visit = |key: ValidityPredicateKey, watchers: &mut Vec<TxHash>| {
            if seen.insert(key)
                && let Some(hashes) = self.watchers.get(&key)
            {
                watchers.extend(hashes.iter().copied());
            }
        };
        for (address, account) in state {
            let destroyed = account.is_selfdestructed();
            let (nonce, balance) = if destroyed {
                (0, U256::ZERO)
            } else {
                (account.info.nonce, account.info.balance)
            };
            if nonce != account.original_info().nonce {
                visit(ValidityPredicateKey::Nonce(*address), &mut watchers);
            }
            if balance != account.original_info().balance {
                visit(ValidityPredicateKey::Balance(*address), &mut watchers);
            }
            if destroyed && !account.is_created() {
                for slot in self.storage_slots.get(address).into_iter().flatten() {
                    visit(ValidityPredicateKey::Storage(*address, *slot), &mut watchers);
                }
            } else {
                for (slot, _) in account.storage.iter().filter(|(_, value)| value.is_changed()) {
                    visit(ValidityPredicateKey::Storage(*address, *slot), &mut watchers);
                }
            }
        }
        watchers
    }

    /// Whether the writes `transitions` hold may have changed a location `conditions` read: an
    /// account a balance or nonce predicate reads, or a slot a storage predicate reads, which a
    /// destroyed account also counts as.
    pub fn written_in(conditions: &ValidityConditions, transitions: &TransitionState) -> bool {
        conditions.state_predicates().any(|predicate| match predicate {
            ValidityPredicate::Balance { address, .. }
            | ValidityPredicate::Nonce { address, .. } => {
                transitions.transitions.contains_key(address)
            }
            ValidityPredicate::Storage { address, slot, .. } => {
                transitions.transitions.get(address).is_some_and(|account| {
                    account.storage_was_destroyed
                        || account.status.was_destroyed()
                        || account.storage.contains_key(slot)
                })
            }
            ValidityPredicate::BlockNumber { .. } | ValidityPredicate::FlashblockIndex { .. } => {
                false
            }
        })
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
    fn a_write_to_a_watched_location_demotes_only_its_watchers() {
        let mut classification = Classification::default();
        let watching = conditions(vec![balance_at_least(1), until(100)]);
        let other = conditions(vec![until(100)]);
        let (first, second) = (B256::repeat_byte(1), B256::repeat_byte(2));
        classification.mark_eligible(first, &watching, 10);
        classification.mark_eligible(second, &other, 10);

        let mut affected = classification.on_tip_move(&[balance_write(5, 6)], 10, 11);
        affected.sort();
        assert_eq!(affected, vec![first]);
        assert!(classification.on_tip_move(&[], 11, 12).is_empty());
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
}
