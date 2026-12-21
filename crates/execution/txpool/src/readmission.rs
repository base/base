//! Bounded readmission guard for validity transactions that left the pool.
//!
//! This guard remembers hashes of validity transactions that have left the
//! validity pool and applies bounded admission rules while a hash is
//! remembered.
//!
//! The guard has five strictly isolated tiers with independent hard logical
//! entry caps. `Mined` holds only hashes proven mined; the other tiers hold
//! departures whose competing branch may still reappear. Settlement is anchored
//! to canonical block hashes, not block numbers alone.
//!
//! Only departures the chain or the node operator caused create an entry: a
//! mined block, a canonical state change, an explicit removal, or a snapshot
//! taken when canonical continuity is lost. Departures the pool decides on its
//! own (expiry, replacement, capacity eviction) cost a submitter nothing, so
//! they never create one and cannot displace remembered hashes; they only
//! extend the horizon of a hash that is already remembered.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Bound,
    time::{Duration, Instant},
};

use alloy_eips::BlockNumHash;
use alloy_primitives::{BlockHash, TxHash};
use tracing::warn;

use crate::ValidityGuardMetrics;

/// Maximum logical entries in the protected `Mined` tier.
pub const MAX_MINED_ENTRIES: usize = 65_536;
/// Maximum mined block records retained in the `Mined` tier.
///
/// At Base's 200 ms cadence this retains roughly 3.6 hours of mined blocks,
/// beyond ordinary L1 finality windows.
pub const MAX_MINED_BLOCKS: usize = 65_536;
/// Maximum logical entries in the `UnverifiedJump` tier.
pub const MAX_UNVERIFIED_JUMP: usize = 16_384;
/// Maximum logical entries in the `Abandoned` tier.
pub const MAX_ABANDONED: usize = 16_384;
/// Maximum logical entries in the `PendingMinedRace` tier.
pub const MAX_PENDING_MINED_RACE: usize = 16_384;
/// Maximum logical entries in the `Tier2Unmined` tier.
///
/// The tier is fed only by demotions from the other non-mined tiers. Exceeding
/// the cap evicts the oldest entry; admission is never refused globally, so a
/// stalled finality window cannot block unrelated senders.
pub const MAX_TIER2_UNMINED: usize = 65_536;
/// Maximum single-block canonical headers retained for in-memory settlement.
///
/// At Base's 200 ms cadence this retains roughly 3.6 hours of headers.
pub const MAX_CONTIGUOUS_HEADERS: usize = 65_536;
/// Maximum provider block-hash lookups one canonical update may make.
pub const MAX_SETTLE_LOOKUPS_PER_UPDATE: usize = 32;

const NONE: u32 = u32::MAX;
const TIER_COUNT: usize = 5;
const OVERFLOW_WARN_INTERVAL: Duration = Duration::from_secs(60);

/// Tiers ordered by precedence: a lower-precedence departure never downgrades
/// a higher-precedence entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Entries demoted from `PendingMinedRace` or `UnverifiedJump`, watched
    /// through the bounded finality horizon.
    Tier2Unmined = 0,
    /// Canonical-state removals awaiting the matching local canonical update.
    PendingMinedRace = 1,
    /// Hashes whose recorded block failed canonical hash verification, or that were
    /// unsettled when canonical feed continuity was lost. Kept until mined or
    /// evicted by the cap.
    Abandoned = 2,
    /// Live hashes snapshotted on a deep jump or non-contiguous commit before
    /// exact mining was known.
    UnverifiedJump = 3,
    /// Hashes proven mined in a specific canonical block.
    Mined = 4,
}

impl Tier {
    const fn index(self) -> usize {
        self as usize
    }

    /// Static low-cardinality metric/warn label for this tier.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Mined => "mined",
            Self::UnverifiedJump => "unverified_jump",
            Self::Abandoned => "abandoned",
            Self::PendingMinedRace => "pending_mined_race",
            Self::Tier2Unmined => "tier2_unmined",
        }
    }
}

/// One remembered validity transaction hash and its guard metadata.
#[derive(Debug)]
pub struct ValidityReadmissionEntry {
    hash: TxHash,
    tier: Tier,
    /// Inclusive last block the transaction could have been included in.
    horizon: u64,
    /// Mined block number, jump tip number, or departure block depending on tier.
    block_number: u64,
    /// Mined block hash or jump tip hash depending on tier.
    block_hash: BlockHash,
    prev: u32,
    next: u32,
}

/// Result of attempting in-memory settlement against contiguous headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FastSettleOutcome {
    /// Whether the finalized block was proven by the contiguous header ring.
    pub applied: bool,
    /// Whether entries at or below finality remain for the bounded fallback.
    pub pending: bool,
}

/// Bounded readmission guard over validity transaction hashes.
#[derive(Debug)]
pub struct ValidityReadmissionGuard {
    entries: HashMap<TxHash, u32>,
    slots: Vec<ValidityReadmissionEntry>,
    free: Vec<u32>,
    heads: [u32; TIER_COUNT],
    tails: [u32; TIER_COUNT],
    tier_len: [usize; TIER_COUNT],
    /// Mined hashes grouped by their mined block, ordered by block number then hash.
    blocks: BTreeMap<(u64, BlockHash), Vec<TxHash>>,
    /// Contiguous single-block canonical headers, allocated only while active.
    headers: Option<BTreeMap<u64, BlockHash>>,
    /// Highest height whose header hash is no longer trusted by the ring.
    verify_hashes_through: u64,
    /// Highest height whose finality was verified against a canonical hash.
    safe_finalized: Option<u64>,
    /// Last canonical tip observed by the guard.
    tip: Option<BlockNumHash>,
    /// Rotation cursor for bounded provider block-hash fallback lookups.
    fallback_cursor: Option<u64>,
    last_overflow_warn: [Option<Instant>; TIER_COUNT],
}

impl Default for ValidityReadmissionGuard {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            heads: [NONE; TIER_COUNT],
            tails: [NONE; TIER_COUNT],
            tier_len: [0; TIER_COUNT],
            blocks: BTreeMap::new(),
            headers: None,
            verify_hashes_through: 0,
            safe_finalized: None,
            tip: None,
            fallback_cursor: None,
            last_overflow_warn: [None; TIER_COUNT],
        }
    }
}

