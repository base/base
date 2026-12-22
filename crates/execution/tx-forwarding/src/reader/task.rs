use std::sync::Arc;

use alloy_primitives::{Address, TxHash};
use reth_transaction_pool::{
    BlockInfo, PoolTransaction, TransactionListenerKind, TransactionPool, ValidPoolTransaction,
};
use tokio::sync::mpsc;

/// The pool reads the forwarding hub makes.
///
/// Narrower than [`TransactionPool`] so tests can control what a snapshot yields and how long it
/// takes; every [`TransactionPool`] implements it.
#[cfg_attr(test, mockall::automock(type Transaction = base_execution_txpool::BasePooledTransaction;))]
pub trait ReaderPool: Send + Sync {
    /// Transaction type the pool holds.
    type Transaction: PoolTransaction;

    /// See [`TransactionPool::block_info`].
    fn block_info(&self) -> BlockInfo;

    /// See [`TransactionPool::best_transactions`].
    fn best_transactions(
        &self,
    ) -> Box<dyn Iterator<Item = Arc<ValidPoolTransaction<Self::Transaction>>> + Send>;

    /// See [`TransactionPool::pending_transactions_listener_for`].
    fn pending_transactions_listener_for(
        &self,
        kind: TransactionListenerKind,
    ) -> mpsc::Receiver<TxHash>;

    /// See [`TransactionPool::get`].
    fn get(&self, hash: &TxHash) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// See [`TransactionPool::get_all`].
    fn get_all(&self, hashes: Vec<TxHash>) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// See [`TransactionPool::get_transaction_by_sender_and_nonce`].
    fn get_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// See [`TransactionPool::get_pending_transaction_by_sender_and_nonce`].
    fn get_pending_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;
}

impl<P: TransactionPool> ReaderPool for P {
    type Transaction = P::Transaction;

    fn block_info(&self) -> BlockInfo {
        TransactionPool::block_info(self)
    }

    fn best_transactions(
        &self,
    ) -> Box<dyn Iterator<Item = Arc<ValidPoolTransaction<Self::Transaction>>> + Send> {
        TransactionPool::best_transactions(self)
    }

    fn pending_transactions_listener_for(
        &self,
        kind: TransactionListenerKind,
    ) -> mpsc::Receiver<TxHash> {
        TransactionPool::pending_transactions_listener_for(self, kind)
    }

    fn get(&self, hash: &TxHash) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        TransactionPool::get(self, hash)
    }

    fn get_all(&self, hashes: Vec<TxHash>) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        TransactionPool::get_all(self, hashes)
    }

    fn get_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        TransactionPool::get_transaction_by_sender_and_nonce(self, sender, nonce)
    }

    fn get_pending_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        TransactionPool::get_pending_transaction_by_sender_and_nonce(self, sender, nonce)
    }
}
