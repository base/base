//! Chainless execution-node arguments and launch helpers.

use std::{net::Ipv4Addr, path::PathBuf, sync::Arc};

use base_execution_chainspec::BaseChainSpec;
use base_node_runner::{BaseNodeBuilder, LaunchedBaseNode};
use base_upgrade_signal::UpgradeSignalStartupMode;
use clap::{Args, value_parser};
use reth_cli_runner::{CliContext, CliRunner};
use reth_node_builder::NodeBuilder;
use reth_node_core::{
    args::{
        DatabaseArgs, DatadirArgs, DebugArgs, DevArgs, EngineArgs, EraArgs, MetricArgs,
        NetworkArgs, PruningArgs, RpcServerArgs, StaticFilesArgs, StorageArgs, TxPoolArgs,
    },
    node_config::NodeConfig,
    version,
};
use reth_rpc_server_types::{LenientRpcModuleValidator, RpcModuleValidator};
use reth_tasks::{RayonConfig, RuntimeBuildError, RuntimeConfig};
use tracing::info;

use crate::{MeteringArgs, RpcStandardNodeArgs, ShadowIndexerArgs, StandardNodeArgs};

const DEFAULT_BASE_MAX_INBOUND_EL_PEERS: usize = 80;
const DEFAULT_BASE_MAX_OUTBOUND_EL_PEERS: usize = 80;

/// Helpers for building a Reth [`RuntimeConfig`] and [`CliRunner`] from parsed [`EngineArgs`].
#[derive(Debug, Clone, Copy)]
pub struct EngineRuntime;

impl EngineRuntime {
    /// Builds a Reth [`RuntimeConfig`] from parsed [`EngineArgs`].
    ///
    /// Mirrors upstream Reth CLI runtime wiring so thread-pool flags
    /// (`--engine.reserved-cpu-cores`, `--engine.storage-worker-count`,
    /// `--engine.account-worker-count`, `--engine.prewarming-threads`, and
    /// `--cpu-cores`) configure the underlying runtime pools.
    pub fn config(engine: &EngineArgs) -> RuntimeConfig {
        let config = RuntimeConfig::default().with_rayon(RayonConfig {
            reserved_cpu_cores: engine.reserved_cpu_cores,
            proof_storage_worker_threads: engine.storage_worker_count,
            proof_account_worker_threads: engine.account_worker_count,
            prewarming_threads: engine.prewarming_threads,
            ..Default::default()
        });
        if let Some(cpu_cores) = engine.cpu_cores {
            config.with_cpu_cores(cpu_cores)
        } else {
            config
        }
    }

    /// Builds a [`CliRunner`] whose runtime pools are sized from parsed [`EngineArgs`].
    pub fn try_cli_runner(engine: &EngineArgs) -> Result<CliRunner, RuntimeBuildError> {
        CliRunner::try_with_runtime_config(Self::config(engine))
    }
}

/// Chainless execution-node arguments shared by embedded Base commands.
#[derive(Debug, Clone, Args)]
pub struct ExecutionNodeConfigArgs {
    /// The path to the configuration file to use.
    #[arg(long, value_name = "FILE", verbatim_doc_comment)]
    pub config: Option<PathBuf>,

    /// Prometheus metrics configuration.
    #[command(flatten)]
    pub metrics: MetricArgs,

    /// Add a new instance of a node.
    ///
    /// Configures the ports of the node to avoid conflicts with the defaults.
    ///
    /// Max number of instances is 200.
    #[arg(long, value_name = "INSTANCE", global = true, value_parser = value_parser!(u16).range(1..=200))]
    pub instance: Option<u16>,

    /// Sets all ports to unused, allowing the OS to choose random unused ports when sockets are
    /// bound.
    #[arg(long, conflicts_with = "instance", global = true)]
    pub with_unused_ports: bool,

    /// All datadir related arguments.
    #[command(flatten)]
    pub datadir: DatadirArgs,

    /// All networking related arguments.
    #[command(flatten)]
    pub network: NetworkArgs,

    /// All rpc related arguments.
    #[command(flatten)]
    pub rpc: RpcServerArgs,

    /// All txpool related arguments with --txpool prefix.
    #[command(flatten)]
    pub txpool: TxPoolArgs,

    /// All debug related arguments with --debug prefix.
    #[command(flatten)]
    pub debug: DebugArgs,

