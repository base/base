//! Lazily opened [`HistoryReader`] and [`ArchiveStateSession`] adapters over [`ArchiveReader`].

use std::{
    fmt,
    future::Future,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_consensus::Header;
use alloy_primitives::{Address, B256, Bytes, U256};
use async_trait::async_trait;
use base_archive::{
    AccountInfo, ArchiveDomain, ArchiveError, ArchiveMetrics, ArchiveStateSession, ArchivedBlock,
    ArchivedLog, BlockBody, BlockVerifier, HashLookup, HistoryReader, LogFilter, NodeState,
};
use base_common_consensus::BaseReceipt;
use tokio::sync::OnceCell;
use tracing::warn;

use crate::{
    ArchiveReader, ArchiveRequest, ArchiveStore, DEFAULT_PREFETCH_BYTES, ExecutionState,
    ExowareArchive, ExowareMetrics, ExowareStore, ReaderLimits, StoreSession,
};

/// Nominal newtype over `Arc<dyn NodeState>` so [`ExowareHistoryReader::request`]'s `AsyncFnOnce`
/// closure does not hit rustc's higher-ranked trait-object lifetime error on
/// `ArchiveReader<S, dyn NodeState>` or `ArchiveReader<S, Arc<dyn NodeState>>`.
pub struct DynNodeState(pub Arc<dyn NodeState>);

impl fmt::Debug for DynNodeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DynNodeState").finish_non_exhaustive()
    }
}

#[async_trait]
impl NodeState for DynNodeState {
    async fn canonical_hash(&self, number: u64) -> Result<Option<B256>, ArchiveError> {
        self.0.canonical_hash(number).await
    }

    async fn account_at(
        &self,
        block: u64,
        address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.0.account_at(block, address).await
    }

    async fn storage_at(
        &self,
        block: u64,
        address: Address,
        slot: B256,
    ) -> Result<U256, ArchiveError> {
        self.0.storage_at(block, address, slot).await
    }

    async fn bytecode(&self, code_hash: B256) -> Result<Option<Bytes>, ArchiveError> {
        self.0.bytecode(code_hash).await
    }
}

/// Runtime options for [`ExowareHistoryReader`].
#[derive(Debug, Clone, Copy)]
pub struct ExowareReaderOptions {
    /// Reader limits and cross-request cache budget.
    pub limits: ReaderLimits,
    /// Budget covering all store reads of one RPC request.
    pub budget: Duration,
    /// Delay before retrying a failed reader open.
    pub retry_after: Duration,
    /// Changeset prefetch budget per EVM execution; `0` disables prefetching.
    pub prefetch_bytes: usize,
}

impl Default for ExowareReaderOptions {
    fn default() -> Self {
        Self {
            limits: ReaderLimits::default(),
            budget: Duration::from_secs(5),
            retry_after: Duration::from_secs(2),
            prefetch_bytes: DEFAULT_PREFETCH_BYTES,
        }
    }
}

/// Records an open failure timestamp and error if an [`ExowareHistoryReader::reader`] open fails
/// or is cancelled (for example by an outer request deadline) before completing.
#[derive(Debug)]
pub struct OpenAttemptGuard<'a> {
    /// Timestamp and error slot updated on drop unless disarmed.
    pub failed_at: &'a Mutex<Option<(Instant, ArchiveError)>>,
    /// Set to `true` once the open succeeded or an error was already recorded.
    pub disarmed: bool,
}

impl Drop for OpenAttemptGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            warn!("archive reader open aborted or timed out; backing off retries");
            *self.failed_at.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((Instant::now(), ArchiveError::store("open", "timed out")));
        }
    }
}

/// Pinned Exoware [`ArchiveStateSession`] spanning one historical EVM execution.
pub struct ExowareStateSession<S: ArchiveStore = ExowareStore> {
    /// Block whose post-state this session serves.
    pub number: u64,
    /// Verified Exoware reader.
    pub reader: Arc<ArchiveReader<S, DynNodeState>>,
    /// Single archive request pinning the snapshot and fixed-floor session.
    pub request: Arc<ArchiveRequest<S::Session>>,
    /// Changeset prefetch budget in bytes; `0` disables prefetching and per-execution caching.
    pub prefetch_bytes: usize,
    /// Lazily initialized changeset prefetch window and resolved-key cache.
    pub prefetched: OnceCell<ExecutionState>,
}

