//! In-process builder node for system tests.
//!
//! This module provides [`InProcessBuilder`], which spawns a real builder node in the
//! current process instead of using Docker containers. This enables faster test execution
//! and easier debugging.

use core::net::{Ipv4Addr, SocketAddr};
use std::{any::Any, path::PathBuf, sync::Arc, time::Duration};

use alloy_primitives::hex::ToHexExt;
use alloy_rpc_types_engine::JwtSecret;
use base_builder_core::{BuilderConfig, NativePayloadServiceBuilder};
use base_execution_chainspec::BaseChainSpec;
use base_execution_payload_builder::PostStateRootCohort;
use base_execution_txpool::{
    BasePooledTransaction, BuilderApiImpl, BuilderApiServer, DEFAULT_MAX_VALIDITY_PREDICATES,
    ValiditySignatureMode,
};
use base_node_core::{
    BaseDeferredEngineValidatorBuilder, BasePayloadValidatorBuilder, args::RollupArgs,
    node::BasePoolBuilder,
};
use base_node_runner::{
    BaseNode, BaseNodeExtension, BaseProvider, DeferredStateRootBackfillBuilder,
    DeferredStateRootPrepared, FromExtensionConfig, NodeHooks,
};
use base_txpool_rpc::{SendRawTransactionValidityConfig, SendRawTransactionValidityExtension};
use eyre::{Result, WrapErr, ensure, eyre};
use reth_db::{
    ClientVersion, DatabaseEnv, init_db,
    mdbx::{DatabaseArguments, GIGABYTE, KILOBYTE, MaxReadTransactionDuration},
};
use reth_node_builder::{NodeBuilder, NodeConfig, NodeHandle};
use reth_node_core::{
    args::{DatadirArgs, MetricArgs, NetworkArgs, RpcServerArgs},
    dirs::{DataDirPath, MaybePlatformPath},
    exit::NodeExitFuture,
};
use reth_tasks::{Runtime, RuntimeBuilder, TokioConfig};
use tempfile::TempDir;
use tracing::warn;
use url::Url;

use super::InProcessNodeRuntime;
use crate::{PortPool, SnapshotRootExperiment, config::BUILDER, setup::BUILDER_ENODE_ID};

/// Configuration for starting an in-process builder.
#[derive(Debug)]
pub struct InProcessBuilderConfig {
    /// Runtime sizing policy for the execution node.
    pub runtime: InProcessNodeRuntime,
    /// Opt-in state sharing with the native payload builder.
    pub engine_sharing: super::BuilderEngineSharingConfig,
    /// Pre-built chain specification.
    pub chain_spec: Arc<BaseChainSpec>,
    /// Existing caller-owned datadir. A temporary datadir is created when omitted.
    pub datadir: Option<PathBuf>,
    /// JWT secret for Engine API authentication.
    pub jwt_secret: JwtSecret,
    /// Optional fixed HTTP RPC port (uses random if None).
    pub http_port: Option<u16>,
    /// Optional fixed WebSocket port (uses random if None).
    pub ws_port: Option<u16>,
    /// Optional fixed Auth RPC port (uses random if None).
    pub auth_port: Option<u16>,
    /// Optional fixed P2P port (uses random if None).
    pub p2p_port: Option<u16>,
    /// Optional fixed Prometheus metrics port (uses random if None).
    pub metrics_port: Option<u16>,
    /// Staged signature policy used by both validity-bearing RPC endpoints.
    pub validity_signature_mode: ValiditySignatureMode,
    /// Additional node extensions installed after the builder's built-in RPC wiring.
    ///
    /// Lets downstream consumers layer their own [`BaseNodeExtension`] onto the standard
    /// in-process builder wiring without forking this crate.
    pub extra_extensions: Vec<Box<dyn BaseNodeExtension>>,
    /// Optional canonical block persistence threshold.
    pub persistence_threshold: Option<u64>,
    /// Optional number of unpersisted blocks allowed before Engine API intake is stalled.
    pub persistence_backpressure_threshold: Option<u64>,
    /// Optional pending/basefee/queued transaction count limit for benchmark workloads.
    pub txpool_max_transactions: Option<usize>,
    /// Optional pending/basefee/queued transaction size limit in megabytes.
    pub txpool_max_size_mb: Option<usize>,
    /// Optional maximum number of transaction slots retained per sender.
    pub txpool_max_account_slots: Option<usize>,
    /// Optional deferred state root experiment, admitted against the caller-owned datadir.
    pub root_experiment: Option<SnapshotRootExperiment>,
}

