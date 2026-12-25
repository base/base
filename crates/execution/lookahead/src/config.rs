//! Configuration types and defaults for the lookahead execution stage.

use std::{fmt, str::FromStr, time::Duration};

/// Default per-transaction execution deadline in milliseconds.
pub const DEFAULT_LOOKAHEAD_DEADLINE_MS: u64 = 50;

/// Default interpreter step interval between deadline clock checks.
pub const DEFAULT_DEADLINE_CHECK_INTERVAL_STEPS: u32 = 64;

/// Default minimum transaction gas limit for arming the interrupting inspector.
pub const DEFAULT_DEADLINE_MIN_GAS_LIMIT: u64 = 0;

/// Default grace period past the deadline before the follower treats the scout as stuck.
pub const DEFAULT_STUCK_GRACE_MS: u64 = 10;

/// Default number of stuck scout workers at which builds omit pool transactions.
pub const DEFAULT_MAX_STUCK_WORKERS: usize = 2;

/// Default maximum deadline drops per build before the scout stops selecting.
pub const DEFAULT_MAX_DROPS_PER_BUILD: usize = 2;

/// Default bounded channel capacity between scout and follower.
pub const DEFAULT_QUEUE_CAPACITY: usize = 32;

/// Default failure count within a build window that opens the circuit breaker.
pub const DEFAULT_BREAKER_FAILURES: usize = 3;

/// Default number of direct-mode builds before the breaker permits a retry.
pub const DEFAULT_BREAKER_COOLOFF_BUILDS: u64 = 1_500;

/// Operating mode of the lookahead execution stage.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadMode {
    /// Lookahead is disabled and builds run directly on the build thread.
    #[default]
    Off,
    /// Lookahead runs and records timing and would-drop metrics without dropping candidates.
    Observe,
    /// Lookahead runs and enforces the configured deadline policy.
    Enforce,
}

impl LookaheadMode {
    /// Returns `true` when lookahead runs in either observe or enforce mode.
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Returns `true` when lookahead runs in observe mode.
    pub const fn is_observe(self) -> bool {
        matches!(self, Self::Observe)
    }

    /// Returns `true` when lookahead enforces the deadline policy.
    pub const fn is_enforce(self) -> bool {
        matches!(self, Self::Enforce)
    }

    /// Returns the canonical lowercase name for this mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Observe => "observe",
            Self::Enforce => "enforce",
        }
    }

    /// Encodes this mode as a compact tag for atomic storage.
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Observe => 1,
            Self::Enforce => 2,
        }
    }

    /// Decodes a mode from a tag previously produced by [`Self::as_u8`].
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Off),
            1 => Some(Self::Observe),
            2 => Some(Self::Enforce),
            _ => None,
        }
    }
}

impl fmt::Display for LookaheadMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an unrecognized [`LookaheadMode`] string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid lookahead mode `{0}`: expected one of off, observe, enforce")]
pub struct LookaheadModeParseError(pub String);

impl FromStr for LookaheadMode {
    type Err = LookaheadModeParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "observe" => Ok(Self::Observe),
            "enforce" => Ok(Self::Enforce),
            _ => Err(LookaheadModeParseError(s.to_owned())),
        }
    }
}

/// Validation error returned by [`LookaheadConfig::validate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LookaheadConfigError {
    /// `deadline_check_interval_steps` must be non-zero to avoid division by zero.
    #[error("deadline_check_interval_steps must be greater than zero")]
    ZeroDeadlineCheckIntervalSteps,
    /// `queue_capacity` must be non-zero so the feed does not collapse to a rendezvous channel.
    #[error("queue_capacity must be greater than zero")]
    ZeroQueueCapacity,
    /// `breaker_failures` must be non-zero so the circuit breaker does not open immediately.
    #[error("breaker_failures must be greater than zero")]
    ZeroBreakerFailures,
    /// `max_stuck_workers` must be non-zero so lookahead builds can start.
    #[error("max_stuck_workers must be greater than zero")]
    ZeroMaxStuckWorkers,
    /// `max_drops_per_build` must be non-zero in enforce mode so selection can stop at the cap.
    #[error("max_drops_per_build must be greater than zero in enforce mode")]
    ZeroMaxDropsPerBuild,
}

