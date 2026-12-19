//! The validity pool's ready transactions in priority order, kept across builds so a build's
//! snapshot costs nothing per transaction.
//!
//! A build used to copy every ready lane into a heap, which at a million ready transactions cost
//! more than the build itself. The index instead keeps ready lane heads in persistent ordered
//! maps; a snapshot clones their roots, and the build walks them lazily, so it only touches the
//! transactions it actually considers.
//!
//! Priorities depend on the block's base fee, so each head is placed by the pool's base fee in
//! one of two tiers of [`UnifiedTipOrdering`](crate::UnifiedTipOrdering) priority:
//!
//! - **Uncapped**: a head whose priority fee fits under its fee cap at the base fee, or a backed
//!   coinbase tip, keyed by that bid, which is its priority when it can pay the base fee.
//! - **Capped**: a head the base fee caps, keyed by its fee cap. Its priority is
//!   `max_fee - base_fee`, so the order of fee caps is the order of priorities.
//!
//! A head whose fee cap is below the base fee has no priority in either tier and is never walked:
//! a capped map's walk stops at the first such key, and the uncapped tier is split further by fee
//! cap band, so a walk leaves out whole bands below the base fee and skips the rest of such heads
//! without ordering them. A priced-out head therefore stays where it is, and a base fee that
//! swings across the fee cap many heads share moves none of them.
//!
//! A change of the pool's base fee moves only the heads whose tier it changes: those it caps or
//! uncaps while they can pay, which indexes by the base fee at which each head switches, and by
//! its fee cap, find directly. [`ReadyIndexBest`] merges the maps by key at that base fee, which
//! yields exactly the order a full snapshot sorted by priority would; a build at any other base
//! fee takes the full snapshot instead.
//!
//! Each tier is further split by the head's gas limit into [`GAS_BUCKETS`]. A build tells the
//! walk how much gas its block has left; a bucket whose smallest gas limit exceeds that holds
//! only heads the block would reject, so the walk drops it whole instead of visiting each.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering},
    },
    time::Instant,
};

use alloy_primitives::{
    Address, B256, TxHash, U256,
    map::{HashMap, HashSet},
};
use imbl::{OrdMap, ordmap::ConsumingIter, shared_ptr::DefaultSharedPtr};
use reth_transaction_pool::{
    BestTransactions, Priority, TransactionOrdering, ValidPoolTransaction,
    error::InvalidPoolTransactionError,
};

use crate::{
    BaseOrdering, BasePooledTx, BestTransactionPriority, UnifiedTipOrdering, UnifiedTipPriority,
    best::MergeSource, two_d_nonce_pool::LaneId,
};

/// The smallest gas limit of each gas bucket, ascending: geometric steps of a quarter from the
/// smallest Base transaction, with one boundary at a plain transfer's 21 000.
pub const GAS_BUCKETS: [u64; 40] = {
    let mut bounds = [0u64; 40];
    bounds[1] = 12_000;
    bounds[2] = 15_000;
    bounds[3] = 18_750;
    bounds[4] = 21_000;
    let mut index = 5;
    while index < 40 {
        bounds[index] = bounds[index - 1] + bounds[index - 1] / 4;
        index += 1;
    }
    bounds
};

/// The gas bucket a head with `gas_limit` belongs to.
pub(crate) const fn gas_bucket(gas_limit: u64) -> usize {
    let mut bucket = GAS_BUCKETS.len() - 1;
    while GAS_BUCKETS[bucket] > gas_limit {
        bucket -= 1;
    }
    bucket
}

/// Maps per tier: one per gas bucket and classification.
const SLOTS: usize = GAS_BUCKETS.len() * 2;

/// The map of a head with `gas_limit` that is classified eligible or not: eligible heads and
/// unknown ones live apart, so a build that can evaluate no more predicates skips the unknown
/// ones without visiting them.
const fn slot(gas_limit: u64, eligible: bool) -> usize {
    gas_bucket(gas_limit) * 2 + if eligible { 0 } else { 1 }
}

