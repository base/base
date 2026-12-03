//! Pool limits and the open team parameters, as plain values.

use core::num::{NonZeroU16, NonZeroUsize};

use crate::{Budget, Fees};

/// Limits of one budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetLimits {
    /// Most transactions.
    pub max_count: usize,
    /// Most encoded bytes.
    pub max_bytes: usize,
}

/// Pool configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Limits of the regular budget.
    pub regular: BudgetLimits,
    /// Limits of the validity budget.
    pub validity: BudgetLimits,
    /// Most transactions naming one account, in any role.
    pub max_account_txs: NonZeroUsize,
    /// A transaction is removed once its conditions flipped this many times.
    pub max_flips: NonZeroU16,
    /// Percentage by which a replacement must raise both the fee cap and the tip cap, except
    /// when a validity transaction replaces a validity transaction (see
    /// [`Self::allows_replacement`]).
    pub replacement_bump_percent: u32,
    /// Most distinct fields conditions may read in one storage slot, across the pool.
    pub max_fields_per_slot: usize,
    /// A validity transaction expires this long after its admission, in milliseconds.
    pub max_validity_lifetime_ms: u64,
    /// Most entries an eviction looks at before refusing the newcomer.
    pub max_eviction_scan: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            regular: BudgetLimits { max_count: 100_000, max_bytes: 256 << 20 },
            validity: BudgetLimits { max_count: 40_000, max_bytes: 128 << 20 },
            max_account_txs: NonZeroUsize::new(64).unwrap(),
            max_flips: NonZeroU16::new(16).unwrap(),
            replacement_bump_percent: 10,
            max_fields_per_slot: 8,
            max_validity_lifetime_ms: 60_000,
            max_eviction_scan: 1024,
        }
    }
}

impl Config {
    /// Limits of `budget`.
    pub const fn limits(&self, budget: Budget) -> BudgetLimits {
        match budget {
            Budget::Regular => self.regular,
            Budget::Validity => self.validity,
        }
    }

    /// Whether a transaction with budget `new_budget` and fees `new` may take the slot of one
    /// with budget `old_budget` and fees `old`.
    ///
    /// A validity transaction replacing a validity transaction needs a strictly higher fee cap,
    /// whatever its tip: searchers re-bid in small steps. Any other replacement raises both the
    /// fee cap and the tip cap by [`Self::replacement_bump_percent`].
    pub fn allows_replacement(
        &self,
        old_budget: Budget,
        old: &Fees,
        new_budget: Budget,
        new: &Fees,
    ) -> bool {
        if old_budget == Budget::Validity && new_budget == Budget::Validity {
            return new.max_fee_per_gas > old.max_fee_per_gas;
        }
        let bumped = |fee: u128| {
            fee.saturating_add(fee.saturating_mul(u128::from(self.replacement_bump_percent)) / 100)
        };
        new.max_fee_per_gas >= bumped(old.max_fee_per_gas)
            && new.max_priority_fee_per_gas >= bumped(old.max_priority_fee_per_gas)
    }
}
