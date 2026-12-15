//! Top-level command dispatch for the unified Base binary.

#[cfg(feature = "batcher")]
use base_batcher_cli::BatcherArgs;
#[cfg(feature = "batcher")]
use base_cli_utils::RuntimeManager;
use base_docs::DocsCommand;
use base_execution_cli::{
    chainspec::BaseChainSpecParser,
    commands::{ArchiveBackfillCommand, MaintenanceCommand, base_proofs},
};
use clap::Subcommand;

#[cfg(feature = "reth-commands")]
use crate::commands::reth::RethCommand;
use crate::{
    commands::{
        bootnode::BootnodeCommand, consensus::ConsensusCommand, dev::DevCommand,
        execution::ExecutionCommand, follow::FollowCommand, rpc::RpcCommand,
        sequencer::SequencerCommand, snapshot::SnapshotCommand, update::UpdateCommand,
    },
    config::ChainResolver,
};

/// Top-level commands for `base`.
#[derive(Subcommand, Debug)]
#[non_exhaustive]
pub(crate) enum BaseCommand {
    #[cfg(feature = "batcher")]
    /// Submit L2 batch data to L1.
    #[command(name = "batcher", hide = true)]
    Batcher(Box<BatcherArgs>),
    /// Run consensus and execution discovery-only bootnodes.
    #[command(name = "bootnode")]
    Bootnode(Box<BootnodeCommand>),
    /// Run the integrated node in RPC mode.
    #[command(name = "rpc")]
    Rpc(Box<RpcCommand>),
    /// Run the integrated node in follow mode (execution + consensus follow node).
    #[command(name = "follow")]
    Follow(Box<FollowCommand>),
    /// Run integrated execution, builder, and consensus services in sequencer mode.
    #[command(name = "sequencer")]
    Sequencer(Box<SequencerCommand>),
    /// Run an L1-free development chain on an existing snapshot datadir.
    #[command(name = "dev")]
    Dev(Box<DevCommand>),
    /// Run only the execution layer.
    #[command(name = "execution")]
    Execution(Box<ExecutionCommand>),
    /// Run only the consensus layer.
    #[command(name = "consensus")]
    Consensus(Box<ConsensusCommand>),
    /// Search and read docs.base.org.
    #[command(name = "docs")]
    Docs(Box<DocsCommand>),
    /// Update the base binary to the latest release.
    #[command(name = "update")]
    Update(Box<UpdateCommand>),
    #[cfg(feature = "reth-commands")]
    /// Execution-layer maintenance utilities (use this group's own --chain flag).
    #[command(name = "reth")]
    Reth(Box<RethCommand>),
    /// Manage storage of historical proofs in the fault-proof window (uses its own --chain flag).
    #[command(name = "proofs")]
    Proofs(Box<base_proofs::Command<BaseChainSpecParser>>),
    /// Snapshot manifest generation and download utilities (uses its own --chain flag).
    #[command(name = "snapshot")]
    Snapshot(Box<SnapshotCommand>),
    /// Export finalized history from an archival datadir into the Exoware archive (uses its own
    /// --chain flag).
    #[command(name = "archive-backfill")]
    ArchiveBackfill(Box<ArchiveBackfillCommand>),
}