impl ValidityReadmissionGuard {
    /// Creates an empty guard.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether the guard holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the total number of logical entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns the number of entries in `tier`.
    pub const fn tier_len(&self, tier: Tier) -> usize {
        self.tier_len[tier.index()]
    }

    /// Returns whether `hash` is remembered in any tier.
    pub fn contains(&self, hash: &TxHash) -> bool {
        self.entries.contains_key(hash)
    }

    /// Returns the tier holding `hash`, for tests.
    #[cfg(test)]
    pub fn tier_of(&self, hash: &TxHash) -> Option<Tier> {
        self.entries.get(hash).map(|idx| self.slots[*idx as usize].tier)
    }

    /// Returns whether the guard holds the contiguous header ring allocation.
    #[cfg(test)]
    pub const fn has_headers(&self) -> bool {
        self.headers.is_some()
    }

    /// Returns the stored horizon of `hash`, for tests.
    #[cfg(test)]
    pub fn horizon_of(&self, hash: &TxHash) -> Option<u64> {
        self.entries.get(hash).map(|idx| self.slots[*idx as usize].horizon)
    }

    /// Returns the last canonical tip observed by the guard.
    pub const fn tip(&self) -> Option<BlockNumHash> {
        self.tip
    }

    /// Returns the highest finalized height whose canonical hashes were verified.
    pub const fn safe_finalized(&self) -> Option<u64> {
        self.safe_finalized
    }

    /// Returns whether any entry is recorded in the `UnverifiedJump` tier.
    #[cfg(test)]
    pub const fn has_unverified_jump_entries(&self) -> bool {
        self.tier_len[Tier::UnverifiedJump.index()] > 0
    }

    fn alloc(&mut self, entry: ValidityReadmissionEntry) -> u32 {
        if let Some(idx) = self.free.pop() {
            self.slots[idx as usize] = entry;
            idx
        } else {
            let idx = self.slots.len() as u32;
            self.slots.push(entry);
            idx
        }
    }

    fn dealloc(&mut self, idx: u32) {
        let hash = self.slots[idx as usize].hash;
        self.entries.remove(&hash);
        self.slots[idx as usize].prev = NONE;
        self.slots[idx as usize].next = NONE;
        self.free.push(idx);
    }

    fn link_back(&mut self, tier: Tier, idx: u32) {
        let t = tier.index();
        let tail = self.tails[t];
        self.slots[idx as usize].prev = tail;
        self.slots[idx as usize].next = NONE;
        if tail != NONE {
            self.slots[tail as usize].next = idx;
        } else {
            self.heads[t] = idx;
        }
        self.tails[t] = idx;
        self.tier_len[t] += 1;
    }

    fn unlink(&mut self, idx: u32) {
        let t = self.slots[idx as usize].tier.index();
        let prev = self.slots[idx as usize].prev;
        let next = self.slots[idx as usize].next;
        if prev != NONE {
            self.slots[prev as usize].next = next;
        } else {
            self.heads[t] = next;
        }
        if next != NONE {
            self.slots[next as usize].prev = prev;
        } else {
            self.tails[t] = prev;
        }
        self.slots[idx as usize].prev = NONE;
        self.slots[idx as usize].next = NONE;
        self.tier_len[t] = self.tier_len[t].saturating_sub(1);
    }

    fn remove_hash_from_block(&mut self, key: (u64, BlockHash), hash: &TxHash) {
        if let Some(hashes) = self.blocks.get_mut(&key) {
            hashes.retain(|h| h != hash);
            if hashes.is_empty() {
                self.blocks.remove(&key);
            }
        }
    }

    fn remove_index(&mut self, idx: u32) {
        let tier = self.slots[idx as usize].tier;
        let number = self.slots[idx as usize].block_number;
        let block_hash = self.slots[idx as usize].block_hash;
        let hash = self.slots[idx as usize].hash;
        self.unlink(idx);
        if tier == Tier::Mined {
            self.remove_hash_from_block((number, block_hash), &hash);
        }
        self.dealloc(idx);
    }

    fn place_new(
        &mut self,
        hash: TxHash,
        tier: Tier,
        horizon: u64,
        block_number: u64,
        block_hash: BlockHash,
    ) {
        let idx = self.alloc(ValidityReadmissionEntry {
            hash,
            tier,
            horizon,
            block_number,
            block_hash,
            prev: NONE,
            next: NONE,
        });
        self.entries.insert(hash, idx);
        self.link_back(tier, idx);
        if tier == Tier::Mined {
            self.blocks.entry((block_number, block_hash)).or_default().push(hash);
        }
    }

    fn promote(
        &mut self,
        idx: u32,
        tier: Tier,
        horizon: u64,
        block_number: u64,
        block_hash: BlockHash,
    ) {
        let old_tier = self.slots[idx as usize].tier;
        let old_number = self.slots[idx as usize].block_number;
        let old_hash = self.slots[idx as usize].block_hash;
        let hash = self.slots[idx as usize].hash;
        self.unlink(idx);
        if old_tier == Tier::Mined {
            self.remove_hash_from_block((old_number, old_hash), &hash);
        }
        {
            let slot = &mut self.slots[idx as usize];
            slot.tier = tier;
            slot.horizon = slot.horizon.max(horizon);
            slot.block_number = block_number;
            slot.block_hash = block_hash;
        }
        self.link_back(tier, idx);
        if tier == Tier::Mined {
            self.blocks.entry((block_number, block_hash)).or_default().push(hash);
        }
    }

    fn note_overflow(&mut self, tier: Tier, count: usize) {
        if count == 0 {
            return;
        }
        ValidityGuardMetrics::record_overflow(tier.label(), count as u64);
        let idx = tier.index();
        let now = Instant::now();
        let should_warn = self.last_overflow_warn[idx]
            .is_none_or(|last| now.saturating_duration_since(last) >= OVERFLOW_WARN_INTERVAL);
        if should_warn {
            self.last_overflow_warn[idx] = Some(now);
            warn!(tier = tier.label(), count = count, "validity readmission guard tier overflow");
        }
    }

