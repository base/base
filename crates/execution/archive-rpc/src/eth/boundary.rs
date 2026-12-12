//! Single conversion boundary from archive errors to JSON-RPC errors, prune-error
//! classification, fail-closed transaction-hash lookup policy, and `eth_feeHistory` limits.

use alloy_eips::BlockNumberOrTag;
use alloy_rpc_types_eth::error::EthRpcErrorCode;
use base_archive::{ArchiveDomain, ArchiveError, HashLookup};
use base_common_rpc_types::BaseLogResponse;
use jsonrpsee::{
    core::RpcResult,
    types::{ErrorObjectOwned, error::INVALID_PARAMS_CODE},
};
use reth_rpc_eth_types::{EthApiError, gas_oracle::GasPriceOracleConfig};
use reth_storage_api::errors::provider::ProviderError;

use crate::{AnswerNeeds, ArchiveProvider, LocalRetention, RetentionCache};

/// Single conversion boundary from archive errors to JSON-RPC errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveRpcBoundary;

impl ArchiveRpcBoundary {
    /// Message prefix for EIP-4444 archive errors.
    pub const PRUNED: &'static str = "pruned history unavailable";

    /// Converts an archive error: limit violations map to invalid params; all other failures map
    /// to EIP-4444 (`4444`).
    pub fn error(err: ArchiveError) -> ErrorObjectOwned {
        match err {
            ArchiveError::LimitExceeded { .. } => {
                ErrorObjectOwned::owned(INVALID_PARAMS_CODE, err.to_string(), None::<()>)
            }
            err => ErrorObjectOwned::owned(
                EthRpcErrorCode::PrunedHistory.code(),
                format!("{}: {err}", Self::PRUNED),
                None::<()>,
            ),
        }
    }

    /// Renders reth's `QueryExceedsMaxResults` error.
    pub fn too_many_logs(max: usize, from: u64, to: u64) -> ErrorObjectOwned {
        ErrorObjectOwned::owned(
            INVALID_PARAMS_CODE,
            format!("query exceeds max results {max}, retry with the range {from}-{to}"),
            None::<()>,
        )
    }

    /// Renders reth's `QueryExceedsMaxBlocks` error.
    pub fn too_many_blocks(max: u64) -> ErrorObjectOwned {
        ErrorObjectOwned::owned(
            INVALID_PARAMS_CODE,
            format!("query exceeds max block range {max}"),
            None::<()>,
        )
    }

    /// Enforces `--rpc.max-logs-per-response` on a combined multi-block log result.
    pub fn check_max_logs(
        max: Option<usize>,
        logs: &[BaseLogResponse],
        from: u64,
        to: u64,
    ) -> RpcResult<()> {
        let Some(max) = max else { return Ok(()) };
        if from == to || logs.len() <= max {
            return Ok(());
        }
        Err(Self::crossed_max_logs(max, from, logs[max].inner.block_number.unwrap_or(from)))
    }

    /// Renders reth's max-logs error when `crossing` is the first block past `max`.
    pub fn crossed_max_logs(max: usize, from: u64, crossing: u64) -> ErrorObjectOwned {
        let retry_to = if crossing == from { from } else { crossing - 1 };
        Self::too_many_logs(max, from, retry_to)
    }

    /// Extracts the suggested upper block from reth's max-results error message.
    pub fn retry_to(err: &ErrorObjectOwned) -> Option<u64> {
        if err.code() != INVALID_PARAMS_CODE
            || !err.message().starts_with("query exceeds max results")
        {
            return None;
        }
        err.message().rsplit('-').next()?.parse().ok()
    }

    /// Whether `err` is an EIP-4444 pruned-history error.
    pub fn is_pruned(err: &ErrorObjectOwned) -> bool {
        err.code() == EthRpcErrorCode::PrunedHistory.code()
    }

    /// Whether a non-4444, non-invalid-params local error for block `number` raced the pruner,
    /// confirmed by a fresh retention read.
    pub fn raced_prune(
        err: &ErrorObjectOwned,
        number: u64,
        needs: AnswerNeeds,
        retention: &RetentionCache,
        read: impl FnOnce() -> LocalRetention,
    ) -> bool {
        !Self::is_pruned(err)
            && err.code() != INVALID_PARAMS_CODE
            && retention.refresh(read).incomplete(number, needs)
    }

    /// Whether the node refused a state read at `number` because local state history is pruned.
    pub fn is_state_pruned(err: &ErrorObjectOwned, number: u64) -> bool {
        let expected =
            ErrorObjectOwned::from(EthApiError::from(ProviderError::StateAtBlockPruned(number)));
        (err.code() == expected.code() && err.message() == expected.message())
            || Self::is_insufficient_changesets(err)
    }

