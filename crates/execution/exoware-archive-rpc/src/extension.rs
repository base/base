//! Node extension behind `--archive.exoware.url`: the archive-backed `eth_` reads and, with
//! `--archive.exoware.export`, the segment exporter.

use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

use alloy_eips::BlockNumHash;
use base_execution_base_tx_rpc::TxBaseEthApiExt;
use base_execution_evm::BaseEvmConfig;
use base_exoware_archive::{
    ArchiveError, ArchiveMetrics, ArchiveStore, BlockSource, BlockVerifier, ExowareArchive,
    ExowareStore, ProvisionOutcome, ReaderLimits, SegmentPublisher,
};
use base_node_runner::{BaseNodeExtension, FromExtensionConfig, NodeHooks};
use lru::LruCache;
use reth_chainspec::{ChainSpecProvider, EthChainSpec};
use reth_provider::{StaticFileProviderFactory, StaticFileSegment};
use reth_rpc_eth_api::QueryLimits;
use reth_storage_api::DatabaseProviderFactory;
use tokio::sync::{OnceCell, Semaphore, watch};
use tracing::{error, info, warn};

use crate::{
    ArchiveConverter, ArchiveEth, ArchiveEthApiServer, ArchiveExEx, ArchiveExecutor, ArchiveHandle,
    ArchiveProvider, ExowareArchiveArgs, ExowareHistory, LOG_FILTERS, ProviderSource,
    RECENT_BLOCKS, RetentionCache,
};

/// How long a retention read is reused and a failed reader open fails fast.
pub const RETENTION_TTL: Duration = Duration::from_secs(2);

/// Replaces the node's block, transaction, receipt, log and state reads with local-first,
/// archive-on-prune versions, and runs the exporter when asked to.
///
/// It re-registers `eth_getTransactionCount` and serves every local call (and every non-zero
/// `nonce_key`) through the Base transaction override, so it must be installed after
/// `TxBaseRpcExtension`.
#[derive(Debug)]
pub struct ExowareArchiveExtension {
    /// Arguments; an unset url leaves the node unchanged.
    pub args: ExowareArchiveArgs,
}

impl ExowareArchiveExtension {
    /// Opens the configured namespace.
    pub fn store(args: &ExowareArchiveArgs, url: &str) -> eyre::Result<Arc<ExowareStore>> {
        Ok(Arc::new(ExowareStore::connect_with(
            url,
            &args.archive_exoware_namespace,
            args.archive_exoware_timeout,
            args.archive_exoware_connections,
        )?))
    }

    /// Runs the exporter until `shutdown`: provisions the config row when asked, opens the
    /// publisher (which requires the row to match), checks that the node still holds its next
    /// block ([`Self::preflight`]) and publishes finalized segments. Shutdown is checked before
    /// provisioning, raced against every store call while opening, and inside every publication
    /// round (see `SegmentPublisher::run_until`).
    ///
    /// After the preflight, each durable highest marker whose last block the node can anchor
    /// (see [`ProviderSource::verify_anchor`]) is released on `hold`, which the archive `ExEx`
    /// reports as its finished height. A store outage or a halted exporter leaves `hold` where
    /// it is, so pruning waits. The chain identity is the verifier's chain spec.
    pub async fn export<P>(
        store: Arc<ExowareStore>,
        provider: P,
        verifier: BlockVerifier,
        args: ExowareArchiveArgs,
        hold: watch::Sender<Option<BlockNumHash>>,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), ArchiveError>
    where
        P: ArchiveProvider + DatabaseProviderFactory + StaticFileProviderFactory,
    {
        let chain_spec = &verifier.chain_spec;
        let config = args.archive_config(chain_spec.chain().id(), chain_spec.genesis_hash())?;
        let source = Arc::new(ProviderSource::for_export(provider)?);
        let options = args.publisher_options();
        tokio::pin!(shutdown);
        let mut failures = 0;
        let publisher = loop {
            let opened = tokio::select! {
                // Checked first: a signaled exporter does not provision or open.
                biased;
                () = &mut shutdown => return Ok(()),
                opened = async {
                let archive = ExowareArchive::new(Arc::clone(&store));
                if args.archive_exoware_provision {
                    match archive.provision(&config).await? {
                        ProvisionOutcome::Created => info!(config = %config, "created archive config row"),
                        ProvisionOutcome::AlreadyProvisioned => {
                            info!(config = %config, "archive config row already provisioned")
                        }
                    }
                }
                let publisher = SegmentPublisher::open(
                    archive,
                    Arc::clone(&source),
                    verifier.clone(),
                    config,
                    options,
                )
                .await?;
                let next = config.first_block(publisher.next_segment().await?);
                Self::preflight(&source, next).await?;
                Ok(publisher)
            } => opened,
            };
            match opened {
                Ok(publisher) => break publisher,
                // An unreachable store, or a config row the provisioning node has not written
                // yet (a normal rollout race), is retried; a config mismatch stays terminal.
                Err(err @ (ArchiveError::Store { .. } | ArchiveError::ConfigMissing)) => {
                    failures += 1;
                    warn!(error = %err, failures, "archive store not ready; exporter retries");
                    tokio::select! {
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(options.backoff(failures)) => {}
                    }
                }
                Err(err) => return Err(err),
            }
        };
        info!(config = %publisher.config, "archive exporter started");
        tokio::select! {
            result = publisher.run_until(shutdown) => result,
            never = Self::release(&publisher, &source, &hold) => match never {},
        }
    }

