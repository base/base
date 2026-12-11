//! Base-owned `eth_` poll-based filter handlers.
//!
//! A polled filter keeps a block cursor: the first block the next poll should deliver changes
//! for. The stock handler in the pinned Reth revision never moves that cursor back, so after an
//! L2 reorg the logs of the replacement blocks are never delivered: the logs the filter already
//! returned from the abandoned blocks stay with the client, and the blocks that replaced them
//! are never read by a later poll.
//!
//! This module replaces the stock filter endpoints with a handler that tracks, for every
//! installed block and log filter, the canonical hashes it has read. A poll first checks whether
//! the chain tip it last read is still canonical; if it is not, a reorg replaced blocks at or
//! below that tip, and the recorded hashes locate the fork, so the cursor moves back to the first
//! reorged height and the poll reports the replacement range. This mirrors what the node's
//! `eth_subscribe("logs")` stream does with the reverted and committed segments of a chain
//! notification, and needs no background task: the check runs in the poll itself, so a reorg
//! can never be missed because its notification was still queued.
//!
//! Everything else is delegated to the stock handler unchanged: log fetching (`eth_getLogs`,
//! `eth_getFilterLogs`), pending-transaction filters, and filter uninstallation. Only which
//! blocks a poll covers is decided here.
//!
//! The logs a filter already delivered from abandoned blocks are not re-sent with `removed`
//! set; clients see the replacement blocks' hashes and numbers in the next poll and can
//! reconcile. A reorg deeper than the recorded history (bounded at [`MAX_FILTER_HISTORY`]
//! blocks) rolls the cursor back to the oldest recorded height: the replacements the filter
//! covered are re-delivered, but replacements below that height are not re-sent to the filter.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::B256;
use alloy_rpc_types_eth::{
    Filter, FilterBlockOption, FilterChanges, FilterId, PendingTransactionFilterKind,
};
use jsonrpsee::{core::RpcResult, server::IdProvider};
use reth_chainspec::ChainInfo;
use reth_rpc::{EthFilter, eth::filter::EthFilterError};
use reth_rpc_eth_api::{EthFilterApiServer, RpcNodeCoreExt, RpcTypes};
use reth_rpc_eth_types::{EthApiError, EthSubscriptionIdProvider, logs_utils};
use reth_storage_api::{BlockHashReader, BlockIdReader, BlockNumReader};
use reth_tasks::Runtime;
use tokio::sync::Mutex;
use tracing::{debug, trace, warn};

/// How many canonical hashes a filter keeps, oldest first, to locate a reorg fork.
///
/// A reorg can only be rolled back over heights the filter has recorded; a reorg deeper than
/// this history moves the cursor back to the oldest recorded height instead, which re-delivers
/// some logs the client already saw. The devnet's L2 reorgs are tens of blocks deep, so this
/// bound leaves a wide margin over that.
const MAX_FILTER_HISTORY: usize = 4096;

/// A Base-owned polled filter.
#[derive(Debug)]
struct InstalledFilter {
    /// The first block the next poll should return changes for.
    cursor: u64,
    /// The last time this filter was polled.
    last_poll_timestamp: Instant,
    /// The log criteria of an `eth_newFilter` filter; `None` for a block filter.
    log_filter: Option<Filter>,
    /// The chain tip read by the last poll, as `(number, hash)`.
    tip: Option<(u64, B256)>,
    /// The canonical hashes read by past polls, keyed by block number, capped at
    /// [`MAX_FILTER_HISTORY`] entries.
    history: BTreeMap<u64, B256>,
}

impl InstalledFilter {
    /// Records the canonical hashes of `from..=to` and the new tip, replacing any entries a
    /// rollback re-reads.
    fn record_range(&mut self, from: u64, hashes: &[B256]) {
        let to = from + hashes.len() as u64;
        // Replace any previously recorded hashes in this range with the ones just read; keep
        // the older history below the range for fork detection. A rollback re-reads from a lower
        // height, so entries above it are dropped from the back, not scanned.
        while self.history.last_key_value().is_some_and(|(&number, _)| number >= from) {
            self.history.pop_last();
        }
        for (offset, hash) in hashes.iter().enumerate() {
            self.history.insert(from + offset as u64, *hash);
        }
        if let Some(last) = hashes.last() {
            self.tip = Some((to - 1, *last));
        }
        while self.history.len() > MAX_FILTER_HISTORY {
            self.history.pop_first();
        }
    }

    /// Whether the recorded parent of the block the cursor points at is still canonical.
    ///
    /// A poll's range starts at the cursor, whose parent the filter read in a previous poll; if
    /// that parent is no longer canonical, a reorg replaced blocks below the cursor after the
    /// poll's tip check, and the range it is about to read belongs to a chain the filter's
    /// history cannot reconcile with what it already delivered.
    fn anchor_below_cursor_is_canonical<P>(&self, provider: &P) -> Result<bool, EthFilterError>
    where
        P: BlockHashReader,
    {
        // The block below the cursor is its parent; genesis has none.
        let Some(parent) = self.cursor.checked_sub(1) else { return Ok(true) };
        let Some(&recorded) = self.history.get(&parent) else {
            // Nothing recorded below the cursor (fresh filter or pruned history): no anchor to
            // validate.
            return Ok(true);
        };
        let canonical = provider.block_hash(parent).map_err(EthFilterError::from)?;
        Ok(canonical.is_some_and(|hash| hash == recorded))
    }

    /// Moves the cursor back to the first reorged block, using the recorded hashes to find the
    /// fork.
    ///
    /// The recorded tip hash tells whether anything at or below the recorded tip changed; the
    /// recorded hashes then locate the fork: the highest recorded height whose hash is still
    /// canonical is the last block the two chains share, so the fork is the block above it.
    fn rollback_over_reorg<P>(&mut self, provider: &P) -> Result<(), EthFilterError>
    where
        P: BlockHashReader,
    {
        let Some((tip_number, tip_hash)) = self.tip else { return Ok(()) };

        let tip_canonical = provider
            .block_hash(tip_number)
            .map_err(EthFilterError::from)?
            .is_some_and(|hash| hash == tip_hash);
        if tip_canonical {
            return Ok(());
        }

        // The chain at or below the recorded tip was replaced. Find the highest recorded height
        // that is still canonical; blocks above it were reorged.
        let mut fork = None;
        for (number, hash) in self.history.iter().rev() {
            let canonical = provider.block_hash(*number).map_err(EthFilterError::from)?;
            if canonical.is_some_and(|h| h == *hash) {
                fork = Some(number + 1);
                break;
            }
        }

        let target = match fork {
            Some(fork) => fork,
            None => {
                // The reorg reaches below every recorded height: fall back to the oldest
                // recorded block, which re-delivers part of the range the filter already
                // returned.
                let oldest = self.history.keys().next().copied().unwrap_or(tip_number);
                warn!(
                    target: "rpc::eth::filter",
                    oldest_recorded = oldest,
                    "reorg deeper than the filter's recorded history"
                );
                oldest
            }
        };

        if target < self.cursor {
            trace!(
                target: "rpc::eth::filter",
                from = self.cursor,
                to = target,
                "rolling filter cursor back over reorg"
            );
            self.cursor = target;
        }
        Ok(())
    }
}

/// A Base `eth_` poll-based filter handler that survives reorgs.
///
/// Wraps the stock [`EthFilter`] the node built; everything except cursor placement is delegated
/// to it. Block and log filters are tracked here with their own cursors, while
/// pending-transaction filters stay entirely with the stock handler.
#[derive(Debug, Clone)]
pub struct BaseEthFilter<Eth: reth_rpc_eth_api::EthApiTypes> {
    /// The stock filter handler the node built, used for everything but cursor placement.
    stock: EthFilter<Eth>,
    /// The `eth_` API the stock handler serves, for provider access.
    eth_api: Eth,
    /// Installed block and log filters. Each entry is locked for the duration of its own poll,
    /// so a slow poll of one filter never delays another.
    filters: Arc<Mutex<HashMap<FilterId, Arc<Mutex<InstalledFilter>>>>>,
}

