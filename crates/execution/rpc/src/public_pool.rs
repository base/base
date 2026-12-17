//! `eth` and `txpool` RPC methods that enumerate the transaction pool.

use std::{collections::BTreeMap, sync::Arc};

use alloy_consensus::Transaction;
use alloy_json_rpc::RpcObject;
use alloy_primitives::{Address, U64};
use alloy_rpc_types_txpool::{
    TxpoolContent, TxpoolContentFrom, TxpoolInspect, TxpoolInspectSummary, TxpoolStatus,
};
use base_execution_txpool::{BasePooledTx, PublicPoolView};
use jsonrpsee::proc_macros::rpc;
use jsonrpsee_core::{RpcResult, async_trait};
use reth_rpc_api::TxPoolApiServer;
use reth_rpc_convert::RpcConvert;
use reth_rpc_eth_api::{
    RpcTransaction,
    helpers::{EthTransactions, FullEthApi},
};
use reth_transaction_pool::{PoolTransaction, TransactionPool, ValidPoolTransaction};

/// `eth` methods that enumerate the transaction pool.
#[rpc(server, namespace = "eth")]
pub trait PublicPoolEthApi<T: RpcObject> {
    /// Returns the transaction of `sender` at the account `nonce`, from the pool or the chain.
    #[method(name = "getTransactionBySenderAndNonce")]
    async fn transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: U64,
    ) -> RpcResult<Option<T>>;

    /// Returns the pending transactions of the pool.
    #[method(name = "pendingTransactions")]
    fn pending_transactions(&self) -> RpcResult<Vec<T>>;
}

/// Serves the `eth` and `txpool` methods that enumerate the transaction pool from its
/// [`PublicPoolView`], in place of reth's handlers, which read the whole pool.
///
/// `txpool_status` still counts every pooled transaction.
#[derive(Debug, Clone)]
pub struct BasePublicPoolApi<Eth> {
    eth_api: Eth,
}

impl<Eth> BasePublicPoolApi<Eth> {
    /// Creates the API over `eth_api` and its pool.
    pub const fn new(eth_api: Eth) -> Self {
        Self { eth_api }
    }
}

impl<Eth> BasePublicPoolApi<Eth>
where
    Eth: FullEthApi<Pool: TransactionPool<Transaction: BasePooledTx>>,
{
    fn view(&self) -> PublicPoolView<'_, Eth::Pool> {
        PublicPoolView::new(self.eth_api.pool())
    }

    fn rpc_transaction(
        &self,
        transaction: &ValidPoolTransaction<<Eth::Pool as TransactionPool>::Transaction>,
    ) -> RpcResult<RpcTransaction<Eth::NetworkTypes>> {
        self.eth_api
            .converter()
            .fill_pending(transaction.transaction.clone_into_consensus())
            .map_err(|error| Eth::Error::from(error).into())
    }

    fn summaries(
        transactions: Vec<Arc<ValidPoolTransaction<<Eth::Pool as TransactionPool>::Transaction>>>,
    ) -> BTreeMap<Address, BTreeMap<String, TxpoolInspectSummary>> {
        let mut summaries = BTreeMap::<_, BTreeMap<_, _>>::new();
        for transaction in transactions {
            let consensus = transaction.transaction.clone_into_consensus();
            summaries
                .entry(transaction.sender())
                .or_default()
                .insert(consensus.nonce().to_string(), consensus.into_inner().into());
        }
        summaries
    }
}

#[async_trait]
impl<Eth> PublicPoolEthApiServer<RpcTransaction<Eth::NetworkTypes>> for BasePublicPoolApi<Eth>
where
    Eth: FullEthApi<Pool: TransactionPool<Transaction: BasePooledTx>> + 'static,
{
    async fn transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: U64,
    ) -> RpcResult<Option<RpcTransaction<Eth::NetworkTypes>>> {
        let nonce = nonce.to();
        if let Some(transaction) = self.view().transaction_by_sender_and_nonce(sender, nonce) {
            return self.rpc_transaction(&transaction).map(Some);
        }
        // Otherwise only the chain can hold it. A private transaction left out above is not
        // mined yet, so the chain lookup does not find it either.
        EthTransactions::get_transaction_by_sender_and_nonce(&self.eth_api, sender, nonce, false)
            .await
            .map_err(Into::into)
    }

    fn pending_transactions(&self) -> RpcResult<Vec<RpcTransaction<Eth::NetworkTypes>>> {
        self.view()
            .pending_transactions()
            .iter()
            .map(|transaction| self.rpc_transaction(transaction))
            .collect()
    }
}

#[async_trait]
impl<Eth> TxPoolApiServer<RpcTransaction<Eth::NetworkTypes>> for BasePublicPoolApi<Eth>
where
    Eth: FullEthApi<Pool: TransactionPool<Transaction: BasePooledTx>> + 'static,
{
    async fn txpool_status(&self) -> RpcResult<TxpoolStatus> {
        let (pending, queued) = self.eth_api.pool().pending_and_queued_txn_count();
        Ok(TxpoolStatus { pending: pending as u64, queued: queued as u64 })
    }

    async fn txpool_inspect(&self) -> RpcResult<TxpoolInspect> {
        let transactions = self.view().all_transactions();
        Ok(TxpoolInspect {
            pending: Self::summaries(transactions.pending),
            queued: Self::summaries(transactions.queued),
        })
    }

    async fn txpool_content_from(
        &self,
        from: Address,
    ) -> RpcResult<TxpoolContentFrom<RpcTransaction<Eth::NetworkTypes>>> {
        let transactions = self.view().all_transactions_by_sender(from);
        let mut content = TxpoolContentFrom::default();
        for (transactions, by_nonce) in [
            (transactions.pending, &mut content.pending),
            (transactions.queued, &mut content.queued),
        ] {
            for transaction in transactions {
                by_nonce
                    .insert(transaction.nonce().to_string(), self.rpc_transaction(&transaction)?);
            }
        }
        Ok(content)
    }

    async fn txpool_content(&self) -> RpcResult<TxpoolContent<RpcTransaction<Eth::NetworkTypes>>> {
        let transactions = self.view().all_transactions();
        let mut content = TxpoolContent::default();
        for (transactions, by_sender) in [
            (transactions.pending, &mut content.pending),
            (transactions.queued, &mut content.queued),
        ] {
            for transaction in transactions {
                by_sender
                    .entry(transaction.sender())
                    .or_default()
                    .insert(transaction.nonce().to_string(), self.rpc_transaction(&transaction)?);
            }
        }
        Ok(content)
    }
}
