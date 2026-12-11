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
    /// The pool is stopping.
    #[error("the mempool is stopping")]
    Stopping,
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

    /// Its kind, for logs that count verdicts: the variant, and for a refusal by the pool or
    /// the head, the reason.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::NotNow(Later::Pool(NotNow::AccountFull)) => "account_full",
            Self::NotNow(Later::Pool(NotNow::PoolFull { .. })) => "pool_full",
            Self::NotNow(Later::Pool(NotNow::Underpriced)) => "underpriced",
            Self::NotNow(Later::Pool(NotNow::OtherPredicates)) => "other_predicates",
            Self::NotNow(
                Later::Pool(NotNow::InsufficientFunds)
                | Later::Head(Retryable::InsufficientFunds { .. }),
            ) => "insufficient_funds",
            Self::NotNow(Later::Head(_)) => "head",
            Self::NotNow(Later::Stopping) => "stopping",
            Self::NotNow(Later::State) => "state",
            Self::NotNow(Later::HeadMoving) => "head_moving",
            Self::Final(Refused::Pool(Final::ReplaySlotConsumed)) => "slot_consumed",
            Self::Final(Refused::Pool(Final::Expired)) => "expired",
            Self::Final(Refused::Invalid(_)) => "invalid",
        }
    }
}
