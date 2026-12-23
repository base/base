//! Circuit breaker controlling automatic fallback from lookahead to direct mode.

use std::{collections::VecDeque, fmt};

/// Default rolling build-window size for [`LookaheadBreaker`].
pub const DEFAULT_BREAKER_WINDOW_BUILDS: usize = 100;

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

/// Permit returned by [`LookaheadBreaker::acquire`] tying a build outcome to its admission epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LookaheadBreakerPermit {
    /// Decision allowing or skipping lookahead for this build.
    pub decision: LookaheadBreakerDecision,
    /// Admission epoch used to ignore stale outcomes after state transitions.
    pub epoch: u64,
}

/// Internal state machine phase of [`LookaheadBreaker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    /// Breaker is closed and counting failures in the rolling window.
    Closed,
    /// Breaker is open and skipping lookahead for `remaining_builds` more builds.
    Open {
        /// Direct-mode builds remaining before a single probe is allowed.
        remaining_builds: u64,
    },
    /// Cooloff elapsed and a single probe build is in flight.
    HalfOpen,
}

/// Circuit breaker that opens after repeated worker failures within a rolling window and retries
/// after a cooloff period.
#[derive(Debug, Clone)]
pub struct LookaheadBreaker {
    failure_threshold: usize,
    window_builds: usize,
    cooloff_builds: u64,
    window: VecDeque<bool>,
    window_failures: usize,
    epoch: u64,
    state: BreakerState,
}

impl LookaheadBreaker {
    /// Creates a closed breaker that opens after `failure_threshold` failures within the default
    /// rolling window ([`DEFAULT_BREAKER_WINDOW_BUILDS`]) and cools off for `cooloff_builds`
    /// direct-mode builds before allowing one probe.
    ///
    /// A zero failure threshold is clamped to `1`.
    pub fn new(failure_threshold: usize, cooloff_builds: u64) -> Self {
        Self::with_window(failure_threshold, DEFAULT_BREAKER_WINDOW_BUILDS, cooloff_builds)
    }

    /// Creates a closed breaker with an explicit rolling window size in builds.
    ///
    /// Zero failure thresholds are clamped to `1`, and window sizes smaller than the threshold are
    /// raised to `failure_threshold`.
    pub fn with_window(
        failure_threshold: usize,
        window_builds: usize,
        cooloff_builds: u64,
    ) -> Self {
        let failure_threshold = failure_threshold.max(1);
        let window_builds = window_builds.max(failure_threshold);
        Self {
            failure_threshold,
            window_builds,
            cooloff_builds,
            window: VecDeque::with_capacity(window_builds),
            window_failures: 0,
            epoch: 0,
            state: BreakerState::Closed,
        }
    }

    /// Evaluates whether the next build may run on the lookahead path and returns an admission
    /// permit carrying the current epoch.
    pub const fn acquire(&mut self) -> LookaheadBreakerPermit {
        let decision = match self.state {
            BreakerState::Closed => LookaheadBreakerDecision::Allow,
            BreakerState::Open { remaining_builds } => {
                if remaining_builds == 0 {
                    self.state = BreakerState::HalfOpen;
                    self.epoch = self.epoch.wrapping_add(1);
                    LookaheadBreakerDecision::Probe
                } else {
                    self.state = BreakerState::Open { remaining_builds: remaining_builds - 1 };
                    LookaheadBreakerDecision::SkipBreakerOpen
                }
            }
            BreakerState::HalfOpen => LookaheadBreakerDecision::SkipBreakerOpen,
        };
        LookaheadBreakerPermit { decision, epoch: self.epoch }
    }

    /// Records a healthy lookahead build for the given admission `epoch`.
    ///
    /// Outcomes from an earlier epoch (such as a build admitted before `HalfOpen`) are ignored.
    pub fn record_success(&mut self, epoch: u64) {
        if epoch != self.epoch {
            return;
        }
        match self.state {
            BreakerState::Closed => self.push_outcome(false),
            BreakerState::HalfOpen => {
                self.window.clear();
                self.window_failures = 0;
                self.state = BreakerState::Closed;
                self.epoch = self.epoch.wrapping_add(1);
            }
            BreakerState::Open { .. } => {}
        }
    }

