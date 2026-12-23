//! Shared parsing and validation helpers for [`TestConfig`](super::TestConfig) and
//! [`LoadConfig`](crate::LoadConfig), so each check has one implementation whichever
//! config runs it.

use std::time::Duration;

use alloy_primitives::{Address, U256};
use url::Url;

use crate::utils::{BaselineError, Result};

/// Returns `value`, or an error naming the missing `label` address.
pub(crate) fn require_address(value: Option<Address>, label: &str) -> Result<Address> {
    value.ok_or_else(|| {
        BaselineError::Config(format!(
            "{label} is required (set deploy_devnet_swap_harness for fresh-devnet auto-deploy)"
        ))
    })
}

/// Checks a swap amount range is ordered and fits the `u128` swap call arguments.
pub(super) fn validate_swap_amounts(min: U256, max: U256, tx_type: &str) -> Result<()> {
    if min > max {
        return Err(BaselineError::Config(format!(
            "{tx_type} min_amount ({min}) exceeds max_amount ({max})"
        )));
    }
    let u128_max = U256::from(u128::MAX);
    if min > u128_max {
        return Err(BaselineError::Config(format!(
            "{tx_type} min_amount ({min}) exceeds u128::MAX — swap calls require u128 amounts"
        )));
    }
    if max > u128_max {
        return Err(BaselineError::Config(format!(
            "{tx_type} max_amount ({max}) exceeds u128::MAX — swap calls require u128 amounts"
        )));
    }
    Ok(())
}

/// Rejects a zero `value` for the required setting `field`.
pub(crate) fn ensure_nonzero<T: Default + PartialEq>(value: T, field: &str) -> Result<()> {
    if value == T::default() {
        return Err(BaselineError::Config(format!("{field} must be > 0")));
    }
    Ok(())
}

/// Rejects the optional setting `field` when it is set to zero.
pub(crate) fn ensure_nonzero_when_set<T: Default + PartialEq>(
    value: Option<T>,
    field: &str,
) -> Result<()> {
    if value.is_some_and(|value| value == T::default()) {
        return Err(BaselineError::Config(format!("{field} must be > 0 when set")));
    }
    Ok(())
}

/// Rejects a fraction `field` outside `0.0..=1.0`.
pub(crate) fn ensure_ratio(value: f64, field: &str) -> Result<()> {
    if !(0.0..=1.0).contains(&value) {
        return Err(BaselineError::Config(format!("{field} must be between 0.0 and 1.0")));
    }
    Ok(())
}

/// Validates the JSON-RPC endpoints: at least one submission endpoint, all over HTTP(S).
pub(crate) fn validate_rpc_urls(
    submission: &[Url],
    query: Option<&Url>,
    txpool: &[Url],
) -> Result<()> {
    if submission.is_empty() {
        return Err(BaselineError::Config("transaction_submission_rpcs must not be empty".into()));
    }
    let urls = submission
        .iter()
        .map(|url| (url, "transaction_submission_rpcs"))
        .chain(query.map(|url| (url, "query_rpc")))
        .chain(txpool.iter().map(|url| (url, "txpool_nodes")));
    for (url, field) in urls {
        match url.scheme() {
            "http" | "https" => {}
            "ws" => {
                return Err(BaselineError::Config(format!(
                    "{field} uses 'ws://' scheme but requires 'http://' for JSON-RPC requests"
                )));
            }
            "wss" => {
                return Err(BaselineError::Config(format!(
                    "{field} uses 'wss://' scheme but requires 'https://' for JSON-RPC requests"
                )));
            }
            scheme => {
                return Err(BaselineError::Config(format!(
                    "{field} has invalid scheme '{scheme}', expected 'http://' or 'https://'"
                )));
            }
        }
    }
    Ok(())
}

/// Validates the run duration and submission cadence settings.
pub(crate) fn validate_timing(
    block_time: Duration,
    steady_submission_interval: Option<Duration>,
    target_gps: Option<u64>,
    duration: Option<Duration>,
) -> Result<()> {
    if duration == Some(Duration::ZERO) {
        return Err(BaselineError::Config("duration must be > 0 (or omit for continuous)".into()));
    }
    ensure_nonzero(block_time, "block_time")?;
    if let Some(interval) = steady_submission_interval {
        ensure_nonzero(interval, "steady_submission_interval")?;
        if target_gps.is_none() {
            return Err(BaselineError::Config(
                "steady_submission_interval requires target_gps".into(),
            ));
        }
    }
    Ok(())
}
