//! Lane-aware parking over an existing best-transactions iterator.

use std::{
    collections::{BinaryHeap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
    time::Duration,
};

use alloy_primitives::{
    Address, B256, TxHash, U256,
    map::{HashMap, HashSet, hash_map::Entry},
};
use rayon::prelude::*;
use reth_transaction_pool::{
    BestTransactions, BestTransactionsAttributes, EthPoolTransaction, PoolTransaction,
    TransactionOrdering, TransactionPool, ValidPoolTransaction, error::InvalidPoolTransactionError,
    noop::NoopTransactionPool,
};
use revm::{database::TransitionState, state::EvmState};

use crate::{
    BasePooledTx, BestTransactionPriority, DormancyBuild, GAS_BUCKETS, TopHeap, UnifiedTipOrdering,
    ValidityClock, best::MergeBestTransactions, ready_index::gas_bucket,
};

/// The fewest woken roots whose priorities are computed in parallel. Below it, waking the thread
/// pool costs more than it saves: a commit wakes this few at most, a burst hundreds of thousands.
pub const PARALLEL_OFFER_MIN: usize = 4_096;

/// A sequential transaction lane whose members must execute in nonce order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BestTransactionLane {
    /// Transaction sender whose nonces define the lane.
    pub sender: Address,
    /// Nonce channel key, with zero representing the protocol nonce lane.
    pub nonce_key: U256,
}

/// Iteration-local state for a sequential transaction lane.
#[derive(Debug)]
pub enum BestTransactionLaneState<T>
where
    T: PoolTransaction,
{
    /// The lane has an unresolved head and buffers any descendants yielded by the source.
    Occupied(VecDeque<Arc<ValidPoolTransaction<T>>>),
    /// The lane's head is held and none of its descendants has been pulled yet.
    Held,
    /// The lane was terminally invalidated and is excluded for the remainder of the iterator.
    Invalid,
}

impl BestTransactionLane {
    /// Returns the sequential lane for a transaction, or `None` for an independent nonce-free
    /// Base transaction.
    pub fn for_transaction<T>(transaction: &Arc<ValidPoolTransaction<T>>) -> Option<Self>
    where
        T: BasePooledTx,
    {
        let nonce_key = transaction.transaction.base_tx_nonce_channel_key();
        if nonce_key.is_none() && transaction.transaction.is_base_tx_nonce_free() {
            return None;
        }
        Some(Self { sender: transaction.sender(), nonce_key: nonce_key.unwrap_or_default() })
    }
}

/// Extra lifecycle operations required to temporarily park best transactions.
pub trait ParkableBestTransactions<T>:
    BestTransactions<Item = Arc<ValidPoolTransaction<T>>>
where
    T: PoolTransaction,
{
    /// Temporarily parks a transaction that was yielded by this iterator.
    fn park(&mut self, transaction: &Arc<ValidPoolTransaction<T>>);

    /// Makes a parked transaction eligible to compete by priority again.
    fn promote(&mut self, transaction_hash: TxHash) -> bool;

    /// Invalidates a parked transaction for the remainder of this iterator.
    fn discard_parked(
        &mut self,
        transaction_hash: TxHash,
        kind: InvalidPoolTransactionError,
    ) -> bool;

    /// Records that a yielded transaction committed and releases its lane successor.
    fn mark_committed(&mut self, transaction: &Arc<ValidPoolTransaction<T>>);

    /// Offers the dormant transactions a committed transaction's `state` may satisfy, each
    /// followed by the rest of its lane, and returns whether it offered any. The wake stops once
    /// the build's validity clock allows no more; what it leaves dormant waits for the build's
    /// seal. The default keeps no dormancy index and wakes nothing.
    fn wake_by_state(&mut self, _state: &EvmState) -> bool {
        false
    }
    /// Records that the block has `gas` left, so candidates whose gas limit exceeds it, which the
    /// block would reject, need not be offered. The default ignores it.
    fn limit_gas(&mut self, _gas: u64) {}

    /// Bounds the iterator's work on validity transactions by the build's validity `clock`.
    /// The iterator charges the clock for the validity transactions it pulls from the pool, and
    /// once the clock is spent it offers no validity transaction, pulls none and wakes no dormant
    /// one, whoever spent it. A call to `next` that starts before the clock is spent may still
    /// yield one. The default ignores the clock and keeps offering them.
    fn set_validity_clock(&mut self, _clock: ValidityClock) {}
}

/// The dormant transactions a commit that wrote the given state may satisfy, found for at most
/// the given time: nonce-free transactions and lane roots. Reading them leaves the pool unchanged.
pub type DormancyWake<T> =
    Box<dyn Fn(&EvmState, Duration) -> Vec<Arc<ValidPoolTransaction<T>>> + Send + Sync>;

/// The rest of a woken root's lane as the pool holds it now, in nonce order, or `None` when the
/// root no longer heads its lane and is not offered.
pub type WokenRun<T> = Box<
    dyn Fn(&Arc<ValidPoolTransaction<T>>) -> Option<Vec<Arc<ValidPoolTransaction<T>>>>
        + Send
        + Sync,
>;

/// How many roots [`WokenOffer::new`] keys on one thread at a time.
pub const OFFER_CHUNK: usize = 1 << 14;

/// How many roots an offer ordered ahead of a build heaps first. Ordered off the build's path, it
/// heaps more than a build would, so a build popping many rarely refills.
pub const OFFER_HEAPED: usize = 1 << 16;

/// Woken heap entries split by gas bucket, as lists of chunks; see [`TopHeap::extend_chunks`].
pub type BucketedEntries<P> = Vec<Vec<Vec<(BestTransactionPriority<P>, usize)>>>;

/// The roots of a [`WokenOffer`], shared so the pool, not the build, frees them.
pub type OfferRoots<T> = Arc<Vec<Arc<ValidPoolTransaction<T>>>>;

/// Whether a woken root an offer ordered ahead of the build holds is still woken and waiting.
/// Takes a batch, since each call reads the pool under its lock.
pub type StillPending<T> = Box<dyn Fn(&[Arc<ValidPoolTransaction<T>>]) -> Vec<bool> + Send + Sync>;

/// How many roots of an offer ordered ahead of the build are checked under one read of the pool.
pub const PENDING_CHECK_BATCH: usize = 64;

/// The pending wakes ordered ahead of a build, off its path: their priorities at `base_fee`, in
/// one heap per gas bucket, as [`ParkedBestTransactions`] keeps the roots it offers. It stands for
/// the pending wakes of dormancy tip `tip` up to position `log_end` of the pool's pending log, at
/// priority epoch `epoch`; a build on that tip and base fee in that epoch offers it, with what was
/// woken since, instead of ordering every pending wake itself. Roots it holds that stopped being
/// pending are left out as the build reaches them.
pub struct WokenOffer<T: PoolTransaction, P: Ord + Clone> {
    /// The base fee the priorities are at.
    pub base_fee: u64,
    /// The dormancy tip the wakes are pending on.
    pub tip: B256,
    /// The priority epoch the priorities were computed in.
    pub epoch: u64,
    /// The position in the pending log the offer covers wakes up to.
    pub log_end: u64,
    roots: OfferRoots<T>,
    heaps: Vec<TopHeap<(BestTransactionPriority<P>, usize)>>,
}

