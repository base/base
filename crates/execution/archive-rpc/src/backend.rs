//! Backend-agnostic storage adapter trait and node retention validation.

use std::{fmt, sync::Arc, time::Duration};

use base_archive::{ArchiveError, HistoryBackfiller, HistoryExporter, HistoryReader, NodeState};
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
/// without dropping hot speculative reads merely because the concurrency semaphore is saturated.
pub const SPECULATIVE_QUEUE_MULTIPLIER: usize = 64;

/// Default per-execution cap on distinct state keys claimed for speculative read-ahead.
pub const DEFAULT_MAX_SPECULATIVE_KEYS: usize = 4096;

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
    /// Whether this node exports live segments to the external archive.
    pub export: bool,
    /// Blocks of local history a reader-only node must keep (and the `ArchiveExEx` prune-hold
    /// alert threshold when exporting).
    pub required_blocks: u64,
}

impl RetentionRequirements {
    /// Refuses node prune modes that drop history the archive reader or exporter requires.
    pub fn validate(
        &self,
        modes: &PruneModes,
        minimum_distance: Option<u64>,
    ) -> Result<(), ArchiveError> {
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
        if self.export {
            for (segment, mode) in segments {
                let minimum = minimum_distance.unwrap_or_else(|| segment.min_blocks()).max(1);
                let kept = match mode {
                    Some(PruneMode::Full) => "fully pruned".to_string(),
                    Some(PruneMode::Distance(distance)) if distance < minimum => {
                        format!("kept for {distance} blocks")
                    }
                    None | Some(PruneMode::Before(_) | PruneMode::Distance(_)) => continue,
                };
                return Err(ArchiveError::InvalidConfig {
                    reason: format!(
                        "{segment} is {kept}; an exporting node holds pruning at the highest \
                         archived block and needs a prune distance of at least {minimum} blocks \
                         (above 0 and reth's effective minimum for {segment}) to keep that block"
                    ),
                });
            }
            return Ok(());
        }
        let required = self.required_blocks;
        for (segment, mode) in segments {
            let kept = match mode {
                Some(PruneMode::Full) => "fully pruned".to_string(),
                Some(PruneMode::Distance(distance)) if distance <= required => {
                    format!("kept for {distance} blocks")
                }
                None | Some(PruneMode::Before(_) | PruneMode::Distance(_)) => continue,
            };
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "{segment} is {kept}; a reader-only node needs more than {required} blocks \
                     of local history, assuming an exporter keeps the archive within that many \
                     blocks of the head"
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

    /// Stable `ExEx` identifier for this backend's prune-hold `ExEx`.
    fn exex_id(&self) -> &'static str {
        "external-archive"
    }

    /// Local retention requirements and `ExEx` prune-hold alert threshold.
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

    /// Builds the optional live [`HistoryExporter`] when live export is enabled.
    fn build_exporter(
        &self,
        chain_spec: Arc<BaseChainSpec>,
    ) -> eyre::Result<Option<Box<dyn HistoryExporter>>>;

    /// Rejects flags that only apply to live export when running offline `archive-backfill`.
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
    fn retention_validation_enforces_reader_and_exporter_floors() {
        let reader_req = RetentionRequirements { export: false, required_blocks: 96 };
        let tight = PruneModes { receipts: Some(PruneMode::Distance(96)), ..Default::default() };
        assert!(reader_req.validate(&tight, None).is_err(), "distance <= 96 rejected");
        let safe = PruneModes { receipts: Some(PruneMode::Distance(97)), ..Default::default() };
        assert!(reader_req.validate(&safe, None).is_ok(), "distance > 96 accepted");

        let mut filtered = PruneModes::default();
        filtered
            .receipts_log_filter
            .0
            .insert(alloy_primitives::Address::ZERO, PruneMode::Distance(1_000));
        assert!(
            reader_req.validate(&filtered, None).is_err(),
            "reader-only node rejects --prune.receiptslogfilter"
        );

        let export_req = RetentionRequirements { export: true, required_blocks: 96 };
        let full = PruneModes { account_history: Some(PruneMode::Full), ..Default::default() };
        assert!(export_req.validate(&full, None).is_err(), "full prune rejected");
        let small = PruneModes { receipts: Some(PruneMode::Distance(16)), ..Default::default() };
        assert!(export_req.validate(&small, Some(16)).is_ok(), "respects min distance");
    }
}
