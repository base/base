//! Support for Base-specific witness RPCs.

use std::{fmt::Debug, sync::Arc};

use alloy_primitives::B256;
use alloy_rpc_types_debug::ExecutionWitness;
use base_common_chains::Upgrades;
use base_execution_payload_builder::{Attributes, BasePayloadBuilder, PayloadPrimitives};
use base_execution_txpool::BasePooledTx;
use jsonrpsee::proc_macros::rpc;
use jsonrpsee_core::{RpcResult, async_trait};
use reth_chainspec::ChainSpecProvider;
use reth_evm::ConfigureEvm;
use reth_node_api::{BuildNextEnv, NodePrimitives};
use reth_primitives_traits::{SealedHeader, TxTy};
use reth_rpc_server_types::{ToRpcResult, result::internal_rpc_err};
use reth_storage_api::{
    BlockReaderIdExt, NodePrimitivesProvider, StateProviderFactory,
    errors::{ProviderError, ProviderResult},
};
use reth_tasks::{CancelOnDrop, Runtime};
use reth_transaction_pool::TransactionPool;
use tokio::sync::{Semaphore, oneshot};

#[cfg_attr(not(test), rpc(server, namespace = "debug"))]
#[cfg_attr(test, rpc(server, client, namespace = "debug"))]
/// RPC trait for the `debug_executePayload` endpoints.
pub trait DebugExecutionWitnessApi<Attributes> {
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
}

/// Maximum number of payload executions a debug RPC runs concurrently.
pub const MAX_CONCURRENT_PAYLOAD_EXECUTIONS: usize = 3;

/// An extension to the `debug_` namespace of the RPC API.
pub struct BaseDebugWitnessApi<Pool, Provider, EvmConfig, Attrs> {
    inner: Arc<BaseDebugWitnessApiInner<Pool, Provider, EvmConfig, Attrs>>,
}

impl<Pool, Provider, EvmConfig, Attrs> BaseDebugWitnessApi<Pool, Provider, EvmConfig, Attrs> {
    /// Creates a new instance of the `BaseDebugWitnessApi`.
    pub fn new(
        provider: Provider,
        task_spawner: Runtime,
        builder: BasePayloadBuilder<Pool, Provider, EvmConfig, Attrs>,
    ) -> Self {
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_PAYLOAD_EXECUTIONS));
        let inner = BaseDebugWitnessApiInner { provider, builder, task_spawner, semaphore };
        Self { inner: Arc::new(inner) }
    }
}

impl<Pool, Provider, EvmConfig, Attrs> BaseDebugWitnessApi<Pool, Provider, EvmConfig, Attrs>
where
    EvmConfig: ConfigureEvm,
    Provider: NodePrimitivesProvider<Primitives: NodePrimitives<BlockHeader = Provider::Header>>
        + BlockReaderIdExt,
{
    /// Fetches the parent header by hash.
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
impl<Pool, Provider, EvmConfig, Attrs> DebugExecutionWitnessApiServer<Attrs::RpcPayloadAttributes>
    for BaseDebugWitnessApi<Pool, Provider, EvmConfig, Attrs>
where
    Pool: TransactionPool<
            Transaction: BasePooledTx<
                Consensus = <<Provider as NodePrimitivesProvider>::Primitives as NodePrimitives>::SignedTx,
            >,
        > + 'static,
    Provider: BlockReaderIdExt<Header = <<Provider as NodePrimitivesProvider>::Primitives as NodePrimitives>::BlockHeader>
        + NodePrimitivesProvider<Primitives: PayloadPrimitives>
        + StateProviderFactory<Primitives = <Provider as NodePrimitivesProvider>::Primitives>
        + ChainSpecProvider<ChainSpec: Upgrades>
        + Clone
        + 'static,
    EvmConfig: ConfigureEvm<
            Primitives = <Provider as NodePrimitivesProvider>::Primitives,
            NextBlockEnvCtx: BuildNextEnv<Attrs, Provider::Header, Provider::ChainSpec>,
        > + 'static,
    Attrs: Attributes<Transaction = TxTy<EvmConfig::Primitives>>,
    Attrs::RpcPayloadAttributes: Send + Sync + 'static,
{
    async fn execute_payload(
        &self,
        parent_block_hash: B256,
        attributes: Attrs::RpcPayloadAttributes,
    ) -> RpcResult<ExecutionWitness> {
        let _permit = self.inner.semaphore.acquire().await;

        let parent_header = self.parent_header(parent_block_hash).to_rpc_result()?;

        // Cancels the blocking task if this future is dropped (e.g. the client disconnected).
        let cancel = CancelOnDrop::default();
        let task_cancel = cancel.clone();
        let (tx, rx) = oneshot::channel();
        let this = self.clone();
        self.inner.task_spawner.spawn_blocking_task(async move {
            let res = this.inner.builder.payload_witness(parent_header, attributes, task_cancel);
            let _ = tx.send(res);
        });

        rx.await
            .map_err(|err| internal_rpc_err(err.to_string()))?
            .map_err(|err| internal_rpc_err(err.to_string()))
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
}

impl<Pool, Provider, EvmConfig, Attrs> Clone
    for BaseDebugWitnessApi<Pool, Provider, EvmConfig, Attrs>
{
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}
impl<Pool, Provider, EvmConfig, Attrs> Debug
    for BaseDebugWitnessApi<Pool, Provider, EvmConfig, Attrs>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BaseDebugWitnessApi").finish_non_exhaustive()
    }
}

struct BaseDebugWitnessApiInner<Pool, Provider, EvmConfig, Attrs> {
    provider: Provider,
    builder: BasePayloadBuilder<Pool, Provider, EvmConfig, Attrs>,
    task_spawner: Runtime,
    semaphore: Arc<Semaphore>,
}
