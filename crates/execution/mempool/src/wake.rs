//! The Parked transactions a block's own writes can make Ready.

use core::cmp::Reverse;
use std::sync::Arc;

use alloy_primitives::TxHash;

use crate::{Condition, Entry, LaneKey, LiveCondition, Standing, Terms};

/// The conditions of a pooled transaction that do not hold, by index: bit `i` is its condition
/// `i`. A transaction numbers its conditions with a `u8`, so 256 bits cover them all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unmet([u64; 4]);

impl Unmet {
    /// The conditions of `conditions` that do not hold.
    pub fn of(conditions: &[LiveCondition]) -> Self {
        let mut set = [0u64; 4];
        for (index, live) in conditions.iter().enumerate() {
            if !live.holds {
                set[index / 64] |= 1 << (index % 64);
            }
        }
        Self(set)
    }

    /// The index of the first condition that does not hold.
    pub fn first(&self) -> Option<usize> {
        let word = self.0.iter().position(|word| *word != 0)?;
        Some(word * 64 + self.0[word].trailing_zeros() as usize)
    }
}

/// A Parked transaction a block built on the head can make Ready with its own writes: the first
/// Parked transaction of its lane, waiting only on predicate conditions on state keys. It is filed
/// under its first unmet condition alone, so a block wakes it at most once: when a write makes
/// that condition true. If its other conditions do not hold by the time it comes up, it waits
/// for the next block.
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
    /// Its conditions, each with whether it holds at the head, shared with the pool.
    /// [`Wakeable::state_conditions`] reads those a block's writes can change.
    pub conditions: Arc<[LiveCondition]>,
}

impl<T> Wakeable<T> {
    /// The wakeable view of a pooled transaction on `lane` whose conditions `unmet` do not hold,
    /// all of them on state keys.
    pub fn new(entry: &Entry<T>, lane: LaneKey, unmet: Unmet) -> Self {
        let first = unmet.first().expect("a wakeable transaction has an unmet condition");
        Self {
            hash: entry.hash,
            tx: Arc::clone(&entry.tx),
            terms: entry.terms,
            nonce: entry.nonce,
            lane,
            waits_on: entry.conditions[first].condition,
            conditions: Arc::clone(&entry.conditions),
        }
    }

    /// Its predicate conditions on state keys, the one it waits on included, each with whether it
    /// holds at the head. A build reads only those on keys its block wrote; the others keep
    /// their truth at the head.
    pub fn state_conditions(&self) -> impl Iterator<Item = (Condition, bool)> + '_ {
        LiveCondition::on_state_of(&self.conditions)
    }

    /// The standing it takes once Ready, in a block with `base_fee`.
    pub fn standing(&self, base_fee: u64) -> Standing {
        Standing {
            ready: true,
            rank: self.terms.rank(base_fee),
            arrival: Reverse(self.terms.arrival),
            nonce: Reverse(self.nonce),
        }
    }
}
