//! Live write-side archive exporter trait.

use std::{fmt, sync::Arc};

use alloy_eips::BlockNumHash;
use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::sync::watch;

use crate::{ArchiveError, BlockSource};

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
