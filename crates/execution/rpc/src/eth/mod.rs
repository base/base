//! Base `eth_` endpoint implementation.

pub mod proofs;
pub mod receipt;
pub mod transaction;

mod base_time;
pub use base_time::BaseTimeCache;

mod block;
mod call;
pub use call::{MaskPrecompiles, MaskedPrecompiles};
mod fee_history;
pub use fee_history::RethFeeHistory;
mod pending_block;
mod pubsub;

use std::{
    fmt::{self, Formatter},
    marker::PhantomData,
    sync::Arc,
};

use alloy_eips::BlockId;
use alloy_primitives::U256;
use alloy_rpc_types_eth::{BlockNumberOrTag, FeeHistory};
use base_common_chains::BaseUpgrade;
use base_common_rpc_types::BaseRpcTypes;
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::BaseNextBlockEnvAttributes;
use eyre::WrapErr;
pub use receipt::{BaseReceiptBuilder, ReceiptFieldsBuilder};
use reth_chainspec::{ChainSpecProvider, EthereumHardforks, Hardforks};
use reth_evm::{ConfigureEvm, execute::BlockExecutorFactory};
use reth_node_api::{FullNodeComponents, FullNodeTypes, NodeTypes};
use reth_node_builder::rpc::{EthApiBuilder, EthApiCtx, RpcNodeCoreFor};
use reth_rpc::eth::core::EthApiInner;
use reth_rpc_eth_api::{
    EthApiTypes, FromEthApiError, FromEvmError, FullEthApiServer, RpcConvert, RpcConverter,
    RpcNodeCore, RpcNodeCoreExt, RpcTypes,
    helpers::{
        EthApiSpec, EthFees, EthState, GetBlockAccessList, LoadFee, LoadPendingBlock, LoadState,
        SpawnBlocking, Trace,
    },
};
use reth_rpc_eth_types::{
    EthApiError, EthApiSettings, EthStateCache, FeeHistoryCache, GasPriceOracle,
};
use reth_storage_api::{BlockIdReader, ProviderHeader};
use reth_tasks::{
    Runtime,
    pool::{BlockingTaskGuard, BlockingTaskPool},
};

use crate::{
    BaseEthApiError, SequencerClient,
    eth::{receipt::BaseReceiptConverter, transaction::BaseTxInfoMapper},
};

/// Adapter for [`EthApiInner`], which holds all the data required to serve core `eth_` API.
pub type EthApiNodeBackend<N, Rpc> = EthApiInner<N, Rpc>;

/// Base `Eth` API implementation.
///
/// This type provides the functionality for handling `eth_` related requests.
///
/// This wraps a default `Eth` implementation, and provides additional functionality where the
/// Base spec deviates from the default (ethereum) spec, e.g. transaction forwarding to the
/// sequencer, receipts, additional RPC fields for transaction receipts.
///
/// This type implements the [`FullEthApi`](reth_rpc_eth_api::helpers::FullEthApi) by implemented
/// all the `Eth` helper traits and prerequisite traits.
pub struct BaseEthApi<N: RpcNodeCore, Rpc: RpcConvert> {
    /// Gateway to node's core components.
    inner: Arc<BaseEthApiInner<N, Rpc>>,
}

impl<N: RpcNodeCore, Rpc: RpcConvert> Clone for BaseEthApi<N, Rpc> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

impl<N: RpcNodeCore, Rpc: RpcConvert> BaseEthApi<N, Rpc> {
    /// Creates a new `BaseEthApi`.
    pub fn new(
        eth_api: EthApiNodeBackend<N, Rpc>,
        sequencer_client: Option<SequencerClient>,
        min_suggested_priority_fee: U256,
        base_time: BaseTimeCache,
    ) -> Self {
        let inner = Arc::new(BaseEthApiInner {
            eth_api,
            sequencer_client,
            min_suggested_priority_fee,
            base_time,
            proofs_disabled: false,
            deferred_state_root_lag: DEFAULT_DEFERRED_STATE_ROOT_LAG,
        });
        Self { inner }
    }

