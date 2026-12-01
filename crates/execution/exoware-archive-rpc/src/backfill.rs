//! `archive-backfill`: a finite export of finalized history from an archival reth datadir.

use std::{future::Future, ops::RangeInclusive, sync::Arc};

use alloy_primitives::B256;
use base_execution_chainspec::BaseChainSpec;
use base_exoware_archive::{
    ArchiveConfig, ArchiveError, ArchiveStore, BackfillOutcome, BackfillRequest, BlockSource,
    BlockVerifier, DEFAULT_PRUNE_GRACE_SEGMENTS, ExowareArchive, ExowareStore, ProvisionOutcome,
    SegmentLoader, SegmentPublisher,
};
use base_node_runner::{BaseNode, BaseProvider, BaseProviderFactory};
use reth_chainspec::EthChainSpec;
use reth_db_api::{tables, transaction::DbTx};
use reth_provider::{
    StaticFileProviderFactory, StaticFileSegment,
    providers::{BlockchainProvider, ReadOnlyConfig},
};
use reth_prune_types::{PruneCheckpoint, PrunePurpose, PruneSegment};
use reth_storage_api::{
    BlockHashReader, BlockNumReader, DBProvider, PruneCheckpointReader, StorageSettingsCache,
};
use tracing::info;

use crate::{DEFAULT_MIN_RETENTION_MARGIN, ExowareArchiveArgs, ProviderSource};

/// Largest `--concurrency`.
pub const MAX_BACKFILL_CONCURRENCY: u64 = 64;

/// Arguments of `archive-backfill`. The archive flags are the node's `--archive.exoware.*`
/// flags; `--archive.exoware.url` is required, and the live exporter's `export`,
/// `prune-grace-segments` and `min-retention-margin` are hidden and refused.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
#[command(
    mut_arg("archive_exoware_url", |arg| arg.required(true)),
    mut_arg("archive_exoware_export", |arg| arg.hide(true)),
    mut_arg("archive_exoware_prune_grace_segments", |arg| arg.hide(true)),
    mut_arg("archive_exoware_min_retention_margin", |arg| arg.hide(true))
)]
pub struct ArchiveBackfillArgs {
    /// Store, namespace and segment layout. Leave `--archive.exoware.retain-segments` unset for
    /// a full-history archive: readers honor it as soon as the config row exists.
    #[command(flatten)]
    pub archive: ExowareArchiveArgs,

    /// First segment to consider. Lower than the next segment to publish (highest marker + 1)
    /// skips published segments; higher is a gap and is refused. Default: the next segment.
    #[arg(long = "from-segment", value_name = "SEGMENT")]
    pub from_segment: Option<u64>,

    /// Highest block to publish. Only a cap: the target never passes the datadir's persisted
    /// finalized block or its persisted head, and only whole segments are published.
    #[arg(long = "to-block", value_name = "BLOCK")]
    pub to_block: Option<u64>,

    /// Segments written at once. 1 is sequential, like the live exporter, with the next batch
    /// loaded while the current one is written. Above 1, rows of later segments are written
    /// before earlier markers (invisible until their marker) and memory grows with each
    /// segment in the window; throughput does not scale linearly.
    #[arg(
        long = "concurrency",
        default_value_t = base_exoware_archive::DEFAULT_BACKFILL_CONCURRENCY as u64,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BACKFILL_CONCURRENCY)
    )]
    pub concurrency: u64,

    /// Rebuild already published segments from `--from-segment` and compare them with their
    /// markers, writing nothing for them.
    #[arg(long = "verify-existing", default_value_t = false)]
    pub verify_existing: bool,
}

impl ArchiveBackfillArgs {
    /// Refuses the live exporter's flags, which have no meaning for a finite job.
    pub fn validate(&self) -> Result<(), BackfillError> {
        let archive = &self.archive;
        let refused = if archive.archive_exoware_export {
            Some("--archive.exoware.export")
        } else if archive.archive_exoware_prune_grace_segments != DEFAULT_PRUNE_GRACE_SEGMENTS {
            Some("--archive.exoware.prune-grace-segments")
        } else if archive.archive_exoware_min_retention_margin != DEFAULT_MIN_RETENTION_MARGIN {
            Some("--archive.exoware.min-retention-margin")
        } else {
            None
        };
        match refused {
            Some(flag) => Err(BackfillError::Args(format!(
                "{flag} configures the live exporter and is not accepted by archive-backfill"
            ))),
            None if archive.archive_exoware_url.is_none() => {
                Err(BackfillError::Args("--archive.exoware.url is required".to_string()))
            }
            None => Ok(()),
        }
    }

