//! Local node setup with Base Sepolia chainspec

use std::{
    any::Any,
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::Arc,
};

use alloy_provider::RootProvider;
use alloy_rpc_client::RpcClient;
use base_common_network::Base;
use base_execution_chainspec::BaseChainSpec;
use base_node_core::args::RollupArgs;
use eyre::Result;
use reth_db::{
    ClientVersion, DatabaseEnv, init_db, mdbx::DatabaseArguments, test_utils::tempdir_path,
};
use reth_node_builder::{Node, NodeBuilder, NodeConfig, NodeHandle};
use reth_node_core::{
    args::{DatadirArgs, DiscoveryArgs, NetworkArgs, PruningArgs, RpcServerArgs, StaticFilesArgs},
    dirs::{DataDirPath, MaybePlatformPath},
    exit::NodeExitFuture,
};
use reth_provider::providers::BlockchainProvider;
use reth_rpc_server_types::RpcModuleSelection;
use reth_tasks::Runtime;

use crate::{
    BaseNodeExtension, BaseProvider, NodeHooks, node::BaseNode, test_utils::engine::EngineApi,
};

/// Convenience alias for the local blockchain provider type.
pub type LocalNodeProvider = BaseProvider;

/// Handle to a launched local node along with the resources required to keep it alive.
pub struct LocalNode {
    /// HTTP API address of the local node.
    pub http_api_addr: SocketAddr,
    engine_ipc_path: String,
    /// WebSocket API address of the local node.
    pub ws_api_addr: SocketAddr,
    provider: LocalNodeProvider,
    _node_exit_future: NodeExitFuture,
    _node: Box<dyn Any + Sync + Send>,
    _runtime: Runtime,
    _db_path: PathBuf,
}

impl Drop for LocalNode {
    fn drop(&mut self) {
        // Clean up the temporary database directory
        let _ = std::fs::remove_dir_all(&self._db_path);
    }
}

impl fmt::Debug for LocalNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalNode")
            .field("http_api_addr", &self.http_api_addr)
            .field("ws_api_addr", &self.ws_api_addr)
            .field("engine_ipc_path", &self.engine_ipc_path)
            .finish_non_exhaustive()
    }
}

/// RPC server settings for a test node; each unset field keeps reth's default.
#[derive(Debug, Clone, Default)]
pub struct LocalNodeRpc {
    /// `--rpc.gascap`, the gas bound for `eth_call` and `eth_estimateGas`.
    pub gas_cap: Option<u64>,
    /// `--rpc.max-logs-per-response`.
    pub max_logs_per_response: Option<u64>,
    /// `--http.api` and `--ws.api` modules (reth requires them equal on a shared port).
    pub modules: Option<RpcModuleSelection>,
    /// `--http.api` modules when configured independently from `--ws.api`.
    pub http_modules: Option<RpcModuleSelection>,
    /// `--ws.api` modules when configured independently from `--http.api`.
    pub ws_modules: Option<RpcModuleSelection>,
    /// `--rpc-cache.max-blocks`.
    pub cache_blocks: Option<u32>,
}

/// Prune and static-file settings for a test node that keeps only recent history.
///
/// Static-file segments are pruned a whole file at a time, so a short retention window only
/// takes effect with small `blocks_per_file_*` values.
#[derive(Debug, Clone, Default)]
pub struct LocalNodeRetention {
    /// `--prune.*` settings.
    pub pruning: PruningArgs,
    /// `--static-files.*` settings.
    pub static_files: StaticFilesArgs,
}