impl<Eth> BaseEthFilter<Eth>
where
    Eth: reth_rpc_eth_api::FullEthApiTypes<Provider: BlockNumReader + BlockHashReader>
        + reth_rpc_eth_api::helpers::LoadReceipt
        + reth_rpc_eth_api::helpers::EthBlocks
        + RpcNodeCoreExt,
{
    /// Wraps the stock handler.
    ///
    /// Filters that have not been polled within `stale_filter_ttl` are dropped by a background
    /// task, matching the stock handler's behavior.
    pub fn new(stock: EthFilter<Eth>, eth_api: Eth, task_spawner: Runtime) -> Self {
        // Evict unpolled filters on the stock handler's own schedule: the CLI does not
        // configure the TTL, so a pending-transaction filter delegated to the stock registry
        // and a Base-owned block or log filter live equally long.
        let stale_filter_ttl = reth_rpc_eth_types::EthFilterConfig::default().stale_filter_ttl;
        let this = Self { stock, eth_api, filters: Arc::new(Mutex::new(HashMap::default())) };
        let cleanup = stale_filter_cleanup(Arc::clone(&this.filters), stale_filter_ttl);
        task_spawner.spawn_critical_task("base-eth-filter-stale-filters-clean", cleanup);

        this
    }

    /// Installs a filter whose first poll covers blocks from `install_head` on (the head
    /// itself for log filters, one past the head for block filters, whose first poll must not
    /// re-report the already-existing head).
    async fn install(
        &self,
        install_head: u64,
        tip: (u64, B256),
        log_filter: Option<Filter>,
    ) -> RpcResult<FilterId> {
        let id = subscription_id_to_filter_id(EthSubscriptionIdProvider::default().next_id());
        let (tip_number, tip_hash) = tip;
        // The installation head anchors fork detection: a later reorg that reaches back
        // through it must roll the cursor below the first poll's range, which only a recorded
        // hash of the head can locate. Its parent is recorded too, so a reorg of the head
        // alone — a routine head reorg before the first poll — is located by the fork scan
        // instead of falling back to the oldest recorded height. The parent read is
        // best-effort: if it fails, the head's own anchor still detects any reorg through
        // the head, and a reorg below an unrecorded parent is simply not rolled over, like
        // any reorg deeper than the recorded history.
        let mut history = BTreeMap::default();
        history.insert(tip_number, tip_hash);
        if let Some((parent, hash)) = tip_number.checked_sub(1).and_then(|parent| {
            self.eth_api.provider().block_hash(parent).ok().flatten().map(|hash| (parent, hash))
        }) {
            history.insert(parent, hash);
        }
        self.filters.lock().await.insert(
            id.clone(),
            Arc::new(Mutex::new(InstalledFilter {
                cursor: install_head,
                last_poll_timestamp: Instant::now(),
                log_filter,
                tip: Some(tip),
                history,
            })),
        );
        Ok(id)
    }

    /// Returns the installed filter with the given id, if it is one we installed.
    async fn installed(&self, id: &FilterId) -> Option<Arc<Mutex<InstalledFilter>>> {
        self.filters.lock().await.get(id).cloned()
    }

    /// Serves `eth_getFilterChanges` for a Base-owned filter.
    ///
    /// The poll covers `cursor..=head` after moving the cursor back over any reorg that replaced
    /// blocks it already covered. The cursor advances only after the changes were fetched, so a
    /// failed poll is retried over the same range.
    async fn filter_changes_for(
        &self,
        filter: Arc<Mutex<InstalledFilter>>,
    ) -> RpcResult<FilterChanges<RpcTransactionOf<Eth>, LogOf<Eth>>> {
        let mut filter = filter.lock().await;
        filter.last_poll_timestamp = Instant::now();

        let provider = self.eth_api.provider();
        let info = provider.chain_info().map_err(EthFilterError::from)?;
        let best_number = info.best_number;

        filter.rollback_over_reorg(provider)?;
        if filter.cursor > best_number {
            return Ok(FilterChanges::Empty);
        }

        let start = filter.cursor;
        // A log filter's hashes are bookkeeping, not the response: only the most recent
        // [`MAX_FILTER_HISTORY`] of them are ever kept, so the poll reads just that window
        // instead of the whole gap since the last poll — a gap that `eth_getFilterLogs` keeps
        // alive without moving the cursor can otherwise grow unbounded. The log fetch still
        // covers the full range; only the hash read is windowed. Block filters return their
        // hashes to the client and read the full range, as the stock handler does.
        let window_start = if filter.log_filter.is_some() {
            start.max(best_number.saturating_sub(MAX_FILTER_HISTORY as u64 - 1))
        } else {
            start
        };
        let hashes =
            provider.canonical_hashes_range(window_start, best_number + 1).map_err(|err| {
                debug!(
                    target: "rpc::eth::filter",
                    from = window_start,
                    to = best_number,
                    error = %err,
                    "canonical hash range read failed"
                );
                EthFilterError::EthAPIError(EthApiError::HeaderRangeNotFound(
                    window_start.into(),
                    (best_number + 1).into(),
                ))
            })?;
        // A range that came back shorter than requested means the chain shrank between the head
        // read and this read (a reorg to a shorter chain). Advancing on a partial range would
        // move the cursor past blocks the filter never reported; instead, deliver nothing now
        // and re-poll the same range against the new chain.
        if hashes.len() != (best_number - window_start + 1) as usize {
            debug!(
                target: "rpc::eth::filter",
                from = start,
                to = best_number,
                returned = hashes.len(),
                "canonical hash range shrank during the poll"
            );
            return Ok(FilterChanges::Empty);
        }
        // A reorg can land between the tip check above and the range read, where the range
        // would silently return the replacement hashes: the parent of the range's first block
        // is the last block the filter's cursor stands on, and it cannot have changed without
        // a reorg below the cursor. Re-check that recorded hash against the canonical chain
        // before committing the range; on a mismatch, deliver nothing and let the next poll
        // roll the cursor back over the reorg it will then detect.
        if !filter.anchor_below_cursor_is_canonical(provider)? {
            return Ok(FilterChanges::Empty);
        }
        // A reorg can also land between the range read and here. The range read's last hash is
        // what the new tip would be: if it no longer matches the canonical hash at that
        // height, the chain moved under the poll, so deliver nothing and let the next poll
        // reconcile (its tip check will roll the cursor back over whatever replaced it).
        if let Some(last) = hashes.last() {
            let head_canonical = provider
                .block_hash(best_number)
                .map_err(EthFilterError::from)?
                .is_some_and(|hash| hash == *last);
            if !head_canonical {
                return Ok(FilterChanges::Empty);
            }
        }

        match filter.log_filter.clone() {
            Some(criteria) => {
                // Resolve the criteria's own bounds first: those errors are deterministic (a
                // toBlock below the cursor stays below it forever, a blockHash that is not on
                // this chain never will be, bounds past the head are the client's criteria), so
                // the cursor moves past the failed range like the stock handler's pre-fetch
                // advance and the error reaches the client — retrying would only re-read a
                // growing range.
                let resolved = self.resolve_log_range(criteria.clone(), start, info);
                let logs = match resolved {
                    Err(err) => {
                        filter.record_range(window_start, &hashes);
                        filter.cursor = best_number + 1;
                        return Err(err);
                    }
                    Ok(bounded) => match self.fetch_resolved_logs(bounded).await {
                        Ok(logs) => logs,
                        Err(err) => {
                            // Like the stock handler, which advances its cursor before
                            // fetching: a range the response limits cannot cover will never
                            // shrink by retrying (every later poll adds the new blocks on
                            // top), so past the failed range the cursor goes and the client is
                            // told the range to fetch itself. Only these terminal errors
                            // advance; anything else (a transient provider failure) is
                            // retried over the same range on the next poll.
                            if is_query_limit_error(&err) {
                                filter.record_range(window_start, &hashes);
                                filter.cursor = best_number + 1;
                            }
                            return Err(err);
                        }
                    },
                };
                // The cursor and the recorded hashes advance together, only after the changes
                // were delivered: a failed fetch leaves the filter entirely at its last good
                // poll, so the range is retried.
                filter.record_range(window_start, &hashes);
                filter.cursor = best_number + 1;
                Ok(FilterChanges::Logs(logs))
            }
            None => {
                filter.record_range(window_start, &hashes);
                filter.cursor = best_number + 1;
                Ok(FilterChanges::Hashes(hashes))
            }
        }
    }

    /// Resolves the filter's own block bounds against the poll's range and head, producing
    /// the numeric criteria the stock log fetch runs with.
    ///
    /// Mirrors the stock handler's polling logic: an explicit `fromBlock`/`toBlock` is used
    /// as given (the stock handler refetches the criteria's range on every poll), a missing
    /// bound takes the poll's start or the head this poll validated — never a fresh head —
    /// and `blockHash` keeps its exact-block semantics.
    fn resolve_log_range(
        &self,
        criteria: Filter,
        poll_start: u64,
        poll_info: ChainInfo,
    ) -> RpcResult<Filter> {
        let (from_block_number, to_block_number) = match criteria.block_option {
            FilterBlockOption::Range { from_block, to_block } => {
                // Head-relative tags resolve against the head this poll validated, not a
                // fresh one: a block committed after the poll's head read must not widen the
                // range the poll already checked, and must not turn a `latest` bound into a
                // range-past-head error. `latest` is the poll head itself; `safe` and
                // `finalized` still resolve through the provider (their true numbers are
                // fork-choice state, not derivable from the poll) but are capped at the poll
                // head so a fresher read cannot widen the range either. Other tags (earliest,
                // pending, and explicit numbers) resolve through the provider like the stock
                // handler.
                let resolve = |num: BlockNumberOrTag| match num {
                    BlockNumberOrTag::Latest => Ok(Some(poll_info.best_number)),
                    tag @ (BlockNumberOrTag::Safe | BlockNumberOrTag::Finalized) => {
                        let resolved = self
                            .eth_api
                            .provider()
                            .convert_block_number(tag)
                            .map_err(EthFilterError::from)?;
                        Ok(resolved.map(|number| number.min(poll_info.best_number)))
                    }
                    other => self
                        .eth_api
                        .provider()
                        .convert_block_number(other)
                        .map_err(EthFilterError::from),
                };
                let from = from_block.map(resolve).transpose()?.flatten();
                let to = to_block.map(resolve).transpose()?.flatten();
                let (from, to) =
                    logs_utils::get_filter_block_range(from, to, poll_start, poll_info)
                        .map_err(EthFilterError::from)?;
                (from, to)
            }
            FilterBlockOption::AtBlockHash(block_hash) => {
                // blockHash is equivalent to fromBlock = toBlock = the block number with that
                // hash, and the stock handler keeps that exact-block semantics when polling.
                let number = self
                    .eth_api
                    .provider()
                    .block_number(block_hash)
                    .map_err(EthFilterError::from)?
                    .ok_or(EthFilterError::EthAPIError(EthApiError::HeaderNotFound(
                        block_hash.into(),
                    )))?;
                // The stock handler resolves the pinned block on every poll; this matches
                // that behavior exactly.
                (number, number)
            }
        };
        // The same pruned-history check the stock fetch runs for both criteria shapes: a
        // block whose number is below the prune point is permanently unfetchable, so the
        // error is terminal for the poll's range (the cursor moves past it, like stock's
        // pre-fetch advance).
        let earliest_block =
            self.eth_api.provider().earliest_block_number().map_err(EthFilterError::from)?;
        if from_block_number < earliest_block {
            return Err(EthFilterError::EthAPIError(EthApiError::PrunedHistoryUnavailable {
                requested: from_block_number,
                earliest_available: earliest_block,
            })
            .into());
        }
        let mut bounded = criteria;
        bounded.block_option = FilterBlockOption::Range {
            from_block: Some(BlockNumberOrTag::Number(from_block_number)),
            to_block: Some(BlockNumberOrTag::Number(to_block_number)),
        };
        Ok(bounded)
    }

    /// Runs the resolved numeric criteria through the stock handler's log fetch.
    async fn fetch_resolved_logs(&self, bounded: Filter) -> RpcResult<Vec<LogOf<Eth>>> {
        EthFilterApiServer::logs(&self.stock, bounded).await
    }
}