/// Whether `slot` holds heads not classified eligible.
const fn is_unknown(slot: usize) -> bool {
    slot % 2 == 1
}

/// The smallest gas limit of the heads in `slot`.
const fn slot_gas(slot: usize) -> u64 {
    GAS_BUCKETS[slot / 2]
}

/// Whether a head is classified as satisfying its validity conditions.
fn is_eligible<T: BasePooledTx>(head: &ValidPoolTransaction<T>) -> bool {
    head.transaction
        .validity_classification()
        .is_some_and(|classification| classification.eligible_since() != 0)
}

/// What a ready entry stands for: a lane's pending run, or one nonce-free transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReadyId {
    /// A lane, by `(sender, nonce key)`.
    Lane(LaneId),
    /// A nonce-free transaction, by replay id.
    NonceFree(B256),
}

/// A ready lane's pending run as the pool held it: its head and the members behind it.
#[derive(Debug)]
pub struct ReadyRun<T: BasePooledTx> {
    /// What the run belongs to.
    pub id: ReadyId,
    /// The first member, which the index orders by.
    pub head: Arc<ValidPoolTransaction<T>>,
    /// The members after the head, in nonce order.
    pub tail: Vec<Arc<ValidPoolTransaction<T>>>,
}

impl<T: BasePooledTx> ReadyRun<T> {
    /// Whether `self` holds exactly the same transactions as `other`.
    fn same_members(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.head, &other.head)
            && self.tail.len() == other.tail.len()
            && self.tail.iter().zip(&other.tail).all(|(a, b)| Arc::ptr_eq(a, b))
    }
}

/// An uncapped head's key: the bid it cannot exceed at any base fee. The fee cap only lets a walk
/// skip a head that cannot pay without reading it; the hash before it already orders the keys.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct UncappedKey {
    bid: UnifiedTipPriority,
    timestamp: Reverse<Instant>,
    hash: TxHash,
    max_fee: u128,
}

/// A capped head's key: its fee cap, which orders `max_fee - b` at every base fee `b`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CappedKey {
    max_fee: u128,
    predicates: Reverse<u32>,
    timestamp: Reverse<Instant>,
    hash: TxHash,
}

/// Where a ready entry is keyed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Placement {
    Uncapped(UncappedKey),
    Capped(CappedKey),
}

impl Placement {
    /// The highest base fee at which `head` is uncapped: its priority at any base fee up to this
    /// one is its bid, and above it the base fee caps it or it cannot pay. `None` when the base
    /// fee always caps it.
    fn threshold<T: BasePooledTx>(head: &ValidPoolTransaction<T>) -> Option<u128> {
        let transaction = &head.transaction;
        let max_fee = transaction.max_fee_per_gas();
        if transaction.coinbase_tip().is_some() && transaction.coinbase_tip_backed() {
            return Some(max_fee);
        }
        // Without a separate priority fee the whole margin above the base fee is the tip, which
        // the base fee therefore always caps.
        max_fee.checked_sub(transaction.max_priority_fee_per_gas()?)
    }

    /// The placement of a head at the pool's `base_fee`, mirroring
    /// [`UnifiedTipOrdering`](crate::UnifiedTipOrdering): capped, keyed by its fee cap, while the
    /// base fee is above its threshold and its fee cap still pays it, or always without a
    /// threshold, and uncapped, keyed by its bid, otherwise. A capped head's key orders its
    /// priority `max_fee - base_fee` exactly; a head whose fee cap is below the base fee has none
    /// and is placed uncapped, where walks leave it out.
    fn of<T: BasePooledTx>(head: &ValidPoolTransaction<T>, base_fee: u64) -> Self {
        let transaction = &head.transaction;
        let predicates = transaction.validity_conditions().len();
        let timestamp = Reverse(head.timestamp);
        let hash = *head.hash();
        let max_fee = transaction.max_fee_per_gas();
        let base_fee = u128::from(base_fee);
        let capped = Self::threshold(head)
            .is_none_or(|threshold| threshold < base_fee && base_fee <= max_fee);
        if !capped {
            let priority_fee = || {
                UnifiedTipPriority::new(
                    U256::from(transaction.max_priority_fee_per_gas().unwrap_or_default()),
                    1,
                    predicates,
                )
            };
            let bid = transaction
                .coinbase_tip()
                .filter(|_| transaction.coinbase_tip_backed())
                .map_or_else(priority_fee, |tip| {
                    UnifiedTipPriority::new(tip, transaction.gas_limit(), predicates)
                });
            return Self::Uncapped(UncappedKey { bid, timestamp, hash, max_fee });
        }
        let predicates = Reverse(u32::try_from(predicates).unwrap_or(u32::MAX));
        Self::Capped(CappedKey { max_fee, predicates, timestamp, hash })
    }
}

