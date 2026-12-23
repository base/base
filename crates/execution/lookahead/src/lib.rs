#![doc = include_str!("../README.md")]

mod block_builder;
pub use block_builder::{
    LookaheadBlockBuilder, LookaheadExecOutcome, LookaheadInspectorControl, LookaheadTxMeta,
};

mod breaker;
pub use breaker::{
    BreakerState, BreakerWindowEntry, DEFAULT_BREAKER_WINDOW_BUILDS, LookaheadAdmission,
    LookaheadBreaker, LookaheadBreakerDecision, LookaheadBreakerPermit, LookaheadFailureKind,
};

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

mod executor;
pub use executor::{
    LookaheadBuildPath, LookaheadExecutor, LookaheadPoolInner, LookaheadSlotGuard,
    LookaheadWorkerFailure, LookaheadWorkerHandle,
};

mod feed;
pub use feed::{AcceptedTx, FeedSendError, LookaheadChannel, LookaheadFeed, LookaheadReceiver};

mod inspector;
pub use inspector::DeadlineInspector;

mod metrics;
pub use metrics::{LookaheadDivergenceCause, LookaheadMetrics, LookaheadTruncationCause};

mod policy;
pub use policy::{AcceptAllPolicy, LookaheadLimits, LookaheadPolicy, LookaheadVerdict};

mod result;
pub use result::{
    LookaheadAccessStats, LookaheadDisposition, LookaheadDropReason, LookaheadResult,
    LookaheadTxStatus,
};

mod session;
pub use session::{
    InFlightTx, LookaheadBuildSummary, LookaheadDrop, LookaheadProgress, LookaheadProgressGuard,
    LookaheadSession, LookaheadStopHandle, LookaheadStopToken,
};