    /// All database related arguments.
    #[command(flatten)]
    pub db: DatabaseArgs,

    /// All dev related arguments with --dev prefix.
    #[command(flatten)]
    pub dev: DevArgs,

    /// All pruning related arguments.
    #[command(flatten)]
    pub pruning: PruningArgs,

    /// Engine cli arguments.
    #[command(flatten, next_help_heading = "Engine")]
    pub engine: EngineArgs,

    /// All ERA related arguments with --era prefix.
    #[command(flatten, next_help_heading = "ERA")]
    pub era: EraArgs,

    /// All static files related arguments with --static-files prefix.
    #[command(flatten, next_help_heading = "Static Files")]
    pub static_files: StaticFilesArgs,

    /// All storage related arguments with --storage prefix.
    #[command(flatten, next_help_heading = "Storage")]
    pub storage: StorageArgs,
}

impl ExecutionNodeConfigArgs {
    /// Converts parsed args into a chain-injected execution runtime config.
    pub fn into_runtime_config(self, chain: Arc<BaseChainSpec>) -> ExecutionNodeRuntimeConfig {
        let Self {
            config,
            metrics,
            instance,
            with_unused_ports,
            datadir,
            network,
            rpc,
            txpool,
            debug,
            db,
            dev,
            pruning,
            engine,
            era,
            static_files,
            storage,
        } = self;

        let mut node_config = NodeConfig {
            datadir,
            config,
            chain,
            metrics,
            instance,
            network,
            rpc,
            txpool,
            builder: Default::default(),
            debug,
            db,
            dev,
            pruning,
            engine,
            era,
            static_files,
            storage,
            jit: Default::default(),
        };

        node_config.network.max_inbound_peers.get_or_insert(DEFAULT_BASE_MAX_INBOUND_EL_PEERS);
        node_config.network.max_outbound_peers.get_or_insert(DEFAULT_BASE_MAX_OUTBOUND_EL_PEERS);

        ExecutionNodeRuntimeConfig {
            node_config,
            with_unused_ports,
            upgrade_signal_startup: UpgradeSignalStartupMode::ReadAndApply,
        }
    }
}

/// Execution node arguments shared by RPC-style binaries that provide chain selection themselves.
#[derive(Debug, Clone, Args)]
pub struct ExecutionNodeArgs {
    /// Shared execution node arguments.
    #[command(flatten)]
    pub node: ExecutionNodeConfigArgs,

    /// Standard Base execution-node extension arguments.
    #[command(flatten)]
    pub standard: RpcStandardNodeArgs,

    /// Metering RPC and priority-fee resource budget arguments.
    #[command(flatten)]
    pub metering: MeteringArgs,

    /// Shadow indexer `ExEx` arguments.
    #[command(flatten)]
    pub shadow_indexer: ShadowIndexerArgs,
}

impl ExecutionNodeArgs {
    /// Converts parsed args into a launchable standard execution node configuration.
    pub fn into_launch_config(self, chain: Arc<BaseChainSpec>) -> ExecutionNodeLaunchConfig {
        let runtime = self.node.into_runtime_config(chain);
        ExecutionNodeLaunchConfig {
            node_config: runtime.node_config,
            standard: StandardNodeArgs::from(self.standard)
                .with_metering(self.metering)
                .with_shadow_indexer(self.shadow_indexer),
            with_unused_ports: runtime.with_unused_ports,
            upgrade_signal_startup: runtime.upgrade_signal_startup,
        }
    }
}

/// A chain-injected execution-node runtime configuration.
#[derive(Debug, Clone)]
pub struct ExecutionNodeRuntimeConfig {
    /// Reth node configuration.
    pub node_config: NodeConfig<BaseChainSpec>,
    /// Whether all ports should be assigned by the OS.
    pub with_unused_ports: bool,
    /// Whether this launch should perform its own upgrade-signal startup read.
    pub upgrade_signal_startup: UpgradeSignalStartupMode,
}

impl ExecutionNodeRuntimeConfig {
    /// Enables authenticated Engine API over IPC on the supplied node config.
    pub const fn enable_auth_ipc(node_config: &mut NodeConfig<BaseChainSpec>) {
        node_config.rpc.auth_ipc = true;
    }