impl<T: PoolTransaction, P: Ord + Clone> std::fmt::Debug for WokenOffer<T, P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WokenOffer")
            .field("base_fee", &self.base_fee)
            .field("tip", &self.tip)
            .field("epoch", &self.epoch)
            .field("log_end", &self.log_end)
            .field("roots", &self.roots.len())
            .finish_non_exhaustive()
    }
}

impl<T: BasePooledTx, P: Ord + Clone + Send + Sync> WokenOffer<T, P> {
    /// Orders `roots` by their priority under `ordering` at `base_fee`, leaving out those that
    /// cannot pay it, as a build offering them would.
    pub fn new<O>(
        ordering: &O,
        base_fee: u64,
        roots: Vec<Arc<ValidPoolTransaction<T>>>,
        (tip, epoch, log_end): (B256, u64, u64),
    ) -> Self
    where
        O: TransactionOrdering<Transaction = T, PriorityValue = P> + Sync,
    {
        // Roots that cannot pay the base fee are never heaped, so they are never reached.
        let (by_bucket, _) = Self::key_by_bucket(ordering, base_fee, &roots, 0, |_| Some(true));
        let heaps = by_bucket
            .into_par_iter()
            .map(|chunks| {
                let mut heap = TopHeap::with_first_refill(OFFER_HEAPED);
                if !chunks.is_empty() {
                    heap.extend_chunks(chunks);
                }
                heap
            })
            .collect();
        Self { base_fee, tip, epoch, log_end, roots: Arc::new(roots), heaps }
    }

    /// Keys `roots`, the woken roots from index `base` on, by priority under `ordering` at
    /// `base_fee`, in parallel chunks of [`OFFER_CHUNK`], as heap entries split by gas bucket:
    /// one list of chunks per bucket, so no entry is copied again on its way into a heap. Roots
    /// that cannot pay the base fee are left out, and so are those `keep` rejects; those it defers
    /// are returned by index, for the caller to key itself.
    fn key_by_bucket<O>(
        ordering: &O,
        base_fee: u64,
        roots: &[Arc<ValidPoolTransaction<T>>],
        base: usize,
        keep: impl Fn(&Arc<ValidPoolTransaction<T>>) -> Option<bool> + Sync,
    ) -> (BucketedEntries<P>, Vec<usize>)
    where
        O: TransactionOrdering<Transaction = T, PriorityValue = P> + Sync,
    {
        let chunks: Vec<(Vec<Vec<_>>, Vec<usize>)> = roots
            .par_chunks(OFFER_CHUNK)
            .enumerate()
            .map(|(chunk, roots)| {
                let mut by_bucket: Vec<Vec<_>> =
                    (0..GAS_BUCKETS.len()).map(|_| Vec::new()).collect();
                let mut deferred = Vec::new();
                for (offset, root) in roots.iter().enumerate() {
                    let index = base + chunk * OFFER_CHUNK + offset;
                    if root.transaction.effective_tip_per_gas(base_fee).is_none() {
                        continue;
                    }
                    match keep(root) {
                        Some(true) => {}
                        Some(false) => {
                            deferred.push(index);
                            continue;
                        }
                        None => continue,
                    }
                    let priority = BestTransactionPriority::new(ordering, root, base_fee);
                    by_bucket[gas_bucket(root.transaction.gas_limit())].push((priority, index));
                }
                (by_bucket, deferred)
            })
            .collect();
        let mut by_bucket: Vec<Vec<Vec<_>>> = (0..GAS_BUCKETS.len()).map(|_| Vec::new()).collect();
        let mut deferred = Vec::new();
        for (chunk, chunk_deferred) in chunks {
            deferred.extend(chunk_deferred);
            for (bucket, entries) in chunk.into_iter().enumerate() {
                if !entries.is_empty() {
                    by_bucket[bucket].push(entries);
                }
            }
        }
        (by_bucket, deferred)
    }

    /// How many roots the offer holds.
    pub fn len(&self) -> usize {
        self.roots.len()
    }

    /// The roots the offer holds.
    pub const fn roots(&self) -> &OfferRoots<T> {
        &self.roots
    }

    /// Whether the offer holds no roots.
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }
}

/// How a build offers dormant transactions that may hold again: those the pool already found
/// woken when the build started, a commit wake, and the lookup of each one's lane.
pub struct DormancyWakes<T: PoolTransaction> {
    /// The id of the build the wakes are for, which tells offers to it from earlier ones.
    pub build: u64,
    /// Dormant transactions woken before the build started, which it offers from the start.
    pub pending: Vec<Arc<ValidPoolTransaction<T>>>,
    /// Finds the dormant transactions each commit may satisfy.
    pub wake: DormancyWake<T>,
    /// Reads a woken root's lane once the build reaches it.
    pub run: WokenRun<T>,
}

impl<T: PoolTransaction> std::fmt::Debug for DormancyWakes<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DormancyWakes")
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

/// A transaction pool that can create lane-aware parkable best iterators.
pub trait ParkableTransactionPool: TransactionPool
where
    Self::Transaction: BasePooledTx,
{
    /// Returns a parkable best iterator using the supplied fee attributes. For the build that
    /// owns the dormancy index, `dormancy`, it leaves dormant transactions out and offers them
    /// again when a commit wakes them.
    ///
    /// The iterator is a snapshot of every store taken when it is created:
    /// transactions added afterwards are not yielded, so a block build only
    /// sees transactions that arrived before it started. The exception is a
    /// lane a commit wakes from dormancy, which rejoins with its current run.
    fn best_transactions_with_attributes_and_parking(
        &self,
        attributes: BestTransactionsAttributes,
        dormancy: Option<&DormancyBuild>,
    ) -> Box<dyn ParkableBestTransactions<Self::Transaction>>;

    /// Starts a build of block `block_number` on `parent` against the pool's dormancy index,
    /// after the build applied `pre_selection` writes such as system calls and deposits, and
    /// before it takes its snapshot. The build may spend `cutoff` on validity transactions; the
    /// wakes that start it are the first charge on the returned build's clock, and they are
    /// charged at most half of it. They can take longer than that half: what to wake is
    /// collected before the first check of the limit, and a batch of 64 that has started
    /// finishes. Returns `None` if the pool has no index or another build owns it.
    fn begin_dormancy_build(
        &self,
        _parent: B256,
        _block_number: u64,
        _pre_selection: Option<&TransitionState>,
        _cutoff: Duration,
    ) -> Option<DormancyBuild> {
        None
    }
}

