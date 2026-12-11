//! Local-first, archive-on-prune `eth_` JSON-RPC handlers.
//!
//! Each handler queries the local node first and routes to the external archive only when the
//! node's own data for the request is pruned (including local answers over pruned receipts that
//! visibly omit required Base deposit fields). Number-addressed failures in the pruned range,
//! resolved-hash archive failures, and unresolved hash lookups when local `TransactionLookup` is
//! pruned or indexed return EIP-4444 (`4444`, `"pruned history unavailable"`). `null` is returned
//! only for a genuine miss.
//!
//! - [`mod@boundary`]: EIP-4444 error mapping, prune classification, hash-lookup fail-closed
//!   policy, and `eth_feeHistory` limit validation.
//! - [`mod@routing`]: local-first / archive-on-prune routing for blocks, transactions, receipts,
//!   and point state reads.
//! - [`mod@queries`]: range queries (`eth_getLogs` and `eth_feeHistory`) across archive and local
//!   boundaries.

use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex, PoisonError},
};

use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{Address, B256, Bytes, U64, U256};
use alloy_rpc_types_eth::{FeeHistory, Filter, FilterBlockOption, FilterId, Index};
use alloy_serde::JsonStorageKey;
use base_archive::HistoryReader;
use base_common_consensus::BaseTxEnvelope;
use base_common_rpc_types::{
    BaseBlockResponse, BaseHeaderResponse, BaseLogResponse, BaseTransactionReceipt,
    BaseTransactionRequest, Transaction,
};
use base_execution_base_tx_rpc::TxBaseEthApiOverrideServer;
use jsonrpsee::{
    core::{RpcResult, async_trait},
    proc_macros::rpc,
};
use lru::LruCache;
use reth_rpc_eth_api::{EngineEthFilter, EthApiServer, EthFilterApiServer, QueryLimits};
use tracing::debug;

use crate::{
    AnswerNeeds, ArchiveConverter, ArchiveProvider, NegativeTxCache, RetentionCache, StateDomain,
};

mod boundary;
pub use boundary::{ArchiveRpcBoundary, FeeHistoryLimits, HashLookupPolicy};

mod routing;

mod queries;
pub use queries::FEE_HISTORY_CHUNK;

/// The archive-backed `eth_` methods.
#[rpc(server, namespace = "eth")]
pub trait ArchiveEthApi {
    /// `eth_getBlockByNumber`.
    #[method(name = "getBlockByNumber")]
    async fn block_by_number(
        &self,
        number: BlockNumberOrTag,
        full: bool,
    ) -> RpcResult<Option<BaseBlockResponse>>;

    /// `eth_getBlockByHash`.
    #[method(name = "getBlockByHash")]
    async fn block_by_hash(&self, hash: B256, full: bool) -> RpcResult<Option<BaseBlockResponse>>;

    /// `eth_getBlockTransactionCountByNumber`.
    #[method(name = "getBlockTransactionCountByNumber")]
    async fn block_transaction_count_by_number(
        &self,
        number: BlockNumberOrTag,
    ) -> RpcResult<Option<U256>>;

    /// `eth_getBlockTransactionCountByHash`.
    #[method(name = "getBlockTransactionCountByHash")]
    async fn block_transaction_count_by_hash(&self, hash: B256) -> RpcResult<Option<U256>>;

    /// `eth_getTransactionByHash`.
    #[method(name = "getTransactionByHash")]
    async fn transaction_by_hash(&self, hash: B256) -> RpcResult<Option<Transaction>>;

    /// `eth_getTransactionByBlockHashAndIndex`.
    #[method(name = "getTransactionByBlockHashAndIndex")]
    async fn transaction_by_block_hash_and_index(
        &self,
        hash: B256,
        index: Index,
    ) -> RpcResult<Option<Transaction>>;

    /// `eth_getTransactionByBlockNumberAndIndex`.
    #[method(name = "getTransactionByBlockNumberAndIndex")]
    async fn transaction_by_block_number_and_index(
        &self,
        number: BlockNumberOrTag,
        index: Index,
    ) -> RpcResult<Option<Transaction>>;

    /// `eth_getTransactionReceipt`.
    #[method(name = "getTransactionReceipt")]
    async fn transaction_receipt(&self, hash: B256) -> RpcResult<Option<BaseTransactionReceipt>>;

    /// `eth_getBlockReceipts`.
    #[method(name = "getBlockReceipts")]
    async fn block_receipts(
        &self,
        block: BlockId,
    ) -> RpcResult<Option<Vec<BaseTransactionReceipt>>>;

    /// `eth_getLogs`.
    #[method(name = "getLogs")]
    async fn logs(&self, filter: Filter) -> RpcResult<Vec<BaseLogResponse>>;

    /// `eth_getBalance`.
    #[method(name = "getBalance")]
    async fn balance(&self, address: Address, block: Option<BlockId>) -> RpcResult<U256>;

