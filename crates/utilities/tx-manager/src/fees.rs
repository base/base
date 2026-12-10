//! Fee calculation and bumping logic for EIP-1559 and EIP-4844 transactions.
//!
//! All arithmetic uses `u128` with saturating operations to avoid overflow
//! panics. Geth and Reth tx-replacement rules (10 % bump for regular, 100 % for blob)
//! are encoded in [`FeeCalculator::calc_threshold_value`].

use crate::TxManagerError;

/// Calculates and bumps transaction fees.
///
/// All methods are pure, deterministic arithmetic with no I/O.  They operate
/// on `u128` values (alloy's native fee type) and use saturating arithmetic
/// to prevent overflow panics on extreme inputs.
#[derive(Debug)]
pub struct FeeCalculator;

impl FeeCalculator {
    /// Computes the EIP-1559 gas fee cap: `tip + 2 × base_fee`.
    ///
    /// The `2 × base_fee` headroom accommodates one full base-fee doubling
    /// between the time a fee is estimated and the block that includes the
    /// transaction.
    ///
    /// Uses saturating arithmetic — the result is capped at [`u128::MAX`]
    /// rather than panicking on overflow.
    #[must_use]
    pub const fn calc_gas_fee_cap(base_fee: u128, tip: u128) -> u128 {
        tip.saturating_add(base_fee.saturating_mul(2))
    }

    /// Recovers the effective base fee from an EIP-1559 fee cap and tip.
    ///
    /// This is the inverse of [`calc_gas_fee_cap`](Self::calc_gas_fee_cap):
    /// given `fee_cap = tip + 2 × base_fee`, returns `(fee_cap - tip) / 2`.
    #[must_use]
    pub const fn base_fee_from_caps(gas_fee_cap: u128, gas_tip_cap: u128) -> u128 {
        debug_assert!(gas_fee_cap >= gas_tip_cap);
        gas_fee_cap.saturating_sub(gas_tip_cap) / 2
    }

    /// Computes the blob fee cap: `2 × blob_base_fee`.
    ///
    /// Mirrors [`calc_gas_fee_cap`](Self::calc_gas_fee_cap) for EIP-4844
    /// blob transactions, providing headroom for one full blob-base-fee
    /// doubling.
    ///
    /// Uses saturating arithmetic — the result is capped at [`u128::MAX`]
    /// rather than panicking on overflow.
    #[must_use]
    pub const fn calc_blob_fee_cap(blob_base_fee: u128) -> u128 {
        blob_base_fee.saturating_mul(2)
    }

    /// Returns the minimum replacement value that satisfies both geth's
    /// (floored) and reth's (ceiling) tx-replacement rules.
    ///
    /// * **Regular transactions** (`is_blob = false`): 10 % bump rounded up → `x + x.div_ceil(10)`.
    /// * **Blob transactions** (`is_blob = true`): 100 % bump → `x + x`.
    ///
    /// The result is always at least `x + 1`, since mempools require strictly higher fees.
    ///
    /// Uses saturating arithmetic — the result is capped at [`u128::MAX`]
    /// rather than panicking on overflow.
    #[must_use]
    pub const fn calc_threshold_value(x: u128, is_blob: bool) -> u128 {
        let bump = if is_blob { x } else { x.div_ceil(10) };
        x.saturating_add(if bump > 0 { bump } else { 1 })
    }

