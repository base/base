//! Per-payer admission limits: payer balance accounting and inflight counters.
//!
//! [`InflightCounters`] backs the count-based payment limit every payer is
//! held to. [`PayerBook`] additionally bounds an allowlisted payer by its
//! balance: the sum of the max cost of all the transactions it sponsors must
//! not exceed that balance. The *policy* that picks a payer's cap lives in the
//! mempool guard.

use alloy_primitives::{
    Address, TxHash, U256,
    map::{AddressMap, B256Map},
};

/// Per-account inflight transaction counters with a caller-supplied cap.
///
/// The caller passes the cap on each increment (e.g. `u32::MAX` for a
/// forced replacement that must never be rejected).
#[derive(Debug, Default)]
pub struct InflightCounters {
    counts: AddressMap<u32>,
}

impl InflightCounters {
    /// Creates empty counters.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current inflight count for `account`.
    #[must_use]
    pub fn get(&self, account: &Address) -> u32 {
        self.counts.get(account).copied().unwrap_or(0)
    }

    /// Attempts to reserve one slot for `account` against `cap`. Returns `true`
    /// and increments the count if the account is below `cap`; returns `false`
    /// and leaves the count unchanged otherwise.
    pub fn try_increment(&mut self, account: Address, cap: u32) -> bool {
        let entry = self.counts.entry(account).or_insert(0);
        if *entry >= cap {
            return false;
        }
        *entry += 1;
        true
    }

    /// Releases one slot for `account`, saturating at zero. Prunes the entry
    /// when it reaches zero so idle accounts do not retain memory.
    pub fn decrement(&mut self, account: Address) {
        if let Some(entry) = self.counts.get_mut(&account) {
            *entry = entry.saturating_sub(1);
            if *entry == 0 {
                self.counts.remove(&account);
            }
        }
    }

    /// Number of accounts with at least one inflight transaction.
    #[must_use]
    pub fn tracked_accounts(&self) -> usize {
        self.counts.len()
    }
}

/// The per-gas fee caps a sponsored transaction declares, from which
/// [`PayerBook`] ranks it for eviction at the base fee current at eviction time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeeCaps {
    /// Maximum total fee per gas the transaction pays.
    pub max_fee_per_gas: u128,
    /// Maximum priority fee per gas the transaction pays above the base fee.
    pub max_priority_fee_per_gas: u128,
}

impl FeeCaps {
    /// Returns the priority fee per gas the transaction pays at `base_fee`, or
    /// `None` when its fee cap is below `base_fee` and it cannot execute.
    #[must_use]
    pub fn effective_tip_per_gas(&self, base_fee: u64) -> Option<u128> {
        let headroom = self.max_fee_per_gas.checked_sub(u128::from(base_fee))?;
        Some(headroom.min(self.max_priority_fee_per_gas))
    }
}

/// Aggregate balance accounting for a single balance-bounded (allowlisted) payer.
///
/// Tracks the payer's cached balance, the reserved sum of sponsored
/// transactions' max cost, and each sponsored transaction's [`FeeCaps`]. When
/// the balance can no longer cover the reservation, transactions are evicted in
/// ascending order of their effective tip at the current base fee, with those
/// that cannot execute at that base fee evicted first.
#[derive(Debug)]
pub struct PayerBook {
    balance: U256,
    reserved: U256,
    /// `hash -> (fee caps, max_cost)`.
    entries: B256Map<(FeeCaps, U256)>,
}

impl PayerBook {
    /// Creates a payer book with the given current balance and no reservations.
    #[must_use]
    pub fn new(balance: U256) -> Self {
        Self { balance, reserved: U256::ZERO, entries: B256Map::default() }
    }

    /// Current cached balance.
    #[must_use]
    pub const fn balance(&self) -> U256 {
        self.balance
    }

    /// Sum of the max cost of all currently reserved transactions.
    #[must_use]
    pub const fn reserved(&self) -> U256 {
        self.reserved
    }

    /// Balance not yet committed to reservations (saturating at zero).
    #[must_use]
    pub const fn available(&self) -> U256 {
        self.balance.saturating_sub(self.reserved)
    }

    /// Number of reserved transactions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no transactions are reserved.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns `true` if `hash` is reserved in this book.
    #[must_use]
    pub fn contains(&self, hash: &TxHash) -> bool {
        self.entries.contains_key(hash)
    }

