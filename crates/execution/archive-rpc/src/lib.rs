#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod backend;
pub use backend::{
    ArchiveBackend, DEFAULT_CALL_BUDGET, DEFAULT_MAX_SPECULATIVE_KEYS, DEFAULT_SPECULATIVE_PASSES,
    DEFAULT_SPECULATIVE_READS, DEFAULT_TRACE_BUDGET, ExecutionBudgets, RetentionRequirements,
    SPECULATIVE_QUEUE_MULTIPLIER, SpeculationConfig,
};

#[cfg(feature = "exoware")]
mod exoware;
#[cfg(feature = "exoware")]
pub use exoware::{
    DEFAULT_MIN_RETENTION_MARGIN, DEFAULT_SEGMENT_BLOCKS, DEFAULT_STORE_CONNECTIONS,
    ExowareArchiveArgs,
};

#[cfg(feature = "exoware")]
mod remote;
#[cfg(feature = "exoware")]
pub use remote::{DEFAULT_REMOTE_MIN_RETENTION_BLOCKS, RemoteArchiveArgs};

#[cfg(feature = "exoware")]
mod export_server;
#[cfg(feature = "exoware")]
pub use export_server::{
    DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS, ExportServerArgs, ExportSource,
};

mod args;
pub use args::ArchiveArgs;

mod retention;
pub use retention::{
    AnswerNeeds, HashMiss, LocalRetention, NEGATIVE_TX_HASH_CAPACITY, NEGATIVE_TX_HASH_TTL,
    NegativeTxCache, RetentionCache, StateDomain,
};

mod source;
pub use source::{ArchiveProvider, ProviderSource};

mod convert;
pub use convert::{ArchiveConverter, PreparedBlock};

mod eth;
pub use eth::{
    Addressed, ArchiveEth, ArchiveEthApiServer, ArchiveRpcBoundary, FEE_HISTORY_CHUNK,
    FeeHistoryLimits, HashLookupPolicy, LOG_FILTERS, LocalEthApi, LocalIdentity, PendingPool,
};

mod executor;
pub use executor::ArchiveExecutor;

mod state;
pub use state::{
    ArchiveSpeculator, ArchiveStateProvider, ExecutionFailure, Guess, Speculation, SpeculativeRead,
};

mod history;
pub use history::{ArchiveHistory, ExecutionCleanup};

mod exex;
pub use exex::ArchiveExEx;

mod extension;
pub use extension::{ArchiveExtension, RETENTION_TTL};

mod backfill;
pub use backfill::{
    ArchiveBackfill, ArchiveBackfillArgs, BackfillError, MAX_BACKFILL_CONCURRENCY, PersistedHead,
    SourceEligibility,
};
