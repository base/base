//! Metrics emitted by the lookahead execution stage in the `base_builder` scope.

use std::{fmt, time::Duration};

use crate::{LookaheadBuildPath, LookaheadConsumer, LookaheadDropReason, LookaheadResult};

/// Cause for a build terminating early on the lookahead path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadTruncationCause {
    /// Sealing was requested while accepted transactions remained queued.
    Seal,
    /// The scout exceeded deadline plus stuck grace period and was abandoned.
    Stuck,
    /// The scout ended selection because it reached the per-build deadline drop cap.
    ///
    /// Includes a cap reached on the last available candidate, because the scout does not look for
    /// another one. Excludes a scout that its build had already stopped.
    DropCap,
    /// No worker slot was available below `max_stuck_workers`.
    StuckCap,
    /// The follower detected a divergence from the scout.
    Divergence,
    /// The scout failed due to panic, setup error, or disconnect.
    Failure,
}

impl LookaheadTruncationCause {
    /// Returns the canonical metric label for this truncation cause.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Seal => "seal",
            Self::Stuck => "stuck",
            Self::DropCap => "drop_cap",
            Self::StuckCap => "stuck_cap",
            Self::Divergence => "divergence",
            Self::Failure => "failure",
        }
    }
}

impl fmt::Display for LookaheadTruncationCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Cause for a follower divergence from the scout's accepted stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadDivergenceCause {
    /// The follower parked a transaction the scout accepted.
    Parked,
    /// The follower marked a transaction invalid after the scout accepted it.
    Invalid,
    /// The follower skipped/excluded a transaction the scout accepted.
    Excluded,
    /// Cumulative gas at the same position disagreed between scout and follower.
    GasMismatch,
}

impl LookaheadDivergenceCause {
    /// Returns the canonical metric label for this divergence cause.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parked => "parked",
            Self::Invalid => "invalid",
            Self::Excluded => "excluded",
            Self::GasMismatch => "gas_mismatch",
        }
    }
}

impl fmt::Display for LookaheadDivergenceCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Emits lookahead execution metrics in the `base_builder` namespace.
#[derive(Debug, Default, Clone, Copy)]
pub struct LookaheadMetrics;

impl LookaheadMetrics {
    /// Records `count` observe-mode candidates that exceeded policy limits without being dropped.
    pub fn record_would_drops(&self, count: u64) {
        metrics::counter!("base_builder_lookahead_deadline_would_drop_total").increment(count);
    }

    /// Records an execution cut short because the build ended before its deadline.
    pub fn record_stopped_execution(&self) {
        metrics::counter!("base_builder_lookahead_stopped_executions_total").increment(1);
    }

    /// Records a deadline drop for the given reason.
    pub fn record_drop(&self, reason: LookaheadDropReason) {
        metrics::counter!(
            "base_builder_lookahead_deadline_drops_total",
            "reason" => reason.as_str(),
        )
        .increment(1);
    }

    /// Records how far past the deadline an execution returned.
    pub fn record_overshoot(&self, overshoot: Duration) {
        metrics::histogram!("base_builder_lookahead_deadline_overshoot_seconds")
            .record(overshoot.as_secs_f64());
    }

    /// Records the execution path taken for a build.
    pub fn record_build(&self, path: LookaheadBuildPath) {
        metrics::counter!(
            "base_builder_lookahead_builds_total",
            "path" => path.as_str(),
        )
        .increment(1);
    }

    /// Records gas committed by the follower divided by gas accepted by the scout.
    pub fn record_fill_ratio(&self, ratio: f64) {
        metrics::histogram!("base_builder_lookahead_fill_ratio").record(ratio);
    }

    /// Records a build that terminated before exhausting all scout-accepted transactions.
    pub fn record_truncated(&self, cause: LookaheadTruncationCause) {
        metrics::counter!(
            "base_builder_lookahead_truncated_builds_total",
            "cause" => cause.as_str(),
        )
        .increment(1);
    }

    /// Records total wall-clock time spent running the scout loop.
    pub fn record_scout_duration(&self, duration: Duration) {
        metrics::histogram!("base_builder_lookahead_scout_duration_seconds")
            .record(duration.as_secs_f64());
    }

    /// Records total time the follower waited on an empty channel.
    pub fn record_follower_wait(&self, duration: Duration) {
        metrics::histogram!("base_builder_lookahead_follower_wait_seconds")
            .record(duration.as_secs_f64());
    }

    /// Records follower finish minus scout finish duration.
    pub fn record_lag(&self, duration: Duration) {
        metrics::histogram!("base_builder_lookahead_lag_seconds").record(duration.as_secs_f64());
    }