/// Lane-aware parking over an existing best-transactions iterator.
///
/// The inner iterator remains responsible for nonce contiguity and source ordering. This adapter
/// buffers descendants that the inner iterator unlocks while an earlier member of their lane is
/// parked or waiting for an execution outcome, and offers dormant transactions a commit wakes.
pub struct ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    inner: I,
    ordering: O,
    base_fee: u64,
    source_head: Option<(Arc<ValidPoolTransaction<T>>, Option<BestTransactionLane>)>,
    lanes: HashMap<BestTransactionLane, BestTransactionLaneState<T>>,
    parked: HashMap<TxHash, (Arc<ValidPoolTransaction<T>>, Option<BestTransactionLane>)>,
    ready: HashMap<TxHash, (Arc<ValidPoolTransaction<T>>, Option<BestTransactionLane>)>,
    ready_heap: BinaryHeap<(BestTransactionPriority<O::PriorityValue>, TxHash)>,
    wake: Option<DormancyWake<T>>,
    run: Option<WokenRun<T>>,
    /// Woken dormant roots by priority, one heap per gas bucket. A root moves into the ready set
    /// with its lane only once it is the best candidate, so a wake costs a priority per root, not
    /// its lane, and buckets the block can no longer fit are dropped whole. The heaps order only
    /// their best roots, since a build pops few of a large wake.
    woken: Vec<TopHeap<(BestTransactionPriority<O::PriorityValue>, usize)>>,
    /// The bucket [`Self::best_woken_bucket`] last found, until a heap changes.
    woken_best: Option<Option<usize>>,
    woken_roots: Vec<Arc<ValidPoolTransaction<T>>>,
    /// The roots an offer ordered ahead of the build brought, which the woken heaps index first,
    /// ahead of `woken_roots`. They are checked as the build reaches them, since the offer was
    /// ordered before the build started: one that stopped being pending, or was offered already,
    /// is left out.
    ordered_roots: OfferRoots<T>,
    /// Whether a root an offer ordered ahead of the build holds is still pending.
    still_pending: Option<StillPending<T>>,
    /// Indexes of ordered roots found still pending, which are offered when reached. As for
    /// pending wakes the build reads at its start, an offer stands for the build: a root found
    /// pending once during the build is offered, as the snapshot it would have been read in.
    checked: HashSet<usize>,
    /// Roots offered so far, so a root woken twice is offered once; for transactions without a
    /// [`crate::ValidityClassification`], which records it instead.
    woken_seen: HashSet<TxHash>,
    /// The id of the build the iterator serves, which offers are recorded against.
    build: u64,
    /// Woken roots whose lane is read only once they commit, so roots the build parks or skips
    /// cost no lane read.
    unread_runs: HashMap<BestTransactionLane, Arc<ValidPoolTransaction<T>>>,
    /// The block's remaining gas, shared with the sources that skip what cannot fit.
    gas_left: Option<Arc<AtomicU64>>,
    /// Hands `inner` the build's validity clock.
    set_source_validity_clock: Option<fn(&mut I, ValidityClock)>,
    /// The build's validity clock; no validity transaction is yielded or woken once it is spent.
    validity_clock: Option<ValidityClock>,
}

impl<T, I, O> std::fmt::Debug for ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParkedBestTransactions")
            .field("lanes", &self.lanes.len())
            .field("parked", &self.parked.len())
            .field("ready", &self.ready.len())
            .field("wake", &self.wake.is_some())
            .field("validity_clock", &self.validity_clock)
            .finish_non_exhaustive()
    }
}

