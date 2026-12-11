//! CAS-free segment publisher and concurrent ordered backfiller.
//!
//! Each segment's rows are a deterministic function of its finalized blocks. Multiple exporters
//! converge to the same bytes without compare-and-swap by writing block rows in bounded batches,
//! then index rows, then the marker last (T3 in `EXOWARE_ARCHIVE_THREAT_MODEL.md`).
//!
//! - [`mod@publish`]: streaming row-then-marker publication, lost-ack recovery, and quarantine
//!   guards.
//! - [`mod@backfill`]: finite concurrent windowed backfill with strict ascending marker commits
//!   and `--verify-existing` validation.

use std::{
    future::Future,
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_consensus::Header;
use alloy_eips::BlockNumHash;
use alloy_primitives::{B256, hex};
use bytes::Bytes;
use exoware_sdk::limits::{MAX_REQUEST_MESSAGE_BYTES, MAX_VALUE_LEN};
use tokio::{
    sync::{OwnedSemaphorePermit, watch},
    task::JoinHandle,
};
use tracing::{error, warn};

use crate::{
    ArchiveConfig, ArchiveError, ArchiveMetrics, ArchiveStore, BlockData, BlockSource,
    BlockVerifier, DEFAULT_PRUNE_GRACE_SEGMENTS, ExowareArchive, ExowareMetrics, HighestMarker,
    SegmentBuilder, SegmentMarker,
};

mod publish;

mod backfill;
pub use backfill::BackfillPlan;

/// Default byte target per `Put` batch, well under the 256 `MiB` request limit.
pub const DEFAULT_MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// Default row cap per `Put` batch.
pub const DEFAULT_MAX_BATCH_ROWS: usize = 10_000;

/// Default blocks loaded, verified, encoded, and written per streaming batch.
pub const DEFAULT_EXPORT_BATCH_BLOCKS: u64 = 256;

/// Publisher tuning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublisherOptions {
    /// Target encoded `PutRequest` bytes per batch.
    pub max_batch_bytes: usize,
    /// Maximum rows per `Put` batch.
    pub max_batch_rows: usize,
    /// Maximum `Put` attempts per chunk before giving up on the round.
    pub max_put_attempts: usize,
    /// Initial retry backoff.
    pub initial_backoff: Duration,
    /// Maximum retry backoff.
    pub max_backoff: Duration,
    /// Pause between rounds when waiting for finality.
    pub idle_interval: Duration,
    /// Interval between periodic reconcile prunes.
    pub reconcile_interval: Duration,
    /// Grace segments kept below the earliest served segment before physical deletion.
    pub prune_grace_segments: u64,
    /// Blocks loaded, verified, encoded, and written at a time.
    pub export_batch_blocks: u64,
}

impl Default for PublisherOptions {
    fn default() -> Self {
        Self {
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
            max_batch_rows: DEFAULT_MAX_BATCH_ROWS,
            max_put_attempts: 4,
            initial_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(30),
            idle_interval: Duration::from_secs(2),
            reconcile_interval: Duration::from_secs(600),
            prune_grace_segments: DEFAULT_PRUNE_GRACE_SEGMENTS,
            export_batch_blocks: DEFAULT_EXPORT_BATCH_BLOCKS,
        }
    }
}

impl PublisherOptions {
    /// Checks option ranges.
    pub fn validate(&self) -> Result<(), ArchiveError> {
        let invalid =
            |reason: &str| Err(ArchiveError::InvalidConfig { reason: reason.to_string() });
        if self.max_batch_bytes == 0 || self.max_batch_bytes > MAX_REQUEST_MESSAGE_BYTES {
            return invalid("max_batch_bytes must be in 1..=256 MiB");
        }
        if self.max_batch_rows == 0 {
            return invalid("max_batch_rows must be positive");
        }
        if self.max_put_attempts == 0 {
            return invalid("max_put_attempts must be positive");
        }
        if self.prune_grace_segments == 0 {
            return invalid("prune_grace_segments must be at least 1");
        }
        if self.export_batch_blocks == 0 {
            return invalid("export_batch_blocks must be positive");
        }
        Ok(())
    }