impl InProcessBuilderConfig {
    /// Parses L2 genesis JSON into a chain specification.
    pub fn chain_spec_from_genesis_json(genesis_json: &[u8]) -> Result<Arc<BaseChainSpec>> {
        let genesis: alloy_genesis::Genesis =
            serde_json::from_slice(genesis_json).wrap_err("Invalid genesis JSON")?;
        Ok(Arc::new(
            BaseChainSpec::try_from_genesis(genesis).wrap_err("Invalid genesis chain spec")?,
        ))
    }
}

/// An in-process builder node.
///
/// This spawns a real builder node within the current process, binding to dynamic ports.
/// Docker containers (like consensus nodes) can connect via `host.docker.internal`.
pub struct InProcessBuilder {
    /// Provider sharing the running execution node's database and canonical in-memory state.
    pub provider: BaseProvider,
    http_api_addr: SocketAddr,
    ws_api_addr: SocketAddr,
    engine_addr: SocketAddr,
    metrics_addr: SocketAddr,
    p2p_port: u16,
    data_dir: PathBuf,
    _node_exit_future: NodeExitFuture,
    _node: Box<dyn Any + Sync + Send>,
    _runtime: Runtime,
    _temp_dir: Option<TempDir>,
    // Retain claims through explicit shutdown and drop them after the runtime on plain drop.
    _ports: PortPool,
}

impl std::fmt::Debug for InProcessBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessBuilder")
            .field("http_api_addr", &self.http_api_addr)
            .field("ws_api_addr", &self.ws_api_addr)
            .field("engine_addr", &self.engine_addr)
            .field("metrics_addr", &self.metrics_addr)
            .field("p2p_port", &self.p2p_port)
            .finish_non_exhaustive()
    }
}

impl InProcessBuilder {
    /// Starts an in-process builder node with the provided configuration.
    pub async fn start(config: InProcessBuilderConfig) -> Result<Self> {
        clear_otel_env_vars();

        let (data_path, temp_dir) = Self::prepare_datadir(config.datadir.clone())?;
        let jwt_path = data_path.join("jwt.hex");

        std::fs::create_dir_all(&data_path).wrap_err("Failed to create data directory")?;
        std::fs::write(&jwt_path, config.jwt_secret.as_bytes().encode_hex().as_bytes())
            .wrap_err("Failed to write JWT secret")?;

        let mut ports = PortPool::default();
        let runtime = RuntimeBuilder::new(
            config
                .runtime
                .config()
                .with_tokio(TokioConfig::existing_handle(tokio::runtime::Handle::current())),
        )
        .build()?;

        let chain_spec = Arc::clone(&config.chain_spec);

        let metrics_addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            config.metrics_port.unwrap_or_else(|| ports.claim()),
        );
        let builder_config = BuilderConfig { ..Default::default() };

        let da_config = builder_config.da_config.clone();
        let gas_limit_config = builder_config.gas_limit_config.clone();

        let rollup_args =
            config.root_experiment.as_ref().map_or_else(RollupArgs::default, |experiment| {
                // Each extra lag block keeps one more selected root in flight.
                let extra_lag =
                    usize::try_from(experiment.lag.saturating_sub(1)).unwrap_or(usize::MAX);
                RollupArgs {
                    deferred_state_root_disposable: true,
                    deferred_state_root_snapshot: experiment.snapshot_manifest.clone(),
                    deferred_state_root_trusted_restore: experiment.snapshot_manifest.is_none(),
                    root_experiment_cohort: Some(experiment.cohort),
                    root_experiment_lag: experiment.lag,
                    root_experiment_queue: RollupArgs::default()
                        .root_experiment_queue
                        .saturating_add(extra_lag),
                    ..Default::default()
                }
            });

