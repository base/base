//! `archive-backfill`: backend-agnostic finite export of finalized history from a read-only
//! archival reth datadir.

use std::{future::Future, ops::RangeInclusive, sync::Arc};

use alloy_primitives::B256;
use base_archive::{
    ArchiveError, BackfillOutcome, BackfillRequest, BlockSource, DEFAULT_BACKFILL_CONCURRENCY,
    SegmentLoader,
};
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::{BaseNode, BaseProvider, BaseProviderFactory};
use reth_chainspec::EthChainSpec;
use reth_primitives_traits::NodePrimitives;
use reth_provider::{
    StaticFileProviderFactory, StaticFileSegment,
    providers::{BlockchainProvider, ReadOnlyConfig, StaticFileProvider},
};
use reth_prune_types::{PruneCheckpoint, PrunePurpose, PruneSegment};
use reth_storage_api::{
    BlockHashReader, BlockNumReader, DBProvider, PruneCheckpointReader, StorageSettingsCache,
};
use tracing::info;

use crate::{ArchiveArgs, ArchiveBackend, ProviderSource};

/// Maximum `--concurrency` for `archive-backfill`.
pub const MAX_BACKFILL_CONCURRENCY: u64 = 64;

/// Arguments of `archive-backfill`. Live-exporter flags are hidden and rejected.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
#[cfg_attr(
    feature = "exoware",
    command(
        mut_arg("archive_exoware_export", |arg| arg.hide(true)),
        mut_arg("archive_exoware_prune_grace_segments", |arg| arg.hide(true)),
        mut_arg("archive_exoware_min_retention_margin", |arg| arg.hide(true)),
        mut_arg("archive_export_server_listen", |arg| arg.hide(true))
    )
)]
pub struct ArchiveBackfillArgs {
    /// Selected archive backend flags.
    #[command(flatten)]
    pub archive: ArchiveArgs,

    /// First unit/segment to consider; lower than `next` skips (or verifies with
    /// `--verify-existing`) already published units, higher is rejected as a gap.
    #[arg(long = "from-segment", value_name = "SEGMENT")]
    pub from_segment: Option<u64>,

    /// Upper block cap (never exceeds persisted finalized block or persisted head; only whole
    /// units/segments are published).
    #[arg(long = "to-block", value_name = "BLOCK")]
    pub to_block: Option<u64>,

    /// Units/segments written concurrently (`1..=64`).
    #[arg(
        long = "concurrency",
        default_value_t = DEFAULT_BACKFILL_CONCURRENCY as u64,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BACKFILL_CONCURRENCY)
    )]
    pub concurrency: u64,

    /// Rebuild already published units from `--from-segment` and compare against stored digests.
    #[arg(long = "verify-existing", default_value_t = false, requires = "from_segment")]
    pub verify_existing: bool,
}

impl ArchiveBackfillArgs {
    /// Resolves the configured [`ArchiveBackend`] and rejects live-exporter-only flags.
    pub fn validate(&self) -> Result<Arc<dyn ArchiveBackend>, BackfillError> {
        #[cfg(feature = "exoware")]
        if self.archive.export_server.enabled() {
            return Err(BackfillError::Args(
                "--archive.export-server.listen configures the live read-only export server and is not accepted by archive-backfill"
                    .to_string(),
            ));
        }
        let backend = self.archive.backend()?.ok_or_else(|| {
            BackfillError::Args("an archive backend must be configured".to_string())
        })?;
        backend.validate_backfill().map_err(BackfillError::Args)?;
        Ok(backend)
    }

    /// Builds the core [`BackfillRequest`] for `target_block`.
    pub const fn request(&self, target_block: u64) -> BackfillRequest {
        BackfillRequest {
            from_segment: self.from_segment,
            target_block,
            concurrency: self.concurrency as usize,
            verify_existing: self.verify_existing,
        }
    }
}

/// Persisted finalized and best block heights read once from the source datadir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersistedHead {
    /// Exact `ChainState::LastFinalizedBlock` row.
    pub finalized: u64,
    /// Persisted execution height (`Finish` stage checkpoint).
    pub best: u64,
}

