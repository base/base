//! The answer to a submitted transaction.

use base_mempool::{Admission, Final, NotNow};
use base_mempool_check::{CheckFinal, CheckNotNow};

/// What happened to a submitted transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The pool holds it.
    Held,
    /// Refused for now; the same bytes may be accepted later.
    NotNow(NotNowReason),
    /// Refused for good.
    Final(FinalReason),
}

/// Why a transaction is refused for now.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotNowReason {
    /// The pool refused it for now.
    #[error(transparent)]
    Pool(NotNow),
    /// The check refused it for now: the rules of the next block refuse it, and a later head
    /// may accept it.
    #[error(transparent)]
    Check(CheckNotNow),
    /// The pool is stopping.
    #[error("the mempool is stopping")]
    Stopping,
    /// Reading state for the check failed.
    #[error("reading state failed")]
    State,
    /// The pool's head moved under every check of it.
    #[error("the chain moved under every check")]
    HeadMoving,
    /// The check queue holds [`crate::CheckQueue::MAX_SUBMIT_BYTES`] of submissions already.
    #[error("the mempool check queue is full")]
    Busy,
}

/// Why a transaction is refused for good.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FinalReason {
    /// The pool refused it for good.
    #[error(transparent)]
    Pool(Final),
    /// The check refused it for good.
    #[error(transparent)]
    Check(CheckFinal),
}

impl Verdict {
    /// The verdict for a pool admission, or `None` for [`Admission::Stale`], which the check
    /// workers answer by rechecking.
    pub const fn of(admission: Admission) -> Option<Self> {
        match admission {
            Admission::Held => Some(Self::Held),
            Admission::NotNow(why) => Some(Self::NotNow(NotNowReason::Pool(why))),
            Admission::Final(why) => Some(Self::Final(FinalReason::Pool(why))),
            Admission::Stale => None,
        }
    }

    /// Its kind, for logs that count verdicts: the variant, and for a refusal by the pool or
    /// the check, the reason.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::NotNow(NotNowReason::Pool(NotNow::AccountFull)) => "account_full",
            Self::NotNow(NotNowReason::Pool(NotNow::PoolFull { .. })) => "pool_full",
            Self::NotNow(NotNowReason::Pool(NotNow::Underpriced)) => "underpriced",
            Self::NotNow(NotNowReason::Pool(NotNow::OtherPredicates)) => "other_predicates",
            Self::NotNow(
                NotNowReason::Pool(NotNow::InsufficientFunds)
                | NotNowReason::Check(CheckNotNow::InsufficientFunds { .. }),
            ) => "insufficient_funds",
            Self::NotNow(NotNowReason::Check(_)) => "check",
            Self::NotNow(NotNowReason::Stopping) => "stopping",
            Self::NotNow(NotNowReason::State) => "state",
            Self::NotNow(NotNowReason::HeadMoving) => "head_moving",
            Self::NotNow(NotNowReason::Busy) => "busy",
            Self::Final(FinalReason::Pool(Final::ReplaySlotConsumed)) => "slot_consumed",
            Self::Final(FinalReason::Pool(Final::Expired)) => "expired",
            Self::Final(FinalReason::Check(CheckFinal::Internal)) => "internal",
            Self::Final(FinalReason::Check(_)) => "invalid",
        }
    }
}