    /// Whether `err` is reth's degenerate `InsufficientChangesets` internal error.
    pub fn is_insufficient_changesets(err: &ErrorObjectOwned) -> bool {
        err.code() == jsonrpsee::types::error::INTERNAL_ERROR_CODE
            && err.message().starts_with("insufficient changesets to revert to block #")
    }

    /// Selects the response for a hash-addressed lookup after a local miss.
    ///
    /// Both policies fail closed with EIP-4444 on unresolved archive failures. When `policy` is
    /// [`HashLookupPolicy::LocallyIndexed`], an archive miss also fails closed with EIP-4444
    /// because the local node already confirmed the transaction exists.
    pub fn by_hash<T>(
        local: RpcResult<Option<T>>,
        archived: HashLookup<T>,
        policy: HashLookupPolicy,
    ) -> RpcResult<Option<T>> {
        match archived {
            HashLookup::Found(found) => Ok(Some(found)),
            HashLookup::Miss => match policy {
                HashLookupPolicy::LocallyIndexed => Err(Self::error(ArchiveError::unavailable(
                    ArchiveDomain::TxHash,
                    "transaction is indexed locally but absent from the archive",
                ))),
                HashLookupPolicy::LookupPruned => local,
            },
            HashLookup::Unresolved(err) | HashLookup::Failed(err) => Err(Self::error(err)),
        }
    }
}

/// Local certainty when routing a transaction-hash miss to the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashLookupPolicy {
    /// Local lookup is pruned: archive misses keep local `null`, while unresolved failures fail
    /// closed with EIP-4444.
    LookupPruned,
    /// Local index confirms the hash exists: archive misses and unresolved failures fail closed
    /// with EIP-4444.
    LocallyIndexed,
}

/// Node-configured limits for `eth_feeHistory` with reward percentiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeHistoryLimits {
    /// Maximum block count when `reward_percentiles` is requested
    /// (`GasPriceOracleConfig::max_block_history`).
    pub max_block_history: u64,
    /// Maximum number of reward percentiles
    /// (`GasPriceOracleConfig::max_reward_percentile_count`).
    pub max_reward_percentile_count: u64,
}

impl Default for FeeHistoryLimits {
    fn default() -> Self {
        let config = GasPriceOracleConfig::default();
        Self {
            max_block_history: config.max_block_history,
            max_reward_percentile_count: config.max_reward_percentile_count,
        }
    }
}

impl FeeHistoryLimits {
    /// Whether `percentiles` satisfies reth's count, `[0, 100]` range, and monotonic-order rules.
    pub fn validate_percentiles(&self, percentiles: &[f64]) -> bool {
        percentiles.len() as u64 <= self.max_reward_percentile_count
            && !percentiles.iter().any(|p| !(0.0..=100.0).contains(p))
            && !percentiles.windows(2).any(|w| w[0] > w[1])
    }