impl PersistedHead {
    /// Reads persisted finality and execution head in one read transaction.
    pub fn read<P: DBProvider + BlockNumReader>(provider: &P) -> Result<Self, BackfillError> {
        let finalized = ProviderSource::<BaseProvider>::finalized_row(provider)?
            .ok_or(BackfillError::NoFinality)?;
        let best = provider.best_block_number().map_err(BackfillError::provider)?;
        Ok(Self { finalized, best })
    }

    /// Frozen block cap: minimum of persisted finalized, persisted best, and optional `to_block`.
    pub fn target(&self, to_block: Option<u64>) -> u64 {
        self.finalized.min(self.best).min(to_block.unwrap_or(u64::MAX))
    }
}

/// Verifies an archival source holds every required family across `blocks` without pruning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEligibility {
    /// Inclusive block range the job will read.
    pub blocks: RangeInclusive<u64>,
    /// Source persisted tip at which configured prune modes are evaluated.
    pub tip: u64,
}

impl SourceEligibility {
    /// Prune segments affecting backfill inputs (`(segment, label, partial-block margin)`).
    pub const PRUNED_FAMILIES: [(PruneSegment, &'static str, u64); 4] = [
        (PruneSegment::Bodies, "bodies", 0),
        (PruneSegment::Receipts, "receipts", 0),
        (PruneSegment::AccountHistory, "account changesets", 1),
        (PruneSegment::StorageHistory, "storage changesets", 1),
    ];

    /// Checks prune checkpoints, configured prune modes, and v2 changeset static-file coverage.
    pub fn check<P>(&self, provider: &P) -> Result<(), BackfillError>
    where
        P: PruneCheckpointReader + StaticFileProviderFactory + StorageSettingsCache,
    {
        let (first, last) = (*self.blocks.start(), *self.blocks.end());
        let ineligible = |family: &'static str, reason: String| BackfillError::SourceIneligible {
            block: first,
            family,
            reason,
        };
        if let Some(checkpoint) = provider
            .get_prune_checkpoint(PruneSegment::ContractLogs)
            .map_err(BackfillError::provider)?
        {
            return Err(ineligible(
                "receipts",
                format!(
                    "receipts are pruned by a contract-log filter ({:?}); every receipt is needed",
                    checkpoint.prune_mode
                ),
            ));
        }
        for (segment, family, margin) in Self::PRUNED_FAMILIES {
            let Some(checkpoint) =
                provider.get_prune_checkpoint(segment).map_err(BackfillError::provider)?
            else {
                continue;
            };
            if let Some(reason) = self.reach(segment, &checkpoint, margin) {
                return Err(ineligible(family, reason));
            }
        }
        if provider.cached_storage_settings().is_v2() {
            let files = provider.static_file_provider();
            for (segment, family) in [
                (StaticFileSegment::AccountChangeSets, "account changesets"),
                (StaticFileSegment::StorageChangeSets, "storage changesets"),
            ] {
                Self::check_static_file_coverage(&files, segment, family, first, last)?;
            }
        }
        Ok(())
    }

    /// Walks static-file jars across `first..=last` contiguously, ensuring no interior file gap
    /// and verifying `.csoff` changeset offset metadata covers every overlapped jar.
    pub fn check_static_file_coverage<N: NodePrimitives>(
        files: &StaticFileProvider<N>,
        segment: StaticFileSegment,
        family: &'static str,
        first: u64,
        last: u64,
    ) -> Result<(), BackfillError> {
        let mut cursor = first;
        while cursor <= last {
            let jar =
                files.get_segment_provider_for_block(segment, cursor, None).map_err(|err| {
                    BackfillError::SourceIneligible {
                        block: cursor,
                        family,
                        reason: format!("missing static file for block {cursor}: {err}"),
                    }
                })?;
            let Some(range) = jar.user_header().block_range() else {
                return Err(BackfillError::SourceIneligible {
                    block: cursor,
                    family,
                    reason: format!("static file covering block {cursor} has no block range"),
                });
            };
            if !range.contains(cursor) {
                return Err(BackfillError::SourceIneligible {
                    block: cursor,
                    family,
                    reason: format!(
                        "static file gap at block {cursor}: nearest file covers {}..={}",
                        range.start(),
                        range.end()
                    ),
                });
            }
            let covered_end = range.end().min(last);
            if jar.read_changeset_offset(cursor).map_err(BackfillError::provider)?.is_none()
                || jar
                    .read_changeset_offset(covered_end)
                    .map_err(BackfillError::provider)?
                    .is_none()
            {
                return Err(BackfillError::SourceIneligible {
                    block: cursor,
                    family,
                    reason: format!(
                        "static file {}..={} lacks changeset offset metadata for blocks \
                         {cursor}..={covered_end}",
                        range.start(),
                        range.end()
                    ),
                });
            }
            if range.end() >= last {
                break;
            }
            cursor = range.end().saturating_add(1);
        }
        Ok(())
    }

