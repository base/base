//! Loads and formats Base transaction RPC response.

use std::{
    collections::HashMap,
    fmt::{Debug, Formatter},
    future::Future,
    num::NonZeroUsize,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use alloy_consensus::{BlockHeader, Typed2718, transaction::TransactionMeta};
use alloy_primitives::{B256, BlockHash, Bytes, TxHash};
use alloy_rpc_types_eth::TransactionInfo;
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{
    BASE_TX_TYPE_ID, BaseTransaction, BaseTransactionInfo, DepositInfo, DepositReceiptExt,
};
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};
use futures::StreamExt;
use lru::LruCache;
use reth_chain_state::CanonStateSubscriptions;
use reth_chainspec::ChainSpecProvider;
use reth_primitives_traits::{SignedTransaction, SignerRecoverable, WithEncoded};
use reth_rpc_eth_api::{
    EthApiTypes as _, FromEthApiError, FromEvmError, RpcConvert, RpcNodeCore, RpcReceipt,
    TxInfoMapper,
    helpers::{EthTransactions, LoadReceipt, LoadTransaction, SpawnBlocking, spec::SignersForRpc},
};
use reth_rpc_eth_types::{EthApiError, TransactionSource, block::convert_transaction_receipt};
use reth_storage_api::{
    BlockNumReader, BlockReader, BlockReaderIdExt, ProviderReceipt, ProviderTx, ReceiptProvider,
    TransactionsProvider,
    errors::{ProviderError, ProviderResult},
};
use reth_transaction_pool::{
    AddedTransactionOutcome, PoolTransaction, TransactionOrigin, TransactionPool,
};
use tracing::{debug, instrument, warn};

use super::BaseTimeCache;
use crate::{BaseEthApi, BaseEthApiError, BaseInvalidTransactionError};

