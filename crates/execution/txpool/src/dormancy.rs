//! Dormant validity transactions: those the validity pool keeps out of the best-transactions
//! snapshot of the build that owns its dormancy index, until a write or a block height can satisfy
//! them.

use std::{
    collections::BTreeMap,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    Address, B256, TxHash, U256,
    map::{AddressSet, B256Map, B256Set, HashMap, HashSet, IndexSet, hash_map},
};
use parking_lot::{Condvar, Mutex};
use revm::{
    database::{BundleState, TransitionState},
    state::EvmState,
};

use crate::{
    ParkedPredicateIndex, ValidityClock, ValidityOperator, ValidityPredicate, ValidityPredicateKey,
    two_d_nonce_pool::LaneId,
};

/// Transactions a classification pass takes, evaluates and installs at a time, so it holds the
/// validity pool's write lock only briefly and stops soon after its tip moves.
pub const DORMANCY_CLASSIFICATION_CHUNK: usize = 256;

/// Maximum dormant transactions blocked on state the canary re-evaluates per tip.
pub const DORMANCY_CANARY_BUDGET: usize = 64;

/// Most state locations the owning build's [`WriteFence`] records; past it every location counts
/// as written.
pub const DORMANCY_FENCE_CAPACITY: usize = 65_536;

/// Parks a merge makes dormant, or set-aside transactions a restore makes ready again, per hold of
/// the validity pool's write lock, so neither holds it for long and a merge stops soon after its
/// tip is discarded.
pub const DORMANCY_MERGE_CHUNK: usize = 256;

/// Longest a build starting waits for the previous build's parks to be merged into the dormancy
/// index before running without the index.
pub const DORMANCY_MERGE_WAIT_LIMIT: Duration = Duration::from_millis(100);

/// The transactions a build left parked, each with the predicate it failed.
pub type BuildParks = Vec<(TxHash, ValidityPredicate)>;

/// Ends a [`DormancyBuild`]: with the sealed block's hash, the state the block wrote and the
/// build's parks, or `None` when the build ends unsealed.
type FinishBuild = Box<dyn FnOnce(Option<(B256, &BundleState, BuildParks)>) + Send>;

/// One build's ownership of the validity pool's dormancy index, from
/// `ParkableTransactionPool::begin_dormancy_build` until [`Self::seal`]. Dropping it unsealed, as a
/// cancelled or failed build does, discards the index.
pub struct DormancyBuild {
    id: u64,
    clock: ValidityClock,
    parked: BuildParks,
    finish: Option<FinishBuild>,
}

impl DormancyBuild {
    /// Build `id`'s ownership, with the validity `clock` as starting the build left it. `finish`
    /// receives the sealed block's hash and written state with the build's parks, or `None` when
    /// the build is dropped unsealed.
    pub fn new(
        id: u64,
        clock: ValidityClock,
        finish: impl FnOnce(Option<(B256, &BundleState, BuildParks)>) + Send + 'static,
    ) -> Self {
        Self { id, clock, parked: Vec::new(), finish: Some(Box::new(finish)) }
    }

    /// The build's id in the pool that started it.
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// The build's validity clock, charged with the wakes that started the build.
    pub fn clock(&self) -> ValidityClock {
        self.clock.clone()
    }

    /// Records that transaction `hash` still fails `predicate` where the build stopped selecting.
    pub fn park(&mut self, hash: TxHash, predicate: ValidityPredicate) {
        self.parked.push((hash, predicate));
    }

    /// Records that the build sealed `block_hash`, which becomes the tip of the index. Before this
    /// returns, the index drops every entry the state the block `written` may satisfy, which
    /// covers the wakes the build skipped. The build's parks, which failed where it stopped
    /// selecting, are made dormant on top of the block after this returns, on the pool's merge
    /// thread; the build keeps ownership of the index until that merge ends.
    pub fn seal(mut self, block_hash: B256, written: &BundleState) {
        if let Some(finish) = self.finish.take() {
            finish(Some((block_hash, written, std::mem::take(&mut self.parked))));
        }
    }
}

impl Drop for DormancyBuild {
    fn drop(&mut self) {
        if let Some(finish) = self.finish.take() {
            finish(None);
        }
    }
}

impl std::fmt::Debug for DormancyBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DormancyBuild")
            .field("id", &self.id)
            .field("parked", &self.parked.len())
            .finish_non_exhaustive()
    }
}