    /// Selects final `(tip, fee_cap)` values that satisfy geth's replacement
    /// rules while preferring fresher network estimates.
    ///
    /// The tip is the greater of the new network tip and the replacement
    /// threshold. If the fresh network fee cap clears the threshold it is
    /// recalculated from the chosen tip; otherwise the threshold fee cap is
    /// used, clamped to at least the chosen tip so that the EIP-1559
    /// relationship `fee_cap >= tip` is maintained.
    ///
    /// # Note
    ///
    /// This function only updates `tip` and `fee_cap`. For blob transactions,
    /// callers must separately bump `blob_fee_cap` (e.g. via
    /// [`calc_blob_fee_cap`](Self::calc_blob_fee_cap) or
    /// [`calc_threshold_value`](Self::calc_threshold_value)).
    #[must_use]
    pub const fn update_fees(
        old_tip: u128,
        old_fee_cap: u128,
        new_tip: u128,
        new_base_fee: u128,
        is_blob: bool,
    ) -> (u128, u128) {
        let threshold_tip = Self::calc_threshold_value(old_tip, is_blob);
        let threshold_fee_cap = Self::calc_threshold_value(old_fee_cap, is_blob);

        let new_fee_cap = Self::calc_gas_fee_cap(new_base_fee, new_tip);

        // Pick the tip that satisfies the replacement threshold.
        let tip = if new_tip >= threshold_tip { new_tip } else { threshold_tip };

        // If the fresh network fee cap already clears the threshold,
        // recalculate from the chosen tip to keep tip/base-fee consistent.
        // Otherwise fall back to the threshold fee cap, clamped to >= tip.
        let fee_cap = if new_fee_cap >= threshold_fee_cap {
            Self::calc_gas_fee_cap(new_base_fee, tip)
        } else if threshold_fee_cap > tip {
            threshold_fee_cap
        } else {
            tip
        };

        (tip, fee_cap)
    }

    /// Enforces a configurable fee ceiling.
    ///
    /// * If `suggested < fee_limit_threshold`, the check is **skipped**
    ///   (returns `Ok(())`), allowing unconstrained fees in low-fee
    ///   environments.
    /// * If `fee > fee_limit_multiplier × suggested` (and the threshold is
    ///   met), returns [`TxManagerError::FeeLimitExceeded`].
    /// * Otherwise returns `Ok(())`.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::FeeLimitExceeded`] when the proposed fee
    /// exceeds the configured ceiling.
    pub const fn check_limits(
        fee: u128,
        suggested: u128,
        fee_limit_multiplier: u64,
        fee_limit_threshold: u128,
    ) -> Result<(), TxManagerError> {
        if suggested < fee_limit_threshold {
            return Ok(());
        }

        let ceiling = (fee_limit_multiplier as u128).saturating_mul(suggested);
        if fee > ceiling {
            return Err(TxManagerError::FeeLimitExceeded { fee, ceiling });
        }

        Ok(())
    }

