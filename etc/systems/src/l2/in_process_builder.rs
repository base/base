//! In-process builder node for system tests.
//!
//! This module provides [`InProcessBuilder`], which spawns a real builder node in the
//! current process instead of using Docker containers. This enables faster test execution
//! and easier debugging.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use alloy_rpc_types_engine::JwtSecret;
use base_builder_core::{BuilderConfig, NativePayloadServiceBuilder};
use base_execution_chainspec::BaseChainSpec;
use base_execution_payload_builder::PostStateRootCohort;
use base_execution_txpool::{
    BasePooledTransaction, BuilderApiImpl, BuilderApiServer, CanonicalBuilderHead,
    DEFAULT_MAX_VALIDITY_PREDICATES, ValiditySignatureMode,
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
use eyre::{Result, WrapErr, ensure};
use reth_db::{
    ClientVersion,
    mdbx::{DatabaseArguments, GIGABYTE, KILOBYTE, MaxReadTransactionDuration},
};
use reth_node_builder::NodeBuilder;
use url::Url;

use super::{
    InProcessExecutionLaunch, InProcessExecutionNode, InProcessExecutionSettings,
    InProcessNodeRuntime,
};
use crate::{SnapshotRootExperiment, config::BUILDER, setup::BUILDER_ENODE_ID};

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
pub struct InProcessBuilder {
    /// Provider sharing the running execution node's database and canonical in-memory state.
    pub provider: BaseProvider,
    node: InProcessExecutionNode,
    p2p_port: u16,
}

impl std::fmt::Debug for InProcessBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessBuilder")
            .field("node", &self.node)
            .field("p2p_port", &self.p2p_port)
            .finish_non_exhaustive()
    }
}

impl InProcessBuilder {
    /// RPC modules the builder exposes over HTTP and WebSocket.
    pub const RPC_API_MODULES: &str = "admin,eth,web3,net,rpc,debug,txpool,miner";

    /// Starts an in-process builder node with the provided configuration.
    pub async fn start(config: InProcessBuilderConfig) -> Result<Self> {
        Self::clear_otel_env_vars();

        let caller_owned_datadir = config.datadir.is_some();
        let mut launch = InProcessExecutionLaunch::new(InProcessExecutionSettings {
            role: "builder",
            runtime: config.runtime,
            chain_spec: config.chain_spec,
            datadir: config.datadir,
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
        node_config.rpc.http_api =
            Some(Self::RPC_API_MODULES.parse().wrap_err("Failed to parse HTTP API modules")?);
        node_config.rpc.ws_api =
            Some(Self::RPC_API_MODULES.parse().wrap_err("Failed to parse WS API modules")?);
        node_config.network.p2p_secret_key_hex = Some(BUILDER.private_key);
        config.engine_sharing.apply(node_config)?;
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
        if config.persistence_threshold.is_some()
            && config
                .root_experiment
                .as_ref()
                .is_some_and(|experiment| experiment.cohort == PostStateRootCohort::Deferred)
        {
            // Disable state masking so raising memory_block_buffer_target to `lag` stays valid
            // when `persistence_threshold == lag`.
            node_config.engine.num_state_masking_blocks = 0;
        }
        let p2p_port = node_config.network.port;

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

        let (db, prepared) = if caller_owned_datadir {
            DeferredStateRootPrepared::prepare_database(
                &launch.node_config,
                &rollup_args,
                launch.runtime.clone(),
            )
            .wrap_err("Failed to open builder database")?
        } else {
            let db = launch.open_database(
                DatabaseArguments::new(ClientVersion::default())
                    .with_max_read_transaction_duration(Some(MaxReadTransactionDuration::Unbounded))
                    // This is a virtual MDBX map limit rather than an eagerly allocated file. A 4
                    // MiB map can overflow during the high-concurrency fresh-devnet benchmarks
                    // before their duration elapses, killing the Engine API and leaving the
                    // consensus task retrying.
                    .with_geometry_max_size(Some(4 * GIGABYTE))
                    .with_growth_step(Some(4 * KILOBYTE)),
            )?;
            (db, None)
        };
        let admission = prepared
            .map(|prepared| {
                prepared.consume(&launch.node_config, &rollup_args, config.extra_extensions.len())
            })
            .transpose()?;
        ensure!(
            admission.is_some() == config.root_experiment.is_some(),
            "root experiments require an admitted snapshot builder datadir"
        );
        if let Some(admission) = &admission {
            admission.verify_before_launch(
                &launch.node_config,
                db.clone(),
                launch.runtime.clone(),
            )?;
        }

        let builder_config = BuilderConfig { ..Default::default() };
        let da_config = builder_config.da_config.clone();
        let gas_limit_config = builder_config.gas_limit_config.clone();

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
                .with_price_bumps(ctx.pool().protocol_pool().config().price_bumps)
                .with_validity_signature_mode(config.validity_signature_mode)
                .with_builder_head(Arc::new(CanonicalBuilderHead::new(ctx.provider().clone())));
            ctx.modules.merge_configured(api.into_rpc())?;
            Ok(())
        });

        let node_builder = NodeBuilder::new(launch.node_config.clone())
            .with_database(db)
            .with_launch_context(launch.runtime.clone())
            .with_types::<BaseNode>();

        let builder = config
            .extra_extensions
            .into_iter()
            .fold(hooks, |hooks, ext| ext.apply(hooks))
            .apply_to(
                node_builder
                    .with_components(
                        base_node
                            .components()
                            .pool(BasePoolBuilder::<BasePooledTransaction>::default())
                            .payload(NativePayloadServiceBuilder {
                                builder_config,
                                payload_ready: None,
                                deferred_state_root: base_node.deferred_state_root.clone(),
                            }),
                    )
                    .with_add_ons(addons)
                    .on_component_initialized(move |_ctx| Ok(())),
            );
        let mut launcher = builder.engine_api_launcher();
        if let Some(admission) = &admission {
            launcher.engine_tree_config =
                admission.configure_tree_config(launcher.engine_tree_config);
        }
        let launcher = launcher.with_backfill(DeferredStateRootBackfillBuilder { admission });
        let handle =
            builder.launch_with(launcher).await.wrap_err("Failed to launch builder node")?;

        let provider = handle.node.provider.clone();
        Ok(Self { provider, node: launch.finish(handle)?, p2p_port })
    }

    /// Returns the P2P enode URL with actual bound port.
    pub fn p2p_enode(&self) -> String {
        format!("enode://{BUILDER_ENODE_ID}@127.0.0.1:{}", self.p2p_port)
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
}
