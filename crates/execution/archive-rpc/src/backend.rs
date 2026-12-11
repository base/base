//! Backend-agnostic storage adapter trait and node retention validation.

use std::{fmt, sync::Arc, time::Duration};

use base_archive::{ArchiveError, HistoryBackfiller, HistoryReader, NodeState};
use base_execution_chainspec::BaseChainSpec;
use reth_prune_types::{PruneMode, PruneModes, PruneSegment};

/// Default whole-execution time budget for `eth_call` and `eth_simulateV1` over archived state.
pub const DEFAULT_CALL_BUDGET: Duration = Duration::from_secs(5);

/// Default whole-execution time budget for `trace_*`, `debug_trace*`, and `eth_callMany`.
pub const DEFAULT_TRACE_BUDGET: Duration = Duration::from_secs(10);

/// Whole-execution time budgets for pruned-history EVM calls and traces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionBudgets {
    /// Budget for `eth_call` and `eth_simulateV1`.
    pub call: Duration,
    /// Budget for `trace_*`, `debug_trace*`, and `eth_callMany`.
    pub trace: Duration,
}

impl Default for ExecutionBudgets {
    fn default() -> Self {
        Self { call: DEFAULT_CALL_BUDGET, trace: DEFAULT_TRACE_BUDGET }
    }
}

/// Default node-wide cap on speculative archive reads in flight.
pub const DEFAULT_SPECULATIVE_READS: usize = 32;

/// Default maximum speculative passes per execution.
pub const DEFAULT_SPECULATIVE_PASSES: usize = 4;

/// Ratio of node-wide queued speculative read tasks to concurrent store read permits.
///
/// Bounding the queue separately from concurrency prevents unbounded task spawning under load
/// (`32 * 256 = 8192` node-wide tasks at default reads) without dropping hot Pass-1 reads on a
/// dense cold block or stalling on a drain-to-zero barrier.
pub const SPECULATIVE_QUEUE_MULTIPLIER: usize = 256;

/// Default per-execution cap on distinct un-prefetched state keys claimed for speculative
/// read-ahead (~2 MB worst case per active runner, large enough to cover dense 30M+ gas blocks).
pub const DEFAULT_MAX_SPECULATIVE_KEYS: usize = 32_768;

/// Speculative read-ahead configuration for historical EVM executions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeculationConfig {
    /// Maximum speculative passes per execution; `0` disables speculation.
    pub passes: usize,
    /// Node-wide cap on concurrent speculative reads and runners; `0` disables speculation.
    pub reads: usize,
}

impl Default for SpeculationConfig {
    fn default() -> Self {
        Self { passes: DEFAULT_SPECULATIVE_PASSES, reads: DEFAULT_SPECULATIVE_READS }
    }
}

impl SpeculationConfig {
    /// Returns the effective pass cap (`0` if `reads == 0`).
    pub const fn active_passes(&self) -> usize {
        if self.reads == 0 { 0 } else { self.passes }
    }

    /// Returns the node-wide cap on queued and running speculative read tasks.
    pub const fn queue_capacity(&self) -> usize {
        self.reads.saturating_mul(SPECULATIVE_QUEUE_MULTIPLIER)
    }
}

/// Local node retention requirements imposed by an external archive backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionRequirements {
    /// Blocks of local history a reader node must keep to cover finality and writer lag.
    pub required_blocks: u64,
}

impl RetentionRequirements {
    /// Refuses node prune modes that drop history the archive reader requires, comparing
    /// `PruneMode::Before(block)` against the node's current canonical `head`.
    ///
    /// `PruneSegment::SenderRecovery` is intentionally omitted because readers never need local
    /// sender-recovery tables (and archive exporters recover senders from transaction signatures
    /// when local sender tables are pruned).
    pub fn validate(&self, modes: &PruneModes, head: u64) -> Result<(), ArchiveError> {
        if !modes.receipts_log_filter.is_empty() {
            return Err(ArchiveError::InvalidConfig {
                reason: "receipts are pruned by a contract-log filter \
                         (--prune.receiptslogfilter); archive nodes need un-filtered local \
                         receipts because ContractLogs pruning is not tracked by retention routing"
                    .to_string(),
            });
        }
        let segments = [
            (PruneSegment::AccountHistory, modes.account_history),
            (PruneSegment::StorageHistory, modes.storage_history),
            (PruneSegment::Bodies, modes.bodies_history),
            (PruneSegment::Receipts, modes.receipts),
            (PruneSegment::TransactionLookup, modes.transaction_lookup),
        ];
        let required = self.required_blocks;
        for (segment, mode) in segments {
            let kept = match mode {
                Some(PruneMode::Full) => "fully pruned".to_string(),
                Some(PruneMode::Distance(distance)) if distance <= required => {
                    format!("kept for {distance} blocks")
                }
                Some(PruneMode::Before(block))
                    if block > 0 && head.saturating_sub(block) <= required =>
                {
                    format!("pruned before block {block} (at head {head})")
                }
                None | Some(PruneMode::Before(_) | PruneMode::Distance(_)) => continue,
            };
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "{segment} is {kept}; an archive reader node needs more than {required} \
                     blocks of local history, assuming the standalone writer keeps the archive \
                     within that many blocks of the head"
                ),
            });
        }
        Ok(())
    }
}

