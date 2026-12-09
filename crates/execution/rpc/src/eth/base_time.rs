//! Cached `BaseTime` timestamp extraction for RPC responses.

use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex, PoisonError},
};

use alloy_primitives::BlockHash;
use base_common_consensus::BaseTransaction;
use base_protocol::BaseTimeUpdateTx;
use lru::LruCache;
use reth_primitives_traits::BlockBody as _;
use reth_storage_api::{BlockReader, errors::ProviderError};

/// Number of blocks whose `BaseTime` timestamps are retained.
const BASE_TIME_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();

/// Cache of validated `BaseTime` timestamps keyed by block hash.
#[derive(Clone, Debug)]
pub struct BaseTimeCache {
    timestamps: Arc<Mutex<LruCache<BlockHash, Option<u64>>>>,
}

impl Default for BaseTimeCache {
    fn default() -> Self {
        Self { timestamps: Arc::new(Mutex::new(LruCache::new(BASE_TIME_CACHE_CAPACITY))) }
    }
}

impl BaseTimeCache {
    /// Returns the validated millisecond timestamp for a block, loading its transactions on a
    /// cache miss.
    pub fn get<T, Provider>(
        &self,
        provider: &Provider,
        block_hash: BlockHash,
        block_number: u64,
        block_timestamp: u64,
    ) -> Result<Option<u64>, ProviderError>
    where
        T: BaseTransaction,
        Provider: BlockReader<Transaction = T>,
    {
        if let Some(timestamp_ms) =
            self.timestamps.lock().unwrap_or_else(PoisonError::into_inner).get(&block_hash).copied()
        {
            return Ok(timestamp_ms);
        }

        // Transaction lookups exclude executed payloads until forkchoice makes them canonical.
        // Check pending first so promotion cannot move the block behind both reads.
        if let Some(block) = provider.pending_block()?.filter(|block| block.hash() == block_hash) {
            return Ok(self.insert_from_transactions(
                block_hash,
                block_number,
                block_timestamp,
                block.body().transactions(),
            ));
        }

        match provider.transactions_by_block(block_hash.into()) {
            Ok(Some(transactions)) => {
                return Ok(self.insert_from_transactions(
                    block_hash,
                    block_number,
                    block_timestamp,
                    &transactions,
                ));
            }
            Ok(None) | Err(ProviderError::BlockExpired { .. }) => {}
            Err(error) => return Err(error),
        }

        Ok(None)
    }

    /// Validates, caches, and returns a block's millisecond timestamp from its transactions.
    pub fn insert_from_transactions<T: BaseTransaction>(
        &self,
        block_hash: BlockHash,
        block_number: u64,
        block_timestamp: u64,
        transactions: &[T],
    ) -> Option<u64> {
        let timestamp_ms =
            BaseTimeUpdateTx::extract_timestamp_ms(transactions, block_number, block_timestamp)
                .ok();
        self.timestamps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put(block_hash, timestamp_ms);
        timestamp_ms
    }
}

#[cfg(test)]
mod tests {
    //! Timestamp cache coverage, including a scripted promotion between provider reads.
    //! A hand-written provider is needed to mutate shared state across distinct trait methods.

