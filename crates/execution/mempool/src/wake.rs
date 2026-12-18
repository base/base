//! The Parked transactions a block's own writes can make Ready.

use core::cmp::Reverse;
use std::sync::Arc;

use alloy_primitives::TxHash;

use crate::{Condition, Conditional, Entry, LaneKey, Standing, Terms};

/// The conditions of a pooled transaction that do not hold, by number (see [`Conditional`]):
/// bit `i` is its condition `i`, and bit 0 its max fee against the base fee. A transaction numbers
/// its conditions with a `u8`, so 256 bits cover them all. It is the only truth the pool keeps
/// per condition: a flip toggles one bit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unmet([u64; 4]);

impl Unmet {
    /// Whether condition `index` does not hold.
    pub const fn contains(&self, index: usize) -> bool {
        self.0[index / 64] & (1 << (index % 64)) != 0
    }

    /// Marks condition `index` as not holding.
    pub const fn insert(&mut self, index: usize) {
        self.0[index / 64] |= 1 << (index % 64);
    }

    /// Flips the truth of condition `index`.
    pub const fn toggle(&mut self, index: usize) {
        self.0[index / 64] ^= 1 << (index % 64);
    }

    /// Whether every condition holds.
    pub const fn is_empty(&self) -> bool {
        self.0[0] == 0 && self.0[1] == 0 && self.0[2] == 0 && self.0[3] == 0
    }

    /// Whether the max fee is below the base fee: condition 0 does not hold.
    pub const fn below_base_fee(&self) -> bool {
        self.contains(0)
    }

    /// Whether a condition other than the max fee does not hold.
    pub const fn waits_on_condition(&self) -> bool {
        self.0[0] >> 1 != 0 || self.0[1] != 0 || self.0[2] != 0 || self.0[3] != 0
    }

    /// The index of the first condition that does not hold.
    pub fn first(&self) -> Option<usize> {
        let word = self.0.iter().position(|word| *word != 0)?;
        Some(word * 64 + self.0[word].trailing_zeros() as usize)
    }
}

/// A Parked transaction a block built on the head can make Ready with its own writes: the first
/// Parked transaction of its lane, waiting only on predicate conditions on state keys. It is filed
/// under its first unmet condition alone, so a block wakes it from the index at most once: when a
/// write makes that condition true. If its other conditions do not hold by the time it comes up,
/// the build waits on the first that fails, for the rest of that block only.
#[derive(Debug)]
pub struct Wakeable<T> {
    /// Its hash.
    pub hash: TxHash,
    /// The transaction.
    pub tx: Arc<T>,
    /// Its rank terms, which give its standing once Ready.
    pub terms: Terms,
    /// Its nonce.
    pub nonce: u64,
    /// Its lane.
    pub lane: LaneKey,
    /// The condition it waits on.
    pub waits_on: Condition,
    /// Its conditions that do not hold at the head, all on state keys, the ones a block's writes
    /// can change and [`Conditional::state_conditions`] reads.
    pub unmet: Unmet,
}

impl<T: Conditional> Wakeable<T> {
    /// The wakeable view of a pooled transaction on `lane` whose conditions `unmet` do not hold,
    /// all of them predicate conditions on state keys.
    pub fn new(entry: &Entry<T>, lane: LaneKey, unmet: Unmet) -> Self {
        let first = unmet.first().expect("a wakeable transaction has an unmet condition");
        let waits_on = entry
            .tx
            .predicate_conditions()
            .find_map(|(index, condition)| (index == first).then_some(condition))
            .expect("a wakeable transaction waits on a predicate condition");
        Self {
            hash: entry.hash,
            tx: Arc::clone(&entry.tx),
            terms: entry.terms,
            nonce: entry.nonce,
            lane,
            waits_on,
            unmet,
        }
    }
}

impl<T> Wakeable<T> {
    /// The standing it takes once Ready, in a block with `base_fee_per_gas`.
    pub fn standing(&self, base_fee_per_gas: u64) -> Standing {
        Standing {
            ready: true,
            rank: self.terms.rank(base_fee_per_gas),
            arrival: Reverse(self.terms.arrival),
            nonce: Reverse(self.nonce),
        }
    }
}