impl<N, Rpc> EthTransactions for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    N::Provider: BlockReaderIdExt + ChainSpecProvider<ChainSpec: Upgrades>,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    fn signers(&self) -> &SignersForRpc<Self::Provider, Self::NetworkTypes> {
        self.inner.eth_api.signers()
    }

    fn send_raw_transaction_sync_timeout(&self) -> Duration {
        self.inner.eth_api.send_raw_transaction_sync_timeout()
    }

    // Reth decodes and recovers raw RPC transactions into the pool's concrete transaction type
    // before invoking this hook. The original bytes remain available for broadcasting and
    // sequencer forwarding. `eth_sendRawTransaction` supplies a `Local` origin, so preserving
    // `origin` here intentionally applies the configured local-transaction pool policy.
    #[instrument(skip_all, fields(tx_hash = %tx.1.hash()))]
    async fn send_pool_transaction(
        &self,
        origin: TransactionOrigin,
        tx: WithEncoded<<Self::Pool as TransactionPool>::Transaction>,
    ) -> Result<B256, Self::Error> {
        let (tx, pool_transaction) = tx.split();

        if pool_transaction.consensus_ref().ty() == BASE_TX_TYPE_ID
            && !self.is_base_tx_active_at_latest()?
        {
            return Err(BaseInvalidTransactionError::TxBaseNotAccepted.into());
        }

        let tx_hash = *pool_transaction.hash();
        let _ = transaction_event!(
            producer: TransactionEventProducer::BaseRethNode,
            event_type: TransactionEventType::TxpoolSendRawTransaction,
            tx_hash: tx_hash,
            data: {
                "rpc_method" => "eth_sendRawTransaction",
            },
        );

        self.eth_api().broadcast_raw_transaction(tx.clone());

        // On Base, transactions are forwarded directly to the sequencer to be included in
        // blocks that it builds.
        if let Some(client) = self.sequencer_client() {
            debug!(target: "rpc::eth", hash = %tx_hash, "forwarding raw transaction to sequencer");
            let hash = client.forward_raw_transaction(&tx).await.inspect_err(|err| {
                    debug!(target: "rpc::eth", error = %err, hash = %tx_hash, "failed to forward raw transaction");
                })?;

            // Retain tx in local tx pool after forwarding, for local RPC usage.
            let _ = self.inner.eth_api.add_pool_transaction(origin, pool_transaction).await.inspect_err(|err| {
                warn!(target: "rpc::eth", error = %err, %hash, "successfully sent tx to sequencer, but failed to persist in local tx pool");
            });

            return Ok(hash);
        }

        let AddedTransactionOutcome { hash, .. } = self
            .inner
            .eth_api
            .add_pool_transaction(origin, pool_transaction)
            .await
            .map_err(Self::Error::from_eth_err)?;

        Ok(hash)
    }

    /// Decodes and recovers the transaction and submits it to the pool.
    ///
    /// And awaits the receipt from canonical blocks.
    fn send_raw_transaction_sync(
        &self,
        tx: Bytes,
        timeout_ms: Option<u64>,
    ) -> impl Future<Output = Result<RpcReceipt<Self::NetworkTypes>, Self::Error>> + Send {
        let this = self.clone();
        let configured_timeout = self.send_raw_transaction_sync_timeout();
        // A positive per-request timeout may shorten, but never extend, the configured maximum.
        // Zero or no timeout uses the configured value. This only bounds the wait for canonical
        // inclusion after submission; timing out does not cancel or remove the transaction.
        let timeout_duration = timeout_ms
            .filter(|timeout_ms| *timeout_ms > 0)
            .map(Duration::from_millis)
            .map(|timeout| timeout.min(configured_timeout))
            .unwrap_or(configured_timeout);
        async move {
            // Subscribe before submission so immediate inclusion cannot race the receipt listener.
            let mut canonical_stream = this.provider().canonical_state_stream();
            let hash = EthTransactions::send_raw_transaction(&this, tx).await?;
            let confirmation_timeout = || {
                Self::Error::from_eth_err(EthApiError::TransactionConfirmationTimeout {
                    hash,
                    duration: timeout_duration,
                })
            };

            tokio::time::timeout(timeout_duration, async {
                while let Some(notification) = canonical_stream.next().await {
                    let chain = notification.committed();
                    if let Some((block, tx, receipt, all_receipts)) =
                        chain.find_transaction_and_receipt_by_hash(hash)
                        && let Some(receipt) = convert_transaction_receipt(
                            block,
                            all_receipts,
                            tx,
                            receipt,
                            this.converter(),
                        )
                        .transpose()?
                    {
                        return Ok(receipt);
                    }
                }
                Err(confirmation_timeout())
            })
            .await
            .unwrap_or_else(|_elapsed| Err(confirmation_timeout()))
        }
    }

    /// Returns the transaction receipt for the given hash.
    fn transaction_receipt(
        &self,
        hash: B256,
    ) -> impl Future<Output = Result<Option<RpcReceipt<Self::NetworkTypes>>, Self::Error>> + Send
    {
        let this = self.clone();
        async move {
            let Some((tx, meta, receipt, all_receipts, block)) =
                this.load_transaction_and_receipt(hash).await?
            else {
                return Ok(None);
            };
            // Provider reads touch the database, so they stay in the blocking pool like the other
            // lookups instead of running on the async task.
            let is_canonical = this
                .spawn_blocking_io(move |this| {
                    Ok(CanonicalTxMeta::is_canonical(this.provider(), &meta)?)
                })
                .await?;
            if is_canonical {
                return this
                    .build_transaction_receipt(tx, meta, receipt, all_receipts, block)
                    .await
                    .map(Some);
            }

            // The cache updates asynchronously after a reorg, so the rejected hit may hide the
            // transaction's inclusion in the new canonical chain. Bypass the cache once.
            let Some((tx, meta, receipt, all_receipts)) = this
                .spawn_blocking_io(move |this| {
                    let Some((tx, meta, receipt, all_receipts)) =
                        CanonicalTxMeta::receipt_by_hash(this.provider(), hash)?
                    else {
                        return Ok(None);
                    };
                    let tx = this.recover_mined_transaction(tx)?;
                    Ok(Some((tx, meta, receipt, all_receipts)))
                })
                .await?
            else {
                return Ok(None);
            };
            this.build_transaction_receipt(tx, meta, receipt, Some(Arc::new(all_receipts)), None)
                .await
                .map(Some)
        }
    }
}

