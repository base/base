#![doc = include_str!("../README.md")]

mod config;
pub use config::{
    DEFAULT_BREAKER_COOLOFF_BUILDS, DEFAULT_BREAKER_FAILURES,
    DEFAULT_DEADLINE_CHECK_INTERVAL_STEPS, DEFAULT_DEADLINE_MIN_GAS_LIMIT,
    DEFAULT_LOOKAHEAD_DEADLINE_MS, DEFAULT_MAX_DROPS_PER_BUILD, DEFAULT_MAX_STUCK_WORKERS,
    DEFAULT_QUEUE_CAPACITY, DEFAULT_STUCK_GRACE_MS, LookaheadConfig, LookaheadConfigError,
    LookaheadMode, LookaheadModeParseError,
};

mod consumer;
pub use consumer::LookaheadConsumer;

mod deadline;
pub use deadline::DeadlinePolicy;

mod inspector;
pub use inspector::{DeadlineInspector, SharedDeadlineInspector};

mod policy;
pub use policy::{AcceptAllPolicy, LookaheadLimits, LookaheadPolicy, LookaheadVerdict};

mod result;
pub use result::{
    LookaheadAccessStats, LookaheadDisposition, LookaheadDropReason, LookaheadResult,
    LookaheadTxStatus,
};
