//! Bounds the time one pool transaction may execute in the payload builder.
//!
//! [`TxTimeLimit`] is an EVM inspector that reads a clock while a transaction executes and, once
//! the transaction's time is up, fails the running frame with a fatal error. Fatal errors unwind
//! every enclosing call, so no contract can catch one, and EVM2 discards the transaction's state.
//! The error carries [`TxTimeLimitReached`], which only this inspector creates, so the builder
//! drops the transaction for that error and still aborts the build for any other fatal error.
//!
//! # When the clock is read
//!
//! The clock is read before and after every call and create, precompiles included, and before a
//! hooked instruction if the frame spent at least [`TxTimeLimit::CLOCK_READ_GAS_INTERVAL`] gas
//! since the last read. [`TxTimeLimit::HOOKED_OPCODES`] are:
//!
//! - `JUMPDEST`: every jump lands on one, so every loop iteration executes one.
//! - Instructions whose cost depends on their operands or that access state: `EXP`, `KECCAK256`,
//!   copies, logs, and account, storage and block hash accesses.
//!
//! Between two hooked instructions a frame therefore runs at most its remaining code once, using
//! only cheap instructions. Other instructions run without a hook.
//!
//! # What is not bounded
//!
//! One instruction or precompile is never interrupted partway, so a slow storage read or
//! precompile call can overrun the limit by its own duration. Neither is work outside of calls:
//! validation, and settling fees. The limit is thus a target, not a guarantee. A transaction that
//! finishes after its time is up is dropped before any of its effects are committed.

use std::{
    fmt,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::TxHash;
use evm2::{
    AnyError, EvmTypesHost, ExecutionError, Inspector, InspectorConfig, OpcodeSet,
    interpreter::{InstrStop, Interpreter, Message, MessageResult, op},
    registry::HandlerError,
};
use reth_evm::execute::{BlockExecutionError, InternalBlockExecutionError};

use crate::{ExecutionLimitMetrics, RejectionCache};

/// The time source of the execution limit. Tests replace it to control time.
#[derive(Clone)]
pub struct ExecutionClock(pub Arc<dyn Fn() -> Instant + Send + Sync>);

impl ExecutionClock {
    /// The current time.
    pub fn now(&self) -> Instant {
        (self.0)()
    }
}

impl Default for ExecutionClock {
    fn default() -> Self {
        Self(Arc::new(Instant::now))
    }
}

impl fmt::Debug for ExecutionClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionClock").finish_non_exhaustive()
    }
}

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
#[derive(Debug, Clone)]
pub struct ExecutionLimitConfig {
    /// What to do with a transaction over the limit.
    pub mode: ExecutionLimitMode,
    /// How long one pool transaction may execute. Unlimited when unset.
    pub tx_time_limit: Option<Duration>,
    /// Whether transactions over the limit are only counted, and still included.
    pub dry_run: bool,
    /// The time source.
    pub clock: ExecutionClock,
    /// Transactions that recently used up their whole limit, which later builds skip until the
    /// entry expires.
    pub cooldown: RejectionCache,
}

impl ExecutionLimitConfig {
    /// How long one pool transaction may execute.
    pub const TX_TIME_LIMIT: Duration = Duration::from_millis(50);
    /// How long after the start of pool transaction selection a one-shot build must be done with
    /// selection, including [`Self::FINISH_RESERVE`]. This is the interval between native blocks.
    /// Sealing the block and computing its state root come on top.
    pub const SELECTION_TIME_LIMIT: Duration = Duration::from_millis(200);
    /// The end of [`Self::SELECTION_TIME_LIMIT`], in which no transaction may execute, that is
    /// kept for finishing the last one and parking the transactions left over.
    pub const FINISH_RESERVE: Duration = Duration::from_millis(10);
    /// How long a transaction that used up its limit is skipped.
    pub const COOLDOWN_TTL: Duration = Duration::from_secs(2);
    /// Maximum number of transactions in cooldown.
    pub const COOLDOWN_MAX_CAPACITY: u64 = 1_024;

    /// Creates a limit in `mode` that uses the system clock.
    pub fn new(mode: ExecutionLimitMode) -> Self {
        Self {
            mode,
            tx_time_limit: None,
            dry_run: false,
            clock: ExecutionClock::default(),
            cooldown: RejectionCache::new(Self::COOLDOWN_MAX_CAPACITY, Self::COOLDOWN_TTL),
        }
    }
}

impl Default for ExecutionLimitConfig {
    fn default() -> Self {
        Self::new(ExecutionLimitMode::default())
    }
}