    fn enforce_mined_caps(&mut self) {
        while self.blocks.len() > MAX_MINED_BLOCKS
            || self.tier_len[Tier::Mined.index()] > MAX_MINED_ENTRIES
        {
            let Some((key, hashes)) = self.blocks.pop_first() else { break };
            let mut evicted = 0;
            for hash in hashes {
                let Some(idx) = self.entries.get(&hash).copied() else { continue };
                let slot = &self.slots[idx as usize];
                if slot.tier == Tier::Mined
                    && slot.block_number == key.0
                    && slot.block_hash == key.1
                {
                    self.unlink(idx);
                    self.dealloc(idx);
                    evicted += 1;
                }
            }
            self.note_overflow(Tier::Mined, evicted);
        }
    }

    fn enforce_abandoned_cap(&mut self) {
        // Evict the oldest entry on overflow so newly reorged-out or feed-gap
        // entries stay remembered and admission is never refused globally.
        while self.tier_len[Tier::Abandoned.index()] > MAX_ABANDONED {
            let idx = self.heads[Tier::Abandoned.index()];
            if idx == NONE {
                break;
            }
            self.remove_index(idx);
            self.note_overflow(Tier::Abandoned, 1);
        }
    }

    fn enforce_tier2_cap(&mut self) {
        // Evict the oldest entry on overflow so newer departures are protected
        // without a fail-closed global admission budget.
        while self.tier_len[Tier::Tier2Unmined.index()] > MAX_TIER2_UNMINED {
            let idx = self.heads[Tier::Tier2Unmined.index()];
            if idx == NONE {
                break;
            }
            self.remove_index(idx);
            self.note_overflow(Tier::Tier2Unmined, 1);
        }
    }

    fn demote_to_tier2(&mut self, idx: u32) {
        let horizon = self.slots[idx as usize].horizon;
        if self.safe_finalized.is_some_and(|finalized| horizon <= finalized) {
            self.remove_index(idx);
            return;
        }
        if self.slots[idx as usize].tier == Tier::Tier2Unmined {
            return;
        }
        self.promote(idx, Tier::Tier2Unmined, horizon, 0, BlockHash::ZERO);
        self.enforce_tier2_cap();
    }

    fn enforce_pending_cap(&mut self) {
        while self.tier_len[Tier::PendingMinedRace.index()] > MAX_PENDING_MINED_RACE {
            let idx = self.heads[Tier::PendingMinedRace.index()];
            if idx == NONE {
                break;
            }
            self.demote_to_tier2(idx);
            self.note_overflow(Tier::PendingMinedRace, 1);
        }
    }

    fn enforce_unverified_cap(&mut self) {
        while self.tier_len[Tier::UnverifiedJump.index()] > MAX_UNVERIFIED_JUMP {
            let idx = self.heads[Tier::UnverifiedJump.index()];
            if idx == NONE {
                break;
            }
            self.demote_to_tier2(idx);
            self.note_overflow(Tier::UnverifiedJump, 1);
        }
    }

    /// Records `hash` as mined in `(block_number, block_hash)`.
    pub fn insert_mined(&mut self, hash: TxHash, block_number: u64, block_hash: BlockHash) {
        if let Some(idx) = self.entries.get(&hash).copied() {
            let slot = &self.slots[idx as usize];
            if slot.tier == Tier::Mined {
                if slot.block_number == block_number && slot.block_hash == block_hash {
                    return;
                }
                let old_key = (slot.block_number, slot.block_hash);
                self.remove_hash_from_block(old_key, &hash);
                {
                    let slot = &mut self.slots[idx as usize];
                    slot.block_number = block_number;
                    slot.block_hash = block_hash;
                }
                self.blocks.entry((block_number, block_hash)).or_default().push(hash);
                self.enforce_mined_caps();
                return;
            }
            self.promote(idx, Tier::Mined, u64::MAX, block_number, block_hash);
        } else {
            self.place_new(hash, Tier::Mined, u64::MAX, block_number, block_hash);
        }
        self.enforce_mined_caps();
    }

    /// Records `hash` as a canonical-state departure that may still be promoted
    /// to mined by the matching local canonical update.
    pub fn insert_pending_mined_race(&mut self, hash: TxHash, horizon: u64, current_best: u64) {
        let departure_block = current_best.max(self.tip.map_or(0, |tip| tip.number));
        if let Some(idx) = self.entries.get(&hash).copied() {
            let slot = &mut self.slots[idx as usize];
            if slot.tier >= Tier::PendingMinedRace {
                slot.horizon = slot.horizon.max(horizon);
                if slot.tier == Tier::PendingMinedRace {
                    slot.block_number = slot.block_number.max(departure_block);
                }
                return;
            }
            self.promote(idx, Tier::PendingMinedRace, horizon, departure_block, BlockHash::ZERO);
        } else {
            self.place_new(hash, Tier::PendingMinedRace, horizon, departure_block, BlockHash::ZERO);
        }
        self.enforce_pending_cap();
    }

    /// Demotes pending race entries once canonical processing moved past
    /// their hold block. They are never deleted here.
    pub fn demote_pending_through(&mut self, processed_block: u64) {
        let mut idx = self.heads[Tier::PendingMinedRace.index()];
        while idx != NONE {
            let next = self.slots[idx as usize].next;
            if self.slots[idx as usize].block_number < processed_block {
                self.demote_to_tier2(idx);
            }
            idx = next;
        }
        self.free_headers_if_empty();
    }

    /// Raises the horizon of an already remembered `hash` to at least `horizon`.
    ///
    /// Reports a departure the pool decided on its own. It never creates an
    /// entry and never changes a tier; a remembered hash that was admitted
    /// again with a later bound learns that bound when it leaves.
    pub fn extend_horizon(&mut self, hash: TxHash, horizon: u64) {
        if let Some(idx) = self.entries.get(&hash).copied() {
            let slot = &mut self.slots[idx as usize];
            slot.horizon = slot.horizon.max(horizon);
        }
    }

    /// Remembers a new `hash` in the `Tier2Unmined` tier as a demotion would
    /// leave it, for tests.
    #[cfg(test)]
    pub fn insert_demoted(&mut self, hash: TxHash, horizon: u64) {
        debug_assert!(!self.contains(&hash));
        if self.safe_finalized.is_some_and(|finalized| horizon <= finalized) {
            return;
        }
        self.place_new(hash, Tier::Tier2Unmined, horizon, 0, BlockHash::ZERO);
        self.enforce_tier2_cap();
    }