        let mut node_config = create_node_config(chain_spec, &data_path, &jwt_path, &config)?;
        node_config.metrics = MetricArgs { prometheus: Some(metrics_addr), ..Default::default() };
        // In-process system-test datadirs are disposable and may be restored from snapshots.
        // Never reinsert a transaction journal captured in the source snapshot or write a new
        // journal that can contaminate a later benchmark clone.
        node_config.txpool.disable_transactions_backup = true;
        node_config.txpool.transactions_backup_path = None;
        let db_path = node_config.datadir().db();
        let (db, prepared) = if config.datadir.is_some() {
            DeferredStateRootPrepared::prepare_database(&node_config, &rollup_args, runtime.clone())
                .wrap_err("Failed to open builder database")?
        } else {
            (create_test_db(&db_path)?, None)
        };
        let admission = prepared
            .map(|prepared| {
                prepared.consume(&node_config, &rollup_args, config.extra_extensions.len())
            })
            .transpose()?;
        ensure!(
            admission.is_some() == config.root_experiment.is_some(),
            "root experiments require an admitted snapshot builder datadir"
        );
        if let Some(admission) = &admission {
            admission.verify_before_launch(&node_config, db.clone(), runtime.clone())?;
        }
        let p2p_port = node_config.network.port;

        let mut base_node = BaseNode::new(rollup_args.clone());
        base_node.deferred_state_root =
            admission.as_ref().map(|admission| Arc::clone(&admission.service));

        let addons = base_node
            .add_ons_builder()
            .with_sequencer(rollup_args.sequencer.clone())
            .with_da_config(da_config)
            .with_gas_limit_config(gas_limit_config)
            .build::<_, _, _, BaseDeferredEngineValidatorBuilder<BasePayloadValidatorBuilder>>()
            .with_engine_validator(BaseDeferredEngineValidatorBuilder {
                payload_validator_builder: BasePayloadValidatorBuilder::default(),
                service: base_node.deferred_state_root.clone(),
            });

        let extra_extensions = config.extra_extensions;
        let hooks = Box::new(SendRawTransactionValidityExtension::from_config(
            SendRawTransactionValidityConfig {
                validity_signature_mode: config.validity_signature_mode,
                ..Default::default()
            },
        ))
        .apply(NodeHooks::new());
        // Reth's `extend_rpc_modules` is a single-slot hook that silently replaces whatever was
        // registered before it, and `NodeHooks::apply_to` claims that slot for every extension
        // RPC module. Registering the builder API here instead keeps both in one closure.
        let hooks = hooks.add_rpc_module(move |ctx| {
            let api =
                BuilderApiImpl::<_, base_execution_txpool::TransactionValidity>::with_extensions(
                    ctx.pool().clone(),
                    true,
                    DEFAULT_MAX_VALIDITY_PREDICATES,
                )
                .with_validity_signature_mode(config.validity_signature_mode);
            ctx.modules.merge_configured(api.into_rpc())?;
            Ok(())
        });

        let node_builder = NodeBuilder::new(node_config.clone())
            .with_database(db)
            .with_launch_context(runtime.clone())
            .with_types::<BaseNode>();