    /// Returns a refusal reason if `checkpoint` or its prune mode reaches `self.blocks`.
    pub fn reach(
        &self,
        segment: PruneSegment,
        checkpoint: &PruneCheckpoint,
        margin: u64,
    ) -> Option<String> {
        let first = *self.blocks.start();
        if let Some(pruned) = checkpoint.block_number
            && first <= pruned.saturating_add(margin)
        {
            return Some(format!("{segment} is pruned through block {pruned}"));
        }
        match checkpoint.prune_mode.prune_target_block(self.tip, segment, PrunePurpose::User) {
            Ok(Some((target, mode))) if first <= target.saturating_add(margin) => Some(format!(
                "{segment} prune mode {mode:?} reaches block {target} at the source tip {}",
                self.tip
            )),
            Ok(_) => None,
            Err(err) => Some(format!("{segment} prune mode is not understood: {err}")),
        }
    }
}

/// Errors returned by `archive-backfill`. All preflight errors leave the store untouched.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackfillError {
    /// Invalid CLI arguments or backend configuration.
    #[error("invalid archive-backfill arguments: {0}")]
    Args(String),
    /// Source datadir lacks an exact `LastFinalizedBlock` row.
    #[error(
        "the source datadir has no persisted finalized block (ChainState LastFinalizedBlock); \
         --to-block is only a cap and cannot stand in for finality"
    )]
    NoFinality,
    /// Source datadir genesis differs from the configured chain spec.
    #[error("the source datadir genesis is {datadir:?}, the chain's is {chain}")]
    GenesisMismatch {
        /// Hash of block 0 in the datadir.
        datadir: Option<B256>,
        /// Expected chain spec genesis hash.
        chain: B256,
    },
    /// Source lacks required unpruned data for the planned range.
    #[error("block {block}: source {family} unavailable: {reason}")]
    SourceIneligible {
        /// First affected block.
        block: u64,
        /// Missing data family.
        family: &'static str,
        /// Reason it is missing.
        reason: String,
    },
    /// Local provider read error.
    #[error("source read failed: {0}")]
    Provider(String),
    /// Archive or store error.
    #[error(transparent)]
    Archive(#[from] ArchiveError),
}

impl BackfillError {
    /// Maps a local provider error into [`BackfillError::Provider`].
    pub fn provider(err: impl std::fmt::Display) -> Self {
        Self::Provider(err.to_string())
    }
}

/// Executes one finite `archive-backfill` invocation over any [`ArchiveBackend`].
#[derive(Debug, Clone)]
pub struct ArchiveBackfill {
    /// Backfill arguments.
    pub args: ArchiveBackfillArgs,
    /// Chain spec of the datadir.
    pub chain_spec: Arc<BaseChainSpec>,
}

impl ArchiveBackfill {
    /// Opens a datadir read-only (MDBX, static files without watching, and `RocksDB` secondary).
    pub fn open_source(
        chain_spec: Arc<BaseChainSpec>,
        config: ReadOnlyConfig,
        runtime: reth_tasks::Runtime,
    ) -> eyre::Result<(BaseProviderFactory, BaseProvider)> {
        let factory = BaseNode::provider_factory_builder().open_read_only(
            chain_spec,
            config.no_watch(),
            runtime,
        )?;
        let provider = BlockchainProvider::new(factory.clone())?;
        Ok((factory, provider))
    }