    /// Splits rows of `segment` into `Put` chunks respecting `max_batch_rows` and
    /// `max_batch_bytes`. A single row exceeding `max_batch_bytes` gets its own `Put`; a value
    /// above `MAX_VALUE_LEN` is rejected.
    pub fn plan_row_chunks(
        &self,
        segment: u64,
        rows: &[(Bytes, Bytes)],
        prefix_len: usize,
    ) -> Result<Vec<Range<usize>>, ArchiveError> {
        let mut chunks = Vec::new();
        let mut start = 0;
        let mut bytes = 0;
        for (i, (key, value)) in rows.iter().enumerate() {
            if value.len() > MAX_VALUE_LEN {
                return Err(ArchiveError::ValueTooLarge {
                    segment,
                    key: hex::encode(key),
                    len: value.len(),
                    max: MAX_VALUE_LEN,
                });
            }
            let entry = PutSize::entry(prefix_len + key.len(), value.len());
            let full = i > start
                && (i - start >= self.max_batch_rows || bytes + entry > self.max_batch_bytes);
            if full {
                chunks.push(start..i);
                start = i;
                bytes = 0;
            }
            bytes += entry;
            if entry > self.max_batch_bytes {
                chunks.push(start..i + 1);
                start = i + 1;
                bytes = 0;
            }
        }
        if start < rows.len() {
            chunks.push(start..rows.len());
        }
        Ok(chunks)
    }

    /// Delay before retry number `attempt` (1-based).
    pub fn backoff(&self, attempt: usize) -> Duration {
        let factor = 1u32 << attempt.saturating_sub(1).min(16);
        self.initial_backoff.saturating_mul(factor).min(self.max_backoff)
    }
}

/// Result of publishing one segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    /// This publisher wrote the marker.
    Published {
        /// Data `Put`s issued, including replays.
        puts: usize,
        /// Rows in the segment.
        rows: u64,
    },
    /// An identical marker already existed (another exporter, or a lost acknowledgement).
    AlreadyPublished,
}

/// Result of one exporter round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// A segment was published or found already published.
    Advanced {
        /// Segment number.
        segment: u64,
        /// How it was advanced.
        outcome: PublishOutcome,
    },
    /// The next segment is not finalized yet.
    Waiting {
        /// Next segment.
        segment: u64,
        /// Node's finalized block.
        finalized: Option<u64>,
    },
}

/// What marker `k` holds compared to the locally built one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerState {
    /// No marker.
    Absent,
    /// Identical marker.
    Equal,
    /// A marker exists, read while the local marker was still being built.
    Present(SegmentMarker),
}

/// The local marker a marker recheck compares against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerCheck<'a> {
    /// Block rows are still streaming, so the local marker is not known yet.
    Pending,
    /// The local marker: an equal one is [`MarkerState::Equal`], a different one quarantines.
    Known(&'a SegmentMarker),
}

/// Whether a segment's row phase wrote its rows or found the segment already published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowsState {
    /// Every row is acknowledged; the marker is not written yet.
    Written,
    /// An equal marker exists.
    AlreadyPublished,
}

/// Output of the row phase of one segment: built marker, first parent, and put accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentWrite {
    /// Segment number.
    pub segment: u64,
    /// Locally built marker.
    pub marker: SegmentMarker,
    /// Parent hash of the segment's first block.
    pub first_parent_hash: B256,
    /// Data `Put`s issued, including replays.
    pub puts: usize,
    /// Encoded bytes of the acknowledged data `Put`s.
    pub bytes: u64,
    /// Outcome of the row phase.
    pub state: RowsState,
}

/// How [`SegmentPublisher::write_rows`] verifies block `k·N`'s parent before writing rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAnchor {
    /// Check against stored predecessor marker `k − 1` (sequential/live publication).
    PredecessorMarker,
    /// Check against local source header `k·N − 1` (concurrent backfill window; marker linkage
    /// is still enforced sequentially in commit phase).
    SourcePredecessor,
}

/// How block batches are loaded during row publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchLoading {
    /// Load one batch at a time (keeps per-segment memory bounded under concurrent backfill).
    Sequential,
    /// Pipeline loading the next batch while writing the current batch.
    Prefetch,
}

