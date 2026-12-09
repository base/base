//! State predicates carried by pooled transactions.

use std::fmt;

use alloy_primitives::{Address, Signature, U256};
use base_mempool::Op;
use base_mempool_check::{Predicate, Validity, ValiditySignatureMode};
use revm::Database;
use serde::{Deserializer, de};

use crate::ValidityAuthorizationError;

/// Default maximum number of experimental validity predicates carried by one transaction.
pub const DEFAULT_MAX_VALIDITY_PREDICATES: usize = 64;

/// Error returned when a batch of validity predicates fails ingress validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidityPredicateError {
    /// The submission carried no predicates.
    ///
    /// A predicate-less submission has no advanced semantics to enforce, so it is
    /// rejected rather than treated as a plain private transaction.
    #[error("validity predicates must not be empty")]
    Empty,
    /// The submission carried more predicates than the configured maximum.
    #[error("too many validity predicates: {count} (maximum {max})")]
    TooMany {
        /// Number of predicates supplied.
        count: usize,
        /// Maximum number of predicates permitted.
        max: usize,
    },
    /// A storage predicate's comparison value has bits set outside its mask.
    ///
    /// Because the loaded storage value is masked before comparison, bits set in
    /// `value` outside `mask` could never match and indicate a malformed request.
    /// `index` is the position of the offending predicate within the batch.
    #[error("storage predicate at index {index} has value bits set outside its mask")]
    StorageValueOutsideMask {
        /// Position of the offending predicate within the batch.
        index: usize,
    },
    /// The submission carried a flashblock-index predicate, which no builder can satisfy.
    ///
    /// The variant stays decodable so submitters get this error instead of a parse
    /// failure. `index` is the position of the offending predicate within the batch.
    #[error(
        "flashblock_index predicate at index {index} is not supported: Base no longer builds flashblocks"
    )]
    UnsupportedFlashblockIndex {
        /// Position of the offending predicate within the batch.
        index: usize,
    },
}

/// Stable predicate-kind identifiers in the EIP-712 signing contract, named on the wire by the
/// predicate's `type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum ValidityPredicateKind {
    /// Account balance comparison.
    Balance = 0,
    /// Masked storage comparison.
    Storage = 1,
    /// Block-number comparison.
    BlockNumber = 2,
    /// Flashblock-index comparison.
    FlashblockIndex = 3,
    /// Account protocol-nonce comparison.
    Nonce = 4,
}

/// A comparison used by a [`ValidityPredicate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[repr(u8)]
pub enum ValidityOperator {
    /// Less than.
    #[serde(rename = "<")]
    LessThan = 0,
    /// Less than or equal to.
    #[serde(rename = "<=")]
    LessThanOrEqual = 1,
    /// Equal to.
    #[serde(rename = "=")]
    Equal = 2,
    /// Not equal to.
    #[serde(rename = "!=")]
    NotEqual = 3,
    /// Greater than.
    #[serde(rename = ">")]
    GreaterThan = 4,
    /// Greater than or equal to.
    #[serde(rename = ">=")]
    GreaterThanOrEqual = 5,
}

impl ValidityOperator {
    /// Returns whether `left op right` holds.
    #[must_use]
    pub fn matches(self, left: U256, right: U256) -> bool {
        match self {
            Self::LessThan => left < right,
            Self::LessThanOrEqual => left <= right,
            Self::Equal => left == right,
            Self::NotEqual => left != right,
            Self::GreaterThan => left > right,
            Self::GreaterThanOrEqual => left >= right,
        }
    }
}

impl From<Op> for ValidityOperator {
    fn from(op: Op) -> Self {
        match op {
            Op::Lt => Self::LessThan,
            Op::Le => Self::LessThanOrEqual,
            Op::Eq => Self::Equal,
            Op::Ne => Self::NotEqual,
            Op::Gt => Self::GreaterThan,
            Op::Ge => Self::GreaterThanOrEqual,
        }
    }
}

impl From<ValidityOperator> for Op {
    fn from(op: ValidityOperator) -> Self {
        match op {
            ValidityOperator::LessThan => Self::Lt,
            ValidityOperator::LessThanOrEqual => Self::Le,
            ValidityOperator::Equal => Self::Eq,
            ValidityOperator::NotEqual => Self::Ne,
            ValidityOperator::GreaterThan => Self::Gt,
            ValidityOperator::GreaterThanOrEqual => Self::Ge,
        }
    }
}

/// Block-level context evaluated by non-state [`ValidityPredicate`] variants.
///
/// Carries the properties of the block currently being built so that
/// [`ValidityPredicate::BlockNumber`] can be checked without reading state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PredicateContext {
    /// Number of the block currently being built.
    pub block_number: u64,
}

/// A declared condition for a transaction.
///
/// The JSON representation uses a `type` tag and a `params` object, accepting
/// `balance`, `nonce`, `storage`, `block_number`, or `flashblock_index`. A `storage`
/// predicate compares `storage(address, slot) & mask` with `value`; omitted
/// masks default to [`U256::MAX`]. The `balance` and `nonce` predicates have the
/// same comparison fields but do not accept `slot` or `mask`. A `nonce` predicate
/// reads the account's protocol nonce, not a Base transaction channel nonce. The
/// `block_number` predicate compares the block currently being built against
/// `value`. It and `flashblock_index` accept only `op` and `value`;
/// `flashblock_index` is rejected at ingress and never holds.
///
/// `params` decodes into typed fields whichever of `type` and `params` comes first, so a
/// request cannot make the node buffer `params` as an untyped tree before its type is known.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", content = "params", rename_all = "snake_case")]
pub enum ValidityPredicate {
    /// Compares an account balance with a value.
    Balance {
        /// Account whose balance is read.
        address: Address,
        /// Comparison to apply to the account balance.
        op: ValidityOperator,
        /// Right-hand comparison value.
        value: U256,
    },
    /// Compares an account's protocol nonce with a value.
    Nonce {
        /// Account whose protocol nonce is read.
        address: Address,
        /// Comparison to apply to the account nonce.
        op: ValidityOperator,
        /// Right-hand comparison value.
        value: U256,
    },
    /// Compares a masked storage value with a value.
    Storage {
        /// Contract whose storage is read.
        address: Address,
        /// Storage slot to read.
        slot: U256,
        /// Bit mask applied to the loaded storage value.
        mask: U256,
        /// Comparison to apply to the masked storage value.
        op: ValidityOperator,
        /// Right-hand comparison value.
        value: U256,
    },
    /// Compares the number of the block being built with a value.
    BlockNumber {
        /// Comparison to apply to the block number.
        op: ValidityOperator,
        /// Right-hand comparison value.
        value: U256,
    },
    /// Flashblock-index comparison, kept so signed submissions still decode; it never holds.
    FlashblockIndex {
        /// Comparison to apply to the flashblock index.
        op: ValidityOperator,
        /// Right-hand comparison value.
        value: U256,
    },
}

