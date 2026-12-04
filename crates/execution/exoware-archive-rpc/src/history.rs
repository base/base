//! The archive as the node's [`PrunedHistory`]: state, blocks and transaction locations the
//! node pruned, for its own `eth_call`, `eth_callMany`, `trace_` and `debug_trace*` paths.

use std::{
    collections::HashSet,
    num::NonZeroUsize,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use alloy_consensus::Transaction;
use alloy_primitives::{Address, B256};
use base_common_consensus::{BaseBlock, BaseTxEnvelope};
use base_execution_rpc::{
    ExecutionKind, PrunedHistory, PrunedHistoryError, PrunedState, TransactionLocation,
};
use base_exoware_archive::{ArchiveError, Family};
use futures::{StreamExt, future::BoxFuture};
use lru::LruCache;
use reth_primitives_traits::RecoveredBlock;
use tokio::task::AbortHandle;
use tracing::debug;

use crate::{
    ArchiveConverter, ArchiveExecutor, ArchiveHandle, ArchiveProvider, ArchiveStateProvider,
    ExecutionFailure, HashLookup, HashMiss, LocalRetention, RetentionCache,
};

/// Archived blocks whose recipients [`ExowareHistory`] remembers for a following trace.
pub const RECENT_BLOCKS: NonZeroUsize = NonZeroUsize::new(8).expect("non-zero");

/// Accounts [`ExowareHistory::warm_replay`] reads at once.
pub const WARM_CONCURRENCY: usize = 32;

/// Serves the node's pruned history from the archive.
pub struct ExowareHistory<P> {
    /// Archive reader.
    pub archive: Arc<ArchiveHandle<P>>,
    /// Node provider.
    pub provider: P,
    /// Block recovery.
    pub converter: ArchiveConverter,
    /// The node's retention.
    pub retention: RetentionCache,
    /// Runtime the EVM's archive reads run on.
    pub executor: Arc<ArchiveExecutor>,
    /// Budget of one whole [`ExecutionKind::Call`] execution.
    pub call_budget: Duration,
    /// Budget of one whole [`ExecutionKind::Trace`] execution.
    pub trace_budget: Duration,
    /// Changeset prefetch budget of one execution; 0 reads every key by the point path.
    pub prefetch_bytes: usize,
    /// Recipients of the archived blocks loaded last, by number, for a trace that replays one
    /// of them over archived state.
    pub recipients: Arc<Mutex<LruCache<u64, Arc<Vec<Address>>>>>,
}

impl<P: ArchiveProvider> ExowareHistory<P> {
    /// The whole-execution budget of `kind`.
    pub const fn budget(&self, kind: ExecutionKind) -> Duration {
        match kind {
            ExecutionKind::Call => self.call_budget,
            ExecutionKind::Trace => self.trace_budget,
        }
    }

    /// Distinct recipients of `transactions`, in order.
    pub fn recipients_of<'a>(
        transactions: impl IntoIterator<Item = &'a BaseTxEnvelope>,
    ) -> Vec<Address> {
        let mut seen = HashSet::new();
        transactions.into_iter().filter_map(|tx| tx.to()).filter(|a| seen.insert(*a)).collect()
    }

    /// Recipients of canonical block `number`, remembered from an archived block or read from
    /// the node's body while it holds it (a pruned body reads as no transactions); `None` when
    /// neither has it.
    pub fn known_recipients(&self, number: u64) -> Option<Arc<Vec<Address>>> {
        let remembered =
            self.recipients.lock().unwrap_or_else(PoisonError::into_inner).get(&number).cloned();
        remembered.or_else(|| {
            if self.pruned_now(|retention| number < retention.earliest_body) {
                return None;
            }
            let local = self.provider.transactions_by_block(number.into()).ok().flatten()?;
            Some(Arc::new(Self::recipients_of(&local)))
        })
    }

    /// Starts reading, on the executor and until the deadline, the accounts of every recipient
    /// of block `block`, which a trace over `state` replays, [`WARM_CONCURRENCY`] at a time, so
    /// the replay finds them resolved (see [`base_exoware_archive::ExecutionState::accounts_read`]) instead of
    /// reading them one by one. Senders need no read: each one's nonce changes in `block`, so
    /// the prefetched changesets hold it. Recipients come from [`Self::known_recipients`], else
    /// from the archived body, read alongside the prefetch. Everything here is speculative: a
    /// failure is not the execution's, and its own read retries. Returns the task's handle,
    /// which the conclusion aborts; `None` with the point path.
    pub fn warm_replay(&self, state: &ArchiveStateProvider<P>, block: u64) -> Option<AbortHandle> {
        if state.prefetch_bytes == 0 {
            return None;
        }
        let known = self.known_recipients(block);
        let (archive, request) = (Arc::clone(&state.archive), Arc::clone(&state.request));
        let (prefetched, remembered) =
            (Arc::clone(&state.prefetched), Arc::clone(&self.recipients));
        let (base, budget) = (state.number, state.prefetch_bytes);
        state.executor.spawn_until(
            async move {
                let Ok(reader) = archive.reader().await else { return };
                let recipients = async {
                    if let Some(known) = known {
                        return Some(known);
                    }
                    let (_, _, body) = reader.body_in(&request, block).await.ok()?;
                    let recipients = Arc::new(Self::recipients_of(&body.transactions));
                    remembered
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .put(block, Arc::clone(&recipients));
                    Some(recipients)
                };
                let (state, recipients) = tokio::join!(
                    prefetched.get_or_init(|| reader.prefetch_in(&request, base, budget)),
                    recipients
                );
                let Some(recipients) = recipients else { return };
                futures::stream::iter(recipients.iter().copied())
                    .for_each_concurrent(WARM_CONCURRENCY, |address| {
                        let request = &request;
                        async move {
                            let _ = reader.account_at_cached(request, state, address).await;
                        }
                    })
                    .await;
            },
            state.deadline,
        )
    }
}