    /// Disables proof RPC before the newly built API is shared with any server.
    pub fn with_proofs_disabled(mut self, disabled: bool) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("newly built API must not be shared")
            .proofs_disabled = disabled;
        self
    }

    /// Configures the `DeferredStateRoot` commitment lag `k` used to resolve `postStateRoot`
    /// and `postWithdrawalsRoot` from block `n + k`.
    pub fn with_deferred_state_root_lag(mut self, lag: u64) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("newly built API must not be shared")
            .deferred_state_root_lag = lag;
        self
    }

    /// Returns the configured `DeferredStateRoot` commitment lag `k`.
    pub fn deferred_state_root_lag(&self) -> u64 {
        self.inner.deferred_state_root_lag
    }

    /// Build a [`BaseEthApi`] using [`BaseEthApiBuilder`].
    pub const fn builder() -> BaseEthApiBuilder<Rpc> {
        BaseEthApiBuilder::new()
    }

    /// Returns a reference to the [`EthApiNodeBackend`].
    pub fn eth_api(&self) -> &EthApiNodeBackend<N, Rpc> {
        &self.inner.eth_api
    }
    /// Returns the configured sequencer client, if any.
    pub fn sequencer_client(&self) -> Option<&SequencerClient> {
        self.inner.sequencer_client.as_ref()
    }

    /// Returns the shared cache of validated `BaseTime` timestamps.
    pub fn base_time_cache(&self) -> &BaseTimeCache {
        &self.inner.base_time
    }
}

impl<N, Rpc> EthApiTypes for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    type Error = BaseEthApiError;
    type NetworkTypes = Rpc::Network;
    type RpcConvert = Rpc;

    fn eth_api_settings(&self) -> &EthApiSettings {
        self.inner.eth_api.eth_api_settings()
    }

    fn converter(&self) -> &Self::RpcConvert {
        self.inner.eth_api.converter()
    }
}

impl<N, Rpc> RpcNodeCore for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives>,
{
    type Primitives = N::Primitives;
    type Provider = N::Provider;
    type Pool = N::Pool;
    type Evm = N::Evm;
    type Network = N::Network;

    #[inline]
    fn pool(&self) -> &Self::Pool {
        self.inner.eth_api.pool()
    }

    #[inline]
    fn evm_config(&self) -> &Self::Evm {
        self.inner.eth_api.evm_config()
    }

    #[inline]
    fn network(&self) -> &Self::Network {
        self.inner.eth_api.network()
    }

    #[inline]
    fn provider(&self) -> &Self::Provider {
        self.inner.eth_api.provider()
    }
}

impl<N, Rpc> RpcNodeCoreExt for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives>,
{
    #[inline]
    fn cache(&self) -> &EthStateCache<N::Primitives> {
        self.inner.eth_api.cache()
    }
}

impl<N, Rpc> EthApiSpec for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    #[inline]
    fn starting_block(&self) -> U256 {
        self.inner.eth_api.starting_block()
    }
}

impl<N, Rpc> SpawnBlocking for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    #[inline]
    fn io_task_spawner(&self) -> &Runtime {
        self.inner.eth_api.task_spawner()
    }

    #[inline]
    fn tracing_task_pool(&self) -> &BlockingTaskPool {
        self.inner.eth_api.blocking_task_pool()
    }

    #[inline]
    fn tracing_task_guard(&self) -> &BlockingTaskGuard {
        self.inner.eth_api.blocking_task_guard()
    }

    #[inline]
    fn blocking_io_task_guard(&self) -> &Arc<tokio::sync::Semaphore> {
        self.inner.eth_api.blocking_io_request_semaphore()
    }
}

impl<N, Rpc> LoadFee for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    #[inline]
    fn gas_oracle(&self) -> &GasPriceOracle<Self::Provider> {
        self.inner.eth_api.gas_oracle()
    }

    #[inline]
    fn fee_history_cache(&self) -> &FeeHistoryCache<ProviderHeader<N::Provider>> {
        self.inner.eth_api.fee_history_cache()
    }

    async fn suggested_priority_fee(&self) -> Result<U256, Self::Error> {
        self.inner
            .eth_api
            .gas_oracle()
            .op_suggest_tip_cap(self.inner.min_suggested_priority_fee)
            .await
            .map_err(Into::into)
    }
}

impl<N, Rpc> LoadState for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives>,
    Self: LoadPendingBlock,
{
}

