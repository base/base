use alloy_consensus::{BlockBody, Header};
use alloy_primitives::B256;
use alloy_rpc_types_engine::PayloadId;
use base_common_consensus::{BaseTransaction, DepositReceiptExt};
use base_common_rpc_types_engine::BasePayloadAttributes;
use reth_payload_primitives::PayloadAttributes;
use reth_primitives_traits::{
    FullBlockHeader, NodePrimitives, SignedTransaction, WithEncoded, header::HeaderMut,
};

use crate::BasePayloadBuilderAttributes;

/// Mutator for the header `withdrawals_root` commitment field.
pub trait WithdrawalsRootMut {
    /// Updates the header's `withdrawals_root`.
    fn set_withdrawals_root(&mut self, withdrawals_root: Option<B256>);
}

impl WithdrawalsRootMut for Header {
    fn set_withdrawals_root(&mut self, withdrawals_root: Option<B256>) {
        self.withdrawals_root = withdrawals_root;
    }
}

/// Helper trait to encapsulate common bounds on [`NodePrimitives`] for the payload builder.
pub trait PayloadPrimitives:
    NodePrimitives<
        Receipt: DepositReceiptExt,
        SignedTx = Self::_TX,
        BlockBody = BlockBody<Self::_TX, Self::_Header>,
        BlockHeader = Self::_Header,
    >
{
    /// Helper AT to bound [`NodePrimitives::Block`] type without causing bound cycle.
    type _TX: SignedTransaction + BaseTransaction;
    /// Helper AT to bound [`NodePrimitives::Block`] type without causing bound cycle.
    type _Header: FullBlockHeader + HeaderMut + WithdrawalsRootMut;
}

impl<Tx, T, H> PayloadPrimitives for T
where
    Tx: SignedTransaction + BaseTransaction,
    T: NodePrimitives<
            SignedTx = Tx,
            Receipt: DepositReceiptExt,
            BlockBody = BlockBody<Tx, H>,
            BlockHeader = H,
        >,
    H: FullBlockHeader + HeaderMut + WithdrawalsRootMut,
{
    type _TX = Tx;
    type _Header = H;
}

/// Attributes for the payload builder.
pub trait Attributes: PayloadAttributes {
    /// Primitive transaction type.
    type Transaction: SignedTransaction;
    /// RPC payload attributes type accepted by the builder.
    type RpcPayloadAttributes;

    /// Creates builder attributes for the given parent and RPC payload attributes.
    fn try_new(
        parent: B256,
        attributes: Self::RpcPayloadAttributes,
        version: u8,
    ) -> Result<Self, alloy_rlp::Error>
    where
        Self: Sized;

    /// Returns the precomputed payload job ID.
    fn payload_job_id(&self) -> PayloadId;

    /// Whether to use the transaction pool for the payload.
    fn no_tx_pool(&self) -> bool;

    /// Sequencer transactions to include in the payload.
    fn sequencer_transactions(&self) -> &[WithEncoded<Self::Transaction>];
}

impl<T: SignedTransaction> Attributes for BasePayloadBuilderAttributes<T> {
    type Transaction = T;
    type RpcPayloadAttributes = BasePayloadAttributes;

    fn try_new(
        parent: B256,
        attributes: Self::RpcPayloadAttributes,
        version: u8,
    ) -> Result<Self, alloy_rlp::Error> {
        Self::try_new(parent, attributes, version)
    }

    fn payload_job_id(&self) -> PayloadId {
        self.payload_attributes.id
    }

    fn no_tx_pool(&self) -> bool {
        self.no_tx_pool
    }

    fn sequencer_transactions(&self) -> &[WithEncoded<Self::Transaction>] {
        &self.transactions
    }
}