/// Publishes finalized segments from a [`BlockSource`] into an archive.
///
/// The public publication paths (`publish_segment`, `step`, `run_until`) all enforce finality,
/// predecessor contiguity, and parent-hash linkage before writing; raw row writes remain private:
///
/// ```compile_fail
/// # use base_exoware_archive::{BlockSource, ExowareStore, MarkerCheck, SegmentPublisher};
/// async fn bypass<B: BlockSource + 'static>(p: &SegmentPublisher<ExowareStore, B>) {
///     let _ = p.put_with_recovery(0, MarkerCheck::Pending, &[]).await;
/// }
/// ```
#[derive(Debug)]
pub struct SegmentPublisher<S, B: ?Sized> {
    /// Archive handle.
    pub archive: ExowareArchive<S>,
    /// Local block data.
    pub source: Arc<B>,
    /// Verifies blocks before they are written.
    pub verifier: BlockVerifier,
    /// Expected config; the stored row must equal it.
    pub config: ArchiveConfig,
    /// Tuning.
    pub options: PublisherOptions,
    /// Last block and hash of the highest marker this publisher has seen durably stored.
    pub archived: watch::Sender<Option<BlockNumHash>>,
}

impl<S: ArchiveStore, B: BlockSource + ?Sized> SegmentPublisher<S, B> {
    /// Opens a publisher. The config row must already be provisioned and equal `config`.
    pub async fn open(
        archive: ExowareArchive<S>,
        source: Arc<B>,
        verifier: BlockVerifier,
        config: ArchiveConfig,
        options: PublisherOptions,
    ) -> Result<Self, ArchiveError> {
        config.validate()?;
        options.validate()?;
        archive.require_config(&config).await?;
        Ok(Self { archive, source, verifier, config, options, archived: watch::Sender::new(None) })
    }

    /// Replaces the watch channel updated whenever a marker is seen durably stored.
    pub fn with_archived(mut self, archived: watch::Sender<Option<BlockNumHash>>) -> Self {
        self.archived = archived;
        self
    }

    /// Records marker `segment` with `last_hash` as durably stored in [`Self::archived`], if
    /// higher than the current value.
    pub fn record_archived(&self, segment: u64, last_hash: B256) {
        let archived = BlockNumHash::new(self.config.last_block(segment), last_hash);
        self.archived.send_if_modified(|current| {
            let higher = current.is_none_or(|current| current.number < archived.number);
            if higher {
                *current = Some(archived);
            }
            higher
        });
    }

    /// Records `highest` as the highest durably stored marker in [`ExowareMetrics::highest_marker`]
    /// and [`Self::archived`].
    pub fn announce_marker(&self, highest: &HighestMarker) {
        ExowareMetrics::highest_marker().set(highest.segment as f64);
        self.record_archived(highest.segment, highest.marker.last_hash);
    }

    /// Reads the next segment to publish and the current highest marker without advancing
    /// [`Self::archived`] or updating [`ExowareMetrics::highest_marker`].
    pub async fn peek_next_segment(&self) -> Result<(u64, Option<HighestMarker>), ArchiveError> {
        let session = self.archive.store.session();
        let highest = ExowareArchive::<S>::highest_marker(&session).await?;
        let next =
            highest.as_ref().map_or(self.config.start_segment, |h| h.segment.saturating_add(1));
        Ok((next, highest))
    }

    /// Next segment to publish: highest marker + 1, or the start segment.
    pub async fn next_segment(&self) -> Result<u64, ArchiveError> {
        let (next, highest) = self.peek_next_segment().await?;
        if let Some(highest) = &highest {
            self.announce_marker(highest);
        }
        Ok(next)
    }

    /// Batch ranges of `segment`: `export_batch_blocks` consecutive blocks each.
    pub fn batches(&self, segment: u64) -> impl Iterator<Item = (u64, u64)> {
        let (first, last) = (self.config.first_block(segment), self.config.last_block(segment));
        let size = self.options.export_batch_blocks;
        (first..=last).step_by(size as usize).map(move |start| (start, last.min(start + size - 1)))
    }

