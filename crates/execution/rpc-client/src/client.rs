use alloy_eips::{eip7685::Requests, eip7910::EthConfig};
use alloy_primitives::{B256, BlockHash, U64};
use alloy_rpc_types_engine::{
    ClientVersionV1, ExecutionPayloadBodiesV1, ExecutionPayloadInputV2, ExecutionPayloadV3,
    ForkchoiceState, ForkchoiceUpdated, PayloadId, PayloadStatus,
};
use base_common_rpc_types_engine::BaseExecutionPayloadV4;
use jsonrpsee::proc_macros::rpc;
use reth_node_api::EngineTypes;

include!("engine_api.rs");
define_engine_api!(rpc(client, namespace = "engine", client_bounds(Engine::PayloadAttributes: jsonrpsee::core::Serialize + Clone)));

include!("miner_api.rs");
define_miner_api!(rpc(client, namespace = "miner"));

include!("config_api.rs");
define_config_api!(rpc(client, namespace = "eth"));