    /// Records a build where the follower was still waiting when sealing was requested.
    pub fn record_stall(&self) {
        metrics::counter!("base_builder_lookahead_stalls_total").increment(1);
    }

    /// Updates the gauge of currently stuck abandoned scout workers.
    pub fn set_stuck_workers(&self, count: usize) {
        metrics::gauge!("base_builder_lookahead_stuck_workers").set(count as f64);
    }

    /// Records a divergence between scout and follower.
    pub fn record_divergence(&self, cause: LookaheadDivergenceCause) {
        metrics::counter!(
            "base_builder_lookahead_divergences_total",
            "cause" => cause.as_str(),
        )
        .increment(1);
    }

    /// Records a worker failure (panic, setup, or disconnect).
    pub fn record_worker_failure(&self, kind: &str) {
        metrics::counter!(
            "base_builder_lookahead_worker_failures_total",
            "kind" => kind.to_owned(),
        )
        .increment(1);
    }

    /// Updates the gauge indicating whether the circuit breaker is open.
    pub fn set_breaker_open(&self, open: bool) {
        metrics::gauge!("base_builder_lookahead_breaker_open").set(if open { 1.0 } else { 0.0 });
    }

    /// Records a discarded dormancy handle (strict prefix or abandoned scout).
    pub fn record_dormancy_discard(&self) {
        metrics::counter!("base_builder_lookahead_dormancy_discards_total").increment(1);
    }

    /// Records `count` over-deadline drops left in the pool because the follower never confirmed the
    /// state they ran on.
    pub fn record_unconfirmed_drops(&self, count: u64) {
        metrics::counter!("base_builder_lookahead_unconfirmed_drops_total").increment(count);
    }

    /// Records a build that ran without the dormancy index because an earlier scout still held it.
    pub fn record_dormancy_held(&self) {
        metrics::counter!("base_builder_lookahead_dormancy_held_builds_total").increment(1);
    }
}

impl LookaheadConsumer for LookaheadMetrics {
    fn on_result(&self, result: &LookaheadResult) {
        metrics::histogram!(
            "base_builder_lookahead_tx_duration_seconds",
            "disposition" => result.disposition.as_str(),
        )
        .record(result.evm_duration.as_secs_f64());

        if let Some(gas_per_sec) = result.gas_per_second() {
            metrics::histogram!("base_builder_lookahead_tx_gas_per_second").record(gas_per_sec);
        }

        if let Some(reason) = result.disposition.drop_reason() {
            self.record_drop(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, TxHash};

    use super::*;
    use crate::{LookaheadAccessStats, LookaheadDisposition, LookaheadTxStatus};

    #[test]
    fn label_helpers_match_design_names() {
        assert_eq!(LookaheadTruncationCause::Seal.as_str(), "seal");
        assert_eq!(LookaheadTruncationCause::Stuck.as_str(), "stuck");
        assert_eq!(LookaheadTruncationCause::DropCap.as_str(), "drop_cap");
        assert_eq!(LookaheadTruncationCause::StuckCap.as_str(), "stuck_cap");
        assert_eq!(LookaheadTruncationCause::Divergence.as_str(), "divergence");
        assert_eq!(LookaheadTruncationCause::Failure.as_str(), "failure");

        assert_eq!(LookaheadDivergenceCause::Parked.as_str(), "parked");
        assert_eq!(LookaheadDivergenceCause::Invalid.as_str(), "invalid");
        assert_eq!(LookaheadDivergenceCause::Excluded.as_str(), "excluded");
        assert_eq!(LookaheadDivergenceCause::GasMismatch.as_str(), "gas_mismatch");
    }

    #[test]
    fn consumer_emits_without_recorder_installed() {
        let metrics = LookaheadMetrics;
        let result = LookaheadResult {
            tx_hash: TxHash::ZERO,
            sender: Address::ZERO,
            nonce: 0,
            position: None,
            evm_duration: Duration::from_millis(10),
            total_duration: Duration::from_millis(11),
            gas_limit: 50_000,
            gas_used: 21_000,
            cumulative_gas_used: 21_000,
            cumulative_da_bytes: 120,
            status: LookaheadTxStatus::Halt,
            log_count: 0,
            access_stats: LookaheadAccessStats::default(),
            interrupted: true,
            disposition: LookaheadDisposition::Dropped(LookaheadDropReason::Interrupted),
        };
        metrics.on_result(&result);
        metrics.record_would_drops(2);
        metrics.record_stopped_execution();
        metrics.record_build(LookaheadBuildPath::Lookahead);
        metrics.record_truncated(LookaheadTruncationCause::DropCap);
        metrics.record_divergence(LookaheadDivergenceCause::GasMismatch);
        metrics.set_stuck_workers(0);
        metrics.set_breaker_open(false);
    }
}
