//! Async trait definitions for RPC clients.

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, U256};
use alloy_rpc_types_eth::{EIP1186AccountProofResponse, Header};
use async_trait::async_trait;
use base_optimism_rpc::{OutputAtBlock, SyncStatus};

use super::{error::RpcResult, types::BaseHeader};

/// L1 RPC provider trait for interacting with Ethereum.
#[async_trait]
pub trait L1Provider: Send + Sync {
    /// Gets a header by block number or tag.
    async fn header_by_number(&self, block: BlockNumberOrTag) -> RpcResult<Header>;

    /// Gets a header by block hash.
    async fn header_by_hash(&self, hash: B256) -> RpcResult<Header>;

    /// Gets the ETH balance of an address at the latest block.
    async fn get_balance(&self, address: Address) -> RpcResult<U256>;
}

/// L2 RPC provider trait for interacting with Base.
#[async_trait]
pub trait L2Provider: Send + Sync {
    /// Gets an account proof via `eth_getProof`.
    async fn get_proof(
        &self,
        address: Address,
        block_hash: B256,
    ) -> RpcResult<EIP1186AccountProofResponse>;

    /// Gets a header by block number or tag.
    async fn header_by_number(&self, block: BlockNumberOrTag) -> RpcResult<BaseHeader>;
}

/// Rollup RPC provider trait for interacting with Base rollup nodes.
#[async_trait]
pub trait RollupProvider: Send + Sync {
    /// Gets the sync status via `optimism_syncStatus`.
    async fn sync_status(&self) -> RpcResult<SyncStatus>;

    /// Gets the output root at a specific L2 block via `optimism_outputAtBlock`.
    async fn output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock>;

    /// Gets the output root at a specific L2 block via `optimism_outputAtBlock`,
    /// bypassing any local cache.
    async fn fresh_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock>;
}
