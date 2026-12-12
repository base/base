//! CAS-free segment publication.
//!
//! Rows are a pure function of finalized block data, so any number of exporters may publish
//! the same segment: they write identical bytes. A segment becomes visible only when its
//! marker is written, after every row is acknowledged and after marker `k − 1` exists.
//! Marker checks before and during publication are diagnostics, not fencing: concurrent
//! *incompatible* writers are unsupported without conditional writes.
//!
//! [`SegmentPublisher::backfill`] is the bulk path for history: a finite job over a frozen,
//! finalized block cap. With a concurrency above one it writes rows of later segments ahead
//! of earlier markers, which stay invisible until their marker; markers are still committed
//! strictly in segment order, each after marker `k − 1` with a matching `last_hash`.

use std::{
    collections::BTreeMap,
    future::Future,
    ops::{Range, RangeInclusive},
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_consensus::Header;
use alloy_eips::BlockNumHash;
use alloy_primitives::{B256, hex};
use bytes::Bytes;
use exoware_sdk::limits::{MAX_REQUEST_MESSAGE_BYTES, MAX_VALUE_LEN};
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    task::JoinHandle,
};
use tracing::{debug, error, info, warn};

use crate::{
    ArchiveConfig, ArchiveError, ArchiveKey, ArchiveMetrics, ArchiveStore, BlockData, BlockSource,
    BlockVerifier, DEFAULT_PRUNE_GRACE_SEGMENTS, ExowareArchive, SegmentBuilder, SegmentLoader,
    SegmentMarker, SegmentRows,
};

/// Default blocks loaded from the source at a time while a segment is published.
pub const DEFAULT_EXPORT_BATCH_BLOCKS: u64 = 256;

/// Default target size of one `Put` (16 `MiB`).
pub const DEFAULT_MAX_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// Default maximum rows in one `Put`.
pub const DEFAULT_MAX_BATCH_ROWS: usize = 65_536;

/// Publisher tuning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublisherOptions {
    /// Target encoded bytes per `Put`; a larger row goes in its own `Put`.
    pub max_batch_bytes: usize,
    /// Maximum rows per `Put`.
    pub max_batch_rows: usize,
    /// Attempts per `Put` before the segment is abandoned for this round.
    pub max_put_attempts: usize,
    /// First retry delay.
    pub initial_backoff: Duration,
    /// Largest retry delay.
    pub max_backoff: Duration,
    /// Segments kept below the earliest served segment before physical pruning (≥ 1).
    pub prune_grace_segments: u64,
    /// Delay between rounds when there is nothing to publish.
    pub idle_interval: Duration,
    /// Interval between reconcile prunes in [`SegmentPublisher::run_until`].
    pub reconcile_interval: Duration,
    /// Blocks loaded, encoded and written at a time; bounds the exporter's block memory.
    pub export_batch_blocks: u64,
}

impl Default for PublisherOptions {
    fn default() -> Self {
        Self {
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
            max_batch_rows: DEFAULT_MAX_BATCH_ROWS,
            max_put_attempts: 5,
            initial_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(10),
            prune_grace_segments: DEFAULT_PRUNE_GRACE_SEGMENTS,
            idle_interval: Duration::from_secs(2),
            reconcile_interval: Duration::from_secs(600),
            export_batch_blocks: DEFAULT_EXPORT_BATCH_BLOCKS,
        }
    }
}

impl PublisherOptions {
    /// Checks value ranges.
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

    /// Splits a segment's rows into `Put`s; see [`Self::plan_row_chunks`].
    pub fn plan_chunks(
        &self,
        rows: &SegmentRows,
        prefix_len: usize,
    ) -> Result<Vec<Range<usize>>, ArchiveError> {
        self.plan_row_chunks(rows.segment, &rows.rows, prefix_len)
    }

    /// Splits rows of `segment` into `Put`s of at most `max_batch_rows` rows and
    /// `max_batch_bytes` encoded bytes. A row larger than the byte target gets its own `Put`; a
    /// value above the store's 32 `MiB` limit is a terminal error for the segment. That check is
    /// a defensive invariant: [`SegmentBuilder`] splits block-family values into continuation
    /// parts of at most [`crate::VALUE_PART_LEN`] bytes, so its rows never exceed the limit.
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
    /// Block rows are still streaming, so the local marker is not known yet: any stored marker
    /// is [`MarkerState::Present`] and is compared once the segment is built.
    Pending,
    /// The local marker: an equal one is [`MarkerState::Equal`], a different one quarantines.
    Known(&'a SegmentMarker),
}

/// How a segment's first block is linked before its first row put.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAnchor {
    /// Marker `k − 1` must exist and its `last_hash` must equal the first block's parent. The
    /// live exporter and a sequential backfill write this way.
    PredecessorMarker,
    /// A speculative backfill write: an existing marker `k − 1` is checked as above; while it
    /// is absent, the first block's parent must equal the source's hash of the block before.
    /// Marker `k − 1` is still required at the ordered commit.
    SourcePredecessor,
}

/// When the next batch of a segment is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchLoading {
    /// After the current batch's rows are written; one batch of blocks is alive at a time.
    Sequential,
    /// While the current batch's rows are written: loading and verifying batch `i + 1`
    /// overlaps batch `i`'s puts, so up to two batches of blocks are alive at once.
    Prefetch,
}

/// A backfill window slot. Each blocking load or encode of a segment holds a clone until it
/// ends, so the slot is free only once the segment is committed and none of its blocking work
/// is still running, even work whose future was dropped.
pub type WindowSlot = Option<Arc<OwnedSemaphorePermit>>;

/// Whether a segment's row phase wrote its rows or found the segment already published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowsState {
    /// Every row is acknowledged; the marker is not written yet.
    Written,
    /// An equal marker exists.
    AlreadyPublished,
}

/// The row phase of one segment, bound to that segment: its built marker, first parent and
/// put accounting. Only [`SegmentPublisher::write_rows`] builds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegmentWrite {
    /// Segment number.
    pub(crate) segment: u64,
    /// The locally built marker.
    pub(crate) marker: SegmentMarker,
    /// Parent hash of the segment's first block.
    pub(crate) first_parent_hash: B256,
    /// Data `Put`s issued, including replays.
    pub(crate) puts: usize,
    /// Encoded bytes of the acknowledged data `Put`s.
    pub(crate) bytes: u64,
    /// Outcome of the row phase.
    pub(crate) state: RowsState,
}

/// Default `archive-backfill` concurrency: sequential, with no speculative writes.
pub const DEFAULT_BACKFILL_CONCURRENCY: usize = 1;

/// A finite backfill job over a frozen block cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackfillRequest {
    /// First segment to consider; `None` starts at the next segment. A lower segment is
    /// already published and is skipped; a higher one would leave a gap and is refused.
    pub from_segment: Option<u64>,
    /// Highest block the job may publish, at most the source's persisted finalized block.
    /// Only whole segments at or below it are published.
    pub target_block: u64,
    /// Segments written at once, at least 1. Above 1, rows of later segments are written ahead
    /// of earlier markers.
    pub concurrency: usize,
    /// Rebuild already published segments from `from_segment` and compare them with their
    /// markers, writing nothing.
    pub verify_existing: bool,
}

/// The segments a [`BackfillRequest`] covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillPlan {
    /// Published segments to rebuild and compare (empty unless `verify_existing`).
    pub verify: Range<u64>,
    /// Segments to publish, in order, if any.
    pub publish: Option<RangeInclusive<u64>>,
}

impl BackfillPlan {
    /// Every segment the job reads from the source, verified or published, if any.
    pub fn source_segments(&self) -> Option<RangeInclusive<u64>> {
        let first = if self.verify.is_empty() {
            self.publish.as_ref().map(|publish| *publish.start())?
        } else {
            self.verify.start
        };
        let last = match &self.publish {
            Some(publish) => *publish.end(),
            None => self.verify.end.checked_sub(1)?,
        };
        Some(first..=last)
    }
}

impl BackfillRequest {
    /// Last whole segment of `config` at or below `target_block`, if any at or above the start
    /// segment.
    pub const fn last_whole_segment(config: &ArchiveConfig, target_block: u64) -> Option<u64> {
        let segment = config.segment_of(target_block);
        let last = if config.last_block(segment) == target_block {
            segment
        } else {
            match segment.checked_sub(1) {
                Some(previous) => previous,
                None => return None,
            }
        };
        if last < config.start_segment { None } else { Some(last) }
    }

    /// Plans the job when `next` is the next segment to publish. Fails with
    /// [`ArchiveError::BackfillGap`] when `from_segment` is above `next`, and with
    /// [`ArchiveError::InvalidConfig`] when `concurrency` is 0.
    pub fn plan(&self, config: &ArchiveConfig, next: u64) -> Result<BackfillPlan, ArchiveError> {
        if self.concurrency == 0 {
            return Err(ArchiveError::InvalidConfig {
                reason: "backfill concurrency must be at least 1".to_string(),
            });
        }
        let from = self.from_segment.unwrap_or(next).max(config.start_segment);
        if from > next {
            return Err(ArchiveError::BackfillGap { requested: from, next });
        }
        let verify = if self.verify_existing { from..next } else { next..next };
        let publish = Self::last_whole_segment(config, self.target_block)
            .filter(|last| *last >= next)
            .map(|last| next..=last);
        Ok(BackfillPlan { verify, publish })
    }
}

/// Totals of a backfill run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackfillStats {
    /// Blocks in the committed segments.
    pub blocks: u64,
    /// Encoded bytes of the acknowledged data `Put`s.
    pub bytes: u64,
    /// Data `Put`s issued, including replays.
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

/// Result of [`SegmentPublisher::backfill`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillOutcome {
    /// No whole finalized segment is pending.
    NoWork {
        /// Next segment to publish.
        next: u64,
        /// The frozen block cap.
        target_block: u64,
    },
    /// Every planned segment is committed.
    Completed {
        /// Segments committed by this run (including ones found already published).
        segments: u64,
        /// Totals.
        stats: BackfillStats,
    },
    /// Shutdown stopped the run; segments past `committed` have no marker from it.
    Interrupted {
        /// Segments committed before shutdown.
        committed: u64,
        /// Totals.
        stats: BackfillStats,
    },
}

