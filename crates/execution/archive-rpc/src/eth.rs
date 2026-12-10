//! Local-first, archive-on-prune `eth_` JSON-RPC handlers.
//!
//! Each handler queries the local node first and routes to the external archive only when the
//! node's own data for the request is pruned (including local answers over pruned receipts that
//! visibly omit required Base deposit fields). Number-addressed failures in the pruned range,
//! resolved-hash archive failures, and unresolved hash lookups when local `TransactionLookup` is
//! pruned or indexed return EIP-4444 (`4444`, `"pruned history unavailable"`). `null` is returned
//! only for a genuine miss.

use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex, PoisonError},
};

use alloy_consensus::BlockHeader;
use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{Address, B256, Bytes, U64, U256};
use alloy_rpc_types_eth::{
    FeeHistory, Filter, FilterBlockOption, FilterId, Index, error::EthRpcErrorCode,
};
use alloy_serde::JsonStorageKey;
use base_archive::{ArchiveDomain, ArchiveError, HashLookup, HistoryReader, LogFilter};
use base_common_consensus::BaseTxEnvelope;
use base_common_rpc_types::{
    BaseBlockResponse, BaseHeaderResponse, BaseLogResponse, BaseTransactionReceipt,
    BaseTransactionRequest, Transaction,
};
use base_execution_base_tx_rpc::TxBaseEthApiOverrideServer;
use futures::{StreamExt, TryStreamExt};
use jsonrpsee::{
    core::{RpcResult, async_trait},
    proc_macros::rpc,
    types::{ErrorObjectOwned, error::INVALID_PARAMS_CODE},
};
use lru::LruCache;
use reth_rpc_eth_api::{EngineEthFilter, EthApiServer, EthFilterApiServer, QueryLimits};
use reth_rpc_eth_types::{
    EthApiError, fee_history::calculate_reward_percentiles_for_block,
    gas_oracle::GasPriceOracleConfig,
};
use reth_storage_api::errors::provider::ProviderError;
use tracing::debug;

use crate::{
    AnswerNeeds, ArchiveConverter, ArchiveProvider, HashMiss, LocalRetention, NegativeTxCache,
    PreparedBlock, RetentionCache, StateDomain,
};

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

/// Single conversion boundary from archive errors to JSON-RPC errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveRpcBoundary;

impl ArchiveRpcBoundary {
    /// Message prefix for EIP-4444 archive errors.
    pub const PRUNED: &'static str = "pruned history unavailable";

    /// Converts an archive error: limit violations map to invalid params; all other failures map
    /// to EIP-4444 (`4444`).
    pub fn error(err: ArchiveError) -> ErrorObjectOwned {
        match err {
            ArchiveError::LimitExceeded { .. } => {
                ErrorObjectOwned::owned(INVALID_PARAMS_CODE, err.to_string(), None::<()>)
            }
            err => ErrorObjectOwned::owned(
                EthRpcErrorCode::PrunedHistory.code(),
                format!("{}: {err}", Self::PRUNED),
                None::<()>,
            ),
        }
    }

    /// Renders reth's `QueryExceedsMaxResults` error.
    pub fn too_many_logs(max: usize, from: u64, to: u64) -> ErrorObjectOwned {
        ErrorObjectOwned::owned(
            INVALID_PARAMS_CODE,
            format!("query exceeds max results {max}, retry with the range {from}-{to}"),
            None::<()>,
        )
    }

    /// Renders reth's `QueryExceedsMaxBlocks` error.
    pub fn too_many_blocks(max: u64) -> ErrorObjectOwned {
        ErrorObjectOwned::owned(
            INVALID_PARAMS_CODE,
            format!("query exceeds max block range {max}"),
            None::<()>,
        )
    }

    /// Enforces `--rpc.max-logs-per-response` on a combined multi-block log result.
    pub fn check_max_logs(
        max: Option<usize>,
        logs: &[BaseLogResponse],
        from: u64,
        to: u64,
    ) -> RpcResult<()> {
        let Some(max) = max else { return Ok(()) };
        if from == to || logs.len() <= max {
            return Ok(());
        }
        Err(Self::crossed_max_logs(max, from, logs[max].inner.block_number.unwrap_or(from)))
    }

    /// Renders reth's max-logs error when `crossing` is the first block past `max`.
    pub fn crossed_max_logs(max: usize, from: u64, crossing: u64) -> ErrorObjectOwned {
        let retry_to = if crossing == from { from } else { crossing - 1 };
        Self::too_many_logs(max, from, retry_to)
    }

    /// Extracts the suggested upper block from reth's max-results error message.
    pub fn retry_to(err: &ErrorObjectOwned) -> Option<u64> {
        if err.code() != INVALID_PARAMS_CODE
            || !err.message().starts_with("query exceeds max results")
        {
            return None;
        }
        err.message().rsplit('-').next()?.parse().ok()
    }

    /// Whether `err` is an EIP-4444 pruned-history error.
    pub fn is_pruned(err: &ErrorObjectOwned) -> bool {
        err.code() == EthRpcErrorCode::PrunedHistory.code()
    }

    /// Whether a non-4444, non-invalid-params local error for block `number` raced the pruner,
    /// confirmed by a fresh retention read.
    pub fn raced_prune(
        err: &ErrorObjectOwned,
        number: u64,
        needs: AnswerNeeds,
        retention: &RetentionCache,
        read: impl FnOnce() -> LocalRetention,
    ) -> bool {
        !Self::is_pruned(err)
            && err.code() != INVALID_PARAMS_CODE
            && retention.refresh(read).incomplete(number, needs)
    }

    /// Whether the node refused a state read at `number` because local state history is pruned.
    pub fn is_state_pruned(err: &ErrorObjectOwned, number: u64) -> bool {
        let expected =
            ErrorObjectOwned::from(EthApiError::from(ProviderError::StateAtBlockPruned(number)));
        (err.code() == expected.code() && err.message() == expected.message())
            || Self::is_insufficient_changesets(err)
    }

    /// Whether `err` is reth's degenerate `InsufficientChangesets` internal error.
    pub fn is_insufficient_changesets(err: &ErrorObjectOwned) -> bool {
        err.code() == jsonrpsee::types::error::INTERNAL_ERROR_CODE
            && err.message().starts_with("insufficient changesets to revert to block #")
    }

    /// Selects the response for a hash-addressed lookup after a local miss.
    ///
    /// When `policy` is [`HashLookupPolicy::LookupPruned`], an unresolved archive failure fails
    /// closed with EIP-4444 instead of returning local `null`. When `policy` is
    /// [`HashLookupPolicy::LocallyIndexed`], both misses and unresolved failures fail closed with
    /// EIP-4444 because the local node already confirmed the transaction exists.
    pub fn by_hash<T>(
        local: RpcResult<Option<T>>,
        archived: HashLookup<T>,
        policy: HashLookupPolicy,
    ) -> RpcResult<Option<T>> {
        match archived {
            HashLookup::Found(found) => Ok(Some(found)),
            HashLookup::Miss => match policy {
                HashLookupPolicy::LocallyIndexed => Err(Self::error(ArchiveError::unavailable(
                    ArchiveDomain::TxHash,
                    "transaction is indexed locally but absent from the archive",
                ))),
                HashLookupPolicy::LocalAuthoritative | HashLookupPolicy::LookupPruned => local,
            },
            HashLookup::Unresolved(err) => match policy {
                HashLookupPolicy::LocalAuthoritative => local,
                HashLookupPolicy::LookupPruned | HashLookupPolicy::LocallyIndexed => {
                    Err(Self::error(err))
                }
            },
            HashLookup::Failed(err) => Err(Self::error(err)),
        }
    }
}