    /// Configures the embedded execution node auth endpoint used by unified Base binaries.
    ///
    /// Embedded consensus talks to the auth module in memory, so the auth server is only bound to
    /// an OS-assigned loopback port and auth IPC is left to the `--auth-ipc` flag.
    pub fn configure_unified_auth_endpoint(node_config: &mut NodeConfig<BaseChainSpec>) {
        node_config.rpc.auth_port = 0;
        node_config.rpc.auth_addr = Ipv4Addr::LOCALHOST.into();
    }

    /// Enables authenticated Engine API over IPC.
    pub const fn with_auth_ipc(mut self) -> Self {
        Self::enable_auth_ipc(&mut self.node_config);
        self
    }

    /// Marks the upgrade-signal startup schedule as already applied by the caller.
    pub const fn with_upgrade_signal_startup_already_applied(mut self) -> Self {
        self.upgrade_signal_startup = UpgradeSignalStartupMode::AlreadyApplied;
        self
    }

    /// Configures authenticated Engine API access for unified Base binaries.
    pub fn with_unified_auth_endpoint(mut self) -> Self {
        Self::configure_unified_auth_endpoint(&mut self.node_config);
        self
    }

    /// Converts the runtime config into a reth node builder.
    pub fn into_node_builder<Rpc>(self, ctx: CliContext) -> eyre::Result<BaseNodeBuilder>
    where
        Rpc: RpcModuleValidator,
    {
        let (builder, prepared) = self
            .into_prepared_node_builder::<Rpc>(ctx, &base_node_core::args::RollupArgs::default())?;
        eyre::ensure!(prepared.is_none(), "root experiments require the admitted launch API");
        Ok(builder)
    }

    /// Admits immutable stores read-only before `init_db` and returns a sealed launch handoff.
    pub fn into_prepared_node_builder<Rpc>(
        mut self,
        ctx: CliContext,
        args: &base_node_core::args::RollupArgs,
    ) -> eyre::Result<(BaseNodeBuilder, Option<base_node_runner::DeferredStateRootPrepared>)>
    where
        Rpc: RpcModuleValidator,
    {
        if let Some(http_api) = &self.node_config.rpc.http_api {
            Rpc::validate_selection(http_api, "http.api").map_err(|e| eyre::eyre!("{e}"))?;
        }
        if let Some(ws_api) = &self.node_config.rpc.ws_api {
            Rpc::validate_selection(ws_api, "ws.api").map_err(|e| eyre::eyre!("{e}"))?;
        }

        info!(
            target: "reth::cli",
            version = ?version::version_metadata().short_version,
            client = %version::version_metadata().name_client,
            "Starting client"
        );

        if self.with_unused_ports {
            self.node_config = self.node_config.with_unused_ports();
        }

        let data_dir = self.node_config.datadir();
        let db_path = data_dir.db();
        info!(target: "reth::cli", path = ?db_path, "Opening database");
        let (database, prepared) = base_node_runner::DeferredStateRootPrepared::prepare_database(
            &self.node_config,
            args,
            ctx.task_executor.clone(),
        )?;
        let database = database.with_metrics();

        let builder = NodeBuilder::new(self.node_config)
            .with_database(database)
            .with_launch_context(ctx.task_executor);

        Ok((builder, prepared))
    }

    /// Converts the runtime config into a reth node builder with the default RPC validator.
    pub fn into_default_node_builder(self, ctx: CliContext) -> eyre::Result<BaseNodeBuilder> {
        self.into_node_builder::<LenientRpcModuleValidator>(ctx)
    }
}

/// A chain-injected standard execution node configuration ready to launch.
#[derive(Debug, Clone)]
pub struct ExecutionNodeLaunchConfig {
    /// Reth node configuration.
    pub node_config: NodeConfig<BaseChainSpec>,
    /// Standard Base execution-node extension arguments.
    pub standard: StandardNodeArgs,
    /// Whether all ports should be assigned by the OS.
    pub with_unused_ports: bool,
    /// Whether this launch should perform its own upgrade-signal startup read.
    pub upgrade_signal_startup: UpgradeSignalStartupMode,
}

impl ExecutionNodeLaunchConfig {
    /// Converts this standard launch config into the shared runtime config plus standard args.
    pub fn into_runtime_config(self) -> (ExecutionNodeRuntimeConfig, StandardNodeArgs) {
        let Self { node_config, standard, with_unused_ports, upgrade_signal_startup } = self;
        (
            ExecutionNodeRuntimeConfig { node_config, with_unused_ports, upgrade_signal_startup },
            standard,
        )
    }

