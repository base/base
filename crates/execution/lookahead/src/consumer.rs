//! Consumer interface for observing lookahead execution results.

use std::fmt;

use crate::LookaheadResult;

/// Observer invoked on the scout thread for every executed candidate transaction.
#[cfg_attr(test, mockall::automock)]
pub trait LookaheadConsumer: fmt::Debug + Send + Sync {
    /// Observes the result of a single candidate execution.
    fn on_result(&self, result: &LookaheadResult);

    /// Returns `true` when this consumer requires storage slot read/write statistics.
    fn wants_storage_slot_stats(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alloy_primitives::{Address, TxHash};

    use super::*;
    use crate::{LookaheadAccessStats, LookaheadDisposition, LookaheadTxStatus};

    #[test]
    fn consumer_trait_supports_automock() {
        let result = LookaheadResult {
            tx_hash: TxHash::ZERO,
            sender: Address::ZERO,
            nonce: 1,
            position: Some(0),
            evm_duration: Duration::from_micros(200),
            total_duration: Duration::from_micros(250),
            gas_limit: 21_000,
            gas_used: 21_000,
            cumulative_gas_used: 21_000,
            cumulative_da_bytes: 100,
            status: LookaheadTxStatus::Success,
            log_count: 0,
            access_stats: LookaheadAccessStats::default(),
            interrupted: false,
            disposition: LookaheadDisposition::Accepted,
        };

        let mut mock = MockLookaheadConsumer::new();
        mock.expect_on_result().once().withf(|seen| seen.nonce == 1).return_const(());
        mock.on_result(&result);
    }
}
