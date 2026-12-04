//! The condition index: every condition of every pooled transaction, by the value it reads and
//! the threshold where its truth changes.
//!
//! A change of one value visits only the conditions whose truth it flips: for each field of the
//! value (at most a few per storage slot), a range of ordered thresholds and two equality
//! buckets. The cost of applying a block follows what the block changed, not how many
//! transactions wait.

use core::ops::Bound;
use std::collections::BTreeSet;

use alloy_primitives::{TxHash, U256, map::HashMap};

use crate::{EntryId, Field, Key, Predicate, Test};

/// What a condition index files a condition under: ordered, with bounds for range scans.
pub trait IndexRef: Copy + Ord {
    /// Below every reference.
    const MIN: Self;
    /// Above every reference.
    const MAX: Self;
}

/// One condition of one transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CondRef {
    /// The transaction.
    pub entry: EntryId,
    /// Index of the condition in the transaction.
    pub index: u8,
}

impl IndexRef for CondRef {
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
        out.extend(self.ordered.range(range).map(|(_, cond)| *cond));
        for value in [a, b] {
            out.extend(self.equal.range((value, C::MIN)..=(value, C::MAX)).map(|(_, cond)| *cond));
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
    /// Files `cond` under its predicate, whose key is the value's.
    pub fn insert(&mut self, pred: Predicate, cond: C) {
        let position = match self.groups.iter().position(|group| group.field == pred.field) {
            Some(position) => position,
            None => {
                self.groups.push(Group::new(pred.field));
                self.groups.len() - 1
            }
        };
        let (bucket, threshold) = self.groups[position].bucket(pred.test);
        bucket.insert((threshold, cond));
    }

    /// Removes `cond`, filed under `pred`.
    pub fn remove(&mut self, pred: Predicate, cond: C) {
        let Some(position) = self.groups.iter().position(|group| group.field == pred.field) else {
            return;
        };
        let group = &mut self.groups[position];
        let (bucket, threshold) = group.bucket(pred.test);
        bucket.remove(&(threshold, cond));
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

    /// Whether `cond` is filed under `pred`.
    pub fn contains(&self, pred: Predicate, cond: C) -> bool {
        let Some(group) = self.groups.iter().find(|group| group.field == pred.field) else {
            return false;
        };
        match pred.test {
            Test::Below(threshold) | Test::NotBelow(threshold) => {
                group.ordered.contains(&(threshold, cond))
            }
            Test::Equal(value) | Test::NotEqual(value) => group.equal.contains(&(value, cond)),
        }
    }

    /// The fields the conditions read, each with its number of conditions.
    pub fn fields(&self) -> impl Iterator<Item = (Field, usize)> + '_ {
        self.groups.iter().map(|group| (group.field, group.len()))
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

/// A watched value and the conditions on it.
#[derive(Debug)]
pub struct Watch {
    value: U256,
    conds: Thresholds<CondRef>,
}

/// Every watched value.
#[derive(Debug, Default)]
pub struct Watches {
    map: HashMap<Key, Watch>,
}

impl Watches {
    /// Current value of `key`, if watched.
    pub fn value(&self, key: Key) -> Option<U256> {
        self.map.get(&key).map(|watch| watch.value)
    }

    /// The fields conditions read in `key`, each with its number of conditions.
    pub fn fields(&self, key: Key) -> impl Iterator<Item = (Field, usize)> + '_ {
        self.map.get(&key).into_iter().flat_map(|watch| watch.conds.fields())
    }

    /// Indexes a condition. `value` is the key's current value, used if the key is not watched
    /// yet.
    pub fn insert(&mut self, pred: Predicate, value: U256, cond: CondRef) {
        let watch = self
            .map
            .entry(pred.key)
            .or_insert_with(|| Watch { value, conds: Thresholds::default() });
        watch.conds.insert(pred, cond);
    }

    /// Removes a condition from the index.
    pub fn remove(&mut self, pred: Predicate, cond: CondRef) {
        let Some(watch) = self.map.get_mut(&pred.key) else { return };
        watch.conds.remove(pred, cond);
        if watch.conds.is_empty() {
            self.map.remove(&pred.key);
        }
    }

    /// Sets the value of `key` and pushes the conditions whose truth flipped. Returns the old
    /// value, or `None` if the key is not watched.
    pub fn set(&mut self, key: Key, value: U256, flipped: &mut Vec<CondRef>) -> Option<U256> {
        let watch = self.map.get_mut(&key)?;
        let old = watch.value;
        if old != value {
            watch.conds.flips(old, value, flipped);
            watch.value = value;
        }
        Some(old)
    }

    /// Number of indexed conditions.
    pub fn len(&self) -> usize {
        self.map.values().map(|watch| watch.conds.len()).sum()
    }

    /// Whether no condition is indexed.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Whether `cond` is indexed under `pred`.
    pub fn contains(&self, pred: Predicate, cond: CondRef) -> bool {
        self.map.get(&pred.key).is_some_and(|watch| watch.conds.contains(pred, cond))
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::Address;

    use super::*;
    use crate::{Arena, Cond, Op, StorageSlot, Subject};

    fn conds(n: usize) -> Vec<CondRef> {
        let mut arena = Arena::<EntryId, ()>::default();
        (0..n).map(|_| CondRef { entry: arena.insert(()), index: 0 }).collect()
    }

    #[test]
    fn set_visits_only_flipped_conditions() {
        let mut watches = Watches::default();
        let slot = StorageSlot { address: Address::ZERO, slot: U256::ZERO };
        let key = Key::Storage(slot);
        let tests = [(Op::Lt, 10), (Op::Ge, 20), (Op::Eq, 15), (Op::Ne, 30), (Op::Gt, 100)];
        let cond = conds(tests.len());
        for (entry, (op, value)) in tests.into_iter().enumerate() {
            let subject = Subject::Storage(slot, Field::FULL);
            let pred = Cond { subject, op, value: U256::from(value) }.predicates().unwrap().next();
            watches.insert(pred.unwrap(), U256::from(5), cond[entry]);
        }
        let mut flipped = Vec::new();
        assert_eq!(watches.set(key, U256::from(15), &mut flipped), Some(U256::from(5)));
        flipped.sort();
        assert_eq!(flipped, vec![cond[0], cond[2]]);
        flipped.clear();
        watches.set(key, U256::from(25), &mut flipped);
        flipped.sort();
        assert_eq!(flipped, vec![cond[1], cond[2]]);
    }

    #[test]
    fn field_change_outside_condition_bits_visits_nothing() {
        let mut watches = Watches::default();
        let pred = Predicate {
            key: Key::Number,
            field: Field::new(8, 8).unwrap(),
            test: Test::Equal(U256::from(1)),
        };
        let cond = conds(1)[0];
        watches.insert(pred, U256::ZERO, cond);
        let mut flipped = Vec::new();
        watches.set(pred.key, U256::from(0xff), &mut flipped);
        assert!(flipped.is_empty());
        watches.set(pred.key, U256::from(0x1ff), &mut flipped);
        assert_eq!(flipped, vec![cond]);
        watches.remove(pred, cond);
        assert!(watches.is_empty());
    }
}