impl<T, I, O> ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    /// Creates a lane-aware parking adapter.
    pub fn new(inner: I, ordering: O, base_fee: u64) -> Self {
        Self {
            inner,
            ordering,
            base_fee,
            source_head: None,
            lanes: HashMap::default(),
            parked: HashMap::default(),
            ready: HashMap::default(),
            ready_heap: BinaryHeap::new(),
            wake: None,
            run: None,
            woken: (0..GAS_BUCKETS.len()).map(|_| TopHeap::new()).collect(),
            woken_best: None,
            woken_roots: Vec::new(),
            ordered_roots: Arc::default(),
            still_pending: None,
            checked: HashSet::default(),
            woken_seen: HashSet::default(),
            build: 0,
            unread_runs: HashMap::default(),
            gas_left: None,
            set_source_validity_clock: None,
            validity_clock: None,
        }
    }

    /// Shares the block's remaining gas, as [`ParkableBestTransactions::limit_gas`] reports it,
    /// with the sources reading `gas_left`.
    pub fn with_gas_left(mut self, gas_left: Option<Arc<AtomicU64>>) -> Self {
        self.gas_left = gas_left;
        self
    }

    /// Offers the pending wakes `offer` ordered ahead of the build, each still pending when the
    /// build reaches it, as `still_pending` tells. Must come before
    /// [`Self::with_dormancy_wakes`], which offers what was woken since.
    pub fn with_woken_offer(
        mut self,
        offer: Option<WokenOffer<T, O::PriorityValue>>,
        still_pending: StillPending<T>,
    ) -> Self {
        let Some(offer) = offer else { return self };
        debug_assert!(self.woken_roots.is_empty(), "an ordered offer comes first");
        if !self.woken_roots.is_empty() || offer.base_fee != self.base_fee {
            return self;
        }
        self.ordered_roots = offer.roots;
        self.woken = offer.heaps;
        self.woken_best = None;
        self.still_pending = Some(still_pending);
        self
    }

    /// Offers the dormant transactions `wakes` holds and those each commit wakes.
    pub fn with_dormancy_wakes(mut self, wakes: Option<DormancyWakes<T>>) -> Self {
        if let Some(wakes) = wakes {
            self.wake = Some(wakes.wake);
            self.run = Some(wakes.run);
            self.build = wakes.build;
            self.offer_woken(wakes.pending);
        }
        self
    }

    /// Adds woken dormant roots, each once, to the woken heap. Roots that cannot pay the base fee
    /// are left out, as the merge leaves them out of the source.
    fn offer_woken(&mut self, roots: Vec<Arc<ValidPoolTransaction<T>>>) {
        if roots.is_empty() {
            return;
        }
        if roots.len() >= PARALLEL_OFFER_MIN {
            return self.offer_many_woken(roots);
        }
        let (ordering, base_fee, build) = (&self.ordering, self.base_fee, self.build);
        let mut by_bucket: Vec<Vec<_>> = (0..self.woken.len()).map(|_| Vec::new()).collect();
        for root in roots {
            if root.transaction.effective_tip_per_gas(base_fee).is_none() {
                continue;
            }
            let fresh = match root.transaction.validity_classification() {
                Some(classification) => classification.offer_to(build),
                None => self.woken_seen.insert(*root.hash()),
            };
            if !fresh {
                continue;
            }
            let priority = BestTransactionPriority::new(ordering, &root, base_fee);
            by_bucket[gas_bucket(root.transaction.gas_limit())]
                .push((priority, self.ordered_roots.len() + self.woken_roots.len()));
            self.woken_roots.push(root);
        }
        self.woken_best = None;
        for (heap, added) in self.woken.iter_mut().zip(by_bucket) {
            if !added.is_empty() {
                heap.extend(added);
            }
        }
    }

    /// Offers a burst's woken roots, keyed in parallel; only the dedup of roots without a
    /// [`crate::ValidityClassification`], which are few, runs on this thread.
    fn offer_many_woken(&mut self, roots: Vec<Arc<ValidPoolTransaction<T>>>) {
        let (ordering, base_fee, build) = (&self.ordering, self.base_fee, self.build);
        let start = self.woken_roots.len();
        let base = self.ordered_roots.len() + start;
        self.woken_roots.extend(roots);
        let (mut by_bucket, deferred) = WokenOffer::<T, O::PriorityValue>::key_by_bucket(
            ordering,
            base_fee,
            &self.woken_roots[start..],
            base,
            |root| {
                root.transaction.validity_classification().map_or(Some(false), |classification| {
                    classification.offer_to(build).then_some(true)
                })
            },
        );
        for index in deferred {
            let root = &self.woken_roots[index - self.ordered_roots.len()];
            if self.woken_seen.insert(*root.hash()) {
                let priority = BestTransactionPriority::new(ordering, root, base_fee);
                by_bucket[gas_bucket(root.transaction.gas_limit())].push(vec![(priority, index)]);
            }
        }
        self.woken_best = None;
        for (heap, chunks) in self.woken.iter_mut().zip(by_bucket) {
            if !chunks.is_empty() {
                heap.extend_chunks(chunks);
            }
        }
    }

    /// Moves the best woken root into the ready set. The rest of its lane, as the pool holds it
    /// then, is read when the root commits.
    fn release_woken(&mut self) {
        let Some((_, index)) = self.best_woken_bucket().and_then(|bucket| self.woken[bucket].pop())
        else {
            return;
        };
        self.woken_best = None;
        let ordered = self.ordered_roots.len();
        let root = match index.checked_sub(ordered) {
            Some(index) => Arc::clone(&self.woken_roots[index]),
            None => Arc::clone(&self.ordered_roots[index]),
        };
        if index < ordered && !self.offer_ordered_ahead(&root, index) {
            return;
        }
        let lane = BestTransactionLane::for_transaction(&root);
        if self.inject(Arc::clone(&root), Vec::new())
            && let Some(lane) = lane
            && self.run.is_some()
        {
            self.unread_runs.insert(lane, root);
        }
    }

    /// The priority of the best woken root, once it is known to be offered: ordered roots at the
    /// top of the best bucket are checked first, a batch at a time, and those no longer pending
    /// are dropped, so the priority compared against the other sources is that of a root the
    /// build takes.
    fn best_checked_woken(&mut self) -> Option<BestTransactionPriority<O::PriorityValue>> {
        loop {
            let bucket = self.best_woken_bucket()?;
            let (priority, index) = self.woken[bucket].peek()?.clone();
            if index >= self.ordered_roots.len() || self.checked.contains(&index) {
                return Some(priority);
            }
            self.check_ordered(bucket);
        }
    }

    /// Checks the unchecked ordered roots among the next [`PENDING_CHECK_BATCH`] entries at the
    /// top of `bucket`, whose top is one, putting back those still pending and the rest.
    fn check_ordered(&mut self, bucket: usize) {
        let ordered = self.ordered_roots.len();
        let (mut unchecked, mut kept) = (Vec::new(), Vec::new());
        while unchecked.len() + kept.len() < PENDING_CHECK_BATCH {
            let Some(entry) = self.woken[bucket].pop() else { break };
            if entry.1 < ordered && !self.checked.contains(&entry.1) {
                unchecked.push(entry);
            } else {
                kept.push(entry);
            }
        }
        let roots: Vec<_> =
            unchecked.iter().map(|(_, index)| Arc::clone(&self.ordered_roots[*index])).collect();
        let pending = self.still_pending.as_ref().map_or_else(Vec::new, |check| check(&roots));
        for (entry, pending) in unchecked.into_iter().zip(pending) {
            if pending {
                self.checked.insert(entry.1);
                kept.push(entry);
            }
        }
        self.woken[bucket].extend(kept);
        self.woken_best = None;
    }

    /// Whether `root`, which an offer ordered ahead of the build holds at `index`, is offered
    /// now: it was found still pending and was not offered to this build already. Records the
    /// offer.
    fn offer_ordered_ahead(&mut self, root: &Arc<ValidPoolTransaction<T>>, index: usize) -> bool {
        if !self.checked.contains(&index) {
            return false;
        }
        match root.transaction.validity_classification() {
            Some(classification) => classification.offer_to(self.build),
            None => self.woken_seen.insert(*root.hash()),
        }
    }

    /// The gas bucket holding the best woken root the block can still fit, dropping the buckets
    /// it cannot.
    fn best_woken_bucket(&mut self) -> Option<usize> {
        let gas_left =
            self.gas_left.as_ref().map_or(u64::MAX, |gas| gas.load(AtomicOrdering::Relaxed));
        // The cached best stands until a heap changes or the block can no longer fit it; buckets
        // that stopped fitting are dropped on the next full scan.
        if let Some(best) = self.woken_best
            && best.is_none_or(|bucket| GAS_BUCKETS[bucket] <= gas_left)
        {
            return best;
        }
        let mut best: Option<usize> = None;
        for bucket in 0..self.woken.len() {
            if self.woken[bucket].is_empty() {
                continue;
            }
            if GAS_BUCKETS[bucket] > gas_left {
                self.woken[bucket].clear();
                continue;
            }
            let better = best.is_none_or(|current| {
                self.woken[bucket].peek().map(|(priority, _)| priority)
                    > self.woken[current].peek().map(|(priority, _)| priority)
            });
            if better {
                best = Some(bucket);
            }
        }
        self.woken_best = Some(best);
        best
    }

    /// Moves woken roots into the ready set while nothing else outranks them. The wake that found
    /// them was charged to the validity clock already.
    fn release_outranking_woken(&mut self) {
        while let Some(woken) = self.best_checked_woken() {
            let source = self.source_head.as_ref().map(|(source, _)| self.priority(source));
            let ready = self.ready_priority().cloned();
            if source.is_some_and(|source| source > woken)
                || ready.is_some_and(|ready| ready > woken)
            {
                break;
            }
            self.release_woken();
        }
    }

    /// Buffers the rest of `lane` behind its committed woken root, if it was not read yet. A root
    /// that no longer heads its lane brings nothing.
    fn read_woken_run(&mut self, lane: BestTransactionLane) {
        let Some(root) = self.unread_runs.remove(&lane) else { return };
        let Some(run) = self.run.as_ref().and_then(|run| run(&root)) else { return };
        if let Some(BestTransactionLaneState::Occupied(buffered)) = self.lanes.get_mut(&lane) {
            buffered.extend(run);
        }
    }

    /// Hands the source the build's validity clock through `set`, so the source charges the
    /// validity transactions it pulls and stops pulling them once the clock is spent, without
    /// this adapter pulling each one to drop it.
    pub fn with_source_validity_clock(mut self, set: fn(&mut I, ValidityClock)) -> Self {
        self.set_source_validity_clock = Some(set);
        self
    }

    /// Whether the build's validity clock still allows validity work.
    pub fn validity_open(&self) -> bool {
        self.validity_clock.as_ref().is_none_or(|clock| !clock.is_spent())
    }

    /// Offers a transaction the source never yielded, followed in its lane by `run`, as if it had
    /// been parked and promoted. Skipped when the iterator already holds a member of its lane.
    /// Returns whether it was offered.
    pub fn inject(
        &mut self,
        transaction: Arc<ValidPoolTransaction<T>>,
        run: Vec<Arc<ValidPoolTransaction<T>>>,
    ) -> bool {
        let lane = BestTransactionLane::for_transaction(&transaction);
        if let Some(lane) = lane {
            match self.lanes.entry(lane) {
                Entry::Occupied(_) => return false,
                Entry::Vacant(vacant) => {
                    vacant.insert(BestTransactionLaneState::Occupied(run.into()));
                }
            }
        }
        self.push_ready(transaction, lane);
        true
    }

    /// Returns a complete priority key for a transaction.
    pub fn priority(
        &self,
        transaction: &Arc<ValidPoolTransaction<T>>,
    ) -> BestTransactionPriority<O::PriorityValue> {
        BestTransactionPriority::new(&self.ordering, transaction, self.base_fee)
    }

    /// Adds a transaction and its sequential lane to the priority-ordered ready set.
    pub fn push_ready(
        &mut self,
        transaction: Arc<ValidPoolTransaction<T>>,
        lane: Option<BestTransactionLane>,
    ) {
        let hash = *transaction.hash();
        if self.ready.contains_key(&hash) {
            return;
        }
        let priority = self.priority(&transaction);
        self.ready.insert(hash, (transaction, lane));
        self.ready_heap.push((priority, hash));
    }

    /// Releases the next buffered transaction in a committed lane.
    pub fn release_lane(&mut self, lane: BestTransactionLane) {
        let next = match self.lanes.entry(lane) {
            Entry::Occupied(mut entry) => match entry.get_mut() {
                BestTransactionLaneState::Occupied(buffered) => {
                    let next = buffered.pop_front();
                    if next.is_none() {
                        entry.remove();
                    }
                    next
                }
                BestTransactionLaneState::Held => {
                    entry.remove();
                    return;
                }
                BestTransactionLaneState::Invalid => return,
            },
            Entry::Vacant(_) => return,
        };
        if let Some(next) = next {
            self.push_ready(next, Some(lane));
        }
    }

    /// Terminally invalidates a lane for the remainder of this iterator.
    ///
    /// Buffered descendants have already been consumed from `inner`. Invalidating the yielded lane
    /// head notifies `inner`, whose lane bookkeeping excludes its remaining descendants.
    ///
    /// Parked and ready members of the lane are not removed here: the build loop invalidates a
    /// lane on every rejection, and scanning both maps each time costs O(parked + ready) per
    /// rejection. [`BestTransactionLaneState::Invalid`] is terminal, so `promote`, `discard_parked`,
    /// [`Self::ready_priority`], and [`Self::pop_ready`] drop those members when they next touch
    /// them.
    pub fn invalidate_lane(&mut self, lane: BestTransactionLane) {
        self.lanes.insert(lane, BestTransactionLaneState::Invalid);
        if self.source_head.as_ref().is_some_and(|(_, head_lane)| *head_lane == Some(lane)) {
            self.source_head = None;
        }
    }

    /// Returns whether `lane` was terminally invalidated during this iteration.
    pub fn is_lane_invalid(&self, lane: Option<BestTransactionLane>) -> bool {
        lane.is_some_and(|lane| {
            matches!(self.lanes.get(&lane), Some(BestTransactionLaneState::Invalid))
        })
    }

    /// Pulls through blocked descendants until the next source candidate is lane-eligible.
    ///
    /// Consuming occupied-lane descendants is the intentionally naive BASE-253 implementation:
    /// the source only exposes other lanes after these transactions are pulled and buffered. The
    /// `Invalid` arm is defensive because terminal invalidation is already forwarded to `inner`,
    /// whose [`BestTransactions`] contract excludes the invalid transaction's descendants.
    ///
    /// A held head's lane buffers only the head's direct successor, which is marked invalid in
    /// `inner` so the source drops the rest of the lane instead of handing it over member by
    /// member. The head can still commit with its successor in this build; later members wait for
    /// the next one.
    pub fn fill_source_head(&mut self) {
        while self.source_head.is_none() {
            let Some(transaction) = self.inner.next() else {
                break;
            };
            let lane = BestTransactionLane::for_transaction(&transaction);
            if let Some(state) = lane.and_then(|lane| self.lanes.get_mut(&lane)) {
                match state {
                    BestTransactionLaneState::Invalid => continue,
                    BestTransactionLaneState::Occupied(buffered) => buffered.push_back(transaction),
                    BestTransactionLaneState::Held => {
                        let kind =
                            MergeBestTransactions::<T, O>::predecessor_invalid(transaction.nonce());
                        self.inner.mark_invalid(&transaction, kind);
                        *state = BestTransactionLaneState::Occupied(VecDeque::from([transaction]));
                    }
                }
                continue;
            }
            self.source_head = Some((transaction, lane));
        }
    }

    /// Removes stale and invalid-lane heap entries and returns the highest-priority ready key.
    pub fn ready_priority(&mut self) -> Option<&BestTransactionPriority<O::PriorityValue>> {
        while let Some(&(_, hash)) = self.ready_heap.peek() {
            let live = self.ready.get(&hash).map(|(_, lane)| !self.is_lane_invalid(*lane));
            if live == Some(true) {
                break;
            }
            if live == Some(false) {
                self.ready.remove(&hash);
            }
            self.ready_heap.pop();
        }
        self.ready_heap.peek().map(|(priority, _)| priority)
    }

    /// Pops the highest-priority ready transaction and its sequential lane, skipping stale heap
    /// entries and members of invalidated lanes.
    pub fn pop_ready(
        &mut self,
    ) -> Option<(Arc<ValidPoolTransaction<T>>, Option<BestTransactionLane>)> {
        loop {
            let (_, hash) = self.ready_heap.pop()?;
            if let Some(entry) = self.ready.remove(&hash)
                && !self.is_lane_invalid(entry.1)
            {
                return Some(entry);
            }
        }
    }

    /// Records a transaction as yielded and occupies its sequential lane.
    pub fn record_yielded(
        &mut self,
        transaction: Arc<ValidPoolTransaction<T>>,
        lane: Option<BestTransactionLane>,
    ) -> Arc<ValidPoolTransaction<T>> {
        if let Some(lane) = lane {
            self.lanes
                .entry(lane)
                .or_insert_with(|| BestTransactionLaneState::Occupied(VecDeque::new()));
        }
        transaction
    }
}

