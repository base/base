//! Loads and formats Base block RPC response.

use alloy_consensus::BlockHeader;
use alloy_eips::BlockId;
use alloy_primitives::B256;
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::BaseTransaction;
use base_common_rpc_types::BaseHeaderResponse;
use reth_chainspec::ChainSpecProvider;
use reth_node_api::BlockBody;
use reth_primitives_traits::NodePrimitives;
use reth_rpc_eth_api::{
    EthApiTypes, FromEvmError, FullEthApiTypes, RpcBlock, RpcConvert, RpcHeader, RpcTypes,
    helpers::{EthBlocks, LoadBlock},
};
use reth_rpc_eth_types::EthApiError;
use reth_storage_api::{BlockHashReader, HeaderProvider};

use crate::{BaseEthApi, BaseEthApiError, eth::RpcNodeCore};

impl<N: RpcNodeCore, Rpc: RpcConvert> BaseEthApi<N, Rpc> {
    /// Populates additive `postStateRoot` and `postWithdrawalsRoot` fields when
    /// `ParentPostStateCommitment` (`DeferredStateRoot`) is active at `header`'s timestamp.
    ///
    /// Both fields are omitted pre-fork, serialized as `null` while block `n` is within the
    /// latest `k` tip blocks (or non-canonical), and populated from header `n + k` once it lands.
    pub fn populate_deferred_post_roots(
        &self,
        header: &mut BaseHeaderResponse,
        block_hash: B256,
    ) -> Result<(), EthApiError>
    where
        N::Provider: ChainSpecProvider<ChainSpec: Upgrades> + HeaderProvider + BlockHashReader,
    {
        let provider = self.eth_api().provider();
        let chain_spec = provider.chain_spec();
        let timestamp = header.timestamp();
        if !chain_spec
            .is_feature_active_at_timestamp(BaseFeature::ParentPostStateCommitment, timestamp)
        {
            return Ok(());
        }
        let message_root_active =
            chain_spec.is_feature_active_at_timestamp(BaseFeature::L2ToL1MessageRoot, timestamp);
        let lag = self.deferred_state_root_lag();
        let committing = if lag > 0
            && provider.block_hash(header.number()).map_err(EthApiError::from)? == Some(block_hash)
        {
            header
                .number()
                .checked_add(lag)
                .map(|target| provider.header_by_number(target).map_err(EthApiError::from))
                .transpose()?
                .flatten()
        } else {
            None
        };
        header.post_state_root = Some(committing.as_ref().map(BlockHeader::state_root));
        if message_root_active {
            header.post_withdrawals_root =
                Some(committing.as_ref().and_then(BlockHeader::withdrawals_root));
        }
        Ok(())
    }
}

impl<N, Rpc> EthBlocks for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    N::Provider: ChainSpecProvider<ChainSpec: Upgrades> + HeaderProvider + BlockHashReader,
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
        self.populate_deferred_post_roots(&mut header, block.hash())?;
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
        let block_hash = block.hash();
        let mut block = block.clone_into_rpc_block(
            full.into(),
            |tx, tx_info| self.converter().fill(tx, tx_info),
            |header, size| self.converter().convert_header(header, Some(size)),
        )?;
        block.header.timestamp_ms = timestamp_ms;
        self.populate_deferred_post_roots(&mut block.header, block_hash)?;
        Ok(Some(block))
    }
}

impl<N, Rpc> LoadBlock for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
}
