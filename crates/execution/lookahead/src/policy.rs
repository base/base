//! Policy trait and default accept-all implementation for lookahead execution.

use std::{fmt, time::Duration};

use alloy_primitives::{Address, TxHash};

use crate::{LookaheadDisposition, LookaheadDropReason, LookaheadResult};

/// Execution limits returned by a [`LookaheadPolicy`] before executing a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LookaheadLimits {
    /// Per-transaction wall-clock execution deadline, or `None` when disabled.
    pub deadline: Option<Duration>,
    /// Whether the worker EVM should arm the interrupting inspector for this candidate.
    pub interruptible: bool,
}

impl LookaheadLimits {
    /// Returns limits with no deadline and no interruption.
    pub const fn unlimited() -> Self {
        Self { deadline: None, interruptible: false }
    }

    /// Returns limits carrying the given deadline and interruption flag.
    pub const fn with_deadline(deadline: Duration, interruptible: bool) -> Self {
        Self { deadline: Some(deadline), interruptible }
    }
}

impl Default for LookaheadLimits {
    fn default() -> Self {
        Self::unlimited()
    }
}

/// Decision produced by a [`LookaheadPolicy`] after executing a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadVerdict {
    /// Accept the candidate and forward it to downstream consumers.
    Accept,
    /// Drop the candidate and do not commit it.
    Drop(LookaheadDropReason),
}

impl LookaheadVerdict {
    /// Returns `true` when the verdict accepts the candidate.
    pub const fn is_accept(self) -> bool {
        matches!(self, Self::Accept)
    }

    /// Returns the drop reason when the verdict rejects the candidate.
    pub const fn drop_reason(self) -> Option<LookaheadDropReason> {
        match self {
            Self::Accept => None,
            Self::Drop(reason) => Some(reason),
        }
    }

    /// Converts this verdict into the corresponding [`LookaheadDisposition`].
    pub const fn disposition(self) -> LookaheadDisposition {
        match self {
            Self::Accept => LookaheadDisposition::Accepted,
            Self::Drop(reason) => LookaheadDisposition::Dropped(reason),
        }
    }
}

/// Policy controlling per-candidate execution limits and acceptance decisions on the scout.
#[cfg_attr(test, mockall::automock)]
pub trait LookaheadPolicy: fmt::Debug + Send + Sync {
    /// Returns the limits to arm before executing the candidate transaction.
    fn before_execute(&self, tx_hash: TxHash, sender: Address, gas_limit: u64) -> LookaheadLimits;

    /// Evaluates an executed candidate result and decides whether to accept or drop it.
    fn evaluate(&self, result: &LookaheadResult) -> LookaheadVerdict;

    /// Returns `true` when this policy requires storage slot read/write statistics.
    fn wants_storage_slot_stats(&self) -> bool {
        false
    }
}

/// Policy that imposes no deadline and accepts every executed candidate.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AcceptAllPolicy;

impl LookaheadPolicy for AcceptAllPolicy {
    fn before_execute(
        &self,
        _tx_hash: TxHash,
        _sender: Address,
        _gas_limit: u64,
    ) -> LookaheadLimits {
        LookaheadLimits::unlimited()
    }

    fn evaluate(&self, _result: &LookaheadResult) -> LookaheadVerdict {
        LookaheadVerdict::Accept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LookaheadAccessStats, LookaheadTxStatus};

    fn sample_result() -> LookaheadResult {
        LookaheadResult {
            tx_hash: TxHash::ZERO,
            sender: Address::ZERO,
            nonce: 0,
            position: Some(0),
            evm_duration: Duration::from_millis(5),
            total_duration: Duration::from_millis(6),
            gas_limit: 50_000,
            gas_used: 21_000,
            cumulative_gas_used: 21_000,
            cumulative_da_bytes: 128,
            status: LookaheadTxStatus::Success,
            log_count: 0,
            access_stats: LookaheadAccessStats::default(),
            interrupted: false,
            disposition: LookaheadDisposition::Accepted,
        }
    }

    #[test]
    fn accept_all_policy_is_unlimited_and_accepts() {
        let policy = AcceptAllPolicy;
        assert_eq!(
            policy.before_execute(TxHash::ZERO, Address::ZERO, 100_000),
            LookaheadLimits::unlimited(),
        );
        assert!(!policy.wants_storage_slot_stats());

        let verdict = policy.evaluate(&sample_result());
        assert_eq!(verdict, LookaheadVerdict::Accept);
        assert!(verdict.is_accept());
        assert_eq!(verdict.drop_reason(), None);
        assert_eq!(verdict.disposition(), LookaheadDisposition::Accepted);
    }

    #[test]
    fn drop_verdict_converts_to_dropped_disposition() {
        let verdict = LookaheadVerdict::Drop(LookaheadDropReason::Overran);
        assert!(!verdict.is_accept());
        assert_eq!(verdict.drop_reason(), Some(LookaheadDropReason::Overran));
        assert_eq!(
            verdict.disposition(),
            LookaheadDisposition::Dropped(LookaheadDropReason::Overran),
        );
    }

    #[test]
    fn policy_trait_supports_automock() {
        let mut mock = MockLookaheadPolicy::new();
        let limits = LookaheadLimits::with_deadline(Duration::from_millis(50), true);
        mock.expect_before_execute().returning(move |_, _, _| limits);
        mock.expect_evaluate().returning(|_| LookaheadVerdict::Accept);

        assert_eq!(mock.before_execute(TxHash::ZERO, Address::ZERO, 21_000), limits);
        assert_eq!(mock.evaluate(&sample_result()), LookaheadVerdict::Accept);
    }
}
