//! The one conversion from why a submission was not held to the JSON-RPC error its sender sees.

use core::fmt::Display;

use alloy_primitives::{Address, U64, U128, U256};
use base_mempool::{ConditionSource, FactsError, PoolRefusal};
use base_mempool_actor::{Failure, Refusal};
use base_mempool_check::{CheckRefusal, Validity, ValidityError};
use jsonrpsee::types::ErrorObjectOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{InadmissibleValidity, ValidityAuthorizationError, ValidityPredicateError};

/// The JSON-RPC error a submission that was not held answers with: its code, its message and its
/// `data`.
///
/// It is built once, where the refusal is known, from the typed refusal
/// ([`CheckRefusal`], [`PoolRefusal`], [`Refusal`], the replica RPC's own [`InadmissibleValidity`])
/// or from a [`Failure`], and travels as is from the leader through the ingress to the user:
/// nobody parses a message back into a cause.
///
/// - The code follows the Ethereum JSON-RPC API (EIP-1474) as reth answers the same rule:
///   [`Self::INVALID_PARAMS`] for undecodable bytes, an invalid signature and invalid validity
///   predicates, [`Self::INVALID_INPUT`] for a nonce too low, gas or size limits, a replacement
///   that does not raise its fees and the like, [`Self::REJECTED`] for the rest, a full pool and
///   insufficient funds included.
/// - The message is the refusal's, which uses the phrase wallets match for its rule where there is
///   one (`nonce too low`, `insufficient funds for gas * price + value`, `intrinsic gas too low`,
///   `replacement transaction underpriced`, `transaction underpriced`, `txpool is full`).
/// - `data` is a [`RefusalData`], `{"reason": ..., <fields>}` in camelCase, except for a refused
///   predicate signature, whose `data` is the signature's stable label string
///   ([`ValidityAuthorizationError::as_label`]), as with the mempool off.
/// - [`Self::UNKNOWN`] says no decision is known: no replica answered as the leader, or the leader
///   took none. Its `data` is `{"status": "unknown", "reason": ...}`, the reason one of
///   `noLeader`, `timeout`, `stopping`, `stateUnavailable`, `headMoving` and `internal`, and
///   resubmitting the same bytes is safe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitError {
    /// The JSON-RPC error code.
    pub code: i32,
    /// The message.
    pub message: String,
    /// The structured detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// The `data` of a refusal: why, as a stable camelCase `reason`, with the values that decided it.
