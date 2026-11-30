//! The condition index: every condition of every pooled transaction, by the value it reads and
//! the threshold where its truth changes.
//!
//! A change of one value visits only the conditions whose truth it flips: for each field of the
//! value (at most a few per storage slot), a range of ordered thresholds and two equality
//! buckets. The cost of applying a block follows what the block changed, not how many
//! transactions wait.

use core::ops::Bound;
use std::collections::BTreeSet;

use alloy_primitives::{U256, map::HashMap};

use crate::{EntryId, Field, Key, Test};

/// One condition of one transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CondRef {
    /// The transaction.
    pub entry: EntryId,
    /// Index of the condition in the transaction.
    pub index: u8,
}

impl CondRef {
    const MIN: Self = Self { entry: EntryId(0), index: 0 };
    const MAX: Self = Self { entry: EntryId(u32::MAX), index: u8::MAX };
}

/// Conditions on one field of one value.
#[derive(Debug)]
pub struct Group {
    field: Field,
    ordered: BTreeSet<(U256, CondRef)>,
    equal: BTreeSet<(U256, CondRef)>,
}

impl Group {
    const fn new(field: Field) -> Self {
        Self { field, ordered: BTreeSet::new(), equal: BTreeSet::new() }
    }

    const fn bucket(&mut self, test: Test) -> Option<(&mut BTreeSet<(U256, CondRef)>, U256)> {
        match test {
            Test::Below(threshold) | Test::NotBelow(threshold) => {
                Some((&mut self.ordered, threshold))
            }
            Test::Equal(value) | Test::NotEqual(value) => Some((&mut self.equal, value)),
            Test::Always(_) => None,
        }
    }

    fn is_empty(&self) -> bool {
        self.ordered.is_empty() && self.equal.is_empty()
    }

    fn len(&self) -> usize {
        self.ordered.len() + self.equal.len()
    }

    /// Pushes the conditions whose truth differs between field values `a` and `b`.
    fn flips(&self, a: U256, b: U256, out: &mut Vec<CondRef>) {
        if a == b {
            return;
        }
        let (low, high) = if a < b { (a, b) } else { (b, a) };
        let range = (Bound::Excluded((low, CondRef::MAX)), Bound::Included((high, CondRef::MAX)));
        out.extend(self.ordered.range(range).map(|(_, cond)| *cond));
        for value in [a, b] {
            out.extend(
                self.equal
                    .range((value, CondRef::MIN)..=(value, CondRef::MAX))
                    .map(|(_, cond)| *cond),
            );
        }
    }
}

/// A watched value and the conditions on it.
#[derive(Debug)]
pub struct Watch {
    value: U256,
    groups: Vec<Group>,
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

    /// Whether conditions on `key` read `field`.
    pub fn reads_field(&self, key: Key, field: Field) -> bool {
        self.map
            .get(&key)
            .is_some_and(|watch| watch.groups.iter().any(|group| group.field == field))
    }

    /// Number of distinct fields conditions read in `key`.
    pub fn fields(&self, key: Key) -> usize {
        self.map.get(&key).map_or(0, |watch| watch.groups.len())
    }

    /// Indexes a condition. `value` is the key's current value, used if the key is not watched
    /// yet. Tests that hold or fail for every value are not indexed.
    pub fn insert(&mut self, key: Key, value: U256, field: Field, test: Test, cond: CondRef) {
        if matches!(test, Test::Always(_)) {
            return;
        }
        let watch = self.map.entry(key).or_insert_with(|| Watch { value, groups: Vec::new() });
        let position = match watch.groups.iter().position(|group| group.field == field) {
            Some(position) => position,
            None => {
                watch.groups.push(Group::new(field));
                watch.groups.len() - 1
            }
        };
        let (bucket, threshold) = watch.groups[position].bucket(test).expect("indexed test");
        bucket.insert((threshold, cond));
    }

    /// Removes a condition from the index.
    pub fn remove(&mut self, key: Key, field: Field, test: Test, cond: CondRef) {
        let Some(watch) = self.map.get_mut(&key) else { return };
        let Some(position) = watch.groups.iter().position(|group| group.field == field) else {
            return;
        };
        let group = &mut watch.groups[position];
        if let Some((bucket, threshold)) = group.bucket(test) {
            bucket.remove(&(threshold, cond));
        }
        if group.is_empty() {
            watch.groups.swap_remove(position);
            if watch.groups.is_empty() {
                self.map.remove(&key);
            }
        }
    }

    /// Sets the value of `key` and pushes the conditions whose truth flipped. Returns the old
    /// value, or `None` if the key is not watched.
    pub fn set(&mut self, key: Key, value: U256, flipped: &mut Vec<CondRef>) -> Option<U256> {
        let watch = self.map.get_mut(&key)?;
        let old = watch.value;
        if old != value {
            for group in &watch.groups {
                group.flips(group.field.read(old), group.field.read(value), flipped);
            }
            watch.value = value;
        }
        Some(old)
    }

    /// Number of indexed conditions.
    pub fn len(&self) -> usize {
        self.map.values().flat_map(|watch| &watch.groups).map(Group::len).sum()
    }

    /// Whether no condition is indexed.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Whether `cond` is indexed under `key`, `field` and `test`.
    pub fn contains(&self, key: Key, field: Field, test: Test, cond: CondRef) -> bool {
        let Some(group) = self
            .map
            .get(&key)
            .and_then(|watch| watch.groups.iter().find(|group| group.field == field))
        else {
            return false;
        };
        match test {
            Test::Below(threshold) | Test::NotBelow(threshold) => {
                group.ordered.contains(&(threshold, cond))
            }
            Test::Equal(value) | Test::NotEqual(value) => group.equal.contains(&(value, cond)),
            Test::Always(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cond, Op, Subject};

    fn cond(entry: u32) -> CondRef {
        CondRef { entry: EntryId(entry), index: 0 }
    }

    #[test]
    fn set_visits_only_flipped_conditions() {
        let mut watches = Watches::default();
        let key = Key::Number;
        let tests = [(Op::Lt, 10), (Op::Ge, 20), (Op::Eq, 15), (Op::Ne, 30), (Op::Gt, 100)];
        for (entry, (op, value)) in tests.into_iter().enumerate() {
            let test = Cond { subject: Subject::Number, op, value: U256::from(value) }.test();
            watches.insert(key, U256::from(5), Field::FULL, test, cond(entry as u32));
        }
        let mut flipped = Vec::new();
        assert_eq!(watches.set(key, U256::from(15), &mut flipped), Some(U256::from(5)));
        flipped.sort();
        assert_eq!(flipped, vec![cond(0), cond(2)]);
        flipped.clear();
        watches.set(key, U256::from(25), &mut flipped);
        flipped.sort();
        assert_eq!(flipped, vec![cond(1), cond(2)]);
    }

    #[test]
    fn field_change_outside_condition_bits_visits_nothing() {
        let mut watches = Watches::default();
        let field = Field::new(8, 8).unwrap();
        let test = Test::Equal(U256::from(1));
        let key = Key::Number;
        watches.insert(key, U256::ZERO, field, test, cond(0));
        let mut flipped = Vec::new();
        watches.set(key, U256::from(0xff), &mut flipped);
        assert!(flipped.is_empty());
        watches.set(key, U256::from(0x1ff), &mut flipped);
        assert_eq!(flipped, vec![cond(0)]);
        watches.remove(key, field, test, cond(0));
        assert!(watches.is_empty());
    }
}
