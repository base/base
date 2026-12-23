use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy_primitives::U256;

/// Conversions from wei to the floating-point units that metrics report.
#[derive(Debug, Clone, Copy)]
pub struct Wei;

impl Wei {
    /// Converts wei to ether.
    pub fn to_ether(wei: U256) -> f64 {
        f64::from(wei) / 1e18
    }

    /// Converts wei to gwei.
    pub fn to_gwei(wei: U256) -> f64 {
        f64::from(wei) / 1e9
    }
}

/// Helpers for Unix timestamps in seconds.
#[derive(Debug, Clone, Copy)]
pub struct UnixTime;

impl UnixTime {
    /// Seconds passed since `timestamp`, negative when it lies in the future.
    pub fn age_seconds(timestamp: u64) -> f64 {
        Self::now().as_secs_f64() - timestamp as f64
    }

    /// Time passed since the Unix epoch.
    pub fn now() -> Duration {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_to_ether() {
        let wei = U256::from(494_871_169_747_210_537_640u128);
        assert!((Wei::to_ether(wei) - 494.871_169_747_210_5).abs() < 1e-9);
    }

    #[test]
    fn converts_to_gwei() {
        assert_eq!(Wei::to_gwei(U256::ZERO), 0.0);
        assert_eq!(Wei::to_gwei(U256::ONE), 1e-9);
        assert_eq!(Wei::to_gwei(U256::from(1_000_000_000)), 1.0);
    }
}