    /// Records a worker failure against the current state, whenever its build was admitted.
    ///
    /// Counts the failure when `Closed` and re-opens for a full cooloff when `HalfOpen`. When `Open`,
    /// a running cooloff is left alone, but one that has run out starts again. Otherwise a scout
    /// that fails after each early-sealed probe would be probed again by every build.
    ///
    /// A failure has no admission epoch because builds overlap: another build can move the breaker
    /// to a new epoch before a failing scout returns, and that failure must still count. Returns
    /// `true` if this call started a cooloff.
    pub fn record_failure(&mut self, _kind: LookaheadFailureKind) -> bool {
        match self.state {
            BreakerState::HalfOpen => {
                self.state = BreakerState::Open { remaining_builds: self.cooloff_builds };
                self.epoch = self.epoch.wrapping_add(1);
                true
            }
            BreakerState::Closed => {
                self.push_outcome(true);
                if self.window_failures >= self.failure_threshold {
                    self.window.clear();
                    self.window_failures = 0;
                    self.state = BreakerState::Open { remaining_builds: self.cooloff_builds };
                    self.epoch = self.epoch.wrapping_add(1);
                    true
                } else {
                    false
                }
            }
            BreakerState::Open { remaining_builds: 0 } if self.cooloff_builds > 0 => {
                self.state = BreakerState::Open { remaining_builds: self.cooloff_builds };
                true
            }
            BreakerState::Open { .. } => false,
        }
    }

    /// Records an inconclusive build outcome for the given admission `epoch` (for example due to a
    /// stuck worker, seal truncation, or drop cap) without a breaker-eligible failure.
    ///
    /// When `HalfOpen`, returns the breaker to `Open` with zero cooloff so the next eligible build
    /// can probe immediately. When `Closed`, advances the rolling window with a non-failure entry
    /// so earlier failures age out. Outcomes from an earlier epoch are ignored.
    pub fn cancel_probe(&mut self, epoch: u64) {
        if epoch != self.epoch {
            return;
        }
        match self.state {
            BreakerState::HalfOpen => {
                self.state = BreakerState::Open { remaining_builds: 0 };
                self.epoch = self.epoch.wrapping_add(1);
            }
            BreakerState::Closed => self.push_outcome(false),
            BreakerState::Open { .. } => {}
        }
    }

    /// Records a build that never reached a worker, so earlier failures still age out.
    ///
    /// Advances the rolling window with a non-failure entry when `Closed`. Such a build was not
    /// admitted by this breaker, so it changes nothing otherwise and cannot end another build's
    /// probe.
    pub fn record_skipped(&mut self) {
        if self.state == BreakerState::Closed {
            self.push_outcome(false);
        }
    }

    /// Returns `true` while the breaker is open or awaiting a probe outcome.
    pub const fn is_open(&self) -> bool {
        !matches!(self.state, BreakerState::Closed)
    }

    /// Returns the number of failures recorded within the active rolling window while closed.
    pub const fn window_failures(&self) -> usize {
        self.window_failures
    }

    /// Returns the rolling window size in builds.
    pub const fn window_builds(&self) -> usize {
        self.window_builds
    }

    /// Returns remaining direct-mode cooloff builds when open, or `0` otherwise.
    pub const fn remaining_cooloff_builds(&self) -> u64 {
        match self.state {
            BreakerState::Open { remaining_builds } => remaining_builds,
            BreakerState::Closed | BreakerState::HalfOpen => 0,
        }
    }

