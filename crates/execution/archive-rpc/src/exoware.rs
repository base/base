//! Exoware archive backend adapter and `--archive.exoware.*` CLI arguments.

use std::{sync::Arc, time::Duration};

use alloy_primitives::B256;
use base_archive::{BlockVerifier, HistoryBackfiller, HistoryExporter, HistoryReader, NodeState};
use base_execution_chainspec::BaseChainSpec;
use base_exoware_archive::{
    ArchiveConfig, ArchiveError, DEFAULT_CACHE_BYTES, DEFAULT_EXPORT_BATCH_BLOCKS,
    DEFAULT_NAMESPACE, DEFAULT_PREFETCH_BLOCKS, DEFAULT_PREFETCH_BYTES,
    DEFAULT_PRUNE_GRACE_SEGMENTS, DEFAULT_STORE_TIMEOUT, ExowareExporter, ExowareHistoryReader,
    ExowareReaderOptions, ExowareStore, MAX_BLOCKS_PER_SEGMENT, PublisherOptions, ReaderLimits,
};
use reth_chainspec::EthChainSpec;
use tracing::info;

use crate::{
    ArchiveBackend, DEFAULT_CALL_BUDGET, DEFAULT_SPECULATIVE_PASSES, DEFAULT_SPECULATIVE_READS,
    DEFAULT_TRACE_BUDGET, ExecutionBudgets, RetentionRequirements, SpeculationConfig,
};

/// Default blocks per segment (`N = 8192`).
pub const DEFAULT_SEGMENT_BLOCKS: u64 = 8_192;

/// Default `--archive.exoware.connections`. Eight balanced HTTP/2 connections prevent small
/// reads from queueing behind large responses under concurrent load.
pub const DEFAULT_STORE_CONNECTIONS: usize = 8;

/// Default `--archive.exoware.min-retention-margin`, in blocks.
pub const DEFAULT_MIN_RETENTION_MARGIN: u64 = 4_096;

/// Exoware archive arguments. Leaving `--archive.exoware.url` unset turns the backend off and
/// leaves the node unchanged. The store API key is read by the SDK from `EXOWARE_API_KEY` only;
/// there is no flag for it.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
#[command(next_help_heading = "Exoware archive")]
pub struct ExowareArchiveArgs {
    /// Exoware store URL. Unset disables the archive.
    #[arg(long = "archive.exoware.url", id = "archive_exoware_url", value_name = "URL")]
    pub archive_exoware_url: Option<String>,

    /// Key namespace inside the store (lowercase letters, digits, and `-`, ending in `/`).
    #[arg(
        long = "archive.exoware.namespace",
        id = "archive_exoware_namespace",
        default_value = DEFAULT_NAMESPACE,
        value_parser = Self::parse_namespace,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_namespace: String,

    /// Publish finalized segments from this node.
    #[arg(
        long = "archive.exoware.export",
        id = "archive_exoware_export",
        default_value_t = false,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_export: bool,

    /// Write the archive config row at startup if absent. An existing row must match.
    #[arg(
        long = "archive.exoware.provision",
        id = "archive_exoware_provision",
        default_value_t = false,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_provision: bool,