/// Quantities are `0x`-prefixed hex, as in the Ethereum JSON-RPC API; a predicate `index` is its
/// position in the submission, a JSON number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum RefusalData {
    /// The encoding is larger than the node's limit.
    Oversized {
        /// Encoded size, in bytes.
        size: U64,
        /// The limit, in bytes.
        limit: U64,
    },
    /// The bytes are not one canonical EIP-2718 encoding of a poolable transaction type.
    Undecodable,
    /// The transaction is for another chain.
    InvalidChainId,
    /// The nonce is `2^64 - 1`, which can never be consumed.
    NonceMaxValue,
    /// The nonce is below its sequence's next one at the head.
    NonceTooLow {
        /// The transaction's nonce.
        nonce: U64,
        /// The sequence's next nonce.
        #[serde(rename = "next")]
        next_nonce: U64,
    },
    /// A contract creation whose init code exceeds the limit.
    InitCodeTooLarge,
    /// The gas reserved exceeds the per-transaction cap.
    GasAboveTransactionCap {
        /// Gas reserved.
        gas: U64,
        /// The cap.
        cap: U64,
    },
    /// The gas limit does not cover the intrinsic gas or the calldata floor.
    IntrinsicGasTooLow,
    /// The max priority fee is below the node's minimum.
    #[serde(rename = "priorityFeeBelowMinimum")]
    MaxPriorityFeeBelowMinimum {
        /// The node's minimum max priority fee per gas, in wei.
        #[serde(rename = "minPriorityFeePerGas")]
        min_max_priority_fee_per_gas: U128,
    },
    /// The max priority fee is above the max fee.
    #[serde(rename = "tipAboveFeeCap")]
    MaxPriorityFeeAboveMaxFee,
    /// The gas limit is zero.
    ZeroGasLimit,
    /// The max fee is zero.
    ZeroMaxFee,
    /// The sender's signature does not recover.
    InvalidSignature,
    /// The sender holds code other than a delegation.
    SenderNotEoa,
    /// An EIP-7702 transaction without authorizations.
    EmptyAuthorizationList,
    /// A forwarded Base transaction whose authorized sender is not the forwarded one.
    SenderMismatch,
    /// A Base transaction with a malformed shape, or naming its sender as its payer.
    InvalidBaseTransaction,
    /// A Base transaction whose sender or payer does not authorize it.
    Unauthorized,
    /// A Base transaction whose nonce mode does not fit its content.
    InvalidNonceMode,
    /// A Base transaction with a malformed time window.
    InvalidWindow,
    /// A nonceless Base transaction whose window ends too far after the head.
    WindowTooFar,
    /// A nonceless Base transaction whose one-time id is already used.
    OneTimeIdUsed,
    /// A Base transaction delegation over contract code.
    DelegationOverCode,
    /// The transaction type is not active in the next block.
    TransactionTypeNotSupported,
    /// The gas reserved exceeds the head's block gas limit.
    GasAboveBlockLimit {
        /// Gas reserved.
        gas: U64,
        /// The block gas limit.
        limit: U64,
    },
    /// The DA footprint exceeds the head's block gas limit.
    DaFootprintAboveBlockLimit {
        /// The DA footprint.
        footprint: U64,
        /// The block gas limit.
        limit: U64,
    },
    /// An account the transaction charges, as sender or payer, cannot pay for it at the head.
    InsufficientFunds {
        /// The account.
        account: Address,
        /// Its balance, in wei.
        balance: U256,
        /// The most the transaction can take from it, in wei.
        cost: U256,
    },
    /// The submission carried no predicates.
    NoPredicates,
    /// The submission carried more predicates than the node's maximum.
    TooManyPredicates {
        /// Predicates carried.
        count: usize,
        /// The maximum.
        max: usize,
    },
    /// A storage predicate whose mask is neither a single bit nor a run of whole bytes.
    SplitStorageMask {
        /// Position of the predicate.
        index: usize,
    },
    /// A storage predicate whose value has bits outside its mask.
    StorageValueOutsideMask {
        /// Position of the predicate.
        index: usize,
    },
    /// A flashblock-index predicate, which no block satisfies.
    FlashblockIndexUnsupported {
        /// Position of the predicate.
        index: usize,
    },
    /// More predicate conditions than a transaction may carry.
    TooManyPredicateConditions,
    /// A predicate no value satisfies.
    PredicateNeverHolds,
    /// No predicate bounds the block number from above.
    MissingBlockExpiry,
    /// A predicate can no longer hold: its block-number bound has passed, or the value it reads
    /// only grows and has passed it.
    PredicateExpired {
        /// Position of the predicate.
        index: usize,
        /// The last block number it can hold at, when it bounds the block number.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bound: Option<U256>,
    },
    /// The tightest block-number bound is further ahead than the node's maximum predicate expiry.
    PredicateExpiryTooFar {
        /// Position of the predicate.
        index: usize,
        /// The last block number it can hold at.
        bound: U256,
        /// The maximum predicate expiry, in seconds.
        max_expiry_secs: U64,
    },
    /// The transaction's time window has ended.
    WindowEnded,
    /// The pool holds the same transaction with different validity predicates.
    HeldWithOtherPredicates,
    /// It takes the replay slot of a pooled transaction without raising its fees enough.
    ReplacementUnderpriced {
        /// The least max fee that replaces the pooled transaction, in wei.
        min_max_fee_per_gas: U128,
        /// The least max priority fee that replaces the pooled transaction, in wei.
        min_max_priority_fee_per_gas: U128,
    },
    /// An account it charges, as sender or payer, is charged by the most pooled transactions
    /// allowed.
    AccountLimitReached {
        /// The account.
        account: Address,
        /// The most pooled transactions that may charge one account.
        limit: U64,
    },
    /// The pool's budget for it is full and eviction made no room.
    PoolFull {
        /// A lower bound, in wei, on the coinbase payment per gas (the priority fee,
        /// `min(maxPriorityFeePerGas, maxFeePerGas - baseFeePerGas)`, plus any coinbase tip per
        /// gas) below which no payment could have made room when the leader refused it. Meeting it
        /// does not guarantee admission. Absent when the refusal says nothing about the payment.
        #[serde(
            rename = "minEffectiveTipPerGas",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        min_coinbase_payment_per_gas: Option<U128>,
    },
}

