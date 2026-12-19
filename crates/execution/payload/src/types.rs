use alloy_primitives::Bytes;
use base_common_consensus::BasePrimitives;
use base_common_rpc_types_engine::ExecutionData;
use reth_payload_primitives::{BuiltPayload, PayloadTypes};
use reth_primitives_traits::{Block, NodePrimitives, SealedBlock};

use crate::{BaseBuiltPayload, BasePayloadBuilderAttributes};

/// ZST that aggregates Base [`PayloadTypes`].
#[derive(Debug, Default, Clone, serde::Deserialize, serde::Serialize)]
#[non_exhaustive]
pub struct BasePayloadTypes<N: NodePrimitives = BasePrimitives>(core::marker::PhantomData<N>);

impl<N: NodePrimitives> PayloadTypes for BasePayloadTypes<N>
where
    BaseBuiltPayload<N>: BuiltPayload,
{
    type ExecutionData = ExecutionData;
    type BuiltPayload = BaseBuiltPayload<N>;
    type PayloadAttributes = BasePayloadBuilderAttributes<N::SignedTx>;

    fn block_to_payload(
        block: SealedBlock<
            <<Self::BuiltPayload as BuiltPayload>::Primitives as NodePrimitives>::Block,
        >,
        _bal: Option<Bytes>,
    ) -> Self::ExecutionData {
        // Base does not use block access lists: a caller-supplied one is dropped, never executed.
        ExecutionData::from_block_unchecked(block.hash(), &block.into_block().into_ethereum_block())
    }
}