/// How long a build starting waited for a pending merge, and whether the merge ended meanwhile.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MergeWait {
    pub waited: Duration,
    pub ended: bool,
}

/// Tells a build starting whether a sealed build's parks are still being merged into the dormancy
/// index off the build path, and lets it wait for the merge to end.
#[derive(Debug, Default)]
pub(crate) struct DormancyMergeGate {
    merges: Mutex<MergeCounts>,
    finished: Condvar,
}

/// The merges started and finished so far. At most one is pending, since the sealing build owns
/// the index until its merge ends, but counting lets a waiter tell its merge ended even when
/// another started since.
#[derive(Debug, Default)]
struct MergeCounts {
    started: u64,
    finished: u64,
    /// Builds waiting for a merge right now.
    waiters: usize,
}

impl DormancyMergeGate {
    /// Records that a merge started; [`Self::finish`] ends it.
    pub(crate) fn start(&self) {
        self.merges.lock().started += 1;
    }

    /// Records that a merge ended and wakes the builds waiting for it.
    pub(crate) fn finish(&self) {
        self.merges.lock().finished += 1;
        self.finished.notify_all();
    }

    /// Waits up to `limit` for the merges started so far to end, or returns `None` when none was
    /// pending.
    pub(crate) fn wait(&self, limit: Duration) -> Option<MergeWait> {
        let mut merges = self.merges.lock();
        let started_so_far = merges.started;
        if merges.finished >= started_so_far {
            return None;
        }
        let started = Instant::now();
        merges.waiters += 1;
        self.finished.wait_while_for(&mut merges, |merges| merges.finished < started_so_far, limit);
        merges.waiters -= 1;
        Some(MergeWait { waited: started.elapsed(), ended: merges.finished >= started_so_far })
    }

    /// Whether a build is waiting for a merge right now.
    #[cfg(test)]
    pub(crate) fn has_waiters(&self) -> bool {
        self.merges.lock().waiters > 0
    }
}

/// Where a dormant transaction sits in the validity pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DormantSlot {
    /// The root of a lane anchored at canonical state.
    Lane(LaneId),
    /// A nonce-free transaction, by replay id.
    NonceFree(B256),
}

/// The state locations the owning build wrote on top of the tip, whose value a classification that
/// read the tip's state may have missed.
#[derive(Debug, Default)]
pub(crate) struct WriteFence {
    keys: HashSet<ValidityPredicateKey>,
    destroyed_storage: AddressSet,
    overflowed: bool,
}

impl WriteFence {
    /// Records the locations a commit that wrote `state` changed.
    pub(crate) fn record_state(&mut self, state: &EvmState) {
        for (address, account) in state.iter().filter(|(_, account)| account.is_touched()) {
            if self.overflowed {
                return;
            }
            let slots = account.storage.iter().filter(|(_, slot)| slot.is_changed());
            self.record(*address, account.is_selfdestructed(), slots.map(|(slot, _)| *slot));
        }
    }

    /// Records the locations `transitions` changed relative to the state it started from.
    pub(crate) fn record_transitions(&mut self, transitions: &TransitionState) {
        for (address, transition) in &transitions.transitions {
            if self.overflowed {
                return;
            }
            let destroyed = transition.storage_was_destroyed || transition.status.was_destroyed();
            let slots = transition.storage.iter().filter(|(_, slot)| slot.is_changed());
            self.record(*address, destroyed, slots.map(|(slot, _)| *slot));
        }
    }

    /// Records the changed `slots` of `address`, and its balance and nonce, which count as
    /// written whenever the account is touched.
    fn record(
        &mut self,
        address: Address,
        storage_destroyed: bool,
        slots: impl Iterator<Item = U256>,
    ) {
        if storage_destroyed {
            self.destroyed_storage.insert(address);
        }
        let account =
            [ValidityPredicateKey::Nonce(address), ValidityPredicateKey::Balance(address)];
        for key in account
            .into_iter()
            .chain(slots.map(|slot| ValidityPredicateKey::Storage(address, slot)))
        {
            self.keys.insert(key);
            if self.keys.len() + self.destroyed_storage.len() > DORMANCY_FENCE_CAPACITY {
                *self = Self { overflowed: true, ..Self::default() };
                return;
            }
        }
    }