        let builder =
            extra_extensions.into_iter().fold(hooks, |hooks, ext| ext.apply(hooks)).apply_to(
                node_builder
                    .with_components(
                        base_node.components().pool(pool_component(&rollup_args)).payload(
                            NativePayloadServiceBuilder {
                                builder_config,
                                deferred_state_root: base_node.deferred_state_root.clone(),
                            },
                        ),
                    )
                    .with_add_ons(addons)
                    .on_component_initialized(move |_ctx| Ok(())),
            );
        let mut launcher = builder.engine_api_launcher();
        if let Some(admission) = &admission {
            launcher.engine_tree_config =
                admission.configure_tree_config(launcher.engine_tree_config);
        }
        let launcher =
            launcher.with_backfill(DeferredStateRootBackfillBuilder { admission });
        let launched = builder.launch_with(launcher).await;

        let NodeHandle { node: node_handle, node_exit_future } =
            launched.wrap_err("Failed to launch builder node")?;

        let http_api_addr = node_handle
            .rpc_server_handle()
            .http_local_addr()
            .ok_or_else(|| eyre!("HTTP RPC server failed to bind to address"))?;

        let ws_api_addr = node_handle
            .rpc_server_handle()
            .ws_local_addr()
            .ok_or_else(|| eyre!("WebSocket RPC server failed to bind to address"))?;

        let engine_addr = node_handle.auth_server_handle().local_addr();

        Ok(Self {
            provider: node_handle.provider.clone(),
            http_api_addr,
            ws_api_addr,
            engine_addr,
            metrics_addr,
            p2p_port,
            data_dir: data_path,
            _node_exit_future: node_exit_future,
            _node: Box::new(node_handle),
            _runtime: runtime,
            _temp_dir: temp_dir,
            _ports: ports,
        })
    }

    fn prepare_datadir(datadir: Option<PathBuf>) -> Result<(PathBuf, Option<TempDir>)> {
        if let Some(path) = datadir {
            eyre::ensure!(path.is_dir(), "caller-owned builder datadir does not exist");
            eyre::ensure!(
                path.join("db/mdbx.dat").is_file(),
                "caller-owned builder datadir does not contain an existing database"
            );
            return Ok((path, None));
        }

        let temp_dir = TempDir::new().wrap_err("Failed to create temporary builder datadir")?;
        let path = temp_dir.path().into();
        Ok((path, Some(temp_dir)))
    }

    /// Returns the HTTP RPC URL (`localhost:actual_port`).
    pub fn rpc_url(&self) -> Result<Url> {
        Url::parse(&format!("http://{}", self.http_api_addr)).wrap_err("Failed to parse RPC URL")
    }

    /// Returns the Engine API URL.
    pub fn engine_url(&self) -> Result<Url> {
        Url::parse(&format!("http://{}", self.engine_addr)).wrap_err("Failed to parse Engine URL")
    }

    /// Returns the WebSocket URL.
    pub fn ws_url(&self) -> Result<Url> {
        Url::parse(&format!("ws://{}", self.ws_api_addr)).wrap_err("Failed to parse WebSocket URL")
    }

    /// Returns the Prometheus metrics URL.
    pub fn metrics_url(&self) -> Result<Url> {
        Url::parse(&format!("http://{}/metrics", self.metrics_addr))
            .wrap_err("Failed to parse metrics URL")
    }

    /// Returns the P2P enode URL with actual bound port.
    pub fn p2p_enode(&self) -> String {
        format!("enode://{BUILDER_ENODE_ID}@127.0.0.1:{}", self.p2p_port)
    }

    /// Returns the execution datadir used by this builder.
    pub fn datadir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// Requests graceful node shutdown before releasing the private runtime.
    pub async fn shutdown(self) -> Result<()> {
        let shutdown = self
            ._runtime
            .initiate_graceful_shutdown()
            .map_err(|_| eyre!("builder runtime shutdown channel closed"))?;
        shutdown.ignore_guard().await;
        match tokio::time::timeout(Duration::from_secs(60), self._node_exit_future).await {
            Ok(result) => result?,
            Err(error) => {
                warn!(error = %error, "forcing builder runtime shutdown after graceful timeout");
            }
        }
        drop(self._node);
        let runtime = self._runtime;
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .wrap_err("failed to release builder runtime")?;
        Ok(())
    }

    /// Returns the Engine URL for Docker containers using testcontainers host port exposure.
    pub fn host_engine_url(&self) -> String {
        format!("http://{}:{}", crate::host::host_address(), self.engine_addr.port())
    }

    /// Returns the engine port for host port exposure.
    pub const fn engine_port(&self) -> u16 {
        self.engine_addr.port()
    }

    /// Returns the HTTP RPC URL for Docker containers using testcontainers host port exposure.
    pub fn host_rpc_url(&self) -> String {
        format!("http://{}:{}", crate::host::host_address(), self.http_api_addr.port())
    }

    /// Returns the HTTP RPC port for host port exposure.
    pub const fn rpc_port(&self) -> u16 {
        self.http_api_addr.port()
    }

    /// Returns the P2P enode URL for Docker containers using testcontainers host port exposure.
    pub fn host_p2p_enode(&self) -> String {
        format!("enode://{BUILDER_ENODE_ID}@{}:{}", crate::host::host_address(), self.p2p_port)
    }
}