/// One index entry: a run, its placement and its gas bucket.
#[derive(Debug)]
struct Indexed<T: BasePooledTx> {
    run: Arc<ReadyRun<T>>,
    placement: Placement,
    bucket: usize,
    threshold: Option<u128>,
    max_fee: u128,
}

type Uncapped<T> = OrdMap<UncappedKey, Arc<ReadyRun<T>>>;
type Capped<T> = OrdMap<CappedKey, Arc<ReadyRun<T>>>;

/// Fee cap bands per doubling of the fee cap.
const BANDS_PER_DOUBLING: u32 = 16;

/// The fee cap band of `max_fee`: fee caps below [`BANDS_PER_DOUBLING`] each have their own, and
/// above, each doubling is split into [`BANDS_PER_DOUBLING`] equal steps.
const fn cap_band(max_fee: u128) -> u32 {
    if max_fee < BANDS_PER_DOUBLING as u128 {
        return max_fee as u32;
    }
    let exponent = 127 - max_fee.leading_zeros();
    let step = ((max_fee >> (exponent - 4)) & 0xf) as u32;
    exponent * BANDS_PER_DOUBLING + step
}

/// Whether every fee cap in `band` is below `base_fee`.
const fn band_priced_out(band: u32, base_fee: u128) -> bool {
    let next = band + 1;
    // The smallest fee cap of the next band.
    let floor = if next <= BANDS_PER_DOUBLING {
        next as u128
    } else if next < 4 * BANDS_PER_DOUBLING {
        BANDS_PER_DOUBLING as u128
    } else {
        let (exponent, step) = (next / BANDS_PER_DOUBLING, next % BANDS_PER_DOUBLING);
        (BANDS_PER_DOUBLING as u128 + step as u128) << (exponent - 4)
    };
    floor <= base_fee
}

/// The lowest id, to bound ranges over sets keyed by fee and id.
const LOWEST_ID: ReadyId = ReadyId::Lane((Address::ZERO, U256::ZERO));

/// The validity pool's ready runs, ordered by priority upper bounds; see the module docs.
#[derive(Debug)]
pub struct ReadyIndex<T: BasePooledTx> {
    /// Uncapped maps per slot, by fee cap band.
    uncapped: Vec<BTreeMap<u32, Uncapped<T>>>,
    capped: Vec<Capped<T>>,
    entries: HashMap<ReadyId, Indexed<T>>,
    /// Uncapped entries with a threshold, by it and their fee cap, to cap those a rising base fee
    /// passes while they can still pay it.
    uncapped_thresholds: BTreeSet<(u128, u128, ReadyId)>,
    /// Uncapped entries with a threshold, by their fee cap and it, to cap those a falling base
    /// fee lets pay again above their threshold.
    uncapped_caps: BTreeSet<(u128, u128, ReadyId)>,
    /// Capped entries with a threshold, to uncap those a falling base fee reaches.
    capped_thresholds: BTreeSet<(u128, ReadyId)>,
    base_fee: u64,
}

impl<T: BasePooledTx> Default for ReadyIndex<T> {
    fn default() -> Self {
        Self {
            uncapped: vec![BTreeMap::new(); SLOTS],
            capped: vec![OrdMap::new(); SLOTS],
            entries: HashMap::default(),
            uncapped_thresholds: BTreeSet::new(),
            uncapped_caps: BTreeSet::new(),
            capped_thresholds: BTreeSet::new(),
            base_fee: 0,
        }
    }
}

