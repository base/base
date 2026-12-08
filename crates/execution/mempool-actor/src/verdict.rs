//! The answer to a submitted transaction.

use base_mempool::{Admission, Final, NotNow};
use base_mempool_check::{Invalid, Retryable};

/// What happened to a submitted transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The pool holds it.
    Held,
    /// Refused for now; the same bytes may be accepted later.
    NotNow(Later),
    /// Refused for good.
    Final(Refused),
}

/// Why a transaction is refused for now.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Later {
    /// The pool refused it for now.
    #[error(transparent)]
    Pool(NotNow),
    /// The rules of the next block refuse it; a later head may accept it.
    #[error(transparent)]
    Head(Retryable),
    /// The check queue is full, or the pool is stopping.
    #[error("the mempool is busy")]
    Busy,
    /// Reading state for the check failed.
    #[error("reading state failed")]
    State,
    /// The pool's head moved under every check of it.
    #[error("the chain moved under every check")]
    HeadMoving,
}

/// Why a transaction is refused for good.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// The pool refused it for good.
    #[error(transparent)]
    Pool(Final),
    /// The check found it invalid.
    #[error(transparent)]
    Invalid(Invalid),
}

impl Later {
    /// Whether this pool refused for a reason of its own, not the transaction's: a peer with
    /// room, state and a settled head would take it.
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Busy | Self::State | Self::HeadMoving)
    }
}

impl Verdict {
    /// The verdict for a pool admission, or `None` for [`Admission::Stale`], which the check
    /// workers answer by checking again.
    pub const fn of(admission: Admission) -> Option<Self> {
        match admission {
            Admission::Held => Some(Self::Held),
            Admission::NotNow(why) => Some(Self::NotNow(Later::Pool(why))),
            Admission::Final(why) => Some(Self::Final(Refused::Pool(why))),
            Admission::Stale => None,
        }
    }
}