impl<N, Rpc> LoadTransaction for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    async fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> Result<Option<TransactionSource<ProviderTx<Self::Provider>>>, Self::Error> {
        // 1. Try to find the transaction on disk (historical blocks)
        if let Some((tx, meta)) = self
            .spawn_blocking_io(move |this| {
                Ok(CanonicalTxMeta::transaction_by_hash_with_meta(this.provider(), hash)?)
            })
            .await?
        {
            let transaction = tx
                .try_into_recovered_unchecked()
                .map_err(|_| EthApiError::InvalidTransactionSignature)?;

            return Ok(Some(TransactionSource::Block {
                transaction,
                index: meta.index,
                block_hash: meta.block_hash,
                block_number: meta.block_number,
                block_timestamp: meta.timestamp,
                base_fee: meta.base_fee,
            }));
        }

        // 2. check local pool
        if let Some(tx) = self.pool().get(&hash).map(|tx| tx.transaction.clone_into_consensus()) {
            return Ok(Some(TransactionSource::Pool(tx)));
        }

        Ok(None)
    }
}

impl<N, Rpc> BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    N::Provider: BlockReaderIdExt + ChainSpecProvider<ChainSpec: Upgrades>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    fn is_base_tx_active_at_latest(&self) -> Result<bool, BaseEthApiError> {
        let Some(header) = self.provider().latest_header()? else {
            return Ok(false);
        };
        Ok(self
            .provider()
            .chain_spec()
            .is_feature_active_at_timestamp(BaseFeature::TxBase, header.timestamp()))
    }
}

/// A canonical transaction with its metadata, its receipt, and every receipt of its block.
pub type CanonicalTxReceipt<P> =
    (ProviderTx<P>, TransactionMeta, ProviderReceipt<P>, Vec<ProviderReceipt<P>>);

/// Checks that a mined transaction's location is on the provider's current canonical chain.
///
/// The transaction-hash index of persisted blocks can briefly outlive a reorg: the new canonical
/// chain is served from memory while the replaced blocks are still being removed from storage.
/// A hash lookup may then return a transaction or receipt from a replaced block, so the metadata
/// is accepted only if its block hash is the canonical hash at its height.
#[derive(Debug, Clone, Copy)]
pub struct CanonicalTxMeta;

impl CanonicalTxMeta {
    /// Returns whether `meta.block_hash` is the canonical block at `meta.block_number`, at or
    /// below the canonical head.
    ///
    /// The hash comes from a single canonical-range read, so a provider that serves the head from
    /// memory takes it from one snapshot and returns nothing above that snapshot's head. With no
    /// block in memory the range is read from storage, which may still hold blocks above the head
    /// after it moves back to a persisted block, so the head bound is also checked on its own.
    /// Both checks must pass, so combining two views can only reject more.
    pub fn is_canonical<P: BlockNumReader>(
        provider: &P,
        meta: &TransactionMeta,
    ) -> ProviderResult<bool> {
        let number = meta.block_number;
        if number > provider.best_block_number()? {
            return Ok(false);
        }
        let hashes = provider.canonical_hashes_range(number, number.saturating_add(1))?;
        Ok(hashes.first() == Some(&meta.block_hash))
    }

    /// Returns the mined transaction with its receipt by hash only while its block is canonical.
    ///
    /// The receipt is selected from the canonical block's receipts by the transaction index,
    /// rather than looked up by hash on its own, so both describe the same inclusion.
    pub fn receipt_by_hash<P>(
        provider: &P,
        hash: TxHash,
    ) -> ProviderResult<Option<CanonicalTxReceipt<P>>>
    where
        P: BlockNumReader + TransactionsProvider + ReceiptProvider,
    {
        let Some((tx, meta)) = Self::transaction_by_hash_with_meta(provider, hash)? else {
            return Ok(None);
        };
        let Some(receipts) = provider.receipts_by_block(meta.block_hash.into())? else {
            return Ok(None);
        };
        let Some(receipt) = usize::try_from(meta.index).ok().and_then(|i| receipts.get(i)) else {
            return Ok(None);
        };
        Ok(Some((tx, meta, receipt.clone(), receipts)))
    }

