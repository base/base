//! Base Node types config.

use std::sync::Arc;

use base_common_consensus::BasePrimitives;
use base_common_rpc_types_engine::PayloadReady;
use base_execution_chainspec::BaseChainSpec;
use base_execution_payload_builder::{
    PostStateRootService, RejectionCache,
    config::{BaseDAConfig, GasLimitConfig, ResourceMeteringConfig},
};
use base_execution_rpc::eth::BaseEthApiBuilder;
use base_execution_txpool::GuardLimits;
use base_node_core::{
    BaseAddOns, BaseAddOnsBuilder, BaseConsensusBuilder, BaseDeferredEngineValidatorBuilder,
    BaseEngineApiBuilder, BaseEngineTypes, BaseExecutorBuilder, BaseNetworkBuilder,
    BaseNodeComponentBuilder, BaseNodeTypes, BasePayloadValidatorBuilder, BaseStorage,
    args::RollupArgs,
    node::{BasePayloadBuilder, BasePayloadServiceBuilder, BasePoolBuilder},
};
use reth_node_builder::{
    Node, NodeAdapter, NodeComponentsBuilder,
    components::ComponentsBuilder,
    node::{FullNodeTypes, NodeTypes},
};
use reth_provider::providers::ProviderFactoryBuilder;
use reth_rpc_api::eth::RpcTypes;

/// Type configuration for a regular Base node.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BaseNode {
    /// Additional Base args
    pub args: RollupArgs,
    /// Data availability configuration for the payload builder.
    ///
    /// Used to throttle the size of the data availability payloads (configured by the batcher via
    /// the `miner_` api).
    ///
    /// By default no throttling is applied.
    pub da_config: BaseDAConfig,
    /// Gas limit configuration for the payload builder.
    /// Used to control the gas limit of the blocks produced by the payload builder (configured by the
    /// batcher via the `miner_` api)
    pub gas_limit_config: GasLimitConfig,
    /// Whether to drop positively stale Base transactions using their
    /// captured payer and expiry predicates before execution.
    pub manifest_precheck_enabled: bool,
    /// Resource metering by opcode for native payload admission.
    pub resource_metering: ResourceMeteringConfig,
    /// Shared, cross-job cache of permanently rejected transaction hashes.
    pub rejection_cache: RejectionCache,
    /// Optional notifications for frozen sequencer payloads.
    pub payload_ready: Option<tokio::sync::broadcast::Sender<PayloadReady>>,
    /// Shared builder/validator service admitted by the disposable-state preflight.
    pub deferred_state_root: Option<Arc<PostStateRootService>>,
}

impl Default for BaseNode {
    fn default() -> Self {
        Self::new(RollupArgs::default())
    }
}

impl BaseNode {
    /// Creates a new instance of the Base node type.
    pub fn new(args: RollupArgs) -> Self {
        Self {
            args,
            da_config: BaseDAConfig::default(),
            gas_limit_config: GasLimitConfig::default(),
            manifest_precheck_enabled: true,
            resource_metering: ResourceMeteringConfig::default(),
            rejection_cache: RejectionCache::default(),
            payload_ready: None,
            deferred_state_root: None,
        }
    }

    /// Configure the data availability configuration for the payload builder.
    pub fn with_da_config(mut self, da_config: BaseDAConfig) -> Self {
        self.da_config = da_config;
        self
    }

    /// Configure the gas limit configuration for the payload builder.
    pub fn with_gas_limit_config(mut self, gas_limit_config: GasLimitConfig) -> Self {
        self.gas_limit_config = gas_limit_config;
        self
    }

    /// Configure whether Base transaction payer and expiry manifests are checked before execution.
    pub const fn with_manifest_precheck_enabled(mut self, enabled: bool) -> Self {
        self.manifest_precheck_enabled = enabled;
        self
    }

    /// Configure resource metering by opcode for the native payload builder.
    pub fn with_resource_metering(mut self, resource_metering: ResourceMeteringConfig) -> Self {
        self.resource_metering = resource_metering;
        self
    }

    /// Configure the shared rejection cache for permanently rejected transactions.
    pub fn with_rejection_cache(mut self, rejection_cache: RejectionCache) -> Self {
        self.rejection_cache = rejection_cache;
        self
    }

    /// Returns the components for the given [`RollupArgs`].
    pub fn components<Node>(&self) -> BaseNodeComponentBuilder<Node>
    where
        Node: FullNodeTypes<Types: BaseNodeTypes>,
    {
        let RollupArgs {
            discovery_v4,
            max_inflight_delegated_slots,
            mempool_payer_limit,
            mempool_allowlisted_payer_limit,
            ..
        } = self.args;
        ComponentsBuilder::default()
            .node_types::<Node>()
            .pool(
                BasePoolBuilder::default()
                    .with_max_inflight_delegated_slots(max_inflight_delegated_slots)
                    .with_guard_limits(GuardLimits {
                        payment_limit: mempool_payer_limit,
                        allowlisted_payment_limit: mempool_allowlisted_payer_limit,
                    })
                    .with_validity_pool_limits(self.args.validity_pool_limits())
                    .with_allowlisted_payers(self.args.mempool_allowlisted_payers.iter().copied()),
            )
            .executor(BaseExecutorBuilder::default())
            .payload(BasePayloadServiceBuilder::new(
                BasePayloadBuilder::new()
                    .with_da_config(self.da_config.clone())
                    .with_gas_limit_config(self.gas_limit_config.clone())
                    .with_manifest_precheck_enabled(self.manifest_precheck_enabled)
                    .with_resource_metering(self.resource_metering.clone())
                    .with_rejection_cache(self.rejection_cache.clone())
                    .with_payload_ready(self.payload_ready.clone())
                    .with_deferred_state_root(self.deferred_state_root.clone()),
            ))
            .network(BaseNetworkBuilder::new(!discovery_v4))
            .consensus(
                BaseConsensusBuilder::default()
                    .with_deferred_state_root(self.deferred_state_root.clone()),
            )
    }