    /// Whether a classification of `predicate` against the tip's state may be stale.
    pub(crate) fn voids(&self, predicate: &ValidityPredicate) -> bool {
        let key = ValidityPredicateKey::for_predicate(predicate);
        self.overflowed
            || self.keys.contains(&key)
            || matches!(key, ValidityPredicateKey::Storage(address, _) if self.destroyed_storage.contains(&address))
    }
}

/// A dormancy index a discard set aside. It holds the whole index so that freeing it, which costs
/// one entry per transaction, happens after its transactions are ready again and outside the
/// validity pool's lock.
#[derive(Debug, Default)]
pub(crate) struct SetAsideIndex {
    _index: ParkedPredicateIndex<()>,
    _block_releases: BTreeMap<u64, B256Set>,
    _lanes: HashMap<LaneId, TxHash>,
    /// Where each transaction was dormant, as an owned iterator so a restore can make them ready
    /// a chunk at a time.
    pub entries: hash_map::IntoIter<TxHash, (DormantSlot, Option<u64>)>,
}

/// The validity pool's dormancy index and the build lifecycle that scopes it to one tip; see the
/// crate README.
#[derive(Debug, Default)]
pub(crate) struct Dormancy {
    /// The predicate each dormant transaction is blocked on, for state wakes.
    index: ParkedPredicateIndex<()>,
    /// Where each dormant transaction sits, and the block that releases a block-number blocker.
    entries: B256Map<(DormantSlot, Option<u64>)>,
    /// Dormant transactions blocked on a block number, by the first block that satisfies it.
    block_releases: BTreeMap<u64, B256Set>,
    lanes: HashMap<LaneId, TxHash>,
    /// Dormant transactions blocked on state, which the canary re-evaluates in rotation from
    /// `canary_next`. Block-number blockers stay out: the build at their height releases them.
    canary: IndexSet<TxHash>,
    canary_next: usize,
    /// Size of the tip's one sample, fixed when the parks finish merging. The rotation
    /// continues across tips even when removals shift positions.
    canary_unchecked: usize,
    /// The index a discard set aside, until its transactions are ready again. Nothing becomes
    /// dormant meanwhile, so the index stays empty and a later discard sets nothing more aside.
    pub set_aside: Option<SetAsideIndex>,
    /// Pooled transactions waiting for classification against the tip.
    pub queue: IndexSet<TxHash>,
    /// What the owning build wrote on top of the tip. Behind its own lock so a commit records into
    /// it while holding the pool's read lock.
    pub fence: Mutex<WriteFence>,
    /// Whether the owning build took its snapshot, which a later classification may find in it.
    /// Atomic because the snapshot is taken under the pool's read lock.
    pub owner_snapshot_taken: AtomicBool,
    /// Dormant transactions classified after the owning build took its snapshot, which may hold
    /// them. [`Self::remove`] drops the mark: only another classification, which marks again, can
    /// make a transaction dormant before the build ends.
    pub classified_mid_build: B256Set,
    /// Dormant transactions the canary found runnable while the owning build ran on a snapshot that
    /// left them out. They stay dormant, so its commits still wake them into it, and wake at its
    /// seal otherwise.
    pub canary_matched: B256Set,
    /// The last block this node sealed; `None` before a seal and after a discard.
    pub tip: Option<BlockNumHash>,
    /// The build that owns the index, from its start until it is abandoned or its parks are merged
    /// after its seal.
    pub owner: Option<u64>,
    /// Builds started so far, which is the latest one's id.
    pub builds: u64,
    /// The number of the block the latest build builds.
    pub height: u64,
}

impl Dormancy {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn is_dormant(&self, hash: &TxHash) -> bool {
        self.entries.contains_key(hash)
    }

    pub(crate) fn lane_root(&self, lane_id: &LaneId) -> Option<TxHash> {
        self.lanes.get(lane_id).copied()
    }

    /// Indexes `hash`, dormant in `slot`, under `predicate`, which fails for block `block`.
    pub(crate) fn park(
        &mut self,
        hash: TxHash,
        slot: DormantSlot,
        predicate: ValidityPredicate,
        block: u64,
    ) {
        self.remove(hash);
        let release = match &predicate {
            ValidityPredicate::BlockNumber { op: ValidityOperator::NotEqual, .. } => {
                Some(block.saturating_add(1))
            }
            ValidityPredicate::BlockNumber { op: ValidityOperator::GreaterThan, value } => {
                Some(value.saturating_to::<u64>().saturating_add(1))
            }
            ValidityPredicate::BlockNumber { value, .. } => Some(value.saturating_to()),
            _ => None,
        };
        if let Some(block) = release {
            self.block_releases.entry(block).or_default().insert(hash);
        }
        if let DormantSlot::Lane(lane_id) = slot {
            self.lanes.insert(lane_id, hash);
        }
        if release.is_none() {
            self.canary.insert(hash);
        }
        self.index.park(hash, (), predicate);
        self.entries.insert(hash, (slot, release));
    }