impl<S: ArchiveStore> fmt::Debug for ExowareStateSession<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExowareStateSession")
            .field("number", &self.number)
            .field("prefetch_bytes", &self.prefetch_bytes)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl<S: ArchiveStore + 'static> ArchiveStateSession for ExowareStateSession<S> {
    async fn account(&self, address: Address) -> Result<Option<AccountInfo>, ArchiveError> {
        if let Some(state) = self.prefetched.get() {
            return self.reader.account_at_cached(&self.request, state, address).await;
        }
        if self.prefetch_bytes == 0 {
            return self.reader.account_at_in(&self.request, address, self.number).await;
        }
        // Build the prefetch window concurrently with the first point lookup so prefetch adds no
        // extra round-trip to the first read.
        let alone = ExecutionState::unprefetched(self.number);
        let (_, read) = tokio::join!(
            self.prefetched.get_or_init(|| {
                self.reader.prefetch_in(&self.request, self.number, self.prefetch_bytes)
            }),
            self.reader.account_at_cached(&self.request, &alone, address)
        );
        read
    }

    async fn storage(&self, address: Address, key: B256) -> Result<U256, ArchiveError> {
        if let Some(state) = self.prefetched.get() {
            return self.reader.storage_at_cached(&self.request, state, address, key).await;
        }
        if self.prefetch_bytes == 0 {
            return self.reader.storage_at_in(&self.request, address, key, self.number).await;
        }
        let alone = ExecutionState::unprefetched(self.number);
        let (_, read) = tokio::join!(
            self.prefetched.get_or_init(|| {
                self.reader.prefetch_in(&self.request, self.number, self.prefetch_bytes)
            }),
            self.reader.storage_at_cached(&self.request, &alone, address, key)
        );
        read
    }

    async fn conclude(&self, outcome: Result<(), ArchiveError>) -> Result<(), ArchiveError> {
        self.reader.conclude(&self.request, outcome).await
    }

    fn record_aborted(&self, first_failure: Option<&ArchiveError>) {
        if let Some(ArchiveError::Unavailable { domain, reason }) = first_failure {
            ArchiveMetrics::faults(domain.name()).increment(1);
            warn!(domain = domain.name(), reason = %reason, "archive answer rejected");
        }
        ExowareMetrics::request_store_reads().record(self.request.session.calls() as f64);
    }

    fn supports_speculation(&self) -> bool {
        self.prefetch_bytes > 0
    }

    async fn prepare_speculation(&self) {
        if self.prefetch_bytes == 0 {
            return;
        }
        let _ = self
            .prefetched
            .get_or_init(|| {
                self.reader.prefetch_in(&self.request, self.number, self.prefetch_bytes)
            })
            .await;
    }

    fn known_account(&self, address: Address) -> Option<Option<AccountInfo>> {
        self.prefetched.get().and_then(|state| state.known_account(address))
    }

    fn known_storage(&self, address: Address, key: B256) -> Option<U256> {
        self.prefetched.get().and_then(|state| state.known_storage(address, key))
    }

    async fn warm_key(&self, address: Address, slot: Option<B256>) {
        if self.prefetch_bytes == 0 {
            return;
        }
        let state = self
            .prefetched
            .get_or_init(|| {
                self.reader.prefetch_in(&self.request, self.number, self.prefetch_bytes)
            })
            .await;
        let known = slot.map_or_else(
            || state.known_account(address).is_some(),
            |slot| state.known_storage(address, slot).is_some(),
        );
        if known {
            ArchiveMetrics::speculative_reads_unneeded().increment(1);
            return;
        }
        ArchiveMetrics::speculative_reads().increment(1);
        let _ = match slot {
            None => self.reader.account_at_cached(&self.request, state, address).await.map(drop),
            Some(slot) => {
                self.reader.storage_at_cached(&self.request, state, address, slot).await.map(drop)
            }
        };
    }
}

