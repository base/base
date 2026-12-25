//! Per-transaction wall-clock deadline policy for lookahead execution.

use std::time::Duration;

use alloy_primitives::{Address, TxHash};

use crate::{
    LookaheadConfig, LookaheadDropReason, LookaheadLimits, LookaheadPolicy, LookaheadResult,
    LookaheadVerdict,
};

/// Enforces a per-transaction wall-clock execution deadline on lookahead candidates.
///
/// A zero deadline disables the policy: `before_execute` returns unlimited limits and
/// `evaluate` accepts every result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeadlinePolicy {
    deadline: Duration,
    min_gas_limit: u64,
}

impl DeadlinePolicy {
    /// Creates a new deadline policy.
    ///
    /// Candidates whose gas limit is at least `min_gas_limit` are marked interruptible so the
    /// worker EVM arms the interrupting inspector.
    pub const fn new(deadline: Duration, min_gas_limit: u64) -> Self {
        Self { deadline, min_gas_limit }
    }

    /// Constructs a deadline policy from a [`LookaheadConfig`].
    pub const fn from_config(config: &LookaheadConfig) -> Self {
        Self::new(config.deadline, config.deadline_min_gas_limit)
    }

    /// Returns the configured per-transaction deadline.
    pub const fn deadline(&self) -> Duration {
        self.deadline
    }

    /// Returns the minimum gas limit required to mark a candidate interruptible.
    pub const fn min_gas_limit(&self) -> u64 {
        self.min_gas_limit
    }

    /// Returns `true` when the deadline is non-zero.
    pub const fn is_enabled(&self) -> bool {
        !self.deadline.is_zero()
    }
}

impl LookaheadPolicy for DeadlinePolicy {
    fn before_execute(
        &self,
        _tx_hash: TxHash,
        _sender: Address,
        gas_limit: u64,
    ) -> LookaheadLimits {
        if !self.is_enabled() {
            return LookaheadLimits::unlimited();
        }
        LookaheadLimits::with_deadline(self.deadline, gas_limit >= self.min_gas_limit)
    }

    fn evaluate(&self, result: &LookaheadResult) -> LookaheadVerdict {
        if !self.is_enabled() {
            return LookaheadVerdict::Accept;
        }
        if result.interrupted {
            return LookaheadVerdict::Drop(LookaheadDropReason::Interrupted);
        }
        if result.evm_duration > self.deadline {
            return LookaheadVerdict::Drop(LookaheadDropReason::Overran);
        }
        LookaheadVerdict::Accept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LookaheadAccessStats, LookaheadDisposition, LookaheadTxStatus};

    fn sample_result(evm_duration: Duration, interrupted: bool) -> LookaheadResult {
        LookaheadResult {
            tx_hash: TxHash::ZERO,
            sender: Address::ZERO,
            nonce: 0,
            position: None,
            evm_duration,
            total_duration: evm_duration,
            gas_limit: 1_000_000,
            gas_used: 21_000,
            cumulative_gas_used: 21_000,
            cumulative_da_bytes: 100,
            status: LookaheadTxStatus::Success,
            log_count: 0,
            access_stats: LookaheadAccessStats::default(),
            disposition: LookaheadDisposition::Accepted,
            interrupted,
        }
    }

    #[test]
    fn accepts_at_or_under_deadline() {
        let policy = DeadlinePolicy::new(Duration::from_millis(50), 0);
        assert_eq!(
            policy.evaluate(&sample_result(Duration::from_millis(49), false)),
            LookaheadVerdict::Accept,
        );
        assert_eq!(
            policy.evaluate(&sample_result(Duration::from_millis(50), false)),
            LookaheadVerdict::Accept,
        );
    }

    #[test]
    fn drops_over_deadline() {
        let policy = DeadlinePolicy::new(Duration::from_millis(50), 0);
        assert_eq!(
            policy.evaluate(&sample_result(Duration::from_millis(51), false)),
            LookaheadVerdict::Drop(LookaheadDropReason::Overran),
        );
    }

    #[test]
    fn drops_interrupted_even_under_deadline() {
        let policy = DeadlinePolicy::new(Duration::from_millis(50), 0);
        assert_eq!(
            policy.evaluate(&sample_result(Duration::from_millis(5), true)),
            LookaheadVerdict::Drop(LookaheadDropReason::Interrupted),
        );
    }

    #[test]
    fn zero_deadline_disables_policy() {
        let policy = DeadlinePolicy::new(Duration::ZERO, 0);
        assert!(!policy.is_enabled());
        assert_eq!(
            policy.before_execute(TxHash::ZERO, Address::ZERO, u64::MAX),
            LookaheadLimits::unlimited(),
        );
        assert_eq!(
            policy.evaluate(&sample_result(Duration::from_secs(10), true)),
            LookaheadVerdict::Accept,
        );
        assert_eq!(
            policy.evaluate(&sample_result(Duration::from_secs(10), false)),
            LookaheadVerdict::Accept,
        );
    }

    #[test]
    fn min_gas_limit_controls_interruptibility_only() {
        let config = LookaheadConfig {
            deadline: Duration::from_millis(25),
            deadline_min_gas_limit: 500_000,
            ..LookaheadConfig::default()
        };
        let policy = DeadlinePolicy::from_config(&config);
        assert_eq!(
            policy.before_execute(TxHash::ZERO, Address::ZERO, 499_999),
            LookaheadLimits::with_deadline(Duration::from_millis(25), false),
        );
        assert_eq!(
            policy.before_execute(TxHash::ZERO, Address::ZERO, 500_000),
            LookaheadLimits::with_deadline(Duration::from_millis(25), true),
        );
    }
}