    /// Returns the persisted transaction by hash only while its block is canonical.
    ///
    /// The provider searches the in-memory canonical chain first, so a hit from storage is the
    /// only one that can predate a reorg. It is dropped unless the block at its height is still
    /// the canonical one.
    pub fn transaction_by_hash_with_meta<P>(
        provider: &P,
        hash: TxHash,
    ) -> ProviderResult<Option<(ProviderTx<P>, TransactionMeta)>>
    where
        P: BlockNumReader + TransactionsProvider,
    {
        let Some((tx, meta)) = provider.transaction_by_hash_with_meta(hash)? else {
            return Ok(None);
        };
        Ok(Self::is_canonical(provider, &meta)?.then_some((tx, meta)))
    }
}

/// Number of blocks whose deposit metadata is retained by [`BaseTxInfoMapper`].
const DEPOSIT_INFO_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();

/// Deposit metadata of mined blocks keyed by block hash, then by transaction index.
pub type DepositInfoCache = Arc<Mutex<LruCache<BlockHash, Arc<HashMap<u64, DepositInfo>>>>>;

/// Base implementation of [`TxInfoMapper`].
///
/// For deposits, `deposit_nonce` and `deposit_receipt_version` are read from the receipt at the
/// transaction's index in the block it is formatted for, including the engine's pending block.
/// Deposit metadata of mined blocks is cached by block hash, so a block's receipts are read once.
/// Transactions without block context fall back to the receipt looked up by hash. Otherwise, it
/// works like regular Ethereum implementation, i.e. uses [`TransactionInfo`].
#[derive(Clone)]
pub struct BaseTxInfoMapper<Provider> {
    provider: Provider,
    base_time: BaseTimeCache,
    deposit_infos: DepositInfoCache,
}

impl<Provider> Debug for BaseTxInfoMapper<Provider> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BaseTxInfoMapper").finish()
    }
}

impl<Provider> BaseTxInfoMapper<Provider> {
    /// Creates a mapper backed by the given provider and `BaseTime` cache.
    pub fn new(provider: Provider, base_time: BaseTimeCache) -> Self {
        Self {
            provider,
            base_time,
            deposit_infos: Arc::new(Mutex::new(LruCache::new(DEPOSIT_INFO_CACHE_CAPACITY))),
        }
    }
}

impl<Provider> BaseTxInfoMapper<Provider>
where
    Provider: BlockReader<Receipt: DepositReceiptExt>,
{
    /// Returns the deposit metadata of transaction `tx_hash` from the block snapshot `tx_info`
    /// refers to.
    ///
    /// A mined transaction whose block is neither the pending block nor known to the provider
    /// yields `None` rather than metadata from whichever block holds the transaction now.
    pub fn deposit_info(
        &self,
        tx_hash: B256,
        tx_info: &TransactionInfo,
    ) -> Result<Option<DepositInfo>, ProviderError> {
        let deposit_info = |receipt: &Provider::Receipt| {
            receipt.as_deposit_receipt().map(|receipt| DepositInfo {
                deposit_receipt_version: receipt.deposit_receipt_version,
                deposit_nonce: receipt.deposit_nonce,
            })
        };

        let (Some(block_hash), Some(index)) = (tx_info.block_hash, tx_info.index) else {
            return Ok(self.provider.receipt_by_hash(tx_hash)?.as_ref().and_then(deposit_info));
        };

        if let Some(pending) = self
            .provider
            .pending_block_and_receipts()?
            .filter(|pending| pending.block().hash() == block_hash)
        {
            return Ok(pending
                .execution_output()
                .receipts
                .get(index as usize)
                .and_then(deposit_info));
        }

        if let Some(deposits) = self
            .deposit_infos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&block_hash)
            .cloned()
        {
            return Ok(deposits.get(&index).copied());
        }

        let Some(receipts) = self.provider.receipts_by_block(block_hash.into())? else {
            return Ok(None);
        };
        let deposits: Arc<HashMap<u64, DepositInfo>> = Arc::new(
            receipts
                .iter()
                .enumerate()
                .filter_map(|(i, receipt)| deposit_info(receipt).map(|info| (i as u64, info)))
                .collect(),
        );
        let info = deposits.get(&index).copied();
        self.deposit_infos.lock().unwrap_or_else(PoisonError::into_inner).put(block_hash, deposits);
        Ok(info)
    }
}

