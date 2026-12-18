//! The fee order: one ranking of every transaction, read from the top by the builder and from
//! the bottom by eviction, which also ranks Parked transactions by [`Class`].
//!
//! A transaction's coinbase payment per gas is its priority fee,
//! `min(max_priority_fee_per_gas, max_fee_per_gas - base_fee_per_gas)`, plus its coinbase tip
//! per gas. Inside a lane, a transaction ranks at the minimum over its lane prefix, so ranks never
//! increase along a lane and reading the order from the top yields every lane in nonce order.
//! With `flat_rank` and `squeezed_rank_offset` the prefix minimums of
//! `max_priority_fee_per_gas` and `max_fee_per_gas`, each plus the coinbase tip per gas, the rank
//! is `min(flat_rank, squeezed_rank_offset - base_fee_per_gas)`.
//!
//! To avoid re-sorting the pool when the base fee moves, each transaction is filed in one of two
//! bands: `Flat` when `squeezed_rank_offset - flat_rank >= base_fee_per_gas`, where its rank is
//! `flat_rank`, and `Squeezed` otherwise, where its rank is
//! `squeezed_rank_offset - base_fee_per_gas` and so sorts by `squeezed_rank_offset`. A base fee
//! move only re-files the transactions whose threshold `squeezed_rank_offset - flat_rank` it
//! crossed. Reading the order merges the bands.

use core::cmp::{Ordering, Reverse};
use std::collections::{BTreeSet, btree_set};

use crate::{Budget, EntryId, Fees, MAX_RANK_TERM, Status};

/// What a transaction's rank is computed from: prefix minimums over its lane, and the arrival
/// of the newest transaction in that prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Terms {
    /// Least `max_priority_fee_per_gas` plus coinbase tip per gas over the lane prefix: the rank
    /// in the `Flat` band.
    pub flat_rank: u128,
    /// Least `max_fee_per_gas` plus coinbase tip per gas over the lane prefix: the rank in the
    /// `Squeezed` band is this less the base fee.
    pub squeezed_rank_offset: u128,
    /// Newest arrival over the lane prefix. Orders transactions of equal rank, and orders an
    /// account's charges for funding.
    pub arrival: u64,
}

impl Terms {
    /// The terms of one transaction alone, arrived at `seq`.
    pub fn own(fees: &Fees, seq: u64) -> Self {
        let coinbase = fees.coinbase_tip_per_gas();
        Self {
            flat_rank: fees.max_priority_fee_per_gas.min(MAX_RANK_TERM) + coinbase,
            squeezed_rank_offset: fees.max_fee_per_gas.min(MAX_RANK_TERM) + coinbase,
            arrival: seq,
        }
    }

    /// The terms of a transaction with terms `own` placed after a lane prefix with these terms.
    #[must_use]
    pub fn then(self, own: Self) -> Self {
        Self {
            flat_rank: self.flat_rank.min(own.flat_rank),
            squeezed_rank_offset: self.squeezed_rank_offset.min(own.squeezed_rank_offset),
            arrival: self.arrival.max(own.arrival),
        }
    }

    /// Rank per gas at `base_fee_per_gas`. Exact: terms are bounded by [`crate::MAX_RANK_TERM`].
    pub fn rank(&self, base_fee_per_gas: u64) -> i128 {
        (self.flat_rank as i128)
            .min(self.squeezed_rank_offset as i128 - i128::from(base_fee_per_gas))
    }

    /// Base fee below which the rank is `flat_rank`.
    pub const fn threshold(&self) -> u128 {
        self.squeezed_rank_offset - self.flat_rank
    }
}

/// Where a transaction stands in the order. Higher is better: Ready above Parked, then by rank,
/// then older first, then lower nonce first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Standing {
    /// Ready ranks above Parked, whatever the fee.
    pub ready: bool,
    /// Rank per gas.
    pub rank: i128,
    /// Older first.
    pub arrival: Reverse<u64>,
    /// Lower nonce first.
    pub nonce: Reverse<u64>,
}

