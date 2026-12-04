//! Historical proofs RPC server implementation for `debug_` namespace.

use std::{marker::PhantomData, sync::Arc};

use alloy_consensus::BlockHeader;
use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::B256;
use alloy_rpc_types_debug::ExecutionWitness;
use async_trait::async_trait;
use base_common_chains::Upgrades;
use base_execution_payload_builder::{
    Attributes, PayloadPrimitives,
    builder::{BasePayloadBuilderCtx, Builder},
};
use base_execution_trie::{BaseProofsStorage, BaseProofsStore};
use base_execution_txpool::BasePooledTransaction;
use jsonrpsee::proc_macros::rpc;
use jsonrpsee_core::RpcResult;
use jsonrpsee_types::error::ErrorObject;
use reth_basic_payload_builder::PayloadConfig;
use reth_evm::{ConfigureEvm, execute::Executor};
use reth_node_api::{BuildNextEnv, NodePrimitives, PayloadBuilderError};
use reth_payload_util::NoopPayloadTransactions;
use reth_primitives_traits::{SealedHeader, TxTy};
use reth_provider::{
    BlockReaderIdExt, ChainSpecProvider, HeaderProvider, NodePrimitivesProvider, ProviderError,
    ProviderResult, StateProvider, StateProviderFactory,
};
use reth_revm::{State, database::StateProviderDatabase, witness::ExecutionWitnessRecord};
use reth_rpc_api::eth::helpers::FullEthApi;
use reth_rpc_eth_types::EthApiError;
use reth_rpc_server_types::{ToRpcResult, result::internal_rpc_err};
use reth_tasks::{CancelOnDrop, Runtime};
use reth_trie_common::ExecutionWitnessMode;
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, oneshot};

use crate::{
    metrics::{DebugApiExtMetrics, DebugApis},
    state::BaseStateProviderFactory,
    witness::MAX_CONCURRENT_PAYLOAD_EXECUTIONS,
};

/// Version byte mixed into the payload ID derived for `debug_executePayload` attributes.
const PAYLOAD_ID_VERSION: u8 = 3;

/// Represents the current proofs sync status.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct ProofsSyncStatus {
    /// The earliest block number for which proofs are available.
    earliest: Option<u64>,
    /// The latest block number for which proofs are available.
    latest: Option<u64>,
    /// The stored hash at `latest`, read together with its height.
    #[serde(rename = "latestHash", default)]
    latest_hash: Option<B256>,
}

#[cfg_attr(not(test), rpc(server, namespace = "debug"))]
#[cfg_attr(test, rpc(server, client, namespace = "debug"))]
pub trait DebugApiOverride<Attributes> {
    /// Executes a payload and returns the execution witness.
    #[method(name = "executePayload")]
    async fn execute_payload(
        &self,
        parent_block_hash: B256,
        attributes: Attributes,
    ) -> RpcResult<ExecutionWitness>;

    /// Executes a payload and returns the execution witness without contract bytecode.
    ///
    /// Bytecode is the bulk of a witness, so callers use this when the full witness exceeds the
    /// RPC response limit and fetch each bytecode on demand instead.
    #[method(name = "executePayloadWithoutCodes")]
    async fn execute_payload_without_codes(
        &self,
        parent_block_hash: B256,
        attributes: Attributes,
    ) -> RpcResult<ExecutionWitness>;

    /// Returns the execution witness for a given block.
    #[method(name = "executionWitness")]
    async fn execution_witness(&self, block: BlockNumberOrTag) -> RpcResult<ExecutionWitness>;

    /// Returns the current proofs sync status.
    #[method(name = "proofsSyncStatus")]
    async fn proofs_sync_status(&self) -> RpcResult<ProofsSyncStatus>;
}

#[derive(Debug)]
/// Overrides applied to the `debug_` namespace of the RPC API for the proofs `ExEx`.
pub struct DebugApiExt<Eth: FullEthApi, Storage, Provider, EvmConfig, Attrs> {
    inner: Arc<DebugApiExtInner<Eth, Storage, Provider, EvmConfig, Attrs>>,
}

