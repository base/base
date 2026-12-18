//! Why a check refuses a transaction.

use alloy_primitives::{Address, U256};
use base_common_consensus::{TxBaseStaticError, TxBaseStructuralError, TxBaseTimestampError};
use base_execution_base_tx::{NonceError, TxAuthError};
use base_mempool::FactsError;

use crate::{StateError, ValidityError};

/// Why the check refuses a transaction: the rule it breaks, with the values that broke it.
///
/// A refusal states a fact about the bytes, or about the bytes at the head they were checked at
/// (a fork not active yet, a gas or DA footprint above the head's block gas limit, a window or
/// predicate expiry too far after the head, an account that cannot pay). It does not predict
/// whether a later head accepts them. Each message is the phrase wallets and the Ethereum JSON-RPC
/// API use for the rule, where there is one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckRefusal {
    /// The encoding is larger than the limit; nothing was decoded.
    #[error("oversized data: transaction size {size}, limit {limit}")]
    Oversized {
        /// Encoded size.
        size: usize,
        /// The limit.
        limit: usize,
    },
    /// The bytes are not one canonical EIP-2718 encoding of a poolable transaction type.
    #[error("failed to decode signed transaction")]
    Undecodable,
    /// The transaction is for another chain.
    #[error("invalid chain ID")]
    ChainId,
    /// The nonce is `u64::MAX`, which can never be consumed (EIP-2681).
    #[error("nonce has max value")]
    NonceSaturated,
    /// The nonce is below the next nonce of its sequence at the head, the sender's account
    /// nonce or a nonce channel's: a block already consumed it.
    #[error("nonce too low: next nonce {next_nonce}, tx nonce {nonce}")]
    NonceTooLow {
        /// The transaction's nonce.
        nonce: u64,
        /// The next nonce of the sequence.
        next_nonce: u64,
    },
    /// A contract creation whose init code exceeds the limit (EIP-3860).
    #[error("max initcode size exceeded")]
    InitCodeTooLarge,
    /// The gas the transaction reserves exceeds the per-transaction cap: the protocol's
    /// (EIP-7825) or the node's.
    #[error("exceeds max transaction gas limit: gas {gas}, cap {cap}")]
    GasAboveTxCap {
        /// Gas reserved.
        gas: u64,
        /// The cap.
        cap: u64,
    },
    /// The gas limit does not cover the intrinsic gas or the calldata floor.
    #[error("intrinsic gas too low")]
    IntrinsicGasTooLow,
    /// The max fee is zero.
    #[error("max fee per gas must be non-zero")]
    ZeroMaxFee,
    /// The max priority fee is below the node's minimum.
    #[error("transaction underpriced: priority fee per gas below the minimum of {minimum} wei")]
    MaxPriorityFeeBelowMinimum {
        /// The node's minimum max priority fee per gas, in wei.
        minimum: u128,
    },
    /// The sender's signature does not recover.
    #[error("invalid transaction signature")]
    Signature,
    /// The sender holds code other than a delegation (EIP-3607).
    #[error("sender is not an EOA")]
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
    /// A Base transaction whose sender or payer does not authorize it.
    #[error(transparent)]
    Auth(#[from] TxAuthError),
    /// A Base transaction whose nonce mode does not fit its content.
    #[error(transparent)]
    Nonce(#[from] NonceError),
    /// A nonceless Base transaction with a malformed window.
    #[error(transparent)]
    Window(#[from] TxBaseTimestampError),
    /// A nonceless Base transaction whose one-time id is already recorded, until the
    /// transaction's own window has ended.
    #[error("one-time id already used")]
    Replayed,
    /// A Base transaction delegation over contract code.
    #[error("delegation over contract code")]
    DelegationOverCode,
    /// Invalid validity predicates or predicate signature.
    #[error(transparent)]
    Validity(#[from] ValidityError),
    /// Facts the pool refuses.
    #[error(transparent)]
    Facts(#[from] FactsError),
    /// The transaction type is not active in the next block.
    #[error("transaction type not supported")]
    TypeNotActive,
    /// The gas the transaction reserves exceeds the head's block gas limit.
    #[error("exceeds block gas limit: gas {gas}, limit {limit}")]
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
    /// A nonceless Base transaction whose window ends further after the head than the nonce
    /// manager records one-time ids for.
    #[error("nonce-free transaction window ends too far ahead")]
    NoncelessWindowTooFar,
    /// An account the transaction charges cannot pay for it alone at the head.
    #[error(
        "insufficient funds for gas * price + value: address {account} have {balance} want {cost}"
    )]
    InsufficientFunds {
        /// The account charged.
        account: Address,
        /// Its balance.
        balance: U256,
        /// The most the transaction can take from it.
        cost: U256,
    },
}

/// A Base transaction's state-independent rules refuse it as the same rule refuses an Ethereum
/// transaction, so both answer alike.
impl From<TxBaseStaticError> for CheckRefusal {
    fn from(error: TxBaseStaticError) -> Self {
        match error {
            TxBaseStaticError::ChainIdMismatch => Self::ChainId,
            TxBaseStaticError::TipAboveFeeCap => Self::Facts(FactsError::MaxPriorityFeeAboveMaxFee),
            TxBaseStaticError::ZeroGasLimit => Self::Facts(FactsError::ZeroGasLimit),
            TxBaseStaticError::ZeroMaxFee => Self::ZeroMaxFee,
        }
    }
}

/// Why a check gave no checked transaction: a refusal of the transaction, or a failed state read,
/// which says nothing about the transaction.
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    /// The check refused the transaction.
    #[error(transparent)]
    Refused(#[from] CheckRefusal),
    /// A state read failed; no verdict.
    #[error(transparent)]
    State(#[from] StateError),
}

impl From<ValidityError> for CheckError {
    fn from(error: ValidityError) -> Self {
        Self::Refused(error.into())
    }
}
