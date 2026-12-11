//! Write-side archive traits for live export and offline backfill.

use std::{fmt, ops::RangeInclusive, sync::Arc, time::Duration};

use alloy_eips::BlockNumHash;
use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::sync::watch;

use crate::{ArchiveError, BlockSource};

/// Default `--concurrency` for offline archive backfill.
pub const DEFAULT_BACKFILL_CONCURRENCY: usize = 1;

/// Finite offline backfill job over a frozen finalized block cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackfillRequest {
    /// First unit (such as segment) to consider; `None` starts at the backend's `next` unit.
    /// Values below `next` skip published units (or verify them if `verify_existing`); values
    /// above `next` fail with [`ArchiveError::BackfillGap`].
    pub from_segment: Option<u64>,
    /// Highest finalized block to publish; only complete units at or below this cap are written.
    pub target_block: u64,
    /// Units written concurrently (`>= 1`).
    pub concurrency: usize,
    /// Rebuild already published units from `from_segment` and compare against stored digests.
    pub verify_existing: bool,
}

/// Totals of a backfill run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackfillStats {
    /// Blocks in committed units.
    pub blocks: u64,
    /// Encoded bytes written.
    pub bytes: u64,
    /// Backend write calls issued, including replays.
    pub puts: u64,
    /// Wall time of the run.
    pub elapsed: Duration,
}

impl BackfillStats {
    /// Committed blocks per second of wall time.
    pub fn blocks_per_sec(&self) -> f64 {
        self.blocks as f64 / self.elapsed.as_secs_f64().max(f64::EPSILON)
    }
}

/// Result of [`HistoryBackfiller::backfill`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillOutcome {
    /// No whole finalized unit is pending.
    NoWork {
        /// Next unit to publish.
        next: u64,
        /// Frozen block cap.
        target_block: u64,
    },
    /// Every planned unit is committed.
    Completed {
        /// Units committed by this run.
        segments: u64,
        /// Run totals.
        stats: BackfillStats,
    },
    /// Shutdown stopped the run before all planned units committed.
    Interrupted {
        /// Units committed before shutdown.
        committed: u64,
        /// Run totals.
        stats: BackfillStats,
    },
}

/// Callback checking that the local node still holds all required block and changeset data
/// starting at the next block to export.
pub type ExportPreflight = Box<dyn Fn(u64) -> Result<(), ArchiveError> + Send + Sync>;

/// Live archive exporter run alongside the node's prune-hold `ExEx`.
///
/// Implementations pull finalized segments from `source`, verify them, publish them durably to
/// their backing store, and emit every durably committed segment's last `(number, hash)` on
/// `archived` so the node can release pruning up to that block.
#[async_trait]
pub trait HistoryExporter: Send + Sync + fmt::Debug + 'static {
    /// Opens the backend against `source`, invokes `preflight(next_block)` before publishing, and
    /// runs until `shutdown` or a terminal error.
    async fn run(
        self: Box<Self>,
        source: Arc<dyn BlockSource>,
        preflight: ExportPreflight,
        archived: watch::Sender<Option<BlockNumHash>>,
        shutdown: BoxFuture<'static, ()>,
    ) -> Result<(), ArchiveError>;
}

/// Offline finite backfiller run by `archive-backfill` against a read-only archival datadir.
#[async_trait]
pub trait HistoryBackfiller: Send + Sync + fmt::Debug + 'static {
    /// Validates `request` against the backend's current archive head and returns
    /// `(next_unit, source_blocks)` describing the inclusive block range required from the source
    /// datadir before any writes or provisioning occur.
    async fn plan_blocks(
        &self,
        request: &BackfillRequest,
    ) -> Result<(u64, Option<RangeInclusive<u64>>), ArchiveError>;

    /// Executes `request` against `source` until completion, failure, or `shutdown`.
    async fn backfill(
        self: Box<Self>,
        source: Arc<dyn BlockSource>,
        request: BackfillRequest,
        shutdown: BoxFuture<'static, ()>,
    ) -> Result<BackfillOutcome, ArchiveError>;
}
