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
use base_execution_evm::BaseEvmConfig;
use base_execution_rpc::{
    ExecutionKind, PrunedHistory, PrunedHistoryError, PrunedState, ReplayHint,
    SpeculativeCancelInspector, Speculator, TransactionLocation,
};
use futures::future::BoxFuture;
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
    /// True when `TransactionLookup` pruning is configured or has already pruned at least once.
    pub lookup_pruning: bool,
    /// Maximum speculative passes per execution; `0` disables speculation.
    pub speculative_passes: usize,
    /// Node-wide permits bounding speculative archive reads in flight.
    pub speculative_reads: Arc<Semaphore>,
    /// Node-wide permits bounding queued and running speculative read tasks before spawning.
    pub speculative_queue: Arc<Semaphore>,
    /// Node-wide permits bounding concurrent speculative blocking threads.
    pub speculative_runners: Arc<Semaphore>,
    /// Per-execution cap on distinct state keys claimed for speculative read-ahead.
    pub speculative_max_keys: usize,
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
        Ok(Arc::new(block))
    }

    /// Returns true when `block` is the canonical child block `parent_number + 1` with
    /// `block.parent_hash() == parent_hash` matching the node's own unpruned canonical header hash.
    pub fn is_verified_child(
        &self,
        parent_number: u64,
        parent_hash: B256,
        block: &RecoveredBlock<BaseBlock>,
    ) -> bool {
        let Some(expected_number) = parent_number.checked_add(1) else {
            return false;
        };
        if block.number != expected_number || block.parent_hash != parent_hash {
            return false;
        }
        self.provider.block_hash(expected_number).ok().flatten() == Some(block.hash())
    }

    /// Replays `hint.block` (up to `hint.max_txs`) speculatively on a blocking thread to prefetch
    /// state reads concurrently ahead of a trace over its parent state. Stops between and inside
    /// transactions on conclusion or deadline expiry.
    pub fn replay_ahead(&self, speculator: Arc<ArchiveSpeculator<P>>, hint: ReplayHint<BaseBlock>) {
        let evm_config = self.evm_config.clone();
        drop(tokio::task::spawn_blocking(move || {
            Self::run_replay_ahead(&evm_config, &speculator, &hint.block, hint.max_txs);
        }));
    }

    /// Runs speculative replay passes of `block` (capped at `max_txs` when tracing a single
    /// transaction) synchronously until passes complete, the real execution concludes, or
    /// `speculator`'s deadline expires. Returns the number of transactions that ran to completion
    /// without cancellation.
    pub fn run_replay_ahead(
        evm_config: &BaseEvmConfig,
        speculator: &ArchiveSpeculator<P>,
        block: &RecoveredBlock<BaseBlock>,
        max_txs: Option<usize>,
    ) -> usize {
        let deadline = speculator.template.deadline;
        let limit = max_txs.unwrap_or(usize::MAX);
        let mut completed = 0;
        while let Some(state) = speculator.next_pass() {
            if speculator.is_cancelled() {
                return completed;
            }
            let mut db = State::builder()
                .with_database(StateProviderDatabase::new(state.into_evm_state_provider()))
                .build();
            let Ok(mut env) = evm_config.evm_env(block.header()) else { return completed };
            env.cfg_env.disable_nonce_check = true;
            env.cfg_env.disable_balance_check = true;
            env.cfg_env.disable_base_fee = true;
            env.cfg_env.disable_fee_charge = true;
            let mut evm = evm_config.evm_with_env_and_inspector(
                &mut db,
                env,
                SpeculativeCancelInspector::new(speculator.stopped(), deadline),
            );
            for tx in block.transactions_recovered().take(limit) {
                if speculator.is_cancelled() {
                    return completed;
                }
                let result = evm.transact(tx);
                if evm.inspector().cancelled || speculator.is_cancelled() {
                    return completed;
                }
                if let Ok(result) = result {
                    evm.db_mut().commit(result.state);
                    completed += 1;
                }
            }
        }
        completed
    }

    /// Builds the optional speculative read-ahead driver for `kind`, launching replay-ahead for a
    /// verified child block when tracing.
    pub fn build_speculator(
        &self,
        number: u64,
        hash: B256,
        kind: ExecutionKind,
        state: &ArchiveStateProvider<P>,
        replay_block: Option<ReplayHint<BaseBlock>>,
    ) -> Option<Arc<ArchiveSpeculator<P>>> {
        if !state.session.supports_speculation() || self.speculative_passes == 0 {
            return None;
        }
        match kind {
            // Runner permit is acquired lazily on the first `next_pass()` so archived calls that
            // never launch speculative passes (`call_with_state_at_block`, non-pass `eth_call`)
            // never hold a node-wide runner slot.
            ExecutionKind::Call => Some(Arc::new(ArchiveSpeculator::new(
                state,
                self.speculative_passes,
                Arc::clone(&self.speculative_reads),
                Arc::clone(&self.speculative_queue),
                self.speculative_max_keys,
                Arc::clone(&self.speculative_runners),
            ))),
            // Only replay block `number + 1` when this request explicitly supplied it and its
            // number, parent hash, and canonical hash all verify against local headers.
            ExecutionKind::Trace => {
                let hint =
                    replay_block.filter(|h| self.is_verified_child(number, hash, &h.block))?;
                let speculator = Arc::new(ArchiveSpeculator::new(
                    state,
                    self.speculative_passes,
                    Arc::clone(&self.speculative_reads),
                    Arc::clone(&self.speculative_queue),
                    self.speculative_max_keys,
                    Arc::clone(&self.speculative_runners),
                ));
                if !speculator.try_acquire_runner() {
                    return None;
                }
                self.replay_ahead(Arc::clone(&speculator), hint);
                Some(speculator)
            }
        }
    }

    /// Locates transaction `hash` in the archive and verifies the transaction at that index.
    ///
    /// Only consults and updates [`Self::negative_tx_hashes`] when `cache_miss` is true (no local
    /// index entry and local lookup is pruned).
    pub async fn archived_location(
        &self,
        hash: B256,
        cache_miss: bool,
    ) -> HashLookup<TransactionLocation> {
        if cache_miss && self.negative_tx_hashes.contains(hash) {
            return HashLookup::Miss;
        }
        let lookup = self.archive.transaction_location(hash).await;
        if cache_miss && matches!(lookup, HashLookup::Miss) {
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
        replay_block: Option<ReplayHint<BaseBlock>>,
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
            let speculator = self.build_speculator(number, hash, kind, &state, replay_block);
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
            let indexed = self
                .provider
                .transaction_id(hash)
                .map_err(|err| {
                    PrunedHistoryError::new(ArchiveError::Local { reason: err.to_string() })
                })?
                .is_some();
            let (route, lookup_pruned) =
                self.retention.hash_miss(false, None, indexed, self.lookup_pruning, || {
                    LocalRetention::read(&self.provider)
                });
            if route == HashMiss::Local {
                return Ok(None);
            }
            let cache_miss = !indexed && lookup_pruned;
            match self.archived_location(hash, cache_miss).await {
                HashLookup::Found(location) => Ok(Some(location)),
                HashLookup::Miss if indexed => {
                    Err(PrunedHistoryError::new(ArchiveError::unavailable(
                        ArchiveDomain::TxHash,
                        "transaction is indexed locally but absent from the archive",
                    )))
                }
                HashLookup::Miss => Ok(None),
                HashLookup::Unresolved(err) | HashLookup::Failed(err) => {
                    Err(PrunedHistoryError::new(err))
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex, PoisonError,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use alloy_consensus::{Header, SignableTransaction, TxLegacy};
    use alloy_genesis::GenesisAccount;
    use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
    use async_trait::async_trait;
    use base_archive::{
        AccountInfo, ArchiveError, ArchiveStateSession, ArchivedBlock, ArchivedLog, BlockBody,
        HashLookup, HistoryReader, LogFilter,
    };
    use base_common_consensus::{BaseBlock, BaseReceipt, BaseTxEnvelope};
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_rpc::{ExecutionKind, PrunedHistory, ReplayHint, TransactionLocation};
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use reth_db::tables;
    use reth_db_api::transaction::DbTxMut;
    use reth_primitives_traits::{RecoveredBlock, SealedBlock};
    use reth_provider::{
        PruneCheckpointWriter, RocksDBProviderFactory, StaticFileProviderFactory,
        StaticFileSegment, StaticFileWriter, providers::BlockchainProvider,
        test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode, PruneSegment};
    use reth_storage_api::{
        BlockHashReader, DBProvider, DatabaseProviderFactory, TransactionsProvider,
    };
    use tokio::sync::Semaphore;

    use super::ArchiveHistory;
    use crate::{
        ArchiveConverter, ArchiveExecutor, ArchiveSpeculator, ArchiveStateProvider,
        DEFAULT_MAX_SPECULATIVE_KEYS, ExecutionBudgets, ExecutionFailure, LocalRetention,
        NEGATIVE_TX_HASH_CAPACITY, NEGATIVE_TX_HASH_TTL, NegativeTxCache, RetentionCache,
    };

    #[derive(Debug)]
    struct ScriptedLocationArchive {
        responses: Mutex<VecDeque<HashLookup<TransactionLocation>>>,
        calls: AtomicUsize,
    }

    impl ScriptedLocationArchive {
        fn new(responses: impl IntoIterator<Item = HashLookup<TransactionLocation>>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().collect()),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl HistoryReader for ScriptedLocationArchive {
        async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError> {
            Err(ArchiveError::NotArchived { block: number, highest: None })
        }

        async fn blocks_with_receipts(
            &self,
            from: u64,
            _to: u64,
        ) -> Result<Vec<(Header, BlockBody, Vec<BaseReceipt>)>, ArchiveError> {
            Err(ArchiveError::NotArchived { block: from, highest: None })
        }

        async fn transaction_by_hash(&self, _hash: B256) -> HashLookup<(ArchivedBlock, usize)> {
            HashLookup::Miss
        }

        async fn transaction_location(&self, _hash: B256) -> HashLookup<TransactionLocation> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.responses.lock().unwrap().pop_front().unwrap_or(HashLookup::Miss)
        }

        async fn logs(
            &self,
            _filter: &LogFilter,
            _max_logs: Option<usize>,
        ) -> Result<Vec<ArchivedLog>, ArchiveError> {
            Ok(Vec::new())
        }

        async fn account_at(
            &self,
            _address: Address,
            _block: u64,
        ) -> Result<Option<AccountInfo>, ArchiveError> {
            Ok(None)
        }

        async fn storage_at(
            &self,
            _address: Address,
            _key: B256,
            _block: u64,
        ) -> Result<U256, ArchiveError> {
            Ok(U256::ZERO)
        }

        async fn code_at(&self, _address: Address, _block: u64) -> Result<Bytes, ArchiveError> {
            Ok(Bytes::new())
        }

        async fn open_state(
            &self,
            block: u64,
            _hash: B256,
            _deadline: Instant,
        ) -> Result<Arc<dyn ArchiveStateSession>, ArchiveError> {
            Err(ArchiveError::NotArchived { block, highest: None })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transaction_location_fails_closed_when_indexed_and_refreshes_lookup_prune() {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory =
            create_test_provider_factory_with_node_types::<BaseNode>(Arc::clone(&chain_spec));
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        let provider = BlockchainProvider::new(factory.clone()).expect("provider");

        let indexed_hash = B256::repeat_byte(0x11);
        let traced_hash = B256::repeat_byte(0x22);
        let unknown_hash = B256::repeat_byte(0x33);
        let loc = (3, B256::repeat_byte(0xaa), 1);

        {
            let rw = factory.database_provider_rw().expect("rw");
            rw.tx_ref()
                .put::<tables::TransactionHashNumbers>(indexed_hash, 0)
                .expect("put tx hash index");
            rw.commit().expect("commit");
            factory
                .rocksdb_provider()
                .put::<tables::TransactionHashNumbers>(indexed_hash, &0)
                .expect("put rocksdb tx hash index");
        }
        assert_eq!(provider.transaction_id(indexed_hash).expect("tx id"), Some(0));

        let archive = Arc::new(ScriptedLocationArchive::new([
            HashLookup::Miss,
            HashLookup::Found(loc),
            HashLookup::Found(loc),
            HashLookup::Miss,
        ]));
        let history = ArchiveHistory {
            archive: Arc::clone(&archive) as Arc<dyn HistoryReader>,
            provider: provider.clone(),
            converter: ArchiveConverter::new(Arc::clone(&chain_spec)),
            retention: RetentionCache::new(Duration::from_secs(3600)),
            executor: Arc::new(ArchiveExecutor::new().expect("executor")),
            budgets: ExecutionBudgets::default(),
            negative_tx_hashes: Arc::new(NegativeTxCache::new(
                NEGATIVE_TX_HASH_CAPACITY,
                NEGATIVE_TX_HASH_TTL,
            )),
            lookup_pruning: true,
            speculative_passes: 0,
            speculative_reads: Arc::new(Semaphore::new(1)),
            speculative_queue: Arc::new(Semaphore::new(8)),
            speculative_runners: Arc::new(Semaphore::new(1)),
            speculative_max_keys: DEFAULT_MAX_SPECULATIVE_KEYS,
            evm_config: BaseEvmConfig::base(Arc::clone(&chain_spec)),
        };

        // Prime retention cache before the first lookup prune checkpoint is written.
        assert_eq!(
            history.retention.get(|| LocalRetention::read(&provider)).tx_lookup_pruned,
            None
        );

        // Locally indexed tx missing in archive fails closed and never enters negative_tx_hashes.
        assert!(
            history.transaction_location(indexed_hash).await.is_err(),
            "locally indexed transaction missing in archive must fail closed"
        );
        assert!(
            !history.negative_tx_hashes.contains(indexed_hash),
            "locally indexed miss must not pollute negative_tx_hashes"
        );
        assert_eq!(
            history.transaction_location(indexed_hash).await.expect("second indexed lookup"),
            Some(loc),
            "second indexed lookup must still query archive and succeed"
        );

        // Non-indexed hash while TransactionLookup has not pruned yet skips the archive.
        let calls_before = archive.calls();
        assert_eq!(
            history.transaction_location(unknown_hash).await.expect("unpruned unknown"),
            None
        );
        assert_eq!(archive.calls(), calls_before, "unpruned lookup must not query archive");

        // Write first TransactionLookup prune checkpoint while RetentionCache TTL is still warm.
        {
            let rw = factory.database_provider_rw().expect("rw");
            rw.save_prune_checkpoint(
                PruneSegment::TransactionLookup,
                PruneCheckpoint {
                    block_number: Some(5),
                    tx_number: Some(0),
                    prune_mode: PruneMode::Distance(10),
                },
            )
            .expect("save checkpoint");
            rw.commit().expect("commit");
        }

        // Warm retention cache refreshes and routes traced_hash to the archive.
        assert_eq!(
            history.transaction_location(traced_hash).await.expect("post-prune lookup"),
            Some(loc),
            "first lookup prune must be observed immediately even with a warm retention cache"
        );
        // Unknown hash after lookup pruning caches its miss in negative_tx_hashes.
        assert_eq!(history.transaction_location(unknown_hash).await.expect("pruned miss"), None);
        let calls_after_miss = archive.calls();
        assert!(history.negative_tx_hashes.contains(unknown_hash));
        assert_eq!(history.transaction_location(unknown_hash).await.expect("cached miss"), None);
        assert_eq!(archive.calls(), calls_after_miss, "cached negative miss skips archive");
    }

    #[derive(Debug, Default)]
    struct RecordingSession {
        warmed: Mutex<Vec<(Address, Option<B256>)>>,
        stop_on_slot: Mutex<Option<(Address, Arc<crate::Speculation>)>>,
    }

    impl RecordingSession {
        fn warmed(&self) -> Vec<(Address, Option<B256>)> {
            self.warmed.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }

        fn stop_when_slot_warmed(&self, address: Address, speculation: Arc<crate::Speculation>) {
            *self.stop_on_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((address, speculation));
        }
    }

    #[async_trait]
    impl ArchiveStateSession for RecordingSession {
        async fn account(&self, _address: Address) -> Result<Option<AccountInfo>, ArchiveError> {
            Ok(None)
        }

        async fn storage(&self, _address: Address, _slot: B256) -> Result<U256, ArchiveError> {
            Ok(U256::ZERO)
        }

        fn supports_speculation(&self) -> bool {
            true
        }

        async fn warm_key(&self, address: Address, slot: Option<B256>) {
            self.warmed.lock().unwrap_or_else(PoisonError::into_inner).push((address, slot));
            if slot.is_some()
                && let Some((target, spec)) =
                    self.stop_on_slot.lock().unwrap_or_else(PoisonError::into_inner).as_ref()
                && *target == address
            {
                spec.stop();
            }
        }

        async fn conclude(&self, outcome: Result<(), ArchiveError>) -> Result<(), ArchiveError> {
            outcome
        }

        fn record_aborted(&self, _failure: Option<&ArchiveError>) {}
    }

    #[derive(Debug)]
    struct SpeculatingArchive {
        session: Arc<RecordingSession>,
    }

    #[async_trait]
    impl HistoryReader for SpeculatingArchive {
        async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError> {
            Err(ArchiveError::NotArchived { block: number, highest: None })
        }

        async fn blocks_with_receipts(
            &self,
            from: u64,
            _to: u64,
        ) -> Result<Vec<(Header, BlockBody, Vec<BaseReceipt>)>, ArchiveError> {
            Err(ArchiveError::NotArchived { block: from, highest: None })
        }

        async fn transaction_by_hash(&self, _hash: B256) -> HashLookup<(ArchivedBlock, usize)> {
            HashLookup::Miss
        }

        async fn transaction_location(&self, _hash: B256) -> HashLookup<TransactionLocation> {
            HashLookup::Miss
        }

        async fn logs(
            &self,
            _filter: &LogFilter,
            _max_logs: Option<usize>,
        ) -> Result<Vec<ArchivedLog>, ArchiveError> {
            Ok(Vec::new())
        }

        async fn account_at(
            &self,
            _address: Address,
            _block: u64,
        ) -> Result<Option<AccountInfo>, ArchiveError> {
            Ok(None)
        }

        async fn storage_at(
            &self,
            _address: Address,
            _key: B256,
            _block: u64,
        ) -> Result<U256, ArchiveError> {
            Ok(U256::ZERO)
        }

        async fn code_at(&self, _address: Address, _block: u64) -> Result<Bytes, ArchiveError> {
            Ok(Bytes::new())
        }

        async fn open_state(
            &self,
            _block: u64,
            _hash: B256,
            _deadline: Instant,
        ) -> Result<Arc<dyn ArchiveStateSession>, ArchiveError> {
            Ok(Arc::clone(&self.session) as Arc<dyn ArchiveStateSession>)
        }
    }

    fn test_tx(to: Address, nonce: u64, gas_limit: u64) -> BaseTxEnvelope {
        TxLegacy { nonce, gas_price: 0, gas_limit, to: TxKind::Call(to), ..Default::default() }
            .into_signed(Signature::test_signature())
            .into()
    }

    fn make_block(
        number: u64,
        parent_hash: B256,
        txs: Vec<(BaseTxEnvelope, Address)>,
        gas_limit: u64,
    ) -> Arc<RecoveredBlock<BaseBlock>> {
        let header = Header { number, parent_hash, gas_limit, timestamp: 1, ..Default::default() };
        let hash = header.hash_slow();
        let (transactions, senders): (Vec<_>, Vec<_>) = txs.into_iter().unzip();
        let block = BaseBlock {
            header,
            body: alloy_consensus::BlockBody { transactions, ..Default::default() },
        };
        Arc::new(RecoveredBlock::new_sealed(SealedBlock::new_unchecked(block, hash), senders))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn trace_replay_only_runs_for_verified_child_block() {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory =
            create_test_provider_factory_with_node_types::<BaseNode>(Arc::clone(&chain_spec));
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        let genesis = factory.block_hash(0).expect("read").expect("genesis hash");

        let sender = Address::repeat_byte(0x11);
        let target = Address::repeat_byte(0xaa);
        let child = make_block(1, genesis, vec![(test_tx(target, 0, 21_000), sender)], 30_000_000);
        // Persist canonical header 1 so `provider.block_hash(1)` returns `child.hash()`.
        {
            let sf = factory.static_file_provider();
            let mut writer = sf.latest_writer(StaticFileSegment::Headers).expect("headers writer");
            writer.append_header(child.header(), &child.hash()).expect("append header 1");
            writer.commit().expect("commit header 1");
        }
        let provider = BlockchainProvider::new(factory).expect("provider");
        assert_eq!(provider.block_hash(1).expect("block 1 hash"), Some(child.hash()));

        let make_history = |session: Arc<RecordingSession>| ArchiveHistory {
            archive: Arc::new(SpeculatingArchive { session }),
            provider: provider.clone(),
            converter: ArchiveConverter::new(Arc::clone(&chain_spec)),
            retention: RetentionCache::new(Duration::from_secs(60)),
            executor: Arc::new(ArchiveExecutor::new().expect("executor")),
            budgets: ExecutionBudgets::default(),
            negative_tx_hashes: Arc::new(NegativeTxCache::new(
                NEGATIVE_TX_HASH_CAPACITY,
                NEGATIVE_TX_HASH_TTL,
            )),
            lookup_pruning: false,
            speculative_passes: 1,
            speculative_reads: Arc::new(Semaphore::new(4)),
            speculative_queue: Arc::new(Semaphore::new(16)),
            speculative_runners: Arc::new(Semaphore::new(4)),
            speculative_max_keys: DEFAULT_MAX_SPECULATIVE_KEYS,
            evm_config: BaseEvmConfig::base(Arc::clone(&chain_spec)),
        };

        let wrong_parent = make_block(
            1,
            B256::repeat_byte(0xff),
            vec![(test_tx(target, 0, 21_000), sender)],
            30_000_000,
        );
        let wrong_number =
            make_block(2, genesis, vec![(test_tx(target, 0, 21_000), sender)], 30_000_000);
        let non_canonical = make_block(
            1,
            genesis,
            vec![(test_tx(Address::repeat_byte(0xbb), 0, 21_000), sender)],
            29_000_000,
        );
        assert_ne!(non_canonical.hash(), child.hash());

        // None, wrong parent hash, wrong block number, and non-canonical child must all refuse replay.
        for (label, candidate) in [
            ("none", None),
            ("wrong_parent", Some(ReplayHint { block: wrong_parent, max_txs: None })),
            ("wrong_number", Some(ReplayHint { block: wrong_number, max_txs: None })),
            ("non_canonical", Some(ReplayHint { block: non_canonical, max_txs: None })),
        ] {
            let session = Arc::new(RecordingSession::default());
            let history = make_history(Arc::clone(&session));
            let state = history
                .state_at(0, genesis, ExecutionKind::Trace, Instant::now(), candidate)
                .await
                .expect("state_at");
            tokio::time::sleep(Duration::from_millis(50)).await;
            state.conclude.await.expect("conclude");
            assert!(
                session.warmed().is_empty(),
                "unverified or absent replay candidate `{label}` must never trigger replay_ahead"
            );
        }

        // Canonical child block 1 with verified parent hash and canonical hash runs replay_ahead.
        let session = Arc::new(RecordingSession::default());
        let history = make_history(Arc::clone(&session));
        let state = history
            .state_at(
                0,
                genesis,
                ExecutionKind::Trace,
                Instant::now(),
                Some(ReplayHint { block: child, max_txs: None }),
            )
            .await
            .expect("state_at");
        let warmed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let keys = session.warmed();
                if keys.iter().any(|(addr, slot)| *addr == target && slot.is_none()) {
                    return keys;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("verified canonical child must warm target address via replay_ahead");
        assert!(warmed.contains(&(target, None)));
        state.conclude.await.expect("conclude");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replay_ahead_checks_cancellation_between_and_inside_long_txs() {
        // Install a contract that executes one `SLOAD(0)` (proving tx 0 entered bytecode and
        // triggering `warm_key(looper, Some(0))`) followed by a tight infinite loop
        // (`JUMPDEST PUSH1 0x04 JUMP`, zero further state reads) into genesis state, followed by
        // tx 1 calling `after_target`.
        let caller = Address::repeat_byte(0x11);
        let looper = Address::repeat_byte(0x42);
        let after_target = Address::repeat_byte(0x99);
        // PUSH1 0x00, SLOAD, POP, JUMPDEST (pc=4), 256x (PC, POP), PUSH1 0x04, JUMP
        // Each iteration burns ~1033 gas across 515 opcodes, so 16M gas takes ~8M opcodes (>400ms
        // without cancellation) while SLOAD(0) proves tx 0 entered the contract.
        let mut loop_bytes = vec![0x60, 0x00, 0x54, 0x50, 0x5b];
        for _ in 0..256 {
            loop_bytes.extend_from_slice(&[0x58, 0x50]);
        }
        loop_bytes.extend_from_slice(&[0x60, 0x04, 0x56]);
        let loop_code = Bytes::from(loop_bytes);
        let mut genesis_cfg = build_test_genesis();
        genesis_cfg.alloc.insert(
            caller,
            GenesisAccount::default().with_balance(U256::from(10_000_000_000_000u64)),
        );
        genesis_cfg.alloc.insert(looper, GenesisAccount::default().with_code(Some(loop_code)));
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis_cfg));
        let factory =
            create_test_provider_factory_with_node_types::<BaseNode>(Arc::clone(&chain_spec));
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        let genesis = factory.block_hash(0).expect("read").expect("genesis hash");
        let provider = BlockchainProvider::new(factory).expect("provider");
        let executor = Arc::new(ArchiveExecutor::new().expect("executor"));
        let evm_config = BaseEvmConfig::base(Arc::clone(&chain_spec));
        // Keep tx gas under the EIP-7825 per-tx cap (16,777,216) so tx 0 passes validation and
        // actually executes the compute loop.
        let block = make_block(
            1,
            genesis,
            vec![
                (test_tx(looper, 0, 16_000_000), caller),
                (test_tx(after_target, 1, 21_000), caller),
            ],
            30_000_000,
        );

        // Case 1: stopped flag flips from `warm_key(looper, Some(0))` right as tx 0 enters its
        // compute loop -> inspector halts inside tx 0 and tx 1 never executes.
        let session = Arc::new(RecordingSession::default());
        let state = ArchiveStateProvider {
            number: 0,
            session: Arc::clone(&session) as Arc<dyn ArchiveStateSession>,
            provider: provider.clone(),
            executor: Arc::clone(&executor),
            deadline: Instant::now() + Duration::from_secs(30),
            failure: ExecutionFailure::default(),
            guess: None,
        };
        let runners = Arc::new(Semaphore::new(4));
        let speculator = Arc::new(ArchiveSpeculator::new(
            &state,
            2,
            Arc::new(Semaphore::new(4)),
            Arc::new(Semaphore::new(16)),
            DEFAULT_MAX_SPECULATIVE_KEYS,
            Arc::clone(&runners),
        ));
        session.stop_when_slot_warmed(looper, Arc::clone(&speculator.speculation));
        let started = Instant::now();
        let completed = ArchiveHistory::run_replay_ahead(&evm_config, &speculator, &block, None);
        let elapsed = started.elapsed();
        assert_eq!(completed, 0, "mid-tx stop must halt tx 0 before completion");
        assert!(
            speculator.speculation.is_stopped(),
            "tx 0 must enter looper bytecode and trigger stop via SLOAD(0); warmed={:?}",
            session.warmed()
        );
        assert!(
            elapsed < Duration::from_millis(250),
            "replay_ahead must halt promptly inside a long compute tx on stop: {elapsed:?}"
        );
        assert!(
            !session.warmed().iter().any(|(addr, _)| *addr == after_target),
            "tx after cancelled long tx must never execute; warmed={:?}",
            session.warmed()
        );

        // Case 2: deadline expires mid-tx 0 -> halts inside tx 0 before completion and skips tx 1.
        let session = Arc::new(RecordingSession::default());
        let state = ArchiveStateProvider {
            number: 0,
            session: Arc::clone(&session) as Arc<dyn ArchiveStateSession>,
            provider: provider.clone(),
            executor: Arc::clone(&executor),
            deadline: Instant::now() + Duration::from_millis(2),
            failure: ExecutionFailure::default(),
            guess: None,
        };
        let speculator = Arc::new(ArchiveSpeculator::new(
            &state,
            2,
            Arc::new(Semaphore::new(4)),
            Arc::new(Semaphore::new(16)),
            DEFAULT_MAX_SPECULATIVE_KEYS,
            Arc::clone(&runners),
        ));
        let started = Instant::now();
        let completed = ArchiveHistory::run_replay_ahead(&evm_config, &speculator, &block, None);
        let elapsed = started.elapsed();
        assert_eq!(completed, 0, "mid-tx deadline expiry must halt tx 0 before completion");
        assert!(
            elapsed < Duration::from_millis(250),
            "replay_ahead must halt promptly inside a long compute tx on deadline: {elapsed:?}"
        );
        assert!(
            !session.warmed().iter().any(|(addr, _)| *addr == after_target),
            "tx after expired deadline must never execute; warmed={:?}",
            session.warmed()
        );

        // Case 3: already-expired deadline skips replay completely before tx 0 starts.
        let cheap_block =
            make_block(1, genesis, vec![(test_tx(after_target, 0, 21_000), caller)], 30_000_000);
        let session = Arc::new(RecordingSession::default());
        let state = ArchiveStateProvider {
            number: 0,
            session: Arc::clone(&session) as Arc<dyn ArchiveStateSession>,
            provider: provider.clone(),
            executor: Arc::clone(&executor),
            deadline: Instant::now() - Duration::from_millis(1),
            failure: ExecutionFailure::default(),
            guess: None,
        };
        let speculator = Arc::new(ArchiveSpeculator::new(
            &state,
            2,
            Arc::new(Semaphore::new(4)),
            Arc::new(Semaphore::new(16)),
            DEFAULT_MAX_SPECULATIVE_KEYS,
            Arc::clone(&runners),
        ));
        let completed =
            ArchiveHistory::run_replay_ahead(&evm_config, &speculator, &cheap_block, None);
        assert_eq!(completed, 0, "expired deadline must complete zero txs");
        assert!(
            session.warmed().is_empty(),
            "expired deadline must prevent replay_ahead from executing any tx"
        );

        // Case 4: max_txs = Some(1) stops after tx 0 and skips tx 1 (single-tx trace scope).
        let two_tx_block = make_block(
            1,
            genesis,
            vec![
                (test_tx(Address::repeat_byte(0x77), 0, 21_000), caller),
                (test_tx(after_target, 1, 21_000), caller),
            ],
            30_000_000,
        );
        let session = Arc::new(RecordingSession::default());
        let state = ArchiveStateProvider {
            number: 0,
            session: Arc::clone(&session) as Arc<dyn ArchiveStateSession>,
            provider,
            executor,
            deadline: Instant::now() + Duration::from_secs(30),
            failure: ExecutionFailure::default(),
            guess: None,
        };
        let speculator = Arc::new(ArchiveSpeculator::new(
            &state,
            1,
            Arc::new(Semaphore::new(4)),
            Arc::new(Semaphore::new(16)),
            DEFAULT_MAX_SPECULATIVE_KEYS,
            runners,
        ));
        let completed =
            ArchiveHistory::run_replay_ahead(&evm_config, &speculator, &two_tx_block, Some(1));
        speculator.speculation.settled().await;
        assert_eq!(completed, 1, "max_txs = Some(1) replays only the first transaction");
        let warmed = session.warmed();
        assert!(
            warmed.iter().any(|(addr, _)| *addr == Address::repeat_byte(0x77)),
            "tx 0 target must be speculated"
        );
        assert!(
            !warmed.iter().any(|(addr, _)| *addr == after_target),
            "tx 1 past max_txs must not be speculated; warmed={warmed:?}"
        );
    }
}