impl<N, Rpc> EthState for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
    Self: LoadPendingBlock,
{
    /// Refuses proofs under the experimental schedule before any same-height header assumption.
    fn ensure_within_proof_window(&self, block_id: BlockId) -> Result<(), Self::Error>
    where
        Self: EthApiSpec,
    {
        if self.inner.proofs_disabled
            || self.provider().chain_spec().fork(BaseUpgrade::DeferredStateRoot)
                != reth_chainspec::ForkCondition::Never
        {
            return Err(EthApiError::InvalidParams(
                "proof RPC is unsupported with DeferredStateRoot".into(),
            )
            .into());
        }
        let chain_info = self.chain_info().map_err(Self::Error::from_eth_err)?;
        let block_number = self
            .provider()
            .block_number_for_id(block_id)
            .map_err(Self::Error::from_eth_err)?
            .ok_or(EthApiError::HeaderNotFound(block_id))?;
        if chain_info.best_number.saturating_sub(block_number) > self.max_proof_window() {
            return Err(EthApiError::ExceedsMaxProofWindow.into());
        }
        Ok(())
    }

    #[inline]
    fn max_proof_window(&self) -> u64 {
        self.inner.eth_api.eth_proof_window()
    }
}

impl<N, Rpc> EthFees for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    /// Base has no blob transactions. Jovian repurposes `header.blob_gas_used` as the DA
    /// footprint, which must not leak into blob utilization on reth's cache-miss path.
    /// Delegates to reth `2b20e42`'s default `EthFees::fee_history` through an adapter.
    async fn fee_history(
        &self,
        block_count: u64,
        newest_block: BlockNumberOrTag,
        reward_percentiles: Option<Vec<f64>>,
    ) -> Result<FeeHistory, Self::Error> {
        let mut history = RethFeeHistory(self.clone())
            .fee_history(block_count, newest_block, reward_percentiles)
            .await?;
        history.blob_gas_used_ratio.fill(0.0);
        Ok(history)
    }
}

impl<N, Rpc> Trace for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    N::Evm: ConfigureEvm<NextBlockEnvCtx = BaseNextBlockEnvAttributes>,
    for<'a> <<N::Evm as ConfigureEvm>::BlockExecutorFactory as BlockExecutorFactory>::Evm<'a>:
        MaskPrecompiles,
    N::Provider: ChainSpecProvider<ChainSpec = BaseChainSpec>,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError, Evm = N::Evm>,
{
}

impl<N, Rpc> GetBlockAccessList for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    N::Evm: ConfigureEvm<NextBlockEnvCtx = BaseNextBlockEnvAttributes>,
    for<'a> <<N::Evm as ConfigureEvm>::BlockExecutorFactory as BlockExecutorFactory>::Evm<'a>:
        MaskPrecompiles,
    N::Provider: ChainSpecProvider<ChainSpec = BaseChainSpec>,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError, Evm = N::Evm>,
{
}

impl<N: RpcNodeCore, Rpc: RpcConvert> fmt::Debug for BaseEthApi<N, Rpc> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BaseEthApi").finish_non_exhaustive()
    }
}

/// Shared state behind a [`BaseEthApi`] handle.
pub struct BaseEthApiInner<N: RpcNodeCore, Rpc: RpcConvert> {
    /// Gateway to node's core components.
    eth_api: EthApiNodeBackend<N, Rpc>,
    /// Sequencer client, configured to forward submitted transactions to sequencer of the given
    /// Base network.
    sequencer_client: Option<SequencerClient>,
    /// Minimum priority fee enforced by rollup-specific logic.
    ///
    /// See also <https://github.com/ethereum-optimism/op-geth/blob/d4e0fe9bb0c2075a9bff269fb975464dd8498f75/eth/gasprice/optimism-gasprice.go#L38-L38>
    min_suggested_priority_fee: U256,
    /// Shared cache of validated `BaseTime` timestamps.
    base_time: BaseTimeCache,
    /// Matched experimental cohorts disable proof publication, including the R control.
    pub proofs_disabled: bool,
    /// Configured `DeferredStateRoot` commitment lag `k` (defaults to 1).
    pub deferred_state_root_lag: u64,
}

impl<N: RpcNodeCore, Rpc: RpcConvert> fmt::Debug for BaseEthApiInner<N, Rpc> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("BaseEthApiInner").finish()
    }
}

/// Converter for Base RPC types.
pub type BaseRpcConvert<N, NetworkT> = RpcConverter<
    NetworkT,
    <N as FullNodeComponents>::Evm,
    BaseReceiptConverter<<N as FullNodeTypes>::Provider>,
    (),
    BaseTxInfoMapper<<N as FullNodeTypes>::Provider>,
>;

/// Default minimum suggested priority fee (tip), in wei.
const DEFAULT_MIN_SUGGESTED_PRIORITY_FEE: u64 = 1_000_000;

/// Default `DeferredStateRoot` commitment lag `k` when none is explicitly configured.
const DEFAULT_DEFERRED_STATE_ROOT_LAG: u64 = 1;