/// Configuration for the lookahead execution stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LookaheadConfig {
    /// Operating mode (`off`, `observe`, or `enforce`).
    pub mode: LookaheadMode,
    /// Per-transaction execution deadline; [`Duration::ZERO`] disables both the deadline policy
    /// and the stuck-scout timeout derived from it.
    pub deadline: Duration,
    /// Interpreter step interval between deadline clock checks on the worker EVM.
    pub deadline_check_interval_steps: u32,
    /// Minimum gas limit for arming the interrupting inspector (`0` arms all candidates).
    pub deadline_min_gas_limit: u64,
    /// Grace period past the deadline before the follower treats the scout as stuck.
    pub stuck_grace: Duration,
    /// Number of stuck workers at which no further scout is dispatched and builds omit pool
    /// transactions.
    ///
    /// This is a dispatch threshold. Scouts already running when it is reached can also get stuck, so
    /// up to `max_stuck_workers + 1` workers can be stuck at once, with no time limit on how long.
    pub max_stuck_workers: usize,
    /// Maximum deadline drops per build before the scout stops selecting.
    pub max_drops_per_build: usize,
    /// Bounded channel capacity between scout and follower.
    pub queue_capacity: usize,
    /// Worker failures within a rolling window that open the circuit breaker.
    pub breaker_failures: usize,
    /// Direct-mode builds to wait before the circuit breaker allows a probe build.
    pub breaker_cooloff_builds: u64,
}

impl Default for LookaheadConfig {
    fn default() -> Self {
        Self {
            mode: LookaheadMode::Off,
            deadline: Duration::from_millis(DEFAULT_LOOKAHEAD_DEADLINE_MS),
            deadline_check_interval_steps: DEFAULT_DEADLINE_CHECK_INTERVAL_STEPS,
            deadline_min_gas_limit: DEFAULT_DEADLINE_MIN_GAS_LIMIT,
            stuck_grace: Duration::from_millis(DEFAULT_STUCK_GRACE_MS),
            max_stuck_workers: DEFAULT_MAX_STUCK_WORKERS,
            max_drops_per_build: DEFAULT_MAX_DROPS_PER_BUILD,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            breaker_failures: DEFAULT_BREAKER_FAILURES,
            breaker_cooloff_builds: DEFAULT_BREAKER_COOLOFF_BUILDS,
        }
    }
}

impl LookaheadConfig {
    /// Returns `true` when lookahead runs in either observe or enforce mode.
    pub const fn is_enabled(&self) -> bool {
        self.mode.is_enabled()
    }

    /// Returns `true` when a non-zero per-transaction deadline is configured.
    pub const fn is_deadline_enabled(&self) -> bool {
        !self.deadline.is_zero()
    }

    /// Returns the elapsed execution time after which the follower treats the scout as stuck,
    /// or `None` when the deadline is disabled.
    pub const fn stuck_timeout(&self) -> Option<Duration> {
        if self.deadline.is_zero() {
            return None;
        }
        Some(self.deadline.saturating_add(self.stuck_grace))
    }

    /// Returns `true` when the interrupting inspector should be armed for a candidate with the
    /// given gas limit.
    pub const fn is_interruptible(&self, gas_limit: u64) -> bool {
        self.is_deadline_enabled() && gas_limit >= self.deadline_min_gas_limit
    }