/// Drops filters that have not been polled within the TTL, like the stock handler does.
async fn stale_filter_cleanup(
    filters: Arc<Mutex<HashMap<FilterId, Arc<Mutex<InstalledFilter>>>>>,
    stale_filter_ttl: Duration,
) {
    let mut interval =
        tokio::time::interval_at(tokio::time::Instant::now() + stale_filter_ttl, stale_filter_ttl);
    loop {
        interval.tick().await;
        let now = Instant::now();

        // Snapshot the registry, then age each filter under its own lock: a poll holds its
        // filter's lock across the fetch, so eviction must not hold the map waiting on one.
        let entries: Vec<_> = filters
            .lock()
            .await
            .iter()
            .map(|(id, filter)| (id.clone(), Arc::clone(filter)))
            .collect();
        for (id, filter) in entries {
            // A concurrent poll can set `last_poll_timestamp` to a time after `now` was
            // captured (the lock below waits for that poll); `now - last_poll_timestamp` is
            // then a reversed subtraction, which `Duration` subtraction saturates to zero
            // today but is documented as possibly panicking in a future std — and this loop
            // runs as a critical task, so it must never panic.
            if now.saturating_duration_since(filter.lock().await.last_poll_timestamp)
                < stale_filter_ttl
            {
                continue;
            }
            // Recheck under the map lock so a filter polled between the check and the removal
            // is kept; a poll still holding the filter's lock is in flight, so the filter is
            // live.
            let mut map = filters.lock().await;
            let stale = filter.try_lock().is_ok_and(|state| {
                now.saturating_duration_since(state.last_poll_timestamp) >= stale_filter_ttl
            });
            if stale {
                trace!(target: "rpc::eth::filter", filter_id = ?id, "evict stale filter");
                map.remove(&id);
            }
        }
    }
}

/// Converts a jsonrpsee subscription id into a filter id.
fn subscription_id_to_filter_id(id: jsonrpsee_types::SubscriptionId<'_>) -> FilterId {
    match id {
        jsonrpsee_types::SubscriptionId::Num(n) => FilterId::Num(n),
        jsonrpsee_types::SubscriptionId::Str(s) => FilterId::Str(s.into_owned()),
    }
}

/// Whether an error returned by the stock log fetch is one of the response-limit errors that
/// will fail the same way on every retry (`QueryExceedsMaxResults` or
/// `QueryExceedsMaxBlocks`): the range a poll covers only grows, so the client is told the
/// range to fetch itself and the filter moves on.
fn is_query_limit_error(err: &jsonrpsee_types::error::ErrorObject<'_>) -> bool {
    // The typed error crosses the jsonrpsee boundary with code -32602 (invalid params), so
    // detect it by its message text, which the stock handler's `Display` defines.
    err.code() == jsonrpsee_types::error::INVALID_PARAMS_CODE
        && (err.message().starts_with("query exceeds max results")
            || err.message().starts_with("query exceeds max block range"))
}

/// The stock handler's transaction type.
type RpcTransactionOf<Eth> =
    <<Eth as reth_rpc_eth_api::EthApiTypes>::NetworkTypes as RpcTypes>::TransactionResponse;

/// The stock handler's log type.
type LogOf<Eth> = <<Eth as reth_rpc_eth_api::EthApiTypes>::NetworkTypes as RpcTypes>::Log;

