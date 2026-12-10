//! Live [`HistoryExporter`] implementation backed by [`SegmentPublisher`].

use std::{ops::RangeInclusive, sync::Arc};

use alloy_eips::BlockNumHash;
use async_trait::async_trait;
use base_archive::{
    ArchiveError, BackfillOutcome, BackfillRequest, BlockSource, BlockVerifier, ExportPreflight,
    HistoryBackfiller, HistoryExporter,
};
use futures::future::BoxFuture;
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::{
    ArchiveConfig, ArchiveStore, BackfillPlan, ExowareArchive, ExowareStore, ProvisionOutcome,
    PublisherOptions, SegmentPublisher,
};

/// Live Exoware exporter implementing [`HistoryExporter`].
#[derive(Debug)]
pub struct ExowareExporter {
    /// Connected Exoware store namespace.
    pub store: Arc<ExowareStore>,
    /// Canonical block verifier.
    pub verifier: BlockVerifier,
    /// Expected archive configuration.
    pub config: ArchiveConfig,
    /// Publisher batching, retry, and retention options.
    pub options: PublisherOptions,
    /// Whether to provision the config row on startup if absent.
    pub provision: bool,
}

#[async_trait]
impl HistoryExporter for ExowareExporter {
    async fn run(
        self: Box<Self>,
        source: Arc<dyn BlockSource>,
        preflight: ExportPreflight,
        archived: watch::Sender<Option<BlockNumHash>>,
        shutdown: BoxFuture<'static, ()>,
    ) -> Result<(), ArchiveError> {
        tokio::pin!(shutdown);
        let mut failures = 0;
        let publisher = loop {
            let opened = tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                opened = async {
                    let archive = ExowareArchive::new(Arc::clone(&self.store));
                    if self.provision {
                        match archive.provision(&self.config).await? {
                            ProvisionOutcome::Created => {
                                info!(config = %self.config, "created archive config row");
                            }
                            ProvisionOutcome::AlreadyProvisioned => {
                                info!(config = %self.config, "archive config row already provisioned");
                            }
                        }
                    }
                    let publisher = SegmentPublisher::open(
                        archive,
                        Arc::clone(&source),
                        self.verifier.clone(),
                        self.config,
                        self.options,
                    )
                    .await?
                    .with_archived(archived.clone());
                    let (next_segment, highest) = publisher.peek_next_segment().await?;
                    preflight(self.config.first_block(next_segment))?;
                    if let Some(highest) = &highest {
                        publisher.announce_marker(highest);
                    }
                    Ok(publisher)
                } => opened,
            };
            match opened {
                Ok(publisher) => break publisher,
                Err(err @ (ArchiveError::Store { .. } | ArchiveError::ConfigMissing)) => {
                    failures += 1;
                    warn!(error = %err, failures, "archive store not ready; exporter retrying");
                    tokio::select! {
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(self.options.backoff(failures)) => {}
                    }
                }
                Err(err @ ArchiveError::ExportGap { .. }) => {
                    failures += 1;
                    error!(
                        error = %err,
                        failures,
                        "archive gap blocks live export; retrying until backfilled while pruning and ExEx WAL remain held"
                    );
                    tokio::select! {
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(self.options.backoff(failures)) => {}
                    }
                }
                Err(err) => return Err(err),
            }
        };
        info!(config = %publisher.config, "archive exporter started");
        publisher.run_until(shutdown).await
    }
}

#[async_trait]
impl HistoryBackfiller for ExowareExporter {
    async fn plan_blocks(
        &self,
        request: &BackfillRequest,
    ) -> Result<(u64, Option<RangeInclusive<u64>>), ArchiveError> {
        let next = ExowareArchive::<ExowareStore>::highest_marker(&self.store.session())
            .await?
            .map_or(self.config.start_segment, |h| h.segment.saturating_add(1));
        let plan = BackfillPlan::plan(request, &self.config, next)?;
        let blocks = plan.source_segments().map(|segs| {
            self.config.first_block(*segs.start())..=self.config.last_block(*segs.end())
        });
        Ok((next, blocks))
    }