impl<T: BasePooledTx> ReadyIndex<T> {
    /// Whether `ordering` ranks the way the ready index's bounds assume:
    /// [`BaseOrdering::CoinbaseTip`], whose priorities are [`UnifiedTipOrdering`]'s.
    pub fn indexes<O: TransactionOrdering<Transaction = T>>(ordering: &O) -> bool {
        (ordering as &dyn std::any::Any)
            .downcast_ref::<BaseOrdering<T>>()
            .is_some_and(|ordering| matches!(ordering, BaseOrdering::CoinbaseTip(_)))
    }

    /// The number of ready runs.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no run is ready.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The base fee the index places its runs at; a walk at another one cannot use it.
    pub const fn base_fee(&self) -> u64 {
        self.base_fee
    }

    /// Re-places the runs whose tier changes at the pool's new `base_fee`: those a rise caps
    /// while they can still pay it, those a fall uncaps, and those a fall lets pay again above
    /// their threshold. A run a rise prices out stays where it is, since walks leave it out.
    pub fn set_base_fee(&mut self, base_fee: u64) {
        let (previous, current) =
            (u128::from(std::mem::replace(&mut self.base_fee, base_fee)), u128::from(base_fee));
        let crossing: Vec<ReadyId> = if current > previous {
            self.uncapped_thresholds
                .range((previous, 0, LOWEST_ID)..(current, 0, LOWEST_ID))
                .filter(|(_, max_fee, _)| *max_fee >= current)
                .map(|(.., id)| *id)
                .collect()
        } else if current < previous {
            let uncapped = self.capped_thresholds.range((current, LOWEST_ID)..).map(|(_, id)| *id);
            let paying_again = self
                .uncapped_caps
                .range((current, 0, LOWEST_ID)..(previous, 0, LOWEST_ID))
                .filter(|(_, threshold, _)| *threshold < current)
                .map(|(.., id)| *id);
            uncapped.chain(paying_again).collect()
        } else {
            return;
        };
        for id in crossing {
            self.replace(id);
        }
    }

    /// Moves the run of `id` to its placement at the index's base fee, keeping the run itself.
    fn replace(&mut self, id: ReadyId) {
        let base_fee = self.base_fee;
        let Some(indexed) = self.entries.get(&id) else { return };
        let placement = Placement::of(&indexed.run.head, base_fee);
        if placement == indexed.placement {
            return;
        }
        let Some(mut indexed) = self.entries.remove(&id) else { return };
        let previous = std::mem::replace(&mut indexed.placement, placement);
        self.unplace(id, &indexed, previous);
        self.place(id, &indexed);
        self.entries.insert(id, indexed);
    }

    /// Adds `indexed`'s run to the map and threshold indexes of its placement.
    fn place(&mut self, id: ReadyId, indexed: &Indexed<T>) {
        match &indexed.placement {
            Placement::Uncapped(key) => {
                self.uncapped[indexed.bucket]
                    .entry(cap_band(key.max_fee))
                    .or_default()
                    .insert(key.clone(), Arc::clone(&indexed.run));
                if let Some(threshold) = indexed.threshold {
                    self.uncapped_thresholds.insert((threshold, indexed.max_fee, id));
                    self.uncapped_caps.insert((indexed.max_fee, threshold, id));
                }
            }
            Placement::Capped(key) => {
                self.capped[indexed.bucket].insert(key.clone(), Arc::clone(&indexed.run));
                if let Some(threshold) = indexed.threshold {
                    self.capped_thresholds.insert((threshold, id));
                }
            }
        }
    }

