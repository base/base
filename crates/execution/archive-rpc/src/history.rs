//! Backend-agnostic [`PrunedHistory`] implementation bridging reth's `eth_call`, `eth_callMany`,
//! `eth_simulateV1`, `trace_*`, and `debug_trace*` execution paths to any [`HistoryReader`].

use std::{
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use base_archive::{ArchiveDomain, ArchiveError, ArchiveStateSession, HashLookup, HistoryReader};
use base_common_consensus::BaseBlock;
use base_execution_rpc::{
    ExecutionKind, PrunedHistory, PrunedHistoryError, PrunedState, TransactionLocation,
};
use futures::future::BoxFuture;
use reth_primitives_traits::RecoveredBlock;
use tracing::debug;

use crate::{
    ArchiveConverter, ArchiveExecutor, ArchiveProvider, ArchiveStateProvider, ExecutionBudgets,
    ExecutionFailure, HashMiss, LocalRetention, NegativeTxCache, RetentionCache,
};

/// Records verification-fault and backend session metrics if an execution's `conclude` future is
/// dropped before completing (for example on deadline timeout or client disconnect).
#[derive(Debug)]
pub struct ExecutionCleanup {
    /// Pinned backend state session.
    pub session: Arc<dyn ArchiveStateSession>,
    /// Shared execution failure slot.
    pub failure: ExecutionFailure,
    /// Set once [`ArchiveStateSession::conclude`] has recorded metrics on the normal path.
    pub recorded: bool,
}

impl Drop for ExecutionCleanup {
    fn drop(&mut self) {
        if !self.recorded {
            self.session.record_aborted(self.failure.get().as_ref());
        }
    }
}

/// Serves pruned state, bodies, and transaction locations from any [`HistoryReader`].
pub struct ArchiveHistory<P> {
    /// Verified archive reader.
    pub archive: Arc<dyn HistoryReader>,
    /// Node provider.
    pub provider: P,
    /// Block recovery converter.
    pub converter: ArchiveConverter,
    /// Cached local retention boundaries.
    pub retention: RetentionCache,
    /// Dedicated runtime for synchronous EVM reads.
    pub executor: Arc<ArchiveExecutor>,
    /// Whole-execution budgets for historical calls and traces.
    pub budgets: ExecutionBudgets,
    /// Shared short-TTL negative cache for unknown tx hashes when local lookup is pruned.
    pub negative_tx_hashes: Arc<NegativeTxCache>,
}

impl<P> fmt::Debug for ArchiveHistory<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveHistory").field("budgets", &self.budgets).finish_non_exhaustive()
    }
}

impl<P: ArchiveProvider> ArchiveHistory<P> {
    /// Returns the execution budget for `kind`.
    pub const fn budget(&self, kind: ExecutionKind) -> Duration {
        match kind {
            ExecutionKind::Call => self.budgets.call,
            ExecutionKind::Trace => self.budgets.trace,
        }
    }

    /// Returns true if `pruned` holds against cached or freshly refreshed local retention.
    pub fn pruned_now(&self, pruned: impl Fn(&LocalRetention) -> bool) -> bool {
        let read = || LocalRetention::read(&self.provider);
        pruned(&self.retention.get(read)) || pruned(&self.retention.refresh(read))
    }

    /// Bounds `fut` by `deadline`, mapping timeout to a store error naming `budget`.
    pub async fn until<T>(
        budget: Duration,
        deadline: Instant,
        fut: impl Future<Output = Result<T, ArchiveError>>,
    ) -> Result<T, ArchiveError> {
        tokio::time::timeout_at(deadline.into(), fut).await.map_err(|_| {
            ArchiveError::store("request", format!("execution budget of {budget:?} exceeded"))
        })?
    }

    /// Loads and verifies archived block `number`, checking its hash equals `hash`.
    pub async fn archived_block(
        &self,
        number: u64,
        hash: B256,
    ) -> Result<Arc<RecoveredBlock<BaseBlock>>, ArchiveError> {
        let block =
            self.archive.block(number).await.map(|block| self.converter.prepare(block).block)?;
        if block.hash() != hash {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::BlockHash,
                format!("archived block {number} has hash {}, the node has {hash}", block.hash()),
            ));
        }
        Ok(Arc::new(block))
    }

    /// Locates transaction `hash` in the archive and verifies the transaction at that index.
    pub async fn archived_location(&self, hash: B256) -> HashLookup<TransactionLocation> {
        if self.negative_tx_hashes.contains(hash) {
            return HashLookup::Miss;
        }
        let lookup = self.archive.transaction_location(hash).await;
        if matches!(lookup, HashLookup::Miss) {
            self.negative_tx_hashes.record(hash);
        }
        lookup
    }
}

impl<P: ArchiveProvider> PrunedHistory<BaseBlock> for ArchiveHistory<P> {
    fn state_at(
        &self,
        number: u64,
        hash: B256,
        kind: ExecutionKind,
        started: Instant,
    ) -> BoxFuture<'_, Result<PrunedState, PrunedHistoryError>> {
        Box::pin(async move {
            debug!(number, ?kind, "node state is pruned; executing over archived state");
            let budget = self.budget(kind);
            let deadline = started + budget;
            let session =
                Self::until(budget, deadline, self.archive.open_state(number, hash, deadline))
                    .await
                    .map_err(PrunedHistoryError::new)?;
            let failure = ExecutionFailure::default();
            let state = ArchiveStateProvider {
                number,
                session: Arc::clone(&session),
                provider: self.provider.clone(),
                executor: Arc::clone(&self.executor),
                deadline,
                failure: failure.clone(),
            };
            let mut cleanup = ExecutionCleanup {
                session: Arc::clone(&session),
                failure: failure.clone(),
                recorded: false,
            };
            let conclude = Box::pin(async move {
                let outcome = failure.get().map_or(Ok(()), Err);
                let concluded = Self::until(budget, deadline, async {
                    let result = session.conclude(outcome).await;
                    cleanup.recorded = true;
                    result
                })
                .await
                .map_err(PrunedHistoryError::new);
                drop(cleanup);
                concluded
            });
            Ok(PrunedState { state: Box::new(state), conclude, deadline })
        })
    }

    fn recovered_block(
        &self,
        number: u64,
        hash: B256,
    ) -> BoxFuture<'_, Result<Option<Arc<RecoveredBlock<BaseBlock>>>, PrunedHistoryError>> {
        Box::pin(async move {
            if !self.pruned_now(|retention| number < retention.earliest_body) {
                return Ok(None);
            }
            debug!(number, "node body is pruned; reading the archived block");
            self.archived_block(number, hash).await.map(Some).map_err(PrunedHistoryError::new)
        })
    }

    fn transaction_location(
        &self,
        hash: B256,
    ) -> BoxFuture<'_, Result<Option<TransactionLocation>, PrunedHistoryError>> {
        Box::pin(async move {
            let indexed = self.provider.transaction_id(hash).ok().flatten().is_some();
            if self
                .retention
                .get(|| LocalRetention::read(&self.provider))
                .hash_miss(false, None, indexed)
                == HashMiss::Local
            {
                return Ok(None);
            }
            match self.archived_location(hash).await {
                HashLookup::Found(location) => Ok(Some(location)),
                HashLookup::Miss => Ok(None),
                HashLookup::Unresolved(err) | HashLookup::Failed(err) => {
                    Err(PrunedHistoryError::new(err))
                }
            }
        })
    }
}
