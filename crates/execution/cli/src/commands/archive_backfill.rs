//! `archive-backfill`: exports finalized history from an archival datadir into the Exoware
//! archive, then exits.

use std::sync::Arc;

use base_execution_chainspec::BaseChainSpec;
use base_exoware_archive::BackfillOutcome;
use base_exoware_archive_rpc::{ArchiveBackfill, ArchiveBackfillArgs};
use clap::Parser;
use reth_chainspec::EthChainSpec;
use reth_cli::chainspec::ChainSpecParser;
use reth_node_core::args::DatadirArgs;
use reth_provider::providers::ReadOnlyConfig;

use crate::chainspec::BaseChainSpecParser;

/// Publishes the whole finalized segments of a reth datadir that the archive does not hold
/// yet, from the highest marker + 1, and exits. The datadir is opened read-only next to a
/// running node; run one publishing job per namespace at a time.
#[derive(Debug, Parser)]
pub struct ArchiveBackfillCommand {
    /// The chain of the datadir: a built-in chain or the path to a chain specification file.
    #[arg(
        long,
        value_name = "CHAIN_OR_PATH",
        long_help = BaseChainSpecParser::help_message(),
        default_value = BaseChainSpecParser::default_value(),
        value_parser = BaseChainSpecParser::parser()
    )]
    pub chain: Arc<BaseChainSpec>,

    /// The archival datadir to read.
    #[command(flatten)]
    pub datadir: DatadirArgs,

    /// Archive and job arguments.
    #[command(flatten)]
    pub backfill: ArchiveBackfillArgs,
}

impl ArchiveBackfillCommand {
    /// Returns the chain spec.
    pub const fn chain_spec(&self) -> Option<&Arc<BaseChainSpec>> {
        Some(&self.chain)
    }

    /// The read-only open config of the resolved datadir: `db/`, and the static-file and
    /// `RocksDB` directories, honoring `--datadir.static-files` and `--datadir.rocksdb`.
    pub fn read_only_config(&self) -> ReadOnlyConfig {
        let dirs = self.datadir.clone().resolve_datadir(self.chain.chain());
        ReadOnlyConfig::from_dirs(dirs.db(), dirs.static_files(), dirs.rocksdb())
    }

    /// Opens the datadir read-only and runs the job until it completes, fails or the process
    /// receives Ctrl-C. An interrupted run is an error; a rerun resumes from the highest
    /// marker + 1.
    pub async fn execute(self, runtime: reth_tasks::Runtime) -> eyre::Result<()> {
        self.backfill.validate()?;
        let (factory, provider) = ArchiveBackfill::open_source(
            Arc::clone(&self.chain),
            self.read_only_config(),
            runtime,
        )?;
        let job = ArchiveBackfill { args: self.backfill, chain_spec: self.chain };
        let shutdown = async {
            // A failed signal handler install means no Ctrl-C; the job then runs to its end.
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        match job.run(&factory, provider, shutdown).await? {
            BackfillOutcome::Interrupted { committed, .. } => Err(eyre::eyre!(
                "archive backfill interrupted after {committed} segments; rerun to resume"
            )),
            BackfillOutcome::NoWork { .. } | BackfillOutcome::Completed { .. } => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// The command takes the datadir and chain flags plus the backfill flags, and resolves the
    /// read-only paths from the datadir, honoring explicit static-file and `RocksDB` paths.
    #[test]
    fn parses_and_resolves_datadir() {
        let cmd = ArchiveBackfillCommand::try_parse_from([
            "archive-backfill",
            "--chain",
            "base",
            "--datadir",
            "/data/base",
            "--datadir.rocksdb",
            "/fast/rocksdb",
            "--archive.exoware.url",
            "http://store",
            "--concurrency",
            "2",
        ])
        .expect("parses");
        assert_eq!(cmd.chain.as_ref(), &BaseChainSpec::mainnet(), "chain");
        assert_eq!(cmd.backfill.concurrency, 2, "concurrency");
        let config = cmd.read_only_config();
        assert_eq!(config.db_dir, PathBuf::from("/data/base/db"), "db dir");
        assert_eq!(config.static_files_dir, PathBuf::from("/data/base/static_files"), "static");
        assert_eq!(config.rocksdb_dir, PathBuf::from("/fast/rocksdb"), "explicit rocksdb dir");
        assert!(
            ArchiveBackfillCommand::try_parse_from(["archive-backfill", "--chain", "base"])
                .is_err(),
            "the store url is required"
        );
    }
}
