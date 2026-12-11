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
    ExecutionKind, PrunedHistory, PrunedHistoryError, PrunedState, ReplayHint, TransactionLocation,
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
    /// True when `TransactionLookup` pruning is configured or has already pruned at least once.
    pub lookup_pruning: bool,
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
        _replay_block: Option<ReplayHint<BaseBlock>>,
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
            Ok(PrunedState { state: Box::new(state), conclude, deadline, speculator: None })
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
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use alloy_consensus::Header;
    use alloy_primitives::{Address, B256, Bytes, U256};
    use async_trait::async_trait;
    use base_archive::{
        AccountInfo, ArchiveError, ArchiveStateSession, ArchivedBlock, ArchivedLog, BlockBody,
        HashLookup, HistoryReader, LogFilter,
    };
    use base_common_consensus::BaseReceipt;
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_rpc::{PrunedHistory, TransactionLocation};
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use reth_db::tables;
    use reth_db_api::transaction::DbTxMut;
    use reth_provider::{
        PruneCheckpointWriter, RocksDBProviderFactory, providers::BlockchainProvider,
        test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode, PruneSegment};
    use reth_storage_api::{DBProvider, DatabaseProviderFactory, TransactionsProvider};

    use super::ArchiveHistory;
    use crate::{
        ArchiveConverter, ArchiveExecutor, ExecutionBudgets, LocalRetention,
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
}