    /// Snapshots `hash` into the isolated `UnverifiedJump` tier for `jump_tip`.
    pub fn insert_unverified_jump(&mut self, hash: TxHash, horizon: u64, jump_tip: BlockNumHash) {
        if let Some(idx) = self.entries.get(&hash).copied() {
            let slot = &self.slots[idx as usize];
            // `Abandoned` entries leave only when mined or evicted by the cap. An entry there may
            // have conflicting finality evidence or may only have been seen on two distinct jump
            // tips; neither is resolved by a horizon, so a new jump must not settle it.
            if matches!(slot.tier, Tier::Mined | Tier::Abandoned) {
                return;
            }
            if slot.tier == Tier::UnverifiedJump {
                if slot.block_number == jump_tip.number && slot.block_hash == jump_tip.hash {
                    let slot = &mut self.slots[idx as usize];
                    slot.horizon = slot.horizon.max(horizon);
                    return;
                }
                // One entry anchors one tip, and settling on either tip leaves the other
                // unverified, so a second distinct tip fails closed.
                self.promote(idx, Tier::Abandoned, 0, 0, BlockHash::ZERO);
                self.enforce_abandoned_cap();
                return;
            }
            self.promote(idx, Tier::UnverifiedJump, horizon, jump_tip.number, jump_tip.hash);
        } else {
            self.place_new(hash, Tier::UnverifiedJump, horizon, jump_tip.number, jump_tip.hash);
        }
        self.enforce_unverified_cap();
    }

    fn reanchor_live_unverified_jump(
        &mut self,
        hash: TxHash,
        horizon: u64,
        jump_tip: BlockNumHash,
    ) {
        if let Some(idx) = self.entries.get(&hash).copied() {
            match self.slots[idx as usize].tier {
                Tier::Mined | Tier::Abandoned => return,
                Tier::UnverifiedJump => {
                    let slot = &mut self.slots[idx as usize];
                    slot.horizon = slot.horizon.max(horizon);
                    slot.block_number = jump_tip.number;
                    slot.block_hash = jump_tip.hash;
                    return;
                }
                _ => {
                    self.promote(
                        idx,
                        Tier::UnverifiedJump,
                        horizon,
                        jump_tip.number,
                        jump_tip.hash,
                    );
                }
            }
        } else {
            self.place_new(hash, Tier::UnverifiedJump, horizon, jump_tip.number, jump_tip.hash);
        }
        self.enforce_unverified_cap();
    }

    /// Snapshots live validity transactions into `UnverifiedJump` and promotes any
    /// `PendingMinedRace` entries to it. Used on deep jumps and non-contiguous commits.
    ///
    /// A live hash already anchored to an earlier jump tip is re-anchored to the
    /// newer tip instead of failing closed, because the pool still holds it.
    pub fn snapshot_unverified_jump(
        &mut self,
        jump_tip: BlockNumHash,
        live: impl Iterator<Item = (TxHash, u64)>,
    ) {
        for (hash, horizon) in live {
            self.reanchor_live_unverified_jump(hash, horizon, jump_tip);
        }
        while self.heads[Tier::PendingMinedRace.index()] != NONE {
            let idx = self.heads[Tier::PendingMinedRace.index()];
            let horizon = self.slots[idx as usize].horizon;
            self.promote(idx, Tier::UnverifiedJump, horizon, jump_tip.number, jump_tip.hash);
            self.enforce_unverified_cap();
        }
    }

    /// Fails closed after canonical feed continuity is lost: remembers live
    /// hashes and promotes unsettled guard entries to `Abandoned`.
    ///
    /// The skipped updates may have mined any of them, so these entries are not
    /// tied to a horizon: they stay until they are seen mined or the tier's cap
    /// evicts the oldest.
    pub fn abandon_unsettled(&mut self, live: impl Iterator<Item = (TxHash, u64)>) {
        for (hash, horizon) in live {
            if let Some(idx) = self.entries.get(&hash).copied() {
                if matches!(self.slots[idx as usize].tier, Tier::Mined | Tier::Abandoned) {
                    continue;
                }
                self.promote(idx, Tier::Abandoned, horizon, 0, BlockHash::ZERO);
            } else {
                self.place_new(hash, Tier::Abandoned, horizon, 0, BlockHash::ZERO);
            }
        }
        while self.heads[Tier::PendingMinedRace.index()] != NONE {
            let idx = self.heads[Tier::PendingMinedRace.index()];
            self.promote(idx, Tier::Abandoned, 0, 0, BlockHash::ZERO);
        }
        while self.heads[Tier::UnverifiedJump.index()] != NONE {
            let idx = self.heads[Tier::UnverifiedJump.index()];
            self.promote(idx, Tier::Abandoned, 0, 0, BlockHash::ZERO);
        }
        self.enforce_abandoned_cap();
    }

    /// Records a single-block canonical commit header while the guard is active.
    ///
    /// The ring stays hash-chained: a header whose parent is not the recorded tip restarts it,
    /// because `settle_fast` trusts every ring header below a matching finalized hash.
    pub fn note_commit_header(&mut self, number: u64, hash: BlockHash, parent_hash: BlockHash) {
        let previous = self.tip;
        let previous_number = previous.map_or(0, |tip| tip.number);
        let contiguous = previous.is_some_and(|tip| {
            tip.number.checked_add(1) == Some(number) && tip.hash == parent_hash
        });
        self.tip = Some(BlockNumHash::new(number, hash));
        if self.entries.is_empty() {
            return;
        }
        if !contiguous {
            self.verify_hashes_through = self.verify_hashes_through.max(previous_number);
            if let Some(headers) = self.headers.as_mut() {
                headers.clear();
            }
        }
        let headers = self.headers.get_or_insert_with(BTreeMap::new);
        headers.insert(number, hash);
        if headers.len() > MAX_CONTIGUOUS_HEADERS
            && let Some((old, _)) = headers.pop_first()
        {
            self.verify_hashes_through = self.verify_hashes_through.max(old);
        }
    }

    /// Clears contiguous headers after a reorg, multi-block commit, or jump and
    /// raises the verified height through the tip number.
    pub fn reset_headers_to_tip(&mut self, tip: Option<BlockNumHash>) {
        if let Some(tip) = tip {
            self.verify_hashes_through = self.verify_hashes_through.max(tip.number);
            self.tip = Some(tip);
        }
        if let Some(headers) = self.headers.as_mut() {
            headers.clear();
        }
        if self.entries.is_empty() {
            self.headers = None;
        }
    }