impl SubmitError {
    /// EIP-1474 "invalid input": the transaction breaks a rule a node checks on its own.
    pub const INVALID_INPUT: i32 = -32000;
    /// EIP-1474 "resource unavailable": no decision on the transaction is known.
    pub const UNKNOWN: i32 = -32002;
    /// EIP-1474 "transaction rejected".
    pub const REJECTED: i32 = -32003;
    /// JSON-RPC "invalid params".
    pub const INVALID_PARAMS: i32 = -32602;

    /// The `data.reason` of an unknown answer when no replica answered as the leader.
    pub const NO_LEADER: &str = "noLeader";
    /// The `data.reason` of an unknown answer when no verdict came within the call timeout.
    pub const TIMEOUT: &str = "timeout";

    /// A refusal with `code`, the message of `refusal` and `data`.
    fn refused(code: i32, refusal: &impl Display, data: RefusalData) -> Self {
        let data = serde_json::to_value(data).expect("refusal data encodes to JSON");
        Self { code, message: refusal.to_string(), data: Some(data) }
    }

    /// The unknown answer of an ingress that heard no verdict from a replica leading: none
    /// answered as the leader ([`Self::NO_LEADER`]), or none within the call timeout
    /// ([`Self::TIMEOUT`]).
    pub fn unknown(reason: &'static str) -> Self {
        Self::undecided(
            reason,
            "no replica answered as the leader: the transaction may be held; resubmitting the same \
             bytes is safe"
                .to_owned(),
        )
    }

    /// An answer with no decision, for `reason`.
    fn undecided(reason: &str, message: String) -> Self {
        let data = json!({ "status": "unknown", "reason": reason });
        Self { code: Self::UNKNOWN, message, data: Some(data) }
    }
}

impl From<&CheckRefusal> for SubmitError {
    fn from(refusal: &CheckRefusal) -> Self {
        let (code, data) = match *refusal {
            CheckRefusal::Oversized { size, limit } => (
                Self::INVALID_INPUT,
                RefusalData::Oversized { size: U64::from(size), limit: U64::from(limit) },
            ),
            CheckRefusal::Undecodable => (Self::INVALID_PARAMS, RefusalData::Undecodable),
            CheckRefusal::ChainId => (Self::INVALID_INPUT, RefusalData::InvalidChainId),
            CheckRefusal::NonceSaturated => (Self::REJECTED, RefusalData::NonceMaxValue),
            CheckRefusal::NonceTooLow { nonce, next_nonce } => (
                Self::INVALID_INPUT,
                RefusalData::NonceTooLow {
                    nonce: U64::from(nonce),
                    next_nonce: U64::from(next_nonce),
                },
            ),
            CheckRefusal::InitCodeTooLarge => (Self::INVALID_INPUT, RefusalData::InitCodeTooLarge),
            CheckRefusal::GasAboveTxCap { gas, cap } => (
                Self::INVALID_INPUT,
                RefusalData::GasAboveTransactionCap { gas: U64::from(gas), cap: U64::from(cap) },
            ),
            CheckRefusal::IntrinsicGasTooLow => {
                (Self::INVALID_INPUT, RefusalData::IntrinsicGasTooLow)
            }
            CheckRefusal::ZeroMaxFee => (Self::INVALID_INPUT, RefusalData::ZeroMaxFee),
            CheckRefusal::MaxPriorityFeeBelowMinimum { minimum } => (
                Self::REJECTED,
                RefusalData::MaxPriorityFeeBelowMinimum {
                    min_max_priority_fee_per_gas: U128::from(minimum),
                },
            ),
            CheckRefusal::Signature => (Self::INVALID_PARAMS, RefusalData::InvalidSignature),
            CheckRefusal::SenderHasCode => (Self::REJECTED, RefusalData::SenderNotEoa),
            CheckRefusal::EmptyAuthorizationList => {
                (Self::INVALID_INPUT, RefusalData::EmptyAuthorizationList)
            }
            CheckRefusal::SenderMismatch => (Self::REJECTED, RefusalData::SenderMismatch),
            CheckRefusal::Structure(_) => (Self::REJECTED, RefusalData::InvalidBaseTransaction),
            CheckRefusal::Auth(_) => (Self::REJECTED, RefusalData::Unauthorized),
            CheckRefusal::Nonce(_) => (Self::REJECTED, RefusalData::InvalidNonceMode),
            CheckRefusal::Window(_) => (Self::REJECTED, RefusalData::InvalidWindow),
            CheckRefusal::Replayed => (Self::REJECTED, RefusalData::OneTimeIdUsed),
            CheckRefusal::DelegationOverCode => (Self::REJECTED, RefusalData::DelegationOverCode),
            CheckRefusal::Validity(ref error) => return error.into(),
            CheckRefusal::Facts(ref error) => return error.into(),
            CheckRefusal::TypeNotActive => {
                (Self::REJECTED, RefusalData::TransactionTypeNotSupported)
            }
            CheckRefusal::GasAboveBlockLimit { gas, limit } => (
                Self::INVALID_INPUT,
                RefusalData::GasAboveBlockLimit { gas: U64::from(gas), limit: U64::from(limit) },
            ),
            CheckRefusal::DaFootprint { footprint, limit } => (
                Self::REJECTED,
                RefusalData::DaFootprintAboveBlockLimit {
                    footprint: U64::from(footprint),
                    limit: U64::from(limit),
                },
            ),
            CheckRefusal::NoncelessWindowTooFar => (Self::REJECTED, RefusalData::WindowTooFar),
            CheckRefusal::InsufficientFunds { account, balance, cost } => {
                (Self::REJECTED, RefusalData::InsufficientFunds { account, balance, cost })
            }
        };
        Self::refused(code, refusal, data)
    }
}

