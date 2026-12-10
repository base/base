//! Top-level command dispatch for the unified Base binary.

use std::net::SocketAddr;

#[cfg(feature = "batcher")]
use base_batcher_cli::BatcherArgs;
#[cfg(feature = "batcher")]
use base_cli_utils::RuntimeManager;
use base_execution_cli::{
    chainspec::BaseChainSpecParser,
    commands::{MaintenanceCommand, base_proofs},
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
    /// Run the integrated node in mempool mode, forwarding its transaction pool to builders.
    #[command(name = "mempool")]
    Mempool(Box<RpcCommand>),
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
    /// Update the base binary to the latest release.
    #[command(name = "update")]
    Update(Box<UpdateCommand>),
    #[cfg(feature = "reth-commands")]
    /// Execution-layer maintenance utilities.
    #[command(name = "reth")]
    Reth(Box<RethCommand>),
    /// Manage storage of historical proofs in the fault-proof window.
    #[command(name = "proofs")]
    Proofs(Box<base_proofs::Command<BaseChainSpecParser>>),
    /// Snapshot manifest generation and download utilities.
    #[command(name = "snapshot")]
    Snapshot(Box<SnapshotCommand>),
}

impl BaseCommand {
    /// Returns the execution node's Prometheus listen-address slot for commands that run an
    /// embedded execution node. Those commands serve both execution and consensus metrics through
    /// reth's Prometheus server instead of starting the standalone metrics endpoint in
    /// `BaseCli::run`.
    pub(crate) fn execution_metrics_prometheus_mut(&mut self) -> Option<&mut Option<SocketAddr>> {
        match self {
            Self::Rpc(rpc) | Self::Mempool(rpc) => Some(&mut rpc.execution.node.metrics.prometheus),
            Self::Follow(follow) => Some(&mut follow.execution.node.metrics.prometheus),
            Self::Sequencer(sequencer) => Some(&mut sequencer.execution.metrics.prometheus),
            Self::Execution(execution) => Some(&mut execution.execution.node.metrics.prometheus),
            Self::Dev(dev) => Some(&mut dev.execution.metrics.prometheus),
            #[cfg(feature = "batcher")]
            Self::Batcher(_) => None,
            #[cfg(feature = "reth-commands")]
            Self::Reth(_) => None,
            Self::Bootnode(_)
            | Self::Consensus(_)
            | Self::Update(_)
            | Self::Proofs(_)
            | Self::Snapshot(_) => None,
        }
    }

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
            Self::Mempool(mempool) => (*mempool).run(chain_resolver.resolve()?),
            Self::Follow(follow) => (*follow).run(chain_resolver.resolve()?),
            Self::Sequencer(sequencer) => (*sequencer).run(chain_resolver.resolve()?),
            Self::Dev(dev) => (*dev).run(chain_resolver.resolve()?),
            Self::Execution(execution) => (*execution).run(chain_resolver.resolve()?),
            Self::Consensus(consensus) => {
                (*consensus).run(chain_resolver.resolve()?, metrics_enabled)
            }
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
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, process::Command, thread, time::Duration};

    use crate::cli::BaseCli;
    #[cfg(feature = "reth-commands")]
    use crate::config::ChainResolver;

    #[test]
    fn rejects_legacy_node_rpc_path() {
        let err = BaseCli::try_parse_curated(["base", "node", "rpc"]).unwrap_err();

        let rendered = err.to_string();
        assert!(rendered.contains("node"));
    }

    #[test]
    fn rejects_legacy_flat_db_path() {
        let err = BaseCli::try_parse_curated(["base", "db", "--help"]).unwrap_err();

        let rendered = err.to_string();
        assert!(rendered.contains("db"));
    }

    #[test]
    fn rejects_legacy_flat_snapshot_manifest_path() {
        let err = BaseCli::try_parse_curated(["base", "snapshot-manifest", "--help"]).unwrap_err();

        let rendered = err.to_string();
        assert!(rendered.contains("snapshot-manifest"));
    }

    #[cfg(feature = "reth-commands")]
    #[test]
    fn accepts_reth_help() {
        let err = BaseCli::try_parse_curated(["base", "reth", "--help"]).unwrap_err();

        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn accepts_snapshot_help() {
        let err = BaseCli::try_parse_curated(["base", "snapshot", "--help"]).unwrap_err();

        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[cfg(not(feature = "reth-commands"))]
    #[test]
    fn omits_reth_when_feature_disabled() {
        assert!(BaseCli::try_parse_curated(["base", "reth", "--help"]).is_err());
    }

    #[cfg(not(feature = "batcher"))]
    #[test]
    fn omits_batcher_when_feature_disabled() {
        assert!(BaseCli::try_parse_curated(["base", "batcher", "--help"]).is_err());
    }

    #[cfg(feature = "reth-commands")]
    #[test]
    fn rejects_top_level_chain_for_reth_subcommands() {
        let cli = BaseCli::try_parse_curated(["base", "--chain", "sepolia", "reth", "db", "stats"])
            .unwrap();
        let err = cli.command.run(ChainResolver::new(cli.chain), false).unwrap_err();

        assert!(err.to_string().contains("base reth"));
        assert!(err.to_string().contains("base --chain"));
    }

    #[test]
    fn unified_upgrade_metrics_without_standalone_endpoint() {
        // Each launch needs its own process: reth owns global recorder/thread-pool state.
        // Keep temporary files alive until the child (including its node thread) has exited.
        for (flavor, mode) in
            [("rpc", "unified"), ("sequencer", "unified"), ("follow", "unified"), ("rpc", "legacy")]
        {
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
                .env("BASE_METRICS_TEST_MODE", mode)
                .env("BASE_METRICS_TEST_DIR", dir.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{flavor} ({mode}) metrics test failed\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
    }

    #[tokio::test]
    #[ignore = "spawned by unified_upgrade_metrics_without_standalone_endpoint"]
    async fn unified_upgrade_metrics_child() {
        let flavor = std::env::var("BASE_METRICS_TEST_FLAVOR").unwrap();
        let mode = std::env::var("BASE_METRICS_TEST_MODE").unwrap();
        let dir = std::env::var("BASE_METRICS_TEST_DIR").unwrap();
        let metrics_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let metrics_socket = metrics_listener.local_addr().unwrap();
        let metrics_addr = metrics_socket.to_string();
        let metrics_port = metrics_socket.port().to_string();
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
            "--port",
            "0",
            "--rpc.port",
            "0",
            "--disable-discovery",
            "--l1-eth-rpc",
            &upstream_url,
            "--l1-beacon",
            &upstream_url,
        ];
        if mode == "unified" {
            args.extend([
                "--metrics.enabled",
                "--metrics.addr",
                "127.0.0.1",
                "--metrics.port",
                &metrics_port,
            ]);
        } else {
            args.extend(["--metrics", &metrics_addr]);
        }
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
        let cli = BaseCli::parse_curated(args);
        assert_eq!(cli.metrics.enabled, mode == "unified");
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
