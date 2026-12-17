//! Read-only view of a pool that public RPC readers enumerate.

use std::sync::Arc;

use alloy_primitives::Address;
use reth_transaction_pool::{AllPoolTransactions, TransactionPool, ValidPoolTransaction};

use crate::BasePooledTx;

/// The transactions of a pool that public RPC methods may list.
///
/// A validity transaction the pool does not propagate is private: its predicates are enforced
/// only by the pool and builder that hold its sidecar. Its RPC form is the signed transaction
/// without that sidecar, so anyone who reads it could submit it elsewhere and have it included
/// without its predicates. This view leaves such transactions out of the pending, list and
/// sender-and-nonce reads that serve public RPC methods.
///
/// Operational readers, such as pool maintenance and transaction forwarding, read the pool
/// itself and still see every transaction.
#[derive(Debug, Clone, Copy)]
pub struct PublicPoolView<'a, P> {
    pool: &'a P,
}

impl<'a, P> PublicPoolView<'a, P>
where
    P: TransactionPool<Transaction: BasePooledTx>,
{
    /// Creates a public view of `pool`.
    pub const fn new(pool: &'a P) -> Self {
        Self { pool }
    }

    /// Returns the public pending transactions.
    pub fn pending_transactions(&self) -> Vec<Arc<ValidPoolTransaction<P::Transaction>>> {
        let mut transactions = self.pool.pending_transactions();
        transactions.retain(|transaction| Self::is_public(transaction));
        transactions
    }

    /// Returns the public pending and queued transactions.
    pub fn all_transactions(&self) -> AllPoolTransactions<P::Transaction> {
        Self::retain_public(self.pool.all_transactions())
    }

    /// Returns the public pending and queued transactions of `sender`.
    pub fn all_transactions_by_sender(
        &self,
        sender: Address,
    ) -> AllPoolTransactions<P::Transaction> {
        Self::retain_public(self.pool.all_transactions_by_sender(sender))
    }

    /// Returns the public transaction of `sender` at the account `nonce`, if the pool holds one.
    pub fn transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<P::Transaction>>> {
        self.pool
            .get_transaction_by_sender_and_nonce(sender, nonce)
            .filter(|transaction| Self::is_public(transaction))
    }

    fn is_public(transaction: &ValidPoolTransaction<P::Transaction>) -> bool {
        transaction.propagate || transaction.transaction.validity_conditions().is_empty()
    }

    fn retain_public(
        mut transactions: AllPoolTransactions<P::Transaction>,
    ) -> AllPoolTransactions<P::Transaction> {
        transactions.pending.retain(|transaction| Self::is_public(transaction));
        transactions.queued.retain(|transaction| Self::is_public(transaction));
        transactions
    }
}