impl From<&ValidityError> for SubmitError {
    fn from(error: &ValidityError) -> Self {
        let data = match *error {
            ValidityError::SplitMask { index } => RefusalData::SplitStorageMask { index },
            ValidityError::ValueOutsideMask { index } => {
                RefusalData::StorageValueOutsideMask { index }
            }
            ValidityError::FlashblockIndex { index } => {
                RefusalData::FlashblockIndexUnsupported { index }
            }
            ValidityError::MissingExpiry => RefusalData::MissingBlockExpiry,
            ValidityError::Expired { index, bound } => {
                RefusalData::PredicateExpired { index, bound: Some(bound) }
            }
            ValidityError::ExpiryTooFar { index, bound } => RefusalData::PredicateExpiryTooFar {
                index,
                bound,
                max_expiry_secs: U64::from(Validity::MAX_EXPIRY_SECS),
            },
            ValidityError::MissingSignature => {
                return (&ValidityAuthorizationError::MissingSignature).into();
            }
            ValidityError::UnexpectedSignature => {
                return (&ValidityAuthorizationError::UnexpectedSignature).into();
            }
            ValidityError::MissingChainId => {
                return (&ValidityAuthorizationError::MissingChainId).into();
            }
            ValidityError::InvalidSignature => {
                return (&ValidityAuthorizationError::InvalidSignature).into();
            }
        };
        Self::refused(Self::INVALID_PARAMS, error, data)
    }
}

impl From<&FactsError> for SubmitError {
    fn from(error: &FactsError) -> Self {
        let (code, data) = match error {
            FactsError::MaxPriorityFeeAboveMaxFee => {
                (Self::REJECTED, RefusalData::MaxPriorityFeeAboveMaxFee)
            }
            FactsError::ZeroGasLimit => (Self::INVALID_INPUT, RefusalData::ZeroGasLimit),
            FactsError::DuplicateAccount => (Self::REJECTED, RefusalData::InvalidBaseTransaction),
            FactsError::TooManyConditions => {
                (Self::INVALID_PARAMS, RefusalData::TooManyPredicateConditions)
            }
            FactsError::NeverHolds => (Self::INVALID_PARAMS, RefusalData::PredicateNeverHolds),
            FactsError::EmptyWindow | FactsError::UnboundedOneTimeId => {
                (Self::REJECTED, RefusalData::InvalidWindow)
            }
        };
        Self::refused(code, error, data)
    }
}

