//! The answer to a submitted transaction.

use base_mempool::{Admission, PoolRefusal};
use base_mempool_check::{CheckError, CheckRefusal, StateError};

/// What happened to a submitted transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The pool holds it: admitted now, or already held with the same predicates.
    Held,
    /// The check or the pool refused it, for the cause given.
    Refused(Refusal),
    /// No decision was taken on this submission: see [`Failure`]. It says nothing of whether the
    /// pool holds the transaction, which another submission of the same bytes may have added.
    Failed(Failure),
}

/// Why a transaction was refused: the rule it broke, from the check or from the pool, at the
/// pool's head.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The check refused it.
    #[error(transparent)]
    Check(CheckRefusal),
    /// The pool refused it.
    #[error(transparent)]
    Pool(PoolRefusal),
}

/// Why no decision was taken on a submission. None says anything about the transaction itself,
/// and sending the same bytes again is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Failure {
    /// The pool is stopping.
    #[error("the mempool is stopping")]
    Stopping,
    /// Reading state for the check failed.
    #[error("reading state for the check failed")]
    StateUnavailable,
    /// The pool's head moved under every check of it.
    #[error("the chain moved under every check")]
    HeadMoving,
    /// The check panicked on it. The panic fails only this submission instead of stopping the
    /// mempool's threads. It is no refusal: another replica, at another head or state, may
    /// decide.
    #[error("the check failed on an internal error")]
    CheckPanicked,
}

impl Verdict {
    /// The verdict for a pool admission, or `None` for [`Admission::Stale`], which the check
    /// workers answer by rechecking.
    pub const fn of(admission: Admission) -> Option<Self> {
        match admission {
            Admission::Held => Some(Self::Held),
            Admission::Refused(why) => Some(Self::Refused(Refusal::Pool(why))),
            Admission::Stale => None,
        }
    }

    /// Its kind, for metrics and logs that count verdicts: `held`, the refusal's kind
    /// ([`Refusal::label`]) or the failure's ([`Failure::label`]).
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Refused(why) => why.label(),
            Self::Failed(why) => why.label(),
        }
    }
}

impl Refusal {
    /// Its kind, a low-cardinality label: one per pool refusal, `nonce_too_low` and
    /// `insufficient_funds` for both the check and the pool, `invalid` for any other refusal of
    /// the check.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Pool(PoolRefusal::OtherPredicates) => "other_predicates",
            Self::Pool(PoolRefusal::ReplaySlotConsumed { .. })
            | Self::Check(CheckRefusal::NonceTooLow { .. }) => "nonce_too_low",
            Self::Pool(PoolRefusal::Expired(_)) => "expired",
            Self::Pool(PoolRefusal::InsufficientFunds { .. })
            | Self::Check(CheckRefusal::InsufficientFunds { .. }) => "insufficient_funds",
            Self::Pool(PoolRefusal::ReplacementUnderpriced { .. }) => "underpriced",
            Self::Pool(PoolRefusal::AccountFull { .. }) => "account_full",
            Self::Pool(PoolRefusal::PoolFull { .. }) => "pool_full",
            Self::Check(_) => "invalid",
        }
    }
}

impl Failure {
    /// Its kind, a low-cardinality label.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Stopping => "stopping",
            Self::StateUnavailable => "state_unavailable",
            Self::HeadMoving => "head_moving",
            Self::CheckPanicked => "internal",
        }
    }
}

/// Why a check worker produced no checked transaction: the check refused it, the state it read
/// failed, or the check panicked. Only the first is about the transaction.
#[derive(Debug, thiserror::Error)]
pub enum Unchecked {
    /// The check refused it.
    #[error(transparent)]
    Refused(#[from] CheckRefusal),
    /// A state read failed.
    #[error(transparent)]
    State(#[from] StateError),
    /// The check panicked on it.
    #[error("the check panicked")]
    Panicked,
}

impl From<CheckError> for Unchecked {
    fn from(error: CheckError) -> Self {
        match error {
            CheckError::Refused(why) => Self::Refused(why),
            CheckError::State(error) => Self::State(error),
        }
    }
}

impl From<Unchecked> for Verdict {
    fn from(unchecked: Unchecked) -> Self {
        match unchecked {
            Unchecked::Refused(why) => Self::Refused(Refusal::Check(why)),
            Unchecked::State(_) => Self::Failed(Failure::StateUnavailable),
            Unchecked::Panicked => Self::Failed(Failure::CheckPanicked),
        }
    }
}
