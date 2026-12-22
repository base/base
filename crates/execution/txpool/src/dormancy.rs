//! Dormant validity transactions: those the validity pool keeps out of the best-transactions
//! snapshot of the build that owns its dormancy index, until a write or a block height can satisfy
//! them.

use std::collections::BTreeMap;

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    B256, TxHash,
    map::{B256Map, B256Set, HashMap},
};
use revm::{database::TransitionState, state::EvmState};

use crate::{
    AccountWrite, DormancyAdvance, ParkedPredicateIndex, ValidityClock, ValidityOperator,
    ValidityPredicate, two_d_nonce_pool::LaneId,
};

/// The transactions a build left parked, each with the predicate it failed.
pub type BuildParks = Vec<(TxHash, ValidityPredicate)>;

/// How a build that sealed ends its [`DormancyBuild`]: the sealed block's hash, the build's
/// parks, and every account change the block made on its parent.
#[derive(Debug)]
pub struct SealedBuild {
    /// The sealed block's hash.
    pub block_hash: B256,
    /// The transactions still parked when selection stopped, with the predicate each failed.
    pub parked: BuildParks,
    /// Every account change the block made on its parent.
    pub writes: Vec<AccountWrite>,
    /// The base fee of the block after the sealed one, as the pool will price at once the
    /// sealed block is canonical, if the builder computed it.
    pub next_base_fee: Option<u64>,
}

/// Ends a [`DormancyBuild`]: with what the sealed build left, or `None` when the build ends
/// unsealed.
type FinishBuild = Box<dyn FnOnce(Option<SealedBuild>) + Send>;

/// One build's ownership of the validity pool's dormancy index, from
/// `ParkableTransactionPool::begin_dormancy_build` until [`Self::seal`]. Dropping it unsealed, as a
/// cancelled or failed build does, discards the index.
pub struct DormancyBuild {
    id: u64,
    generation: u64,
    clock: ValidityClock,
    parked: BuildParks,
    next_base_fee: Option<u64>,
    finish: Option<FinishBuild>,
}

impl DormancyBuild {
    /// Build `id`'s ownership on a tip of classification `generation`, with the validity `clock`
    /// as starting the build left it; `finish` receives what the build left when it seals, or
    /// `None` when it is dropped unsealed.
    pub fn new(
        id: u64,
        generation: u64,
        clock: ValidityClock,
        finish: impl FnOnce(Option<SealedBuild>) + Send + 'static,
    ) -> Self {
        Self {
            id,
            generation,
            clock,
            parked: Vec::new(),
            next_base_fee: None,
            finish: Some(Box::new(finish)),
        }
    }

    /// The classification generation of the tip the build starts on. A transaction whose
    /// [`crate::ValidityClassification`] holds from this generation or earlier satisfies its
    /// validity conditions on the build's parent, at the build's height.
    pub const fn generation(&self) -> u64 {
        self.generation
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

    /// Records the base fee of the block after the one the build seals, so the pool can prepare
    /// the next build before the sealed block's canonical update sets it.
    pub const fn set_next_base_fee(&mut self, base_fee: u64) {
        self.next_base_fee = Some(base_fee);
    }

    /// Records that the build sealed `block_hash`, which made `writes` on its parent. The block
    /// becomes the tip of the index. Every dormant transaction the block's height or `writes` may
    /// satisfy is woken first, which covers the wakes the build skipped or cut short; then the
    /// build's parks become dormant on top of it, and classifications the writes may change are
    /// dropped.
    pub fn seal(mut self, block_hash: B256, writes: Vec<AccountWrite>) {
        if let Some(finish) = self.finish.take() {
            finish(Some(SealedBuild {
                block_hash,
                parked: std::mem::take(&mut self.parked),
                writes,
                next_base_fee: self.next_base_fee,
            }));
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
    /// Dormant transactions blocked on a block number they must differ from. Unlike the other
    /// block-number blockers, a lower height can satisfy one, so a reorg that lowers the height
    /// wakes them.
    not_equal_heights: B256Set,
    /// The parent of the block the owning build builds.
    pub build_parent: Option<B256>,
    /// Dormant transactions that may hold again and wait to be made ready, each once. They stay
    /// in the index, and the owning build offers them, until a drain makes them ready or they are
    /// parked again; entries no longer in the index are skipped.
    pub pending: B256Set,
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

    /// Indexes `hash`, dormant in `slot`, under `predicate`, which was found failing at block
    /// `height`.
    pub(crate) fn park(
        &mut self,
        hash: TxHash,
        slot: DormantSlot,
        predicate: ValidityPredicate,
        height: u64,
    ) {
        // Parked again under a new predicate, as a build re-parks a woken transaction. The park
        // supersedes a pending wake: it failed on the tip, after every write that woke it.
        self.remove(hash);
        self.pending.remove(&hash);
        let release = match &predicate {
            ValidityPredicate::BlockNumber { op: ValidityOperator::NotEqual, .. } => {
                Some(height.saturating_add(1))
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
        if matches!(
            predicate,
            ValidityPredicate::BlockNumber { op: ValidityOperator::NotEqual, .. }
        ) {
            self.not_equal_heights.insert(hash);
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
        self.not_equal_heights.remove(&hash);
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
        self.not_equal_heights.clear();
        self.pending.clear();
        self.lanes.clear();
        self.entries.drain().map(|(_, (slot, _))| slot).collect()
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

    /// The dormant transactions moving the tip by `advance` may satisfy: those whose blocking
    /// state it changes, and, when the height drops, those that must differ from a block number.
    pub(crate) fn affected_by_advance(&self, advance: &DormancyAdvance) -> Vec<TxHash> {
        let mut affected = self.index.affected_by_writes(&advance.writes).affected_transactions;
        if self.tip.is_some_and(|tip| advance.to.number < tip.number) {
            affected.extend(self.not_equal_heights.iter().copied());
        }
        affected
    }

    /// The dormant transactions moving between two states that differ by `writes` may satisfy.
    pub(crate) fn affected_by_writes(&self, writes: &[AccountWrite]) -> Vec<TxHash> {
        self.index.affected_by_writes(writes).affected_transactions
    }

    /// Whether `hash` is in the index.
    pub(crate) fn contains(&self, hash: &TxHash) -> bool {
        self.entries.contains_key(hash)
    }

    /// The dormant transactions the writes `transitions` hold may satisfy.
    pub(crate) fn affected_by_transitions(&self, transitions: &TransitionState) -> Vec<TxHash> {
        self.index.affected_by_transitions(transitions).affected_transactions
    }
}