    /// Enables authenticated Engine API over IPC.
    pub const fn with_auth_ipc(mut self) -> Self {
        ExecutionNodeRuntimeConfig::enable_auth_ipc(&mut self.node_config);
        self
    }

    /// Marks the upgrade-signal startup schedule as already applied by the caller.
    pub const fn with_upgrade_signal_startup_already_applied(mut self) -> Self {
        self.upgrade_signal_startup = UpgradeSignalStartupMode::AlreadyApplied;
        self
    }

    /// Configures authenticated Engine API access for unified Base binaries.
    pub fn with_unified_auth_endpoint(mut self) -> Self {
        ExecutionNodeRuntimeConfig::configure_unified_auth_endpoint(&mut self.node_config);
        self
    }

    /// Launches the execution node and returns its handle.
    pub async fn launch<Rpc>(self, ctx: CliContext) -> eyre::Result<LaunchedBaseNode>
    where
        Rpc: RpcModuleValidator,
    {
        let (execution, standard) = self.into_runtime_config();
        let upgrade_signal_startup = execution.upgrade_signal_startup;
        let (builder, prepared) =
            execution.into_prepared_node_builder::<Rpc>(ctx, &standard.rpc.rollup_args)?;
        let builder = crate::StandardBaseRethNode::apply_initial_upgrade_signal_from_rollup_args_with_startup_mode(builder, &standard.rpc.rollup_args, upgrade_signal_startup).await?;
        crate::StandardBaseRethNode::runner_with_version_metrics(standard)?
            .with_prepared_root_admission(prepared)
            .launch(builder)
            .await
    }

