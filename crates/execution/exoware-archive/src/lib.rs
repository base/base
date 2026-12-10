#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

pub use base_archive::{
    AccountChange, AccountInfo, ArchiveDomain, ArchiveError, ArchiveMetrics, ArchiveStateSession,
    ArchivedBlock, ArchivedLog, ArchivedTransaction, BackfillOutcome, BackfillRequest,
    BackfillStats, BlockBody, BlockData, BlockSource, BlockVerifier, DEFAULT_BACKFILL_CONCURRENCY,
    ExportPreflight, HashLookup, HistoryBackfiller, HistoryExporter, HistoryReader,
    LocalAvailability, LogFilter, NodeState, SegmentLoader, StorageChange,
};

mod keys;
pub use keys::{
    ArchiveKey, FORMAT_VERSION, Family, NUMBER_LEN, PART_INDEX_LEN, StateKey, StateKind,
    VALUE_PART_LEN,
};

mod parts;
pub use parts::{MAX_ASSEMBLED_VALUE_BYTES, PartAssembly, ValueParts};

mod offsets;
pub use offsets::{COMPACT_MAX, OffsetSet, TAG_COMPACT, TAG_ROARING};

mod config;
pub use config::{ArchiveConfig, CONFIG_LEN_WITH_RETENTION, MAX_BLOCKS_PER_SEGMENT};

mod marker;
pub use marker::{DIGEST_FAMILIES, FamilyDigest, MARKER_LEN, SegmentDigest, SegmentMarker};

mod block;
pub use block::{ACCOUNT_CHANGE_LEN, BlockCodec, STORAGE_CHANGE_LEN};

mod rows;
pub use rows::{RowBuilder, SegmentBuilder, SegmentRows, SegmentTail};

mod metrics;
pub use metrics::ExowareMetrics;

mod store;
pub use store::{
    ArchiveStore, DEFAULT_NAMESPACE, DEFAULT_STORE_TIMEOUT, ExowareSession, ExowareStore,
    GET_MANY_BATCH, StoreSession,
};

mod archive;
pub use archive::{
    DEFAULT_PRUNE_GRACE_SEGMENTS, ExowareArchive, HighestMarker, PRUNE_CAPTURE, ProvisionOutcome,
};

mod publisher;
pub use publisher::{
    BackfillPlan, BatchLoading, DEFAULT_EXPORT_BATCH_BLOCKS, DEFAULT_MAX_BATCH_BYTES,
    DEFAULT_MAX_BATCH_ROWS, MarkerCheck, MarkerState, PublishOutcome, PublisherOptions, PutSize,
    RowAnchor, RowsState, SegmentPublisher, SegmentWrite, StepOutcome,
};

mod exporter;
pub use exporter::ExowareExporter;

mod audit;
pub use audit::{AuditCell, AuditFinding, AuditPass, AuditReport, SegmentAuditor};

mod cache;
pub use cache::{
    CACHE_ENTRY_OVERHEAD, CacheEntries, CacheEntry, CacheKey, ChangeRow, ChangesetWindow,
    ExecutionState, KeyPostings, ReadCache, ReadMemo,
};

mod reader;
pub use reader::{
    ArchiveHead, ArchiveReader, ArchiveRequest, ArchiveSnapshot, DEFAULT_CACHE_BYTES,
    DEFAULT_HEAD_TTL, DEFAULT_MAX_LOG_ALTERNATIVES, DEFAULT_MAX_LOG_CANDIDATES,
    DEFAULT_PREFETCH_BLOCKS, DEFAULT_PREFETCH_BYTES, HEADER_PAGE, LOG_BLOCKS_PER_READ,
    LOG_CHUNKS_IN_FLIGHT, LOG_POSTINGS_IN_FLIGHT, NoNodeState, RawBlockRows,
    RawBlockWithReceiptsRows, RawLogBlockRows, ReaderLimits, StateChangeLookup,
};

mod handle;
pub use handle::{
    DynNodeState, ExowareHistoryReader, ExowareReaderOptions, ExowareStateSession, OpenAttemptGuard,
};