impl ValidityPredicate {
    /// Returns the stable identifier used by the wallet signing contract.
    pub const fn kind(&self) -> ValidityPredicateKind {
        match self {
            Self::Balance { .. } => ValidityPredicateKind::Balance,
            Self::Storage { .. } => ValidityPredicateKind::Storage,
            Self::BlockNumber { .. } => ValidityPredicateKind::BlockNumber,
            Self::FlashblockIndex { .. } => ValidityPredicateKind::FlashblockIndex,
            Self::Nonce { .. } => ValidityPredicateKind::Nonce,
        }
    }

    /// Returns the default mask for storage predicates.
    #[must_use]
    pub const fn default_mask() -> U256 {
        U256::MAX
    }

    /// Validates that this predicate's parameters are internally consistent.
    ///
    /// A storage predicate's comparison value must not set any bits outside its
    /// mask, since the loaded value is masked before comparison. `index` is the
    /// predicate's position within its submitted batch and is embedded into any
    /// returned error so callers can report which predicate failed. Returning the
    /// specific [`ValidityPredicateError`] keeps the diagnosis with the predicate
    /// itself, so new failure modes surface as distinct errors instead of
    /// collapsing into a single caller-assigned variant.
    pub fn validate_params(&self, index: usize) -> Result<(), ValidityPredicateError> {
        match self {
            Self::Storage { mask, value, .. } if (*value & !*mask) != U256::ZERO => {
                Err(ValidityPredicateError::StorageValueOutsideMask { index })
            }
            Self::FlashblockIndex { .. } => {
                Err(ValidityPredicateError::UnsupportedFlashblockIndex { index })
            }
            _ => Ok(()),
        }
    }

    /// Validates a batch of predicates submitted at ingress.
    ///
    /// Rejects an empty batch, a batch larger than `max`, and any predicate
    /// whose parameters are internally inconsistent.
    pub fn validate_batch(predicates: &[Self], max: usize) -> Result<(), ValidityPredicateError> {
        if predicates.is_empty() {
            return Err(ValidityPredicateError::Empty);
        }
        if predicates.len() > max {
            return Err(ValidityPredicateError::TooMany { count: predicates.len(), max });
        }
        for (index, predicate) in predicates.iter().enumerate() {
            predicate.validate_params(index)?;
        }
        Ok(())
    }

    /// Returns whether this predicate holds against the current build.
    ///
    /// State-reading variants ([`Self::Balance`], [`Self::Nonce`], [`Self::Storage`]) query
    /// `db`; [`Self::BlockNumber`] reads `context` instead, and [`Self::FlashblockIndex`]
    /// never holds because no builder produces flashblocks. An absent account has
    /// a zero balance and nonce. Storage values are masked before comparison. Callers must
    /// treat database errors as an inability to verify the predicate rather than
    /// as a successful match.
    pub fn matches<DB: Database>(
        &self,
        db: &mut DB,
        context: &PredicateContext,
    ) -> Result<bool, DB::Error> {
        match self {
            Self::Balance { address, op, value } => {
                let balance = db.basic(*address)?.map_or(U256::ZERO, |account| account.balance);
                Ok(op.matches(balance, *value))
            }
            Self::Nonce { address, op, value } => {
                let nonce = db.basic(*address)?.map_or(0, |account| account.nonce);
                Ok(op.matches(U256::from(nonce), *value))
            }
            Self::Storage { address, slot, mask, op, value } => {
                let storage = db.storage(*address, *slot)? & *mask;
                Ok(op.matches(storage, *value))
            }
            Self::BlockNumber { op, value } => {
                Ok(op.matches(U256::from(context.block_number), *value))
            }
            Self::FlashblockIndex { .. } => Ok(false),
        }
    }

    /// Returns whether build-position upper bounds make this batch permanently
    /// ineligible at or after `context`.
    ///
    /// `block_number` strictly increases across blocks, so a [`Self::BlockNumber`]
    /// predicate whose upper bound the build has already passed can never hold
    /// again, and a [`Self::FlashblockIndex`] predicate never holds at all. The
    /// transaction is then permanently ineligible and should be evicted rather than
    /// parked for a later rescan. State predicates ([`Self::Balance`],
    /// [`Self::Nonce`], [`Self::Storage`]) never make a batch expired.
    /// In particular, a nonce that passes an `=`, `<`, or `<=` bound still
    /// parks the transaction rather than expiring it from a state observation.
    /// The required block-number upper bound limits its lifetime and re-evaluations.
    ///
    /// The check is conservative — it reports `true` only when expiry is
    /// provable from upper-bound comparisons (`<`, `<=`, `=`), so any shape it
    /// does not recognize simply parks as before rather than being wrongly
    /// discarded.
    #[must_use]
    pub fn is_batch_expired(predicates: &[Self], context: &PredicateContext) -> bool {
        let current_block = U256::from(context.block_number);

        // Tightest inclusive block upper bound. `None` means unbounded.
        let mut block_upper: Option<U256> = None;

        for predicate in predicates {
            let (op, value) = match predicate {
                Self::BlockNumber { op, value } => (op, value),
                Self::FlashblockIndex { .. } => return true,
                // State mismatches, including passed nonce bounds, rely on block expiry.
                Self::Balance { .. } | Self::Nonce { .. } | Self::Storage { .. } => continue,
            };
            // Only `<`, `<=`, `=` cap a value from above; `!=`, `>`, `>=` do not.
            let candidate = match op {
                ValidityOperator::LessThan => match value.checked_sub(U256::from(1)) {
                    Some(max) => max,
                    // `< 0` can never hold because block numbers are non-negative,
                    // so the batch is permanently expired.
                    None => return true,
                },
                ValidityOperator::LessThanOrEqual | ValidityOperator::Equal => *value,
                ValidityOperator::NotEqual
                | ValidityOperator::GreaterThan
                | ValidityOperator::GreaterThanOrEqual => continue,
            };
            block_upper = Some(block_upper.map_or(candidate, |current| current.min(candidate)));
        }

        // No block at or after the current one can satisfy the block predicates.
        block_upper.is_some_and(|max| max < current_block)
    }

