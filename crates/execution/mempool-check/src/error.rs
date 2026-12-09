//! Why a check refuses a transaction.

use alloy_primitives::{Address, U256};
use base_common_consensus::{TxBaseStaticError, TxBaseStructuralError, TxBaseTimestampError};
use base_execution_base_tx::{NonceError, TxAuthError};
use base_mempool::FactsError;

use crate::{StateError, ValidityError};

/// Why a transaction is invalid. Every variant is final: the same bytes are refused at any
/// later head with the same rules and policy. A recorded one-time id ([`Self::Replayed`]) is
/// recorded until the transaction's own window has ended.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Invalid {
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
    /// A Base transaction whose nonce key is neither the account nonce (zero) nor nonce-free
    /// (the maximum). The pool does not take nonce channels.
    #[error("nonce key is neither zero nor nonce-free")]
    NonceKey,
    /// The nonce is `u64::MAX`, which can never be consumed (EIP-2681).
    #[error("nonce cannot be consumed")]
    NonceSaturated,
    /// The nonce is below the sender's account nonce at the head: a block already consumed it.
    #[error("nonce too low: next nonce {next}, tx nonce {nonce}")]
    NonceTooLow {
        /// The transaction's nonce.
        nonce: u64,
        /// The sender's account nonce.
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
    /// The fee cap is below the lowest base fee the protocol allows, so no block can include
    /// the transaction.
    #[error(
        "max fee per gas {fee_cap} is below the minimum base fee {}",
        alloy_eips::eip1559::MIN_PROTOCOL_BASE_FEE
    )]
    FeeCapBelowMinimumBaseFee {
        /// The fee cap per gas: the gas price of a legacy or EIP-2930 transaction.
        fee_cap: u128,
    },
    /// The sender's signature does not recover.
    #[error("invalid signature")]
    Signature,
    /// The sender holds code other than a delegation (EIP-3607).
    #[error("sender has code")]
    SenderHasCode,
    /// An EIP-7702 transaction without authorizations.
    #[error("empty authorization list")]
    EmptyAuthorizationList,
    /// More authorizations than the pool can name accounts for.
    #[error("more than {} authorizations", crate::Check::MAX_AUTHORIZATIONS)]
    TooManyAuthorizations,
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
}

/// Why the head a transaction was checked at refuses it, when a later head may accept the same
/// bytes: one with a later timestamp, another block gas limit or DA scalar, a later fork, or
/// more funds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Retryable {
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
    NonceFreeExpiryTooFar,
    /// Validity predicates whose block-number upper bound is further after the next block than
    /// [`Validity::MAX_EXPIRY_SECS`](crate::Validity::MAX_EXPIRY_SECS) of blocks.
    #[error(
        "block-number predicate {index} expires more than {} seconds ahead",
        crate::Validity::MAX_EXPIRY_SECS
    )]
    ValidityExpiryTooFar {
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
    /// The transaction is invalid at any head.
    #[error(transparent)]
    Invalid(#[from] Invalid),
    /// This head refuses the transaction; a later one may accept it.
    #[error(transparent)]
    Retryable(#[from] Retryable),
    /// A state read failed; no verdict.
    #[error(transparent)]
    State(#[from] StateError),
}