    /// Removes `indexed`'s run, placed at `placement`, from the map and threshold indexes.
    fn unplace(&mut self, id: ReadyId, indexed: &Indexed<T>, placement: Placement) {
        match placement {
            Placement::Uncapped(key) => {
                let band = cap_band(key.max_fee);
                let maps = &mut self.uncapped[indexed.bucket];
                if let Some(map) = maps.get_mut(&band) {
                    map.remove(&key);
                    if map.is_empty() {
                        maps.remove(&band);
                    }
                }
                if let Some(threshold) = indexed.threshold {
                    self.uncapped_thresholds.remove(&(threshold, indexed.max_fee, id));
                    self.uncapped_caps.remove(&(indexed.max_fee, threshold, id));
                }
            }
            Placement::Capped(key) => {
                self.capped[indexed.bucket].remove(&key);
                if let Some(threshold) = indexed.threshold {
                    self.capped_thresholds.remove(&(threshold, id));
                }
            }
        }
    }

    /// Makes `run` the ready run of its id, replacing what the id held, unless that already is the
    /// same run in the same place.
    pub fn set(&mut self, run: ReadyRun<T>) {
        let placement = Placement::of(&run.head, self.base_fee);
        let bucket = slot(run.head.transaction.gas_limit(), is_eligible(&run.head));
        let threshold = Placement::threshold(&run.head);
        if let Some(existing) = self.entries.get(&run.id)
            && existing.run.same_members(&run)
            && existing.placement == placement
            && existing.bucket == bucket
        {
            return;
        }
        let id = run.id;
        self.remove(&id);
        let max_fee = run.head.transaction.max_fee_per_gas();
        let indexed = Indexed { run: Arc::new(run), placement, bucket, threshold, max_fee };
        self.place(id, &indexed);
        self.entries.insert(id, indexed);
    }

    /// Removes the ready run of `id`, if any.
    pub fn remove(&mut self, id: &ReadyId) {
        let Some(indexed) = self.entries.remove(id) else { return };
        let placement = indexed.placement.clone();
        self.unplace(*id, &indexed, placement);
    }

    /// Whether `id` holds exactly the members of `run`.
    pub fn holds(&self, id: &ReadyId, run: &ReadyRun<T>) -> bool {
        self.entries.get(id).is_some_and(|indexed| indexed.run.same_members(run))
    }

    /// A snapshot iterator yielding the ready runs in priority order at `base_fee`. A build
    /// stores its block's remaining gas in `gas_left`, if given, so the walk can drop buckets the
    /// block can no longer fit.
    pub fn best(
        &self,
        base_fee: u64,
        gas_left: Option<Arc<AtomicU64>>,
        skip_unknown: Option<Arc<AtomicBool>>,
    ) -> ReadyIndexBest<T> {
        // Bands whose every fee cap is below the base fee cannot pay it, so they are left out.
        let (uncapped_slots, uncapped) = self
            .uncapped
            .iter()
            .enumerate()
            .flat_map(|(slot, bands)| {
                bands
                    .iter()
                    .filter(|(band, _)| !band_priced_out(**band, u128::from(base_fee)))
                    .map(move |(_, map)| (slot, map.clone().into_iter()))
            })
            .unzip();
        let mut best = ReadyIndexBest {
            uncapped,
            uncapped_slots,
            capped: self.capped.iter().cloned().map(IntoIterator::into_iter).collect(),
            heads: BinaryHeap::new(),
            taken: BinaryHeap::new(),
            runs: Vec::new(),
            lanes: HashMap::default(),
            held: HashSet::default(),
            ordering: UnifiedTipOrdering::default(),
            base_fee,
            gas_left,
            skip_unknown,
        };
        for map in 0..best.uncapped.len() {
            best.load(Tier::Uncapped, map);
        }
        for slot in 0..SLOTS {
            best.load(Tier::Capped, slot);
        }
        best
    }
}

/// The two maps of a gas bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    Uncapped,
    Capped,
}

/// The next head of one map, by its upper bound at the build's base fee.
#[derive(Debug)]
struct MapHead<T: BasePooledTx> {
    bound: BestTransactionPriority<UnifiedTipPriority>,
    tier: Tier,
    /// The slot of the map the head came from.
    bucket: usize,
    /// The map among the walk's maps of its tier.
    map: usize,
    run: Arc<ReadyRun<T>>,
}