    /// Blocks per segment.
    #[arg(
        long = "archive.exoware.segment-blocks",
        id = "archive_exoware_segment_blocks",
        default_value_t = DEFAULT_SEGMENT_BLOCKS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BLOCKS_PER_SEGMENT),
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_segment_blocks: u64,

    /// First archived block; must be a multiple of the segment size.
    #[arg(
        long = "archive.exoware.start-block",
        id = "archive_exoware_start_block",
        default_value_t = 0,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_start_block: u64,

    /// Most recent segments to keep; older segments are pruned. Unset keeps everything.
    #[arg(
        long = "archive.exoware.retain-segments",
        id = "archive_exoware_retain_segments",
        value_parser = clap::value_parser!(u64).range(1..),
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_retain_segments: Option<u64>,

    /// Timeout of one store call and store budget of one archive read request.
    #[arg(
        long = "archive.exoware.timeout",
        id = "archive_exoware_timeout",
        default_value = "5s",
        value_parser = humantime::parse_duration,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_timeout: Duration,

    /// Whole-execution time budget for `eth_call` and `eth_simulateV1` over archived state.
    #[arg(
        long = "archive.exoware.call-budget",
        id = "archive_exoware_call_budget",
        default_value = "5s",
        value_parser = humantime::parse_duration,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_call_budget: Duration,

    /// Whole-execution time budget for `trace_*`, `debug_trace*`, and `eth_callMany` over archived
    /// state.
    #[arg(
        long = "archive.exoware.trace-budget",
        id = "archive_exoware_trace_budget",
        default_value = "10s",
        value_parser = humantime::parse_duration,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_trace_budget: Duration,

    /// Segments kept below the earliest served segment before rows are physically pruned.
    #[arg(
        long = "archive.exoware.prune-grace-segments",
        id = "archive_exoware_prune_grace_segments",
        default_value_t = DEFAULT_PRUNE_GRACE_SEGMENTS,
        value_parser = clap::value_parser!(u64).range(1..),
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_prune_grace_segments: u64,

    /// Blocks the exporter loads, encodes, and writes per batch.
    #[arg(
        long = "archive.exoware.export-batch-blocks",
        id = "archive_exoware_export_batch_blocks",
        default_value_t = DEFAULT_EXPORT_BATCH_BLOCKS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BLOCKS_PER_SEGMENT),
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_export_batch_blocks: u64,

    /// Blocks of history a reader-only node must keep beyond one segment to cover finality lag.
    #[arg(
        long = "archive.exoware.min-retention-margin",
        id = "archive_exoware_min_retention_margin",
        default_value_t = DEFAULT_MIN_RETENTION_MARGIN,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_min_retention_margin: u64,

    /// Bytes of changesets prefetched per execution over archived state; `0` disables prefetch.
    #[arg(
        long = "archive.exoware.prefetch-bytes",
        id = "archive_exoware_prefetch_bytes",
        default_value_t = DEFAULT_PREFETCH_BYTES,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_prefetch_bytes: usize,

    /// Blocks after an execution's base block whose changesets are prefetched.
    #[arg(
        long = "archive.exoware.prefetch-blocks",
        id = "archive_exoware_prefetch_blocks",
        default_value_t = DEFAULT_PREFETCH_BLOCKS,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_prefetch_blocks: u64,

    /// Maximum speculative passes per execution over archived state; `0` disables speculation.
    #[arg(
        long = "archive.exoware.speculative-passes",
        id = "archive_exoware_speculative_passes",
        default_value_t = DEFAULT_SPECULATIVE_PASSES,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_speculative_passes: usize,

    /// Maximum speculative store reads in flight across the node; `0` disables speculation.
    #[arg(
        long = "archive.exoware.speculative-reads",
        id = "archive_exoware_speculative_reads",
        default_value_t = DEFAULT_SPECULATIVE_READS,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_speculative_reads: usize,

    /// Bytes of the reader's cross-request cache; `0` disables caching.
    #[arg(
        long = "archive.exoware.cache-bytes",
        id = "archive_exoware_cache_bytes",
        default_value_t = DEFAULT_CACHE_BYTES,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_cache_bytes: usize,

    /// Independent HTTP/2 connections to the store; `0` uses the SDK default transport.
    #[arg(
        long = "archive.exoware.connections",
        id = "archive_exoware_connections",
        default_value_t = DEFAULT_STORE_CONNECTIONS,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_connections: usize,
}

impl Default for ExowareArchiveArgs {
    fn default() -> Self {
        Self {
            archive_exoware_url: None,
            archive_exoware_namespace: DEFAULT_NAMESPACE.to_string(),
            archive_exoware_export: false,
            archive_exoware_provision: false,
            archive_exoware_segment_blocks: DEFAULT_SEGMENT_BLOCKS,
            archive_exoware_start_block: 0,
            archive_exoware_retain_segments: None,
            archive_exoware_timeout: DEFAULT_STORE_TIMEOUT,
            archive_exoware_call_budget: DEFAULT_CALL_BUDGET,
            archive_exoware_trace_budget: DEFAULT_TRACE_BUDGET,
            archive_exoware_prune_grace_segments: DEFAULT_PRUNE_GRACE_SEGMENTS,
            archive_exoware_export_batch_blocks: DEFAULT_EXPORT_BATCH_BLOCKS,
            archive_exoware_min_retention_margin: DEFAULT_MIN_RETENTION_MARGIN,
            archive_exoware_prefetch_bytes: DEFAULT_PREFETCH_BYTES,
            archive_exoware_prefetch_blocks: DEFAULT_PREFETCH_BLOCKS,
            archive_exoware_speculative_passes: DEFAULT_SPECULATIVE_PASSES,
            archive_exoware_speculative_reads: DEFAULT_SPECULATIVE_READS,
            archive_exoware_cache_bytes: DEFAULT_CACHE_BYTES,
            archive_exoware_connections: DEFAULT_STORE_CONNECTIONS,
        }
    }
}

impl ExowareArchiveArgs {
    /// Parses `--archive.exoware.namespace` using [`ExowareStore::validate_namespace`].
    pub fn parse_namespace(namespace: &str) -> Result<String, ArchiveError> {
        ExowareStore::validate_namespace(namespace)?;
        Ok(namespace.to_string())
    }

