use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use alloy_primitives::{Address, TxHash, U256};
use base_execution_txpool::{
    BasePooledTx, BestTransactionLane, InsertRejectionClass, NoExtensions, UnifiedTipOrdering,
    UnifiedTipPriority, ValidatedTransaction, ValidatedTransactionExtensions,
};
use reth_transaction_pool::{
    PoolTransaction, Priority, TransactionListenerKind, TransactionOrdering, ValidPoolTransaction,
};
use tokio::{
    sync::{Notify, mpsc},
    time,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, trace};
use url::Url;

use super::{
    LaneMix, LaneScheduler, config::ReaderConfig, metrics::Metrics, task::ReaderPool,
    validator::RecentlySent,
};
use crate::forwarder::{InsertValidatedTransaction, SharedValidatedTransaction};

/// Pooled transaction paired with a lazily initialized shared wire payload.
///
/// Sharing an `Arc<OnceLock<...>>` across destinations keeps serialization once-per-transaction on
/// the hub thread while avoiding any wire conversion or JSON serialization for unqueued backlog
/// (such as when one destination is stalled with a full queue).
#[derive(Debug)]
struct HubItem<T: PoolTransaction, E> {
    pooled: Arc<ValidPoolTransaction<T>>,
    wire: Arc<OnceLock<SharedValidatedTransaction<E>>>,
}

/// Per-destination state owned by [`ForwardingHub`].
///
/// Every destination keeps its own bounded queue, deduplication tracker, resend heap, and lane
/// scheduler so a stalled or slow builder never blocks or delays healthy ones.
pub(crate) struct HubDestination<T: PoolTransaction, E = NoExtensions> {
    builder_url: Url,
    url_label: Arc<str>,
    recently_sent: RecentlySent,
    resend_heap: BinaryHeap<Reverse<(Instant, TxHash)>>,
    lanes: LaneScheduler<HubItem<T, E>, Priority<UnifiedTipPriority>, BestTransactionLane>,
    queued: HashMap<BestTransactionLane, u64>,
    enqueued: HashSet<TxHash>,
    lane_mix: LaneMix,
    sender: mpsc::Sender<SharedValidatedTransaction<E>>,
    failures: mpsc::Receiver<(TxHash, InsertRejectionClass)>,
    dirty: bool,
    closed: bool,
}

impl<T: PoolTransaction, E> std::fmt::Debug for HubDestination<T, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubDestination")
            .field("builder_url", &self.builder_url)
            .field("dirty", &self.dirty)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl<T: BasePooledTx, E> HubDestination<T, E> {
    /// Creates per-destination state for one forwarding target.
    pub(crate) fn new(
        builder_url: Url,
        config: &ReaderConfig,
        sender: mpsc::Sender<SharedValidatedTransaction<E>>,
        failures: mpsc::Receiver<(TxHash, InsertRejectionClass)>,
    ) -> Self {
        let url_label: Arc<str> = builder_url.to_string().into();
        Self {
            builder_url,
            url_label,
            recently_sent: RecentlySent::new(config.resend_after, config.validity_hold),
            resend_heap: BinaryHeap::new(),
            lanes: LaneScheduler::new(),
            queued: HashMap::new(),
            enqueued: HashSet::new(),
            lane_mix: LaneMix::new(config.fifo_percent),
            sender,
            failures,
            dirty: true,
            closed: false,
        }
    }

    fn drain_failures(&mut self, now: Instant) {
        loop {
            match self.failures.try_recv() {
                Ok((hash, class)) => {
                    self.recently_sent.mark_rejected(&hash, class, now);
                    if let Some(due) = self.recently_sent.resend_due(&hash) {
                        self.resend_heap.push(Reverse((due, hash)));
                    }
                }
                Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
                    return;
                }
            }
        }
    }

    fn next_resend_due(&self) -> Option<Instant> {
        self.resend_heap.peek().map(|Reverse((due, _))| *due)
    }

    fn in_nonce_order<P: ReaderPool<Transaction = T>>(
        &self,
        pool: &P,
        tx: &Arc<ValidPoolTransaction<T>>,
        sequence: BestTransactionLane,
        prev_hash: &mut Option<Option<TxHash>>,
    ) -> bool {
        let nonce = tx.nonce();
        if let Some(&last) = self.queued.get(&sequence) {
            if nonce < last {
                return false;
            }
            if nonce - last <= 1 {
                return true;
            }
        }
        let Some(previous) = nonce.checked_sub(1) else { return true };
        if sequence.nonce_key != U256::ZERO {
            return false;
        }
        let previous_hash = *prev_hash.get_or_insert_with(|| {
            pool.get_transaction_by_sender_and_nonce(sequence.sender, previous).map(|tx| *tx.hash())
        });
        previous_hash.is_none_or(|hash| self.recently_sent.was_sent(&hash))
    }
}

/// Shared event-driven pool reader that fans out to all forwarding destinations from one blocking
/// task.
///
/// Compared to running one reader task per destination:
/// - Subscribes once to pending announcements and fetches waves in one `pool.get_all()` batch.
/// - Converts and JSON-serializes each transaction once into a [`SharedValidatedTransaction`].
/// - Shares one 2-second backstop full-pool reconciliation pass across all destinations while
///   triggering immediate repair on mid-chain replacements, out-of-order announcements, or an
///   announcement listener that filled up and so may have dropped some.
/// - Wakes immediately on [`Notify`] when any forwarder frees queue capacity or reports a failure.
pub(crate) struct ForwardingHub<P: ReaderPool, E = NoExtensions> {
    pool: P,
    config: ReaderConfig,
    destinations: Vec<HubDestination<P::Transaction, E>>,
    capacity_notify: Arc<Notify>,
    cancel: CancellationToken,
    backstop_interval: Duration,
}

impl<P: ReaderPool, E> std::fmt::Debug for ForwardingHub<P, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForwardingHub")
            .field("destinations", &self.destinations.len())
            .field("backstop_interval", &self.backstop_interval)
            .finish_non_exhaustive()
    }
}

