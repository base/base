//! Pool limits and the open team parameters, as plain values.

use core::num::NonZeroUsize;

use alloy_primitives::U256;

use crate::{Budget, Fees};

/// Limits of one budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetLimits {
    /// Most transactions.
    pub max_count: usize,
    /// Most bytes, as [`Facts::size`](crate::Facts::size) counts them.
    pub max_bytes: usize,
}

/// Pool configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Limits of the regular budget.
    pub regular: BudgetLimits,
    /// Limits of the validity budget.
    pub validity: BudgetLimits,
    /// Most transactions that charge one account, as sender or payer. It bounds the work of
    /// one account event: admission and every funding change walk all of an account's charges,
    /// so `fund` is linear in them. That walk costs about 0.1 µs per charge whatever their
    /// number, so the default, 1,024, bounds one admission on the busiest account at about
    /// 100 µs (1,024 × 0.1 µs). The cap leaves headroom for busy senders and payers without
    /// making `fund` slow.
    pub max_account_txs: NonZeroUsize,
    /// Percentage by which a replacement must raise both the max fee and the max priority fee.
    /// As wide as the node's `--txpool.pricebump`, so the operator's value is taken whole.
    pub replacement_bump_percent: u128,
    /// Most entries an eviction looks at before refusing the newcomer.
    pub max_eviction_scan: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            regular: BudgetLimits { max_count: 100_000, max_bytes: 256 << 20 },
            validity: BudgetLimits { max_count: 40_000, max_bytes: 128 << 20 },
            max_account_txs: NonZeroUsize::new(1024).unwrap(),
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

    /// The least max fee and max priority fee a transaction must offer to take the replay slot of
    /// one with fees `old`: each raised by [`Self::replacement_bump_percent`], and by at least 1
    /// wei where the percent rounds down to nothing, so no replacement is free. A zero max
    /// priority fee has nothing to raise.
    pub fn replacement_floor(&self, old: &Fees) -> (u128, u128) {
        let bumped = |fee: u128| {
            // Two u128 values fit in a U256 product. Saturating before division underprices
            // replacements whose floor fits even though the product does not.
            let product = U256::from(fee) * U256::from(self.replacement_bump_percent);
            let raise = (product / U256::from(100)).saturating_to::<u128>();
            fee.saturating_add(raise.max(1))
        };
        let max_priority_fee_per_gas = old.max_priority_fee_per_gas;
        let min_max_priority_fee_per_gas =
            if max_priority_fee_per_gas == 0 { 0 } else { bumped(max_priority_fee_per_gas) };
        (bumped(old.max_fee_per_gas), min_max_priority_fee_per_gas)
    }
}