impl<Eth, Storage, Provider, EvmConfig, Attrs> DebugApiExt<Eth, Storage, Provider, EvmConfig, Attrs>
where
    Eth: FullEthApi + Send + Sync + 'static,
    ErrorObject<'static>: From<Eth::Error>,
    Storage: BaseProofsStore + Clone + 'static,
    Provider: BlockReaderIdExt + NodePrimitivesProvider<Primitives: PayloadPrimitives>,
    EvmConfig: ConfigureEvm<Primitives = Provider::Primitives> + 'static,
{
    /// Creates a new instance of the `DebugApiExt`.
    pub fn new(
        provider: Provider,
        eth_api: Eth,
        preimage_store: BaseProofsStorage<Storage>,
        task_spawner: Runtime,
        evm_config: EvmConfig,
    ) -> Self {
        Self {
            inner: Arc::new(DebugApiExtInner::new(
                provider,
                eth_api,
                preimage_store,
                task_spawner,
                evm_config,
            )),
        }
    }
}

#[derive(Debug)]
/// Overrides applied to the `debug_` namespace of the RPC API for historical proofs `ExEx`.
pub struct DebugApiExtInner<Eth: FullEthApi, Storage, Provider, EvmConfig, Attrs> {
    provider: Provider,
    eth_api: Eth,
    storage: BaseProofsStorage<Storage>,
    state_provider_factory: BaseStateProviderFactory<Eth, Storage>,
    evm_config: EvmConfig,
    task_spawner: Runtime,
    semaphore: Semaphore,
    _attrs: PhantomData<Attrs>,
}

impl<Eth, P, Provider, EvmConfig, Attrs> DebugApiExtInner<Eth, P, Provider, EvmConfig, Attrs>
where
    Eth: FullEthApi + Send + Sync + 'static,
    ErrorObject<'static>: From<Eth::Error>,
    P: BaseProofsStore + Clone + 'static,
    Provider: NodePrimitivesProvider<Primitives: PayloadPrimitives>,
{
    fn new(
        provider: Provider,
        eth_api: Eth,
        storage: BaseProofsStorage<P>,
        task_spawner: Runtime,
        evm_config: EvmConfig,
    ) -> Self {
        Self {
            provider,
            storage: storage.clone(),
            state_provider_factory: BaseStateProviderFactory::new(eth_api.clone(), storage),
            eth_api,
            evm_config,
            task_spawner,
            semaphore: Semaphore::new(MAX_CONCURRENT_PAYLOAD_EXECUTIONS),
            _attrs: PhantomData,
        }
    }
}

impl<Eth, P, Provider, EvmConfig, Attrs> DebugApiExt<Eth, P, Provider, EvmConfig, Attrs>
where
    Eth: FullEthApi + Send + Sync + 'static,
    ErrorObject<'static>: From<Eth::Error>,
    P: BaseProofsStore + Clone + 'static,
    Provider: BlockReaderIdExt
        + NodePrimitivesProvider<Primitives: PayloadPrimitives>
        + HeaderProvider<Header = <Provider::Primitives as NodePrimitives>::BlockHeader>,
{
    fn parent_header(
        &self,
        parent_block_hash: B256,
    ) -> ProviderResult<SealedHeader<Provider::Header>> {
        self.inner
            .provider
            .sealed_header_by_hash(parent_block_hash)?
            .ok_or_else(|| ProviderError::HeaderNotFound(parent_block_hash.into()))
    }
}

#[async_trait]
impl<Eth, P, Provider, EvmConfig, Attrs, N> DebugApiOverrideServer<Attrs::RpcPayloadAttributes>
    for DebugApiExt<Eth, P, Provider, EvmConfig, Attrs>
