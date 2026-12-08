//! A transaction as it enters the check, and as the pool holds it.

use alloy_consensus::Transaction;
use alloy_eips::eip2718::Typed2718;
use alloy_primitives::{Address, Bytes, TxHash};
use base_common_consensus::{BasePooledTransaction, TxBaseConstants};
use base_common_flz::tx_estimated_size_fjord_bytes;

use crate::Validity;

/// A transaction submitted for a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    /// The EIP-2718 encoding.
    pub raw: Bytes,
    /// The sender, when a trusted node forwarding the transaction already recovered it. The
    /// check then skips recovering a classic transaction's signature and verifying the
    /// predicates' signature; a Base transaction is still authorized, and must name this
    /// sender.
    pub sender: Option<Address>,
    /// The validity predicates submitted with it.
    pub validity: Validity,
}

/// A transaction the check accepted: decoded, with its sender, its encoding and its
/// predicates, which is what the builder executes and the forwarder sends on.
#[derive(Debug, Clone)]
pub struct PooledTx {
    tx: BasePooledTransaction,
    sender: Address,
    payer: Address,
    raw: Bytes,
    da_size: u64,
    validity: Validity,
}

impl PooledTx {
    /// Bundles the parts of a checked transaction; `raw` is the encoding of `tx`, `sender` its
    /// authorized sender and `payer` the account that pays its fees.
    pub fn new(
        tx: BasePooledTransaction,
        sender: Address,
        payer: Address,
        raw: Bytes,
        validity: Validity,
    ) -> Self {
        let da_size = tx_estimated_size_fjord_bytes(&raw);
        Self { tx, sender, payer, raw, da_size, validity }
    }

    /// The transaction.
    pub const fn tx(&self) -> &BasePooledTransaction {
        &self.tx
    }

    /// Its hash.
    pub fn hash(&self) -> TxHash {
        *self.tx.hash()
    }

    /// Its EIP-2718 type.
    pub fn ty(&self) -> u8 {
        self.tx.ty()
    }

    /// The nonce it takes on its sender's account, or `None` for a nonce-free Base transaction,
    /// which takes none.
    pub fn account_nonce(&self) -> Option<u64> {
        match &self.tx {
            BasePooledTransaction::Base(signed)
                if signed.tx().nonce_key == TxBaseConstants::NONCE_KEY_MAX =>
            {
                None
            }
            tx => Some(tx.nonce()),
        }
    }

    /// Its sender.
    pub const fn sender(&self) -> Address {
        self.sender
    }

    /// The account that pays its gas and rollup fees: its sponsor, or else its sender.
    pub const fn payer(&self) -> Address {
        self.payer
    }

    /// Its estimated compressed size, which counts toward a block's data availability limits.
    pub const fn da_size(&self) -> u64 {
        self.da_size
    }

    /// Its EIP-2718 encoding, as submitted.
    pub const fn raw(&self) -> &Bytes {
        &self.raw
    }

    /// The validity predicates submitted with it.
    pub const fn validity(&self) -> &Validity {
        &self.validity
    }

    /// It as a trusted submission, to check again at another head: its sender and predicates
    /// were verified when it was first checked.
    pub fn resubmission(&self) -> Submission {
        Submission {
            raw: self.raw.clone(),
            sender: Some(self.sender),
            validity: self.validity.clone(),
        }
    }
}
