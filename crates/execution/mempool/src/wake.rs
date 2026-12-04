//! The Parked transactions a block's own writes can make Ready.

use core::cmp::Reverse;
use std::sync::Arc;

use alloy_primitives::TxHash;

use crate::{Entry, LaneKey, Predicate, Standing, Terms};

/// A Parked transaction a block built on the head can make Ready with its own writes: the first
/// Parked transaction of its lane, waiting only on user conditions on state keys. It is filed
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
    pub waits_on: Predicate,
    /// Its user conditions on state keys, the one it waits on included: an earlier write of the
    /// block can falsify those that hold at the head.
    pub preds: Vec<Predicate>,
}

impl<T> Wakeable<T> {
    /// The wakeable view of a pooled transaction on `lane` that waits only on `waits_on`.
    pub fn new(entry: &Entry<T>, lane: LaneKey, waits_on: Predicate) -> Self {
        Self {
            hash: entry.hash,
            tx: Arc::clone(&entry.tx),
            terms: entry.terms,
            nonce: entry.nonce,
            lane,
            waits_on,
            preds: entry.state_preds(),
        }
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