where
    Eth: FullEthApi + Send + Sync + 'static,
    ErrorObject<'static>: From<Eth::Error>,
    P: BaseProofsStore + Clone + 'static,
    Attrs: Attributes<Transaction = TxTy<EvmConfig::Primitives>>,
    Attrs::RpcPayloadAttributes: Send + Sync + 'static,
    N: PayloadPrimitives<_TX = base_common_consensus::BaseTransactionSigned>,
    EvmConfig: ConfigureEvm<
            Primitives = N,
            NextBlockEnvCtx: BuildNextEnv<Attrs, N::BlockHeader, Provider::ChainSpec>,
        > + 'static,
    Provider: BlockReaderIdExt<Header = N::BlockHeader>
        + StateProviderFactory
        + ChainSpecProvider<ChainSpec: Upgrades>
        + NodePrimitivesProvider<Primitives = N>
        + HeaderProvider<Header = N::BlockHeader>
        + Clone
        + 'static,
{
    async fn execute_payload(
        &self,
        parent_block_hash: B256,
        attributes: Attrs::RpcPayloadAttributes,
    ) -> RpcResult<ExecutionWitness> {
        DebugApiExtMetrics::record_operation_async(DebugApis::DebugExecutePayload, async {
            let _permit = self.inner.semaphore.acquire().await;

            let parent_header = self.parent_header(parent_block_hash).to_rpc_result()?;

            // Cancels the blocking task if this future is dropped (e.g. the client disconnected).
            let cancel = CancelOnDrop::default();
            let task_cancel = cancel.clone();
            let (tx, rx) = oneshot::channel();
            let this = Arc::clone(&self.inner);
            let eth_api = self.inner.eth_api.provider().clone();
            self.inner.task_spawner.spawn_blocking_task(async move {
                let result = async {
                    let parent_hash = parent_header.hash();
                    let attributes = Attrs::try_new(parent_hash, attributes, PAYLOAD_ID_VERSION)
                        .map_err(PayloadBuilderError::other)?;
                    let payload_id = attributes.payload_job_id();

                    let config =
                        PayloadConfig::new(Arc::new(parent_header), attributes, payload_id);
                    let ctx = BasePayloadBuilderCtx {
                        evm_config: this.evm_config.clone(),
                        chain_spec: this.provider.chain_spec(),
                        config,
                        cancel: task_cancel,
                        best_payload: Default::default(),
                        builder_config: Default::default(),
                    };

                    let state_provider = this
                        .state_provider_factory
                        .state_provider(Some(BlockId::Hash(parent_hash.into())))
                        .await
                        .map_err(PayloadBuilderError::other)?;

                    let builder = Builder::new(|_, _| {
                        NoopPayloadTransactions::<BasePooledTransaction>::default()
                    });

                    builder
                        .witness(state_provider, eth_api, &ctx)
                        .map_err(PayloadBuilderError::other)
                };

                let _ = tx.send(result.await);
            });

            rx.await
                .map_err(|err| internal_rpc_err(err.to_string()))?
                .map_err(|err| internal_rpc_err(err.to_string()))
        })
        .await
    }

    async fn execute_payload_without_codes(
        &self,
        parent_block_hash: B256,
        attributes: Attrs::RpcPayloadAttributes,
    ) -> RpcResult<ExecutionWitness> {
        let mut witness = self.execute_payload(parent_block_hash, attributes).await?;
        witness.codes.clear();
        Ok(witness)
    }

    async fn execution_witness(&self, block_id: BlockNumberOrTag) -> RpcResult<ExecutionWitness> {
        DebugApiExtMetrics::record_operation_async(DebugApis::DebugExecutionWitness, async {
            let _permit = self.inner.semaphore.acquire().await;

            let block = self
                .inner
                .eth_api
                .recovered_block(block_id.into())
                .await?
                .ok_or(EthApiError::HeaderNotFound(block_id.into()))?;

            let this = Arc::clone(&self.inner);
            let block_number = block.header().number();

            let state_provider = this
                .state_provider_factory
                .state_provider(Some(BlockId::Number(block.parent_num_hash().number.into())))
                .await
                .map_err(EthApiError::from)?;
            let db = StateProviderDatabase::new((&state_provider).into_evm_state_provider());
            let block_executor = this.eth_api.evm_config().executor(db);

            let mut witness = None;

            let mode = ExecutionWitnessMode::default();
            let _ = block_executor
                .execute_with_state_closure(&block, |statedb: &State<_>| {
                    witness = Some(ExecutionWitnessRecord::new(statedb).into_execution_witness(
                        &state_provider,
                        self.inner.eth_api.provider(),
                        block_number,
                        mode,
                    ));
                })
                .map_err(EthApiError::from)?;

            let witness = witness.unwrap().map_err(EthApiError::from)?;

            Ok(witness)
        })
        .await
    }

    async fn proofs_sync_status(&self) -> RpcResult<ProofsSyncStatus> {
        let earliest = self
            .inner
            .storage
            .get_earliest_block_number()
            .map_err(|err| internal_rpc_err(err.to_string()))?;
        let latest = self
            .inner
            .storage
            .get_latest_block_number()
            .map_err(|err| internal_rpc_err(err.to_string()))?;

        Ok(ProofsSyncStatus {
            earliest: earliest.map(|(block_number, _)| block_number),
            latest: latest.map(|(block_number, _)| block_number),
            latest_hash: latest.map(|(_, hash)| hash),
        })
    }
}
