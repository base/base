//! Why a check refuses a transaction.

use alloy_primitives::{Address, U256};
use base_common_consensus::{TxBaseStaticError, TxBaseStructuralError, TxBaseTimestampError};
use base_execution_base_tx::{NonceError, TxAuthError};
use base_mempool::FactsError;

use crate::{StateError, Validity, ValidityError};

/// Why the check refuses a transaction for good. Every variant is final: the same bytes are refused
/// at any later head with the same rules and policy. A recorded one-time id ([`Self::Replayed`]) is
/// recorded until the transaction's own window has ended.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckFinal {
    /// The encoding is larger than the limit; nothing was decoded.
    #[error("transaction of {size} bytes exceeds the {limit} byte limit")]
    Oversized {
        /// Encoded size.
        size: usize,
        /// The limit.
        limit: usize,
    },
    /// The bytes are not one canonical EIP-2718 encoding of a poolable transaction type.
    #[error("undecodable transaction")]
    Undecodable,
    /// The transaction is for another chain.
    #[error("chain id mismatch")]
    ChainId,
    /// The nonce is `u64::MAX`, which can never be consumed (EIP-2681).
    #[error("nonce cannot be consumed")]
    NonceSaturated,
    /// The nonce is below the next nonce of its sequence at the head, the sender's account
    /// nonce or a nonce channel's: a block already consumed it.
    #[error("nonce too low: next nonce {next}, tx nonce {nonce}")]
    NonceTooLow {
        /// The transaction's nonce.
        nonce: u64,
        /// The next nonce of the sequence.
        next: u64,
    },
    /// A contract creation whose init code exceeds the limit (EIP-3860).
    #[error("init code too large")]
    InitCodeTooLarge,
    /// The gas the transaction reserves exceeds the per-transaction cap: the protocol's
    /// (EIP-7825) or the node's.
    #[error("gas {gas} exceeds the per-transaction cap {cap}")]
    GasAboveTxCap {
        /// Gas reserved.
        gas: u64,
        /// The cap.
        cap: u64,
    },
    /// The gas limit does not cover the intrinsic gas or the calldata floor.
    #[error("intrinsic gas too low")]
    IntrinsicGasTooLow,
    /// The tip is below the node's minimum.
    #[error("priority fee below the minimum")]
    PriorityFeeBelowMinimum,
    /// The sender's signature does not recover.
    #[error("invalid signature")]
    Signature,
    /// The sender holds code other than a delegation (EIP-3607).
    #[error("sender has code")]
    SenderHasCode,
    /// An EIP-7702 transaction without authorizations.
    #[error("empty authorization list")]
    EmptyAuthorizationList,
    /// A forwarded Base transaction whose authorized sender is not the forwarded one.
    #[error("forwarded sender does not authorize the transaction")]
    SenderMismatch,
    /// A Base transaction with a malformed shape.
    #[error(transparent)]
    Structure(#[from] TxBaseStructuralError),
    /// A Base transaction failing the state-independent rules.
    #[error(transparent)]
    Static(#[from] TxBaseStaticError),
    /// A Base transaction whose sender or payer does not authorize it.
    #[error(transparent)]
    Auth(#[from] TxAuthError),
    /// A Base transaction whose nonce mode does not fit its content.
    #[error(transparent)]
    Nonce(#[from] NonceError),
    /// A nonce-free Base transaction with a malformed window.
    #[error(transparent)]
    Window(#[from] TxBaseTimestampError),
    /// A nonce-free Base transaction whose one-time id is already recorded.
    #[error("one-time id already used")]
    Replayed,
    /// A Base transaction delegation over contract code.
    #[error("delegation over contract code")]
    DelegationOverCode,
    /// Invalid validity predicates or signature.
    #[error(transparent)]
    Validity(#[from] ValidityError),
    /// Facts the pool refuses.
    #[error(transparent)]
    Facts(#[from] FactsError),
    /// The check panicked on this transaction.
    #[error("an internal error refused the transaction")]
    Internal,
}

/// Why the check refuses a transaction for now: the head it was checked at refuses it, and a later
/// head may accept the same bytes: one with a later timestamp, another block gas limit or DA
/// scalar, a later fork, or more funds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckNotNow {
    /// The transaction type is not active in the next block.
    #[error("transaction type not active")]
    TypeNotActive,
    /// The gas the transaction reserves exceeds the head's block gas limit.
    #[error("gas {gas} exceeds the block gas limit {limit}")]
    GasAboveBlockLimit {
        /// Gas reserved.
        gas: u64,
        /// Block gas limit.
        limit: u64,
    },
    /// The DA footprint exceeds the head's block gas limit.
    #[error("DA footprint {footprint} exceeds the block gas limit {limit}")]
    DaFootprint {
        /// DA footprint.
        footprint: u64,
        /// Block gas limit.
        limit: u64,
    },
    /// A nonce-free Base transaction whose window ends further after the head than the nonce
    /// manager records one-time ids for.
    #[error("nonce-free transaction window ends too far ahead")]
    NonceFreeWindowTooFar,
    /// The tightest block-number upper bound of the predicates is further after the block being
    /// built than [`Validity::MAX_EXPIRY_SECS`] of blocks.
    #[error(
        "block-number predicate {index} expires more than {} seconds ahead",
        Validity::MAX_EXPIRY_SECS
    )]
    ExpiryTooFar {
        /// Position of the predicate.
        index: usize,
    },
    /// An account the transaction charges cannot pay for it alone at the head.
    #[error("insufficient funds: account {account} cannot pay {needed}, it holds {available}")]
    InsufficientFunds {
        /// The account charged.
        account: Address,
        /// The most the transaction can take from it.
        needed: U256,
        /// Its balance.
        available: U256,
    },
}

/// Why a check produced no verdict or refused the transaction.
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    /// Refused for good: no later head accepts the same bytes.
    #[error(transparent)]
    Final(#[from] CheckFinal),
    /// This head refuses the transaction; a later one may accept it.
    #[error(transparent)]
    NotNow(#[from] CheckNotNow),
    /// A state read failed; no verdict.
    #[error(transparent)]
    State(#[from] StateError),
}