    /// Forgets `hash`, returning where it was dormant, or `None` when it was not.
    pub(crate) fn remove(&mut self, hash: TxHash) -> Option<DormantSlot> {
        let (slot, release) = self.entries.remove(&hash)?;
        self.classified_mid_build.remove(&hash);
        self.canary_matched.remove(&hash);
        self.canary.swap_remove(&hash);
        if let DormantSlot::Lane(lane_id) = slot {
            self.lanes.remove(&lane_id);
        }
        if let Some(block) = release
            && let Some(hashes) = self.block_releases.get_mut(&block)
        {
            hashes.remove(&hash);
            if hashes.is_empty() {
                self.block_releases.remove(&block);
            }
        }
        self.index.remove(hash);
        Some(slot)
    }

    /// Forgets what the owning build wrote and classified, as its seal or abandonment does.
    pub(crate) fn forget_build(&mut self) {
        self.fence = Mutex::default();
        self.owner_snapshot_taken = AtomicBool::default();
        self.classified_mid_build.clear();
        self.canary_matched.clear();
    }

    /// Empties the index in constant time by setting it aside. Only called while no index is set
    /// aside, since the index stays empty until the set-aside one is restored.
    pub(crate) fn set_index_aside(&mut self) {
        debug_assert!(self.set_aside.is_none(), "an index is already set aside");
        self.set_aside = Some(SetAsideIndex {
            _index: std::mem::take(&mut self.index),
            _block_releases: std::mem::take(&mut self.block_releases),
            _lanes: std::mem::take(&mut self.lanes),
            entries: std::mem::take(&mut self.entries).into_iter(),
        });
        self.canary = IndexSet::default();
        self.canary_next = 0;
        self.canary_unchecked = 0;
    }

    /// Budgets one sample for the new tip.
    pub(crate) fn restart_canary(&mut self) {
        self.canary_unchecked = self.canary.len().min(DORMANCY_CANARY_BUDGET);
    }

    /// Whether the canary has dormant transactions left to check at the tip.
    pub(crate) fn canary_pending(&self) -> bool {
        self.canary_unchecked.min(self.canary.len()) > 0
    }

    /// The next dormant transactions blocked on state in the canary's rotation that it has not
    /// checked at the tip, at most [`DORMANCY_CANARY_BUDGET`] of them.
    pub(crate) fn take_canary(&mut self) -> Vec<TxHash> {
        let len = self.canary.len();
        let take = len.min(std::mem::take(&mut self.canary_unchecked));
        if take == 0 {
            return Vec::new();
        }
        let picked: Vec<_> =
            (0..take).map(|offset| self.canary[(self.canary_next + offset) % len]).collect();
        self.canary_next = (self.canary_next + picked.len()) % len;
        picked
    }

    /// The dormant transactions whose block-number blocker `block` satisfies. They stay indexed
    /// until [`Self::remove`], so a build that could not wake them all leaves the rest for later.
    pub(crate) fn released_by(&self, block: u64) -> Vec<TxHash> {
        self.block_releases.range(..=block).flat_map(|(_, hashes)| hashes).copied().collect()
    }

    /// The dormant transactions a commit that wrote `state` may satisfy.
    pub(crate) fn affected_by_state(&self, state: &EvmState) -> Vec<TxHash> {
        self.index.affected_by_state(state).affected_transactions
    }

    /// The dormant transactions the writes `transitions` hold may satisfy.
    pub(crate) fn affected_by_transitions(&self, transitions: &TransitionState) -> Vec<TxHash> {
        self.index.affected_by_transitions(transitions).affected_transactions
    }

    /// The dormant transactions the net writes of a sealed block, `written`, may satisfy.
    pub(crate) fn affected_by_bundle(&self, written: &BundleState) -> Vec<TxHash> {
        self.index.affected_by_bundle(written).affected_transactions
    }
}