/// Local certainty when routing a transaction-hash miss to the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashLookupPolicy {
    /// Local lookup is unpruned and did not index the hash: unresolved failures keep local `null`.
    LocalAuthoritative,
    /// Local lookup is pruned: unresolved archive failures must fail closed with EIP-4444.
    LookupPruned,
    /// Local index confirms the hash exists: archive misses and unresolved failures fail closed
    /// with EIP-4444.
    LocallyIndexed,
}

/// Node-configured limits for `eth_feeHistory` with reward percentiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeHistoryLimits {
    /// Maximum block count when `reward_percentiles` is requested
    /// (`GasPriceOracleConfig::max_block_history`).
    pub max_block_history: u64,
    /// Maximum number of reward percentiles
    /// (`GasPriceOracleConfig::max_reward_percentile_count`).
    pub max_reward_percentile_count: u64,
}

impl Default for FeeHistoryLimits {
    fn default() -> Self {
        let config = GasPriceOracleConfig::default();
        Self {
            max_block_history: config.max_block_history,
            max_reward_percentile_count: config.max_reward_percentile_count,
        }
    }
}

impl FeeHistoryLimits {
    /// Whether `percentiles` satisfies reth's count, `[0, 100]` range, and monotonic-order rules.
    pub fn validate_percentiles(&self, percentiles: &[f64]) -> bool {
        percentiles.len() as u64 <= self.max_reward_percentile_count
            && !percentiles.iter().any(|p| !(0.0..=100.0).contains(p))
            && !percentiles.windows(2).any(|w| w[0] > w[1])
    }

