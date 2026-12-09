//! Pool limits and the open team parameters, as plain values.

use core::num::NonZeroUsize;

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
    /// Most transactions one account sends. The default, 16, is reth's per sender
    /// (`--txpool.max-account-slots`); it is also the depth of the account's nonce lane.
    pub max_account_txs: NonZeroUsize,
    /// Most transactions one account sponsors. A count cap bounds the work of one account
    /// event: admission and every funding change sort and walk all of an account's charges. A
    /// sponsor serves many senders at once, so the sender cap would bound its throughput
    /// instead. The default, 1,024, is a working value until that work is measured.
    pub max_sponsor_txs: NonZeroUsize,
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
            max_sponsor_txs: NonZeroUsize::new(1024).unwrap(),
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

    /// The cap of the charge at `index` of a transaction: its sender's, then its sponsor's.
    pub const fn role_cap(&self, index: usize) -> usize {
        if index == 0 { self.max_account_txs.get() } else { self.max_sponsor_txs.get() }
    }

    /// Whether a transaction with fees `new` may take the slot of one with fees `old`: it
    /// raises both the fee cap and the tip cap by [`Self::replacement_bump_percent`], and by at
    /// least 1 wei where the percent rounds down to nothing, so no replacement is free. A zero
    /// tip has nothing to raise.
    pub fn allows_replacement(&self, old: &Fees, new: &Fees) -> bool {
        let bumped = |fee: u128| {
            let raise = fee.saturating_mul(u128::from(self.replacement_bump_percent)) / 100;
            fee.saturating_add(raise.max(1))
        };
        let tip = old.max_priority_fee_per_gas;
        new.max_fee_per_gas >= bumped(old.max_fee_per_gas)
            && (tip == 0 || new.max_priority_fee_per_gas >= bumped(tip))
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;

    use super::*;

    fn fees(max_fee_per_gas: u128, max_priority_fee_per_gas: u128) -> Fees {
        Fees {
            gas_limit: 21_000,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            coinbase_tip: U256::ZERO,
            l1_units: 0,
        }
    }

    /// A replacement raises each fee by the percent, and by at least 1 wei where the percent
    /// rounds down to nothing; a zero tip may stay zero.
    #[test]
    fn a_replacement_raises_each_fee_by_at_least_one_wei() {
        let config = Config::default();
        assert!(!config.allows_replacement(&fees(7, 1), &fees(7, 1)));
        assert!(!config.allows_replacement(&fees(7, 1), &fees(8, 1)));
        assert!(config.allows_replacement(&fees(7, 1), &fees(8, 2)));
        assert!(config.allows_replacement(&fees(7, 0), &fees(8, 0)));
        assert!(!config.allows_replacement(&fees(100, 50), &fees(109, 55)));
        assert!(config.allows_replacement(&fees(100, 50), &fees(110, 55)));
        assert!(!config.allows_replacement(&fees(0, 0), &fees(0, 0)), "a zero fee cap too");
        assert!(config.allows_replacement(&fees(0, 0), &fees(1, 0)));
    }
}
