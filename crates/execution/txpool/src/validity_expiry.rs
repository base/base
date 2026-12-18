//! The lifetime rule of the raw validity ingress with the new mempool `off`: every validity
//! transaction carries a block-number upper bound within a configured window.

use alloy_primitives::U256;

use crate::{ValidityOperator, ValidityPredicate};

/// Default maximum lifetime, in seconds, for experimental validity transactions.
pub const DEFAULT_MAX_VALIDITY_EXPIRY_SECS: u64 = 60;

/// Why a batch of validity predicates fails the lifetime rule.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidityExpiryError {
    /// A block-number predicate's upper bound is already in the past.
    ///
    /// `current_block` is the block currently being built (one past the latest
    /// committed block). A predicate whose greatest satisfiable block is below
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
    /// validating node's chain head, see [`Self::ExpiredBlockBound`].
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

/// The lifetime rule the raw validity ingress applies with the new mempool `off`.
#[derive(Debug, Clone, Copy)]
pub struct ValidityExpiry;

impl ValidityExpiry {
    /// Validates that a batch contains a `block_number` upper-bound predicate.
    ///
    /// Upper-bound operators (`<`, `<=`, and `=`) establish a finite last
    /// satisfiable block. Lower bounds and `!=` leave future blocks
    /// satisfiable and therefore do not provide the required expiry.
    pub fn validate_has_block_expiry(
        predicates: &[ValidityPredicate],
    ) -> Result<(), ValidityExpiryError> {
        if predicates.iter().any(|predicate| {
            matches!(
                predicate,
                ValidityPredicate::BlockNumber {
                    op: ValidityOperator::LessThan
                        | ValidityOperator::LessThanOrEqual
                        | ValidityOperator::Equal,
                    ..
                }
            )
        }) {
            Ok(())
        } else {
            Err(ValidityExpiryError::MissingBlockExpiry)
        }
    }

    /// Validates that a batch has a `block_number` upper bound and that its
    /// lifetime falls within the configured maximum.
    ///
    /// This is a pure validation step: no expiry bound is injected into or
    /// rewritten on the submission. `current_block` is the in-progress build
    /// target, one past the latest committed block. A batch must contain at
    /// least one block-number predicate with an upper bound (`<`, `<=`, or `=`).
    /// The tightest such bound determines the batch's last satisfiable block.
    ///
    /// The bound must not precede `current_block`, because every block it
    /// permits has already been sealed. It must also be no later than
    /// `current_block` plus the number of full blocks that fit in
    /// `max_expiry_secs` at `block_interval_millis`, so the transaction has a
    /// bounded lifetime. Lower bounds (`>`, `>=`), `!=` and state predicates do
    /// not establish expiry.
    ///
    /// A bound equal to `current_block` is deliberately accepted: the block
    /// being built can still include the transaction. `block_interval_millis`
    /// must be the active full-block cadence.
    pub fn validate_block_expiry_bounds(
        predicates: &[ValidityPredicate],
        current_block: u64,
        max_expiry_secs: u64,
        block_interval_millis: u64,
    ) -> Result<(), ValidityExpiryError> {
        let current = U256::from(current_block);
        let mut upper = None;
        for (index, predicate) in predicates.iter().enumerate() {
            let ValidityPredicate::BlockNumber { op, value } = predicate else { continue };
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
            return Err(ValidityExpiryError::MissingBlockExpiry);
        };
        if bound < current {
            return Err(ValidityExpiryError::ExpiredBlockBound { index, bound, current_block });
        }
        let max_expiry_blocks =
            max_expiry_secs.saturating_mul(1_000).div_ceil(block_interval_millis);
        let maximum_block = current_block.saturating_add(max_expiry_blocks);
        if bound > U256::from(maximum_block) {
            return Err(ValidityExpiryError::BlockExpiryWindowExceeded {
                index,
                bound,
                maximum_block,
                max_expiry_secs,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::Address;

    use super::*;

    /// A block-number predicate with the given operator and value.
    fn block_number(op: ValidityOperator, value: u64) -> ValidityPredicate {
        ValidityPredicate::BlockNumber { op, value: U256::from(value) }
    }

    #[test]
    fn validate_block_expiry_bounds_rejects_bounds_before_the_current_block() {
        // The block currently being built is 100. A predicate whose last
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
                    ValidityExpiry::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
                    Err(ValidityExpiryError::ExpiredBlockBound {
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
        // Bounds through 130 are within the 60-second window at 2-second blocks.
        let within_window = [
            (ValidityOperator::Equal, 100),
            (ValidityOperator::LessThanOrEqual, 100),
            (ValidityOperator::LessThan, 101),
            (ValidityOperator::LessThanOrEqual, 130),
        ];
        for (op, value) in within_window {
            let predicates = vec![block_number(op, value)];
            assert_eq!(
                ValidityExpiry::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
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
            ValidityExpiry::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
            Err(ValidityExpiryError::MissingBlockExpiry)
        );
    }

    #[test]
    fn validate_block_expiry_bounds_uses_the_tightest_upper_bound() {
        let predicates = vec![
            block_number(ValidityOperator::LessThanOrEqual, 150),
            block_number(ValidityOperator::LessThanOrEqual, 130),
        ];

        assert_eq!(
            ValidityExpiry::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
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
            ValidityExpiry::validate_block_expiry_bounds(&predicates, 100, 60, 2_000),
            Err(ValidityExpiryError::BlockExpiryWindowExceeded {
                index: 1,
                bound: U256::from(140),
                maximum_block: 130,
                max_expiry_secs: 60,
            })
        );
    }
}