/// How a transaction went over the limit, as reported in metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionLimitOutcome {
    /// Its own time was up while it executed.
    Interrupted,
    /// The build's time for selection was up while it executed.
    BuildCutoff,
    /// It finished, but only after its time was up.
    LateResult,
    /// It was skipped because it used up its limit in a recent build.
    Cooldown,
}

impl ExecutionLimitOutcome {
    /// The outcome's metric label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::BuildCutoff => "build_cutoff",
            Self::LateResult => "late_result",
            Self::Cooldown => "cooldown",
        }
    }
}

/// The execution limit over one build's pool transactions.
#[derive(Debug)]
pub struct BuildTimeLimit {
    /// The configured limit.
    pub config: ExecutionLimitConfig,
    /// When a one-shot build stops executing transactions.
    pub cutoff: Option<Instant>,
    /// Whether the build was already reported as having reached its cutoff.
    pub cutoff_reported: bool,
}

impl BuildTimeLimit {
    /// Starts the limit for a build whose pool transaction selection begins now, or returns `None`
    /// if the limit is off. Only a `one_shot` build has a cutoff: other builds are repeated until
    /// their payload is requested.
    pub fn start(config: &ExecutionLimitConfig, one_shot: bool) -> Option<Self> {
        if config.mode == ExecutionLimitMode::Off {
            return None;
        }
        let selection =
            ExecutionLimitConfig::SELECTION_TIME_LIMIT - ExecutionLimitConfig::FINISH_RESERVE;
        let cutoff = one_shot.then(|| config.clock.now() + selection);
        Some(Self { config: config.clone(), cutoff, cutoff_reported: false })
    }

    /// Whether drops and cutoffs apply, rather than only being counted.
    pub fn enforced(&self) -> bool {
        self.config.mode == ExecutionLimitMode::Enforce
    }

    /// Whether the build must stop executing transactions.
    pub fn cutoff_reached(&mut self) -> bool {
        self.cutoff.is_some() && self.cutoff_reached_at(self.config.clock.now())
    }

    /// [`Self::cutoff_reached`] at `now`.
    pub fn cutoff_reached_at(&mut self, now: Instant) -> bool {
        if self.cutoff.is_none_or(|cutoff| now < cutoff) {
            return false;
        }
        if !self.cutoff_reported {
            self.cutoff_reported = true;
            ExecutionLimitMetrics::selection_cutoff_builds_total(self.config.mode.as_str())
                .increment(1);
        }
        self.enforced()
    }

    /// Whether the reserve after the cutoff is used up too.
    pub fn reserve_spent(&self) -> bool {
        self.enforced()
            && self.cutoff.is_some_and(|cutoff| {
                self.config.clock.now() >= cutoff + ExecutionLimitConfig::FINISH_RESERVE
            })
    }

    /// Whether `tx_hash` used up its limit in a recent build and must be skipped.
    pub fn in_cooldown(&self, tx_hash: &TxHash) -> bool {
        let skip = self.enforced() && self.config.cooldown.is_rejected(tx_hash);
        if skip {
            ExecutionLimitMetrics::record(self.config.mode, ExecutionLimitOutcome::Cooldown);
        }
        skip
    }

    /// Starts the limit for a transaction that executes now, or returns `None` if the build must
    /// stop executing transactions.
    pub fn start_transaction(&mut self) -> Option<TxTimeLimit> {
        let now = self.config.clock.now();
        if self.cutoff_reached_at(now) {
            return None;
        }
        let own_deadline = now + ExecutionLimitConfig::TX_TIME_LIMIT;
        // An observed build carries on past its cutoff, which then no longer limits transactions.
        let cutoff = self.cutoff.filter(|cutoff| (now..own_deadline).contains(cutoff));
        Some(TxTimeLimit {
            mode: self.config.mode,
            clock: self.config.clock.clone(),
            deadline: cutoff.unwrap_or(own_deadline),
            at_build_cutoff: cutoff.is_some(),
            expired: Arc::new(AtomicBool::new(false)),
            gas_at_clock_read: 0,
        })
    }

    /// Keeps later builds from executing `tx_hash` for a while if it was dropped for using up its
    /// own limit. One that ran into the build's cutoff may well fit the next build.
    pub fn cool_down(&self, tx_hash: TxHash, limit: &TxTimeLimit) {
        if !limit.at_build_cutoff {
            self.config.cooldown.insert(tx_hash);
        }
    }
}

/// Marks the fatal execution error with which [`TxTimeLimit`] stops a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("transaction reached its execution time limit")]
pub struct TxTimeLimitReached;

