//! Local node setup with Base Sepolia chainspec

use std::{
    any::Any,
    fmt,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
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
    args::{DatadirArgs, DiscoveryArgs, NetworkArgs, RpcServerArgs},
    dirs::{DataDirPath, MaybePlatformPath},
    exit::NodeExitFuture,
};
use reth_provider::providers::BlockchainProvider;
use reth_tasks::Runtime;

use crate::{
    BaseNodeExtension, BaseProvider, NodeHooks, node::BaseNode, test_utils::engine::EngineApi,
};

/// Convenience alias for the local blockchain provider type.
pub type LocalNodeProvider = BaseProvider;

/// Drop guard that removes the local node's temporary datadir only after the node, database
/// handles, and background runtime have been dropped.
struct DbDirGuard(PathBuf);

impl Drop for DbDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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
    // Must remain the last field so Rust drops the datadir only after `_node` and `_runtime`
    // have closed MDBX, RocksDB, and background tasks.
    _db_dir: DbDirGuard,
}

impl LocalNode {
    /// How long [`Drop`] waits for in-flight persistence before removing the datadir.
    const PERSISTENCE_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
    /// How often [`Drop`] checks whether persistence has caught up.
    const PERSISTENCE_DRAIN_POLL: Duration = Duration::from_millis(10);

    /// Whether every canonical block has been persisted to the datadir.
    fn persistence_caught_up(&self) -> bool {
        let state = self.provider.canonical_in_memory_state();
        let canonical = state.get_canonical_block_number();
        state
            .get_persisted_num_hash()
            .map_or(canonical == 0, |persisted| persisted.number >= canonical)
    }
}

impl Drop for LocalNode {
    fn drop(&mut self) {
        // The engine persists canonical blocks on its own thread (the harness sets a zero
        // persistence threshold). Wait for persistence to catch up before the node, runtime, and
        // `_db_dir` guard are torn down.
        let deadline = Instant::now() + Self::PERSISTENCE_DRAIN_TIMEOUT;
        while !self.persistence_caught_up() && Instant::now() < deadline {
            std::thread::sleep(Self::PERSISTENCE_DRAIN_POLL);
        }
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

impl LocalNode {
    /// Launch a new local node with the provided extensions and chain spec, and
    /// `rpc_gas_cap` as its `--rpc.gascap`, `eth_proof_window` as its `--rpc.eth-proof-window`
    /// and `engine_api_store` as its `--debug.engine-api-store` when set.
    pub async fn new(
        extensions: Vec<Box<dyn BaseNodeExtension>>,
        chain_spec: Arc<BaseChainSpec>,
        rpc_gas_cap: Option<u64>,
        eth_proof_window: Option<u64>,
        engine_api_store: Option<PathBuf>,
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
        rpc_args.auth_ipc_path = Some(unique_ipc_path);
        // HTTP and WS share a port, so both serve the same modules; `debug` adds the
        // `debug_executePayload` extension.
        rpc_args.http_api = Some("eth,net,web3,debug".parse()?);
        rpc_args.ws_api = rpc_args.http_api.clone();
        // Base binaries decode zstd request bodies by default (`base_reth_cli::init_rpc!`).
        rpc_args.http_decompression_algorithms = Some(vec!["zstd".to_owned()]);
        if let Some(rpc_gas_cap) = rpc_gas_cap {
            rpc_args.rpc_gas_cap = rpc_gas_cap;
        }
        if let Some(eth_proof_window) = eth_proof_window {
            rpc_args.rpc_eth_proof_window = eth_proof_window;
        }

        let base_node = BaseNode::new(RollupArgs::default());

        let (db, db_path) = Self::create_test_database()?;

        let mut node_config = NodeConfig::new(Arc::clone(&chain_spec))
            .with_network(network_config)
            .with_rpc(rpc_args)
            .with_unused_ports();

        // The Engine API test harness builds blocks back-to-back and expects each canonical head to
        // be immediately usable as the next payload parent. Persist canonical blocks immediately so
        // follow-up payload validation can resolve parent headers from the database-backed paths
        // that reth 2.3.0 now consults during state-root/proof work.
        node_config.engine.persistence_threshold = 0;
        node_config.debug.engine_api_store = engine_api_store;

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

        let engine_ipc_path = node_config.rpc.auth_ipc_path().to_owned();
        let provider = node_handle.provider().clone();

        Ok(Self {
            http_api_addr,
            ws_api_addr,
            engine_ipc_path,
            provider,
            _node_exit_future: node_exit_future,
            _node: Box::new(node_handle),
            _runtime: exec,
            _db_dir: DbDirGuard(db_path),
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

    /// Clone the underlying blockchain provider so callers can inspect chain state.
    pub fn blockchain_provider(&self) -> LocalNodeProvider {
        self.provider.clone()
    }

    /// Websocket URL for the local node.
    pub fn ws_url(&self) -> String {
        format!("ws://{}", self.ws_api_addr)
    }
}