    /// Loads and verifies blocks `first..=last` on the blocking pool. When `expected_parent` is
    /// `Some(hash)`, pooled remote block sources reject upstreams whose first block does not
    /// extend `hash`. Optional `slot` is held until the blocking task finishes so concurrent
    /// backfill shutdown drains cleanly.
    pub fn spawn_load(
        &self,
        first: u64,
        last: u64,
        expected_parent: Option<B256>,
        slot: Option<Arc<OwnedSemaphorePermit>>,
    ) -> JoinHandle<Result<Vec<BlockData>, ArchiveError>>
    where
        B: 'static,
    {
        let source = Arc::clone(&self.source);
        let verifier = self.verifier.clone();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let blocks = source.load_range(first, last, expected_parent)?;
            if !source.verifies_blocks_on_load() {
                for block in &blocks {
                    verifier.verify_block(block).map_err(|e| ArchiveError::InvalidBlock {
                        block: block.number(),
                        reason: e.to_string(),
                    })?;
                }
            }
            Ok(blocks)
        })
    }

    /// Reads header `number` from the local source on the blocking pool.
    pub async fn source_header(&self, number: u64) -> Result<Header, ArchiveError>
    where
        B: 'static,
    {
        let source = Arc::clone(&self.source);
        tokio::task::spawn_blocking(move || source.header(number))
            .await
            .map_err(|e| ArchiveError::Local { reason: format!("header load failed: {e}") })??
            .ok_or_else(|| ArchiveError::Local {
                reason: format!("header for block {number} is missing"),
            })
    }

    /// Pushes verified `blocks` into `builder` on the blocking pool and returns the batch's
    /// block-family rows and first block's parent hash.
    pub async fn encode_batch(
        &self,
        mut builder: SegmentBuilder,
        blocks: Vec<BlockData>,
        slot: Option<Arc<OwnedSemaphorePermit>>,
    ) -> Result<(SegmentBuilder, Vec<(Bytes, Bytes)>, B256), ArchiveError> {
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let parent = blocks.first().map(|b| b.header.parent_hash).unwrap_or_default();
            let rows = builder.push_batch(&blocks)?;
            Ok((builder, rows, parent))
        })
        .await
        .map_err(|e| ArchiveError::Local { reason: format!("segment build task failed: {e}") })?
    }

    /// Node's finalized block, read on the blocking pool.
    pub async fn finalized(&self) -> Result<Option<u64>, ArchiveError>
    where
        B: 'static,
    {
        let source = Arc::clone(&self.source);
        tokio::task::spawn_blocking(move || source.finalized_block_number())
            .await
            .map_err(|e| ArchiveError::Local { reason: format!("finalized lookup failed: {e}") })?
    }

    /// Fails with [`ArchiveError::NotFinalized`] unless `finalized` covers the segment's last
    /// block.
    pub fn require_finalized(
        &self,
        segment: u64,
        finalized: Option<u64>,
    ) -> Result<(), ArchiveError> {
        let last_block = self.config.last_block(segment);
        if finalized.is_none_or(|finalized| finalized < last_block) {
            return Err(ArchiveError::NotFinalized { segment, last_block, finalized });
        }
        Ok(())
    }

    /// Publishes the next finalized segment if ready, then prunes below the retention cutoff.
    pub async fn step(&self) -> Result<StepOutcome, ArchiveError>
    where
        B: 'static,
    {
        let segment = self.next_segment().await?;
        let finalized = self.finalized().await?;
        if let Some(finalized) = finalized {
            ArchiveMetrics::lag_blocks().set(self.lag_blocks(segment, finalized) as f64);
        }
        if self.require_finalized(segment, finalized).is_err() {
            return Ok(StepOutcome::Waiting { segment, finalized });
        }
        let outcome = self.publish_finalized(segment).await?;
        if let Err(err) =
            self.archive.prune(&self.config, Some(segment), self.options.prune_grace_segments).await
        {
            warn!(segment, error = %err, "post-publish prune failed; reconcile_prune will retry");
        }
        Ok(StepOutcome::Advanced { segment, outcome })
    }

    /// Finalized blocks not yet published when `next` is the next segment to publish.
    pub const fn lag_blocks(&self, next: u64, finalized: u64) -> u64 {
        finalized.saturating_add(1).saturating_sub(self.config.first_block(next))
    }

    /// Prunes against the current highest marker (periodic reconciliation against stalled
    /// writers).
    pub async fn reconcile_prune(&self) -> Result<Option<u64>, ArchiveError> {
        let session = self.archive.store.session();
        let highest = ExowareArchive::<S>::highest_marker(&session).await?.map(|h| h.segment);
        self.archive.prune(&self.config, highest, self.options.prune_grace_segments).await
    }

    /// Runs [`Self::step`] until `shutdown` resolves, backing off exponentially on transient
    /// errors and halting on quarantine or config errors.
    pub async fn run_until(&self, shutdown: impl Future<Output = ()>) -> Result<(), ArchiveError>
    where
        B: 'static,
    {
        tokio::pin!(shutdown);
        let mut failures = 0;
        let mut last_reconcile = Instant::now();
        loop {
            if last_reconcile.elapsed() >= self.options.reconcile_interval {
                last_reconcile = Instant::now();
                let reconciled = tokio::select! {
                    biased;
                    () = &mut shutdown => return Ok(()),
                    reconciled = self.reconcile_prune() => reconciled,
                };
                if let Err(err) = reconciled {
                    warn!(error = %err, "reconcile prune failed");
                }
            }
            let stepped = tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                stepped = self.step() => stepped,
            };
            let delay = match stepped {
                Ok(StepOutcome::Advanced { .. }) => {
                    failures = 0;
                    Duration::ZERO
                }
                Ok(StepOutcome::Waiting { .. }) => {
                    failures = 0;
                    self.options.idle_interval
                }
                Err(
                    err @ (ArchiveError::Quarantined { .. }
                    | ArchiveError::LinkageQuarantined { .. }
                    | ArchiveError::ConfigMismatch { .. }
                    | ArchiveError::ConfigMissing
                    | ArchiveError::LinkDisabled { .. }
                    | ArchiveError::Decode { .. }
                    | ArchiveError::InvalidBlock { .. }
                    | ArchiveError::ValueTooLarge { .. }
                    | ArchiveError::TooManyParts { .. }
                    | ArchiveError::LimitExceeded { .. }),
                ) => {
                    error!(error = %err, "archive export halted");
                    return Err(err);
                }
                Err(err @ ArchiveError::LocalDataPruned { .. }) => {
                    failures += 1;
                    error!(
                        error = %err,
                        failures,
                        "exporter lags node retention; archive has a gap until backfilled"
                    );
                    self.options.backoff(failures)
                }
                Err(err) => {
                    failures += 1;
                    warn!(error = %err, failures, "archive export round failed");
                    self.options.backoff(failures)
                }
            };
            tokio::select! {
                () = &mut shutdown => return Ok(()),
                () = tokio::time::sleep(delay) => {}
            }
        }
    }
}

/// Protobuf `PutRequest` size accounting by length only.
#[derive(Debug, Clone, Copy, Default)]
pub struct PutSize;

impl PutSize {
    /// Length of a protobuf varint.
    pub const fn varint_len(mut value: usize) -> usize {
        let mut len = 1;
        while value >= 0x80 {
            value >>= 7;
            len += 1;
        }
        len
    }

    /// Encoded size of one entry with a physical key of `key_len` bytes.
    pub const fn entry(key_len: usize, value_len: usize) -> usize {
        let key = if key_len == 0 { 0 } else { 1 + Self::varint_len(key_len) + key_len };
        let value = if value_len == 0 { 0 } else { 1 + Self::varint_len(value_len) + value_len };
        let entry = key + value;
        1 + Self::varint_len(entry) + entry
    }

    /// Logical key and value bytes of `rows`.
    pub fn rows_bytes(rows: &[(Bytes, Bytes)]) -> u64 {
        rows.iter().map(|(key, value)| (key.len() + value.len()) as u64).sum()
    }
}
