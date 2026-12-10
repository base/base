//! Backend-agnostic node extension wiring archive-backed `eth_` reads and optional live export
//! with `ExEx` prune hold.

use std::{
    convert::Infallible,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use alloy_eips::BlockNumHash;
use base_archive::{
    ArchiveError, ArchiveMetrics, BlockSource, ExportPreflight, HistoryExporter, NodeState,
};
use base_execution_base_tx_rpc::TxBaseEthApiExt;
use base_execution_evm::BaseEvmConfig;
#[cfg(feature = "exoware")]
use base_exoware_archive::ExportServer;
use base_node_runner::{BaseNodeExtension, FromExtensionConfig, NodeHooks};
use jsonrpsee::Methods;
use lru::LruCache;
use reth_chainspec::{ChainSpecProvider, EthChainSpec};
use reth_provider::StaticFileProviderFactory;
use reth_rpc_eth_api::{QueryLimits, helpers::LoadFee};
use reth_storage_api::DatabaseProviderFactory;
use tokio::sync::{Semaphore, watch};
#[cfg(feature = "exoware")]
use tracing::warn;
use tracing::{error, info};

use crate::{
    ArchiveArgs, ArchiveBackend, ArchiveConverter, ArchiveEth, ArchiveEthApiServer, ArchiveExEx,
    ArchiveExecutor, ArchiveHistory, ArchiveProvider, DEFAULT_MAX_SPECULATIVE_KEYS,
    FeeHistoryLimits, LOG_FILTERS, LocalRetention, NEGATIVE_TX_HASH_CAPACITY, NEGATIVE_TX_HASH_TTL,
    NegativeTxCache, ProviderSource, RetentionCache,
};
#[cfg(feature = "exoware")]
use crate::{ExportServerArgs, ExportSource};

/// How long a retention read is reused and a failed reader open fails fast.
pub const RETENTION_TTL: Duration = Duration::from_secs(2);

/// Replaces the node's historical block, transaction, receipt, log, fee-history, and state reads
/// with local-first, archive-on-prune handlers backed by any [`ArchiveBackend`], optionally runs
/// that backend's live exporter with an `ExEx` prune hold, and optionally exposes a bounded
/// read-only HTTP/2 export server (`--archive.export-server.listen`) for a standalone archive
/// writer sidecar.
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

    /// Runs `exporter` until `shutdown`, releasing each anchored archive head on `hold`.
    pub async fn export<P>(
        exporter: Box<dyn HistoryExporter>,
        provider: P,
        hold: watch::Sender<Option<BlockNumHash>>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), ArchiveError>
    where
        P: ArchiveProvider + DatabaseProviderFactory + StaticFileProviderFactory,
    {
        let source = Arc::new(ProviderSource::for_export(provider)?);
        let preflight_source = Arc::clone(&source);
        let preflight: ExportPreflight =
            Box::new(move |next| Self::preflight(preflight_source.as_ref(), next));
        let (archived_tx, archived_rx) = watch::channel(None);
        let block_source: Arc<dyn BlockSource> = Arc::clone(&source) as Arc<dyn BlockSource>;
        tokio::select! {
            result = exporter.run(block_source, preflight, archived_tx, Box::pin(shutdown)) => result,
            never = Self::release(archived_rx, source.as_ref(), &hold) => match never {},
        }
    }

    /// Fails with [`ArchiveError::ExportGap`] unless the node holds bodies, receipts, and both
    /// changeset families starting at `next`.
    pub fn preflight<P>(source: &ProviderSource<P>, next: u64) -> Result<(), ArchiveError>
    where
        P: ArchiveProvider + StaticFileProviderFactory,
    {
        if let Some((family, earliest)) = source.export_availability()?.first_missing(next) {
            return Err(ArchiveError::ExportGap { block: next, family, earliest });
        }
        Ok(())
    }

    /// Releases on `hold` every durable highest marker emitted on `archived` whose anchor block
    /// the node can verify, retrying transient anchor verification failures with bounded backoff.
    pub async fn release<P: ArchiveProvider>(
        mut archived: watch::Receiver<Option<BlockNumHash>>,
        source: &ProviderSource<P>,
        hold: &watch::Sender<Option<BlockNumHash>>,
    ) -> Infallible {
        let mut failures = 0u32;
        loop {
            let candidate = *archived.borrow_and_update();
            let mut retry_delay = None;
            if let Some(candidate) = candidate
                && hold.borrow().is_none_or(|held| held.number < candidate.number)
            {
                match source.verify_anchor(candidate).await {
                    Ok(()) => {
                        failures = 0;
                        info!(block = candidate.number, "archive head released to pruner");
                        hold.send_replace(Some(candidate));
                    }
                    Err(err) => {
                        failures = failures.saturating_add(1);
                        let delay = Duration::from_secs(1u64 << failures.min(5));
                        error!(
                            block = candidate.number,
                            failures,
                            retry_in = ?delay,
                            error = %err,
                            "node cannot anchor archive head; pruning remains held"
                        );
                        retry_delay = Some(delay);
                    }
                }
            }
            match retry_delay {
                Some(delay) => {
                    tokio::select! {
                        changed = archived.changed() => {
                            if changed.is_err() {
                                return std::future::pending().await;
                            }
                        }
                        () = tokio::time::sleep(delay) => {}
                    }
                }
                None => {
                    if archived.changed().await.is_err() {
                        return std::future::pending().await;
                    }
                }
            }
        }
    }
}

