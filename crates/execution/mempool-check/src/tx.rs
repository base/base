//! A transaction as it enters the check, and as the pool holds it.

use alloy_consensus::Transaction;
use alloy_primitives::{Address, Bytes, Signature, TxHash};
use base_common_consensus::BasePooledTransaction;
use base_common_flz::tx_estimated_size_fjord_bytes;
use base_mempool::{Conditional, Predicate as PoolPredicate, Window};

use crate::{Predicate, Validity};

/// A transaction submitted for a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    /// The EIP-2718 encoding.
    pub raw: Bytes,
    /// The sender, when a trusted caller (the ingress or a replica) already recovered it. The
    /// check then skips recovering an Ethereum transaction's signature and verifying the
    /// predicates' signature; a Base transaction is still authorized, and must name this
    /// sender.
    pub sender: Option<Address>,
    /// The validity predicates submitted with it.
    pub validity: Validity,
}

/// A transaction the check accepted: decoded, with its sender, its encoding and its
/// predicates, which is what the builder executes and a replica reloads.
///
/// It holds its predicates once, as the pool reads them, and the pool derives its conditions
/// from them ([`Conditional`]). The submitted form, which the signature covers, is derived back
/// from them ([`Self::validity`]): the conversion loses nothing.
#[derive(Debug, Clone)]
pub struct PooledTx {
    tx: BasePooledTransaction,
    sender: Address,
    payer: Address,
    raw: Bytes,
    da_size: u64,
    predicates: Box<[PoolPredicate]>,
    /// Boxed: most transactions carry none, and a signature is 72 bytes.
    signature: Option<Box<Signature>>,
}

impl PooledTx {
    /// Bundles the parts of a checked transaction; `raw` is the encoding of `tx`, `sender` its
    /// authorized sender, `payer` the account that pays its fees, and `predicates` and
    /// `signature` its validity predicates as the pool reads them and the sender's signature
    /// over them.
    pub fn new(
        tx: BasePooledTransaction,
        sender: Address,
        payer: Address,
        raw: Bytes,
        predicates: Vec<PoolPredicate>,
        signature: Option<Signature>,
    ) -> Self {
        let da_size = tx_estimated_size_fjord_bytes(&raw);
        let predicates = predicates.into_boxed_slice();
        let signature = signature.map(Box::new);
        Self { tx, sender, payer, raw, da_size, predicates, signature }
    }

    /// The transaction.
    pub const fn tx(&self) -> &BasePooledTransaction {
        &self.tx
    }

    /// Its hash.
    pub fn hash(&self) -> TxHash {
        *self.tx.hash()
    }

    /// The nonce it takes on its sender's account, or `None` for a Base transaction on any key
    /// but zero: a nonce-free one takes none, and one on a nonce channel takes the channel's.
    pub fn account_nonce(&self) -> Option<u64> {
        match &self.tx {
            BasePooledTransaction::Base(signed) if !signed.tx().nonce_key.is_zero() => None,
            tx => Some(tx.nonce()),
        }
    }

    /// Its sender.
    pub const fn sender(&self) -> Address {
        self.sender
    }

    /// The account that pays its gas and rollup fees: the payer its Base transaction names, or else
    /// its sender.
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

    /// The validity predicates submitted with it and their signature, derived back from what
    /// it holds.
    pub fn validity(&self) -> Validity {
        Validity {
            predicates: self.predicates.iter().map(Predicate::from_pool).collect(),
            signature: self.signature.as_deref().copied(),
        }
    }

    /// It as a trusted submission, to recheck at another head: its sender and predicates
    /// were verified when it was first checked.
    pub fn resubmission(&self) -> Submission {
        Submission { raw: self.raw.clone(), sender: Some(self.sender), validity: self.validity() }
    }
}

impl Conditional for PooledTx {
    fn predicates(&self) -> &[PoolPredicate] {
        &self.predicates
    }

    /// The window a Base transaction sets, or every timestamp for an Ethereum transaction.
    fn window(&self) -> Window {
        match &self.tx {
            BasePooledTransaction::Base(signed) => {
                let tx = signed.tx();
                Window {
                    first_ms: tx.valid_after_ms(),
                    last_ms: tx.last_valid_ms().unwrap_or(u64::MAX),
                }
            }
            _ => Window::ANY,
        }
    }
}
