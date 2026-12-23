//! Contains the [`BaseNodeRunner`], which is responsible for configuring and launching a Base node.

use std::{
    fmt,
    sync::{Arc, OnceLock},
};

use base_common_network::SharedEngineApi;
use base_common_rpc_types_engine::PayloadReady;
use base_execution_payload_builder::{
    RejectionCache,
    config::{BaseDAConfig, GasLimitConfig, ResourceMeteringConfig},
};
use base_node_core::{BaseEngineApiBuilder, args::RollupArgs};
use eyre::{Result, eyre};
use jsonrpsee_reth::RpcModule;
use reth_node_builder::{Node, NodeHandle, NodeHandleFor};
use reth_provider::providers::BlockchainProvider;
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::{
    BaseNodeBuilder, BaseNodeExtension, FromExtensionConfig, MerkleStageDefaults, NodeHooks,
    node::BaseNode,
    service::{DefaultPayloadServiceBuilder, PayloadServiceBuilder},
};

type StartedCallback = Box<dyn FnOnce() -> Result<()> + Send + 'static>;

/// Bounds retained ready hints; consumers fall back to their seal deadline on lag.
const PAYLOAD_READY_CAPACITY: usize = 16;

/// Handle to a launched Base execution node.
#[derive(Debug)]
pub struct LaunchedBaseNode {
    /// The underlying reth node handle.
    pub handle: NodeHandleFor<BaseNode>,
    /// The fully merged authenticated RPC module (Engine API plus auth-only methods), for
    /// in-process callers that want to skip the auth server's transports.
    pub auth_module: RpcModule<()>,
    /// The Engine API handler, for in-process callers that want to skip JSON-RPC encoding.
    pub engine_api: SharedEngineApi,
    /// Frozen sequencer payload hints for the in-process CL. Subscribe before starting builds.
    /// Lag or closure must fall back to the normal seal deadline; stale hints must be ignored.
    pub payload_ready: broadcast::Receiver<PayloadReady>,
}

/// Wraps the Base node configuration and orchestrates builder wiring.
pub struct BaseNodeRunner<SB: PayloadServiceBuilder = DefaultPayloadServiceBuilder> {
    /// Rollup-specific arguments forwarded to the Base node implementation.
    rollup_args: RollupArgs,
    /// One-shot proof that stores were checked before writable MDBX initialization.
    prepared: Option<crate::DeferredStateRootPrepared>,
    /// Registered builder extensions.
    extensions: Vec<Box<dyn BaseNodeExtension>>,
    /// Payload service builder.
    service_builder: SB,
    /// Shared DA configuration for the node and payload builder.
    da_config: Option<BaseDAConfig>,
    /// Shared gas-limit configuration for the node and payload builder.
    gas_limit_config: Option<GasLimitConfig>,
    /// Whether to drop positively stale Base transactions using their
    /// captured payer and expiry predicates before execution.
    manifest_precheck_enabled: bool,
    /// Shared resource-metering configuration for the native payload builder.
    resource_metering: Option<ResourceMeteringConfig>,
    /// Shared rejection cache for permanently rejected transaction hashes.
    rejection_cache: Option<RejectionCache>,
    /// Binary-owned callbacks to run after the node has started.
    started_callbacks: Vec<StartedCallback>,
}

impl BaseNodeRunner<DefaultPayloadServiceBuilder> {
    /// Creates a new launcher using the provided rollup arguments.
    pub fn new(rollup_args: RollupArgs) -> Self {
        Self {
            rollup_args,
            prepared: None,
            extensions: Vec::new(),
            service_builder: DefaultPayloadServiceBuilder,
            da_config: None,
            gas_limit_config: None,
            manifest_precheck_enabled: true,
            resource_metering: None,
            rejection_cache: None,
            started_callbacks: Vec::new(),
        }
    }
}

impl<SB: PayloadServiceBuilder> fmt::Debug for BaseNodeRunner<SB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BaseNodeRunner")
            .field("rollup_args", &self.rollup_args)
            .field("extensions", &self.extensions.len())
            .field("da_config", &self.da_config)
            .field("gas_limit_config", &self.gas_limit_config)
            .field("manifest_precheck_enabled", &self.manifest_precheck_enabled)
            .field("resource_metering", &self.resource_metering)
            .field("rejection_cache", &self.rejection_cache)
            .field("started_callbacks", &self.started_callbacks.len())
            .finish()
    }
}

impl<SB: PayloadServiceBuilder> BaseNodeRunner<SB> {
    /// Carries sealed read-only admission across writable database initialization.
    pub fn with_prepared_root_admission(
        mut self,
        prepared: Option<crate::DeferredStateRootPrepared>,
    ) -> Self {
        self.prepared = prepared;
        self
    }