mod protocol;
pub use protocol::{
    BearerToken, BlockRangeRequest, BlockRequest, BlockResponse, BlocksWithReceiptsResponse,
    CONTENT_TYPE_BINARY, ConcludeStateRequest, DEFAULT_MAX_RESPONSE_BYTES, HashRequest,
    LogsRequest, LogsResponse, MAX_BLOCKS_WITH_RECEIPTS, MAX_ERROR_BODY_BYTES,
    MAX_ERROR_REASON_BYTES, MAX_PREFETCH_WINDOW_BLOCKS, MAX_PREFETCH_WINDOW_BYTES,
    MAX_REQUEST_BODY_BYTES, MAX_STATE_BATCH_KEYS, MAX_WILDCARD_LOG_BLOCKS, OpenStateRequest,
    OpenStateResponse, READER_TOKEN_ENV, ROUTE_BLOCK, ROUTE_BLOCKS_WITH_RECEIPTS, ROUTE_CONFIG,
    ROUTE_HEALTH, ROUTE_LOGS, ROUTE_STATE_CONCLUDE, ROUTE_STATE_OPEN, ROUTE_STATE_RESOLVE,
    ROUTE_TX_BY_HASH, ROUTE_TX_LOCATION, ResolveStateRequest, ResolveStateResponse, StateLookupKey,
    StateLookupValue, StateSnapshot, TxByHashResponse, TxLocationResponse, WIRE_PROTOCOL_VERSION,
    WireError, WireReader, WireWriter,
};

#[cfg(feature = "remote-server")]
mod server;
#[cfg(feature = "remote-server")]
pub use server::{
    ArchiveServer, ArchiveServerArgs, ArchiveServerConfig, ArchiveServerState, ConnectionActivity,
    ConnectionGuard, DEFAULT_SERVER_IDLE_TIMEOUT, DEFAULT_SERVER_LISTEN_ADDR,
    DEFAULT_SERVER_MAX_CONCURRENT_REQUESTS, DEFAULT_SERVER_MAX_CONNECTIONS,
    DEFAULT_SERVER_MAX_CONNECTIONS_PER_IP, DEFAULT_SERVER_REQUEST_TIMEOUT,
    DEFAULT_SERVER_RETRY_AFTER, DEFAULT_SERVER_STORE_CONNECTIONS, InFlightGuard,
    IpConnectionLimiter, STATE_BATCH_CONCURRENCY,
};

#[cfg(feature = "remote-client")]
mod remote;
#[cfg(feature = "remote-client")]
pub use remote::{
    DEFAULT_REMOTE_CONNECTIONS, MAX_REMOTE_CONNECTIONS, PendingWarm, RemoteHistoryReader,
    RemoteHttpClient, RemoteReaderOptions, RemoteStateSession, WARM_COALESCE_WINDOW,
    WarmLeaderGuard, WarmQueue,
};

mod export_protocol;
pub use export_protocol::{
    DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST, EXPORT_TOKEN_ENV, ExportBlocksResponse,
    ExportHeaderResponse, ExportStatusResponse, MAX_EXPORT_BLOCKS_PER_REQUEST, ROUTE_EXPORT_BLOCKS,
    ROUTE_EXPORT_HEADER, ROUTE_EXPORT_STATUS, RawExportBlock,
};

#[cfg(feature = "export-server")]
mod export_server;
#[cfg(feature = "export-server")]
pub use export_server::{
    DEFAULT_EXPORT_SERVER_IDLE_TIMEOUT, DEFAULT_EXPORT_SERVER_MAX_CONCURRENT_REQUESTS,
    DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS, DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS_PER_IP,
    DEFAULT_EXPORT_SERVER_MAX_IN_FLIGHT_RESPONSE_BYTES, DEFAULT_EXPORT_SERVER_REQUEST_TIMEOUT,
    ExportCancelGuard, ExportRequestStart, ExportServer, ExportServerConfig, ExportServerState,
};

#[cfg(feature = "remote-client")]
mod writer;
#[cfg(feature = "writer")]
pub use writer::{
    ArchiveWriter, ArchiveWriterArgs, DEFAULT_WRITER_POLL_INTERVAL, DEFAULT_WRITER_SEGMENT_BLOCKS,
    DEFAULT_WRITER_STORE_CONNECTIONS,
};
#[cfg(feature = "remote-client")]
pub use writer::{
    DEFAULT_EXPORT_CONNECTIONS_PER_NODE, DEFAULT_EXPORT_REQUEST_TIMEOUT, DEFAULT_UPSTREAM_COOLDOWN,
    MAX_EXPORT_CONNECTIONS_PER_NODE, RemoteBlockSource, RemoteBlockSourceOptions, UpstreamNode,
};

#[cfg(test)]
pub mod test_utils;
