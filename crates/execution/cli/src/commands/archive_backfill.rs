//! `archive-backfill`: exports finalized history from an archival datadir into the configured
//! external archive backend, then exits.

use std::sync::Arc;

use base_archive_rpc::{ArchiveBackfill, ArchiveBackfillArgs};
use base_execution_chainspec::BaseChainSpec;
use clap::Parser;
use reth_chainspec::EthChainSpec;
use reth_cli::chainspec::ChainSpecParser;
use reth_node_core::args::DatadirArgs;
use reth_provider::providers::ReadOnlyConfig;

use crate::chainspec::BaseChainSpecParser;

/// Publishes whole finalized units/segments from a read-only archival reth datadir into the
/// configured external archive starting from the backend's next unit, then exits.
#[derive(Debug, Parser)]
pub struct ArchiveBackfillCommand {
    /// Chain of the datadir (built-in name or path to chain spec).
    #[arg(
        long,
        value_name = "CHAIN_OR_PATH",
        long_help = BaseChainSpecParser::help_message(),
        default_value = BaseChainSpecParser::default_value(),
        value_parser = BaseChainSpecParser::parser()
    )]
    pub chain: Arc<BaseChainSpec>,

    /// Archival datadir to open read-only.
    #[command(flatten)]
    pub datadir: DatadirArgs,

    /// Archive and backfill arguments.
    #[command(flatten)]
    pub backfill: ArchiveBackfillArgs,
}

impl ArchiveBackfillCommand {
    /// Returns the chain spec.
    pub const fn chain_spec(&self) -> Option<&Arc<BaseChainSpec>> {
        Some(&self.chain)
    }

    /// Resolves read-only datadir paths (`db/`, `static_files/`, `rocksdb/`).
    pub fn read_only_config(&self) -> ReadOnlyConfig {
        let dirs = self.datadir.clone().resolve_datadir(self.chain.chain());
        ReadOnlyConfig::from_dirs(dirs.db(), dirs.static_files(), dirs.rocksdb())
    }

    /// Opens the datadir read-only and executes the backfill until completion, error, or Ctrl-C.
    pub async fn execute(self, runtime: reth_tasks::Runtime) -> eyre::Result<()> {
        let config = self.read_only_config();
        let job = ArchiveBackfill { args: self.backfill, chain_spec: self.chain };
        job.execute_read_only(config, runtime).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn parses_and_resolves_datadir() {
        let cmd = ArchiveBackfillCommand::try_parse_from([
            "archive-backfill",
            "--chain",
            "base",
            "--datadir",
            "/data/base",
            "--concurrency",
            "2",
        ])
        .expect("parses");
        assert_eq!(cmd.chain.as_ref(), &BaseChainSpec::mainnet());
        assert_eq!(cmd.backfill.concurrency, 2);
        let config = cmd.read_only_config();
        assert_eq!(config.db_dir, PathBuf::from("/data/base/db"));
        assert_eq!(config.static_files_dir, PathBuf::from("/data/base/static_files"));
        assert_eq!(config.rocksdb_dir, PathBuf::from("/data/base/rocksdb"));
    }

    #[cfg(feature = "exoware-archive")]
    #[test]
    fn validates_exoware_namespace_flag() {
        let err = ArchiveBackfillCommand::try_parse_from([
            "archive-backfill",
            "--chain",
            "base",
            "--archive.exoware.url",
            "http://store",
            "--archive.exoware.namespace",
            "no-slash",
        ])
        .expect_err("invalid namespace rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }
}