fn clear_otel_env_vars() {
    for key in [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_LOGS_EXPORTER",
        "OTEL_METRICS_EXPORTER",
        "OTEL_TRACES_EXPORTER",
        "OTEL_SDK_DISABLED",
    ] {
        // SAFETY: We're in a test environment where env var mutation is acceptable
        unsafe { std::env::remove_var(key) };
    }
}

fn create_node_config(
    chain_spec: Arc<BaseChainSpec>,
    data_path: &std::path::Path,
    jwt_path: &std::path::Path,
    config: &InProcessBuilderConfig,
) -> Result<NodeConfig<BaseChainSpec>> {
    let mut rpc =
        if config.http_port.is_some() || config.ws_port.is_some() || config.auth_port.is_some() {
            RpcServerArgs::default().with_http().with_ws()
        } else {
            RpcServerArgs::default().with_unused_ports().with_http().with_ws()
        };

    rpc.http_addr = Ipv4Addr::LOCALHOST.into();
    rpc.ws_addr = Ipv4Addr::LOCALHOST.into();
    rpc.auth_jwtsecret = Some(jwt_path.to_path_buf());
    // Match docker-compose `--rpc.eth-proof-window=1209600` (reth default is 0).
    rpc.rpc_eth_proof_window = 1_209_600;

    if let Some(port) = config.http_port {
        rpc.http_port = port;
    }
    if let Some(port) = config.ws_port {
        rpc.ws_port = port;
    }
    if let Some(port) = config.auth_port {
        rpc.auth_port = port;
    }

    rpc.http_api = Some(
        "admin,eth,web3,net,rpc,debug,txpool,miner"
            .parse()
            .wrap_err("Failed to parse HTTP API modules")?,
    );
    rpc.ws_api = Some(
        "admin,eth,web3,net,rpc,debug,txpool,miner"
            .parse()
            .wrap_err("Failed to parse WS API modules")?,
    );

    let mut network = if config.p2p_port.is_some() {
        NetworkArgs::default()
    } else {
        NetworkArgs::default().with_unused_ports()
    };
    network.p2p_secret_key_hex = Some(BUILDER.private_key);
    network.discovery.disable_discovery = true;
    if let Some(port) = config.p2p_port {
        network.port = port;
    }

    let datadir = DatadirArgs {
        datadir: MaybePlatformPath::<DataDirPath>::from(data_path.to_path_buf()),
        static_files_path: None,
        rocksdb_path: None,
        pprof_dumps_path: None,
    };

    let mut node_config = NodeConfig::<BaseChainSpec>::new(chain_spec)
        .with_datadir_args(datadir)
        .with_rpc(rpc)
        .with_network(network);
    if config.datadir.is_some() {
        node_config.debug.startup_sync_state_idle = true;
    }

    config.runtime.bound_engine_memory(&mut node_config);
    config.engine_sharing.apply(&mut node_config)?;
    if let Some(persistence_threshold) = config.persistence_threshold {
        node_config.engine.persistence_threshold = persistence_threshold;
        if config
            .root_experiment
            .as_ref()
            .is_some_and(|experiment| experiment.cohort == PostStateRootCohort::Deferred)
        {
            // Disable state masking so raising memory_block_buffer_target to `lag` stays valid
            // when `persistence_threshold == lag`.
            node_config.engine.num_state_masking_blocks = 0;
        }
    }
    if let Some(persistence_backpressure_threshold) = config.persistence_backpressure_threshold {
        node_config.engine.persistence_backpressure_threshold =
            Some(persistence_backpressure_threshold);
    }
    if let Some(max_transactions) = config.txpool_max_transactions {
        node_config.txpool.pending_max_count = max_transactions;
        node_config.txpool.basefee_max_count = max_transactions;
        node_config.txpool.queued_max_count = max_transactions;
    }
    if let Some(max_size_mb) = config.txpool_max_size_mb {
        node_config.txpool.pending_max_size = max_size_mb;
        node_config.txpool.basefee_max_size = max_size_mb;
        node_config.txpool.queued_max_size = max_size_mb;
    }
    if let Some(max_account_slots) = config.txpool_max_account_slots {
        node_config.txpool.max_account_slots = max_account_slots;
    }
    if config.root_experiment.is_some() {
        // Root experiment admission refuses the default witness invalid-block hook.
        node_config.debug.invalid_block_hook = None;
    }

    if config.http_port.is_none()
        && config.ws_port.is_none()
        && config.auth_port.is_none()
        && config.p2p_port.is_none()
    {
        node_config = node_config.with_unused_ports();
    }

    Ok(node_config)
}