    /// Launches the execution node with the default RPC module validator.
    pub async fn launch_default(self, ctx: CliContext) -> eyre::Result<LaunchedBaseNode> {
        self.launch::<LenientRpcModuleValidator>(ctx).await
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Debug, Parser)]
    struct CommandParser<T: Args> {
        #[command(flatten)]
        args: T,
    }

    #[test]
    fn shared_execution_args_parse_without_standard_node_args() {
        let args = CommandParser::<ExecutionNodeConfigArgs>::parse_from([
            "reth",
            "--port",
            "30333",
            "--auth-ipc.path=/tmp/engine.ipc",
        ])
        .args;

        assert_eq!(args.network.port, 30333);

        let runtime = args.into_runtime_config(Arc::new(BaseChainSpec::devnet()));
        assert_eq!(runtime.node_config.rpc.auth_ipc_path(), "/tmp/engine.ipc");
        assert!(!runtime.node_config.rpc.auth_ipc);
    }

    #[test]
    fn standard_execution_args_keep_base_extension_args_separate() {
        let args = CommandParser::<ExecutionNodeArgs>::parse_from([
            "reth",
            "--port",
            "30333",
            "--rollup.sequencer",
            "http://localhost:8545",
        ])
        .args;

        assert_eq!(args.node.network.port, 30333);
        assert_eq!(args.standard.rollup_args.sequencer.as_deref(), Some("http://localhost:8545"));
        assert!(!args.metering.enable_metering);
    }

    #[test]
    fn standard_execution_args_parse_metering_separately() {
        let args = CommandParser::<ExecutionNodeArgs>::parse_from([
            "reth",
            "--enable-metering",
            "--metering.metered-opcodes",
            "SSTORE",
        ])
        .args;

        assert!(args.metering.enable_metering);
        assert_eq!(args.metering.metering_metered_opcodes, vec!["SSTORE".to_string()]);

        let launch_config = args.into_launch_config(Arc::new(BaseChainSpec::devnet()));
        assert!(launch_config.standard.metering.enable_metering);
        assert_eq!(
            launch_config.standard.metering.metering_metered_opcodes,
            vec!["SSTORE".to_string()]
        );
    }

    #[test]
    fn runtime_config_can_enable_auth_ipc_without_standard_node_args() {
        let args = CommandParser::<ExecutionNodeConfigArgs>::parse_from([
            "reth",
            "--auth-ipc.path=/tmp/engine.ipc",
        ])
        .args;

        let runtime = args.into_runtime_config(Arc::new(BaseChainSpec::devnet())).with_auth_ipc();

        assert!(runtime.node_config.rpc.auth_ipc);
        assert_eq!(runtime.node_config.rpc.auth_ipc_path(), "/tmp/engine.ipc");
    }

    #[test]
    fn unified_auth_endpoint_binds_loopback_without_enabling_ipc() {
        let args = CommandParser::<ExecutionNodeConfigArgs>::parse_from([
            "reth",
            "--authrpc.addr=0.0.0.0",
            "--authrpc.port=8551",
        ])
        .args;

        let runtime = args
            .into_runtime_config(Arc::new(BaseChainSpec::devnet()))
            .with_unified_auth_endpoint();

        assert!(!runtime.node_config.rpc.auth_ipc);
        assert_eq!(runtime.node_config.rpc.auth_port, 0);
        assert_eq!(runtime.node_config.rpc.auth_addr, Ipv4Addr::LOCALHOST);
    }

    #[test]
    fn runtime_config_sets_base_default_el_peer_limits() {
        let args = CommandParser::<ExecutionNodeConfigArgs>::parse_from(["reth"]).args;

        let runtime = args.into_runtime_config(Arc::new(BaseChainSpec::devnet()));

        assert_eq!(runtime.node_config.network.max_inbound_peers, Some(80));
        assert_eq!(runtime.node_config.network.max_outbound_peers, Some(80));
    }

    #[test]
    fn runtime_config_preserves_explicit_el_peer_limits() {
        let args = CommandParser::<ExecutionNodeConfigArgs>::parse_from([
            "reth",
            "--max-inbound-peers",
            "12",
            "--max-outbound-peers",
            "34",
        ])
        .args;

        let runtime = args.into_runtime_config(Arc::new(BaseChainSpec::devnet()));

        assert_eq!(runtime.node_config.network.max_inbound_peers, Some(12));
        assert_eq!(runtime.node_config.network.max_outbound_peers, Some(34));
    }

    #[test]
    fn launch_config_delegates_auth_ipc_to_runtime_config() {
        let args = CommandParser::<ExecutionNodeArgs>::parse_from([
            "reth",
            "--auth-ipc.path=/tmp/engine.ipc",
        ])
        .args;

        let launch = args.into_launch_config(Arc::new(BaseChainSpec::devnet())).with_auth_ipc();

        assert!(launch.node_config.rpc.auth_ipc);
        assert_eq!(launch.node_config.rpc.auth_ipc_path(), "/tmp/engine.ipc");

        let (runtime, _standard) = launch.into_runtime_config();
        assert!(runtime.node_config.rpc.auth_ipc);
        assert_eq!(runtime.node_config.rpc.auth_ipc_path(), "/tmp/engine.ipc");
    }

    #[test]
    fn runtime_config_wires_engine_thread_pool_args() {
        let args = CommandParser::<ExecutionNodeConfigArgs>::parse_from([
            "reth",
            "--engine.reserved-cpu-cores",
            "4",
            "--engine.storage-worker-count",
            "32",
            "--engine.account-worker-count",
            "24",
            "--engine.prewarming-threads",
            "16",
            "--cpu-cores",
            "8",
        ])
        .args;

        let config = EngineRuntime::config(&args.engine);
        assert_eq!(config.rayon.reserved_cpu_cores, 4);
        assert_eq!(config.rayon.proof_storage_worker_threads, Some(32));
        assert_eq!(config.rayon.proof_account_worker_threads, Some(24));
        assert_eq!(config.rayon.prewarming_threads, Some(16));
        assert_eq!(config.rayon.cpu_threads, Some(8));

        let runner = EngineRuntime::try_cli_runner(&args.engine).expect("build cli runner");
        let runtime = runner.runtime();
        assert_eq!(runtime.cpu_pool().current_num_threads(), 8);
        assert_eq!(runtime.proof_storage_worker_pool().num_threads(), 32);
        assert_eq!(runtime.proof_account_worker_pool().num_threads(), 24);
        assert_eq!(runtime.prewarming_pool().num_threads(), 16);
    }

    #[test]
    fn runtime_config_leaves_unset_engine_thread_pool_args_default() {
        let args = CommandParser::<ExecutionNodeConfigArgs>::parse_from(["reth"]).args;

        let config = EngineRuntime::config(&args.engine);
        assert_eq!(config.rayon.proof_storage_worker_threads, None);
        assert_eq!(config.rayon.proof_account_worker_threads, None);
        assert_eq!(config.rayon.prewarming_threads, None);
        assert_eq!(config.rayon.cpu_threads, None);
    }
}
