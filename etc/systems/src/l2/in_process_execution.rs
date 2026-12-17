//! Shared startup and lifecycle for in-process execution nodes.
//!
//! [`InProcessBuilder`](super::InProcessBuilder) and [`InProcessClient`](super::InProcessClient)
//! differ only in their node components, extensions, and a few configuration overrides. This
//! module owns the rest: datadir ownership, the JWT secret file, the private Reth runtime, RPC,
//! network, and node configuration defaults, database creation, URL accessors, and graceful
//! shutdown.

use core::net::{Ipv4Addr, SocketAddr};
use std::{
    any::Any,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use alloy_primitives::hex::ToHexExt;
use alloy_rpc_types_engine::JwtSecret;
use base_execution_chainspec::BaseChainSpec;
use eyre::{Result, WrapErr, eyre};
use reth_db::{DatabaseEnv, init_db, mdbx::DatabaseArguments};
use reth_node_builder::{FullNodeComponents, NodeConfig, NodeHandle, rpc::RethRpcAddOns};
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
use crate::PortPool;

/// Startup settings shared by in-process builder and client nodes.
#[derive(Debug)]
pub struct InProcessExecutionSettings {
    /// Node role used in errors and logs, such as `builder` or `client`.
    pub role: &'static str,
    /// Runtime sizing policy for the execution node.
    pub runtime: InProcessNodeRuntime,
    /// Chain specification the node starts with.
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
    /// Optional canonical block persistence threshold.
    pub persistence_threshold: Option<u64>,
    /// Optional number of unpersisted blocks allowed before Engine API intake is stalled.
    pub persistence_backpressure_threshold: Option<u64>,
}

/// An execution node prepared for launch, with the shared node configuration applied.
pub struct InProcessExecutionLaunch {
    /// Node configuration with shared defaults; callers add role-specific overrides.
    pub node_config: NodeConfig<BaseChainSpec>,
    /// Private Reth runtime the node launches on.
    pub runtime: Runtime,
    role: &'static str,
    data_dir: PathBuf,
    temp_dir: Option<TempDir>,
    metrics_addr: SocketAddr,
    ports: PortPool,
}

impl std::fmt::Debug for InProcessExecutionLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessExecutionLaunch")
            .field("role", &self.role)
            .field("data_dir", &self.data_dir)
            .field("metrics_addr", &self.metrics_addr)
            .finish_non_exhaustive()
    }
}

impl InProcessExecutionLaunch {
    /// Matches docker-compose `--rpc.eth-proof-window=1209600`; Reth defaults to 0.
    pub const RPC_ETH_PROOF_WINDOW: u64 = 1_209_600;

    /// Prepares the datadir, JWT secret, runtime, and default node configuration.
    pub fn new(settings: InProcessExecutionSettings) -> Result<Self> {
        let role = settings.role;
        let (data_dir, temp_dir) = Self::prepare_datadir(role, settings.datadir)?;
        let jwt_path = data_dir.join("jwt.hex");
        std::fs::write(&jwt_path, settings.jwt_secret.as_bytes().encode_hex())
            .wrap_err("Failed to write JWT secret")?;

        let mut ports = PortPool::default();
        let runtime = RuntimeBuilder::new(
            settings
                .runtime
                .config()
                .with_tokio(TokioConfig::existing_handle(tokio::runtime::Handle::current())),
        )
        .build()?;
        let metrics_addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            settings.metrics_port.unwrap_or_else(|| ports.claim()),
        );

        let fixed_rpc_port = settings.http_port.is_some()
            || settings.ws_port.is_some()
            || settings.auth_port.is_some();
        let mut rpc = if fixed_rpc_port {
            RpcServerArgs::default()
        } else {
            RpcServerArgs::default().with_unused_ports()
        }
        .with_http()
        .with_ws();
        rpc.auth_jwtsecret = Some(jwt_path);
        rpc.rpc_eth_proof_window = Self::RPC_ETH_PROOF_WINDOW;
        // Decode zstd request bodies as `base-builder` does by default (`base_reth_cli::init_rpc!`),
        // so forwarders with `--tx-forwarding-zstd` can reach test nodes.
        rpc.http_decompression_algorithms = Some(vec!["zstd".to_owned()]);
        if let Some(port) = settings.http_port {
            rpc.http_port = port;
        }
        if let Some(port) = settings.ws_port {
            rpc.ws_port = port;
        }
        if let Some(port) = settings.auth_port {
            rpc.auth_port = port;
        }

