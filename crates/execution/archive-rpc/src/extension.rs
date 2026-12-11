//! Backend-agnostic node extension wiring archive-backed `eth_` reads and the optional read-only
//! export server for the standalone writer sidecar.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use base_archive::{ArchiveError, NodeState};
use base_execution_base_tx_rpc::TxBaseEthApiExt;
use base_execution_evm::BaseEvmConfig;
#[cfg(feature = "exoware")]
use base_exoware_archive::ExportServer;
use base_node_runner::{BaseNodeExtension, FromExtensionConfig, NodeHooks};
use jsonrpsee::Methods;
use lru::LruCache;
use reth_chainspec::ChainSpecProvider;
#[cfg(feature = "exoware")]
use reth_chainspec::EthChainSpec;
use reth_rpc_eth_api::{QueryLimits, helpers::LoadFee};
use reth_storage_api::{BlockNumReader, DatabaseProviderFactory};
use tokio::sync::Semaphore;
use tracing::info;
#[cfg(feature = "exoware")]
use tracing::{error, warn};

use crate::{
    ArchiveArgs, ArchiveBackend, ArchiveConverter, ArchiveEth, ArchiveEthApiServer,
    ArchiveExecutor, ArchiveHistory, DEFAULT_MAX_SPECULATIVE_KEYS, FeeHistoryLimits, LOG_FILTERS,
    LocalRetention, NEGATIVE_TX_HASH_CAPACITY, NEGATIVE_TX_HASH_TTL, NegativeTxCache,
    ProviderSource, RetentionCache,
};
#[cfg(feature = "exoware")]
use crate::{ExportServerArgs, ExportSource};

/// How long a retention read is reused and a failed reader open fails fast.
pub const RETENTION_TTL: Duration = Duration::from_secs(2);

/// Replaces the node's historical block, transaction, receipt, log, fee-history, and state reads
/// with local-first, archive-on-prune handlers backed by any [`ArchiveBackend`], and optionally
/// exposes a bounded read-only HTTP/2 export server (`--archive.export-server.listen`) for a
/// standalone archive writer sidecar.
///
/// Must be installed after `TxBaseRpcExtension` because it re-registers `eth_getTransactionCount`
/// and delegates local calls and non-zero `nonce_key` calls to `TxBaseEthApiExt`.
#[derive(Debug)]
pub struct ArchiveExtension {
    /// Selected archive backend, or an error if multiple backends were configured simultaneously.
    pub backend: Result<Option<Arc<dyn ArchiveBackend>>, ArchiveError>,
    /// Optional read-only export server serving finalized blocks and changesets to a standalone
    /// writer sidecar.
    #[cfg(feature = "exoware")]
    pub export_server: ExportServerArgs,
}

impl ArchiveExtension {
    /// Creates an extension bound directly to `backend`.
    pub fn with_backend(backend: Arc<dyn ArchiveBackend>) -> Self {
        Self {
            backend: Ok(Some(backend)),
            #[cfg(feature = "exoware")]
            export_server: ExportServerArgs::default(),
        }
    }

    /// Returns the subset of `replacement` whose method names are already present in `existing`,
    /// so archive overrides never expose methods on transports where those methods were not
    /// enabled.
    pub fn present_methods(existing: &Methods, replacement: &Methods) -> Methods {
        let mut filtered = Methods::new();
        for name in replacement.method_names() {
            if existing.method(name).is_some()
                && let Some(callback) = replacement.method(name).cloned()
            {
                let _ = filtered.verify_and_insert(name, callback);
            }
        }
        filtered
    }