    use std::{
        ops::{RangeBounds, RangeInclusive},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    use alloy_consensus::{BlockBody, Header, Sealable, transaction::TransactionMeta};
    use alloy_eips::BlockHashOrNumber;
    use alloy_primitives::{Address, B256, BlockHash, BlockNumber, TxHash, TxNumber};
    use base_common_consensus::{BaseBlock, BasePrimitives, BaseTxEnvelope, TxDeposit};
    use base_protocol::BaseTimeUpdateTx;
    use reth_chainspec::ChainInfo;
    use reth_db_api::models::StoredBlockBodyIndices;
    use reth_execution_types::RecoveredBlockAndExecutionOutput;
    use reth_primitives_traits::{RecoveredBlock, SealedHeader};
    use reth_provider::test_utils::MockEthProvider;
    use reth_storage_api::{
        BlockBodyIndicesProvider, BlockHashReader, BlockNumReader, BlockReader, BlockSource,
        HeaderProvider, ReceiptProvider, TransactionVariant, TransactionsProvider,
        errors::provider::ProviderResult,
    };

    use super::BaseTimeCache;

    #[test]
    fn extracts_and_caches_validated_block_timestamp() {
        let block_number = 9;
        let block_hash = B256::repeat_byte(1);
        let transactions = vec![
            TxDeposit::default().seal_slow().into(),
            BaseTimeUpdateTx::new(600).unwrap().into_deposit_tx(block_number).into(),
        ];
        let block = BaseBlock {
            header: Header { number: block_number, timestamp: 42, ..Default::default() },
            body: BlockBody { transactions, ..Default::default() },
        };
        let provider = MockEthProvider::<BasePrimitives>::new();
        provider.add_block(block_hash, block.clone());
        let cache = BaseTimeCache::default();

        assert_eq!(
            cache.get::<BaseTxEnvelope, _>(&provider, block_hash, block_number, 42).unwrap(),
            Some(42_600)
        );

        provider.blocks.lock().clear();
        assert_eq!(
            cache.get::<BaseTxEnvelope, _>(&provider, block_hash, block_number, 42).unwrap(),
            Some(42_600)
        );
        assert_eq!(
            cache
                .get::<BaseTxEnvelope, _>(&provider, B256::repeat_byte(2), block_number, 42)
                .unwrap(),
            None
        );

        let previously_missing_hash = B256::repeat_byte(2);
        provider.add_block(previously_missing_hash, block);
        assert_eq!(
            cache
                .get::<BaseTxEnvelope, _>(&provider, previously_missing_hash, block_number, 42)
                .unwrap(),
            Some(42_600)
        );
    }

    /// Returns the timestamp when the pending block becomes canonical between provider reads.
    #[test]
    fn resolves_timestamp_during_promotion() {
        let provider = PromotingProvider {
            canonical: AtomicBool::new(false),
            block: BaseBlock {
                header: Header { number: 9, timestamp: 42, ..Default::default() },
                body: BlockBody {
                    transactions: vec![
                        TxDeposit::default().seal_slow().into(),
                        BaseTimeUpdateTx::new(600).unwrap().into_deposit_tx(9).into(),
                    ],
                    ..Default::default()
                },
            },
        };
        assert_eq!(
            BaseTimeCache::default()
                .get::<BaseTxEnvelope, _>(&provider, B256::repeat_byte(1), 9, 42)
                .unwrap(),
            Some(42_600),
            "the timestamp must remain available as the block becomes canonical"
        );
    }

    /// A scripted provider is needed because the shared mock cannot change state between reads.
    /// Every first lookup promotes the block; subsequent canonical lookups can read its body.
    struct PromotingProvider {
        canonical: AtomicBool,
        block: BaseBlock,
    }
    impl BlockHashReader for PromotingProvider {
        fn block_hash(&self, _number: u64) -> ProviderResult<Option<B256>> {
            Ok(None)
        }

        fn canonical_hashes_range(
            &self,
            _start: BlockNumber,
            _end: BlockNumber,
        ) -> ProviderResult<Vec<B256>> {
            Ok(Vec::new())
        }
    }
    impl BlockNumReader for PromotingProvider {
        fn chain_info(&self) -> ProviderResult<ChainInfo> {
            Ok(ChainInfo::default())
        }

        fn best_block_number(&self) -> ProviderResult<BlockNumber> {
            Ok(0)
        }

        fn last_block_number(&self) -> ProviderResult<BlockNumber> {
            Ok(0)
        }

        fn block_number(&self, _hash: B256) -> ProviderResult<Option<BlockNumber>> {
            Ok(None)
        }
    }
    impl BlockBodyIndicesProvider for PromotingProvider {
        fn block_body_indices(&self, _num: u64) -> ProviderResult<Option<StoredBlockBodyIndices>> {
            Ok(None)
        }

        fn block_body_indices_range(
            &self,
            _range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<StoredBlockBodyIndices>> {
            Ok(Vec::new())
        }
    }
    impl HeaderProvider for PromotingProvider {
        type Header = Header;

        fn header(&self, _block_hash: BlockHash) -> ProviderResult<Option<Self::Header>> {
            Ok(None)
        }

        fn header_by_number(&self, _num: u64) -> ProviderResult<Option<Self::Header>> {
            Ok(None)
        }

        fn headers_range(
            &self,
            _range: impl RangeBounds<BlockNumber>,
        ) -> ProviderResult<Vec<Self::Header>> {
            Ok(Vec::new())
        }

        fn sealed_header(
            &self,
            _number: BlockNumber,
        ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
            Ok(None)
        }

        fn sealed_headers_while(
            &self,
            _range: impl RangeBounds<BlockNumber>,
            _predicate: impl FnMut(&SealedHeader<Self::Header>) -> bool,
        ) -> ProviderResult<Vec<SealedHeader<Self::Header>>> {
            Ok(Vec::new())
        }
    }
    impl TransactionsProvider for PromotingProvider {
        type Transaction = BaseTxEnvelope;

        fn transaction_id(&self, _tx_hash: TxHash) -> ProviderResult<Option<TxNumber>> {
            Ok(None)
        }

        fn transaction_by_id(&self, _id: TxNumber) -> ProviderResult<Option<Self::Transaction>> {
            Ok(None)
        }

        fn transaction_by_id_unhashed(
            &self,
            _id: TxNumber,
        ) -> ProviderResult<Option<Self::Transaction>> {
            Ok(None)
        }

        fn transaction_by_hash(&self, _hash: TxHash) -> ProviderResult<Option<Self::Transaction>> {
            Ok(None)
        }

        fn transaction_by_hash_with_meta(
            &self,
            _hash: TxHash,
        ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta)>> {
            Ok(None)
        }

        fn transactions_by_block(
            &self,
            _block_id: BlockHashOrNumber,
        ) -> ProviderResult<Option<Vec<Self::Transaction>>> {
            let was_canonical = self.canonical.swap(true, Ordering::SeqCst);
            Ok(was_canonical.then(|| self.block.body.transactions.clone()))
        }

        fn transactions_by_block_range(
            &self,
            _range: impl RangeBounds<BlockNumber>,
        ) -> ProviderResult<Vec<Vec<Self::Transaction>>> {
            Ok(Vec::default())
        }

        fn transactions_by_tx_range(
            &self,
            _range: impl RangeBounds<TxNumber>,
        ) -> ProviderResult<Vec<Self::Transaction>> {
            Ok(Vec::default())
        }

        fn senders_by_tx_range(
            &self,
            _range: impl RangeBounds<TxNumber>,
        ) -> ProviderResult<Vec<Address>> {
            Ok(Vec::default())
        }

        fn transaction_sender(&self, _id: TxNumber) -> ProviderResult<Option<Address>> {
            Ok(None)
        }
    }
    impl ReceiptProvider for PromotingProvider {
        type Receipt = base_common_consensus::BaseReceipt;

        fn receipt(&self, _id: TxNumber) -> ProviderResult<Option<Self::Receipt>> {
            Ok(None)
        }

        fn receipt_by_hash(&self, _hash: TxHash) -> ProviderResult<Option<Self::Receipt>> {
            Ok(None)
        }

        fn receipts_by_block(
            &self,
            _block: BlockHashOrNumber,
        ) -> ProviderResult<Option<Vec<Self::Receipt>>> {
            Ok(None)
        }

        fn receipts_by_tx_range(
            &self,
            _range: impl RangeBounds<TxNumber>,
        ) -> ProviderResult<Vec<Self::Receipt>> {
            Ok(Vec::new())
        }

        fn receipts_by_block_range(
            &self,
            _block_range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<Vec<Self::Receipt>>> {
            Ok(Vec::new())
        }
    }
    impl BlockReader for PromotingProvider {
        type Block = BaseBlock;

        fn find_block_by_hash(
            &self,
            _hash: B256,
            _source: BlockSource,
        ) -> ProviderResult<Option<Self::Block>> {
            Ok(None)
        }

        fn block(&self, _id: BlockHashOrNumber) -> ProviderResult<Option<Self::Block>> {
            Ok(None)
        }

        fn pending_block(&self) -> ProviderResult<Option<Arc<RecoveredBlock<Self::Block>>>> {
            self.canonical.store(true, Ordering::SeqCst);
            Ok(None)
        }

        fn pending_block_and_receipts(
            &self,
        ) -> ProviderResult<Option<RecoveredBlockAndExecutionOutput<Self::Block, Self::Receipt>>>
        {
            Ok(None)
        }

        fn recovered_block(
            &self,
            _id: BlockHashOrNumber,
            _transaction_kind: TransactionVariant,
        ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
            Ok(None)
        }

        fn sealed_block_with_senders(
            &self,
            _id: BlockHashOrNumber,
            _transaction_kind: TransactionVariant,
        ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
            Ok(None)
        }

        fn block_range(
            &self,
            _range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<Self::Block>> {
            Ok(Vec::new())
        }

        fn block_with_senders_range(
            &self,
            _range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
            Ok(Vec::new())
        }

        fn recovered_block_range(
            &self,
            _range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
            Ok(Vec::new())
        }

        fn block_by_transaction_id(&self, _id: TxNumber) -> ProviderResult<Option<BlockNumber>> {
            Ok(None)
        }
    }
}
