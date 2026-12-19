//! Dormant validity transactions: those the validity pool keeps out of the best-transactions
//! snapshot of the build that owns its dormancy index, until a write or a block height can satisfy
//! them.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    B256, TxHash,
    map::{B256Map, B256Set, HashMap},
};
use revm::{database::TransitionState, state::EvmState};

use crate::{
    ParkedPredicateIndex, ValidityBudget, ValidityOperator, ValidityPredicate,
    two_d_nonce_pool::LaneId,
};

/// The transactions a build left parked, each with the predicate it failed.
pub type BuildParks = Vec<(TxHash, ValidityPredicate)>;

/// Ends a [`DormancyBuild`]: with the sealed block's hash and the build's parks, or `None` when the
/// build ends unsealed.
type FinishBuild = Box<dyn FnOnce(Option<(B256, BuildParks)>) + Send>;

/// Set when a commit wake of one build did not run in full, so the build's dormancy index may hold
/// transactions that build's commits satisfied.
pub type MissedWake = Arc<AtomicBool>;

/// One build's ownership of the validity pool's dormancy index, from
/// `ParkableTransactionPool::begin_dormancy_build` until [`Self::seal`]. Dropping it unsealed, as a
/// cancelled or failed build does, discards the index.
pub struct DormancyBuild {
    id: u64,
    parked: BuildParks,
    missed_wake: MissedWake,
    finish: Option<FinishBuild>,
}

impl DormancyBuild {
    /// Build `id`'s ownership; `finish` receives the sealed block's hash with the build's parks, or
    /// `None` when the build is dropped unsealed.
    pub fn new(id: u64, finish: impl FnOnce(Option<(B256, BuildParks)>) + Send + 'static) -> Self {
        Self {
            id,
            parked: Vec::new(),
            missed_wake: MissedWake::default(),
            finish: Some(Box::new(finish)),
        }
    }

    /// The flag a commit wake of this build sets when it does not run in full.
    pub fn missed_wake(&self) -> MissedWake {
        Arc::clone(&self.missed_wake)
    }

    /// The build's id in the pool that started it.
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Records that transaction `hash` still fails `predicate` where the build stopped selecting.
    pub fn park(&mut self, hash: TxHash, predicate: ValidityPredicate) {
        self.parked.push((hash, predicate));
    }

    /// Records that the build sealed `block_hash`, which becomes the tip of the index, and makes
    /// its parks dormant on top of it. If a commit wake of the build was missed, the index may
    /// hold transactions the block satisfied, which no later write need wake, so it is discarded
    /// instead, as for an unsealed build.
    pub fn seal(mut self, block_hash: B256) {
        let Some(finish) = self.finish.take() else { return };
        if self.missed_wake.load(Ordering::Relaxed) {
            finish(None);
        } else {
            finish(Some((block_hash, std::mem::take(&mut self.parked))));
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
            .field("missed_wake", &self.missed_wake.load(Ordering::Relaxed))
            .finish_non_exhaustive()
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
    /// The last block this node sealed; `None` before a seal and after a discard.
    pub tip: Option<BlockNumHash>,
    /// The build that owns the index.
    pub owner: Option<u64>,
    /// Builds started so far, which is the latest one's id.
    pub builds: u64,
    /// The number of the block the latest build builds.
    pub height: u64,
    /// Whether canonical state invalidated the tip while a build owned the index.
    pub tip_invalidated: bool,
    /// Lazy FIFO order for draining entries without rescanning the map from bucket zero.
    order: VecDeque<TxHash>,
    /// Mirrors whether `entries` is non-empty for lock-free empty checks.
    nonempty: Arc<AtomicBool>,
}

impl Dormancy {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn nonempty_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.nonempty)
    }

    pub(crate) fn set_nonempty_flag(&mut self, flag: Arc<AtomicBool>) {
        self.nonempty = flag;
        self.refresh_nonempty();
    }

    fn refresh_nonempty(&self) {
        self.nonempty.store(!self.entries.is_empty(), Ordering::Relaxed);
    }