    /// Fails with [`ArchiveError::ExportGap`] unless the node holds every family the exporter
    /// reads at its next block `next`: bodies, receipts, account and storage changesets (from
    /// the prune checkpoints, a changeset checkpoint counting one block past it as possibly
    /// partial), and the changeset static files. Senders are recovered when missing.
    pub async fn preflight<P>(source: &ProviderSource<P>, next: u64) -> Result<(), ArchiveError>
    where
        P: ArchiveProvider + StaticFileProviderFactory,
    {
        let gap = |family, earliest| ArchiveError::ExportGap { block: next, family, earliest };
        let mut availability = source.availability()?;
        for changes in [&mut availability.account_changes, &mut availability.storage_changes] {
            if *changes > 0 {
                *changes = changes.saturating_add(1);
            }
        }
        if let Some((family, earliest)) = availability.first_missing(next) {
            return Err(gap(family, earliest));
        }
        let files = source.provider.static_file_provider();
        for (segment, family) in [
            (StaticFileSegment::AccountChangeSets, "account changesets"),
            (StaticFileSegment::StorageChangeSets, "storage changesets"),
        ] {
            if let Some(lowest) = files.get_lowest_range_start(segment)
                && lowest > next
            {
                return Err(gap(family, lowest));
            }
        }
        Ok(())
    }

