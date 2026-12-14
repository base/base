//! Backend-agnostic storage adapter trait and node retention validation.

use std::{fmt, sync::Arc, time::Duration};

use base_archive::{ArchiveError, HistoryExporter, HistoryReader, NodeState};
use base_execution_chainspec::BaseChainSpec;
use reth_prune_types::{PruneMode, PruneModes, PruneSegment};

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
