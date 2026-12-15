#![doc = include_str!("../README.md")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod args;
pub use args::{
    DEFAULT_CALL_BUDGET, DEFAULT_MIN_RETENTION_MARGIN, DEFAULT_SEGMENT_BLOCKS,
    DEFAULT_STORE_CONNECTIONS, DEFAULT_TRACE_BUDGET, ExowareArchiveArgs,
};

mod backfill;
pub use backfill::{
    ArchiveBackfill, ArchiveBackfillArgs, BackfillError, MAX_BACKFILL_CONCURRENCY, PersistedHead,
    SourceEligibility,
};

mod source;
pub use source::{ArchiveProvider, ProviderSource};

mod convert;
pub use convert::{ArchiveConverter, PreparedBlock};

mod retention;
pub use retention::{AnswerNeeds, HashMiss, LocalRetention, RetentionCache, StateDomain};

mod handle;
pub use handle::{ArchiveHandle, HashLookup, NodeArchiveReader};

mod eth;
pub use eth::{
    Addressed, ArchiveEth, ArchiveEthApiServer, ArchiveRpcBoundary, FEE_HISTORY_CHUNK, LOG_FILTERS,
    LocalEthApi, LocalIdentity, PendingPool,
};

mod executor;
pub use executor::ArchiveExecutor;

mod state;
pub use state::{
    ArchiveSpeculator, ArchiveStateProvider, DEFAULT_SPECULATIVE_PASSES, DEFAULT_SPECULATIVE_READS,
    ExecutionFailure, Guess, Speculation, SpeculativeRead,
};

mod history;
pub use history::{ExowareHistory, RECENT_BLOCKS};

mod exex;
pub use exex::ArchiveExEx;

mod extension;
pub use extension::{ExowareArchiveExtension, RETENTION_TTL};