/// Lazily opened Exoware [`HistoryReader`] shared across RPC requests.
///
/// Enforces per-request timeouts, fail-fast retry backoff when the store is unreachable or
/// unprovisioned, and single-retry fresh-head fallback on `NotArchived` responses.
pub struct ExowareHistoryReader<S: ArchiveStore = ExowareStore> {
    /// Connected Exoware store namespace.
    pub store: Arc<S>,
    /// Node state for canonical hashes, bytecode, and unchanged state at archive head `H`.
    pub node: Arc<dyn NodeState>,
    /// Root, sender, and Regolith deposit-nonce verifier.
    pub verifier: BlockVerifier,
    /// Node chain id, required to match the archive config row.
    pub chain_id: u64,
    /// Node genesis hash, required to match the archive config row.
    pub genesis_hash: B256,
    /// Reader limits, budget, open-retry, and prefetch options.
    pub options: ExowareReaderOptions,
    /// Lazily initialized verified reader.
    pub reader: OnceCell<Arc<ArchiveReader<S, DynNodeState>>>,
    /// Timestamp and original error of the last failed open attempt.
    pub open_failed_at: Mutex<Option<(Instant, ArchiveError)>>,
}

impl<S: ArchiveStore> fmt::Debug for ExowareHistoryReader<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExowareHistoryReader")
            .field("chain_id", &self.chain_id)
            .field("genesis_hash", &self.genesis_hash)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl<S: ArchiveStore> ExowareHistoryReader<S> {
    /// Creates an unopened reader handle; connects and verifies config on first read.
    pub fn new(
        store: Arc<S>,
        node: Arc<dyn NodeState>,
        verifier: BlockVerifier,
        chain_id: u64,
        genesis_hash: B256,
        options: ExowareReaderOptions,
    ) -> Self {
        Self {
            store,
            node,
            verifier,
            chain_id,
            genesis_hash,
            options,
            reader: OnceCell::new(),
            open_failed_at: Mutex::default(),
        }
    }

    /// Returns the original open error immediately when an open attempt failed within
    /// `retry_after`.
    pub fn check_open_backoff(&self) -> Result<(), ArchiveError> {
        if let Some((at, err)) =
            &*self.open_failed_at.lock().unwrap_or_else(PoisonError::into_inner)
            && at.elapsed() < self.options.retry_after
        {
            return Err(err.clone());
        }
        Ok(())
    }

    /// Returns the underlying [`ArchiveReader`], opening it on first call.
    pub async fn reader(&self) -> Result<&Arc<ArchiveReader<S, DynNodeState>>, ArchiveError> {
        if let Some(reader) = self.reader.get() {
            return Ok(reader);
        }
        self.check_open_backoff()?;
        self.reader
            .get_or_try_init(|| async {
                // Re-check inside the single-flight initializer so callers queued behind a failed
                // open fail fast instead of serially retrying against a hung store.
                self.check_open_backoff()?;
                let mut guard =
                    OpenAttemptGuard { failed_at: &self.open_failed_at, disarmed: false };
                let result = tokio::time::timeout(
                    self.options.budget,
                    ArchiveReader::open(
                        ExowareArchive::new(Arc::clone(&self.store)),
                        self.verifier.clone(),
                        Arc::new(DynNodeState(Arc::clone(&self.node))),
                        self.chain_id,
                        self.genesis_hash,
                        self.options.limits,
                    ),
                )
                .await
                .map_err(|_| ArchiveError::store("open", "timed out"))?;
                match result {
                    Ok(reader) => {
                        guard.disarmed = true;
                        Ok(Arc::new(reader))
                    }
                    Err(err) => {
                        warn!(error = %err, "archive reader unavailable; serving local data");
                        *self.open_failed_at.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some((Instant::now(), err.clone()));
                        guard.disarmed = true;
                        Err(err)
                    }
                }
            })
            .await
    }

    /// Runs `fut` within [`ExowareReaderOptions::budget`].
    pub async fn bounded<T>(
        &self,
        fut: impl Future<Output = Result<T, ArchiveError>>,
    ) -> Result<T, ArchiveError> {
        tokio::time::timeout(self.options.budget, fut).await.map_err(|_| {
            ArchiveError::store("request", format!("budget of {:?} exceeded", self.options.budget))
        })?
    }

    /// Runs `read` inside one archive request (`begin` -> `read` -> `conclude`) within
    /// [`ExowareReaderOptions::budget`]. Refreshes a cached empty head once before reading, and
    /// retries once from a fresh head if a cached-head request hits [`ArchiveError::NotArchived`].
    pub async fn request<T>(
        &self,
        read: impl Clone
        + AsyncFnOnce(
            &ArchiveReader<S, DynNodeState>,
            &ArchiveRequest<S::Session>,
        ) -> Result<T, ArchiveError>,
    ) -> Result<T, ArchiveError> {
        self.bounded(async {
            let reader = self.reader().await?;
            let mut request = reader.begin().await?;
            if request.cached_head && request.snapshot.is_none() {
                request = reader.begin_fresh().await?;
            }
            let mut result = read.clone()(reader.as_ref(), &request).await;
            if request.cached_head && matches!(result, Err(ArchiveError::NotArchived { .. })) {
                request = reader.begin_fresh().await?;
                result = read(reader.as_ref(), &request).await;
            }
            reader.conclude(&request, result).await
        })
        .await
    }
}

