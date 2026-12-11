#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod error;
pub use error::{ArchiveDomain, ArchiveError};

mod types;
pub use types::{
    AccountChange, AccountInfo, ArchivedBlock, ArchivedLog, ArchivedTransaction, BlockBody,
    BlockData, HashLookup, LogFilter, StorageChange,
};

mod metrics;
pub use metrics::ArchiveMetrics;

mod verify;
pub use verify::BlockVerifier;

mod source;
pub use source::{BlockSource, LocalAvailability, NodeState, SegmentLoader};
#[cfg(test)]
pub use source::{MockBlockSource, MockNodeState};

mod reader;
pub use reader::{ArchiveStateSession, HistoryReader};

mod exporter;
pub use exporter::{
    BackfillOutcome, BackfillRequest, BackfillStats, DEFAULT_BACKFILL_CONCURRENCY, ExportPreflight,
    HistoryBackfiller, HistoryExporter,
};

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;