    /// Whether the Exoware archive backend is enabled at runtime.
    pub const fn enabled(&self) -> bool {
        self.archive_exoware_url.is_some()
    }

    /// Connects to the configured Exoware store namespace.
    pub fn connect_store(&self) -> eyre::Result<Arc<ExowareStore>> {
        let url = self
            .archive_exoware_url
            .as_deref()
            .ok_or_else(|| eyre::eyre!("--archive.exoware.url is not set"))?;
        Ok(Arc::new(ExowareStore::connect_with(
            url,
            &self.archive_exoware_namespace,
            self.archive_exoware_timeout,
            self.archive_exoware_connections,
        )?))
    }

    /// Builds the [`ArchiveConfig`] for `chain_id` and `genesis_hash`.
    pub fn archive_config(
        &self,
        chain_id: u64,
        genesis_hash: B256,
    ) -> Result<ArchiveConfig, ArchiveError> {
        let blocks = self.archive_exoware_segment_blocks;
        if blocks == 0 || !self.archive_exoware_start_block.is_multiple_of(blocks) {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "--archive.exoware.start-block {} is not a multiple of --archive.exoware.segment-blocks {blocks}",
                    self.archive_exoware_start_block
                ),
            });
        }
        ArchiveConfig::new(
            chain_id,
            genesis_hash,
            blocks,
            self.archive_exoware_start_block / blocks,
            self.archive_exoware_retain_segments,
        )
    }

    /// Publisher tuning derived from these arguments.
    pub fn publisher_options(&self) -> PublisherOptions {
        PublisherOptions {
            prune_grace_segments: self.archive_exoware_prune_grace_segments,
            export_batch_blocks: self.archive_exoware_export_batch_blocks,
            ..PublisherOptions::default()
        }
    }
}

impl ArchiveBackend for ExowareArchiveArgs {
    fn name(&self) -> &'static str {
        "exoware"
    }

    fn exex_id(&self) -> &'static str {
        "exoware-archive"
    }

    fn retention(&self) -> RetentionRequirements {
        RetentionRequirements {
            export: self.archive_exoware_export,
            required_blocks: self
                .archive_exoware_segment_blocks
                .saturating_add(self.archive_exoware_min_retention_margin),
        }
    }

    fn execution_budgets(&self) -> ExecutionBudgets {
        ExecutionBudgets {
            call: self.archive_exoware_call_budget,
            trace: self.archive_exoware_trace_budget,
        }
    }

    fn speculation(&self) -> SpeculationConfig {
        SpeculationConfig {
            passes: self.archive_exoware_speculative_passes,
            reads: self.archive_exoware_speculative_reads,
        }
    }

    fn build_reader(
        &self,
        node: Arc<dyn NodeState>,
        chain_spec: Arc<BaseChainSpec>,
        retry_after: Duration,
    ) -> eyre::Result<Arc<dyn HistoryReader>> {
        let store = self.connect_store()?;
        info!(
            namespace = %self.archive_exoware_namespace,
            timeout = ?self.archive_exoware_timeout,
            connections = self.archive_exoware_connections,
            "starting Exoware archive reader"
        );
        Ok(Arc::new(ExowareHistoryReader::new(
            store,
            node,
            BlockVerifier::new(Arc::clone(&chain_spec)),
            chain_spec.chain().id(),
            chain_spec.genesis_hash(),
            ExowareReaderOptions {
                limits: ReaderLimits {
                    cache_bytes: self.archive_exoware_cache_bytes,
                    prefetch_blocks: self.archive_exoware_prefetch_blocks,
                    ..ReaderLimits::default()
                },
                budget: self.archive_exoware_timeout,
                retry_after,
                prefetch_bytes: self.archive_exoware_prefetch_bytes,
            },
        )))
    }

    fn build_exporter(
        &self,
        chain_spec: Arc<BaseChainSpec>,
    ) -> eyre::Result<Option<Box<dyn HistoryExporter>>> {
        if !self.archive_exoware_export {
            return Ok(None);
        }
        let store = self.connect_store()?;
        let config = self.archive_config(chain_spec.chain().id(), chain_spec.genesis_hash())?;
        Ok(Some(Box::new(ExowareExporter {
            store,
            verifier: BlockVerifier::new(chain_spec),
            config,
            options: self.publisher_options(),
            provision: self.archive_exoware_provision,
        })))
    }

    fn validate_backfill(&self) -> Result<(), String> {
        let refused = if self.archive_exoware_export {
            Some("--archive.exoware.export")
        } else if self.archive_exoware_prune_grace_segments != DEFAULT_PRUNE_GRACE_SEGMENTS {
            Some("--archive.exoware.prune-grace-segments")
        } else if self.archive_exoware_min_retention_margin != DEFAULT_MIN_RETENTION_MARGIN {
            Some("--archive.exoware.min-retention-margin")
        } else {
            None
        };
        refused.map_or(Ok(()), |flag| {
            Err(format!(
                "{flag} configures the live exporter and is not accepted by archive-backfill"
            ))
        })
    }

    fn build_backfiller(
        &self,
        chain_spec: Arc<BaseChainSpec>,
    ) -> eyre::Result<Option<Box<dyn HistoryBackfiller>>> {
        let config = self.archive_config(chain_spec.chain().id(), chain_spec.genesis_hash())?;
        let store = self.connect_store()?;
        Ok(Some(Box::new(ExowareExporter {
            store,
            verifier: BlockVerifier::new(chain_spec),
            config,
            options: self.publisher_options(),
            provision: self.archive_exoware_provision,
        })))
    }
}