    pub(crate) fn lane_root(&self, lane_id: &LaneId) -> Option<TxHash> {
        self.lanes.get(lane_id).copied()
    }

    /// Indexes `hash`, dormant in `slot`, under `predicate`, which the build of block
    /// [`Self::height`] found failing.
    pub(crate) fn park(&mut self, hash: TxHash, slot: DormantSlot, predicate: ValidityPredicate) {
        let release = match &predicate {
            ValidityPredicate::BlockNumber { op: ValidityOperator::NotEqual, .. } => {
                Some(self.height.saturating_add(1))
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
        self.index.park(hash, (), predicate);
        if self.entries.insert(hash, (slot, release)).is_none() {
            self.order.push_back(hash);
        }
        self.refresh_nonempty();
    }

    /// Forgets `hash`, returning where it was dormant, or `None` when it was not.
    pub(crate) fn remove(&mut self, hash: TxHash) -> Option<DormantSlot> {
        let (slot, release) = self.entries.remove(&hash)?;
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
        self.refresh_nonempty();
        Some(slot)
    }

    /// Empties as much of the index as `budget` allows, returning where each removed transaction
    /// was dormant and whether the index is now empty. Remaining entries stay indexed for a later
    /// call to drain once the budget is exhausted.
    pub(crate) fn take_slots_with_budget(
        &mut self,
        budget: &ValidityBudget,
    ) -> (Vec<DormantSlot>, bool) {
        if self.entries.is_empty() {
            self.reset_empty();
            return (Vec::new(), true);
        }
        if budget.is_exhausted() {
            return (Vec::new(), false);
        }
        let remaining = budget.roots_remaining() as usize;
        if self.entries.len() <= remaining {
            if !budget.charge_roots(self.entries.len() as u32) {
                return (Vec::new(), false);
            }
            let slots = self.entries.values().map(|(slot, _)| *slot).collect();
            self.entries.clear();
            self.reset_empty();
            return (slots, true);
        }
        let mut slots = Vec::new();
        while let Some(hash) = self.order.pop_front() {
            if !self.entries.contains_key(&hash) {
                continue;
            }
            if budget.is_exhausted() || !budget.charge_roots(1) {
                self.order.push_front(hash);
                return (slots, false);
            }
            if let Some(slot) = self.remove(hash) {
                slots.push(slot);
            }
        }
        if self.entries.is_empty() {
            self.reset_empty();
            return (slots, true);
        }
        (slots, false)
    }

    fn reset_empty(&mut self) {
        self.index = ParkedPredicateIndex::default();
        self.block_releases.clear();
        self.lanes.clear();
        self.entries.clear();
        self.order.clear();
        self.refresh_nonempty();
    }

    /// The dormant transactions whose block-number blocker `block` satisfies, as many as `budget`
    /// allows, and whether that is all of them.
    pub(crate) fn released_by(&self, block: u64, budget: &ValidityBudget) -> (Vec<TxHash>, bool) {
        let mut released = Vec::new();
        for hash in self.block_releases.range(..=block).flat_map(|(_, hashes)| hashes) {
            if budget.is_exhausted() || !budget.charge_roots(1) {
                return (released, false);
            }
            released.push(*hash);
        }
        (released, true)
    }

    /// The dormant transactions a commit that wrote `state` may satisfy, found
    /// within the build's wake caps even after selection exhaustion. The boolean is
    /// false when a cap cut the scan short.
    pub(crate) fn affected_by_state_for_commit(
        &self,
        state: &EvmState,
        budget: &ValidityBudget,
    ) -> (Vec<TxHash>, bool) {
        let (effects, complete) = self.index.affected_by_state_for_commit(state, budget);
        (effects.affected_transactions, complete)
    }

    /// The dormant transactions the writes `transitions` hold may satisfy, found within `budget`.
    pub(crate) fn affected_by_transitions(
        &self,
        transitions: &TransitionState,
        budget: &ValidityBudget,
    ) -> Vec<TxHash> {
        self.index.affected_by_transitions_with_budget(transitions, budget).affected_transactions
    }
}