impl<P> std::fmt::Debug for ExowareHistory<P> {
    /// The budget; the reader and provider are opaque.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExowareHistory")
            .field("call_budget", &self.call_budget)
            .field("trace_budget", &self.trace_budget)
            .finish_non_exhaustive()
    }
}

impl<P: ArchiveProvider> ExowareHistory<P> {
    /// Whether `pruned` holds for the node's retention: the cached boundary first (pruning
    /// only moves forward), then one read now.
    pub fn pruned_now(&self, pruned: impl Fn(&LocalRetention) -> bool) -> bool {
        let read = || LocalRetention::read(&self.provider);
        pruned(&self.retention.get(read)) || pruned(&self.retention.refresh(read))
    }

    /// Runs `fut` until `deadline`; past it the result is a store error naming `budget`.
    pub async fn until<T>(
        budget: Duration,
        deadline: Instant,
        fut: impl Future<Output = Result<T, ArchiveError>>,
    ) -> Result<T, ArchiveError> {
        tokio::time::timeout_at(deadline.into(), fut).await.map_err(|_| {
            ArchiveError::store("request", format!("execution budget of {budget:?} exceeded"))
        })?
    }

    /// Opens the archive request one execution at `number`/`hash` reads in, by `deadline` of
    /// `budget`, after checking that the archived header of `number` is `hash`.
    pub async fn begin_state(
        &self,
        number: u64,
        hash: B256,
        budget: Duration,
        deadline: Instant,
    ) -> Result<
        base_exoware_archive::ArchiveRequest<base_exoware_archive::ExowareSession>,
        ArchiveError,
    > {
        Self::until(budget, deadline, async {
            let reader = self.archive.reader().await?;
            let request = reader.begin().await?;
            let found = reader.header_hash_cached(&request, number).await?;
            if found != hash {
                return Err(ArchiveError::unavailable(
                    Family::BlockHash,
                    format!("archived block {number} has hash {found}, the node has {hash}"),
                ));
            }
            Ok(request)
        })
        .await
    }

