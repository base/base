//! Per-candidate lookahead execution outcomes.

use std::{fmt, time::Duration};

use alloy_primitives::{Address, TxHash};

/// Execution status of a single candidate transaction on the lookahead worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadTxStatus {
    /// Transaction executed without reverting or halting.
    Success,
    /// Transaction reverted explicitly.
    Revert,
    /// Transaction halted abnormally or was interrupted.
    Halt,
}

/// Reason a lookahead policy dropped a candidate transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadDropReason {
    /// Execution was interrupted before completion when the deadline elapsed.
    Interrupted,
    /// Execution completed after exceeding the configured deadline.
    Overran,
    /// Execution exceeded the deadline plus stuck grace period and the worker was abandoned.
    Stuck,
}

impl LookaheadDropReason {
    /// Returns the canonical metric label for this drop reason.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::Overran => "overran",
            Self::Stuck => "stuck",
        }
    }
}

impl fmt::Display for LookaheadDropReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Final disposition assigned to an executed candidate transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadDisposition {
    /// Candidate was accepted and forwarded to consumers.
    Accepted,
    /// Candidate was dropped by policy for the given reason.
    Dropped(LookaheadDropReason),
}

impl LookaheadDisposition {
    /// Returns `true` when the candidate was accepted.
    pub const fn is_accepted(self) -> bool {
        matches!(self, Self::Accepted)
    }

    /// Returns the drop reason when the candidate was dropped.
    pub const fn drop_reason(self) -> Option<LookaheadDropReason> {
        match self {
            Self::Accepted => None,
            Self::Dropped(reason) => Some(reason),
        }
    }

    /// Returns the canonical metric label for this disposition.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Dropped(reason) => reason.as_str(),
        }
    }
}

impl fmt::Display for LookaheadDisposition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// State-access counts observed during lookahead execution of a candidate.
///
/// Account touch counts are collected directly from the execution result. Storage slot counts
/// require walking the touched state and are populated only when requested by a policy or
/// consumer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LookaheadAccessStats {
    /// Number of accounts touched by execution.
    pub accounts_touched: u64,
    /// Number of storage slots read, if requested.
    pub storage_slots_read: Option<u64>,
    /// Number of storage slots written, if requested.
    pub storage_slots_written: Option<u64>,
}

/// Outcome produced for each candidate transaction executed by the lookahead worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookaheadResult {
    /// Transaction hash.
    pub tx_hash: TxHash,
    /// Transaction sender address.
    pub sender: Address,
    /// Transaction nonce.
    pub nonce: u64,
    /// Zero-based position among accepted pool transactions committed on the scout, or `None`
    /// when not committed (dropped or rejected by the commit condition).
    pub position: Option<u64>,
    /// Wall-clock duration spent inside EVM execution.
    pub evm_duration: Duration,
    /// Total wall-clock duration including scout-side commit work.
    pub total_duration: Duration,
    /// Transaction gas limit.
    pub gas_limit: u64,
    /// Gas used by the transaction.
    pub gas_used: u64,
    /// Cumulative gas used relative to the builder's configured baseline after this transaction
    /// if accepted (`(0, 0)` baseline tracks pool-only totals).
    pub cumulative_gas_used: u64,
    /// Cumulative DA bytes relative to the builder's configured baseline after this transaction
    /// if accepted (`(0, 0)` baseline tracks pool-only totals).
    pub cumulative_da_bytes: u64,
    /// High-level execution status.
    pub status: LookaheadTxStatus,
    /// Number of logs emitted by the transaction.
    pub log_count: u64,
    /// State-access statistics collected during execution.
    pub access_stats: LookaheadAccessStats,
    /// Whether execution was interrupted by the worker inspector, regardless of disposition.
    /// In observe mode an interrupted execution may still carry [`LookaheadDisposition::Accepted`].
    pub interrupted: bool,
    /// Authoritative disposition assigned to the transaction.
    /// In observe mode a would-drop candidate remains [`LookaheadDisposition::Accepted`].
    pub disposition: LookaheadDisposition,
}

impl LookaheadResult {
    /// Returns `true` when the transaction was accepted.
    pub const fn is_accepted(&self) -> bool {
        self.disposition.is_accepted()
    }

    /// Returns `true` when the transaction was dropped by policy.
    pub const fn is_dropped(&self) -> bool {
        !self.disposition.is_accepted()
    }

    /// Returns the drop reason when [`Self::disposition`] is [`LookaheadDisposition::Dropped`].
    pub const fn drop_reason(&self) -> Option<LookaheadDropReason> {
        self.disposition.drop_reason()
    }

    /// Computes gas executed per second of EVM time, or `None` if duration is zero.
    pub fn gas_per_second(&self) -> Option<f64> {
        let secs = self.evm_duration.as_secs_f64();
        if secs == 0.0 {
            return None;
        }
        Some(self.gas_used as f64 / secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_result(evm_duration: Duration, gas_used: u64) -> LookaheadResult {
        LookaheadResult {
            tx_hash: TxHash::ZERO,
            sender: Address::ZERO,
            nonce: 0,
            position: Some(0),
            evm_duration,
            total_duration: evm_duration,
            gas_limit: 21_000,
            gas_used,
            cumulative_gas_used: gas_used,
            cumulative_da_bytes: 100,
            status: LookaheadTxStatus::Success,
            log_count: 0,
            access_stats: LookaheadAccessStats::default(),
            interrupted: false,
            disposition: LookaheadDisposition::Accepted,
        }
    }

    #[test]
    fn disposition_labels_and_helpers() {
        assert!(LookaheadDisposition::Accepted.is_accepted());
        assert_eq!(LookaheadDisposition::Accepted.drop_reason(), None);
        assert_eq!(LookaheadDisposition::Accepted.as_str(), "accepted");

        let dropped = LookaheadDisposition::Dropped(LookaheadDropReason::Interrupted);
        assert!(!dropped.is_accepted());
        assert_eq!(dropped.drop_reason(), Some(LookaheadDropReason::Interrupted));
        assert_eq!(dropped.to_string(), "interrupted");
        assert_eq!(LookaheadDropReason::Overran.as_str(), "overran");
        assert_eq!(LookaheadDropReason::Stuck.as_str(), "stuck");
    }

    #[test]
    fn gas_per_second_handles_zero_and_positive_durations() {
        assert_eq!(sample_result(Duration::ZERO, 21_000).gas_per_second(), None);
        let rate = sample_result(Duration::from_millis(2), 100_000).gas_per_second().unwrap();
        assert!((rate - 50_000_000.0).abs() < 1.0);
    }
}