#[async_trait]
impl<S: ArchiveStore + 'static> HistoryReader for ExowareHistoryReader<S> {
    async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError> {
        self.request(async |reader, request| reader.block_in(request, number).await).await
    }

    async fn blocks_with_receipts(
        &self,
        from: u64,
        to: u64,
    ) -> Result<Vec<(Header, BlockBody, Vec<BaseReceipt>)>, ArchiveError> {
        self.request(async |reader, request| {
            reader.blocks_with_receipts_in(request, from, to).await
        })
        .await
    }

    async fn transaction_by_hash(&self, hash: B256) -> HashLookup<(ArchivedBlock, usize)> {
        let resolved = AtomicBool::new(false);
        let outcome = self
            .request(async |reader, request| {
                let Some((number, index)) = reader.locate_transaction_in(request, hash).await?
                else {
                    return Ok(None);
                };
                resolved.store(true, Ordering::Relaxed);
                let block = reader.block_in(request, number).await?;
                let index_usize = index as usize;
                if block.body.transactions.get(index_usize).is_none_or(|tx| tx.tx_hash() != hash) {
                    return Err(ArchiveError::unavailable(
                        ArchiveDomain::TxHash,
                        format!(
                            "locator for {hash} points at block {number} index {index_usize}, which holds another transaction"
                        ),
                    ));
                }
                reader.cache_tx_locator(hash, number, index);
                Ok(Some((block, index_usize)))
            })
            .await;
        HashLookup::classify(outcome, resolved.into_inner())
    }

    async fn transaction_location(&self, hash: B256) -> HashLookup<(u64, B256, u64)> {
        let resolved = AtomicBool::new(false);
        let outcome = self
            .request(async |reader, request| {
                let Some((number, index)) = reader.locate_transaction_in(request, hash).await?
                else {
                    return Ok(None);
                };
                resolved.store(true, Ordering::Relaxed);
                let tx = reader.transaction_at_in(request, hash, number, index).await?;
                Ok(Some((number, tx.block_hash, u64::from(index))))
            })
            .await;
        HashLookup::classify(outcome, resolved.into_inner())
    }

    async fn logs(
        &self,
        filter: &LogFilter,
        max_logs: Option<usize>,
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        self.request(async |reader, request| reader.logs_in(request, filter, max_logs).await).await
    }

    async fn account_at(
        &self,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.request(async |reader, request| reader.account_at_in(request, address, block).await)
            .await
    }

    async fn storage_at(
        &self,
        address: Address,
        key: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        self.request(async |reader, request| {
            reader.storage_at_in(request, address, key, block).await
        })
        .await
    }

    async fn code_at(&self, address: Address, block: u64) -> Result<Bytes, ArchiveError> {
        self.request(async |reader, request| reader.code_at_in(request, address, block).await).await
    }

    async fn open_state(
        &self,
        number: u64,
        hash: B256,
        deadline: Instant,
    ) -> Result<Arc<dyn ArchiveStateSession>, ArchiveError> {
        tokio::time::timeout_at(deadline.into(), async {
            let reader = self.reader().await?;
            let mut request = reader.begin().await?;
            if request.cached_head && request.snapshot.is_none() {
                request = reader.begin_fresh().await?;
            }
            let mut found = reader.header_hash_cached(&request, number).await;
            if request.cached_head && matches!(found, Err(ArchiveError::NotArchived { .. })) {
                request = reader.begin_fresh().await?;
                found = reader.header_hash_cached(&request, number).await;
            }
            let checked = found.and_then(|found| {
                if found == hash {
                    Ok(())
                } else {
                    Err(ArchiveError::unavailable(
                        ArchiveDomain::BlockHash,
                        format!("archived block {number} has hash {found}, the node has {hash}"),
                    ))
                }
            });
            if let Err(err) = checked {
                reader.conclude(&request, Err::<(), _>(err)).await?;
            }
            Ok(Arc::new(ExowareStateSession {
                number,
                reader: Arc::clone(reader),
                request: Arc::new(request),
                prefetch_bytes: self.options.prefetch_bytes,
                prefetched: OnceCell::new(),
            }) as Arc<dyn ArchiveStateSession>)
        })
        .await
        .map_err(|_| ArchiveError::store("request", "execution deadline exceeded"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ArchiveKey,
        test_utils::{
            ChainFixture, FaultyStore, FixtureNode, TEST_N, TEST_TIMEOUT, TestSimulator,
            fixture_config, publish_through,
        },
    };

    /// Open backoff must keep returning the original error classification (e.g. non-transient
    /// malformed config `Decode`) rather than rewriting it to a transient `Store` error.
    #[tokio::test(flavor = "multi_thread")]
    async fn open_backoff_preserves_original_error_type() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let raw_store = sim.store("bad-config/");
            raw_store
                .put(&[(ArchiveKey::config(), Bytes::from_static(b"corrupt-config-bytes").into())])
                .await
                .unwrap();
            let faulty = Arc::new(FaultyStore::new(raw_store, vec![]));

            let handle = ExowareHistoryReader::new(
                Arc::clone(&faulty),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                fixture.chain_spec.chain().id(),
                fixture.blocks[0].hash(),
                ExowareReaderOptions { retry_after: Duration::from_secs(60), ..Default::default() },
            );

            let first = handle.reader().await.expect_err("malformed config must fail to open");
            assert!(
                matches!(first, ArchiveError::Decode { domain: ArchiveDomain::Config, .. }),
                "expected Config Decode on first open, got {first:?}"
            );
            assert!(!first.is_transient(), "malformed config must not be classified transient");
            let gets_after_first = faulty.gets.lock().unwrap().len();
            assert_eq!(gets_after_first, 1, "first open reads config once");

            let during_backoff =
                handle.reader().await.expect_err("second open during backoff must fail fast");
            assert_eq!(
                during_backoff, first,
                "backoff must return the exact original error classification"
            );
            assert!(
                !during_backoff.is_transient(),
                "error during backoff must keep non-transient classification"
            );
            assert_eq!(
                faulty.gets.lock().unwrap().len(),
                gets_after_first,
                "backoff must not issue another store read"
            );
        })
        .await
        .expect("test timed out");
    }

    /// `ExowareHistoryReader` must not treat a cached empty head as authoritative for
    /// transaction-hash lookups across the first marker publication.
    #[tokio::test(flavor = "multi_thread")]
    async fn history_reader_refreshes_cached_empty_head_on_first_marker() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("handle-empty-head/", &config).await;

            let handle = ExowareHistoryReader::new(
                Arc::clone(&archive.store),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                fixture.chain_spec.chain().id(),
                fixture.blocks[0].hash(),
                ExowareReaderOptions {
                    limits: ReaderLimits {
                        head_ttl: Duration::from_secs(60),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );

            let tx_hash = fixture.blocks[1].body.transactions[0].tx_hash();
            assert!(
                matches!(handle.transaction_by_hash(tx_hash).await, HashLookup::Miss),
                "empty archive initially reports Miss"
            );

            // Publish the first segment while the empty head is still cached within head_ttl.
            publish_through(&archive, &fixture, config, 0).await;

            match handle.transaction_by_hash(tx_hash).await {
                HashLookup::Found((block, index)) => {
                    assert_eq!(block.header.number, 1);
                    assert_eq!(index, 0);
                }
                other => panic!("expected Found after first marker publication, got {other:?}"),
            }
            match handle.transaction_location(tx_hash).await {
                HashLookup::Found((number, block_hash, index)) => {
                    assert_eq!(number, 1);
                    assert_eq!(block_hash, fixture.blocks[1].header.hash_slow());
                    assert_eq!(index, 0);
                }
                other => panic!("expected Found location after first marker, got {other:?}"),
            }
        })
        .await
        .expect("test timed out");
    }
}