impl<P, E> ForwardingHub<P, E>
where
    P: ReaderPool + 'static,
    P::Transaction: BasePooledTx,
    E: ValidatedTransactionExtensions<P::Transaction>,
{
    /// Shared backstop full-pool reconciliation cadence.
    pub(crate) const BACKSTOP_INTERVAL: Duration = Duration::from_secs(2);

    /// Minimum interval between repair full reads triggered by out-of-order announcements,
    /// mid-chain replacements, or a full announcement listener, keeping the worst-case scan rate
    /// capped at 10/s.
    pub(crate) const REPAIR_READ_INTERVAL: Duration = Duration::from_millis(100);

    /// Creates a new shared forwarding hub for `destinations`.
    pub(crate) const fn new(
        pool: P,
        config: ReaderConfig,
        destinations: Vec<HubDestination<P::Transaction, E>>,
        capacity_notify: Arc<Notify>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            pool,
            config,
            destinations,
            capacity_notify,
            cancel,
            backstop_interval: Self::BACKSTOP_INTERVAL,
        }
    }

    /// Runs the shared hub loop until cancelled or every destination queue closes.
    pub(crate) async fn run(&mut self) {
        info!(
            destinations = self.destinations.len(),
            resend_after_ms = self.config.resend_after.as_millis() as u64,
            validity_hold_ms = self.config.validity_hold.as_millis() as u64,
            backstop_ms = self.backstop_interval.as_millis() as u64,
            fifo_percent = self.config.fifo_percent,
            "starting shared transaction forwarding hub",
        );

        let mut pending =
            Some(self.pool.pending_transactions_listener_for(TransactionListenerKind::All));
        let mut last_backstop: Option<(Instant, Duration)> = None;
        let mut last_reconcile: Option<(Instant, Duration)> = None;
        let mut announced = Vec::new();

        while !self.cancel.is_cancelled() && self.destinations.iter().any(|d| !d.closed) {
            let now = Instant::now();
            for dest in &mut self.destinations {
                if !dest.closed {
                    dest.drain_failures(now);
                }
            }

            if Self::drain_announcements(&mut pending, &mut announced) {
                for dest in &mut self.destinations {
                    dest.dirty = true;
                }
            }

            let repair_floor = Self::REPAIR_READ_INTERVAL.min(self.backstop_interval);
            let repair_ready = |last: Option<(Instant, Duration)>| {
                last.is_none_or(|(taken_at, cost)| {
                    taken_at.elapsed() >= repair_floor.max(cost.saturating_mul(2))
                })
            };
            let backstop_due = last_backstop.is_none_or(|(taken_at, cost)| {
                let interval = if pending.is_some() {
                    self.backstop_interval.max(cost.saturating_mul(2))
                } else {
                    self.config.poll_interval.max(cost.saturating_mul(2))
                };
                taken_at.elapsed() >= interval
            });

            if backstop_due {
                announced.clear();
                let started = Instant::now();
                if !self.reconcile(false) {
                    break;
                }
                let taken_at = Instant::now();
                let record = Some((taken_at, taken_at - started));
                last_backstop = record;
                last_reconcile = record;
            } else if pending.is_some() {
                self.push_due_resends(now);
                if !announced.is_empty() {
                    self.push_announced(&mut announced, now);
                }
                // A mid-chain replacement, out-of-order announcement, or full listener sets `dirty`
                // so it repairs within `REPAIR_READ_INTERVAL` instead of waiting for the 2s
                // backstop, rebuilding only the dirty destinations so healthy ones keep their lanes
                // intact.
                if self.destinations.iter().any(|d| !d.closed && d.dirty)
                    && repair_ready(last_reconcile)
                {
                    let started = Instant::now();
                    if !self.reconcile(true) {
                        break;
                    }
                    let taken_at = Instant::now();
                    last_reconcile = Some((taken_at, taken_at - started));
                }
            }

            let mut total_queued = 0u64;
            for dest in &mut self.destinations {
                if dest.closed {
                    continue;
                }
                Metrics::iterations(Arc::clone(&dest.url_label)).increment(1);
                match Self::fill_destination(dest, &self.config) {
                    None => dest.closed = true,
                    Some(sent) => total_queued += sent,
                }
            }

            if self.destinations.iter().all(|d| d.closed) {
                break;
            }

            if total_queued > 0 && self.has_immediately_drainable_work() {
                continue;
            }

            let wake_at = self.next_wake_deadline(last_backstop, last_reconcile, pending.is_some());
            self.wait_for_event(&mut pending, &mut announced, wake_at).await;
        }

        info!("shared forwarding hub cancelled, shutting down");
    }

    fn has_immediately_drainable_work(&self) -> bool {
        self.destinations
            .iter()
            .any(|d| !d.closed && !d.lanes.is_empty() && d.sender.capacity() > 0)
    }

    fn next_wake_deadline(
        &self,
        last_backstop: Option<(Instant, Duration)>,
        last_reconcile: Option<(Instant, Duration)>,
        has_listener: bool,
    ) -> Instant {
        let now = Instant::now();
        let any_dirty = self.destinations.iter().any(|d| !d.closed && d.dirty);
        let mut earliest = match last_backstop {
            Some((taken_at, cost)) => {
                let interval = if has_listener {
                    self.backstop_interval.max(cost.saturating_mul(2))
                } else {
                    self.config.poll_interval.max(cost.saturating_mul(2))
                };
                taken_at + interval
            }
            None => now,
        };
        if has_listener && any_dirty {
            let repair_at = match last_reconcile {
                Some((taken_at, cost)) => {
                    taken_at
                        + Self::REPAIR_READ_INTERVAL
                            .min(self.backstop_interval)
                            .max(cost.saturating_mul(2))
                }
                None => now,
            };
            earliest = earliest.min(repair_at);
        }
        if has_listener {
            for dest in &self.destinations {
                if !dest.closed
                    && let Some(due) = dest.next_resend_due()
                    && due < earliest
                {
                    earliest = due;
                }
            }
        }
        earliest
    }

    /// Waits for an announcement, a forwarder signal, cancellation, or `wake_at`.
    ///
    /// Forwarders signal after freeing queue slots or reporting a failure. [`Notify`] keeps a
    /// signal sent while the hub was busy, so one that arrives after the hub last checked its
    /// queues and failure reports ends the next wait at once.
    async fn wait_for_event(
        &self,
        pending: &mut Option<mpsc::Receiver<TxHash>>,
        announced: &mut Vec<TxHash>,
        wake_at: Instant,
    ) {
        let sleep_dur = wake_at.saturating_duration_since(Instant::now());
        let announce_fut = async {
            match pending {
                Some(rx) => {
                    let hash = rx.recv().await;
                    if hash.is_none() {
                        *pending = None;
                    }
                    hash
                }
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            biased;
            () = self.cancel.cancelled() => {}
            maybe_hash = announce_fut => {
                if let Some(hash) = maybe_hash {
                    announced.push(hash);
                }
            }
            () = self.capacity_notify.notified() => {}
            () = time::sleep(sleep_dur) => {}
        }
    }

    /// Takes one shared `best_transactions()` pass and updates every active destination's lanes.
    ///
    /// Wire conversion and JSON serialization run at most once per transaction across all
    /// destinations.
    #[cfg(test)]
    fn reconcile_all(&mut self) -> bool {
        self.reconcile(false)
    }

    fn reconcile(&mut self, dirty_only: bool) -> bool {
        let now = Instant::now();
        let base_fee = self.pool.block_info().pending_basefee;
        let ordering = UnifiedTipOrdering::<P::Transaction>::default();
        let dest_count = self.destinations.len();
        let target: Vec<bool> =
            self.destinations.iter().map(|d| !d.closed && (!dirty_only || d.dirty)).collect();
        let mut txs_read = vec![0u64; dest_count];
        let mut txs_ignored = vec![0u64; dest_count];

        for (idx, dest) in self.destinations.iter_mut().enumerate() {
            if target[idx] {
                dest.lanes = LaneScheduler::new();
                dest.queued.clear();
                dest.enqueued.clear();
                dest.dirty = false;
                // A full read covers every due resend currently in the pool; drain expired heap
                // entries so the heap stays bounded even if the announcement listener closes.
                while let Some(&Reverse((due, _))) = dest.resend_heap.peek() {
                    if due > now {
                        break;
                    }
                    dest.resend_heap.pop();
                }
            }
        }

        for tx in self.pool.best_transactions() {
            if self.cancel.is_cancelled() {
                info!("shared forwarding hub cancelled during reconcile");
                return false;
            }
            let hash = tx.hash();
            let mut shared_wire: Option<Arc<OnceLock<SharedValidatedTransaction<E>>>> = None;
            let mut sequence: Option<Option<BestTransactionLane>> = None;
            let mut fresh_priority: Option<Priority<UnifiedTipPriority>> = None;

            for idx in 0..dest_count {
                if !target[idx] {
                    continue;
                }
                txs_read[idx] += 1;
                let dest = &mut self.destinations[idx];
                if dest.recently_sent.was_recently_sent_at(hash, now) {
                    txs_ignored[idx] += 1;
                    // A keyed predecessor cannot be looked up later, so record it now; otherwise
                    // its announced successor would force another full read.
                    if let Some(seq) =
                        *sequence.get_or_insert_with(|| BestTransactionLane::for_transaction(&tx))
                        && seq.nonce_key != U256::ZERO
                    {
                        dest.queued.insert(seq, tx.nonce());
                    }
                    continue;
                }
                let wire = Arc::clone(shared_wire.get_or_insert_with(|| Arc::new(OnceLock::new())));
                let seq =
                    *sequence.get_or_insert_with(|| BestTransactionLane::for_transaction(&tx));
                let (arrived, priority) = dest.recently_sent.resend_due(hash).map_or_else(
                    || {
                        let prio = fresh_priority
                            .get_or_insert_with(|| ordering.priority(&tx.transaction, base_fee))
                            .clone();
                        (tx.timestamp, prio)
                    },
                    |due| (due, Priority::None),
                );
                if let Some(seq) = seq {
                    dest.queued.insert(seq, tx.nonce());
                }
                dest.enqueued.insert(*hash);
                dest.lanes.push(HubItem { pooled: Arc::clone(&tx), wire }, seq, arrived, priority);
            }
        }

        let finished = Instant::now();
        for (idx, dest) in self.destinations.iter_mut().enumerate() {
            if target[idx] {
                dest.recently_sent.prune_expired(now, finished);
            }
            if target[idx] && txs_read[idx] > 0 {
                Metrics::txs_read(Arc::clone(&dest.url_label)).increment(txs_read[idx]);
                Metrics::txs_ignored(Arc::clone(&dest.url_label)).increment(txs_ignored[idx]);
                Metrics::dedup_cache_size(Arc::clone(&dest.url_label))
                    .set(dest.recently_sent.len() as f64);
                trace!(
                    builder_url = %dest.builder_url,
                    txs_read = txs_read[idx],
                    txs_ignored = txs_ignored[idx],
                    dedup_cache = dest.recently_sent.len(),
                    "hub reconcile completed",
                );
            }
        }
        true
    }

    fn lookup_hashes(
        &self,
        mut hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<P::Transaction>>> {
        if hashes.is_empty() {
            return Vec::new();
        }
        hashes.sort_unstable();
        hashes.dedup();
        if hashes.len() == 1 {
            return self.pool.get(&hashes[0]).into_iter().collect();
        }
        self.pool.get_all(hashes)
    }

    /// Pops due entries from each destination's resend min-heap and re-queues those still pooled.
    fn push_due_resends(&mut self, now: Instant) {
        let mut due_hashes: Vec<(usize, TxHash, Instant)> = Vec::new();
        for (idx, dest) in self.destinations.iter_mut().enumerate() {
            if dest.closed {
                continue;
            }
            while let Some(&Reverse((due, hash))) = dest.resend_heap.peek() {
                if due > now {
                    break;
                }
                dest.resend_heap.pop();
                if dest.recently_sent.was_recently_sent_at(&hash, now) {
                    continue;
                }
                due_hashes.push((idx, hash, due));
            }
        }
        if due_hashes.is_empty() {
            return;
        }
        let unique_hashes: Vec<TxHash> = due_hashes.iter().map(|(_, h, _)| *h).collect();
        let pooled_map: HashMap<TxHash, Arc<ValidPoolTransaction<P::Transaction>>> =
            self.lookup_hashes(unique_hashes).into_iter().map(|tx| (*tx.hash(), tx)).collect();
        let mut eligible: Vec<_> = due_hashes
            .into_iter()
            .filter_map(|(idx, hash, due)| {
                pooled_map.get(&hash).map(|tx| (idx, hash, due, Arc::clone(tx)))
            })
            .collect();
        eligible.sort_unstable_by_key(|(idx, hash, _, tx)| (*idx, tx.sender(), tx.nonce(), *hash));

        let mut pending_cache: HashMap<TxHash, Option<BestTransactionLane>> =
            HashMap::with_capacity(pooled_map.len());
        let mut wire_cache: HashMap<TxHash, Arc<OnceLock<SharedValidatedTransaction<E>>>> =
            HashMap::with_capacity(pooled_map.len());
        let mut prev_pending_cache: HashMap<(Address, u64), Option<TxHash>> = HashMap::new();
        let mut blocked_sequences: HashSet<(usize, BestTransactionLane)> = HashSet::new();
        let mut pushed_this_pass: HashSet<(usize, BestTransactionLane, u64)> = HashSet::new();
        for (idx, hash, due, tx) in eligible {
            let dest = &mut self.destinations[idx];
            let seq = *pending_cache.entry(hash).or_insert_with(|| {
                let seq = BestTransactionLane::for_transaction(&tx)?;
                if seq.nonce_key != U256::ZERO {
                    return Some(seq);
                }
                self.pool
                    .get_pending_transaction_by_sender_and_nonce(tx.sender(), tx.nonce())
                    .is_some_and(|pending_tx| pending_tx.hash() == tx.hash())
                    .then_some(seq)
            });
            let Some(seq) = seq else {
                continue;
            };
            if seq.nonce_key != U256::ZERO || blocked_sequences.contains(&(idx, seq)) {
                continue;
            }
            if dest.enqueued.contains(&hash) {
                continue;
            }
            let nonce = tx.nonce();
            let in_order = if dest.lanes.has_pending(&seq)
                && dest.queued.get(&seq).is_some_and(|&last| nonce < last)
            {
                false
            } else if let Some(previous) = nonce.checked_sub(1) {
                pushed_this_pass.contains(&(idx, seq, previous))
                    || (dest.lanes.has_pending(&seq) && dest.queued.get(&seq) == Some(&previous))
                    || (*prev_pending_cache.entry((seq.sender, previous)).or_insert_with(|| {
                        self.pool
                            .get_pending_transaction_by_sender_and_nonce(seq.sender, previous)
                            .map(|prev| *prev.hash())
                    }))
                    .is_none_or(|prev| dest.recently_sent.was_recently_sent_at(&prev, now))
            } else {
                true
            };
            if !in_order {
                blocked_sequences.insert((idx, seq));
                dest.dirty = true;
                continue;
            }
            dest.queued.insert(seq, nonce);
            pushed_this_pass.insert((idx, seq, nonce));
            dest.enqueued.insert(hash);
            let wire =
                Arc::clone(wire_cache.entry(hash).or_insert_with(|| Arc::new(OnceLock::new())));
            dest.lanes.push(HubItem { pooled: tx, wire }, Some(seq), due, Priority::None);
        }
    }

    /// Fetches announced hashes once, builds shared pre-serialized wire items once, and pushes
    /// into each destination's lanes in per-sender nonce order.
    fn push_announced(&mut self, announced: &mut Vec<TxHash>, now: Instant) {
        let base_fee = self.pool.block_info().pending_basefee;
        let ordering = UnifiedTipOrdering::<P::Transaction>::default();
        let mut txs = self.lookup_hashes(std::mem::take(announced));
        txs.sort_unstable_by_key(|tx| (tx.sender(), tx.nonce(), *tx.hash()));
        txs.dedup_by_key(|tx| *tx.hash());

        let dest_count = self.destinations.len();
        for tx in txs {
            let hash = tx.hash();
            let mut shared_wire: Option<Arc<OnceLock<SharedValidatedTransaction<E>>>> = None;
            let seq = BestTransactionLane::for_transaction(&tx);
            let mut priority: Option<Priority<UnifiedTipPriority>> = None;
            let mut prev_hash: Option<Option<TxHash>> = None;
            for idx in 0..dest_count {
                if self.destinations[idx].closed {
                    continue;
                }
                let dest = &mut self.destinations[idx];
                if dest.enqueued.contains(hash)
                    || dest.recently_sent.was_recently_sent_at(hash, now)
                {
                    continue;
                }
                if let Some(seq) = seq {
                    if !dest.in_nonce_order(&self.pool, &tx, seq, &mut prev_hash) {
                        dest.dirty = true;
                        continue;
                    }
                    dest.queued.insert(seq, tx.nonce());
                }
                let wire = Arc::clone(shared_wire.get_or_insert_with(|| Arc::new(OnceLock::new())));
                let prio = priority
                    .get_or_insert_with(|| ordering.priority(&tx.transaction, base_fee))
                    .clone();
                dest.enqueued.insert(*hash);
                dest.lanes.push(HubItem { pooled: Arc::clone(&tx), wire }, seq, tx.timestamp, prio);
            }
        }
    }

    /// Non-blockingly drains `dest.lanes` into `dest.sender` up to available queue capacity.
    fn fill_destination(
        dest: &mut HubDestination<P::Transaction, E>,
        config: &ReaderConfig,
    ) -> Option<u64> {
        let mut txs_sent = 0u64;
        let (mut standard_resent, mut validity_resent) = (0u64, 0u64);
        let now = Instant::now();
        while dest.sender.capacity() > 0 {
            let Some(item) = dest.lanes.pop(dest.lane_mix.next_lane()) else { break };
            let hash = *item.pooled.transaction.hash();
            dest.enqueued.remove(&hash);
            if dest.recently_sent.was_recently_sent_at(&hash, now) {
                continue;
            }
            match dest.sender.try_reserve() {
                Ok(permit) => {
                    let is_validity = !item.pooled.transaction.validity_conditions().is_empty();
                    if dest.recently_sent.was_sent(&hash) {
                        if is_validity { validity_resent += 1 } else { standard_resent += 1 }
                    }
                    dest.recently_sent.mark_sent_at(hash, is_validity, now);
                    let is_key0_lane = BestTransactionLane::for_transaction(&item.pooled)
                        .is_some_and(|seq| seq.nonce_key == U256::ZERO);
                    if !is_validity && is_key0_lane {
                        dest.resend_heap.push(Reverse((now + config.resend_after, hash)));
                    }
                    let wire = item.wire.get_or_init(|| Self::to_shared_wire(&item.pooled)).clone();
                    permit.send(wire);
                    txs_sent += 1;
                }
                Err(mpsc::error::TrySendError::Full(())) => break,
                Err(mpsc::error::TrySendError::Closed(())) => return None,
            }
        }

        Metrics::txs_sent(Arc::clone(&dest.url_label)).increment(txs_sent);
        for (kind, resent) in [("standard", standard_resent), ("validity", validity_resent)] {
            if resent > 0 {
                Metrics::txs_resent(Arc::clone(&dest.url_label), kind).increment(resent);
            }
        }
        Some(txs_sent)
    }

    /// Moves queued pending-transaction announcements into `announced` without waiting. Returns
    /// whether they amount to a full listener, in which case the pool may have dropped
    /// announcements and only a full read can find those transactions.
    ///
    /// The count includes the announcement already in `announced` that ended the last wait, since
    /// taking it freed a slot in a listener that may have been full.
    fn drain_announcements(
        pending: &mut Option<mpsc::Receiver<TxHash>>,
        announced: &mut Vec<TxHash>,
    ) -> bool {
        let Some(rx) = pending else { return false };
        let capacity = rx.max_capacity();
        loop {
            match rx.try_recv() {
                Ok(hash) => announced.push(hash),
                Err(mpsc::error::TryRecvError::Empty) => return announced.len() >= capacity,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    *pending = None;
                    return false;
                }
            }
        }
    }

    fn to_shared_wire(
        transaction: &Arc<ValidPoolTransaction<P::Transaction>>,
    ) -> SharedValidatedTransaction<E> {
        let wire = InsertValidatedTransaction {
            transaction: ValidatedTransaction {
                sender: *transaction.sender_ref(),
                raw: BasePooledTx::encoded_2718(&transaction.transaction).into_owned(),
                metering: transaction.transaction.metering().cloned(),
                extensions: E::extract(transaction),
            },
            tx_hash: *transaction.transaction.hash(),
        };
        SharedValidatedTransaction::pre_serialized(wire)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use alloy_consensus::{SignableTransaction, TxEip1559, transaction::Recovered};
    use alloy_primitives::{Address, Bytes, Signature, TxKind};
    use base_common_consensus::{
        BasePooledTransaction as ConsensusPooledTransaction, BaseTxEnvelope, TxBase, TxBaseSigned,
    };
    use base_execution_txpool::{BasePooledTransaction, ValidityOperator, ValidityPredicate};
    use reth_transaction_pool::{
        BlockInfo, TransactionOrigin,
        identifier::{SenderId, TransactionId},
    };

    use super::*;
    use crate::{
        forwarder::{DestinationForwarder, ForwardRequest, ForwarderConfig},
        reader::{lanes::Lane, task::MockReaderPool},
    };

    fn test_tx(
        sender_byte: u8,
        nonce: u64,
        priority_fee: u128,
    ) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let tx = TxEip1559 {
            chain_id: 8453,
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: priority_fee + 1_000,
            max_priority_fee_per_gas: priority_fee,
            to: TxKind::Call(Address::repeat_byte(0x22)),
            ..Default::default()
        };
        let sig = Signature::new(U256::from(1), U256::from(2), false);
        let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(sig));
        let sender = Address::repeat_byte(sender_byte);
        let pooled = BasePooledTransaction::new(Recovered::new_unchecked(envelope, sender), 120);
        Arc::new(ValidPoolTransaction {
            transaction: pooled,
            transaction_id: TransactionId::new(SenderId::from(u64::from(sender_byte)), nonce),
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    fn test_config() -> ReaderConfig {
        ReaderConfig {
            resend_after: Duration::from_secs(60),
            validity_hold: Duration::from_secs(60),
            channel_capacity: 16,
            poll_interval: Duration::from_secs(60),
            fifo_percent: 20,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_hub_fans_out_to_five_destinations_with_one_scan_and_shared_json() {
        let txs = vec![test_tx(0x11, 0, 5), test_tx(0x22, 0, 10)];
        let (_announce, announcements) = mpsc::channel(16);
        let scans = Arc::new(AtomicUsize::new(0));
        let scans_clone = Arc::clone(&scans);
        let pool_txs = txs.clone();

        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        pool.expect_best_transactions().returning(move || {
            scans_clone.fetch_add(1, Ordering::SeqCst);
            Box::new(pool_txs.clone().into_iter())
        });

        let cfg = test_config();
        let mut destinations = Vec::new();
        let mut queues = Vec::new();
        let mut failure_senders = Vec::new();
        for i in 0..5 {
            let (tx_s, tx_r) = mpsc::channel(16);
            let (f_s, f_r) = mpsc::channel(8);
            destinations.push(HubDestination::new(
                format!("http://builder-{i}.test").parse().unwrap(),
                &cfg,
                tx_s,
                f_r,
            ));
            queues.push(tx_r);
            failure_senders.push(f_s);
        }

        let cancel = CancellationToken::new();
        let mut hub: ForwardingHub<MockReaderPool> =
            ForwardingHub::new(pool, cfg, destinations, Arc::new(Notify::new()), cancel.clone());
        hub.backstop_interval = Duration::from_secs(3600);

        let run = tokio::spawn(async move { hub.run().await });

        let mut shared_raws = Vec::new();
        for queue in &mut queues {
            let first = time::timeout(Duration::from_secs(2), queue.recv()).await.unwrap().unwrap();
            let second =
                time::timeout(Duration::from_secs(2), queue.recv()).await.unwrap().unwrap();
            let raw0 = first.batched_insert_arc().unwrap().unwrap();
            let raw1 = second.batched_insert_arc().unwrap().unwrap();
            shared_raws.push((raw0, raw1));
        }

        cancel.cancel();
        time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
        drop(failure_senders);

        assert_eq!(scans.load(Ordering::SeqCst), 1, "5 destinations must share 1 pool scan");
        assert!(
            shared_raws
                .windows(2)
                .all(|w| Arc::ptr_eq(&w[0].0, &w[1].0) && Arc::ptr_eq(&w[0].1, &w[1].1)),
            "all 5 destinations must share the exact same serialized Arc<RawValue> allocation"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_hub_mid_chain_replacement_reconciles_immediately() {
        let first = test_tx(0xaa, 0, 1);
        let second = test_tx(0xaa, 1, 2);
        let replacement = test_tx(0xaa, 0, 3);
        let (announce, announcements) = mpsc::channel(16);

        let state = Arc::new(Mutex::new(vec![Arc::clone(&first), Arc::clone(&second)]));
        let state_read = Arc::clone(&state);
        let repl = Arc::clone(&replacement);

        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        pool.expect_best_transactions()
            .returning(move || Box::new(state_read.lock().unwrap().clone().into_iter()));
        pool.expect_get().returning(move |h| (h == repl.hash()).then(|| Arc::clone(&repl)));

        let cfg = test_config();
        let (tx_s, mut queue) = mpsc::channel(16);
        let (_f_s, f_r) = mpsc::channel(8);
        let dest = HubDestination::new("http://builder.test".parse().unwrap(), &cfg, tx_s, f_r);
        let cancel = CancellationToken::new();
        let mut hub: ForwardingHub<MockReaderPool> =
            ForwardingHub::new(pool, cfg, vec![dest], Arc::new(Notify::new()), cancel.clone());
        hub.backstop_interval = Duration::from_secs(3600);

        let run = tokio::spawn(async move { hub.run().await });
        assert_eq!(queue.recv().await.unwrap().tx_hash(), *first.hash());
        assert_eq!(queue.recv().await.unwrap().tx_hash(), *second.hash());

        *state.lock().unwrap() = vec![Arc::clone(&replacement), Arc::clone(&second)];
        announce.send(*replacement.hash()).await.unwrap();

        let delivered = time::timeout(Duration::from_secs(5), queue.recv())
            .await
            .expect("mid-chain replacement must trigger a repair read")
            .unwrap();
        assert_eq!(delivered.tx_hash(), *replacement.hash());

        cancel.cancel();
        time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_hub_isolates_stalled_destination_from_healthy_destinations() {
        let tx0 = test_tx(0x11, 0, 1);
        let tx1 = test_tx(0x22, 0, 2);
        let (announce, announcements) = mpsc::channel(16);

        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        let initial = Arc::clone(&tx0);
        pool.expect_best_transactions()
            .returning(move || Box::new(std::iter::once(Arc::clone(&initial))));
        let announced_tx = Arc::clone(&tx1);
        pool.expect_get()
            .returning(move |h| (h == announced_tx.hash()).then(|| Arc::clone(&announced_tx)));

        let cfg = ReaderConfig { channel_capacity: 1, ..test_config() };
        let (stalled_s, _stalled_r) = mpsc::channel(1);
        let (healthy_s, mut healthy_r) = mpsc::channel(16);
        let (_f0, f0_r) = mpsc::channel(8);
        let (_f1, f1_r) = mpsc::channel(8);
        let destinations = vec![
            HubDestination::new("http://stalled.test".parse().unwrap(), &cfg, stalled_s, f0_r),
            HubDestination::new("http://healthy.test".parse().unwrap(), &cfg, healthy_s, f1_r),
        ];

        let cancel = CancellationToken::new();
        let mut hub: ForwardingHub<MockReaderPool> =
            ForwardingHub::new(pool, cfg, destinations, Arc::new(Notify::new()), cancel.clone());
        hub.backstop_interval = Duration::from_secs(3600);

        let run = tokio::spawn(async move { hub.run().await });
        assert_eq!(healthy_r.recv().await.unwrap().tx_hash(), *tx0.hash());

        // Stalled destination's 1-slot queue is now full; healthy destination must still get tx1.
        announce.send(*tx1.hash()).await.unwrap();
        let delivered = time::timeout(Duration::from_secs(5), healthy_r.recv())
            .await
            .expect("healthy destination must not be blocked by a full stalled destination")
            .unwrap();
        assert_eq!(delivered.tx_hash(), *tx1.hash());

        cancel.cancel();
        time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
    }

    #[test]
    fn shared_hub_ranks_resend_below_fresh_transaction() {
        let resend = test_tx(0x11, 0, 1_000);
        let fresh = test_tx(0x22, 0, 1);
        let txs = vec![Arc::clone(&resend), Arc::clone(&fresh)];

        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_best_transactions().returning(move || Box::new(txs.clone().into_iter()));

        let cfg = ReaderConfig { resend_after: Duration::ZERO, fifo_percent: 0, ..test_config() };
        let (tx_s, mut queue) = mpsc::channel(16);
        let (_f_s, f_r) = mpsc::channel(8);
        let mut dest = HubDestination::new("http://builder.test".parse().unwrap(), &cfg, tx_s, f_r);
        dest.recently_sent.mark_sent_at(
            *resend.hash(),
            false,
            Instant::now() - Duration::from_secs(1),
        );

        let mut hub: ForwardingHub<MockReaderPool> = ForwardingHub::new(
            pool,
            cfg.clone(),
            vec![dest],
            Arc::new(Notify::new()),
            CancellationToken::new(),
        );
        assert!(hub.reconcile_all());
        assert_eq!(
            ForwardingHub::<MockReaderPool>::fill_destination(&mut hub.destinations[0], &cfg),
            Some(2)
        );
        // Fresh lower-tip transaction must rank ahead of high-tip due resend in priority lane.
        assert_eq!(queue.try_recv().unwrap().tx_hash(), *fresh.hash());
        assert_eq!(queue.try_recv().unwrap().tx_hash(), *resend.hash());
    }

    #[test]
    fn shared_hub_holds_validity_tx_until_transient_failure_and_backs_off_discard() {
        let validity_pooled = with_validity(&test_tx(0x33, 0, 100));
        let standard = test_tx(0x44, 0, 101);
        let txs = vec![Arc::clone(&standard), Arc::clone(&validity_pooled)];

        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_best_transactions().returning(move || Box::new(txs.clone().into_iter()));

        let cfg = ReaderConfig {
            resend_after: Duration::ZERO,
            validity_hold: Duration::from_secs(60),
            ..test_config()
        };
        let (tx_s, mut queue) = mpsc::channel(16);
        let (f_s, f_r) = mpsc::channel(8);
        let dest = HubDestination::new("http://builder.test".parse().unwrap(), &cfg, tx_s, f_r);
        let mut hub: ForwardingHub<MockReaderPool> = ForwardingHub::new(
            pool,
            cfg.clone(),
            vec![dest],
            Arc::new(Notify::new()),
            CancellationToken::new(),
        );

        assert!(hub.reconcile_all());
        assert_eq!(
            ForwardingHub::<MockReaderPool>::fill_destination(&mut hub.destinations[0], &cfg),
            Some(2)
        );
        while queue.try_recv().is_ok() {}

        // Next reconcile resends only standard; validity tx stays held.
        assert!(hub.reconcile_all());
        assert_eq!(
            ForwardingHub::<MockReaderPool>::fill_destination(&mut hub.destinations[0], &cfg),
            Some(1)
        );
        assert_eq!(queue.try_recv().unwrap().tx_hash(), *standard.hash());

        // DiscardedOnInsert backs validity tx off by at least 2s (not immediately resent).
        f_s.try_send((*validity_pooled.hash(), InsertRejectionClass::DiscardedOnInsert)).unwrap();
        hub.destinations[0].drain_failures(Instant::now());
        assert!(hub.reconcile_all());
        assert_eq!(
            ForwardingHub::<MockReaderPool>::fill_destination(&mut hub.destinations[0], &cfg),
            Some(1)
        );
        assert_eq!(queue.try_recv().unwrap().tx_hash(), *standard.hash());

        // Transient failure releases validity tx onto the standard resend schedule.
        f_s.try_send((*validity_pooled.hash(), InsertRejectionClass::Transient)).unwrap();
        hub.destinations[0].drain_failures(Instant::now());
        assert!(hub.reconcile_all());
        assert_eq!(
            ForwardingHub::<MockReaderPool>::fill_destination(&mut hub.destinations[0], &cfg),
            Some(2)
        );
    }

    #[test]
    fn shared_hub_announced_successor_waits_until_predecessor_was_sent() {
        let previous = test_tx(0xaa, 4, 1);
        let next = test_tx(0xaa, 5, 2);
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        let next_get = Arc::clone(&next);
        pool.expect_get().returning(move |h| (h == next_get.hash()).then(|| Arc::clone(&next_get)));
        let prev_lookup = Arc::clone(&previous);
        pool.expect_get_transaction_by_sender_and_nonce()
            .returning(move |_, n| (n == 4).then(|| Arc::clone(&prev_lookup)));

        let cfg = test_config();
        let (tx_s, _queue) = mpsc::channel(16);
        let (_f_s, f_r) = mpsc::channel(8);
        let mut dest = HubDestination::new("http://builder.test".parse().unwrap(), &cfg, tx_s, f_r);
        dest.dirty = false;
        let mut hub: ForwardingHub<MockReaderPool> = ForwardingHub::new(
            pool,
            cfg,
            vec![dest],
            Arc::new(Notify::new()),
            CancellationToken::new(),
        );

        let now = Instant::now();
        hub.push_announced(&mut vec![*next.hash()], now);
        assert!(hub.destinations[0].lanes.is_empty(), "held back while predecessor is unsent");
        assert!(hub.destinations[0].dirty, "marks dirty for bounded repair reconcile");

        hub.destinations[0].dirty = false;
        hub.destinations[0].recently_sent.mark_sent_at(*previous.hash(), false, now);
        hub.push_announced(&mut vec![*next.hash()], now);
        assert!(!hub.destinations[0].lanes.is_empty(), "forwarded once predecessor was sent");
    }

    #[test]
    fn shared_hub_resend_heap_skips_transaction_no_longer_pending() {
        let tx = test_tx(0xbb, 0, 1);
        let mut pool = MockReaderPool::new();
        let pooled = Arc::clone(&tx);
        pool.expect_get().returning(move |h| (h == pooled.hash()).then(|| Arc::clone(&pooled)));
        pool.expect_get_pending_transaction_by_sender_and_nonce().returning(|_, _| None);

        let cfg = test_config();
        let (tx_s, _queue) = mpsc::channel(16);
        let (_f_s, f_r) = mpsc::channel(8);
        let mut dest = HubDestination::new("http://builder.test".parse().unwrap(), &cfg, tx_s, f_r);
        dest.dirty = false;
        dest.resend_heap.push(Reverse((Instant::now() - Duration::from_secs(1), *tx.hash())));

        let mut hub: ForwardingHub<MockReaderPool> = ForwardingHub::new(
            pool,
            cfg,
            vec![dest],
            Arc::new(Notify::new()),
            CancellationToken::new(),
        );
        hub.push_due_resends(Instant::now());
        assert!(hub.destinations[0].lanes.is_empty(), "non-pending tx must not be re-forwarded");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_hub_paces_dirty_reconciles_by_repair_interval_and_cost() {
        let unsent_pred = test_tx(0xaa, 4, 1);
        let gapped_next = test_tx(0xaa, 5, 2);
        let (announce, announcements) = mpsc::channel(32);
        let (snap_tx, mut snapshots) = mpsc::unbounded_channel();

        let next_get = Arc::clone(&gapped_next);
        let pred_lookup = Arc::clone(&unsent_pred);
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        pool.expect_best_transactions().returning(move || {
            let started = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            let _ = snap_tx.send((started, Instant::now()));
            Box::new(std::iter::empty())
        });
        pool.expect_get().returning(move |h| (h == next_get.hash()).then(|| Arc::clone(&next_get)));
        pool.expect_get_transaction_by_sender_and_nonce()
            .returning(move |_, n| (n == 4).then(|| Arc::clone(&pred_lookup)));

        let cfg = test_config();
        let (tx_s, _queue) = mpsc::channel(64);
        let (_f_s, f_r) = mpsc::channel(8);
        let dest = HubDestination::new("http://builder.test".parse().unwrap(), &cfg, tx_s, f_r);
        let cancel = CancellationToken::new();
        let mut hub: ForwardingHub<MockReaderPool> =
            ForwardingHub::new(pool, cfg, vec![dest], Arc::new(Notify::new()), cancel.clone());
        hub.backstop_interval = Duration::from_secs(3600);

        let next_hash = *gapped_next.hash();
        let announcer = std::thread::spawn(move || {
            while !announce.is_closed() {
                let _ = announce.try_send(next_hash);
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let run = tokio::spawn(async move { hub.run().await });
        let mut spans = Vec::new();
        time::timeout(Duration::from_secs(5), async {
            while spans.len() < 3 {
                spans.push(snapshots.recv().await.expect("hub keeps reconciling"));
            }
        })
        .await
        .expect("three paced reconciles");

        cancel.cancel();
        time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
        announcer.join().unwrap();

        for pair in spans.windows(2) {
            let ((_, finished), (next, _)) = (pair[0], pair[1]);
            assert!(
                next.saturating_duration_since(finished)
                    >= ForwardingHub::<MockReaderPool>::REPAIR_READ_INTERVAL
                        - Duration::from_millis(10),
                "dirty reconciles must stay bounded by REPAIR_READ_INTERVAL (gap={:?})",
                next.saturating_duration_since(finished)
            );
        }
    }

    /// A forwarder for an unreachable builder, signaling `notify` and reporting to `failures`.
    fn unreachable_forwarder(
        receiver: mpsc::Receiver<SharedValidatedTransaction>,
        notify: Arc<Notify>,
        failures: mpsc::Sender<(TxHash, InsertRejectionClass)>,
    ) -> DestinationForwarder<SharedValidatedTransaction> {
        let url: Url = "http://127.0.0.1:1".parse().unwrap();
        let config = Arc::new(ForwarderConfig {
            max_batch_size: 2,
            max_rps: 0,
            max_retries: 0,
            retry_backoff: Duration::from_millis(1),
            request_timeout: Duration::from_secs(1),
            max_request_size: 1024 * 1024,
            batched_insert: true,
            zstd: false,
        });
        let client = config.client(&url).unwrap();
        DestinationForwarder::new(url, client, receiver, config)
            .with_failure_reports(failures)
            .with_capacity_notify(notify)
    }

    /// `tx` carrying a block-number validity predicate.
    fn with_validity(
        tx: &Arc<ValidPoolTransaction<BasePooledTransaction>>,
    ) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let predicate = ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThan,
            value: U256::from(100),
        };
        Arc::new(ValidPoolTransaction {
            transaction: tx.transaction.clone().with_validity_predicates(vec![predicate]),
            transaction_id: tx.transaction_id,
            propagate: tx.propagate,
            timestamp: tx.timestamp,
            origin: tx.origin,
            authority_ids: None,
        })
    }

    /// A pool whose lookups find `tx` pending.
    fn pool_with_pending(tx: &Arc<ValidPoolTransaction<BasePooledTransaction>>) -> MockReaderPool {
        let mut pool = MockReaderPool::new();
        let pooled = Arc::clone(tx);
        pool.expect_get().returning(move |h| (h == pooled.hash()).then(|| Arc::clone(&pooled)));
        let pending = Arc::clone(tx);
        pool.expect_get_pending_transaction_by_sender_and_nonce().returning(
            move |sender, nonce| {
                (sender == pending.sender() && nonce == pending.nonce())
                    .then(|| Arc::clone(&pending))
            },
        );
        pool
    }

    #[tokio::test]
    async fn shared_hub_wakes_immediately_on_forwarder_capacity_notify() {
        use futures::FutureExt;

        let notify = Arc::new(Notify::new());
        let cfg = ReaderConfig { channel_capacity: 1, ..test_config() };
        let (sender, receiver) = mpsc::channel(1);
        let (failures, f_r) = mpsc::channel(8);
        let mut dest =
            HubDestination::new("http://builder.test".parse().unwrap(), &cfg, sender.clone(), f_r);
        let tx = test_tx(0x11, 0, 1);
        let wire = ForwardingHub::<MockReaderPool>::to_shared_wire(&tx);
        sender.try_send(wire.clone()).unwrap();
        dest.lanes.push(
            HubItem { pooled: tx, wire: Arc::new(OnceLock::from(wire.clone())) },
            None,
            Instant::now(),
            Priority::None,
        );

        let hub: ForwardingHub<MockReaderPool> = ForwardingHub::new(
            MockReaderPool::new(),
            cfg,
            vec![dest],
            Arc::clone(&notify),
            CancellationToken::new(),
        );
        let mut forwarder = unreachable_forwarder(receiver, notify, failures);

        let mut pending = None;
        let mut announced = Vec::new();
        let wake_at = Instant::now() + Duration::from_secs(60);
        {
            let wait_fut = hub.wait_for_event(&mut pending, &mut announced, wake_at);
            tokio::pin!(wait_fut);
            assert!(wait_fut.as_mut().now_or_never().is_none(), "hub waits while queue is full");
            assert!(!forwarder.drain_queue_once());
            assert!(wait_fut.now_or_never().is_some(), "a drain must wake a waiting hub");
        }

        // The queue drains after the hub found it full but before the hub starts to wait.
        sender.try_send(wire).unwrap();
        assert!(!forwarder.drain_queue_once());
        assert!(
            hub.wait_for_event(&mut pending, &mut announced, wake_at).now_or_never().is_some(),
            "a drain before the wait must not leave pending lanes asleep"
        );
    }

    /// A failure reported while the hub is idle is applied at once, so the retry starts on its own
    /// schedule rather than at the next backstop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_hub_wakes_on_a_failure_report_and_resends() {
        let validity = with_validity(&test_tx(0x33, 0, 1));
        let (_announce, announcements) = mpsc::channel(16);
        let mut pool = pool_with_pending(&validity);
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        let snapshot = Arc::clone(&validity);
        pool.expect_best_transactions()
            .returning(move || Box::new(std::iter::once(Arc::clone(&snapshot))));

        let cfg = ReaderConfig { resend_after: Duration::from_millis(10), ..test_config() };
        let (sender, mut queue) = mpsc::channel(16);
        let (failures, f_r) = mpsc::channel(8);
        let dest = HubDestination::new("http://builder.test".parse().unwrap(), &cfg, sender, f_r);
        let notify = Arc::new(Notify::new());
        let cancel = CancellationToken::new();
        let mut hub: ForwardingHub<MockReaderPool> =
            ForwardingHub::new(pool, cfg, vec![dest], Arc::clone(&notify), cancel.clone());
        // Neither the backstop nor the validity hold can bring the resend during the test.
        hub.backstop_interval = Duration::from_secs(3600);
        let run = tokio::spawn(async move { hub.run().await });
        let first = time::timeout(Duration::from_secs(5), queue.recv()).await.unwrap().unwrap();

        let (_unused, receiver) = mpsc::channel(1);
        unreachable_forwarder(receiver, notify, failures).send_with_retries(vec![first]).await;

        let resent = time::timeout(Duration::from_secs(5), queue.recv())
            .await
            .expect("the failed transaction is resent")
            .unwrap();
        assert_eq!(resent.tx_hash(), *validity.hash());
        cancel.cancel();
        time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
    }

    /// A validity transaction rejected for a reason that can still clear is sent again from the
    /// resend heap once its slow retry is due, without a full read.
    #[test]
    fn shared_hub_resends_a_rejected_validity_transaction_from_the_heap() {
        let validity = with_validity(&test_tx(0x33, 0, 1));
        let cfg = ReaderConfig {
            resend_after: Duration::from_secs(4),
            validity_hold: Duration::from_secs(120),
            ..test_config()
        };
        let (sender, _queue) = mpsc::channel(16);
        let (failures, f_r) = mpsc::channel(8);
        let mut dest =
            HubDestination::new("http://builder.test".parse().unwrap(), &cfg, sender, f_r);
        let now = Instant::now();
        dest.recently_sent.mark_sent_at(*validity.hash(), true, now);
        failures
            .try_send((*validity.hash(), InsertRejectionClass::ReplacementUnderpriced))
            .unwrap();
        dest.drain_failures(now);
        let mut hub: ForwardingHub<MockReaderPool> = ForwardingHub::new(
            pool_with_pending(&validity),
            cfg,
            vec![dest],
            Arc::new(Notify::new()),
            CancellationToken::new(),
        );

        hub.push_due_resends(now + Duration::from_secs(29));
        assert!(hub.destinations[0].lanes.is_empty(), "held until the slow retry is due");
        hub.push_due_resends(now + Duration::from_secs(30));
        let resent = hub.destinations[0].lanes.pop(Lane::Priority).expect("resent when due");
        assert_eq!(resent.pooled.hash(), validity.hash());
    }

    /// A full listener channel means the pool may have dropped announcements, so the hub reads the
    /// whole pool again instead of leaving those transactions to the backstop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_hub_repairs_after_a_full_listener() {
        const LISTENER_CAPACITY: usize = 4;
        let dropped = test_tx(0x11, 0, 1);
        let (announce, announcements) = mpsc::channel(LISTENER_CAPACITY);
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        pool.expect_get().returning(|_| None);
        // `dropped` becomes pending just after the first read, when the listener has no room left.
        let pending = Arc::clone(&dropped);
        let mut first = true;
        pool.expect_best_transactions().returning(move || {
            let txs = if std::mem::take(&mut first) {
                for _ in 0..LISTENER_CAPACITY {
                    announce.try_send(TxHash::ZERO).unwrap();
                }
                Vec::new()
            } else {
                vec![Arc::clone(&pending)]
            };
            Box::new(txs.into_iter())
        });

        let cfg = test_config();
        let (sender, mut queue) = mpsc::channel(16);
        let (_failures, f_r) = mpsc::channel(8);
        let dest = HubDestination::new("http://builder.test".parse().unwrap(), &cfg, sender, f_r);
        let cancel = CancellationToken::new();
        let mut hub: ForwardingHub<MockReaderPool> =
            ForwardingHub::new(pool, cfg, vec![dest], Arc::new(Notify::new()), cancel.clone());
        // The backstop cannot come due during the test, so only a repair read can forward it.
        hub.backstop_interval = Duration::from_secs(3600);

        let run = tokio::spawn(async move { hub.run().await });
        let forwarded = time::timeout(Duration::from_secs(5), queue.recv())
            .await
            .expect("the transaction with a dropped announcement is forwarded")
            .unwrap();
        assert_eq!(forwarded.tx_hash(), *dropped.hash());
        cancel.cancel();
        time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
    }

    #[test]
    fn shared_hub_skips_serialization_for_stalled_destination_across_reconciles() {
        static EXTRACT_COUNT: AtomicUsize = AtomicUsize::new(0);

        #[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
        struct CountingExt;

        impl ValidatedTransactionExtensions<BasePooledTransaction> for CountingExt {
            fn is_empty(&self) -> bool {
                true
            }

            fn extract(_tx: &ValidPoolTransaction<BasePooledTransaction>) -> Self {
                EXTRACT_COUNT.fetch_add(1, Ordering::SeqCst);
                Self
            }

            fn validate(
                &self,
                _max_items: usize,
            ) -> Result<(), base_execution_txpool::ExtensionError> {
                Ok(())
            }

            fn apply(
                self,
                tx: BasePooledTransaction,
            ) -> Result<BasePooledTransaction, base_execution_txpool::ExtensionError> {
                Ok(tx)
            }
        }

        EXTRACT_COUNT.store(0, Ordering::SeqCst);
        let pool_txs: Vec<_> = (0u8..5).map(|i| test_tx(0x10 + i, 0, u128::from(i + 1))).collect();

        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_best_transactions().returning(move || Box::new(pool_txs.clone().into_iter()));

        let cfg = ReaderConfig { channel_capacity: 1, ..test_config() };
        let (stalled_s, _stalled_r) = mpsc::channel(1);
        let (healthy_s, mut healthy_r) = mpsc::channel(16);
        let (_f0, f0_r) = mpsc::channel(8);
        let (_f1, f1_r) = mpsc::channel(8);
        let destinations = vec![
            HubDestination::new("http://stalled.test".parse().unwrap(), &cfg, stalled_s, f0_r),
            HubDestination::new("http://healthy.test".parse().unwrap(), &cfg, healthy_s, f1_r),
        ];

        let mut hub: ForwardingHub<MockReaderPool, CountingExt> = ForwardingHub::new(
            pool,
            cfg.clone(),
            destinations,
            Arc::new(Notify::new()),
            CancellationToken::new(),
        );

        assert!(hub.reconcile_all());
        assert_eq!(
            ForwardingHub::<MockReaderPool, CountingExt>::fill_destination(
                &mut hub.destinations[0],
                &cfg
            ),
            Some(1)
        );
        assert_eq!(
            ForwardingHub::<MockReaderPool, CountingExt>::fill_destination(
                &mut hub.destinations[1],
                &cfg
            ),
            Some(5)
        );
        while healthy_r.try_recv().is_ok() {}
        assert_eq!(EXTRACT_COUNT.load(Ordering::SeqCst), 5);

        for _ in 0..3 {
            assert!(hub.reconcile_all());
            assert_eq!(
                ForwardingHub::<MockReaderPool, CountingExt>::fill_destination(
                    &mut hub.destinations[0],
                    &cfg
                ),
                Some(0)
            );
            assert_eq!(
                ForwardingHub::<MockReaderPool, CountingExt>::fill_destination(
                    &mut hub.destinations[1],
                    &cfg
                ),
                Some(0)
            );
        }
        assert_eq!(
            EXTRACT_COUNT.load(Ordering::SeqCst),
            5,
            "stalled destination with full queue must not trigger wire serialization on reconcile"
        );
    }

    #[test]
    fn shared_hub_uses_get_all_for_multiple_announced_hashes() {
        let first = test_tx(0xd1, 0, 1);
        let second = test_tx(0xd2, 0, 2);
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        let expected_first = Arc::clone(&first);
        let expected_second = Arc::clone(&second);
        pool.expect_get_all().times(1).returning(move |hashes| {
            assert_eq!(hashes.len(), 2);
            assert!(hashes.contains(expected_first.hash()));
            assert!(hashes.contains(expected_second.hash()));
            vec![Arc::clone(&expected_first), Arc::clone(&expected_second)]
        });

        let cfg = test_config();
        let (s0, mut r0) = mpsc::channel(8);
        let (_f0, f0_r) = mpsc::channel(8);
        let mut hub: ForwardingHub<MockReaderPool, NoExtensions> = ForwardingHub::new(
            pool,
            cfg.clone(),
            vec![HubDestination::new("http://d0.test".parse().unwrap(), &cfg, s0, f0_r)],
            Arc::new(Notify::new()),
            CancellationToken::new(),
        );

        let mut hashes = vec![*first.hash(), *second.hash()];
        hub.push_announced(&mut hashes, Instant::now());
        assert!(hashes.is_empty());
        assert_eq!(
            ForwardingHub::<MockReaderPool, NoExtensions>::fill_destination(
                &mut hub.destinations[0],
                &cfg
            ),
            Some(2)
        );
        assert!(r0.try_recv().is_ok());
        assert!(r0.try_recv().is_ok());
    }

    #[tokio::test]
    async fn shared_hub_multi_nonce_chain_resends_in_order_without_extra_full_reads() {
        let tx0 = test_tx(0xe0, 0, 3);
        let tx1 = test_tx(0xe0, 1, 2);
        let tx2 = test_tx(0xe0, 2, 1);
        let chain = vec![Arc::clone(&tx0), Arc::clone(&tx1), Arc::clone(&tx2)];
        let full_reads = Arc::new(AtomicUsize::new(0));
        let full_reads_in_pool = Arc::clone(&full_reads);

        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        let (_announce_tx, announce_rx) = mpsc::channel(16);
        let mut announce_rx = Some(announce_rx);
        pool.expect_pending_transactions_listener_for()
            .returning(move |_| announce_rx.take().unwrap());
        let snap = chain.clone();
        pool.expect_best_transactions().returning(move || {
            full_reads_in_pool.fetch_add(1, Ordering::SeqCst);
            Box::new(snap.clone().into_iter())
        });
        let lookup = chain.clone();
        pool.expect_get_all().returning(move |hashes| {
            lookup.iter().filter(|tx| hashes.contains(tx.hash())).cloned().collect()
        });
        let by_nonce = chain.clone();
        pool.expect_get_pending_transaction_by_sender_and_nonce().returning(
            move |sender, nonce| {
                by_nonce.iter().find(|tx| tx.sender() == sender && tx.nonce() == nonce).cloned()
            },
        );

        let cfg = ReaderConfig {
            poll_interval: Duration::from_millis(5),
            resend_after: Duration::from_millis(40),
            ..test_config()
        };
        let (s0, mut r0) = mpsc::channel(16);
        let (_f0, f0_r) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let mut hub: ForwardingHub<MockReaderPool, NoExtensions> = ForwardingHub::new(
            pool,
            cfg.clone(),
            vec![HubDestination::new("http://d0.test".parse().unwrap(), &cfg, s0, f0_r)],
            Arc::new(Notify::new()),
            cancel.clone(),
        );
        hub.backstop_interval = Duration::from_secs(3600);
        let run = tokio::spawn(async move { hub.run().await });

        let mut first_pass = Vec::new();
        for _ in 0..3 {
            let item =
                tokio::time::timeout(Duration::from_secs(2), r0.recv()).await.unwrap().unwrap();
            first_pass.push(item.tx_hash());
        }
        assert_eq!(first_pass, vec![*tx0.hash(), *tx1.hash(), *tx2.hash()]);
        assert_eq!(full_reads.load(Ordering::SeqCst), 1);

        let mut second_pass = Vec::new();
        for _ in 0..3 {
            let item =
                tokio::time::timeout(Duration::from_secs(2), r0.recv()).await.unwrap().unwrap();
            second_pass.push(item.tx_hash());
        }
        assert_eq!(second_pass, vec![*tx0.hash(), *tx1.hash(), *tx2.hash()]);
        assert_eq!(
            full_reads.load(Ordering::SeqCst),
            1,
            "multi-nonce chain resends must not trigger repair full reads"
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
    }

    /// Late listener announcements for unsent transactions already queued in `dest.lanes` by an
    /// earlier `reconcile_all` must neither duplicate them nor falsely mark the destination dirty.
    #[tokio::test]
    async fn shared_hub_ignores_late_announcements_for_already_enqueued_transactions() {
        let tx0 = test_tx(0x71, 0, 100);
        let tx1 = test_tx(0x71, 1, 100);
        let tx2 = test_tx(0x71, 2, 100);
        let (h0, h1, h2) = (*tx0.hash(), *tx1.hash(), *tx2.hash());
        let (tx0_w, tx1_w, tx2_w) = (Arc::clone(&tx0), Arc::clone(&tx1), Arc::clone(&tx2));
        let (tx0_l, tx1_l, tx2_l) = (Arc::clone(&tx0), Arc::clone(&tx1), Arc::clone(&tx2));

        let full_reads = Arc::new(AtomicUsize::new(0));
        let full_reads_cb = Arc::clone(&full_reads);
        let (pending_tx, pending_rx) = mpsc::channel::<TxHash>(16);
        let mut pending_rx = Some(pending_rx);

        let mut pool = MockReaderPool::new();
        pool.expect_pending_transactions_listener_for()
            .returning(move |_| pending_rx.take().unwrap());
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_best_transactions().returning(move || {
            full_reads_cb.fetch_add(1, Ordering::SeqCst);
            Box::new(vec![Arc::clone(&tx0_w), Arc::clone(&tx1_w), Arc::clone(&tx2_w)].into_iter())
        });
        pool.expect_get_all().returning(move |hashes| {
            hashes
                .into_iter()
                .filter_map(|h| {
                    if h == h0 {
                        Some(Arc::clone(&tx0_l))
                    } else if h == h1 {
                        Some(Arc::clone(&tx1_l))
                    } else if h == h2 {
                        Some(Arc::clone(&tx2_l))
                    } else {
                        None
                    }
                })
                .collect()
        });

        let cfg = ReaderConfig {
            resend_after: Duration::from_secs(30),
            validity_hold: Duration::from_secs(60),
            channel_capacity: 1,
            poll_interval: Duration::from_secs(30),
            fifo_percent: 0,
        };
        let (s0, mut r0) = mpsc::channel(1);
        let queue_probe = s0.downgrade();
        let (_f0_s, f0_r) = mpsc::channel(4);
        let notify = Arc::new(Notify::new());
        let cancel = CancellationToken::new();
        let mut hub: ForwardingHub<MockReaderPool, NoExtensions> = ForwardingHub::new(
            pool,
            cfg.clone(),
            vec![HubDestination::new("http://d0.test".parse().unwrap(), &cfg, s0, f0_r)],
            Arc::clone(&notify),
            cancel.clone(),
        );
        hub.backstop_interval = Duration::from_secs(3600);
        let run = tokio::spawn(async move { hub.run().await });

        // Wait until the initial reconcile fills capacity 1 (`tx0`), leaving `tx1` & `tx2` in lanes.
        time::timeout(Duration::from_secs(5), async {
            while queue_probe.upgrade().is_some_and(|queue| queue.capacity() > 0) {
                time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the initial reconcile fills the queue");
        assert_eq!(full_reads.load(Ordering::SeqCst), 1);

        // Late announcements arrive for `tx1` and `tx2` (still unsent in `dest.lanes`, with `tx1`'s
        // nonce < `queued[seq] = 2`). Must not set `dirty` or trigger a repair full read.
        pending_tx.send(h1).await.unwrap();
        pending_tx.send(h2).await.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            full_reads.load(Ordering::SeqCst),
            1,
            "late announcements for already-enqueued txs must not trigger repair full reads"
        );

        let mut received = Vec::new();
        for _ in 0..3 {
            let item =
                tokio::time::timeout(Duration::from_secs(2), r0.recv()).await.unwrap().unwrap();
            received.push(item.tx_hash());
            notify.notify_one();
        }
        assert_eq!(received, vec![h0, h1, h2]);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), r0.recv()).await.is_err(),
            "already-enqueued txs must not be duplicated in lanes"
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
    }

    /// A Base transaction from one sender in nonce lane 1.
    fn keyed(nonce: u64) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let tx = TxBase {
            chain_id: 8453,
            sender: None,
            nonce_key: U256::ONE,
            nonce_sequence: nonce,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: 1,
            gas_limit: 21_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: None,
        };
        let signed = TxBaseSigned::new(tx, Bytes::from(vec![0; 65]), Bytes::new());
        let sender_byte = 0xd1;
        Arc::new(ValidPoolTransaction {
            transaction: BasePooledTransaction::from_pooled(Recovered::new_unchecked(
                ConsensusPooledTransaction::Base(signed),
                Address::repeat_byte(sender_byte),
            )),
            transaction_id: TransactionId::new(SenderId::from(u64::from(sender_byte)), nonce),
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    #[test]
    fn shared_hub_announced_keyed_successor_of_a_sent_transaction_needs_no_full_read() {
        let (first, second) = (keyed(0), keyed(1));
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        let read = Arc::clone(&first);
        pool.expect_best_transactions()
            .returning(move || Box::new(vec![Arc::clone(&read)].into_iter()));
        let announced = Arc::clone(&second);
        pool.expect_get().returning(move |_| Some(Arc::clone(&announced)));
        let cfg = ReaderConfig {
            resend_after: Duration::from_secs(30),
            validity_hold: Duration::from_secs(60),
            channel_capacity: 4,
            poll_interval: Duration::from_secs(30),
            fifo_percent: 0,
        };
        let (sender, mut queue) = mpsc::channel(4);
        let (_failures, reports) = mpsc::channel(4);
        let mut hub: ForwardingHub<MockReaderPool, NoExtensions> = ForwardingHub::new(
            pool,
            cfg.clone(),
            vec![HubDestination::new("http://d0.test".parse().unwrap(), &cfg, sender, reports)],
            Arc::new(Notify::new()),
            CancellationToken::new(),
        );
        let fill = |hub: &mut ForwardingHub<MockReaderPool, NoExtensions>| {
            ForwardingHub::<MockReaderPool, NoExtensions>::fill_destination(
                &mut hub.destinations[0],
                &cfg,
            )
        };
        assert!(hub.reconcile_all());
        assert_eq!(fill(&mut hub), Some(1));

        assert!(hub.reconcile_all());
        hub.push_announced(&mut vec![*second.hash()], Instant::now());

        assert!(!hub.destinations[0].dirty);
        assert_eq!(fill(&mut hub), Some(1));
        assert_eq!(queue.try_recv().unwrap().tx_hash(), *first.hash());
        assert_eq!(queue.try_recv().unwrap().tx_hash(), *second.hash());
    }

    /// A dirty-only repair reconcile must only rebuild dirty destinations and leave clean
    /// destinations' lanes, queued state, and enqueued set untouched.
    #[test]
    fn shared_hub_repair_reconcile_leaves_clean_destinations_intact() {
        let tx_clean = test_tx(0x81, 0, 100);
        let tx_repair = test_tx(0x82, 0, 200);
        let (h_clean, h_repair) = (*tx_clean.hash(), *tx_repair.hash());
        let tx_repair_walk = Arc::clone(&tx_repair);
        let tx_clean_lookup = Arc::clone(&tx_clean);

        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_get().returning(move |h| (*h == h_clean).then(|| Arc::clone(&tx_clean_lookup)));
        pool.expect_best_transactions()
            .times(1)
            .returning(move || Box::new(vec![Arc::clone(&tx_repair_walk)].into_iter()));

        let cfg = ReaderConfig {
            resend_after: Duration::from_secs(30),
            validity_hold: Duration::from_secs(60),
            channel_capacity: 4,
            poll_interval: Duration::from_secs(30),
            fifo_percent: 0,
        };
        let (s0, mut r0) = mpsc::channel(4);
        let (s1, mut r1) = mpsc::channel(4);
        let (_f0_s, f0_r) = mpsc::channel(4);
        let (_f1_s, f1_r) = mpsc::channel(4);
        let mut hub: ForwardingHub<MockReaderPool, NoExtensions> = ForwardingHub::new(
            pool,
            cfg.clone(),
            vec![
                HubDestination::new("http://d0.test".parse().unwrap(), &cfg, s0, f0_r),
                HubDestination::new("http://d1.test".parse().unwrap(), &cfg, s1, f1_r),
            ],
            Arc::new(Notify::new()),
            CancellationToken::new(),
        );
        // Mark d0 clean with `tx_clean` queued in its lanes; leave d1 dirty.
        hub.destinations[0].dirty = false;
        hub.destinations[1].dirty = true;
        let mut announced = vec![h_clean];
        hub.push_announced(&mut announced, Instant::now());
        assert!(hub.destinations[0].enqueued.contains(&h_clean));

        // Repair walk targets only dirty destinations (d1), leaving d0's lanes untouched.
        assert!(hub.reconcile(true));
        assert!(!hub.destinations[1].dirty);
        assert!(hub.destinations[0].enqueued.contains(&h_clean));
        assert!(!hub.destinations[0].enqueued.contains(&h_repair));

        assert_eq!(
            ForwardingHub::<MockReaderPool, NoExtensions>::fill_destination(
                &mut hub.destinations[0],
                &cfg
            ),
            Some(1)
        );
        assert_eq!(r0.try_recv().unwrap().tx_hash(), h_clean);
        assert!(r0.try_recv().is_err());

        assert_eq!(
            ForwardingHub::<MockReaderPool, NoExtensions>::fill_destination(
                &mut hub.destinations[1],
                &cfg
            ),
            Some(1)
        );
        assert_eq!(r1.try_recv().unwrap().tx_hash(), h_repair);
        assert!(r1.try_recv().is_err());
    }
}
