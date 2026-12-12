//! The condition index: every condition of every pooled transaction, by the value it reads and
//! the threshold where its truth changes.
//!
//! A change of one value visits each field of the value (at most 528 per storage slot, see
//! [`Field`]) and, in each field it changes, a range of ordered thresholds and two equality
//! buckets. The cost of applying a block follows what the block changed, not how many
//! transactions wait.

use core::ops::Bound;
use std::collections::{BTreeMap, BTreeSet};

use alloy_primitives::{U256, map::HashMap};

use crate::{Condition, EntryId, Field, Key, Test};

/// One condition of one transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConditionRef {
    /// The transaction.
    pub entry: EntryId,
    /// Index of the condition in the transaction.
    pub index: u8,
}

/// The conditions filed under one threshold. Most thresholds hold one, and the threshold is
/// stored once however many share it.
#[derive(Debug, Clone)]
pub enum Refs<C> {
    /// One condition.
    One(C),
    /// Two or more.
    Many(Box<BTreeSet<C>>),
}

impl<C: Copy + Ord> Refs<C> {
    fn insert(&mut self, reference: C) {
        match self {
            Self::One(one) if *one != reference => {
                *self = Self::Many(Box::new(BTreeSet::from([*one, reference])));
            }
            Self::One(_) => {}
            Self::Many(set) => {
                set.insert(reference);
            }
        }
    }

    /// Removes `reference`, and returns whether no condition is left.
    fn remove(&mut self, reference: C) -> bool {
        match self {
            Self::One(one) => *one == reference,
            Self::Many(set) => {
                set.remove(&reference);
                if set.len() == 1 {
                    *self = Self::One(*set.first().expect("one left"));
                }
                false
            }
        }
    }

    fn contains(&self, reference: C) -> bool {
        match self {
            Self::One(one) => *one == reference,
            Self::Many(set) => set.contains(&reference),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Many(set) => set.len(),
        }
    }

    fn iter(&self) -> impl Iterator<Item = C> + '_ {
        let (one, many) = match self {
            Self::One(one) => (Some(*one), None),
            Self::Many(set) => (None, Some(set.iter().copied())),
        };
        one.into_iter().chain(many.into_iter().flatten())
    }
}

/// Conditions on one field of one value, by threshold.
#[derive(Debug, Clone)]
pub struct Group<C> {
    field: Field,
    ordered: BTreeMap<U256, Refs<C>>,
    equal: BTreeMap<U256, Refs<C>>,
}

impl<C: Copy + Ord> Group<C> {
    const fn new(field: Field) -> Self {
        Self { field, ordered: BTreeMap::new(), equal: BTreeMap::new() }
    }

    const fn bucket(&mut self, test: Test) -> (&mut BTreeMap<U256, Refs<C>>, U256) {
        match test {
            Test::Below(threshold) | Test::NotBelow(threshold) => (&mut self.ordered, threshold),
            Test::Equal(value) | Test::NotEqual(value) => (&mut self.equal, value),
        }
    }

    fn insert(&mut self, test: Test, reference: C) {
        let (bucket, threshold) = self.bucket(test);
        match bucket.get_mut(&threshold) {
            Some(refs) => refs.insert(reference),
            None => {
                bucket.insert(threshold, Refs::One(reference));
            }
        }
    }

    fn remove(&mut self, test: Test, reference: C) {
        let (bucket, threshold) = self.bucket(test);
        if bucket.get_mut(&threshold).is_some_and(|refs| refs.remove(reference)) {
            bucket.remove(&threshold);
        }
    }

    fn contains(&self, test: Test, reference: C) -> bool {
        let refs = match test {
            Test::Below(threshold) | Test::NotBelow(threshold) => self.ordered.get(&threshold),
            Test::Equal(value) | Test::NotEqual(value) => self.equal.get(&value),
        };
        refs.is_some_and(|refs| refs.contains(reference))
    }

    fn is_empty(&self) -> bool {
        self.ordered.is_empty() && self.equal.is_empty()
    }

    fn len(&self) -> usize {
        self.ordered.values().chain(self.equal.values()).map(Refs::len).sum()
    }