    /// Validates `eth_feeHistory` reward parameters against `provider` and returns the capped
    /// inclusive block range `(start, end, effective_count)`, matching reth's `EthFees::fee_history`.
    ///
    /// Returns `None` when `block_count` is zero, `percentiles` are invalid, `newest_block` lies
    /// beyond head, or `newest_block` does not resolve locally so the caller keeps reth's error.
    pub fn resolve_range<P: ArchiveProvider>(
        &self,
        block_count: u64,
        newest_block: BlockNumberOrTag,
        percentiles: &[f64],
        provider: &P,
    ) -> Option<(u64, u64, u64)> {
        if block_count == 0 || !self.validate_percentiles(percentiles) {
            return None;
        }
        let capped_count = block_count.min(self.max_block_history);
        if capped_count == 0 {
            return None;
        }
        let newest =
            if newest_block.is_pending() { BlockNumberOrTag::Latest } else { newest_block };
        if let BlockNumberOrTag::Number(requested) = newest {
            let best = provider.best_block_number().ok()?;
            if requested > best {
                return None;
            }
        }
        let end = provider.block_number_for_id(newest.into()).ok()??;
        let effective_count = capped_count.min(end.saturating_add(1));
        let start = end.saturating_sub(effective_count - 1);
        Some((start, end, effective_count))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_consensus::Header;
    use base_common_consensus::BaseBlock;
    use base_execution_chainspec::BaseChainSpec;
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use reth_primitives_traits::RecoveredBlock;
    use reth_provider::{
        BlockWriter, providers::BlockchainProvider,
        test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_rpc::eth::filter::EthFilterError;
    use reth_storage_api::{BlockNumReader, DBProvider, DatabaseProviderFactory};

    use super::*;
    use crate::RetentionCache;

    struct RacingNode {
        retention: Mutex<LocalRetention>,
        pruned: LocalRetention,
        failed: AtomicBool,
        retention_reads: AtomicUsize,
    }

    impl RacingNode {
        fn new(before: LocalRetention, pruned: LocalRetention) -> Self {
            Self {
                retention: Mutex::new(before),
                pruned,
                failed: AtomicBool::new(false),
                retention_reads: AtomicUsize::new(0),
            }
        }

        fn read_block(&self) -> RpcResult<Option<u64>> {
            if self.failed.swap(true, Ordering::SeqCst) {
                return Ok(Some(1));
            }
            *self.retention.lock().unwrap() = self.pruned;
            Err(ErrorObjectOwned::owned(
                jsonrpsee::types::error::INTERNAL_ERROR_CODE,
                "No such file or directory (os error 2)",
                None::<()>,
            ))
        }

        fn read_retention(&self) -> LocalRetention {
            self.retention_reads.fetch_add(1, Ordering::SeqCst);
            *self.retention.lock().unwrap()
        }

        fn reads(&self) -> usize {
            self.retention_reads.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn raced_prune_classification_bypasses_warm_cache() {
        let before = LocalRetention::default();
        let pruned = LocalRetention { earliest_body: 5, receipts_pruned: Some(4), ..before };
        let cache = RetentionCache::new(Duration::from_secs(3600));
        let node = RacingNode::new(before, pruned);
        assert_eq!(cache.get(|| node.read_retention()), before);

        let err = node.read_block().unwrap_err();
        assert!(ArchiveRpcBoundary::raced_prune(&err, 1, AnswerNeeds::Body, &cache, || {
            node.read_retention()
        }));
        assert_eq!(node.reads(), 2);
        assert!(ArchiveRpcBoundary::raced_prune(&err, 4, AnswerNeeds::Deposits, &cache, || {
            node.read_retention()
        }));
        assert!(!ArchiveRpcBoundary::raced_prune(&err, 7, AnswerNeeds::Deposits, &cache, || {
            node.read_retention()
        }));

        let refused = ArchiveRpcBoundary::error(ArchiveError::Pruned { block: 1, earliest: 8 });
        let invalid =
            ErrorObjectOwned::owned(INVALID_PARAMS_CODE, "invalid block range params", None::<()>);
        assert!(!ArchiveRpcBoundary::raced_prune(&refused, 1, AnswerNeeds::Body, &cache, || {
            node.read_retention()
        }));
        assert!(!ArchiveRpcBoundary::raced_prune(&invalid, 1, AnswerNeeds::Body, &cache, || {
            node.read_retention()
        }));
        assert_eq!(node.reads(), 4, "4444 and invalid params do not read retention");
    }

    #[test]
    fn boundary_error_mapping_and_reth_log_limit_parity() {
        let pruned = ArchiveRpcBoundary::error(ArchiveError::Pruned { block: 1, earliest: 8 });
        assert!(ArchiveRpcBoundary::is_pruned(&pruned));
        assert_eq!(pruned.code(), 4444);
        assert!(pruned.data().is_none());

        let limit = ArchiveRpcBoundary::error(ArchiveError::LimitExceeded { reason: "x".into() });
        assert_eq!(limit.code(), INVALID_PARAMS_CODE);

        let local: RpcResult<Option<u64>> = Ok(None);
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Found(7),
                HashLookupPolicy::LookupPruned
            )
            .unwrap(),
            Some(7)
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Miss,
                HashLookupPolicy::LookupPruned
            )
            .unwrap(),
            None
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Unresolved(ArchiveError::store("range", "down")),
                HashLookupPolicy::LookupPruned
            )
            .unwrap_err()
            .code(),
            4444,
            "pruned local lookup must fail closed with 4444 on unresolved failure"
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Miss,
                HashLookupPolicy::LocallyIndexed
            )
            .unwrap_err()
            .code(),
            4444,
            "locally indexed transaction missing from archive must fail closed with 4444"
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local.clone(),
                HashLookup::Unresolved(ArchiveError::store("range", "down")),
                HashLookupPolicy::LocallyIndexed
            )
            .unwrap_err()
            .code(),
            4444,
            "locally indexed transaction must fail closed with 4444 on unresolved failure"
        );
        assert_eq!(
            ArchiveRpcBoundary::by_hash(
                local,
                HashLookup::Failed(ArchiveError::store("get", "down")),
                HashLookupPolicy::LookupPruned
            )
            .unwrap_err()
            .code(),
            4444
        );

        let log = |block: u64| BaseLogResponse {
            inner: alloy_rpc_types_eth::Log { block_number: Some(block), ..Default::default() },
            block_timestamp_ms: None,
        };
        let logs = vec![log(3), log(3), log(5), log(9)];
        for (max, from, crossing, retry_to) in
            [(2, 1, 5, 4), (1, 3, 3, 3), (0, 1, 3, 2), (3, 1, 9, 8)]
        {
            let reth = ErrorObjectOwned::from(EthFilterError::QueryExceedsMaxResults {
                max_logs: max,
                from_block: from,
                to_block: retry_to,
            });
            let checked =
                ArchiveRpcBoundary::check_max_logs(Some(max), &logs, from, 10).unwrap_err();
            let early = ArchiveRpcBoundary::crossed_max_logs(max, from, crossing);
            assert_eq!((checked.code(), checked.message()), (reth.code(), reth.message()));
            assert_eq!((early.code(), early.message()), (reth.code(), reth.message()));
            assert_eq!(ArchiveRpcBoundary::retry_to(&reth), Some(retry_to));
        }
        assert!(ArchiveRpcBoundary::check_max_logs(Some(1), &logs[..2], 3, 3).is_ok());

        let degenerate =
            ErrorObjectOwned::from(EthApiError::from(ProviderError::InsufficientChangesets {
                requested: 5,
                available: 0..=0,
            }));
        assert!(ArchiveRpcBoundary::is_state_pruned(&degenerate, 5));
        let refusal =
            ErrorObjectOwned::from(EthApiError::from(ProviderError::StateAtBlockPruned(7)));
        assert!(ArchiveRpcBoundary::is_state_pruned(&refusal, 7));
        assert!(!ArchiveRpcBoundary::is_state_pruned(&refusal, 8));
    }

    #[test]
    fn fee_history_limits_validate_cap_and_floor_routing() {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory =
            create_test_provider_factory_with_node_types::<BaseNode>(Arc::clone(&chain_spec));
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        // Insert canonical blocks 1..=10 so block_number_for_id resolves up to head 10.
        {
            let rw = factory.database_provider_rw().expect("rw");
            let mut parent = chain_spec.genesis_hash();
            for number in 1..=10u64 {
                let header = Header { number, parent_hash: parent, ..Default::default() };
                let hash = header.hash_slow();
                let block = RecoveredBlock::new_unhashed(
                    BaseBlock { header, body: Default::default() },
                    Vec::new(),
                );
                rw.insert_block(&block).expect("insert block");
                parent = hash;
            }
            rw.commit().expect("commit");
        }
        let provider = BlockchainProvider::new(factory).expect("provider");
        assert_eq!(provider.best_block_number().expect("best"), 10);

        let limits = FeeHistoryLimits { max_block_history: 4, max_reward_percentile_count: 3 };

        // Caps block_count at max_block_history (4), even when caller asks for 10 blocks.
        assert_eq!(
            limits.resolve_range(10, BlockNumberOrTag::Number(10), &[10.0, 50.0, 90.0], &provider),
            Some((7, 10, 4)),
            "block count must be capped at max_block_history"
        );
        // Clamps to genesis when end + 1 < capped block_count.
        assert_eq!(
            limits.resolve_range(10, BlockNumberOrTag::Number(1), &[50.0], &provider),
            Some((0, 1, 2)),
            "range near genesis must clamp at block 0"
        );
        // Pending resolves as Latest (10).
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Pending, &[50.0], &provider),
            Some((9, 10, 2)),
            "pending tag must resolve to latest"
        );
        // Rejects zero count, invalid/unsorted/NaN/excess percentiles, and beyond-head blocks.
        assert_eq!(limits.resolve_range(0, BlockNumberOrTag::Number(5), &[50.0], &provider), None);
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(5), &[90.0, 10.0], &provider),
            None,
            "unsorted percentiles must be rejected"
        );
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(5), &[-1.0], &provider),
            None,
            "negative percentile must be rejected"
        );
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(5), &[101.0], &provider),
            None,
            "percentile > 100 must be rejected"
        );
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(5), &[f64::NAN], &provider),
            None,
            "NaN percentile must be rejected"
        );
        assert_eq!(
            limits.resolve_range(
                2,
                BlockNumberOrTag::Number(5),
                &[10.0, 20.0, 30.0, 40.0],
                &provider
            ),
            None,
            "exceeding max_reward_percentile_count must be rejected"
        );
        assert_eq!(
            limits.resolve_range(2, BlockNumberOrTag::Number(11), &[50.0], &provider),
            None,
            "beyond-head block must be rejected"
        );
    }
}
