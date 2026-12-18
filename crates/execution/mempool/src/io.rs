//! What goes into the pool and what comes out of it.

use std::sync::Arc;

use alloy_primitives::{Address, TxHash, U256, map::HashSet};

use crate::{Key, Wakeable};

/// The answer to an admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// The transaction is in the pool: admitted now, or already held with the same predicates.
    Held,
    /// The pool refused it, for the cause given, at its head.
    Refused(PoolRefusal),
    /// Checked at another head. Not an answer about the transaction: the caller checks it again
    /// at the pool's head.
    Stale,
}

/// Why the pool refused a transaction at its head: the fact that decided it, not a guess at
/// whether a later head decides otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PoolRefusal {
    /// The pool holds the same transaction with other validity predicates. The pooled copy
    /// keeps its own.
    #[error("transaction held with different validity predicates")]
    OtherPredicates,
    /// Its position in a nonce sequence is below the sequence's next one at the head.
    #[error("nonce too low: next nonce {next_nonce}, tx nonce {nonce}")]
    ReplaySlotConsumed {
        /// The transaction's nonce.
        nonce: u64,
        /// The sequence's next nonce at the head.
        next_nonce: u64,
    },
    /// A condition on a value that only grows (time or block number) fails and can never
    /// hold again.
    #[error("{0} can no longer hold")]
    Expired(ConditionSource),
    /// An account it charges cannot pay for it alone at the head.
    #[error(
        "insufficient funds for gas * price + value: address {account} have {balance} want {cost}"
    )]
    InsufficientFunds {
        /// The account.
        account: Address,
        /// Its balance at the head.
        balance: U256,
        /// The most the transaction can take from it at the current prices.
        cost: U256,
    },
    /// It takes the replay slot of a pooled transaction and does not raise its fees enough
    /// ([`Config::replacement_floor`](crate::Config::replacement_floor)).
    #[error(
        "replacement transaction underpriced: needs a fee cap of at least {min_max_fee_per_gas} and a tip cap of at least {min_max_priority_fee_per_gas}"
    )]
    ReplacementUnderpriced {
        /// The least max fee that replaces the pooled transaction.
        min_max_fee_per_gas: u128,
        /// The least max priority fee that replaces the pooled transaction.
        min_max_priority_fee_per_gas: u128,
    },
    /// An account it charges, as sender or payer, is charged by `limit` pooled transactions,
    /// and the transaction would not be Ready or finds no Parked one to evict.
    #[error(
        "txpool is full: account {account} is charged by the most pooled transactions allowed ({limit})"
    )]
    AccountFull {
        /// The account at its limit.
        account: Address,
        /// The most pooled transactions that may charge one account.
        limit: usize,
    },
    /// Its budget is full and eviction made no room for it.
    #[error("txpool is full")]
    PoolFull {
        /// A lower bound on the coinbase payment per gas, in wei, below which no payment could
        /// have made room at this head: one above the rank of the first transaction eviction could
        /// not pass. The coinbase payment per gas is the priority fee,
        /// `min(max_priority_fee_per_gas, max_fee_per_gas - base_fee_per_gas)`, plus any coinbase
        /// tip per gas. A transaction meeting it may still be refused: room can take more than one
        /// eviction. `None` when the stop says nothing about the newcomer's own payment: it would
        /// be Parked and the scan reached Ready transactions, an earlier transaction of its lane
        /// ranks too low, its max fee is below the base fee, or the scan ended first.
        min_coinbase_payment_per_gas: Option<u128>,
    },
}

/// Where a condition comes from, in the numbering of [`Conditional`](crate::Conditional).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConditionSource {
    /// The max fee.
    #[error("the fee cap")]
    MaxFee,
    /// A bound of the protocol window.
    #[error("the transaction's time window")]
    Window,
    /// The submitted predicate at this position.
    #[error("validity predicate at index {0}")]
    Predicate(usize),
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
    /// An operator dropped it, through the admin RPC.
    Discarded,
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
    /// Bytes it held in the pool, as [`Facts::size`](crate::Facts::size) counts them.
    pub size: u32,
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
    /// Its max fee is below the base fee.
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
