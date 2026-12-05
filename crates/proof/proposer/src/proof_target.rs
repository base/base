//! The next proposal target of a game chain.

use alloy_primitives::B256;
use base_proof_rpc::RollupProvider;
use tracing::warn;

use crate::{Metrics, error::ProposerError, proposal_intervals::Intervals};

/// The proposal that follows a game chain, as returned by
/// [`crate::IntervalResolver::next_target`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProofTarget {
    /// L2 block number the proposal claims.
    pub block: u64,
    /// Intervals of the game that ends at `block`.
    pub intervals: Intervals,
}

impl ProofTarget {
    /// Fetches the canonical output root at the target block, logging and returning `None`
    /// on failure.
    pub async fn canonical_output_root<R>(&self, rollup_client: &R) -> Option<B256>
    where
        R: RollupProvider + ?Sized,
    {
        match rollup_client.output_at_block(self.block).await {
            Ok(output) => Some(output.output_root),
            Err(e) => {
                warn!(
                    target_block = self.block,
                    error = %e,
                    "Failed to fetch canonical output root"
                );
                Metrics::errors_total(ProposerError::Rpc(e).metric_label()).increment(1);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "metrics")]
    use std::{collections::HashMap, num::NonZeroU64};

    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    #[cfg(feature = "metrics")]
    use super::*;
    #[cfg(feature = "metrics")]
    use crate::test_utils::{MockRollupClient, test_sync_status};

    #[cfg(feature = "metrics")]
    #[test]
    fn canonical_output_root_records_rpc_error_metric_on_failure() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let target = ProofTarget {
            block: 100,
            intervals: Intervals {
                block_interval: NonZeroU64::new(100).unwrap(),
                intermediate_block_interval: NonZeroU64::new(100).unwrap(),
            },
        };
        let rollup = MockRollupClient {
            sync_status: test_sync_status(100, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: Some(0),
        };

        ::metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let root = rt.block_on(target.canonical_output_root(&rollup));
            assert!(root.is_none());
        });

        let rpc_errors = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, value)| {
                (ck.kind() == MetricKind::Counter
                    && ck.key().name() == "base_proposer.errors_total"
                    && ck.key().labels().any(|l| l.key() == "error_type" && l.value() == "rpc"))
                .then_some(value)
            })
            .and_then(|value| match value {
                DebugValue::Counter(count) => Some(count),
                _ => None,
            })
            .unwrap_or(0);
        assert_eq!(rpc_errors, 1);
    }
}
