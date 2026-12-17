//! In-process Base client node for system tests.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use alloy_primitives::B256;
use alloy_rpc_types_engine::JwtSecret;
use base_execution_chainspec::BaseChainSpec;
use base_execution_cli::{
    ExecutionUpgradeSignal, ExecutionUpgradeSignalConfig, ExecutionUpgradeSignalRuntimeExtension,
};
use base_execution_txpool::ValiditySignatureMode;
use base_node_core::args::RollupArgs;
use base_node_runner::{BaseNode, BaseNodeExtension, FromExtensionConfig, NodeHooks};
use base_tx_forwarding::{TxForwardingConfig, TxForwardingExtension};
use base_txpool_rpc::{
    SendRawTransactionValidityConfig, SendRawTransactionValidityExtension, TxPoolRpcConfig,
    TxPoolRpcExtension,
};
use base_txpool_tracing::{TxPoolExtension, TxpoolConfig};
use eyre::{Context, Result, eyre};
use reth_db::{ClientVersion, mdbx::DatabaseArguments};
use reth_node_builder::{Node, NodeBuilder};
use reth_provider::{StateProviderFactory, providers::BlockchainProvider};
use url::Url;

use super::{
    InProcessExecutionLaunch, InProcessExecutionNode, InProcessExecutionSettings,
    InProcessNodeRuntime,
};

/// Source for the chain spec used to start an in-process client node.
#[derive(Debug, Clone)]
pub enum ChainSpecSource {
    /// Parse the chain spec from L2 genesis JSON content.
    GenesisJson(Vec<u8>),
    /// Use a pre-built chain specification.
    Parsed(Arc<BaseChainSpec>),
}

/// Configuration for starting an in-process client node.
#[derive(Debug)]
pub struct InProcessClientConfig {
    /// Runtime sizing policy for the execution node.
    pub runtime: InProcessNodeRuntime,
    /// Chain specification source.
    pub chain_spec: ChainSpecSource,
    /// Existing caller-owned datadir. A temporary datadir is created when omitted.
    pub datadir: Option<PathBuf>,
    /// JWT secret for Engine API authentication.
    pub jwt_secret: JwtSecret,
    /// Builder HTTP RPC URL for rollup.sequencer.
    pub builder_rpc_url: String,
    /// Builder P2P enode for trusted-peers.
    pub builder_p2p_enode: String,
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
    /// Check the state root task's trie updates against a serial computation on every block,
    /// logging any difference.
    pub state_root_task_compare_updates: bool,
    /// Optional transaction forwarding configuration.
    /// When set, the client will forward transactions to builder RPC endpoints.
    pub tx_forwarding_config: Option<TxForwardingConfig>,
    /// Staged signature policy at local validity ingress before forwarding.
    pub validity_signature_mode: ValiditySignatureMode,
    /// Optional L1 upgrade signal configuration.
    ///
    /// When the mode applies at startup, the schedule is read from L1 and applied to the chain
    /// spec before the node starts, mirroring the standalone execution CLI. The runtime
    /// extension is installed for live polling (and, in runtime-admin mode, automatic
    /// re-application of observed L1 changes).
    pub upgrade_signal: Option<ExecutionUpgradeSignalConfig>,
    /// Additional node extensions installed after Base's built-in client extensions.
    ///
    /// Lets downstream consumers layer their own [`BaseNodeExtension`] — such as a custom RPC
    /// method — onto the standard in-process client wiring without forking this crate.
    pub extra_extensions: Vec<Box<dyn BaseNodeExtension>>,
}

/// In-process Base client node that syncs from a builder.
pub struct InProcessClient {
    node: InProcessExecutionNode,
    compare_updates: Option<Arc<dyn Fn(B256) -> Result<()> + Send + Sync>>,
    chain_spec: Arc<BaseChainSpec>,
}

impl std::fmt::Debug for InProcessClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessClient").field("node", &self.node).finish_non_exhaustive()
    }
}

