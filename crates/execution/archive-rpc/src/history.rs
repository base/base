//! Backend-agnostic [`PrunedHistory`] implementation bridging reth's `eth_call`, `eth_callMany`,
//! `eth_simulateV1`, `trace_*`, and `debug_trace*` execution paths to any [`HistoryReader`].

use std::{
    fmt,
    num::NonZeroUsize,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use base_archive::{ArchiveDomain, ArchiveError, ArchiveStateSession, HashLookup, HistoryReader};
use base_common_consensus::BaseBlock;
use base_execution_evm::BaseEvmConfig;
use base_execution_rpc::{
    ExecutionKind, PrunedHistory, PrunedHistoryError, PrunedState, Speculator, TransactionLocation,
};
use futures::future::BoxFuture;
use lru::LruCache;
use reth_evm::{ConfigureEvm, Evm};
use reth_primitives_traits::RecoveredBlock;
use reth_revm::{database::StateProviderDatabase, db::State};
use reth_storage_api::StateProvider;
use revm::DatabaseCommit;
use tokio::sync::Semaphore;
use tracing::debug;

use crate::{
    ArchiveConverter, ArchiveExecutor, ArchiveProvider, ArchiveSpeculator, ArchiveStateProvider,
    ExecutionBudgets, ExecutionFailure, HashMiss, LocalRetention, NegativeTxCache, RetentionCache,
    Speculation,
};

/// Archived blocks [`ArchiveHistory`] remembers for a subsequent speculative trace replay.
pub const RECENT_BLOCKS: NonZeroUsize = NonZeroUsize::new(64).expect("non-zero");

/// Stops speculation and records verification-fault and backend session metrics if an execution's
/// `conclude` future is dropped before completing (for example on deadline timeout or client
/// disconnect).
#[derive(Debug)]
pub struct ExecutionCleanup {
    /// Pinned backend state session.
    pub session: Arc<dyn ArchiveStateSession>,
    /// Shared execution failure slot.
    pub failure: ExecutionFailure,
    /// Speculation coordinator to abort on completion, timeout, or disconnect.
    pub speculation: Option<Arc<Speculation>>,
    /// Set once [`ArchiveStateSession::conclude`] has recorded metrics on the normal path.
    pub recorded: bool,
}

impl Drop for ExecutionCleanup {
    fn drop(&mut self) {
        if let Some(speculation) = self.speculation.take() {
            speculation.stop();
        }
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
    /// Maximum speculative passes per execution; `0` disables speculation.
    pub speculative_passes: usize,
    /// Node-wide permits bounding speculative archive reads in flight.
    pub speculative_reads: Arc<Semaphore>,
    /// Node-wide permits bounding concurrent speculative blocking threads.
    pub speculative_runners: Arc<Semaphore>,
    /// Recently loaded archived blocks reused by [`Self::replay_ahead`].
    pub blocks: Arc<Mutex<LruCache<u64, Arc<RecoveredBlock<BaseBlock>>>>>,
    /// Node EVM configuration for speculative block replays.
    pub evm_config: BaseEvmConfig,
}

impl<P> fmt::Debug for ArchiveHistory<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveHistory")
            .field("budgets", &self.budgets)
            .field("speculative_passes", &self.speculative_passes)
            .finish_non_exhaustive()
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
        let block = Arc::new(block);
        self.blocks.lock().unwrap_or_else(PoisonError::into_inner).put(number, Arc::clone(&block));
        Ok(block)
    }

    /// Replays `block` speculatively on a blocking thread to prefetch state reads concurrently
    /// ahead of a trace over its parent state. Stops between transactions once concluded.
    pub fn replay_ahead(
        &self,
        speculator: Arc<ArchiveSpeculator<P>>,
        block: Arc<RecoveredBlock<BaseBlock>>,
    ) {
        let evm_config = self.evm_config.clone();
        drop(tokio::task::spawn_blocking(move || {
            while let Some(state) = speculator.next_pass() {
                let mut db = State::builder()
                    .with_database(StateProviderDatabase::new(state.into_evm_state_provider()))
                    .build();
                let Ok(mut env) = evm_config.evm_env(block.header()) else { return };
                env.cfg_env.disable_nonce_check = true;
                env.cfg_env.disable_balance_check = true;
                env.cfg_env.disable_base_fee = true;
                env.cfg_env.disable_fee_charge = true;
                let mut evm = evm_config.evm_with_env(&mut db, env);
                for tx in block.transactions_recovered() {
                    if speculator.speculation.stopped.load(Ordering::Acquire) {
                        return;
                    }
                    if let Ok(result) = evm.transact(tx) {
                        evm.db_mut().commit(result.state);
                    }
                }
            }
        }));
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
                guess: None,
            };
            let speculator = if session.supports_speculation() && self.speculative_passes > 0 {
                match kind {
                    ExecutionKind::Call => Arc::clone(&self.speculative_runners)
                        .try_acquire_owned()
                        .ok()
                        .map(|permit| {
                            Arc::new(ArchiveSpeculator::new(
                                &state,
                                self.speculative_passes,
                                Arc::clone(&self.speculative_reads),
                                permit,
                            ))
                        }),
                    // Only replay block `number + 1` when it was already loaded via
                    // `recovered_block` (block/tx traces), never adding critical-path archive
                    // fetches to `debug_traceCall`, `trace_call`, or `eth_simulateV1`.
                    ExecutionKind::Trace => self
                        .blocks
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(&(number + 1))
                        .cloned()
                        .and_then(|block| {
                            let permit =
                                Arc::clone(&self.speculative_runners).try_acquire_owned().ok()?;
                            let speculator = Arc::new(ArchiveSpeculator::new(
                                &state,
                                self.speculative_passes,
                                Arc::clone(&self.speculative_reads),
                                permit,
                            ));
                            self.replay_ahead(Arc::clone(&speculator), block);
                            Some(speculator)
                        }),
                }
            } else {
                None
            };
            let speculation = speculator.as_ref().map(|s| Arc::clone(&s.speculation));
            let mut cleanup = ExecutionCleanup {
                session: Arc::clone(&session),
                failure: failure.clone(),
                speculation,
                recorded: false,
            };
            let conclude = Box::pin(async move {
                if let Some(speculation) = cleanup.speculation.take() {
                    speculation.stop();
                }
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
            let speculator = match kind {
                ExecutionKind::Call => speculator.map(|s| s as Arc<dyn Speculator>),
                ExecutionKind::Trace => None,
            };
            Ok(PrunedState { state: Box::new(state), conclude, deadline, speculator })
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