    /// Attempts to reserve `max_cost` for `hash`, ranked for eviction by
    /// `fee_caps`. Succeeds (and is a no-op returning `true`) if `hash` is
    /// already reserved. Otherwise succeeds only if the new reservation still
    /// fits within the balance: `reserved + max_cost ≤ balance`.
    pub fn try_reserve(&mut self, hash: TxHash, max_cost: U256, fee_caps: FeeCaps) -> bool {
        if let Some(existing) = self.entries.get(&hash) {
            debug_assert_eq!(
                *existing,
                (fee_caps, max_cost),
                "reservation parameters changed for an existing transaction hash"
            );
            return true;
        }
        let Some(new_reserved) = self.reserved.checked_add(max_cost) else {
            return false;
        };
        if new_reserved > self.balance {
            return false;
        }
        self.entries.insert(hash, (fee_caps, max_cost));
        self.reserved = new_reserved;
        true
    }

    /// Releases the reservation for `hash`, if present. Returns `true` if a
    /// reservation was removed.
    pub fn remove(&mut self, hash: &TxHash) -> bool {
        let Some((_, max_cost)) = self.entries.remove(hash) else {
            return false;
        };
        debug_assert!(self.reserved >= max_cost, "reserved balance accounting underflow");
        self.reserved = self.reserved.saturating_sub(max_cost);
        true
    }