    /// Runs the backfill until completion, failure, or Ctrl-C, returning an error if interrupted.
    pub async fn execute_read_only(
        self,
        config: ReadOnlyConfig,
        runtime: reth_tasks::Runtime,
    ) -> eyre::Result<()> {
        let _ = self.args.validate()?;
        let (factory, provider) = Self::open_source(Arc::clone(&self.chain_spec), config, runtime)?;
        let shutdown = async {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        match self.run(&factory, provider, shutdown).await? {
            BackfillOutcome::Interrupted { committed, .. } => Err(eyre::eyre!(
                "archive backfill interrupted after {committed} segments; rerun to resume"
            )),
            BackfillOutcome::NoWork { .. } | BackfillOutcome::Completed { .. } => Ok(()),
        }
    }

    /// Runs the job against an already opened source until completion, error, or `shutdown`.
    pub async fn run(
        &self,
        factory: &BaseProviderFactory,
        provider: BaseProvider,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<BackfillOutcome, BackfillError> {
        let backend = self.args.validate()?;
        self.run_with_backend(backend.as_ref(), factory, provider, shutdown).await
    }

    /// Runs the job against `backend` and an already opened source until completion, error, or
    /// `shutdown`.
    pub async fn run_with_backend(
        &self,
        backend: &dyn ArchiveBackend,
        factory: &BaseProviderFactory,
        provider: BaseProvider,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<BackfillOutcome, BackfillError> {
        backend.validate_backfill().map_err(BackfillError::Args)?;
        let chain = self.chain_spec.genesis_hash();
        let datadir = factory.block_hash(0).map_err(BackfillError::provider)?;
        if datadir != Some(chain) {
            return Err(BackfillError::GenesisMismatch { datadir, chain });
        }
        let backfiller = backend
            .build_backfiller(Arc::clone(&self.chain_spec))
            .map_err(|err| BackfillError::Args(err.to_string()))?
            .ok_or_else(|| {
                BackfillError::Args(format!(
                    "archive backend '{}' does not support offline backfill",
                    backend.name()
                ))
            })?;
        let (head, request, next) = {
            let ro = factory.provider().map_err(BackfillError::provider)?;
            let head = PersistedHead::read(&ro)?;
            let request = self.args.request(head.target(self.args.to_block));
            let (next, blocks) = backfiller.plan_blocks(&request).await?;
            if let Some(blocks) = blocks {
                SourceEligibility { blocks: blocks.clone(), tip: head.best }.check(&ro)?;
                self.check_available(&ProviderSource::new(provider.clone()), blocks)?;
            }
            (head, request, next)
        };
        info!(
            backend = backend.name(),
            finalized = head.finalized,
            best = head.best,
            target = request.target_block,
            next,
            concurrency = request.concurrency,
            "archive backfill planned"
        );
        let source: Arc<dyn BlockSource> = Arc::new(ProviderSource::new(provider));
        let outcome = backfiller.backfill(source, request, Box::pin(shutdown)).await?;
        Self::log_summary(&outcome);
        Ok(outcome)
    }

    /// Fails unless the source holds both ends of `blocks`.
    pub fn check_available(
        &self,
        source: &ProviderSource<BaseProvider>,
        blocks: RangeInclusive<u64>,
    ) -> Result<(), BackfillError> {
        let availability = source.availability()?;
        for block in [*blocks.start(), *blocks.end()] {
            match SegmentLoader::check_available(&availability, block) {
                Err(ArchiveError::LocalDataPruned { table, block, earliest }) => {
                    return Err(BackfillError::SourceIneligible {
                        block,
                        family: table,
                        reason: format!("block {block} is pruned; the earliest held is {earliest}"),
                    });
                }
                other => other?,
            }
        }
        Ok(())
    }

    /// Logs totals and peak RSS (`VmHWM` on Linux).
    pub fn log_summary(outcome: &BackfillOutcome) {
        let peak_rss_kib = Self::peak_rss_kib();
        match outcome {
            BackfillOutcome::NoWork { next, target_block } => {
                info!(next, target_block, "archive backfill: no whole finalized segment pending")
            }
            BackfillOutcome::Completed { segments: count, stats }
            | BackfillOutcome::Interrupted { committed: count, stats } => info!(
                completed = matches!(outcome, BackfillOutcome::Completed { .. }),
                segments = count,
                blocks = stats.blocks,
                bytes = stats.bytes,
                puts = stats.puts,
                elapsed = ?stats.elapsed,
                blocks_per_sec = stats.blocks_per_sec(),
                peak_rss_kib,
                "archive backfill finished"
            ),
        }
    }

    /// Reads Linux `VmHWM` in `KiB` from `/proc/self/status`, if available.
    pub fn peak_rss_kib() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))?
            .trim()
            .trim_end_matches("kB")
            .trim()
            .parse()
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use reth_provider::test_utils::create_test_provider_factory;
    use reth_prune_types::PruneMode;
    use reth_stages_types::{StageCheckpoint, StageId};
    use reth_storage_api::{ChainStateBlockWriter, PruneCheckpointWriter, StageCheckpointWriter};

    use super::*;

    #[derive(Debug, Parser)]
    struct CommandParser {
        #[command(flatten)]
        args: ArchiveBackfillArgs,
    }

    fn parse(flags: &[&str]) -> Result<ArchiveBackfillArgs, clap::Error> {
        CommandParser::try_parse_from(["backfill"].iter().chain(flags).copied()).map(|c| c.args)
    }

    #[test]
    fn args_require_backend_and_enforce_concurrency_bounds() {
        let empty = parse(&[]).expect("parses without backend");
        assert!(matches!(empty.validate(), Err(BackfillError::Args(_))));
        for bad in ["0", "65"] {
            assert!(parse(&["--concurrency", bad]).is_err());
        }
        assert_eq!(
            parse(&["--verify-existing"]).expect_err("requires --from-segment").kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[cfg(feature = "exoware")]
    #[test]
    fn exoware_backfill_args_reject_live_exporter_flags() {
        let args = parse(&[
            "--archive.exoware.url",
            "http://store",
            "--from-segment",
            "3",
            "--to-block",
            "100",
            "--concurrency",
            "4",
            "--verify-existing",
        ])
        .expect("parses");
        assert!(args.validate().is_ok());
        assert_eq!(
            args.request(39),
            BackfillRequest {
                from_segment: Some(3),
                target_block: 39,
                concurrency: 4,
                verify_existing: true
            }
        );

        for flags in [
            &["--archive.exoware.export"][..],
            &["--archive.exoware.prune-grace-segments", "3"][..],
            &["--archive.exoware.min-retention-margin", "7"][..],
        ] {
            let args = parse(&[&["--archive.exoware.url", "u"][..], flags].concat()).unwrap();
            assert!(matches!(args.validate(), Err(BackfillError::Args(_))));
        }
    }

    #[test]
    fn persisted_head_requires_finality_and_eligibility_rejects_pruned_ranges() {
        let factory = create_test_provider_factory();
        let rw = factory.provider_rw().unwrap();
        rw.save_safe_block_number(20).unwrap();
        rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(25)).unwrap();
        rw.commit().unwrap();

        let ro = factory.provider().unwrap();
        assert_eq!(PersistedHead::read(&ro), Err(BackfillError::NoFinality));
        drop(ro);

        let rw = factory.provider_rw().unwrap();
        rw.save_finalized_block_number(18).unwrap();
        rw.save_prune_checkpoint(
            PruneSegment::AccountHistory,
            PruneCheckpoint { block_number: Some(7), tx_number: None, prune_mode: PruneMode::Full },
        )
        .unwrap();
        rw.commit().unwrap();

        let ro = factory.provider().unwrap();
        let head = PersistedHead::read(&ro).unwrap();
        assert_eq!(head, PersistedHead { finalized: 18, best: 25 });
        assert_eq!(head.target(Some(100)), 18);
        assert_eq!(head.target(Some(12)), 12);

        // AccountHistory checkpoint at 7 has margin 1 (block 8 may be partially pruned).
        let err = SourceEligibility { blocks: 8..=15, tip: 25 }.check(&ro).unwrap_err();
        assert!(matches!(
            err,
            BackfillError::SourceIneligible { block: 8, family: "account changesets", .. }
        ));

        // An untouched checkpoint (`block_number: None`) means nothing has been pruned yet,
        // so blocks 0..=7 are eligible unless the prune mode itself reaches block 0.
        let untouched = PruneCheckpoint {
            block_number: None,
            tx_number: None,
            prune_mode: PruneMode::Distance(100),
        };
        assert_eq!(
            SourceEligibility { blocks: 0..=7, tip: 25 }.reach(
                PruneSegment::AccountHistory,
                &untouched,
                1
            ),
            None
        );
    }
}
