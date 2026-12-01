//! A transaction as it enters the check, and as the pool holds it.

use alloy_eips::eip2718::Typed2718;
use alloy_primitives::{Address, Bytes, TxHash};
use base_common_consensus::BasePooledTransaction;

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
    raw: Bytes,
    validity: Validity,
}

impl PooledTx {
    /// Bundles the parts of a checked transaction; `raw` is the encoding of `tx` and `sender`
    /// its authorized sender.
    pub const fn new(
        tx: BasePooledTransaction,
        sender: Address,
        raw: Bytes,
        validity: Validity,
    ) -> Self {
        Self { tx, sender, raw, validity }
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

    /// Its sender.
    pub const fn sender(&self) -> Address {
        self.sender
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
