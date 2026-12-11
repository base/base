//! Finite concurrent windowed backfill with strict ascending marker commits.
//!
//! Row writes run concurrently up to [`BackfillRequest::concurrency`] using
//! [`RowAnchor::SourcePredecessor`], while markers commit strictly in ascending segment order so
//! an interrupted backfill leaves only invisible orphan rows until rerun (T3/T8 in
//! `EXOWARE_ARCHIVE_THREAT_MODEL.md`). `--verify-existing` is capped at the last whole segment
//! within `target_block`.

use std::{
    collections::BTreeMap,
    future::Future,
    ops::{Range, RangeInclusive},
    pin::Pin,
    sync::Arc,
    time::Instant,
};

use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::info;

use super::{BatchLoading, RowAnchor, RowsState, SegmentPublisher, SegmentWrite};
use crate::{
    ArchiveConfig, ArchiveDomain, ArchiveError, ArchiveMetrics, ArchiveStore, BackfillOutcome,
    BackfillRequest, BackfillStats, BlockSource, ExowareArchive, SegmentLoader,
};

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

impl<S: ArchiveStore, B: BlockSource + ?Sized> SegmentPublisher<S, B> {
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
        if !self.verify_existing_segments(plan.verify, shutdown.as_mut()).await? {
            stats.elapsed = started.elapsed();
            return Ok(BackfillOutcome::Interrupted { committed: 0, stats });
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
        self.run_backfill_window(start, end, request.concurrency, started, &mut stats, shutdown)
            .await
    }

    /// Rebuilds and verifies each segment in `verify`, returning `false` if interrupted by
    /// `shutdown`.
    async fn verify_existing_segments<F: Future<Output = ()>>(
        &self,
        verify: Range<u64>,
        mut shutdown: Pin<&mut F>,
    ) -> Result<bool, ArchiveError>
    where
        B: 'static,
    {
        for segment in verify {
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(false),
                verified = self.verify_published(segment) => verified?,
            }
        }
        Ok(true)
    }

    /// Drives the concurrent row-write window over `start..=end`, committing markers in strict
    /// ascending order and draining blocking load/encode permits before returning.
    async fn run_backfill_window<F: Future<Output = ()>>(
        &self,
        start: u64,
        end: u64,
        window_size: usize,
        started: Instant,
        stats: &mut BackfillStats,
        mut shutdown: Pin<&mut F>,
    ) -> Result<BackfillOutcome, ArchiveError>
    where
        B: 'static,
    {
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
                break Ok(BackfillOutcome::Completed { segments: committed, stats: *stats });
            }
            if shutdown.as_mut().now_or_never().is_some() {
                break Ok(BackfillOutcome::Interrupted { committed, stats: *stats });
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
                let written = match written {
                    Ok(written) => written,
                    Err(err) => break Err(err),
                };
                if let Err(err) =
                    self.commit_ready_segment(written, slot, &mut running, &mut finished).await
                {
                    break Err(err);
                }
                committed += 1;
                self.record_backfill_progress(head, end, committed, written, started, stats);
                head += 1;
                continue;
            }
            tokio::select! {
                biased;
                () = &mut shutdown => {
                    break Ok(BackfillOutcome::Interrupted { committed, stats: *stats });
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

    /// Commits marker for `written` while continuing to poll concurrent in-flight row phases,
    /// releasing `slot` as soon as the marker commit completes.
    async fn commit_ready_segment<Fut>(
        &self,
        written: SegmentWrite,
        slot: Arc<OwnedSemaphorePermit>,
        running: &mut FuturesUnordered<Fut>,
        finished: &mut BTreeMap<
            u64,
            (Arc<OwnedSemaphorePermit>, Result<SegmentWrite, ArchiveError>),
        >,
    ) -> Result<(), ArchiveError>
    where
        Fut: Future<Output = (u64, Arc<OwnedSemaphorePermit>, Result<SegmentWrite, ArchiveError>)>,
    {
        let commit = self.commit_write(written);
        tokio::pin!(commit);
        let outcome = loop {
            tokio::select! {
                biased;
                outcome = &mut commit => break outcome,
                Some((segment, done_slot, done_written)) = running.next() => {
                    finished.insert(segment, (done_slot, done_written));
                }
            }
        };
        drop(slot);
        outcome.map(|_| ())
    }

    /// Updates backfill stats, metrics, and progress logs after committing `head`.
    fn record_backfill_progress(
        &self,
        head: u64,
        end: u64,
        committed: u64,
        written: SegmentWrite,
        started: Instant,
        stats: &mut BackfillStats,
    ) {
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

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::{
        ArchiveKey, ExowareStore,
        test_utils::{
            ChainFixture, FixtureNode, TEST_N, TEST_TIMEOUT, TestSimulator, fast_options,
            fixture_config, publisher,
        },
    };

    async fn bounded<F: Future>(fut: F) -> F::Output {
        tokio::time::timeout(TEST_TIMEOUT, fut).await.expect("test timed out")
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
