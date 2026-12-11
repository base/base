//! The condition index: every condition of every pooled transaction, by the value it reads and
//! the threshold where its truth changes.
//!
//! A change of one value visits each field of the value (at most 528 per storage slot, see
//! [`Field`]) and, in each field it changes, a range of ordered thresholds and two equality
//! buckets. The cost of applying a block follows what the block changed, not how many
//! transactions wait.

use core::ops::Bound;
use std::collections::BTreeSet;

use alloy_primitives::{TxHash, U256, map::HashMap};

use crate::{Condition, EntryId, Field, Key, Test};

/// What a condition index files a condition under: ordered, with bounds for range scans.
pub trait IndexRef: Copy + Ord {
    /// Below every reference.
    const MIN: Self;
    /// Above every reference.
    const MAX: Self;
}

/// One condition of one transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConditionRef {
    /// The transaction.
    pub entry: EntryId,
    /// Index of the condition in the transaction.
    pub index: u8,
}

impl IndexRef for ConditionRef {
    const MIN: Self = Self { entry: EntryId::MIN, index: 0 };
    const MAX: Self = Self { entry: EntryId::MAX, index: u8::MAX };
}

/// A transaction filed by hash, for an index of its conditions kept outside the pool.
impl IndexRef for TxHash {
    const MIN: Self = Self::ZERO;
    const MAX: Self = Self::repeat_byte(u8::MAX);
}

/// Conditions on one field of one value.
#[derive(Debug, Clone)]
pub struct Group<C> {
    field: Field,
    ordered: BTreeSet<(U256, C)>,
    equal: BTreeSet<(U256, C)>,
}

impl<C: IndexRef> Group<C> {
    const fn new(field: Field) -> Self {
        Self { field, ordered: BTreeSet::new(), equal: BTreeSet::new() }
    }

    const fn bucket(&mut self, test: Test) -> (&mut BTreeSet<(U256, C)>, U256) {
        match test {
            Test::Below(threshold) | Test::NotBelow(threshold) => (&mut self.ordered, threshold),
            Test::Equal(value) | Test::NotEqual(value) => (&mut self.equal, value),
        }
    }

    fn is_empty(&self) -> bool {
        self.ordered.is_empty() && self.equal.is_empty()
    }

    fn len(&self) -> usize {
        self.ordered.len() + self.equal.len()
    }

    /// Pushes the conditions whose truth differs between field values `a` and `b`.
    fn flips(&self, a: U256, b: U256, out: &mut Vec<C>) {
        if a == b {
            return;
        }
        let (low, high) = if a < b { (a, b) } else { (b, a) };
        let range = (Bound::Excluded((low, C::MAX)), Bound::Included((high, C::MAX)));
        out.extend(self.ordered.range(range).map(|(_, reference)| *reference));
        for value in [a, b] {
            out.extend(
                self.equal
                    .range((value, C::MIN)..=(value, C::MAX))
                    .map(|(_, reference)| *reference),
            );
        }
    }
}

/// The conditions on one value, by field and by the threshold where their truth changes, so
/// that a change of the value visits only the conditions it flips.
#[derive(Debug, Clone)]
pub struct Thresholds<C> {
    groups: Vec<Group<C>>,
}

impl<C> Default for Thresholds<C> {
    fn default() -> Self {
        Self { groups: Vec::new() }
    }
}

impl<C: IndexRef> Thresholds<C> {
    /// Files `reference` under `condition`, whose key is the value's.
    pub fn insert(&mut self, condition: Condition, reference: C) {
        let position = match self.groups.iter().position(|group| group.field == condition.field) {
            Some(position) => position,
            None => {
                self.groups.push(Group::new(condition.field));
                self.groups.len() - 1
            }
        };
        let (bucket, threshold) = self.groups[position].bucket(condition.test);
        bucket.insert((threshold, reference));
    }

    /// Removes `reference`, filed under `condition`.
    pub fn remove(&mut self, condition: Condition, reference: C) {
        let Some(position) = self.groups.iter().position(|group| group.field == condition.field)
        else {
            return;
        };
        let group = &mut self.groups[position];
        let (bucket, threshold) = group.bucket(condition.test);
        bucket.remove(&(threshold, reference));
        if group.is_empty() {
            self.groups.swap_remove(position);
        }
    }

    /// Pushes the conditions whose truth differs between values `a` and `b`.
    pub fn flips(&self, a: U256, b: U256, out: &mut Vec<C>) {
        for group in &self.groups {
            group.flips(group.field.read(a), group.field.read(b), out);
        }
    }

    /// Whether `reference` is filed under `condition`.
    pub fn contains(&self, condition: Condition, reference: C) -> bool {
        let Some(group) = self.groups.iter().find(|group| group.field == condition.field) else {
            return false;
        };
        match condition.test {
            Test::Below(threshold) | Test::NotBelow(threshold) => {
                group.ordered.contains(&(threshold, reference))
            }
            Test::Equal(value) | Test::NotEqual(value) => group.equal.contains(&(value, reference)),
        }
    }

    /// Number of filed conditions.
    pub fn len(&self) -> usize {
        self.groups.iter().map(Group::len).sum()
    }

    /// Whether no condition is filed.
    pub const fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }
}

/// An indexed value and the conditions on it.
#[derive(Debug)]
pub struct KeyConditions {
    value: U256,
    conditions: Thresholds<ConditionRef>,
}

/// Every indexed value.
#[derive(Debug, Default)]
pub struct ConditionIndex {
    map: HashMap<Key, KeyConditions>,
}

impl ConditionIndex {
    /// Current value of `key`, if indexed.
    pub fn value(&self, key: Key) -> Option<U256> {
        self.map.get(&key).map(|indexed| indexed.value)
    }

    /// Indexes a condition. `value` is the key's current value, used if the key is not indexed
    /// yet.
    pub fn insert(&mut self, condition: Condition, value: U256, reference: ConditionRef) {
        let indexed = self
            .map
            .entry(condition.key)
            .or_insert_with(|| KeyConditions { value, conditions: Thresholds::default() });
        indexed.conditions.insert(condition, reference);
    }

    /// Removes a condition from the index.
    pub fn remove(&mut self, condition: Condition, reference: ConditionRef) {
        let Some(indexed) = self.map.get_mut(&condition.key) else { return };
        indexed.conditions.remove(condition, reference);
        if indexed.conditions.is_empty() {
            self.map.remove(&condition.key);
        }
    }

    /// Sets the value of `key` and pushes the conditions whose truth flipped. Returns the old
    /// value, or `None` if the key is not indexed.
    pub fn set(&mut self, key: Key, value: U256, flipped: &mut Vec<ConditionRef>) -> Option<U256> {
        let indexed = self.map.get_mut(&key)?;
        let old = indexed.value;
        if old != value {
            indexed.conditions.flips(old, value, flipped);
            indexed.value = value;
        }
        Some(old)
    }

    /// Number of indexed conditions.
    pub fn len(&self) -> usize {
        self.map.values().map(|indexed| indexed.conditions.len()).sum()
    }

    /// Whether no condition is indexed.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Whether `reference` is indexed under `condition`.
    pub fn contains(&self, condition: Condition, reference: ConditionRef) -> bool {
        self.map
            .get(&condition.key)
            .is_some_and(|indexed| indexed.conditions.contains(condition, reference))
    }
}
