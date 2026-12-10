//! Transaction manager configuration.
//!
//! [`TxManagerConfig`] is the validated runtime configuration for the
//! transaction manager. All fields are `pub` for direct construction.
//! Use [`TxManagerConfig::validate`] to check invariants, or convert
//! from `TxManagerCli` via `TryFrom` which validates automatically.

use std::time::Duration;

use alloy_primitives::utils::parse_units;
use thiserror::Error;

// ── Error ───────────────────────────────────────────────────────────────

/// Errors returned during configuration validation.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// A field value is out of the allowed range.
    #[error("{field} must be {constraint}, got {value}")]
    OutOfRange {
        /// The field name that is out of range.
        field: &'static str,
        /// The constraint description.
        constraint: &'static str,
        /// The actual value.
        value: String,
    },

    /// A gwei string could not be parsed or represents an invalid value.
    #[error("invalid gwei value for {field}: {reason}")]
    InvalidGwei {
        /// The field name that contains the invalid gwei value.
        field: &'static str,
        /// Human-readable reason the parse failed.
        reason: String,
    },

    /// A field value is semantically invalid (e.g. negative or overflows).
    #[error("{field} has invalid value: {reason}")]
    InvalidValue {
        /// The field name.
        field: &'static str,
        /// Human-readable reason.
        reason: String,
    },
}

// ── GweiParser ─────────────────────────────────────────────────────────

/// Parses gwei decimal strings to wei (`u128`) via
/// [`alloy_primitives::utils::parse_units`].
///
/// Placed on a unit struct per project convention (prefer methods on types
/// over bare functions).
#[derive(Debug)]
pub struct GweiParser;

impl GweiParser {
    /// Parses a gwei decimal string to wei (`u128`).
    ///
    /// Suitable for use as a clap `value_parser`. Error context (which
    /// flag failed) is provided by clap automatically.
    pub fn parse_value(gwei: &str) -> Result<u128, ConfigError> {
        Self::parse(gwei, "value")
    }

    /// Parses a gwei decimal string to wei (`u128`).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidGwei`] if the string is not a valid
    /// decimal number. Returns [`ConfigError::InvalidValue`] if the parsed
    /// value is negative or overflows `u128`.
    pub fn parse(gwei: &str, field: &'static str) -> Result<u128, ConfigError> {
        let parsed = parse_units(gwei, "gwei")
            .map_err(|e| ConfigError::InvalidGwei { field, reason: e.to_string() })?;
        if parsed.is_negative() {
            return Err(ConfigError::InvalidValue {
                field,
                reason: format!("negative values not allowed: {gwei}"),
            });
        }
        u128::try_from(parsed).map_err(|_| ConfigError::InvalidValue {
            field,
            reason: format!("value too large: {gwei}"),
        })
    }
}

// ── TxManagerConfig ─────────────────────────────────────────────────────

/// Validated runtime configuration for the transaction manager.
///
/// All fields are public for direct construction. Use [`Self::validate`]
/// to check invariants, or convert from `TxManagerCli` via `TryFrom`
/// which validates automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxManagerConfig {
    /// Number of block confirmations to wait.
    pub num_confirmations: u64,
    /// Nonce-too-low abort threshold.
    pub safe_abort_nonce_too_low_count: u64,
    /// Maximum fee multiplier applied to the suggested gas price.
    pub fee_limit_multiplier: u64,
    /// Minimum suggested fee (in wei) at which the fee-limit check activates.
    /// With [`NonceMode::ReplacePending`](crate::NonceMode::ReplacePending) the
    /// check always applies, and this is the lowest fee ceiling instead.
    pub fee_limit_threshold: u128,
    /// Minimum tip cap (in wei) to use for regular (non-blob) transactions.
    pub min_tip_cap: u128,
    /// Minimum basefee (in wei) to use for regular (non-blob) transactions.
    pub min_basefee: u128,
    /// Network request timeout.
    pub network_timeout: Duration,
    /// Fee-bump resubmission timeout.
    pub resubmission_timeout: Duration,
    /// Maximum attempts to publish when an RPC reports a transient nonce gap.
    pub publish_max_retries: usize,
    /// Delay between transient nonce-gap publication attempts.
    pub publish_retry_delay: Duration,
    /// Receipt polling interval.
    pub receipt_query_interval: Duration,
    /// Overall send timeout (zero = disabled).
    pub tx_send_timeout: Duration,
    /// Mempool appearance timeout (zero = disabled).
    pub tx_not_in_mempool_timeout: Duration,
    /// Lowest `max_priority_fee_per_gas` per blob (in wei) of blob transactions, which the
    /// first blob transaction starts at. See [`BlobFeePolicy`](crate::BlobFeePolicy).
    pub max_priority_fee_per_gas_per_blob_lower_bound: u128,
    /// Highest `max_priority_fee_per_gas` per blob (in wei) of blob transactions. See
    /// [`BlobFeePolicy`](crate::BlobFeePolicy).
    pub max_priority_fee_per_gas_per_blob_upper_bound: u128,
    /// Share, in percent, of the `max_priority_fee_per_gas` per blob of a landed blob
    /// transaction that the next blob transaction starts from. See
    /// [`BlobFeePolicy`](crate::BlobFeePolicy).
    pub max_priority_fee_per_gas_per_blob_decay_percent: u8,
}

