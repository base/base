//! Loads and formats Base transaction RPC response.

use std::{
    fmt::{Debug, Formatter},
    future::Future,
    time::Duration,
};

use alloy_consensus::{BlockHeader, Typed2718};
use alloy_primitives::{B256, Bytes};
use alloy_rpc_types_eth::TransactionInfo;
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{
    BASE_TX_TYPE_ID, BaseTransaction, BaseTransactionInfo, DepositInfo, DepositReceiptExt,
};
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};
use futures::StreamExt;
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
    BlockReader, BlockReaderIdExt, ProviderTx, ReceiptProvider, TransactionsProvider,
    errors::ProviderError,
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
        if let Some(source) = self.mined_transaction_source(hash).await? {
            return Ok(Some(source));
        }

        // 2. check local pool
        if let Some(tx) = self.pool().get(&hash).map(|tx| tx.transaction.clone_into_consensus()) {
            return Ok(Some(TransactionSource::Pool(tx)));
        }

        // Included after the first disk read and already removed from the pool.
        self.mined_transaction_source(hash).await
    }
}

impl<N, Rpc> BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    /// Loads a mined transaction and its block metadata from chain storage.
    async fn mined_transaction_source(
        &self,
        hash: B256,
    ) -> Result<Option<TransactionSource<ProviderTx<N::Provider>>>, BaseEthApiError> {
        if let Some((tx, meta)) = self
            .spawn_blocking_io(move |this| {
                this.provider()
                    .transaction_by_hash_with_meta(hash)
                    .map_err(BaseEthApiError::from_eth_err)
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

/// Base implementation of [`TxInfoMapper`].
///
/// For deposits, receipt is fetched to extract `deposit_nonce` and `deposit_receipt_version`.
/// Otherwise, it works like regular Ethereum implementation, i.e. uses [`TransactionInfo`].
#[derive(Clone)]
pub struct BaseTxInfoMapper<Provider> {
    provider: Provider,
    base_time: BaseTimeCache,
}

impl<Provider> Debug for BaseTxInfoMapper<Provider> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BaseTxInfoMapper").finish()
    }
}

impl<Provider> BaseTxInfoMapper<Provider> {
    /// Creates a mapper backed by the given provider and `BaseTime` cache.
    pub const fn new(provider: Provider, base_time: BaseTimeCache) -> Self {
        Self { provider, base_time }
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
        let deposit_meta = if tx.is_deposit() {
            self.provider.receipt_by_hash(*tx.tx_hash())?.and_then(|receipt| {
                receipt.as_deposit_receipt().map(|receipt| DepositInfo {
                    deposit_receipt_version: receipt.deposit_receipt_version,
                    deposit_nonce: receipt.deposit_nonce,
                })
            })
        } else {
            None
        }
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
    //! The node double supplies two provider snapshots and a one-shot inclusion callback because
    //! the concrete provider and pool must change together between transaction lookup reads.

    use std::sync::{Arc, Mutex};

    use alloy_consensus::{Header, Transaction, TxEip1559};
    use alloy_primitives::{Address, B256, Signature, U256};
    use base_common_consensus::{
        BaseBlock, BaseBlockBody, BasePrimitives, BaseTransactionSigned, BaseTypedTransaction,
    };
    use base_common_rpc_types::BaseRpcTypes;
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_txpool::BasePooledTransaction;
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::Recovered;
    use reth_provider::test_utils::MockEthProvider;
    use reth_rpc::EthApiBuilder;
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::{RpcNodeCore, helpers::LoadTransaction, node::RpcNodeCoreAdapter};
    use reth_rpc_eth_types::TransactionSource;
    use reth_transaction_pool::{
        CoinbaseTipOrdering, Pool, TransactionOrigin, TransactionPool,
        blobstore::InMemoryBlobStore, noop::MockTransactionValidator,
    };

    use super::BaseTxInfoMapper;
    use crate::{BaseEthApi, BaseTimeCache, eth::receipt::BaseReceiptConverter};

    /// Shared one-shot transition performed when the earlier snapshot is selected.
    type InclusionTransition = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    /// Node components with a one-shot transition from an earlier provider snapshot.
    #[derive(Clone)]
    struct InclusionNode<N: RpcNodeCore> {
        inner: N,
        before: N::Provider,
        transition: InclusionTransition,
    }

    impl<N: RpcNodeCore> RpcNodeCore for InclusionNode<N> {
        type Primitives = N::Primitives;
        type Provider = N::Provider;
        type Pool = N::Pool;
        type Evm = N::Evm;
        type Network = N::Network;

        fn pool(&self) -> &Self::Pool {
            self.inner.pool()
        }
        fn evm_config(&self) -> &Self::Evm {
            self.inner.evm_config()
        }
        fn network(&self) -> &Self::Network {
            self.inner.network()
        }
        fn provider(&self) -> &Self::Provider {
            self.transition.lock().expect("transition lock must be available").take().map_or_else(
                || self.inner.provider(),
                |transition| {
                    transition();
                    &self.before
                },
            )
        }
    }

    /// Inclusion between the initial chain snapshot and pool read must return mined metadata.
    #[tokio::test]
    async fn transaction_included_between_lookup_reads() {
        let provider =
            MockEthProvider::<BasePrimitives>::new().with_chain_spec(BaseChainSpec::mainnet());
        let before =
            MockEthProvider::<BasePrimitives>::new().with_chain_spec(BaseChainSpec::mainnet());
        let pool = Pool::new(
            MockTransactionValidator::<BasePooledTransaction>::default(),
            CoinbaseTipOrdering::default(),
            InMemoryBlobStore::default(),
            Default::default(),
        );
        let signed = BaseTransactionSigned::new_unhashed(
            BaseTypedTransaction::Eip1559(TxEip1559 {
                gas_limit: 21_000,
                max_fee_per_gas: 7,
                max_priority_fee_per_gas: 2,
                ..Default::default()
            }),
            Signature::new(U256::from(1), U256::from(1), false),
        );
        let tx = BasePooledTransaction::new(
            Recovered::new_unchecked(signed.clone(), Address::with_last_byte(1)),
            100,
        );
        let hash = pool
            .add_transaction(TransactionOrigin::Local, tx)
            .await
            .expect("pending transaction must be accepted")
            .hash;
        let transition = Arc::new(Mutex::new(None));
        let components = InclusionNode {
            inner: RpcNodeCoreAdapter::new(
                provider.clone(),
                pool.clone(),
                NoopNetwork::default(),
                BaseEvmConfig::base(Arc::new(BaseChainSpec::mainnet())),
            ),
            before,
            transition: Arc::clone(&transition),
        };
        let base_time = BaseTimeCache::default();
        let converter = RpcConverter::<BaseRpcTypes, BaseEvmConfig<BaseChainSpec>, _, (), _>::new(
            BaseReceiptConverter::new(provider.clone(), base_time.clone()),
        )
        .with_mapper(BaseTxInfoMapper::new(provider.clone(), base_time.clone()));
        let inner = EthApiBuilder::new_with_components(components)
            .with_rpc_converter(converter)
            .build_inner();
        let api = BaseEthApi::new(inner, None, U256::ZERO, base_time);
        *transition.lock().expect("transition lock must be available") =
            Some(Box::new(move || {
                provider.add_block(
                    B256::repeat_byte(1),
                    BaseBlock {
                        header: Header { number: 1, ..Default::default() },
                        body: BaseBlockBody { transactions: vec![signed], ..Default::default() },
                    },
                );
                let removed = pool.remove_transactions(vec![hash]);
                assert_eq!(
                    removed.len(),
                    1,
                    "inclusion must remove exactly one pooled transaction"
                );
            }));
        let source = api
            .transaction_by_hash(hash)
            .await
            .expect("lookup must succeed")
            .expect("included transaction must remain available");
        let TransactionSource::Block { transaction, block_number, index, .. } = source else {
            panic!("included transaction must have a Block source");
        };
        assert_eq!(block_number, 1, "included block number must be preserved");
        assert_eq!(index, 0, "included transaction index must be preserved");
        assert_eq!(transaction.gas_limit(), 21_000, "included gas limit must be preserved");
        assert_eq!(transaction.max_fee_per_gas(), 7, "included fee cap must be preserved");
        assert_eq!(
            transaction.max_priority_fee_per_gas(),
            Some(2),
            "included tip must be preserved"
        );
    }
}