impl<T: BasePooledTx> PartialEq for MapHead<T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl<T: BasePooledTx> Eq for MapHead<T> {}

impl<T: BasePooledTx> PartialOrd for MapHead<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: BasePooledTx> Ord for MapHead<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.bound, self.tier, self.map).cmp(&(&other.bound, other.tier, other.map))
    }
}

/// A run being walked by [`ReadyIndexBest`].
#[derive(Debug)]
struct Walk<T: BasePooledTx> {
    run: Arc<ReadyRun<T>>,
    /// Whether the run's head was unclassified when the walk took it.
    unknown: bool,
    /// Members yielded so far: `0` means the head is next.
    next: usize,
    invalidated: bool,
    held: bool,
    /// The member waiting for the lane's release while it is held.
    waiting: Option<BestTransactionPriority<UnifiedTipPriority>>,
}

impl<T: BasePooledTx> Walk<T> {
    fn member(&self, index: usize) -> Option<&Arc<ValidPoolTransaction<T>>> {
        match index {
            0 => Some(&self.run.head),
            n => self.run.tail.get(n - 1),
        }
    }
}

/// Snapshot iterator over a [`ReadyIndex`]; see the module docs. It holds the same contract as
/// the full-snapshot iterator it replaces: each lane in nonce order, a held lane waits for its
/// release, and an invalidated lane yields nothing more. Lanes whose head the block's remaining
/// gas cannot fit are left out, as the block would reject them.
pub struct ReadyIndexBest<T: BasePooledTx> {
    /// Each map of the snapshot, walked from its best key down: the uncapped tier's per slot and
    /// fee cap band, with the slot of each, and the capped tier's per slot.
    uncapped: Vec<ConsumingIter<UncappedKey, Arc<ReadyRun<T>>, DefaultSharedPtr>>,
    uncapped_slots: Vec<usize>,
    capped: Vec<ConsumingIter<CappedKey, Arc<ReadyRun<T>>, DefaultSharedPtr>>,
    /// The next head of every map that has one.
    heads: BinaryHeap<MapHead<T>>,
    /// Members taken from the maps or released from a lane, by their real priority.
    taken: BinaryHeap<(BestTransactionPriority<UnifiedTipPriority>, usize, usize)>,
    runs: Vec<Walk<T>>,
    /// Walked lanes, by id, for invalidation and holds.
    lanes: HashMap<LaneId, usize>,
    /// Lanes held before their run was reached.
    held: HashSet<LaneId>,
    ordering: UnifiedTipOrdering<T>,
    base_fee: u64,
    /// The block's remaining gas, as the build last reported it.
    gas_left: Option<Arc<AtomicU64>>,
    /// Set once the build evaluates no more predicates.
    skip_unknown: Option<Arc<AtomicBool>>,
}

impl<T: BasePooledTx> std::fmt::Debug for ReadyIndexBest<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadyIndexBest")
            .field("heads", &self.heads.len())
            .field("taken", &self.taken.len())
            .field("runs", &self.runs.len())
            .field("base_fee", &self.base_fee)
            .finish_non_exhaustive()
    }
}

impl<T: BasePooledTx> ReadyIndexBest<T> {
    fn priority(
        &self,
        transaction: &Arc<ValidPoolTransaction<T>>,
    ) -> BestTransactionPriority<UnifiedTipPriority> {
        BestTransactionPriority::new(&self.ordering, transaction, self.base_fee)
    }

    /// The upper bound of an uncapped head at the build's base fee.
    const fn uncapped_bound(key: &UncappedKey) -> BestTransactionPriority<UnifiedTipPriority> {
        BestTransactionPriority::from_parts(Priority::Value(key.bid), key.timestamp.0, key.hash)
    }

