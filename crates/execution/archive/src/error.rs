//! Backend-agnostic archive error and data-domain definitions.

use alloy_primitives::B256;

/// Logical data domain of an archive read or integrity failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveDomain {
    /// Archive configuration or catalog metadata.
    Config,
    /// Segment marker or manifest.
    Marker,
    /// Block header.
    Header,
    /// Block body (transactions and withdrawals).
    Body,
    /// Block receipts.
    Receipts,
    /// Transaction senders.
    Senders,
    /// Account historical changesets.
    AccountChanges,
    /// Storage historical changesets.
    StorageChanges,
    /// Block-hash to block-number index.
    BlockHash,
    /// Transaction-hash to `(block, index)` locator index.
    TxHash,
    /// State-history index (account/storage changeset locator).
    StateHistory,
    /// Log address, topic, or bloom index.
    LogIndex,
}

impl ArchiveDomain {
    /// Metric label and diagnostic name for this domain.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Marker => "marker",
            Self::Header => "header",
            Self::Body => "body",
            Self::Receipts => "receipts",
            Self::Senders => "senders",
            Self::AccountChanges => "account_changes",
            Self::StorageChanges => "storage_changes",
            Self::BlockHash => "block_hash",
            Self::TxHash => "tx_hash",
            Self::StateHistory => "state_history",
            Self::LogIndex => "log_index",
        }
    }
}