/// Pluggable external archive storage backend (such as Exoware KV/range or R2 + `SlateDB`).
pub trait ArchiveBackend: Send + Sync + fmt::Debug + 'static {
    /// Short backend name for logs (for example `"exoware"`).
    fn name(&self) -> &'static str;

    /// Local retention requirements for reader nodes.
    fn retention(&self) -> RetentionRequirements;

    /// Whole-execution budgets for historical `eth_call` / `eth_simulateV1` and tracing RPCs.
    fn execution_budgets(&self) -> ExecutionBudgets {
        ExecutionBudgets::default()
    }

    /// Speculative read-ahead configuration for historical EVM executions.
    fn speculation(&self) -> SpeculationConfig {
        SpeculationConfig::default()
    }

    /// Builds the verified [`HistoryReader`] connected to this backend.
    fn build_reader(
        &self,
        node: Arc<dyn NodeState>,
        chain_spec: Arc<BaseChainSpec>,
        retry_after: Duration,
    ) -> eyre::Result<Arc<dyn HistoryReader>>;

    /// Rejects flags that only apply to live reader nodes when running offline `archive-backfill`.
    fn validate_backfill(&self) -> Result<(), String> {
        Ok(())
    }

    /// Builds an offline [`HistoryBackfiller`] for `archive-backfill`, or `None` when this
    /// backend does not support offline backfill.
    fn build_backfiller(
        &self,
        _chain_spec: Arc<BaseChainSpec>,
    ) -> eyre::Result<Option<Box<dyn HistoryBackfiller>>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_validation_enforces_reader_floor_and_rejects_log_filter() {
        let reader_req = RetentionRequirements { required_blocks: 96 };
        let tight = PruneModes { receipts: Some(PruneMode::Distance(96)), ..Default::default() };
        assert!(reader_req.validate(&tight, 1_000).is_err(), "distance <= 96 rejected");
        let full = PruneModes { account_history: Some(PruneMode::Full), ..Default::default() };
        assert!(reader_req.validate(&full, 1_000).is_err(), "full prune rejected");
        let safe = PruneModes { receipts: Some(PruneMode::Distance(97)), ..Default::default() };
        assert!(reader_req.validate(&safe, 1_000).is_ok(), "distance > 96 accepted");

        let before_near_tip =
            PruneModes { receipts: Some(PruneMode::Before(904)), ..Default::default() };
        assert!(
            reader_req.validate(&before_near_tip, 1_000).is_err(),
            "Before(n) within required_blocks of head rejected"
        );
        let before_past_tip =
            PruneModes { receipts: Some(PruneMode::Before(2_000)), ..Default::default() };
        assert!(
            reader_req.validate(&before_past_tip, 1_000).is_err(),
            "Before(n) beyond head rejected"
        );
        let before_safe =
            PruneModes { receipts: Some(PruneMode::Before(903)), ..Default::default() };
        assert!(
            reader_req.validate(&before_safe, 1_000).is_ok(),
            "Before(n) strictly older than head - required_blocks accepted"
        );
        let before_zero = PruneModes { receipts: Some(PruneMode::Before(0)), ..Default::default() };
        assert!(reader_req.validate(&before_zero, 0).is_ok(), "Before(0) is a no-op");

        let mut filtered = PruneModes::default();
        filtered
            .receipts_log_filter
            .0
            .insert(alloy_primitives::Address::ZERO, PruneMode::Distance(1_000));
        assert!(
            reader_req.validate(&filtered, 1_000).is_err(),
            "archive reader node rejects --prune.receiptslogfilter"
        );
    }
}