    /// The job for the frozen block cap `target_block`.
    pub const fn request(&self, target_block: u64) -> BackfillRequest {
        BackfillRequest {
            from_segment: self.from_segment,
            target_block,
            concurrency: self.concurrency as usize,
            verify_existing: self.verify_existing,
        }
    }
}

/// The datadir's persisted head, read once per invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersistedHead {
    /// Exact `ChainState` `LastFinalizedBlock` row.
    pub finalized: u64,
    /// Persisted execution height (the `Finish` stage checkpoint).
    pub best: u64,
}

impl PersistedHead {
    /// Reads the head in one read transaction. The finalized block is the exact
    /// `LastFinalizedBlock` row: a seek could return the `LastSafeBlock` row when the
    /// finalized one is missing, so a datadir with only a safe block has no finality.
    pub fn read<P: DBProvider + BlockNumReader>(provider: &P) -> Result<Self, BackfillError> {
        let finalized = provider
            .tx_ref()
            .get::<tables::ChainState>(tables::ChainStateKey::LastFinalizedBlock)
            .map_err(BackfillError::provider)?
            .ok_or(BackfillError::NoFinality)?;
        let best = provider.best_block_number().map_err(BackfillError::provider)?;
        Ok(Self { finalized, best })
    }

    /// The frozen block cap: the lowest of the finalized block, the persisted head and
    /// `to_block`.
    pub fn target(&self, to_block: Option<u64>) -> u64 {
        self.finalized.min(self.best).min(to_block.unwrap_or(u64::MAX))
    }
}

/// Whether a source can serve blocks `blocks` in full for the whole run. Only a trusted
/// archival source is supported: any pruning that has reached, or at the source's tip would
/// reach, the range fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEligibility {
    /// Blocks the job reads.
    pub blocks: RangeInclusive<u64>,
    /// The source's persisted head, at which configured prune modes are evaluated.
    pub tip: u64,
}