    fn free_headers_if_empty(&mut self) {
        if self.entries.is_empty()
            && let Some(headers) = self.headers.take()
            && let Some((&last, _)) = headers.last_key_value()
        {
            self.verify_hashes_through = self.verify_hashes_through.max(last);
        }
    }

    fn expire_tier2_through(&mut self, finalized: u64) {
        if self.tier_len[Tier::Tier2Unmined.index()] == 0 {
            return;
        }
        let mut idx = self.heads[Tier::Tier2Unmined.index()];
        while idx != NONE {
            let next = self.slots[idx as usize].next;
            if self.slots[idx as usize].horizon <= finalized {
                self.remove_index(idx);
            }
            idx = next;
        }
    }

    fn advance_safe_finalized(&mut self, finalized: u64) {
        let advanced = self.safe_finalized.is_none_or(|current| finalized > current);
        if advanced {
            self.safe_finalized = Some(finalized);
            self.expire_tier2_through(finalized);
        }
        self.free_headers_if_empty();
    }

    fn has_settle_candidates_through(&self, finalized: u64) -> bool {
        if self.blocks.range(..=(finalized, BlockHash::repeat_byte(u8::MAX))).next().is_some() {
            return true;
        }
        if self.tier_len[Tier::UnverifiedJump.index()] == 0 {
            return false;
        }
        let mut idx = self.heads[Tier::UnverifiedJump.index()];
        while idx != NONE {
            if self.slots[idx as usize].block_number <= finalized {
                return true;
            }
            idx = self.slots[idx as usize].next;
        }
        false
    }

    /// Attempts zero-DB-read settlement using the contiguous header ring.
    pub fn settle_fast(&mut self, finalized: BlockNumHash) -> FastSettleOutcome {
        let applied = self
            .headers
            .as_ref()
            .and_then(|headers| headers.get(&finalized.number))
            .is_some_and(|hash| *hash == finalized.hash);
        if !applied {
            return FastSettleOutcome { applied: false, pending: false };
        }
        let verify = self.verify_hashes_through;
        let ring_first = self
            .headers
            .as_ref()
            .and_then(|headers| headers.first_key_value().map(|(&number, _)| number))
            .unwrap_or(finalized.number);
        let fast_start = verify.saturating_add(1).max(ring_first);
        if fast_start > finalized.number {
            let pending = self.has_settle_candidates_through(finalized.number);
            self.advance_safe_finalized(finalized.number);
            return FastSettleOutcome { applied: true, pending };
        }

        // Settle mined blocks in (verify, finalized] whose header the ring covers.
        if fast_start <= finalized.number {
            let upper = (finalized.number, BlockHash::repeat_byte(u8::MAX));
            loop {
                let key = {
                    let mut range = self.blocks.range((
                        Bound::Included((fast_start, BlockHash::ZERO)),
                        Bound::Included(upper),
                    ));
                    match range.next() {
                        Some((&key, _)) => key,
                        None => break,
                    }
                };
                let canonical =
                    self.headers.as_ref().and_then(|headers| headers.get(&key.0)).copied();
                let Some(canonical) = canonical else { break };
                let Some(hashes) = self.blocks.remove(&key) else { break };
                if canonical == key.1 {
                    for hash in hashes {
                        if let Some(idx) = self.entries.get(&hash).copied() {
                            let slot = &self.slots[idx as usize];
                            if slot.tier == Tier::Mined
                                && slot.block_number == key.0
                                && slot.block_hash == key.1
                            {
                                self.unlink(idx);
                                self.dealloc(idx);
                            }
                        }
                    }
                } else {
                    for hash in hashes {
                        if let Some(idx) = self.entries.get(&hash).copied() {
                            let slot = &self.slots[idx as usize];
                            if slot.tier == Tier::Mined
                                && slot.block_number == key.0
                                && slot.block_hash == key.1
                            {
                                self.promote(idx, Tier::Abandoned, 0, 0, BlockHash::ZERO);
                            }
                        }
                    }
                    self.enforce_abandoned_cap();
                }
            }
        }

        // Settle unverified jump entries whose tip the ring covers.
        let mut idx = self.heads[Tier::UnverifiedJump.index()];
        while idx != NONE {
            let next = self.slots[idx as usize].next;
            let tip_number = self.slots[idx as usize].block_number;
            let tip_hash = self.slots[idx as usize].block_hash;
            let horizon = self.slots[idx as usize].horizon;
            if tip_number <= finalized.number
                && tip_number >= fast_start
                && let Some(canonical) =
                    self.headers.as_ref().and_then(|headers| headers.get(&tip_number)).copied()
            {
                if canonical == tip_hash {
                    if horizon > finalized.number {
                        self.promote(idx, Tier::Tier2Unmined, horizon, 0, BlockHash::ZERO);
                        self.enforce_tier2_cap();
                    } else {
                        self.remove_index(idx);
                    }
                } else {
                    self.promote(idx, Tier::Abandoned, 0, 0, BlockHash::ZERO);
                    self.enforce_abandoned_cap();
                }
            }
            idx = next;
        }

        self.verify_hashes_through = self.verify_hashes_through.max(finalized.number);
        let pending = self.has_settle_candidates_through(finalized.number);
        self.advance_safe_finalized(finalized.number);
        FastSettleOutcome { applied: true, pending }
    }

    /// Returns up to [`MAX_SETTLE_LOOKUPS_PER_UPDATE`] block numbers to verify
    /// through the provider for the bounded fallback path.
    ///
    /// Selection rotates across eligible heights so persistently missing heights
    /// cannot starve newer blocks or unverified jump tips.
    pub fn fallback_block_numbers(&mut self, finalized: u64) -> Vec<u64> {
        let mut heights = BTreeSet::new();
        for (&(number, _), _) in self.blocks.range(..=(finalized, BlockHash::repeat_byte(u8::MAX)))
        {
            heights.insert(number);
        }
        let mut idx = self.heads[Tier::UnverifiedJump.index()];
        while idx != NONE {
            let number = self.slots[idx as usize].block_number;
            if number <= finalized {
                heights.insert(number);
            }
            idx = self.slots[idx as usize].next;
        }
        if heights.is_empty() {
            self.fallback_cursor = None;
            return Vec::new();
        }
        let cursor = self.fallback_cursor.unwrap_or(u64::MIN);
        let mut numbers: Vec<u64> =
            heights.range(cursor..).take(MAX_SETTLE_LOOKUPS_PER_UPDATE).copied().collect();
        if numbers.len() < MAX_SETTLE_LOOKUPS_PER_UPDATE {
            let remaining = MAX_SETTLE_LOOKUPS_PER_UPDATE - numbers.len();
            // Wrap around to the heights before the cursor only, so no height is
            // returned, and looked up, twice.
            numbers.extend(heights.range(..cursor).take(remaining).copied());
        }
        if let Some(&last) = numbers.last() {
            self.fallback_cursor = Some(last.saturating_add(1));
        }
        numbers
    }