#[cfg(test)]
mod tests {
    use clap::{
        Parser,
        error::ErrorKind::{MissingRequiredArgument, UnknownArgument, ValueValidation},
    };

    use super::*;

    #[derive(Debug, Parser)]
    struct CommandParser {
        #[command(flatten)]
        args: ExowareArchiveArgs,
    }

    fn parse(flags: &[&str]) -> Result<ExowareArchiveArgs, clap::Error> {
        CommandParser::try_parse_from(["reth"].iter().chain(flags).copied()).map(|c| c.args)
    }

    #[test]
    fn flags_parse_and_invalid_values_refused() {
        let off = parse(&[]).expect("no flags parse");
        assert_eq!(off, ExowareArchiveArgs::default());
        assert!(!off.enabled());
        assert_eq!(off.archive_exoware_connections, DEFAULT_STORE_CONNECTIONS);

        let args = parse(&[
            "--archive.exoware.url",
            "http://127.0.0.1:9000",
            "--archive.exoware.namespace",
            "mainnet-archive/",
            "--archive.exoware.export",
            "--archive.exoware.provision",
            "--archive.exoware.segment-blocks",
            "64",
            "--archive.exoware.start-block",
            "128",
            "--archive.exoware.retain-segments",
            "10",
            "--archive.exoware.timeout",
            "750ms",
            "--archive.exoware.prune-grace-segments",
            "3",
            "--archive.exoware.export-batch-blocks",
            "32",
            "--archive.exoware.min-retention-margin",
            "40",
            "--archive.exoware.cache-bytes",
            "2048",
            "--archive.exoware.connections",
            "4",
            "--archive.exoware.call-budget",
            "3s",
            "--archive.exoware.trace-budget",
            "20s",
            "--archive.exoware.prefetch-bytes",
            "1024",
            "--archive.exoware.prefetch-blocks",
            "32",
            "--archive.exoware.speculative-passes",
            "2",
            "--archive.exoware.speculative-reads",
            "8",
        ])
        .expect("valid flags parse");
        assert_eq!(args.archive_exoware_connections, 4);
        assert_eq!(args.archive_exoware_call_budget, Duration::from_secs(3));
        assert_eq!(args.archive_exoware_trace_budget, Duration::from_secs(20));
        assert_eq!(args.archive_exoware_prefetch_bytes, 1024);
        assert_eq!(args.archive_exoware_prefetch_blocks, 32);
        assert_eq!(args.archive_exoware_speculative_passes, 2);
        assert_eq!(args.archive_exoware_speculative_reads, 8);
        assert_eq!(args.archive_config(8453, B256::ZERO).unwrap().start_segment, 2);

        let url = ["--archive.exoware.url", "http://x"];
        for (flags, kind) in [
            (vec!["--archive.exoware.export"], MissingRequiredArgument),
            (vec!["--archive.exoware.provision"], MissingRequiredArgument),
            (vec![url[0], url[1], "--archive.exoware.segment-blocks", "0"], ValueValidation),
            (vec![url[0], url[1], "--archive.exoware.segment-blocks", "65537"], ValueValidation),
            (vec![url[0], url[1], "--archive.exoware.retain-segments", "0"], ValueValidation),
            (vec![url[0], url[1], "--archive.exoware.namespace", "no-slash"], ValueValidation),
            (vec![url[0], url[1], "--archive.exoware.api-key", "secret"], UnknownArgument),
        ] {
            assert_eq!(parse(&flags).unwrap_err().kind(), kind, "flags={flags:?}");
        }

        let unaligned = parse(&[
            url[0],
            url[1],
            "--archive.exoware.segment-blocks",
            "64",
            "--archive.exoware.start-block",
            "100",
        ])
        .unwrap();
        assert!(matches!(
            unaligned.archive_config(1, B256::ZERO),
            Err(ArchiveError::InvalidConfig { .. })
        ));
    }
}