/// What eviction spares a transaction for, lowest first. A `Follows` transaction is Parked, but
/// every member of its lane through it can follow ([`crate::Entry::can_follow`]): the block can
/// still include them all if its own writes satisfy their state predicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Parked, and its lane cannot run through it in the next block.
    Blocked,
    /// Parked, and its lane through it waits only on state predicates.
    Follows,
    /// Ready.
    Ready,
}

impl Class {
    /// The status of a transaction in this class.
    pub const fn status(self) -> Status {
        match self {
            Self::Ready => Status::Ready,
            Self::Blocked | Self::Follows => Status::Parked,
        }
    }
}

/// The band a transaction is filed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Band {
    /// Rank is the flat rank.
    Flat,
    /// Rank is the squeezed rank offset less the base fee.
    Squeezed,
}

/// A transaction's key inside one band, ascending from the worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrderKey {
    /// The band's rank term.
    pub term: u128,
    /// Older is better.
    pub arrival: Reverse<u64>,
    /// Lower nonce is better.
    pub nonce: Reverse<u64>,
    /// The transaction.
    pub id: EntryId,
}

/// Where a transaction is filed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    /// Its budget.
    pub budget: Budget,
    /// Its class, which holds its status.
    pub class: Class,
    /// Its band.
    pub band: Band,
    /// Its key in the band.
    pub key: OrderKey,
    /// Its threshold.
    pub threshold: u128,
}

/// Every pooled transaction, by budget, class and band.
#[derive(Debug, Default)]
pub struct Order {
    sets: [BTreeSet<OrderKey>; 12],
    thresholds: BTreeSet<(u128, EntryId)>,
    base_fee_per_gas: u64,
}

impl Order {
    /// An empty order at `base_fee_per_gas`.
    pub fn new(base_fee_per_gas: u64) -> Self {
        Self { base_fee_per_gas, ..Self::default() }
    }

    /// Where a transaction with these properties belongs at the current base fee.
    pub fn place(
        &self,
        budget: Budget,
        class: Class,
        terms: Terms,
        nonce: u64,
        id: EntryId,
    ) -> Place {
        let threshold = terms.threshold();
        let (band, term) = if threshold >= u128::from(self.base_fee_per_gas) {
            (Band::Flat, terms.flat_rank)
        } else {
            (Band::Squeezed, terms.squeezed_rank_offset)
        };
        let key = OrderKey { term, arrival: Reverse(terms.arrival), nonce: Reverse(nonce), id };
        Place { budget, class, band, key, threshold }
    }

    /// Files a transaction.
    pub fn insert(&mut self, place: Place) {
        let inserted =
            self.sets[Self::set(place.budget, place.class, place.band)].insert(place.key);
        debug_assert!(inserted, "transaction filed twice");
        self.thresholds.insert((place.threshold, place.key.id));
    }

    /// Unfiles a transaction.
    pub fn remove(&mut self, place: Place) {
        let removed =
            self.sets[Self::set(place.budget, place.class, place.band)].remove(&place.key);
        debug_assert!(removed, "transaction not filed");
        self.thresholds.remove(&(place.threshold, place.key.id));
    }

    /// Sets the base fee and returns the transactions that must be re-filed: those whose
    /// threshold lies between the old and the new base fee.
    pub fn set_base_fee_per_gas(&mut self, base_fee_per_gas: u64) -> Vec<EntryId> {
        let (low, high) = if base_fee_per_gas < self.base_fee_per_gas {
            (base_fee_per_gas, self.base_fee_per_gas)
        } else {
            (self.base_fee_per_gas, base_fee_per_gas)
        };
        self.base_fee_per_gas = base_fee_per_gas;
        self.thresholds
            .range((u128::from(low), EntryId::MIN)..(u128::from(high), EntryId::MIN))
            .map(|(_, id)| *id)
            .collect()
    }

    /// The standing of a filed transaction.
    pub fn standing(&self, place: &Place) -> Standing {
        self.standing_of(place.class, place.band, &place.key)
    }

    fn standing_of(&self, class: Class, band: Band, key: &OrderKey) -> Standing {
        let rank = match band {
            Band::Flat => key.term as i128,
            Band::Squeezed => key.term as i128 - i128::from(self.base_fee_per_gas),
        };
        Standing { ready: class == Class::Ready, rank, arrival: key.arrival, nonce: key.nonce }
    }