    /// Validates `eth_feeHistory` reward parameters against `provider` and returns the capped
    /// inclusive block range `(start, end, effective_count)`, matching reth's `EthFees::fee_history`.
    ///
    /// Returns `None` when `block_count` is zero, `percentiles` are invalid, `newest_block` lies
    /// beyond head, or `newest_block` does not resolve locally so the caller keeps reth's error.
    pub fn resolve_range<P: ArchiveProvider>(
        &self,
        block_count: u64,
        newest_block: BlockNumberOrTag,
        percentiles: &[f64],
        provider: &P,
    ) -> Option<(u64, u64, u64)> {
        if block_count == 0 || !self.validate_percentiles(percentiles) {
            return None;
        }
        let capped_count = block_count.min(self.max_block_history);
        if capped_count == 0 {
            return None;
        }
        let newest =
            if newest_block.is_pending() { BlockNumberOrTag::Latest } else { newest_block };
        if let BlockNumberOrTag::Number(requested) = newest {
            let best = provider.best_block_number().ok()?;
            if requested > best {
                return None;
            }
        }
        let end = provider.block_number_for_id(newest.into()).ok()??;
        let effective_count = capped_count.min(end.saturating_add(1));
        let start = end.saturating_sub(effective_count - 1);
        Some((start, end, effective_count))
    }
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

/// Blocks per archive `eth_feeHistory` range chunk and concurrent chunks in flight.
pub const FEE_HISTORY_CHUNK: (u64, usize) = (32, 4);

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

impl<Eth, F, N, P> ArchiveEth<Eth, F, N, P>
where
    P: ArchiveProvider,
{
    /// Rewrites `Earliest` to `Number(0)` so reth does not substitute its local pruned floor
    /// (`earliest_block_number()`) in place of genesis before the archive can serve block `0`.
    pub const fn normalize_tag(tag: BlockNumberOrTag) -> BlockNumberOrTag {
        match tag {
            BlockNumberOrTag::Earliest => BlockNumberOrTag::Number(0),
            other => other,
        }
    }

    /// Rewrites `BlockId::Number(BlockNumberOrTag::Earliest)` to block `0`.
    pub const fn normalize_block_id(block: BlockId) -> BlockId {
        match block {
            BlockId::Number(tag) => BlockId::Number(Self::normalize_tag(tag)),
            other => other,
        }
    }

    /// Rewrites `Earliest` bounds in a range [`Filter`] to block `0`.
    pub fn normalize_filter(mut filter: Filter) -> Filter {
        if let FilterBlockOption::Range { from_block, to_block } = &mut filter.block_option {
            *from_block = from_block.map(Self::normalize_tag);
            *to_block = to_block.map(Self::normalize_tag);
        }
        filter
    }

    /// Resolves a block tag that names an explicit historical number (`Number(n)` or `Earliest`).
    pub const fn explicit_number(tag: BlockNumberOrTag) -> Option<u64> {
        match tag {
            BlockNumberOrTag::Number(n) => Some(n),
            BlockNumberOrTag::Earliest => Some(0),
            _ => None,
        }
    }

    /// Cached local retention checkpoints.
    pub fn local_retention(&self) -> LocalRetention {
        self.retention.get(|| LocalRetention::read(&self.provider))
    }

    /// Fresh local retention checkpoints, bypassing the TTL cache.
    pub fn fresh_retention(&self) -> LocalRetention {
        self.retention.refresh(|| LocalRetention::read(&self.provider))
    }

    /// [`ArchiveRpcBoundary::raced_prune`] against this node's provider.
    pub fn raced_prune(&self, err: &ErrorObjectOwned, number: u64, needs: AnswerNeeds) -> bool {
        let raced = ArchiveRpcBoundary::raced_prune(err, number, needs, &self.retention, || {
            LocalRetention::read(&self.provider)
        });
        if raced {
            debug!(number, "local read raced pruner; serving from archive");
        }
        raced
    }

    /// Whether `needs` data for `number` is pruned now (reading fresh if cached says retained).
    pub fn pruned_now(&self, number: u64, needs: AnswerNeeds) -> bool {
        self.retention.replace_local(true, number, needs, || LocalRetention::read(&self.provider))
    }

    /// Timestamp of local block `number`, if its header exists locally.
    pub fn block_timestamp(&self, number: u64) -> Option<u64> {
        self.provider.header_by_number(number).ok().flatten().map(|header| header.timestamp)
    }

    /// Whether a mined deposit receipt visibly lacks a deposit field required by its fork.
    pub fn receipt_incomplete(&self, receipt: &BaseTransactionReceipt) -> bool {
        let Some((nonce, version)) = ArchiveConverter::receipt_deposit_fields(receipt) else {
            return false;
        };
        if nonce.is_some() && version.is_some() {
            return false;
        }
        receipt.inner.block_number.and_then(|number| self.block_timestamp(number)).is_some_and(
            |timestamp| self.converter.deposit_fields_missing(timestamp, nonce, version),
        )
    }

    /// Whether a local miss for block `number` lies within the pruned local range.
    pub fn miss_may_be_pruned(&self, number: u64, needs: AnswerNeeds) -> bool {
        self.provider.best_block_number().is_ok_and(|best| number <= best)
            && self.pruned_now(number, needs)
    }

    /// Resolves the node's local identity for `addressed`.
    pub fn identity(&self, addressed: Addressed) -> Option<LocalIdentity> {
        match addressed {
            Addressed::Number(number) => Some(LocalIdentity { number, hash: None }),
            Addressed::Hash(hash) => self
                .provider
                .block_number(hash)
                .ok()
                .flatten()
                .map(|number| LocalIdentity { number, hash: Some(hash) }),
        }
    }

    /// Verifies that an archived block matches the requested hash when addressed by hash.
    pub fn require_hash(block: &PreparedBlock, expected: Option<B256>) -> Result<(), ArchiveError> {
        match expected {
            Some(expected) if block.block.hash() != expected => Err(ArchiveError::unavailable(
                ArchiveDomain::BlockHash,
                format!(
                    "archived block {} has hash {}, request named {expected}",
                    block.block.header().number,
                    block.block.hash()
                ),
            )),
            _ => Ok(()),
        }
    }

    /// Reads and prepares verified archived block `id.number`, verifying `id.hash` when set.
    pub async fn archived_at(&self, id: LocalIdentity) -> Result<PreparedBlock, ArchiveError> {
        let block =
            self.archive.block(id.number).await.map(|block| self.converter.prepare(block))?;
        Self::require_hash(&block, id.hash)?;
        Ok(block)
    }

    /// Resolves a transaction hash through the archive locator and fetches its verified block.
    ///
    /// Only consults and updates [`Self::negative_tx_hashes`] when `cache_miss` is true (local
    /// returned `Ok(None)` with no local index entry, and local lookup is pruned).
    pub async fn archived_transaction(
        &self,
        hash: B256,
        cache_miss: bool,
    ) -> HashLookup<(PreparedBlock, usize)> {
        if cache_miss && self.negative_tx_hashes.contains(hash) {
            return HashLookup::Miss;
        }
        let lookup = match self.archive.transaction_by_hash(hash).await {
            HashLookup::Found((block, index)) => {
                HashLookup::Found((self.converter.prepare(block), index))
            }
            HashLookup::Miss => HashLookup::Miss,
            HashLookup::Unresolved(err) => HashLookup::Unresolved(err),
            HashLookup::Failed(err) => HashLookup::Failed(err),
        };
        if cache_miss && matches!(lookup, HashLookup::Miss) {
            self.negative_tx_hashes.record(hash);
        }
        lookup
    }

    /// Finds the index of transaction `hash` in `block`.
    pub fn transaction_index(block: &PreparedBlock, hash: B256) -> Result<usize, ArchiveError> {
        block.block.body().transactions.iter().position(|tx| tx.tx_hash() == hash).ok_or_else(
            || {
                ArchiveError::unavailable(
                    ArchiveDomain::TxHash,
                    format!(
                        "archived block {} does not hold transaction {hash}",
                        block.block.header().number
                    ),
                )
            },
        )
    }

    /// Serves a block-level answer from the archive for `id`.
    pub async fn answer_at<T>(
        &self,
        id: LocalIdentity,
        required: bool,
        build: impl FnOnce(&PreparedBlock) -> Result<Option<T>, ArchiveError>,
    ) -> RpcResult<Option<T>> {
        let answer = self.archived_at(id).await.and_then(|block| build(&block));
        match answer {
            Ok(None) if required => Err(ArchiveRpcBoundary::error(ArchiveError::unavailable(
                ArchiveDomain::Body,
                format!("archived block {} lacks an item the node served", id.number),
            ))),
            answer => answer.map_err(ArchiveRpcBoundary::error),
        }
    }

    /// Routes a block-addressed read between local result and archive fallback.
    pub async fn routed<T>(
        &self,
        local: RpcResult<Option<T>>,
        needs: AnswerNeeds,
        addressed: Addressed,
        incomplete: impl FnOnce(&T) -> Option<u64>,
        build: impl FnOnce(&PreparedBlock) -> Result<Option<T>, ArchiveError>,
    ) -> RpcResult<Option<T>> {
        if let Ok(Some(value)) = &local {
            if needs == AnswerNeeds::Body {
                return local;
            }
            let Some(number) = incomplete(value) else { return local };
            if !self.pruned_now(number, needs) {
                return local;
            }
            debug!(number, "local answer lacks deposit fields over pruned receipts; using archive");
            let named = match addressed {
                Addressed::Hash(hash) => Some(hash),
                Addressed::Number(_) => None,
            };
            return self.answer_at(LocalIdentity { number, hash: named }, true, build).await;
        }
        let Some(id) = self.identity(addressed) else { return local };
        let miss = match &local {
            Ok(None) => true,
            Err(err) if ArchiveRpcBoundary::is_pruned(err) => false,
            Err(err) if self.raced_prune(err, id.number, needs) => false,
            Err(_) | Ok(Some(_)) => return local,
        };
        if miss && !self.miss_may_be_pruned(id.number, needs) {
            return local;
        }
        self.answer_at(id, false, build).await
    }

    /// Shared helper for `eth_getBlockByNumber` and `eth_getBlockByHash`.
    async fn route_block(
        &self,
        local: RpcResult<Option<BaseBlockResponse>>,
        addressed: Addressed,
        full: bool,
    ) -> RpcResult<Option<BaseBlockResponse>> {
        let needs = if full { AnswerNeeds::Deposits } else { AnswerNeeds::Body };
        let incomplete =
            |b: &BaseBlockResponse| self.converter.block_incomplete(b).then_some(b.header.number);
        self.routed(local, needs, addressed, incomplete, |block| {
            Ok(Some(self.converter.block(block, full)))
        })
        .await
    }

    /// Shared helper for `eth_getBlockTransactionCountByNumber` and `ByHash`.
    async fn route_block_tx_count(
        &self,
        local: RpcResult<Option<U256>>,
        addressed: Addressed,
    ) -> RpcResult<Option<U256>> {
        self.routed(
            local,
            AnswerNeeds::Body,
            addressed,
            |_| None,
            |block| Ok(Some(U256::from(block.block.body().transactions.len()))),
        )
        .await
    }

    /// Shared helper for `eth_getTransactionByBlock{Hash,Number}AndIndex`.
    async fn route_tx_by_index(
        &self,
        local: RpcResult<Option<Transaction>>,
        addressed: Addressed,
        index: Index,
    ) -> RpcResult<Option<Transaction>> {
        let incomplete = |tx: &Transaction| {
            let number = tx.block_number?;
            self.converter
                .transaction_incomplete(tx, || self.block_timestamp(number))
                .then_some(number)
        };
        self.routed(local, AnswerNeeds::Deposits, addressed, incomplete, |block| {
            Ok(self.converter.transaction(block, index.0))
        })
        .await
    }

    /// Serves a transaction read for `hash` in the block the local node placed it in.
    pub async fn answer_transaction_at<T>(
        &self,
        id: LocalIdentity,
        hash: B256,
        build: impl FnOnce(&PreparedBlock, usize) -> Result<Option<T>, ArchiveError>,
    ) -> RpcResult<Option<T>> {
        self.answer_at(id, true, |block| build(block, Self::transaction_index(block, hash)?)).await
    }

    /// Routes a transaction-hash read (`eth_getTransactionByHash`, `eth_getTransactionReceipt`).
    pub async fn routed_transaction<T>(
        &self,
        hash: B256,
        local: RpcResult<Option<T>>,
        incomplete: impl FnOnce(&T) -> Option<(u64, B256)>,
        build: impl FnOnce(&PreparedBlock, usize) -> Result<Option<T>, ArchiveError>,
    ) -> RpcResult<Option<T>> {
        let miss = match &local {
            Ok(Some(value)) => {
                let Some((number, block_hash)) = incomplete(value) else { return local };
                if !self.pruned_now(number, AnswerNeeds::Deposits) {
                    return local;
                }
                return self
                    .answer_transaction_at(
                        LocalIdentity { number, hash: Some(block_hash) },
                        hash,
                        build,
                    )
                    .await;
            }
            Ok(None) => true,
            Err(err) if ArchiveRpcBoundary::is_pruned(err) => false,
            Err(err) => {
                let meta = self.provider.transaction_by_hash_with_meta(hash).ok().flatten();
                return match meta {
                    Some((_, meta))
                        if self.raced_prune(err, meta.block_number, AnswerNeeds::Deposits) =>
                    {
                        let id = LocalIdentity {
                            number: meta.block_number,
                            hash: Some(meta.block_hash),
                        };
                        self.answer_transaction_at(id, hash, build).await
                    }
                    _ => local,
                };
            }
        };
        let pooled = miss && self.pool.contains(&hash);
        let meta = if pooled {
            None
        } else {
            self.provider.transaction_by_hash_with_meta(hash).ok().flatten().map(|(_, meta)| meta)
        };
        let mut indexed = false;
        let (route, lookup_pruned) = if miss {
            indexed = !pooled
                && meta.is_none()
                && self.provider.transaction_id(hash).ok().flatten().is_some();
            self.retention.hash_miss(
                pooled,
                meta.map(|m| m.block_number),
                indexed,
                self.lookup_pruning,
                || LocalRetention::read(&self.provider),
            )
        } else {
            (meta.map_or(HashMiss::Archive, |m| HashMiss::Mined(m.block_number)), true)
        };
        match (route, meta) {
            (HashMiss::Local, _) => return local,
            (HashMiss::Mined(number), Some(meta)) => {
                if miss && !self.pruned_now(number, AnswerNeeds::Deposits) {
                    return local;
                }
                let id = LocalIdentity { number, hash: Some(meta.block_hash) };
                return self.answer_transaction_at(id, hash, build).await;
            }
            _ => {}
        }
        let policy = if indexed {
            HashLookupPolicy::LocallyIndexed
        } else if lookup_pruned {
            HashLookupPolicy::LookupPruned
        } else {
            HashLookupPolicy::LocalAuthoritative
        };
        // Only cache a miss when absence is authoritative: local returned `Ok(None)` without a
        // local index entry, and local lookup is pruned so the archive covers the pruned range.
        let cache_miss = miss && matches!(policy, HashLookupPolicy::LookupPruned);
        let archived = match self.archived_transaction(hash, cache_miss).await {
            HashLookup::Found((block, index)) => match build(&block, index) {
                Ok(Some(answer)) => HashLookup::Found(answer),
                Ok(None) => HashLookup::Failed(ArchiveError::unavailable(
                    ArchiveDomain::TxHash,
                    "located transaction index is past the block",
                )),
                Err(err) => HashLookup::Failed(err),
            },
            HashLookup::Miss => HashLookup::Miss,
            HashLookup::Unresolved(err) => HashLookup::Unresolved(err),
            HashLookup::Failed(err) => HashLookup::Failed(err),
        };
        ArchiveRpcBoundary::by_hash(local, archived, policy)
    }

    /// Resolves a potentially pruned canonical block number for a state read.
    pub fn state_number(&self, block: Option<BlockId>) -> Option<u64> {
        if !LocalRetention::may_be_pruned(block) {
            return None;
        }
        match block? {
            BlockId::Hash(hash) => {
                let number = self.provider.block_number(hash.block_hash).ok().flatten()?;
                (self.provider.block_hash(number).ok().flatten() == Some(hash.block_hash))
                    .then_some(number)
            }
            BlockId::Number(tag) => self.provider.convert_block_number(tag).ok().flatten(),
        }
    }

    /// Serves a state read locally unless `domain` history at `block` is pruned, returning
    /// `Err(number)` when the archive should answer it.
    pub async fn local_state<T>(
        &self,
        block: Option<BlockId>,
        domain: StateDomain,
        local: impl AsyncFnOnce() -> RpcResult<T>,
    ) -> Result<RpcResult<T>, u64> {
        let number = self.state_number(block);
        if let Some(number) = number.filter(|n| self.local_retention().state_pruned(*n, domain)) {
            return Err(number);
        }
        let answer = local().await;
        match (&answer, number) {
            (Err(err), Some(number))
                if ArchiveRpcBoundary::is_pruned(err)
                    || ArchiveRpcBoundary::is_state_pruned(err, number) =>
            {
                debug!(number, "node refused pruned state; serving from archive");
                Err(number)
            }
            _ => Ok(answer),
        }
    }

    /// Runs a local-first, archive-on-prune state read.
    async fn routed_state<T>(
        &self,
        block: Option<BlockId>,
        domain: StateDomain,
        local: impl AsyncFnOnce() -> RpcResult<T>,
        archived: impl AsyncFnOnce(u64) -> Result<T, ArchiveError>,
    ) -> RpcResult<T> {
        let number = match self.local_state(block, domain, local).await {
            Ok(local) => return local,
            Err(number) => number,
        };
        archived(number).await.map_err(ArchiveRpcBoundary::error)
    }

    /// Resolves a log filter block bound against the local node's view of tags.
    pub fn resolve(&self, bound: Option<BlockNumberOrTag>, best: u64) -> RpcResult<u64> {
        let Some(bound) = bound.filter(|b| !b.is_pending()) else { return Ok(best) };
        let bound = Self::normalize_tag(bound);
        Ok(self
            .provider
            .convert_block_number(bound)
            .map_err(|err| ErrorObjectOwned::from(EthApiError::from(err)))?
            .unwrap_or(best))
    }

    /// Converts a JSON-RPC [`Filter`] over `[from, to]` into an archive [`LogFilter`].
    pub fn log_filter(filter: &Filter, from: u64, to: u64) -> LogFilter {
        LogFilter {
            from,
            to,
            addresses: filter.address.iter().copied().collect(),
            topics: std::array::from_fn(|i| filter.topics[i].iter().copied().collect()),
        }
    }

    /// Reads archived logs of `filter` over `[from, to]`, enforcing optional combined `max_logs`.
    pub async fn archived_log_range(
        &self,
        filter: &Filter,
        from: u64,
        to: u64,
        cap: Option<(usize, u64, usize)>,
    ) -> RpcResult<Vec<BaseLogResponse>> {
        let log_filter = Self::log_filter(filter, from, to);
        let allowance = cap.map(|(max, _, held)| max.saturating_sub(held));
        let logs =
            self.archive.logs(&log_filter, allowance).await.map_err(|err| match (err, cap) {
                (ArchiveError::TooManyLogs { crossing, .. }, Some((max, query_from, _))) => {
                    ArchiveRpcBoundary::crossed_max_logs(max, query_from, crossing)
                }
                (err, _) => ArchiveRpcBoundary::error(err),
            })?;
        Ok(logs.iter().map(ArchiveConverter::log).collect())
    }

    /// Serves a `blockHash` log query from the archive, checking every returned log carries `hash`.
    pub async fn archived_hash_logs(
        &self,
        filter: &Filter,
        hash: B256,
        number: u64,
    ) -> RpcResult<Vec<BaseLogResponse>> {
        let logs = self.archived_log_range(filter, number, number, None).await?;
        if let Some(foreign) =
            logs.iter().find(|log| log.inner.block_hash != Some(hash)).map(|l| l.inner.block_hash)
        {
            return Err(ArchiveRpcBoundary::error(ArchiveError::unavailable(
                ArchiveDomain::BlockHash,
                format!("archived log of block {foreign:?} does not belong to {hash}"),
            )));
        }
        Ok(logs)
    }
}

impl<Eth, F, N, P> ArchiveEth<Eth, F, N, P>
where
    Eth: LocalEthApi,
    F: EngineEthFilter<BaseLogResponse> + EthFilterApiServer<Transaction, BaseLogResponse>,
    N: TxBaseEthApiOverrideServer,
    P: ArchiveProvider,
{
    /// Serves `eth_feeHistory` with reward `percentiles` across pruned archived blocks and
    /// retained local blocks (offloading local block/receipt reads onto the blocking pool), while
    /// preserving the node's reward block-count cap (`max_block_history`).
    pub async fn archived_fee_history(
        &self,
        block_count: U64,
        newest_block: BlockNumberOrTag,
        percentiles: Vec<f64>,
    ) -> RpcResult<FeeHistory> {
        let capped =
            U64::from(block_count.to::<u64>().min(self.fee_history_limits.max_block_history));
        let mut history = EthApiServer::fee_history(&self.eth, capped, newest_block, None).await?;
        let first = history.oldest_block;
        let last = first + history.gas_used_ratio.len() as u64;
        let first_local = self.fresh_retention().first_complete().clamp(first, last);
        let chunks = (first..first_local).step_by(FEE_HISTORY_CHUNK.0 as usize).map(|from| {
            let to = (from + FEE_HISTORY_CHUNK.0).min(first_local) - 1;
            let percentiles = &percentiles;
            async move {
                let blocks = self.archive.blocks_with_receipts(from, to).await?;
                Ok::<_, ArchiveError>(
                    blocks
                        .iter()
                        .map(|(header, body, receipts)| {
                            calculate_reward_percentiles_for_block(
                                percentiles,
                                header.base_fee_per_gas().unwrap_or_default(),
                                &body.transactions,
                                receipts,
                            )
                            .unwrap_or_default()
                        })
                        .collect::<Vec<_>>(),
                )
            }
        });
        let mut rewards: Vec<Vec<u128>> = futures::stream::iter(chunks)
            .buffered(FEE_HISTORY_CHUNK.1)
            .map_ok(|chunk| futures::stream::iter(chunk.into_iter().map(Ok)))
            .try_flatten()
            .try_collect()
            .await
            .map_err(ArchiveRpcBoundary::error)?;
        if first_local < last {
            let provider = self.provider.clone();
            let local_rewards = tokio::task::spawn_blocking(move || {
                let mut local = Vec::with_capacity((last - first_local) as usize);
                for number in first_local..last {
                    let block = provider.block_by_number(number);
                    let receipts = provider.receipts_by_block(number.into());
                    let (Ok(Some(block)), Ok(Some(receipts))) = (block, receipts) else {
                        return Err(ArchiveError::Local {
                            reason: format!("block {number} or its receipts are not on the node"),
                        });
                    };
                    local.push(
                        calculate_reward_percentiles_for_block(
                            &percentiles,
                            block.header.base_fee_per_gas().unwrap_or_default(),
                            &block.body.transactions,
                            &receipts,
                        )
                        .unwrap_or_default(),
                    );
                }
                Ok(local)
            })
            .await
            .map_err(|err| {
                ArchiveRpcBoundary::error(ArchiveError::Local {
                    reason: format!("fee history task failed: {err}"),
                })
            })?
            .map_err(ArchiveRpcBoundary::error)?;
            rewards.extend(local_rewards);
        }
        history.reward = Some(rewards);
        Ok(history)
    }

    /// Serves a range `eth_getLogs` split across pruned archived blocks and retained local
    /// blocks, honoring reth's max-blocks and max-logs limits with no gap.
    pub async fn archived_logs(&self, filter: Filter) -> RpcResult<Vec<BaseLogResponse>> {
        let best = self
            .provider
            .best_block_number()
            .map_err(|err| ErrorObjectOwned::from(EthApiError::from(err)))?;
        let FilterBlockOption::Range { from_block, to_block } = filter.block_option else {
            return Err(ErrorObjectOwned::owned(
                INVALID_PARAMS_CODE,
                "invalid block range params",
                None::<()>,
            ));
        };
        let (from, to) = (self.resolve(from_block, best)?, self.resolve(to_block, best)?);
        if from > to {
            return Err(ErrorObjectOwned::owned(
                INVALID_PARAMS_CODE,
                "invalid block range params",
                None::<()>,
            ));
        }
        if let Some(max) = self.limits.max_blocks_per_filter.filter(|max| to - from > *max) {
            return Err(ArchiveRpcBoundary::too_many_blocks(max));
        }
        let max_logs = self.limits.max_logs_per_response;
        let mut out = Vec::new();
        let mut archived_to = from.checked_sub(1);
        let mut first_local = self.fresh_retention().first_complete();
        for _ in 0..3 {
            let archive_from = archived_to.map_or(from, |n| n + 1);
            if archive_from < first_local && archive_from <= to {
                let archive_to = to.min(first_local - 1);
                let cap = max_logs.filter(|_| from != to).map(|max| (max, from, out.len()));
                out.extend(self.archived_log_range(&filter, archive_from, archive_to, cap).await?);
                ArchiveRpcBoundary::check_max_logs(max_logs, &out, from, to)?;
                archived_to = Some(archive_to);
            }
            if to < first_local {
                return Ok(out);
            }
            let local_from = from.max(first_local);
            let allowance = max_logs.map(|max| max.saturating_sub(out.len()));
            let local_filter = filter.clone().from_block(local_from).to_block(to);
            let limits =
                QueryLimits { max_blocks_per_filter: None, max_logs_per_response: allowance };
            match EngineEthFilter::logs(&self.filter, local_filter, limits).await {
                Ok(logs) => {
                    out.extend(logs);
                    ArchiveRpcBoundary::check_max_logs(max_logs, &out, from, to)?;
                    return Ok(out);
                }
                Err(err) if ArchiveRpcBoundary::is_pruned(&err) => {
                    let moved = self.fresh_retention().first_complete();
                    if moved <= first_local {
                        return Err(err);
                    }
                    debug!(
                        first_local,
                        moved, "node pruned further during query; extending archive"
                    );
                    first_local = moved;
                }
                Err(err) => {
                    let (Some(max), Some(suffix_retry)) =
                        (max_logs, ArchiveRpcBoundary::retry_to(&err))
                    else {
                        return Err(err);
                    };
                    if local_from == from {
                        return Err(err);
                    }
                    let crossing = if suffix_retry > local_from {
                        suffix_retry + 1
                    } else {
                        let first = filter.clone().from_block(local_from).to_block(local_from);
                        let logs =
                            EngineEthFilter::logs(&self.filter, first, QueryLimits::no_limits())
                                .await?;
                        if out.len() + logs.len() > max { local_from } else { local_from + 1 }
                    };
                    return Err(ArchiveRpcBoundary::too_many_logs(max, from, crossing - 1));
                }
            }
        }
        Err(ArchiveRpcBoundary::error(ArchiveError::unavailable(
            ArchiveDomain::Receipts,
            "the node kept pruning receipts during the query",
        )))
    }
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

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_consensus::{Header, Signed, TxLegacy};
    use alloy_primitives::{Signature, TxKind};
    use base_archive::{AccountInfo, ArchivedBlock, ArchivedLog, BlockBody};
    use base_common_consensus::{BaseBlock, BaseReceipt};
    use base_execution_chainspec::BaseChainSpec;
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use reth_db::tables;
    use reth_db_api::transaction::DbTxMut;
    use reth_primitives_traits::RecoveredBlock;
    use reth_provider::{
        BlockWriter, PruneCheckpointWriter, RocksDBProviderFactory, providers::BlockchainProvider,
        test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode, PruneSegment};
    use reth_rpc::eth::filter::EthFilterError;
    use reth_storage_api::{
        BlockNumReader, DBProvider, DatabaseProviderFactory, TransactionsProvider,
    };

    use super::*;
    use crate::{NEGATIVE_TX_HASH_CAPACITY, NEGATIVE_TX_HASH_TTL};

    struct RacingNode {
        retention: Mutex<LocalRetention>,
        pruned: LocalRetention,
        failed: AtomicBool,
        retention_reads: AtomicUsize,
    }

    impl RacingNode {
        fn new(before: LocalRetention, pruned: LocalRetention) -> Self {
            Self {
                retention: Mutex::new(before),
                pruned,
                failed: AtomicBool::new(false),
                retention_reads: AtomicUsize::new(0),
            }
        }

        fn read_block(&self) -> RpcResult<Option<u64>> {
            if self.failed.swap(true, Ordering::SeqCst) {
                return Ok(Some(1));
            }
            *self.retention.lock().unwrap() = self.pruned;
            Err(ErrorObjectOwned::owned(
                jsonrpsee::types::error::INTERNAL_ERROR_CODE,
                "No such file or directory (os error 2)",
                None::<()>,
            ))
        }

        fn read_retention(&self) -> LocalRetention {
            self.retention_reads.fetch_add(1, Ordering::SeqCst);
            *self.retention.lock().unwrap()
        }

        fn reads(&self) -> usize {
            self.retention_reads.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn raced_prune_classification_bypasses_warm_cache() {
        let before = LocalRetention::default();
        let pruned = LocalRetention { earliest_body: 5, receipts_pruned: Some(4), ..before };
        let cache = RetentionCache::new(Duration::from_secs(3600));
        let node = RacingNode::new(before, pruned);
        assert_eq!(cache.get(|| node.read_retention()), before);

        let err = node.read_block().unwrap_err();
        assert!(ArchiveRpcBoundary::raced_prune(&err, 1, AnswerNeeds::Body, &cache, || {
            node.read_retention()
        }));
        assert_eq!(node.reads(), 2);
        assert!(ArchiveRpcBoundary::raced_prune(&err, 4, AnswerNeeds::Deposits, &cache, || {
            node.read_retention()
        }));
        assert!(!ArchiveRpcBoundary::raced_prune(&err, 7, AnswerNeeds::Deposits, &cache, || {
            node.read_retention()
        }));

        let refused = ArchiveRpcBoundary::error(ArchiveError::Pruned { block: 1, earliest: 8 });
        let invalid =
            ErrorObjectOwned::owned(INVALID_PARAMS_CODE, "invalid block range params", None::<()>);
        assert!(!ArchiveRpcBoundary::raced_prune(&refused, 1, AnswerNeeds::Body, &cache, || {
            node.read_retention()
        }));
        assert!(!ArchiveRpcBoundary::raced_prune(&invalid, 1, AnswerNeeds::Body, &cache, || {
            node.read_retention()
        }));
        assert_eq!(node.reads(), 4, "4444 and invalid params do not read retention");
    }

    #[test]
    fn boundary_error_mapping_and_reth_log_limit_parity() {
        let pruned = ArchiveRpcBoundary::error(ArchiveError::Pruned { block: 1, earliest: 8 });
        assert!(ArchiveRpcBoundary::is_pruned(&pruned));
        assert_eq!(pruned.code(), 4444);
        assert!(pruned.data().is_none());

        let limit = ArchiveRpcBoundary::error(ArchiveError::LimitExceeded { reason: "x".into() });
        assert_eq!(limit.code(), INVALID_PARAMS_CODE);

        let local: RpcResult<Option<u64>> = Ok(None);
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Found(7),
                HashLookupPolicy::LookupPruned
            )
            .unwrap(),
            Some(7)
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Miss,
                HashLookupPolicy::LookupPruned
            )
            .unwrap(),
            None
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Unresolved(ArchiveError::store("range", "down")),
                HashLookupPolicy::LocalAuthoritative
            )
            .unwrap(),
            None,
            "unpruned authoritative local lookup keeps local null on unresolved failure"
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Unresolved(ArchiveError::store("range", "down")),
                HashLookupPolicy::LookupPruned
            )
            .unwrap_err()
            .code(),
            4444,
            "pruned local lookup must fail closed with 4444 on unresolved failure"
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Miss,
                HashLookupPolicy::LocallyIndexed
            )
            .unwrap_err()
            .code(),
            4444,
            "locally indexed transaction missing from archive must fail closed with 4444"
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Unresolved(ArchiveError::store("range", "down")),
                HashLookupPolicy::LocallyIndexed
            )
            .unwrap_err()
            .code(),
            4444,
            "locally indexed transaction must fail closed with 4444 on unresolved failure"
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local,
                HashLookup::Failed(ArchiveError::store("get", "down")),
                HashLookupPolicy::LocalAuthoritative
            )
            .unwrap_err()
            .code(),
            4444
        );

        let log = |block: u64| BaseLogResponse {
            inner: alloy_rpc_types_eth::Log { block_number: Some(block), ..Default::default() },
            block_timestamp_ms: None,
        };
        let logs = vec![log(3), log(3), log(5), log(9)];
        for (max, from, crossing, retry_to) in
            [(2, 1, 5, 4), (1, 3, 3, 3), (0, 1, 3, 2), (3, 1, 9, 8)]
        {
            let reth = ErrorObjectOwned::from(EthFilterError::QueryExceedsMaxResults {
                max_logs: max,
                from_block: from,
                to_block: retry_to,
            });
            let checked =
                ArchiveRpcBoundary::check_max_logs(Some(max), &logs, from, 10).unwrap_err();
            let early = ArchiveRpcBoundary::crossed_max_logs(max, from, crossing);
            assert_eq!((checked.code(), checked.message()), (reth.code(), reth.message()));
            assert_eq!((early.code(), early.message()), (reth.code(), reth.message()));
            assert_eq!(ArchiveRpcBoundary::retry_to(&reth), Some(retry_to));
        }
        assert!(ArchiveRpcBoundary::check_max_logs(Some(1), &logs[..2], 3, 3).is_ok());

        let degenerate =
            ErrorObjectOwned::from(EthApiError::from(ProviderError::InsufficientChangesets {
                requested: 5,
                available: 0..=0,
            }));
        assert!(ArchiveRpcBoundary::is_state_pruned(&degenerate, 5));
        let refusal =
            ErrorObjectOwned::from(EthApiError::from(ProviderError::StateAtBlockPruned(7)));
        assert!(ArchiveRpcBoundary::is_state_pruned(&refusal, 7));
        assert!(!ArchiveRpcBoundary::is_state_pruned(&refusal, 8));
    }

    #[derive(Debug)]
    struct EmptyPool;

    impl PendingPool for EmptyPool {
        fn contains(&self, _hash: &B256) -> bool {
            false
        }
    }

    #[derive(Debug)]
    struct ScriptedArchive {
        tx_responses: Mutex<VecDeque<HashLookup<(ArchivedBlock, usize)>>>,
        tx_calls: AtomicUsize,
    }

    impl ScriptedArchive {
        fn new(responses: impl IntoIterator<Item = HashLookup<(ArchivedBlock, usize)>>) -> Self {
            Self {
                tx_responses: Mutex::new(responses.into_iter().collect()),
                tx_calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.tx_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl HistoryReader for ScriptedArchive {
        async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError> {
            Err(ArchiveError::NotArchived { block: number, highest: None })
        }

        async fn blocks_with_receipts(
            &self,
            from: u64,
            _to: u64,
        ) -> Result<Vec<(Header, BlockBody, Vec<BaseReceipt>)>, ArchiveError> {
            Err(ArchiveError::NotArchived { block: from, highest: None })
        }

        async fn transaction_by_hash(&self, _hash: B256) -> HashLookup<(ArchivedBlock, usize)> {
            self.tx_calls.fetch_add(1, Ordering::SeqCst);
            self.tx_responses.lock().unwrap().pop_front().unwrap_or(HashLookup::Miss)
        }

        async fn logs(
            &self,
            _filter: &LogFilter,
            _max_logs: Option<usize>,
        ) -> Result<Vec<ArchivedLog>, ArchiveError> {
            Ok(Vec::new())
        }

        async fn account_at(
            &self,
            _address: Address,
            _block: u64,
        ) -> Result<Option<AccountInfo>, ArchiveError> {
            Ok(None)
        }

        async fn storage_at(
            &self,
            _address: Address,
            _key: B256,
            _block: u64,
        ) -> Result<U256, ArchiveError> {
            Ok(U256::ZERO)
        }

        async fn code_at(&self, _address: Address, _block: u64) -> Result<Bytes, ArchiveError> {
            Ok(Bytes::new())
        }

        async fn open_state(
            &self,
            block: u64,
            _hash: B256,
            _deadline: std::time::Instant,
        ) -> Result<Arc<dyn base_archive::ArchiveStateSession>, ArchiveError> {
            Err(ArchiveError::NotArchived { block, highest: None })
        }
    }

    fn dummy_archived_block() -> (ArchivedBlock, B256) {
        let tx = BaseTxEnvelope::Legacy(Signed::new_unhashed(
            TxLegacy { to: TxKind::Call(Address::ZERO), ..Default::default() },
            Signature::test_signature(),
        ));
        let tx_hash = B256::from(*tx.tx_hash());
        let header = Header { number: 1, ..Default::default() };
        let hash = header.hash_slow();
        let block = ArchivedBlock {
            header,
            hash,
            body: BlockBody { transactions: vec![tx], withdrawals: None },
            senders: vec![Address::ZERO],
            receipts: Vec::new(),
        };
        (block, tx_hash)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn routed_transaction_negative_cache_and_pruned_lookup_fail_closed() {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory =
            create_test_provider_factory_with_node_types::<BaseNode>(Arc::clone(&chain_spec));
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        let provider = BlockchainProvider::new(factory.clone()).expect("provider");

        let (block, tx_hash) = dummy_archived_block();
        let indexed_hash = B256::repeat_byte(0x11);
        let pruned_err_hash = B256::repeat_byte(0x22);
        let unknown_hash = B256::repeat_byte(0x33);

        // Insert `indexed_hash` into TransactionHashNumbers while lookup is still unpruned
        // (and no body/tx exists for tx_num 0, modeling pruned bodies with retained lookup).
        {
            let rw = factory.database_provider_rw().expect("rw");
            rw.tx_ref()
                .put::<tables::TransactionHashNumbers>(indexed_hash, 0)
                .expect("put tx hash index");
            rw.commit().expect("commit");
            factory
                .rocksdb_provider()
                .put::<tables::TransactionHashNumbers>(indexed_hash, &0)
                .expect("put rocksdb tx hash index");
        }
        assert_eq!(
            provider.transaction_id(indexed_hash).expect("tx id"),
            Some(0),
            "fixture must expose indexed_hash via transaction_id"
        );

        let archive = Arc::new(ScriptedArchive::new([
            // 1. indexed_hash: first Miss (not cached, fails closed 4444), second Found.
            HashLookup::Miss,
            HashLookup::Found((block.clone(), 0)),
            // 2. pruned_err_hash (local returned 4444): first Miss (not cached), second Found.
            HashLookup::Miss,
            HashLookup::Found((block.clone(), 0)),
            // 3. tx_hash after lookup prune written while cache is warm -> Found after refresh.
            HashLookup::Found((block.clone(), 0)),
            // 4. unknown_hash with lookup pruned + Unresolved -> 4444 (not cached).
            HashLookup::Unresolved(ArchiveError::store("range", "down")),
            // 5. unknown_hash with lookup pruned + Miss -> cached in negative_tx_hashes.
            HashLookup::Miss,
        ]));

        let api: ArchiveEth<(), (), (), _> = ArchiveEth {
            eth: (),
            filter: (),
            base_tx: (),
            provider,
            archive: Arc::clone(&archive) as Arc<dyn HistoryReader>,
            converter: ArchiveConverter::new(chain_spec),
            limits: QueryLimits::default(),
            fee_history_limits: FeeHistoryLimits::default(),
            lookup_pruning: true,
            retention: RetentionCache::new(Duration::from_secs(3600)),
            pool: Arc::new(EmptyPool),
            log_filters: Mutex::new(LruCache::new(LOG_FILTERS)),
            negative_tx_hashes: Arc::new(NegativeTxCache::new(
                NEGATIVE_TX_HASH_CAPACITY,
                NEGATIVE_TX_HASH_TTL,
            )),
        };

        // Prime retention cache while TransactionLookup is unpruned.
        assert_eq!(api.local_retention().tx_lookup_pruned, None);

        // 1. Locally indexed hash: archive miss fails closed with 4444 and is NOT negatively cached.
        let err = api
            .routed_transaction::<u64>(indexed_hash, Ok(None), |_| None, |_, i| Ok(Some(i as u64)))
            .await
            .unwrap_err();
        assert_eq!(err.code(), 4444, "indexed hash missing in archive must return 4444");
        assert!(
            !api.negative_tx_hashes.contains(indexed_hash),
            "locally indexed hash must never enter negative_tx_hashes"
        );
        let found = api
            .routed_transaction::<u64>(indexed_hash, Ok(None), |_| None, |_, i| Ok(Some(i as u64)))
            .await
            .expect("second lookup reaches archive and succeeds");
        assert_eq!(found, Some(0));

        // 2. Local returned 4444 (`!miss`): archive miss is NOT negatively cached.
        let local_pruned: RpcResult<Option<u64>> =
            Err(ArchiveRpcBoundary::error(ArchiveError::Pruned { block: 1, earliest: 5 }));
        let err = api
            .routed_transaction::<u64>(
                pruned_err_hash,
                local_pruned.clone(),
                |_| None,
                |_, i| Ok(Some(i as u64)),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), 4444);
        assert!(
            !api.negative_tx_hashes.contains(pruned_err_hash),
            "miss after local 4444 must never enter negative_tx_hashes"
        );
        let found = api
            .routed_transaction::<u64>(
                pruned_err_hash,
                local_pruned,
                |_| None,
                |_, i| Ok(Some(i as u64)),
            )
            .await
            .expect("second lookup after local 4444 reaches archive and succeeds");
        assert_eq!(found, Some(0));

        // 3. Prune TransactionLookup while the 1h RetentionCache still holds `tx_lookup_pruned: None`.
        {
            let rw = factory.database_provider_rw().expect("rw");
            rw.save_prune_checkpoint(
                PruneSegment::TransactionLookup,
                PruneCheckpoint {
                    block_number: Some(0),
                    tx_number: None,
                    prune_mode: PruneMode::Distance(64),
                },
            )
            .expect("save checkpoint");
            rw.commit().expect("commit");
        }
        let found = api
            .routed_transaction::<u64>(tx_hash, Ok(None), |_| None, |_, i| Ok(Some(i as u64)))
            .await
            .expect("stale cache refreshes when lookup_pruning=true and fetches from archive");
        assert_eq!(found, Some(0));

        // 4. With lookup pruned, Unresolved fails closed with 4444 and is NOT negatively cached.
        let err = api
            .routed_transaction::<u64>(unknown_hash, Ok(None), |_| None, |_, i| Ok(Some(i as u64)))
            .await
            .unwrap_err();
        assert_eq!(err.code(), 4444, "unresolved lookup with pruned local lookup must return 4444");
        assert!(
            !api.negative_tx_hashes.contains(unknown_hash),
            "unresolved error must never enter negative_tx_hashes"
        );

        // 5. Authoritative Miss with lookup pruned returns None and caches to absorb repeat polls.
        let calls_before = archive.calls();
        assert_eq!(
            api.routed_transaction::<u64>(
                unknown_hash,
                Ok(None),
                |_| None,
                |_, i| Ok(Some(i as u64))
            )
            .await
            .expect("authoritative miss returns null"),
            None
        );
        assert_eq!(archive.calls(), calls_before + 1);
        assert_eq!(
            api.routed_transaction::<u64>(
                unknown_hash,
                Ok(None),
                |_| None,
                |_, i| Ok(Some(i as u64))
            )
            .await
            .expect("cached miss returns null without store hit"),
            None
        );
        assert_eq!(archive.calls(), calls_before + 1, "negative cache absorbs repeat poll");
    }

    #[test]
    fn fee_history_limits_validate_cap_and_floor_routing() {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory =
            create_test_provider_factory_with_node_types::<BaseNode>(Arc::clone(&chain_spec));
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        // Insert canonical blocks 1..=10 so block_number_for_id resolves up to head 10.
        {
            let rw = factory.database_provider_rw().expect("rw");
            let mut parent = chain_spec.genesis_hash();
            for number in 1..=10u64 {
                let header = Header { number, parent_hash: parent, ..Default::default() };
                let hash = header.hash_slow();
                let block = RecoveredBlock::new_unhashed(
                    BaseBlock { header, body: Default::default() },
                    Vec::new(),
                );
                rw.insert_block(&block).expect("insert block");
                parent = hash;
            }
            rw.commit().expect("commit");
        }
        let provider = BlockchainProvider::new(factory).expect("provider");
        assert_eq!(provider.best_block_number().expect("best"), 10);

        let limits = FeeHistoryLimits { max_block_history: 4, max_reward_percentile_count: 3 };

        // Caps block_count at max_block_history (4), even when caller asks for 10 blocks.
        assert_eq!(
            limits.resolve_range(10, BlockNumberOrTag::Number(10), &[10.0, 50.0, 90.0], &provider),
            Some((7, 10, 4)),
            "block count must be capped at max_block_history"
        );
        // Clamps to genesis when end + 1 < capped block_count.
        assert_eq!(
            limits.resolve_range(10, BlockNumberOrTag::Number(1), &[50.0], &provider),
            Some((0, 1, 2)),
            "range near genesis must clamp at block 0"
        );
        // Pending resolves as Latest (10).
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Pending, &[50.0], &provider),
            Some((9, 10, 2)),
            "pending tag must resolve to latest"
        );
        // Rejects zero count, invalid/unsorted/NaN/excess percentiles, and beyond-head blocks.
        assert_eq!(limits.resolve_range(0, BlockNumberOrTag::Number(5), &[50.0], &provider), None);
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(5), &[90.0, 10.0], &provider),
            None,
            "unsorted percentiles must be rejected"
        );
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(5), &[-1.0], &provider),
            None,
            "negative percentile must be rejected"
        );
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(5), &[101.0], &provider),
            None,
            "percentile > 100 must be rejected"
        );
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(5), &[f64::NAN], &provider),
            None,
            "NaN percentile must be rejected"
        );
        assert_eq!(
            limits.resolve_range(
                2,
                BlockNumberOrTag::Number(5),
                &[10.0, 20.0, 30.0, 40.0],
                &provider
            ),
            None,
            "exceeding max_reward_percentile_count must be rejected"
        );
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(11), &[50.0], &provider),
            None,
            "beyond-head block must be rejected"
        );
    }
}