    /// Returns the inclusive last block at which these predicates can still be
    /// satisfied, when the `block_number` predicates impose a finite upper bound.
    ///
    /// Returns `Some(0)` when the predicates are already unsatisfiable at any
    /// block (drop as soon as the chain advances), including any
    /// [`Self::FlashblockIndex`], and `None` when no `block_number` upper bound
    /// applies or the bound exceeds [`u64::MAX`]. This is the pool-side projection
    /// of [`Self::is_batch_expired`].
    #[must_use]
    pub fn block_expiry_bound(predicates: &[Self]) -> Option<u64> {
        let mut upper: Option<U256> = None;
        for predicate in predicates {
            let (op, value) = match predicate {
                Self::BlockNumber { op, value } => (op, value),
                Self::FlashblockIndex { .. } => return Some(0),
                Self::Balance { .. } | Self::Nonce { .. } | Self::Storage { .. } => continue,
            };
            let candidate = match op {
                ValidityOperator::LessThan => match value.checked_sub(U256::from(1)) {
                    Some(max) => max,
                    // `< 0` can never hold, so the batch is permanently expired.
                    None => return Some(0),
                },
                ValidityOperator::LessThanOrEqual | ValidityOperator::Equal => *value,
                ValidityOperator::NotEqual
                | ValidityOperator::GreaterThan
                | ValidityOperator::GreaterThanOrEqual => continue,
            };
            upper = Some(upper.map_or(candidate, |current| current.min(candidate)));
        }
        upper.and_then(|bound| u64::try_from(bound).ok())
    }
}

impl From<&ValidityPredicate> for Predicate {
    fn from(predicate: &ValidityPredicate) -> Self {
        match *predicate {
            ValidityPredicate::Balance { address, op, value } => {
                Self::Balance { address, op: op.into(), value }
            }
            ValidityPredicate::Nonce { address, op, value } => {
                Self::Nonce { address, op: op.into(), value }
            }
            ValidityPredicate::Storage { address, slot, mask, op, value } => {
                Self::Storage { address, slot, mask, op: op.into(), value }
            }
            ValidityPredicate::BlockNumber { op, value } => {
                Self::BlockNumber { op: op.into(), value }
            }
            ValidityPredicate::FlashblockIndex { op, value } => {
                Self::FlashblockIndex { op: op.into(), value }
            }
        }
    }
}

impl<'de> serde::Deserialize<'de> for ValidityPredicate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The wire form: the kind, and every parameter any kind takes. A field present with
        /// `null` is refused like any value of the wrong type.
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            #[serde(rename = "type")]
            kind: ValidityPredicateKind,
            params: Params,
        }

        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Params {
            #[serde(default, deserialize_with = "present")]
            address: Option<Address>,
            #[serde(default, deserialize_with = "present")]
            slot: Option<U256>,
            #[serde(default, deserialize_with = "present")]
            mask: Option<U256>,
            op: ValidityOperator,
            value: U256,
        }

        fn present<'de, D: Deserializer<'de>, T: serde::Deserialize<'de>>(
            deserializer: D,
        ) -> Result<Option<T>, D::Error> {
            T::deserialize(deserializer).map(Some)
        }

        const ACCOUNT: &[&str] = &["address", "op", "value"];
        const BLOCK: &[&str] = &["op", "value"];
        let wire = Wire::deserialize(deserializer)?;
        let params = wire.params;
        let (op, value) = (params.op, params.value);
        let refuse = |present: bool, field: &'static str, expected: &'static [&'static str]| {
            if present { Err(de::Error::unknown_field(field, expected)) } else { Ok(()) }
        };
        let address = || params.address.ok_or_else(|| de::Error::missing_field("address"));
        match wire.kind {
            ValidityPredicateKind::Balance | ValidityPredicateKind::Nonce => {
                refuse(params.slot.is_some(), "slot", ACCOUNT)?;
                refuse(params.mask.is_some(), "mask", ACCOUNT)?;
                let address = address()?;
                Ok(if wire.kind == ValidityPredicateKind::Balance {
                    Self::Balance { address, op, value }
                } else {
                    Self::Nonce { address, op, value }
                })
            }
            ValidityPredicateKind::Storage => Ok(Self::Storage {
                address: address()?,
                slot: params.slot.ok_or_else(|| de::Error::missing_field("slot"))?,
                mask: params.mask.unwrap_or_else(Self::default_mask),
                op,
                value,
            }),
            ValidityPredicateKind::BlockNumber | ValidityPredicateKind::FlashblockIndex => {
                refuse(params.address.is_some(), "address", BLOCK)?;
                refuse(params.slot.is_some(), "slot", BLOCK)?;
                refuse(params.mask.is_some(), "mask", BLOCK)?;
                Ok(if wire.kind == ValidityPredicateKind::BlockNumber {
                    Self::BlockNumber { op, value }
                } else {
                    Self::FlashblockIndex { op, value }
                })
            }
        }
    }
}

impl From<Predicate> for ValidityPredicate {
    fn from(predicate: Predicate) -> Self {
        match predicate {
            Predicate::Balance { address, op, value } => {
                Self::Balance { address, op: op.into(), value }
            }
            Predicate::Nonce { address, op, value } => {
                Self::Nonce { address, op: op.into(), value }
            }
            Predicate::Storage { address, slot, mask, op, value } => {
                Self::Storage { address, slot, mask, op: op.into(), value }
            }
            Predicate::BlockNumber { op, value } => Self::BlockNumber { op: op.into(), value },
            Predicate::FlashblockIndex { op, value } => {
                Self::FlashblockIndex { op: op.into(), value }
            }
        }
    }
}

