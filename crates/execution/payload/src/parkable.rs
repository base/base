//! Payload transaction adapters with lane-aware parking support.

use std::sync::Arc;

use alloy_primitives::{Address, TxHash};
use base_execution_txpool::{BasePooledTx, ParkableBestTransactions, ValidityClock};
use evm2::evm::TxStateChanges;
pub use reth_payload_util::NoopPayloadTransactions;
use reth_payload_util::PayloadTransactions;
use reth_transaction_pool::{
    PoolTransaction, ValidPoolTransaction,
    error::{InvalidPoolTransactionError, PoolTransactionError},
};

/// Indicates that the payload builder excluded a transaction from the current candidate iterator.
#[derive(Debug, thiserror::Error)]
#[error("transaction invalidated during payload construction")]
pub struct PayloadTransactionInvalidated;

impl PoolTransactionError for PayloadTransactionInvalidated {
    fn is_bad_transaction(&self) -> bool {
        false
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Parking lifecycle callbacks used in addition to payload iteration.
///
/// A transaction returned by [`PayloadTransactions::next`] becomes current until the caller parks,
/// commits, or invalidates it. Current-transaction callbacks use the exact validated pool
/// transaction retained by the adapter rather than reconstructing its identity from a hash.
///
/// Candidates are yielded as the pool's shared [`ValidPoolTransaction`] handle, so callers clone
/// the consensus transaction only for candidates they actually include.
pub trait ParkablePayloadTransactions:
    PayloadTransactions<Transaction = Arc<ValidPoolTransaction<Self::Pooled>>>
{
    /// The pool transaction type wrapped by each yielded candidate.
    type Pooled: PoolTransaction;

    /// Parks and clears the current transaction, if any.
    fn park_current(&mut self);

    /// Commits and clears the current transaction, if any.
    fn mark_current_committed(&mut self);

    /// Clears the current transaction after skipping it without invalidating the sender's nonce
    /// lane (for example when a replay-independent transaction is skipped). Defaults to
    /// [`Self::mark_current_committed`] for direct-mode iterators.
    fn mark_current_skipped(&mut self) {
        self.mark_current_committed();
    }

    /// Promotes a predicate-parked transaction back into priority competition.
    fn promote(&mut self, transaction_hash: TxHash) -> bool;

    /// Excludes a predicate-parked transaction for the remainder of this iterator.
    fn discard_parked(&mut self, transaction_hash: TxHash) -> bool;

    /// Offers the dormant transactions a committed transaction's `state` may satisfy and returns
    /// whether it offered any. The default keeps no dormancy index and wakes nothing.
    fn wake_by_state(&mut self, _state: TxStateChanges<'_>) -> bool {
        false
    }

    /// Bounds the iterator's work on validity transactions by the build's validity `clock`: the
    /// iterator charges the validity transactions it pulls to the clock, and offers none once
    /// the clock is spent. The default ignores the clock and keeps offering them.
    fn set_validity_clock(&mut self, _clock: ValidityClock) {}

    /// Reports the `index` the caller assigned to the current validity transaction.
    fn set_consideration_index(&mut self, _index: u64) {}

    /// Returns the consideration index another stage already assigned to the current transaction,
    /// which the caller then uses instead of its own count.
    fn consideration_index(&self) -> Option<u64> {
        None
    }

    /// Reports the cumulative gas of the candidates committed so far, after each commit. A source
    /// that expects a different value can stop before it yields another candidate.
    fn check_committed_gas(&mut self, _cumulative_gas: u64) {}
}

impl<T> ParkablePayloadTransactions for NoopPayloadTransactions<Arc<ValidPoolTransaction<T>>>
where
    T: PoolTransaction,
{
    type Pooled = T;

    fn park_current(&mut self) {}

    fn mark_current_committed(&mut self) {}

    fn promote(&mut self, _transaction_hash: TxHash) -> bool {
        false
    }

    fn discard_parked(&mut self, _transaction_hash: TxHash) -> bool {
        false
    }
}

/// Converts a parkable best iterator into the payload-transaction interface used by the builder.
pub struct ParkableBestPayloadTransactions<T>
where
    T: BasePooledTx,
{
    inner: Box<dyn ParkableBestTransactions<T>>,
    current: Option<Arc<ValidPoolTransaction<T>>>,
}

impl<T> std::fmt::Debug for ParkableBestPayloadTransactions<T>
where
    T: BasePooledTx,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParkableBestPayloadTransactions")
            .field("has_current", &self.current.is_some())
            .finish_non_exhaustive()
    }
}

impl<T> ParkableBestPayloadTransactions<T>
where
    T: BasePooledTx,
{
    /// Creates a payload adapter over a parkable best iterator.
    pub fn new(inner: Box<dyn ParkableBestTransactions<T>>) -> Self {
        Self { inner, current: None }
    }
}

impl<T> PayloadTransactions for ParkableBestPayloadTransactions<T>
where
    T: BasePooledTx,
{
    type Transaction = Arc<ValidPoolTransaction<T>>;

    fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
        debug_assert!(
            self.current.is_none(),
            "previous transaction must be lifecycle-managed before next"
        );
        let transaction = self.inner.next()?;
        self.current = Some(Arc::clone(&transaction));
        Some(transaction)
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        let Some(transaction) = self.current.as_ref() else {
            return;
        };
        let matches_current =
            transaction.sender() == sender && transaction.transaction.nonce() == nonce;
        debug_assert!(matches_current, "mark_invalid must identify the current transaction");
        if !matches_current {
            return;
        }
        let transaction = self.current.take().expect("current transaction was checked above");
        self.inner.mark_invalid(
            &transaction,
            InvalidPoolTransactionError::other(PayloadTransactionInvalidated),
        );
    }
}

impl<T> ParkablePayloadTransactions for ParkableBestPayloadTransactions<T>
where
    T: BasePooledTx,
{
    type Pooled = T;

    fn park_current(&mut self) {
        if let Some(transaction) = self.current.take() {
            self.inner.park(&transaction);
        }
    }

    fn mark_current_committed(&mut self) {
        if let Some(transaction) = self.current.take() {
            self.inner.mark_committed(&transaction);
        }
    }

    fn promote(&mut self, transaction_hash: TxHash) -> bool {
        self.inner.promote(transaction_hash)
    }

    fn discard_parked(&mut self, transaction_hash: TxHash) -> bool {
        self.inner.discard_parked(
            transaction_hash,
            InvalidPoolTransactionError::other(PayloadTransactionInvalidated),
        )
    }

    fn wake_by_state(&mut self, state: TxStateChanges<'_>) -> bool {
        self.inner.wake_by_state(state)
    }

    fn set_validity_clock(&mut self, clock: ValidityClock) {
        self.inner.set_validity_clock(clock);
    }
}
