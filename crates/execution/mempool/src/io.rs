//! What goes into the pool and what comes out of it.

use std::sync::Arc;

use alloy_primitives::{Address, TxHash, map::HashSet};

use crate::{Key, Wakeable};

/// The answer to an admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// The transaction is in the pool.
    Held,
    /// Refused for now; it may be accepted later.
    NotNow(NotNow),
    /// Refused for good.
    Final(Final),
    /// Checked at another head; recheck it.
    Stale,
}

/// Why a transaction is refused for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NotNow {
    /// An account it names holds the most transactions allowed, and it would not be Ready.
    #[error("an account it names holds the most transactions allowed")]
    AccountFull,
    /// Its budget is full of transactions that rank at or above it.
    #[error("the pool is full of transactions that rank at or above it")]
    PoolFull {
        /// A lower bound on the rank per gas that could have made pool room at this head: one above
        /// the first transaction eviction could not pass. For the client, the least effective
        /// tip per gas, `min(maxPriorityFeePerGas, maxFeePerGas - base fee)` plus any coinbase
        /// tip per gas, in wei, that could admit it: without a coinbase tip, a
        /// `maxPriorityFeePerGas` of at least this and a `maxFeePerGas` of at least the base fee
        /// plus this. Not a quote: it is enough when evicting that one transaction makes pool room;
        /// a transaction that needs more pool room may need more, and a higher fee cap that the
        /// account cannot fund parks it. `None` when no tip of its own can make pool room: it would
        /// still not be Ready while the pool room is held by Ready transactions, an earlier
        /// transaction of its lane ranks too low, its own fee cap is below the base fee (raised
        /// to the base fee, it may be Ready and admitted whatever its tip), or the scan ends
        /// first.
        min_tip: Option<u128>,
    },
    /// It takes a replay slot held by a transaction it does not outbid.
    #[error("it does not outbid the transaction holding its nonce or one-time id")]
    Underpriced,
    /// An account it charges cannot pay for it alone at the head.
    #[error("an account it charges cannot pay for it")]
    InsufficientFunds,
    /// The pool holds the same transaction with other validity predicates. The pooled copy
    /// keeps its own; these may be submitted once it leaves the pool.
    #[error("the pool holds this transaction with other validity predicates")]
    OtherPredicates,
}

/// Why a transaction is refused for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Final {
    /// Its replay slot is already consumed.
    #[error("its nonce or one-time id is already used")]
    ReplaySlotConsumed,
    /// A condition on time or block number can no longer hold.
    #[error("a condition on time or block number can no longer hold")]
    Expired,
}

/// Why a transaction left the pool.
///
/// When one input gives a transaction several reasons, the first in declaration order is
/// reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Removal {
    /// A block included it.
    Included,
    /// A block consumed its replay slot with another transaction.
    ReplaySlotConsumed,
    /// A condition on time or block number can no longer hold.
    Expired,
    /// Another transaction took its replay slot.
    Replaced,
    /// A better transaction needed its pool room.
    Evicted,
    /// The builder rejected it: the EVM rejected it, or no block can include it.
    Rejected,
    /// To be rechecked at the head, where it returns as a new arrival: its sender's code or the
    /// rules changed.
    Recheck,
    /// To be rechecked at the new head, where it returns as a new arrival: the pool lost track of
    /// the chain, resynced and dropped every transaction.
    Resync,
}

/// A transaction that left the pool.
#[derive(Debug, Clone)]
pub struct Removed<T> {
    /// Its hash.
    pub hash: TxHash,
    /// The transaction.
    pub tx: Arc<T>,
    /// Why it left.
    pub reason: Removal,
}

/// Whether the next block can include a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    /// The next block can include it.
    Ready,
    /// It waits: on its own reasons, or behind a nonce gap or a waiting transaction in its lane.
    Parked,
}

/// A reason a transaction waits, on its own account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Wait {
    /// Its fee cap is below the base fee.
    BelowBaseFee = 1,
    /// An account it charges cannot cover it, with everything before it.
    Funds = 2,
    /// A condition does not hold.
    Condition = 4,
}

/// A set of [`Wait`] reasons.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Waits(u8);

impl Waits {
    /// No reason.
    pub const NONE: Self = Self(0);

    /// Whether there is no reason.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether `wait` is one of the reasons.
    pub const fn contains(self, wait: Wait) -> bool {
        self.0 & wait as u8 != 0
    }

    /// Adds `wait`.
    pub const fn insert(&mut self, wait: Wait) {
        self.0 |= wait as u8;
    }
}

impl From<Wait> for Waits {
    fn from(wait: Wait) -> Self {
        Self(wait as u8)
    }
}

impl core::ops::BitOr<Wait> for Waits {
    type Output = Self;

    fn bitor(self, wait: Wait) -> Self {
        Self(self.0 | wait as u8)
    }
}

/// Something an operator must look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Alert {
    /// A value the pool tracks differed from what a block or a check said it was.
    Diverged(Key),
    /// The code hash the pool tracks for an account differed from what a block said it was.
    CodeDiverged(Address),
}

/// Everything an input changed, for the read table, listeners and metrics.
#[derive(Debug)]
pub struct Effects<T> {
    /// The transaction the input added, filed Parked until [`Self::moved`] lists it Ready.
    pub added: Option<Arc<T>>,
    /// Transactions whose status changed. A new transaction is listed only if it is Ready: the
    /// [`Admission::Held`] answer already says it is in the pool, Parked until listed.
    pub moved: Vec<(TxHash, Status)>,
    /// Transactions that left.
    pub removed: Vec<Removed<T>>,
    /// Alerts, each once, in the order first raised.
    pub alerts: Vec<Alert>,
    /// Changes to the wake index, in order: `Some` sets a transaction's record, `None` drops it.
    /// The index is every lane's [`Wakeable`] transaction; this is its only source.
    pub wake: Vec<(TxHash, Option<Arc<Wakeable<T>>>)>,
    /// The alerts raised so far, so a repeat costs one lookup.
    raised: HashSet<Alert>,
}

impl<T> Default for Effects<T> {
    fn default() -> Self {
        Self {
            added: None,
            moved: Vec::new(),
            removed: Vec::new(),
            alerts: Vec::new(),
            wake: Vec::new(),
            raised: HashSet::default(),
        }
    }
}

impl<T> Effects<T> {
    /// Raises `alert` once per input.
    pub(crate) fn alert(&mut self, alert: Alert) {
        if self.raised.insert(alert) {
            self.alerts.push(alert);
        }
    }
}