    /// Applies provider block-hash lookups gathered for the fallback path.
    ///
    /// A lookup value of `None` means the provider had no hash or errored, and
    /// the entry is retained for a later update.
    pub fn apply_fallback_lookups(&mut self, finalized: u64, lookups: &[(u64, Option<BlockHash>)]) {
        let resolved: HashMap<u64, BlockHash> = lookups
            .iter()
            .filter_map(|&(number, canonical)| canonical.map(|canonical| (number, canonical)))
            .collect();
        for &(number, _) in lookups {
            let Some(&canonical) = resolved.get(&number) else { continue };
            // Mined blocks at this height.
            let upper = (number, BlockHash::repeat_byte(u8::MAX));
            let keys: Vec<_> = self
                .blocks
                .range((Bound::Included((number, BlockHash::ZERO)), Bound::Included(upper)))
                .map(|(&key, _)| key)
                .collect();
            for key in keys {
                let Some(hashes) = self.blocks.remove(&key) else { continue };
                if canonical == key.1 {
                    for hash in hashes {
                        if let Some(idx) = self.entries.get(&hash).copied() {
                            let slot = &self.slots[idx as usize];
                            if slot.tier == Tier::Mined
                                && slot.block_number == key.0
                                && slot.block_hash == key.1
                            {
                                self.unlink(idx);
                                self.dealloc(idx);
                            }
                        }
                    }
                } else {
                    for hash in hashes {
                        if let Some(idx) = self.entries.get(&hash).copied() {
                            let slot = &self.slots[idx as usize];
                            if slot.tier == Tier::Mined
                                && slot.block_number == key.0
                                && slot.block_hash == key.1
                            {
                                self.promote(idx, Tier::Abandoned, 0, 0, BlockHash::ZERO);
                            }
                        }
                    }
                    self.enforce_abandoned_cap();
                }
            }
        }
        // Unverified jump entries are settled in one pass over the tier.
        let mut idx = self.heads[Tier::UnverifiedJump.index()];
        while idx != NONE {
            let next = self.slots[idx as usize].next;
            let tip_number = self.slots[idx as usize].block_number;
            let tip_hash = self.slots[idx as usize].block_hash;
            let horizon = self.slots[idx as usize].horizon;
            if let Some(&canonical) = resolved.get(&tip_number) {
                if canonical == tip_hash {
                    if horizon > finalized {
                        self.promote(idx, Tier::Tier2Unmined, horizon, 0, BlockHash::ZERO);
                        self.enforce_tier2_cap();
                    } else {
                        self.remove_index(idx);
                    }
                } else {
                    self.promote(idx, Tier::Abandoned, 0, 0, BlockHash::ZERO);
                    self.enforce_abandoned_cap();
                }
            }
            idx = next;
        }
        self.advance_safe_finalized(finalized);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u64) -> TxHash {
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&byte.to_be_bytes());
        TxHash::from(bytes)
    }

    fn block_hash(byte: u8) -> BlockHash {
        BlockHash::repeat_byte(byte)
    }

    fn tip(number: u64, byte: u8) -> BlockNumHash {
        BlockNumHash::new(number, block_hash(byte))
    }

    #[test]
    fn refuses_until_settled_and_cascades_tier_precedence() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_mined(hash(1), 10, block_hash(0xaa));
        assert!(guard.contains(&hash(1)));
        // A lower-precedence departure never downgrades a Mined entry.
        guard.insert_pending_mined_race(hash(1), 100, 11);
        guard.extend_horizon(hash(1), 100);
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::Mined));
    }

    #[test]
    fn unverified_jump_settles_to_tier2_then_promotes_and_refuses() {
        let mut guard = ValidityReadmissionGuard::new();
        let h = hash(7);
        guard.insert_unverified_jump(h, 110, tip(100, 0x64));
        // Header ring at 100 so fast settlement can verify tip 100.
        guard.note_commit_header(100, block_hash(0x64), BlockHash::ZERO);
        // Fee-bumped replacement removes H; a local departure keeps the tier.
        guard.extend_horizon(h, 110);
        assert_eq!(guard.tier_of(&h), Some(Tier::UnverifiedJump));

        let outcome = guard.settle_fast(tip(100, 0x64));
        assert!(outcome.applied);
        assert_eq!(guard.tier_of(&h), Some(Tier::Tier2Unmined));
        assert_eq!(guard.horizon_of(&h), Some(110));

        // A competing block 101 mines H; the exact feed promotes it to Mined.
        guard.insert_mined(h, 101, block_hash(0x65));
        assert_eq!(guard.tier_of(&h), Some(Tier::Mined));
        assert!(guard.contains(&h));
    }

    #[test]
    fn local_departure_extends_horizon_on_fast_and_fallback_settlement() {
        let mut guard = ValidityReadmissionGuard::new();
        let fast = hash(11);
        guard.insert_unverified_jump(fast, 100, tip(100, 0x64));
        guard.extend_horizon(fast, 110);
        assert_eq!(guard.tier_of(&fast), Some(Tier::UnverifiedJump));
        assert_eq!(guard.horizon_of(&fast), Some(110));
        guard.note_commit_header(100, block_hash(0x64), BlockHash::ZERO);
        let outcome = guard.settle_fast(tip(100, 0x64));
        assert!(outcome.applied);
        assert_eq!(guard.tier_of(&fast), Some(Tier::Tier2Unmined));
        assert_eq!(guard.horizon_of(&fast), Some(110));

        let mut guard = ValidityReadmissionGuard::new();
        let fallback = hash(12);
        guard.insert_unverified_jump(fallback, 100, tip(100, 0x64));
        guard.extend_horizon(fallback, 110);
        guard.apply_fallback_lookups(100, &[(100, Some(block_hash(0x64)))]);
        assert_eq!(guard.tier_of(&fallback), Some(Tier::Tier2Unmined));
        assert_eq!(guard.horizon_of(&fallback), Some(110));
    }

    #[test]
    fn local_departure_updates_only_remembered_hashes() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.extend_horizon(hash(1), 100);
        assert!(guard.is_empty());

        guard.insert_pending_mined_race(hash(2), 100, 5);
        guard.extend_horizon(hash(1), 100);
        guard.extend_horizon(hash(2), 90);
        assert_eq!(guard.horizon_of(&hash(2)), Some(100));
        guard.extend_horizon(hash(2), 120);
        assert_eq!(guard.horizon_of(&hash(2)), Some(120));
        assert_eq!(guard.tier_of(&hash(2)), Some(Tier::PendingMinedRace));
        assert_eq!(guard.len(), 1);
    }

    #[test]
    fn unverified_jump_with_expired_horizon_is_dropped_on_settlement() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_unverified_jump(hash(1), 100, tip(100, 0x64));
        guard.note_commit_header(100, block_hash(0x64), BlockHash::ZERO);
        guard.settle_fast(tip(100, 0x64));
        assert!(!guard.contains(&hash(1)));
    }

    #[test]
    fn mismatched_jump_tip_moves_to_abandoned() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_unverified_jump(hash(1), 110, tip(100, 0x63));
        guard.note_commit_header(100, block_hash(0x64), BlockHash::ZERO);
        guard.settle_fast(tip(100, 0x64));
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::Abandoned));
    }

    #[test]
    fn unverified_jump_overflow_demotes_to_tier2_never_mined() {
        let mut guard = ValidityReadmissionGuard::new();
        for i in 0..MAX_UNVERIFIED_JUMP as u64 {
            guard.insert_unverified_jump(hash(i), 10_000, tip(1, 0x01));
        }
        guard.insert_mined(hash(u64::MAX), 1, block_hash(0x01));
        let mined_before = guard.tier_len(Tier::Mined);
        guard.insert_unverified_jump(hash(999_999), 10_000, tip(1, 0x01));
        assert_eq!(guard.tier_len(Tier::Mined), mined_before);
        assert_eq!(guard.tier_len(Tier::UnverifiedJump), MAX_UNVERIFIED_JUMP);
        assert_eq!(guard.tier_len(Tier::Tier2Unmined), 1);
        assert_eq!(guard.tier_of(&hash(0)), Some(Tier::Tier2Unmined));
    }

    #[test]
    fn mined_isolation_under_tier_jump_saturation() {
        let mut guard = ValidityReadmissionGuard::new();
        for i in 0..MAX_MINED_ENTRIES as u64 {
            guard.insert_mined(hash(i), 1 + i % 100, block_hash(0xaa));
        }
        assert_eq!(guard.tier_len(Tier::Mined), MAX_MINED_ENTRIES);
        for i in 0..(MAX_UNVERIFIED_JUMP as u64 + 4_000) {
            guard.insert_unverified_jump(hash(1_000_000 + i), 50_000, tip(2, 0xbb));
        }
        for i in 0..(MAX_TIER2_UNMINED as u64 + 4_000) {
            guard.insert_demoted(hash(2_000_000 + i), 50_000);
        }
        assert_eq!(guard.tier_len(Tier::Mined), MAX_MINED_ENTRIES);
        for i in 0..MAX_MINED_ENTRIES as u64 {
            assert!(guard.contains(&hash(i)), "mined entry {i} was displaced");
        }
    }

    #[test]
    fn tier_caps_hold_independently() {
        let mut guard = ValidityReadmissionGuard::new();
        for i in 0..(MAX_PENDING_MINED_RACE as u64 * 2) {
            guard.insert_pending_mined_race(hash(i), 100_000, 1);
        }
        assert_eq!(guard.tier_len(Tier::PendingMinedRace), MAX_PENDING_MINED_RACE);
        assert_eq!(guard.tier_len(Tier::Tier2Unmined), MAX_PENDING_MINED_RACE);
        for i in 0..(MAX_TIER2_UNMINED as u64 * 2) {
            guard.insert_demoted(hash(3_000_000 + i), 100_000);
        }
        assert_eq!(guard.tier_len(Tier::Tier2Unmined), MAX_TIER2_UNMINED);
        assert_eq!(guard.len(), MAX_PENDING_MINED_RACE + MAX_TIER2_UNMINED);
    }

    #[test]
    fn fallback_settles_mined_and_abandons_mismatched_blocks() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_mined(hash(1), 10, block_hash(0xaa));
        guard.insert_mined(hash(2), 11, block_hash(0xbb));
        let lookups = vec![(10, Some(block_hash(0xaa))), (11, Some(block_hash(0xcc)))];
        guard.apply_fallback_lookups(11, &lookups);
        assert!(!guard.contains(&hash(1)));
        assert_eq!(guard.tier_of(&hash(2)), Some(Tier::Abandoned));
        assert_eq!(guard.safe_finalized, Some(11));
    }

    #[test]
    fn missing_provider_hash_retains_entry() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_mined(hash(1), 10, block_hash(0xaa));
        guard.apply_fallback_lookups(10, &[(10, None)]);
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::Mined));
    }

    #[test]
    fn jump_snapshot_keeps_abandoned_entry() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_unverified_jump(hash(1), 110, tip(100, 0x63));
        guard.note_commit_header(100, block_hash(0x64), BlockHash::ZERO);
        guard.settle_fast(tip(100, 0x64));
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::Abandoned));
        guard.insert_unverified_jump(hash(1), 100, tip(100, 0x64));
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::Abandoned));
    }

    #[test]
    fn snapshot_reanchors_live_unverified_entry() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.snapshot_unverified_jump(tip(100, 0x64), [(hash(1), 100)].into_iter());
        guard.snapshot_unverified_jump(tip(110, 0x65), [(hash(1), 200)].into_iter());
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::UnverifiedJump));
        assert_eq!(guard.horizon_of(&hash(1)), Some(200));

        guard.note_commit_header(110, block_hash(0x65), BlockHash::ZERO);
        let outcome = guard.settle_fast(tip(110, 0x65));
        assert!(outcome.applied);
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::Tier2Unmined));
    }

    #[test]
    fn abandon_unsettled_fails_closed_and_preserves_mined() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_mined(hash(1), 10, block_hash(0xaa));
        guard.insert_pending_mined_race(hash(2), 100, 9);
        guard.insert_unverified_jump(hash(3), 100, tip(9, 0x09));
        guard.abandon_unsettled([(hash(4), 100)].into_iter());
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::Mined));
        assert_eq!(guard.tier_of(&hash(2)), Some(Tier::Abandoned));
        assert_eq!(guard.tier_of(&hash(3)), Some(Tier::Abandoned));
        assert_eq!(guard.tier_of(&hash(4)), Some(Tier::Abandoned));
    }

    #[test]
    fn tier2_overflow_evicts_oldest_and_keeps_newest() {
        let mut guard = ValidityReadmissionGuard::new();
        for i in 0..MAX_TIER2_UNMINED as u64 {
            guard.insert_demoted(hash(i), 100_000);
        }
        assert_eq!(guard.tier_len(Tier::Tier2Unmined), MAX_TIER2_UNMINED);
        guard.insert_demoted(hash(u64::MAX), 100_000);
        assert_eq!(guard.tier_len(Tier::Tier2Unmined), MAX_TIER2_UNMINED);
        assert!(!guard.contains(&hash(0)));
        assert!(guard.contains(&hash(u64::MAX)));
    }

    #[test]
    fn frozen_finality_churn_keeps_tier2_bounded_and_newest() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_demoted(hash(0), 100_000);
        guard.note_commit_header(10, block_hash(0xaa), BlockHash::ZERO);
        assert!(guard.settle_fast(tip(10, 0xaa)).applied);
        assert_eq!(guard.safe_finalized(), Some(10));

        let last = MAX_TIER2_UNMINED as u64 + 100;
        for i in 1..=last {
            guard.insert_demoted(hash(i), 100_000);
        }
        assert_eq!(guard.tier_len(Tier::Tier2Unmined), MAX_TIER2_UNMINED);
        assert!(!guard.contains(&hash(0)));
        assert!(guard.contains(&hash(last)));
    }

    #[test]
    fn abandoned_overflow_evicts_oldest_and_keeps_mismatched_mined() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.abandon_unsettled((1..=MAX_ABANDONED as u64).map(|i| (hash(i), 100)));
        guard.insert_mined(hash(999_999), 10, block_hash(0xaa));
        guard.apply_fallback_lookups(10, &[(10, Some(block_hash(0xbb)))]);
        assert_eq!(guard.tier_of(&hash(999_999)), Some(Tier::Abandoned));
        assert_eq!(guard.tier_len(Tier::Abandoned), MAX_ABANDONED);
        assert!(!guard.contains(&hash(1)));
    }

    #[test]
    fn abandoned_overflow_keeps_new_pending_and_unverified_promotions() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.abandon_unsettled((1..=MAX_ABANDONED as u64).map(|i| (hash(i), 100)));
        guard.insert_pending_mined_race(hash(1_000_001), 100, 10);
        guard.insert_unverified_jump(hash(1_000_002), 100, tip(10, 0x01));
        guard.abandon_unsettled(std::iter::empty::<(TxHash, u64)>());
        assert_eq!(guard.tier_of(&hash(1_000_001)), Some(Tier::Abandoned));
        assert_eq!(guard.tier_of(&hash(1_000_002)), Some(Tier::Abandoned));
        assert_eq!(guard.tier_len(Tier::Abandoned), MAX_ABANDONED);
        assert!(!guard.contains(&hash(1)));
    }

    #[test]
    fn fallback_rotates_through_persistently_missing_heights() {
        let mut guard = ValidityReadmissionGuard::new();
        for number in 1..=40u64 {
            guard.insert_mined(hash(number), number, block_hash(number as u8));
        }
        let first = guard.fallback_block_numbers(50);
        assert_eq!(first, (1..=MAX_SETTLE_LOOKUPS_PER_UPDATE as u64).collect::<Vec<_>>());
        let lookups: Vec<_> = first.iter().map(|&number| (number, None)).collect();
        guard.apply_fallback_lookups(50, &lookups);

        let second = guard.fallback_block_numbers(50);
        assert_eq!(second.len(), MAX_SETTLE_LOOKUPS_PER_UPDATE);
        assert_ne!(first, second);
        assert!(second.contains(&(MAX_SETTLE_LOOKUPS_PER_UPDATE as u64 + 1)));
        assert!(second.contains(&40));
    }

    #[test]
    fn fallback_wrap_around_returns_each_height_once() {
        let mut guard = ValidityReadmissionGuard::new();
        for number in 1..=3u64 {
            guard.insert_mined(hash(number), number, block_hash(number as u8));
        }
        assert_eq!(guard.fallback_block_numbers(50), vec![1, 2, 3]);
        // The cursor now sits past every height, so this call wraps around.
        assert_eq!(guard.fallback_block_numbers(50), vec![1, 2, 3]);
    }

    #[test]
    fn second_distinct_jump_tip_abandons_entry() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_unverified_jump(hash(1), 100, tip(100, 0x63));
        guard.insert_unverified_jump(hash(1), 100, tip(100, 0x63));
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::UnverifiedJump));
        guard.insert_unverified_jump(hash(1), 100, tip(100, 0x64));
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::Abandoned));

        guard.insert_unverified_jump(hash(2), 100, tip(90, 0x5a));
        guard.insert_unverified_jump(hash(2), 100, tip(100, 0x64));
        assert_eq!(guard.tier_of(&hash(2)), Some(Tier::Abandoned));

        guard.note_commit_header(100, block_hash(0x64), BlockHash::ZERO);
        guard.settle_fast(tip(100, 0x64));
        assert!(guard.contains(&hash(1)));
        assert!(guard.contains(&hash(2)));
    }

    #[test]
    fn header_from_another_fork_restarts_the_ring() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.insert_mined(hash(1), 100, block_hash(0xa0));
        guard.note_commit_header(100, block_hash(0xa0), BlockHash::ZERO);
        // Block 101 of a competing fork whose parent is not the recorded tip.
        guard.note_commit_header(101, block_hash(0xb1), block_hash(0xb0));

        guard.settle_fast(tip(101, 0xb1));
        assert_eq!(guard.tier_of(&hash(1)), Some(Tier::Mined));
    }

    #[test]
    fn empty_guard_allocates_no_headers() {
        let mut guard = ValidityReadmissionGuard::new();
        guard.note_commit_header(1, block_hash(1), BlockHash::ZERO);
        assert!(!guard.has_headers());
    }
}
