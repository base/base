//! CLI arguments and subcommands for basectl.

use anyhow::{Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use url::Url;

use super::{
    BatcherCommand, BlockCommand, CommandOutcome, ConductorCommand, DoctorCommand, P2pCommand,
    ProofsCommand, SequencerCommand, SyncStatusCommand, TxpoolCommand, UpgradeReadinessCommand,
};
use crate::{MonitoringConfig, ViewId, run_app};

/// Base infrastructure control CLI.
#[derive(Debug, Parser)]
#[command(name = "basectl")]
#[command(about = "Base infrastructure control CLI")]
pub struct Cli {
    /// Chain configuration (mainnet, sepolia, devnet, or path to config file)
    #[arg(
        short = 'c',
        long = "config",
        env = "BASECTL_CONFIG",
        default_value = "mainnet",
        global = true
    )]
    pub config: String,
    /// Bootstrap conductor JSON-RPC URL for runtime cluster discovery.
    ///
    /// When no hardcoded conductor list exists in the chain config, basectl
    /// asks this URL for the live raft membership. If omitted, basectl uses
    /// `discovery.bootstrap_rpc` from config.
    ///
    /// Applies to the conductor view, views that embed it, and non-TUI
    /// `basectl conductor` / `basectl sequencer` commands. Ignored by
    /// unrelated non-TUI subcommands.
    #[arg(long = "conductor-rpc", env = "BASECTL_CONDUCTOR_RPC", global = true)]
    pub conductor_rpc: Option<Url>,
    /// Command to run.
    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// Subcommands for the basectl CLI.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Open the interactive TUI monitor.
    Monitor {
        /// Monitor view to open.
        #[command(subcommand)]
        command: Option<MonitorCommands>,
    },
    /// Inspect a single L2 block.
    #[command(visible_alias = "b")]
    Block(BlockCommand),
    /// Report combined CL `optimism_syncStatus` + EL `eth_syncing`.
    SyncStatus(SyncStatusCommand),
    /// Check whether this node is ready for the scheduled (or an announced) L1 upgrade.
    UpgradeReadiness(UpgradeReadinessCommand),
    /// Inspect p2p peers and advertised endpoints.
    P2p(P2pCommand),
    /// Inspect and clear execution-layer txpool contents.
    Txpool(TxpoolCommand),
    /// Inspect and control an HA conductor cluster.
    Conductor(ConductorCommand),
    /// Inspect and control sequencer activity on HA conductor nodes.
    Sequencer(SequencerCommand),
    /// Inspect and control the batcher through its admin RPC.
    Batcher(BatcherCommand),
    /// Run read-only diagnostics for a single node.
    Doctor(DoctorCommand),
    /// Request and inspect ZK proofs on the internal prover service.
    Proofs(ProofsCommand),
}

/// TUI monitor views.
#[derive(Debug, Subcommand)]
pub enum MonitorCommands {
    /// Chain configuration operations
    #[command(visible_alias = "c")]
    Config,
    /// DA (Data Availability) backlog monitor
    #[command(visible_alias = "d")]
    Da,
    /// Command center (combined view)
    #[command(visible_alias = "cc")]
    CommandCenter,
    /// HA conductor cluster monitor
    #[command(visible_alias = "co")]
    Conductor,
    /// Kubernetes pod monitor
    #[command(visible_alias = "po")]
    Pods,
    /// Network upgrade activation countdown and history
    #[command(visible_alias = "u")]
    Upgrades,
}

impl Cli {
    /// Returns whether this invocation renders to the terminal directly (the
    /// TUI monitor, or bare `basectl` help), where a stderr tracing
    /// subscriber would corrupt or pollute the display.
    pub const fn is_tui(&self) -> bool {
        matches!(self.command, Some(Commands::Monitor { .. }) | None)
    }

