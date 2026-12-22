//! Circuit breaker controlling automatic fallback from lookahead to direct mode.

use std::fmt;

/// Worker failure categories that count toward opening [`LookaheadBreaker`].
///
/// Stalls, stuck workers, and deadline drops are intentionally excluded because lookahead exists
/// to contain them; falling back to direct mode on those conditions would move slow execution back
/// onto the build thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadFailureKind {
    /// The scout job panicked.
    Panic,
    /// Scout setup failed before executing candidates.
    Setup,
    /// The scout channel closed without returning a summary.
    Disconnected,
    /// The follower observed a state divergence against the scout.
    Divergence,
    /// Scout execution failed after setup (for example during pre-execution or selection).
    Execution,
}

impl LookaheadFailureKind {
    /// Returns the canonical metric label for this failure kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Panic => "panic",
            Self::Setup => "setup",
            Self::Disconnected => "disconnected",
            Self::Divergence => "divergence",
            Self::Execution => "execution",
        }
    }
}

impl fmt::Display for LookaheadFailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Decision returned by [`LookaheadBreaker::acquire`] at the start of a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadBreakerDecision {
    /// Breaker is closed; run lookahead normally.
    Allow,
    /// Breaker is open (or a probe is already in flight); run direct mode.
    SkipBreakerOpen,
    /// Cooloff has elapsed; allow this build as a single probe run.
    Probe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakerState {
    Closed,
    Open { remaining_builds: u64 },
    HalfOpen,
}

/// Circuit breaker that opens after repeated worker failures and retries after a cooloff period.
#[derive(Debug, Clone)]
pub struct LookaheadBreaker {
    failure_threshold: usize,
    cooloff_builds: u64,
    consecutive_failures: usize,
    state: BreakerState,
}

impl LookaheadBreaker {
    /// Creates a closed breaker that opens after `failure_threshold` consecutive failures and
    /// cools off for `cooloff_builds` direct-mode builds before allowing one probe.
    ///
    /// A zero failure threshold is clamped to `1`.
    pub const fn new(failure_threshold: usize, cooloff_builds: u64) -> Self {
        Self {
            failure_threshold: if failure_threshold == 0 { 1 } else { failure_threshold },
            cooloff_builds,
            consecutive_failures: 0,
            state: BreakerState::Closed,
        }
    }

    /// Evaluates whether the next build may run on the lookahead path.
    pub const fn acquire(&mut self) -> LookaheadBreakerDecision {
        match self.state {
            BreakerState::Closed => LookaheadBreakerDecision::Allow,
            BreakerState::Open { remaining_builds } => {
                if remaining_builds == 0 {
                    self.state = BreakerState::HalfOpen;
                    LookaheadBreakerDecision::Probe
                } else {
                    self.state = BreakerState::Open { remaining_builds: remaining_builds - 1 };
                    LookaheadBreakerDecision::SkipBreakerOpen
                }
            }
            BreakerState::HalfOpen => LookaheadBreakerDecision::SkipBreakerOpen,
        }
    }

    /// Records a healthy lookahead build, resetting failure count and closing the breaker.
    pub const fn record_success(&mut self) {
        match self.state {
            BreakerState::Closed | BreakerState::HalfOpen => {
                self.consecutive_failures = 0;
                self.state = BreakerState::Closed;
            }
            BreakerState::Open { .. } => {}
        }
    }

    /// Records a worker failure.
    ///
    /// Returns `true` if this call opened (or re-opened) the breaker.
    pub const fn record_failure(&mut self, _kind: LookaheadFailureKind) -> bool {
        match self.state {
            BreakerState::HalfOpen => {
                self.state = BreakerState::Open { remaining_builds: self.cooloff_builds };
                true
            }
            BreakerState::Closed => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= self.failure_threshold {
                    self.state = BreakerState::Open { remaining_builds: self.cooloff_builds };
                    true
                } else {
                    false
                }
            }
            BreakerState::Open { .. } => false,
        }
    }

    /// Returns a `HalfOpen` probe to `Open` with zero cooloff when a build ends inconclusively
    /// (for example due to a stuck worker or drop cap) without a breaker-eligible failure.
    pub const fn cancel_probe(&mut self) {
        if matches!(self.state, BreakerState::HalfOpen) {
            self.state = BreakerState::Open { remaining_builds: 0 };
        }
    }

    /// Returns `true` while the breaker is open or awaiting a probe outcome.
    pub const fn is_open(&self) -> bool {
        !matches!(self.state, BreakerState::Closed)
    }

    /// Returns the number of consecutive failures recorded while closed.
    pub const fn consecutive_failures(&self) -> usize {
        self.consecutive_failures
    }

    /// Returns remaining direct-mode cooloff builds when open, or `0` otherwise.
    pub const fn remaining_cooloff_builds(&self) -> u64 {
        match self.state {
            BreakerState::Open { remaining_builds } => remaining_builds,
            BreakerState::Closed | BreakerState::HalfOpen => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trips_after_threshold_cools_off_and_recovers_on_probe_success() {
        let mut breaker = LookaheadBreaker::new(3, 2);
        assert_eq!(breaker.acquire(), LookaheadBreakerDecision::Allow);
        assert!(!breaker.is_open());

        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert!(!breaker.record_failure(LookaheadFailureKind::Disconnected));
        assert!(breaker.record_failure(LookaheadFailureKind::Divergence));
        assert!(breaker.is_open());
        assert_eq!(breaker.remaining_cooloff_builds(), 2);

        assert_eq!(breaker.acquire(), LookaheadBreakerDecision::SkipBreakerOpen);
        assert_eq!(breaker.acquire(), LookaheadBreakerDecision::SkipBreakerOpen);
        assert_eq!(breaker.acquire(), LookaheadBreakerDecision::Probe);
        // Only one probe runs concurrently.
        assert_eq!(breaker.acquire(), LookaheadBreakerDecision::SkipBreakerOpen);

        breaker.record_success();
        assert!(!breaker.is_open());
        assert_eq!(breaker.consecutive_failures(), 0);
        assert_eq!(breaker.acquire(), LookaheadBreakerDecision::Allow);
    }

    #[test]
    fn failed_probe_reopens_for_full_cooloff() {
        let mut breaker = LookaheadBreaker::new(1, 3);
        assert!(breaker.record_failure(LookaheadFailureKind::Panic));

        for _ in 0..3 {
            assert_eq!(breaker.acquire(), LookaheadBreakerDecision::SkipBreakerOpen);
        }
        assert_eq!(breaker.acquire(), LookaheadBreakerDecision::Probe);

        assert!(breaker.record_failure(LookaheadFailureKind::Setup));
        assert!(breaker.is_open());
        assert_eq!(breaker.remaining_cooloff_builds(), 3);
    }

    #[test]
    fn success_resets_partial_failure_count() {
        let mut breaker = LookaheadBreaker::new(3, 5);
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert_eq!(breaker.consecutive_failures(), 2);

        breaker.record_success();
        assert_eq!(breaker.consecutive_failures(), 0);
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert!(!breaker.is_open());
    }
}
