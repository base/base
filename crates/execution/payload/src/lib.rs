#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub use base_execution_lookahead::{
    DEFAULT_BREAKER_COOLOFF_BUILDS, DEFAULT_BREAKER_FAILURES,
    DEFAULT_DEADLINE_CHECK_INTERVAL_STEPS, DEFAULT_DEADLINE_MIN_GAS_LIMIT,
    DEFAULT_LOOKAHEAD_DEADLINE_MS, DEFAULT_MAX_DROPS_PER_BUILD, DEFAULT_MAX_STUCK_WORKERS,
    DEFAULT_QUEUE_CAPACITY, DEFAULT_STUCK_GRACE_MS, LookaheadConfig, LookaheadConfigError,
    LookaheadMode,
};

extern crate alloc;

mod affordability;
pub use affordability::CoinbaseTipAffordability;
pub mod builder;
pub use builder::{BasePayloadBuilder, BuildRole, LookaheadDropReporter};
pub mod config;
pub use config::{BuilderStateProvider, ResourceMeteringConfig};
mod rejection_cache;
pub use rejection_cache::{REJECTION_CACHE_MAX_CAPACITY, REJECTION_CACHE_TTL, RejectionCache};
pub mod error;
mod metering;
pub use metering::{MeteringProvider, NoopMeteringProvider, SharedMeteringProvider};
mod resource_metering;
pub use resource_metering::{
    ResourceMeteringDimension, ResourceMeteringError, ResourceMeteringOperation,
    ResourceMeteringSchedule, ResourceMeteringUsage, ResourceSample, ResourceThrottlingCheckError,
    ResourceThrottlingDecision, ResourceThrottlingLimitExceeded, ResourceThrottlingLimitScope,
};
mod resource_metering_metrics;
pub use resource_metering_metrics::{
    LookaheadEvictionMetrics, RejectionCacheMetrics, ResourceMeteringMetrics,
};
pub mod payload;
pub use payload::{BaseBuiltPayload, BasePayloadBuilderAttributes};

mod parkable;
pub use parkable::{
    NoopPayloadTransactions, ParkableBestPayloadTransactions, ParkablePayloadTransactions,
    PayloadTransactionInvalidated,
};

mod lookahead_candidates;
pub use lookahead_candidates::LookaheadCandidates;
mod lookahead_follower;
pub use lookahead_follower::{
    DEFAULT_FOLLOWER_POLL_INTERVAL, LookaheadFollower, LookaheadFollowerDivergence,
    LookaheadFollowerStats, LookaheadFollowerStop,
};
mod lookahead_build;
pub use lookahead_build::{
    DEFAULT_EVICTION_QUEUE_CAPACITY, LookaheadBuildHandle, LookaheadConsiderations,
    LookaheadCurrentSlot, LookaheadDropCap, LookaheadEvictionCounters, LookaheadEvictionJob,
    LookaheadEvictionQueue, LookaheadEvictionStats, LookaheadPathDecision, LookaheadRuntime,
    LookaheadScoutError, LookaheadScoutOutput, LookaheadStitchOutcome, ScoutBlockBuilder,
    ScoutSummaryParts, SlotRecordingTransactions,
};
mod lookahead_outcome;
pub use lookahead_outcome::{
    DormancyDisposer, DormancyHold, LookaheadDropEviction, LookaheadScoutResult, LookaheadVerdict,
    ScoutDormancy, ScoutPublisher, ScoutRun, ScoutRunSnapshot, ScoutRunState,
};

mod metrics;
pub use metrics::{
    BuilderMetrics, ValidityEvaluationCounters, ValidityEvaluationOutcome, ValidityMetrics,
};

mod inclusion;
pub use inclusion::{FLOW_STANDARD, FLOW_VALIDITY, InclusionFlow, InclusionTracker};

mod predicate_loads;
pub use predicate_loads::{PredicateLoadTracker, PredicateReadRecorder};

mod state_view;
pub use state_view::StateView;

mod traits;
pub use traits::*;
mod types;
pub use base_execution_txpool::{
    DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD, ParkedPredicateIndex, StateChangeEffects,
    ValidityPredicateEvaluation, ValidityPredicateKey,
};
pub use types::BasePayloadTypes;

pub mod validator;
pub use validator::BaseExecutionPayloadValidator;

#[cfg(test)]
pub mod test_utils;
