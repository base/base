//! What goes into the pool and what comes out of it.

use std::sync::Arc;

use alloy_primitives::{B256, TxHash};

use crate::{Block, Checked, Env, Key};

/// One step of the pool. The pool is a function of the sequence of inputs it applied.
#[derive(Debug)]
pub enum Input<T> {
    /// Admit a checked transaction.
    Admit(Box<Checked<T>>),
    /// Apply a block whose parent is the head, then the environment of the block after it.
    Extend {
        /// The block.
        block: Arc<Block>,
        /// Environment of the next block.
        env: Env,
    },
    /// Undo the head block, then set the environment of the block after its parent.
    Rewind {
        /// The head block.
        block: Arc<Block>,
        /// Environment of the next block.
        env: Env,
    },
    /// Replace the environment of the next block, for example with a build's real attributes.
    Env(Env),
    /// The builder failed to include a Ready transaction on `parent`, and its own block does
    /// not explain why.
    Report {
        /// The parent the build was on.
        parent: B256,
        /// The transaction.
        hash: TxHash,
    },
}

/// The answer to an admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// The transaction is in the pool.
    Held,
    /// Refused for now; it may be accepted later.
    NotNow(NotNow),
    /// Refused for good.
    Final(Final),
    /// Checked at another head; check it again.
    Stale,
}

/// Why a transaction is refused for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotNow {
    /// An account it names holds the most transactions allowed, and it would not be Ready.
    AccountFull,
    /// Its budget is full of transactions that rank at or above it.
    PoolFull,
    /// It takes a slot held by a transaction it does not outbid.
    Underpriced,
    /// A storage slot it reads already has the most distinct fields allowed.
    SlotFieldsFull,
}

/// Why a transaction is refused for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Final {
    /// Its slot is already consumed.
    SlotConsumed,
    /// A condition on time or block number can no longer hold.
    Expired,
}

/// Why a transaction left the pool. There is no variant for a builder failure: a report parks
/// a transaction, it never removes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Removal {
    /// A block included it.
    Included,
    /// A block consumed its slot with another transaction.
    SlotConsumed,
    /// A condition on time or block number can no longer hold.
    Expired,
    /// Another transaction took its slot.
    Replaced,
    /// A better transaction needed its room.
    Evicted,
    /// Its conditions flipped too many times without inclusion.
    Flapping,
    /// The code of an account it names changed; it must be checked again.
    Recheck,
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
    /// The builder failed to include it without a reason its block explains.
    Unexplained = 8,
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

    /// Adds `wait` if `set`.
    #[must_use]
    pub const fn with(self, wait: Wait, set: bool) -> Self {
        if set { Self(self.0 | wait as u8) } else { self }
    }
}

/// Something an operator must look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alert {
    /// The builder reported a failure the pool cannot explain.
    Unexplained(TxHash),
    /// A value the pool tracks differed from what a block or a check said it was.
    Diverged(Key),
}

/// Everything an input changed, for the read table, listeners, the forwarder and metrics.
#[derive(Debug)]
pub struct Effects<T> {
    /// The answer, for an admission.
    pub admission: Option<Admission>,
    /// Transactions whose status changed, and new transactions with their first status.
    pub moved: Vec<(TxHash, Status)>,
    /// Transactions that left.
    pub removed: Vec<Removed<T>>,
    /// Alerts.
    pub alerts: Vec<Alert>,
}

impl<T> Default for Effects<T> {
    fn default() -> Self {
        Self { admission: None, moved: Vec::new(), removed: Vec::new(), alerts: Vec::new() }
    }
}