    /// Runs the parsed command and returns its process outcome.
    pub async fn run(self) -> Result<CommandOutcome> {
        let conductor_rpc = self.conductor_rpc;
        let command = match self.command {
            Some(Commands::Monitor { command }) => {
                let view = command.map(|command| command.view_id()).unwrap_or(ViewId::Home);
                run_app(view, &self.config, conductor_rpc).await?;
                return Ok(CommandOutcome::Success);
            }
            None => {
                Self::command().print_help()?;
                return Ok(CommandOutcome::Success);
            }
            Some(command) => command,
        };
        let config = MonitoringConfig::load(&self.config).await?;
        match command {
            Commands::Block(command) => command.run(config).await.map(|()| CommandOutcome::Success),
            Commands::SyncStatus(command) => {
                command.run(config).await.map(|()| CommandOutcome::Success)
            }
            Commands::UpgradeReadiness(command) => command.run(config).await,
            Commands::P2p(command) => command.run(config).await,
            Commands::Txpool(command) => {
                command.run(config).await.map(|()| CommandOutcome::Success)
            }
            Commands::Conductor(command) => command.run(config, conductor_rpc).await,
            Commands::Sequencer(command) => {
                command.run(config, conductor_rpc).await.map(|()| CommandOutcome::Success)
            }
            Commands::Batcher(command) => {
                command.run(config).await.map(|()| CommandOutcome::Success)
            }
            Commands::Proofs(command) => command.run(config).await,
            Commands::Doctor(command) => command.run(config).await,
            // Handled by the pre-load match above; the compiler cannot narrow the type.
            Commands::Monitor { .. } => bail!("monitor reached post-load dispatch"),
        }
    }
}

impl MonitorCommands {
    /// Returns the TUI view selected by this command.
    pub const fn view_id(&self) -> ViewId {
        match self {
            Self::Config => ViewId::Config,
            Self::Da => ViewId::DaMonitor,
            Self::CommandCenter => ViewId::CommandCenter,
            Self::Conductor => ViewId::Conductor,
            Self::Pods => ViewId::Pods,
            Self::Upgrades => ViewId::Upgrades,
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use rstest::rstest;

    use super::Cli;
    use crate::{Commands, ProofsCommands, ZkBackendOption};

    /// Parses `args` after `basectl`, expanding the `$NAME` value placeholders.
    fn try_parse(args: &str) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("basectl").chain(args.split_whitespace().map(|arg| {
            match arg {
                "$ADDR" => "0x1111111111111111111111111111111111111111",
                "$GAME" => "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "$PROVER" => "0xdddddddddddddddddddddddddddddddddddddddd",
                "$FACTORY" => "0xffffffffffffffffffffffffffffffffffffffff",
                "$HEAD" => "0x1111111111111111111111111111111111111111111111111111111111111111",
                "$TX" => "0x9999999999999999999999999999999999999999999999999999999999999999",
                other => other,
            }
        })))
    }