    /// Enforces a fee ceiling that applies at any suggested fee:
    /// `max(fee_limit_threshold, fee_limit_multiplier × suggested)`.
    ///
    /// Unlike [`check_limits`](Self::check_limits), the check is never skipped,
    /// so fees bumped repeatedly from an earlier price, such as one carried over
    /// from a send that timed out, cannot grow without bound while the suggested
    /// fee stays below `fee_limit_threshold`. At or above the threshold, the
    /// ceiling equals that of [`check_limits`](Self::check_limits).
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::FeeLimitExceeded`] when the proposed fee
    /// exceeds the ceiling.
    pub const fn check_hard_limit(
        fee: u128,
        suggested: u128,
        fee_limit_multiplier: u64,
        fee_limit_threshold: u128,
    ) -> Result<(), TxManagerError> {
        let multiplied = (fee_limit_multiplier as u128).saturating_mul(suggested);
        let ceiling =
            if multiplied > fee_limit_threshold { multiplied } else { fee_limit_threshold };
        if fee > ceiling {
            return Err(TxManagerError::FeeLimitExceeded { fee, ceiling });
        }
        Ok(())
    }
}

/// Caller-supplied fee floor for transaction construction.
///
/// Used by [`crate::SimpleTxManager::prepare`] and
/// [`crate::SimpleTxManager::craft_tx`] to enforce minimum fees during
/// fee-bump iterations. The manager takes `max(network_fee, override)`
/// for each component so the resulting transaction is guaranteed to meet
/// the override thresholds even if network fees have dropped.
///
/// For a blob transaction, the network fees are those of
/// [`BlobFeePolicy::fees`](crate::BlobFeePolicy::fees).
///
/// Field names mirror [`GasPriceCaps`] for consistency.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default)]
pub struct FeeOverride {
    /// Minimum acceptable maximum priority fee per gas (tip).
    pub gas_tip_cap: u128,
    /// Minimum acceptable maximum total fee per gas (base fee + tip).
    pub gas_fee_cap: u128,
    /// Minimum acceptable blob fee cap (for EIP-4844 txs). `None` = no override.
    pub blob_fee_cap: Option<u128>,
    /// Minimum gas limit (floor). Used during fee bumps so the gas limit
    /// never decreases across replacement attempts. `0` = no override.
    pub gas_limit_floor: u64,
}

impl FeeOverride {
    /// Creates a new [`FeeOverride`] with the given tip and fee cap floors.
    #[must_use]
    pub const fn new(gas_tip_cap: u128, gas_fee_cap: u128) -> Self {
        Self { gas_tip_cap, gas_fee_cap, blob_fee_cap: None, gas_limit_floor: 0 }
    }

    /// Returns a copy with the blob fee cap floor set.
    #[must_use]
    pub const fn with_blob_fee_cap(mut self, blob_fee_cap: u128) -> Self {
        self.blob_fee_cap = Some(blob_fee_cap);
        self
    }

    /// Returns a copy with the gas limit floor set.
    #[must_use]
    pub const fn with_gas_limit_floor(mut self, gas_limit_floor: u64) -> Self {
        self.gas_limit_floor = gas_limit_floor;
        self
    }
}

/// Result of [`crate::SimpleTxManager::increase_gas_price`].
///
/// Contains bumped fee values that satisfy geth's tx-replacement rules
/// and the fresh [`GasPriceCaps`] used during computation so that callers
/// can forward them to avoid a redundant provider round-trip.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct BumpedFees {
    /// Bumped maximum priority fee per gas (tip).
    pub gas_tip_cap: u128,
    /// Bumped maximum total fee per gas (base fee + tip).
    pub gas_fee_cap: u128,
    /// Fresh [`GasPriceCaps`] from the network, carried so that callers
    /// can reuse them without a redundant provider query.
    pub caps: GasPriceCaps,
}

impl BumpedFees {
    /// Converts the bumped fees into a [`FeeOverride`] suitable for
    /// [`SimpleTxManager::prepare`](crate::SimpleTxManager::prepare).
    ///
    /// `gas_limit_floor` prevents the gas limit from decreasing across
    /// replacement attempts.
    #[must_use]
    pub const fn to_fee_override(&self, gas_limit_floor: u64) -> FeeOverride {
        FeeOverride::new(self.gas_tip_cap, self.gas_fee_cap).with_gas_limit_floor(gas_limit_floor)
    }
}

/// Intermediate fee estimates of a regular (non-blob) transaction, computed
/// during gas price suggestion.
///
/// Used between fee calculation and transaction construction to carry
/// the tip cap and base fee cap.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default)]
pub struct GasPriceCaps {
    /// Maximum priority fee per gas (tip).
    pub gas_tip_cap: u128,
    /// Maximum total fee per gas (base fee + tip).
    pub gas_fee_cap: u128,
    /// Gas fee cap computed from the raw provider values before enforcing
    /// configured minimums (`min_tip_cap`, `min_basefee`).
    ///
    /// Used as the `suggested` baseline in [`FeeCalculator::check_limits`] and
    /// [`FeeCalculator::check_hard_limit`] so the fee ceiling reflects
    /// inflation caused by our enforced minimums.
    pub raw_gas_fee_cap: u128,
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    // ── GasPriceCaps ────────────────────────────────────────────────────

    #[test]
    fn default_zeroes_all_fields() {
        let caps = GasPriceCaps::default();

        assert_eq!(caps.gas_tip_cap, 0);
        assert_eq!(caps.gas_fee_cap, 0);
        assert_eq!(caps.raw_gas_fee_cap, 0);
    }

    #[test]
    fn gas_price_caps_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GasPriceCaps>();
    }

    // ── BumpedFees ─────────────────────────────────────────────────────

    #[test]
    fn bumped_fees_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<BumpedFees>();
    }

    // ── calc_gas_fee_cap ────────────────────────────────────────────────

    #[rstest]
    #[case::zero_inputs(0, 0, 0)]
    #[case::tip_only(0, 100, 100)]
    #[case::base_only(100, 0, 200)]
    #[case::normal(50, 10, 110)]
    #[case::large_values(1_000_000_000, 500_000_000, 2_500_000_000)]
    #[case::saturates_on_overflow(u128::MAX, 1, u128::MAX)]
    #[case::saturates_both_max(u128::MAX, u128::MAX, u128::MAX)]
    fn calc_gas_fee_cap(#[case] base_fee: u128, #[case] tip: u128, #[case] expected: u128) {
        assert_eq!(FeeCalculator::calc_gas_fee_cap(base_fee, tip), expected);
    }

    // ── calc_blob_fee_cap ───────────────────────────────────────────────

    #[rstest]
    #[case::zero(0, 0)]
    #[case::normal(100, 200)]
    #[case::large(1_000_000_000, 2_000_000_000)]
    #[case::saturates(u128::MAX, u128::MAX)]
    #[case::half_max(u128::MAX / 2 + 1, u128::MAX)]
    fn calc_blob_fee_cap(#[case] blob_base_fee: u128, #[case] expected: u128) {
        assert_eq!(FeeCalculator::calc_blob_fee_cap(blob_base_fee), expected);
    }

    // ── calc_threshold_value ────────────────────────────────────────────

    #[rstest]
    // Regular (non-blob) cases
    #[case::zero_regular(0, false, 1)]
    #[case::one_regular(1, false, 2)]
    #[case::nine_regular(9, false, 10)]
    #[case::ten_regular(10, false, 11)]
    #[case::eleven_regular(11, false, 13)]
    #[case::non_multiple_of_ten_regular(1_000_000_007, false, 1_100_000_008)]
    #[case::hundred_regular(100, false, 110)]
    #[case::thousand_regular(1000, false, 1100)]
    #[case::small_value_ensures_plus_one(5, false, 6)]
    #[case::saturates_regular(u128::MAX, false, u128::MAX)]
    // Blob cases
    #[case::zero_blob(0, true, 1)]
    #[case::one_blob(1, true, 2)]
    #[case::ten_blob(10, true, 20)]
    #[case::hundred_blob(100, true, 200)]
    #[case::saturates_blob(u128::MAX, true, u128::MAX)]
    #[case::half_max_blob(u128::MAX / 2 + 1, true, u128::MAX)]
    fn calc_threshold_value(#[case] x: u128, #[case] is_blob: bool, #[case] expected: u128) {
        assert_eq!(FeeCalculator::calc_threshold_value(x, is_blob), expected);
    }

    #[test]
    fn calc_threshold_value_clears_reth_replacement_rule() {
        for x in (0..=1_000u128).chain([1_000_000_007, 1_000_000_010, 1_000_000_019]) {
            let regular = FeeCalculator::calc_threshold_value(x, false);
            assert!(regular > x, "regular bump must strictly exceed {x}, got {regular}");
            assert!(
                regular >= x.saturating_mul(110).div_ceil(100),
                "regular bump {regular} below reth 110% ceiling for {x}",
            );

            let blob = FeeCalculator::calc_threshold_value(x, true);
            assert!(blob > x, "blob bump must strictly exceed {x}, got {blob}");
            assert!(
                blob >= x.saturating_mul(200).div_ceil(100),
                "blob bump {blob} below reth 200% ceiling for {x}",
            );
        }
    }

    // ── update_fees ─────────────────────────────────────────────────────

    #[rstest]
    // Case 1: both above threshold → use new values
    #[case::both_above(100, 1000, 200, 500, false, (200, 1200))]
    // Case 2: tip above, fee cap below → new tip + threshold fee cap
    #[case::tip_above_cap_below(100, 1000, 200, 1, false, (200, 1100))]
    // Case 3: fee cap above, tip below → threshold tip + recalculated fee cap
    #[case::tip_below_cap_above(100, 1000, 50, 5000, false, (110, 10110))]
    // Case 4: both below → both threshold values
    #[case::both_below(100, 1000, 50, 1, false, (110, 1100))]
    // Blob cases — all four arms with 100 % bump thresholds
    #[case::blob_both_above(100, 1000, 300, 1000, true, (300, 2300))]
    #[case::blob_tip_above_cap_below(100, 1000, 300, 1, true, (300, 2000))]
    #[case::blob_tip_below_cap_above(100, 1000, 50, 5000, true, (200, 10200))]
    #[case::blob_both_below(100, 1000, 50, 1, true, (200, 2000))]
    // Case 2: large old_fee_cap keeps threshold_fee_cap well above new_tip (clamp is no-op)
    #[case::tip_above_cap_below_large_old_fee_cap(100, 10_000, 150, 1, false, (150, 11_000))]
    // Case 4: old_tip > old_fee_cap → threshold_tip > threshold_fee_cap, clamp applies
    #[case::both_below_tip_dominates(1_000, 100, 50, 1, false, (1_100, 1_100))]
    // Zero starting fees
    #[case::zero_old_fees(0, 0, 10, 100, false, (10, 210))]
    fn update_fees(
        #[case] old_tip: u128,
        #[case] old_fee_cap: u128,
        #[case] new_tip: u128,
        #[case] new_base_fee: u128,
        #[case] is_blob: bool,
        #[case] expected: (u128, u128),
    ) {
        assert_eq!(
            FeeCalculator::update_fees(old_tip, old_fee_cap, new_tip, new_base_fee, is_blob),
            expected,
        );
    }

    // ── check_limits ────────────────────────────────────────────────────

    #[rstest]
    // Below threshold → skip check, always Ok
    #[case::below_threshold_allows_any(1_000_000, 50, 5, 100, true)]
    // At threshold, within limit → Ok
    #[case::at_threshold_within_limit(400, 100, 5, 100, true)]
    #[case::exactly_at_ceiling(500, 100, 5, 100, true)]
    // At threshold, over limit → Err
    #[case::over_limit(501, 100, 5, 100, false)]
    #[case::way_over_limit(10_000, 100, 5, 100, false)]
    // Zero threshold (always check)
    #[case::zero_threshold_within(5, 1, 5, 0, true)]
    #[case::zero_threshold_over(6, 1, 5, 0, false)]
    // Zero suggested with zero threshold → ceiling is 0
    #[case::zero_suggested_zero_fee(0, 0, 5, 0, true)]
    #[case::zero_suggested_nonzero_fee(1, 0, 5, 0, false)]
    // Large multiplier
    #[case::large_multiplier(u128::MAX, u128::MAX, u64::MAX, 0, true)]
    fn check_limits(
        #[case] fee: u128,
        #[case] suggested: u128,
        #[case] multiplier: u64,
        #[case] threshold: u128,
        #[case] should_pass: bool,
    ) {
        let result = FeeCalculator::check_limits(fee, suggested, multiplier, threshold);
        assert_eq!(result.is_ok(), should_pass);
        if !should_pass {
            assert!(matches!(result.unwrap_err(), TxManagerError::FeeLimitExceeded { .. }));
        }
    }

    // ── check_hard_limit ────────────────────────────────────────────────

    #[rstest]
    // Below the threshold, the threshold is the ceiling.
    #[case::below_threshold_within(100, 10, 5, 100, Ok(()))]
    #[case::below_threshold_over(
        101,
        10,
        5,
        100,
        Err(TxManagerError::FeeLimitExceeded { fee: 101, ceiling: 100 })
    )]
    // At or above the threshold, the multiplied suggested fee is the ceiling.
    #[case::above_threshold_within(500, 100, 5, 100, Ok(()))]
    #[case::above_threshold_over(
        501,
        100,
        5,
        100,
        Err(TxManagerError::FeeLimitExceeded { fee: 501, ceiling: 500 })
    )]
    #[case::saturating(u128::MAX, u128::MAX, u64::MAX, 0, Ok(()))]
    fn check_hard_limit(
        #[case] fee: u128,
        #[case] suggested: u128,
        #[case] multiplier: u64,
        #[case] threshold: u128,
        #[case] expected: Result<(), TxManagerError>,
    ) {
        assert_eq!(
            FeeCalculator::check_hard_limit(fee, suggested, multiplier, threshold),
            expected
        );
    }

    // ── calc_gas_fee_cap roundtrip ───────────────────────────────────────

    /// Verifies that the reverse calculation `(fee_cap - tip) / 2`
    /// recovers the original `base_fee` from a fee cap produced by
    /// `calc_gas_fee_cap`. This roundtrip is relied upon by
    /// `handle_fee_bump` in the manager to derive the effective base
    /// fee from a `GasPriceCaps` result.
    #[rstest]
    #[case::one_gwei(1_000_000_000, 500_000_000)]
    #[case::zeroes(0, 0)]
    #[case::tip_only(0, 100)]
    #[case::base_only(100, 0)]
    #[case::large(5_000_000_000_000, 1_000_000_000_000)]
    fn calc_gas_fee_cap_roundtrip_recovers_base_fee(#[case] base_fee: u128, #[case] tip: u128) {
        let fee_cap = FeeCalculator::calc_gas_fee_cap(base_fee, tip);
        // fee_cap = tip + 2 * base_fee, so (fee_cap - tip) / 2 == base_fee
        // (only exact when no saturation occurs).
        if fee_cap < u128::MAX {
            let recovered = (fee_cap - tip) / 2;
            assert_eq!(
                recovered, base_fee,
                "roundtrip should recover the base fee: \
                 fee_cap={fee_cap}, tip={tip}, recovered={recovered}",
            );
        }
    }

    // ── Property tests ──────────────────────────────────────────────────

    proptest! {
        #[test]
        fn threshold_always_gte_input(x: u128, is_blob: bool) {
            let result = FeeCalculator::calc_threshold_value(x, is_blob);
            prop_assert!(result >= x, "threshold {result} < input {x}");
        }

        #[test]
        fn threshold_forward_progress(x in 0..u128::MAX, is_blob: bool) {
            let result = FeeCalculator::calc_threshold_value(x, is_blob);
            prop_assert!(result > x, "threshold {result} did not advance past {x}");
        }

        #[test]
        fn gas_fee_cap_gte_tip(base_fee: u128, tip: u128) {
            let result = FeeCalculator::calc_gas_fee_cap(base_fee, tip);
            prop_assert!(result >= tip, "fee cap {result} < tip {tip}");
        }

        #[test]
        fn blob_fee_cap_gte_input(blob_base_fee: u128) {
            let result = FeeCalculator::calc_blob_fee_cap(blob_base_fee);
            prop_assert!(result >= blob_base_fee, "blob fee cap {result} < input {blob_base_fee}");
        }

        #[test]
        fn update_fees_tip_meets_threshold(
            old_tip in 0..u64::MAX as u128,
            old_fee_cap in 0..u64::MAX as u128,
            new_tip in 0..u64::MAX as u128,
            new_base_fee in 0..u64::MAX as u128,
            is_blob: bool,
        ) {
            let (final_tip, _) = FeeCalculator::update_fees(
                old_tip, old_fee_cap, new_tip, new_base_fee, is_blob,
            );
            let threshold_tip = FeeCalculator::calc_threshold_value(old_tip, is_blob);
            prop_assert!(
                final_tip >= threshold_tip,
                "final tip {final_tip} < threshold tip {threshold_tip}",
            );
        }

        #[test]
        fn update_fees_fee_cap_meets_threshold(
            old_tip in 0..u64::MAX as u128,
            old_fee_cap in 0..u64::MAX as u128,
            new_tip in 0..u64::MAX as u128,
            new_base_fee in 0..u64::MAX as u128,
            is_blob: bool,
        ) {
            let (_, final_fee_cap) = FeeCalculator::update_fees(
                old_tip, old_fee_cap, new_tip, new_base_fee, is_blob,
            );
            let threshold_fee_cap = FeeCalculator::calc_threshold_value(old_fee_cap, is_blob);
            prop_assert!(
                final_fee_cap >= threshold_fee_cap,
                "final fee cap {final_fee_cap} < threshold fee cap {threshold_fee_cap}",
            );
        }

        #[test]
        fn update_fees_fee_cap_gte_tip(
            old_tip in 0..u64::MAX as u128,
            old_fee_cap in 0..u64::MAX as u128,
            new_tip in 0..u64::MAX as u128,
            new_base_fee in 0..u64::MAX as u128,
            is_blob: bool,
        ) {
            let (final_tip, final_fee_cap) = FeeCalculator::update_fees(
                old_tip, old_fee_cap, new_tip, new_base_fee, is_blob,
            );
            prop_assert!(
                final_fee_cap >= final_tip,
                "EIP-1559 invariant violated: fee_cap {final_fee_cap} < tip {final_tip}",
            );
        }

        #[test]
        fn calc_gas_fee_cap_roundtrip(
            base_fee in 0..u64::MAX as u128,
            tip in 0..u64::MAX as u128,
        ) {
            let fee_cap = FeeCalculator::calc_gas_fee_cap(base_fee, tip);
            // fee_cap = tip + 2 * base_fee ⇒ (fee_cap - tip) / 2 == base_fee.
            // Only exact when no saturation occurred.
            if fee_cap < u128::MAX {
                let recovered = fee_cap.saturating_sub(tip) / 2;
                prop_assert_eq!(recovered, base_fee);
            }
        }

        #[test]
        fn check_limits_below_threshold_always_ok(
            fee: u128,
            suggested in 0..1000u128,
            multiplier in 1..u64::MAX,
        ) {
            // threshold is always above suggested → skip check → Ok
            let threshold = suggested.saturating_add(1);
            let result = FeeCalculator::check_limits(fee, suggested, multiplier, threshold);
            prop_assert!(result.is_ok(), "expected Ok when suggested < threshold");
        }

        #[test]
        fn check_limits_within_ceiling_ok(
            suggested in 1..u32::MAX as u128,
            multiplier in 1..100u64,
        ) {
            // fee exactly at ceiling → should be Ok
            let ceiling = (multiplier as u128).saturating_mul(suggested);
            let result = FeeCalculator::check_limits(ceiling, suggested, multiplier, 0);
            prop_assert!(result.is_ok(), "expected Ok when fee == ceiling");
        }

        #[test]
        fn check_limits_above_ceiling_err(
            suggested in 1..u32::MAX as u128,
            multiplier in 1..100u64,
        ) {
            // fee one above ceiling → should be Err
            let ceiling = (multiplier as u128).saturating_mul(suggested);
            let fee = ceiling.saturating_add(1);
            // guard: only test when fee actually exceeded ceiling (no saturation)
            prop_assume!(fee > ceiling);
            let result = FeeCalculator::check_limits(fee, suggested, multiplier, 0);
            prop_assert!(result.is_err(), "expected Err when fee > ceiling");
        }
    }
}
