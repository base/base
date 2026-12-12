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
    /// read-only paths from the datadir: the defaults under it, and explicit static-file and
    /// `RocksDB` paths when given. A missing store url is refused naming the flag.
    #[test]
    fn parses_and_resolves_datadir() {
        let parse = |extra: &[&str]| {
            ArchiveBackfillCommand::try_parse_from(
                [
                    "archive-backfill",
                    "--chain",
                    "base",
                    "--datadir",
                    "/data/base",
                    "--archive.exoware.url",
                    "http://store",
                    "--concurrency",
                    "2",
                ]
                .iter()
                .chain(extra),
            )
            .expect("parses")
        };
        let cmd = parse(&[]);
        assert_eq!(cmd.chain.as_ref(), &BaseChainSpec::mainnet(), "chain");
        assert_eq!(cmd.backfill.concurrency, 2, "concurrency");
        let config = cmd.read_only_config();
        assert_eq!(config.db_dir, PathBuf::from("/data/base/db"), "db dir");
        assert_eq!(
            config.static_files_dir,
            PathBuf::from("/data/base/static_files"),
            "default static-file dir"
        );
        assert_eq!(config.rocksdb_dir, PathBuf::from("/data/base/rocksdb"), "default rocksdb dir");
        let config = parse(&[
            "--datadir.static-files",
            "/fast/static_files",
            "--datadir.rocksdb",
            "/fast/rocksdb",
        ])
        .read_only_config();
        assert_eq!(config.db_dir, PathBuf::from("/data/base/db"), "db dir with overrides");
        assert_eq!(
            config.static_files_dir,
            PathBuf::from("/fast/static_files"),
            "explicit static-file dir"
        );
        assert_eq!(config.rocksdb_dir, PathBuf::from("/fast/rocksdb"), "explicit rocksdb dir");
        let err = ArchiveBackfillCommand::try_parse_from(["archive-backfill", "--chain", "base"])
            .expect_err("the store url is required");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "a missing url is a missing required argument"
        );
        assert!(
            err.to_string().contains("--archive.exoware.url <URL>"),
            "the error names the url flag: {err}"
        );
    }

    /// `archive-backfill` refuses a namespace the store would refuse at parse time, with the
    /// store's rule in the message.
    #[test]
    fn invalid_namespace_is_refused() {
        let err = ArchiveBackfillCommand::try_parse_from([
            "archive-backfill",
            "--chain",
            "base",
            "--archive.exoware.url",
            "http://store",
            "--archive.exoware.namespace",
            "pr6735-run2",
        ])
        .expect_err("a namespace without the trailing slash");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::ValueValidation,
            "refused as invalid: {err}"
        );
        assert!(
            err.to_string().contains("namespace \"pr6735-run2\" must match ^[a-z0-9-]+/$"),
            "the error states the rule: {err}"
        );
    }
}
