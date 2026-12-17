//! Implements the Base engine API RPC methods.

use alloy_eips::eip7685::Requests;
use alloy_json_rpc::{ErrorPayload, RpcError};
use alloy_primitives::{B256, BlockHash, U64};
use alloy_rpc_types_engine::{
    ClientVersionV1, ExecutionPayloadBodiesV1, ExecutionPayloadEnvelopeV2, ExecutionPayloadInputV2,
    ExecutionPayloadV3, ForkchoiceState, ForkchoiceUpdated, PayloadId, PayloadStatus,
};
use alloy_transport::{TransportError, TransportErrorKind, TransportResult};
use base_common_rpc_types_engine::{
    BaseExecutionPayloadEnvelopeV3, BaseExecutionPayloadEnvelopeV4, BaseExecutionPayloadEnvelopeV5,
    BaseExecutionPayloadV4, BasePayloadAttributes, ExecutionData,
};
use base_execution_payload_builder::Attributes;
use reth_chainspec::EthereumHardforks;
use reth_jsonrpsee::proc_macros::rpc;
use reth_jsonrpsee_core::{RpcResult, server::RpcModule};
use reth_jsonrpsee_types::{ErrorObjectOwned, error::INVALID_PARAMS_CODE};
use reth_node_api::{EngineApiValidator, EngineTypes};
use reth_rpc_api::IntoEngineApiRpcModule;
use reth_rpc_engine_api::EngineApi;
use reth_storage_api::{BalProvider, BlockReader, HeaderProvider, StateProviderFactory};
use reth_transaction_pool::TransactionPool;
use tracing::{debug, instrument, trace};

/// The list of all supported Engine capabilities available over the engine endpoint.
///
/// Spec: <https://specs.base.org/protocol/execution>
pub const ENGINE_CAPABILITIES: &[&str] = &[
    "engine_forkchoiceUpdatedV1",
    "engine_forkchoiceUpdatedV2",
    "engine_forkchoiceUpdatedV3",
    "engine_getClientVersionV1",
    "engine_getPayloadV2",
    "engine_getPayloadV3",
    "engine_getPayloadV4",
    "engine_getPayloadV5",
    "engine_newPayloadV2",
    "engine_newPayloadV3",
    "engine_newPayloadV4",
    "engine_getPayloadBodiesByHashV1",
    "engine_getPayloadBodiesByRangeV1",
];

#[cfg(feature = "client")]
pub use base_execution_rpc_client::BaseEngineApiClient;

include!("../../rpc-client/src/engine_api.rs");
define_engine_api!(rpc(server, namespace = "engine", server_bounds(Engine::PayloadAttributes: reth_jsonrpsee::core::DeserializeOwned)));

/// The Engine API implementation that grants the Consensus layer access to data and
/// functions in the Execution layer that are crucial for the consensus process.
#[derive(Debug)]
pub struct BaseEngineApi<Provider, EngineT: EngineTypes, Pool, Validator, ChainSpec> {
    inner: EngineApi<Provider, EngineT, Pool, Validator, ChainSpec>,
}

impl<Provider, EngineT: EngineTypes, Pool, Validator, ChainSpec>
    BaseEngineApi<Provider, EngineT, Pool, Validator, ChainSpec>
{
    /// Creates a new [`BaseEngineApi`].
    pub const fn new(inner: EngineApi<Provider, EngineT, Pool, Validator, ChainSpec>) -> Self {
        Self { inner }
    }
}

impl<Provider, PayloadT, Pool, Validator, ChainSpec> Clone
    for BaseEngineApi<Provider, PayloadT, Pool, Validator, ChainSpec>