    /// Validates that fields requiring strictly positive bounds are non-zero.
    pub const fn validate(&self) -> Result<(), LookaheadConfigError> {
        if self.mode.is_enforce() && self.max_drops_per_build == 0 {
            return Err(LookaheadConfigError::ZeroMaxDropsPerBuild);
        }
        if self.deadline_check_interval_steps == 0 {
            return Err(LookaheadConfigError::ZeroDeadlineCheckIntervalSteps);
        }
        if self.queue_capacity == 0 {
            return Err(LookaheadConfigError::ZeroQueueCapacity);
        }
        if self.breaker_failures == 0 {
            return Err(LookaheadConfigError::ZeroBreakerFailures);
        }
        if self.max_stuck_workers == 0 {
            return Err(LookaheadConfigError::ZeroMaxStuckWorkers);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_design_values() {
        let config = LookaheadConfig::default();
        assert_eq!(config.mode, LookaheadMode::Off);
        assert!(!config.is_enabled());
        assert!(config.is_deadline_enabled());
        assert_eq!(config.deadline, Duration::from_millis(50));
        assert_eq!(config.deadline_check_interval_steps, 64);
        assert_eq!(config.deadline_min_gas_limit, 0);
        assert_eq!(config.stuck_grace, Duration::from_millis(10));
        assert_eq!(config.stuck_timeout(), Some(Duration::from_millis(60)));
        assert_eq!(config.max_stuck_workers, 2);
        assert_eq!(config.max_drops_per_build, 2);
        assert_eq!(config.queue_capacity, 32);
        assert_eq!(config.breaker_failures, 3);
        assert_eq!(config.breaker_cooloff_builds, 1_500);
        assert!(config.is_interruptible(0));
    }

    #[test]
    fn zero_deadline_disables_policy_and_stuck_timeout() {
        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            deadline: Duration::ZERO,
            ..LookaheadConfig::default()
        };
        assert!(config.is_enabled());
        assert!(!config.is_deadline_enabled());
        assert_eq!(config.stuck_timeout(), None);
        assert!(!config.is_interruptible(u64::MAX));
    }

    #[test]
    fn min_gas_limit_gates_interruptibility() {
        let config =
            LookaheadConfig { deadline_min_gas_limit: 500_000, ..LookaheadConfig::default() };
        assert!(!config.is_interruptible(499_999));
        assert!(config.is_interruptible(500_000));
    }

    #[test]
    fn mode_round_trips_strings_and_tags() {
        for mode in [LookaheadMode::Off, LookaheadMode::Observe, LookaheadMode::Enforce] {
            assert_eq!(mode.as_str().parse::<LookaheadMode>(), Ok(mode));
            assert_eq!(mode.to_string().parse::<LookaheadMode>(), Ok(mode));
            assert_eq!(LookaheadMode::from_u8(mode.as_u8()), Some(mode));
        }
        assert_eq!("ENFORCE".parse::<LookaheadMode>(), Ok(LookaheadMode::Enforce));
        assert_eq!(LookaheadMode::from_u8(99), None);
        assert!("bogus".parse::<LookaheadMode>().is_err());
    }

    #[test]
    fn validate_accepts_default_and_rejects_zero_bounds() {
        assert_eq!(LookaheadConfig::default().validate(), Ok(()));

        let zero_interval =
            LookaheadConfig { deadline_check_interval_steps: 0, ..LookaheadConfig::default() };
        assert_eq!(
            zero_interval.validate(),
            Err(LookaheadConfigError::ZeroDeadlineCheckIntervalSteps)
        );

        let zero_queue = LookaheadConfig { queue_capacity: 0, ..LookaheadConfig::default() };
        assert_eq!(zero_queue.validate(), Err(LookaheadConfigError::ZeroQueueCapacity));

        let zero_breaker = LookaheadConfig { breaker_failures: 0, ..LookaheadConfig::default() };
        assert_eq!(zero_breaker.validate(), Err(LookaheadConfigError::ZeroBreakerFailures));

        let zero_stuck = LookaheadConfig { max_stuck_workers: 0, ..LookaheadConfig::default() };
        assert_eq!(zero_stuck.validate(), Err(LookaheadConfigError::ZeroMaxStuckWorkers));

        let enforce =
            LookaheadConfig { mode: LookaheadMode::Enforce, ..LookaheadConfig::default() };
        assert_eq!(enforce.validate(), Ok(()));
        let zero_drops = LookaheadConfig { max_drops_per_build: 0, ..enforce };
        assert_eq!(zero_drops.validate(), Err(LookaheadConfigError::ZeroMaxDropsPerBuild));
    }
}