impl BaseNodeExtension for ArchiveExtension {
    fn apply(self: Box<Self>, mut hooks: NodeHooks) -> NodeHooks {
        #[cfg(feature = "exoware")]
        let export_server = self.export_server;
        #[cfg(feature = "exoware")]
        let mut in_process_export = false;
        match self.backend {
            Ok(Some(backend)) => {
                let retention = backend.retention();
                #[cfg(feature = "exoware")]
                {
                    in_process_export = retention.export;
                }
                let rpc_backend = Arc::clone(&backend);
                hooks = hooks.add_rpc_module(move |ctx| {
                    let provider = ctx.provider().clone();
                    let prune_modes = provider.database_provider_ro()?.prune_modes_ref().clone();
                    retention.validate(&prune_modes, ctx.config().pruning.minimum_distance)?;
                    let lookup_pruning = prune_modes.transaction_lookup.is_some()
                        || LocalRetention::read(&provider).tx_lookup_pruned.is_some();
                    let chain_spec = provider.chain_spec();
                    let node: Arc<dyn NodeState> = Arc::new(ProviderSource::new(provider.clone()));
                    let archive =
                        rpc_backend.build_reader(node, Arc::clone(&chain_spec), RETENTION_TTL)?;
                    let executor = Arc::new(ArchiveExecutor::new()?);
                    let negative_tx_hashes = Arc::new(NegativeTxCache::new(
                        NEGATIVE_TX_HASH_CAPACITY,
                        NEGATIVE_TX_HASH_TTL,
                    ));
                    let local_eth = ctx.registry.eth_api().clone();
                    let speculation = rpc_backend.speculation();
                    local_eth
                        .set_pruned_history(Arc::new(ArchiveHistory {
                            archive: Arc::clone(&archive),
                            provider: provider.clone(),
                            converter: ArchiveConverter::new(Arc::clone(&chain_spec)),
                            retention: RetentionCache::new(RETENTION_TTL),
                            executor,
                            budgets: rpc_backend.execution_budgets(),
                            negative_tx_hashes: Arc::clone(&negative_tx_hashes),
                            lookup_pruning,
                            speculative_passes: speculation.active_passes(),
                            speculative_reads: Arc::new(Semaphore::new(speculation.reads)),
                            speculative_queue: Arc::new(Semaphore::new(
                                speculation.queue_capacity(),
                            )),
                            speculative_runners: Arc::new(Semaphore::new(speculation.reads)),
                            speculative_max_keys: DEFAULT_MAX_SPECULATIVE_KEYS,
                            evm_config: BaseEvmConfig::base(Arc::clone(&chain_spec)),
                        }))
                        .map_err(|_| eyre::eyre!("pruned history hook already installed"))?;
                    info!(backend = rpc_backend.name(), "starting archive-backed eth RPC");
                    let rpc = &ctx.config().rpc;
                    let limits = QueryLimits {
                        max_blocks_per_filter: Some(rpc.rpc_max_blocks_per_filter.unwrap_or_max()),
                        max_logs_per_response: Some(
                            rpc.rpc_max_logs_per_response.unwrap_or_max() as usize
                        ),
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
                });
                if retention.export {
                    let (hold, released) = watch::channel(None);
                    let alert_after = retention.required_blocks;
                    let export_backend = Arc::clone(&backend);
                    hooks = hooks
                        .install_exex(backend.exex_id(), move |ctx| async move {
                            let genesis = BlockNumHash::new(0, ctx.config.chain.genesis_hash());
                            let exex = ArchiveExEx { released, genesis, alert_after };
                            Ok(exex.run(ctx.notifications, ctx.events))
                        })
                        .add_node_started_hook(move |node| {
                            let provider = node.provider.clone();
                            let chain_spec = provider.chain_spec();
                            let exporter =
                                export_backend.build_exporter(chain_spec)?.ok_or_else(|| {
                                    eyre::eyre!(
                                        "archive backend '{}' reported export = true without providing an exporter",
                                        export_backend.name()
                                    )
                                })?;
                            node.task_executor.spawn_with_graceful_shutdown_signal(
                                move |shutdown| async move {
                                    let (guard_tx, guard_rx) = tokio::sync::oneshot::channel();
                                    ArchiveMetrics::exporter_running().set(1.0);
                                    let result = Self::export(exporter, provider, hold, async move {
                                        let _ = guard_tx.send(shutdown.await);
                                    })
                                    .await;
                                    drop(guard_rx);
                                    ArchiveMetrics::exporter_running().set(0.0);
                                    match result {
                                        Ok(()) => info!("archive exporter stopped on shutdown"),
                                        Err(err) => {
                                            error!(
                                                error = %err,
                                                "archive exporter halted on terminal error; pruning and ExEx WAL remain held until restart"
                                            );
                                        }
                                    }
                                },
                            );
                            Ok(())
                        });
                }
            }
            Ok(None) => {}
            Err(err) => {
                return hooks.add_rpc_module(move |_| Err(eyre::eyre!(err)));
            }
        }
        #[cfg(feature = "exoware")]
        if let Some(listen) = export_server.archive_export_server_listen {
            hooks = hooks.add_node_started_hook(move |node| {
                let provider = node.provider.clone();
                export_server
                    .validate_pruning(provider.database_provider_ro()?.prune_modes_ref())?;
                if in_process_export {
                    warn!(
                        "both --archive.exoware.export and --archive.export-server.listen are enabled; prefer the standalone writer sidecar to avoid duplicate writes"
                    );
                }
                let auth_token = export_server.resolve_auth_token()?;
                export_server.validate_bind_auth(listen, auth_token.as_deref())?;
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
                node.task_executor.spawn_with_graceful_shutdown_signal(
                    move |shutdown| async move {
                        let (guard_tx, guard_rx) = tokio::sync::oneshot::channel();
                        let result = server
                            .serve(listener, async move {
                                let _ = guard_tx.send(shutdown.await);
                            })
                            .await;
                        drop(guard_rx);
                        match result {
                            Ok(()) => {
                                info!("read-only archive export server stopped on shutdown")
                            }
                            Err(err) => {
                                error!(error = %err, "read-only archive export server failed");
                            }
                        }
                    },
                );
                Ok(())
            });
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
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Instant,
    };

    use alloy_consensus::Header;
    use alloy_primitives::{Address, B256, Bytes, U256};
    use async_trait::async_trait;
    use base_archive::{
        AccountInfo, ArchiveStateSession, ArchivedBlock, ArchivedLog, BlockBody, HashLookup,
        HistoryReader, LogFilter,
    };
    use base_common_consensus::BaseReceipt;
    use base_execution_chainspec::BaseChainSpec;
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use futures::future::BoxFuture;
    use jsonrpsee::RpcModule;
    use reth_provider::{
        providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
    };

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
    struct StubExporter {
        anchor: BlockNumHash,
        preflight_called: Arc<AtomicBool>,
    }

    #[async_trait]
    impl HistoryExporter for StubExporter {
        async fn run(
            self: Box<Self>,
            _source: Arc<dyn BlockSource>,
            preflight: ExportPreflight,
            archived: watch::Sender<Option<BlockNumHash>>,
            shutdown: BoxFuture<'static, ()>,
        ) -> Result<(), ArchiveError> {
            preflight(0)?;
            self.preflight_called.store(true, Ordering::SeqCst);
            archived.send_replace(Some(self.anchor));
            shutdown.await;
            Ok(())
        }
    }

    #[derive(Debug)]
    struct StubBackend;

    impl ArchiveBackend for StubBackend {
        fn name(&self) -> &'static str {
            "stub"
        }

        fn retention(&self) -> RetentionRequirements {
            RetentionRequirements { export: false, required_blocks: 64 }
        }

        fn build_reader(
            &self,
            _node: Arc<dyn NodeState>,
            _chain_spec: Arc<BaseChainSpec>,
            _retry_after: Duration,
        ) -> eyre::Result<Arc<dyn HistoryReader>> {
            Ok(Arc::new(StubReader))
        }

        fn build_exporter(
            &self,
            _chain_spec: Arc<BaseChainSpec>,
        ) -> eyre::Result<Option<Box<dyn HistoryExporter>>> {
            Ok(None)
        }
    }

    /// Proves that `ArchiveExtension` and its exporter/prune-release loop work over any
    /// `ArchiveBackend` / `HistoryExporter` with zero storage-specific features enabled.
    #[tokio::test(flavor = "multi_thread")]
    async fn custom_backend_exports_and_releases_verified_anchor() {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory =
            create_test_provider_factory_with_node_types::<BaseNode>(Arc::clone(&chain_spec));
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        let provider = BlockchainProvider::new(factory).expect("provider");
        let genesis = BlockNumHash::new(0, chain_spec.genesis_hash());

        let preflight_called = Arc::new(AtomicBool::new(false));
        let exporter = Box::new(StubExporter {
            anchor: genesis,
            preflight_called: Arc::clone(&preflight_called),
        });
        let (hold_tx, mut hold_rx) = watch::channel(None);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();

        let task = tokio::spawn(async move {
            ArchiveExtension::export(exporter, provider, hold_tx, async move {
                let _ = stop_rx.await;
            })
            .await
        });

        hold_rx.changed().await.expect("anchor released");
        assert_eq!(*hold_rx.borrow(), Some(genesis));
        assert!(preflight_called.load(Ordering::SeqCst));
        let _ = stop_tx.send(());
        task.await.expect("join").expect("clean shutdown");

        // Backend-agnostic extension accepts any `ArchiveBackend` directly.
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