where
    PayloadT: EngineTypes,
{
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl<Provider, EngineT, Pool, Validator, ChainSpec> BaseEngineApiServer<EngineT>
    for BaseEngineApi<Provider, EngineT, Pool, Validator, ChainSpec>
where
    Provider: HeaderProvider + BlockReader + StateProviderFactory + BalProvider + 'static,
    EngineT: EngineTypes<ExecutionData = ExecutionData>,
    Pool: TransactionPool + 'static,
    Validator: EngineApiValidator<EngineT>,
    ChainSpec: EthereumHardforks + Send + Sync + 'static,
{
    async fn new_payload_v2(&self, payload: ExecutionPayloadInputV2) -> RpcResult<PayloadStatus> {
        trace!(target: "rpc::engine", "Serving engine_newPayloadV2");
        let payload = ExecutionData::v2(payload);
        Ok(self.inner.new_payload_v2_metered(payload).await?)
    }

    async fn new_payload_v3(
        &self,
        payload: ExecutionPayloadV3,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
    ) -> RpcResult<PayloadStatus> {
        trace!(target: "rpc::engine", "Serving engine_newPayloadV3");
        let payload = ExecutionData::v3(payload, versioned_hashes, parent_beacon_block_root);

        self.inner.new_payload_v3_metered(payload).await
    }

    async fn new_payload_v4(
        &self,
        payload: BaseExecutionPayloadV4,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
        execution_requests: Requests,
    ) -> RpcResult<PayloadStatus> {
        trace!(target: "rpc::engine", "Serving engine_newPayloadV4");
        let payload = ExecutionData::v4(
            payload,
            versioned_hashes,
            parent_beacon_block_root,
            execution_requests,
        );

        self.inner.new_payload_v4_metered(payload).await
    }

    #[instrument(
        level = "debug",
        target = "rpc::engine",
        skip_all,
        fields(
            head = ?fork_choice_state.head_block_hash,
            safe = ?fork_choice_state.safe_block_hash,
            finalized = ?fork_choice_state.finalized_block_hash,
            has_attributes = payload_attributes.is_some()
        )
    )]
    async fn fork_choice_updated_v1(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<EngineT::PayloadAttributes>,
    ) -> RpcResult<ForkchoiceUpdated> {
        trace!(target: "rpc::engine", "Serving engine_forkchoiceUpdatedV1");
        Ok(self.inner.fork_choice_updated_v1_metered(fork_choice_state, payload_attributes).await?)
    }

    #[instrument(
        level = "debug",
        target = "rpc::engine",
        skip_all,
        fields(
            head = ?fork_choice_state.head_block_hash,
            safe = ?fork_choice_state.safe_block_hash,
            finalized = ?fork_choice_state.finalized_block_hash,
            has_attributes = payload_attributes.is_some()
        )
    )]
    async fn fork_choice_updated_v2(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<EngineT::PayloadAttributes>,
    ) -> RpcResult<ForkchoiceUpdated> {
        trace!(target: "rpc::engine", "Serving engine_forkchoiceUpdatedV2");
        Ok(self.inner.fork_choice_updated_v2_metered(fork_choice_state, payload_attributes).await?)
    }

    #[instrument(
        level = "debug",
        target = "rpc::engine",
        skip_all,
        fields(
            head = ?fork_choice_state.head_block_hash,
            safe = ?fork_choice_state.safe_block_hash,
            finalized = ?fork_choice_state.finalized_block_hash,
            has_attributes = payload_attributes.is_some()
        )
    )]
    async fn fork_choice_updated_v3(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<EngineT::PayloadAttributes>,
    ) -> RpcResult<ForkchoiceUpdated> {
        trace!(target: "rpc::engine", "Serving engine_forkchoiceUpdatedV3");
        Ok(self.inner.fork_choice_updated_v3_metered(fork_choice_state, payload_attributes).await?)
    }

    #[instrument(level = "debug", target = "rpc::engine", skip_all, fields(id = %payload_id))]
    async fn get_payload_v2(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<EngineT::ExecutionPayloadEnvelopeV2> {
        debug!(target: "rpc::engine", "Serving engine_getPayloadV2");
        Ok(self.inner.get_payload_v2_metered(payload_id).await?)
    }

    #[instrument(level = "debug", target = "rpc::engine", skip_all, fields(id = %payload_id))]
    async fn get_payload_v3(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<EngineT::ExecutionPayloadEnvelopeV3> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadV3");
        Ok(self.inner.get_payload_v3_metered(payload_id).await?)
    }

    #[instrument(level = "debug", target = "rpc::engine", skip_all, fields(id = %payload_id))]
    async fn get_payload_v4(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<EngineT::ExecutionPayloadEnvelopeV4> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadV4");
        Ok(self.inner.get_payload_v4_metered(payload_id).await?)
    }

    #[instrument(level = "debug", target = "rpc::engine", skip_all, fields(id = %payload_id))]
    async fn get_payload_v5(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<EngineT::ExecutionPayloadEnvelopeV5> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadV5");
        Ok(self.inner.get_payload_v5_metered(payload_id).await?)
    }

    async fn get_payload_bodies_by_hash_v1(
        &self,
        block_hashes: Vec<BlockHash>,
    ) -> RpcResult<ExecutionPayloadBodiesV1> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadBodiesByHashV1");
        Ok(self.inner.get_payload_bodies_by_hash_v1_metered(block_hashes).await?)
    }

    async fn get_payload_bodies_by_range_v1(
        &self,
        start: U64,
        count: U64,
    ) -> RpcResult<ExecutionPayloadBodiesV1> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadBodiesByRangeV1");
        Ok(self.inner.get_payload_bodies_by_range_v1_metered(start.to(), count.to()).await?)
    }

    async fn get_client_version_v1(
        &self,
        client: ClientVersionV1,
    ) -> RpcResult<Vec<ClientVersionV1>> {
        trace!(target: "rpc::engine", "Serving engine_getClientVersionV1");
        Ok(self.inner.get_client_version_v1(client)?)
    }

    async fn exchange_capabilities(&self, _capabilities: Vec<String>) -> RpcResult<Vec<String>> {
        Ok(self.inner.capabilities().list())
    }
}