    /// Returns [`BaseAddOnsBuilder`] with configured arguments.
    pub fn add_ons_builder<NetworkT: RpcTypes>(&self) -> BaseAddOnsBuilder<NetworkT> {
        BaseAddOnsBuilder::default()
            .with_proofs_disabled(self.deferred_state_root.is_some())
            .with_deferred_state_root_lag(self.deferred_state_root.as_ref().map_or(1, |s| s.lag))
            .with_sequencer(self.args.sequencer.clone())
            .with_sequencer_headers(self.args.sequencer_headers.clone())
            .with_da_config(self.da_config.clone())
            .with_gas_limit_config(self.gas_limit_config.clone())
            .with_min_suggested_priority_fee(self.args.min_suggested_priority_fee)
    }

    /// Instantiates the [`ProviderFactoryBuilder`] for a Base node.
    ///
    /// # Open a `ProviderFactory` in read-only mode from a datadir
    ///
    /// See also: [`ProviderFactoryBuilder`] and
    /// [`ReadOnlyConfig`](reth_provider::providers::ReadOnlyConfig).
    ///
    /// ```no_run
    /// use base_execution_chainspec::BaseChainSpec;
    /// use base_node_runner::BaseNode;
    /// use reth_provider::providers::ReadOnlyConfig;
    /// use std::sync::Arc;
    ///
    /// let runtime = reth_tasks::Runtime::test();
    /// let factory = BaseNode::provider_factory_builder()
    ///     .open_read_only(
    ///         Arc::new(BaseChainSpec::mainnet()),
    ///         ReadOnlyConfig::from_datadir("datadir").no_watch(),
    ///         runtime,
    ///     )
    ///     .unwrap();
    /// ```
    ///
    /// # Open a `ProviderFactory` manually with all required components
    ///
    /// ```no_run
    /// use base_execution_chainspec::BaseChainSpecBuilder;
    /// use base_node_runner::BaseNode;
    /// use reth_db::mdbx::DatabaseArguments;
    /// use reth_provider::providers::ReadOnlyConfig;
    ///
    /// let runtime = reth_tasks::Runtime::test();
    /// let factory = BaseNode::provider_factory_builder()
    ///     .open_read_only(
    ///         BaseChainSpecBuilder::base_mainnet().build().into(),
    ///         ReadOnlyConfig {
    ///             db_dir: "db".into(),
    ///             db_args: DatabaseArguments::default(),
    ///             static_files_dir: "db/static_files".into(),
    ///             rocksdb_dir: "db/rocksdb".into(),
    ///             watch_static_files: false,
    ///         },
    ///         runtime,
    ///     )
    ///     .unwrap();
    /// ```
    pub fn provider_factory_builder() -> ProviderFactoryBuilder<Self> {
        ProviderFactoryBuilder::default()
    }
}

impl<N> Node<N> for BaseNode
where
    N: FullNodeTypes<Types: BaseNodeTypes>,
{
    type ComponentsBuilder = ComponentsBuilder<
        N,
        BasePoolBuilder,
        BasePayloadServiceBuilder,
        BaseNetworkBuilder,
        BaseExecutorBuilder,
        BaseConsensusBuilder,
    >;

    type AddOns = BaseAddOns<
        NodeAdapter<N, <Self::ComponentsBuilder as NodeComponentsBuilder<N>>::Components>,
        BaseEthApiBuilder,
        BasePayloadValidatorBuilder,
        BaseEngineApiBuilder<BasePayloadValidatorBuilder>,
        BaseDeferredEngineValidatorBuilder<BasePayloadValidatorBuilder>,
    >;

    fn components_builder(&self) -> Self::ComponentsBuilder {
        Self::components(self)
    }

    fn add_ons(&self) -> Self::AddOns {
        self.add_ons_builder()
            .build::<_, _, _, BaseDeferredEngineValidatorBuilder<BasePayloadValidatorBuilder>>()
            .with_engine_validator(BaseDeferredEngineValidatorBuilder {
                payload_validator_builder: BasePayloadValidatorBuilder::default(),
                service: self.deferred_state_root.clone(),
            })
    }
}

impl NodeTypes for BaseNode {
    type Primitives = BasePrimitives;
    type ChainSpec = BaseChainSpec;
    type Storage = BaseStorage;
    type Payload = BaseEngineTypes;
}