/// Errors returned by archive backends, verifiers, exporters, and readers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArchiveError {
    /// A backend request failed or timed out. The outcome of a failed write is unknown: the
    /// backend may have applied it.
    #[error("store {op} failed: {reason}")]
    Store {
        /// Backend operation (`connect`, `put`, `get`, `get_many`, `range`, `prune`, `request`, ...).
        op: &'static str,
        /// Redacted client error text.
        reason: String,
    },
    /// Archive configuration or catalog metadata is absent; an operator must provision it first.
    #[error("archive config is missing; provision it first")]
    ConfigMissing,
    /// The stored archive configuration differs from the expected chain identity or layout.
    #[error("archive config mismatch: stored {stored}, expected {expected}")]
    ConfigMismatch {
        /// Stored configuration, rendered.
        stored: String,
        /// Expected configuration, rendered.
        expected: String,
    },
    /// A configuration value is out of range or inconsistent.
    #[error("invalid archive config: {reason}")]
    InvalidConfig {
        /// Why the configuration is invalid.
        reason: String,
    },
    /// Segment `segment` cannot be published because predecessor `missing` is absent.
    #[error("segment {segment} cannot be published before segment {missing}")]
    Contiguity {
        /// Segment being published.
        segment: u64,
        /// Missing predecessor.
        missing: u64,
    },
    /// Segment `segment` already exists with different contents; export halts without overwriting.
    #[error(
        "segment {segment} marker differs from the locally built one (stored digest {stored}, local {local}); export quarantined"
    )]
    Quarantined {
        /// Segment number.
        segment: u64,
        /// Digest recorded in the store.
        stored: B256,
        /// Digest computed from local blocks.
        local: B256,
    },
    /// Segment `segment`'s first block does not extend its predecessor's last hash; export halts.
    #[error(
        "segment {segment} first block parent {parent_hash} does not match marker {} last hash {predecessor_hash}; export quarantined",
        segment.saturating_sub(1)
    )]
    LinkageQuarantined {
        /// Segment being published.
        segment: u64,
        /// Predecessor segment's last block hash.
        predecessor_hash: B256,
        /// Parent hash of this segment's first block.
        parent_hash: B256,
    },
    /// The segment ends above the node's finalized block.
    #[error("segment {segment} ends at block {last_block}, above finalized block {finalized:?}")]
    NotFinalized {
        /// Segment number.
        segment: u64,
        /// Last block of the segment.
        last_block: u64,
        /// Node's finalized block.
        finalized: Option<u64>,
    },
    /// A backend payload exceeds the store's per-value size limit.
    #[error("row {key} of segment {segment} has {len} bytes, above the {max}-byte value limit")]
    ValueTooLarge {
        /// Segment number.
        segment: u64,
        /// Key identifier.
        key: String,
        /// Value length.
        len: usize,
        /// Store limit.
        max: usize,
    },
    /// A split value exceeds the maximum continuation-part count.
    #[error("value of {len} bytes needs more than u16::MAX continuation parts (max {max} bytes)")]
    TooManyParts {
        /// Value length.
        len: usize,
        /// Largest value length that fits.
        max: usize,
    },
    /// The node no longer holds the local data needed to export a block.
    #[error("local {table} for block {block} is pruned (earliest local block {earliest})")]
    LocalDataPruned {
        /// Table name.
        table: &'static str,
        /// Block requested.
        block: u64,
        /// Earliest locally available block of that table.
        earliest: u64,
    },
    /// The exporter's next block is in neither the node nor the archive.
    #[error(
        "archive gap: the exporter's next block is {block}, but the node's local {family} start at block {earliest}, so blocks {block}..={} are in neither the node nor the archive; backfill them with `base archive-backfill` from a datadir that holds them, or start from a datadir that still has them",
        earliest.saturating_sub(1)
    )]
    ExportGap {
        /// First block the exporter needs.
        block: u64,
        /// Missing local family.
        family: &'static str,
        /// Earliest block of that family the node holds.
        earliest: u64,
    },
    /// The node failed to read local data.
    #[error("local read failed: {reason}")]
    Local {
        /// Provider error text.
        reason: String,
    },
    /// Block data handed to verification or encoding is inconsistent.
    #[error("invalid block {block}: {reason}")]
    InvalidBlock {
        /// Block number.
        block: u64,
        /// What is wrong.
        reason: String,
    },
    /// A stored value cannot be decoded.
    #[error("cannot decode {domain:?} value: {reason}")]
    Decode {
        /// Domain of the malformed value.
        domain: ArchiveDomain,
        /// Decoder error text.
        reason: String,
    },
    /// The archive returned missing or unverifiable data for a block it claims to hold.
    #[error("archive {domain:?} unavailable: {reason}")]
    Unavailable {
        /// Domain that failed verification.
        domain: ArchiveDomain,
        /// What failed.
        reason: String,
    },
    /// The archive's identity does not match the node's; the archive link is disabled.
    #[error("archive link disabled: {reason}")]
    LinkDisabled {
        /// Mismatch description.
        reason: String,
    },
    /// The block is above the archive's highest published segment.
    #[error("block {block} is not yet archived (highest archived block {highest:?})")]
    NotArchived {
        /// Block requested.
        block: u64,
        /// Highest archived block, if any segment is published.
        highest: Option<u64>,
    },
    /// The block is below the archive's retention window, or a prune removed it during the read.
    #[error("block {block} is pruned from the archive (earliest archived block {earliest})")]
    Pruned {
        /// Block requested.
        block: u64,
        /// Earliest block the archive still serves.
        earliest: u64,
    },
    /// A log query exceeds the archive's limits.
    #[error("log query exceeds archive limits: {reason}")]
    LimitExceeded {
        /// Which limit.
        reason: String,
    },
    /// A log query matched more than the caller's `max` logs; reading stopped at the chunk
    /// of blocks that crossed it.
    #[error("log query matched more than {max} logs (first crossing at block {crossing})")]
    TooManyLogs {
        /// The caller's cap.
        max: usize,
        /// Block of the first log past the cap.
        crossing: u64,
    },
    /// Backfill was asked to start above the next segment to publish, which would leave a gap.
    #[error("backfill requested segment {requested}, above next segment {next}")]
    BackfillGap {
        /// Requested starting segment.
        requested: u64,
        /// Next segment required for contiguity.
        next: u64,
    },
}

impl ArchiveError {
    /// Builds a [`ArchiveError::Store`] from a backend error.
    pub fn store(op: &'static str, err: impl std::fmt::Display) -> Self {
        Self::Store { op, reason: err.to_string() }
    }

    /// Builds a [`ArchiveError::Unavailable`] for `domain`.
    pub fn unavailable(domain: ArchiveDomain, reason: impl Into<String>) -> Self {
        Self::Unavailable { domain, reason: reason.into() }
    }

    /// Builds a [`ArchiveError::Decode`] for `domain`.
    pub fn decode(domain: ArchiveDomain, reason: impl std::fmt::Display) -> Self {
        Self::Decode { domain, reason: reason.to_string() }
    }

    /// Whether this error reflects an unavailable or unconfigured backend rather than corrupt
    /// data or retention pruning.
    pub const fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Store { .. }
                | Self::Local { .. }
                | Self::ConfigMissing
                | Self::LinkDisabled { .. }
        )
    }
}