        let mut network = if settings.p2p_port.is_some() {
            NetworkArgs::default()
        } else {
            NetworkArgs::default().with_unused_ports()
        };
        network.discovery.disable_discovery = true;
        if let Some(port) = settings.p2p_port {
            network.port = port;
        }

        let datadir = DatadirArgs {
            datadir: MaybePlatformPath::<DataDirPath>::from(data_dir.clone()),
            ..Default::default()
        };
        let mut node_config = NodeConfig::new(settings.chain_spec)
            .with_datadir_args(datadir)
            .with_rpc(rpc)
            .with_network(network);
        if temp_dir.is_none() {
            node_config.debug.startup_sync_state_idle = true;
        }
        // In-process system-test datadirs are disposable and may be restored from snapshots.
        // Never reinsert a transaction journal captured in the source snapshot or write a new
        // journal that can contaminate a later benchmark clone.
        node_config.txpool.disable_transactions_backup = true;
        node_config.txpool.transactions_backup_path = None;
        node_config.metrics = MetricArgs { prometheus: Some(metrics_addr), ..Default::default() };
        settings.runtime.bound_engine_memory(&mut node_config);
        if let Some(threshold) = settings.persistence_threshold {
            node_config.engine.persistence_threshold = threshold;
        }
        if let Some(threshold) = settings.persistence_backpressure_threshold {
            node_config.engine.persistence_backpressure_threshold = Some(threshold);
        }

        Ok(Self { node_config, runtime, role, data_dir, temp_dir, metrics_addr, ports })
    }

    /// Returns the caller-owned datadir, or creates a temporary one owned by the node.
    pub fn prepare_datadir(
        role: &str,
        datadir: Option<PathBuf>,
    ) -> Result<(PathBuf, Option<TempDir>)> {
        if let Some(path) = datadir {
            eyre::ensure!(path.is_dir(), "caller-owned {role} datadir does not exist");
            eyre::ensure!(
                path.join("db/mdbx.dat").is_file(),
                "caller-owned {role} datadir does not contain an existing database"
            );
            return Ok((path, None));
        }

        let temp_dir = TempDir::new()
            .wrap_err_with(|| format!("Failed to create temporary {role} datadir"))?;
        let path = temp_dir.path().into();
        Ok((path, Some(temp_dir)))
    }

    /// Opens the caller-owned database, or creates a fresh one with `test_db_args`.
    pub fn open_database(&self, test_db_args: DatabaseArguments) -> Result<DatabaseEnv> {
        let role = self.role;
        let db_path = self.node_config.datadir().db();
        if self.temp_dir.is_none() {
            return init_db(db_path, self.node_config.db.database_args())
                .wrap_err_with(|| format!("Failed to open {role} database"));
        }
        std::fs::create_dir_all(&db_path)
            .wrap_err_with(|| format!("Failed to create {role} database directory"))?;
        init_db(db_path, test_db_args)
            .wrap_err_with(|| format!("Failed to create {role} test database"))
    }

    /// Takes ownership of the launched node and records its bound addresses.
    pub fn finish<Node, AddOns>(
        self,
        handle: NodeHandle<Node, AddOns>,
    ) -> Result<InProcessExecutionNode>
    where
        Node: FullNodeComponents,
        AddOns: RethRpcAddOns<Node> + 'static,
    {
        let rpc = handle.node.rpc_server_handle();
        let http_api_addr = rpc
            .http_local_addr()
            .ok_or_else(|| eyre!("HTTP RPC server failed to bind to address"))?;
        let ws_api_addr = rpc
            .ws_local_addr()
            .ok_or_else(|| eyre!("WebSocket RPC server failed to bind to address"))?;
        let engine_addr = handle.node.auth_server_handle().local_addr();

        Ok(InProcessExecutionNode {
            role: self.role,
            http_api_addr,
            ws_api_addr,
            engine_addr,
            metrics_addr: self.metrics_addr,
            data_dir: self.data_dir,
            node_exit_future: handle.node_exit_future,
            node: Box::new(handle.node),
            runtime: self.runtime,
            _temp_dir: self.temp_dir,
            _ports: self.ports,
        })
    }
}