impl TxTimeLimitReached {
    /// Whether `error` is the builder's own stop rather than a failure of execution.
    pub fn caused(error: &BlockExecutionError) -> bool {
        let BlockExecutionError::Internal(InternalBlockExecutionError::EVM { error, .. }) = error
        else {
            return false;
        };
        matches!(
            error.downcast_ref::<HandlerError>(),
            Some(HandlerError::Fatal(error)) if error.downcast_ref::<Self>().is_some()
        )
    }
}

/// The execution limit of one transaction, and the EVM inspector that applies it.
///
/// Clones share whether the time was found to be up, so the builder can keep one while the EVM
/// owns the other.
#[derive(Debug, Clone)]
pub struct TxTimeLimit {
    /// The configured mode.
    pub mode: ExecutionLimitMode,
    /// The time source.
    pub clock: ExecutionClock,
    /// When the transaction's time is up.
    pub deadline: Instant,
    /// Whether the deadline is the build's cutoff, which came before the transaction's own limit.
    pub at_build_cutoff: bool,
    /// Whether the time was found to be up.
    pub expired: Arc<AtomicBool>,
    /// The running frame's remaining gas at the last clock read.
    pub gas_at_clock_read: u64,
}

impl TxTimeLimit {
    /// Gas a frame spends before a hooked instruction reads the clock again.
    pub const CLOCK_READ_GAS_INTERVAL: u64 = 2_000;

    /// The instructions before which the clock may be read.
    pub const HOOKED_OPCODES: OpcodeSet = {
        let opcodes = [
            op::JUMPDEST,
            op::EXP,
            op::KECCAK256,
            op::CALLDATACOPY,
            op::CODECOPY,
            op::RETURNDATACOPY,
            op::MCOPY,
            op::EXTCODECOPY,
            op::EXTCODESIZE,
            op::EXTCODEHASH,
            op::BALANCE,
            op::SELFBALANCE,
            op::BLOCKHASH,
            op::SLOAD,
            op::SSTORE,
            op::TLOAD,
            op::TSTORE,
            op::LOG0,
            op::LOG1,
            op::LOG2,
            op::LOG3,
            op::LOG4,
            op::SELFDESTRUCT,
        ];
        let mut set = OpcodeSet::EMPTY;
        let mut index = 0;
        while index < opcodes.len() {
            set.insert(opcodes[index]);
            index += 1;
        }
        set
    };

    /// Whether the time is up, reporting the first time it is as `outcome`.
    pub fn expire(&self, outcome: ExecutionLimitOutcome) -> bool {
        if self.expired.load(Ordering::Relaxed) {
            return true;
        }
        let Some(overshoot) = self.clock.now().checked_duration_since(self.deadline) else {
            return false;
        };
        self.expired.store(true, Ordering::Relaxed);
        ExecutionLimitMetrics::record(self.mode, outcome);
        ExecutionLimitMetrics::tx_time_limit_overshoot_duration(self.mode.as_str())
            .record(overshoot.as_secs_f64());
        true
    }

    /// Whether the finished transaction must be dropped because its time is up.
    pub fn refuses_result(&self) -> bool {
        self.expire(ExecutionLimitOutcome::LateResult) && self.mode == ExecutionLimitMode::Enforce
    }

    /// Reads the clock and, if the time is up, fails the frame. The caller must also stop the
    /// frame with the returned reason if it is running.
    pub fn check<T: EvmTypesHost>(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
    ) -> Option<InstrStop> {
        self.gas_at_clock_read = interp.gas().remaining();
        let outcome = if self.at_build_cutoff {
            ExecutionLimitOutcome::BuildCutoff
        } else {
            ExecutionLimitOutcome::Interrupted
        };
        (self.expire(outcome) && self.mode == ExecutionLimitMode::Enforce)
            .then(|| interp.fail(ExecutionError::Fatal(AnyError::new(TxTimeLimitReached))))
    }
}

impl<T: EvmTypesHost> Inspector<T> for TxTimeLimit {
    fn inspector_config(&self) -> InspectorConfig {
        InspectorConfig::new().with_steps(Self::HOOKED_OPCODES)
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let gas = interp.gas().remaining();
        // The gas rises when a call returns what it did not use.
        self.gas_at_clock_read = self.gas_at_clock_read.max(gas);
        if self.gas_at_clock_read - gas >= Self::CLOCK_READ_GAS_INTERVAL
            && let Some(stop) = self.check(interp)
        {
            interp.set_stop(stop);
        }
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.check(interp);
        self.gas_at_clock_read = message.gas_limit;
        None
    }

    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        _message: &Message<T>,
        _result: &mut MessageResult<T>,
    ) {
        self.check(interp);
    }

    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.check(interp);
        self.gas_at_clock_read = message.gas_limit;
        None
    }

    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        _message: &Message<T>,
        _result: &mut MessageResult<T>,
    ) {
        self.check(interp);
    }
}