    /// Sets the shared DA configuration.
    pub fn with_da_config(mut self, da_config: BaseDAConfig) -> Self {
        self.da_config = Some(da_config);
        self
    }

    /// Sets the shared gas-limit configuration.
    pub fn with_gas_limit_config(mut self, gas_limit_config: GasLimitConfig) -> Self {
        self.gas_limit_config = Some(gas_limit_config);
        self
    }

    /// Configures whether Base transaction payer and expiry manifests are checked before execution.
    pub const fn with_manifest_precheck_enabled(mut self, enabled: bool) -> Self {
        self.manifest_precheck_enabled = enabled;
        self
    }

    /// Sets the shared resource-metering configuration.
    pub fn with_resource_metering(mut self, resource_metering: ResourceMeteringConfig) -> Self {
        self.resource_metering = Some(resource_metering);
        self
    }

    /// Sets the shared rejection cache for permanently rejected transactions.
    pub fn with_rejection_cache(mut self, rejection_cache: RejectionCache) -> Self {
        self.rejection_cache = Some(rejection_cache);
        self
    }

    /// Swap the payload service builder.
    pub fn with_service_builder<SB2: PayloadServiceBuilder>(self, sb: SB2) -> BaseNodeRunner<SB2> {
        BaseNodeRunner {
            rollup_args: self.rollup_args,
            prepared: self.prepared,
            extensions: self.extensions,
            service_builder: sb,
            da_config: self.da_config,
            gas_limit_config: self.gas_limit_config,
            manifest_precheck_enabled: self.manifest_precheck_enabled,
            resource_metering: self.resource_metering,
            rejection_cache: self.rejection_cache,
            started_callbacks: self.started_callbacks,
        }
    }