/// Deserializes a sequence of [`ValidityPredicate`] while rejecting the batch as
/// soon as it exceeds [`DEFAULT_MAX_VALIDITY_PREDICATES`].
///
/// The count limit is otherwise enforced only after the whole vector has been
/// deserialized (see [`ValidityPredicate::validate_batch`] and
/// [`TransactionValidity::validate`]). That late check still allocates one
/// object per submitted item, so an unauthenticated caller can force the node to
/// parse and allocate tens of thousands of predicates that are ultimately
/// rejected. Aborting mid-stream at item 65 bounds the allocation to at most
/// `DEFAULT_MAX_VALIDITY_PREDICATES + 1` predicates regardless of the request
/// body size.
///
/// The bound is the fixed wire ceiling ([`DEFAULT_MAX_VALIDITY_PREDICATES`]), not
/// a node's configured maximum: deserialization has no access to runtime
/// configuration, and a node's configured maximum can never exceed this ceiling.
/// The configured maximum is still enforced afterward by the count check.
pub fn deserialize_bounded_predicates<'de, D>(
    deserializer: D,
) -> Result<Vec<ValidityPredicate>, D::Error>
where
    D: Deserializer<'de>,
{
    struct BoundedPredicatesVisitor;

    impl<'de> de::Visitor<'de> for BoundedPredicatesVisitor {
        type Value = Vec<ValidityPredicate>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "a sequence of at most {DEFAULT_MAX_VALIDITY_PREDICATES} validity predicates"
            )
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: de::SeqAccess<'de>,
        {
            // Cap the preallocation independently of the caller-reported length
            // hint so a large hint cannot itself drive a large allocation.
            let mut predicates = Vec::with_capacity(
                seq.size_hint().unwrap_or(0).min(DEFAULT_MAX_VALIDITY_PREDICATES),
            );
            while let Some(predicate) = seq.next_element::<ValidityPredicate>()? {
                if predicates.len() == DEFAULT_MAX_VALIDITY_PREDICATES {
                    return Err(de::Error::custom(format!(
                        "too many validity predicates: maximum {DEFAULT_MAX_VALIDITY_PREDICATES}"
                    )));
                }
                predicates.push(predicate);
            }
            Ok(predicates)
        }
    }

    deserializer.deserialize_seq(BoundedPredicatesVisitor)
}

/// Why a copy refuses a validity sidecar from a trusted caller before its mempool checks the
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InadmissibleValidity {
    /// The predicates break a limit of this copy.
    #[error(transparent)]
    Predicates(#[from] ValidityPredicateError),
    /// The signature is absent where the policy requires one, or present without predicates.
    #[error(transparent)]
    Signature(#[from] ValidityAuthorizationError),
}

/// Experimental validity predicates carried with a validated transaction.
/// The builder evaluates these predicates against each candidate insertion point.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct TransactionValidity {
    /// Predicates intended to control when the transaction is valid for inclusion.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_bounded_predicates"
    )]
    pub validity: Vec<ValidityPredicate>,
    /// EIP-712 authorization by the transaction sender, required when enforcement is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validity_signature: Option<Signature>,
}

impl From<&TransactionValidity> for Validity {
    fn from(validity: &TransactionValidity) -> Self {
        Self {
            predicates: validity.validity.iter().map(Predicate::from).collect(),
            signature: validity.validity_signature,
        }
    }
}

impl TransactionValidity {
    /// Holds the signature's presence to `mode`: none without predicates, and one with them
    /// when `mode` requires it. Raw ingress also verifies a present signature with
    /// [`crate::ValidityAuthorization`]; a trusted caller already has.
    pub const fn check_signature(
        &self,
        mode: ValiditySignatureMode,
    ) -> Result<(), ValidityAuthorizationError> {
        match (mode, self.validity.is_empty(), self.validity_signature.is_some()) {
            (ValiditySignatureMode::Off, _, _) => Ok(()),
            (_, true, true) => Err(ValidityAuthorizationError::UnexpectedSignature),
            (ValiditySignatureMode::Required, false, false) => {
                Err(ValidityAuthorizationError::MissingSignature)
            }
            _ => Ok(()),
        }
    }

    /// Holds the sidecar a trusted caller sends to this copy's limits: at most
    /// `max_predicates` predicates, and a signature present as `mode` requires. The builder RPC
    /// and the peer loader both admit by this rule.
    pub fn admit(
        &self,
        max_predicates: usize,
        mode: ValiditySignatureMode,
    ) -> Result<(), InadmissibleValidity> {
        let count = self.validity.len();
        if count > max_predicates {
            return Err(ValidityPredicateError::TooMany { count, max: max_predicates }.into());
        }
        Ok(self.check_signature(mode)?)
    }
}

/// The wire form of what the mempool holds: the inverse of `Validity::from(&TransactionValidity)`.
impl From<&Validity> for TransactionValidity {
    fn from(validity: &Validity) -> Self {
        Self {
            validity: validity.predicates.iter().copied().map(ValidityPredicate::from).collect(),
            validity_signature: validity.signature,
        }
    }
}

#[cfg(test)]
mod tests {
    use revm::{database::InMemoryDB, state::AccountInfo};
    use serde_json::json;

    use super::*;

    /// A predicate context at an arbitrary block.
    fn test_context() -> PredicateContext {
        PredicateContext { block_number: 100 }
    }

    #[test]
    fn deserializes_storage_predicate_with_default_mask() {
        let predicate: ValidityPredicate = serde_json::from_str(
            r#"{"type":"storage","params":{"address":"0x1111111111111111111111111111111111111111","slot":"0x7","op":"=","value":"0x12ab"}}"#,
        )
        .unwrap();

        assert_eq!(
            predicate,
            ValidityPredicate::Storage {
                address: Address::repeat_byte(0x11),
                slot: U256::from(7),
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::from(0x12ab),
            }
        );
    }

    #[test]
    fn predicate_json_rejects_fields_not_supported_by_its_type() {
        let balance_with_slot = r#"{"type":"balance","params":{"address":"0x1111111111111111111111111111111111111111","slot":"0x7","op":"=","value":"0x0"}}"#;
        let storage_without_slot = r#"{"type":"storage","params":{"address":"0x1111111111111111111111111111111111111111","op":"=","value":"0x0"}}"#;

        assert!(serde_json::from_str::<ValidityPredicate>(balance_with_slot).is_err());
        assert!(serde_json::from_str::<ValidityPredicate>(storage_without_slot).is_err());
    }