#[async_trait::async_trait]
impl<Eth> EthFilterApiServer<RpcTransactionOf<Eth>, LogOf<Eth>> for BaseEthFilter<Eth>
where
    Eth: reth_rpc_eth_api::FullEthApiTypes<Provider: BlockNumReader + BlockHashReader>
        + reth_rpc_eth_api::helpers::LoadReceipt
        + reth_rpc_eth_api::helpers::EthBlocks
        + RpcNodeCoreExt,
    reth_rpc::EthFilter<Eth>: EthFilterApiServer<RpcTransactionOf<Eth>, LogOf<Eth>>,
{
    /// Handler for `eth_newFilter`
    async fn new_filter(&self, filter: Filter) -> RpcResult<FilterId> {
        trace!(target: "rpc::eth", "Serving eth_newFilter");
        // The head number and hash are read together: the install can never see a head
        // whose hash a reorg already replaced between two separate reads.
        let info = self.eth_api.provider().chain_info().map_err(EthFilterError::from)?;
        self.install(info.best_number, (info.best_number, info.best_hash), Some(filter)).await
    }

    /// Handler for `eth_newBlockFilter`
    async fn new_block_filter(&self) -> RpcResult<FilterId> {
        trace!(target: "rpc::eth", "Serving eth_newBlockFilter");
        // A block filter reports hashes of blocks created after it was installed; the first
        // poll covers blocks after the installation head, so the head itself is not
        // re-reported as new. The installation head is still recorded as the tip and in the
        // history, so a reorg through it is detected and rolled back like any other reorg.
        // The number and hash are read together, so the anchor is always the head the
        // install saw.
        let info = self.eth_api.provider().chain_info().map_err(EthFilterError::from)?;
        self.install(info.best_number + 1, (info.best_number, info.best_hash), None).await
    }

    /// Handler for `eth_newPendingTransactionFilter`
    async fn new_pending_transaction_filter(
        &self,
        kind: Option<PendingTransactionFilterKind>,
    ) -> RpcResult<FilterId> {
        trace!(target: "rpc::eth", "Serving eth_newPendingTransactionFilter");
        // Pending-transaction filters are a stream drain, not a block cursor; the stock handler
        // already serves them correctly.
        EthFilterApiServer::new_pending_transaction_filter(&self.stock, kind).await
    }

    /// Handler for `eth_getFilterChanges`
    async fn filter_changes(
        &self,
        id: FilterId,
    ) -> RpcResult<FilterChanges<RpcTransactionOf<Eth>, LogOf<Eth>>> {
        trace!(target: "rpc::eth", "Serving eth_getFilterChanges");
        // A filter we installed is one we poll; everything else (pending-transaction filters
        // and unknown ids) is delegated to the stock handler, which answers unknown ids with
        // the same filter-not-found error it always did.
        if let Some(filter) = self.installed(&id).await {
            return self.filter_changes_for(filter).await;
        }
        EthFilterApiServer::filter_changes(&self.stock, id).await
    }

    /// Returns an array of all logs matching filter with given id.
    ///
    /// Returns an error if no matching log filter exists.
    ///
    /// Handler for `eth_getFilterLogs`
    async fn filter_logs(&self, id: FilterId) -> RpcResult<Vec<LogOf<Eth>>> {
        trace!(target: "rpc::eth", "Serving eth_getFilterLogs");
        if let Some(installed) = self.installed(&id).await {
            // Read the criteria and mark the poll under the filter's lock, then release it:
            // the log fetch can be a long range query and must not hold up polls or eviction
            // for this filter.
            let criteria = {
                let mut state = installed.lock().await;
                // Like the stock handler, count an eth_getFilterLogs call as a poll, so a
                // filter that is only read through this method is not evicted as stale.
                if state.log_filter.is_some() {
                    state.last_poll_timestamp = Instant::now();
                }
                state.log_filter.clone()
            };
            if let Some(criteria) = criteria {
                return EthFilterApiServer::logs(&self.stock, criteria).await;
            }
        }
        EthFilterApiServer::filter_logs(&self.stock, id).await
    }

    /// Uninstalls filter.
    ///
    /// Handler for `eth_uninstallFilter`
    async fn uninstall_filter(&self, id: FilterId) -> RpcResult<bool> {
        trace!(target: "rpc::eth", "Serving eth_uninstallFilter");
        // The filter was tracked by either this handler or the stock one; report whether either
        // had it.
        let uninstalled_here = self.filters.lock().await.remove(&id).is_some();
        let uninstalled_stock = EthFilterApiServer::uninstall_filter(&self.stock, id).await?;
        Ok(uninstalled_here || uninstalled_stock)
    }

    /// Returns logs matching given filter object.
    ///
    /// Handler for `eth_getLogs`
    async fn logs(&self, filter: Filter) -> RpcResult<Vec<LogOf<Eth>>> {
        trace!(target: "rpc::eth", "Serving eth_getLogs");
        EthFilterApiServer::logs(&self.stock, filter).await
    }
}

#[cfg(test)]
mod tests {
    //! Tests assert the RPC contract of a polled filter across a reorg: a poll must report the
    //! replacement blocks the filter's cursor already moved past, without depending on the
    //! implementation's bookkeeping.

    use std::sync::Arc;

    use alloy_consensus::{BlockBody, Header, Receipt};
    use alloy_eips::BlockNumberOrTag;
    use alloy_primitives::{Address, B256, Bytes, Log, LogData, U256, logs_bloom};
    use alloy_rpc_types_eth::{Filter, FilterChanges};
    use base_common_consensus::{
        BaseBlock, BasePrimitives, BaseReceipt, BaseTxEnvelope, DepositReceipt, TxDeposit,
    };
    use base_common_rpc_types::BaseRpcTypes;
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_payload_builder::BasePayloadTypes;
    use base_execution_txpool::BasePooledTransaction;
    use reth_chain_state::{ExecutedBlock, NewCanonicalChain};
    use reth_chainspec::ChainInfo;
    use reth_execution_types::{BlockExecutionOutput, BlockExecutionResult};
    use reth_network_api::noop::NoopNetwork;
    use reth_node_api::{NodeTypes, NodeTypesWithDB, NodeTypesWithDBAdapter};
    use reth_primitives_traits::{RecoveredBlock, SealedBlock};
    use reth_provider::{
        BlockWriter,
        providers::BlockchainProvider,
        test_utils::{MockNodeTypesWithDB, create_test_provider_factory_with_node_types},
    };
    use reth_rpc::EthApi;
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::{EthFilterApiServer, node::RpcNodeCoreAdapter};
    use reth_rpc_eth_types::{EthFilterConfig, builder::config::PendingBlockKind};
    use reth_storage_api::{BlockNumReader, EmptyBodyStorage};
    use reth_tasks::Runtime;
    use reth_transaction_pool::noop::NoopTransactionPool;
    use reth_trie_common::SortedTrieData;

    use super::BaseEthFilter;
    use crate::{
        BaseEthApi, BaseTimeCache,
        eth::{
            filter::MAX_FILTER_HISTORY, receipt::BaseReceiptConverter,
            transaction::BaseTxInfoMapper,
        },
    };

    #[derive(Debug, Clone, Default)]
    struct TestBaseNodeTypes;

    impl NodeTypes for TestBaseNodeTypes {
        type Primitives = BasePrimitives;
        type ChainSpec = BaseChainSpec;
        type Storage = EmptyBodyStorage<BaseTxEnvelope, Header>;
        type Payload = BasePayloadTypes;
    }

    type TestProvider = BlockchainProvider<
        NodeTypesWithDBAdapter<TestBaseNodeTypes, <MockNodeTypesWithDB as NodeTypesWithDB>::DB>,
    >;
    type TestEvmConfig = BaseEvmConfig<BaseChainSpec>;
    type TestNode = RpcNodeCoreAdapter<
        TestProvider,
        NoopTransactionPool<BasePooledTransaction>,
        NoopNetwork,
        TestEvmConfig,
    >;
    type TestRpcConvert = RpcConverter<
        BaseRpcTypes,
        TestEvmConfig,
        BaseReceiptConverter<TestProvider>,
        (),
        BaseTxInfoMapper<TestProvider>,
    >;

    /// The hash of the mainnet genesis header, the parent of the first test block.
    fn genesis_hash() -> B256 {
        BaseChainSpec::mainnet().sealed_genesis_header().hash()
    }

