//! State predicates carried by pooled transactions.

use std::{collections::HashMap, fmt};

use alloy_primitives::{Address, Signature, U256};
use reth_transaction_pool::ValidPoolTransaction;
use revm::Database;
use serde::{Deserializer, de};

use crate::{
    BasePooledTransaction, ExtensionError, ValidatedTransactionExtensions, ValidityBounds,
};

/// Default maximum number of experimental validity predicates carried by one transaction.
pub const DEFAULT_MAX_VALIDITY_PREDICATES: usize = 64;

/// Default maximum lifetime, in seconds, for experimental validity transactions.
pub const DEFAULT_MAX_VALIDITY_EXPIRY_SECS: u64 = 60;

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
    /// No possible value satisfies the comparisons on the same balance, nonce, masked slot, or
    /// block number.
    #[error("validity conditions for predicate at index {index} cannot be satisfied")]
    UnsatisfiableConditions {
        /// Position of a predicate in the unsatisfiable group.
        index: usize,
    },
    /// A block-number predicate's upper bound is already in the past.
    ///
    /// `current_block` is the block currently being built (one past the latest
    /// committed block); a predicate whose greatest satisfiable block is below
    /// it can never hold again, so the transaction would park in the pool until
    /// block-expiry eviction and is rejected at ingress instead. `index` is the
    /// position of the offending predicate within the batch, `bound` the
    /// greatest block number at which the predicate can still hold.
    ///
    /// The message omits `current_block`: it is the validating node's view of
    /// the chain head, and returning it to callers exposes per-node lag.
    #[error(
        "block-number predicate at index {index} already expired: last satisfiable block {bound} has already been built"
    )]
    ExpiredBlockBound {
        /// Position of the offending predicate within the batch.
        index: usize,
        /// Greatest block number at which the predicate can still hold.
        bound: U256,
        /// Number of the block currently being built.
        current_block: u64,
    },
    /// The submission has no block-number upper bound, so it does not have a bounded lifetime.
    #[error("validity transactions require a block-number predicate with an upper bound")]
    MissingBlockExpiry,
    /// A block-number predicate's tightest upper bound exceeds the configured lifetime window.
    ///
    /// The message omits `maximum_block` because it is derived from the
    /// validating node's chain head; see [`Self::ExpiredBlockBound`].
    #[error(
        "block-number predicate at index {index} expires too far in the future: last satisfiable block {bound} exceeds the maximum validity window of {max_expiry_secs} seconds"
    )]
    BlockExpiryWindowExceeded {
        /// Position of the predicate that establishes the tightest upper bound.
        index: usize,
        /// Greatest block number at which the predicate can still hold.
        bound: U256,
        /// Greatest permitted block number for this submission.
        maximum_block: u64,
        /// Configured maximum validity window, in seconds.
        max_expiry_secs: u64,
    },
}

