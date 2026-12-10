//! Lazily opened [`HistoryReader`] adapter over [`ArchiveReader`].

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
    AccountInfo, ArchiveDomain, ArchiveError, ArchivedBlock, ArchivedLog, BlockBody, BlockVerifier,
    HashLookup, HistoryReader, LogFilter, NodeState,
};
use base_common_consensus::BaseReceipt;
use tokio::sync::OnceCell;
use tracing::warn;

use crate::{
    ArchiveReader, ArchiveRequest, ArchiveStore, ExowareArchive, ExowareStore, ReaderLimits,
};

/// Type-erased [`NodeState`] wrapper so [`ArchiveReader`] stays concrete without higher-ranked
/// trait-object lifetimes in async closures.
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
}

impl Default for ExowareReaderOptions {
    fn default() -> Self {
        Self {
            limits: ReaderLimits::default(),
            budget: Duration::from_secs(5),
            retry_after: Duration::from_secs(2),
        }
    }
}

/// Records an open failure timestamp if an [`ExowareHistoryReader::reader`] open fails or is
/// cancelled (for example by an outer request deadline) before completing.
#[derive(Debug)]
pub struct OpenAttemptGuard<'a> {
    /// Timestamp slot updated on drop unless disarmed.
    pub failed_at: &'a Mutex<Option<Instant>>,
    /// Set to `true` once the open succeeded or an error was already recorded.
    pub disarmed: bool,
}

impl Drop for OpenAttemptGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            warn!("archive reader open aborted or timed out; backing off retries");
            *self.failed_at.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        }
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
    /// Reader limits, budget, and open-retry options.
    pub options: ExowareReaderOptions,
    /// Lazily initialized verified reader.
    pub reader: OnceCell<ArchiveReader<S, DynNodeState>>,
    /// Timestamp of the last failed open attempt.
    pub open_failed_at: Mutex<Option<Instant>>,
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

    /// Returns `Err` immediately when an open attempt failed within `retry_after`.
    pub fn check_open_backoff(&self) -> Result<(), ArchiveError> {
        if let Some(at) = *self.open_failed_at.lock().unwrap_or_else(PoisonError::into_inner)
            && at.elapsed() < self.options.retry_after
        {
            return Err(ArchiveError::store("open", "archive reader failed to open recently"));
        }
        Ok(())
    }

    /// Returns the underlying [`ArchiveReader`], opening it on first call.
    pub async fn reader(&self) -> Result<&ArchiveReader<S, DynNodeState>, ArchiveError> {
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
                        Ok(reader)
                    }
                    Err(err) => {
                        warn!(error = %err, "archive reader unavailable; serving local data");
                        *self.open_failed_at.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some(Instant::now());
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
    /// [`ExowareReaderOptions::budget`]. Retries once from a fresh head if a cached-head request
    /// hits [`ArchiveError::NotArchived`].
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
            let mut result = read.clone()(reader, &request).await;
            if request.cached_head && matches!(result, Err(ArchiveError::NotArchived { .. })) {
                request = reader.begin_fresh().await?;
                result = read(reader, &request).await;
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
                let index = index as usize;
                if block.body.transactions.get(index).is_none_or(|tx| tx.tx_hash() != hash) {
                    return Err(ArchiveError::unavailable(
                        ArchiveDomain::TxHash,
                        format!(
                            "locator for {hash} points at block {number} index {index}, which holds another transaction"
                        ),
                    ));
                }
                Ok(Some((block, index)))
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
}