    /// Ready transactions of both budgets, best first.
    pub fn best(&self) -> Walk<'_, 4> {
        let streams = [
            (Budget::Regular, Band::Flat),
            (Budget::Regular, Band::Squeezed),
            (Budget::Validity, Band::Flat),
            (Budget::Validity, Band::Squeezed),
        ]
        .map(|(budget, band)| self.stream(budget, Class::Ready, band));
        Walk::new(self, streams, WalkDirection::BestFirst)
    }

    /// Transactions of one budget and class, worst first.
    pub fn worst(&self, budget: Budget, class: Class) -> Walk<'_, 2> {
        let streams = [Band::Flat, Band::Squeezed].map(|band| self.stream(budget, class, band));
        Walk::new(self, streams, WalkDirection::WorstFirst)
    }

    /// The index in `sets` of the transactions with `budget`, `class` and `band`.
    const fn set(budget: Budget, class: Class, band: Band) -> usize {
        let band = match band {
            Band::Flat => 0,
            Band::Squeezed => 1,
        };
        budget.index() * 6 + class as usize * 2 + band
    }

    fn stream(&self, budget: Budget, class: Class, band: Band) -> Stream<'_> {
        Stream { class, band, iter: self.sets[Self::set(budget, class, band)].iter(), head: None }
    }

    /// Number of filed transactions.
    pub fn len(&self) -> usize {
        self.sets.iter().map(BTreeSet::len).sum()
    }

    /// Number of filed transactions with `class`.
    pub fn count(&self, class: Class) -> usize {
        [Budget::Regular, Budget::Validity]
            .into_iter()
            .flat_map(|budget| [Band::Flat, Band::Squeezed].map(|band| (budget, band)))
            .map(|(budget, band)| self.sets[Self::set(budget, class, band)].len())
            .sum()
    }

    /// Number of entries in the threshold index.
    pub fn thresholds_len(&self) -> usize {
        self.thresholds.len()
    }

    /// Whether nothing is filed.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The direction of a [`Walk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkDirection {
    /// Highest standing first.
    BestFirst,
    /// Lowest standing first.
    WorstFirst,
}

/// One band of one set, read in a direction.
#[derive(Debug)]
pub struct Stream<'a> {
    class: Class,
    band: Band,
    iter: btree_set::Iter<'a, OrderKey>,
    head: Option<&'a OrderKey>,
}

/// A merge of `N` bands in standing order.
#[derive(Debug)]
pub struct Walk<'a, const N: usize> {
    order: &'a Order,
    streams: [Stream<'a>; N],
    direction: WalkDirection,
}

impl<'a, const N: usize> Walk<'a, N> {
    fn new(order: &'a Order, mut streams: [Stream<'a>; N], direction: WalkDirection) -> Self {
        for stream in &mut streams {
            stream.head = match direction {
                WalkDirection::BestFirst => stream.iter.next_back(),
                WalkDirection::WorstFirst => stream.iter.next(),
            };
        }
        Self { order, streams, direction }
    }
}

impl<const N: usize> Iterator for Walk<'_, N> {
    type Item = EntryId;

    fn next(&mut self) -> Option<EntryId> {
        let mut pick: Option<(usize, Standing)> = None;
        for (index, stream) in self.streams.iter().enumerate() {
            let Some(key) = stream.head else { continue };
            let standing = self.order.standing_of(stream.class, stream.band, key);
            let better = match pick {
                None => true,
                Some((_, current)) => match self.direction {
                    WalkDirection::BestFirst => standing.cmp(&current) == Ordering::Greater,
                    WalkDirection::WorstFirst => standing.cmp(&current) == Ordering::Less,
                },
            };
            if better {
                pick = Some((index, standing));
            }
        }
        let (index, _) = pick?;
        let stream = &mut self.streams[index];
        let id = stream.head.map(|key| key.id);
        stream.head = match self.direction {
            WalkDirection::BestFirst => stream.iter.next_back(),
            WalkDirection::WorstFirst => stream.iter.next(),
        };
        id
    }
}