/// Stable predicate-kind identifiers in the EIP-712 signing contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    /// Rejects empty, oversized, or malformed batches, and contradictions on an individual
    /// value. It does not consult current state or infer relationships between distinct values.
    pub fn validate_batch(predicates: &[Self], max: usize) -> Result<(), ValidityPredicateError> {
        if predicates.is_empty() {
            return Err(ValidityPredicateError::Empty);
        }
        if predicates.len() > max {
            return Err(ValidityPredicateError::TooMany { count: predicates.len(), max });
        }
        let mut groups = HashMap::new();
        for (index, predicate) in predicates.iter().enumerate() {
            predicate.validate_params(index)?;
            let (address, slot, mask, op, value) = match *predicate {
                Self::Balance { address, op, value } => (address, U256::ZERO, U256::MAX, op, value),
                Self::Nonce { address, op, value } => {
                    (address, U256::ZERO, U256::from(u64::MAX), op, value)
                }
                Self::Storage { address, slot, mask, op, value } => {
                    (address, slot, mask, op, value)
                }
                Self::BlockNumber { op, value } => {
                    (Address::ZERO, U256::ZERO, U256::from(u64::MAX), op, value)
                }
                Self::FlashblockIndex { .. } => continue,
            };
            groups
                .entry((predicate.kind() as u8, address, slot, mask))
                .or_insert_with(|| (index, ValidityBounds::default()))
                .1
                .insert(op, value);
        }
        if let Some(index) = groups
            .into_iter()
            .filter_map(|((.., mask), (index, bounds))| {
                (!bounds.is_satisfiable_in(U256::ZERO, mask)).then_some(index)
            })
            .min()
        {
            return Err(ValidityPredicateError::UnsatisfiableConditions { index });
        }
        Ok(())
    }

    /// Validates that a batch contains a `block_number` upper-bound predicate.
    ///
    /// Upper-bound operators (`<`, `<=`, and `=`) establish a finite last
    /// satisfiable block. Lower bounds and `!=` leave future blocks
    /// satisfiable and therefore do not provide the required expiry.
    pub fn validate_has_block_expiry(predicates: &[Self]) -> Result<(), ValidityPredicateError> {
        if predicates.iter().any(|predicate| {
            matches!(
                predicate,
                Self::BlockNumber {
                    op: ValidityOperator::LessThan
                        | ValidityOperator::LessThanOrEqual
                        | ValidityOperator::Equal,
                    ..
                }
            )
        }) {
            Ok(())
        } else {
            Err(ValidityPredicateError::MissingBlockExpiry)
        }
    }

    /// Validates that a batch has a `block_number` upper bound and that its
    /// lifetime falls within the configured maximum.
    ///
    /// This is a pure validation step: no expiry bound is injected into or
    /// rewritten on the submission. `current_block` is the in-progress build
    /// target — one past the latest committed block. A batch must contain at
    /// least one [`Self::BlockNumber`] predicate with an upper bound (`<`,
    /// `<=`, or `=`). The tightest such bound determines the batch's last
    /// satisfiable block.
    ///
    /// The bound must not precede `current_block`, because every block it
    /// permits has already been sealed. It must also be no later than
    /// `current_block` plus the number of full blocks that fit in
    /// `max_expiry_secs` at `block_interval_millis`, so the transaction has a
    /// bounded lifetime. Lower bounds (`>`, `>=`) and `!=` do not establish expiry.
    /// State predicates ([`Self::Balance`], [`Self::Nonce`], [`Self::Storage`])
    /// do not establish expiry.
    ///
    /// The block predicates must also leave at least one possible block at or after
    /// `current_block`.
    ///
    /// A bound equal to `current_block` is deliberately accepted: the block
    /// being built can still include the transaction. `block_interval_millis`
    /// must be the active full-block cadence.
    pub fn validate_block_expiry_bounds(
        predicates: &[Self],
        current_block: u64,
        max_expiry_secs: u64,
        block_interval_millis: u64,
    ) -> Result<(), ValidityPredicateError> {
        let current = U256::from(current_block);
        let mut upper = None;
        let mut block_bounds = ValidityBounds::default();
        for (index, predicate) in predicates.iter().enumerate() {
            let Self::BlockNumber { op, value } = predicate else { continue };
            block_bounds.insert(*op, *value);
            // `< 0` can never hold because block numbers are non-negative, so it
            // has an effective upper bound of zero.
            let bound = match op {
                ValidityOperator::LessThan => value.checked_sub(U256::from(1)).unwrap_or_default(),
                ValidityOperator::LessThanOrEqual | ValidityOperator::Equal => *value,
                ValidityOperator::NotEqual
                | ValidityOperator::GreaterThan
                | ValidityOperator::GreaterThanOrEqual => continue,
            };
            if upper.as_ref().is_none_or(|(_, upper_bound)| bound < *upper_bound) {
                upper = Some((index, bound));
            }
        }
        let Some((index, bound)) = upper else {
            return Err(ValidityPredicateError::MissingBlockExpiry);
        };
        if bound < current {
            return Err(ValidityPredicateError::ExpiredBlockBound { index, bound, current_block });
        }
        let max_expiry_blocks =
            max_expiry_secs.saturating_mul(1_000).div_ceil(block_interval_millis);
        let maximum_block = current_block.saturating_add(max_expiry_blocks);
        if bound > U256::from(maximum_block) {
            return Err(ValidityPredicateError::BlockExpiryWindowExceeded {
                index,
                bound,
                maximum_block,
                max_expiry_secs,
            });
        }
        if !block_bounds.is_satisfiable_in(current, U256::from(u64::MAX)) {
            return Err(ValidityPredicateError::UnsatisfiableConditions { index });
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

/// Decodes the `type`/`params` representation without buffering `params`.
///
/// A derived adjacently tagged decoder buffers `params` into an unbounded
/// generic tree when it precedes `type`. Here `params` decodes straight into a
/// fixed set of typed fields, so either key order is rejected at the
/// first invalid token, and the fields are checked against `type` afterwards.
impl<'de> serde::Deserialize<'de> for ValidityPredicate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Kind {
            Balance,
            Nonce,
            Storage,
            BlockNumber,
            FlashblockIndex,
        }

        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Params {
            address: Option<Address>,
            slot: Option<U256>,
            mask: Option<U256>,
            op: ValidityOperator,
            value: U256,
        }

        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Predicate {
            #[serde(rename = "type")]
            kind: Kind,
            params: Params,
        }

        let predicate = Predicate::deserialize(deserializer)?;
        let params = predicate.params;
        let expected: &'static [&'static str] = match predicate.kind {
            Kind::Storage => &["address", "slot", "mask", "op", "value"],
            Kind::Balance | Kind::Nonce => &["address", "op", "value"],
            Kind::BlockNumber | Kind::FlashblockIndex => &["op", "value"],
        };
        for (field, present) in [
            ("address", params.address.is_some()),
            ("slot", params.slot.is_some()),
            ("mask", params.mask.is_some()),
        ] {
            if present && !expected.contains(&field) {
                return Err(de::Error::unknown_field(field, expected));
            }
        }

        let address = || params.address.ok_or_else(|| de::Error::missing_field("address"));
        let (op, value) = (params.op, params.value);
        Ok(match predicate.kind {
            Kind::Balance => Self::Balance { address: address()?, op, value },
            Kind::Nonce => Self::Nonce { address: address()?, op, value },
            Kind::Storage => Self::Storage {
                address: address()?,
                slot: params.slot.ok_or_else(|| de::Error::missing_field("slot"))?,
                mask: params.mask.unwrap_or_else(Self::default_mask),
                op,
                value,
            },
            Kind::BlockNumber => Self::BlockNumber { op, value },
            Kind::FlashblockIndex => Self::FlashblockIndex { op, value },
        })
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

impl ValidatedTransactionExtensions<BasePooledTransaction> for TransactionValidity {
    fn is_empty(&self) -> bool {
        self.validity.is_empty() && self.validity_signature.is_none()
    }

    fn validate(&self, max_items: usize) -> Result<(), ExtensionError> {
        if self.validity.len() > max_items {
            return Err(ExtensionError(format!(
                "too many validity predicates: {} (maximum {max_items})",
                self.validity.len()
            )));
        }
        Ok(())
    }

    fn extract(tx: &ValidPoolTransaction<BasePooledTransaction>) -> Self {
        Self {
            validity: tx.transaction.validity_predicates().cloned().collect(),
            validity_signature: tx.transaction.validity_signature(),
        }
    }

    /// Applies the predicates to the builder-inbound transaction.
    ///
    /// This is the builder RPC ingress path, distinct from the mempool node's
    /// `base_sendRawTransactionValidity`. The count bound is enforced separately
    /// by [`Self::validate`]; here the predicates are re-checked as defense-in-depth against
    /// a misbehaving upstream. Unlike mempool ingress, the builder accepts empty batches to
    /// support ordinary transactions that carry no predicates.
    fn apply(self, tx: BasePooledTransaction) -> Result<BasePooledTransaction, ExtensionError> {
        if !self.validity.is_empty() {
            ValidityPredicate::validate_batch(&self.validity, self.validity.len())
                .map_err(|e| ExtensionError(e.to_string()))?;
        }
        Ok(tx.with_validity(self))
    }
}

#[cfg(test)]
mod tests {
    use ValidityOperator::{Equal, GreaterThan, LessThan, NotEqual};
    use alloy_consensus::transaction::Recovered;
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::TxKind;
    use base_common_consensus::{BaseTransactionSigned, TxDeposit};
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

    #[test]
    fn predicate_json_rejects_flattened_parameters() {
        let flattened = r#"{"type":"balance","address":"0x1111111111111111111111111111111111111111","op":"=","value":"0x0"}"#;

        assert!(serde_json::from_str::<ValidityPredicate>(flattened).is_err());
    }

    #[test]
    fn predicate_json_rejects_params_before_type_without_reading_the_whole_value() {
        let valid = r#"{"params":{"address":"0x1111111111111111111111111111111111111111","slot":"0x7","op":"=","value":"0x12ab"},"type":"storage"}"#;
        assert_eq!(
            serde_json::from_str::<ValidityPredicate>(valid).unwrap(),
            ValidityPredicate::Storage {
                address: Address::repeat_byte(0x11),
                slot: U256::from(7),
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::from(0x12ab),
            }
        );

        // An invalid `params` value listed before `type` must be rejected at its
        // first invalid token, not after the decoder has buffered all of it.
        let nested = format!("{}0{}", "[".repeat(100), "]".repeat(100));
        let invalid =
            format!(r#"{{"params":[{}],"type":"balance"}}"#, vec![nested; 5_000].join(","));
        let mut reader = std::io::Cursor::new(invalid.as_bytes());
        assert!(serde_json::from_reader::<_, ValidityPredicate>(&mut reader).is_err());
        assert!(reader.position() < 64, "consumed {} bytes", reader.position());
    }

    #[test]
    fn predicate_json_reads_null_optional_fields_and_positional_forms_as_their_object_form() {
        let address = "0x1111111111111111111111111111111111111111";
        let storage = ValidityPredicate::Storage {
            address: Address::repeat_byte(0x11),
            slot: U256::from(7),
            mask: U256::MAX,
            op: ValidityOperator::Equal,
            value: U256::from(0x12ab),
        };
        let accepted = [
            (
                json!({"type": "storage", "params": {"address": address, "slot": "0x7", "mask": null, "op": "=", "value": "0x12ab"}}),
                storage.clone(),
            ),
            (json!(["storage", [address, "0x7", null, "=", "0x12ab"]]), storage),
            (
                json!({"type": "balance", "params": [address, null, null, ">=", "0x1"]}),
                ValidityPredicate::Balance {
                    address: Address::repeat_byte(0x11),
                    op: ValidityOperator::GreaterThanOrEqual,
                    value: U256::from(1),
                },
            ),
        ];
        for (input, expected) in accepted {
            assert_eq!(serde_json::from_value::<ValidityPredicate>(input).unwrap(), expected);
        }

        let rejected = [
            json!({"type": "balance", "params": {"address": null, "op": "=", "value": "0x0"}}),
            json!(["nonce", [null, null, null, "=", "0x0"]]),
            json!({"type": "block_number", "params": {"mask": "0x1", "op": "=", "value": "0x0"}}),
            json!(["balance", [address, "0x7", null, "=", "0x0"]]),
        ];
        for input in rejected {
            assert!(serde_json::from_value::<ValidityPredicate>(input.clone()).is_err(), "{input}");
        }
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
    fn apply_attaches_validity_predicates_to_pooled_transaction() {
        let signed: BaseTransactionSigned = TxDeposit {
            source_hash: Default::default(),
            from: Address::ZERO,
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 21_000,
            is_system_transaction: false,
            input: Default::default(),
        }
        .into();
        let encoded_length = signed.encode_2718_len();
        let transaction = BasePooledTransaction::new(
            Recovered::new_unchecked(signed, Address::ZERO),
            encoded_length,
        );
        let expected = vec![ValidityPredicate::Storage {
            address: Address::repeat_byte(0x11),
            slot: U256::from(1),
            mask: U256::MAX,
            op: ValidityOperator::Equal,
            value: U256::from(2),
        }];
        let extension =
            TransactionValidity { validity: expected.clone(), validity_signature: None };

        let transaction = extension.apply(transaction).unwrap();

        assert_eq!(transaction.validity_predicates().cloned().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn apply_compiles_timing_before_state_and_forwards_timing_first() {
        let signed: BaseTransactionSigned = TxDeposit {
            source_hash: Default::default(),
            from: Address::ZERO,
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 21_000,
            input: Default::default(),
            is_system_transaction: false,
        }
        .into();
        let encoded_length = signed.encode_2718_len();
        let transaction = BasePooledTransaction::new(
            Recovered::new_unchecked(signed, Address::ZERO),
            encoded_length,
        );
        let state_predicate = ValidityPredicate::Balance {
            address: Address::ZERO,
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };
        let timing_predicate = ValidityPredicate::BlockNumber {
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::from(100),
        };
        // Submitted state-first; stored and forwarded timing-first.
        let extension = TransactionValidity {
            validity: vec![state_predicate.clone(), timing_predicate.clone()],
            validity_signature: None,
        };

        let transaction = extension.apply(transaction).unwrap();

        assert_eq!(
            transaction.validity_predicates().cloned().collect::<Vec<_>>(),
            [timing_predicate.clone(), state_predicate.clone()]
        );
        assert_eq!(
            transaction
                .validity_conditions()
                .iter()
                .map(|predicate| predicate.into_owned())
                .collect::<Vec<_>>(),
            [timing_predicate, state_predicate]
        );
    }

    #[test]
    fn validate_rejects_configured_maximum() {
        let predicate = ValidityPredicate::Balance {
            address: Address::ZERO,
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        };
        let extension =
            TransactionValidity { validity: vec![predicate; 3], validity_signature: None };

        let error = extension.validate(2).unwrap_err();

        assert!(error.to_string().contains("too many validity predicates"));
        assert!(error.to_string().contains("maximum 2"));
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
    fn apply_rejects_storage_value_outside_mask() {
        let signed: BaseTransactionSigned = TxDeposit {
            source_hash: Default::default(),
            from: Address::ZERO,
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 21_000,
            is_system_transaction: false,
            input: Default::default(),
        }
        .into();
        let encoded_length = signed.encode_2718_len();
        let transaction = BasePooledTransaction::new(
            Recovered::new_unchecked(signed, Address::ZERO),
            encoded_length,
        );
        let extension = TransactionValidity {
            validity: vec![ValidityPredicate::Storage {
                address: Address::repeat_byte(0x22),
                slot: U256::from(7),
                mask: U256::from(0xff),
                op: ValidityOperator::Equal,
                value: U256::from(0x100),
            }],
            validity_signature: None,
        };

        let error = extension.apply(transaction).unwrap_err();

        assert!(error.to_string().contains("outside its mask"));
    }

    #[test]
    fn apply_rejects_flashblock_index() {
        let signed: BaseTransactionSigned = TxDeposit {
            source_hash: Default::default(),
            from: Address::ZERO,
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 21_000,
            is_system_transaction: false,
            input: Default::default(),
        }
        .into();
        let encoded_length = signed.encode_2718_len();
        let transaction = BasePooledTransaction::new(
            Recovered::new_unchecked(signed, Address::ZERO),
            encoded_length,
        );
        let extension = TransactionValidity {
            validity: vec![ValidityPredicate::FlashblockIndex {
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(1),
            }],
            validity_signature: None,
        };

        let error = extension.apply(transaction).unwrap_err();

        assert!(error.to_string().contains("Base no longer builds flashblocks"));
    }

    #[test]
    fn apply_rejects_unsatisfiable_conditions() {
        let signed: BaseTransactionSigned = TxDeposit::default().into();
        let encoded_length = signed.encode_2718_len();
        let transaction = BasePooledTransaction::new(
            Recovered::new_unchecked(signed, Address::ZERO),
            encoded_length,
        );
        let extension = TransactionValidity {
            validity: vec![
                block_number(ValidityOperator::GreaterThanOrEqual, 101),
                block_number(ValidityOperator::LessThanOrEqual, 100),
            ],
            validity_signature: None,
        };

        assert!(extension.apply(transaction).is_err());
    }

    #[test]
    fn apply_accepts_empty_predicates() {
        let signed: BaseTransactionSigned = TxDeposit {
            source_hash: Default::default(),
            from: Address::ZERO,
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 21_000,
            is_system_transaction: false,
            input: Default::default(),
        }
        .into();
        let encoded_length = signed.encode_2718_len();
        let transaction = BasePooledTransaction::new(
            Recovered::new_unchecked(signed, Address::ZERO),
            encoded_length,
        );

        // The builder path legitimately receives ordinary transactions with no
        // predicates; unlike the mempool ingress, `apply` must not reject them.
        let transaction = TransactionValidity::default().apply(transaction).unwrap();

        assert!(transaction.validity_conditions().is_empty());
        assert_eq!(transaction.validity_predicates().count(), 0);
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

    #[test]
    fn validate_block_expiry_bounds_rejects_bounds_before_the_current_block() {
        // The block currently being built is 100; a predicate whose last
        // satisfiable block is below 100 can never hold again.
        let expired = [
            (ValidityOperator::LessThan, 100), // last satisfiable block 99
            (ValidityOperator::LessThanOrEqual, 99),
            (ValidityOperator::Equal, 99),
            (ValidityOperator::LessThan, 0), // never satisfiable, reported as bound 0
        ];
        for (op, value) in expired {
            let predicates = vec![block_number(op, value)];
            assert!(
                matches!(
                    ValidityPredicate::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
                    Err(ValidityPredicateError::ExpiredBlockBound {
                        index: 0,
                        current_block: 100,
                        ..
                    })
                ),
                "expected {op:?} {value} to be rejected",
            );
        }
    }

    #[test]
    fn validate_block_expiry_bounds_accepts_bounds_within_the_window() {
        // The block currently being built can still include a bound equal to it.
        // Bounds through 130 are within the 60-second window
        // at 2-second blocks.
        let within_window = [
            (ValidityOperator::Equal, 100),
            (ValidityOperator::LessThanOrEqual, 100),
            (ValidityOperator::LessThan, 101),
            (ValidityOperator::LessThanOrEqual, 130),
        ];
        for (op, value) in within_window {
            let predicates = vec![block_number(op, value)];
            assert_eq!(
                ValidityPredicate::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
                Ok(()),
                "expected {op:?} {value} to be accepted",
            );
        }
    }

    #[test]
    fn validate_block_expiry_bounds_requires_an_upper_bound() {
        let predicates = vec![
            block_number(ValidityOperator::NotEqual, 0),
            block_number(ValidityOperator::GreaterThan, 0),
            block_number(ValidityOperator::GreaterThanOrEqual, 0),
            ValidityPredicate::Balance {
                address: Address::repeat_byte(0x11),
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            },
        ];

        assert_eq!(
            ValidityPredicate::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
            Err(ValidityPredicateError::MissingBlockExpiry)
        );
    }

    #[test]
    fn validate_block_expiry_bounds_uses_the_tightest_upper_bound() {
        let predicates = vec![
            block_number(ValidityOperator::LessThanOrEqual, 150),
            block_number(ValidityOperator::LessThanOrEqual, 130),
        ];

        assert_eq!(
            ValidityPredicate::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
            Ok(())
        );
    }

    #[test]
    fn validate_block_expiry_bounds_reports_the_tightest_bound_outside_the_window() {
        let predicates = vec![
            block_number(ValidityOperator::LessThanOrEqual, 150),
            block_number(ValidityOperator::LessThanOrEqual, 140),
        ];

        assert_eq!(
            ValidityPredicate::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
            Err(ValidityPredicateError::BlockExpiryWindowExceeded {
                index: 1,
                bound: U256::from(140),
                maximum_block: 130,
                max_expiry_secs: 60,
            })
        );
    }

    #[test]
    fn validate_batch_rejects_statically_impossible_comparisons() {
        let impossible = [
            ValidityPredicate::Balance { address: Address::ZERO, op: LessThan, value: U256::ZERO },
            ValidityPredicate::Balance {
                address: Address::ZERO,
                op: GreaterThan,
                value: U256::MAX,
            },
            ValidityPredicate::Nonce {
                address: Address::ZERO,
                op: Equal,
                value: U256::from(u128::from(u64::MAX) + 1),
            },
            ValidityPredicate::Storage {
                address: Address::ZERO,
                slot: U256::ZERO,
                mask: U256::ZERO,
                op: NotEqual,
                value: U256::ZERO,
            },
        ];

        for predicate in impossible {
            let predicates = [block_number(ValidityOperator::LessThanOrEqual, 105), predicate];
            assert!(
                ValidityPredicate::validate_batch(&predicates, DEFAULT_MAX_VALIDITY_PREDICATES)
                    .is_err(),
                "expected to reject {:?}",
                predicates[1]
            );
        }
    }

    #[test]
    fn validate_batch_rejects_conflicting_conditions_on_the_same_value() {
        let predicates = [
            block_number(ValidityOperator::LessThanOrEqual, 105),
            ValidityPredicate::Balance {
                address: Address::ZERO,
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(2),
            },
            ValidityPredicate::Balance {
                address: Address::ZERO,
                op: LessThan,
                value: U256::from(2),
            },
        ];

        assert!(
            ValidityPredicate::validate_batch(&predicates, DEFAULT_MAX_VALIDITY_PREDICATES)
                .is_err()
        );
    }

    #[test]
    fn validate_batch_checks_masked_storage_ranges() {
        let storage = |op, value| ValidityPredicate::Storage {
            address: Address::ZERO,
            slot: U256::ZERO,
            mask: U256::from(0b1010),
            op,
            value: U256::from(value),
        };
        let lower = storage(GreaterThan, 0b0010_u64);
        let inclusive = storage(ValidityOperator::LessThanOrEqual, 0b1000_u64);
        let exclusive = storage(LessThan, 0b1000_u64);

        assert_eq!(
            ValidityPredicate::validate_batch(
                &[lower.clone(), inclusive],
                DEFAULT_MAX_VALIDITY_PREDICATES,
            ),
            Ok(())
        );
        assert!(
            ValidityPredicate::validate_batch(&[lower, exclusive], DEFAULT_MAX_VALIDITY_PREDICATES)
                .is_err()
        );
    }

    #[test]
    fn validate_batch_accepts_conditions_that_can_be_met_now_or_later() {
        let address = Address::repeat_byte(0x11);
        let balance = ValidityPredicate::Balance {
            address,
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::from(2),
        };
        let future_block = block_number(ValidityOperator::GreaterThanOrEqual, 105);
        let expiry = block_number(ValidityOperator::LessThanOrEqual, 105);
        let mut db = InMemoryDB::default();
        let current = test_context();
        let future = PredicateContext { block_number: 105 };

        let available_now = [block_number(ValidityOperator::Equal, current.block_number)];
        let available_later = [balance, future_block, expiry];
        for predicates in [&available_now[..], &available_later[..]] {
            assert_eq!(
                ValidityPredicate::validate_batch(predicates, DEFAULT_MAX_VALIDITY_PREDICATES),
                Ok(())
            );
            assert_eq!(
                ValidityPredicate::validate_block_expiry_bounds(
                    predicates,
                    current.block_number,
                    60,
                    2_000,
                ),
                Ok(())
            );
        }

        assert!(available_now.iter().all(|p| p.matches(&mut db, &current).unwrap()));
        assert!(!available_later[0].matches(&mut db, &current).unwrap());
        assert!(!available_later[1].matches(&mut db, &current).unwrap());
        db.insert_account_info(
            address,
            AccountInfo { balance: U256::from(2), ..Default::default() },
        );
        assert!(available_later.iter().all(|p| p.matches(&mut db, &future).unwrap()));
    }

    #[test]
    fn validate_block_expiry_bounds_rejects_when_remaining_blocks_are_excluded() {
        let predicates = [
            block_number(ValidityOperator::LessThanOrEqual, 101),
            block_number(ValidityOperator::NotEqual, 100),
            block_number(ValidityOperator::NotEqual, 101),
        ];
        assert_eq!(
            ValidityPredicate::validate_block_expiry_bounds(&predicates[..2], 100, 60, 2_000),
            Ok(())
        );
        assert!(
            ValidityPredicate::validate_block_expiry_bounds(&predicates, 100, 60, 2_000).is_err()
        );
    }

    #[test]
    fn validate_batch_accepts_values_that_are_possible_but_unlikely() {
        // Admission checks each value's own domain; it does not know which values are
        // reachable on chain, so a balance above 2^255 is still possible here.
        let predicates = [
            block_number(LessThan, 250),
            ValidityPredicate::Balance {
                address: Address::repeat_byte(0xde),
                op: GreaterThan,
                value: U256::ONE << 255,
            },
        ];
        assert_eq!(
            ValidityPredicate::validate_batch(&predicates, DEFAULT_MAX_VALIDITY_PREDICATES),
            Ok(())
        );
    }

    fn masked_storage(op: ValidityOperator, value: u64) -> ValidityPredicate {
        ValidityPredicate::Storage {
            address: Address::ZERO,
            slot: U256::ZERO,
            mask: U256::from(0b1010),
            op,
            value: U256::from(value),
        }
    }

    fn nonce(op: ValidityOperator, value: U256) -> ValidityPredicate {
        ValidityPredicate::Nonce { address: Address::ZERO, op, value }
    }

    fn balance(op: ValidityOperator, value: U256) -> ValidityPredicate {
        ValidityPredicate::Balance { address: Address::ZERO, op, value }
    }

    fn admits(predicates: &[ValidityPredicate]) -> bool {
        ValidityPredicate::validate_batch(predicates, DEFAULT_MAX_VALIDITY_PREDICATES).is_ok()
    }

    #[test]
    fn validate_batch_finds_the_only_masked_value_left_after_an_exclusion() {
        // Mask 0b1010 allows 0, 2, 8 and 10; `> 2` and `!= 8` leave only 10.
        let accepted = [
            masked_storage(GreaterThan, 0b0010),
            masked_storage(ValidityOperator::LessThanOrEqual, 0b1010),
            masked_storage(NotEqual, 0b1000),
        ];
        assert!(admits(&accepted));

        let rejected = [
            masked_storage(GreaterThan, 0b0010),
            masked_storage(ValidityOperator::LessThanOrEqual, 0b1000),
            masked_storage(NotEqual, 0b1000),
        ];
        assert!(!admits(&rejected));
    }

    #[test]
    fn validate_batch_handles_repeated_exclusions() {
        let five = U256::from(5);
        let six = U256::from(6);
        let range = [
            nonce(ValidityOperator::GreaterThanOrEqual, five),
            nonce(ValidityOperator::LessThanOrEqual, six),
        ];
        let repeated =
            [range[0].clone(), range[1].clone(), nonce(NotEqual, five), nonce(NotEqual, five)];
        assert!(admits(&repeated));

        let exhausted = [
            range[0].clone(),
            range[1].clone(),
            nonce(NotEqual, five),
            nonce(NotEqual, six),
            nonce(NotEqual, five),
        ];
        assert!(!admits(&exhausted));
    }

    #[test]
    fn validate_batch_accepts_domain_endpoints_and_rejects_values_past_them() {
        let u64_max = U256::from(u64::MAX);
        let accepted = [
            balance(Equal, U256::MAX),
            balance(ValidityOperator::GreaterThanOrEqual, U256::MAX),
            balance(GreaterThan, U256::MAX - U256::ONE),
            balance(ValidityOperator::LessThanOrEqual, U256::ZERO),
            balance(LessThan, U256::ONE),
            nonce(Equal, u64_max),
            nonce(GreaterThan, u64_max - U256::ONE),
            nonce(ValidityOperator::LessThanOrEqual, U256::ZERO),
        ];
        for predicate in accepted {
            assert!(admits(std::slice::from_ref(&predicate)), "expected to admit {predicate:?}");
        }

        let rejected = [
            vec![balance(GreaterThan, U256::MAX)],
            vec![balance(LessThan, U256::ZERO)],
            vec![balance(Equal, U256::MAX), balance(NotEqual, U256::MAX)],
            vec![nonce(GreaterThan, u64_max)],
            vec![nonce(ValidityOperator::GreaterThanOrEqual, u64_max + U256::ONE)],
            vec![nonce(Equal, u64_max), nonce(NotEqual, u64_max)],
        ];
        for predicates in rejected {
            assert!(!admits(&predicates), "expected to reject {predicates:?}");
        }
    }

    #[test]
    fn apply_checks_satisfiability_and_accepts_unconditioned_transactions() {
        let apply = |validity: Vec<ValidityPredicate>| {
            let signed: BaseTransactionSigned = TxDeposit::default().into();
            let encoded_length = signed.encode_2718_len();
            let transaction = BasePooledTransaction::new(
                Recovered::new_unchecked(signed, Address::ZERO),
                encoded_length,
            );
            TransactionValidity { validity, validity_signature: None }.apply(transaction)
        };

        assert!(apply(Vec::new()).is_ok());
        assert!(
            apply(vec![
                masked_storage(GreaterThan, 0b0010),
                masked_storage(ValidityOperator::LessThanOrEqual, 0b1010),
                masked_storage(NotEqual, 0b1000),
            ])
            .is_ok()
        );
        assert!(
            apply(vec![
                masked_storage(GreaterThan, 0b0010),
                masked_storage(ValidityOperator::LessThanOrEqual, 0b1000),
                masked_storage(NotEqual, 0b1000),
            ])
            .is_err()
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
}