    /// Installs the archive-backed `eth_` overrides and pruned-history execution hook on `hooks`.
    pub fn install_rpc(backend: Arc<dyn ArchiveBackend>, hooks: NodeHooks) -> NodeHooks {
        let retention = backend.retention();
        hooks.add_rpc_module(move |ctx| {
            let provider = ctx.provider().clone();
            let prune_modes = provider.database_provider_ro()?.prune_modes_ref().clone();
            let head = provider.best_block_number()?;
            retention.validate(&prune_modes, head)?;
            let lookup_pruning = prune_modes.transaction_lookup.is_some()
                || LocalRetention::read(&provider).tx_lookup_pruned.is_some();
            let chain_spec = provider.chain_spec();
            let node: Arc<dyn NodeState> = Arc::new(ProviderSource::new(provider.clone()));
            let archive = backend.build_reader(node, Arc::clone(&chain_spec), RETENTION_TTL)?;
            let executor = Arc::new(ArchiveExecutor::new()?);
            let negative_tx_hashes =
                Arc::new(NegativeTxCache::new(NEGATIVE_TX_HASH_CAPACITY, NEGATIVE_TX_HASH_TTL));
            let local_eth = ctx.registry.eth_api().clone();
            let speculation = backend.speculation();
            local_eth
                .set_pruned_history(Arc::new(ArchiveHistory {
                    archive: Arc::clone(&archive),
                    provider: provider.clone(),
                    converter: ArchiveConverter::new(Arc::clone(&chain_spec)),
                    retention: RetentionCache::new(RETENTION_TTL),
                    executor,
                    budgets: backend.execution_budgets(),
                    negative_tx_hashes: Arc::clone(&negative_tx_hashes),
                    lookup_pruning,
                    speculative_passes: speculation.active_passes(),
                    speculative_reads: Arc::new(Semaphore::new(speculation.reads)),
                    speculative_queue: Arc::new(Semaphore::new(speculation.queue_capacity())),
                    speculative_runners: Arc::new(Semaphore::new(speculation.reads)),
                    speculative_max_keys: DEFAULT_MAX_SPECULATIVE_KEYS,
                    evm_config: BaseEvmConfig::base(Arc::clone(&chain_spec)),
                }))
                .map_err(|_| eyre::eyre!("pruned history hook already installed"))?;
            info!(backend = backend.name(), "starting archive-backed eth RPC");
            let rpc = &ctx.config().rpc;
            let limits = QueryLimits {
                max_blocks_per_filter: Some(rpc.rpc_max_blocks_per_filter.unwrap_or_max()),
                max_logs_per_response: Some(rpc.rpc_max_logs_per_response.unwrap_or_max() as usize),
            };
            let local_eth_data = local_eth.without_pruned_history();
            let oracle = LoadFee::gas_oracle(&local_eth).config();
            let fee_history_limits = FeeHistoryLimits {
                max_block_history: oracle.max_block_history,
                max_reward_percentile_count: oracle.max_reward_percentile_count,
            };
            let api = ArchiveEth {
                eth: local_eth_data.clone(),
                filter: ctx.registry.eth_handlers().filter.clone(),
                base_tx: TxBaseEthApiExt::new(local_eth_data),
                provider,
                archive,
                converter: ArchiveConverter::new(chain_spec),
                limits,
                fee_history_limits,
                lookup_pruning,
                retention: RetentionCache::new(RETENTION_TTL),
                pool: Arc::new(ctx.pool().clone()),
                log_filters: Mutex::new(LruCache::new(LOG_FILTERS)),
                negative_tx_hashes,
            };
            let replacement: Methods = api.into_rpc().into();
            if let Some(existing) = ctx.modules.http_methods(|_| true) {
                ctx.modules.replace_http(Self::present_methods(&existing, &replacement))?;
            }
            if let Some(existing) = ctx.modules.ws_methods(|_| true) {
                ctx.modules.replace_ws(Self::present_methods(&existing, &replacement))?;
            }
            if let Some(existing) = ctx.modules.ipc_methods(|_| true) {
                ctx.modules.replace_ipc(Self::present_methods(&existing, &replacement))?;
            }
            Ok(())
        })
    }

