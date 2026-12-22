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
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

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

/// Runs payload executions on blocking tasks, at most [`MAX_CONCURRENT_PAYLOAD_EXECUTIONS`] at a
/// time.
///
/// Each execution holds its permit until it finishes, so executions that outlive their request
/// (for example after the client disconnects) still count against the limit.
#[derive(Debug, Clone)]
pub struct PayloadExecutionLimiter {
    semaphore: Arc<Semaphore>,
    task_spawner: Runtime,
}

impl PayloadExecutionLimiter {
    /// Creates a limiter that spawns executions on `task_spawner`.
    pub fn new(task_spawner: Runtime) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_PAYLOAD_EXECUTIONS)),
            task_spawner,
        }
    }

    /// Waits for a free permit.
    pub async fn acquire(&self) -> RpcResult<OwnedSemaphorePermit> {
        Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .map_err(|err| internal_rpc_err(err.to_string()))
    }

    /// Waits for a free permit, then runs `execution` on a blocking task that holds the permit
    /// until the execution finishes, even if the returned future is dropped first.
    pub async fn run<T: Send + 'static>(
        &self,
        execution: impl Future<Output = T> + Send + 'static,
    ) -> RpcResult<T> {
        let permit = self.acquire().await?;
        let (tx, rx) = oneshot::channel();
        self.task_spawner.spawn_blocking_task(async move {
            let _permit = permit;
            let _ = tx.send(execution.await);
        });
        rx.await.map_err(|err| internal_rpc_err(err.to_string()))
    }
}

/// An extension to the `debug_` namespace of the RPC API.
pub struct BaseDebugWitnessApi<Pool, Provider, EvmConfig, Attrs> {
    inner: Arc<BaseDebugWitnessApiInner<Pool, Provider, EvmConfig, Attrs>>,
}

impl<Pool, Provider, EvmConfig, Attrs> BaseDebugWitnessApi<Pool, Provider, EvmConfig, Attrs> {
    /// Creates a new instance of the `BaseDebugWitnessApi`.
    ///
    /// `gas_cap` bounds the gas limit of each executed payload, as `--rpc.gascap` does for calls.
    pub fn new(
        provider: Provider,
        task_spawner: Runtime,
        builder: BasePayloadBuilder<Pool, Provider, EvmConfig, Attrs>,
        gas_cap: u64,
    ) -> Self {
        let limiter = PayloadExecutionLimiter::new(task_spawner);
        let inner = BaseDebugWitnessApiInner { provider, builder, limiter, gas_cap };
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
        let parent_header = self.parent_header(parent_block_hash).to_rpc_result()?;

        // Cancels the blocking task if this future is dropped (e.g. the client disconnected).
        let cancel = CancelOnDrop::default();
        let task_cancel = cancel.clone();
        let this = self.clone();
        self.inner
            .limiter
            .run(async move {
                this.inner.builder.payload_witness(
                    parent_header,
                    attributes,
                    task_cancel,
                    this.inner.gas_cap,
                )
            })
            .await?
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
    limiter: PayloadExecutionLimiter,
    gas_cap: u64,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::FutureExt;

    use super::*;

    #[tokio::test]
    async fn dropped_requests_keep_permits_until_their_executions_finish() {
        let limiter = PayloadExecutionLimiter::new(Runtime::test());
        let mut releases = Vec::new();
        for _ in 0..MAX_CONCURRENT_PAYLOAD_EXECUTIONS {
            let (release, gate) = oneshot::channel::<()>();
            releases.push(release);
            // One poll acquires a permit and spawns the execution; dropping the request future
            // afterwards is what a disconnecting client does.
            let request = limiter.run(async move {
                let _ = gate.await;
            });
            assert!(request.now_or_never().is_none());
        }

        let next = limiter.run(async {});
        tokio::pin!(next);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut next).await.is_err(),
            "a fourth execution started while three abandoned executions were still running"
        );

        drop(releases.pop());
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("a finished execution frees its permit")
            .expect("the execution's result reaches the caller");
    }
}
