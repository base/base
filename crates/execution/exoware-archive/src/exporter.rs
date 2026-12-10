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
                    let next = self.config.first_block(publisher.next_segment().await?);
                    preflight(next)?;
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