impl Default for TxManagerConfig {
    fn default() -> Self {
        Self {
            num_confirmations: 10,
            safe_abort_nonce_too_low_count: 3,
            fee_limit_multiplier: 5,
            fee_limit_threshold: 100_000_000_000, // 100 gwei
            min_tip_cap: 0,
            min_basefee: 0,
            network_timeout: Duration::from_secs(10),
            resubmission_timeout: Duration::from_secs(48),
            publish_max_retries: 10,
            publish_retry_delay: Duration::from_secs(1),
            receipt_query_interval: Duration::from_secs(12),
            tx_send_timeout: Duration::ZERO,
            tx_not_in_mempool_timeout: Duration::from_secs(120),
            max_priority_fee_per_gas_per_blob_lower_bound: 10_000_000, // 0.01 gwei
            max_priority_fee_per_gas_per_blob_upper_bound: 10_000_000_000, // 10 gwei
            max_priority_fee_per_gas_per_blob_decay_percent: 90,
        }
    }
}

impl TxManagerConfig {
    /// Validates the configuration fields.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::OutOfRange`] if a field is out of range:
    /// - `num_confirmations` must be >= 1
    /// - `safe_abort_nonce_too_low_count` must be >= 1
    /// - `fee_limit_multiplier` must be >= 1
    /// - `max_priority_fee_per_gas_per_blob_lower_bound` must be >= 1
    /// - `max_priority_fee_per_gas_per_blob_upper_bound` must be >= the lower bound
    /// - `max_priority_fee_per_gas_per_blob_decay_percent` must be <= 100
    /// - `network_timeout` must be > 0
    /// - `resubmission_timeout` must be > 0
    /// - `publish_max_retries` must be >= 1
    /// - `publish_retry_delay` must be > 0
    /// - `receipt_query_interval` must be > 0
    /// - `(safe_abort_nonce_too_low_count - 1) * resubmission_timeout` must exceed
    ///   `receipt_query_interval`, so a receipt poll runs before a send aborts on
    ///   refused fee bumps
    pub fn validate(&self) -> Result<(), ConfigError> {
        macro_rules! reject_zero {
            ($($field:ident),+ $(,)?) => {$(
                if self.$field == 0 {
                    return Err(ConfigError::OutOfRange {
                        field: stringify!($field),
                        constraint: ">= 1",
                        value: "0".to_string(),
                    });
                }
            )+};
        }

        macro_rules! reject_zero_duration {
            ($($field:ident),+ $(,)?) => {$(
                if self.$field.is_zero() {
                    return Err(ConfigError::OutOfRange {
                        field: stringify!($field),
                        constraint: "> 0",
                        value: "0s".to_string(),
                    });
                }
            )+};
        }

        reject_zero!(
            num_confirmations,
            safe_abort_nonce_too_low_count,
            fee_limit_multiplier,
            publish_max_retries,
        );
        reject_zero_duration!(
            network_timeout,
            resubmission_timeout,
            publish_retry_delay,
            receipt_query_interval,
        );
        reject_zero!(max_priority_fee_per_gas_per_blob_lower_bound);
        if self.max_priority_fee_per_gas_per_blob_upper_bound
            < self.max_priority_fee_per_gas_per_blob_lower_bound
        {
            return Err(ConfigError::OutOfRange {
                field: "max_priority_fee_per_gas_per_blob_upper_bound",
                constraint: ">= max_priority_fee_per_gas_per_blob_lower_bound",
                value: self.max_priority_fee_per_gas_per_blob_upper_bound.to_string(),
            });
        }
        if self.max_priority_fee_per_gas_per_blob_decay_percent > 100 {
            return Err(ConfigError::OutOfRange {
                field: "max_priority_fee_per_gas_per_blob_decay_percent",
                constraint: "<= 100",
                value: self.max_priority_fee_per_gas_per_blob_decay_percent.to_string(),
            });
        }
        let refusals_before_abort =
            u32::try_from(self.safe_abort_nonce_too_low_count - 1).unwrap_or(u32::MAX);
        if self.resubmission_timeout.saturating_mul(refusals_before_abort)
            <= self.receipt_query_interval
        {
            return Err(ConfigError::OutOfRange {
                field: "safe_abort_nonce_too_low_count",
                constraint: "(count - 1) * resubmission_timeout > receipt_query_interval",
                value: format!(
                    "count {}, resubmission_timeout {:?}, receipt_query_interval {:?}",
                    self.safe_abort_nonce_too_low_count,
                    self.resubmission_timeout,
                    self.receipt_query_interval
                ),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    // ── GweiParser tests ───────────────────────────────────────────

    #[rstest]
    #[case::zero("0", 0)]
    #[case::one_gwei("1", 1_000_000_000)]
    #[case::one_point_zero("1.0", 1_000_000_000)]
    #[case::half_gwei("0.5", 500_000_000)]
    #[case::hundred_gwei("100", 100_000_000_000)]
    #[case::fractional("0.001", 1_000_000)]
    #[case::nine_decimals("1.123456789", 1_123_456_789)]
    fn gwei_parse_valid(#[case] gwei: &str, #[case] expected_wei: u128) {
        let result = GweiParser::parse(gwei, "test_field").unwrap();
        assert_eq!(result, expected_wei);
    }

    #[rstest]
    #[case::abc("abc")]
    #[case::spaces("  ")]
    fn gwei_parse_invalid(#[case] gwei: &str) {
        let result = GweiParser::parse(gwei, "test_field");
        let err = result.unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidGwei { field: "test_field", ref reason } if !reason.is_empty()),
            "expected InvalidGwei with non-empty reason, got: {err}"
        );
    }

    #[test]
    fn gwei_parse_negative_returns_invalid_value() {
        let result = GweiParser::parse("-1", "test_field");
        assert!(matches!(result, Err(ConfigError::InvalidValue { field: "test_field", .. })));
        let err = result.unwrap_err();
        assert!(err.to_string().contains("negative"), "error should mention negative: {err}");
    }

    // ── ConfigError display ─────────────────────────────────────────

    #[rstest]
    #[case::out_of_range(
        ConfigError::OutOfRange { field: "num_confirmations", constraint: ">= 1", value: "0".to_string() },
        "num_confirmations must be >= 1, got 0"
    )]
    #[case::invalid_value(
        ConfigError::InvalidValue { field: "fee_limit_threshold", reason: "negative values not allowed: -1".to_string() },
        "fee_limit_threshold has invalid value: negative values not allowed: -1"
    )]
    fn config_error_display(#[case] error: ConfigError, #[case] expected: &str) {
        let msg = error.to_string();
        assert!(msg.contains(expected), "expected display to contain {expected:?}, got: {msg}");
    }

    // ── Thread safety ───────────────────────────────────────────────

    #[test]
    fn tx_manager_config_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<TxManagerConfig>();
    }

    // ── Property tests ──────────────────────────────────────────────

    proptest! {
        #[test]
        fn gwei_parse_non_negative(whole in 0u64..1_000_000, frac in 0u32..1_000_000_000) {
            let gwei_str = format!("{whole}.{frac:09}");
            let result = GweiParser::parse(&gwei_str, "prop_test");
            prop_assert!(result.is_ok(), "valid decimal string should parse: {gwei_str}");
        }
    }

    // ── Default impl tests ─────────────────────────────────────────

    #[test]
    fn default_passes_validation() {
        TxManagerConfig::default().validate().expect("default config should be valid");
    }

    #[test]
    fn default_blob_bounds_are_a_hundredth_and_ten_gwei_per_blob_with_a_ninety_percent_decay() {
        let config = TxManagerConfig::default();
        assert_eq!(config.max_priority_fee_per_gas_per_blob_lower_bound, 10_000_000);
        assert_eq!(config.max_priority_fee_per_gas_per_blob_upper_bound, 10_000_000_000);
        assert_eq!(config.max_priority_fee_per_gas_per_blob_decay_percent, 90);
    }

    #[rstest]
    #[case::one_refusal(1, 48, 12, false)]
    #[case::polls_at_the_abort(3, 6, 12, false)]
    #[case::polls_before_the_abort(3, 7, 12, true)]
    fn validation_requires_a_receipt_poll_before_an_abort(
        #[case] safe_abort_nonce_too_low_count: u64,
        #[case] resubmission_secs: u64,
        #[case] receipt_query_secs: u64,
        #[case] valid: bool,
    ) {
        let config = TxManagerConfig {
            safe_abort_nonce_too_low_count,
            resubmission_timeout: Duration::from_secs(resubmission_secs),
            receipt_query_interval: Duration::from_secs(receipt_query_secs),
            ..TxManagerConfig::default()
        };
        let result = config.validate();
        assert_eq!(result.is_ok(), valid, "{result:?}");
        if let Err(err) = result {
            assert!(
                matches!(
                    err,
                    ConfigError::OutOfRange { field: "safe_abort_nonce_too_low_count", .. }
                ),
                "expected OutOfRange for safe_abort_nonce_too_low_count, got: {err}"
            );
        }
    }

    #[rstest]
    #[case::zero_lower_bound(0, 10, Some("max_priority_fee_per_gas_per_blob_lower_bound"))]
    #[case::upper_below_lower(10, 9, Some("max_priority_fee_per_gas_per_blob_upper_bound"))]
    #[case::equal_bounds(10, 10, None)]
    fn validation_checks_the_blob_bounds(
        #[case] lower_bound: u128,
        #[case] upper_bound: u128,
        #[case] rejected_field: Option<&str>,
    ) {
        let config = TxManagerConfig {
            max_priority_fee_per_gas_per_blob_lower_bound: lower_bound,
            max_priority_fee_per_gas_per_blob_upper_bound: upper_bound,
            ..TxManagerConfig::default()
        };
        match config.validate() {
            Err(ConfigError::OutOfRange { field, .. }) => assert_eq!(Some(field), rejected_field),
            result => assert!(result.is_ok() && rejected_field.is_none(), "{result:?}"),
        }
    }

    #[rstest]
    #[case::zero(0, true)]
    #[case::hundred(100, true)]
    #[case::above_hundred(101, false)]
    fn validation_caps_the_blob_decay_percent_at_a_hundred(
        #[case] decay_percent: u8,
        #[case] valid: bool,
    ) {
        let config = TxManagerConfig {
            max_priority_fee_per_gas_per_blob_decay_percent: decay_percent,
            ..TxManagerConfig::default()
        };
        match config.validate() {
            Err(ConfigError::OutOfRange { field, .. }) => {
                assert!(!valid);
                assert_eq!(field, "max_priority_fee_per_gas_per_blob_decay_percent");
            }
            result => assert!(result.is_ok() && valid, "{result:?}"),
        }
    }

    #[test]
    fn validation_rejects_zero_publish_max_retries() {
        let config = TxManagerConfig { publish_max_retries: 0, ..TxManagerConfig::default() };
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::OutOfRange { field: "publish_max_retries", .. }),
            "expected OutOfRange for publish_max_retries, got: {err}"
        );
    }

    #[test]
    fn validation_rejects_zero_publish_retry_delay() {
        let config =
            TxManagerConfig { publish_retry_delay: Duration::ZERO, ..TxManagerConfig::default() };
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::OutOfRange { field: "publish_retry_delay", .. }),
            "expected OutOfRange for publish_retry_delay, got: {err}"
        );
    }
}