    /// Builds a minimal executed block with one log-emitting deposit transaction carrying the
    /// given topic, so replacement blocks are distinguishable from the blocks they replaced.
    fn make_executed_block(
        number: u64,
        parent_hash: B256,
        emitter: Address,
        topic: B256,
    ) -> ExecutedBlock<BasePrimitives> {
        let log = Log {
            address: emitter,
            data: LogData::new_unchecked(vec![topic], Bytes::from_static(&[0xaa])),
        };
        let bloom = logs_bloom([&log]);

        let log_tx: BaseTxEnvelope = TxDeposit {
            source_hash: B256::with_last_byte(number as u8),
            to: alloy_primitives::TxKind::Call(emitter),
            ..Default::default()
        }
        .into();

        let header = Header {
            number,
            parent_hash,
            timestamp: 1_000 + number * 2,
            logs_bloom: bloom,
            ..Default::default()
        };
        let block = BaseBlock {
            header,
            body: BlockBody { transactions: vec![log_tx], ..Default::default() },
        };
        let sealed = SealedBlock::seal_slow(block);
        let senders = vec![Address::ZERO];
        let recovered = Arc::new(RecoveredBlock::new_sealed(sealed, senders));

        let log_receipt = BaseReceipt::Deposit(DepositReceipt {
            inner: Receipt { status: true.into(), cumulative_gas_used: 21_000, logs: vec![log] },
            deposit_nonce: Some(number),
            deposit_receipt_version: Some(1),
        });
        let output = Arc::new(BlockExecutionOutput {
            result: BlockExecutionResult { receipts: vec![log_receipt], ..Default::default() },
            ..Default::default()
        });

        ExecutedBlock::new(recovered, output, SortedTrieData::default())
    }

    /// Commits the given blocks on top of genesis and returns the provider over them.
    fn provider_with_chain(
        blocks: Vec<ExecutedBlock<BasePrimitives>>,
    ) -> (TestProvider, Arc<BaseChainSpec>) {
        let chain_spec = Arc::new(BaseChainSpec::mainnet());
        let factory = create_test_provider_factory_with_node_types::<TestBaseNodeTypes>(
            Arc::clone(&chain_spec),
        );
        let genesis = chain_spec.sealed_genesis_header();
        let genesis_block = RecoveredBlock::new_sealed(
            SealedBlock::from_sealed_parts(genesis, BlockBody::default()),
            vec![],
        );
        let writer = factory.provider_rw().expect("db writer should open");
        writer.insert_block(&genesis_block).expect("genesis block should insert");
        writer.commit().expect("genesis commit should succeed");

        let head =
            blocks.last().expect("at least one block").recovered_block().clone_sealed_header();
        let provider = BlockchainProvider::with_latest(factory, head.clone())
            .expect("provider should initialize");
        let in_memory = provider.canonical_in_memory_state();
        in_memory.update_chain(NewCanonicalChain::Commit { new: blocks });
        in_memory.set_canonical_head(head);
        (provider, chain_spec)
    }

    /// Builds the Base `eth_` API and the Base-owned filter handler over the provider, with
    /// the given stock filter config for the query limits.
    fn build_base_filter_with_config(
        provider: TestProvider,
        chain_spec: Arc<BaseChainSpec>,
        config: EthFilterConfig,
    ) -> BaseEthFilter<BaseEthApi<TestNode, TestRpcConvert>> {
        let base_time = BaseTimeCache::default();
        let converter =
            RpcConverter::new(BaseReceiptConverter::new(provider.clone(), base_time.clone()))
                .with_mapper(BaseTxInfoMapper::new(provider.clone(), base_time.clone()));
        let inner = EthApi::builder(
            provider,
            NoopTransactionPool::new(),
            NoopNetwork::default(),
            BaseEvmConfig::base(chain_spec),
        )
        .with_rpc_converter(converter)
        .pending_block_kind(PendingBlockKind::None)
        .build_inner();
        let api = BaseEthApi::new(inner, None, U256::ZERO, base_time);
        let stock = reth_rpc::EthFilter::new(api.clone(), config, Runtime::test());
        BaseEthFilter::new(stock, api, Runtime::test())
    }

    /// Builds the Base `eth_` API and the Base-owned filter handler over the provider.
    fn build_base_filter(
        provider: TestProvider,
        chain_spec: Arc<BaseChainSpec>,
    ) -> BaseEthFilter<BaseEthApi<TestNode, TestRpcConvert>> {
        build_base_filter_with_config(provider, chain_spec, EthFilterConfig::default())
    }

    /// Commits a replacement chain segment for a reorg, as the engine does when a forkchoice
    /// update replaces blocks the node had already made canonical.
    fn apply_reorg(
        provider: &TestProvider,
        new: Vec<ExecutedBlock<BasePrimitives>>,
        old: Vec<ExecutedBlock<BasePrimitives>>,
    ) {
        let in_memory = provider.canonical_in_memory_state();
        let update = NewCanonicalChain::Reorg { new, old };
        let notification = update.to_chain_notification();
        in_memory.update_chain(update);
        let tip = notification.committed().tip().clone_sealed_header();
        in_memory.set_canonical_head(tip);
        in_memory.notify_canon_state(notification);
    }