impl LocalNode {
    /// Launch a new local node with the provided extensions and chain spec, `rpc` as its RPC
    /// server settings, and `engine_api_store` as its `--debug.engine-api-store` when set.
    /// `retention` replaces the default (archive) prune and static-file settings when set.
    pub async fn new(
        extensions: Vec<Box<dyn BaseNodeExtension>>,
        chain_spec: Arc<BaseChainSpec>,
        rpc: LocalNodeRpc,
        engine_api_store: Option<PathBuf>,
        retention: Option<LocalNodeRetention>,
    ) -> Result<Self> {
        let exec = Runtime::test();

        let network_config = NetworkArgs {
            discovery: DiscoveryArgs { disable_discovery: true, ..DiscoveryArgs::default() },
            ..NetworkArgs::default()
        };

        let unique_ipc_path = format!(
            "/tmp/reth_engine_api_{}_{}_{:?}.ipc",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            std::process::id(),
            std::thread::current().id()
        );

        let mut rpc_args =
            RpcServerArgs::default().with_unused_ports().with_http().with_auth_ipc().with_ws();
        rpc_args.auth_ipc_path = unique_ipc_path;
        if let Some(rpc_gas_cap) = rpc.gas_cap {
            rpc_args.rpc_gas_cap = rpc_gas_cap;
        }
        if let Some(max) = rpc.max_logs_per_response {
            rpc_args.rpc_max_logs_per_response = max.into();
        }
        if let Some(modules) = rpc.modules {
            // reth requires the same modules on HTTP and WS when they share a port.
            rpc_args.ws_api = Some(modules.clone());
            rpc_args.http_api = Some(modules);
        }
        let separate_ws_port = rpc.http_modules.is_some() || rpc.ws_modules.is_some();
        if separate_ws_port {
            rpc_args.http_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
            rpc_args.ws_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
            if let Some(modules) = rpc.http_modules {
                rpc_args.http_api = Some(modules);
            }
            if let Some(modules) = rpc.ws_modules {
                rpc_args.ws_api = Some(modules);
            }
        }
        if let Some(max) = rpc.cache_blocks {
            rpc_args.rpc_state_cache.max_blocks = max;
            rpc_args.rpc_state_cache.max_receipts = max;
        }

        let base_node = BaseNode::new(RollupArgs::default());

        let (db, db_path) = Self::create_test_database()?;

        let mut node_config = NodeConfig::new(Arc::clone(&chain_spec))
            .with_network(network_config)
            .with_rpc(rpc_args)
            .with_unused_ports();
        if separate_ws_port {
            // Keep HTTP and WS on `127.0.0.1` (portable to macOS where `127.0.0.2` fails with
            // `EADDRNOTAVAIL`) while giving WS a distinct non-zero port so reth does not merge
            // HTTP and WS onto one server when both ports are 0.
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            node_config.rpc.ws_port = listener.local_addr()?.port();
            drop(listener);
        }

        // The Engine API test harness builds blocks back-to-back and expects each canonical head to
        // be immediately usable as the next payload parent. Persist canonical blocks immediately so
        // follow-up payload validation can resolve parent headers from the database-backed paths
        // that reth 2.3.0 now consults during state-root/proof work.
        node_config.engine.persistence_threshold = 0;
        node_config.debug.engine_api_store = engine_api_store;
        if let Some(retention) = retention {
            node_config = node_config.with_pruning(retention.pruning);
            node_config.static_files = retention.static_files;
        }

        let datadir_path = MaybePlatformPath::<DataDirPath>::from(db_path.clone());
        node_config = node_config
            .with_datadir_args(DatadirArgs { datadir: datadir_path, ..Default::default() });

        let builder = NodeBuilder::new(node_config.clone())
            .with_database(db)
            .with_launch_context(exec.clone())
            .with_types_and_provider::<BaseNode, BlockchainProvider<_>>()
            .with_components(base_node.components())
            .with_add_ons(base_node.add_ons())
            .on_component_initialized(move |_ctx| Ok(()));

        let NodeHandle { node: node_handle, node_exit_future } = extensions
            .into_iter()
            .fold(NodeHooks::new(), |b, ext| ext.apply(b))
            .apply_to(builder)
            .launch()
            .await?;

        let http_api_addr = node_handle
            .rpc_server_handle()
            .http_local_addr()
            .ok_or_else(|| eyre::eyre!("HTTP RPC server failed to bind to address"))?;

        let ws_api_addr = node_handle
            .rpc_server_handle()
            .ws_local_addr()
            .ok_or_else(|| eyre::eyre!("Failed to get websocket api address"))?;

        let engine_ipc_path = node_config.rpc.auth_ipc_path;
        let provider = node_handle.provider().clone();

        Ok(Self {
            http_api_addr,
            ws_api_addr,
            engine_ipc_path,
            provider,
            _node_exit_future: node_exit_future,
            _node: Box::new(node_handle),
            _runtime: exec,
            _db_path: db_path,
        })
    }

    /// Creates a test database with a 100 MB map size (vs reth's default 8 TB).
    fn create_test_database() -> Result<(DatabaseEnv, PathBuf)> {
        let path = tempdir_path();
        let args = DatabaseArguments::new(ClientVersion::default())
            .with_geometry_max_size(Some(100 * 1024 * 1024));
        let db = init_db(&path, args).expect("Failed to create test database");
        Ok((db, path))
    }

    /// Create an HTTP provider pointed at the node's public RPC endpoint.
    pub fn provider(&self) -> Result<RootProvider<Base>> {
        let url = format!("http://{}", self.http_api_addr);
        let client = RpcClient::builder().http(url.parse()?);
        Ok(RootProvider::<Base>::new(client))
    }

    /// HTTP RPC address for the local node.
    pub const fn http_addr(&self) -> SocketAddr {
        self.http_api_addr
    }

    /// Build an Engine API client that talks to the node's IPC endpoint.
    pub fn engine_api(&self) -> Result<EngineApi<crate::test_utils::engine::IpcEngine>> {
        EngineApi::<crate::test_utils::engine::IpcEngine>::new(self.engine_ipc_path.clone())
    }

    /// Data directory of the node: MDBX lives in it directly, with `static_files/` and
    /// `rocksdb/` inside it.
    pub fn datadir(&self) -> &Path {
        &self._db_path
    }

    /// Clone the underlying blockchain provider so callers can inspect chain state.
    pub fn blockchain_provider(&self) -> LocalNodeProvider {
        self.provider.clone()
    }

    /// Websocket URL for the local node.
    pub fn ws_url(&self) -> String {
        format!("ws://{}", self.ws_api_addr)
    }
}