    #[rstest]
    #[case::block_alias("b latest")]
    #[case::monitor_config_alias("monitor c")]
    #[case::monitor_da_alias("monitor d")]
    #[case::monitor_command_center_alias("monitor cc")]
    #[case::monitor_conductor_alias("monitor co")]
    #[case::monitor_pods_alias("monitor po")]
    #[case::monitor_upgrades_alias("monitor u")]
    #[case::p2p_remove_peer_json_yes("p2p remove-peer 16Uiu2HAmExamplePeerId --json --yes")]
    #[case::p2p_ban_json_yes(
        "p2p ban 16Uiu2HAmExamplePeerId --cl-rpc http://127.0.0.1:9545 --json --yes"
    )]
    #[case::p2p_unban_json_yes(
        "p2p unban enode://example@127.0.0.1:30303 --el-rpc http://127.0.0.1:8545 --json --yes"
    )]
    #[case::p2p_unban_all_json_yes("p2p unban-all --cl-rpc http://127.0.0.1:9545 --json --yes")]
    #[case::p2p_reachability("p2p reachability enode://example --json")]
    #[case::txpool_pending("txpool pending")]
    #[case::txpool_pending_sender("txpool pending $ADDR")]
    #[case::txpool_queued_json("txpool queued --el-rpc http://127.0.0.1:8545 --json")]
    #[case::txpool_all_sender_raw("txpool all $ADDR --json --raw")]
    #[case::txpool_all_raw("txpool all --json --raw")]
    #[case::txpool_clear_yes("txpool clear --yes")]
    #[case::txpool_clear_yes_json("txpool clear --yes --json")]
    #[case::txpool_clear_sender_yes_json("txpool clear --sender $ADDR --yes --json")]
    #[case::batcher_status("batcher status")]
    #[case::batcher_stop("batcher stop")]
    #[case::batcher_start("batcher start")]
    #[case::batcher_flush("batcher flush")]
    #[case::batcher_status_json("batcher status --batcher-rpc http://127.0.0.1:6545 --json")]
    #[case::batcher_stop_yes_json("batcher stop --yes --json")]
    #[case::batcher_start_yes_json("batcher start --yes --json")]
    #[case::batcher_flush_yes_json("batcher flush --yes --json")]
    #[case::conductor_status_json("conductor status --json")]
    #[case::conductor_transfer_leader_yes_json(
        "conductor transfer-leader op-conductor-1 --yes --json"
    )]
    #[case::conductor_pause_yes("conductor pause op-conductor-0 --yes")]
    #[case::conductor_unpause_yes("conductor unpause op-conductor-0 --yes")]
    #[case::conductor_pause_all_yes_json("conductor pause-all --yes --json")]
    #[case::conductor_unpause_all("conductor unpause-all")]
    #[case::conductor_unpause_all_yes_json("conductor unpause-all --yes --json")]
    #[case::sequencer_status_json("sequencer status --json")]
    #[case::sequencer_status_node("sequencer status op-conductor-0")]
    #[case::sequencer_start_head_yes_json("sequencer start op-conductor-0 $HEAD --yes --json")]
    #[case::sequencer_start_yes_json("sequencer start op-conductor-0 --yes --json")]
    #[case::sequencer_stop_yes("sequencer stop op-conductor-0 --yes")]
    #[case::sequencer_stop_yes_json("sequencer stop op-conductor-0 --yes --json")]
    #[case::proofs_status("proofs status session-1")]
    #[case::proofs_status_json_raw("proofs status session-1 --json --raw")]
    #[case::proofs_status_all_flags(
        "proofs status session-1 --prover-rpc http://127.0.0.1:9000 --json --raw"
    )]
    #[case::proofs_list("proofs list")]
    #[case::proofs_list_all_flags("proofs list --status succeeded --offset 10 --limit 5 --json")]
    #[case::proofs_games("proofs games")]
    #[case::proofs_games_inspect(
        "proofs games $GAME --factory $FACTORY --l1-rpc http://127.0.0.1:8545 --json"
    )]
    #[case::proofs_games_filters("proofs games --limit 5 --game-type 3 --missing-zk")]
    #[case::proofs_propose("proofs propose $GAME --prover-address $PROVER")]
    #[case::proofs_propose_all_flags(
        "proofs propose $GAME --prover-address $PROVER --zk-backend cluster \
         --session-id custom-session --intermediate-root-interval 100 --wait \
         --prover-rpc http://127.0.0.1:9000 --factory $FACTORY --l1-rpc http://127.0.0.1:8545 \
         --yes --json"
    )]
    // The submitter key comes from a key file or the environment at runtime,
    // never from a command-line value.
    #[case::proofs_submit("proofs submit $GAME")]
    #[case::proofs_submit_all_flags(
        "proofs submit $GAME --private-key-file /tmp/submitter.key --session-id custom-session \
         --zk-backend cluster --wait --prover-rpc http://127.0.0.1:9000 --factory $FACTORY \
         --l1-rpc http://127.0.0.1:8545 --yes --json"
    )]
    #[case::proofs_finalize_game("proofs finalize $GAME")]
    #[case::proofs_finalize_tx("proofs finalize $TX")]
    #[case::proofs_finalize_all_flags(
        "proofs finalize $TX --private-key-file /tmp/submitter.key --zk-backend cluster \
         --session-id custom-session --intermediate-root-interval 100 \
         --prover-rpc http://127.0.0.1:9000 --factory $FACTORY --l1-rpc http://127.0.0.1:8545 \
         --yes --json"
    )]
    fn parses(#[case] args: &str) {
        if let Err(error) = try_parse(args) {
            panic!("`basectl {args}` should parse: {error}");
        }
    }

    #[rstest]
    // Destructive commands require `--yes` with `--json` so scripts do not
    // hang on the confirmation prompt.
    #[case::p2p_add_peer_json("p2p add-peer enr:example --json")]
    #[case::p2p_ban_json("p2p ban 16Uiu2HAmExamplePeerId --json")]
    #[case::p2p_unban_json("p2p unban 16Uiu2HAmExamplePeerId --json")]
    #[case::p2p_unban_all_json("p2p unban-all --json")]
    #[case::txpool_clear_json("txpool clear --json")]
    #[case::txpool_clear_sender_json("txpool clear --sender $ADDR --json")]
    #[case::batcher_stop_json("batcher stop --json")]
    #[case::batcher_start_json("batcher start --json")]
    #[case::batcher_flush_json("batcher flush --json")]
    #[case::conductor_pause_json("conductor pause op-conductor-0 --json")]
    #[case::conductor_transfer_leader_json("conductor transfer-leader --json")]
    #[case::conductor_pause_all_json("conductor pause-all --json")]
    #[case::conductor_unpause_all_json("conductor unpause-all --json")]
    #[case::sequencer_start_json("sequencer start op-conductor-0 --json")]
    #[case::sequencer_stop_json("sequencer stop op-conductor-0 --json")]
    #[case::proofs_propose_json("proofs propose $GAME --prover-address $PROVER --json")]
    #[case::proofs_submit_json("proofs submit $GAME --json")]
    #[case::proofs_finalize_json("proofs finalize $TX --json")]
    // `--raw` requires `--json`.
    #[case::txpool_pending_raw("txpool pending --raw")]
    #[case::txpool_queued_sender_raw("txpool queued $ADDR --raw")]
    #[case::proofs_status_raw("proofs status session-1 --raw")]
    #[case::p2p_unban_all_el_rpc("p2p unban-all --el-rpc http://127.0.0.1:8545")]
    // Game address and prover address are both required.
    #[case::proofs_propose_missing_game("proofs propose")]
    #[case::proofs_propose_missing_prover("proofs propose $GAME")]
    #[case::proofs_submit_missing_game("proofs submit")]
    #[case::proofs_finalize_missing_target("proofs finalize")]
    // Target must be a 20-byte game address or 32-byte transaction hash.
    #[case::proofs_finalize_bad_target("proofs finalize not-a-hash")]
    // Limit must be within 1..=100.
    #[case::proofs_games_limit_zero("proofs games --limit 0")]
    #[case::proofs_games_limit_too_high("proofs games --limit 101")]
    #[case::proofs_games_bad_address("proofs games not-an-address")]
    // List-only filters conflict with inspecting a single game.
    #[case::proofs_games_inspect_limit("proofs games $ADDR --limit 5")]
    #[case::proofs_games_inspect_game_type("proofs games $ADDR --game-type 3")]
    #[case::proofs_games_inspect_missing_zk("proofs games $ADDR --missing-zk")]
    #[case::proofs_list_unknown_status("proofs list --status unknown")]
    fn rejects(#[case] args: &str) {
        assert!(try_parse(args).is_err(), "`basectl {args}` should be rejected");
    }

    #[test]
    fn proofs_finalize_defaults_to_network_backend() {
        let cli = try_parse("proofs finalize $TX").expect("finalize should parse");
        match cli.command {
            Some(Commands::Proofs(crate::ProofsCommand {
                command: ProofsCommands::Finalize(args),
            })) => {
                assert_eq!(args.zk_backend, ZkBackendOption::Network);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
