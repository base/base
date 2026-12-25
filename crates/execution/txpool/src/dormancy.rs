//! Dormant validity transactions: those the validity pool keeps out of the best-transactions
//! snapshot of the build that owns its dormancy index, until a write or a block height can satisfy
//! them.

use std::collections::BTreeMap;

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    B256, TxHash,
    map::{B256Map, B256Set, HashMap},
};
use evm2::evm::TxStateChanges;
use reth_evm::BundleState;
use reth_execution_types::StateUpdate;

use crate::{
    ParkedPredicateIndex, ValidityClock, ValidityOperator, ValidityPredicate,
    two_d_nonce_pool::LaneId,
};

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

    /// Records that the build sealed `block_hash`, which becomes the tip of the index. The index
    /// first drops every entry the state the block `written` may satisfy, which covers the wakes
    /// the build skipped, and then makes the build's parks dormant on top of the block.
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
}

impl Dormancy {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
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
        self.entries.insert(hash, (slot, release));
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
        Some(slot)
    }

    /// Empties the index, returning where each transaction was dormant.
    pub(crate) fn take_slots(&mut self) -> Vec<DormantSlot> {
        self.index = ParkedPredicateIndex::default();
        self.block_releases.clear();
        self.lanes.clear();
        self.entries.drain().map(|(_, (slot, _))| slot).collect()
    }

    /// The dormant transactions whose block-number blocker `block` satisfies. They stay indexed
    /// until [`Self::remove`], so a build that could not wake them all leaves the rest for later.
    pub(crate) fn released_by(&self, block: u64) -> Vec<TxHash> {
        self.block_releases.range(..=block).flat_map(|(_, hashes)| hashes).copied().collect()
    }

    /// The dormant transactions a commit that wrote `state` may satisfy.
    pub(crate) fn affected_by_state(&self, state: TxStateChanges<'_>) -> Vec<TxHash> {
        self.index.affected_by_state(state.account_changes()).affected_transactions
    }

    /// The dormant transactions the writes `updates` hold may satisfy.
    pub(crate) fn affected_by_updates(&self, updates: &[StateUpdate]) -> Vec<TxHash> {
        self.index.affected_by_updates(updates).affected_transactions
    }

    /// The dormant transactions the net writes of a sealed block, `written`, may satisfy.
    pub(crate) fn affected_by_bundle(&self, written: &BundleState) -> Vec<TxHash> {
        self.index.affected_by_bundle(written).affected_transactions
    }
}