fn create_test_db(db_path: &std::path::Path) -> Result<DatabaseEnv> {
    std::fs::create_dir_all(db_path).wrap_err("Failed to create db directory")?;

    let db = init_db(
        db_path,
        DatabaseArguments::new(ClientVersion::default())
            .with_max_read_transaction_duration(Some(MaxReadTransactionDuration::Unbounded))
            // This is a virtual MDBX map limit rather than an eagerly allocated file. A 4 MiB
            // map can overflow during the high-concurrency fresh-devnet benchmarks before their
            // duration elapses, killing the Engine API and leaving the consensus task retrying.
            .with_geometry_max_size(Some(4 * GIGABYTE))
            .with_growth_step(Some(4 * KILOBYTE)),
    )
    .wrap_err("Failed to initialize database")?;

    Ok(db)
}

fn pool_component(_rollup_args: &RollupArgs) -> BasePoolBuilder<BasePooledTransaction> {
    BasePoolBuilder::<BasePooledTransaction>::default()
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::InProcessBuilder;

    #[test]
    fn retains_caller_owned_datadir() {
        let parent = TempDir::new().unwrap();
        let datadir = parent.path().join("builder");
        std::fs::create_dir_all(datadir.join("db")).unwrap();
        std::fs::write(datadir.join("db/mdbx.dat"), []).unwrap();
        let sentinel = datadir.join("caller-owned");
        std::fs::write(&sentinel, []).unwrap();

        let (actual, owner) = InProcessBuilder::prepare_datadir(Some(datadir.clone())).unwrap();
        assert_eq!(actual, datadir);
        assert!(owner.is_none());
        drop(owner);

        assert!(sentinel.exists());
    }

    #[test]
    fn rejects_empty_caller_owned_datadir() {
        let datadir = TempDir::new().unwrap();

        let error = InProcessBuilder::prepare_datadir(Some(datadir.path().to_path_buf()))
            .expect_err("empty caller-owned datadir should be rejected");

        assert!(error.to_string().contains("does not contain an existing database"));
    }

    #[test]
    fn removes_temporary_datadir() {
        let (datadir, owner) = InProcessBuilder::prepare_datadir(None).unwrap();
        assert!(datadir.exists());

        drop(owner);

        assert!(!datadir.exists());
    }
}
