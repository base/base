//! Contains the transaction trait abstraction.

use auto_impl::auto_impl;
use revm::{
    context_interface::transaction::Transaction,
    primitives::{B256, Bytes},
};

use crate::DEPOSIT_TRANSACTION_TYPE;

/// Base Transaction trait.
#[auto_impl(&, &mut, Box, Arc)]
pub trait BaseTxTr: Transaction {
    /// Enveloped transaction bytes.
    fn enveloped_tx(&self) -> Option<&Bytes>;

    /// `FastLZ` compressed size of [`Self::enveloped_tx`], if already computed, so the L1 cost
    /// does not recompute it.
    fn enveloped_tx_fastlz_size(&self) -> Option<u32> {
        None
    }

    /// Source hash of the deposit transaction.
    fn source_hash(&self) -> Option<B256>;

    /// Mint of the deposit transaction
    fn mint(&self) -> Option<u128>;

    /// Whether the transaction is a system transaction
    fn is_system_transaction(&self) -> bool;

    /// Returns `true` if transaction is of type [`DEPOSIT_TRANSACTION_TYPE`].
    fn is_deposit(&self) -> bool {
        self.tx_type() == DEPOSIT_TRANSACTION_TYPE
    }
}