impl<T, Provider> TxInfoMapper<T> for BaseTxInfoMapper<Provider>
where
    T: BaseTransaction + SignedTransaction,
    Provider: BlockReader<Transaction = T> + ReceiptProvider<Receipt: DepositReceiptExt>,
{
    type Out = BaseTransactionInfo;
    type Err = ProviderError;

    fn try_map(&self, tx: &T, tx_info: TransactionInfo) -> Result<Self::Out, ProviderError> {
        let deposit_meta =
            if tx.is_deposit() { self.deposit_info(*tx.tx_hash(), &tx_info)? } else { None }
                .unwrap_or_default();

        let block_timestamp_ms =
            match (tx_info.block_hash, tx_info.block_number, tx_info.block_timestamp) {
                (Some(block_hash), Some(block_number), Some(block_timestamp)) => self
                    .base_time
                    .get::<T, _>(&self.provider, block_hash, block_number, block_timestamp)?,
                _ => None,
            };

        Ok(BaseTransactionInfo { inner: tx_info, deposit_meta, block_timestamp_ms })
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{Header, Receipt, Sealable, SignableTransaction, TxLegacy};
    use alloy_primitives::{Address, Signature, TxKind, U256};
    use base_common_consensus::{
        BaseBlock, BasePrimitives, BaseReceipt, BaseTxEnvelope, DepositReceipt, TxDeposit,
    };
    use reth_chain_state::{ExecutedBlock, NewCanonicalChain};
    use reth_ethereum_primitives::{Block as EthBlock, Receipt as EthReceipt, TransactionSigned};
    use reth_execution_types::{BlockExecutionOutput, BlockExecutionResult};
    use reth_primitives_traits::RecoveredBlock;
    use reth_provider::{
        BlockWriter, CanonChainTracker, DBProvider, DatabaseProviderFactory,
        providers::BlockchainProvider,
        test_utils::{MockEthProvider, MockNodeTypesWithDB, create_test_provider_factory},
    };
    use rstest::rstest;

    use super::*;

    const BLOCK_HASH: B256 = B256::repeat_byte(0xbb);
    const BLOCK_NUMBER: u64 = 5;

    fn mapper(
        deposit_nonce: Option<u64>,
        deposit_receipt_version: Option<u64>,
    ) -> BaseTxInfoMapper<MockEthProvider<BasePrimitives>> {
        let provider = MockEthProvider::<BasePrimitives>::new();
        provider.add_block(
            BLOCK_HASH,
            BaseBlock {
                header: Header { number: BLOCK_NUMBER, ..Default::default() },
                body: Default::default(),
            },
        );
        provider.add_receipts(
            BLOCK_NUMBER,
            vec![
                BaseReceipt::Legacy(Receipt::default()),
                BaseReceipt::Deposit(DepositReceipt {
                    inner: Receipt::default(),
                    deposit_nonce,
                    deposit_receipt_version,
                }),
            ],
        );
        BaseTxInfoMapper::new(provider, BaseTimeCache::default())
    }

    fn deposit_meta(
        mapper: &BaseTxInfoMapper<MockEthProvider<BasePrimitives>>,
        block_hash: B256,
        index: u64,
    ) -> DepositInfo {
        let tx: BaseTxEnvelope = TxDeposit::default().seal_slow().into();
        let tx_info = TransactionInfo {
            block_hash: Some(block_hash),
            index: Some(index),
            ..Default::default()
        };
        mapper.try_map(&tx, tx_info).unwrap().deposit_meta
    }

    #[rstest]
    #[case::post_canyon(Some(7), Some(1))]
    #[case::pre_canyon(Some(7), None)]
    #[case::pre_regolith(None, None)]
    fn deposit_meta_comes_from_receipt_at_index_in_transaction_block(
        #[case] deposit_nonce: Option<u64>,
        #[case] deposit_receipt_version: Option<u64>,
    ) {
        assert_eq!(
            deposit_meta(&mapper(deposit_nonce, deposit_receipt_version), BLOCK_HASH, 1),
            DepositInfo { deposit_nonce, deposit_receipt_version }
        );
    }

    #[rstest]
    #[case::unknown_block(B256::repeat_byte(0xcc), 1)]
    #[case::non_deposit_receipt(BLOCK_HASH, 0)]
    #[case::index_out_of_range(BLOCK_HASH, 2)]
    fn deposit_meta_is_absent_without_deposit_receipt_in_transaction_block(
        #[case] block_hash: B256,
        #[case] index: u64,
    ) {
        assert_eq!(
            deposit_meta(&mapper(Some(7), Some(1)), block_hash, index),
            DepositInfo::default()
        );
    }

    const FORK_POINT: u64 = 1;
    const PERSISTED_HEAD: u64 = 4;
    const REPLACED_NUMBER: u64 = 3;

    fn chain_block_hash(number: u64, fork: u8) -> B256 {
        let mut hash = [0; 32];
        hash[0] = number as u8;
        hash[1] = fork;
        B256::new(hash)
    }

    fn chain_tx(nonce: u64) -> TransactionSigned {
        TxLegacy {
            chain_id: Some(1),
            nonce,
            gas_price: 1,
            gas_limit: 21_000,
            to: TxKind::Call(Address::ZERO),
            value: U256::ZERO,
            input: Bytes::new(),
        }
        .into_signed(Signature::test_signature())
        .into()
    }

    /// Receipt of the transaction at `index` in an in-memory block, told apart by its gas.
    fn chain_receipt(index: usize) -> EthReceipt {
        EthReceipt {
            success: true,
            cumulative_gas_used: 21_000 * (index as u64 + 1),
            ..Default::default()
        }
    }

    /// Block `number` of chain `fork`; every fork shares the blocks up to [`FORK_POINT`].
    fn chain_block(number: u64, fork: u8) -> RecoveredBlock<EthBlock> {
        chain_block_with_txs(number, fork, Vec::new())
    }

    /// [`chain_block`] carrying `txs`, with one sender per transaction.
    fn chain_block_with_txs(
        number: u64,
        fork: u8,
        txs: Vec<TransactionSigned>,
    ) -> RecoveredBlock<EthBlock> {
        let fork = if number <= FORK_POINT { 0 } else { fork };
        let parent_fork = if number <= FORK_POINT + 1 { 0 } else { fork };
        let senders = vec![Address::ZERO; txs.len()];
        let mut block = EthBlock::default();
        block.header.number = number;
        block.header.parent_hash = chain_block_hash(number.saturating_sub(1), parent_fork);
        block.body.transactions = txs;
        RecoveredBlock::new(block, senders, chain_block_hash(number, fork))
    }

    /// A reorg whose replaced blocks are still readable from storage, the window between
    /// publishing a new canonical chain and finishing its removal.
    ///
    /// The persisted chain holds `ancestor_tx` at [`FORK_POINT`] and `stale_tx` in block
    /// [`REPLACED_NUMBER`]; the in-memory fork replaces everything above [`FORK_POINT`], with
    /// `fork_tx` in its block [`REPLACED_NUMBER`].
    struct ForkFixture {
        provider: BlockchainProvider<MockNodeTypesWithDB>,
        ancestor_tx: TxHash,
        stale_tx: TxHash,
        fork_tx: TxHash,
    }

    /// The chain persisted up to [`PERSISTED_HEAD`], with `ancestor_tx` at [`FORK_POINT`] and
    /// `stale_tx` in block [`REPLACED_NUMBER`], before any block is held in memory.
    fn persisted_provider(
        ancestor_tx: &TransactionSigned,
        stale_tx: &TransactionSigned,
    ) -> BlockchainProvider<MockNodeTypesWithDB> {
        let factory = create_test_provider_factory();
        let provider_rw = factory.database_provider_rw().unwrap();
        for number in 0..=PERSISTED_HEAD {
            let block = match number {
                FORK_POINT => chain_block_with_txs(number, 0, vec![ancestor_tx.clone()]),
                REPLACED_NUMBER => chain_block_with_txs(number, 0, vec![stale_tx.clone()]),
                _ => chain_block(number, 0),
            };
            provider_rw.insert_block(&block).unwrap();
        }
        provider_rw.commit().unwrap();
        BlockchainProvider::new(factory).unwrap()
    }

    fn fork_fixture(fork_head: u64) -> ForkFixture {
        let (ancestor_tx, stale_tx, fork_tx) = (chain_tx(0), chain_tx(1), chain_tx(2));
        let hashes = (ancestor_tx.tx_hash(), stale_tx.tx_hash(), fork_tx.tx_hash());

        let provider = persisted_provider(&ancestor_tx, &stale_tx);
        let fork: Vec<_> = (FORK_POINT + 1..=fork_head)
            .map(|number| {
                if number == REPLACED_NUMBER {
                    chain_block_with_txs(number, 1, vec![fork_tx.clone()])
                } else {
                    chain_block(number, 1)
                }
            })
            .collect();
        provider.set_canonical_head(fork.last().unwrap().clone_sealed_header());
        provider.canonical_in_memory_state().update_chain(NewCanonicalChain::Commit {
            new: fork
                .into_iter()
                .map(|block| {
                    let receipts =
                        (0..block.body().transactions.len()).map(chain_receipt).collect();
                    ExecutedBlock {
                        recovered_block: Arc::new(block),
                        execution_output: Arc::new(BlockExecutionOutput {
                            result: BlockExecutionResult { receipts, ..Default::default() },
                            state: Default::default(),
                        }),
                        ..Default::default()
                    }
                })
                .collect(),
        });

        ForkFixture { provider, ancestor_tx: *hashes.0, stale_tx: *hashes.1, fork_tx: *hashes.2 }
    }

    fn is_canonical(provider: &impl BlockNumReader, block: &RecoveredBlock<EthBlock>) -> bool {
        let meta = TransactionMeta {
            block_hash: block.hash(),
            block_number: block.number,
            ..Default::default()
        };
        CanonicalTxMeta::is_canonical(provider, &meta).unwrap()
    }

    #[test]
    fn mined_transaction_from_block_replaced_at_same_height_is_not_canonical() {
        let provider = fork_fixture(PERSISTED_HEAD).provider;

        assert!(is_canonical(&provider, &chain_block(FORK_POINT, 0)));
        assert!(is_canonical(&provider, &chain_block(3, 1)));
        assert!(is_canonical(&provider, &chain_block(PERSISTED_HEAD, 1)));
        assert!(!is_canonical(&provider, &chain_block(3, 0)));
        assert!(!is_canonical(&provider, &chain_block(PERSISTED_HEAD, 0)));
    }

    #[test]
    fn mined_transaction_above_canonical_head_is_not_canonical() {
        let provider = fork_fixture(PERSISTED_HEAD - 1).provider;

        assert!(is_canonical(&provider, &chain_block(PERSISTED_HEAD - 1, 1)));
        assert!(!is_canonical(&provider, &chain_block(PERSISTED_HEAD, 0)));
    }

    #[test]
    fn replaced_transaction_hash_is_not_served_after_a_same_height_reorg() {
        let ForkFixture { provider, stale_tx, .. } = fork_fixture(PERSISTED_HEAD);

        // The fixture reproduces the leak: the persisted index still resolves the replaced
        // transaction to the abandoned block.
        let (_, stale_meta) = provider
            .transaction_by_hash_with_meta(stale_tx)
            .unwrap()
            .expect("the persisted index must still hold the replaced transaction");
        assert_eq!(stale_meta.block_hash, chain_block_hash(REPLACED_NUMBER, 0));

        // The transaction lookup drops it, and so does the receipt lookup, which accepts a
        // receipt only when its transaction's metadata is canonical.
        assert!(
            CanonicalTxMeta::transaction_by_hash_with_meta(&provider, stale_tx).unwrap().is_none(),
            "a replaced transaction must not resolve as mined"
        );
        assert!(
            !CanonicalTxMeta::is_canonical(&provider, &stale_meta).unwrap(),
            "a replaced transaction must not keep a receipt"
        );
    }

    #[test]
    fn persisted_transaction_above_canonical_head_is_not_served_without_memory_blocks() {
        let stale_tx = chain_tx(1);
        let provider = persisted_provider(&chain_tx(0), &stale_tx);
        // Rewind the head below the persisted tip while the in-memory chain stays empty, so
        // the persisted blocks above the head are still readable.
        let head = chain_block(REPLACED_NUMBER - 1, 0);
        provider.set_canonical_head(head.clone_sealed_header());
        assert_eq!(provider.best_block_number().unwrap(), REPLACED_NUMBER - 1);

        let (_, stale_meta) = provider
            .transaction_by_hash_with_meta(*stale_tx.tx_hash())
            .unwrap()
            .expect("the persisted index must still hold the transaction above the head");
        assert_eq!(stale_meta.block_number, REPLACED_NUMBER);

        assert!(
            CanonicalTxMeta::transaction_by_hash_with_meta(&provider, *stale_tx.tx_hash())
                .unwrap()
                .is_none(),
            "a transaction above the canonical head must not resolve as mined"
        );
        assert!(is_canonical(&provider, &head));
    }

    #[test]
    fn canonical_transaction_hashes_are_still_served() {
        let ForkFixture { provider, ancestor_tx, fork_tx, .. } = fork_fixture(PERSISTED_HEAD);

        let (_, ancestor_meta) =
            CanonicalTxMeta::transaction_by_hash_with_meta(&provider, ancestor_tx)
                .unwrap()
                .expect("a transaction below the fork point must stay resolvable");
        assert_eq!(ancestor_meta.block_hash, chain_block_hash(FORK_POINT, 0));

        let (_, fork_meta) = CanonicalTxMeta::transaction_by_hash_with_meta(&provider, fork_tx)
            .unwrap()
            .expect("a transaction in the replacement fork must stay resolvable");
        assert_eq!(fork_meta.block_hash, chain_block_hash(REPLACED_NUMBER, 1));
    }

    #[test]
    fn canonical_receipt_is_read_from_the_including_block() {
        let ForkFixture { provider, fork_tx, .. } = fork_fixture(PERSISTED_HEAD);

        let (tx, meta, receipt, all_receipts) =
            CanonicalTxMeta::receipt_by_hash(&provider, fork_tx)
                .unwrap()
                .expect("a transaction in the replacement fork must keep its receipt");
        assert_eq!(*tx.tx_hash(), fork_tx);
        assert_eq!(meta.block_hash, chain_block_hash(REPLACED_NUMBER, 1));
        assert_eq!(meta.index, 0);
        assert_eq!(receipt, chain_receipt(0));
        assert_eq!(all_receipts, vec![chain_receipt(0)]);
    }

    #[test]
    fn deposit_meta_is_reused_for_a_block_once_its_receipts_are_read() {
        let mapper = mapper(Some(7), Some(1));
        let expected = DepositInfo { deposit_nonce: Some(7), deposit_receipt_version: Some(1) };
        assert_eq!(deposit_meta(&mapper, BLOCK_HASH, 1), expected);

        mapper.provider.receipts.lock().clear();
        assert_eq!(deposit_meta(&mapper, BLOCK_HASH, 1), expected);
        assert_eq!(deposit_meta(&mapper, BLOCK_HASH, 0), DepositInfo::default());
    }
}