/// Calls the Engine API handlers directly, for a consensus client in the same process.
///
/// Requests skip JSON-RPC encoding but otherwise match the JSON path: payload attributes are
/// converted the way the JSON-RPC deserializer converts them, handler errors keep their
/// JSON-RPC code, message, and data, and each call runs on its own task.
#[async_trait::async_trait]
impl<Provider, EngineT, Pool, Validator, ChainSpec> base_common_network::BaseEngineApi
    for BaseEngineApi<Provider, EngineT, Pool, Validator, ChainSpec>
where
    Self: BaseEngineApiServer<EngineT>,
    EngineT: EngineTypes<
            PayloadAttributes: Attributes<RpcPayloadAttributes = BasePayloadAttributes>,
            ExecutionPayloadEnvelopeV2 = ExecutionPayloadEnvelopeV2,
            ExecutionPayloadEnvelopeV3 = BaseExecutionPayloadEnvelopeV3,
            ExecutionPayloadEnvelopeV4 = BaseExecutionPayloadEnvelopeV4,
            ExecutionPayloadEnvelopeV5 = BaseExecutionPayloadEnvelopeV5,
        >,
{
    async fn new_payload_v2(
        &self,
        payload: ExecutionPayloadInputV2,
    ) -> TransportResult<PayloadStatus> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::new_payload_v2(&api, payload).await
        })
        .await
    }

    async fn new_payload_v3(
        &self,
        payload: ExecutionPayloadV3,
        parent_beacon_block_root: B256,
    ) -> TransportResult<PayloadStatus> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::new_payload_v3(&api, payload, Vec::new(), parent_beacon_block_root)
                .await
        })
        .await
    }

    async fn new_payload_v4(
        &self,
        payload: BaseExecutionPayloadV4,
        parent_beacon_block_root: B256,
    ) -> TransportResult<PayloadStatus> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::new_payload_v4(
                &api,
                payload,
                Vec::new(),
                parent_beacon_block_root,
                Requests::default(),
            )
            .await
        })
        .await
    }

    async fn fork_choice_updated_v2(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<BasePayloadAttributes>,
    ) -> TransportResult<ForkchoiceUpdated> {
        let payload_attributes = Self::builder_attributes(payload_attributes)?;
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::fork_choice_updated_v2(&api, fork_choice_state, payload_attributes)
                .await
        })
        .await
    }

    async fn fork_choice_updated_v3(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<BasePayloadAttributes>,
    ) -> TransportResult<ForkchoiceUpdated> {
        let payload_attributes = Self::builder_attributes(payload_attributes)?;
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::fork_choice_updated_v3(&api, fork_choice_state, payload_attributes)
                .await
        })
        .await
    }

    async fn get_payload_v2(
        &self,
        payload_id: PayloadId,
    ) -> TransportResult<ExecutionPayloadEnvelopeV2> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::get_payload_v2(&api, payload_id).await
        })
        .await
    }

    async fn get_payload_v3(
        &self,
        payload_id: PayloadId,
    ) -> TransportResult<BaseExecutionPayloadEnvelopeV3> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::get_payload_v3(&api, payload_id).await
        })
        .await
    }

    async fn get_payload_v4(
        &self,
        payload_id: PayloadId,
    ) -> TransportResult<BaseExecutionPayloadEnvelopeV4> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::get_payload_v4(&api, payload_id).await
        })
        .await
    }

    async fn get_payload_v5(
        &self,
        payload_id: PayloadId,
    ) -> TransportResult<BaseExecutionPayloadEnvelopeV5> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::get_payload_v5(&api, payload_id).await
        })
        .await
    }

    async fn get_payload_bodies_by_hash_v1(
        &self,
        block_hashes: Vec<BlockHash>,
    ) -> TransportResult<ExecutionPayloadBodiesV1> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::get_payload_bodies_by_hash_v1(&api, block_hashes).await
        })
        .await
    }

    async fn get_payload_bodies_by_range_v1(
        &self,
        start: u64,
        count: u64,
    ) -> TransportResult<ExecutionPayloadBodiesV1> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::get_payload_bodies_by_range_v1(
                &api,
                U64::from(start),
                U64::from(count),
            )
            .await
        })
        .await
    }

    async fn get_client_version_v1(
        &self,
        client_version: ClientVersionV1,
    ) -> TransportResult<Vec<ClientVersionV1>> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::get_client_version_v1(&api, client_version).await
        })
        .await
    }

    async fn exchange_capabilities(
        &self,
        capabilities: Vec<String>,
    ) -> TransportResult<Vec<String>> {
        self.spawn_call(move |api| async move {
            BaseEngineApiServer::exchange_capabilities(&api, capabilities).await
        })
        .await
    }
}

