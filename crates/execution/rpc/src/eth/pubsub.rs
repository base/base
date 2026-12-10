//! Base `eth_subscribe` stream customization.

use base_common_chains::Upgrades;
use base_common_consensus::BasePrimitives;
use base_common_rpc_types::{BaseHeaderResponse, BaseRpcTypes};
use futures::StreamExt;
use reth_chain_state::CanonStateSubscriptions;
use reth_chainspec::ChainSpecProvider;
use reth_rpc_eth_api::{RpcConvert, RpcNodeCore, helpers::EthSubscriptions};
use reth_storage_api::{BlockHashReader, HeaderProvider};
use tracing::error;

use super::BaseEthApi;
use crate::BaseEthApiError;

impl<N, Rpc> EthSubscriptions for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore<Primitives = BasePrimitives>,
    N::Provider: ChainSpecProvider<ChainSpec: Upgrades> + HeaderProvider + BlockHashReader,
    Rpc: RpcConvert<Primitives = BasePrimitives, Network = BaseRpcTypes, Error = BaseEthApiError>,
{
    fn header_stream(&self) -> impl futures::Stream<Item = BaseHeaderResponse> + Send + Unpin {
        let this = self.clone();
        self.provider().canonical_state_stream().flat_map(move |new_chain| {
            let headers = new_chain
                .committed()
                .blocks_iter()
                .filter_map(|block| {
                    let mut header = this
                        .eth_api()
                        .converter()
                        .convert_header(block.clone_sealed_header(), Some(block.rlp_length()))
                        .inspect_err(|err| {
                            error!(error = %err, "failed to convert canonical header");
                        })
                        .ok()?;
                    let timestamp_ms = this.base_time_cache().insert_from_transactions(
                        block.hash(),
                        block.number,
                        block.timestamp,
                        &block.body().transactions,
                    );
                    header.timestamp_ms = timestamp_ms;
                    if let Err(err) = this.populate_deferred_post_roots(&mut header, block.hash()) {
                        error!(error = %err, hash = %block.hash(), "failed to resolve deferred post roots");
                    }
                    Some(header)
                })
                .collect::<Vec<_>>();
            futures::stream::iter(headers)
        })
    }
}
