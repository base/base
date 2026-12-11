//! CAS-free segment publisher.
//!
//! Each segment's rows are a deterministic function of its finalized blocks. Multiple exporters
//! converge to the same bytes without compare-and-swap by writing block rows in bounded batches,
//! then index rows, then the marker last. Before writing, predecessor marker `k − 1` must exist
//! and match block `k·N`'s `parent_hash`, and any existing marker `k` must be byte-equal to the
//! locally rebuilt one; any divergence halts export (`Quarantined` / `LinkageQuarantined`).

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
    ArchiveConfig, ArchiveDomain, ArchiveError, ArchiveKey, ArchiveMetrics, ArchiveStore,
    BackfillOutcome, BackfillRequest, BackfillStats, BlockData, BlockSource, BlockVerifier,
    DEFAULT_PRUNE_GRACE_SEGMENTS, ExowareArchive, ExowareMetrics, HighestMarker, SegmentBuilder,
    SegmentLoader, SegmentMarker,
};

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

/// Segments covered by a [`BackfillRequest`] under an [`ArchiveConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillPlan {
    /// Already published segments to rebuild and verify.
    pub verify: Range<u64>,
    /// New segments to publish in order.
    pub publish: Option<RangeInclusive<u64>>,
}

impl BackfillPlan {
    /// Last whole segment of `config` at or below `target_block`, if at or above `start_segment`.
    pub const fn last_whole_segment(config: &ArchiveConfig, target_block: u64) -> Option<u64> {
        let segment = config.segment_of(target_block);
        let last = if config.last_block(segment) == target_block {
            segment
        } else {
            match segment.checked_sub(1) {
                Some(prev) => prev,
                None => return None,
            }
        };
        if last < config.start_segment { None } else { Some(last) }
    }

    /// Plans verification and publication ranges given the archive's `next` segment.
    pub fn plan(
        request: &BackfillRequest,
        config: &ArchiveConfig,
        next: u64,
    ) -> Result<Self, ArchiveError> {
        if request.concurrency == 0 || u32::try_from(request.concurrency).is_err() {
            return Err(ArchiveError::InvalidConfig {
                reason: "backfill concurrency must be between 1 and u32::MAX".to_string(),
            });
        }
        let from = request.from_segment.unwrap_or(next).max(config.start_segment);
        if from > next {
            return Err(ArchiveError::BackfillGap { requested: from, next });
        }
        let last_whole = Self::last_whole_segment(config, request.target_block);
        let verify = if request.verify_existing {
            let verify_end =
                last_whole.map_or(from, |last| last.saturating_add(1).min(next)).max(from);
            from..verify_end
        } else {
            next..next
        };
        let publish = last_whole.filter(|last| *last >= next).map(|last| next..=last);
        Ok(Self { verify, publish })
    }