impl BaseCommand {
    pub(crate) fn run(
        self,
        chain_resolver: ChainResolver,
        metrics_enabled: bool,
    ) -> eyre::Result<()> {
        match self {
            #[cfg(feature = "batcher")]
            Self::Batcher(batcher) => {
                chain_resolver.reject_for_reth_command("base batcher")?;
                RuntimeManager::new()
                    .run_until_shutdown(|cancel| (*batcher).exec(metrics_enabled, cancel))
            }
            Self::Bootnode(bootnode) => (*bootnode).run(chain_resolver.resolve()?, metrics_enabled),
            Self::Rpc(rpc) => (*rpc).run(chain_resolver.resolve()?),
            Self::Follow(follow) => (*follow).run(chain_resolver.resolve()?),
            Self::Sequencer(sequencer) => (*sequencer).run(chain_resolver.resolve()?),
            Self::Dev(dev) => (*dev).run(chain_resolver.resolve()?),
            Self::Execution(execution) => (*execution).run(chain_resolver.resolve()?),
            Self::Consensus(consensus) => {
                (*consensus).run(chain_resolver.resolve()?, metrics_enabled)
            }
            Self::Docs(docs) => Ok((*docs).run()?),
            Self::Update(update) => (*update).run(),
            #[cfg(feature = "reth-commands")]
            Self::Reth(reth) => {
                chain_resolver.reject_for_reth_command("base reth")?;
                reth.command.run()
            }
            Self::Proofs(command) => {
                chain_resolver.reject_for_reth_command("base proofs")?;
                MaintenanceCommand::BaseProofs(*command).run_with_default_runner()
            }
            Self::Snapshot(snapshot) => {
                chain_resolver.reject_for_reth_command("base snapshot")?;
                snapshot.command.run()
            }
            Self::ArchiveBackfill(command) => {
                chain_resolver.reject_for_reth_command("base archive-backfill")?;
                MaintenanceCommand::ArchiveBackfill(command).run_with_default_runner()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, process::Command, thread, time::Duration};

    use clap::Parser;

    #[cfg(feature = "reth-commands")]
    use crate::config::ChainResolver;
    use crate::{cli::BaseCli, commands::BaseCommand};

    #[test]
    fn rejects_legacy_node_rpc_path() {
        let err = BaseCli::try_parse_from(["base", "node", "rpc"]).unwrap_err();

        let rendered = err.to_string();
        assert!(rendered.contains("node"));
    }

    #[test]
    fn rejects_legacy_flat_db_path() {
        let err = BaseCli::try_parse_from(["base", "db", "--help"]).unwrap_err();

        let rendered = err.to_string();
        assert!(rendered.contains("db"));
    }

    #[test]
    fn rejects_legacy_flat_snapshot_manifest_path() {
        let err = BaseCli::try_parse_from(["base", "snapshot-manifest", "--help"]).unwrap_err();

        let rendered = err.to_string();
        assert!(rendered.contains("snapshot-manifest"));
    }

    #[cfg(feature = "reth-commands")]
    #[test]
    fn accepts_reth_help() {
        let err = BaseCli::try_parse_from(["base", "reth", "--help"]).unwrap_err();

        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn accepts_snapshot_help() {
        let err = BaseCli::try_parse_from(["base", "snapshot", "--help"]).unwrap_err();

        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    /// `base archive-backfill` parses the datadir, its own chain and the archive flags.
    #[test]
    fn parses_archive_backfill() {
        let cli = BaseCli::try_parse_from([
            "base",
            "archive-backfill",
            "--chain",
            "dev",
            "--datadir",
            "/data",
            "--archive.exoware.url",
            "http://store:8080",
            "--archive.exoware.namespace",
            "backfill/",
        ])
        .unwrap();

        let BaseCommand::ArchiveBackfill(command) = cli.command else {
            panic!("expected archive-backfill command");
        };
        assert_eq!(
            command.backfill.archive.archive_exoware_url.as_deref(),
            Some("http://store:8080"),
            "the store url reaches the backfill args"
        );
        assert_eq!(
            command.backfill.archive.archive_exoware_namespace, "backfill/",
            "the namespace reaches the backfill args"
        );
        assert_eq!(
            command.read_only_config().db_dir,
            std::path::PathBuf::from("/data/db"),
            "the datadir resolves to its db dir"
        );
    }

    #[cfg(not(feature = "reth-commands"))]
    #[test]
    fn omits_reth_when_feature_disabled() {
        assert!(BaseCli::try_parse_from(["base", "reth", "--help"]).is_err());
    }

    #[cfg(not(feature = "batcher"))]
    #[test]
    fn omits_batcher_when_feature_disabled() {
        assert!(BaseCli::try_parse_from(["base", "batcher", "--help"]).is_err());
    }

    #[cfg(feature = "reth-commands")]
    #[test]
    fn rejects_top_level_chain_for_reth_subcommands() {
        let cli =
            BaseCli::try_parse_from(["base", "--chain", "sepolia", "reth", "db", "stats"]).unwrap();
        let err = cli.command.run(ChainResolver::new(cli.chain), false).unwrap_err();

        assert!(err.to_string().contains("base reth"));
        assert!(err.to_string().contains("base --chain"));
    }

    #[test]
    fn unified_upgrade_metrics_without_standalone_endpoint() {
        // Each launch needs its own process: reth owns global recorder/thread-pool state.
        // Keep temporary files alive until the child (including its node thread) has exited.
        for flavor in ["rpc", "sequencer", "follow"] {
            let dir = tempfile::tempdir().unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            for (key, _) in std::env::vars() {
                if key.starts_with("BASE_") || key.starts_with("OP_RETH_") {
                    command.env_remove(key);
                }
            }
            let output = command
                .current_dir(dir.path())
                .args([
                    "--exact",
                    "commands::command::tests::unified_upgrade_metrics_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("BASE_NODE_METRICS_ENABLED", "false")
                .env("BASE_METRICS_TEST_FLAVOR", flavor)
                .env("BASE_METRICS_TEST_DIR", dir.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{flavor} metrics test failed\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
    }

    #[tokio::test]
    #[ignore = "spawned by unified_upgrade_metrics_without_standalone_endpoint"]
    async fn unified_upgrade_metrics_child() {
        let flavor = std::env::var("BASE_METRICS_TEST_FLAVOR").unwrap();
        let dir = std::env::var("BASE_METRICS_TEST_DIR").unwrap();
        let metrics_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let metrics_addr = metrics_listener.local_addr().unwrap().to_string();
        // Leave upstream requests pending locally: this test needs execution startup and a
        // metrics scrape, not a live L1, beacon node, or follow source.
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
        let ipc = format!("{dir}/rpc.ipc");
        let mut args = vec![
            "base",
            "--chain",
            "dev",
            &flavor,
            "--datadir",
            &dir,
            "--ipcpath",
            &ipc,
            "--metrics",
            &metrics_addr,
            "--port",
            "0",
            "--authrpc.port",
            "0",
            "--rpc.port",
            "0",
            "--disable-discovery",
            "--l1-eth-rpc",
            &upstream_url,
            "--l1-beacon",
            &upstream_url,
        ];
        if flavor == "follow" {
            args.extend(["--source-l2-rpc", &upstream_url, "--l2-rpc-url", &upstream_url]);
        } else {
            args.extend(["--p2p.listen.tcp", "0", "--p2p.listen.udp", "0"]);
        }
        if flavor == "sequencer" {
            args.extend([
                "--p2p.sequencer.key",
                "bcc617ea05150ff60490d3c6058630ba94ae9f12a02a87efd291349ca0e54e0a",
            ]);
        }
        let cli = BaseCli::parse_from(args);
        assert!(!cli.metrics.enabled);
        drop(metrics_listener);
        // Debug builds of the unified launch future need more than the default worker stack.
        let node =
            thread::Builder::new().stack_size(32 * 1024 * 1024).spawn(move || cli.run()).unwrap();
        let client = reqwest::Client::builder().timeout(Duration::from_secs(1)).build().unwrap();
        let metrics_url = format!("http://{metrics_addr}/metrics");
        let scrape = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if node.is_finished() {
                    panic!(
                        "node exited before emitting upgrade metrics: {:?}",
                        node.join().unwrap()
                    );
                }
                if let Ok(response) = client.get(&metrics_url).send().await
                    && let Ok(body) = response.text().await
                    && [("Azul", 0), ("Beryl", -1), ("Cobalt", -1)].iter().all(|(upgrade, time)| {
                        body.lines().any(|line| {
                            line == format!(
                                "reth_base_node_upgrades{{upgrade=\"{upgrade}\"}} {time}"
                            )
                        })
                    }) && body.lines().any(|line| {
                    line == "reth_base_upgrade_signal_mode_info{layer=\"el\",mode=\"disabled\"} 1"
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(scrape.is_ok(), "missing startup upgrade gauges on the reth metrics endpoint");
    }
}