    /// Registers a new builder extension.
    pub fn install_ext<T: FromExtensionConfig + 'static>(&mut self, config: T::Config) {
        self.extensions.push(Box::new(T::from_config(config)));
    }

    /// Registers a callback to run after the node has started.
    pub fn add_started_callback<F>(&mut self, callback: F)
    where
        F: FnOnce() -> Result<()> + Send + 'static,
    {
        self.started_callbacks.push(Box::new(callback));
    }

    /// Applies all Base-specific wiring to the supplied builder, launches the node, and waits for
    /// shutdown.
    pub async fn run(self, builder: BaseNodeBuilder) -> Result<()> {
        let LaunchedBaseNode { handle: NodeHandle { node: _node, node_exit_future }, .. } =
            self.launch(builder).await?;
        node_exit_future.await?;
        Ok(())
    }

    /// Applies all Base-specific wiring to the supplied builder and returns a launched node
    /// handle without waiting for shutdown.
    pub async fn launch(self, builder: BaseNodeBuilder) -> Result<LaunchedBaseNode> {
        // This must precede reth launch and its automatic multi-store recovery.
        let admission = match self.prepared {
            Some(prepared) => Some(prepared.consume(
                builder.config(),
                &self.rollup_args,
                self.extensions.len(),
            )?),
            None => crate::DeferredStateRootAdmission::preflight(
                builder.config(),
                &self.rollup_args,
                self.extensions.len(),
            )?,
        };
        let root_service = admission.as_ref().map(|admission| Arc::clone(&admission.service));
        info!(target: "base-runner", "starting custom Base node");
        let node_config = builder.config();
        let config_path =
            node_config.config.clone().unwrap_or_else(|| node_config.datadir().config());
        // A failed write must not block startup; reth then creates the file with its own defaults.
        if let Err(error) = MerkleStageDefaults::create(&config_path) {
            warn!(
                target: "base-runner",
                %error,
                path = %config_path.display(),
                "failed to create reth.toml with merkle stage defaults"
            );
        }

        let Self {
            prepared: _,
            rollup_args,
            extensions,
            service_builder,
            da_config,
            gas_limit_config,
            manifest_precheck_enabled,
            resource_metering,
            rejection_cache,
            started_callbacks,
        } = self;
        let mut base_node = BaseNode::new(rollup_args);
        let (payload_ready_tx, payload_ready) = broadcast::channel(PAYLOAD_READY_CAPACITY);
        base_node.payload_ready = Some(payload_ready_tx);
        base_node.deferred_state_root =
            admission.as_ref().map(|admission| Arc::clone(&admission.service));
        if let Some(da_config) = da_config {
            base_node = base_node.with_da_config(da_config);
        }
        if let Some(gas_limit_config) = gas_limit_config {
            base_node = base_node.with_gas_limit_config(gas_limit_config);
        }
        base_node = base_node.with_manifest_precheck_enabled(manifest_precheck_enabled);
        if let Some(resource_metering) = resource_metering {
            base_node = base_node.with_resource_metering(resource_metering);
        }
        if let Some(rejection_cache) = rejection_cache {
            base_node = base_node.with_rejection_cache(rejection_cache);
        }
        let components = service_builder.build_components(&base_node);
        let engine_api = Arc::new(OnceLock::new());
        let add_ons = base_node.add_ons().with_engine_api(
            BaseEngineApiBuilder::default().with_in_process_sink(Arc::clone(&engine_api)),
        );

        let builder = builder
            .with_types_and_provider::<BaseNode, BlockchainProvider<_>>()
            .with_components(components)
            .with_add_ons(add_ons)
            .on_component_initialized(move |_ctx| Ok(()));
        // The caller already owns MDBX. Admission uses only RO transactions on that environment;
        // a second MDBX environment for the same path is forbidden by the pinned database.
        // Static files and RocksDB have not yet been opened writable by reth launch.
        if let Some(admission) = &admission {
            admission.verify_before_launch(
                builder.config(),
                builder.db().clone(),
                builder.task_executor().clone(),
            )?;
        }

        let hooks = extensions.into_iter().fold(NodeHooks::new(), |hooks, ext| ext.apply(hooks));
        let hooks = started_callbacks
            .into_iter()
            .fold(hooks, |hooks, callback| hooks.add_node_started_hook(move |_| callback()));
        // Registered after every extension so the captured module includes all merged auth methods.
        let auth_module = Arc::new(OnceLock::new());
        let captured = Arc::clone(&auth_module);
        let hooks = hooks.add_rpc_module(move |ctx| {
            let _ = captured.set(ctx.auth_module.module_mut().clone());
            Ok(())
        });

        let builder = hooks.apply_to(builder);
        let mut launcher = builder.engine_api_launcher();
        if let Some(admission) = &admission {
            launcher.engine_tree_config =
                admission.configure_tree_config(launcher.engine_tree_config);
        }
        let launcher =
            launcher.with_backfill(crate::DeferredStateRootBackfillBuilder { admission });
        let handle = match builder.launch_with(launcher).await {
            Ok(handle) => handle,
            Err(error) => {
                // Launch hooks can fail after component tasks have started. Own any admitted
                // provider work even when no successful node handle reaches the caller.
                if let Some(manager) =
                    root_service.and_then(|service| service.manager.get().cloned())
                {
                    manager.drain()?;
                }
                return Err(error);
            }
        };
        let auth_module = auth_module
            .get()
            .cloned()
            .ok_or_else(|| eyre!("auth RPC module was not configured"))?;
        let engine_api =
            engine_api.get().cloned().ok_or_else(|| eyre!("Engine API was not built"))?;
        Ok(LaunchedBaseNode { handle, auth_module, engine_api, payload_ready })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct TestPayloadServiceBuilder;

    impl crate::service::PayloadServiceBuilder for TestPayloadServiceBuilder {
        type ComponentsBuilder = crate::types::BaseComponentsBuilder;

        fn build_components(self, base_node: &BaseNode) -> Self::ComponentsBuilder {
            base_node.components()
        }
    }

    #[test]
    fn service_builder_swap_preserves_shared_runtime_configs() {
        let da_config = BaseDAConfig::new(100, 200);
        let gas_limit_config = GasLimitConfig::new(30_000_000);

        let runner = BaseNodeRunner::new(RollupArgs::default())
            .with_da_config(da_config.clone())
            .with_gas_limit_config(gas_limit_config.clone())
            .with_manifest_precheck_enabled(false)
            .with_resource_metering(ResourceMeteringConfig {
                enabled: true,
                ..ResourceMeteringConfig::default()
            })
            .with_rejection_cache(RejectionCache::default())
            .with_service_builder(TestPayloadServiceBuilder);

        assert!(!runner.manifest_precheck_enabled);
        let configured_da = runner.da_config.expect("DA config should be preserved");
        let configured_gas = runner.gas_limit_config.expect("gas-limit config should be preserved");
        let configured_metering =
            runner.resource_metering.expect("resource metering should be preserved");
        let configured_cache = runner.rejection_cache.expect("rejection cache should be preserved");

        assert_eq!(configured_da.max_da_tx_size(), Some(100));
        assert_eq!(configured_da.max_da_block_size(), Some(200));
        assert_eq!(configured_gas.gas_limit(), Some(30_000_000));
        assert!(configured_metering.enabled);
        assert_eq!(configured_cache.entry_count(), 0);

        da_config.set_max_da_size(300, 400);
        gas_limit_config.set_gas_limit(40_000_000);

        assert_eq!(configured_da.max_da_tx_size(), Some(300));
        assert_eq!(configured_da.max_da_block_size(), Some(400));
        assert_eq!(configured_gas.gas_limit(), Some(40_000_000));
    }
}
