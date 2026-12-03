//! The Parked transactions a block's own writes can make Ready.

use core::cmp::Reverse;
use std::sync::Arc;

use alloy_primitives::{TxHash, U256};

use crate::{Entry, Key, LaneKey, Predicate, Standing, Terms};

/// A Parked transaction a block built on the head can make Ready by writing state: the first
/// Parked transaction of its lane, waiting only on the user conditions on state keys it does not
/// meet yet.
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
    /// Its user conditions on state keys, met or not; it can join the block once all hold.
    pub preds: Vec<Predicate>,
}

impl<T> Wakeable<T> {
    /// The wakeable view of a pooled transaction on `lane`.
    pub fn new(entry: &Entry<T>, lane: LaneKey) -> Self {
        Self {
            hash: entry.hash,
            tx: Arc::clone(&entry.tx),
            terms: entry.terms,
            nonce: entry.nonce,
            lane,
            preds: entry.state_preds(),
        }
    }

    /// Whether every condition holds, reading each key's current value with `value`.
    pub fn holds(&self, mut value: impl FnMut(Key) -> U256) -> bool {
        self.preds.iter().all(|pred| pred.holds(value(pred.key)))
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