    /// The upper bound of a capped head at the build's base fee: its whole margin as the tip.
    fn capped_bound(&self, key: &CappedKey) -> BestTransactionPriority<UnifiedTipPriority> {
        let priority =
            key.max_fee.checked_sub(u128::from(self.base_fee)).map_or(Priority::None, |margin| {
                Priority::Value(UnifiedTipPriority::new(
                    U256::from(margin),
                    1,
                    key.predicates.0 as usize,
                ))
            });
        BestTransactionPriority::from_parts(priority, key.timestamp.0, key.hash)
    }

    /// Loads the next head of map `map` of `tier` into `heads`.
    fn load(&mut self, tier: Tier, map: usize) {
        let bucket = match tier {
            Tier::Uncapped => self.uncapped_slots[map],
            Tier::Capped => map,
        };
        let skip_unknown = self.skips_unknown();
        // An unclassified map is left out once the build evaluates no more predicates.
        if skip_unknown && is_unknown(bucket) {
            return;
        }
        // In an eligible map, a head whose eligibility the build cleared is left out then too.
        let skipped = |run: &Arc<ReadyRun<T>>| skip_unknown && !is_eligible(&run.head);
        match tier {
            Tier::Uncapped => {
                // A head whose fee cap is below the base fee cannot pay it: the merge would reject
                // it, so it is passed over without being ordered.
                let base_fee = u128::from(self.base_fee);
                let next = self.uncapped[map]
                    .by_ref()
                    .rev()
                    .find(|(key, run)| key.max_fee >= base_fee && !skipped(run));
                if let Some((key, run)) = next {
                    let bound = Self::uncapped_bound(&key);
                    self.heads.push(MapHead { bound, tier, bucket, map, run });
                }
            }
            Tier::Capped => {
                let next = self.capped[map].by_ref().rev().find(|(_, run)| !skipped(run));
                match next {
                    // A fee cap below the base fee cannot pay it, and every key left in the map
                    // is lower, so the rest of the map is underpriced: the merge rejects those
                    // and a build never includes them.
                    Some((key, _)) if key.max_fee < u128::from(self.base_fee) => {}
                    Some((key, run)) => {
                        let bound = self.capped_bound(&key);
                        self.heads.push(MapHead { bound, tier, bucket, map, run });
                    }
                    None => {}
                }
            }
        }
    }

    /// Whether the build evaluates no more predicates, so unclassified heads are left out.
    fn skips_unknown(&self) -> bool {
        self.skip_unknown.as_ref().is_some_and(|skip| skip.load(AtomicOrdering::Relaxed))
    }

    /// The block's remaining gas, or unlimited when the build does not report it.
    fn gas_left(&self) -> u64 {
        self.gas_left.as_ref().map_or(u64::MAX, |gas| gas.load(AtomicOrdering::Relaxed))
    }

    /// The best map head the block can still fit, dropping the maps it cannot.
    fn best_head(&mut self) -> Option<&MapHead<T>> {
        let gas_left = self.gas_left();
        let skip_unknown = self.skips_unknown();
        while self.heads.peek().is_some_and(|head| {
            slot_gas(head.bucket) > gas_left || (skip_unknown && is_unknown(head.bucket))
        }) {
            // Every head left in this map needs at least its gas, or is unclassified once the
            // build evaluates no more predicates: none can be taken.
            self.heads.pop();
        }
        self.heads.peek()
    }

    /// Starts walking `run`, taken from `slot`: its head joins the taken heap at its real
    /// priority.
    fn take(&mut self, run: Arc<ReadyRun<T>>, slot: usize) {
        let index = self.runs.len();
        // As in the full snapshot, only a lane with members behind its head can be held.
        let held = match run.id {
            ReadyId::Lane(lane_id) => {
                self.lanes.insert(lane_id, index);
                self.held.remove(&lane_id) && !run.tail.is_empty()
            }
            ReadyId::NonceFree(_) => false,
        };
        let priority = self.priority(&run.head);
        let unknown = is_unknown(slot);
        self.runs.push(Walk { run, unknown, next: 0, invalidated: false, held, waiting: None });
        self.offer(index, priority);
    }