    /// Releases on `hold` every durable highest marker of `publisher` whose last block the node
    /// can anchor; a marker it cannot anchor is logged and not released. Runs until dropped.
    pub async fn release<S: ArchiveStore, P: ArchiveProvider>(
        publisher: &SegmentPublisher<S, ProviderSource<P>>,
        source: &ProviderSource<P>,
        hold: &watch::Sender<Option<BlockNumHash>>,
    ) -> Infallible {
        let mut archived = publisher.archived.subscribe();
        loop {
            let candidate = *archived.borrow_and_update();
            if let Some(candidate) = candidate
                && hold.borrow().is_none_or(|held| held.number < candidate.number)
            {
                match source.verify_anchor(candidate).await {
                    Ok(()) => {
                        info!(block = candidate.number, "archive head released to the pruner");
                        hold.send_replace(Some(candidate));
                    }
                    Err(err) => error!(
                        block = candidate.number,
                        error = %err,
                        "the node cannot anchor the archive head; pruning stays held"
                    ),
                }
            }
            if archived.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }
}

impl BaseNodeExtension for ExowareArchiveExtension {
    fn apply(self: Box<Self>, hooks: NodeHooks) -> NodeHooks {
        let Some(url) = self.args.archive_exoware_url.clone() else { return hooks };
        let args = self.args;
        let export_args = args.clone();
        let export_url = url.clone();
        let hooks = hooks.add_rpc_module(move |ctx| {
            let provider = ctx.provider().clone();
            // Fail fast on retention the archive cannot cover: the provider holds the node's
            // effective prune modes (CLI flags merged with `reth.toml`).
            args.validate_retention(
                provider.database_provider_ro()?.prune_modes_ref(),
                ctx.config().pruning.minimum_distance,
            )?;
            let chain_spec = provider.chain_spec();
            let store = Self::store(&args, &url)?;
            info!(
                namespace = %args.archive_exoware_namespace,
                timeout = ?args.archive_exoware_timeout,
                "starting archive-backed eth RPC"
            );
            let archive = Arc::new(ArchiveHandle {
                store,
                node: Arc::new(ProviderSource::new(provider.clone())),
                verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
                chain_id: chain_spec.chain().id(),
                genesis_hash: chain_spec.genesis_hash(),
                limits: ReaderLimits {
                    cache_bytes: args.archive_exoware_cache_bytes,
                    prefetch_blocks: args.archive_exoware_prefetch_blocks,
                    ..ReaderLimits::default()
                },
                budget: args.archive_exoware_timeout,
                retry_after: RETENTION_TTL,
                reader: OnceCell::new(),
                open_failed_at: Default::default(),
            });
            let rpc = &ctx.config().rpc;
            // Same limits as reth's own filter (`RpcServerArgs::eth_config`).
            let limits = QueryLimits {
                max_blocks_per_filter: Some(rpc.rpc_max_blocks_per_filter.unwrap_or_max()),
                max_logs_per_response: Some(rpc.rpc_max_logs_per_response.unwrap_or_max() as usize),
            };
            let eth_api = ctx.registry.eth_api().clone();
            // The node's own execution and tracing paths (`eth_call`, `eth_callMany`,
            // `trace_*`, `debug_trace*`) read pruned state, blocks and transactions from the
            // archive through this hook; the `debug_` and `trace_` handlers share this API.
            let history = ExowareHistory {
                archive: Arc::clone(&archive),
                provider: provider.clone(),
                converter: ArchiveConverter::new(Arc::clone(&chain_spec)),
                retention: RetentionCache::new(RETENTION_TTL),
                executor: Arc::new(ArchiveExecutor::new()?),
                call_budget: args.archive_exoware_call_budget,
                trace_budget: args.archive_exoware_trace_budget,
                prefetch_bytes: args.archive_exoware_prefetch_bytes,
                // Without permits a pass's reads could never start.
                speculative_passes: if args.archive_exoware_speculative_reads == 0 {
                    0
                } else {
                    args.archive_exoware_speculative_passes
                },
                speculative_reads: Arc::new(Semaphore::new(args.archive_exoware_speculative_reads)),
                blocks: Arc::new(Mutex::new(LruCache::new(RECENT_BLOCKS))),
                evm_config: BaseEvmConfig::base(Arc::clone(&chain_spec)),
            };
            eth_api.set_pruned_history(Arc::new(history))?;
            // `ArchiveEth` owns routing for the read methods it serves: its local calls use a
            // view without the hook, so each such request reaches the archive at most once.
            let local_eth = eth_api.without_pruned_history();
            let api = ArchiveEth {
                eth: local_eth.clone(),
                filter: ctx.registry.eth_handlers().filter.clone(),
                base_tx: TxBaseEthApiExt::new(local_eth),
                provider,
                archive,
                converter: ArchiveConverter::new(chain_spec),
                limits,
                retention: RetentionCache::new(RETENTION_TTL),
                pool: Arc::new(ctx.pool().clone()),
                log_filters: Mutex::new(LruCache::new(LOG_FILTERS)),
            };
            ctx.modules.replace_configured(api.into_rpc())?;
            Ok(())
        });
        if !export_args.archive_exoware_export {
            return hooks;
        }
        // The exporter releases the archive's verified head on `hold`; the `ExEx` reports it to
        // reth as its finished height, which caps the pruner from node launch on.
        let (hold, released) = watch::channel(None);
        let alert_after = export_args
            .archive_exoware_segment_blocks
            .saturating_add(export_args.archive_exoware_min_retention_margin);
        hooks
            .install_exex("exoware-archive", move |ctx| async move {
                let genesis = BlockNumHash::new(0, ctx.config.chain.genesis_hash());
                let exex = ArchiveExEx { released, genesis, alert_after };
                Ok(exex.run(ctx.notifications, ctx.events))
            })
            .add_node_started_hook(move |node| {
                let provider = node.provider.clone();
                let chain_spec = provider.chain_spec();
                let store = Self::store(&export_args, &export_url)?;
                let verifier = BlockVerifier::new(Arc::clone(&chain_spec));
                node.task_executor.spawn_with_graceful_shutdown_signal(move |shutdown| async move {
                // The guard is held until the exporter returns, so node shutdown waits for
                // the round in flight.
                let (guard_tx, guard_rx) = tokio::sync::oneshot::channel();
                ArchiveMetrics::exporter_running().set(1.0);
                let result = Self::export(
                    store,
                    provider,
                    verifier,
                    export_args,
                    hold,
                    async move {
                        let _ = guard_tx.send(shutdown.await);
                    },
                )
                .await;
                drop(guard_rx);
                // Health signal: the gauge drops to 0 on any exit, and a terminal error is
                // logged at error level, so a halted exporter is visible while the node
                // keeps serving.
                ArchiveMetrics::exporter_running().set(0.0);
                match result {
                    Ok(()) => info!("archive exporter stopped on shutdown"),
                    Err(err) => {
                        error!(error = %err, "archive exporter halted; the node keeps serving")
                    }
                }
            });
                Ok(())
            })
    }
}

impl FromExtensionConfig for ExowareArchiveExtension {
    type Config = ExowareArchiveArgs;

    fn from_config(args: Self::Config) -> Self {
        Self { args }
    }
}