    async fn backfill(
        self: Box<Self>,
        source: Arc<dyn BlockSource>,
        request: BackfillRequest,
        shutdown: BoxFuture<'static, ()>,
    ) -> Result<BackfillOutcome, ArchiveError> {
        let archive = ExowareArchive::new(Arc::clone(&self.store));
        if self.provision {
            match archive.provision(&self.config).await? {
                ProvisionOutcome::Created => {
                    info!(config = %self.config, "created archive config row")
                }
                ProvisionOutcome::AlreadyProvisioned => {
                    info!(config = %self.config, "archive config row already provisioned")
                }
            }
        }
        let publisher =
            SegmentPublisher::open(archive, source, self.verifier, self.config, self.options)
                .await?;
        publisher.backfill(request, shutdown).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::sync::oneshot;

    use super::*;
    use crate::test_utils::{
        ChainFixture, FixtureNode, TEST_N, TEST_TIMEOUT, TestSimulator, fast_options,
        fixture_config, publisher,
    };

    /// A seeded marker whose hash the node can verify must not advance the prune-hold watch
    /// channel while startup preflight fails with `ExportGap`; once preflight passes, the hold
    /// advances to the seeded marker.
    #[tokio::test(flavor = "multi_thread")]
    async fn exporter_holds_marker_until_preflight_passes() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("preflight-hold/", &config).await;

            // Seed segment 0 with a real, node-verifiable marker.
            let seeder = publisher(
                archive.clone(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            seeder.publish_segment(0).await.unwrap();
            let expected_head = BlockNumHash::new(7, fixture.blocks[7].header.hash_slow());

            // While preflight fails with ExportGap, the exporter retries without announcing the
            // seeded marker to the prune-hold channel.
            let (archived_tx, archived_rx) = watch::channel(None);
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let shutdown_slot = Arc::new(Mutex::new(Some(shutdown_tx)));
            let attempts = Arc::new(AtomicUsize::new(0));
            let seen_next = Arc::new(Mutex::new(Vec::new()));
            let preflight_attempts = Arc::clone(&attempts);
            let preflight_next = Arc::clone(&seen_next);
            let preflight_shutdown = Arc::clone(&shutdown_slot);
            let exporter = Box::new(ExowareExporter {
                store: Arc::clone(&archive.store),
                verifier: fixture.verifier(),
                config,
                options: fast_options(),
                provision: false,
            });
            exporter
                .run(
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    Box::new(move |next| {
                        preflight_next.lock().unwrap().push(next);
                        if preflight_attempts.fetch_add(1, Ordering::AcqRel) >= 1
                            && let Some(tx) = preflight_shutdown.lock().unwrap().take()
                        {
                            let _ = tx.send(());
                        }
                        Err(ArchiveError::ExportGap {
                            block: next,
                            earliest: next + TEST_N,
                            family: "headers",
                        })
                    }),
                    archived_tx,
                    Box::pin(async move {
                        let _ = shutdown_rx.await;
                    }),
                )
                .await
                .expect("exporter shuts down cleanly while retrying ExportGap");

            assert!(
                attempts.load(Ordering::Acquire) >= 2,
                "preflight must run across retry rounds"
            );
            assert_eq!(
                *seen_next.lock().unwrap(),
                vec![TEST_N; attempts.load(Ordering::Acquire)],
                "preflight must receive the first block after seeded segment 0"
            );
            assert_eq!(
                *archived_rx.borrow(),
                None,
                "prune hold must never advance while preflight is failing"
            );

            // Once preflight passes, the seeded marker is announced.
            let (archived_tx, mut archived_rx) = watch::channel(None);
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            *node.finalized.lock().unwrap() = Some(7);
            let exporter = Box::new(ExowareExporter {
                store: Arc::clone(&archive.store),
                verifier: fixture.verifier(),
                config,
                options: fast_options(),
                provision: false,
            });
            let handle = tokio::spawn(exporter.run(
                node,
                Box::new(|_| Ok(())),
                archived_tx,
                Box::pin(async move {
                    let _ = shutdown_rx.await;
                }),
            ));
            archived_rx.changed().await.expect("seeded marker must be announced after preflight");
            assert_eq!(
                *archived_rx.borrow(),
                Some(expected_head),
                "prune hold must advance to seeded segment 0 once preflight succeeds"
            );
            let _ = shutdown_tx.send(());
            handle.await.unwrap().expect("exporter shuts down cleanly");
        })
        .await
        .expect("test timed out");
    }
}