    /// Offers the walk's next member at `priority`, or keeps it waiting while the lane is held.
    fn offer(&mut self, index: usize, priority: BestTransactionPriority<UnifiedTipPriority>) {
        let walk = &mut self.runs[index];
        if walk.held {
            walk.waiting = Some(priority);
        } else {
            let member = walk.next;
            self.taken.push((priority, index, member));
        }
    }

    /// The lane `transaction` is sequenced in, as the pool keys it, or `None` for a nonce-free
    /// transaction.
    fn lane_of(transaction: &ValidPoolTransaction<T>) -> Option<LaneId> {
        if transaction.transaction.is_base_tx_nonce_free() {
            return None;
        }
        let nonce_key = transaction.transaction.base_tx_nonce_channel_key().unwrap_or(U256::ZERO);
        Some((transaction.sender(), nonce_key))
    }
}

impl<T: BasePooledTx> Iterator for ReadyIndexBest<T> {
    type Item = Arc<ValidPoolTransaction<T>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // A taken member is next once nothing left in the maps can outrank it.
            let bound = self.best_head().map(|head| head.bound.clone());
            let take_member = match (self.taken.peek(), bound) {
                (Some((priority, _, _)), Some(bound)) => *priority >= bound,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => return None,
            };
            if !take_member {
                let head = self.heads.pop().expect("best_head found a head");
                self.load(head.tier, head.map);
                self.take(head.run, head.bucket);
                continue;
            }
            let (priority, index, member) = self.taken.pop()?;
            let gas_left = self.gas_left();
            let skip_unknown = self.skips_unknown();
            let walk = &mut self.runs[index];
            // An unclassified head left once the build evaluates no more predicates, with its
            // lane, as the build would defer it. A head in an eligible map counts as unclassified
            // once the build cleared its eligibility by writing what it reads.
            if member == 0 && skip_unknown && (walk.unknown || !is_eligible(&walk.run.head)) {
                walk.invalidated = true;
                continue;
            }
            if walk.invalidated || walk.next != member {
                continue;
            }
            // Held after this member was queued: it waits for the release.
            if walk.held {
                walk.waiting = Some(priority);
                continue;
            }
            let Some(transaction) = walk.member(member).cloned() else { continue };
            // A head the block can no longer fit is left out with its lane, as when its map was
            // dropped; the gas left only shrinks.
            if member == 0
                && GAS_BUCKETS[gas_bucket(transaction.transaction.gas_limit())] > gas_left
            {
                walk.invalidated = true;
                continue;
            }
            walk.next += 1;
            if let Some(next) = walk.member(walk.next).cloned() {
                let priority = self.priority(&next);
                self.offer(index, priority);
            }
            return Some(transaction);
        }
    }
}

impl<T: BasePooledTx> BestTransactions for ReadyIndexBest<T> {
    /// Parks the rest of `transaction`'s lane.
    fn mark_invalid(&mut self, transaction: &Self::Item, _kind: InvalidPoolTransactionError) {
        if let Some(index) = Self::lane_of(transaction).and_then(|lane| self.lanes.get(&lane)) {
            self.runs[*index].invalidated = true;
        }
    }

    fn no_updates(&mut self) {}

    fn set_skip_blobs(&mut self, _skip_blobs: bool) {}
}

impl<T: BasePooledTx> MergeSource<T> for ReadyIndexBest<T> {
    fn hold_lane(&mut self, lane_id: &LaneId) {
        match self.lanes.get(lane_id) {
            Some(index) => {
                let walk = &mut self.runs[*index];
                walk.held = !walk.run.tail.is_empty();
            }
            None => {
                self.held.insert(*lane_id);
            }
        }
    }

    fn release_lane(&mut self, lane_id: &LaneId) {
        self.held.remove(lane_id);
        let Some(index) = self.lanes.get(lane_id).copied() else { return };
        let walk = &mut self.runs[index];
        if !walk.held {
            return;
        }
        walk.held = false;
        if let Some(priority) = walk.waiting.take() {
            self.offer(index, priority);
        }
    }
}
