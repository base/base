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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Later {
    /// The pool refused it for now.
    Pool(NotNow),
    /// The rules of the next block refuse it; a later head may accept it.
    Head(Retryable),
    /// The check queue is full, or the pool is stopping.
    Busy,
    /// Reading state for the check failed.
    State,
    /// The pool's head moved under every check of it.
    HeadMoving,
}

/// Why a transaction is refused for good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The pool refused it for good.
    Pool(Final),
    /// The check found it invalid.
    Invalid(Invalid),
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