    /// `eth_getStorageAt`.
    #[method(name = "getStorageAt")]
    async fn storage_at(
        &self,
        address: Address,
        slot: JsonStorageKey,
        block: Option<BlockId>,
    ) -> RpcResult<B256>;

    /// `eth_getTransactionCount`, preserving the Base `nonce_key` extension.
    #[method(name = "getTransactionCount")]
    async fn transaction_count(
        &self,
        address: Address,
        block: Option<BlockId>,
        nonce_key: Option<U256>,
    ) -> RpcResult<U256>;

    /// `eth_getCode`.
    #[method(name = "getCode")]
    async fn code(&self, address: Address, block: Option<BlockId>) -> RpcResult<Bytes>;

    /// `eth_feeHistory`.
    #[method(name = "feeHistory")]
    async fn fee_history(
        &self,
        block_count: U64,
        newest_block: BlockNumberOrTag,
        reward_percentiles: Option<Vec<f64>>,
    ) -> RpcResult<FeeHistory>;

    /// `eth_newFilter`.
    #[method(name = "newFilter")]
    async fn new_filter(&self, filter: Filter) -> RpcResult<FilterId>;

    /// `eth_getFilterLogs`.
    #[method(name = "getFilterLogs")]
    async fn filter_logs(&self, id: FilterId) -> RpcResult<Vec<BaseLogResponse>>;

    /// `eth_uninstallFilter`.
    #[method(name = "uninstallFilter")]
    async fn uninstall_filter(&self, id: FilterId) -> RpcResult<bool>;
}

/// The node's `eth_` handler with Base response types.
pub trait LocalEthApi:
    EthApiServer<
        BaseTransactionRequest,
        Transaction,
        BaseBlockResponse,
        BaseTransactionReceipt,
        BaseHeaderResponse,
        BaseTxEnvelope,
    > + Send
    + Sync
    + 'static
{
}

impl<T> LocalEthApi for T where
    T: EthApiServer<
            BaseTransactionRequest,
            Transaction,
            BaseBlockResponse,
            BaseTransactionReceipt,
            BaseHeaderResponse,
            BaseTxEnvelope,
        > + Send
        + Sync
        + 'static
{
}

/// Block identity resolved by the local node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalIdentity {
    /// Block number.
    pub number: u64,
    /// Expected block hash when addressed by hash.
    pub hash: Option<B256>,
}

/// How a block-level request addresses its target block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Addressed {
    /// By block number.
    Number(u64),
    /// By block hash.
    Hash(B256),
}

/// Read-only view of the local transaction pool used to keep pending-tx polling off the archive.
pub trait PendingPool: Send + Sync + std::fmt::Debug + 'static {
    /// Whether `hash` is currently in the local pool.
    fn contains(&self, hash: &B256) -> bool;
}

impl<T: reth_transaction_pool::TransactionPool + std::fmt::Debug + 'static> PendingPool for T {
    fn contains(&self, hash: &B256) -> bool {
        reth_transaction_pool::TransactionPool::contains(self, hash)
    }
}

/// Capacity of [`ArchiveEth::log_filters`] for `eth_getFilterLogs` archive routing.
pub const LOG_FILTERS: NonZeroUsize = NonZeroUsize::new(4_096).expect("non-zero");

/// Local-first, archive-on-prune implementation of [`ArchiveEthApiServer`].
#[derive(Debug)]
pub struct ArchiveEth<Eth, F, N, P> {
    /// The node's `eth_` handler.
    pub eth: Eth,
    /// The node's filter handler.
    pub filter: F,
    /// The Base transaction `eth_getTransactionCount` override.
    pub base_tx: N,
    /// Local node provider.
    pub provider: P,
    /// Shared backend-agnostic archive reader.
    pub archive: Arc<dyn HistoryReader>,
    /// Base RPC response converter.
    pub converter: ArchiveConverter,
    /// Node log/block query limits.
    pub limits: QueryLimits,
    /// Node `eth_feeHistory` reward block-count and percentile limits.
    pub fee_history_limits: FeeHistoryLimits,
    /// Whether local `TransactionLookup` pruning is configured on this node.
    pub lookup_pruning: bool,
    /// TTL-cached local retention checkpoints.
    pub retention: RetentionCache,
    /// Local transaction pool.
    pub pool: Arc<dyn PendingPool>,
    /// Filter criteria remembered by id for `eth_getFilterLogs` archive routing.
    pub log_filters: Mutex<LruCache<FilterId, Filter>>,
    /// Short-TTL negative cache for unknown tx hashes when local `TransactionLookup` is pruned.
    pub negative_tx_hashes: Arc<NegativeTxCache>,
}