impl InProcessClient {
    /// MDBX map size limit for a fresh client database.
    pub const TEST_DB_MAX_SIZE: usize = 100 * 1024 * 1024;

    /// Starts an in-process client node with the provided configuration.
    pub async fn start(config: InProcessClientConfig) -> Result<Self> {
        eyre::ensure!(
            config.upgrade_signal.is_none()
                || matches!(&config.chain_spec, ChainSpecSource::GenesisJson(_)),
            "upgrade_signal requires GenesisJson chain spec source"
        );

        let chain_spec = match &config.chain_spec {
            ChainSpecSource::Parsed(chain_spec) => Arc::clone(chain_spec),
            ChainSpecSource::GenesisJson(genesis_json) => {
                let genesis: alloy_genesis::Genesis = serde_json::from_slice(genesis_json)
                    .map_err(|e| eyre!("Failed to parse genesis JSON: {}", e))?;
                let mut chain_spec = BaseChainSpec::try_from_genesis(genesis)
                    .wrap_err("Invalid genesis chain spec")?;

                // Mirror the standalone execution CLI: apply the L1 upgrade signal schedule to
                // the chain spec before startup when the configured mode applies at startup.
                if let Some(signal_config) = &config.upgrade_signal
                    && signal_config.signal_config.mode.applies_at_startup()
                {
                    ExecutionUpgradeSignal::apply_initial_signal_to_chain_spec(
                        signal_config,
                        &mut chain_spec,
                    )
                    .await
                    .wrap_err("Failed to apply upgrade signal to client chain spec")?;
                }

                Arc::new(chain_spec)
            }
        };

        let mut launch = InProcessExecutionLaunch::new(InProcessExecutionSettings {
            role: "client",
            runtime: config.runtime,
            chain_spec: Arc::clone(&chain_spec),
            datadir: config.datadir.clone(),
            jwt_secret: config.jwt_secret,
            http_port: config.http_port,
            ws_port: config.ws_port,
            auth_port: config.auth_port,
            p2p_port: config.p2p_port,
            metrics_port: config.metrics_port,
            persistence_threshold: config.persistence_threshold,
            persistence_backpressure_threshold: config.persistence_backpressure_threshold,
        })?;
        let node_config = &mut launch.node_config;
        node_config.network.trusted_peers = vec![config.builder_p2p_enode.parse()?];
        node_config.rpc.auth_ipc = true;
        node_config.rpc.auth_ipc_path = Some(format!(
            "/tmp/reth_client_api_{}_{}_{:?}.ipc",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            std::process::id(),
            std::thread::current().id()
        ));

        let db = launch.open_database(
            DatabaseArguments::new(ClientVersion::default())
                .with_geometry_max_size(Some(Self::TEST_DB_MAX_SIZE)),
        )?;

        // Configure rollup args with sequencer URL
        let rollup_args =
            RollupArgs { sequencer: Some(config.builder_rpc_url.clone()), ..Default::default() };
        let base_node = BaseNode::new(rollup_args);

        let builder = NodeBuilder::new(launch.node_config.clone())
            .with_database(db)
            .with_launch_context(launch.runtime.clone())
            .with_types_and_provider::<BaseNode, BlockchainProvider<_>>()
            .with_components(base_node.components())
            .with_add_ons(base_node.add_ons())
            .on_component_initialized(move |_ctx| Ok(()));

        let mut extensions = Self::build_extensions(&config);
        extensions.extend(config.extra_extensions);
        let handle = extensions
            .into_iter()
            .fold(NodeHooks::new(), |b, ext| ext.apply(b))
            .apply_to(builder)
            .launch()
            .await?;

        let compare_updates = config.state_root_task_compare_updates.then(|| {
            let provider = handle.node.provider().clone();
            Arc::new(move |hash: B256| -> Result<()> {
                let state = provider.canonical_in_memory_state().state_by_hash(hash)
                    .ok_or_else(|| eyre!("missing executed block {hash} for trie comparison"))?;
                let block = state.block();
                let parent = provider.state_by_block_hash(state.parent_hash())?;
                let (root, updates) = parent.state_root_with_updates(block.hashed_state_ref().clone().into())?;
                let expected = block.recovered_block().header().state_root;
                let updates_match = &updates.into_sorted() == block.trie_updates_ref();
                if root != expected || !updates_match {
                    tracing::warn!(%hash, %root, %expected, updates_match, "serial trie comparison mismatch");
                }
                Ok(())
            }) as Arc<dyn Fn(B256) -> Result<()> + Send + Sync>
        });
        Ok(Self { node: launch.finish(handle)?, chain_spec, compare_updates })
    }

