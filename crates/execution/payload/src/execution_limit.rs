//! Bounds the time one pool transaction may execute in the payload builder.

use std::{
    fmt,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::RejectionCache;

/// The time source of the execution limit. Tests replace it to control time.
pub type ExecutionClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// What the builder does with a pool transaction that executes for too long.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExecutionLimitMode {
    /// Execution time is not limited or measured.
    #[default]
    Off,
    /// Transactions over the limit are counted, and built as if the limit were off.
    Observe,
    /// Transactions over the limit are stopped and left out of the block.
    Enforce,
}

impl ExecutionLimitMode {
    /// The mode's name, as configured and as reported in metrics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Observe => "observe",
            Self::Enforce => "enforce",
        }
    }
}

impl fmt::Display for ExecutionLimitMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExecutionLimitMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        [Self::Off, Self::Observe, Self::Enforce]
            .into_iter()
            .find(|mode| mode.as_str() == value)
            .ok_or_else(|| format!("expected off, observe or enforce, got {value}"))
    }
}

/// Settings and shared state of the pool transaction execution limit.
#[derive(Clone)]
pub struct ExecutionLimitConfig {
    /// What to do with a transaction over the limit.
    pub mode: ExecutionLimitMode,
    /// The time source.
    pub clock: ExecutionClock,
    /// Transactions that recently used up their whole limit, which later builds skip until the
    /// entry expires.
    pub cooldown: RejectionCache,
}

impl ExecutionLimitConfig {
    /// How long one pool transaction may execute.
    pub const TX_TIME_LIMIT: Duration = Duration::from_millis(50);
    /// How long a transaction that used up its limit is skipped.
    pub const COOLDOWN_TTL: Duration = Duration::from_secs(2);
    /// Maximum number of transactions in cooldown.
    pub const COOLDOWN_MAX_CAPACITY: u64 = 1_024;

    /// Creates a limit in `mode` that uses the system clock.
    pub fn new(mode: ExecutionLimitMode) -> Self {
        Self {
            mode,
            clock: Arc::new(Instant::now),
            cooldown: RejectionCache::new(Self::COOLDOWN_MAX_CAPACITY, Self::COOLDOWN_TTL),
        }
    }
}

impl Default for ExecutionLimitConfig {
    fn default() -> Self {
        Self::new(ExecutionLimitMode::default())
    }
}

impl fmt::Debug for ExecutionLimitConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionLimitConfig")
            .field("mode", &self.mode)
            .field("cooldown", &self.cooldown)
            .finish_non_exhaustive()
    }
}