    fn push_outcome(&mut self, is_failure: bool) {
        if self.window.len() == self.window_builds
            && let Some(true) = self.window.pop_front()
        {
            self.window_failures = self.window_failures.saturating_sub(1);
        }
        self.window.push_back(is_failure);
        if is_failure {
            self.window_failures = self.window_failures.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trips_after_threshold_cools_off_and_recovers_on_probe_success() {
        let mut breaker = LookaheadBreaker::new(3, 2);
        let permit = breaker.acquire();
        assert_eq!(permit.decision, LookaheadBreakerDecision::Allow);
        assert!(!breaker.is_open());

        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert!(!breaker.record_failure(LookaheadFailureKind::Disconnected));
        assert!(breaker.record_failure(LookaheadFailureKind::Divergence));
        assert!(breaker.is_open());
        assert_eq!(breaker.remaining_cooloff_builds(), 2);

        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);
        // Only one probe runs concurrently.
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);

        breaker.record_success(probe.epoch);
        assert!(!breaker.is_open());
        assert_eq!(breaker.window_failures(), 0);
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::Allow);
    }

    #[test]
    fn failed_probe_reopens_for_full_cooloff() {
        let mut breaker = LookaheadBreaker::new(1, 3);
        assert!(breaker.record_failure(LookaheadFailureKind::Panic));

        for _ in 0..3 {
            assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        }
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);

        assert!(breaker.record_failure(LookaheadFailureKind::Setup));
        assert!(breaker.is_open());
        assert_eq!(breaker.remaining_cooloff_builds(), 3);
    }

    #[test]
    fn opens_on_non_consecutive_failures_within_rolling_window() {
        let mut breaker = LookaheadBreaker::with_window(3, 5, 2);
        let p = breaker.acquire();
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        breaker.record_success(p.epoch);
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        breaker.record_success(p.epoch);
        assert_eq!(breaker.window_failures(), 2);
        assert!(breaker.record_failure(LookaheadFailureKind::Panic));
        assert!(breaker.is_open());
    }

    #[test]
    fn ages_out_old_failures_beyond_rolling_window() {
        let mut breaker = LookaheadBreaker::with_window(3, 4, 2);
        let p = breaker.acquire();
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert_eq!(breaker.window_failures(), 2);
        breaker.record_success(p.epoch);
        breaker.record_success(p.epoch);
        // Next success pushes the oldest failure out of the 4-build window.
        breaker.record_success(p.epoch);
        assert_eq!(breaker.window_failures(), 1);
        // Pushing a failure drops the second original failure, leaving 1 failure in the window.
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert_eq!(breaker.window_failures(), 1);
        assert!(!breaker.is_open());
    }

    #[test]
    fn stale_build_from_before_half_open_cannot_close_or_cancel_probe() {
        let mut breaker = LookaheadBreaker::new(1, 0);
        let stale = breaker.acquire();
        assert!(breaker.record_failure(LookaheadFailureKind::Panic));
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);

        // Stale outcomes from the pre-open epoch must leave HalfOpen untouched.
        breaker.record_success(stale.epoch);
        assert!(breaker.is_open());
        breaker.cancel_probe(stale.epoch);
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);

        // Only the active probe can close the breaker.
        breaker.record_success(probe.epoch);
        assert!(!breaker.is_open());
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::Allow);
    }

    #[test]
    fn inconclusive_builds_advance_rolling_window_and_age_out_old_failures() {
        let mut breaker = LookaheadBreaker::with_window(3, 3, 2);
        let p = breaker.acquire();
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert_eq!(breaker.window_failures(), 2);
        // First inconclusive build fills the 3-build window without opening or clearing.
        breaker.cancel_probe(p.epoch);
        assert_eq!(breaker.window_failures(), 2);
        assert!(!breaker.is_open());
        // Next two inconclusive builds push both old failures out of the rolling window.
        breaker.cancel_probe(p.epoch);
        assert_eq!(breaker.window_failures(), 1);
        breaker.cancel_probe(p.epoch);
        assert_eq!(breaker.window_failures(), 0);
        // A new failure now stays well below the threshold of 3.
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert_eq!(breaker.window_failures(), 1);
        assert!(!breaker.is_open());
    }

    #[test]
    fn failure_from_before_half_open_reopens_and_outlasts_the_probe() {
        let mut breaker = LookaheadBreaker::new(1, 0);
        // Two overlapping builds are admitted, and the first failure opens the breaker.
        breaker.acquire();
        breaker.acquire();
        assert!(breaker.record_failure(LookaheadFailureKind::Panic));
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic), "already open");
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);

        assert!(breaker.record_failure(LookaheadFailureKind::Panic));
        breaker.record_success(probe.epoch);
        assert!(breaker.is_open(), "the probe ended before its success was recorded");
    }

    #[test]
    fn late_failure_restarts_only_a_cooloff_that_ran_out() {
        let mut breaker = LookaheadBreaker::new(1, 2);
        assert!(breaker.record_failure(LookaheadFailureKind::Panic));
        breaker.acquire();
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert_eq!(breaker.remaining_cooloff_builds(), 1, "a running cooloff is not extended");
        breaker.acquire();

        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);
        breaker.cancel_probe(probe.epoch);
        assert_eq!(breaker.remaining_cooloff_builds(), 0);
        assert!(breaker.record_failure(LookaheadFailureKind::Panic));
        for _ in 0..2 {
            assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        }
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::Probe);
    }

    #[test]
    fn skipped_builds_age_out_failures_without_ending_a_probe() {
        let mut breaker = LookaheadBreaker::with_window(2, 3, 0);
        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        for _ in 0..3 {
            breaker.record_skipped();
        }
        assert_eq!(breaker.window_failures(), 0);

        assert!(!breaker.record_failure(LookaheadFailureKind::Panic));
        assert!(breaker.record_failure(LookaheadFailureKind::Panic));
        breaker.record_skipped();
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);
        breaker.record_skipped();
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        breaker.record_success(probe.epoch);
        assert!(!breaker.is_open());
    }
}