    /// A log filter polled across a reorg must report the replacement blocks' logs.
    #[tokio::test]
    async fn log_filter_reports_replacement_blocks_after_reorg() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // Canonical chain: genesis -> 1 (topic A).
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);

        // Installed at head 1: the first poll reports the install head's log, as the stock
        // handler does.
        let id =
            EthFilterApiServer::new_filter(&filter, Filter::new().address(emitter)).await.unwrap();
        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].inner.block_hash, Some(block_one.recovered_block().hash()));
        assert_eq!(logs[0].inner.block_number, Some(1));

        // Block 2 arrives on top; the next poll reports its log.
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        provider
            .canonical_in_memory_state()
            .update_chain(NewCanonicalChain::Commit { new: vec![block_two.clone()] });
        provider
            .canonical_in_memory_state()
            .set_canonical_head(block_two.recovered_block().clone_sealed_header());

        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].inner.block_hash, Some(block_two.recovered_block().hash()));
        assert_eq!(logs[0].inner.block_number, Some(2));

        // A reorg replaces block 2 with a different block 2'. The filter's cursor has already
        // moved past height 2, and the poll must still report the replacement block's log; the
        // stock handler returns nothing here.
        let replacement_topic = B256::with_last_byte(0x02);
        let block_two_prime =
            make_executed_block(2, block_one.recovered_block().hash(), emitter, replacement_topic);
        apply_reorg(&provider, vec![block_two_prime.clone()], vec![block_two.clone()]);

        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        assert_eq!(logs.len(), 1, "the poll after a reorg must report the replacement block's log");
        assert_eq!(logs[0].inner.block_hash, Some(block_two_prime.recovered_block().hash()));
        assert_eq!(logs[0].inner.topics(), &[replacement_topic]);

        // The poll after that is empty: the cursor has caught up with the new chain.
        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        assert!(matches!(changes, FilterChanges::Empty));
    }

    /// A log filter polled after a reorg that reaches below its recent polls must report
    /// every replacement block it covered, re-reading them from the fork down to the new head.
    #[tokio::test]
    async fn log_filter_reports_deep_reorg_below_recent_polls() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // Canonical chain: genesis -> 1 (topic A).
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);

        // Installed at head 1: the first poll reports the install head's log.
        let id =
            EthFilterApiServer::new_filter(&filter, Filter::new().address(emitter)).await.unwrap();
        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].inner.block_hash, Some(block_one.recovered_block().hash()));

        // Block 2 arrives on top; the next poll reports its log, so the filter has now read
        // blocks 1 and 2.
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        provider
            .canonical_in_memory_state()
            .update_chain(NewCanonicalChain::Commit { new: vec![block_two.clone()] });
        provider
            .canonical_in_memory_state()
            .set_canonical_head(block_two.recovered_block().clone_sealed_header());

        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].inner.block_hash, Some(block_two.recovered_block().hash()));

        // A reorg replaces both blocks: 1' and 2' carry a different topic. The next poll must
        // report both replacement blocks' logs, in order.
        let replacement_topic = B256::with_last_byte(0x03);
        let block_one_prime = make_executed_block(1, genesis_hash(), emitter, replacement_topic);
        let block_two_prime = make_executed_block(
            2,
            block_one_prime.recovered_block().hash(),
            emitter,
            replacement_topic,
        );
        apply_reorg(
            &provider,
            vec![block_one_prime.clone(), block_two_prime.clone()],
            vec![block_one.clone(), block_two.clone()],
        );

        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        assert_eq!(
            logs.len(),
            2,
            "the poll after a deep reorg must report every replacement block"
        );
        assert_eq!(logs[0].inner.block_hash, Some(block_one_prime.recovered_block().hash()));
        assert_eq!(logs[1].inner.block_hash, Some(block_two_prime.recovered_block().hash()));
        assert_eq!(logs[0].inner.topics(), &[replacement_topic]);
        assert_eq!(logs[1].inner.topics(), &[replacement_topic]);

        // The poll after that is empty.
        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        assert!(matches!(changes, FilterChanges::Empty));
    }

    /// A log filter with a `fromBlock` bound keeps that bound across polls: a poll covers the
    /// blocks since the last one, but never reports logs below the criteria's own range.
    #[tokio::test]
    async fn log_filter_poll_respects_from_block_criteria() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // Canonical chain: genesis -> 1 -> 2 (topic A).
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one, block_two.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);

        // The criteria starts at block 2, so the first poll must skip block 1's log even though
        // the filter was installed at head 1 and the poll covers heights 1 and 2.
        let criteria = Filter::new().address(emitter).from_block(2).to_block(2);
        let id = EthFilterApiServer::new_filter(&filter, criteria).await.unwrap();

        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        assert_eq!(logs.len(), 1, "the poll must respect the criteria's fromBlock bound");
        assert_eq!(logs[0].inner.block_hash, Some(block_two.recovered_block().hash()));
        assert_eq!(logs[0].inner.block_number, Some(2));
    }

    /// A `blockHash` filter keeps its exact-block semantics in a poll: only the log of the
    /// block with that hash is returned, whatever the poll's cursor range covers.
    #[tokio::test]
    async fn log_filter_poll_respects_block_hash_criteria() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        let (provider, chain_spec) =
            provider_with_chain(vec![block_one.clone(), block_two.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);

        // The criteria pins block 1 by hash, so the first poll must return only block 1's log,
        // not the whole install-head-to-head range.
        let criteria =
            Filter::new().address(emitter).at_block_hash(block_one.recovered_block().hash());
        let id = EthFilterApiServer::new_filter(&filter, criteria).await.unwrap();

        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        assert_eq!(logs.len(), 1, "a blockHash filter must report only its pinned block's log");
        assert_eq!(logs[0].inner.block_hash, Some(block_one.recovered_block().hash()));
        assert_eq!(logs[0].inner.block_number, Some(1));

        // A new block arrives, so the next poll covers a fresh range. The stock handler
        // resolves the pinned block on every poll, so this poll reports the pinned block's log
        // again — matching stock exactly, for better or worse, is this PR's contract.
        let block_three =
            make_executed_block(3, block_two.recovered_block().hash(), emitter, topic);
        provider
            .canonical_in_memory_state()
            .update_chain(NewCanonicalChain::Commit { new: vec![block_three.clone()] });
        provider
            .canonical_in_memory_state()
            .set_canonical_head(block_three.recovered_block().clone_sealed_header());
        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        assert_eq!(
            logs.iter().map(|log| log.inner.block_hash).collect::<Vec<_>>(),
            vec![Some(block_one.recovered_block().hash())],
            "a blockHash poll refetches the pinned block's log, as the stock handler does"
        );
    }

    /// A block filter polled across a reorg must report the replacement block's hash.
    #[tokio::test]
    async fn block_filter_reports_replacement_blocks_after_reorg() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // Canonical chain: genesis -> 1.
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);
        let id = EthFilterApiServer::new_block_filter(&filter).await.unwrap();

        // Block 2 arrives on top; the first poll reports only the new block, not the
        // installation head, which the client already knows.
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        provider
            .canonical_in_memory_state()
            .update_chain(NewCanonicalChain::Commit { new: vec![block_two.clone()] });
        provider
            .canonical_in_memory_state()
            .set_canonical_head(block_two.recovered_block().clone_sealed_header());

        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        match changes {
            FilterChanges::Hashes(hashes) => {
                assert_eq!(
                    hashes,
                    vec![block_two.recovered_block().hash()],
                    "the first poll must report only blocks created after the installation head"
                );
            }
            other => panic!("expected hashes, got {other:?}"),
        }

        // A reorg replaces block 2; the filter's cursor has moved past height 2, and the next
        // poll must still report the replacement block's hash; the stock handler returns
        // nothing here.
        let replacement_topic = B256::with_last_byte(0x02);
        let block_two_prime =
            make_executed_block(2, block_one.recovered_block().hash(), emitter, replacement_topic);
        apply_reorg(&provider, vec![block_two_prime.clone()], vec![block_two.clone()]);

        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        match changes {
            FilterChanges::Hashes(hashes) => {
                assert_eq!(
                    hashes,
                    vec![block_two_prime.recovered_block().hash()],
                    "the poll after a reorg must report the replacement block's hash"
                );
            }
            other => panic!("expected hashes, got {other:?}"),
        }

        // The poll after that is empty.
        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        assert!(matches!(changes, FilterChanges::Empty));
    }

    /// A block filter whose poll covered new blocks must still report replacements that reach
    /// back through its installation head, after a poll has moved the cursor past the head.
    #[tokio::test]
    async fn block_filter_reports_reorg_through_installation_head() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // Canonical chain: genesis -> 1.
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);
        let id = EthFilterApiServer::new_block_filter(&filter).await.unwrap();

        // Block 2 arrives and is polled, so the cursor has moved past the installation head.
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        provider
            .canonical_in_memory_state()
            .update_chain(NewCanonicalChain::Commit { new: vec![block_two.clone()] });
        provider
            .canonical_in_memory_state()
            .set_canonical_head(block_two.recovered_block().clone_sealed_header());
        let _ = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();

        // A reorg replaces both the installation head and the polled block. The next poll must
        // report both replacement hashes, including the replacement of the head the filter was
        // installed at.
        let replacement_topic = B256::with_last_byte(0x03);
        let block_one_prime = make_executed_block(1, genesis_hash(), emitter, replacement_topic);
        let block_two_prime = make_executed_block(
            2,
            block_one_prime.recovered_block().hash(),
            emitter,
            replacement_topic,
        );
        apply_reorg(
            &provider,
            vec![block_one_prime.clone(), block_two_prime.clone()],
            vec![block_one.clone(), block_two.clone()],
        );

        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        match changes {
            FilterChanges::Hashes(hashes) => {
                assert_eq!(
                    hashes,
                    vec![
                        block_one_prime.recovered_block().hash(),
                        block_two_prime.recovered_block().hash()
                    ],
                    "a reorg through the installation head must report both replacement blocks"
                );
            }
            other => panic!("expected hashes, got {other:?}"),
        }
    }

    /// A filter installed at genesis (no parent block) polls without panicking: the anchor
    /// guard has no parent to validate and passes, and the poll reports the new blocks.
    #[tokio::test]
    async fn genesis_installed_filter_polls() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // Canonical chain: genesis only.
        let chain_spec = Arc::new(BaseChainSpec::mainnet());
        let factory = create_test_provider_factory_with_node_types::<TestBaseNodeTypes>(
            Arc::clone(&chain_spec),
        );
        let genesis = chain_spec.sealed_genesis_header();
        let genesis_block = RecoveredBlock::new_sealed(
            SealedBlock::from_sealed_parts(genesis, BlockBody::default()),
            vec![],
        );
        let writer = factory.provider_rw().expect("db writer should open");
        writer.insert_block(&genesis_block).expect("genesis block should insert");
        writer.commit().expect("genesis commit should succeed");
        let provider =
            BlockchainProvider::with_latest(factory, genesis_block.clone_sealed_header())
                .expect("provider should initialize");
        assert_eq!(provider.best_block_number().unwrap(), 0);

        let filter = build_base_filter(provider.clone(), chain_spec);
        let id = EthFilterApiServer::new_block_filter(&filter).await.unwrap();

        // A poll at the unchanged genesis head reports nothing: genesis is the installation
        // head, not a new block.
        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        assert!(matches!(changes, FilterChanges::Empty));

        // The first block arrives; the poll reports its hash.
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        provider
            .canonical_in_memory_state()
            .update_chain(NewCanonicalChain::Commit { new: vec![block_one.clone()] });
        provider
            .canonical_in_memory_state()
            .set_canonical_head(block_one.recovered_block().clone_sealed_header());

        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        match changes {
            FilterChanges::Hashes(hashes) => {
                assert_eq!(hashes, vec![block_one.recovered_block().hash()]);
            }
            other => panic!("expected hashes, got {other:?}"),
        }
    }

    /// The cursor's parent anchor detects a reorg below the cursor: a recorded parent hash
    /// that is no longer canonical means the chain the cursor stands on was replaced, so a
    /// poll must refuse the range and let the next poll roll the cursor back.
    #[tokio::test]
    async fn anchor_below_cursor_detects_reorg_under_the_cursor() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // Canonical chain: genesis -> 1 -> 2.
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        let (provider, chain_spec) =
            provider_with_chain(vec![block_one.clone(), block_two.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);
        let id =
            EthFilterApiServer::new_filter(&filter, Filter::new().address(emitter)).await.unwrap();

        // Poll through block 2: the cursor stands at 3 with block 2's hash recorded below it.
        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        assert!(matches!(changes, FilterChanges::Logs(_)));
        let entry = filter.installed(&id).await.unwrap();
        {
            let state = entry.lock().await;
            assert_eq!(state.cursor, 3);
            assert!(state.anchor_below_cursor_is_canonical(&provider).unwrap());
        }

        // A reorg replaces blocks 1 and 2 at the same heights: the recorded parent below the
        // cursor is gone. This is the state a poll reaches when a reorg lands between its
        // tip check and its range read: the tip the poll already checked stays reconcilable,
        // and only the anchor can refuse the range before the cursor advances over it.
        let replacement_topic = B256::with_last_byte(0x05);
        let block_one_prime = make_executed_block(1, genesis_hash(), emitter, replacement_topic);
        let block_two_prime = make_executed_block(
            2,
            block_one_prime.recovered_block().hash(),
            emitter,
            replacement_topic,
        );
        apply_reorg(
            &provider,
            vec![block_one_prime.clone(), block_two_prime.clone()],
            vec![block_one.clone(), block_two.clone()],
        );
        {
            let state = entry.lock().await;
            assert!(
                !state.anchor_below_cursor_is_canonical(&provider).unwrap(),
                "the anchor must report the reorg below the cursor"
            );
        }
    }

    /// A block filter's first poll reports only blocks created after the installation head:
    /// the head the client already knows is not re-reported as new, and a poll at an unchanged
    /// head reports nothing.
    #[tokio::test]
    async fn block_filter_first_poll_skips_installation_head() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);
        let id = EthFilterApiServer::new_block_filter(&filter).await.unwrap();

        // A poll with no new blocks reports nothing: the installation head is not new.
        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        assert!(
            matches!(changes, FilterChanges::Empty),
            "the first poll at an unchanged head must not report the head itself"
        );

        // k real blocks arrive before the next poll; it reports exactly those k blocks, not
        // k + 1.
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        let block_three =
            make_executed_block(3, block_two.recovered_block().hash(), emitter, topic);
        provider.canonical_in_memory_state().update_chain(NewCanonicalChain::Commit {
            new: vec![block_two.clone(), block_three.clone()],
        });
        provider
            .canonical_in_memory_state()
            .set_canonical_head(block_three.recovered_block().clone_sealed_header());

        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        match changes {
            FilterChanges::Hashes(hashes) => {
                assert_eq!(
                    hashes,
                    vec![block_two.recovered_block().hash(), block_three.recovered_block().hash()],
                    "the poll must report exactly the blocks created after installation"
                );
            }
            other => panic!("expected hashes, got {other:?}"),
        }
    }

    /// Uninstalling a Base-owned filter frees its id: a later poll answers filter-not-found,
    /// like the stock handler.
    #[tokio::test]
    async fn uninstalled_filter_reports_not_found() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one.clone()]);

        let filter = build_base_filter(provider, chain_spec);
        let id = EthFilterApiServer::new_block_filter(&filter).await.unwrap();

        assert!(EthFilterApiServer::uninstall_filter(&filter, id.clone()).await.unwrap());
        let changes = EthFilterApiServer::filter_changes(&filter, id).await;
        assert!(changes.is_err(), "a poll of an uninstalled filter must fail");
    }

    /// The log range of a poll is pinned to the head that poll validated, not a newer one: a
    /// block committed between the poll's head read and the log fetch must not be included,
    /// because its logs would be returned again by the next poll covering it. The stock
    /// handler pins both to the same chain info read.
    ///
    /// The race itself — a block committing between the poll's head read and the log fetch —
    /// cannot be interleaved from a unit test, so the pinned boundary is tested directly:
    /// the criteria are resolved with the poll's `ChainInfo` (head 1) while the provider already
    /// serves head 2. Under the previous implementation, which read a fresh head inside the
    /// fetch, block 2's log was returned from a poll that had validated head 1 — and would be
    /// returned again by the next poll — so this test fails on the unfixed code.
    #[tokio::test]
    async fn safe_finalized_bounds_are_capped_to_the_polls_head() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);

        // By the time the fetch runs, the chain has moved on: head and safe are both at
        // block 2. The poll, however, had read head 1.
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        provider
            .canonical_in_memory_state()
            .update_chain(NewCanonicalChain::Commit { new: vec![block_two.clone()] });
        let head_two = block_two.recovered_block().clone_sealed_header();
        provider.canonical_in_memory_state().set_canonical_head(head_two.clone());
        provider.canonical_in_memory_state().set_safe(head_two);

        // A `toBlock: safe` filter resolves `safe` through the provider but caps the result
        // at the head the poll validated. Resolving it against the fresh head instead would
        // widen the poll's range to block 2 before the poll covered it — and the next poll
        // would deliver block 2's log again.
        let criteria = Filter::new()
            .address(emitter)
            .from_block(BlockNumberOrTag::Number(1))
            .to_block(BlockNumberOrTag::Safe);
        let poll_info = ChainInfo { best_hash: block_one.recovered_block().hash(), best_number: 1 };
        let resolved = filter.resolve_log_range(criteria, 1, poll_info).unwrap();

        // The resolved range is bounded by the poll head: only block 1's log is fetched.
        let logs = filter.fetch_resolved_logs(resolved).await.unwrap();
        assert_eq!(
            logs.len(),
            1,
            "the `safe` bound is capped at the poll's head 1, not the fresh head 2"
        );
        assert_eq!(logs[0].inner.block_hash, Some(block_one.recovered_block().hash()));
    }

    #[tokio::test]
    async fn log_fetch_range_is_pinned_to_the_polls_head() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one.clone()]);

        let filter = build_base_filter(provider.clone(), chain_spec);

        // Block 2 exists by the time the logs are fetched, but the poll had read head 1. The
        // criteria have an explicit fromBlock of 1 and no toBlock, so the resolved range
        // depends entirely on which head the fetch pins: the poll's (1) or a fresh one (2).
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        provider
            .canonical_in_memory_state()
            .update_chain(NewCanonicalChain::Commit { new: vec![block_two.clone()] });
        provider
            .canonical_in_memory_state()
            .set_canonical_head(block_two.recovered_block().clone_sealed_header());

        let criteria = Filter::new().address(emitter).from_block(BlockNumberOrTag::Number(1));

        // The poll's ChainInfo, read when head was 1: the fetch must resolve the missing
        // toBlock against this, not against the provider's current head 2. Under the previous
        // implementation, which read a fresh head inside the fetch, block 2's log was
        // returned from a poll that had validated head 1 — and the next poll returned it
        // again.
        let poll_info = ChainInfo { best_hash: block_one.recovered_block().hash(), best_number: 1 };
        let resolved = filter.resolve_log_range(criteria.clone(), 1, poll_info).unwrap();
        let logs = filter.fetch_resolved_logs(resolved).await.unwrap();
        assert_eq!(
            logs.len(),
            1,
            "the range resolves to 1..=1, so only the install head's log is returned"
        );
        assert_eq!(logs[0].inner.block_hash, Some(block_one.recovered_block().hash()));

        // The same resolution against the current head 2 returns block 2's log too: the
        // criteria and the chain are unchanged, only the pinned head differs. A poll that had
        // read a fresh head here would deliver block 2's log before its poll covered it — and
        // again on the next poll.
        let current_info =
            ChainInfo { best_hash: block_two.recovered_block().hash(), best_number: 2 };
        let resolved = filter.resolve_log_range(criteria, 1, current_info).unwrap();
        let logs = filter.fetch_resolved_logs(resolved).await.unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[1].inner.block_hash, Some(block_two.recovered_block().hash()));
    }

    /// A log filter's poll reads only the most recent `MAX_FILTER_HISTORY` hashes, not the whole
    /// gap since its last poll: a filter kept alive by `eth_getFilterLogs` (which does not move
    /// the cursor) cannot make one `eth_getFilterChanges` call read an unbounded hash range.
    /// The log fetch itself still covers the full range, so all of the gap's matching logs are
    /// delivered.
    #[tokio::test]
    async fn log_filter_hash_read_is_windowed_over_a_long_gap() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // genesis -> 1..=N with one matching log per block. The filter is installed while the
        // head is block 1; the rest of the chain then arrives in one commit, as if the client
        // had kept the filter alive through eth_getFilterLogs (which counts as a poll but
        // does not move the cursor) while the gap grew to more than MAX_FILTER_HISTORY.
        let n: usize = 4100;
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let mut blocks = vec![block_one.clone()];
        let mut parent = block_one.recovered_block().hash();
        for number in 2..=(n as u64) {
            let block = make_executed_block(number, parent, emitter, topic);
            parent = block.recovered_block().hash();
            blocks.push(block);
        }
        let (provider, chain_spec) = provider_with_chain(vec![block_one]);

        let filter = build_base_filter(provider.clone(), chain_spec);
        let id =
            EthFilterApiServer::new_filter(&filter, Filter::new().address(emitter)).await.unwrap();

        // The rest of the chain arrives after the install.
        let head =
            blocks.last().expect("at least one block").recovered_block().clone_sealed_header();
        provider
            .canonical_in_memory_state()
            .update_chain(NewCanonicalChain::Commit { new: blocks });
        provider.canonical_in_memory_state().set_canonical_head(head);
        let head_number = provider.canonical_in_memory_state().get_canonical_head().number;
        assert_eq!(head_number, n as u64, "the chain should be at the head block");

        let changes = EthFilterApiServer::filter_changes(&filter, id.clone()).await.unwrap();
        let logs = match changes {
            FilterChanges::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        };
        // The log fetch covered the whole gap, so every block's log is delivered.
        assert_eq!(logs.len(), n);
        assert_eq!(logs[0].inner.block_number, Some(1));
        assert_eq!(logs[n - 1].inner.block_number, Some(n as u64));

        // The recorded history is capped at the most recent MAX_FILTER_HISTORY entries: the
        // tip is the head, and the oldest entry is the window start (n - MAX + 1), not 1.
        {
            let entry = filter.filters.lock().await.get(&id).cloned().unwrap();
            let state = entry.lock().await;
            assert_eq!(state.tip.map(|(number, _)| number), Some(n as u64));
            assert_eq!(state.history.len(), MAX_FILTER_HISTORY);
            assert_eq!(
                *state.history.keys().next().unwrap(),
                n as u64 - MAX_FILTER_HISTORY as u64 + 1
            );
        }
    }

    /// A query-limit error from the stock log fetch advances the cursor past the failed range,
    /// like the stock handler, which advances before fetching: retrying a range the limits
    /// cannot cover only grows it, so the filter moves on and the next poll covers the new
    /// blocks.
    #[tokio::test]
    async fn query_limit_error_advances_the_cursor() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // Blocks with one matching log each, and a limit of one log per response. Install
        // while the head is block 1, then let blocks 2 and 3 arrive before the first poll, so
        // it covers the multi-block range 1..=3 with three matching logs.
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        let block_three =
            make_executed_block(3, block_two.recovered_block().hash(), emitter, topic);
        let (provider, chain_spec) = provider_with_chain(vec![block_one.clone()]);

        let filter = build_base_filter_with_config(
            provider.clone(),
            chain_spec,
            EthFilterConfig::default().max_logs_per_response(1),
        );

        let id =
            EthFilterApiServer::new_filter(&filter, Filter::new().address(emitter)).await.unwrap();

        provider.canonical_in_memory_state().update_chain(NewCanonicalChain::Commit {
            new: vec![block_two.clone(), block_three.clone()],
        });
        provider
            .canonical_in_memory_state()
            .set_canonical_head(block_three.recovered_block().clone_sealed_header());

        // The first poll covers 1..=3 with three logs over the limit of one: the fetch fails
        // with the query-limit error, the cursor advances past the failed range, and the error
        // reaches the client with the retry range.
        let err = EthFilterApiServer::filter_changes(&filter, id.clone()).await;
        let err = err.expect_err("the three-log range must exceed the one-log limit");
        assert_eq!(err.code(), jsonrpsee_types::error::INVALID_PARAMS_CODE);
        assert!(
            err.message().starts_with("query exceeds max results"),
            "the limit error must reach the client with its stock shape, got: {}",
            err.message()
        );

        // The next poll covers nothing new: the cursor advanced past the failed range, so the
        // filter is not stuck re-failing the same growing range. (A block 3 would be covered
        // normally.)
        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        assert!(
            matches!(changes, FilterChanges::Empty),
            "the cursor must have advanced past the failed range"
        );
    }

    /// A block filter installed at a head that is then reorged away before its first poll
    /// must report the replacement head: the install records the head number and hash in one
    /// read (so the anchor is always the head the install saw), and the first poll's rollback
    /// detects the replacement and rolls the cursor back to the reorged height.
    #[tokio::test]
    async fn install_during_head_replacement_reports_the_replacement_head() {
        let emitter = Address::repeat_byte(0x42);
        let topic = B256::with_last_byte(0x01);

        // Chain: genesis -> 1 -> 2.
        let block_one = make_executed_block(1, genesis_hash(), emitter, topic);
        let block_two = make_executed_block(2, block_one.recovered_block().hash(), emitter, topic);
        let (provider, chain_spec) =
            provider_with_chain(vec![block_one.clone(), block_two.clone()]);

        // A block filter is installed while the chain is at head 2 (its number and hash
        // recorded together), then block 2 is reorged away and replaced by a different block
        // 2' (same height) before the first poll.
        let filter = build_base_filter(provider.clone(), chain_spec);
        let id = EthFilterApiServer::new_block_filter(&filter).await.unwrap();

        let replacement_topic = B256::with_last_byte(0x02);
        let block_two_prime =
            make_executed_block(2, block_one.recovered_block().hash(), emitter, replacement_topic);
        apply_reorg(&provider, vec![block_two_prime.clone()], vec![block_two.clone()]);

        // The first poll must report the replacement head: the recorded tip (2, block 2's
        // hash) is no longer canonical, so the rollback finds the fork at height 2 (the
        // recorded parent, block 1, is still canonical) and the poll delivers the replacement
        // block 2'.
        let changes = EthFilterApiServer::filter_changes(&filter, id).await.unwrap();
        match changes {
            FilterChanges::Hashes(hashes) => {
                assert_eq!(hashes, vec![block_two_prime.recovered_block().hash()]);
            }
            other => panic!("expected the replacement head's hash, got {other:?}"),
        }
    }
}
