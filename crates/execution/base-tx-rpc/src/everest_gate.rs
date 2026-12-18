//! Everest fork-activation gate for Base transaction RPC reads.

use alloy_consensus::BlockHeader;
use alloy_eips::{BlockId, BlockNumberOrTag};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_rpc_types::{BASE_TX_PRE_EVEREST_RPC_ERROR, BaseRpcTypes};
use jsonrpsee_types_reth::{
    ErrorObjectOwned,
    error::{INTERNAL_ERROR_CODE, INVALID_PARAMS_CODE},
};
use reth_chainspec::ChainSpecProvider;
use reth_rpc_eth_api::{RpcNodeCore, helpers::FullEthApi};
use reth_storage_api::BlockReaderIdExt;
use tracing::warn;

/// Rejects Base transaction RPC reads issued before the Everest hard fork has
/// activated at the requested block.
///
/// Mirrors the txpool's Everest gate (which rejects Base transactions
/// with `TxTypeNotSupported` pre-activation) on the read side. Callers
/// invoke this only on paths that actually consult the precompile (i.e.
/// `nonce_key != 0`); requests with no `nonce_key` or `Some(0)` are
/// indistinguishable from a legacy `eth_getTransactionCount` and bypass
/// the gate to keep the hot path free of a sync header resolution.
///
/// The block-of-query timestamp drives the gate, so historical queries
/// against pre-Everest blocks are gated even when Everest is currently active.
#[derive(Debug)]
pub struct TxBaseEverestGate;

impl TxBaseEverestGate {
    /// Errors with `INVALID_PARAMS` if Everest is not active at `block_id`'s
    /// timestamp. Resolves `Pending` and `Latest` block ids to the head
    /// block's timestamp.
    pub fn check<Eth>(eth_api: &Eth, block_id: BlockId) -> Result<(), ErrorObjectOwned>
    where
        Eth: FullEthApi<NetworkTypes = BaseRpcTypes>,
        <Eth as RpcNodeCore>::Provider: ChainSpecProvider + BlockReaderIdExt,
        <<Eth as RpcNodeCore>::Provider as ChainSpecProvider>::ChainSpec: Upgrades,
    {
        let provider = eth_api.provider();
        let timestamp = Self::resolve_timestamp(provider, block_id)?;
        if !provider.chain_spec().is_feature_active_at_timestamp(BaseFeature::TxBase, timestamp) {
            return Err(ErrorObjectOwned::owned(
                INVALID_PARAMS_CODE,
                BASE_TX_PRE_EVEREST_RPC_ERROR,
                None::<()>,
            ));
        }
        Ok(())
    }

    /// Resolves a `BlockId` to a block timestamp via the provider's
    /// header lookup, falling back to the latest sealed header for
    /// `Pending`.
    fn resolve_timestamp<P>(provider: &P, block_id: BlockId) -> Result<u64, ErrorObjectOwned>
    where
        P: BlockReaderIdExt,
    {
        let header = match block_id {
            BlockId::Number(BlockNumberOrTag::Pending) => {
                provider.sealed_header_by_number_or_tag(BlockNumberOrTag::Latest)
            }
            BlockId::Number(tag) => provider.sealed_header_by_number_or_tag(tag),
            BlockId::Hash(hash) => provider.sealed_header_by_hash(hash.block_hash),
        }
        .map_err(|err| {
            warn!(
                error = %err,
                block_id = ?block_id,
                "Everest gate: failed to resolve block header"
            );
            ErrorObjectOwned::owned(INTERNAL_ERROR_CODE, "failed to resolve block", None::<()>)
        })?
        .ok_or_else(|| {
            ErrorObjectOwned::owned(
                INVALID_PARAMS_CODE,
                format!("block not found: {block_id}"),
                None::<()>,
            )
        })?;
        Ok(header.timestamp())
    }
}