    /// `params` decodes the same whichever of `type` and `params` comes first, and a large
    /// array where a parameter belongs fails the same way in both orders.
    #[test]
    fn predicate_json_decodes_in_either_key_order() {
        let params = r#"{"address":"0x1111111111111111111111111111111111111111","slot":"0x7","op":"=","value":"0x1"}"#;
        let type_first = format!(r#"{{"type":"storage","params":{params}}}"#);
        let params_first = format!(r#"{{"params":{params},"type":"storage"}}"#);
        let decoded = serde_json::from_str::<ValidityPredicate>(&type_first).unwrap();
        assert_eq!(serde_json::from_str::<ValidityPredicate>(&params_first).unwrap(), decoded);

        let array = format!("[{}0]", "0,".repeat(100_000));
        let params = format!(r#"{{"address":{array},"op":"=","value":"0x1"}}"#);
        let type_first = format!(r#"{{"type":"balance","params":{params}}}"#);
        let params_first = format!(r#"{{"params":{params},"type":"balance"}}"#);
        let error = |json: &str| {
            let error = serde_json::from_str::<ValidityPredicate>(json).unwrap_err().to_string();
            error.split(" at line").next().unwrap().to_owned()
        };
        assert_eq!(error(&type_first), "invalid length 21, expected exactly 20 bytes");
        assert_eq!(error(&params_first), error(&type_first));
    }

    #[test]
    fn predicate_json_rejects_flattened_parameters() {
        let flattened = r#"{"type":"balance","address":"0x1111111111111111111111111111111111111111","op":"=","value":"0x0"}"#;

        assert!(serde_json::from_str::<ValidityPredicate>(flattened).is_err());
    }

    #[test]
    fn serializes_predicate_parameters_under_params() {
        let predicate = ValidityPredicate::Balance {
            address: Address::repeat_byte(0x11),
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::from(1),
        };

        assert_eq!(
            serde_json::to_value(predicate).unwrap(),
            json!({
                "type": "balance",
                "params": {
                    "address": "0x1111111111111111111111111111111111111111",
                    "op": ">=",
                    "value": "0x1",
                },
            })
        );
    }

    #[test]
    fn deserializes_every_comparison_operator() {
        for (op, expected) in [
            ("<", ValidityOperator::LessThan),
            ("<=", ValidityOperator::LessThanOrEqual),
            ("=", ValidityOperator::Equal),
            ("!=", ValidityOperator::NotEqual),
            (">", ValidityOperator::GreaterThan),
            (">=", ValidityOperator::GreaterThanOrEqual),
        ] {
            let predicate: ValidityPredicate = serde_json::from_str(&format!(
                r#"{{"type":"balance","params":{{"address":"0x1111111111111111111111111111111111111111","op":"{op}","value":"0x0"}}}}"#
            ))
            .unwrap();

            assert_eq!(
                predicate,
                ValidityPredicate::Balance {
                    address: Address::repeat_byte(0x11),
                    op: expected,
                    value: U256::ZERO,
                }
            );
        }
    }

    #[test]
    fn comparison_operators_match_expected_values() {
        for (op, expected) in [
            (ValidityOperator::LessThan, true),
            (ValidityOperator::LessThanOrEqual, true),
            (ValidityOperator::Equal, false),
            (ValidityOperator::NotEqual, true),
            (ValidityOperator::GreaterThan, false),
            (ValidityOperator::GreaterThanOrEqual, false),
        ] {
            assert_eq!(op.matches(U256::from(10), U256::from(11)), expected);
        }
    }

    #[test]
    fn predicates_match_current_state() {
        let address = Address::repeat_byte(0x11);
        let slot = U256::from(7);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            address,
            AccountInfo { balance: U256::from(10), ..Default::default() },
        );
        db.insert_account_storage(address, slot, U256::from(0xabcd)).unwrap();

        let balance = ValidityPredicate::Balance {
            address,
            op: ValidityOperator::GreaterThan,
            value: U256::from(9),
        };
        let storage = ValidityPredicate::Storage {
            address,
            slot,
            mask: U256::from(0xff),
            op: ValidityOperator::Equal,
            value: U256::from(0xcd),
        };

        assert!(balance.matches(&mut db, &test_context()).unwrap());
        assert!(storage.matches(&mut db, &test_context()).unwrap());
    }

    #[test]
    fn nonce_predicate_json_round_trips_and_rejects_storage_fields() {
        let value = json!({
            "type": "nonce",
            "params": {
                "address": "0x1111111111111111111111111111111111111111",
                "op": ">=",
                "value": "0x2",
            },
        });
        let predicate: ValidityPredicate = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            predicate,
            ValidityPredicate::Nonce {
                address: Address::repeat_byte(0x11),
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(2),
            }
        );
        assert_eq!(serde_json::to_value(predicate).unwrap(), value);
        for field in ["slot", "mask"] {
            let mut invalid = value.clone();
            invalid["params"][field] = json!("0x1");
            assert!(serde_json::from_value::<ValidityPredicate>(invalid).is_err());
        }
    }

    #[test]
    fn nonce_predicates_compare_current_account_nonce() {
        let address = Address::repeat_byte(0x11);
        let mut db = InMemoryDB::default();
        db.insert_account_info(address, AccountInfo { nonce: 10, ..Default::default() });
        for (op, value, expected) in [
            (ValidityOperator::LessThan, 11, true),
            (ValidityOperator::LessThan, 10, false),
            (ValidityOperator::LessThanOrEqual, 10, true),
            (ValidityOperator::LessThanOrEqual, 9, false),
            (ValidityOperator::Equal, 10, true),
            (ValidityOperator::Equal, 11, false),
            (ValidityOperator::NotEqual, 11, true),
            (ValidityOperator::NotEqual, 10, false),
            (ValidityOperator::GreaterThan, 9, true),
            (ValidityOperator::GreaterThan, 10, false),
            (ValidityOperator::GreaterThanOrEqual, 10, true),
            (ValidityOperator::GreaterThanOrEqual, 11, false),
        ] {
            let predicate = ValidityPredicate::Nonce { address, op, value: U256::from(value) };
            assert_eq!(predicate.matches(&mut db, &test_context()).unwrap(), expected);
        }
        db.insert_account_info(address, AccountInfo { nonce: u64::MAX, ..Default::default() });
        let predicate = ValidityPredicate::Nonce {
            address,
            op: ValidityOperator::Equal,
            value: U256::from(u64::MAX),
        };
        assert!(predicate.matches(&mut db, &test_context()).unwrap());
        let above_max = ValidityPredicate::Nonce {
            address,
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::from(u64::MAX) + U256::ONE,
        };
        assert!(!above_max.matches(&mut db, &test_context()).unwrap());
    }

    #[test]
    fn absent_accounts_have_zero_nonce() {
        let predicate = ValidityPredicate::Nonce {
            address: Address::repeat_byte(0x11),
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };
        assert!(predicate.matches(&mut InMemoryDB::default(), &test_context()).unwrap());
        assert!(!ValidityPredicate::is_batch_expired(&[predicate], &test_context()));
    }

    #[test]
    fn absent_accounts_have_zero_balance() {
        let predicate = ValidityPredicate::Balance {
            address: Address::repeat_byte(0x11),
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };

        assert!(predicate.matches(&mut InMemoryDB::default(), &test_context()).unwrap());
    }

    #[test]
    fn empty_payload_is_omitted() {
        assert_eq!(serde_json::to_value(TransactionValidity::default()).unwrap(), json!({}));
    }

    #[test]
    fn predicates_round_trip() {
        let value = json!({
            "validity": [{
                "type": "balance",
                "params": {
                    "address": "0x1111111111111111111111111111111111111111",
                    "op": "=",
                    "value": "0x2"
                }
            }]
        });
        let payload: TransactionValidity = serde_json::from_value(value.clone()).unwrap();

        assert_eq!(
            payload.validity,
            vec![ValidityPredicate::Balance {
                address: Address::repeat_byte(0x11),
                op: ValidityOperator::Equal,
                value: U256::from(2),
            }]
        );
        assert_eq!(serde_json::to_value(payload).unwrap(), value);
    }

    /// A single storage predicate encoded as JSON, used to assemble oversized
    /// `validity` arrays for the bounded-deserialization tests.
    fn storage_predicate_json() -> &'static str {
        r#"{"type":"storage","params":{"address":"0xabababababababababababababababababababab","slot":"0x1","op":"=","value":"0x789"}}"#
    }

    /// Builds a JSON `TransactionValidity` body carrying `count` predicates.
    fn transaction_validity_json(count: usize) -> String {
        let predicates = vec![storage_predicate_json(); count].join(",");
        format!(r#"{{"validity":[{predicates}]}}"#)
    }

    #[test]
    fn deserialize_accepts_exactly_the_maximum_predicates() {
        let json = transaction_validity_json(DEFAULT_MAX_VALIDITY_PREDICATES);
        let payload: TransactionValidity =
            serde_json::from_str(&json).expect("a full batch at the limit must decode");
        assert_eq!(payload.validity.len(), DEFAULT_MAX_VALIDITY_PREDICATES);
    }

    #[test]
    fn deserialize_rejects_predicate_past_the_maximum() {
        let json = transaction_validity_json(DEFAULT_MAX_VALIDITY_PREDICATES + 1);
        let error = serde_json::from_str::<TransactionValidity>(&json)
            .expect_err("a batch past the limit must fail to decode");
        assert!(
            error.to_string().contains("too many validity predicates"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn deserialize_stops_before_allocating_an_oversized_batch() {
        // The DoS shape: a body far larger than the limit must be rejected
        // without materializing every predicate. The bounded visitor aborts at
        // item 65 regardless of how many follow.
        let json = transaction_validity_json(100_000);
        let error = serde_json::from_str::<TransactionValidity>(&json)
            .expect_err("a massively oversized batch must fail to decode");
        assert!(
            error.to_string().contains("too many validity predicates"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn deserialize_bounded_predicates_directly_bounds_a_bare_sequence() {
        // The helper is exercised directly on a bare predicate array to prove
        // the bound is a property of the sequence visitor, independent of the
        // wrapping struct.
        let mut deserializer = serde_json::Deserializer::from_str("[]");
        let empty =
            deserialize_bounded_predicates(&mut deserializer).expect("an empty sequence decodes");
        assert!(empty.is_empty());

        let predicates =
            vec![storage_predicate_json(); DEFAULT_MAX_VALIDITY_PREDICATES + 1].join(",");
        let oversized = format!("[{predicates}]");
        let mut deserializer = serde_json::Deserializer::from_str(&oversized);
        let error = deserialize_bounded_predicates(&mut deserializer)
            .expect_err("an oversized sequence is rejected");
        assert!(error.to_string().contains("too many validity predicates"));
    }

    #[test]
    fn deserializes_block_number_and_flashblock_index_predicates() {
        let block_number: ValidityPredicate =
            serde_json::from_str(r#"{"type":"block_number","params":{"op":">=","value":"0x64"}}"#)
                .unwrap();
        let flashblock_index: ValidityPredicate = serde_json::from_str(
            r#"{"type":"flashblock_index","params":{"op":"<","value":"0x5"}}"#,
        )
        .unwrap();

        assert_eq!(
            block_number,
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(100),
            }
        );
        assert_eq!(
            flashblock_index,
            ValidityPredicate::FlashblockIndex {
                op: ValidityOperator::LessThan,
                value: U256::from(5),
            }
        );
    }

    #[test]
    fn block_number_and_flashblock_index_predicates_reject_state_fields() {
        let block_number_with_address = r#"{"type":"block_number","params":{"address":"0x1111111111111111111111111111111111111111","op":"=","value":"0x0"}}"#;
        let flashblock_index_with_slot =
            r#"{"type":"flashblock_index","params":{"slot":"0x1","op":"=","value":"0x0"}}"#;

        assert!(serde_json::from_str::<ValidityPredicate>(block_number_with_address).is_err());
        assert!(serde_json::from_str::<ValidityPredicate>(flashblock_index_with_slot).is_err());
    }

    #[test]
    fn block_level_predicates_match_context_without_reading_state() {
        let context = PredicateContext { block_number: 100 };
        let mut db = InMemoryDB::default();

        let block_number = ValidityPredicate::BlockNumber {
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::from(100),
        };
        let block_number_too_low = ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThan,
            value: U256::from(100),
        };
        let flashblock_index = ValidityPredicate::FlashblockIndex {
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::ZERO,
        };

        assert!(block_number.matches(&mut db, &context).unwrap());
        assert!(!block_number_too_low.matches(&mut db, &context).unwrap());
        assert!(!flashblock_index.matches(&mut db, &context).unwrap());
    }

    #[test]
    fn flashblock_index_predicate_round_trips() {
        let predicate = ValidityPredicate::FlashblockIndex {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(7),
        };

        assert_eq!(
            serde_json::to_value(&predicate).unwrap(),
            json!({
                "type": "flashblock_index",
                "params": {
                    "op": "<=",
                    "value": "0x7",
                },
            })
        );
        assert_eq!(
            serde_json::from_value::<ValidityPredicate>(serde_json::to_value(&predicate).unwrap())
                .unwrap(),
            predicate
        );
    }

    #[test]
    fn block_number_predicate_round_trips() {
        let predicate = ValidityPredicate::BlockNumber {
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::from(0x1234),
        };

        assert_eq!(
            serde_json::to_value(&predicate).unwrap(),
            json!({
                "type": "block_number",
                "params": {
                    "op": ">=",
                    "value": "0x1234",
                },
            })
        );
        assert_eq!(
            serde_json::from_value::<ValidityPredicate>(serde_json::to_value(&predicate).unwrap())
                .unwrap(),
            predicate
        );
    }

    #[test]
    fn validate_params_accepts_storage_value_within_mask() {
        let predicate = ValidityPredicate::Storage {
            address: Address::repeat_byte(0x11),
            slot: U256::from(1),
            mask: U256::from(0xff),
            op: ValidityOperator::Equal,
            value: U256::from(0xab),
        };

        assert_eq!(predicate.validate_params(0), Ok(()));
    }

    #[test]
    fn validate_params_rejects_storage_value_outside_mask_reporting_its_index() {
        let predicate = ValidityPredicate::Storage {
            address: Address::repeat_byte(0x11),
            slot: U256::from(1),
            mask: U256::from(0xff),
            op: ValidityOperator::Equal,
            value: U256::from(0x1ff),
        };

        assert_eq!(
            predicate.validate_params(3),
            Err(ValidityPredicateError::StorageValueOutsideMask { index: 3 })
        );
    }

    #[test]
    fn validate_params_ignores_mask_for_non_storage_predicates() {
        let predicate = ValidityPredicate::Balance {
            address: Address::repeat_byte(0x11),
            op: ValidityOperator::Equal,
            value: U256::MAX,
        };

        assert_eq!(predicate.validate_params(0), Ok(()));
    }

    #[test]
    fn validate_params_rejects_every_flashblock_index_predicate() {
        for op in [
            ValidityOperator::LessThan,
            ValidityOperator::LessThanOrEqual,
            ValidityOperator::Equal,
            ValidityOperator::NotEqual,
            ValidityOperator::GreaterThan,
            ValidityOperator::GreaterThanOrEqual,
        ] {
            let predicate = ValidityPredicate::FlashblockIndex { op, value: U256::from(1) };
            assert_eq!(
                predicate.validate_params(2).map_err(|error| error.to_string()),
                Err("flashblock_index predicate at index 2 is not supported: Base no longer builds flashblocks".to_string()),
                "expected {op:?} to be rejected",
            );
        }
    }

    #[test]
    fn validate_batch_rejects_flashblock_index_reporting_its_index() {
        let predicates = vec![
            ValidityPredicate::Balance {
                address: Address::repeat_byte(0x11),
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(1),
            },
            ValidityPredicate::FlashblockIndex { op: ValidityOperator::Equal, value: U256::ZERO },
        ];

        assert_eq!(
            ValidityPredicate::validate_batch(&predicates, DEFAULT_MAX_VALIDITY_PREDICATES),
            Err(ValidityPredicateError::UnsupportedFlashblockIndex { index: 1 })
        );
    }

    #[test]
    fn validate_batch_rejects_empty() {
        assert_eq!(
            ValidityPredicate::validate_batch(&[], DEFAULT_MAX_VALIDITY_PREDICATES),
            Err(ValidityPredicateError::Empty)
        );
    }

    #[test]
    fn validate_batch_rejects_too_many() {
        let predicate = ValidityPredicate::Balance {
            address: Address::ZERO,
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };
        let predicates = vec![predicate; DEFAULT_MAX_VALIDITY_PREDICATES + 1];

        assert_eq!(
            ValidityPredicate::validate_batch(&predicates, DEFAULT_MAX_VALIDITY_PREDICATES),
            Err(ValidityPredicateError::TooMany {
                count: DEFAULT_MAX_VALIDITY_PREDICATES + 1,
                max: DEFAULT_MAX_VALIDITY_PREDICATES,
            })
        );
    }

    #[test]
    fn validate_batch_accepts_valid_predicates() {
        let predicates = vec![
            ValidityPredicate::Balance {
                address: Address::repeat_byte(0x11),
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(1),
            },
            ValidityPredicate::Storage {
                address: Address::repeat_byte(0x22),
                slot: U256::from(7),
                mask: U256::from(0xff),
                op: ValidityOperator::Equal,
                value: U256::from(0xcd),
            },
        ];

        assert_eq!(
            ValidityPredicate::validate_batch(&predicates, DEFAULT_MAX_VALIDITY_PREDICATES),
            Ok(())
        );
    }

    #[test]
    fn validate_batch_rejects_malformed_predicate_reporting_its_index() {
        let valid = ValidityPredicate::Balance {
            address: Address::repeat_byte(0x11),
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };
        let malformed = ValidityPredicate::Storage {
            address: Address::repeat_byte(0x22),
            slot: U256::from(7),
            mask: U256::from(0xff),
            op: ValidityOperator::Equal,
            value: U256::from(0x100),
        };
        let predicates = vec![valid, malformed];

        assert_eq!(
            ValidityPredicate::validate_batch(&predicates, DEFAULT_MAX_VALIDITY_PREDICATES),
            Err(ValidityPredicateError::StorageValueOutsideMask { index: 1 })
        );
    }

    /// Builds a context at the given build position.
    fn context_at(block_number: u64) -> PredicateContext {
        PredicateContext { block_number }
    }

    /// A block-number predicate with the given operator and value.
    fn block_number(op: ValidityOperator, value: u64) -> ValidityPredicate {
        ValidityPredicate::BlockNumber { op, value: U256::from(value) }
    }

    #[test]
    fn block_number_upper_bound_expires_once_passed() {
        for (op, deadline) in
            [(ValidityOperator::LessThanOrEqual, 100), (ValidityOperator::Equal, 100)]
        {
            let predicates = [block_number(op, deadline)];
            assert!(!ValidityPredicate::is_batch_expired(&predicates, &context_at(100)));
            assert!(ValidityPredicate::is_batch_expired(&predicates, &context_at(101)));
        }

        // `<` is exclusive, so it expires one block earlier.
        let predicates = [block_number(ValidityOperator::LessThan, 100)];
        assert!(!ValidityPredicate::is_batch_expired(&predicates, &context_at(99)));
        assert!(ValidityPredicate::is_batch_expired(&predicates, &context_at(100)));
    }

    #[test]
    fn block_number_lower_bounds_and_inequality_never_expire() {
        for op in [
            ValidityOperator::GreaterThan,
            ValidityOperator::GreaterThanOrEqual,
            ValidityOperator::NotEqual,
        ] {
            let predicates = [block_number(op, 100)];
            assert!(!ValidityPredicate::is_batch_expired(&predicates, &context_at(1_000)));
        }
    }

    #[test]
    fn unsatisfiable_upper_bound_expires_immediately() {
        // `block_number < 0` can never hold at any position.
        let predicates = [block_number(ValidityOperator::LessThan, 0)];
        assert!(ValidityPredicate::is_batch_expired(&predicates, &context_at(0)));
    }

    #[test]
    fn tightest_block_bound_wins() {
        let predicates = [
            block_number(ValidityOperator::LessThanOrEqual, 200),
            block_number(ValidityOperator::LessThanOrEqual, 100),
        ];
        assert!(!ValidityPredicate::is_batch_expired(&predicates, &context_at(100)));
        assert!(ValidityPredicate::is_batch_expired(&predicates, &context_at(101)));
    }

    #[test]
    fn state_only_and_empty_batches_never_expire() {
        let state_only = [
            ValidityPredicate::Balance {
                address: Address::repeat_byte(0x11),
                op: ValidityOperator::Equal,
                value: U256::from(1),
            },
            ValidityPredicate::Storage {
                address: Address::repeat_byte(0x22),
                slot: U256::from(7),
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::from(3),
            },
        ];
        assert!(!ValidityPredicate::is_batch_expired(&state_only, &context_at(10_000)));
        assert!(!ValidityPredicate::is_batch_expired(&[], &context_at(10_000)));
    }

    #[test]
    fn block_expiry_bound_uses_the_inclusive_upper_bound() {
        assert_eq!(
            ValidityPredicate::block_expiry_bound(&[block_number(
                ValidityOperator::LessThanOrEqual,
                100
            )]),
            Some(100)
        );
        assert_eq!(
            ValidityPredicate::block_expiry_bound(&[block_number(ValidityOperator::Equal, 100)]),
            Some(100)
        );
        // `<` is exclusive, so the last valid block is one lower.
        assert_eq!(
            ValidityPredicate::block_expiry_bound(&[block_number(ValidityOperator::LessThan, 100)]),
            Some(99)
        );
    }

    #[test]
    fn block_expiry_bound_ignores_non_upper_bounds() {
        for op in [
            ValidityOperator::GreaterThan,
            ValidityOperator::GreaterThanOrEqual,
            ValidityOperator::NotEqual,
        ] {
            assert_eq!(ValidityPredicate::block_expiry_bound(&[block_number(op, 100)]), None);
        }
        assert_eq!(ValidityPredicate::block_expiry_bound(&[]), None);
    }

    #[test]
    fn block_expiry_bound_takes_the_tightest_bound() {
        let predicates = [
            block_number(ValidityOperator::LessThanOrEqual, 200),
            block_number(ValidityOperator::LessThanOrEqual, 100),
        ];
        assert_eq!(ValidityPredicate::block_expiry_bound(&predicates), Some(100));
    }

    #[test]
    fn block_expiry_bound_reports_zero_for_unsatisfiable_bounds() {
        assert_eq!(
            ValidityPredicate::block_expiry_bound(&[block_number(ValidityOperator::LessThan, 0)]),
            Some(0)
        );
    }

    #[test]
    fn block_expiry_bound_is_none_when_bound_exceeds_u64() {
        let predicate = ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(u64::MAX) + U256::from(1),
        };
        assert_eq!(ValidityPredicate::block_expiry_bound(&[predicate]), None);
    }

    /// Every predicate kind, under every operator, with a signature, round trips through the
    /// mempool's form, from which the signing hash is computed.
    #[test]
    fn the_wire_form_round_trips_through_the_mempool_form() {
        let address = Address::repeat_byte(0x11);
        let value = U256::from(7);
        let ops = [
            ValidityOperator::LessThan,
            ValidityOperator::LessThanOrEqual,
            ValidityOperator::Equal,
            ValidityOperator::NotEqual,
            ValidityOperator::GreaterThan,
            ValidityOperator::GreaterThanOrEqual,
        ];
        let validity: Vec<_> = ops
            .into_iter()
            .flat_map(|op| {
                [
                    ValidityPredicate::Balance { address, op, value },
                    ValidityPredicate::Nonce { address, op, value },
                    ValidityPredicate::Storage {
                        address,
                        slot: U256::from(3),
                        mask: U256::from(0xff),
                        op,
                        value,
                    },
                    ValidityPredicate::BlockNumber { op, value },
                    ValidityPredicate::FlashblockIndex { op, value },
                ]
            })
            .collect();
        let signature = Signature::test_signature();
        let wire = TransactionValidity { validity, validity_signature: Some(signature) };

        let mempool = Validity::from(&wire);
        assert_eq!(mempool.signature, Some(signature));
        assert_eq!(TransactionValidity::from(&mempool), wire, "the wire form round trips");
    }

    #[rstest::rstest]
    #[case::off(ValiditySignatureMode::Off, Ok(()))]
    #[case::optional(
        ValiditySignatureMode::VerifyIfPresent,
        Err(ValidityAuthorizationError::UnexpectedSignature)
    )]
    #[case::required(
        ValiditySignatureMode::Required,
        Err(ValidityAuthorizationError::UnexpectedSignature)
    )]
    fn a_signature_without_predicates_obeys_the_mode(
        #[case] mode: ValiditySignatureMode,
        #[case] expected: Result<(), ValidityAuthorizationError>,
    ) {
        let signature = Signature::new(U256::ZERO, U256::ZERO, false);
        let validity =
            TransactionValidity { validity: Vec::new(), validity_signature: Some(signature) };
        assert_eq!(validity.check_signature(mode), expected);
    }

    #[test]
    fn admission_holds_the_count_then_the_signature() {
        let predicate = ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(1),
        };
        let validity =
            TransactionValidity { validity: vec![predicate; 2], validity_signature: None };
        assert_eq!(validity.admit(2, ValiditySignatureMode::VerifyIfPresent), Ok(()));
        assert_eq!(
            validity.admit(1, ValiditySignatureMode::Off),
            Err(ValidityPredicateError::TooMany { count: 2, max: 1 }.into())
        );
        assert_eq!(
            validity.admit(2, ValiditySignatureMode::Required),
            Err(ValidityAuthorizationError::MissingSignature.into())
        );
    }
}