    /// Check the executed block before forkchoice can persist and evict it.
    pub async fn compare_trie_updates(&self, hash: B256) -> Result<()> {
        if let Some(compare) = self.compare_updates.clone() {
            tokio::task::spawn_blocking(move || compare(hash)).await??;
        }
        Ok(())
    }

    /// Returns the chain spec the node was started with, including any upgrade signal
    /// schedule applied at startup.
    pub const fn chain_spec(&self) -> &Arc<BaseChainSpec> {
        &self.chain_spec
    }

    /// Returns the HTTP RPC URL (`localhost:actual_port`).
    pub fn rpc_url(&self) -> Result<Url> {
        self.node.rpc_url()
    }

    /// Returns the WebSocket URL.
    pub fn ws_url(&self) -> Result<Url> {
        self.node.ws_url()
    }

    /// Returns the Engine API URL.
    pub fn engine_url(&self) -> Result<Url> {
        self.node.engine_url()
    }

    /// Returns the Prometheus metrics URL.
    pub fn metrics_url(&self) -> Result<Url> {
        self.node.metrics_url()
    }

    /// Returns the execution datadir used by this node.
    pub fn datadir(&self) -> &Path {
        self.node.datadir()
    }

    /// Requests graceful node shutdown before releasing the private runtime.
    pub async fn shutdown(self) -> Result<()> {
        self.node.shutdown().await
    }

    /// Builds the client node's built-in extensions.
    fn build_extensions(config: &InProcessClientConfig) -> Vec<Box<dyn BaseNodeExtension>> {
        let mut extensions: Vec<Box<dyn BaseNodeExtension>> = Vec::new();

        // TxPool RPC extension (management + status APIs)
        let txpool_rpc_config =
            TxPoolRpcConfig { sequencer_rpc: Some(config.builder_rpc_url.clone()) };
        extensions.push(Box::new(TxPoolRpcExtension::from_config(txpool_rpc_config)));

        // TxPool tracing extension (tracing disabled for client)
        let txpool_config =
            TxpoolConfig { tracing_enabled: false, transaction_event_node_role: None };
        extensions.push(Box::new(TxPoolExtension::new(txpool_config)));

        // TxForwarding extension (optional - forwards txs to builder RPC)
        if let Some(ref tx_fwd_config) = config.tx_forwarding_config {
            if tx_fwd_config.enabled && !tx_fwd_config.builder_urls.is_empty() {
                extensions.push(Box::new(SendRawTransactionValidityExtension::from_config(
                    SendRawTransactionValidityConfig {
                        validity_signature_mode: config.validity_signature_mode,
                        ..Default::default()
                    },
                )));
            }
            extensions.push(Box::new(TxForwardingExtension::from_config(tx_fwd_config.clone())));
        }

        // Upgrade signal runtime extension (optional - live L1 schedule polling)
        if let Some(ref signal_config) = config.upgrade_signal {
            extensions.push(Box::new(ExecutionUpgradeSignalRuntimeExtension::from_config(
                signal_config.clone(),
            )));
        }

        extensions
    }
}
