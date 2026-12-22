use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, TxHash, U256};
use base_execution_txpool::{
    BasePooledTx, BestTransactionLane, InsertRejectionClass, NoExtensions, UnifiedTipOrdering,
    UnifiedTipPriority, ValidatedTransaction, ValidatedTransactionExtensions,
};
use reth_transaction_pool::{
    BlockInfo, PoolTransaction, Priority, TransactionListenerKind, TransactionOrdering,
    TransactionPool, ValidPoolTransaction,
};
use tokio::{
    sync::{Notify, mpsc},
    time,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, trace};
use url::Url;

use super::{
    LaneMix, LaneScheduler, config::ReaderConfig, metrics::Metrics, validator::RecentlySent,
};
use crate::forwarder::InsertValidatedTransaction;

/// Pool transactions from one snapshot, ranked by the builder's tip ordering and sequenced by
/// nonce lane.
type Snapshot<T> =
    LaneScheduler<Arc<ValidPoolTransaction<T>>, Priority<UnifiedTipPriority>, BestTransactionLane>;

/// The pool reads the forwarding reader makes.
///
/// Narrower than [`TransactionPool`] so tests can control what a snapshot yields and how long it
/// takes; every [`TransactionPool`] implements it.
#[cfg_attr(test, mockall::automock(type Transaction = base_execution_txpool::BasePooledTransaction;))]
pub trait ReaderPool: Send + Sync {
    /// Transaction type the pool holds.
    type Transaction: PoolTransaction;

    /// See [`TransactionPool::block_info`].
    fn block_info(&self) -> BlockInfo;

    /// See [`TransactionPool::best_transactions`].
    fn best_transactions(
        &self,
    ) -> Box<dyn Iterator<Item = Arc<ValidPoolTransaction<Self::Transaction>>> + Send>;

    /// See [`TransactionPool::pending_transactions_listener_for`].
    fn pending_transactions_listener_for(
        &self,
        kind: TransactionListenerKind,
    ) -> mpsc::Receiver<TxHash>;

    /// See [`TransactionPool::get`].
    fn get(&self, hash: &TxHash) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// See [`TransactionPool::get_all`].
    fn get_all(&self, hashes: Vec<TxHash>) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// See [`TransactionPool::get_transaction_by_sender_and_nonce`].
    fn get_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// See [`TransactionPool::get_pending_transaction_by_sender_and_nonce`].
    fn get_pending_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;
}

impl<P: TransactionPool> ReaderPool for P {
    type Transaction = P::Transaction;

    fn block_info(&self) -> BlockInfo {
        TransactionPool::block_info(self)
    }

    fn best_transactions(
        &self,
    ) -> Box<dyn Iterator<Item = Arc<ValidPoolTransaction<Self::Transaction>>> + Send> {
        TransactionPool::best_transactions(self)
    }

    fn pending_transactions_listener_for(
        &self,
        kind: TransactionListenerKind,
    ) -> mpsc::Receiver<TxHash> {
        TransactionPool::pending_transactions_listener_for(self, kind)
    }

    fn get(&self, hash: &TxHash) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        TransactionPool::get(self, hash)
    }

    fn get_all(&self, hashes: Vec<TxHash>) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        TransactionPool::get_all(self, hashes)
    }

    fn get_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        TransactionPool::get_transaction_by_sender_and_nonce(self, sender, nonce)
    }

    fn get_pending_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        TransactionPool::get_pending_transaction_by_sender_and_nonce(self, sender, nonce)
    }
}

/// Background reader that drains the pool for one destination.
///
/// Each pass waits until at least half of the destination queue is free, refreshes its lanes, and
/// fills the free slots from two lanes: a configured percentage of picks goes to the oldest pending
/// transaction and the rest to the highest tip-per-gas bid (see [`LaneMix`] and [`LaneScheduler`]).
/// Transactions recently accepted by this destination's queue are skipped.
///
/// The lanes come from a full `best_transactions()` read about every [`Self::FULL_READ_INTERVAL`].
/// In between, the reader looks up the transactions the pool announces as pending and adds them to
/// the current lanes, so forwarding a new transaction does not cost a pass over every pending one.
/// Lanes that still hold transactions are reused for up to [`Self::SNAPSHOT_MAX_AGE`] before the
/// reader refreshes them.
///
/// The order is decided here, when a transaction is queued, and is fixed from then on. Keeping the
/// queue shallow is what lets a high bid that arrives during a burst overtake transactions that
/// are still in the pool.
///
/// A pass that finds nothing to send waits for the pool to announce a new pending transaction,
/// or for [`ReaderConfig::poll_interval`]. Waking on the announcement rather than on the interval
/// alone is what keeps an isolated transaction from waiting out the rest of an idle sleep before it
/// is forwarded. Protocol-nonce transactions due for a resend wake the reader and are looked up the
/// same way. A listener found full may have dropped announcements, so it triggers a repair read
/// within [`Self::REPAIR_READ_INTERVAL`].
///
/// After each full read the reader waits at least as long as that read took before reading the
/// pool again, so full reads use at most about half of the thread even when a deep pool makes
/// them slower than [`Self::FULL_READ_INTERVAL`]. While the lanes still hold transactions the
/// reader keeps filling the queue from them during the gap, so the gap only idles the thread once
/// they are used up. With a small pool the gap is microseconds, so an isolated transaction is not
/// delayed.
///
/// Conversion to the builder-RPC wire form happens here rather than in the
/// forwarder: this is the component that holds a [`ValidPoolTransaction`], and
/// it runs on a dedicated blocking thread, which keeps the EIP-2718 encoding
/// and pool snapshots off the shared async workers.
pub(crate) struct DestinationReader<P: ReaderPool, E = NoExtensions> {
    pool: P,
    config: ReaderConfig,
    recently_sent: RecentlySent,
    /// Rejections and transport failures reported by this destination's forwarder.
    failures: Option<mpsc::Receiver<(TxHash, InsertRejectionClass)>>,
    /// Optional wakeup signaled by the forwarder whenever it frees queue slots.
    capacity_notify: Option<Arc<Notify>>,
    /// Highest nonce of each sequence added to the current lanes since the last full read, or
    /// for a keyed sequence, found already sent by that read.
    queued: HashMap<BestTransactionLane, u64>,
    /// Min-heap of scheduled resend deadlines (`(due, hash)`) so resends fire without 100ms full
    /// pool walks.
    resend_heap: BinaryHeap<Reverse<(Instant, TxHash)>>,
    /// Set when an announced transaction could not be placed in nonce order (such as a mid-chain
    /// replacement or keyed 2D-nonce successor) or the announcement listener filled up, triggering
    /// a repair full read paced by [`Self::REPAIR_READ_INTERVAL`].
    needs_full_read: bool,
    /// See [`Self::FULL_READ_INTERVAL`]; a field so tests can pin it.
    full_read_interval: Duration,
    lane_mix: LaneMix,
    sender: mpsc::Sender<InsertValidatedTransaction<E>>,
    cancel: CancellationToken,
    builder_url: Url,
    url_label: Arc<str>,
}

