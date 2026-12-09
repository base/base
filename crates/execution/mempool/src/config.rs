//! Pool limits and the open team parameters, as plain values.

use core::num::NonZeroUsize;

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
    /// Most transactions naming one account, in any role. The default is reth's per sender
    /// (`--txpool.max-account-slots`).
    pub max_account_txs: NonZeroUsize,
    /// Percentage by which a replacement must raise both the fee cap and the tip cap.
    pub replacement_bump_percent: u32,
    /// Most entries an eviction looks at before refusing the newcomer.
    pub max_eviction_scan: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            regular: BudgetLimits { max_count: 100_000, max_bytes: 256 << 20 },
            validity: BudgetLimits { max_count: 40_000, max_bytes: 128 << 20 },
            max_account_txs: NonZeroUsize::new(16).unwrap(),
            replacement_bump_percent: 10,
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

    /// Whether a transaction with fees `new` may take the slot of one with fees `old`: it
    /// raises both the fee cap and the tip cap by [`Self::replacement_bump_percent`].
    pub fn allows_replacement(&self, old: &Fees, new: &Fees) -> bool {
        let bumped = |fee: u128| {
            fee.saturating_add(fee.saturating_mul(u128::from(self.replacement_bump_percent)) / 100)
        };
        new.max_fee_per_gas >= bumped(old.max_fee_per_gas)
            && new.max_priority_fee_per_gas >= bumped(old.max_priority_fee_per_gas)
    }
}