    /// Pushes the conditions whose truth differs between field values `a` and `b`.
    fn flips(&self, a: U256, b: U256, out: &mut Vec<C>) {
        if a == b {
            return;
        }
        let (low, high) = if a < b { (a, b) } else { (b, a) };
        let range = (Bound::Excluded(low), Bound::Included(high));
        out.extend(self.ordered.range(range).flat_map(|(_, refs)| refs.iter()));
        for value in [a, b] {
            out.extend(self.equal.get(&value).into_iter().flat_map(Refs::iter));
        }
    }
}

/// The conditions on one value, by field and by the threshold where their truth changes, so
/// that a change of the value visits only the conditions it flips.
///
/// A value only one condition reads, the common case for a storage slot only one transaction
/// depends on, holds it inline, without allocating. A second condition moves both into groups,
/// where they stay until the value is dropped.
#[derive(Debug, Clone, Default)]
pub enum Thresholds<C> {
    /// No condition.
    #[default]
    Empty,
    /// One condition: a test on a field of the value.
    One {
        /// The field read.
        field: Field,
        /// The test.
        test: Test,
        /// The condition.
        reference: C,
    },
    /// The conditions by field, each field's group once.
    Many(Vec<Group<C>>),
}

impl<C: Copy + Ord> Thresholds<C> {
    /// Files `reference` under `condition`, whose key is the value's.
    pub fn insert(&mut self, condition: Condition, reference: C) {
        let (field, test) = (condition.field, condition.test);
        match self {
            Self::Empty => *self = Self::One { field, test, reference },
            Self::One { field: first_field, test: first_test, reference: first } => {
                let mut groups = Vec::with_capacity(1);
                Self::file(&mut groups, *first_field, *first_test, *first);
                Self::file(&mut groups, field, test, reference);
                *self = Self::Many(groups);
            }
            Self::Many(groups) => Self::file(groups, field, test, reference),
        }
    }

    /// Files `reference` with test `test` on `field` in the group of its field.
    fn file(groups: &mut Vec<Group<C>>, field: Field, test: Test, reference: C) {
        if let Some(group) = groups.iter_mut().find(|group| group.field == field) {
            group.insert(test, reference);
        } else {
            let mut group = Group::new(field);
            group.insert(test, reference);
            groups.push(group);
        }
    }

    /// Removes `reference`, filed under `condition`.
    pub fn remove(&mut self, condition: Condition, reference: C) {
        match self {
            Self::Empty => {}
            Self::One { .. } => {
                if self.contains(condition, reference) {
                    *self = Self::Empty;
                }
            }
            Self::Many(groups) => {
                let Some(position) = groups.iter().position(|group| group.field == condition.field)
                else {
                    return;
                };
                groups[position].remove(condition.test, reference);
                if groups[position].is_empty() {
                    groups.swap_remove(position);
                }
            }
        }
    }

    /// Pushes the conditions whose truth differs between values `a` and `b`.
    pub fn flips(&self, a: U256, b: U256, out: &mut Vec<C>) {
        match self {
            Self::Empty => {}
            Self::One { field, test, reference } => {
                if test.holds(field.read(a)) != test.holds(field.read(b)) {
                    out.push(*reference);
                }
            }
            Self::Many(groups) => {
                for group in groups {
                    group.flips(group.field.read(a), group.field.read(b), out);
                }
            }
        }
    }

    /// Whether `reference` is filed under `condition`.
    pub fn contains(&self, condition: Condition, reference: C) -> bool {
        match self {
            Self::Empty => false,
            Self::One { field, test, reference: one } => {
                (*field, *test, *one) == (condition.field, condition.test, reference)
            }
            Self::Many(groups) => groups
                .iter()
                .find(|group| group.field == condition.field)
                .is_some_and(|group| group.contains(condition.test, reference)),
        }
    }

    /// Number of filed conditions.
    pub fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One { .. } => 1,
            Self::Many(groups) => groups.iter().map(Group::len).sum(),
        }
    }

    /// Whether no condition is filed.
    pub const fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::One { .. } => false,
            Self::Many(groups) => groups.is_empty(),
        }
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
