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

/// Identifies one admitted build to [`LookaheadBreaker`], so that everything reported about the
/// build counts as one build.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct LookaheadAdmission {
    /// Epoch used to ignore stale outcomes after state transitions.
    pub epoch: u64,
    /// Number of the build, unique within the breaker.
    pub build: u64,
}

/// Permit returned by [`LookaheadBreaker::acquire`] tying a build outcome to its admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LookaheadBreakerPermit {
    /// Decision allowing or skipping lookahead for this build.
    pub decision: LookaheadBreakerDecision,
    /// Admission to report the build's outcome with.
    pub admission: LookaheadAdmission,
}

/// Outcome of one build in the rolling window of [`LookaheadBreaker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerWindowEntry {
    /// Number of the build, from [`LookaheadAdmission::build`].
    pub build: u64,
    /// Whether the build failed.
    pub failed: bool,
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
    window: VecDeque<BreakerWindowEntry>,
    window_failures: usize,
    epoch: u64,
    last_build: u64,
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
            last_build: 0,
            state: BreakerState::Closed,
        }
    }

    /// Evaluates whether the next build may run on the lookahead path and returns an admission
    /// permit identifying the build.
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
        let build = self.next_build();
        LookaheadBreakerPermit {
            decision,
            admission: LookaheadAdmission { epoch: self.epoch, build },
        }
    }

    /// Records a healthy lookahead build.
    ///
    /// Outcomes from an earlier epoch (such as a build admitted before `HalfOpen`) are ignored.
    pub fn record_success(&mut self, admission: LookaheadAdmission) {
        if admission.epoch != self.epoch {
            return;
        }
        match self.state {
            BreakerState::Closed => self.record_outcome(admission.build, false),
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
    /// A build that already has a place in the rolling window keeps it and becomes a failure there.
    /// If it has none, because it aged out or the window was reset, the failure is a new entry.
    ///
    /// The admission epoch is ignored because builds overlap: another build can move the breaker
    /// to a new epoch before a failing scout returns, and that failure must still count. Returns
    /// `true` if this call started a cooloff.
    pub fn record_failure(
        &mut self,
        admission: LookaheadAdmission,
        _kind: LookaheadFailureKind,
    ) -> bool {
        match self.state {
            BreakerState::HalfOpen => {
                self.state = BreakerState::Open { remaining_builds: self.cooloff_builds };
                self.epoch = self.epoch.wrapping_add(1);
                true
            }
            BreakerState::Closed => {
                self.record_outcome(admission.build, true);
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

    /// Records an inconclusive build outcome (for example due to a stuck worker, seal truncation, or
    /// drop cap) without a breaker-eligible failure.
    ///
    /// When `HalfOpen`, returns the breaker to `Open` with zero cooloff so the next eligible build
    /// can probe immediately. When `Closed`, advances the rolling window with a non-failure entry
    /// so earlier failures age out. Outcomes from an earlier epoch are ignored.
    pub fn cancel_probe(&mut self, admission: LookaheadAdmission) {
        if admission.epoch != self.epoch {
            return;
        }
        match self.state {
            BreakerState::HalfOpen => {
                self.state = BreakerState::Open { remaining_builds: 0 };
                self.epoch = self.epoch.wrapping_add(1);
            }
            BreakerState::Closed => self.record_outcome(admission.build, false),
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
            let build = self.next_build();
            self.record_outcome(build, false);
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

    const fn next_build(&mut self) -> u64 {
        self.last_build = self.last_build.wrapping_add(1);
        self.last_build
    }

    /// Gives `build` one place in the window. A failure is never replaced by a later outcome.
    fn record_outcome(&mut self, build: u64, failed: bool) {
        // Recent builds are at the back, and those are the ones reported again.
        if let Some(entry) = self.window.iter_mut().rev().find(|entry| entry.build == build) {
            if failed && !entry.failed {
                entry.failed = true;
                self.window_failures = self.window_failures.saturating_add(1);
            }
            return;
        }
        if self.window.len() == self.window_builds
            && self.window.pop_front().is_some_and(|oldest| oldest.failed)
        {
            self.window_failures = self.window_failures.saturating_sub(1);
        }
        self.window.push_back(BreakerWindowEntry { build, failed });
        if failed {
            self.window_failures = self.window_failures.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Admits a build without asking for a decision, which would advance a cooloff.
    fn admit(breaker: &mut LookaheadBreaker) -> LookaheadAdmission {
        LookaheadAdmission { epoch: breaker.epoch, build: breaker.next_build() }
    }

    /// Records the failure of a build that has not reported anything else.
    fn fail(breaker: &mut LookaheadBreaker) -> bool {
        let build = admit(breaker);
        breaker.record_failure(build, LookaheadFailureKind::Panic)
    }

    /// Records healthy builds.
    fn succeed(breaker: &mut LookaheadBreaker, builds: usize) {
        for _ in 0..builds {
            let build = admit(breaker);
            breaker.record_success(build);
        }
    }

    #[test]
    fn trips_after_threshold_cools_off_and_recovers_on_probe_success() {
        let mut breaker = LookaheadBreaker::new(3, 2);
        let permit = breaker.acquire();
        assert_eq!(permit.decision, LookaheadBreakerDecision::Allow);
        assert!(!breaker.is_open());

        assert!(!fail(&mut breaker));
        assert!(!fail(&mut breaker));
        assert!(fail(&mut breaker));
        assert!(breaker.is_open());
        assert_eq!(breaker.remaining_cooloff_builds(), 2);

        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);
        // Only one probe runs concurrently.
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);

        breaker.record_success(probe.admission);
        assert!(!breaker.is_open());
        assert_eq!(breaker.window_failures(), 0);
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::Allow);
    }

    #[test]
    fn failed_probe_reopens_for_full_cooloff() {
        let mut breaker = LookaheadBreaker::new(1, 3);
        assert!(fail(&mut breaker));

        for _ in 0..3 {
            assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        }
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);

        assert!(fail(&mut breaker));
        assert!(breaker.is_open());
        assert_eq!(breaker.remaining_cooloff_builds(), 3);
    }

    #[test]
    fn opens_on_non_consecutive_failures_within_rolling_window() {
        let mut breaker = LookaheadBreaker::with_window(3, 5, 2);
        assert!(!fail(&mut breaker));
        succeed(&mut breaker, 1);
        assert!(!fail(&mut breaker));
        succeed(&mut breaker, 1);
        assert_eq!(breaker.window_failures(), 2);
        assert!(fail(&mut breaker));
        assert!(breaker.is_open());
    }

    #[test]
    fn ages_out_old_failures_beyond_rolling_window() {
        let mut breaker = LookaheadBreaker::with_window(3, 4, 2);
        assert!(!fail(&mut breaker));
        assert!(!fail(&mut breaker));
        assert_eq!(breaker.window_failures(), 2);
        succeed(&mut breaker, 1);
        succeed(&mut breaker, 1);
        // Next success pushes the oldest failure out of the 4-build window.
        succeed(&mut breaker, 1);
        assert_eq!(breaker.window_failures(), 1);
        // Pushing a failure drops the second original failure, leaving 1 failure in the window.
        assert!(!fail(&mut breaker));
        assert_eq!(breaker.window_failures(), 1);
        assert!(!breaker.is_open());
    }

    #[test]
    fn stale_build_from_before_half_open_cannot_close_or_cancel_probe() {
        let mut breaker = LookaheadBreaker::new(1, 0);
        let stale = breaker.acquire();
        assert!(fail(&mut breaker));
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);

        // Stale outcomes from the pre-open epoch must leave HalfOpen untouched.
        breaker.record_success(stale.admission);
        assert!(breaker.is_open());
        breaker.cancel_probe(stale.admission);
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);

        // Only the active probe can close the breaker.
        breaker.record_success(probe.admission);
        assert!(!breaker.is_open());
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::Allow);
    }

    #[test]
    fn inconclusive_builds_advance_rolling_window_and_age_out_old_failures() {
        let mut breaker = LookaheadBreaker::with_window(3, 3, 2);
        assert!(!fail(&mut breaker));
        assert!(!fail(&mut breaker));
        assert_eq!(breaker.window_failures(), 2);
        // First inconclusive build fills the 3-build window without opening or clearing.
        let build = admit(&mut breaker);
        breaker.cancel_probe(build);
        assert_eq!(breaker.window_failures(), 2);
        assert!(!breaker.is_open());
        // Next two inconclusive builds push both old failures out of the rolling window.
        let build = admit(&mut breaker);
        breaker.cancel_probe(build);
        assert_eq!(breaker.window_failures(), 1);
        let build = admit(&mut breaker);
        breaker.cancel_probe(build);
        assert_eq!(breaker.window_failures(), 0);
        // A new failure now stays well below the threshold of 3.
        assert!(!fail(&mut breaker));
        assert_eq!(breaker.window_failures(), 1);
        assert!(!breaker.is_open());
    }

    #[test]
    fn failure_from_before_half_open_reopens_and_outlasts_the_probe() {
        let mut breaker = LookaheadBreaker::new(1, 0);
        // Two overlapping builds are admitted, and the first failure opens the breaker.
        breaker.acquire();
        breaker.acquire();
        assert!(fail(&mut breaker));
        assert!(!fail(&mut breaker), "already open");
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);

        assert!(fail(&mut breaker));
        breaker.record_success(probe.admission);
        assert!(breaker.is_open(), "the probe ended before its success was recorded");
    }

    #[test]
    fn late_failure_restarts_only_a_cooloff_that_ran_out() {
        let mut breaker = LookaheadBreaker::new(1, 2);
        assert!(fail(&mut breaker));
        breaker.acquire();
        assert!(!fail(&mut breaker));
        assert_eq!(breaker.remaining_cooloff_builds(), 1, "a running cooloff is not extended");
        breaker.acquire();

        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);
        breaker.cancel_probe(probe.admission);
        assert_eq!(breaker.remaining_cooloff_builds(), 0);
        assert!(fail(&mut breaker));
        for _ in 0..2 {
            assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        }
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::Probe);
    }

    #[test]
    fn skipped_builds_age_out_failures_without_ending_a_probe() {
        let mut breaker = LookaheadBreaker::with_window(2, 3, 0);
        assert!(!fail(&mut breaker));
        for _ in 0..3 {
            breaker.record_skipped();
        }
        assert_eq!(breaker.window_failures(), 0);

        assert!(!fail(&mut breaker));
        assert!(fail(&mut breaker));
        breaker.record_skipped();
        let probe = breaker.acquire();
        assert_eq!(probe.decision, LookaheadBreakerDecision::Probe);
        breaker.record_skipped();
        assert_eq!(breaker.acquire().decision, LookaheadBreakerDecision::SkipBreakerOpen);
        breaker.record_success(probe.admission);
        assert!(!breaker.is_open());
    }

    #[test]
    fn late_failure_takes_the_place_of_its_own_build() {
        let mut breaker = LookaheadBreaker::new(3, 2);
        // Each of these builds is sealed early, and its scout fails after that.
        let fail_late = |breaker: &mut LookaheadBreaker| {
            let build = admit(breaker);
            breaker.cancel_probe(build);
            breaker.record_failure(build, LookaheadFailureKind::Panic)
        };
        assert!(!fail_late(&mut breaker));
        succeed(&mut breaker, 49);
        assert!(!fail_late(&mut breaker));
        succeed(&mut breaker, 48);
        assert!(fail_late(&mut breaker), "three failures within the last 100 builds");
        assert!(breaker.is_open());
    }

    #[test]
    fn late_failure_is_a_new_entry_once_its_build_left_the_window() {
        let mut breaker = LookaheadBreaker::with_window(2, 3, 0);
        let aged_out = admit(&mut breaker);
        breaker.cancel_probe(aged_out);
        succeed(&mut breaker, 3);
        assert!(!breaker.record_failure(aged_out, LookaheadFailureKind::Panic));
        assert_eq!(breaker.window_failures(), 1);
        succeed(&mut breaker, 2);
        assert_eq!(breaker.window_failures(), 1, "the entry counts as the newest build");

        // Opening and recovering clears the window.
        let reset = admit(&mut breaker);
        breaker.cancel_probe(reset);
        assert!(!fail(&mut breaker));
        assert!(fail(&mut breaker));
        let probe = breaker.acquire();
        breaker.record_success(probe.admission);
        assert!(!breaker.is_open());
        assert!(!breaker.record_failure(reset, LookaheadFailureKind::Panic));
        assert_eq!(breaker.window_failures(), 1);
    }

    #[test]
    fn failure_recorded_before_its_builds_verdict_counts_once() {
        let mut breaker = LookaheadBreaker::with_window(2, 3, 0);
        let build = admit(&mut breaker);
        assert!(!breaker.record_failure(build, LookaheadFailureKind::Panic));
        breaker.cancel_probe(build);
        succeed(&mut breaker, 2);
        assert_eq!(breaker.window_failures(), 1, "the build holds one of three places");
        succeed(&mut breaker, 1);
        assert_eq!(breaker.window_failures(), 0);
    }
}