impl SourceEligibility {
    /// Prune segments that remove data the archive rows are built from, with the family they
    /// remove and the blocks past a checkpoint that may still be partially pruned. Senders are
    /// absent: pruned senders are recovered from signatures.
    pub const PRUNED_FAMILIES: [(PruneSegment, &'static str, u64); 4] = [
        (PruneSegment::Bodies, "bodies", 0),
        (PruneSegment::Receipts, "receipts", 0),
        // A history checkpoint can name the block before a partially pruned changeset block.
        (PruneSegment::AccountHistory, "account changesets", 1),
        (PruneSegment::StorageHistory, "storage changesets", 1),
    ];

    /// Checks prune checkpoints, prune modes at the tip, and with storage v2 the changeset
    /// static-file coverage. The error names the first affected segment and the family.
    pub fn check<P>(&self, provider: &P, config: &ArchiveConfig) -> Result<(), BackfillError>
    where
        P: PruneCheckpointReader + StaticFileProviderFactory + StorageSettingsCache,
    {
        let (first, last) = (*self.blocks.start(), *self.blocks.end());
        let ineligible = |family: &'static str, reason: String| BackfillError::SourceIneligible {
            segment: config.segment_of(first),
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
                let (lowest, highest) = (
                    files.get_lowest_range_start(segment),
                    files.get_highest_static_file_block(segment),
                );
                if !(lowest.is_some_and(|l| l <= first) && highest.is_some_and(|h| h >= last)) {
                    return Err(ineligible(
                        family,
                        format!(
                            "static files cover {lowest:?}..={highest:?}, not blocks {first}..={last}"
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Why pruning of `segment` reaches the range, if it does: its checkpoint, or its prune
    /// mode evaluated at the tip, plus `margin` blocks.
    pub fn reach(
        &self,
        segment: PruneSegment,
        checkpoint: &PruneCheckpoint,
        margin: u64,
    ) -> Option<String> {
        let first = *self.blocks.start();
        // A checkpoint without a block means pruning of block 0 has started.
        let pruned = checkpoint.block_number.unwrap_or(0);
        if first <= pruned.saturating_add(margin) {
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

/// Errors of `archive-backfill`. Every error before the first put leaves the store untouched,
/// provisioning included.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackfillError {
    /// Refused arguments.
    #[error("invalid archive-backfill arguments: {0}")]
    Args(String),
    /// The datadir has no exact persisted finalized block.
    #[error(
        "the source datadir has no persisted finalized block (ChainState LastFinalizedBlock); \
         --to-block is only a cap and cannot stand in for finality"
    )]
    NoFinality,
    /// The datadir belongs to another chain.
    #[error("the source datadir genesis is {datadir:?}, the chain's is {chain}")]
    GenesisMismatch {
        /// Hash of block 0 in the datadir.
        datadir: Option<B256>,
        /// The chain spec's genesis hash.
        chain: B256,
    },
    /// The source cannot serve the range in full.
    #[error("segment {segment}: source {family} unavailable: {reason}")]
    SourceIneligible {
        /// First segment the problem affects.
        segment: u64,
        /// Missing family.
        family: &'static str,
        /// What is missing.
        reason: String,
    },
    /// A source read failed.
    #[error("source read failed: {0}")]
    Provider(String),
    /// An archive or store error.
    #[error(transparent)]
    Archive(#[from] ArchiveError),
}

impl BackfillError {
    /// Maps a provider error.
    pub fn provider(err: impl std::fmt::Display) -> Self {
        Self::Provider(err.to_string())
    }
}

/// One `archive-backfill` invocation.
#[derive(Debug, Clone)]
pub struct ArchiveBackfill {
    /// Arguments.
    pub args: ArchiveBackfillArgs,
    /// Chain of the datadir.
    pub chain_spec: Arc<BaseChainSpec>,
}

impl ArchiveBackfill {
    /// Opens a datadir read-only: MDBX read-only, static files read-only and a `RocksDB`
    /// secondary (which creates scratch files next to the `RocksDB` directory and requires it
    /// to exist). Static files are not watched; they are caught up on demand. Returns the
    /// factory, for the exact finality and head reads, and a provider over it for the rows.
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

    /// Runs the job against an opened source until it completes, fails or `shutdown`. Before
    /// any put, provisioning included, it checks the arguments, the datadir's genesis, the
    /// persisted finality (frozen into the target here), the plan against the archive's highest
    /// marker and the source's eligibility for every block it reads.
    pub async fn run(
        &self,
        factory: &BaseProviderFactory,
        provider: BaseProvider,
        shutdown: impl Future<Output = ()>,
    ) -> Result<BackfillOutcome, BackfillError> {
        self.args.validate()?;
        let archive_args = &self.args.archive;
        let chain = self.chain_spec.genesis_hash();
        let config = archive_args.archive_config(self.chain_spec.chain().id(), chain)?;
        let datadir = factory.block_hash(0).map_err(BackfillError::provider)?;
        if datadir != Some(chain) {
            return Err(BackfillError::GenesisMismatch { datadir, chain });
        }
        let url = archive_args.archive_exoware_url.as_deref().unwrap_or_default();
        let archive = ExowareArchive::new(Arc::new(ExowareStore::connect(
            url,
            &archive_args.archive_exoware_namespace,
            archive_args.archive_exoware_timeout,
        )?));
        let (head, request, next) = {
            let ro = factory.provider().map_err(BackfillError::provider)?;
            let head = PersistedHead::read(&ro)?;
            let request = self.args.request(head.target(self.args.to_block));
            let next = ExowareArchive::<ExowareStore>::highest_marker(&archive.store.session())
                .await?
                .map_or(config.start_segment, |h| h.segment.saturating_add(1));
            let plan = request.plan(&config, next)?;
            if let Some(segments) = plan.source_segments() {
                let blocks =
                    config.first_block(*segments.start())..=config.last_block(*segments.end());
                SourceEligibility { blocks: blocks.clone(), tip: head.best }.check(&ro, &config)?;
                self.check_available(&ProviderSource::new(provider.clone()), &config, blocks)?;
            }
            (head, request, next)
        };
        if archive_args.archive_exoware_provision {
            match archive.provision(&config).await? {
                ProvisionOutcome::Created => info!(config = %config, "created archive config row"),
                ProvisionOutcome::AlreadyProvisioned => {
                    info!(config = %config, "archive config row already provisioned")
                }
            }
        }
        let publisher = SegmentPublisher::open(
            archive,
            Arc::new(ProviderSource::new(provider)),
            BlockVerifier::new(Arc::clone(&self.chain_spec)),
            config,
            archive_args.publisher_options(),
        )
        .await?;
        info!(
            finalized = head.finalized,
            best = head.best,
            target = request.target_block,
            next,
            concurrency = request.concurrency,
            "archive backfill planned"
        );
        let outcome = publisher.backfill(request, shutdown).await?;
        Self::log_summary(&outcome);
        Ok(outcome)
    }

    /// Fails unless the source's tables hold the first and the last block of `blocks`.
    pub fn check_available(
        &self,
        source: &ProviderSource<BaseProvider>,
        config: &ArchiveConfig,
        blocks: RangeInclusive<u64>,
    ) -> Result<(), BackfillError> {
        let availability = source.availability()?;
        for block in [*blocks.start(), *blocks.end()] {
            match SegmentLoader::check_available(&availability, block) {
                Err(ArchiveError::LocalDataPruned { table, block, earliest }) => {
                    return Err(BackfillError::SourceIneligible {
                        segment: config.segment_of(block),
                        family: table,
                        reason: format!("block {block} is pruned; the earliest held is {earliest}"),
                    });
                }
                other => other?,
            }
        }
        Ok(())
    }

    /// Logs the run's totals, its throughput and the process's peak resident memory where the
    /// platform reports it.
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

    /// Peak resident set size in kibibytes (`VmHWM` in `/proc/self/status`); `None` off Linux.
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
    use clap::{CommandFactory, Parser};
    use reth_provider::{
        ChainStateBlockWriter, PruneCheckpointWriter, test_utils::create_test_provider_factory,
    };
    use reth_prune_types::PruneMode;
    use reth_storage_api::StorageSettings;

    use super::*;

    #[derive(Debug, Parser)]
    struct CommandParser {
        #[command(flatten)]
        args: ArchiveBackfillArgs,
    }

    /// Parses `flags` after a program name.
    fn parse(flags: &[&str]) -> Result<ArchiveBackfillArgs, clap::Error> {
        CommandParser::try_parse_from(["backfill"].iter().chain(flags).copied()).map(|c| c.args)
    }

    /// Config of the tests' eligibility checks: 8-block segments.
    fn config() -> ArchiveConfig {
        ArchiveConfig::new(1, B256::repeat_byte(1), 8, 0, None).expect("config")
    }

    /// The url is required, concurrency defaults to 1 and is bounded, and the live exporter's
    /// flags are hidden from help and refused.
    #[test]
    fn args_require_url_and_refuse_live_flags() {
        assert_eq!(
            parse(&[]).expect_err("url required").kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "the url is required"
        );
        let args = parse(&["--archive.exoware.url", "http://store"]).expect("parses");
        assert_eq!(args.concurrency, 1, "sequential by default");
        assert_eq!(
            (args.from_segment, args.to_block, args.verify_existing),
            (None, None, false),
            "defaults"
        );
        assert_eq!(args.validate(), Ok(()), "a url alone is valid");
        assert_eq!(
            args.request(39),
            BackfillRequest {
                from_segment: None,
                target_block: 39,
                concurrency: 1,
                verify_existing: false
            },
            "request"
        );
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
        assert_eq!(
            args.request(39),
            BackfillRequest {
                from_segment: Some(3),
                target_block: 39,
                concurrency: 4,
                verify_existing: true
            },
            "every flag reaches the request"
        );
        for bad in ["0", "65"] {
            assert!(
                parse(&["--archive.exoware.url", "u", "--concurrency", bad]).is_err(),
                "concurrency {bad} refused"
            );
        }
        for (flags, flag) in [
            (&["--archive.exoware.export"][..], "--archive.exoware.export"),
            (
                &["--archive.exoware.prune-grace-segments", "3"][..],
                "--archive.exoware.prune-grace-segments",
            ),
            (
                &["--archive.exoware.min-retention-margin", "7"][..],
                "--archive.exoware.min-retention-margin",
            ),
        ] {
            let args = parse(&[&["--archive.exoware.url", "u"][..], flags].concat())
                .expect("hidden flags still parse");
            assert_eq!(
                args.validate(),
                Err(BackfillError::Args(format!(
                    "{flag} configures the live exporter and is not accepted by archive-backfill"
                ))),
                "{flag} refused"
            );
        }
        let help = CommandParser::command().render_long_help().to_string();
        for hidden in [
            "--archive.exoware.export ",
            "--archive.exoware.prune-grace-segments",
            "--archive.exoware.min-retention-margin",
        ] {
            assert!(!help.contains(hidden), "{hidden} is hidden from help");
        }
        for shown in ["--archive.exoware.url", "--from-segment", "--to-block", "--concurrency"] {
            assert!(help.contains(shown), "{shown} is in help");
        }
    }

    /// A2: only the exact finalized row counts; a safe-only row or no row is no finality, and
    /// the target is capped by the head and `--to-block` but never raised by it.
    #[test]
    fn persisted_head_reads_exact_finality() {
        let factory = create_test_provider_factory();
        assert_eq!(
            PersistedHead::read(&factory.provider().unwrap()),
            Err(BackfillError::NoFinality),
            "no row"
        );
        let rw = factory.provider_rw().unwrap();
        rw.save_safe_block_number(40).unwrap();
        rw.commit().unwrap();
        assert_eq!(
            PersistedHead::read(&factory.provider().unwrap()),
            Err(BackfillError::NoFinality),
            "a safe-only row is not finality"
        );
        let rw = factory.provider_rw().unwrap();
        rw.save_finalized_block_number(30).unwrap();
        rw.commit().unwrap();
        let head = PersistedHead::read(&factory.provider().unwrap()).unwrap();
        assert_eq!(head, PersistedHead { finalized: 30, best: 0 }, "exact finalized row");
        let head = PersistedHead { finalized: 30, best: 50 };
        assert_eq!(head.target(None), 30, "finality caps");
        assert_eq!(head.target(Some(100)), 30, "--to-block above finality is capped");
        assert_eq!(head.target(Some(20)), 20, "--to-block below finality caps");
        assert_eq!(PersistedHead { finalized: 30, best: 25 }.target(None), 25, "the head caps");
    }

    /// A5: a contract-log filter, pruning that has reached the range (with one block of
    /// margin for history), and a prune mode that reaches it at the tip each fail with the
    /// segment and family named; pruned senders and pruning below the range pass.
    #[test]
    fn source_eligibility_fails_closed() {
        let config = config();
        let eligibility = SourceEligibility { blocks: 16..=39, tip: 40 };
        let fresh = || {
            let factory = create_test_provider_factory();
            factory.set_storage_settings_cache(StorageSettings::v1());
            factory
        };
        let factory = fresh();
        assert_eq!(
            eligibility.check(&factory.provider().unwrap(), &config),
            Ok(()),
            "an unpruned v1 source"
        );
        let checkpoint = |block, mode| PruneCheckpoint {
            block_number: Some(block),
            tx_number: None,
            prune_mode: mode,
        };
        let cases = [
            (PruneSegment::SenderRecovery, checkpoint(39, PruneMode::Full), None),
            (PruneSegment::Receipts, checkpoint(14, PruneMode::Before(15)), None),
            (PruneSegment::AccountHistory, checkpoint(14, PruneMode::Before(15)), None),
            (
                PruneSegment::Receipts,
                checkpoint(16, PruneMode::Before(17)),
                Some(("receipts", "Receipts is pruned through block 16".to_string())),
            ),
            (
                PruneSegment::Bodies,
                checkpoint(20, PruneMode::Before(21)),
                Some(("bodies", "Bodies is pruned through block 20".to_string())),
            ),
            (
                PruneSegment::AccountHistory,
                checkpoint(15, PruneMode::Before(16)),
                Some((
                    "account changesets",
                    "AccountHistory is pruned through block 15".to_string(),
                )),
            ),
            (
                PruneSegment::StorageHistory,
                checkpoint(15, PruneMode::Before(16)),
                Some((
                    "storage changesets",
                    "StorageHistory is pruned through block 15".to_string(),
                )),
            ),
            (PruneSegment::Receipts, checkpoint(2, PruneMode::Distance(64)), None),
            (
                PruneSegment::ContractLogs,
                checkpoint(0, PruneMode::Before(1)),
                Some((
                    "receipts",
                    "receipts are pruned by a contract-log filter (Before(1)); every receipt is \
                     needed"
                        .to_string(),
                )),
            ),
        ];
        for (segment, checkpoint, expected) in cases {
            let factory = fresh();
            let rw = factory.provider_rw().unwrap();
            rw.save_prune_checkpoint(segment, checkpoint).unwrap();
            rw.commit().unwrap();
            assert_eq!(
                eligibility.check(&factory.provider().unwrap(), &config),
                expected.clone().map_or(Ok(()), |(family, reason)| Err(
                    BackfillError::SourceIneligible { segment: 2, family, reason }
                )),
                "{segment} {checkpoint:?}"
            );
        }
        let at_tip = SourceEligibility { blocks: 16..=39, tip: 10_000 + 64 + 40 };
        assert_eq!(
            at_tip.reach(PruneSegment::Receipts, &checkpoint(2, PruneMode::Distance(10_064)), 0),
            Some(
                "Receipts prune mode Distance(10064) reaches block 40 at the source tip 10104"
                    .to_string()
            ),
            "a prune mode that reaches the range at the tip fails"
        );

        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v2());
        assert_eq!(
            eligibility.check(&factory.provider().unwrap(), &config),
            Err(BackfillError::SourceIneligible {
                segment: 2,
                family: "account changesets",
                reason: "static files cover None..=None, not blocks 16..=39".to_string(),
            }),
            "v2 without changeset static files fails closed"
        );
    }
}
