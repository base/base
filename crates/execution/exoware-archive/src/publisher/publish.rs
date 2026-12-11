//! Streaming row publication, lost-ack recovery, and marker commit for [`SegmentPublisher`].
//!
//! Enforces the T3 CAS-free publication invariants from `EXOWARE_ARCHIVE_THREAT_MODEL.md`:
//! - Block-family rows stream in `export_batch_blocks` batches, then index rows, then marker `k`.
//! - Predecessor marker `k − 1` must exist and match block `k·N`'s `parent_hash`; a mismatch
//!   quarantines export (`LinkageQuarantined`) without writing rows or overwriting markers.
//! - Ambiguous `Put` errors back off and re-read marker `k` before replaying identical bytes;
//!   a differing stored marker quarantines export (`Quarantined`).

use std::{sync::Arc, time::Instant};

use alloy_primitives::B256;
use bytes::Bytes;
use tokio::{sync::OwnedSemaphorePermit, task::JoinHandle};
use tracing::{debug, error, info, warn};

use super::{
    BatchLoading, MarkerCheck, MarkerState, PublishOutcome, PutSize, RowAnchor, RowsState,
    SegmentPublisher, SegmentWrite,
};
use crate::{
    ArchiveDomain, ArchiveError, ArchiveKey, ArchiveMetrics, ArchiveStore, BlockData, BlockSource,
    ExowareArchive, ExowareMetrics, SegmentBuilder, SegmentMarker,
};

impl<S: ArchiveStore, B: BlockSource + ?Sized> SegmentPublisher<S, B> {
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
    pub(super) async fn publish_finalized(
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
        self.commit_write(written).await
    }

    /// Row phase: streams block-family rows batch-by-batch, then index rows, handling any
    /// concurrently appearing marker `k`.
    pub(super) async fn write_rows(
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
            let blocks = Self::await_batch_load(
                load,
                segment,
                first,
                first_block,
                anchor,
                initial_parent,
                self.source.verifies_blocks_on_load(),
            )
            .await?;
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
                self.verify_row_anchor(segment, first_block, parent, anchor).await?;
            }
            let (chunk_puts, chunk_bytes, marker_appeared) =
                self.write_row_chunks(segment, MarkerCheck::Pending, &rows, prefix_len).await?;
            puts += chunk_puts;
            bytes += chunk_bytes;
            if marker_appeared {
                writing = false;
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
        let (idx_puts, idx_bytes, marker_appeared) = self
            .write_row_chunks(segment, MarkerCheck::Known(&marker), &tail.index_rows, prefix_len)
            .await?;
        written.puts += idx_puts;
        written.bytes += idx_bytes;
        if marker_appeared {
            return Ok(written);
        }
        written.state = RowsState::Written;
        Ok(written)
    }

    /// Joins a batch load handle, distinguishing stored-predecessor linkage mismatches
    /// (`LinkageQuarantined`), retryable remote intra-segment batch mismatches (`Store`), and
    /// local chain breaks (`InvalidBlock`).
    async fn await_batch_load(
        load: JoinHandle<Result<Vec<BlockData>, ArchiveError>>,
        segment: u64,
        first: u64,
        first_block: u64,
        anchor: RowAnchor,
        initial_parent: Option<B256>,
        remote_verified: bool,
    ) -> Result<Vec<BlockData>, ArchiveError> {
        match load.await.map_err(|e| ArchiveError::Local {
            reason: format!("segment build task failed: {e}"),
        })? {
            Ok(blocks) => Ok(blocks),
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
                if remote_verified && first > first_block {
                    // With `quorum == 1`, a forged earlier batch in this uncommitted segment can
                    // make honest peers disagree on the next batch's `expected_parent`. Discard
                    // the uncommitted segment and retry instead of permanently halting export.
                    return Err(ArchiveError::store(
                        "linkage",
                        format!(
                            "intra-segment batch at block {first} disagreed with prior batch tail \
                             {predecessor_hash} (got {parent_hash}); retrying uncommitted segment \
                             {segment}"
                        ),
                    ));
                }
                Err(ArchiveError::InvalidBlock {
                    block: first,
                    reason: format!(
                        "parent_hash {parent_hash} does not match predecessor {predecessor_hash}"
                    ),
                })
            }
            Err(err) => Err(err),
        }
    }

    /// Checks `parent` of block `first_block` against the predecessor marker or local source.
    async fn verify_row_anchor(
        &self,
        segment: u64,
        first_block: u64,
        parent: B256,
        anchor: RowAnchor,
    ) -> Result<(), ArchiveError>
    where
        B: 'static,
    {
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
        Ok(())
    }

    /// Plans `rows` into bounded `Put` chunks and writes them with lost-ack recovery, returning
    /// `(puts, bytes, marker_appeared)`.
    async fn write_row_chunks(
        &self,
        segment: u64,
        marker: MarkerCheck<'_>,
        rows: &[(Bytes, Bytes)],
        prefix_len: usize,
    ) -> Result<(usize, u64, bool), ArchiveError> {
        let (mut puts, mut bytes) = (0usize, 0u64);
        for range in self.options.plan_row_chunks(segment, rows, prefix_len)? {
            let chunk = &rows[range];
            match self.put_with_recovery(segment, marker, chunk).await? {
                (attempts, MarkerState::Absent) => {
                    puts += attempts;
                    bytes += PutSize::rows_bytes(chunk);
                }
                (attempts, _) => {
                    puts += attempts;
                    return Ok((puts, bytes, true));
                }
            }
        }
        Ok((puts, bytes, false))
    }

    /// Commit phase: rechecks marker `k` and predecessor `k − 1`, then writes marker `k`.
    pub(super) async fn commit_write(
        &self,
        written: SegmentWrite,
    ) -> Result<PublishOutcome, ArchiveError> {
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
}

#[cfg(test)]
mod tests {
    use std::{future::Future, sync::Mutex};

    use alloy_consensus::Header;
    use alloy_primitives::Address;
    use async_trait::async_trait;
    use base_archive::{AccountChange, BlockBody, LocalAvailability, StorageChange};
    use base_common_consensus::BaseReceipt;
    use exoware_sdk::prune_policy::PrunePolicy;
    use tokio::sync::{Barrier, oneshot};

    use super::*;
    use crate::{
        ExowareStore, Family, SegmentAuditor, SegmentLoader, SegmentRows, StoreSession,
        VALUE_PART_LEN,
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
}