/// A running in-process execution node and the resources it owns.
pub struct InProcessExecutionNode {
    role: &'static str,
    http_api_addr: SocketAddr,
    ws_api_addr: SocketAddr,
    engine_addr: SocketAddr,
    metrics_addr: SocketAddr,
    data_dir: PathBuf,
    node_exit_future: NodeExitFuture,
    node: Box<dyn Any + Sync + Send>,
    runtime: Runtime,
    _temp_dir: Option<TempDir>,
    // Retain claims through explicit shutdown and drop them after the runtime on plain drop.
    _ports: PortPool,
}

impl std::fmt::Debug for InProcessExecutionNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessExecutionNode")
            .field("role", &self.role)
            .field("http_api_addr", &self.http_api_addr)
            .field("ws_api_addr", &self.ws_api_addr)
            .field("engine_addr", &self.engine_addr)
            .field("metrics_addr", &self.metrics_addr)
            .finish_non_exhaustive()
    }
}

impl InProcessExecutionNode {
    /// Time the node has to exit after graceful shutdown is requested.
    pub const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);

    /// Returns the HTTP RPC URL (`localhost:actual_port`).
    pub fn rpc_url(&self) -> Result<Url> {
        Url::parse(&format!("http://{}", self.http_api_addr)).wrap_err("Failed to parse RPC URL")
    }

    /// Returns the WebSocket URL.
    pub fn ws_url(&self) -> Result<Url> {
        Url::parse(&format!("ws://{}", self.ws_api_addr)).wrap_err("Failed to parse WebSocket URL")
    }

    /// Returns the Engine API URL.
    pub fn engine_url(&self) -> Result<Url> {
        Url::parse(&format!("http://{}", self.engine_addr)).wrap_err("Failed to parse Engine URL")
    }

    /// Returns the Prometheus metrics URL.
    pub fn metrics_url(&self) -> Result<Url> {
        Url::parse(&format!("http://{}/metrics", self.metrics_addr))
            .wrap_err("Failed to parse metrics URL")
    }

    /// Returns the execution datadir used by this node.
    pub fn datadir(&self) -> &Path {
        &self.data_dir
    }

    /// Requests graceful node shutdown before releasing the private runtime.
    pub async fn shutdown(self) -> Result<()> {
        let role = self.role;
        let shutdown = self
            .runtime
            .initiate_graceful_shutdown()
            .map_err(|_| eyre!("{role} runtime shutdown channel closed"))?;
        shutdown.ignore_guard().await;
        match tokio::time::timeout(Self::GRACEFUL_SHUTDOWN_TIMEOUT, self.node_exit_future).await {
            Ok(result) => result?,
            Err(error) => {
                warn!(role, error = %error, "forcing execution runtime shutdown after graceful timeout");
            }
        }
        drop(self.node);
        let runtime = self.runtime;
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .wrap_err_with(|| format!("failed to release {role} runtime"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::InProcessExecutionLaunch;

    #[test]
    fn retains_caller_owned_datadir() {
        let parent = TempDir::new().unwrap();
        let datadir = parent.path().join("builder");
        std::fs::create_dir_all(datadir.join("db")).unwrap();
        std::fs::write(datadir.join("db/mdbx.dat"), []).unwrap();
        let sentinel = datadir.join("caller-owned");
        std::fs::write(&sentinel, []).unwrap();

        let (actual, owner) =
            InProcessExecutionLaunch::prepare_datadir("builder", Some(datadir.clone())).unwrap();
        assert_eq!(actual, datadir);
        assert!(owner.is_none());
        drop(owner);

        assert!(sentinel.exists());
    }

    #[test]
    fn rejects_empty_caller_owned_datadir() {
        let datadir = TempDir::new().unwrap();

        let error =
            InProcessExecutionLaunch::prepare_datadir("client", Some(datadir.path().to_path_buf()))
                .expect_err("empty caller-owned datadir should be rejected");

        assert!(error.to_string().contains("does not contain an existing database"));
    }

    #[test]
    fn removes_temporary_datadir() {
        let (datadir, owner) = InProcessExecutionLaunch::prepare_datadir("builder", None).unwrap();
        assert!(datadir.exists());

        drop(owner);

        assert!(!datadir.exists());
    }
}
