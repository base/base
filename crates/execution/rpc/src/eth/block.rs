//! Loads and formats Base block RPC response.

#[cfg(feature = "pruned-history")]
use std::sync::Arc;

use alloy_eips::BlockId;
#[cfg(feature = "pruned-history")]
use alloy_eips::eip7928::bal::DecodedBal;
use base_common_consensus::BaseTransaction;
use base_common_rpc_types::BaseHeaderResponse;
use reth_node_api::BlockBody;
#[cfg(feature = "pruned-history")]
use reth_primitives_traits::RecoveredBlock;
use reth_primitives_traits::{AlloyBlockHeader, NodePrimitives};
use reth_rpc_eth_api::{
    EthApiTypes, FromEvmError, FullEthApiTypes, RpcBlock, RpcConvert, RpcHeader, RpcTypes,
    helpers::{EthBlocks, LoadBlock},
};
#[cfg(feature = "pruned-history")]
use reth_rpc_eth_api::{FromEthApiError, RpcNodeCoreExt, helpers::LoadPendingBlock};
#[cfg(feature = "pruned-history")]
use reth_storage_api::{BlockIdReader, BlockReader, ProviderBlock};
#[cfg(feature = "pruned-history")]
use revm::state::bal::Bal as RevmBal;

use crate::{BaseEthApi, BaseEthApiError, eth::RpcNodeCore};

impl<N, Rpc> EthBlocks for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
    <Self as EthApiTypes>::NetworkTypes: RpcTypes<Header = BaseHeaderResponse>,
    <Self::Primitives as NodePrimitives>::SignedTx: BaseTransaction,
{
    async fn rpc_block_header(
        &self,
        block_id: BlockId,
    ) -> Result<Option<RpcHeader<Self::NetworkTypes>>, Self::Error>
    where
        Self: FullEthApiTypes,
    {
        let Some(block) = self.recovered_block(block_id).await? else { return Ok(None) };
        let timestamp_ms = self.base_time_cache().insert_from_transactions(
            block.hash(),
            block.number(),
            block.timestamp(),
            block.body().transactions(),
        );
        let mut header = self
            .converter()
            .convert_header(block.clone_sealed_header(), Some(block.rlp_length()))?;
        header.timestamp_ms = timestamp_ms;
        Ok(Some(header))
    }

    async fn rpc_block(
        &self,
        block_id: BlockId,
        full: bool,
    ) -> Result<Option<RpcBlock<Self::NetworkTypes>>, Self::Error>
    where
        Self: FullEthApiTypes,
    {
        let Some(block) = self.recovered_block(block_id).await? else { return Ok(None) };
        let timestamp_ms = self.base_time_cache().insert_from_transactions(
            block.hash(),
            block.number(),
            block.timestamp(),
            block.body().transactions(),
        );
        let mut block = block.clone_into_rpc_block(
            full.into(),
            |tx, tx_info| self.converter().fill(tx, tx_info),
            |header, size| self.converter().convert_header(header, Some(size)),
        )?;
        block.header.timestamp_ms = timestamp_ms;
        Ok(Some(block))
    }
}

impl<N, Rpc> LoadBlock for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    #[cfg(feature = "pruned-history")]
    async fn recovered_block(
        &self,
        block_id: BlockId,
    ) -> Result<Option<Arc<RecoveredBlock<ProviderBlock<Self::Provider>>>>, Self::Error> {
        let block_id = self.normalize_block_id(block_id);
        let local = self.local_recovered_block(block_id).await;
        let Some(hook) = self.block_fallback(&local) else { return local };
        let Some((number, hash)) = self.canonical_block(block_id)? else { return local };
        Self::pruned_block(&hook, number, hash).await?.map_or(local, |block| Ok(Some(block)))
    }

    #[cfg(feature = "pruned-history")]
    async fn recovered_block_and_maybe_bal(
        &self,
        block_id: BlockId,
    ) -> Result<
        Option<(Arc<RecoveredBlock<ProviderBlock<Self::Provider>>>, Option<CachedBal>)>,
        Self::Error,
    > {
        let block_id = self.normalize_block_id(block_id);
        let local = if block_id.is_pending() {
            self.recovered_block(block_id).await.map(|block| block.map(|block| (block, None)))
        } else {
            match self.provider().block_hash_for_id(block_id).map_err(Self::Error::from_eth_err)? {
                Some(block_hash) => self
                    .cache()
                    .get_recovered_block_and_maybe_bal(block_hash)
                    .await
                    .map_err(Self::Error::from_eth_err),
                None => Ok(None),
            }
        };
        let Some(hook) = self.block_fallback(&local) else { return local };
        let Some((number, hash)) = self.canonical_block(block_id)? else { return local };
        Self::pruned_block(&hook, number, hash)
            .await?
            .map_or(local, |block| Ok(Some((block, None))))
    }
}

/// A block access list as the state cache returns it.
#[cfg(feature = "pruned-history")]
pub type CachedBal = Arc<DecodedBal<Arc<RevmBal>>>;

#[cfg(feature = "pruned-history")]
impl<N, Rpc> BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    /// Mirrors reth's default `LoadBlock::recovered_block`.
    pub async fn local_recovered_block(
        &self,
        block_id: BlockId,
    ) -> Result<Option<Arc<RecoveredBlock<ProviderBlock<N::Provider>>>>, BaseEthApiError> {
        if block_id.is_pending() {
            if self.pending_block_kind().is_none() {
                return Ok(None);
            }
            if let Some(pending_block) =
                self.provider().pending_block().map_err(BaseEthApiError::from_eth_err)?
            {
                return Ok(Some(pending_block));
            }
            return match self.local_pending_block().await? {
                Some(pending) => Ok(Some(pending.block)),
                None => Ok(None),
            };
        }

        let block_hash = match self
            .provider()
            .block_hash_for_id(block_id)
            .map_err(BaseEthApiError::from_eth_err)?
        {
            Some(block_hash) => block_hash,
            None => return Ok(None),
        };

        self.cache().get_recovered_block(block_hash).await.map_err(BaseEthApiError::from_eth_err)
    }
}