impl<T, I, O> Iterator for ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    type Item = Arc<ValidPoolTransaction<T>>;

    fn next(&mut self) -> Option<Self::Item> {
        // Read before pulling: the validity transaction whose pull spends the clock is still
        // yielded, so the work already done on it is not thrown away.
        let validity_open = self.validity_open();
        loop {
            self.fill_source_head();

            // A woken root joins the ready set once nothing else outranks it, and none does once
            // the clock is spent.
            if validity_open {
                self.release_outranking_woken();
            }

            let ready_priority = self.ready_priority().cloned();
            let source_priority =
                self.source_head.as_ref().map(|(source, _)| self.priority(source));
            let take_ready = match (source_priority, ready_priority) {
                (Some(source), Some(ready)) => ready >= source,
                (None, Some(_)) => true,
                (Some(_), None) => false,
                (None, None) => return None,
            };

            let (transaction, lane) = if take_ready {
                self.pop_ready().expect("ready priority requires a ready transaction")
            } else {
                self.source_head.take().expect("source priority requires a source transaction")
            };
            let transaction = self.record_yielded(transaction, lane);
            // A validity transaction this adapter buffered before the clock was spent is dropped
            // here. It still occupies its lane, so nothing sequenced behind it is offered either.
            // Each one was pulled, woken or promoted by work charged to the clock, so there are
            // no more of them than that work paid for.
            if !validity_open && !transaction.transaction.validity_conditions().is_empty() {
                continue;
            }
            return Some(transaction);
        }
    }
}

impl<T, I, O> BestTransactions for ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    fn mark_invalid(&mut self, transaction: &Self::Item, kind: InvalidPoolTransactionError) {
        if let Some(lane) = BestTransactionLane::for_transaction(transaction) {
            self.invalidate_lane(lane);
        }
        self.inner.mark_invalid(transaction, kind);
    }

    fn no_updates(&mut self) {
        self.inner.no_updates();
    }

    fn set_skip_blobs(&mut self, skip_blobs: bool) {
        self.inner.set_skip_blobs(skip_blobs);
    }
}