    /// Installs the read-only HTTP/2 export server on `hooks` when
    /// `--archive.export-server.listen` is configured.
    #[cfg(feature = "exoware")]
    pub fn install_export_server(export_server: ExportServerArgs, hooks: NodeHooks) -> NodeHooks {
        let Some(listen) = export_server.archive_export_server_listen else {
            return hooks;
        };
        hooks.add_node_started_hook(move |node| {
            let provider = node.provider.clone();
            let head = provider.best_block_number()?;
            export_server.validate_pruning(provider.database_provider_ro()?.prune_modes_ref(), head)?;
            let auth_token = export_server.resolve_auth_token()?;
            export_server.validate_bind_auth(listen, auth_token.as_ref())?;
            let auth_enabled = auth_token.is_some();
            if !listen.ip().is_loopback() && !auth_enabled {
                warn!(
                    listen = %listen,
                    "starting unauthenticated archive export server on non-loopback address because --archive.export-server.allow-unauthenticated was set"
                );
            }
            let source = Arc::new(ExportSource::new(provider.clone())?);
            let chain_spec = provider.chain_spec();
            let chain_id = chain_spec.chain().id();
            let genesis_hash = chain_spec.genesis_hash();
            let std_listener = std::net::TcpListener::bind(listen)?;
            std_listener.set_nonblocking(true)?;
            let listener = tokio::net::TcpListener::from_std(std_listener)?;
            let bound = listener.local_addr()?;
            let config = export_server.server_config(bound, auth_token);
            let server = ExportServer::new(source, chain_id, genesis_hash, config);
            info!(
                listen = %bound,
                chain_id,
                auth_enabled,
                "starting read-only archive export server"
            );
            node.task_executor.spawn_with_graceful_shutdown_signal(move |shutdown| async move {
                let (guard_tx, guard_rx) = tokio::sync::oneshot::channel();
                let result = server
                    .serve(listener, async move {
                        let _ = guard_tx.send(shutdown.await);
                    })
                    .await;
                drop(guard_rx);
                match result {
                    Ok(()) => info!("read-only archive export server stopped on shutdown"),
                    Err(err) => error!(error = %err, "read-only archive export server failed"),
                }
            });
            Ok(())
        })
    }
}

impl BaseNodeExtension for ArchiveExtension {
    fn apply(self: Box<Self>, mut hooks: NodeHooks) -> NodeHooks {
        #[cfg(feature = "exoware")]
        let export_server = self.export_server;
        match self.backend {
            Ok(Some(backend)) => hooks = Self::install_rpc(backend, hooks),
            Ok(None) => {}
            Err(err) => return hooks.add_rpc_module(move |_| Err(eyre::eyre!(err))),
        }
        #[cfg(feature = "exoware")]
        {
            hooks = Self::install_export_server(export_server, hooks);
        }
        hooks
    }
}

impl FromExtensionConfig for ArchiveExtension {
    type Config = ArchiveArgs;