impl<Provider, EngineT, Pool, Validator, ChainSpec>
    BaseEngineApi<Provider, EngineT, Pool, Validator, ChainSpec>
where
    EngineT: EngineTypes,
{
    /// Payload attributes version the JSON-RPC deserializer passes to [`Attributes::try_new`].
    pub const RPC_PAYLOAD_ATTRIBUTES_VERSION: u8 = 3;

    /// Builds payload builder attributes the way the JSON-RPC deserializer does, and reports a
    /// conversion failure as invalid params.
    pub fn builder_attributes(
        payload_attributes: Option<BasePayloadAttributes>,
    ) -> TransportResult<Option<EngineT::PayloadAttributes>>
    where
        EngineT::PayloadAttributes: Attributes<RpcPayloadAttributes = BasePayloadAttributes>,
    {
        payload_attributes
            .map(|attributes| {
                EngineT::PayloadAttributes::try_new(
                    B256::ZERO,
                    attributes,
                    Self::RPC_PAYLOAD_ATTRIBUTES_VERSION,
                )
            })
            .transpose()
            .map_err(|error| {
                Self::transport_error(ErrorObjectOwned::owned(
                    INVALID_PARAMS_CODE,
                    error.to_string(),
                    None::<()>,
                ))
            })
    }

    /// Runs a handler call on its own task, as the RPC server runs each request. A handler panic
    /// comes back as an error, and dropping the caller's future does not cancel the handler.
    pub async fn spawn_call<T, F>(&self, call: impl FnOnce(Self) -> F) -> TransportResult<T>
    where
        F: Future<Output = RpcResult<T>> + Send + 'static,
        T: Send + 'static,
    {
        tokio::spawn(call(self.clone()))
            .await
            .map_err(TransportErrorKind::custom)?
            .map_err(Self::transport_error)
    }

    /// Converts a handler error into the error response a JSON-RPC client would have received.
    pub fn transport_error(error: ErrorObjectOwned) -> TransportError {
        RpcError::ErrorResp(ErrorPayload {
            code: error.code().into(),
            message: error.message().to_owned().into(),
            data: error.data().map(ToOwned::to_owned),
        })
    }
}

impl<Provider, EngineT, Pool, Validator, ChainSpec> IntoEngineApiRpcModule
    for BaseEngineApi<Provider, EngineT, Pool, Validator, ChainSpec>
where
    EngineT: EngineTypes,
    Self: BaseEngineApiServer<EngineT>,
{
    fn into_rpc_module(self) -> RpcModule<()> {
        self.into_rpc().remove_context()
    }
}
