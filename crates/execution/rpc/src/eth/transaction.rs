//! Loads and formats Base transaction RPC response.

use std::{
    collections::HashMap,
    fmt::{Debug, Formatter},
    future::Future,
    num::NonZeroUsize,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use alloy_consensus::{BlockHeader, Typed2718};
use alloy_eips::BlockId;
use alloy_primitives::{B256, BlockHash, Bytes};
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
use reth_primitives_traits::{RecoveredBlock, SignedTransaction, SignerRecoverable, WithEncoded};
use reth_rpc_eth_api::{
    EthApiTypes as _, FromEthApiError, FromEvmError, RpcConvert, RpcNodeCore, RpcNodeCoreExt,
    RpcReceipt, TxInfoMapper,
    helpers::{EthTransactions, LoadReceipt, LoadTransaction, SpawnBlocking, spec::SignersForRpc},
};
use reth_rpc_eth_types::{EthApiError, TransactionSource, block::convert_transaction_receipt};
use reth_storage_api::{
    BlockBodyIndicesProvider, BlockHashReader, BlockReader, BlockReaderIdExt, ProviderBlock,
    ProviderTx, ReceiptProvider, TransactionsProvider, errors::ProviderError,
};
use reth_transaction_pool::{
    AddedTransactionOutcome, PoolTransaction, TransactionOrigin, TransactionPool,
};
use tracing::{debug, instrument, warn};

use super::BaseTimeCache;
use crate::{BaseEthApi, BaseEthApiError, BaseInvalidTransactionError, PrunedHistoryError};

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
            this.build_transaction_receipt(tx, meta, receipt, all_receipts, block).await.map(Some)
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
                this.provider()
                    .transaction_by_hash_with_meta(hash)
                    .map_err(Self::Error::from_eth_err)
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

    /// reth's default, unless a [`PrunedHistory`](crate::PrunedHistory) hook is installed: then
    /// see [`BaseEthApi::archived_transaction_and_block`].
    async fn transaction_and_block_and_maybe_bal(
        &self,
        hash: B256,
    ) -> Result<Option<LocatedTransaction<Self::Provider>>, Self::Error> {
        if self.pruned_history().is_some() {
            return self.archived_transaction_and_block(hash).await;
        }
        let (transaction, at) = match self.transaction_by_hash_at(hash).await? {
            None => return Ok(None),
            Some(res) => res,
        };

        // Note: this is always either hash or pending
        let block_hash = match at {
            BlockId::Hash(hash) => hash.block_hash,
            _ => return Ok(None),
        };
        let block_and_bal = self
            .cache()
            .get_recovered_block_and_maybe_bal(block_hash)
            .await
            .map_err(Self::Error::from_eth_err)?;
        Ok(block_and_bal.map(|(block, bal)| (transaction, block, bal)))
    }
}

impl<N, Rpc> BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives>,
{
    /// Where the node's transaction lookup and block indices place `hash`, without reading
    /// the transaction itself (its body may be pruned): `None` when the lookup has no entry.
    pub fn indexed_location(
        &self,
        hash: B256,
    ) -> Result<Option<crate::TransactionLocation>, BaseEthApiError> {
        let provider = self.provider();
        let Some(id) = provider.transaction_id(hash).map_err(BaseEthApiError::from_eth_err)? else {
            return Ok(None);
        };
        let Some(number) =
            provider.block_by_transaction_id(id).map_err(BaseEthApiError::from_eth_err)?
        else {
            return Ok(None);
        };
        let indices = provider.block_body_indices(number).map_err(BaseEthApiError::from_eth_err)?;
        let block_hash = provider.block_hash(number).map_err(BaseEthApiError::from_eth_err)?;
        Ok(indices.zip(block_hash).and_then(|(indices, block_hash)| {
            id.checked_sub(indices.first_tx_num()).map(|index| (number, block_hash, index))
        }))
    }
}

/// A mined transaction, its block and the block's cached access list.
pub type LocatedTransaction<P> = (
    TransactionSource<ProviderTx<P>>,
    Arc<RecoveredBlock<ProviderBlock<P>>>,
    Option<crate::eth::CachedBal>,
);

impl<N, Rpc> BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    /// The transaction and its block with the pruned-history hook installed. A transaction the
    /// node places (from its row, or from its lookup entry and block indices when the body is
    /// pruned) keeps that identity; only one the node cannot place is located by the hook. Its
    /// block comes from the node or, when the node pruned the body, from the hook. A pooled
    /// transaction is `None`, as in reth. An archived block has no cached BAL, and the
    /// transaction at the located index must hash to `hash` (else 4444).
    pub async fn archived_transaction_and_block(
        &self,
        hash: B256,
    ) -> Result<Option<LocatedTransaction<N::Provider>>, BaseEthApiError> {
        let Some(hook) = self.pruned_history().cloned() else { return Ok(None) };
        let local = match LoadTransaction::transaction_by_hash_at(self, hash).await {
            Ok(Some((source, BlockId::Hash(at)))) => match &source {
                TransactionSource::Block { block_number, index, .. } => {
                    Some((*block_number, at.block_hash, *index))
                }
                TransactionSource::Pool(_) => return Ok(None),
            },
            Ok(Some(_)) => return Ok(None),
            Ok(None) => None,
            Err(err) if Self::is_prune_refusal(&err) => None,
            Err(err) => return Err(err),
        };
        let local = match local {
            Some(location) => Some(location),
            None => self.spawn_blocking_io(move |this| this.indexed_location(hash)).await?,
        };
        let located = match local {
            Some(location) => Some(location),
            None => hook.transaction_location(hash).await.map_err(Self::pruned_error)?,
        };
        let Some((number, block_hash, index)) = located else { return Ok(None) };
        let cached = self
            .cache()
            .get_recovered_block_and_maybe_bal(block_hash)
            .await
            .map_err(BaseEthApiError::from_eth_err);
        let (block, bal) = match self.block_fallback(&cached) {
            None => cached?.ok_or_else(|| {
                Self::pruned_error(PrunedHistoryError::new(format!(
                    "block {number} ({block_hash}) of transaction {hash} is missing"
                )))
            })?,
            Some(hook) => {
                let block =
                    Self::pruned_block(&hook, number, block_hash).await?.ok_or_else(|| {
                        Self::pruned_error(PrunedHistoryError::new(format!(
                            "block {number} ({block_hash}) of transaction {hash} is not archived"
                        )))
                    })?;
                (block, None)
            }
        };
        let Some(transaction) = block
            .find_indexed(hash)
            .filter(|tx| tx.index() as u64 == index)
            .map(|tx| tx.recovered_tx().cloned())
        else {
            return Err(Self::pruned_error(PrunedHistoryError::new(format!(
                "block {number} does not hold transaction {hash} at index {index}"
            ))));
        };
        let source = TransactionSource::Block {
            transaction,
            index,
            block_hash,
            block_number: number,
            block_timestamp: block.timestamp(),
            base_fee: block.base_fee_per_gas(),
        };
        Ok(Some((source, block, bal)))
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
    use alloy_consensus::{Header, Receipt, Sealable};
    use base_common_consensus::{
        BaseBlock, BasePrimitives, BaseReceipt, BaseTxEnvelope, DepositReceipt, TxDeposit,
    };
    use reth_provider::test_utils::MockEthProvider;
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