    fn from_config(args: Self::Config) -> Self {
        Self {
            backend: args.backend(),
            #[cfg(feature = "exoware")]
            export_server: args.export_server,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use alloy_consensus::Header;
    use alloy_primitives::{Address, B256, Bytes, U256};
    use async_trait::async_trait;
    use base_archive::{
        AccountInfo, ArchiveStateSession, ArchivedBlock, ArchivedLog, BlockBody, HashLookup,
        HistoryReader, LogFilter,
    };
    use base_common_consensus::BaseReceipt;
    use base_execution_chainspec::BaseChainSpec;
    use jsonrpsee::RpcModule;

    use super::*;
    use crate::RetentionRequirements;

    #[derive(Debug)]
    struct StubReader;

    #[async_trait]
    impl HistoryReader for StubReader {
        async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError> {
            Err(ArchiveError::NotArchived { block: number, highest: None })
        }

        async fn blocks_with_receipts(
            &self,
            from: u64,
            _to: u64,
        ) -> Result<Vec<(Header, BlockBody, Vec<BaseReceipt>)>, ArchiveError> {
            Err(ArchiveError::NotArchived { block: from, highest: None })
        }

        async fn transaction_by_hash(&self, _hash: B256) -> HashLookup<(ArchivedBlock, usize)> {
            HashLookup::Miss
        }

        async fn logs(
            &self,
            _filter: &LogFilter,
            _max_logs: Option<usize>,
        ) -> Result<Vec<ArchivedLog>, ArchiveError> {
            Ok(Vec::new())
        }

        async fn account_at(
            &self,
            _address: Address,
            _block: u64,
        ) -> Result<Option<AccountInfo>, ArchiveError> {
            Ok(None)
        }

        async fn storage_at(
            &self,
            _address: Address,
            _key: B256,
            _block: u64,
        ) -> Result<U256, ArchiveError> {
            Ok(U256::ZERO)
        }

        async fn code_at(&self, _address: Address, _block: u64) -> Result<Bytes, ArchiveError> {
            Ok(Bytes::new())
        }

        async fn open_state(
            &self,
            number: u64,
            _hash: B256,
            _deadline: Instant,
        ) -> Result<Arc<dyn ArchiveStateSession>, ArchiveError> {
            Err(ArchiveError::NotArchived { block: number, highest: None })
        }
    }

    #[derive(Debug)]
    struct StubBackend;

    impl ArchiveBackend for StubBackend {
        fn name(&self) -> &'static str {
            "stub"
        }

        fn retention(&self) -> RetentionRequirements {
            RetentionRequirements { required_blocks: 64 }
        }

        fn build_reader(
            &self,
            _node: Arc<dyn NodeState>,
            _chain_spec: Arc<BaseChainSpec>,
            _retry_after: Duration,
        ) -> eyre::Result<Arc<dyn HistoryReader>> {
            Ok(Arc::new(StubReader))
        }
    }

    #[test]
    fn with_backend_accepts_custom_backend_without_exoware_feature() {
        let ext = ArchiveExtension::with_backend(Arc::new(StubBackend));
        assert!(ext.backend.expect("ok").is_some());
    }

    #[tokio::test]
    async fn present_methods_filters_to_methods_already_on_transport() {
        let mut http = RpcModule::new(());
        http.register_method("net_version", |_, _, _| "1").expect("register net_version");
        let http_methods: Methods = http.into();

        let mut ws = RpcModule::new(());
        ws.register_method("net_version", |_, _, _| "1").expect("register net_version");
        ws.register_method("eth_getBlockByNumber", |_, _, _| "local")
            .expect("register eth_getBlockByNumber");
        let ws_methods: Methods = ws.into();

        let mut replacement = RpcModule::new(());
        replacement
            .register_method("eth_getBlockByNumber", |_, _, _| "archive")
            .expect("register replacement block");
        replacement
            .register_method("eth_newFilter", |_, _, _| "archive-filter")
            .expect("register replacement filter");
        let replacement: Methods = replacement.into();

        let for_http = ArchiveExtension::present_methods(&http_methods, &replacement);
        assert_eq!(
            for_http.method_names().count(),
            0,
            "HTTP without eth must receive zero archive methods"
        );

        let for_ws = ArchiveExtension::present_methods(&ws_methods, &replacement);
        assert!(
            for_ws.method("eth_getBlockByNumber").is_some(),
            "WS with eth_getBlockByNumber must receive its archive replacement"
        );
        assert!(
            for_ws.method("eth_newFilter").is_none(),
            "WS without eth_newFilter must not gain eth_newFilter"
        );
        let replaced = for_ws
            .call::<_, String>("eth_getBlockByNumber", jsonrpsee::core::EmptyServerParams::new())
            .await
            .expect("replaced method succeeds");
        assert_eq!(replaced, "archive");
    }
}