impl<T, I, O> ParkableBestTransactions<T> for ParkedBestTransactions<T, I, O>
where
    T: BasePooledTx,
    I: BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    O: TransactionOrdering<Transaction = T>,
{
    fn park(&mut self, transaction: &Arc<ValidPoolTransaction<T>>) {
        let lane = BestTransactionLane::for_transaction(transaction);
        // A parked head with nothing buffered yet is held like one parked at the source.
        if let Some(state) = lane.and_then(|lane| self.lanes.get_mut(&lane))
            && matches!(state, BestTransactionLaneState::Occupied(buffered) if buffered.is_empty())
        {
            *state = BestTransactionLaneState::Held;
        }
        self.parked.insert(*transaction.hash(), (Arc::clone(transaction), lane));
    }

    fn promote(&mut self, transaction_hash: TxHash) -> bool {
        let Some((transaction, lane)) = self.parked.remove(&transaction_hash) else {
            return false;
        };
        if self.is_lane_invalid(lane) {
            return false;
        }
        self.push_ready(transaction, lane);
        true
    }

    fn discard_parked(
        &mut self,
        transaction_hash: TxHash,
        kind: InvalidPoolTransactionError,
    ) -> bool {
        let Some((transaction, lane)) = self.parked.remove(&transaction_hash) else {
            return false;
        };
        if self.is_lane_invalid(lane) {
            return false;
        }
        if let Some(lane) = lane {
            self.invalidate_lane(lane);
        }
        self.inner.mark_invalid(&transaction, kind);
        true
    }

    fn mark_committed(&mut self, transaction: &Arc<ValidPoolTransaction<T>>) {
        if let Some(lane) = BestTransactionLane::for_transaction(transaction) {
            self.read_woken_run(lane);
            self.release_lane(lane);
        }
    }

    fn limit_gas(&mut self, gas: u64) {
        if let Some(gas_left) = &self.gas_left {
            gas_left.store(gas, AtomicOrdering::Relaxed);
        }
    }

    fn wake_by_state(&mut self, state: &EvmState) -> bool {
        if !self.validity_open() {
            return false;
        }
        let Some(wake) = &self.wake else { return false };
        let budget = self.validity_clock.as_ref().map_or(Duration::MAX, ValidityClock::remaining);
        let woken = wake(state, budget);
        let any = !woken.is_empty();
        self.offer_woken(woken);
        any
    }

    fn set_validity_clock(&mut self, clock: ValidityClock) {
        if let Some(set) = self.set_source_validity_clock {
            set(&mut self.inner, clock.clone());
        }
        self.validity_clock = Some(clock);
    }
}

