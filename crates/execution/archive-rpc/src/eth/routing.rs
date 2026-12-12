//! Local-first, archive-on-prune routing helpers for block, transaction, receipt, and state
//! reads on [`ArchiveEth`].

use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{B256, U256};
use alloy_rpc_types_eth::{Filter, FilterBlockOption, Index};
use base_archive::{ArchiveDomain, ArchiveError, HashLookup};
use base_common_rpc_types::{BaseBlockResponse, BaseTransactionReceipt, Transaction};
use jsonrpsee::{core::RpcResult, types::ErrorObjectOwned};
use tracing::debug;

use super::{Addressed, ArchiveEth, ArchiveRpcBoundary, HashLookupPolicy, LocalIdentity};
use crate::{
    AnswerNeeds, ArchiveConverter, ArchiveProvider, HashMiss, LocalRetention, PreparedBlock,
    StateDomain,
};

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
    pub async fn route_block(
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
    pub async fn route_block_tx_count(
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
    pub async fn route_tx_by_index(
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
                let err = err.clone();
                return self.routed_transaction_error(hash, local, &err, build).await;
            }
        };
        self.routed_transaction_miss(hash, local, miss, build).await
    }

    /// Handles a non-typed local transaction read error by checking if it raced local pruning.
    async fn routed_transaction_error<T>(
        &self,
        hash: B256,
        local: RpcResult<Option<T>>,
        err: &ErrorObjectOwned,
        build: impl FnOnce(&PreparedBlock, usize) -> Result<Option<T>, ArchiveError>,
    ) -> RpcResult<Option<T>> {
        let meta = self.provider.transaction_by_hash_with_meta(hash).ok().flatten();
        match meta {
            Some((_, meta)) if self.raced_prune(err, meta.block_number, AnswerNeeds::Deposits) => {
                let id = LocalIdentity { number: meta.block_number, hash: Some(meta.block_hash) };
                self.answer_transaction_at(id, hash, build).await
            }
            _ => local,
        }
    }

    /// Resolves a local `Ok(None)` or typed prune refusal for `hash` against mempool, local
    /// lookup checkpoints, and the external archive under fail-closed [`HashLookupPolicy`].
    async fn routed_transaction_miss<T>(
        &self,
        hash: B256,
        local: RpcResult<Option<T>>,
        miss: bool,
        build: impl FnOnce(&PreparedBlock, usize) -> Result<Option<T>, ArchiveError>,
    ) -> RpcResult<Option<T>> {
        let pooled = miss && self.pool.contains(&hash);
        // Check `transaction_id` first on local `Ok(None)` misses so unmined/unknown hashes (such
        // as receipt polling) avoid a redundant `transaction_by_hash_with_meta` lookup, and
        // propagate transient DB errors instead of collapsing them into "not indexed".
        let (meta, indexed) = if pooled {
            (None, false)
        } else if miss {
            let is_indexed = self
                .provider
                .transaction_id(hash)
                .map_err(|err| {
                    ArchiveRpcBoundary::error(ArchiveError::Local { reason: err.to_string() })
                })?
                .is_some();
            if is_indexed {
                let meta = self
                    .provider
                    .transaction_by_hash_with_meta(hash)
                    .ok()
                    .flatten()
                    .map(|(_, meta)| meta);
                (meta, meta.is_none())
            } else {
                (None, false)
            }
        } else {
            let meta = self
                .provider
                .transaction_by_hash_with_meta(hash)
                .ok()
                .flatten()
                .map(|(_, meta)| meta);
            (meta, false)
        };
        let (route, lookup_pruned) = if miss {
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
        // By construction, `route` returned `HashMiss::Archive` here, so either the hash is
        // locally indexed (without body/receipts) or local tx-lookup is pruned; both fail closed
        // with EIP-4444 on unresolved archive errors.
        let policy =
            if indexed { HashLookupPolicy::LocallyIndexed } else { HashLookupPolicy::LookupPruned };
        // Only cache a miss when absence is authoritative: local returned `Ok(None)` without a
        // local index entry, and local lookup is pruned so the archive covers the pruned range.
        let cache_miss = miss && lookup_pruned && matches!(policy, HashLookupPolicy::LookupPruned);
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
    pub async fn routed_state<T>(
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
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_consensus::{Header, Signed, TxLegacy};
    use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
    use async_trait::async_trait;
    use base_archive::{
        AccountInfo, ArchivedBlock, ArchivedLog, BlockBody, HistoryReader, LogFilter,
    };
    use base_common_consensus::{BaseReceipt, BaseTxEnvelope};
    use base_execution_chainspec::BaseChainSpec;
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use lru::LruCache;
    use reth_db::tables;
    use reth_db_api::transaction::DbTxMut;
    use reth_provider::{
        PruneCheckpointWriter, RocksDBProviderFactory, providers::BlockchainProvider,
        test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode, PruneSegment};
    use reth_rpc_eth_api::QueryLimits;
    use reth_storage_api::{DBProvider, DatabaseProviderFactory, TransactionsProvider};

    use super::*;
    use crate::{
        ArchiveConverter, FeeHistoryLimits, LOG_FILTERS, NEGATIVE_TX_HASH_CAPACITY,
        NEGATIVE_TX_HASH_TTL, NegativeTxCache, PendingPool, RetentionCache,
    };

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
}