    /// Full inclusive segment range read from the source.
    pub fn source_segments(&self) -> Option<RangeInclusive<u64>> {
        let first = if self.verify.is_empty() {
            self.publish.as_ref().map(|p| *p.start())?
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

    /// Publishes `segment` from the local source once the node has finalized it.
    pub async fn publish_segment(&self, segment: u64) -> Result<PublishOutcome, ArchiveError>
    where
        B: 'static,
    {
        self.require_finalized(segment, self.finalized().await?)?;
        self.publish_finalized(segment).await
    }

    /// Publishes `segment` whose finality has been checked, streaming block batches and
    /// committing the marker last.
    async fn publish_finalized(&self, segment: u64) -> Result<PublishOutcome, ArchiveError>
    where
        B: 'static,
    {
        self.require_predecessor(segment, None).await?;
        let written = self
            .write_rows(segment, RowAnchor::PredecessorMarker, BatchLoading::Sequential, None)
            .await?;
        self.commit_write(written).await
    }

    /// Row phase: streams block-family rows batch-by-batch, then index rows, handling any
    /// concurrently appearing marker `k`.
    async fn write_rows(
        &self,
        segment: u64,
        anchor: RowAnchor,
        loading: BatchLoading,
        slot: Option<Arc<OwnedSemaphorePermit>>,
    ) -> Result<SegmentWrite, ArchiveError>
    where
        B: 'static,
    {
        let session = self.archive.store.session();
        let stored = ExowareArchive::<S>::marker(&session, segment).await?;
        let initial_parent =
            if anchor == RowAnchor::PredecessorMarker && segment > self.config.start_segment {
                ExowareArchive::<S>::marker(&session, segment - 1).await?.map(|m| m.last_hash)
            } else {
                None
            };
        let prefix_len = self.archive.store.key_prefix_len();
        let first_block = self.config.first_block(segment);
        let mut builder = SegmentBuilder::new(&self.config, segment);
        let mut writing = stored.is_none();
        let (mut puts, mut bytes) = (0usize, 0u64);
        let mut batches = self.batches(segment).peekable();
        let mut next_load: Option<JoinHandle<Result<Vec<BlockData>, ArchiveError>>> = None;
        while let Some((first, last)) = batches.next() {
            let expected_parent =
                if first == first_block { initial_parent } else { builder.parent };
            let load = next_load
                .take()
                .unwrap_or_else(|| self.spawn_load(first, last, expected_parent, slot.clone()));
            let blocks = match load.await.map_err(|e| ArchiveError::Local {
                reason: format!("segment build task failed: {e}"),
            })? {
                Ok(blocks) => blocks,
                Err(ArchiveError::LinkageQuarantined { predecessor_hash, parent_hash, .. }) => {
                    if first == first_block
                        && anchor == RowAnchor::PredecessorMarker
                        && initial_parent == Some(predecessor_hash)
                    {
                        return Err(ArchiveError::LinkageQuarantined {
                            segment,
                            predecessor_hash,
                            parent_hash,
                        });
                    }
                    return Err(ArchiveError::InvalidBlock {
                        block: first,
                        reason: format!(
                            "parent_hash {parent_hash} does not match predecessor {predecessor_hash}"
                        ),
                    });
                }
                Err(err) => return Err(err),
            };
            if loading == BatchLoading::Prefetch
                && let Some(&(next_first, next_last)) = batches.peek()
            {
                let next_parent = blocks.last().map(BlockData::hash);
                next_load = Some(self.spawn_load(next_first, next_last, next_parent, slot.clone()));
            }
            let (next, rows, parent) = self.encode_batch(builder, blocks, slot.clone()).await?;
            builder = next;
            if !writing {
                continue;
            }
            if first == first_block {
                match anchor {
                    RowAnchor::PredecessorMarker => {
                        self.require_predecessor(segment, Some(parent)).await?;
                    }
                    RowAnchor::SourcePredecessor if segment > self.config.start_segment => {
                        let prev_hash = self.source_header(first_block - 1).await?.hash_slow();
                        if parent != prev_hash {
                            return Err(ArchiveError::InvalidBlock {
                                block: first_block,
                                reason: format!(
                                    "parent_hash {parent} does not match predecessor {prev_hash}"
                                ),
                            });
                        }
                    }
                    RowAnchor::SourcePredecessor => {}
                }
            }
            for range in self.options.plan_row_chunks(segment, &rows, prefix_len)? {
                let chunk = &rows[range];
                match self.put_with_recovery(segment, MarkerCheck::Pending, chunk).await? {
                    (attempts, MarkerState::Absent) => {
                        puts += attempts;
                        bytes += PutSize::rows_bytes(chunk);
                    }
                    (attempts, _) => {
                        puts += attempts;
                        writing = false;
                        break;
                    }
                }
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
                    ArchiveDomain::Marker,
                    format!("marker {segment} disappeared during publication: {state:?}"),
                )),
            };
        }
        for range in self.options.plan_row_chunks(segment, &tail.index_rows, prefix_len)? {
            let chunk = &tail.index_rows[range];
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

    /// Commit phase: rechecks marker `k` and predecessor `k − 1`, then writes marker `k`.
    async fn commit_write(&self, written: SegmentWrite) -> Result<PublishOutcome, ArchiveError> {
        if written.state == RowsState::AlreadyPublished
            || self.marker_state(written.segment, &written.marker).await? == MarkerState::Equal
        {
            self.record_archived(written.segment, written.marker.last_hash);
            return Ok(PublishOutcome::AlreadyPublished);
        }
        self.require_predecessor(written.segment, Some(written.first_parent_hash)).await?;
        let marker_row =
            [(ArchiveKey::marker(written.segment), Bytes::from(written.marker.encode()))];
        let stored = self
            .put_with_recovery(written.segment, MarkerCheck::Known(&written.marker), &marker_row)
            .await?
            .1;
        self.record_archived(written.segment, written.marker.last_hash);
        if stored == MarkerState::Equal {
            return Ok(PublishOutcome::AlreadyPublished);
        }
        ArchiveMetrics::segments_published().increment(1);
        ExowareMetrics::highest_marker().set(written.segment as f64);
        info!(
            segment = written.segment,
            rows = written.marker.row_count,
            puts = written.puts,
            digest = %written.marker.digest,
            "published segment"
        );
        Ok(PublishOutcome::Published { puts: written.puts, rows: written.marker.row_count })
    }

    /// Fails with [`ArchiveError::Contiguity`] unless marker `segment − 1` exists or `segment`
    /// is the start segment. With `parent_hash`, requires `predecessor.last_hash == parent_hash`,
    /// else quarantines export with [`ArchiveError::LinkageQuarantined`].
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

    /// Compares marker `segment` with `local`. A differing marker quarantines export.
    pub async fn marker_state(
        &self,
        segment: u64,
        local: &SegmentMarker,
    ) -> Result<MarkerState, ArchiveError> {
        self.check_marker(segment, MarkerCheck::Known(local)).await
    }

    /// Reads marker `segment` and compares it as `check` specifies.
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
        if local.0 == *local.1 {
            return Ok(MarkerState::Equal);
        }
        ArchiveMetrics::quarantined().set(1.0);
        error!(
            segment,
            stored_digest = %local.0.digest,
            local_digest = %local.1.digest,
            "stored segment marker differs from local rows; export quarantined"
        );
        Err(ArchiveError::Quarantined { segment, stored: local.0.digest, local: local.1.digest })
    }

    /// Writes one chunk with lost-ack recovery: on ambiguous error, backs off and re-reads
    /// marker `segment` before replaying identical bytes.
    async fn put_with_recovery(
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
                    ExowareMetrics::put_latency().record(started.elapsed().as_secs_f64());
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
                MarkerState::Absent => ExowareMetrics::put_retries().increment(1),
                state => return Ok((attempt, state)),
            }
        }
    }

    /// Retries marker reads during [`Self::put_with_recovery`] up to `max_put_attempts`.
    async fn recheck_marker(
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
                    warn!(segment, read, error = %err, "marker recheck failed; retrying read");
                    tokio::time::sleep(self.options.backoff(read)).await;
                }
            }
        }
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

    /// Runs a finite backfill over a frozen finalized block cap until complete, failed, or
    /// `shutdown`. Markers are always committed in strict ascending segment order.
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
        let plan = BackfillPlan::plan(&request, &self.config, next)?;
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
        tokio::select! {
            biased;
            () = &mut shutdown => {
                stats.elapsed = started.elapsed();
                return Ok(BackfillOutcome::Interrupted { committed: 0, stats });
            }
            preflight = self.backfill_preflight(start, end) => preflight?,
        }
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
            if head > end {
                break Ok(BackfillOutcome::Completed { segments: committed, stats });
            }
            if shutdown.as_mut().now_or_never().is_some() {
                break Ok(BackfillOutcome::Interrupted { committed, stats });
            }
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
            if let Some((slot, written)) = finished.remove(&head) {
                let written: SegmentWrite = match written {
                    Ok(written) => written,
                    Err(err) => break Err(err),
                };
                let commit = self.commit_write(written);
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
        // Drain any dropped row phases still holding a blocking load/encode permit.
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

    /// Checks before any backfill put that the source holds `start..=end` and extends the
    /// highest stored marker.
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

    /// Rebuilds published `segment` without writing and verifies it matches its stored marker.
    pub async fn verify_published(&self, segment: u64) -> Result<(), ArchiveError>
    where
        B: 'static,
    {
        let session = self.archive.store.session();
        if ExowareArchive::<S>::marker(&session, segment).await?.is_none() {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Marker,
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
    use std::sync::Mutex;

    use alloy_consensus::Header;
    use alloy_primitives::Address;
    use async_trait::async_trait;
    use base_archive::{AccountChange, BlockBody, LocalAvailability, StorageChange};
    use base_common_consensus::BaseReceipt;
    use exoware_sdk::prune_policy::PrunePolicy;
    use tokio::sync::{Barrier, oneshot};

    use super::*;
    use crate::{
        ExowareStore, Family, SegmentAuditor, SegmentRows, StoreSession, VALUE_PART_LEN,
        test_utils::{
            ChainFixture, FaultKind, FaultyStore, FixtureNode, PutFault, PutMatch, TEST_N,
            TEST_TIMEOUT, TestSimulator, dump, fast_options, fixture_config, publisher,
        },
    };

    /// Ordered load/write event recorded across both [`BlockSource`] and [`ArchiveStore`].
    /// Hand-rolled wrappers share one event log across both traits, which `automock` cannot express.
    #[derive(Debug, PartialEq, Eq)]
    enum BatchEvent {
        Load(u64),
        PutBlocks(Vec<u64>),
        PutIndexes,
        PutMarker(u64),
    }

    struct RecordingSource<B> {
        inner: B,
        events: Arc<Mutex<Vec<BatchEvent>>>,
    }

    impl<B: BlockSource> BlockSource for RecordingSource<B> {
        fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
            self.inner.availability()
        }

        fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
            self.inner.finalized_block_number()
        }

        fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
            self.events.lock().unwrap().push(BatchEvent::Load(number));
            self.inner.header(number)
        }

        fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError> {
            self.inner.body(number)
        }

        fn receipts(&self, number: u64) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
            self.inner.receipts(number)
        }

        fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
            self.inner.senders(number)
        }

        fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError> {
            self.inner.account_changes(number)
        }

        fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError> {
            self.inner.storage_changes(number)
        }
    }

    #[derive(Debug)]
    struct RecordingStore<S> {
        inner: Arc<S>,
        events: Arc<Mutex<Vec<BatchEvent>>>,
    }

    #[async_trait]
    impl<S: ArchiveStore> ArchiveStore for RecordingStore<S> {
        type Session = S::Session;

        fn session(&self) -> Self::Session {
            self.inner.session()
        }

        fn fixed_session(&self, floor: Option<u64>) -> Self::Session {
            self.inner.fixed_session(floor)
        }

        async fn put(&self, rows: &[(Bytes, Bytes)]) -> Result<u64, ArchiveError> {
            let mut block_nums = Vec::new();
            let mut marker_seg = None;
            for (key, _) in rows {
                match ArchiveKey::family(key) {
                    Some(
                        Family::Header
                        | Family::Body
                        | Family::Receipts
                        | Family::Senders
                        | Family::AccountChanges
                        | Family::StorageChanges,
                    ) => {
                        if let Some(number) = ArchiveKey::number(key) {
                            block_nums.push(number);
                        }
                    }
                    Some(Family::Marker) => {
                        marker_seg = ArchiveKey::number(key);
                    }
                    _ => {}
                }
            }
            let event = marker_seg.map_or_else(
                || {
                    if block_nums.is_empty() {
                        BatchEvent::PutIndexes
                    } else {
                        block_nums.sort_unstable();
                        block_nums.dedup();
                        BatchEvent::PutBlocks(block_nums)
                    }
                },
                BatchEvent::PutMarker,
            );
            self.events.lock().unwrap().push(event);
            self.inner.put(rows).await
        }

        async fn prune(&self, policies: &[PrunePolicy]) -> Result<(), ArchiveError> {
            self.inner.prune(policies).await
        }

        fn key_prefix_len(&self) -> usize {
            self.inner.key_prefix_len()
        }
    }

    async fn bounded<F: Future>(fut: F) -> F::Output {
        tokio::time::timeout(TEST_TIMEOUT, fut).await.expect("test timed out")
    }

    /// Two independent publishers running concurrently converge to a store byte-identical to a
    /// single-writer store, with every segment passing audit.
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_publishers_converge_identically() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture_a = Arc::new(ChainFixture::standard());
            let fixture_b = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture_a, TEST_N, 0, None);

            let single = sim.archive("single/", &config).await;
            let pub_single = publisher(
                single.clone(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture_a))),
                fixture_a.verifier(),
                config,
                fast_options(),
            )
            .await;
            for seg in 0..5 {
                pub_single.publish_segment(seg).await.unwrap();
            }

            let shared = sim.archive("shared/", &config).await;
            let barrier = Arc::new(Barrier::new(2));
            let faulty_a = Arc::new(
                FaultyStore::new(Arc::clone(&shared.store), vec![])
                    .with_first_put_barrier(Arc::clone(&barrier)),
            );
            let faulty_b = Arc::new(
                FaultyStore::new(Arc::clone(&shared.store), vec![])
                    .with_first_put_barrier(Arc::clone(&barrier)),
            );
            let pub_a = publisher(
                ExowareArchive::new(faulty_a),
                Arc::new(FixtureNode::new(Arc::clone(&fixture_a))),
                fixture_a.verifier(),
                config,
                fast_options(),
            )
            .await;
            let pub_b = publisher(
                ExowareArchive::new(faulty_b),
                Arc::new(FixtureNode::new(Arc::clone(&fixture_b))),
                fixture_b.verifier(),
                config,
                fast_options(),
            )
            .await;
            let (ra, rb) = tokio::join!(
                async {
                    for seg in 0..5 {
                        pub_a.publish_segment(seg).await.unwrap();
                    }
                },
                async {
                    for seg in 0..5 {
                        pub_b.publish_segment(seg).await.unwrap();
                    }
                }
            );
            let _ = (ra, rb);
            assert_eq!(dump(shared.store.as_ref()).await, dump(single.store.as_ref()).await);
            let auditor = SegmentAuditor::new(shared, config, fixture_a.verifier());
            for seg in 0..5 {
                assert!(auditor.audit_segment(seg).await.unwrap().is_clean());
            }
        })
        .await;
    }

    /// Partial writes leave no marker visible; lost acks on data and marker recover cleanly;
    /// a failed marker recheck never replays a put.
    #[tokio::test(flavor = "multi_thread")]
    async fn partial_write_invisibility_and_lost_ack_recovery() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);

            // Fail after the first data chunk: no marker exists yet.
            let archive = sim.archive("partial/", &config).await;
            let faulty = Arc::new(FaultyStore::new(
                Arc::clone(&archive.store),
                vec![
                    PutFault { when: PutMatch::Index(2), kind: FaultKind::BeforeWrite },
                    PutFault { when: PutMatch::Index(3), kind: FaultKind::BeforeWrite },
                ],
            ));
            let mut opts = fast_options();
            opts.max_batch_rows = 4;
            opts.max_put_attempts = 2;
            let p = publisher(
                ExowareArchive::new(Arc::clone(&faulty)),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                opts,
            )
            .await;
            assert!(p.publish_segment(0).await.is_err());
            assert_eq!(
                ExowareArchive::<ExowareStore>::highest_marker(&archive.store.session())
                    .await
                    .unwrap(),
                None
            );

            // Lost ack on data chunk and on marker both converge with clean audit.
            let archive2 = sim.archive("lostack/", &config).await;
            let faulty2 = Arc::new(FaultyStore::new(
                Arc::clone(&archive2.store),
                vec![
                    PutFault { when: PutMatch::Index(1), kind: FaultKind::LostAck },
                    PutFault { when: PutMatch::Marker(0), kind: FaultKind::LostAck },
                ],
            ));
            let p2 = publisher(
                ExowareArchive::new(Arc::clone(&faulty2)),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                opts,
            )
            .await;
            assert_eq!(p2.publish_segment(0).await.unwrap(), PublishOutcome::AlreadyPublished);
            let auditor = SegmentAuditor::new(archive2, config, fixture.verifier());
            assert!(auditor.audit_segment(0).await.unwrap().is_clean());

            // Failed marker recheck aborts without issuing a replay Put.
            let archive3 = sim.archive("recheck/", &config).await;
            let faulty3 = Arc::new(FaultyStore::new(
                Arc::clone(&archive3.store),
                vec![PutFault { when: PutMatch::Index(1), kind: FaultKind::BeforeWrite }],
            ));
            faulty3.fail_reads_after_put_fault(10);
            let p3 = publisher(
                ExowareArchive::new(Arc::clone(&faulty3)),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                opts,
            )
            .await;
            assert!(p3.publish_segment(0).await.is_err());
            assert_eq!(faulty3.put_count(), 1, "failed recheck must not replay Put");
        })
        .await;
    }

    /// Contiguity, finality, config mismatch, differing marker quarantine, and predecessor
    /// linkage quarantine are all enforced without overwriting existing markers.
    #[tokio::test(flavor = "multi_thread")]
    async fn contiguity_finality_config_and_quarantine_guards() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("guards/", &config).await;

            // Config mismatch refuses open.
            let wrong_config = fixture_config(&fixture, TEST_N * 2, 0, None);
            assert!(matches!(
                SegmentPublisher::open(
                    archive.clone(),
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    fixture.verifier(),
                    wrong_config,
                    fast_options(),
                )
                .await,
                Err(ArchiveError::ConfigMismatch { .. })
            ));

            // Finality check refuses unfinalized segment.
            let node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            *node.finalized.lock().unwrap() = Some(3);
            let p = publisher(
                archive.clone(),
                Arc::clone(&node),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            assert!(matches!(p.publish_segment(0).await, Err(ArchiveError::NotFinalized { .. })));

            // Contiguity refuses segment 1 before marker 0.
            *node.finalized.lock().unwrap() = Some(40);
            assert!(matches!(
                p.publish_segment(1).await,
                Err(ArchiveError::Contiguity { segment: 1, missing: 0 })
            ));

            // Differing marker 0 quarantines without overwriting.
            let bogus = SegmentMarker {
                last_hash: B256::repeat_byte(0xaa),
                row_count: 1,
                digest: B256::repeat_byte(0xbb),
            };
            archive
                .store
                .put(&[(ArchiveKey::marker(0), Bytes::from(bogus.encode()))])
                .await
                .unwrap();
            assert!(matches!(
                p.publish_segment(0).await,
                Err(ArchiveError::Quarantined { segment: 0, .. })
            ));
            assert_eq!(
                ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 0).await.unwrap(),
                Some(bogus)
            );

            // Broken predecessor linkage quarantines segment 1 without writing any rows of seg 1.
            assert!(matches!(
                p.publish_segment(1).await,
                Err(ArchiveError::LinkageQuarantined { segment: 1, .. })
            ));
            assert_eq!(
                archive.store.session().get(&ArchiveKey::block(Family::Header, 8)).await.unwrap(),
                None
            );
        })
        .await;
    }

    /// Streamed export bounds peak held blocks to `export_batch_blocks`, produces byte-identical
    /// output across batch sizes, and stops cleanly on shutdown.
    #[tokio::test(flavor = "multi_thread")]
    async fn streamed_batches_and_shutdown() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let expected = SegmentRows::build(&config, 0, &fixture.blocks[0..8]).unwrap();

            let baseline_archive = sim.archive("batch-baseline/", &config).await;
            let baseline_pub = publisher(
                baseline_archive.clone(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            baseline_pub.publish_segment(0).await.unwrap();
            let baseline_dump = dump(baseline_archive.store.as_ref()).await;

            for (batch_blocks, expected_batches) in [
                (1u64, vec![vec![0], vec![1], vec![2], vec![3], vec![4], vec![5], vec![6], vec![7]]),
                (3u64, vec![vec![0, 1, 2], vec![3, 4, 5], vec![6, 7]]),
                (8u64, vec![vec![0, 1, 2, 3, 4, 5, 6, 7]]),
            ] {
                let archive = sim.archive(&format!("batch-{batch_blocks}/"), &config).await;
                let events = Arc::new(Mutex::new(Vec::new()));
                let node = FixtureNode::new(Arc::clone(&fixture));
                // Also verify sender recovery when the sender table is pruned.
                node.availability.lock().unwrap().senders = 100;
                let rec_source =
                    Arc::new(RecordingSource { inner: node, events: Arc::clone(&events) });
                let rec_store = Arc::new(RecordingStore {
                    inner: Arc::clone(&archive.store),
                    events: Arc::clone(&events),
                });
                let mut opts = fast_options();
                opts.export_batch_blocks = batch_blocks;
                let p = SegmentPublisher::open(
                    ExowareArchive::new(rec_store),
                    rec_source,
                    fixture.verifier(),
                    config,
                    opts,
                )
                .await
                .unwrap();
                p.publish_segment(0).await.unwrap();
                assert_eq!(
                    ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 0)
                        .await
                        .unwrap(),
                    Some(expected.marker),
                    "batch size {batch_blocks} must commit identical marker"
                );
                assert_eq!(
                    dump(archive.store.as_ref()).await,
                    baseline_dump,
                    "batch size {batch_blocks} must produce byte-identical store rows"
                );

                let mut expected_events = Vec::new();
                for batch in expected_batches {
                    for &block in &batch {
                        expected_events.push(BatchEvent::Load(block));
                    }
                    expected_events.push(BatchEvent::PutBlocks(batch));
                }
                expected_events.push(BatchEvent::PutIndexes);
                expected_events.push(BatchEvent::PutMarker(0));
                assert_eq!(
                    *events.lock().unwrap(),
                    expected_events,
                    "batch size {batch_blocks} must interleave loads and puts per batch before indexes and marker"
                );
            }

            // Shutdown before first round writes nothing.
            let archive = sim.archive("shutdown/", &config).await;
            let p = publisher(
                archive.clone(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            let (tx, rx) = oneshot::channel::<()>();
            tx.send(()).unwrap();
            p.run_until(async move {
                let _ = rx.await;
            })
            .await
            .unwrap();
            assert_eq!(
                ExowareArchive::<ExowareStore>::highest_marker(&archive.store.session())
                    .await
                    .unwrap(),
                None
            );

            // Local availability check rejects pruned tables before reading.
            let node = FixtureNode::new(Arc::clone(&fixture));
            node.availability.lock().unwrap().receipts = 5;
            assert!(matches!(
                SegmentLoader::load_range(&node, config.first_block(0), config.last_block(0)),
                Err(ArchiveError::LocalDataPruned { table: "receipts", .. })
            ));
        })
        .await;
    }

    /// A block body larger than `VALUE_PART_LEN` splits into continuation parts, publishes
    /// cleanly, and passes segment audit.
    #[tokio::test(flavor = "multi_thread")]
    async fn oversized_body_publishes_in_continuation_parts() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture =
                Arc::new(ChainFixture::new(TEST_N, 4).with_deposit_input(3, VALUE_PART_LEN));
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("big-body/", &config).await;
            let p = publisher(
                archive.clone(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            p.publish_segment(0).await.unwrap();
            let base =
                archive.store.session().get(&ArchiveKey::block(Family::Body, 3)).await.unwrap();
            let part1 = archive
                .store
                .session()
                .get(&ArchiveKey::block_part(Family::Body, 3, 1))
                .await
                .unwrap();
            assert_eq!(base.as_ref().map(Bytes::len), Some(VALUE_PART_LEN));
            assert!(part1.as_ref().is_some_and(|p| !p.is_empty() && p.len() < VALUE_PART_LEN));
            let auditor = SegmentAuditor::new(archive, config, fixture.verifier());
            assert!(auditor.audit_segment(0).await.unwrap().is_clean());
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_backfill_commits_in_order_resumes_and_verifies_existing() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::new(TEST_N * 3, 4));
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("backfill-test/", &config).await;
            let p = publisher(
                archive.clone(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;

            // Gap above next segment is refused before any put.
            let gap = BackfillRequest {
                from_segment: Some(2),
                target_block: TEST_N * 3 - 1,
                concurrency: 2,
                verify_existing: false,
            };
            assert_eq!(
                p.backfill(gap, std::future::pending()).await,
                Err(ArchiveError::BackfillGap { requested: 2, next: 0 })
            );

            // Ready shutdown stops immediately without committing segments.
            let req = BackfillRequest {
                from_segment: None,
                target_block: TEST_N * 2 + 2,
                concurrency: 2,
                verify_existing: false,
            };
            let interrupted = p.backfill(req, std::future::ready(())).await.unwrap();
            assert!(matches!(interrupted, BackfillOutcome::Interrupted { committed: 0, .. }));
            assert_eq!(p.next_segment().await.unwrap(), 0);

            // Target block partway through segment 2 only publishes segments 0 and 1.
            let outcome = p.backfill(req, std::future::pending()).await.unwrap();
            assert!(matches!(outcome, BackfillOutcome::Completed { segments: 2, .. }));
            assert_eq!(p.next_segment().await.unwrap(), 2);

            // Rerun with same target reports NoWork; verify_existing validates segments 0..2.
            let verify = BackfillRequest {
                from_segment: Some(0),
                target_block: TEST_N * 2 + 2,
                concurrency: 1,
                verify_existing: true,
            };
            assert_eq!(
                p.backfill(verify, std::future::pending()).await.unwrap(),
                BackfillOutcome::NoWork { next: 2, target_block: TEST_N * 2 + 2 }
            );

            // Corrupting marker 0 is detected by verify_existing as Quarantined.
            let mut bad = ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 0)
                .await
                .unwrap()
                .unwrap();
            bad.digest.0[0] ^= 0xFF;
            archive.store.put(&[(ArchiveKey::marker(0), Bytes::from(bad.encode()))]).await.unwrap();
            assert!(matches!(
                p.backfill(verify, std::future::pending()).await,
                Err(ArchiveError::Quarantined { segment: 0, .. })
            ));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn verify_existing_caps_at_last_whole_segment_within_target_block() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::new(TEST_N * 3, 4));
            let config = fixture_config(&fixture, TEST_N, 0, None);

            // Plan-level assertions for target_block below next, below from, and below one segment.
            let capped = BackfillPlan::plan(
                &BackfillRequest {
                    from_segment: Some(0),
                    target_block: TEST_N * 2 + 3,
                    concurrency: 1,
                    verify_existing: true,
                },
                &config,
                5,
            )
            .unwrap();
            assert_eq!(capped.verify, 0..2, "verify must stop at last whole segment within target");
            assert_eq!(capped.publish, None);
            assert_eq!(capped.source_segments(), Some(0..=1));

            let below_from = BackfillPlan::plan(
                &BackfillRequest {
                    from_segment: Some(3),
                    target_block: TEST_N * 2 - 1,
                    concurrency: 1,
                    verify_existing: true,
                },
                &config,
                5,
            )
            .unwrap();
            assert!(below_from.verify.is_empty(), "target below from must produce empty verify");
            assert_eq!(below_from.source_segments(), None);

            let sub_segment = BackfillPlan::plan(
                &BackfillRequest {
                    from_segment: Some(0),
                    target_block: TEST_N - 2,
                    concurrency: 1,
                    verify_existing: true,
                },
                &config,
                5,
            )
            .unwrap();
            assert!(sub_segment.verify.is_empty(), "sub-segment target must produce empty verify");
            assert_eq!(sub_segment.source_segments(), None);

            // Publish segments 0..=2, then corrupt marker 2 above the capped target_block.
            let archive = sim.archive("verify-cap/", &config).await;
            let p = publisher(
                archive.clone(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            let seed = BackfillRequest {
                from_segment: None,
                target_block: TEST_N * 3 - 1,
                concurrency: 2,
                verify_existing: false,
            };
            assert!(matches!(
                p.backfill(seed, std::future::pending()).await.unwrap(),
                BackfillOutcome::Completed { segments: 3, .. }
            ));
            let mut bad = ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 2)
                .await
                .unwrap()
                .unwrap();
            bad.digest.0[0] ^= 0xFF;
            archive.store.put(&[(ArchiveKey::marker(2), Bytes::from(bad.encode()))]).await.unwrap();

            // Target partway through segment 2 must verify only segments 0..2 and ignore segment 2.
            let capped_req = BackfillRequest {
                from_segment: Some(0),
                target_block: TEST_N * 2 + 2,
                concurrency: 1,
                verify_existing: true,
            };
            assert_eq!(
                p.backfill(capped_req, std::future::pending()).await.unwrap(),
                BackfillOutcome::NoWork { next: 3, target_block: TEST_N * 2 + 2 },
                "verify_existing must not read or verify segments above target_block"
            );

            // Target covering segment 2 must verify segment 2 and detect the corruption.
            let full_req = BackfillRequest {
                from_segment: Some(0),
                target_block: TEST_N * 3 - 1,
                concurrency: 1,
                verify_existing: true,
            };
            assert!(matches!(
                p.backfill(full_req, std::future::pending()).await,
                Err(ArchiveError::Quarantined { segment: 2, .. })
            ));
        })
        .await;
    }
}