impl<P, E> DestinationReader<P, E>
where
    P: ReaderPool + 'static,
    P::Transaction: BasePooledTx,
    E: ValidatedTransactionExtensions<P::Transaction>,
{
    /// Wait between checks for free queue capacity.
    const CAPACITY_POLL_INTERVAL: Duration = Duration::from_millis(1);

    /// Longest lanes that still hold transactions are reused before the reader refreshes them.
    ///
    /// Under a deep backlog the reader refills the queue from the current lanes instead of
    /// refreshing them for every free chunk. A transaction that arrives in the meantime waits up to
    /// this long to be considered, or as long as the last full read took if that was longer. A
    /// refresh within [`Self::FULL_READ_INTERVAL`] of the last full read adds only the announced
    /// transactions; after it, the refresh is a full read.
    const SNAPSHOT_MAX_AGE: Duration = Duration::from_millis(10);

    /// Backstop cadence between full pool reads while the announcement listener is open.
    ///
    /// Fresh arrivals are served via `get`/`get_all` lookups, due resends are driven by
    /// [`Self::resend_heap`], and out-of-order announcements, mid-chain replacements, or a full
    /// announcement listener trigger a repair full read capped at [`Self::REPAIR_READ_INTERVAL`]
    /// (100ms). This slower backstop sends keyed 2D-nonce and nonce-free resends and catches
    /// anything the other paths missed.
    /// Once the pool closes the announcement listener, every refresh is a full read.
    const FULL_READ_INTERVAL: Duration = Duration::from_secs(2);

    /// Minimum interval between repair full reads triggered by out-of-order announcements,
    /// mid-chain replacements, or a full announcement listener, keeping the worst-case scan rate capped at 10/s.
    const REPAIR_READ_INTERVAL: Duration = Duration::from_millis(100);

    /// Creates a reader for one destination.
    pub(crate) fn new(
        pool: P,
        config: ReaderConfig,
        sender: mpsc::Sender<InsertValidatedTransaction<E>>,
        cancel: CancellationToken,
        builder_url: Url,
    ) -> Self {
        let recently_sent = RecentlySent::new(config.resend_after, config.validity_hold);
        let lane_mix = LaneMix::new(config.fifo_percent);
        let url_label = builder_url.to_string().into();
        Self {
            pool,
            config,
            recently_sent,
            failures: None,
            capacity_notify: None,
            queued: HashMap::new(),
            resend_heap: BinaryHeap::new(),
            needs_full_read: false,
            full_read_interval: Self::FULL_READ_INTERVAL,
            lane_mix,
            sender,
            cancel,
            builder_url,
            url_label,
        }
    }

    /// Applies rejection and transport failure feedback reported on `failures` to the
    /// deduplication and backoff schedule.
    pub(crate) fn with_failure_reports(
        mut self,
        failures: mpsc::Receiver<(TxHash, InsertRejectionClass)>,
    ) -> Self {
        self.failures = Some(failures);
        self
    }

    /// Wakes [`Self::wait_for_capacity`] via `notify` when the forwarder drains the queue instead
    /// of sleeping for [`Self::CAPACITY_POLL_INTERVAL`].
    pub(crate) fn with_capacity_notify(mut self, notify: Arc<Notify>) -> Self {
        self.capacity_notify = Some(notify);
        self
    }

    /// Applies the failures the forwarder has reported since the last call, as of `now`.
    fn drain_failures(&mut self, now: Instant) {
        let Some(failures) = self.failures.as_mut() else { return };
        loop {
            match failures.try_recv() {
                Ok((hash, class)) => {
                    self.recently_sent.mark_rejected(&hash, class, now);
                    if let Some(due) = self.recently_sent.resend_due(&hash) {
                        self.resend_heap.push(Reverse((due, hash)));
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => return,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.failures = None;
                    return;
                }
            }
        }
    }

    /// Reader loop — runs until the [`CancellationToken`] is cancelled.
    ///
    /// Meant to be driven on its own blocking thread: snapshots and encoding run synchronously
    /// between awaits.
    pub(crate) async fn run(&mut self) {
        info!(
            builder_url = %self.builder_url,
            resend_after_ms = self.config.resend_after.as_millis() as u64,
            validity_hold_ms = self.config.validity_hold.as_millis() as u64,
            channel_capacity = self.config.channel_capacity,
            poll_interval_ms = self.config.poll_interval.as_millis() as u64,
            fifo_percent = self.config.fifo_percent,
            "starting transaction reader",
        );

        // Subscribed before the first snapshot, so nothing that becomes pending after it is missed.
        let mut pending =
            Some(self.pool.pending_transactions_listener_for(TransactionListenerKind::All));
        // When the last snapshot finished, how long it took, and what is left of it.
        let mut snapshot: Option<(Instant, Duration, Snapshot<P::Transaction>)> = None;
        // When the last full pool read finished and how long it took.
        let mut last_full: Option<(Instant, Duration)> = None;
        // Announced since the last pool read and not yet looked up.
        let mut announced = Vec::new();
        while self.wait_for_capacity().await {
            self.drain_failures(Instant::now());
            // A snapshot that still has transactions is reused until the pacing gap after it has
            // passed, so a deep backlog keeps refilling the queue instead of idling in the gap.
            let stale = snapshot.as_ref().is_none_or(|(taken_at, cost, lanes)| {
                lanes.is_empty() || taken_at.elapsed() >= Self::SNAPSHOT_MAX_AGE.max(*cost)
            });
            let repair_due = self.needs_full_read
                && last_full.is_none_or(|(taken_at, _)| {
                    taken_at.elapsed() >= Self::REPAIR_READ_INTERVAL.min(self.full_read_interval)
                });
            if stale || repair_due || (pending.is_some() && self.has_due_resend(Instant::now())) {
                if Self::drain_announcements(&mut pending, &mut announced) {
                    self.needs_full_read = true;
                }
                let recent_full = !repair_due
                    && last_full
                        .is_some_and(|(taken_at, _)| taken_at.elapsed() < self.full_read_interval);
                if recent_full && pending.is_some() {
                    let now = Instant::now();
                    let has_due = self.has_due_resend(now);
                    if !announced.is_empty() || has_due {
                        let mut lanes =
                            snapshot.take().map_or_else(LaneScheduler::new, |(_, _, lanes)| lanes);
                        if has_due {
                            self.push_due_resends(&mut lanes, now);
                        }
                        if !announced.is_empty() {
                            self.push_announced(&mut lanes, &mut announced);
                        }
                        let repair_ready_now = self.needs_full_read
                            && last_full.is_none_or(|(taken_at, _)| {
                                taken_at.elapsed()
                                    >= Self::REPAIR_READ_INTERVAL.min(self.full_read_interval)
                            });
                        snapshot = Some((Instant::now(), Duration::ZERO, lanes));
                        if repair_ready_now {
                            // Mid-chain replacement or out-of-order announcement: rebuild lanes
                            // without waiting for the 2s backstop (capped by REPAIR_READ_INTERVAL).
                            continue;
                        }
                    }
                } else {
                    let gap =
                        last_full.and_then(|(taken_at, cost)| cost.checked_sub(taken_at.elapsed()));
                    if let Some(gap) = gap {
                        tokio::select! {
                            () = time::sleep(gap) => {}
                            () = self.cancel.cancelled() => break,
                        }
                    }
                    // Everything announced so far is in the pool, so the snapshot below covers it.
                    Self::drain_announcements(&mut pending, &mut announced);
                    announced.clear();
                    self.needs_full_read = false;
                    let started = Instant::now();
                    let Some(lanes) = self.take_snapshot() else { break };
                    let taken_at = Instant::now();
                    last_full = Some((taken_at, taken_at - started));
                    snapshot = Some((taken_at, taken_at - started, lanes));
                }
            }
            let Some((_, _, lanes)) = snapshot.as_mut() else { break };

            Metrics::iterations(Arc::clone(&self.url_label)).increment(1);
            match self.fill_queue(lanes) {
                None => return,
                Some(0) => {
                    let wait = self.next_wait_duration(last_full, pending.is_some());
                    announced.extend(self.wait_for_pending(&mut pending, wait).await);
                }
                Some(_) => {}
            }
        }

        info!("reader cancelled, shutting down");
    }

    /// Reads the pool into a fresh [`Snapshot`], skipping transactions this destination's queue
    /// accepted recently. Returns `None` if the reader was cancelled while reading.
    fn take_snapshot(&mut self) -> Option<Snapshot<P::Transaction>> {
        let started = Instant::now();
        let mut txs_read: u64 = 0;
        let mut txs_ignored: u64 = 0;

        let base_fee = self.pool.block_info().pending_basefee;
        let ordering = UnifiedTipOrdering::<P::Transaction>::default();
        let mut lanes = LaneScheduler::new();
        self.queued.clear();
        // A full read covers every due resend currently in the pool; drain expired heap entries so
        // the heap stays bounded even if the announcement listener closes.
        while let Some(&Reverse((due, _))) = self.resend_heap.peek() {
            if due > started {
                break;
            }
            self.resend_heap.pop();
        }
        for tx in self.pool.best_transactions() {
            if self.cancel.is_cancelled() {
                info!("reader cancelled during iteration");
                return None;
            }

            txs_read += 1;
            if self.recently_sent.was_recently_sent_at(tx.hash(), started) {
                txs_ignored += 1;
                // A keyed predecessor cannot be looked up later, so record it now; otherwise its
                // announced successor would force another full read.
                if let Some(sequence) = BestTransactionLane::for_transaction(&tx)
                    && sequence.nonce_key != U256::ZERO
                {
                    self.queued.insert(sequence, tx.nonce());
                }
                continue;
            }

            let sequence = BestTransactionLane::for_transaction(&tx);
            // A resend ranks below every fresh transaction in the priority lane. In the FIFO lane
            // it ages from when it became due rather than from its old pool timestamp, so it goes
            // after transactions that were already waiting then, and ahead of later arrivals. The
            // resends a full read finds all at once therefore cannot jump the existing backlog.
            let (arrived, priority) = self.recently_sent.resend_due(tx.hash()).map_or_else(
                || (tx.timestamp, ordering.priority(&tx.transaction, base_fee)),
                |due| (due, Priority::None),
            );
            if let Some(sequence) = sequence {
                self.queued.insert(sequence, tx.nonce());
            }
            lanes.push(tx, sequence, arrived, priority);
        }
        self.recently_sent.prune_expired(started, Instant::now());

        if txs_read > 0 {
            Metrics::txs_read(Arc::clone(&self.url_label)).increment(txs_read);
            Metrics::txs_ignored(Arc::clone(&self.url_label)).increment(txs_ignored);
            Metrics::dedup_cache_size(Arc::clone(&self.url_label))
                .set(self.recently_sent.len() as f64);
            trace!(
                builder_url = %self.builder_url,
                txs_read = txs_read,
                txs_ignored = txs_ignored,
                dedup_cache = self.recently_sent.len(),
                "reader snapshot taken",
            );
        }
        Some(lanes)
    }

    /// Looks up `announced` transactions and adds those still pooled and not recently sent to
    /// `lanes`, in nonce order per sender so each sequence stays gapless. A transaction that
    /// cannot be placed in nonce order is left for the next full read.
    fn push_announced(
        &mut self,
        lanes: &mut Snapshot<P::Transaction>,
        announced: &mut Vec<TxHash>,
    ) {
        let now = Instant::now();
        let base_fee = self.pool.block_info().pending_basefee;
        let ordering = UnifiedTipOrdering::<P::Transaction>::default();
        let mut txs = self.lookup_hashes(std::mem::take(announced));
        txs.sort_unstable_by_key(|tx| (tx.sender(), tx.nonce(), *tx.hash()));
        txs.dedup_by_key(|tx| *tx.hash());
        for tx in txs {
            if self.recently_sent.was_recently_sent_at(tx.hash(), now) {
                continue;
            }
            let sequence = BestTransactionLane::for_transaction(&tx);
            if let Some(sequence) = sequence {
                if !self.in_nonce_order(&tx, sequence) {
                    self.needs_full_read = true;
                    continue;
                }
                self.queued.insert(sequence, tx.nonce());
            }
            let arrived = tx.timestamp;
            let priority = ordering.priority(&tx.transaction, base_fee);
            lanes.push(tx, sequence, arrived, priority);
        }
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

    fn has_due_resend(&self, now: Instant) -> bool {
        self.resend_heap.peek().is_some_and(|Reverse((due, _))| *due <= now)
    }

    fn next_wait_duration(
        &self,
        last_full: Option<(Instant, Duration)>,
        has_listener: bool,
    ) -> Duration {
        let mut wait = self.config.poll_interval;
        if !has_listener {
            return wait;
        }
        let now = Instant::now();
        if let Some((taken_at, _)) = last_full {
            let target = if self.needs_full_read {
                Self::REPAIR_READ_INTERVAL.min(self.full_read_interval)
            } else {
                self.full_read_interval
            };
            wait = wait.min((taken_at + target).saturating_duration_since(now));
        }
        if let Some(&Reverse((due, _))) = self.resend_heap.peek() {
            wait = wait.min(due.saturating_duration_since(now));
        }
        wait
    }

    /// Pops due entries from [`Self::resend_heap`] and pushes those still pending and executable
    /// into `lanes` in per-sender nonce order, ranked below fresh transactions.
    fn push_due_resends(&mut self, lanes: &mut Snapshot<P::Transaction>, now: Instant) {
        let mut due_entries: Vec<(TxHash, Instant)> = Vec::new();
        while let Some(&Reverse((due, hash))) = self.resend_heap.peek() {
            if due > now {
                break;
            }
            self.resend_heap.pop();
            if self.recently_sent.was_recently_sent_at(&hash, now) {
                continue;
            }
            due_entries.push((hash, due));
        }
        if due_entries.is_empty() {
            return;
        }
        let due_map: HashMap<TxHash, Instant> = due_entries.into_iter().collect();
        let mut txs = self.lookup_hashes(due_map.keys().copied().collect());
        txs.sort_unstable_by_key(|tx| (tx.sender(), tx.nonce(), *tx.hash()));
        let mut blocked_sequences: HashSet<BestTransactionLane> = HashSet::new();
        let mut pushed_this_pass: HashSet<(BestTransactionLane, u64)> = HashSet::new();
        for tx in txs {
            let Some(&due) = due_map.get(tx.hash()) else { continue };
            let sequence = BestTransactionLane::for_transaction(&tx);
            // `get`/`get_all` search every subpool, so confirm protocol-nonce resends are still
            // pending before re-forwarding. Keyed 2D-nonce and nonce-free resends are batched onto
            // the periodic 2s backstop `best_transactions()` read rather than forcing repair walks.
            let Some(sequence) = sequence else {
                continue;
            };
            if sequence.nonce_key != U256::ZERO || blocked_sequences.contains(&sequence) {
                continue;
            }
            let still_pending = self
                .pool
                .get_pending_transaction_by_sender_and_nonce(tx.sender(), tx.nonce())
                .is_some_and(|pending_tx| pending_tx.hash() == tx.hash());
            if !still_pending {
                continue;
            }
            if !self.resend_in_nonce_order(&tx, sequence, lanes, &pushed_this_pass, now) {
                blocked_sequences.insert(sequence);
                self.needs_full_read = true;
                continue;
            }
            self.queued.insert(sequence, tx.nonce());
            pushed_this_pass.insert((sequence, tx.nonce()));
            lanes.push(tx, Some(sequence), due, Priority::None);
        }
    }

    fn resend_in_nonce_order(
        &mut self,
        tx: &Arc<ValidPoolTransaction<P::Transaction>>,
        sequence: BestTransactionLane,
        lanes: &Snapshot<P::Transaction>,
        pushed_this_pass: &HashSet<(BestTransactionLane, u64)>,
        now: Instant,
    ) -> bool {
        let nonce = tx.nonce();
        if lanes.has_pending(&sequence)
            && self.queued.get(&sequence).is_some_and(|&last| nonce < last)
        {
            return false;
        }
        let Some(previous) = nonce.checked_sub(1) else { return true };
        if pushed_this_pass.contains(&(sequence, previous))
            || (lanes.has_pending(&sequence) && self.queued.get(&sequence) == Some(&previous))
        {
            return true;
        }
        self.pool
            .get_pending_transaction_by_sender_and_nonce(sequence.sender, previous)
            .is_none_or(|prev| self.recently_sent.was_recently_sent_at(prev.hash(), now))
    }

    /// Returns whether an announced `tx` can join the current lanes without the builder seeing its
    /// sequence out of nonce order.
    ///
    /// It can if it replaces or directly follows the sequence's latest transaction in the lanes, or
    /// if its predecessor has been sent or is no longer pooled. It cannot if a later nonce of the
    /// sequence is already in the lanes, since it would be sent after it, or if its predecessor is
    /// pooled but unsent, as when that announcement was dropped. Predecessors in Base transaction
    /// keyed nonce lanes cannot be looked up, so those are left to the full read too.
    fn in_nonce_order(
        &self,
        tx: &Arc<ValidPoolTransaction<P::Transaction>>,
        sequence: BestTransactionLane,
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
        self.pool
            .get_transaction_by_sender_and_nonce(sequence.sender, previous)
            .is_none_or(|previous| self.recently_sent.was_sent(previous.hash()))
    }

    /// Moves transactions from `lanes` into the destination queue until it is full or `lanes` is
    /// empty, alternating lanes per [`LaneMix`]. Returns how many were queued, or `None` if the
    /// forwarder is gone.
    fn fill_queue(&mut self, lanes: &mut Snapshot<P::Transaction>) -> Option<u64> {
        let now = Instant::now();
        let mut txs_sent: u64 = 0;
        let (mut standard_resent, mut validity_resent) = (0u64, 0u64);
        while self.sender.capacity() > 0 {
            let Some(tx) = lanes.pop(self.lane_mix.next_lane()) else { break };
            let hash = *tx.hash();
            // An announcement can repeat a transaction a full read already put in the lanes.
            if self.recently_sent.was_recently_sent_at(&hash, now) {
                continue;
            }
            match self.try_enqueue(&tx) {
                Ok(()) => {
                    let is_validity = Self::is_validity(&tx);
                    if self.recently_sent.was_sent(&hash) {
                        if is_validity { validity_resent += 1 } else { standard_resent += 1 }
                    }
                    self.recently_sent.mark_sent_at(hash, is_validity, now);
                    let is_key0_lane = BestTransactionLane::for_transaction(&tx)
                        .is_some_and(|seq| seq.nonce_key == U256::ZERO);
                    if !is_validity && is_key0_lane {
                        self.resend_heap.push(Reverse((now + self.config.resend_after, hash)));
                    }
                    txs_sent += 1;
                }
                // Only this reader produces into the queue, so capacity cannot shrink between the
                // check above and the send.
                Err(mpsc::error::TrySendError::Full(())) => break,
                Err(mpsc::error::TrySendError::Closed(())) => return None,
            }
        }
        Metrics::txs_sent(Arc::clone(&self.url_label)).increment(txs_sent);
        for (kind, resent) in [("standard", standard_resent), ("validity", validity_resent)] {
            if resent > 0 {
                Metrics::txs_resent(Arc::clone(&self.url_label), kind).increment(resent);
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
    ///
    /// Drops the listener once the pool closes it, so later waits fall back to the poll interval
    /// instead of spinning on a closed channel.
    fn drain_announcements(
        pending: &mut Option<mpsc::Receiver<TxHash>>,
        announced: &mut Vec<TxHash>,
    ) -> bool {
        let Some(receiver) = pending else { return false };
        let capacity = receiver.max_capacity();
        loop {
            match receiver.try_recv() {
                Ok(hash) => announced.push(hash),
                Err(mpsc::error::TryRecvError::Empty) => return announced.len() >= capacity,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    *pending = None;
                    return false;
                }
            }
        }
    }

    /// Waits until the pool announces a pending transaction, the poll interval elapses, or the
    /// reader is cancelled, whichever comes first. Returns the announced hash, if any.
    ///
    /// An announcement may concern a transaction the last full read already covered. Within
    /// [`Self::FULL_READ_INTERVAL`] of that read such a spurious wake costs one lookup; after it,
    /// the wake triggers the full read that is due anyway.
    async fn wait_for_pending(
        &self,
        pending: &mut Option<mpsc::Receiver<TxHash>>,
        timeout: Duration,
    ) -> Option<TxHash> {
        let announced = async {
            match pending {
                Some(receiver) => {
                    let hash = receiver.recv().await;
                    if hash.is_none() {
                        *pending = None;
                        time::sleep(timeout).await;
                    }
                    hash
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            hash = announced => hash,
            () = time::sleep(timeout) => None,
            () = self.cancel.cancelled() => None,
        }
    }

    /// Waits until at least half of the destination queue is free.
    ///
    /// Waiting for half rather than one slot means each snapshot fills a meaningful chunk of the
    /// queue instead of rebuilding the lanes for every request the forwarder takes. Returns
    /// `false` if the reader was cancelled or the forwarder is gone.
    ///
    /// Cancellation is checked before capacity, on every call: this is the reader loop's exit,
    /// and an idle reader with a free queue must still take it.
    async fn wait_for_capacity(&self) -> bool {
        let wanted = self.sender.max_capacity().div_ceil(2);
        loop {
            if self.cancel.is_cancelled() || self.sender.is_closed() {
                return false;
            }
            if self.sender.capacity() >= wanted {
                return true;
            }
            if let Some(notify) = &self.capacity_notify {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                // Re-check after registering the waiter so a drain racing registration cannot be
                // missed.
                if self.cancel.is_cancelled() || self.sender.is_closed() {
                    return false;
                }
                if self.sender.capacity() >= wanted {
                    return true;
                }
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => return false,
                    () = self.sender.closed() => return false,
                    () = notified => {}
                }
            } else {
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => return false,
                    () = self.sender.closed() => return false,
                    () = time::sleep(Self::CAPACITY_POLL_INTERVAL) => {}
                }
            }
        }
    }

    /// Returns whether `transaction` carries validity predicates, which hold it for
    /// [`ReaderConfig::validity_hold`] instead of resending it after the standard window.
    fn is_validity(transaction: &ValidPoolTransaction<P::Transaction>) -> bool {
        !transaction.transaction.validity_conditions().is_empty()
    }

    /// Attempts to queue the transaction without waiting on a stale pool snapshot.
    fn try_enqueue(
        &self,
        transaction: &Arc<ValidPoolTransaction<P::Transaction>>,
    ) -> Result<(), mpsc::error::TrySendError<()>> {
        let permit = self.sender.try_reserve()?;
        permit.send(Self::to_wire(transaction));
        Ok(())
    }

    /// Converts a pooled transaction into the request the forwarder relays.
    ///
    /// The bytes are the pooled transaction's cached EIP-2718 encoding, which mempool validation
    /// has already filled, so forwarding shares them instead of cloning and re-encoding.
    fn to_wire(
        transaction: &Arc<ValidPoolTransaction<P::Transaction>>,
    ) -> InsertValidatedTransaction<E> {
        InsertValidatedTransaction {
            transaction: ValidatedTransaction {
                sender: *transaction.sender_ref(),
                raw: BasePooledTx::encoded_2718(&transaction.transaction).into_owned(),
                metering: transaction.transaction.metering().cloned(),
                extensions: E::extract(transaction),
            },
            tx_hash: *transaction.transaction.hash(),
        }
    }
}

impl<P: ReaderPool, E> fmt::Debug for DestinationReader<P, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DestinationReader")
            .field("builder_url", &self.builder_url)
            .field("config", &self.config)
            .field("recently_sent", &self.recently_sent)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use alloy_consensus::{SignableTransaction, TxEip1559, transaction::Recovered};
    use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
    use base_common_consensus::{
        BasePooledTransaction as ConsensusPooledTransaction, BaseTransactionSigned, TxBase,
        TxBaseSigned, TxDeposit,
    };
    use base_execution_txpool::{BasePooledTransaction, ValidityOperator, ValidityPredicate};
    use reth_transaction_pool::{
        TransactionOrigin, identifier::TransactionId, noop::NoopTransactionPool,
    };

    use super::*;
    use crate::reader::lanes::Lane;

    /// Start and end of one `best_transactions()` call.
    type SnapshotSpan = (Instant, Instant);

    fn transaction(nonce: u64) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let sender = Address::repeat_byte((nonce + 1) as u8);
        let signed: BaseTransactionSigned = TxDeposit {
            source_hash: B256::with_last_byte(nonce as u8),
            from: sender,
            to: TxKind::Call(Address::repeat_byte(0x42)),
            mint: 0,
            value: U256::from(nonce),
            gas_limit: 21_000,
            is_system_transaction: false,
            input: Default::default(),
        }
        .into();
        let transaction = BasePooledTransaction::new(Recovered::new_unchecked(signed, sender), 128);
        Arc::new(ValidPoolTransaction {
            transaction_id: TransactionId::new(0u64.into(), nonce),
            transaction,
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    /// An EIP-1559 transaction from sender `sender` at `nonce`; another `salt` with the same
    /// sender and nonce makes a replacement.
    fn from_sender(
        sender: u8,
        nonce: u64,
        salt: u8,
    ) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let sender = Address::repeat_byte(sender);
        let signed: BaseTransactionSigned = TxEip1559 {
            chain_id: 1,
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 1,
            to: TxKind::Call(Address::repeat_byte(0x42)),
            value: U256::from(salt),
            access_list: Default::default(),
            input: Default::default(),
        }
        .into_signed(Signature::test_signature())
        .into();
        let transaction = BasePooledTransaction::new(Recovered::new_unchecked(signed, sender), 128);
        Arc::new(ValidPoolTransaction {
            transaction_id: TransactionId::new(0u64.into(), nonce),
            transaction,
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    /// A Base transaction from one sender in nonce lane 1.
    fn keyed(nonce: u64) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let tx = TxBase {
            chain_id: 1,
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
        let transaction = BasePooledTransaction::from_pooled(Recovered::new_unchecked(
            ConsensusPooledTransaction::Base(signed),
            Address::repeat_byte(0xd1),
        ));
        Arc::new(ValidPoolTransaction {
            transaction_id: TransactionId::new(0u64.into(), nonce),
            transaction,
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    type TestReader = DestinationReader<NoopTransactionPool<BasePooledTransaction>>;

    /// The queued form of `transaction(nonce)`, for seeding a queue directly.
    fn wire(nonce: u64) -> InsertValidatedTransaction {
        TestReader::to_wire(&transaction(nonce))
    }

    fn reader(
        sender: mpsc::Sender<InsertValidatedTransaction>,
        cancel: CancellationToken,
    ) -> TestReader {
        reader_for("http://builder.test", sender, cancel)
    }

    fn reader_for(
        url: &str,
        sender: mpsc::Sender<InsertValidatedTransaction>,
        cancel: CancellationToken,
    ) -> TestReader {
        DestinationReader::new(
            NoopTransactionPool::new(),
            ReaderConfig {
                resend_after: Duration::from_secs(4),
                validity_hold: Duration::from_secs(60),
                channel_capacity: 1,
                poll_interval: Duration::from_millis(1),
                fifo_percent: 20,
            },
            sender,
            cancel,
            url.parse().unwrap(),
        )
    }

    /// The wire form must carry the fields the builder RPC needs, or the queue would move
    /// well-formed-looking rows that the destination rejects.
    #[test]
    fn to_wire_carries_the_sender_hash_and_encoded_bytes() {
        let transaction = transaction(3);

        let converted = TestReader::to_wire(&transaction);

        assert_eq!(converted.tx_hash, *transaction.hash());
        assert_eq!(converted.transaction.sender, *transaction.sender_ref());
        assert!(converted.transaction.metering.is_none());
        assert!(!converted.transaction.raw.is_empty(), "the envelope must be encoded");
    }

    #[test]
    fn full_queue_leaves_the_transaction_for_a_fresh_snapshot() {
        let (sender, mut receiver) = mpsc::channel(1);
        sender.try_send(wire(0)).unwrap();
        let expected = transaction(1);
        let reader = reader(sender, CancellationToken::new());

        assert!(matches!(reader.try_enqueue(&expected), Err(mpsc::error::TrySendError::Full(()))));
        assert_eq!(receiver.try_recv().unwrap().tx_hash, wire(0).tx_hash);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn closed_queue_stops_the_reader() {
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        let reader = reader(sender, CancellationToken::new());

        assert!(matches!(
            reader.try_enqueue(&transaction(1)),
            Err(mpsc::error::TrySendError::Closed(()))
        ));
    }

    /// A pool whose snapshots block for `cost` and yield `txs`, announcing whatever arrives on
    /// `announcements` and reporting each snapshot's span on `snapshots`.
    fn costly_pool(
        cost: Duration,
        txs: Vec<Arc<ValidPoolTransaction<BasePooledTransaction>>>,
        announcements: mpsc::Receiver<TxHash>,
        snapshots: mpsc::UnboundedSender<SnapshotSpan>,
    ) -> MockReaderPool {
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        pool.expect_get().returning(|_| None);
        pool.expect_best_transactions().returning(move || {
            let started = Instant::now();
            std::thread::sleep(cost);
            let _ = snapshots.send((started, Instant::now()));
            Box::new(txs.clone().into_iter())
        });
        pool
    }

    /// A reader over `pool` that wakes only on announcements, never on the poll interval.
    fn paced_reader(
        pool: MockReaderPool,
        sender: mpsc::Sender<InsertValidatedTransaction>,
        cancel: CancellationToken,
    ) -> DestinationReader<MockReaderPool> {
        DestinationReader::new(
            pool,
            ReaderConfig {
                resend_after: Duration::from_secs(60),
                validity_hold: Duration::from_secs(60),
                channel_capacity: 64,
                poll_interval: Duration::from_secs(60),
                fifo_percent: 20,
            },
            sender,
            cancel,
            "http://builder.test".parse().unwrap(),
        )
    }

    /// Every wake under a steady stream of announcements finds nothing new to send, so without
    /// pacing the reader would snapshot back to back; each snapshot must instead be followed by a
    /// gap at least as long as it took.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continuous_announcements_pace_snapshots_by_their_cost() {
        const COST: Duration = Duration::from_millis(5);
        let txs: Vec<_> = (0..4).map(transaction).collect();
        let (announce, announcements) = mpsc::channel(16);
        let (snapshot_tx, mut snapshots) = mpsc::unbounded_channel();
        let (sender, mut queue) = mpsc::channel(64);
        let cancel = CancellationToken::new();
        let mut reader = paced_reader(
            costly_pool(COST, txs.clone(), announcements, snapshot_tx),
            sender,
            cancel.clone(),
        );
        reader.full_read_interval = Duration::ZERO;
        // A plain thread, so announcements keep coming while a snapshot blocks a runtime worker.
        let announcer = std::thread::spawn(move || {
            while !announce.is_closed() {
                let _ = announce.try_send(TxHash::ZERO);
                std::thread::sleep(Duration::from_micros(100));
            }
        });

        let run = tokio::spawn(async move { reader.run().await });
        // Waits for spans rather than a fixed time, so a slow machine only makes the test longer.
        let mut spans = Vec::new();
        time::timeout(Duration::from_secs(5), async {
            while spans.len() < 3 {
                spans.push(snapshots.recv().await.expect("the reader keeps snapshotting"));
            }
        })
        .await
        .expect("three snapshots are taken");
        cancel.cancel();
        time::timeout(Duration::from_secs(5), run).await.expect("reader exits").unwrap();
        announcer.join().unwrap();

        while let Ok(span) = snapshots.try_recv() {
            spans.push(span);
        }
        assert!(spans.len() >= 3, "too few snapshots to judge pacing: {}", spans.len());
        for pair in spans.windows(2) {
            let ((started, finished), (next, _)) = (pair[0], pair[1]);
            assert!(
                next - finished >= finished - started,
                "snapshot taking {:?} was followed after only {:?}",
                finished - started,
                next - finished,
            );
        }
        let mut delivered = Vec::new();
        while let Ok(forwarded) = queue.try_recv() {
            delivered.push(forwarded.tx_hash);
        }
        delivered.sort();
        let mut expected: Vec<_> = txs.iter().map(|tx| *tx.hash()).collect();
        expected.sort();
        assert_eq!(delivered, expected, "every transaction is forwarded exactly once");
    }

    /// A snapshot that still holds transactions keeps refilling the queue through the pacing gap,
    /// so a backlog larger than the queue drains from one snapshot instead of idling until the
    /// next one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backlog_keeps_refilling_from_the_snapshot_during_the_gap() {
        // Draining the backlog takes well past `SNAPSHOT_MAX_AGE` but well short of this cost.
        const COST: Duration = Duration::from_millis(500);
        const BACKLOG: usize = 40;
        let txs: Vec<_> = (0..BACKLOG as u64).map(transaction).collect();
        let (_announce, announcements) = mpsc::channel(16);
        let (snapshot_tx, mut snapshots) = mpsc::unbounded_channel();
        let (sender, mut queue) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let mut reader = paced_reader(
            costly_pool(COST, txs.clone(), announcements, snapshot_tx),
            sender,
            cancel.clone(),
        );

        let run = tokio::spawn(async move { reader.run().await });
        let mut delivered = Vec::new();
        time::timeout(Duration::from_secs(5), async {
            while delivered.len() < BACKLOG {
                delivered.push(queue.recv().await.expect("the reader keeps forwarding").tx_hash);
                time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the whole backlog is forwarded");
        let snapshots_taken = std::iter::from_fn(|| snapshots.try_recv().ok()).count();
        cancel.cancel();
        time::timeout(Duration::from_secs(5), run).await.expect("reader exits").unwrap();

        assert_eq!(snapshots_taken, 1, "the backlog drains from the first snapshot");
        delivered.sort();
        let mut expected: Vec<_> = txs.iter().map(|tx| *tx.hash()).collect();
        expected.sort();
        assert_eq!(delivered, expected, "every transaction is forwarded exactly once");
    }

    /// Shortly after a full read, an announced transaction is looked up and forwarded on its own
    /// instead of by reading every pending transaction again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_announcement_soon_after_a_full_read_is_forwarded_by_lookup() {
        let tx = transaction(0);
        let (announce, announcements) = mpsc::channel(16);
        let (read_tx, mut reads) = mpsc::unbounded_channel();
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        pool.expect_best_transactions().returning(move || {
            let _ = read_tx.send(());
            Box::new(std::iter::empty())
        });
        let pooled = Arc::clone(&tx);
        pool.expect_get()
            .returning(move |hash| (hash == pooled.hash()).then(|| Arc::clone(&pooled)));
        let (sender, mut queue) = mpsc::channel(64);
        let cancel = CancellationToken::new();
        let mut reader = paced_reader(pool, sender, cancel.clone());
        // No second full read can come due during the test, so only a lookup can forward it.
        reader.full_read_interval = Duration::from_secs(3600);

        let run = tokio::spawn(async move { reader.run().await });
        reads.recv().await.expect("the reader starts with a full read");
        announce.send(*tx.hash()).await.unwrap();
        let forwarded = time::timeout(Duration::from_secs(5), queue.recv())
            .await
            .expect("the announced transaction is forwarded")
            .unwrap();
        cancel.cancel();
        time::timeout(Duration::from_secs(5), run).await.expect("reader exits").unwrap();

        assert_eq!(forwarded.tx_hash, *tx.hash());
        assert!(reads.try_recv().is_err(), "no second full read was needed");
    }

    /// A successor announced while its predecessor is pooled but unsent, as when the
    /// predecessor's announcement was dropped, must wait for the full read rather than reach the
    /// builder ahead of it; once the predecessor has been sent, the successor goes by lookup.
    #[test]
    fn an_announced_successor_waits_until_its_predecessor_was_sent() {
        let (previous, next) = (from_sender(0xaa, 4, 1), from_sender(0xaa, 5, 2));
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        let pooled = Arc::clone(&next);
        pool.expect_get()
            .returning(move |hash| (hash == pooled.hash()).then(|| Arc::clone(&pooled)));
        let pooled = Arc::clone(&previous);
        pool.expect_get_transaction_by_sender_and_nonce()
            .returning(move |_, nonce| (nonce == 4).then(|| Arc::clone(&pooled)));
        let (sender, _queue) = mpsc::channel(4);
        let mut reader = paced_reader(pool, sender, CancellationToken::new());
        let mut lanes = LaneScheduler::new();

        reader.push_announced(&mut lanes, &mut vec![*next.hash()]);
        assert!(lanes.is_empty(), "held back while the predecessor is unsent");

        reader.recently_sent.mark_sent(*previous.hash(), false);
        reader.push_announced(&mut lanes, &mut vec![*next.hash()]);
        assert_eq!(lanes.pop(Lane::Priority).map(|tx| *tx.hash()), Some(*next.hash()));
    }

    /// A replacement announced while later nonces of its sender wait in the lanes would be sent
    /// after them, so it is left for the full read, which orders the sequence again.
    #[test]
    fn a_replacement_behind_later_nonces_waits_for_the_full_read() {
        let (first, second) = (from_sender(0xaa, 0, 1), from_sender(0xaa, 1, 2));
        let replacement = from_sender(0xaa, 0, 3);
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        let txs = vec![Arc::clone(&first), Arc::clone(&second)];
        pool.expect_best_transactions().returning(move || Box::new(txs.clone().into_iter()));
        let pooled = Arc::clone(&replacement);
        pool.expect_get()
            .returning(move |hash| (hash == pooled.hash()).then(|| Arc::clone(&pooled)));
        let (sender, _queue) = mpsc::channel(4);
        let mut reader = paced_reader(pool, sender, CancellationToken::new());
        let mut lanes = reader.take_snapshot().unwrap();

        reader.push_announced(&mut lanes, &mut vec![*replacement.hash()]);

        let order: Vec<_> =
            std::iter::from_fn(|| lanes.pop(Lane::Fifo)).map(|tx| *tx.hash()).collect();
        assert_eq!(order, vec![*first.hash(), *second.hash()]);
    }

    /// A transaction that becomes pending without an announcement must still be forwarded by a later full read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_transaction_without_an_announcement_is_forwarded_by_a_later_full_read() {
        let tx = transaction(0);
        let (_announce, announcements) = mpsc::channel(16);
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        pool.expect_get().returning(|_| None);
        // Pending only after the first read, and never announced.
        let pending = Arc::clone(&tx);
        let mut first = true;
        pool.expect_best_transactions().returning(move || {
            let txs =
                if std::mem::take(&mut first) { Vec::new() } else { vec![Arc::clone(&pending)] };
            Box::new(txs.into_iter())
        });
        let (sender, mut queue) = mpsc::channel(64);
        let cancel = CancellationToken::new();
        let mut reader: DestinationReader<MockReaderPool> = DestinationReader::new(
            pool,
            ReaderConfig {
                resend_after: Duration::from_secs(60),
                validity_hold: Duration::from_secs(60),
                channel_capacity: 64,
                poll_interval: ReaderConfig::POLL_INTERVAL,
                fifo_percent: 20,
            },
            sender,
            cancel.clone(),
            "http://builder.test".parse().unwrap(),
        );

        let run = tokio::spawn(async move { reader.run().await });
        let forwarded = time::timeout(Duration::from_secs(5), queue.recv())
            .await
            .expect("the unannounced transaction is forwarded")
            .unwrap();
        cancel.cancel();
        time::timeout(Duration::from_secs(5), run).await.expect("reader exits").unwrap();

        assert_eq!(forwarded.tx_hash, *tx.hash());
    }

    /// A full listener channel means the pool may have dropped announcements, so the reader reads
    /// the whole pool again instead of leaving those transactions to the backstop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_listener_triggers_a_repair_read() {
        const LISTENER_CAPACITY: usize = 4;
        let dropped = transaction(0);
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
        let (sender, mut queue) = mpsc::channel(64);
        let cancel = CancellationToken::new();
        let mut reader = paced_reader(pool, sender, cancel.clone());
        // The backstop cannot come due during the test, so only a repair read can forward it.
        reader.full_read_interval = Duration::from_secs(3600);

        let run = tokio::spawn(async move { reader.run().await });
        let forwarded = time::timeout(Duration::from_secs(5), queue.recv())
            .await
            .expect("the transaction with a dropped announcement is forwarded")
            .unwrap();
        cancel.cancel();
        time::timeout(Duration::from_secs(5), run).await.expect("reader exits").unwrap();

        assert_eq!(forwarded.tx_hash, *dropped.hash());
    }

    /// The resends a full read finds rank below fresh transactions, so a burst of them cannot
    /// hold a fresh transaction back, even when the resend entered the pool first.
    #[test]
    fn a_full_read_ranks_a_resend_below_a_fresh_transaction() {
        let (resend, fresh) = (transaction(0), transaction(1));
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        let txs = vec![Arc::clone(&resend), Arc::clone(&fresh)];
        pool.expect_best_transactions().returning(move || Box::new(txs.clone().into_iter()));
        let (sender, _queue) = mpsc::channel(4);
        let mut reader: DestinationReader<MockReaderPool> = DestinationReader::new(
            pool,
            ReaderConfig {
                resend_after: Duration::ZERO,
                validity_hold: Duration::from_secs(60),
                channel_capacity: 4,
                poll_interval: ReaderConfig::POLL_INTERVAL,
                fifo_percent: 0,
            },
            sender,
            CancellationToken::new(),
            "http://builder.test".parse().unwrap(),
        );
        reader.recently_sent.mark_sent(*resend.hash(), false);

        let mut lanes = reader.take_snapshot().unwrap();

        assert_eq!(lanes.pop(Lane::Priority).map(|tx| *tx.hash()), Some(*fresh.hash()));
    }

    /// A resend still pooled keeps ranking below fresh transactions when reads are further apart
    /// than its entry would otherwise be kept, even if the read reaches it last.
    #[test]
    fn a_resend_ranks_below_fresh_transactions_however_far_apart_reads_are() {
        const RESEND_AFTER: Duration = Duration::from_millis(50);
        // Created first, so as a fresh transaction it would win every tie on age.
        let resend = from_sender(0xaa, 0, 1);
        // More fresh transactions than lookups between the timed sweeps a read used to run.
        let mut txs: Vec<_> = (0..1_000).map(|nonce| from_sender(0xbb, nonce, 0)).collect();
        txs.push(Arc::clone(&resend));
        let total = txs.len();
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_best_transactions().returning(move || Box::new(txs.clone().into_iter()));
        let (sender, _queue) = mpsc::channel(4);
        let mut reader: DestinationReader<MockReaderPool> = DestinationReader::new(
            pool,
            ReaderConfig {
                resend_after: RESEND_AFTER,
                validity_hold: Duration::from_secs(60),
                channel_capacity: 4,
                poll_interval: ReaderConfig::POLL_INTERVAL,
                fifo_percent: 0,
            },
            sender,
            CancellationToken::new(),
            "http://builder.test".parse().unwrap(),
        );
        reader.recently_sent.mark_sent(*resend.hash(), false);
        reader.take_snapshot().unwrap();

        std::thread::sleep(3 * RESEND_AFTER);
        let mut lanes = reader.take_snapshot().unwrap();

        let order: Vec<_> =
            std::iter::from_fn(|| lanes.pop(Lane::Priority)).map(|tx| *tx.hash()).collect();
        assert_eq!(order.len(), total);
        assert_eq!(order.last(), Some(resend.hash()));
    }

    /// `tx` carrying a block-number validity predicate.
    fn with_validity(
        tx: &Arc<ValidPoolTransaction<BasePooledTransaction>>,
    ) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let predicate = ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThan,
            value: U256::from(1_000),
        };
        Arc::new(ValidPoolTransaction {
            transaction_id: tx.transaction_id,
            transaction: tx.transaction.clone().with_validity_predicates(vec![predicate]),
            propagate: tx.propagate,
            timestamp: tx.timestamp,
            origin: tx.origin,
            authority_ids: None,
        })
    }

    /// A validity transaction is not resent on a timer, while a standard transaction sent with it
    /// is; a reported forwarding failure puts the validity transaction back on the standard
    /// schedule.
    #[test]
    fn a_validity_transaction_is_resent_only_after_a_reported_failure() {
        let standard = from_sender(0xaa, 0, 1);
        let validity = with_validity(&from_sender(0xbb, 0, 2));
        assert_ne!(standard.hash(), validity.hash());
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        let txs = vec![Arc::clone(&standard), Arc::clone(&validity)];
        pool.expect_best_transactions().returning(move || Box::new(txs.clone().into_iter()));
        let (sender, mut queue) = mpsc::channel(4);
        let (report, failures) = mpsc::channel(4);
        let mut reader: DestinationReader<MockReaderPool> = DestinationReader::new(
            pool,
            ReaderConfig {
                resend_after: Duration::ZERO,
                validity_hold: Duration::from_secs(60),
                channel_capacity: 4,
                poll_interval: ReaderConfig::POLL_INTERVAL,
                fifo_percent: 20,
            },
            sender,
            CancellationToken::new(),
            "http://builder.test".parse().unwrap(),
        )
        .with_failure_reports(failures);

        let mut lanes = reader.take_snapshot().unwrap();
        assert_eq!(reader.fill_queue(&mut lanes), Some(2), "both are sent the first time");
        while queue.try_recv().is_ok() {}

        let mut lanes = reader.take_snapshot().unwrap();
        assert_eq!(reader.fill_queue(&mut lanes), Some(1));
        assert_eq!(queue.try_recv().unwrap().tx_hash, *standard.hash());
        assert!(queue.try_recv().is_err(), "the validity transaction is held");

        report.try_send((*validity.hash(), InsertRejectionClass::Transient)).unwrap();
        reader.drain_failures(Instant::now());
        let mut lanes = reader.take_snapshot().unwrap();
        assert_eq!(reader.fill_queue(&mut lanes), Some(2));
        let mut resent = vec![queue.try_recv().unwrap().tx_hash, queue.try_recv().unwrap().tx_hash];
        resent.sort();
        let mut expected = vec![*standard.hash(), *validity.hash()];
        expected.sort();
        assert_eq!(resent, expected, "the failed validity transaction is resent");
    }

    /// A validity transaction rejected for a reason that can still clear is sent again from the
    /// resend heap once its slow retry is due, without a full read.
    #[test]
    fn a_rejected_validity_transaction_is_resent_from_the_heap() {
        let validity = with_validity(&from_sender(0xbb, 0, 2));
        let mut pool = MockReaderPool::new();
        let pooled = Arc::clone(&validity);
        pool.expect_get()
            .returning(move |hash| (hash == pooled.hash()).then(|| Arc::clone(&pooled)));
        let pending = Arc::clone(&validity);
        pool.expect_get_pending_transaction_by_sender_and_nonce()
            .returning(move |_, nonce| (nonce == 0).then(|| Arc::clone(&pending)));
        let (sender, _queue) = mpsc::channel(4);
        let (report, failures) = mpsc::channel(4);
        let mut reader =
            paced_reader(pool, sender, CancellationToken::new()).with_failure_reports(failures);
        reader.recently_sent = RecentlySent::new(Duration::from_secs(4), Duration::from_secs(120));
        let now = Instant::now();
        reader.recently_sent.mark_sent_at(*validity.hash(), true, now);

        report.try_send((*validity.hash(), InsertRejectionClass::ReplacementUnderpriced)).unwrap();
        reader.drain_failures(now);
        let mut lanes = LaneScheduler::new();
        reader.push_due_resends(&mut lanes, now + Duration::from_secs(29));
        assert!(lanes.is_empty(), "held until the slow retry is due");
        reader.push_due_resends(&mut lanes, now + Duration::from_secs(30));

        assert_eq!(lanes.pop(Lane::Priority).map(|tx| *tx.hash()), Some(*validity.hash()));
    }

    /// Cancelling while the reader waits out the gap after an expensive snapshot must end the
    /// reader at once rather than after the gap or another snapshot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_during_the_pacing_gap_returns_promptly() {
        // The join bound must stay well below the cost, or a reader that starts another snapshot
        // instead of waiting out the gap would still pass.
        const COST: Duration = Duration::from_secs(2);
        let (_announce, announcements) = mpsc::channel(16);
        let (snapshot_tx, _snapshots) = mpsc::unbounded_channel();
        let (sender, mut queue) = mpsc::channel(64);
        let cancel = CancellationToken::new();
        let mut reader = paced_reader(
            costly_pool(COST, vec![transaction(0)], announcements, snapshot_tx),
            sender,
            cancel.clone(),
        );

        let run = tokio::spawn(async move { reader.run().await });
        queue.recv().await.expect("the first snapshot's transaction is forwarded");
        // Long enough to be well into whatever follows the first snapshot, short of its cost.
        time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();

        time::timeout(Duration::from_millis(500), run)
            .await
            .expect("reader exits well before the gap or another snapshot ends")
            .unwrap();
    }

    #[tokio::test]
    async fn wait_for_capacity_wakes_immediately_on_notify() {
        use futures::FutureExt;

        let notify = Arc::new(Notify::new());
        let cfg = ReaderConfig {
            resend_after: Duration::from_secs(4),
            validity_hold: Duration::from_secs(60),
            channel_capacity: 2,
            poll_interval: ReaderConfig::POLL_INTERVAL,
            fifo_percent: 20,
        };
        let (sender, receiver) = mpsc::channel(2);
        let reader: DestinationReader<MockReaderPool> = DestinationReader::new(
            MockReaderPool::new(),
            cfg,
            sender.clone(),
            CancellationToken::new(),
            "http://builder.test".parse().unwrap(),
        )
        .with_capacity_notify(Arc::clone(&notify));
        let url: url::Url = "http://127.0.0.1:1".parse().unwrap();
        let config = Arc::new(crate::forwarder::ForwarderConfig {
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
        let mut forwarder =
            crate::forwarder::DestinationForwarder::new(url, client, receiver, config)
                .with_capacity_notify(notify);

        let tx = transaction(0);
        for _ in 0..20 {
            sender.try_send(DestinationReader::<MockReaderPool>::to_wire(&tx)).unwrap();
            sender.try_send(DestinationReader::<MockReaderPool>::to_wire(&tx)).unwrap();

            let wait_fut = reader.wait_for_capacity();
            tokio::pin!(wait_fut);
            assert!(
                wait_fut.as_mut().now_or_never().is_none(),
                "must wait while destination queue is full"
            );

            // Real forwarder drain signals `Notify`; next poll resolves immediately with no timer.
            assert!(!forwarder.drain_queue_once());
            assert_eq!(
                wait_fut.now_or_never(),
                Some(true),
                "forwarder drain must wake wait_for_capacity immediately without polling sleep"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resend_heap_fires_due_resends_without_full_pool_reads() {
        let tx = transaction(0);
        let (_announce, announcements) = mpsc::channel(16);
        let (read_tx, mut reads) = mpsc::unbounded_channel();
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        let initial = Arc::clone(&tx);
        pool.expect_best_transactions().returning(move || {
            let _ = read_tx.send(());
            Box::new(std::iter::once(Arc::clone(&initial)))
        });
        let pooled = Arc::clone(&tx);
        pool.expect_get()
            .returning(move |hash| (hash == pooled.hash()).then(|| Arc::clone(&pooled)));
        let pending_tx = Arc::clone(&tx);
        pool.expect_get_pending_transaction_by_sender_and_nonce().returning(move |s, n| {
            (s == pending_tx.sender() && n == pending_tx.nonce()).then(|| Arc::clone(&pending_tx))
        });

        let (sender, mut queue) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let mut reader: DestinationReader<MockReaderPool> = DestinationReader::new(
            pool,
            ReaderConfig {
                resend_after: Duration::from_millis(40),
                validity_hold: Duration::from_secs(60),
                channel_capacity: 16,
                poll_interval: Duration::from_secs(5),
                fifo_percent: 20,
            },
            sender,
            cancel.clone(),
            "http://builder.test".parse().unwrap(),
        );
        reader.full_read_interval = Duration::from_secs(3600);

        let run = tokio::spawn(async move { reader.run().await });
        let first = time::timeout(Duration::from_secs(2), queue.recv()).await.unwrap().unwrap();
        assert_eq!(first.tx_hash, *tx.hash());
        reads.recv().await.expect("initial full read");

        // Second delivery must come from the resend heap without triggering a second full read.
        let second = time::timeout(Duration::from_secs(2), queue.recv()).await.unwrap().unwrap();
        assert_eq!(second.tx_hash, *tx.hash());
        assert!(reads.try_recv().is_err(), "resend fired via min-heap without a second full read");

        cancel.cancel();
        time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mid_chain_replacement_triggers_immediate_full_read_despite_2s_backstop() {
        let first = from_sender(0xaa, 0, 1);
        let second = from_sender(0xaa, 1, 2);
        let replacement = from_sender(0xaa, 0, 3);
        let (announce, announcements) = mpsc::channel(16);

        let state = Arc::new(std::sync::Mutex::new(vec![Arc::clone(&first), Arc::clone(&second)]));
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        pool.expect_pending_transactions_listener_for().return_once(move |_| announcements);
        let state_read = Arc::clone(&state);
        pool.expect_best_transactions().returning(move || {
            let txs = state_read.lock().unwrap().clone();
            Box::new(txs.into_iter())
        });
        let repl = Arc::clone(&replacement);
        pool.expect_get().returning(move |hash| (hash == repl.hash()).then(|| Arc::clone(&repl)));

        let (sender, mut queue) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let mut reader = paced_reader(pool, sender, cancel.clone());
        // Pin backstop huge so only the immediate dirty trigger can deliver the replacement.
        reader.full_read_interval = Duration::from_secs(3600);

        let run = tokio::spawn(async move { reader.run().await });
        assert_eq!(queue.recv().await.unwrap().tx_hash, *first.hash());
        assert_eq!(queue.recv().await.unwrap().tx_hash, *second.hash());

        // Replace nonce 0 while self.queued already holds nonce 1 for this sender.
        *state.lock().unwrap() = vec![Arc::clone(&replacement), Arc::clone(&second)];
        announce.send(*replacement.hash()).await.unwrap();

        let delivered = time::timeout(Duration::from_secs(5), queue.recv())
            .await
            .expect("mid-chain replacement must trigger a repair read")
            .unwrap();
        assert_eq!(delivered.tx_hash, *replacement.hash());

        cancel.cancel();
        time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
    }

    #[test]
    fn an_announced_keyed_successor_of_a_sent_transaction_needs_no_full_read() {
        let (first, second) = (keyed(0), keyed(1));
        let mut pool = MockReaderPool::new();
        pool.expect_block_info().returning(BlockInfo::default);
        let read = Arc::clone(&first);
        pool.expect_best_transactions()
            .returning(move || Box::new(vec![Arc::clone(&read)].into_iter()));
        let announced = Arc::clone(&second);
        pool.expect_get().returning(move |_| Some(Arc::clone(&announced)));
        let (sender, mut queue) = mpsc::channel(4);
        let mut reader = paced_reader(pool, sender, CancellationToken::new());
        let mut lanes = reader.take_snapshot().unwrap();
        assert_eq!(reader.fill_queue(&mut lanes), Some(1));

        let mut lanes = reader.take_snapshot().unwrap();
        reader.push_announced(&mut lanes, &mut vec![*second.hash()]);

        assert!(!reader.needs_full_read);
        assert_eq!(reader.fill_queue(&mut lanes), Some(1));
        assert_eq!(queue.try_recv().unwrap().tx_hash, *first.hash());
        assert_eq!(queue.try_recv().unwrap().tx_hash, *second.hash());
    }

    #[test]
    fn resend_heap_skips_transaction_no_longer_pending() {
        let tx = from_sender(0xbb, 0, 1);
        let mut pool = MockReaderPool::new();
        let pooled = Arc::clone(&tx);
        pool.expect_get()
            .returning(move |hash| (hash == pooled.hash()).then(|| Arc::clone(&pooled)));
        // Transaction is still in the pool (`get` returns Some), e.g. in BaseFee/Queued,
        // but no longer pending.
        pool.expect_get_pending_transaction_by_sender_and_nonce().returning(|_, _| None);

        let (sender, _queue) = mpsc::channel(4);
        let mut reader = paced_reader(pool, sender, CancellationToken::new());
        let past = Instant::now() - Duration::from_secs(1);
        reader.resend_heap.push(Reverse((past, *tx.hash())));

        let mut lanes = LaneScheduler::new();
        reader.push_due_resends(&mut lanes, Instant::now());
        assert!(lanes.is_empty(), "non-pending transaction must not be re-forwarded");
    }

    #[test]
    fn announced_batch_uses_get_all_for_multiple_hashes() {
        let first = from_sender(0xc1, 0, 1);
        let second = from_sender(0xc2, 0, 2);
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

        let (sender, _queue) = mpsc::channel(4);
        let mut reader = paced_reader(pool, sender, CancellationToken::new());
        let mut lanes = LaneScheduler::new();
        let mut hashes = vec![*first.hash(), *second.hash()];
        reader.push_announced(&mut lanes, &mut hashes);
        assert!(hashes.is_empty());
        assert!(lanes.pop(Lane::Priority).is_some());
        assert!(lanes.pop(Lane::Priority).is_some());
        assert!(lanes.is_empty());
    }

    #[tokio::test]
    async fn multi_nonce_chain_resends_in_order_without_extra_full_reads() {
        let tx0 = from_sender(0xd0, 0, 3);
        let tx1 = from_sender(0xd0, 1, 2);
        let tx2 = from_sender(0xd0, 2, 1);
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

        let (sender, mut queue) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let config = ReaderConfig {
            poll_interval: Duration::from_millis(5),
            resend_after: Duration::from_millis(40),
            validity_hold: Duration::from_secs(60),
            channel_capacity: 16,
            fifo_percent: 20,
        };
        let mut reader = DestinationReader::<_, NoExtensions>::new(
            pool,
            config,
            sender,
            cancel.clone(),
            "http://builder.test".parse().unwrap(),
        );
        reader.full_read_interval = Duration::from_secs(3600);
        let run = tokio::spawn(async move { reader.run().await });

        // First delivery of all 3 nonces from the single initial full read.
        let mut first_pass = Vec::new();
        for _ in 0..3 {
            let item = time::timeout(Duration::from_secs(2), queue.recv()).await.unwrap().unwrap();
            first_pass.push(item.tx_hash);
        }
        assert_eq!(first_pass, vec![*tx0.hash(), *tx1.hash(), *tx2.hash()]);
        assert_eq!(full_reads.load(Ordering::SeqCst), 1);

        // Resends come due together; all 3 resend in gapless order with ZERO extra full reads.
        let mut second_pass = Vec::new();
        for _ in 0..3 {
            let item = time::timeout(Duration::from_secs(2), queue.recv()).await.unwrap().unwrap();
            second_pass.push(item.tx_hash);
        }
        assert_eq!(second_pass, vec![*tx0.hash(), *tx1.hash(), *tx2.hash()]);
        assert_eq!(
            full_reads.load(Ordering::SeqCst),
            1,
            "multi-nonce chain resends must not trigger repair full reads"
        );

        cancel.cancel();
        time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
    }
}