impl From<&PoolRefusal> for SubmitError {
    fn from(refusal: &PoolRefusal) -> Self {
        let (code, data) = match *refusal {
            PoolRefusal::OtherPredicates => {
                (Self::INVALID_INPUT, RefusalData::HeldWithOtherPredicates)
            }
            PoolRefusal::ReplaySlotConsumed { nonce, next_nonce } => (
                Self::INVALID_INPUT,
                RefusalData::NonceTooLow {
                    nonce: U64::from(nonce),
                    next_nonce: U64::from(next_nonce),
                },
            ),
            PoolRefusal::Expired(ConditionSource::Predicate(index)) => {
                (Self::INVALID_PARAMS, RefusalData::PredicateExpired { index, bound: None })
            }
            // A max fee tests the base fee, which falls as well as rises, so it never expires.
            PoolRefusal::Expired(ConditionSource::Window | ConditionSource::MaxFee) => {
                (Self::REJECTED, RefusalData::WindowEnded)
            }
            PoolRefusal::InsufficientFunds { account, balance, cost } => {
                (Self::REJECTED, RefusalData::InsufficientFunds { account, balance, cost })
            }
            PoolRefusal::ReplacementUnderpriced {
                min_max_fee_per_gas,
                min_max_priority_fee_per_gas,
            } => (
                Self::INVALID_INPUT,
                RefusalData::ReplacementUnderpriced {
                    min_max_fee_per_gas: U128::from(min_max_fee_per_gas),
                    min_max_priority_fee_per_gas: U128::from(min_max_priority_fee_per_gas),
                },
            ),
            PoolRefusal::AccountFull { account, limit } => (
                Self::REJECTED,
                RefusalData::AccountLimitReached { account, limit: U64::from(limit) },
            ),
            PoolRefusal::PoolFull { min_coinbase_payment_per_gas } => (
                Self::REJECTED,
                RefusalData::PoolFull {
                    min_coinbase_payment_per_gas: min_coinbase_payment_per_gas.map(U128::from),
                },
            ),
        };
        Self::refused(code, refusal, data)
    }
}

impl From<&Refusal> for SubmitError {
    fn from(refusal: &Refusal) -> Self {
        match refusal {
            Refusal::Check(refusal) => refusal.into(),
            Refusal::Pool(refusal) => refusal.into(),
        }
    }
}

impl From<Failure> for SubmitError {
    /// The leader took no decision on this submission.
    /// The `data.reason` names the failure in the public contract's camelCase, apart from the
    /// metric label.
    fn from(failure: Failure) -> Self {
        let reason = match failure {
            Failure::Stopping => "stopping",
            Failure::StateUnavailable => "stateUnavailable",
            Failure::HeadMoving => "headMoving",
            Failure::CheckPanicked => "internal",
        };
        Self::undecided(reason, format!("the leader took no decision ({failure})"))
    }
}

impl From<&ValidityAuthorizationError> for SubmitError {
    /// Keeps the mempool-off answer: the message, and the stable label as `data`.
    fn from(error: &ValidityAuthorizationError) -> Self {
        Self {
            code: Self::INVALID_PARAMS,
            message: error.to_string(),
            data: Some(Value::from(error.as_label())),
        }
    }
}

impl From<&ValidityPredicateError> for SubmitError {
    fn from(error: &ValidityPredicateError) -> Self {
        let data = match *error {
            ValidityPredicateError::Empty => RefusalData::NoPredicates,
            ValidityPredicateError::TooMany { count, max } => {
                RefusalData::TooManyPredicates { count, max }
            }
            ValidityPredicateError::StorageValueOutsideMask { index } => {
                RefusalData::StorageValueOutsideMask { index }
            }
            ValidityPredicateError::UnsupportedFlashblockIndex { index } => {
                RefusalData::FlashblockIndexUnsupported { index }
            }
        };
        Self::refused(Self::INVALID_PARAMS, error, data)
    }
}

impl From<&InadmissibleValidity> for SubmitError {
    fn from(error: &InadmissibleValidity) -> Self {
        match error {
            InadmissibleValidity::Predicates(error) => error.into(),
            InadmissibleValidity::Signature(error) => error.into(),
        }
    }
}

impl From<SubmitError> for ErrorObjectOwned {
    fn from(error: SubmitError) -> Self {
        Self::owned(error.code, error.message, error.data)
    }
}