#[async_trait]
impl<Eth, F, N, P> ArchiveEthApiServer for ArchiveEth<Eth, F, N, P>
where
    Eth: LocalEthApi,
    F: EngineEthFilter<BaseLogResponse> + EthFilterApiServer<Transaction, BaseLogResponse>,
    N: TxBaseEthApiOverrideServer,
    P: ArchiveProvider,
{
    async fn block_by_number(
        &self,
        number: BlockNumberOrTag,
        full: bool,
    ) -> RpcResult<Option<BaseBlockResponse>> {
        let number = Self::normalize_tag(number);
        let local = EthApiServer::block_by_number(&self.eth, number, full).await;
        let Some(n) = Self::explicit_number(number) else { return local };
        self.route_block(local, Addressed::Number(n), full).await
    }

    async fn block_by_hash(&self, hash: B256, full: bool) -> RpcResult<Option<BaseBlockResponse>> {
        let local = EthApiServer::block_by_hash(&self.eth, hash, full).await;
        self.route_block(local, Addressed::Hash(hash), full).await
    }

    async fn block_transaction_count_by_number(
        &self,
        number: BlockNumberOrTag,
    ) -> RpcResult<Option<U256>> {
        let number = Self::normalize_tag(number);
        let local = EthApiServer::block_transaction_count_by_number(&self.eth, number).await;
        let Some(n) = Self::explicit_number(number) else { return local };
        self.route_block_tx_count(local, Addressed::Number(n)).await
    }

    async fn block_transaction_count_by_hash(&self, hash: B256) -> RpcResult<Option<U256>> {
        let local = EthApiServer::block_transaction_count_by_hash(&self.eth, hash).await;
        self.route_block_tx_count(local, Addressed::Hash(hash)).await
    }

    async fn transaction_by_hash(&self, hash: B256) -> RpcResult<Option<Transaction>> {
        let local = EthApiServer::transaction_by_hash(&self.eth, hash).await;
        self.routed_transaction(
            hash,
            local,
            |tx| {
                tx.block_number.zip(tx.block_hash).filter(|(number, _)| {
                    self.converter.transaction_incomplete(tx, || self.block_timestamp(*number))
                })
            },
            |block, index| Ok(self.converter.transaction(block, index)),
        )
        .await
    }

    async fn transaction_by_block_hash_and_index(
        &self,
        hash: B256,
        index: Index,
    ) -> RpcResult<Option<Transaction>> {
        let local = EthApiServer::transaction_by_block_hash_and_index(&self.eth, hash, index).await;
        self.route_tx_by_index(local, Addressed::Hash(hash), index).await
    }

    async fn transaction_by_block_number_and_index(
        &self,
        number: BlockNumberOrTag,
        index: Index,
    ) -> RpcResult<Option<Transaction>> {
        let number = Self::normalize_tag(number);
        let local =
            EthApiServer::transaction_by_block_number_and_index(&self.eth, number, index).await;
        let Some(n) = Self::explicit_number(number) else { return local };
        self.route_tx_by_index(local, Addressed::Number(n), index).await
    }

    async fn transaction_receipt(&self, hash: B256) -> RpcResult<Option<BaseTransactionReceipt>> {
        let local = EthApiServer::transaction_receipt(&self.eth, hash).await;
        self.routed_transaction(
            hash,
            local,
            |r| r.inner.block_number.zip(r.inner.block_hash).filter(|_| self.receipt_incomplete(r)),
            |block, index| self.converter.receipt(block, index),
        )
        .await
    }

    async fn block_receipts(
        &self,
        block: BlockId,
    ) -> RpcResult<Option<Vec<BaseTransactionReceipt>>> {
        let block = Self::normalize_block_id(block);
        let local = EthApiServer::block_receipts(&self.eth, block).await;
        let addressed = match block {
            BlockId::Number(number) => match Self::explicit_number(number) {
                Some(n) => Addressed::Number(n),
                None => return local,
            },
            BlockId::Hash(hash) => Addressed::Hash(hash.block_hash),
        };
        let incomplete = |receipts: &Vec<BaseTransactionReceipt>| {
            receipts.iter().find(|r| self.receipt_incomplete(r)).and_then(|r| r.inner.block_number)
        };
        self.routed(local, AnswerNeeds::Deposits, addressed, incomplete, |block| {
            self.converter.receipts(block).map(Some)
        })
        .await
    }

    async fn logs(&self, filter: Filter) -> RpcResult<Vec<BaseLogResponse>> {
        let filter = Self::normalize_filter(filter);
        let local = EngineEthFilter::logs(&self.filter, filter.clone(), self.limits).await;
        let Err(err) = &local else { return local };
        match filter.block_option {
            FilterBlockOption::AtBlockHash(hash) => {
                match self.provider.block_number(hash).ok().flatten() {
                    Some(number) if ArchiveRpcBoundary::is_pruned(err) => {
                        self.archived_hash_logs(&filter, hash, number).await
                    }
                    _ => local,
                }
            }
            FilterBlockOption::Range { .. } if ArchiveRpcBoundary::is_pruned(err) => {
                self.archived_logs(filter).await
            }
            FilterBlockOption::Range { .. } => local,
        }
    }

    async fn balance(&self, address: Address, block: Option<BlockId>) -> RpcResult<U256> {
        let block = block.map(Self::normalize_block_id);
        self.routed_state(
            block,
            StateDomain::Account,
            async || EthApiServer::balance(&self.eth, address, block).await,
            async |number| {
                Ok(self
                    .archive
                    .account_at(address, number)
                    .await?
                    .map(|a| a.balance)
                    .unwrap_or_default())
            },
        )
        .await
    }

    async fn storage_at(
        &self,
        address: Address,
        slot: JsonStorageKey,
        block: Option<BlockId>,
    ) -> RpcResult<B256> {
        let block = block.map(Self::normalize_block_id);
        let key = slot.as_b256();
        self.routed_state(
            block,
            StateDomain::Storage,
            async || EthApiServer::storage_at(&self.eth, address, slot, block).await,
            async |number| Ok(B256::from(self.archive.storage_at(address, key, number).await?)),
        )
        .await
    }

    async fn transaction_count(
        &self,
        address: Address,
        block: Option<BlockId>,
        nonce_key: Option<U256>,
    ) -> RpcResult<U256> {
        let block = block.map(Self::normalize_block_id);
        if nonce_key.is_some_and(|key| !key.is_zero()) {
            return TxBaseEthApiOverrideServer::get_transaction_count(
                &self.base_tx,
                address,
                block,
                nonce_key,
            )
            .await;
        }
        self.routed_state(
            block,
            StateDomain::Account,
            async || {
                TxBaseEthApiOverrideServer::get_transaction_count(
                    &self.base_tx,
                    address,
                    block,
                    nonce_key,
                )
                .await
            },
            async |number| {
                Ok(U256::from(
                    self.archive
                        .account_at(address, number)
                        .await?
                        .map(|a| a.nonce)
                        .unwrap_or_default(),
                ))
            },
        )
        .await
    }

    async fn code(&self, address: Address, block: Option<BlockId>) -> RpcResult<Bytes> {
        let block = block.map(Self::normalize_block_id);
        self.routed_state(
            block,
            StateDomain::Account,
            async || EthApiServer::get_code(&self.eth, address, block).await,
            async |number| self.archive.code_at(address, number).await,
        )
        .await
    }

    async fn fee_history(
        &self,
        block_count: U64,
        newest_block: BlockNumberOrTag,
        reward_percentiles: Option<Vec<f64>>,
    ) -> RpcResult<FeeHistory> {
        let newest_block = Self::normalize_tag(newest_block);
        let local = EthApiServer::fee_history(
            &self.eth,
            block_count,
            newest_block,
            reward_percentiles.clone(),
        )
        .await;
        let (Err(_), Some(percentiles)) = (&local, reward_percentiles) else {
            return local;
        };
        if percentiles.is_empty() {
            return local;
        }
        let Some((start, end, count)) = self.fee_history_limits.resolve_range(
            block_count.to::<u64>(),
            newest_block,
            &percentiles,
            &self.provider,
        ) else {
            return local;
        };
        if start < self.fresh_retention().first_complete() {
            debug!(
                start,
                end,
                count,
                "node refused fee history over pruned body or receipt range; reading archive"
            );
            return self
                .archived_fee_history(U64::from(count), BlockNumberOrTag::Number(end), percentiles)
                .await;
        }
        local
    }

    async fn new_filter(&self, filter: Filter) -> RpcResult<FilterId> {
        let filter = Self::normalize_filter(filter);
        let id = EthFilterApiServer::new_filter(&self.filter, filter.clone()).await?;
        self.log_filters.lock().unwrap_or_else(PoisonError::into_inner).put(id.clone(), filter);
        Ok(id)
    }

    async fn filter_logs(&self, id: FilterId) -> RpcResult<Vec<BaseLogResponse>> {
        let local = EthFilterApiServer::filter_logs(&self.filter, id.clone()).await;
        let Err(err) = &local else { return local };
        if !ArchiveRpcBoundary::is_pruned(err) {
            return local;
        }
        let filter =
            self.log_filters.lock().unwrap_or_else(PoisonError::into_inner).get(&id).cloned();
        match filter {
            Some(filter) => ArchiveEthApiServer::logs(self, filter).await,
            None => local,
        }
    }

    async fn uninstall_filter(&self, id: FilterId) -> RpcResult<bool> {
        self.log_filters.lock().unwrap_or_else(PoisonError::into_inner).pop(&id);
        EthFilterApiServer::uninstall_filter(&self.filter, id).await
    }
}