    /// The verified archived block `number`, required to be `hash`.
    pub async fn archived_block(
        &self,
        number: u64,
        hash: B256,
    ) -> Result<RecoveredBlock<BaseBlock>, ArchiveError> {
        let block = self
            .archive
            .request(async |reader, request| reader.block_in(request, number).await)
            .await
            .map(|block| self.converter.prepare(block).block)?;
        if block.hash() != hash {
            return Err(ArchiveError::unavailable(
                Family::BlockHash,
                format!("archived block {number} has hash {}, the node has {hash}", block.hash()),
            ));
        }
        let recipients = Self::recipients_of(block.body().transactions());
        self.recipients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put(number, Arc::new(recipients));
        Ok(block)
    }

    /// Locates transaction `hash` in the archive and verifies the transaction at the located
    /// position hashes to it.
    pub async fn archived_location(&self, hash: B256) -> HashLookup<TransactionLocation> {
        let mut resolved = false;
        let outcome = self
            .archive
            .request(async |reader, request| {
                let Some((number, index)) = reader.locate_transaction_in(request, hash).await?
                else {
                    return Ok(None);
                };
                resolved = true;
                let tx = reader.transaction_at_in(request, hash, number, index).await?;
                Ok(Some((number, tx.block_hash, u64::from(index))))
            })
            .await;
        ArchiveHandle::<P>::classify(outcome, resolved)
    }
}

impl<P: ArchiveProvider> PrunedHistory<BaseBlock> for ExowareHistory<P> {
    /// Archived state for an execution the node refused as pruned. The whole execution,
    /// from `started` through its conclusion, has [`Self::budget`] of `kind`. A trace starts
    /// reading the accounts of the senders and recipients of block `number + 1`, which it
    /// replays, all at once instead of one by one as its transactions reach them.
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
            let request = Arc::new(
                self.begin_state(number, hash, budget, deadline)
                    .await
                    .map_err(PrunedHistoryError::new)?,
            );
            let failure = ExecutionFailure::default();
            let state = ArchiveStateProvider {
                number,
                archive: Arc::clone(&self.archive),
                request: Arc::clone(&request),
                provider: self.provider.clone(),
                executor: Arc::clone(&self.executor),
                deadline,
                failure: failure.clone(),
                prefetch_bytes: self.prefetch_bytes,
                prefetched: Arc::default(),
            };
            let warming = match kind {
                ExecutionKind::Trace => self.warm_replay(&state, number + 1),
                ExecutionKind::Call => None,
            };
            let archive = Arc::clone(&self.archive);
            let conclude = Box::pin(async move {
                if let Some(warming) = warming {
                    warming.abort();
                }
                let outcome = failure.get().map_or(Ok(()), Err);
                tokio::time::timeout_at(deadline.into(), async {
                    archive.reader().await?.conclude(&request, outcome).await
                })
                .await
                .map_err(|_| {
                    ArchiveError::store(
                        "request",
                        format!("execution budget of {budget:?} exceeded"),
                    )
                })
                .and_then(|concluded| concluded)
                .map_err(PrunedHistoryError::new)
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
            self.archived_block(number, hash)
                .await
                .map(|block| Some(Arc::new(block)))
                .map_err(PrunedHistoryError::new)
        })
    }

    /// The archive's location of a hash the node cannot place. On a node whose lookup is
    /// unpruned an unindexed hash is never mined in the archive's range, so it stays a local
    /// miss without a store call; once the archive is consulted, only a verified miss is
    /// `None` and an outage is 4444.
    fn transaction_location(
        &self,
        hash: B256,
    ) -> BoxFuture<'_, Result<Option<TransactionLocation>, PrunedHistoryError>> {
        Box::pin(async move {
            let indexed = self.provider.transaction_id(hash).ok().flatten().is_some();
            let read = || LocalRetention::read(&self.provider);
            let local = |retention: LocalRetention| {
                retention.hash_miss(false, None, indexed) == HashMiss::Local
            };
            // Pruning only moves forward: refresh a cached "unpruned" before trusting it.
            if local(self.retention.get(read)) && local(self.retention.refresh(read)) {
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
