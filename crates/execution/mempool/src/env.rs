//! The environment of the next block: the values a transaction's readiness depends on besides
//! chain state.

use core::num::NonZeroU64;

use alloy_primitives::U256;

use crate::Key;

/// `x * num / den`, rounded down, as the protocol computes its fee terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ratio {
    /// Numerator.
    pub num: U256,
    /// Denominator.
    pub den: NonZeroU64,
}

impl Ratio {
    /// Zero for every input.
    pub const ZERO: Self = Self { num: U256::ZERO, den: NonZeroU64::MIN };

    /// Applies the ratio to `x`.
    pub fn apply(&self, x: U256) -> U256 {
        x.saturating_mul(self.num) / U256::from(self.den.get())
    }
}

/// Prices of the rollup fees, which change with the L1 info of each block.
///
/// Each fork's formula reduces to these terms: the L1 data fee is linear in a size the check
/// computes from the transaction bytes, and the operator fee is linear in gas plus a constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prices {
    /// L1 data fee per unit of [`Fees::l1_units`](crate::Fees::l1_units).
    pub l1: Ratio,
    /// Operator fee per unit of gas limit.
    pub operator: Ratio,
    /// Operator fee per transaction.
    pub operator_constant: U256,
}

impl Prices {
    /// No rollup fees.
    pub const ZERO: Self =
        Self { l1: Ratio::ZERO, operator: Ratio::ZERO, operator_constant: U256::ZERO };
}

/// The block the pool's Ready transactions are for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Env {
    /// Its number.
    pub number: u64,
    /// Its timestamp, in milliseconds.
    pub timestamp_ms: u64,
    /// Its base fee per gas.
    pub base_fee: u64,
    /// Most gas one transaction can use: the block gas limit less the system transactions.
    pub tx_gas_limit: u64,
    /// Rollup fee prices.
    pub prices: Prices,
    /// Which rules the block runs under, as an opaque id (its network upgrade). A check reads
    /// them, so a change checks every pooled transaction again.
    pub rules: u64,
}

impl Env {
    /// The value of an environment key, or `None` for a state key.
    pub fn value(&self, key: Key) -> Option<U256> {
        match key {
            Key::Timestamp => Some(U256::from(self.timestamp_ms)),
            Key::Number => Some(U256::from(self.number)),
            Key::BaseFee => Some(U256::from(self.base_fee)),
            Key::TxGasLimit => Some(U256::from(self.tx_gas_limit)),
            Key::Balance(_) | Key::Nonce(_) | Key::Storage(_) => None,
        }
    }

    /// The environment keys, for applying a change of environment.
    pub const KEYS: [Key; 4] = [Key::Timestamp, Key::Number, Key::BaseFee, Key::TxGasLimit];

    /// The keys whose value differs in `next`.
    pub fn changed_keys(&self, next: &Self) -> impl Iterator<Item = Key> + '_ {
        let next = *next;
        Self::KEYS.into_iter().filter(move |key| self.value(*key) != next.value(*key))
    }
}