/// A noop pool holds no transactions, so parking over its empty best iterator is vacuous.
impl<T> ParkableTransactionPool for NoopTransactionPool<T>
where
    T: BasePooledTx + EthPoolTransaction,
{
    fn best_transactions_with_attributes_and_parking(
        &self,
        attributes: BestTransactionsAttributes,
        _dormancy: Option<&DormancyBuild>,
    ) -> Box<dyn ParkableBestTransactions<Self::Transaction>> {
        Box::new(ParkedBestTransactions::new(
            std::iter::empty(),
            UnifiedTipOrdering::default(),
            attributes.basefee,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, time::Instant};

    use alloy_consensus::Transaction as _;
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::Bytes;
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_chains::ChainConfig;
    use base_common_consensus::{
        BasePooledTransaction as ConsensusPooledTransaction, TxBase, TxBaseConstants, TxBaseSigned,
    };
    use reth_primitives_traits::Recovered;
    use reth_transaction_pool::{TransactionOrigin, identifier::TransactionId};

    use super::*;
    use crate::{BaseOrdering, BasePooledTransaction};

    #[derive(Debug)]
    struct StaticBestTransactions {
        transactions: VecDeque<Arc<ValidPoolTransaction<BasePooledTransaction>>>,
        pulls: usize,
    }

    impl StaticBestTransactions {
        fn new(transactions: Vec<Arc<ValidPoolTransaction<BasePooledTransaction>>>) -> Self {
            Self { transactions: transactions.into(), pulls: 0 }
        }
    }

    impl Iterator for StaticBestTransactions {
        type Item = Arc<ValidPoolTransaction<BasePooledTransaction>>;

        fn next(&mut self) -> Option<Self::Item> {
            self.pulls += 1;
            self.transactions.pop_front()
        }
    }

    impl BestTransactions for StaticBestTransactions {
        fn mark_invalid(&mut self, transaction: &Self::Item, _kind: InvalidPoolTransactionError) {
            let lane = BestTransactionLane::for_transaction(transaction);
            self.transactions.retain(|candidate| {
                BestTransactionLane::for_transaction(candidate) != lane || lane.is_none()
            });
        }

        fn no_updates(&mut self) {}

        fn set_skip_blobs(&mut self, _skip_blobs: bool) {}
    }

    fn transaction(
        signer: &PrivateKeySigner,
        nonce_key: U256,
        nonce: u64,
        priority_fee: u128,
    ) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let tx = TxBase {
            chain_id: ChainConfig::mainnet().chain_id,
            sender: None,
            nonce_key,
            nonce_sequence: nonce,
            valid_after: 0,
            valid_before: u64::from(nonce_key == TxBaseConstants::NONCE_KEY_MAX),
            max_priority_fee_per_gas: priority_fee,
            max_fee_per_gas: priority_fee + 10,
            gas_limit: 50_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: None,
        };
        let signature = signer.sign_hash_sync(&tx.sender_signature_hash()).unwrap();
        let signed = TxBaseSigned::new(tx, Bytes::from(signature.as_bytes()), Bytes::new());
        let pooled = ConsensusPooledTransaction::Base(signed);
        let encoded_length = pooled.encode_2718_len();
        let transaction = BasePooledTransaction::new(
            Recovered::new_unchecked(pooled.into(), signer.address()),
            encoded_length,
        );
        Arc::new(ValidPoolTransaction {
            transaction_id: TransactionId::new(0u64.into(), nonce),
            transaction,
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    #[test]
    fn parked_protocol_parent_releases_buffered_descendant_after_commit() {
        let parent_signer = PrivateKeySigner::random();
        let trigger_signer = PrivateKeySigner::random();
        let low_signer = PrivateKeySigner::random();
        let parent = transaction(&parent_signer, U256::ZERO, 0, 100);
        let child = transaction(&parent_signer, U256::ZERO, 1, 90);
        let trigger = transaction(&trigger_signer, U256::ZERO, 0, 50);
        let low = transaction(&low_signer, U256::ZERO, 0, 1);
        let parent_hash = *parent.hash();

        let inner = StaticBestTransactions::new(vec![
            Arc::clone(&parent),
            Arc::clone(&child),
            Arc::clone(&trigger),
            Arc::clone(&low),
        ]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.park(&parent);
        assert_eq!(best.next().unwrap().hash(), trigger.hash());
        best.mark_committed(&trigger);
        assert!(best.promote(parent_hash));
        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.mark_committed(&parent);
        assert_eq!(best.next().unwrap().hash(), child.hash());
        best.mark_committed(&child);
        assert_eq!(best.next().unwrap().hash(), low.hash());
    }

    #[test]
    fn finite_channels_and_nonce_free_transactions_are_independent() {
        let signer = PrivateKeySigner::random();
        let channel_one = U256::from(1);
        let channel_two = U256::from(2);
        let parent = transaction(&signer, channel_one, 0, 100);
        let child = transaction(&signer, channel_one, 1, 90);
        let other_channel = transaction(&signer, channel_two, 0, 50);
        let nonce_free = transaction(&signer, TxBaseConstants::NONCE_KEY_MAX, 0, 40);
        let parent_hash = *parent.hash();

        let inner = StaticBestTransactions::new(vec![
            Arc::clone(&parent),
            Arc::clone(&child),
            Arc::clone(&other_channel),
            Arc::clone(&nonce_free),
        ]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.park(&parent);
        assert_eq!(best.next().unwrap().hash(), other_channel.hash());
        best.mark_committed(&other_channel);
        assert_eq!(best.next().unwrap().hash(), nonce_free.hash());
        best.mark_committed(&nonce_free);
        assert!(best.promote(parent_hash));
        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.mark_committed(&parent);
        assert_eq!(best.next().unwrap().hash(), child.hash());
    }

    #[test]
    fn discarding_parked_head_excludes_its_lane_for_the_iteration() {
        let parent_signer = PrivateKeySigner::random();
        let other_signer = PrivateKeySigner::random();
        let parent = transaction(&parent_signer, U256::ZERO, 0, 100);
        let child = transaction(&parent_signer, U256::ZERO, 1, 90);
        let other = transaction(&other_signer, U256::ZERO, 0, 1);
        let parent_hash = *parent.hash();
        let inner =
            StaticBestTransactions::new(vec![Arc::clone(&parent), child, Arc::clone(&other)]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        assert_eq!(best.next().unwrap().hash(), parent.hash());
        best.park(&parent);
        assert!(best.discard_parked(parent_hash, InvalidPoolTransactionError::Underpriced));
        assert_eq!(best.next().unwrap().hash(), other.hash());
        assert!(best.next().is_none());
    }

    #[test]
    fn invalidating_lane_excludes_its_ready_transactions() {
        let signer = PrivateKeySigner::random();
        let transaction = transaction(&signer, U256::from(1), 0, 100);
        let lane = BestTransactionLane::for_transaction(&transaction).unwrap();
        let inner = StaticBestTransactions::new(Vec::new());
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        best.push_ready(transaction, Some(lane));
        best.invalidate_lane(lane);

        assert!(best.ready_priority().is_none());
        assert!(best.next().is_none());
    }

    #[test]
    fn invalidated_ready_transaction_is_skipped_in_priority_order() {
        let invalid_signer = PrivateKeySigner::random();
        let high_signer = PrivateKeySigner::random();
        let low_signer = PrivateKeySigner::random();
        let invalid = transaction(&invalid_signer, U256::ZERO, 0, 100);
        let high = transaction(&high_signer, U256::ZERO, 0, 90);
        let low = transaction(&low_signer, U256::ZERO, 0, 10);
        let invalid_lane = BestTransactionLane::for_transaction(&invalid).unwrap();
        let inner = StaticBestTransactions::new(Vec::new());
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        for transaction in [&invalid, &high, &low] {
            let lane = BestTransactionLane::for_transaction(transaction);
            best.push_ready(Arc::clone(transaction), lane);
        }
        best.invalidate_lane(invalid_lane);

        assert_eq!(best.next().unwrap().hash(), high.hash());
        assert_eq!(best.next().unwrap().hash(), low.hash());
        assert!(best.next().is_none());
    }

    #[test]
    fn discarding_parked_member_of_invalidated_lane_is_a_no_op() {
        let signer = PrivateKeySigner::random();
        let parked = transaction(&signer, U256::from(1), 0, 100);
        let lane = BestTransactionLane::for_transaction(&parked).unwrap();
        let inner = StaticBestTransactions::new(vec![Arc::clone(&parked)]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        let yielded = best.next().unwrap();
        best.park(&yielded);
        best.invalidate_lane(lane);

        assert!(!best.discard_parked(*parked.hash(), InvalidPoolTransactionError::Underpriced));
        assert!(!best.promote(*parked.hash()));
    }

    #[test]
    fn invalidating_lane_discards_only_its_parked_transactions() {
        let invalid_signer = PrivateKeySigner::random();
        let other_signer = PrivateKeySigner::random();
        let invalid_parked = transaction(&invalid_signer, U256::from(1), 0, 100);
        let other_parked = transaction(&other_signer, U256::ZERO, 0, 90);
        let invalid_lane = BestTransactionLane::for_transaction(&invalid_parked).unwrap();
        let inner = StaticBestTransactions::new(vec![
            Arc::clone(&invalid_parked),
            Arc::clone(&other_parked),
        ]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 0);

        let first = best.next().unwrap();
        best.park(&first);
        let second = best.next().unwrap();
        best.park(&second);
        best.invalidate_lane(invalid_lane);

        assert!(!best.promote(*invalid_parked.hash()));
        assert!(best.promote(*other_parked.hash()));
        assert_eq!(best.next().unwrap().hash(), other_parked.hash());
        assert!(best.next().is_none());
    }

    #[test]
    fn parked_yielded_head_buffers_only_its_successor_before_other_lanes() {
        let parked_signer = PrivateKeySigner::random();
        let other_signer = PrivateKeySigner::random();
        let head = transaction(&parked_signer, U256::ZERO, 0, 100);
        let children: Vec<_> =
            (1..=5).map(|nonce| transaction(&parked_signer, U256::ZERO, nonce, 90)).collect();
        let other = transaction(&other_signer, U256::ZERO, 0, 50);
        let mut source = vec![Arc::clone(&head)];
        source.extend(children.iter().cloned());
        source.push(Arc::clone(&other));
        let mut best = ParkedBestTransactions::new(
            StaticBestTransactions::new(source),
            BaseOrdering::coinbase_tip(),
            0,
        );

        assert_eq!(best.next().unwrap().hash(), head.hash());
        best.park(&head);
        // Reaching the other lane pulls only the parked head's successor.
        assert_eq!(best.next().unwrap().hash(), other.hash());
        assert_eq!(best.inner.pulls, 3);
        best.mark_committed(&other);

        assert!(best.promote(*head.hash()));
        assert_eq!(best.next().unwrap().hash(), head.hash());
        best.mark_committed(&head);
        assert_eq!(best.next().unwrap().hash(), children[0].hash());
        best.mark_committed(&children[0]);
        assert!(best.next().is_none());
    }

    #[test]
    fn parked_head_committed_before_its_successor_is_pulled_frees_its_lane() {
        let held_signer = PrivateKeySigner::random();
        let other_signer = PrivateKeySigner::random();
        let late_signer = PrivateKeySigner::random();
        let held = transaction(&held_signer, U256::ZERO, 0, 100);
        let other = transaction(&other_signer, U256::ZERO, 0, 50);
        let late = transaction(&late_signer, U256::ZERO, 0, 10);
        let children: Vec<_> =
            (1..=2).map(|nonce| transaction(&held_signer, U256::ZERO, nonce, 5)).collect();
        let mut source = vec![Arc::clone(&held), Arc::clone(&other), Arc::clone(&late)];
        source.extend(children.iter().cloned());
        let mut best = ParkedBestTransactions::new(
            StaticBestTransactions::new(source),
            BaseOrdering::coinbase_tip(),
            0,
        );
        assert_eq!(best.next().unwrap().hash(), held.hash());
        best.park(&held);

        assert_eq!(best.next().unwrap().hash(), other.hash());
        best.mark_committed(&other);
        // The promoted head outranks the waiting source head, so it commits before any of its
        // descendants is pulled, and its whole lane then follows from the source.
        assert!(best.promote(*held.hash()));
        assert_eq!(best.next().unwrap().hash(), held.hash());
        best.mark_committed(&held);
        let rest: Vec<_> = std::iter::from_fn(|| {
            let transaction = best.next()?;
            best.mark_committed(&transaction);
            Some(*transaction.hash())
        })
        .collect();
        assert_eq!(rest, vec![*late.hash(), *children[0].hash(), *children[1].hash()]);
    }

    /// Woken dormant roots join the build in exact priority order among the source's candidates:
    /// those woken before the build and those a commit wakes, each with the lane behind it read
    /// only once it commits, and a root woken twice offered once. A root that no longer heads its
    /// lane is offered alone, as a snapshot would.
    #[test]
    fn woken_roots_interleave_with_the_source_by_priority() {
        let source_signer = PrivateKeySigner::random();
        let high = transaction(&source_signer, U256::from(1), 0, 90);
        let low = transaction(&PrivateKeySigner::random(), U256::from(1), 0, 10);
        let pending_signer = PrivateKeySigner::random();
        let pending = transaction(&pending_signer, U256::from(1), 0, 70);
        let pending_tail = transaction(&pending_signer, U256::from(1), 1, 5);
        let woken = transaction(&PrivateKeySigner::random(), U256::from(1), 0, 50);
        let stale = transaction(&PrivateKeySigner::random(), U256::from(1), 0, 60);
        // Its fee cap of 10 cannot pay the base fee of 20 below.
        let underpriced = transaction(&PrivateKeySigner::random(), U256::from(1), 0, 0);

        let runs_read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reads = Arc::clone(&runs_read);
        let (tail, stale_hash, woken_root) =
            (Arc::clone(&pending_tail), *stale.hash(), Arc::clone(&woken));
        let wakes = DormancyWakes {
            build: 1,
            pending: vec![Arc::clone(&pending), Arc::clone(&stale), Arc::clone(&underpriced)],
            wake: Box::new(move |_: &EvmState, _: Duration| {
                vec![Arc::clone(&woken_root), Arc::clone(&woken_root)]
            }),
            run: Box::new(move |root: &Arc<ValidPoolTransaction<BasePooledTransaction>>| {
                reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // The stale root no longer heads its lane.
                (*root.hash() != stale_hash).then(|| {
                    if root.sender() == tail.sender() {
                        vec![Arc::clone(&tail)]
                    } else {
                        Vec::new()
                    }
                })
            }),
        };
        let inner = StaticBestTransactions::new(vec![Arc::clone(&high), Arc::clone(&low)]);
        let mut best = ParkedBestTransactions::new(inner, BaseOrdering::coinbase_tip(), 20)
            .with_dormancy_wakes(Some(wakes));

        let next = |best: &mut ParkedBestTransactions<_, _, _>| {
            let transaction = best.next().expect("a candidate is left");
            best.mark_committed(&transaction);
            *transaction.hash()
        };
        assert_eq!(next(&mut best), *high.hash());
        assert_eq!(runs_read.load(std::sync::atomic::Ordering::Relaxed), 0, "no lane read yet");
        assert_eq!(next(&mut best), *pending.hash());
        assert_eq!(runs_read.load(std::sync::atomic::Ordering::Relaxed), 1, "read on commit");
        assert!(best.wake_by_state(&EvmState::default()));
        assert_eq!(next(&mut best), *stale.hash());
        assert_eq!(next(&mut best), *woken.hash());
        assert_eq!(next(&mut best), *low.hash());
        assert_eq!(next(&mut best), *pending_tail.hash());
        assert!(best.next().is_none(), "the twice-woken root is offered once");

        // A woken root the build parks costs no lane read.
        let parked_signer = PrivateKeySigner::random();
        let parked = transaction(&parked_signer, U256::from(1), 0, 30);
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let wakes = DormancyWakes {
            build: 1,
            pending: vec![Arc::clone(&parked)],
            wake: Box::new(|_: &EvmState, _: Duration| Vec::new()),
            run: Box::new(move |_: &Arc<ValidPoolTransaction<BasePooledTransaction>>| {
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(Vec::new())
            }),
        };
        let mut best = ParkedBestTransactions::new(
            StaticBestTransactions::new(Vec::new()),
            BaseOrdering::coinbase_tip(),
            0,
        )
        .with_dormancy_wakes(Some(wakes));
        let offered = best.next().expect("the woken root is offered");
        best.park(&offered);
        assert!(best.next().is_none());
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// An offer ordered ahead of the build, together with what was woken since, yields what
    /// offering the still-pending wakes at build start yields: roots that stopped being pending
    /// are left out, a root in both is offered once, and the order holds across heap refills.
    #[test]
    fn an_offer_ordered_ahead_yields_what_offering_at_build_start_yields() {
        let ordering = BaseOrdering::coinbase_tip();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut fee = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            u128::from(seed % 200)
        };
        let roots: Vec<_> = (0..2 * TopHeap::<u8>::HEAPED)
            .map(|_| transaction(&PrivateKeySigner::random(), U256::from(1), 0, fee()))
            .collect();
        let since: Vec<_> = (0..40)
            .map(|_| transaction(&PrivateKeySigner::random(), U256::from(1), 0, fee()))
            .chain(roots.iter().step_by(97).cloned())
            .collect();
        let gone: HashSet<TxHash> = roots.iter().step_by(5).map(|root| *root.hash()).collect();
        let head = transaction(&PrivateKeySigner::random(), U256::from(1), 0, 120);
        let source = || StaticBestTransactions::new(vec![Arc::clone(&head)]);
        // Each run is its own build, since offers are recorded on the shared transactions.
        let wakes = |build, pending| DormancyWakes {
            build,
            pending,
            wake: Box::new(|_: &EvmState, _: Duration| Vec::new()),
            run: Box::new(|_: &Arc<ValidPoolTransaction<BasePooledTransaction>>| Some(Vec::new())),
        };
        let drain = |mut best: ParkedBestTransactions<_, _, _>| {
            std::iter::from_fn(|| {
                let transaction = best.next()?;
                best.mark_committed(&transaction);
                Some(*transaction.hash())
            })
            .collect::<Vec<_>>()
        };

        let offer = WokenOffer::new(&ordering, 20, roots.clone(), (B256::ZERO, 0, 0));
        let pending = gone.clone();
        let ordered = drain(
            ParkedBestTransactions::new(source(), ordering.clone(), 20)
                .with_woken_offer(
                    Some(offer),
                    Box::new(
                        move |roots: &[Arc<ValidPoolTransaction<BasePooledTransaction>>]| {
                            roots.iter().map(|root| !pending.contains(root.hash())).collect()
                        },
                    ),
                )
                .with_dormancy_wakes(Some(wakes(1, since.clone()))),
        );
        let still_pending: Vec<_> =
            roots.iter().filter(|root| !gone.contains(root.hash())).cloned().chain(since).collect();
        // Independently: every payable root once, and the source's head, by priority.
        let mut expected: Vec<_> = still_pending
            .iter()
            .chain([&head])
            .filter(|root| root.transaction.effective_tip_per_gas(20).is_some())
            .map(|root| (BestTransactionPriority::new(&ordering, root, 20), *root.hash()))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_iter()
            .rev()
            .map(|(_, hash)| hash)
            .collect();
        expected.dedup();
        let direct = drain(
            ParkedBestTransactions::new(source(), ordering, 20)
                .with_dormancy_wakes(Some(wakes(2, still_pending))),
        );
        assert!(direct.len() > TopHeap::<u8>::HEAPED, "offers enough to refill");
        assert_eq!(ordered, direct);
        assert_eq!(direct, expected);
    }
}