/// Builds [`BaseEthApi`] for Base.
#[derive(Debug)]
pub struct BaseEthApiBuilder<NetworkT = BaseRpcTypes> {
    /// Sequencer client, configured to forward submitted transactions to sequencer of the given
    /// Base network.
    sequencer_url: Option<String>,
    /// Explicit isolation shared by S/R/D root experiments.
    pub proofs_disabled: bool,
    /// Configured `DeferredStateRoot` commitment lag `k`.
    pub deferred_state_root_lag: u64,
    /// Headers to use for the sequencer client requests.
    sequencer_headers: Vec<String>,
    /// Minimum suggested priority fee (tip)
    min_suggested_priority_fee: u64,
    /// Marker for network types.
    _nt: PhantomData<NetworkT>,
}

impl<NetworkT> Default for BaseEthApiBuilder<NetworkT> {
    fn default() -> Self {
        Self::new()
    }
}

impl<NetworkT> BaseEthApiBuilder<NetworkT> {
    /// Creates a [`BaseEthApiBuilder`] instance from core components.
    pub const fn new() -> Self {
        Self {
            sequencer_url: None,
            proofs_disabled: false,
            deferred_state_root_lag: DEFAULT_DEFERRED_STATE_ROOT_LAG,
            sequencer_headers: Vec::new(),
            min_suggested_priority_fee: DEFAULT_MIN_SUGGESTED_PRIORITY_FEE,
            _nt: PhantomData,
        }
    }

    /// Disables proof RPC for matched isolated root cohorts.
    pub const fn with_proofs_disabled(mut self, disabled: bool) -> Self {
        self.proofs_disabled = disabled;
        self
    }

    /// Sets the `DeferredStateRoot` commitment lag `k`.
    pub const fn with_deferred_state_root_lag(mut self, lag: u64) -> Self {
        self.deferred_state_root_lag = lag;
        self
    }

    /// With a [`SequencerClient`].
    pub fn with_sequencer(mut self, sequencer_url: Option<String>) -> Self {
        self.sequencer_url = sequencer_url;
        self
    }

    /// With headers to use for the sequencer client requests.
    pub fn with_sequencer_headers(mut self, sequencer_headers: Vec<String>) -> Self {
        self.sequencer_headers = sequencer_headers;
        self
    }

    /// With minimum suggested priority fee (tip).
    pub const fn with_min_suggested_priority_fee(mut self, min: u64) -> Self {
        self.min_suggested_priority_fee = min;
        self
    }
}

impl<N, NetworkT> EthApiBuilder<N> for BaseEthApiBuilder<NetworkT>
where
    N: FullNodeComponents<
            Evm: ConfigureEvm<NextBlockEnvCtx = BaseNextBlockEnvAttributes>,
            Types: NodeTypes<ChainSpec: Hardforks + EthereumHardforks>,
        >,
    N::Provider: ChainSpecProvider<ChainSpec = BaseChainSpec>,
    NetworkT: RpcTypes,
    BaseRpcConvert<N, NetworkT>: RpcConvert<Network = NetworkT>,
    BaseEthApi<RpcNodeCoreFor<N>, BaseRpcConvert<N, NetworkT>>:
        FullEthApiServer<Provider = N::Provider, Pool = N::Pool>,
{
    type EthApi = BaseEthApi<RpcNodeCoreFor<N>, BaseRpcConvert<N, NetworkT>>;

    async fn build_eth_api(self, ctx: EthApiCtx<'_, N>) -> eyre::Result<Self::EthApi> {
        let provider = ctx.components.provider().clone();
        let base_time = BaseTimeCache::default();
        let rpc_converter =
            RpcConverter::new(BaseReceiptConverter::new(provider.clone(), base_time.clone()))
                .with_mapper(BaseTxInfoMapper::new(provider, base_time.clone()));

        let sequencer_client = if let Some(url) = self.sequencer_url {
            Some(
                SequencerClient::new_with_headers(&url, self.sequencer_headers)
                    .await
                    .wrap_err_with(|| format!("Failed to init sequencer client with: {url}"))?,
            )
        } else {
            None
        };

        let eth_api = ctx.eth_api_builder().with_rpc_converter(rpc_converter).build_inner();

        Ok(BaseEthApi::new(
            eth_api,
            sequencer_client,
            U256::from(self.min_suggested_priority_fee),
            base_time,
        )
        .with_proofs_disabled(self.proofs_disabled)
        .with_deferred_state_root_lag(self.deferred_state_root_lag))
    }
}