    /// Updates the cached balance and, if it can no longer cover the
    /// reservation, evicts transactions until `reserved ≤ balance`. Eviction
    /// follows ascending effective tip at `base_fee` (ties by hash), so a
    /// transaction whose fee cap is below `base_fee` goes before any that can
    /// execute. Returns the evicted hashes in eviction order.
    ///
    /// Ranks are computed only when eviction is needed, so they always reflect
    /// the current base fee.
    pub fn set_balance(&mut self, balance: U256, base_fee: u64) -> Vec<TxHash> {
        self.balance = balance;
        if self.reserved <= self.balance {
            return Vec::new();
        }
        let mut ranked: Vec<_> = self
            .entries
            .iter()
            .map(|(hash, (fee_caps, _))| (fee_caps.effective_tip_per_gas(base_fee), *hash))
            .collect();
        ranked.sort_unstable();
        let mut evicted = Vec::new();
        for (_, hash) in ranked {
            if self.reserved <= self.balance {
                break;
            }
            assert!(self.remove(&hash), "ranked hash must reference an existing reservation");
            evicted.push(hash);
        }
        evicted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(byte: u8) -> Address {
        Address::repeat_byte(byte)
    }

    fn hash(byte: u8) -> TxHash {
        TxHash::repeat_byte(byte)
    }

    const fn caps(max_fee_per_gas: u128, max_priority_fee_per_gas: u128) -> FeeCaps {
        FeeCaps { max_fee_per_gas, max_priority_fee_per_gas }
    }

    /// Fee caps whose effective tip at a zero base fee is `priority_fee`.
    const fn tip(priority_fee: u128) -> FeeCaps {
        caps(priority_fee, priority_fee)
    }

    #[test]
    fn counters_enforce_cap() {
        let mut counters = InflightCounters::new();
        let account = addr(1);

        assert!(counters.try_increment(account, 2));
        assert!(counters.try_increment(account, 2));
        assert_eq!(counters.get(&account), 2);
        assert!(!counters.try_increment(account, 2), "at cap");
        assert_eq!(counters.get(&account), 2, "rejected increment must not bump count");
    }

    #[test]
    fn counters_decrement_prunes_at_zero() {
        let mut counters = InflightCounters::new();
        let account = addr(1);

        counters.try_increment(account, 4);
        counters.decrement(account);
        assert_eq!(counters.get(&account), 0);
        assert_eq!(counters.tracked_accounts(), 0, "idle account must be pruned");

        // Decrement below zero is saturating and safe.
        counters.decrement(account);
        assert_eq!(counters.get(&account), 0);
    }

    #[test]
    fn unlimited_cap_admits_freely() {
        let mut counters = InflightCounters::new();
        let account = addr(1);
        for _ in 0..1000 {
            assert!(counters.try_increment(account, u32::MAX));
        }
        assert_eq!(counters.get(&account), 1000);
    }

    #[test]
    fn payer_book_reserves_within_balance() {
        let mut book = PayerBook::new(U256::from(100u64));

        assert!(book.try_reserve(hash(1), U256::from(60u64), tip(10)));
        assert!(book.try_reserve(hash(2), U256::from(40u64), tip(10)));
        assert_eq!(book.reserved(), U256::from(100u64));
        assert_eq!(book.available(), U256::ZERO);

        // Exceeding the balance is rejected and leaves state unchanged.
        assert!(!book.try_reserve(hash(3), U256::from(1u64), tip(10)));
        assert_eq!(book.len(), 2);
        assert_eq!(book.reserved(), U256::from(100u64));
    }

    #[test]
    fn payer_book_reserve_is_idempotent() {
        let mut book = PayerBook::new(U256::from(100u64));
        assert!(book.try_reserve(hash(1), U256::from(60u64), tip(10)));
        // Re-reserving the same hash is a no-op success, not double counting.
        assert!(book.try_reserve(hash(1), U256::from(60u64), tip(10)));
        assert_eq!(book.reserved(), U256::from(60u64));
        assert_eq!(book.len(), 1);
    }

    #[test]
    fn payer_book_remove_releases_reservation() {
        let mut book = PayerBook::new(U256::from(100u64));
        book.try_reserve(hash(1), U256::from(60u64), tip(10));
        book.try_reserve(hash(2), U256::from(30u64), tip(10));

        assert!(book.remove(&hash(1)));
        assert_eq!(book.reserved(), U256::from(30u64));
        assert_eq!(book.available(), U256::from(70u64));
        assert!(!book.remove(&hash(1)), "double remove is a no-op");
    }

    #[test]
    fn set_balance_evicts_lowest_priority_first() {
        let mut book = PayerBook::new(U256::from(100u64));
        // Three equal-cost txs with distinct priorities.
        book.try_reserve(hash(1), U256::from(30u64), tip(5)); // lowest priority
        book.try_reserve(hash(2), U256::from(30u64), tip(15)); // highest priority
        book.try_reserve(hash(3), U256::from(30u64), tip(10)); // middle
        assert_eq!(book.reserved(), U256::from(90u64));

        // Balance drops to 50: must evict until reserved ≤ 50, dropping the two
        // lowest-priority txs (prio 5 then 10), keeping the highest (prio 15).
        let evicted = book.set_balance(U256::from(50u64), 0);
        assert_eq!(evicted, vec![hash(1), hash(3)]);
        assert_eq!(book.reserved(), U256::from(30u64));
        assert!(book.contains(&hash(2)));
        assert!(!book.contains(&hash(1)));
        assert!(!book.contains(&hash(3)));
    }

    #[test]
    fn set_balance_increase_evicts_nothing() {
        let mut book = PayerBook::new(U256::from(100u64));
        book.try_reserve(hash(1), U256::from(90u64), tip(5));
        let evicted = book.set_balance(U256::from(1_000u64), 0);
        assert!(evicted.is_empty());
        assert_eq!(book.len(), 1);
    }

    #[test]
    fn set_balance_to_zero_evicts_all() {
        let mut book = PayerBook::new(U256::from(100u64));
        book.try_reserve(hash(1), U256::from(40u64), tip(5));
        book.try_reserve(hash(2), U256::from(40u64), tip(9));
        let evicted = book.set_balance(U256::ZERO, 0);
        assert_eq!(evicted.len(), 2);
        assert!(book.is_empty());
        assert_eq!(book.reserved(), U256::ZERO);
    }

    #[test]
    fn effective_tip_is_capped_by_fee_cap_headroom() {
        assert_eq!(caps(1_500, 200).effective_tip_per_gas(1_000), Some(200));
        assert_eq!(caps(1_100, 500).effective_tip_per_gas(1_000), Some(100));
        assert_eq!(caps(1_000, 500).effective_tip_per_gas(1_000), Some(0));
        assert_eq!(caps(999, 500).effective_tip_per_gas(1_000), None);
    }

    #[test]
    fn set_balance_evicts_unexecutable_before_executable() {
        let mut book = PayerBook::new(U256::from(100u64));
        // Declares the highest priority fee, but its fee cap is below the base fee.
        book.try_reserve(hash(1), U256::from(50u64), caps(2_999, 1_000));
        // Pays a small tip at the base fee.
        book.try_reserve(hash(2), U256::from(50u64), caps(3_001, 1));

        let evicted = book.set_balance(U256::from(50u64), 3_000);
        assert_eq!(evicted, vec![hash(1)]);
        assert!(book.contains(&hash(2)));
    }

    #[test]
    fn set_balance_ranks_by_effective_tip_at_the_current_base_fee() {
        let reserve = || {
            let mut book = PayerBook::new(U256::from(100u64));
            // Higher declared priority fee, little fee cap headroom.
            book.try_reserve(hash(1), U256::from(50u64), caps(1_100, 500));
            // Lower declared priority fee, ample fee cap headroom.
            book.try_reserve(hash(2), U256::from(50u64), caps(5_000, 200));
            book
        };

        // At base fee 0 the effective tips are 500 and 200.
        let mut book = reserve();
        assert_eq!(book.set_balance(U256::from(50u64), 0), vec![hash(2)]);

        // At base fee 1_000 they are 100 and 200.
        let mut book = reserve();
        assert_eq!(book.set_balance(U256::from(50u64), 1_000), vec![hash(1)]);
    }
}