/// Publishes segments from a [`BlockSource`] into an archive.
///
/// The only public publication paths are [`Self::publish_segment`], [`Self::step`] and
/// [`Self::run_until`], which all check finality, the predecessor marker and the parent link
/// before writing. Raw row writes stay crate-internal:
///
/// ```no_run
/// # use base_exoware_archive::{BlockSource, ExowareStore, SegmentPublisher};
/// async fn checked<B: BlockSource + 'static>(p: &SegmentPublisher<ExowareStore, B>) {
///     let _ = p.publish_segment(0).await;
/// }
/// ```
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
    /// Last block and hash of the highest marker this publisher has seen durably stored:
    /// read as the highest marker, or confirmed by its own commit (lost acknowledgements and an
    /// equal existing marker included). It only moves up.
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

    /// Records marker `segment` with `last_hash` as durably stored in [`Self::archived`], if it
    /// is above the one recorded.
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

    /// Next segment to publish: highest marker + 1, or the start segment.
    pub async fn next_segment(&self) -> Result<u64, ArchiveError> {
        let session = self.archive.store.session();
        let highest = ExowareArchive::<S>::highest_marker(&session).await?;
        if let Some(highest) = &highest {
            ArchiveMetrics::highest_marker().set(highest.segment as f64);
            self.record_archived(highest.segment, highest.marker.last_hash);
        }
        Ok(highest.map_or(self.config.start_segment, |h| h.segment.saturating_add(1)))
    }

    /// Loads blocks `first..=last`, verifies them and pushes them into `builder` on the
    /// blocking pool. Returns the builder, the block-family rows of the batch and the parent
    /// hash of its first block; the blocks themselves are dropped before this returns, so at
    /// most one batch of [`crate::BlockData`] is alive at a time.
    pub async fn build_batch(
        &self,
        builder: SegmentBuilder,
        first: u64,
        last: u64,
    ) -> Result<(SegmentBuilder, Vec<(Bytes, Bytes)>, B256), ArchiveError>
    where
        B: 'static,
    {
        let blocks = Self::join_load(self.spawn_load(first, last, None)).await?;
        self.encode_batch(builder, blocks, None).await
    }

    /// Starts loading and verifying blocks `first..=last` on the blocking pool. The task runs
    /// to completion even if its handle is dropped; it holds `slot` until then, so a backfill
    /// window counts it.
    pub fn spawn_load(
        &self,
        first: u64,
        last: u64,
        slot: WindowSlot,
    ) -> JoinHandle<Result<Vec<BlockData>, ArchiveError>>
    where
        B: 'static,
    {
        let source = Arc::clone(&self.source);
        let verifier = self.verifier.clone();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let blocks = SegmentLoader::load_range(source.as_ref(), first, last)?;
            for block in &blocks {
                verifier.verify_block(block).map_err(|e| ArchiveError::InvalidBlock {
                    block: block.number(),
                    reason: e.to_string(),
                })?;
            }
            Ok(blocks)
        })
    }

    /// Waits for a load started by [`Self::spawn_load`].
    pub async fn join_load(
        handle: JoinHandle<Result<Vec<BlockData>, ArchiveError>>,
    ) -> Result<Vec<BlockData>, ArchiveError> {
        handle.await.map_err(|e| ArchiveError::Local {
            reason: format!("segment build task failed: {e}"),
        })?
    }

    /// Pushes verified `blocks` into `builder` on the blocking pool and drops them. Returns the
    /// builder, the batch's block-family rows and the parent hash of its first block.
    pub async fn encode_batch(
        &self,
        mut builder: SegmentBuilder,
        blocks: Vec<BlockData>,
        slot: WindowSlot,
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

    /// Reads the source's header of block `number` on the blocking pool; a missing header is
    /// [`ArchiveError::LocalDataPruned`].
    pub async fn source_header(&self, number: u64) -> Result<Header, ArchiveError>
    where
        B: 'static,
    {
        let source = Arc::clone(&self.source);
        tokio::task::spawn_blocking(move || source.header(number))
            .await
            .map_err(|e| ArchiveError::Local { reason: format!("header lookup failed: {e}") })??
            .ok_or_else(|| ArchiveError::LocalDataPruned {
                table: "headers",
                block: number,
                earliest: number.saturating_add(1),
            })
    }

    /// Batch ranges of `segment`: `export_batch_blocks` consecutive blocks each.
    pub fn batches(&self, segment: u64) -> impl Iterator<Item = (u64, u64)> {
        let (first, last) = (self.config.first_block(segment), self.config.last_block(segment));
        let size = self.options.export_batch_blocks;
        (first..=last).step_by(size as usize).map(move |start| (start, last.min(start + size - 1)))
    }

    /// Builds every row of `segment` in memory, batch by batch. Publication streams instead;
    /// this is for comparisons and tests.
    pub async fn build_segment(&self, segment: u64) -> Result<SegmentRows, ArchiveError>
    where
        B: 'static,
    {
        let mut builder = SegmentBuilder::new(&self.config, segment);
        let mut block_rows = Vec::new();
        for (first, last) in self.batches(segment) {
            let (next, rows, _) = self.build_batch(builder, first, last).await?;
            builder = next;
            block_rows.extend(rows);
        }
        let tail = builder.finish()?;
        let mut rows = tail.index_rows;
        rows.extend(block_rows);
        rows.sort();
        Ok(SegmentRows {
            segment,
            rows,
            first_parent_hash: tail.first_parent_hash,
            marker: tail.marker,
        })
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

    /// Fails with [`ArchiveError::NotFinalized`] unless the node's finalized block is at or
    /// above the segment's last block.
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

    /// Publishes `segment` from the local source once the node has finalized it.
    pub async fn publish_segment(&self, segment: u64) -> Result<PublishOutcome, ArchiveError>
    where
        B: 'static,
    {
        self.require_finalized(segment, self.finalized().await?)?;
        self.publish_finalized(segment).await
    }

    /// Publishes `segment` whose finality the caller has checked, streaming it in batches of
    /// `export_batch_blocks` blocks: each batch is loaded, verified, encoded, folded into the
    /// digest and its block-family rows written chunk by chunk before the next batch is
    /// loaded. Index rows and postings accumulate and are written after the last batch, then
    /// marker `k` last, so a partial segment stays invisible exactly as before.
    ///
    /// Checks, in order: marker `k − 1` exists; an existing marker `k` is compared with a
    /// rebuild that writes nothing (equal is [`PublishOutcome::AlreadyPublished`], different
    /// quarantines); before the first row, the first block's parent must equal marker
    /// `k − 1`'s last hash; ambiguous `Put` failures recheck marker `k`; before the marker put,
    /// marker `k` and the predecessor link are checked again.
    pub(crate) async fn publish_finalized(
        &self,
        segment: u64,
    ) -> Result<PublishOutcome, ArchiveError>
    where
        B: 'static,
    {
        self.require_predecessor(segment, None).await?;
        let written = self
            .write_rows(segment, RowAnchor::PredecessorMarker, BatchLoading::Sequential, None)
            .await?;
        self.commit(written).await
    }

    /// Row phase of [`Self::publish_finalized`]: streams every block-family and index row of
    /// `segment`, batch by batch, and returns the built marker and first parent. Marker `k` is
    /// handled in every phase: present at the start, the segment is rebuilt without writes and
    /// compared; appearing during block puts, writing stops and the rebuild is compared;
    /// appearing during index puts, it is compared with the known marker. Before the first row,
    /// the first block's parent is checked as `anchor` says. Marker `k − 1` is not required
    /// here when `anchor` is [`RowAnchor::SourcePredecessor`]; [`Self::commit`] requires it.
    pub(crate) async fn write_rows(
        &self,
        segment: u64,
        anchor: RowAnchor,
        loading: BatchLoading,
        slot: WindowSlot,
    ) -> Result<SegmentWrite, ArchiveError>
    where
        B: 'static,
    {
        let session = self.archive.store.session();
        let stored = ExowareArchive::<S>::marker(&session, segment).await?;
        let prefix_len = self.archive.store.key_prefix_len();
        let first_block = self.config.first_block(segment);
        let mut builder = SegmentBuilder::new(&self.config, segment);
        let mut writing = stored.is_none();
        let (mut puts, mut bytes) = (0, 0);
        let mut batches = self.batches(segment);
        let start = |batches: &mut dyn Iterator<Item = (u64, u64)>| {
            batches.next().map(|(first, last)| (first, self.spawn_load(first, last, slot.clone())))
        };
        let mut pending = start(&mut batches);
        while let Some((first, handle)) = pending.take() {
            let blocks = Self::join_load(handle).await?;
            let (next, rows, parent) = self.encode_batch(builder, blocks, slot.clone()).await?;
            builder = next;
            if loading == BatchLoading::Prefetch {
                pending = start(&mut batches);
            }
            if first == first_block && writing {
                self.require_anchor(segment, anchor, parent).await?;
            }
            if writing {
                for chunk in self.options.plan_row_chunks(segment, &rows, prefix_len)? {
                    let chunk = &rows[chunk];
                    match self.put_with_recovery(segment, MarkerCheck::Pending, chunk).await? {
                        (attempts, MarkerState::Absent) => {
                            puts += attempts;
                            bytes += PutSize::rows_bytes(chunk);
                        }
                        (attempts, _) => {
                            // Marker `k` appeared mid-stream: stop writing, finish the rebuild
                            // and compare below.
                            puts += attempts;
                            writing = false;
                            break;
                        }
                    }
                }
            }
            if loading == BatchLoading::Sequential {
                pending = start(&mut batches);
            }
        }
        let tail = builder.finish()?;
        let marker = tail.marker;
        let mut written = SegmentWrite {
            segment,
            marker,
            first_parent_hash: tail.first_parent_hash,
            puts,
            bytes,
            state: RowsState::AlreadyPublished,
        };
        if !writing {
            return match self.marker_state(segment, &marker).await? {
                MarkerState::Equal => Ok(written),
                state => Err(ArchiveError::unavailable(
                    crate::Family::Marker,
                    format!("marker {segment} disappeared during publication: {state:?}"),
                )),
            };
        }
        for chunk in self.options.plan_row_chunks(segment, &tail.index_rows, prefix_len)? {
            let chunk = &tail.index_rows[chunk];
            match self.put_with_recovery(segment, MarkerCheck::Known(&marker), chunk).await? {
                (attempts, MarkerState::Absent) => {
                    written.puts += attempts;
                    written.bytes += PutSize::rows_bytes(chunk);
                }
                _ => return Ok(written),
            }
        }
        written.state = RowsState::Written;
        Ok(written)
    }

    /// Commit phase of [`Self::publish_finalized`]: rereads marker `k` (equal is
    /// [`PublishOutcome::AlreadyPublished`], different quarantines), requires marker `k − 1`
    /// with a `last_hash` equal to the segment's first parent, then puts marker `k` with
    /// lost-acknowledgement recovery.
    pub(crate) async fn commit(
        &self,
        written: SegmentWrite,
    ) -> Result<PublishOutcome, ArchiveError> {
        let SegmentWrite { segment, marker, first_parent_hash, puts, state, .. } = written;
        if state == RowsState::AlreadyPublished {
            self.record_archived(segment, marker.last_hash);
            return Ok(PublishOutcome::AlreadyPublished);
        }
        if self.marker_state(segment, &marker).await? == MarkerState::Equal {
            self.record_archived(segment, marker.last_hash);
            return Ok(PublishOutcome::AlreadyPublished);
        }
        self.require_predecessor(segment, Some(first_parent_hash)).await?;
        let marker_row = [(ArchiveKey::marker(segment), Bytes::from(marker.encode()))];
        let stored =
            self.put_with_recovery(segment, MarkerCheck::Known(&marker), &marker_row).await?.1;
        self.record_archived(segment, marker.last_hash);
        if stored == MarkerState::Equal {
            return Ok(PublishOutcome::AlreadyPublished);
        }
        ArchiveMetrics::segments_published().increment(1);
        ArchiveMetrics::highest_marker().set(segment as f64);
        info!(segment, rows = marker.row_count, puts, digest = %marker.digest, "published segment");
        Ok(PublishOutcome::Published { puts, rows: marker.row_count })
    }

    /// Checks the first block's parent of `segment` before its first row, as `anchor` says.
    /// With [`RowAnchor::SourcePredecessor`] and marker `k − 1` absent, the parent must equal
    /// the source's hash of the block before, else [`ArchiveError::SourceLinkMismatch`].
    pub async fn require_anchor(
        &self,
        segment: u64,
        anchor: RowAnchor,
        parent_hash: B256,
    ) -> Result<(), ArchiveError>
    where
        B: 'static,
    {
        if anchor == RowAnchor::PredecessorMarker || segment <= self.config.start_segment {
            return self.require_predecessor(segment, Some(parent_hash)).await;
        }
        let session = self.archive.store.session();
        if ExowareArchive::<S>::marker(&session, segment - 1).await?.is_some() {
            return self.require_predecessor(segment, Some(parent_hash)).await;
        }
        let block = self.config.first_block(segment);
        let source_hash = self.source_header(block - 1).await?.hash_slow();
        if source_hash != parent_hash {
            error!(segment, %source_hash, %parent_hash, "segment does not extend the source chain");
            return Err(ArchiveError::SourceLinkMismatch {
                segment,
                block,
                source_hash,
                parent_hash,
            });
        }
        Ok(())
    }

    /// Fails with [`ArchiveError::Contiguity`] unless marker `segment − 1` exists or `segment`
    /// is the start segment. With `parent_hash`, the marker's `last_hash` must equal it, else
    /// export is quarantined with [`ArchiveError::LinkageQuarantined`]; this also catches a
    /// bogus highest marker.
    pub async fn require_predecessor(
        &self,
        segment: u64,
        parent_hash: Option<B256>,
    ) -> Result<(), ArchiveError> {
        if segment <= self.config.start_segment {
            return Ok(());
        }
        let session = self.archive.store.session();
        let Some(predecessor) = ExowareArchive::<S>::marker(&session, segment - 1).await? else {
            return Err(ArchiveError::Contiguity { segment, missing: segment - 1 });
        };
        if let Some(parent_hash) = parent_hash
            && parent_hash != predecessor.last_hash
        {
            ArchiveMetrics::quarantined().set(1.0);
            error!(
                segment,
                predecessor_hash = %predecessor.last_hash,
                parent_hash = %parent_hash,
                "segment does not extend the stored predecessor marker; export quarantined"
            );
            return Err(ArchiveError::LinkageQuarantined {
                segment,
                predecessor_hash: predecessor.last_hash,
                parent_hash,
            });
        }
        Ok(())
    }

    /// Compares marker `segment` with the local one. A different marker quarantines export.
    pub async fn marker_state(
        &self,
        segment: u64,
        local: &SegmentMarker,
    ) -> Result<MarkerState, ArchiveError> {
        self.check_marker(segment, MarkerCheck::Known(local)).await
    }

    /// Reads marker `segment` and compares it as `check` says.
    pub async fn check_marker(
        &self,
        segment: u64,
        check: MarkerCheck<'_>,
    ) -> Result<MarkerState, ArchiveError> {
        let session = self.archive.store.session();
        let local = match (ExowareArchive::<S>::marker(&session, segment).await?, check) {
            (None, _) => return Ok(MarkerState::Absent),
            (Some(stored), MarkerCheck::Pending) => return Ok(MarkerState::Present(stored)),
            (Some(stored), MarkerCheck::Known(local)) => (stored, local),
        };
        match local {
            (stored, local) if stored == *local => Ok(MarkerState::Equal),
            (stored, local) => {
                ArchiveMetrics::quarantined().set(1.0);
                error!(
                    segment,
                    stored_digest = %stored.digest,
                    local_digest = %local.digest,
                    "stored segment marker differs from local rows; export quarantined"
                );
                Err(ArchiveError::Quarantined {
                    segment,
                    stored: stored.digest,
                    local: local.digest,
                })
            }
        }
    }

    /// Writes one chunk. After an ambiguous failure it backs off and rereads marker `segment`
    /// (retrying the read a bounded number of times): an equal marker means the segment is
    /// complete; a confirmed absent one replays the same rows. A recheck that keeps failing
    /// aborts without another `Put`. The marker is rechecked after the last failed attempt too.
    /// Returns the number of `Put`s issued and the marker state that ended the loop.
    pub(crate) async fn put_with_recovery(
        &self,
        segment: u64,
        marker: MarkerCheck<'_>,
        chunk: &[(Bytes, Bytes)],
    ) -> Result<(usize, MarkerState), ArchiveError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let started = Instant::now();
            let err = match self.archive.store.put(chunk).await {
                Ok(sequence) => {
                    ArchiveMetrics::put_latency().record(started.elapsed().as_secs_f64());
                    debug!(segment, rows = chunk.len(), sequence, "put acknowledged");
                    return Ok((attempt, MarkerState::Absent));
                }
                Err(err) => err,
            };
            warn!(segment, attempt, error = %err, "put outcome unknown; rechecking marker");
            tokio::time::sleep(self.options.backoff(attempt)).await;
            match self.recheck_marker(segment, marker).await? {
                MarkerState::Absent if attempt >= self.options.max_put_attempts => {
                    warn!(segment, attempt, error = %err, "put failed; giving up for this round");
                    return Err(err);
                }
                MarkerState::Absent => ArchiveMetrics::put_retries().increment(1),
                state => return Ok((attempt, state)),
            }
        }
    }

    /// Reads marker `segment` for [`Self::put_with_recovery`], retrying failed reads up to
    /// `max_put_attempts` times. Quarantine and the last read error are returned.
    pub(crate) async fn recheck_marker(
        &self,
        segment: u64,
        marker: MarkerCheck<'_>,
    ) -> Result<MarkerState, ArchiveError> {
        let mut read = 0;
        loop {
            read += 1;
            match self.check_marker(segment, marker).await {
                Ok(state) => return Ok(state),
                Err(err @ ArchiveError::Quarantined { .. }) => return Err(err),
                Err(err) if read >= self.options.max_put_attempts => {
                    warn!(segment, error = %err, "marker recheck failed; aborting without replay");
                    return Err(err);
                }
                Err(err) => {
                    warn!(segment, read, error = %err, "marker recheck failed; retrying the read");
                    tokio::time::sleep(self.options.backoff(read)).await;
                }
            }
        }
    }

    /// Publishes the next segment if it is finalized, then prunes.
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
        self.archive.prune(&self.config, Some(segment), self.options.prune_grace_segments).await?;
        Ok(StepOutcome::Advanced { segment, outcome })
    }

    /// Finalized blocks not yet published when `next` is the next segment to publish:
    /// `finalized + 1 − first_block(next)`, saturating. Before marker 0 exists this counts
    /// from the start segment, so a fresh exporter that cannot publish is visible.
    pub const fn lag_blocks(&self, next: u64, finalized: u64) -> u64 {
        finalized.saturating_add(1).saturating_sub(self.config.first_block(next))
    }

    /// Prunes against the current highest marker. A stalled exporter can reinsert rows
    /// below the cutoff, so the run loop repeats this periodically.
    pub async fn reconcile_prune(&self) -> Result<Option<u64>, ArchiveError> {
        let session = self.archive.store.session();
        let highest = ExowareArchive::<S>::highest_marker(&session).await?.map(|h| h.segment);
        self.archive.prune(&self.config, highest, self.options.prune_grace_segments).await
    }

    /// Runs [`Self::step`] until `shutdown` resolves, backing off exponentially on errors.
    /// Quarantine and config errors stop the loop.
    ///
    /// Shutdown is checked first and raced against every round, so a signaled exporter starts
    /// no further round and abandons one in flight at its next await point (between chunks,
    /// retries or backoffs). Abandoning a round is the same as a crash: the marker is written
    /// last and replays write identical bytes, so a later round completes the segment.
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
                    | ArchiveError::ValueTooLarge { .. }
                    | ArchiveError::TooManyParts { .. }),
                ) => {
                    error!(error = %err, "archive export halted");
                    return Err(err);
                }
                Err(err @ ArchiveError::LocalDataPruned { .. }) => {
                    failures += 1;
                    error!(
                        error = %err,
                        failures,
                        "exporter lags the node's retention; the archive has a gap until another node publishes it"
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

    /// Publishes the whole finalized segments of `request` from the next segment on, then
    /// returns. The job is finite: the block cap is frozen by the caller, the retention cutoff
    /// is never moved (no prune), and any error stops it; a rerun resumes from the highest
    /// marker + 1. `InvalidBlock` and `LocalDataPruned` are terminal here, unlike in
    /// [`Self::run_until`].
    ///
    /// Before any put, the source must hold the first pending block and the last block of the
    /// plan, and the first pending segment's first parent must equal the archive's highest
    /// marker `last_hash`. With `concurrency` 1, segments are written and committed one after
    /// another exactly like the live exporter, with the next batch loaded while the current one
    /// is written. With `concurrency` N above 1, up to N segments are in the window at once,
    /// counting segments being written, finished segments waiting for their commit, and
    /// blocking work of dropped segments; their rows may land before earlier markers, but each
    /// is anchored to marker `k − 1` or the source's own predecessor hash before its first put,
    /// and markers are committed strictly in order. Memory is bounded per segment in the window
    /// (one segment's index state plus one batch), not in bytes, so N multiplies it.
    ///
    /// Shutdown is raced while waiting for row phases, never during a marker commit, so an
    /// interrupted run leaves no marker past the committed ones. Before returning, the window
    /// waits for blocking work still running.
    pub async fn backfill(
        &self,
        request: BackfillRequest,
        shutdown: impl Future<Output = ()>,
    ) -> Result<BackfillOutcome, ArchiveError>
    where
        B: 'static,
    {
        tokio::pin!(shutdown);
        let started = Instant::now();
        let next = self.next_segment().await?;
        let plan = request.plan(&self.config, next)?;
        let mut stats = BackfillStats::default();
        for segment in plan.verify {
            tokio::select! {
                biased;
                () = &mut shutdown => {
                    stats.elapsed = started.elapsed();
                    return Ok(BackfillOutcome::Interrupted { committed: 0, stats });
                }
                verified = self.verify_published(segment) => verified?,
            }
        }
        let Some(publish) = plan.publish else {
            return Ok(BackfillOutcome::NoWork { next, target_block: request.target_block });
        };
        let (start, end) = (*publish.start(), *publish.end());
        self.backfill_preflight(start, end).await?;
        ArchiveMetrics::backfill_target_segment().set(end as f64);
        info!(start, end, concurrency = request.concurrency, "archive backfill started");
        let window_size = request.concurrency;
        let (anchor, loading) = if window_size == 1 {
            (RowAnchor::PredecessorMarker, BatchLoading::Prefetch)
        } else {
            (RowAnchor::SourcePredecessor, BatchLoading::Sequential)
        };
        let window = Arc::new(Semaphore::new(window_size));
        let mut running = FuturesUnordered::new();
        let mut finished = BTreeMap::new();
        let (mut launch, mut head, mut committed) = (start, start, 0u64);
        let result = loop {
            // A failed row phase ends the run at its turn; launch nothing new behind it.
            let failed = finished.values().any(|(_, written): &(_, Result<_, _>)| written.is_err());
            while launch <= end && !failed {
                let Ok(permit) = Arc::clone(&window).try_acquire_owned() else { break };
                let (segment, slot) = (launch, Arc::new(permit));
                running.push(
                    self.write_rows(segment, anchor, loading, Some(Arc::clone(&slot)))
                        .map(move |written| (segment, slot, written)),
                );
                launch += 1;
            }
            ArchiveMetrics::backfill_in_flight().set((running.len() + finished.len()) as f64);
            if head > end {
                break Ok(BackfillOutcome::Completed { segments: committed, stats });
            }
            if let Some((slot, written)) = finished.remove(&head) {
                let written: SegmentWrite = match written {
                    Ok(written) => written,
                    Err(err) => break Err(err),
                };
                // Later row phases keep running while the marker is committed.
                let commit = self.commit(written);
                tokio::pin!(commit);
                let outcome = loop {
                    tokio::select! {
                        biased;
                        outcome = &mut commit => break outcome,
                        Some((segment, slot, written)) = running.next() => {
                            finished.insert(segment, (slot, written));
                        }
                    }
                };
                drop(slot);
                if let Err(err) = outcome {
                    break Err(err);
                }
                committed += 1;
                stats.blocks += self.config.blocks_per_segment;
                stats.bytes += written.bytes;
                stats.puts += written.puts as u64;
                stats.elapsed = started.elapsed();
                ArchiveMetrics::backfill_segments().increment(1);
                let rate = stats.blocks_per_sec();
                let remaining = end - head;
                info!(
                    segment = head,
                    committed,
                    remaining,
                    blocks_per_sec = rate,
                    eta_secs = (remaining * self.config.blocks_per_segment) as f64 / rate,
                    "backfilled segment"
                );
                head += 1;
                continue;
            }
            tokio::select! {
                biased;
                () = &mut shutdown => {
                    break Ok(BackfillOutcome::Interrupted { committed, stats });
                }
                Some((segment, slot, written)) = running.next() => {
                    finished.insert(segment, (slot, written));
                }
            }
        };
        drop(running);
        drop(finished);
        // Dropped row phases may still have a blocking load or encode running; each holds its
        // slot until it ends.
        let _drained = window.acquire_many(window_size as u32).await;
        ArchiveMetrics::backfill_in_flight().set(0.0);
        result.map(|outcome| match outcome {
            BackfillOutcome::Completed { segments, mut stats } => {
                stats.elapsed = started.elapsed();
                BackfillOutcome::Completed { segments, stats }
            }
            BackfillOutcome::Interrupted { committed, mut stats } => {
                stats.elapsed = started.elapsed();
                BackfillOutcome::Interrupted { committed, stats }
            }
            other => other,
        })
    }

    /// Checks, before any backfill put, that the source holds blocks
    /// `first_block(start)..=last_block(end)` and that segment `start` extends the archive's
    /// highest marker.
    pub async fn backfill_preflight(&self, start: u64, end: u64) -> Result<(), ArchiveError>
    where
        B: 'static,
    {
        let (first, last) = (self.config.first_block(start), self.config.last_block(end));
        let source = Arc::clone(&self.source);
        let availability = tokio::task::spawn_blocking(move || source.availability())
            .await
            .map_err(|e| ArchiveError::Local { reason: format!("availability failed: {e}") })??;
        SegmentLoader::check_available(&availability, first)?;
        self.source_header(last).await?;
        let parent = self.source_header(first).await?.parent_hash;
        self.require_predecessor(start, Some(parent)).await
    }

    /// Rebuilds published segment `segment` without writing and compares it with its marker.
    pub async fn verify_published(&self, segment: u64) -> Result<(), ArchiveError>
    where
        B: 'static,
    {
        let session = self.archive.store.session();
        if ExowareArchive::<S>::marker(&session, segment).await?.is_none() {
            return Err(ArchiveError::unavailable(
                crate::Family::Marker,
                format!("marker {segment} is missing below the highest marker"),
            ));
        }
        let written = self
            .write_rows(segment, RowAnchor::PredecessorMarker, BatchLoading::Sequential, None)
            .await?;
        debug_assert_eq!(written.state, RowsState::AlreadyPublished, "no row was written");
        Ok(())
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

#[cfg(test)]
mod tests {
    use alloy_primitives::B256;

    use super::*;
    use crate::{
        ArchiveReader, ArchiveStore, AuditFinding, BlockCodec, ExowareStore, FORMAT_VERSION,
        Family, LocalAvailability, ProvisionOutcome, ReaderLimits, SegmentAuditor, StoreSession,
        test_utils::{
            ChainFixture, FaultKind, FaultyStore, FixtureNode, Injection, PutFault, PutMatch,
            TEST_N, TEST_TIMEOUT, TestSimulator, dump, fast_options, publish_through, publisher,
            reader,
        },
    };

    /// Runs `fut` under the per-test network budget.
    async fn bounded<F: Future>(fut: F) -> F::Output {
        tokio::time::timeout(TEST_TIMEOUT, fut).await.expect("test timed out")
    }

    /// Publishes every segment of a clean store, for byte comparisons.
    async fn clean_dump(
        sim: &TestSimulator,
        namespace: &str,
        fixture: &Arc<ChainFixture>,
        last: u64,
    ) -> Vec<(Bytes, Bytes)> {
        let config = fixture.config(TEST_N, 0, None);
        let archive = sim.archive(namespace, &config).await;
        publish_through(&archive, fixture, config, last).await;
        dump(archive.store.as_ref()).await
    }

    /// Test 3: published segments read back equal to the fixture in every family, and the
    /// exporter waits at the first unfinalized segment.
    #[tokio::test(flavor = "multi_thread")]
    async fn publish_then_read_every_family() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t3/", &config).await;
            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.finalized = 4 * TEST_N - 1;
            let publisher = publisher(archive.clone(), node.clone(), config).await;
            for segment in 0..4 {
                let step = publisher.step().await.unwrap();
                assert_eq!(
                    step,
                    StepOutcome::Advanced {
                        segment,
                        outcome: PublishOutcome::Published {
                            // One batch of block rows, then the index rows.
                            puts: 2,
                            rows: SegmentRows::build(
                                &config,
                                segment,
                                &fixture.blocks[(segment * TEST_N) as usize
                                    ..((segment + 1) * TEST_N) as usize]
                            )
                            .unwrap()
                            .marker
                            .row_count,
                        },
                    },
                    "segment {segment}: one block put and one index put"
                );
            }
            assert_eq!(
                publisher.step().await.unwrap(),
                StepOutcome::Waiting { segment: 4, finalized: Some(31) },
                "segment 4 waits for finality"
            );

            let reader = reader(archive.clone(), node).await;
            let session = archive.store.session();
            for block in &fixture.blocks[..32] {
                let n = block.number();
                let archived = reader.block(n).await.unwrap();
                assert_eq!(archived.hash, block.hash(), "hash {n}");
                assert_eq!(archived.header, block.header, "header {n}");
                assert_eq!(archived.body, block.body, "body {n}");
                assert_eq!(archived.receipts, block.receipts, "receipts {n}");
                assert_eq!(archived.senders, block.senders, "senders {n}");
                assert_eq!(
                    reader.block_number_by_hash(block.hash()).await.unwrap(),
                    Some(n),
                    "block locator {n}"
                );
                for (index, tx) in block.body.transactions.iter().enumerate() {
                    let found =
                        reader.transaction_by_hash(tx.tx_hash()).await.unwrap().expect("tx found");
                    assert_eq!(
                        (found.block_number, found.index, &found.transaction),
                        (n, index as u32, tx),
                        "tx locator {n}/{index}"
                    );
                    assert_eq!(found.block_hash, block.hash(), "tx block hash {n}/{index}");
                }
                let accounts = BlockCodec::decode_account_changes(
                    &session
                        .get(&ArchiveKey::block(Family::AccountChanges, n))
                        .await
                        .unwrap()
                        .expect("row"),
                )
                .unwrap();
                let mut expected = block.account_changes.clone();
                expected.sort_by_key(|c| c.address);
                assert_eq!(accounts, expected, "account changes {n}");
                let storage = BlockCodec::decode_storage_changes(
                    &session
                        .get(&ArchiveKey::block(Family::StorageChanges, n))
                        .await
                        .unwrap()
                        .expect("row"),
                )
                .unwrap();
                let mut expected = block.storage_changes.clone();
                expected.sort_by_key(|c| (c.address, c.slot));
                assert_eq!(storage, expected, "storage changes {n}");
            }
            // Posting rows of segments 0..4 from the fixture's changes and logs, independently of
            // `SegmentBuilder`: key → set of block offsets.
            let mut expected: std::collections::BTreeMap<Bytes, Vec<u16>> = Default::default();
            for block in &fixture.blocks[..32] {
                let (segment, offset) = (block.number() / TEST_N, (block.number() % TEST_N) as u16);
                let mut keys: Vec<Bytes> = Vec::new();
                keys.extend(
                    block
                        .account_changes
                        .iter()
                        .map(|c| ArchiveKey::state(&crate::StateKey::account(c.address), segment)),
                );
                keys.extend(block.storage_changes.iter().map(|c| {
                    ArchiveKey::state(&crate::StateKey::storage(c.address, c.slot), segment)
                }));
                for receipt in &block.receipts {
                    for log in &receipt.as_receipt().logs {
                        keys.push(ArchiveKey::log_address(log.address, segment));
                        keys.extend(log.topics().iter().enumerate().map(|(position, topic)| {
                            ArchiveKey::log_topic(position as u8, *topic, segment)
                        }));
                    }
                }
                for key in keys {
                    let offsets = expected.entry(key).or_default();
                    if offsets.last() != Some(&offset) {
                        offsets.push(offset);
                    }
                }
            }
            let stored: std::collections::BTreeMap<Bytes, Vec<u16>> = dump(archive.store.as_ref())
                .await
                .into_iter()
                .filter_map(|(key, value)| {
                    let family = ArchiveKey::family(&key)?;
                    matches!(family, Family::StateHistory | Family::LogAddress | Family::LogTopic)
                        .then(|| {
                            let set =
                                crate::OffsetSet::decode(family, &value).expect("posting decodes");
                            (key, set.iter().collect())
                        })
                })
                .collect();
            assert_eq!(stored, expected, "every posting key and its offsets match the fixture");
            assert_eq!(
                reader.block(32).await.unwrap_err(),
                ArchiveError::NotArchived { block: 32, highest: Some(31) },
                "block above H is not archived"
            );
            assert_eq!(
                reader.block_number_by_hash(B256::repeat_byte(9)).await.unwrap(),
                None,
                "unknown hash"
            );
            assert_eq!(
                reader
                    .transaction_by_hash(fixture.blocks[33].body.transactions[1].tx_hash())
                    .await
                    .unwrap(),
                None,
                "unarchived tx"
            );
        })
        .await;
    }

    /// Test 4 / A1: two publishers over independently built sources race on the same
    /// segments, held at a barrier until both are about to issue their first `Put`; the store
    /// ends with exactly one marker per segment and the same logical contents as a
    /// single-publisher store.
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_publishers_converge() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture_a = Arc::new(ChainFixture::standard());
            let fixture_b = Arc::new(ChainFixture::standard());
            let config = fixture_a.config(TEST_N, 0, None);
            let shared = sim.archive("t4-shared/", &config).await;
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let gated = |fixture: &Arc<ChainFixture>| {
                let store = FaultyStore::new(Arc::clone(&shared.store), vec![])
                    .with_first_put_barrier(Arc::clone(&barrier));
                let archive = ExowareArchive::new(Arc::new(store));
                publisher(archive, FixtureNode::new(Arc::clone(fixture)), config)
            };
            let (a, b) = tokio::join!(gated(&fixture_a), gated(&fixture_b));
            let run = |p: SegmentPublisher<FaultyStore<ExowareStore>, FixtureNode>| async move {
                let mut outcomes = Vec::new();
                for _ in 0..5 {
                    match p.step().await.expect("step succeeds") {
                        StepOutcome::Advanced { segment, outcome } => {
                            outcomes.push((segment, outcome))
                        }
                        StepOutcome::Waiting { .. } => break,
                    }
                }
                (outcomes, p.archive.store.put_count())
            };
            let ((from_a, puts_a), (from_b, puts_b)) = tokio::join!(run(a), run(b));
            // A writer that falls behind resumes at the shared highest marker + 1, so it may
            // skip segments the other one already finished; together they cover all five.
            let mut covered: Vec<u64> =
                from_a.iter().chain(&from_b).map(|(segment, _)| *segment).collect();
            covered.sort_unstable();
            covered.dedup();
            assert_eq!(
                covered,
                vec![0, 1, 2, 3, 4],
                "the writers advanced through every segment: {from_a:?} {from_b:?}"
            );
            for outcomes in [&from_a, &from_b] {
                assert!(
                    outcomes.windows(2).all(|w| w[0].0 < w[1].0),
                    "each writer advances strictly upward: {outcomes:?}"
                );
            }
            assert!(
                puts_a >= 1 && puts_b >= 1,
                "both writers issued puts after the barrier: {puts_a} {puts_b}"
            );
            assert_eq!(
                (from_a[0].0, from_b[0].0),
                (0, 0),
                "both writers were inside segment 0's publication when the barrier released them"
            );

            let rows = dump(shared.store.as_ref()).await;
            let markers: Vec<_> = rows
                .iter()
                .filter(|(k, _)| ArchiveKey::family(k) == Some(Family::Marker))
                .collect();
            assert_eq!(markers.len(), 5, "exactly one marker per segment");
            for (segment, (key, value)) in markers.iter().enumerate() {
                let built = SegmentRows::build(
                    &config,
                    segment as u64,
                    &fixture_a.blocks[segment * 8..segment * 8 + 8],
                )
                .unwrap();
                assert_eq!(key, &&ArchiveKey::marker(segment as u64), "marker key {segment}");
                assert_eq!(
                    SegmentMarker::decode(value).unwrap(),
                    built.marker,
                    "marker {segment} digest"
                );
            }
            let single = clean_dump(&sim, "t4-single/", &fixture_a, 4).await;
            assert_eq!(rows.len(), single.len(), "same row count as a single publisher");
            assert!(rows == single, "shared store equals the single-publisher store byte for byte");
        })
        .await;
    }

    /// Test 5: a failure after the first chunk leaves the segment invisible; a rerun
    /// completes with identical bytes.
    #[tokio::test(flavor = "multi_thread")]
    async fn failure_after_first_chunk_is_invisible() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let plain = sim.archive("t5/", &config).await;
            let faulty = Arc::new(FaultyStore::new(
                Arc::clone(&plain.store),
                vec![PutFault { when: PutMatch::AtOrAfter(1), kind: FaultKind::Fail, times: 5 }],
            ));
            let archive = ExowareArchive::new(Arc::clone(&faulty));
            let verifier = fixture.verifier();
            let options = PublisherOptions { max_batch_rows: 50, ..fast_options() };
            let node = FixtureNode::new(Arc::clone(&fixture));
            let p = SegmentPublisher::open(
                archive.clone(),
                Arc::new(node.clone()),
                verifier,
                config,
                options,
            )
            .await
            .unwrap();
            let err = p.publish_segment(0).await.unwrap_err();
            assert_eq!(
                err,
                ArchiveError::store("put", "injected failure"),
                "fifth failed attempt surfaces"
            );
            assert_eq!(faulty.put_count(), 6, "one acked chunk plus five failed attempts");
            assert_eq!(p.next_segment().await.unwrap(), 0, "H unchanged");
            let r = reader(plain.clone(), node).await;
            assert_eq!(
                r.block(0).await.unwrap_err(),
                ArchiveError::NotArchived { block: 0, highest: None },
                "segment invisible"
            );
            let partial = dump(plain.store.as_ref()).await;
            let attempts = faulty.put_rows();
            let mut expected: Vec<(Bytes, Bytes)> =
                vec![(ArchiveKey::config(), Bytes::from(config.encode()))];
            expected.extend(attempts[0].iter().cloned());
            expected.sort();
            assert_eq!(partial, expected, "exactly the config row and the acked first chunk");
            assert!(
                attempts[0]
                    .iter()
                    .all(|(k, _)| ArchiveKey::family(k).is_some_and(|f| f.keyed_by_block())),
                "the first chunk holds block rows only (no index rows)"
            );
            assert!(
                partial.iter().all(|(k, _)| ArchiveKey::family(k) != Some(Family::Marker)),
                "no marker"
            );

            let outcome = p.publish_segment(0).await.unwrap();
            assert!(
                matches!(outcome, PublishOutcome::Published { .. }),
                "rerun publishes, got {outcome:?}"
            );
            for segment in 1..5 {
                p.publish_segment(segment).await.unwrap();
            }
            assert!(
                dump(plain.store.as_ref()).await
                    == clean_dump(&sim, "t5-clean/", &fixture, 4).await,
                "identical bytes"
            );
        })
        .await;
    }

    /// A5: a lost acknowledgement on a data chunk replays the chunk; on the marker the
    /// recheck finds it equal. Both end with the clean store's logical contents.
    #[tokio::test(flavor = "multi_thread")]
    async fn lost_ack_recovery() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let clean = clean_dump(&sim, "t5a-clean/", &fixture, 1).await;
            for (namespace, fault, expected_first) in [
                ("t5a-data/", PutFault { when: PutMatch::AtOrAfter(1), kind: FaultKind::LostAck, times: 1 }, "data"),
                ("t5a-marker/", PutFault { when: PutMatch::Marker, kind: FaultKind::LostAck, times: 1 }, "marker"),
            ] {
                let plain = sim.archive(namespace, &config).await;
                let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![fault]));
                let options = PublisherOptions { max_batch_rows: 50, ..fast_options() };
                let p = SegmentPublisher::open(
                    ExowareArchive::new(Arc::clone(&faulty)),
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    fixture.verifier(),
                    config,
                    options,
                )
                .await
                .unwrap();
                let first = p.publish_segment(0).await.unwrap();
                let attempts = faulty.put_rows();
                let is_marker = |rows: &Vec<(Bytes, Bytes)>| {
                    rows.iter().any(|(k, _)| ArchiveKey::family(k) == Some(Family::Marker))
                };
                match expected_first {
                    "data" => {
                        assert_eq!(attempts[1], attempts[2], "the lost-ack data chunk is replayed byte for byte");
                        assert_eq!(
                            attempts.iter().filter(|rows| **rows == attempts[1]).count(),
                            2,
                            "the lost-ack chunk is written exactly twice"
                        );
                    }
                    _ => assert_eq!(
                        attempts.iter().filter(|rows| is_marker(rows)).count(),
                        1,
                        "the lost-ack marker is not put again"
                    ),
                }
                match expected_first {
                    "data" => assert!(
                        matches!(first, PublishOutcome::Published { puts, .. } if puts == p.options.plan_chunks(&p.build_segment(0).await.unwrap(), faulty.key_prefix_len()).unwrap().len() + 1),
                        "data lost ack replays one chunk, got {first:?}"
                    ),
                    _ => assert_eq!(first, PublishOutcome::AlreadyPublished, "marker lost ack resolves by recheck"),
                }
                let built = p.build_segment(0).await.unwrap();
                assert_eq!(
                    *p.archived.borrow(),
                    Some(BlockNumHash::new(config.last_block(0), built.marker.last_hash)),
                    "{namespace}: marker 0 is recorded as durable right after its commit"
                );
                p.publish_segment(1).await.unwrap();
                assert!(dump(plain.store.as_ref()).await == clean, "{namespace} equals the clean store");
            }
        })
        .await;
    }

    /// Test 6: marker `k` is refused while marker `k − 1` is missing, on the public path and
    /// on the internal one. Both attempts fail at the entry check; the re-check before the
    /// marker put is the same `require_predecessor` call.
    #[tokio::test(flavor = "multi_thread")]
    async fn contiguity_is_enforced() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t6/", &config).await;
            let p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            assert_eq!(
                p.publish_segment(2).await.unwrap_err(),
                ArchiveError::Contiguity { segment: 2, missing: 1 },
                "early check"
            );
            assert_eq!(dump(archive.store.as_ref()).await.len(), 1, "only the config row exists");
            p.publish_segment(0).await.unwrap();
            assert_eq!(
                p.publish_finalized(2).await.unwrap_err(),
                ArchiveError::Contiguity { segment: 2, missing: 1 },
                "internal path checks too"
            );
            assert_eq!(
                dump(archive.store.as_ref())
                    .await
                    .iter()
                    .filter(|(k, _)| ArchiveKey::number(k).is_some_and(|n| n >= 16)
                        && ArchiveKey::family(k).is_some_and(|f| f.keyed_by_block()))
                    .count(),
                0,
                "no block row of segment 2 was written"
            );
            let session = archive.store.session();
            assert_eq!(
                ExowareArchive::<ExowareStore>::marker(&session, 2).await.unwrap(),
                None,
                "marker 2 not written"
            );
            assert_eq!(p.next_segment().await.unwrap(), 1, "H stays at segment 0");
        })
        .await;
    }

    /// Test 7 / A1: exporters require a provisioned, byte-identical config; readers disable
    /// the link for another chain.
    #[tokio::test(flavor = "multi_thread")]
    async fn config_mismatch_refuses() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            let open = |archive: ExowareArchive<ExowareStore>, config: ArchiveConfig| {
                SegmentPublisher::open(
                    archive,
                    Arc::clone(&node),
                    fixture.verifier(),
                    config,
                    fast_options(),
                )
            };
            let empty = ExowareArchive::new(sim.store("t7-empty/"));
            assert_eq!(
                open(empty, config).await.unwrap_err(),
                ArchiveError::ConfigMissing,
                "no implicit config"
            );
            let archive = sim.archive("t7/", &config).await;
            assert_eq!(
                archive.provision(&config).await.unwrap(),
                ProvisionOutcome::AlreadyProvisioned,
                "idempotent provision"
            );
            let unsupported = ArchiveConfig { format: FORMAT_VERSION + 1, ..config };
            assert!(
                matches!(
                    open(archive.clone(), unsupported).await.unwrap_err(),
                    ArchiveError::InvalidConfig { .. }
                ),
                "exporter refuses an unsupported format"
            );
            assert!(
                matches!(
                    archive.provision(&unsupported).await.unwrap_err(),
                    ArchiveError::InvalidConfig { .. }
                ),
                "provision refuses an unsupported format"
            );
            let fresh = ExowareArchive::new(sim.store("t7-fresh/"));
            assert!(
                matches!(
                    fresh.provision(&unsupported).await.unwrap_err(),
                    ArchiveError::InvalidConfig { .. }
                ),
                "fresh provision refuses an unsupported format"
            );
            assert_eq!(
                dump(fresh.store.as_ref()).await.len(),
                0,
                "nothing written by a refused provision"
            );
            let stored_unsupported = ExowareArchive::new(sim.store("t7-unsupported/"));
            stored_unsupported
                .store
                .put(&[(ArchiveKey::config(), Bytes::from(unsupported.encode()))])
                .await
                .unwrap();
            assert!(
                matches!(
                    stored_unsupported.provision(&config).await.unwrap_err(),
                    ArchiveError::ConfigMismatch { .. }
                ),
                "provision against a stored unsupported row"
            );
            assert!(
                matches!(
                    ArchiveReader::open(
                        stored_unsupported.clone(),
                        fixture.verifier(),
                        Arc::clone(&node),
                        config.chain_id,
                        config.genesis_hash,
                        ReaderLimits::default()
                    )
                    .await
                    .unwrap_err(),
                    ArchiveError::Decode { family: Family::Config, .. }
                ),
                "reader refuses a stored unsupported row"
            );
            let variants = [
                ArchiveConfig { blocks_per_segment: 16, ..config },
                ArchiveConfig { chain_id: 1, ..config },
                ArchiveConfig { genesis_hash: B256::repeat_byte(1), ..config },
            ];
            for variant in variants {
                assert!(
                    matches!(
                        open(archive.clone(), variant).await.unwrap_err(),
                        ArchiveError::ConfigMismatch { .. }
                    ),
                    "exporter refuses {variant}"
                );
                assert!(
                    matches!(
                        archive.provision(&variant).await.unwrap_err(),
                        ArchiveError::ConfigMismatch { .. }
                    ),
                    "provision refuses {variant}"
                );
            }
            let open_reader = |chain_id: u64, genesis: B256| {
                ArchiveReader::open(
                    archive.clone(),
                    fixture.verifier(),
                    Arc::clone(&node),
                    chain_id,
                    genesis,
                    ReaderLimits::default(),
                )
            };
            assert!(
                matches!(
                    open_reader(1, config.genesis_hash).await.unwrap_err(),
                    ArchiveError::LinkDisabled { .. }
                ),
                "chain id mismatch"
            );
            assert!(
                matches!(
                    open_reader(config.chain_id, B256::ZERO).await.unwrap_err(),
                    ArchiveError::LinkDisabled { .. }
                ),
                "genesis mismatch"
            );
            assert!(
                open_reader(config.chain_id, config.genesis_hash).await.is_ok(),
                "matching identity opens"
            );
        })
        .await;
    }

    /// A1: a stored marker that differs from the local rows quarantines export without
    /// writing any row.
    #[tokio::test(flavor = "multi_thread")]
    async fn different_marker_quarantines() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-quarantine/", &config).await;
            let bogus = SegmentMarker {
                last_hash: B256::ZERO,
                row_count: 1,
                digest: B256::repeat_byte(0xbb),
            };
            archive
                .store
                .put(&[(ArchiveKey::marker(0), Bytes::from(bogus.encode()))])
                .await
                .unwrap();
            let p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            let local = p.build_segment(0).await.unwrap().marker;
            assert_eq!(
                p.publish_segment(0).await.unwrap_err(),
                ArchiveError::Quarantined { segment: 0, stored: bogus.digest, local: local.digest },
                "export quarantined"
            );
            assert_eq!(
                dump(archive.store.as_ref()).await.len(),
                2,
                "only config and the bogus marker"
            );
        })
        .await;
    }

    /// A8: missing local data stops export; pruned senders are recovered with identical rows.
    #[tokio::test(flavor = "multi_thread")]
    async fn local_availability_and_sender_recovery() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-local/", &config).await;
            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.availability = LocalAvailability { receipts: 5, ..LocalAvailability::default() };
            let p = publisher(archive.clone(), node, config).await;
            assert_eq!(
                p.publish_segment(0).await.unwrap_err(),
                ArchiveError::LocalDataPruned { table: "receipts", block: 0, earliest: 5 },
                "pruned receipts stop export"
            );
            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.senders_pruned = true;
            let recovered =
                publisher(archive.clone(), node, config).await.build_segment(1).await.unwrap();
            let direct = SegmentRows::build(&config, 1, &fixture.blocks[8..16]).unwrap();
            assert_eq!(recovered, direct, "recovered senders give identical rows");
        })
        .await;
    }

    /// The run loop publishes every finalized segment and stops on shutdown.
    #[tokio::test(flavor = "multi_thread")]
    async fn run_until_publishes_and_stops() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-run/", &config).await;
            let p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let watcher = async {
                while p.next_segment().await.unwrap() < 5 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                tx.send(()).unwrap();
            };
            let (result, ()) = tokio::join!(p.run_until(async { rx.await.unwrap() }), watcher);
            assert_eq!(result, Ok(()), "clean shutdown");
            assert_eq!(p.next_segment().await.unwrap(), 5, "all five finalized segments published");
            let last = p.build_segment(4).await.unwrap().marker.last_hash;
            assert_eq!(
                *p.archived.borrow(),
                Some(BlockNumHash::new(config.last_block(4), last)),
                "the highest durable marker is recorded"
            );
            // A restarted publisher recovers the value from the stored highest marker.
            let restarted =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            assert_eq!(*restarted.archived.borrow(), None, "nothing is recorded before a read");
            assert_eq!(restarted.next_segment().await.unwrap(), 5, "the restart reads marker 4");
            assert_eq!(
                *restarted.archived.borrow(),
                Some(BlockNumHash::new(config.last_block(4), last)),
                "a restart recovers the durable height from the stored markers"
            );
            restarted.record_archived(2, B256::ZERO);
            assert_eq!(
                restarted.archived.borrow().map(|a| a.number),
                Some(config.last_block(4)),
                "the recorded height never moves down"
            );
        })
        .await;
    }

    /// P1: a bogus highest marker (wrong `last_hash`) makes the run loop quarantine before
    /// writing any row of the next segment, instead of publishing past it.
    #[tokio::test(flavor = "multi_thread")]
    async fn run_until_quarantines_on_bogus_highest_marker() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-bogus/", &config).await;
            publish_through(&archive, &fixture, config, 0).await;
            let bogus = SegmentMarker {
                last_hash: B256::repeat_byte(0xbb),
                row_count: 1,
                digest: B256::repeat_byte(0xcc),
            };
            archive
                .store
                .put(&[(ArchiveKey::marker(1), Bytes::from(bogus.encode()))])
                .await
                .unwrap();
            let before = dump(archive.store.as_ref()).await;
            let p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            let result = p.run_until(std::future::pending()).await;
            assert_eq!(
                result,
                Err(ArchiveError::LinkageQuarantined {
                    segment: 2,
                    predecessor_hash: bogus.last_hash,
                    parent_hash: fixture.blocks[15].hash(),
                }),
                "run loop halts at segment 2"
            );
            assert!(
                dump(archive.store.as_ref()).await == before,
                "no row of segment 2 was written"
            );
            assert_eq!(p.next_segment().await.unwrap(), 2, "H did not move past the bogus marker");
        })
        .await;
    }

    /// B4: the public publication path refuses a segment above the node's finalized block.
    #[tokio::test(flavor = "multi_thread")]
    async fn publish_segment_requires_finality() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-final/", &config).await;
            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.finalized = 6;
            let p = publisher(archive.clone(), node, config).await;
            assert_eq!(
                p.publish_segment(0).await.unwrap_err(),
                ArchiveError::NotFinalized { segment: 0, last_block: 7, finalized: Some(6) },
                "segment 0 ends above finalized block 6"
            );
            assert_eq!(dump(archive.store.as_ref()).await.len(), 1, "only the config row exists");
        })
        .await;
    }

    /// B5: when the marker recheck after a failed put keeps failing, the publisher aborts
    /// without replaying: exactly zero additional puts.
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_recheck_does_not_replay() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let plain = sim.archive("t-recheck/", &config).await;
            let faulty = Arc::new(FaultyStore::new(
                Arc::clone(&plain.store),
                vec![PutFault { when: PutMatch::AtOrAfter(0), kind: FaultKind::Fail, times: 1 }],
            ));
            let p = SegmentPublisher::open(
                ExowareArchive::new(Arc::clone(&faulty)),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await
            .unwrap();
            let rows = p.build_segment(0).await.unwrap();
            faulty.fail_reads(p.options.max_put_attempts);
            let err = p
                .put_with_recovery(0, MarkerCheck::Known(&rows.marker), &rows.rows[..1])
                .await
                .unwrap_err();
            assert_eq!(
                err,
                ArchiveError::store("get", "injected read failure"),
                "the recheck error surfaces"
            );
            assert_eq!(faulty.put_count(), 1, "exactly the one failed put, zero replays");
            assert_eq!(
                faulty.failing_reads.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "every read retry was used"
            );
            let (puts, state) = p
                .put_with_recovery(0, MarkerCheck::Known(&rows.marker), &rows.rows[..1])
                .await
                .unwrap();
            assert_eq!(
                (puts, state),
                (1, MarkerState::Absent),
                "a healthy store acknowledges the next put"
            );
        })
        .await;
    }

    /// R5: a shutdown signaled before the loop starts issues no put at all, and one signaled
    /// during a round's retry backoff ends the round at that await point instead of after it.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_is_checked_before_and_inside_rounds() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let plain = sim.archive("t-shutdown/", &config).await;
            let faulty = Arc::new(FaultyStore::new(
                Arc::clone(&plain.store),
                vec![PutFault { when: PutMatch::AtOrAfter(0), kind: FaultKind::Fail, times: 100 }],
            ));
            let open = |options| {
                SegmentPublisher::open(
                    ExowareArchive::new(Arc::clone(&faulty)),
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    fixture.verifier(),
                    config,
                    options,
                )
            };
            let p = open(fast_options()).await.unwrap();
            p.run_until(std::future::ready(()))
                .await
                .expect("an already signaled shutdown is a clean exit");
            assert_eq!(faulty.put_count(), 0, "no round starts after shutdown was signaled");

            let slow = PublisherOptions {
                initial_backoff: Duration::from_secs(30),
                max_backoff: Duration::from_secs(30),
                ..fast_options()
            };
            let p = open(slow).await.unwrap();
            let started = Instant::now();
            p.run_until(tokio::time::sleep(Duration::from_millis(500))).await.expect("clean exit");
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "shutdown ended the 30 s backoff, took {:?}",
                started.elapsed()
            );
            assert_eq!(faulty.put_count(), 1, "exactly the one failed put before the backoff");
            assert!(
                ExowareArchive::<FaultyStore<ExowareStore>>::marker(&faulty.session(), 0)
                    .await
                    .unwrap()
                    .is_none(),
                "the abandoned segment has no marker"
            );
        })
        .await;
    }

    /// A [`FixtureNode`] that counts the blocks loaded per batch. A batch is loaded between
    /// two availability checks (before and after), so the blocks read since the opening check
    /// are the blocks alive at once.
    #[derive(Debug)]
    struct CountingNode {
        inner: FixtureNode,
        /// (availability calls, headers read in the current batch, peak per batch).
        counts: std::sync::Mutex<(u64, u64, u64)>,
    }

    impl CountingNode {
        fn peak(&self) -> u64 {
            self.counts.lock().unwrap().2
        }
    }

    impl BlockSource for CountingNode {
        fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
            self.inner.finalized_block_number()
        }
        fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
            let mut counts = self.counts.lock().unwrap();
            if counts.0.is_multiple_of(2) {
                counts.1 = 0;
            }
            counts.0 += 1;
            self.inner.availability()
        }
        fn header(&self, number: u64) -> Result<Option<alloy_consensus::Header>, ArchiveError> {
            let mut counts = self.counts.lock().unwrap();
            counts.1 += 1;
            counts.2 = counts.2.max(counts.1);
            self.inner.header(number)
        }
        fn body(&self, number: u64) -> Result<Option<crate::BlockBody>, ArchiveError> {
            self.inner.body(number)
        }
        fn receipts(
            &self,
            number: u64,
        ) -> Result<Option<Vec<base_common_consensus::BaseReceipt>>, ArchiveError> {
            self.inner.receipts(number)
        }
        fn senders(
            &self,
            number: u64,
        ) -> Result<Option<Vec<alloy_primitives::Address>>, ArchiveError> {
            self.inner.senders(number)
        }
        fn account_changes(&self, number: u64) -> Result<Vec<crate::AccountChange>, ArchiveError> {
            self.inner.account_changes(number)
        }
        fn storage_changes(&self, number: u64) -> Result<Vec<crate::StorageChange>, ArchiveError> {
            self.inner.storage_changes(number)
        }
    }

    /// P3: publication reads a segment in `export_batch_blocks` batches. The most headers read
    /// between availability checks equals the batch size, and batch sizes 1, 3 and the whole
    /// segment give identical markers and byte-identical store contents.
    #[tokio::test(flavor = "multi_thread")]
    async fn streamed_publication_is_bounded_and_batch_independent() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let mut dumps = Vec::new();
            for (batch, namespace) in [(1, "t-stream-1/"), (3, "t-stream-3/"), (TEST_N, "t-stream-whole/")] {
                let archive = sim.archive(namespace, &config).await;
                let node = Arc::new(CountingNode {
                    inner: FixtureNode::new(Arc::clone(&fixture)),
                    counts: std::sync::Mutex::new((0, 0, 0)),
                });
                let options = PublisherOptions { export_batch_blocks: batch, ..fast_options() };
                let p = SegmentPublisher::open(archive.clone(), Arc::clone(&node), fixture.verifier(), config, options)
                    .await
                    .unwrap();
                for segment in 0..5 {
                    let outcome = p.publish_segment(segment).await.unwrap();
                    let expected = SegmentRows::build(&config, segment, &fixture.blocks[(segment * TEST_N) as usize..((segment + 1) * TEST_N) as usize]).unwrap();
                    assert!(
                        matches!(outcome, PublishOutcome::Published { rows, .. } if rows == expected.marker.row_count),
                        "batch {batch}: segment {segment} published with every row, got {outcome:?}"
                    );
                    let stored = ExowareArchive::<ExowareStore>::marker(&archive.store.session(), segment).await.unwrap();
                    assert_eq!(stored, Some(expected.marker), "batch {batch}: marker {segment} equals the one-batch build");
                }
                assert_eq!(node.peak(), batch, "batch {batch}: at most {batch} blocks loaded at once");
                assert!(
                    SegmentAuditor::new(archive.clone(), config, fixture.verifier()).audit_segment(1).await.unwrap().is_clean(),
                    "batch {batch}: the streamed segment audits clean"
                );
                dumps.push(dump(archive.store.as_ref()).await);
            }
            assert!(dumps[0] == dumps[1], "batch sizes 1 and 3 give byte-identical stores");
            assert!(dumps[1] == dumps[2], "batch size 3 and the whole segment give byte-identical stores");
            assert!(dumps[0] == clean_dump(&sim, "t-stream-clean/", &fixture, 4).await, "equal to the default publisher's store");
        })
        .await;
    }

    /// The audit gives the same result for every batch size.
    #[tokio::test(flavor = "multi_thread")]
    async fn audit_batch_size_does_not_change_findings() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-audit-batches/", &config).await;
            publish_through(&archive, &fixture, config, 1).await;
            let foreign = BlockCodec::encode_receipts(&fixture.blocks[11].receipts);
            archive
                .store
                .put(&[(ArchiveKey::block(Family::Receipts, 10), Bytes::from(foreign))])
                .await
                .unwrap();
            let mut reports = Vec::new();
            for batch in [1, 3, TEST_N] {
                let auditor = SegmentAuditor {
                    batch_blocks: batch,
                    ..SegmentAuditor::new(archive.clone(), config, fixture.verifier())
                };
                assert!(
                    auditor.audit_segment(0).await.unwrap().is_clean(),
                    "batch {batch}: segment 0 clean"
                );
                reports.push(auditor.audit_segment(1).await.unwrap());
            }
            assert!(
                matches!(
                    reports[0].findings.as_slice(),
                    [AuditFinding::BlockInvalid { block: 10, .. }]
                ),
                "the overwritten receipts row is found: {:?}",
                reports[0].findings
            );
            assert_eq!(reports[0], reports[1], "batch sizes 1 and 3 agree");
            assert_eq!(reports[1], reports[2], "batch size 3 and the whole segment agree");
        })
        .await;
    }

    /// R5: lag counts every finalized block not yet published, from the start segment before
    /// marker 0 exists.
    #[test]
    fn lag_counts_from_the_start_segment() {
        let fixture = Arc::new(ChainFixture::standard());
        let config = fixture.config(TEST_N, 2, None);
        let p = SegmentPublisher {
            archive: ExowareArchive::new(Arc::new(FaultyStore::new(
                Arc::new(
                    ExowareStore::new(
                        exoware_sdk::StoreClient::new("http://127.0.0.1:1"),
                        "t-lag/",
                        Duration::from_secs(1),
                    )
                    .unwrap(),
                ),
                vec![],
            ))),
            source: Arc::new(FixtureNode::new(Arc::clone(&fixture))),
            verifier: fixture.verifier(),
            config,
            options: fast_options(),
            archived: watch::Sender::new(None),
        };
        assert_eq!(p.lag_blocks(2, 15), 0, "finalized below the start block 16");
        assert_eq!(p.lag_blocks(2, 16), 1, "start block finalized, nothing published");
        assert_eq!(p.lag_blocks(2, 40), 25, "blocks 16..=40 pending before marker 2 exists");
        assert_eq!(p.lag_blocks(4, 40), 9, "after markers 2 and 3, blocks 32..=40 pending");
    }

    /// A block whose body exceeds the store's value limit publishes as a base row of exactly
    /// [`crate::VALUE_PART_LEN`] bytes plus one continuation row, reads back byte-identical
    /// with exactly one extra `get`, audits clean, and once the continuation row is deleted
    /// fails reads with `Unavailable` and audits as exactly that missing row.
    #[tokio::test(flavor = "multi_thread")]
    async fn oversized_body_publishes_in_parts() {
        bounded(async {
            const BIG: u64 = 3;
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(
                ChainFixture::standard().with_deposit_input(BIG, MAX_VALUE_LEN + 1024),
            );
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-parts/", &config).await;
            let body = BlockCodec::encode_body(&fixture.blocks[BIG as usize].body);
            assert!(body.len() > MAX_VALUE_LEN + 1024, "the body is above the value limit");
            let expected = SegmentRows::build(&config, 0, &fixture.blocks[..TEST_N as usize])
                .expect("the oversized segment builds");
            assert!(
                expected.rows.iter().all(|(_, v)| v.len() <= MAX_VALUE_LEN),
                "no built row exceeds the value limit"
            );
            assert!(
                fast_options().plan_chunks(&expected, archive.store.key_prefix_len()).is_ok(),
                "the planner accepts every built row"
            );

            let node = FixtureNode::new(Arc::clone(&fixture));
            let p = publisher(archive.clone(), node.clone(), config).await;
            assert!(
                matches!(p.publish_segment(0).await, Ok(PublishOutcome::Published { rows, .. }) if rows == expected.marker.row_count),
                "segment 0 publishes"
            );
            let session = archive.store.session();
            let marker = ExowareArchive::<ExowareStore>::marker(&session, 0)
                .await
                .unwrap()
                .expect("marker written");
            assert_eq!(marker, expected.marker, "marker equals the built one");

            let stored = dump(archive.store.as_ref()).await;
            let segment_rows: Vec<(Bytes, Bytes)> = stored
                .iter()
                .filter(|(k, _)| ArchiveKey::family(k).is_some_and(Family::is_segment_row))
                .cloned()
                .collect();
            assert_eq!(segment_rows, expected.rows, "stored rows equal the built rows");
            assert_eq!(
                marker.row_count,
                segment_rows.len() as u64,
                "the marker counts the continuation row"
            );
            let part = ArchiveKey::block_part(Family::Body, BIG, 1);
            let body_rows: Vec<(Bytes, usize)> = segment_rows
                .iter()
                .filter(|(k, _)| ArchiveKey::family(k) == Some(Family::Body))
                .filter(|(k, _)| ArchiveKey::number(k) == Some(BIG))
                .map(|(k, v)| (k.clone(), v.len()))
                .collect();
            assert_eq!(
                body_rows,
                vec![
                    (ArchiveKey::block(Family::Body, BIG), MAX_VALUE_LEN),
                    (part.clone(), body.len() - MAX_VALUE_LEN),
                ],
                "the body is exactly two rows: a full base part and the rest"
            );
            for family in Family::BLOCK {
                let count = segment_rows
                    .iter()
                    .filter(|(k, _)| ArchiveKey::family(k) == Some(family))
                    .count();
                let parts = usize::from(family == Family::Body);
                assert_eq!(count, TEST_N as usize + parts, "{family:?} rows in segment 0");
            }

            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(ExowareArchive::new(Arc::clone(&faulty)), node.clone()).await;
            assert_eq!(faulty.take_gets(), vec![ArchiveKey::config()], "open reads the config");
            let archived = r.block(BIG).await.expect("the oversized block reads");
            assert_eq!(archived.body, fixture.blocks[BIG as usize].body, "body decodes identically");
            assert_eq!(archived.hash, fixture.blocks[BIG as usize].hash(), "block hash");
            assert_eq!(
                faulty.take_gets(),
                vec![ArchiveKey::block(Family::AccountChanges, BIG)],
                "the continuation comes in a range read, then the Regolith deposit-nonce changeset"
            );
            let (_, _, read_body) = {
                let request = r.begin().await.unwrap();
                r.body_in(&request, BIG).await.expect("body_in reads the parts")
            };
            assert_eq!(BlockCodec::encode_body(&read_body), body, "byte-identical body");
            faulty.take_gets();
            r.block(BIG - 1).await.expect("a normal block reads");
            assert_eq!(
                faulty.take_gets(),
                vec![ArchiveKey::block(Family::AccountChanges, BIG - 1)],
                "a block below the part length reads no continuation"
            );

            let auditor = SegmentAuditor::new(archive.clone(), config, fixture.verifier());
            assert!(auditor.audit_segment(0).await.unwrap().is_clean(), "audit clean");

            archive
                .store
                .prune(&[exoware_sdk::prune_policy::PrunePolicy {
                    scope: exoware_sdk::prune_policy::KeysScope {
                        selector: exoware_sdk::selector::Selector {
                            prefix: part.clone(),
                            payload_regex: "(?s-u)^$".into(),
                        },
                        group_by: Default::default(),
                        order_by: None,
                    },
                    retain: exoware_sdk::prune_policy::RetainPolicy::DropAll,
                }])
                .await
                .unwrap();
            assert_eq!(
                dump(archive.store.as_ref()).await.len(),
                stored.len() - 1,
                "exactly the continuation row is deleted"
            );
            // A fresh reader: `r` has the intact block cached.
            let r = reader(ExowareArchive::new(Arc::clone(&faulty)), node.clone()).await;
            assert_eq!(
                r.block(BIG).await.unwrap_err(),
                ArchiveError::unavailable(
                    Family::Body,
                    format!("value of block {BIG} is missing continuation part 1 (corrupt store)")
                ),
                "a missing part is unavailable, not a truncated body"
            );
            assert_eq!(
                auditor.audit_segment(0).await.unwrap().findings,
                vec![AuditFinding::RowMissing { family: Family::Body, key: hex::encode(&part) }],
                "the audit reports exactly the missing continuation row"
            );
        })
        .await;
    }

    /// A9: a row above the batch target goes in its own put; a value above 32 `MiB` is terminal.
    #[test]
    fn oversized_rows_are_isolated() {
        let options = PublisherOptions {
            max_batch_bytes: 1024,
            max_batch_rows: 3,
            ..PublisherOptions::default()
        };
        let row =
            |n: u64, len: usize| (ArchiveKey::block(Family::Body, n), Bytes::from(vec![0u8; len]));
        let marker = SegmentMarker { last_hash: B256::ZERO, row_count: 0, digest: B256::ZERO };
        let rows = SegmentRows {
            segment: 0,
            rows: vec![
                row(0, 10),
                row(1, 10),
                row(2, 2048),
                row(3, 10),
                row(4, 10),
                row(5, 10),
                row(6, 10),
                row(7, 600),
                row(8, 600),
            ],
            first_parent_hash: B256::ZERO,
            marker,
        };
        assert_eq!(
            options.plan_chunks(&rows, 13).unwrap(),
            vec![0..2, 2..3, 3..6, 6..8, 8..9],
            "oversized row alone, row and byte limits respected"
        );
        // `SegmentBuilder` never emits such a row (see `oversized_body_publishes_in_parts`); the
        // planner still refuses a raw one.
        let huge = SegmentRows { rows: vec![row(0, MAX_VALUE_LEN + 1)], ..rows };
        assert!(
            matches!(options.plan_chunks(&huge, 13), Err(ArchiveError::ValueTooLarge { len, .. }) if len == MAX_VALUE_LEN + 1),
            "value above 32 MiB"
        );
        let full = SegmentRows { rows: vec![row(0, MAX_VALUE_LEN)], ..huge };
        assert_eq!(options.plan_chunks(&full, 13).unwrap(), vec![0..1], "a full part is accepted");
        assert_eq!(
            PutSize::entry(10, 0),
            1 + 1 + 1 + 1 + 10,
            "empty value omitted from the encoding"
        );
    }

    /// Block cap of the standard fixture's backfill tests: segments 0..=4 are whole, block 40
    /// is the start of the partial segment 5.
    const BACKFILL_TARGET: u64 = 40;

    /// A backfill of the standard fixture from the next segment with `concurrency`.
    const fn backfill_request(concurrency: usize) -> BackfillRequest {
        BackfillRequest {
            from_segment: None,
            target_block: BACKFILL_TARGET,
            concurrency,
            verify_existing: false,
        }
    }

    /// Opens a publisher for `node` over `faulty` with `options`.
    async fn faulty_publisher(
        faulty: &Arc<FaultyStore<ExowareStore>>,
        node: FixtureNode,
        config: ArchiveConfig,
        options: PublisherOptions,
    ) -> SegmentPublisher<FaultyStore<ExowareStore>, FixtureNode> {
        let verifier = node.fixture.verifier();
        SegmentPublisher::open(
            ExowareArchive::new(Arc::clone(faulty)),
            Arc::new(node),
            verifier,
            config,
            options,
        )
        .await
        .expect("publisher opens")
    }

    /// Polls `condition` every 2 ms until it holds.
    async fn until(condition: impl Fn() -> bool) {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Highest marker segment of `archive`, if any.
    async fn highest<S: ArchiveStore>(archive: &ExowareArchive<S>) -> Option<u64> {
        ExowareArchive::<S>::highest_marker(&archive.store.session())
            .await
            .expect("highest marker")
            .map(|h| h.segment)
    }

    /// Whether any logged put wrote a row matching `when`.
    fn any_put(faulty: &FaultyStore<ExowareStore>, when: PutMatch) -> bool {
        faulty.put_rows().iter().any(|rows| when.matches(0, rows))
    }

    /// Number of logged puts writing a row matching `when`.
    fn count_puts(faulty: &FaultyStore<ExowareStore>, when: PutMatch) -> usize {
        faulty.put_rows().iter().filter(|rows| when.matches(0, rows)).count()
    }

    /// A10: backfill at N = 1 and N = 4 writes exactly the rows and markers of the sequential
    /// step loop, its persisted marker 1 carries the pinned golden digest, and a second run has
    /// no work and issues no put. Order, speculation, the window and skip reads are left to
    /// their dedicated tests.
    #[tokio::test(flavor = "multi_thread")]
    async fn backfill_matches_sequential_export() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let stepped = sim.archive("bf-parity-step/", &config).await;
            let node = FixtureNode {
                finalized: BACKFILL_TARGET - 1,
                ..FixtureNode::new(Arc::clone(&fixture))
            };
            let stepper = publisher(stepped.clone(), node, config).await;
            let mut advanced = 0;
            while let StepOutcome::Advanced { .. } = stepper.step().await.expect("step") {
                advanced += 1;
            }
            assert_eq!(advanced, 5, "the step loop publishes segments 0..=4, then waits");
            let clean = dump(stepped.store.as_ref()).await;
            for concurrency in [1, 4] {
                let plain = sim.archive(&format!("bf-parity-{concurrency}/"), &config).await;
                let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
                let options = PublisherOptions { export_batch_blocks: 3, ..fast_options() };
                let node = FixtureNode::new(Arc::clone(&fixture));
                let p = faulty_publisher(&faulty, node, config, options).await;
                let outcome =
                    p.backfill(backfill_request(concurrency), std::future::pending()).await;
                let Ok(BackfillOutcome::Completed { segments, stats }) = outcome else {
                    panic!("N = {concurrency}: backfill completes, got {outcome:?}");
                };
                assert_eq!(segments, 5, "N = {concurrency}: segments 0..=4 committed");
                assert_eq!(stats.blocks, 5 * TEST_N, "N = {concurrency}: committed blocks");
                assert_eq!(
                    stats.puts as usize,
                    faulty.put_count() - 5,
                    "N = {concurrency}: every data put is counted (the 5 marker puts are not)"
                );
                assert!(
                    dump(plain.store.as_ref()).await == clean,
                    "N = {concurrency}: byte-identical to the sequential export"
                );
                assert_eq!(
                    ExowareArchive::<ExowareStore>::marker(&plain.store.session(), 1)
                        .await
                        .expect("marker read")
                        .map(|marker| marker.digest.to_string()),
                    Some(crate::rows::tests::GOLDEN_SEGMENT_1_DIGEST.to_string()),
                    "N = {concurrency}: the persisted marker 1 has the golden digest"
                );
                let puts = faulty.put_count();
                assert_eq!(
                    p.backfill(backfill_request(concurrency), std::future::pending()).await,
                    Ok(BackfillOutcome::NoWork { next: 5, target_block: BACKFILL_TARGET }),
                    "N = {concurrency}: the partial segment 5 is never published"
                );
                assert_eq!(faulty.put_count(), puts, "N = {concurrency}: a rerun puts nothing");
            }
        })
        .await;
    }

    /// A8 range semantics: the plan ends at the last whole segment, a start above the next
    /// segment is a gap refused before any put, a lower start skips published segments, and
    /// `verify_existing` rebuilds them without writing.
    #[tokio::test(flavor = "multi_thread")]
    async fn backfill_range_boundaries() {
        bounded(async {
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let request = |target_block, from_segment| BackfillRequest {
                from_segment,
                target_block,
                concurrency: 1,
                verify_existing: false,
            };
            assert_eq!(
                request(39, None).plan(&config, 0).unwrap(),
                BackfillPlan { verify: 0..0, publish: Some(0..=4) },
                "a cap on a segment's last block includes that segment"
            );
            assert_eq!(
                request(38, None).plan(&config, 0).unwrap(),
                BackfillPlan { verify: 0..0, publish: Some(0..=3) },
                "a partial final segment is excluded"
            );
            assert_eq!(
                request(6, None).plan(&config, 0).unwrap(),
                BackfillPlan { verify: 0..0, publish: None },
                "no whole segment below the cap"
            );
            assert_eq!(
                request(39, Some(1)).plan(&config, 3).unwrap(),
                BackfillPlan { verify: 3..3, publish: Some(3..=4) },
                "a lower start skips published segments"
            );
            assert_eq!(
                BackfillRequest { verify_existing: true, ..request(39, Some(1)) }
                    .plan(&config, 3)
                    .unwrap(),
                BackfillPlan { verify: 1..3, publish: Some(3..=4) },
                "verify_existing rebuilds published segments from the start"
            );
            assert_eq!(
                request(39, Some(4)).plan(&config, 3).unwrap_err(),
                ArchiveError::BackfillGap { requested: 4, next: 3 },
                "a start above the next segment is a gap"
            );
            assert_eq!(
                BackfillPlan { verify: 1..3, publish: Some(3..=4) }.source_segments(),
                Some(1..=4),
                "verified and published segments are read"
            );
            assert_eq!(
                BackfillPlan { verify: 1..3, publish: None }.source_segments(),
                Some(1..=2),
                "verification alone reads the verified segments"
            );
            assert_eq!(
                BackfillPlan { verify: 0..0, publish: Some(0..=4) }.source_segments(),
                Some(0..=4),
                "a fresh archive reads every published segment"
            );
            assert_eq!(
                BackfillPlan { verify: 3..3, publish: None }.source_segments(),
                None,
                "nothing to read"
            );
            assert!(
                matches!(
                    BackfillRequest { concurrency: 0, ..request(39, None) }.plan(&config, 0),
                    Err(ArchiveError::InvalidConfig { .. })
                ),
                "concurrency 0 is refused"
            );

            let sim = TestSimulator::start().await;
            let plain = sim.archive("bf-range/", &config).await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
            let node = FixtureNode::new(Arc::clone(&fixture));
            let p = faulty_publisher(&faulty, node, config, fast_options()).await;
            assert_eq!(
                p.backfill(
                    BackfillRequest { from_segment: Some(1), ..backfill_request(1) },
                    std::future::pending()
                )
                .await,
                Err(ArchiveError::BackfillGap { requested: 1, next: 0 }),
                "gap refused"
            );
            assert_eq!(faulty.put_count(), 0, "a refused gap issues no put");
            let capped = BackfillRequest { target_block: 22, ..backfill_request(1) };
            assert!(
                matches!(
                    p.backfill(capped, std::future::pending()).await,
                    Ok(BackfillOutcome::Completed { segments: 2, .. })
                ),
                "cap 22 publishes segments 0 and 1"
            );
            assert_eq!(highest(&plain).await, Some(1), "nothing past the cap");
            let puts = faulty.put_count();
            let verify = BackfillRequest {
                from_segment: Some(0),
                target_block: 22,
                concurrency: 1,
                verify_existing: true,
            };
            assert_eq!(
                p.backfill(verify, std::future::pending()).await,
                Ok(BackfillOutcome::NoWork { next: 2, target_block: 22 }),
                "verified segments are not counted as work"
            );
            assert_eq!(faulty.put_count(), puts, "verification writes nothing");
        })
        .await;
    }

    /// A10 barrier test: with marker 1 held at N = 4, rows of later segments are in the store
    /// but no read sees them, state falls back at the old H, and the audit reports them
    /// unmarked; releasing the marker completes byte-identically.
    #[tokio::test(flavor = "multi_thread")]
    async fn speculative_rows_stay_invisible() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let clean = clean_dump(&sim, "bf-invisible-clean/", &fixture, 4).await;
            let plain = sim.archive("bf-invisible/", &config).await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
            let gate = faulty.gate(PutMatch::MarkerOf(1));
            let node = FixtureNode::new(Arc::clone(&fixture));
            let p = faulty_publisher(&faulty, node, config, fast_options()).await;
            let observe = async {
                gate.reached(1).await;
                // Index rows of every speculative segment have landed in the real store (not
                // just been attempted), and so has block 8's audit sentinel row.
                let stored = loop {
                    let stored = dump(plain.store.as_ref()).await;
                    let indexed = |segment| {
                        stored.iter().any(|(key, _)| {
                            ArchiveKey::number(key) == Some(segment)
                                && ArchiveKey::family(key)
                                    .is_some_and(|family| Family::INDEX.contains(&family))
                        })
                    };
                    if (1..=4).all(indexed) {
                        break stored;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                assert!(
                    stored.iter().any(|(key, _)| *key == ArchiveKey::block(Family::Header, 16)),
                    "rows of segment 2 are in the store"
                );
                assert!(
                    stored.iter().any(|(key, _)| *key == ArchiveKey::block(Family::Header, 8)),
                    "block 8's sentinel row is in the store"
                );
                assert_eq!(highest(&plain).await, Some(0), "marker 1 is held");

                let node = FixtureNode {
                    state_only_at: Some(7),
                    ..FixtureNode::new(Arc::clone(&fixture))
                };
                let state_reads = Arc::clone(&node.state_reads);
                let r = reader(plain.clone(), node).await;
                assert_eq!(
                    r.block(16).await.unwrap_err(),
                    ArchiveError::NotArchived { block: 16, highest: Some(7) },
                    "number reads stop at H"
                );
                assert_eq!(
                    r.block_number_by_hash(fixture.blocks[16].hash()).await.unwrap(),
                    None,
                    "hash locators stop at H"
                );
                assert_eq!(
                    r.transaction_by_hash(fixture.blocks[16].body.transactions[0].tx_hash())
                        .await
                        .unwrap(),
                    None,
                    "tx locators stop at H"
                );
                let filter = crate::LogFilter {
                    from: 16,
                    to: 16,
                    addresses: vec![],
                    topics: Default::default(),
                };
                assert_eq!(
                    r.logs(&filter).await.unwrap_err(),
                    ArchiveError::NotArchived { block: 16, highest: Some(7) },
                    "log ranges stop at H"
                );
                let sparse = fixture.sparse;
                assert_eq!(
                    fixture.states[3].accounts.get(&sparse),
                    fixture.states[7].accounts.get(&sparse),
                    "the sparse account does not change in 4..=7"
                );
                assert_eq!(
                    r.account_at(sparse, 3).await.unwrap(),
                    fixture.states[3].accounts.get(&sparse).copied(),
                    "the state below H with no archived change after it comes from the node"
                );
                assert_eq!(
                    std::mem::take(&mut *state_reads.lock().unwrap()),
                    vec![7],
                    "state at block 3 falls back at the old H = 7, not at block 3, ignoring the \
                     unmarked change at 8"
                );
                let auditor = SegmentAuditor::new(plain.clone(), config, fixture.verifier());
                assert!(
                    auditor.audit_segment(0).await.unwrap().is_clean(),
                    "segment 0 audits clean though block 8's rows follow it"
                );
                for segment in 1..=4 {
                    assert_eq!(
                        auditor.audit_segment(segment).await.unwrap().findings,
                        vec![AuditFinding::MarkerMissing],
                        "segment {segment} is unmarked"
                    );
                }
                gate.release(1);
            };
            let (outcome, ()) =
                tokio::join!(p.backfill(backfill_request(4), std::future::pending()), observe);
            assert!(
                matches!(outcome, Ok(BackfillOutcome::Completed { segments: 5, .. })),
                "completes after the release, got {outcome:?}"
            );
            let marker_order: Vec<_> = faulty
                .put_rows()
                .iter()
                .filter_map(|rows| {
                    rows.iter().find_map(|(key, _)| {
                        (ArchiveKey::family(key) == Some(Family::Marker))
                            .then(|| ArchiveKey::number(key))
                            .flatten()
                    })
                })
                .collect();
            assert_eq!(marker_order, vec![0, 1, 2, 3, 4], "markers are put once each, in order");
            assert!(dump(plain.store.as_ref()).await == clean, "byte-identical after release");
        })
        .await;
    }

    /// A3: an equal marker `k` written by someone else during block puts or during index puts
    /// (seen by the recheck after an ambiguous put) or before the commit stops this writer's
    /// puts for `k`, and the run completes; a differing one quarantines.
    #[tokio::test(flavor = "multi_thread")]
    async fn backfill_marker_races() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let clean = clean_dump(&sim, "bf-race-clean/", &fixture, 4).await;
            // The other writer publishes all of segment 1: its rows, then its marker.
            let (marker_1, equal) = {
                let probe = sim.archive("bf-race-probe/", &config).await;
                let p = publisher(probe, FixtureNode::new(Arc::clone(&fixture)), config).await;
                let rows = p.build_segment(1).await.unwrap();
                let mut equal = rows.rows;
                equal.push((ArchiveKey::marker(1), Bytes::from(rows.marker.encode())));
                (rows.marker, equal)
            };
            let small =
                PublisherOptions { export_batch_blocks: 2, max_batch_rows: 4, ..fast_options() };
            let one_index_put = PublisherOptions { export_batch_blocks: 2, ..fast_options() };
            let (first_block_put, first_index_put) =
                (PutMatch::BlockRows { first: 8, last: 9 }, PutMatch::IndexRowsOf(1));
            let segment_1_puts = |faulty: &FaultyStore<ExowareStore>| {
                (
                    count_puts(faulty, PutMatch::BlockRows { first: 8, last: 15 }),
                    count_puts(faulty, PutMatch::IndexRowsOf(1)),
                )
            };
            let (sim, fixture) = (&sim, &fixture);
            let reference = |options| async move {
                let plain =
                    sim.archive(&format!("bf-race-ref-{}/", options == small), &config).await;
                let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
                let node = FixtureNode::new(Arc::clone(fixture));
                let p = faulty_publisher(&faulty, node, config, options).await;
                p.backfill(backfill_request(1), std::future::pending()).await.unwrap();
                segment_1_puts(&faulty)
            };
            let (small_blocks, _) = reference(small).await;
            let (one_index_blocks, one_index_puts) = reference(one_index_put).await;
            assert_eq!(one_index_puts, 1, "segment 1's index rows fit in one put");
            let fail_once = |when| vec![PutFault { when, kind: FaultKind::Fail, times: 1 }];
            for (case, when, faults, options, expected) in [
                ("block puts", first_block_put, fail_once(first_block_put), small, (1, 0)),
                (
                    "index puts",
                    first_index_put,
                    fail_once(first_index_put),
                    small,
                    (small_blocks, 1),
                ),
                ("before commit", first_index_put, vec![], one_index_put, (one_index_blocks, 1)),
            ] {
                let plain =
                    sim.archive(&format!("bf-race-{}/", case.replace(' ', "-")), &config).await;
                let faulty =
                    Arc::new(
                        FaultyStore::new(Arc::clone(&plain.store), faults)
                            .with_injection(Injection { when, rows: equal.clone(), times: 1 }),
                    );
                let node = FixtureNode::new(Arc::clone(fixture));
                let p = faulty_publisher(&faulty, node, config, options).await;
                let outcome = p.backfill(backfill_request(1), std::future::pending()).await;
                assert!(
                    matches!(outcome, Ok(BackfillOutcome::Completed { segments: 5, .. })),
                    "{case}: completes, got {outcome:?}"
                );
                assert!(dump(plain.store.as_ref()).await == clean, "{case}: byte-identical");
                assert_eq!(
                    count_puts(&faulty, PutMatch::MarkerOf(1)),
                    0,
                    "{case}: this writer never puts marker 1"
                );
                assert_eq!(
                    segment_1_puts(&faulty),
                    expected,
                    "{case}: (block puts, index puts) of segment 1 stop where the marker was seen"
                );
            }

            let plain = sim.archive("bf-race-differs/", &config).await;
            let bogus = SegmentMarker { digest: B256::repeat_byte(0xbb), ..marker_1 };
            let faulty = Arc::new(
                FaultyStore::new(Arc::clone(&plain.store), fail_once(first_block_put))
                    .with_injection(Injection {
                        when: first_block_put,
                        rows: vec![(ArchiveKey::marker(1), Bytes::from(bogus.encode()))],
                        times: 1,
                    }),
            );
            let node = FixtureNode::new(Arc::clone(fixture));
            let p = faulty_publisher(&faulty, node, config, small).await;
            assert_eq!(
                p.backfill(backfill_request(1), std::future::pending()).await,
                Err(ArchiveError::Quarantined {
                    segment: 1,
                    stored: bogus.digest,
                    local: marker_1.digest
                }),
                "a differing marker quarantines"
            );
            assert_eq!(count_puts(&faulty, PutMatch::Marker), 1, "only marker 0 was put");
        })
        .await;
    }

    /// A3: a speculative segment whose first parent does not match the source's hash of the
    /// block before is refused before its first put; earlier segments still commit.
    #[tokio::test(flavor = "multi_thread")]
    async fn speculative_linkage_is_checked_before_rows() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let plain = sim.archive("bf-link/", &config).await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
            let gate = faulty.gate(PutMatch::MarkerOf(0));
            let mut node = FixtureNode::new(Arc::clone(&fixture));
            let mut forged = fixture.blocks[16].header.clone();
            forged.parent_hash = B256::repeat_byte(0x77);
            node.header_overrides.insert(16, forged);
            let header_reads = Arc::clone(&node.header_reads);
            let options = PublisherOptions { export_batch_blocks: 1, ..fast_options() };
            let p = faulty_publisher(&faulty, node, config, options).await;
            // Release marker 0 once segment 3, launched after segment 2, has written its index
            // rows, or as soon as any row of segment 2 is put; either way without waiting on the
            // predecessor-header read under test.
            let release = async {
                gate.reached(1).await;
                until(|| {
                    any_put(&faulty, PutMatch::IndexRowsOf(3))
                        || any_put(&faulty, PutMatch::BlockRows { first: 16, last: 23 })
                })
                .await;
                assert!(header_reads.lock().unwrap().contains(&15), "block 15's header was read");
                gate.release(1);
            };
            let (outcome, ()) =
                tokio::join!(p.backfill(backfill_request(4), std::future::pending()), release);
            assert_eq!(
                outcome,
                Err(ArchiveError::SourceLinkMismatch {
                    segment: 2,
                    block: 16,
                    source_hash: fixture.blocks[15].hash(),
                    parent_hash: B256::repeat_byte(0x77),
                }),
                "segment 2 is refused"
            );
            assert!(
                !any_put(&faulty, PutMatch::BlockRows { first: 16, last: 23 })
                    && !any_put(&faulty, PutMatch::IndexRowsOf(2)),
                "no row of segment 2 was put"
            );
            assert_eq!(highest(&plain).await, Some(1), "markers stop at 1");
        })
        .await;
    }

    /// A3: exhausted write recovery fails the run with markers stopping at `k − 1`, and a lost
    /// acknowledgement of a marker put is recovered by the recheck.
    #[tokio::test(flavor = "multi_thread")]
    async fn backfill_write_recovery() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let clean = clean_dump(&sim, "bf-recovery-clean/", &fixture, 4).await;

            let plain = sim.archive("bf-exhausted/", &config).await;
            let fault = PutFault {
                when: PutMatch::BlockRows { first: 16, last: 23 },
                kind: FaultKind::Fail,
                times: 100,
            };
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![fault]));
            let node = FixtureNode::new(Arc::clone(&fixture));
            let p = faulty_publisher(&faulty, node, config, fast_options()).await;
            assert_eq!(
                p.backfill(backfill_request(4), std::future::pending()).await,
                Err(ArchiveError::store("put", "injected failure")),
                "exhausted recovery fails the run"
            );
            assert_eq!(highest(&plain).await, Some(1), "markers stop at 1");
            assert_eq!(
                count_puts(&faulty, PutMatch::BlockRows { first: 16, last: 23 }),
                p.options.max_put_attempts,
                "segment 2's first put is tried exactly max_put_attempts times"
            );

            let plain = sim.archive("bf-marker-ack/", &config).await;
            let fault =
                PutFault { when: PutMatch::MarkerOf(2), kind: FaultKind::LostAck, times: 1 };
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![fault]));
            let node = FixtureNode::new(Arc::clone(&fixture));
            let p = faulty_publisher(&faulty, node, config, fast_options()).await;
            let outcome = p.backfill(backfill_request(4), std::future::pending()).await;
            assert!(
                matches!(outcome, Ok(BackfillOutcome::Completed { segments: 5, .. })),
                "a lost marker ack is recovered, got {outcome:?}"
            );
            assert_eq!(count_puts(&faulty, PutMatch::MarkerOf(2)), 1, "marker 2 is not put again");
            assert!(dump(plain.store.as_ref()).await == clean, "byte-identical");
        })
        .await;
    }

    /// A7: with a slow head-of-line segment, the window counts finished segments waiting for
    /// their commit: once segments 1..=3 have written their rows behind the held segment 0, no
    /// load or write of segment 4 is seen within a 200 ms quiet period. A timing check, not a
    /// scheduler trace: a launch delayed past the quiet period would go unseen.
    #[tokio::test(flavor = "multi_thread")]
    async fn backfill_window_is_bounded() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let plain = sim.archive("bf-window/", &config).await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
            let gate = faulty.gate(PutMatch::BlockRows { first: 0, last: 7 });
            let node = FixtureNode::new(Arc::clone(&fixture));
            let header_reads = Arc::clone(&node.header_reads);
            let options = PublisherOptions { export_batch_blocks: 2, ..fast_options() };
            let p = faulty_publisher(&faulty, node, config, options).await;
            let observe = async {
                gate.reached(1).await;
                until(|| (1..=3).all(|segment| any_put(&faulty, PutMatch::IndexRowsOf(segment))))
                    .await;
                // Segments 1..=3 are finished and queued behind segment 0; give a wrongly
                // freed slot time to launch segment 4.
                tokio::time::sleep(Duration::from_millis(200)).await;
                let reads = header_reads.lock().unwrap().clone();
                assert_eq!(
                    reads.iter().filter(|block| (32..=39).contains(*block)).collect::<Vec<_>>(),
                    vec![&39],
                    "segment 4 is not loaded while 4 segments are in the window; only the \
                     preflight reads block 39's header: {reads:?}"
                );
                assert!(
                    !any_put(&faulty, PutMatch::BlockRows { first: 32, last: 39 }),
                    "segment 4 is not written while 4 segments are in the window"
                );
                assert_eq!(highest(&plain).await, None, "nothing is committed");
                gate.release(usize::MAX >> 4);
            };
            let (outcome, ()) =
                tokio::join!(p.backfill(backfill_request(4), std::future::pending()), observe);
            assert!(
                matches!(outcome, Ok(BackfillOutcome::Completed { segments: 5, .. })),
                "completes, got {outcome:?}"
            );
        })
        .await;
    }

    /// A7: at N = 1 the next batch's load begins while the current batch's puts are in flight;
    /// the live path does not begin it within a 200 ms quiet period during them.
    #[tokio::test(flavor = "multi_thread")]
    async fn sequential_backfill_prefetches_next_batch() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let options = PublisherOptions { export_batch_blocks: 2, ..fast_options() };
            for prefetch in [true, false] {
                let plain = sim.archive(&format!("bf-prefetch-{prefetch}/"), &config).await;
                let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
                let gate = faulty.gate(PutMatch::BlockRows { first: 0, last: 1 });
                let node = FixtureNode::new(Arc::clone(&fixture));
                let header_reads = Arc::clone(&node.header_reads);
                let p = faulty_publisher(&faulty, node, config, options).await;
                let observe = async {
                    gate.reached(1).await;
                    if prefetch {
                        until(|| header_reads.lock().unwrap().contains(&2)).await;
                    } else {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        assert!(
                            !header_reads.lock().unwrap().contains(&2),
                            "the live path does not load batch 2 during batch 1's puts"
                        );
                    }
                    gate.release(1);
                };
                let run = async {
                    if prefetch {
                        let outcome = p.backfill(backfill_request(1), std::future::pending()).await;
                        assert!(
                            matches!(outcome, Ok(BackfillOutcome::Completed { segments: 5, .. })),
                            "completes, got {outcome:?}"
                        );
                    } else {
                        assert!(
                            matches!(
                                p.publish_segment(0).await,
                                Ok(PublishOutcome::Published { .. })
                            ),
                            "the live path publishes segment 0"
                        );
                    }
                };
                tokio::join!(run, observe);
            }
        })
        .await;
    }

    /// A10: shutdown signaled once segment 2's first put has landed and lost its ack (the
    /// writer is in its 30 s recheck backoff) and markers 0 and 1 are committed ends the run
    /// with exactly those two markers and the landed row, and a rerun commits the other three
    /// byte-identically. Draining blocking work at shutdown is not covered here.
    #[tokio::test(flavor = "multi_thread")]
    async fn backfill_shutdown_during_ambiguous_put() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let clean = clean_dump(&sim, "bf-shutdown-clean/", &fixture, 4).await;
            let plain = sim.archive("bf-shutdown/", &config).await;
            let fault = PutFault {
                when: PutMatch::BlockRows { first: 16, last: 23 },
                kind: FaultKind::LostAck,
                times: 1,
            };
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![fault]));
            let slow = PublisherOptions {
                initial_backoff: Duration::from_secs(30),
                max_backoff: Duration::from_secs(30),
                ..fast_options()
            };
            let node = FixtureNode::new(Arc::clone(&fixture));
            let p = faulty_publisher(&faulty, node, config, slow).await;
            let landed = || async {
                let stored = dump(plain.store.as_ref()).await;
                stored.iter().any(|(key, _)| *key == ArchiveKey::block(Family::Header, 16))
            };
            let shutdown = async {
                loop {
                    if highest(&plain).await == Some(1) && landed().await {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let started = Instant::now();
            let outcome = p.backfill(backfill_request(4), shutdown).await;
            assert!(started.elapsed() < Duration::from_secs(20), "shutdown ends the 30 s backoff");
            let Ok(BackfillOutcome::Interrupted { committed, .. }) = outcome else {
                panic!("interrupted, got {outcome:?}");
            };
            assert_eq!(committed, 2, "markers 0 and 1 are committed, segment 2 is not");
            let markers: Vec<_> = dump(plain.store.as_ref())
                .await
                .iter()
                .filter(|(key, _)| ArchiveKey::family(key) == Some(Family::Marker))
                .filter_map(|(key, _)| ArchiveKey::number(key))
                .collect();
            assert_eq!(markers, vec![0, 1], "exactly markers 0 and 1 are stored");
            assert!(landed().await, "segment 2's applied row stays in the store");
            let p = faulty_publisher(
                &faulty,
                FixtureNode::new(Arc::clone(&fixture)),
                config,
                fast_options(),
            )
            .await;
            let outcome = p.backfill(backfill_request(4), std::future::pending()).await;
            assert!(
                matches!(outcome, Ok(BackfillOutcome::Completed { segments: 3, .. })),
                "the rerun commits segments 2..=4, got {outcome:?}"
            );
            assert!(dump(plain.store.as_ref()).await == clean, "byte-identical");
        })
        .await;
    }

    /// A3 anchors: a highest marker whose last hash is not the next segment's first parent is
    /// refused before any put of any segment, even at N = 4 with the next segment's header
    /// read slowed so speculative later segments would get to write first; and marker `k − 1`
    /// changing after `k`'s rows are written is caught at `k`'s commit, which puts no marker.
    #[tokio::test(flavor = "multi_thread")]
    async fn backfill_linkage_anchors() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let seeded = |namespace: &'static str, last_hash| {
                let (sim, fixture) = (&sim, &fixture);
                async move {
                    let plain = sim.archive(namespace, &config).await;
                    publish_through(&plain, fixture, config, 1).await;
                    let marker_1 =
                        ExowareArchive::<ExowareStore>::marker(&plain.store.session(), 1)
                            .await
                            .expect("marker read")
                            .expect("marker 1");
                    let moved = SegmentMarker { last_hash, ..marker_1 };
                    (plain, moved)
                }
            };

            let (plain, bogus) = seeded("bf-anchor-highest/", B256::repeat_byte(0x99)).await;
            plain
                .store
                .put(&[(ArchiveKey::marker(1), Bytes::from(bogus.encode()))])
                .await
                .expect("bogus highest marker");
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.header_delays.insert(16, Duration::from_millis(300));
            let options = PublisherOptions { export_batch_blocks: 1, ..fast_options() };
            let p = faulty_publisher(&faulty, node, config, options).await;
            assert_eq!(
                p.backfill(backfill_request(4), std::future::pending()).await,
                Err(ArchiveError::LinkageQuarantined {
                    segment: 2,
                    predecessor_hash: bogus.last_hash,
                    parent_hash: fixture.blocks[15].hash(),
                }),
                "a wrong highest marker is refused"
            );
            assert_eq!(faulty.put_count(), 0, "no put of any segment");

            let (plain, moved) = seeded("bf-anchor-commit/", B256::repeat_byte(0x98)).await;
            let faulty = Arc::new(
                FaultyStore::new(Arc::clone(&plain.store), vec![]).with_injection(Injection {
                    when: PutMatch::IndexRowsOf(2),
                    rows: vec![(ArchiveKey::marker(1), Bytes::from(moved.encode()))],
                    times: 1,
                }),
            );
            let options = PublisherOptions { export_batch_blocks: 2, ..fast_options() };
            let node = FixtureNode::new(Arc::clone(&fixture));
            let p = faulty_publisher(&faulty, node, config, options).await;
            assert_eq!(
                p.backfill(backfill_request(1), std::future::pending()).await,
                Err(ArchiveError::LinkageQuarantined {
                    segment: 2,
                    predecessor_hash: moved.last_hash,
                    parent_hash: fixture.blocks[15].hash(),
                }),
                "marker 1 changed after segment 2's rows is caught at the commit"
            );
            assert_eq!(
                count_puts(&faulty, PutMatch::IndexRowsOf(2)),
                1,
                "segment 2's rows were written in full"
            );
            assert_eq!(count_puts(&faulty, PutMatch::Marker), 0, "no marker is put");
        })
        .await;
    }

    /// A8: an older marker with a wrong digest under a valid highest marker is only read when
    /// verification is asked for. With `verify_existing` the run quarantines on it before any
    /// put; without, it resumes after the highest marker without reading the source or the
    /// store for the skipped segments.
    #[tokio::test(flavor = "multi_thread")]
    async fn backfill_verifies_only_when_asked() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let plain = sim.archive("bf-verify/", &config).await;
            publish_through(&plain, &fixture, config, 1).await;
            let marker_0 = ExowareArchive::<ExowareStore>::marker(&plain.store.session(), 0)
                .await
                .expect("marker read")
                .expect("marker 0");
            let bad = SegmentMarker { digest: B256::repeat_byte(0xdd), ..marker_0 };
            plain
                .store
                .put(&[(ArchiveKey::marker(0), Bytes::from(bad.encode()))])
                .await
                .expect("bad older marker");
            let from_zero = |verify_existing| BackfillRequest {
                from_segment: Some(0),
                verify_existing,
                ..backfill_request(1)
            };

            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
            let node = FixtureNode::new(Arc::clone(&fixture));
            let p = faulty_publisher(&faulty, node, config, fast_options()).await;
            assert_eq!(
                p.backfill(from_zero(true), std::future::pending()).await,
                Err(ArchiveError::Quarantined {
                    segment: 0,
                    stored: bad.digest,
                    local: marker_0.digest
                }),
                "verification rebuilds segment 0 and quarantines on its marker"
            );
            assert_eq!(faulty.put_count(), 0, "verification puts nothing");

            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
            let node = FixtureNode::new(Arc::clone(&fixture));
            let header_reads = Arc::clone(&node.header_reads);
            let p = faulty_publisher(&faulty, node, config, fast_options()).await;
            faulty.take_gets();
            assert!(
                matches!(
                    p.backfill(from_zero(false), std::future::pending()).await,
                    Ok(BackfillOutcome::Completed { segments: 3, .. })
                ),
                "without verification the run resumes at segment 2"
            );
            let reads = header_reads.lock().unwrap().clone();
            assert!(
                reads.iter().all(|block| *block >= 15),
                "no header of segments 0 and 1 below the anchor is read: {reads:?}"
            );
            assert!(!faulty.take_gets().contains(&ArchiveKey::marker(0)), "marker 0 is not read");
            assert!(
                !any_put(&faulty, PutMatch::BlockRows { first: 0, last: 15 })
                    && !any_put(&faulty, PutMatch::IndexRowsOf(0))
                    && !any_put(&faulty, PutMatch::IndexRowsOf(1)),
                "nothing of segments 0 and 1 is put"
            );
        })
        .await;
    }

    /// A5: missing local data fails before any put with the table and block named; pruned
    /// senders are recovered.
    #[tokio::test(flavor = "multi_thread")]
    async fn backfill_source_eligibility() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let clean = clean_dump(&sim, "bf-source-clean/", &fixture, 4).await;
            let plain = sim.archive("bf-source/", &config).await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&plain.store), vec![]));
            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.availability.receipts = 20;
            let p = faulty_publisher(&faulty, node, config, fast_options()).await;
            assert_eq!(
                p.backfill(backfill_request(1), std::future::pending()).await,
                Err(ArchiveError::LocalDataPruned { table: "receipts", block: 0, earliest: 20 }),
                "pruned receipts fail"
            );
            assert_eq!(faulty.put_count(), 0, "no put");

            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.senders_pruned = true;
            let p = faulty_publisher(&faulty, node, config, fast_options()).await;
            assert!(
                matches!(
                    p.backfill(backfill_request(4), std::future::pending()).await,
                    Ok(BackfillOutcome::Completed { segments: 5, .. })
                ),
                "pruned senders are recovered"
            );
            assert!(dump(plain.store.as_ref()).await == clean, "byte-identical");
        })
        .await;
    }
}
