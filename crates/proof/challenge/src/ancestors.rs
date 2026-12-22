//! Ancestor resolution for bond claiming.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use alloy_primitives::Address;
use base_proof_contracts::{AggregateVerifierClient, GameStatus};
use tracing::debug;

use crate::{BondAction, ChallengerMetrics};

/// What an ancestor walk learned about the chain below a game, as of that game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChainState {
    /// Every ancestor is resolved or queued, so the game can be queued.
    Ready,
    /// The scan's resolve cap was reached; the rest of the chain waits for a later scan.
    Deferred,
    /// A read failed or the read budget ran out before any stalled ancestor was confirmed, so
    /// the chain state is unknown for this scan. The owned game gets no resolve, not even its
    /// own, until a later scan learns the state. Newer ancestors on the walked chain still have
    /// their resolution read, until a read fails or is refused, and a resolved one makes the
    /// chain ready again. Read failures are counted in
    /// `bond_evaluation_errors_total{error_type="ancestor_read"}`, and the scan's budget running
    /// out in `error_type="ancestor_budget"`.
    Waiting,
    /// An unresolved ancestor that is not game-over blocks the chain. Holds the game directly
    /// below it, the only game whose resolve can succeed, when that ancestor is blacklisted or
    /// retired. Once confirmed, a later read failure or exhausted read budget keeps this state.
    Stalled(Address),
}

/// What [`AncestorResolver::queue_chain`] learned about a game's direct parent before walking
/// older ancestors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParentRead {
    /// The walk does not read the parent (see [`AncestorResolver::walk_reads_parent`]).
    Skipped,
    /// The read failed or was refused.
    Unavailable,
    /// The parent is resolved.
    Resolved,
    /// The parent is not resolved.
    Unresolved,
}

impl ParentRead {
    /// Converts the outcome of a parent read: `None` is a failed or refused read.
    const fn from_read(resolved: Option<bool>) -> Self {
        match resolved {
            None => Self::Unavailable,
            Some(true) => Self::Resolved,
            Some(false) => Self::Unresolved,
        }
    }
}

/// Whether an unresolved ancestor that is not game-over can resolve anyway, because its parent
/// resolved as `CHALLENGER_WINS` (see [`AncestorResolver::parent_lost`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParentLoss {
    /// The parent resolved as `CHALLENGER_WINS`, so the ancestor resolves without being
    /// game-over.
    Lost,
    /// The parent is not resolved, or resolved in a way that does not let the ancestor resolve
    /// early, so the ancestor stalls the chain.
    NotLost,
    /// A read failed or the read budget ran out, so the answer is unknown for this scan.
    Unknown,
}

/// The outcome of a read a [`StallWindow`] admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StallWindowRead {
    /// The read returned, so the window moves to the next position.
    Read,
    /// The walk had no reads left of its own while the scan still had some. The window keeps
    /// its position and reads nothing more in this scan, but stays open, so later walks still
    /// charge the direct-parent reads it numbers to it.
    WalkCapped,
    /// The read failed or the scan's read budget ran out, which ends the window for this scan.
    Failed,
}

/// Per-scan state shared by every ancestor walk of one discovery scan.
#[derive(Debug)]
struct AncestorScan {
    /// Monotonic time of the scan, used to expire cached resolutions.
    now: Duration,
    /// RPC reads the scan may still make.
    reads_left: usize,
    /// RPC reads the current walk may still make, within `reads_left`.
    walk_reads_left: usize,
    /// Whether a read was refused because `reads_left` ran out, which is counted once.
    budget_exhausted: bool,
    /// Games walked in this scan, mapped to the state of their chain.
    visited: HashMap<Address, ChainState>,
    /// Ancestors read as not game-over in this scan.
    stalled: HashSet<Address>,
    /// Games read as unresolved in this scan, starting with the owned games discovery read.
    unresolved: HashSet<Address>,
    /// Unresolved games the challenger owns, which the scan resolves as owned games wherever it
    /// queues them, whether as a candidate or as an ancestor.
    owned: HashSet<Address>,
    /// Resolves queued in this scan, oldest first.
    resolves: Vec<BondAction>,
    /// Queued games mapped to their parent, when the parent's resolve was queued earlier in
    /// this scan.
    dependencies: HashMap<Address, Address>,
    /// Games directly below a stalled ancestor, in walk order, each listed once.
    fallbacks: Vec<Address>,
    /// The games in `fallbacks`.
    fallback_set: HashSet<Address>,
    /// Games directly below a stalled ancestor, mapped to that ancestor.
    stall_points: HashMap<Address, Address>,
    /// Stalled ancestors seen in this scan, mapped to the reads of newer ancestors past them.
    stall_windows: HashMap<Address, StallWindow>,
}

/// The `resolvedAt` reads one scan makes of the ancestors newer than one stalled ancestor.
///
/// Every walk of a scan that reaches the same stalled ancestor shares one window. The ancestors
/// past the stall are numbered in walk order, skipping the game directly below the stall, which
/// is always read. An owned game's direct parent is numbered too when its cached links reach a
/// stall this scan already confirmed and no read of the window failed or found the scan's
/// budget empty; otherwise it is read outside the window. The window reads
/// up to [`AncestorResolver::MAX_READS_PER_WALK`] consecutive ones, starting where the previous
/// scan stopped, and stops early, still open, when a walk runs out of its own reads, so across
/// scans every ancestor between the stall and the owned games, and every such direct parent, is
/// checked. A direct parent the window skips leaves its owned game's chain stalled for the scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StallWindow {
    /// Position the window starts reading at.
    start: usize,
    /// Positions passed so far in this scan.
    position: usize,
    /// Next position to read.
    next: usize,
    /// Whether a read failed or found the scan's budget empty, which ends the window for this
    /// scan.
    closed: bool,
}

impl StallWindow {
    /// Creates a window that starts reading at position `start`.
    const fn new(start: usize) -> Self {
        Self { start, position: 0, next: start, closed: false }
    }

    /// Passes the next ancestor past the stall and returns whether its resolution is read.
    const fn admit(&mut self) -> bool {
        let position = self.position;
        self.position += 1;
        !self.closed
            && position == self.next
            && self.next - self.start < AncestorResolver::MAX_READS_PER_WALK
    }

    /// Records the outcome of an admitted read (see [`StallWindowRead`]).
    const fn record(&mut self, read: StallWindowRead) {
        match read {
            StallWindowRead::Read => self.next += 1,
            StallWindowRead::WalkCapped => {}
            StallWindowRead::Failed => self.closed = true,
        }
    }

    /// Returns whether no read has failed or found the scan's budget empty in this scan.
    const fn is_open(&self) -> bool {
        !self.closed
    }

    /// Returns the position the next scan starts at: where this one stopped, or the first
    /// position when this scan read up to the last one.
    const fn resume_at(&self) -> usize {
        if self.next < self.position { self.next } else { 0 }
    }
}

impl AncestorScan {
    /// Spends one read from the scan's and the current walk's budget, or returns `None` when
    /// either has none left.
    ///
    /// The first refusal because the scan's budget is spent is counted in
    /// `bond_evaluation_errors_total{error_type="ancestor_budget"}`, once per scan.
    fn take_read(&mut self) -> Option<()> {
        if self.reads_left == 0 && !self.budget_exhausted {
            self.budget_exhausted = true;
            ChallengerMetrics::bond_evaluation_errors_total(
                ChallengerMetrics::EVAL_ERROR_ANCESTOR_BUDGET,
            )
            .increment(1);
        }
        let (reads_left, walk_reads_left) =
            self.reads_left.checked_sub(1).zip(self.walk_reads_left.checked_sub(1))?;
        self.reads_left = reads_left;
        self.walk_reads_left = walk_reads_left;
        Some(())
    }

    /// Returns whether the current walk has no reads left of its own while the scan still has
    /// some, so [`Self::take_read`] refuses only because of the walk's cap.
    const fn walk_capped(&self) -> bool {
        self.walk_reads_left == 0 && self.reads_left > 0
    }

    /// Returns the [`BondAction::Resolve`] for `game`, owned when the scan lists `game` as owned.
    ///
    /// A fallback target is sent as [`Self::fallback_action`] instead.
    fn resolve_action(&self, game: Address) -> BondAction {
        BondAction::Resolve {
            game_address: game,
            owned: self.owned.contains(&game),
            speculative: false,
        }
    }

    /// Queues the resolve of `game`, whose parent is `parent` when known, and records that it
    /// depends on the parent's resolve when that was queued earlier in this scan.
    fn queue_resolve(&mut self, game: Address, parent: Option<Address>) {
        if let Some(parent) = parent
            && self.resolves.iter().any(|action| action.game_address() == parent)
        {
            self.dependencies.insert(game, parent);
        }
        self.resolves.push(self.resolve_action(game));
    }

    /// Returns the speculative [`BondAction::Resolve`] for `game`, the game directly below a
    /// stalled ancestor.
    fn fallback_action(&self, game: Address) -> BondAction {
        BondAction::Resolve {
            game_address: game,
            owned: self.owned.contains(&game),
            speculative: true,
        }
    }
}

/// Resolves the unresolved ancestors of games a bond scan wants to resolve.
///
/// Holds the `AnchorStateRegistry` address and the caches of parent links and resolved games that
/// persist across discovery scans.
#[derive(Debug)]
pub struct AncestorResolver {
    /// `AnchorStateRegistry` address, used as the parent of the first game after the anchor.
    anchor_state_registry: Address,
    /// Parent links read in earlier scans, bounded by [`Self::MAX_CACHED_PARENT_LINKS`].
    parent_links: HashMap<Address, Address>,
    /// Games read as resolved in earlier scans, mapped to the monotonic time their cached
    /// resolution expires. Bounded by [`Self::MAX_CACHED_RESOLVED_GAMES`].
    ///
    /// An expired entry is kept, not removed: it marks a game that was resolved and must be read
    /// again before a walk relies on it. [`Self::walk_links`] follows a cached link without
    /// reading the ancestor's resolution, so it would walk past such a game; with an expired
    /// entry it reads the game and stops there when it is still resolved. [`Self::queue_chain`]
    /// leaves the chain waiting when the read of a direct parent with an expired entry fails,
    /// as it does for a parent whose link was just read. Both test for an expired entry with
    /// `resolved_games.contains_key` once [`Self::cached_resolved`] has ruled out an unexpired
    /// one. [`Self::forget_resolved_ancestors`] expires entries (sets them to [`Duration::ZERO`])
    /// rather than removing them for the same reason. A single entry is removed only when a read
    /// finds the game unresolved; reaching [`Self::MAX_CACHED_RESOLVED_GAMES`] clears the whole
    /// map, expired entries included. A walk then follows cached links past a cleared game
    /// without stopping there, and reads its resolution again when it advances over it from the
    /// oldest end.
    resolved_games: HashMap<Address, Duration>,
    /// Position in a scan's fallback candidates where the next scan starts admitting fallbacks.
    fallback_cursor: usize,
    /// Stalled ancestors seen in the previous scan, mapped to the [`StallWindow`] position the
    /// next scan starts at. Rebuilt every scan from that scan's windows; confirming a stall takes
    /// a `gameOver` read, so it holds at most [`Self::MAX_ANCESTOR_READS_PER_SCAN`] entries.
    stall_cursors: HashMap<Address, usize>,
}

impl AncestorResolver {
    /// Maximum number of `resolve()` transactions submitted by one discovery scan, fallback
    /// resolves included.
    ///
    /// Each resolve is sent sequentially and awaits its receipt, so an uncapped backlog of finished
    /// games would hold the driver step for many confirmations. Ancestors are queued first, so the
    /// cap takes the oldest games and later scans pick up the remainder. Fallback resolves below
    /// stalled ancestors fill the slots the ready resolves leave, each costing a simulation
    /// whether or not it is then sent. When any fallback is pending, ready resolves take at most
    /// one less than the cap, so at least one fallback is simulated in every scan. Unlock and
    /// withdraw actions are not counted.
    pub const MAX_RESOLVES_PER_SCAN: usize = 16;

    /// Maximum number of RPC reads one discovery scan makes while walking ancestors.
    ///
    /// Counts every `parentAddress`, `resolvedAt`, `gameOver`, and `status` read of the walks. A walk that
    /// runs out of reads stops for the scan. Parent links and resolved games stay cached, so a later
    /// scan skips what earlier scans learned and a chain of any length is cleared across scans.
    pub const MAX_ANCESTOR_READS_PER_SCAN: usize = 128;

    /// Maximum number of RPC reads one ancestor walk makes when later walks of the same scan follow.
    ///
    /// Keeps one long chain from spending the whole [`Self::MAX_ANCESTOR_READS_PER_SCAN`] budget,
    /// so later chains still get reads in the same scan. The last walk of a scan may use whatever
    /// budget remains. A walk that reaches this cap stops for the scan as if the scan budget ran
    /// out; its cached parent links let it go further in the next scan. The owned game's direct
    /// parent's `resolvedAt` is read before the older ancestors, so they cannot spend its read.
    ///
    /// It also caps the `resolvedAt` reads of the ancestors newer than one stalled ancestor,
    /// across every walk of a scan that reaches it (see `StallWindow`), including the direct
    /// parents of owned games whose cached links reach that stall, so owned games on one long
    /// stalled chain do not spend the scan's budget before later chains.
    pub const MAX_READS_PER_WALK: usize = 32;

    /// Maximum number of cached parent links.
    ///
    /// A game's parent never changes, so cached links never go stale. When the cache is full it is
    /// cleared, which only costs the reads to learn the links again.
    pub const MAX_CACHED_PARENT_LINKS: usize = 65_536;

    /// Maximum number of cached resolved games.
    ///
    /// Entries expire after [`Self::RESOLVED_GAME_TTL`]. When the cache is full it is cleared, which
    /// only costs the reads to learn the games again.
    pub const MAX_CACHED_RESOLVED_GAMES: usize = 65_536;

    /// How long a game read as resolved is trusted without reading it again.
    ///
    /// `resolvedAt` is read from the latest L1 state, so an L1 reorg can undo a resolution that
    /// was already cached. Two hours is well past any L1 reorg depth.
    pub const RESOLVED_GAME_TTL: Duration = Duration::from_secs(2 * 60 * 60);

    /// Creates a resolver with empty caches for the chain anchored at `anchor_state_registry`.
    pub fn new(anchor_state_registry: Address) -> Self {
        Self {
            anchor_state_registry,
            parent_links: HashMap::new(),
            resolved_games: HashMap::new(),
            fallback_cursor: 0,
            stall_cursors: HashMap::new(),
        }
    }

    /// Records that `game`'s parent is `parent`, as if a previous scan had read it.
    ///
    /// A game's parent never changes, so a recorded link is never stale. Respects the
    /// [`Self::MAX_CACHED_PARENT_LINKS`] bound.
    pub(crate) fn record_parent_link(&mut self, game: Address, parent: Address) {
        if self.parent_links.len() >= Self::MAX_CACHED_PARENT_LINKS {
            debug!("parent link cache full, clearing it");
            self.parent_links.clear();
        }
        self.parent_links.insert(game, parent);
    }

    /// Marks the cached resolutions of `game`'s ancestors as expired, from its parent down to the
    /// first ancestor that is not cached as resolved.
    ///
    /// Called when a resolve of `game` fails: the failure may mean an L1 reorg undid a cached
    /// ancestor resolution. The entries are expired rather than removed, so the next walk
    /// through these ancestors reads their resolution again (see the `resolved_games` field).
    pub(crate) fn forget_resolved_ancestors(&mut self, game: Address) {
        let mut current = game;
        while let Some(parent) = self.parent_links.get(&current).copied() {
            match self.resolved_games.get_mut(&parent) {
                Some(expires_at) if !expires_at.is_zero() => *expires_at = Duration::ZERO,
                _ => break,
            }
            current = parent;
        }
    }

    /// Returns whether `game` is cached as resolved and the entry has not expired at `now`.
    fn cached_resolved(&self, game: Address, now: Duration) -> bool {
        self.resolved_games.get(&game).is_some_and(|expires_at| now < *expires_at)
    }

    /// Returns `actions` with resolves first, each preceded by resolves for its unresolved
    /// ancestors, oldest first, and the dependency of each queued resolve on the resolve queued
    /// for its parent in this scan.
    ///
    /// `resolve()` reverts while the parent game is unresolved, unless the parent is blacklisted
    /// or retired, so an unresolved parent with another bond recipient would otherwise keep every
    /// descendant unresolved. Ancestors that are not owned are queued as a [`BondAction::Resolve`]
    /// that is not owned: they are only resolved here, and their bonds are never unlocked or
    /// claimed.
    ///
    /// `owned` holds the unresolved games discovery found the challenger owns, game-over or not,
    /// so an owned ancestor queued by a walk is resolved as an owned [`BondAction::Resolve`] and
    /// records a finality sample. The games of `actions`' resolves are owned whether or not `owned` lists
    /// them.
    ///
    /// `now` is the scan's monotonic time; cached resolutions older than
    /// [`Self::RESOLVED_GAME_TTL`] are read again.
    ///
    /// Each walk first follows parent links toward the root, which only costs reads for links not
    /// cached yet, then reads ancestor state from the oldest end. Every game-over ancestor is
    /// queued until a stalled one (unresolved and not game-over), a read fails, the scan's read
    /// budget or the walk's [`Self::MAX_READS_PER_WALK`] cap runs out, or
    /// [`Self::MAX_RESOLVES_PER_SCAN`] is reached; the rest of the chain waits for later scans. An
    /// owned game is queued once its whole chain is queued or resolved.
    ///
    /// An unresolved ancestor that is not game-over stalls the chain, unless its parent is
    /// resolved and counts as `CHALLENGER_WINS`, by its stored status or because it is blacklisted
    /// or retired: the ancestor then resolves as `CHALLENGER_WINS` without being game-over, so it
    /// is queued and the walk continues as ready. The parent's `status` is read only in that
    /// case, and its blacklisted or retired state is checked by simulating the ancestor's
    /// `resolve()` only when the stored status is not `CHALLENGER_WINS`.
    ///
    /// Past a stalled ancestor the walk keeps reading the `resolvedAt` of newer ancestors: a
    /// resolved one clears the stall, and queuing continues from it. Those reads come from one
    /// [`StallWindow`] per stalled ancestor, shared by every walk of the scan that reaches it and
    /// capped at [`Self::MAX_READS_PER_WALK`]; the next scan resumes where it stopped, so every
    /// ancestor past the stall is checked across scans. The game directly below the stall is
    /// read outside the window, and so is the owned game's direct parent unless its cached links
    /// reach a stall already confirmed in this scan. A chain that stays stalled
    /// gets one fallback resolve (a speculative [`BondAction::Resolve`]) for the game directly below its
    /// stalled ancestor, which succeeds when that ancestor is blacklisted or retired. Its
    /// `resolve()` is simulated before sending; a simulation that reverts with
    /// `ParentGameNotResolved()`, or returns `IN_PROGRESS` without resolving, sends nothing, is
    /// counted in
    /// `resolve_tx_outcome_total{status="fallback_rejected"}`, and is logged at debug level. One
    /// that reverts with `ClaimAlreadyResolved()`, because another actor resolved the game first,
    /// sends nothing and counts as `already_resolved`. Any other simulation failure, and any
    /// failure to send an accepted fallback, counts as `error`.
    /// The stall is kept when the read budget runs out or a read fails later in the walk. The
    /// resolution of the owned game's direct parent is read before the older ancestors, because
    /// a resolved parent makes the chain ready whatever lies below, and the older ancestors are
    /// then not walked.
    /// Fallbacks are deduplicated and sent after the ready resolves, in the slots of
    /// [`Self::MAX_RESOLVES_PER_SCAN`] those leave, with the admitted ones rotating across scans.
    /// When fallbacks are pending and the ready resolves fill the cap, the last ready resolve
    /// queued is dropped for this scan, so one fallback is always admitted. A chain whose state is unknown because no stalled ancestor was confirmed (a read
    /// failed or the read budget ran out) gets no resolve this scan, not even the owned game's
    /// own, and waits for a later scan, unless the walk then reads a newer ancestor as resolved:
    /// the resolution of each newer ancestor is still read, until a read fails or is refused,
    /// and queuing continues from a resolved one. Each failed read is counted in
    /// `bond_evaluation_errors_total{error_type="ancestor_read"}`, and the scan's budget running
    /// out, once per scan, in `error_type="ancestor_budget"`.
    ///
    /// The dependencies map a queued game to its parent, when that parent's resolve is queued
    /// earlier in the same scan. Each is recorded as the game is queued, from the walked chain,
    /// so it does not depend on the parent-link cache keeping the link. A descendant's
    /// `resolve()` reverts unless that parent resolved, so the caller sends it only after
    /// confirming the parent's resolution.
    pub(crate) async fn with_ancestor_resolves(
        &mut self,
        actions: Vec<BondAction>,
        mut owned: HashSet<Address>,
        unattempted_fallbacks: &[Address],
        now: Duration,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> (Vec<BondAction>, HashMap<Address, Address>) {
        let (resolves, others): (Vec<_>, Vec<_>) = actions.into_iter().partition(|action| {
            matches!(action, BondAction::Resolve { owned: true, speculative: false, .. })
        });
        owned.extend(resolves.iter().map(|action| action.game_address()));
        let mut scan = AncestorScan {
            now,
            reads_left: Self::MAX_ANCESTOR_READS_PER_SCAN,
            walk_reads_left: Self::MAX_ANCESTOR_READS_PER_SCAN,
            budget_exhausted: false,
            visited: HashMap::new(),
            // Discovery read the owned games as unresolved in this scan.
            unresolved: owned.clone(),
            owned,
            stalled: HashSet::new(),
            resolves: Vec::new(),
            dependencies: HashMap::new(),
            fallbacks: Vec::new(),
            fallback_set: HashSet::new(),
            stall_points: HashMap::new(),
            stall_windows: HashMap::new(),
        };

        let resolve_count = resolves.len();
        for (index, action) in resolves.into_iter().enumerate() {
            let game_address = action.game_address();
            let state = match scan.visited.get(&game_address) {
                Some(state) => *state,
                None => {
                    scan.walk_reads_left = if index + 1 < resolve_count {
                        Self::MAX_READS_PER_WALK
                    } else {
                        Self::MAX_ANCESTOR_READS_PER_SCAN
                    };
                    self.queue_chain(game_address, &mut scan, verifier_client).await
                }
            };
            if let ChainState::Stalled(target) = state
                && scan.fallback_set.insert(target)
            {
                scan.fallbacks.push(target);
            }
        }

        self.stall_cursors = scan
            .stall_windows
            .iter()
            .map(|(stalled, window)| (*stalled, window.resume_at()))
            .collect();

        let mut ordered = std::mem::take(&mut scan.resolves);
        // Keep one slot for a fallback, so ready resolves that fill the cap in every scan cannot
        // keep every fallback out. The last ready resolve queued has no queued descendant, so
        // dropping it leaves every recorded dependency queued; its chain is read again next scan.
        if !scan.fallbacks.is_empty()
            && ordered.len() >= Self::MAX_RESOLVES_PER_SCAN
            && let Some(dropped) = ordered.pop()
        {
            scan.dependencies.remove(&dropped.game_address());
        }
        let fallback_slots = Self::MAX_RESOLVES_PER_SCAN.saturating_sub(ordered.len());
        ordered.extend(
            self.admit_fallbacks(&scan.fallbacks, unattempted_fallbacks, fallback_slots)
                .into_iter()
                .map(|target| scan.fallback_action(target)),
        );
        ordered.extend(others);
        (ordered, scan.dependencies)
    }

    /// Returns up to `slots` of `candidates`: first retaining any `unattempted` fallbacks from the
    /// previous scan that still appear in `candidates` (in their queue order, without advancing
    /// `fallback_cursor`), then rotating `fallback_cursor` across `candidates` (skipping retained
    /// entries) for the remaining slots. If surviving `unattempted` entries exceed `slots`, resets
    /// `fallback_cursor` to the first dropped entry so the next scan resumes there.
    fn admit_fallbacks(
        &mut self,
        candidates: &[Address],
        unattempted: &[Address],
        slots: usize,
    ) -> Vec<Address> {
        if candidates.is_empty() || slots == 0 {
            return Vec::new();
        }
        let candidate_set: HashSet<Address> = candidates.iter().copied().collect();
        let mut admitted = Vec::with_capacity(candidates.len().min(slots));
        let mut admitted_set = HashSet::with_capacity(candidates.len().min(slots));

        for &target in unattempted {
            if !candidate_set.contains(&target) || admitted_set.contains(&target) {
                continue;
            }
            if admitted.len() == slots {
                self.fallback_cursor = candidates
                    .iter()
                    .position(|&candidate| candidate == target)
                    .expect("target checked in candidate_set");
                return admitted;
            }
            admitted_set.insert(target);
            admitted.push(target);
        }
        if admitted.len() == slots {
            return admitted;
        }

        let len = candidates.len();
        let start = self.fallback_cursor % len;
        let mut last_admitted_offset = None;
        for offset in 0..len {
            if admitted.len() == slots {
                break;
            }
            let target = candidates[(start + offset) % len];
            if admitted_set.insert(target) {
                admitted.push(target);
                last_admitted_offset = Some(offset);
            }
        }
        if let Some(offset) = last_admitted_offset {
            self.fallback_cursor = (start + offset + 1) % len;
        }
        admitted
    }

    /// Queues the resolves of `game_address` and its unresolved ancestors, oldest first, as far
    /// as this scan can, and returns the state of its chain. A chain stopped by
    /// [`Self::MAX_RESOLVES_PER_SCAN`] is deferred, not stalled. Records the state of every walked
    /// game in `scan`.
    ///
    /// The direct parent's `resolvedAt` is read before any older parent link is followed, from
    /// the same walk and scan budget, once the game's own link is known (cached or just read).
    /// The parent can resolve on its own, for example because its own parent is blacklisted,
    /// and a resolved parent makes the chain ready whatever the older ancestors are, so they are
    /// not walked. Reading it first means older links that cannot be read, or a budget spent on
    /// older ancestors, cannot keep the parent unread, so the same older ancestors are not
    /// rechecked in every scan. When that read fails or is refused, a parent whose link was
    /// just read or whose cached resolution expired leaves the chain waiting; otherwise the
    /// older ancestors are still walked, and a chain they leave ready waits.
    ///
    /// Past a stalled ancestor, the ancestors other than the game directly below it and the
    /// direct parent are read only when the stall's [`StallWindow`] admits them. The direct
    /// parent is read from that window too when its cached links reach a stall already confirmed
    /// in this scan (see [`Self::known_stall`]); when the window does not admit it, it is
    /// treated as a refused read.
    async fn queue_chain(
        &mut self,
        game_address: Address,
        scan: &mut AncestorScan,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> ChainState {
        let link_cached = self.parent_links.contains_key(&game_address);
        let Some(direct_parent) = self.parent_link(game_address, scan, verifier_client).await
        else {
            scan.visited.insert(game_address, ChainState::Waiting);
            return ChainState::Waiting;
        };
        // A new link, or an expired cached resolution, is a parent whose state the walk would
        // have had to read before going further. An unexpired entry skips the parent read, so a
        // present entry here is an expired one (see the `resolved_games` field).
        let unknown_parent = (!link_cached || self.resolved_games.contains_key(&direct_parent))
            && !scan.visited.contains_key(&direct_parent);
        let parent_read = if !self.walk_reads_parent(direct_parent, scan) {
            ParentRead::Skipped
        } else if let Some(stalled) = self.known_stall(direct_parent, scan) {
            ParentRead::from_read(
                self.read_in_stall_window(direct_parent, stalled, scan, verifier_client).await,
            )
        } else {
            ParentRead::from_read(self.is_resolved(direct_parent, scan, verifier_client).await)
        };
        if parent_read == ParentRead::Unavailable && unknown_parent {
            scan.visited.insert(game_address, ChainState::Waiting);
            return ChainState::Waiting;
        }
        if parent_read == ParentRead::Resolved {
            scan.visited.insert(direct_parent, ChainState::Ready);
            let state = if scan.resolves.len() < Self::MAX_RESOLVES_PER_SCAN {
                scan.queue_resolve(game_address, Some(direct_parent));
                ChainState::Ready
            } else {
                ChainState::Deferred
            };
            scan.visited.insert(game_address, state);
            return state;
        }
        let (chain, stop, mut state) = self
            .walk_links(game_address, parent_read != ParentRead::Skipped, scan, verifier_client)
            .await;
        // Whether a waiting chain still reads the resolution of newer ancestors; the first
        // read that fails or is refused stops it.
        let mut recheck = true;
        for (index, ancestor) in chain.iter().enumerate() {
            let child = chain.get(index + 1).copied().unwrap_or(game_address);
            let parent = index.checked_sub(1).and_then(|older| chain.get(older).copied()).or(stop);
            let is_parent = index + 1 == chain.len();
            state = match state {
                ChainState::Stalled(target) if !is_parent && *ancestor != target => {
                    self.read_past_stall(*ancestor, target, scan, verifier_client).await
                }
                // A newer ancestor that resolved makes the chain ready whatever made the older
                // part wait, so the wait does not depend on a read the chain no longer needs.
                // The direct parent was read before the walk.
                ChainState::Waiting if !is_parent && recheck => {
                    match self.is_resolved(*ancestor, scan, verifier_client).await {
                        Some(true) => ChainState::Ready,
                        Some(false) => ChainState::Waiting,
                        None => {
                            recheck = false;
                            ChainState::Waiting
                        }
                    }
                }
                // The parent's read failed or was refused: a ready chain waits, and any other
                // state is kept.
                ChainState::Ready if is_parent && parent_read == ParentRead::Unavailable => {
                    ChainState::Waiting
                }
                _ if is_parent && parent_read == ParentRead::Unavailable => state,
                _ => {
                    self.advance_ancestor(*ancestor, parent, child, state, scan, verifier_client)
                        .await
                }
            };
            scan.visited.insert(*ancestor, state);
        }
        if state == ChainState::Ready {
            if scan.resolves.len() < Self::MAX_RESOLVES_PER_SCAN {
                scan.queue_resolve(game_address, chain.last().copied().or(stop));
            } else {
                state = ChainState::Deferred;
            }
        }
        scan.visited.insert(game_address, state);
        state
    }

    /// Returns whether the walk from an owned game reads its direct parent `parent`: the parent
    /// is neither the root nor cached as resolved, and no earlier walk of this scan queued it
    /// or deferred its chain. Those cases end the walk at `parent` without reading it.
    fn walk_reads_parent(&self, parent: Address, scan: &AncestorScan) -> bool {
        !(parent.is_zero()
            || parent == self.anchor_state_registry
            || self.cached_resolved(parent, scan.now)
            || matches!(scan.visited.get(&parent), Some(ChainState::Ready | ChainState::Deferred)))
    }

    /// Returns the stalled ancestor whose [`StallWindow`] pays for reading `parent`, an owned
    /// game's direct parent: the stall this scan already confirmed for the first walked game that
    /// `parent`'s cached links reach. Returns `None` when the links reach the root, a game cached
    /// as resolved, an uncached link, or a walked game whose chain is not stalled, when `parent`
    /// is the game directly below that stall, which is read outside the window, when `parent`
    /// itself was walked earlier in this scan, whose window position is then already passed, and
    /// when a read of the window failed or found the scan's budget empty in this scan. A window closed that
    /// way would otherwise keep a resolved parent unread for the scan. A window that stopped
    /// because a walk ran out of its own reads stays open, so the direct parents it numbers
    /// keep being charged to it rather than to the scan's budget, and the next scan resumes
    /// reading them where it stopped.
    ///
    /// Follows cached links only, so it makes no reads.
    fn known_stall(&self, parent: Address, scan: &AncestorScan) -> Option<Address> {
        let mut game = parent;
        loop {
            if let Some(state) = scan.visited.get(&game) {
                return match state {
                    // An earlier walk of this scan passed `parent` without reading it, so the
                    // window would not admit it again.
                    ChainState::Stalled(target) if *target != parent && game != parent => {
                        scan.stall_points.get(target).copied().filter(|stalled| {
                            scan.stall_windows.get(stalled).is_some_and(StallWindow::is_open)
                        })
                    }
                    _ => None,
                };
            }
            if self.cached_resolved(game, scan.now) {
                return None;
            }
            game = self.parent_links.get(&game).copied()?;
        }
    }

    /// Follows parent links from `game_address` toward the root and returns the ancestors passed,
    /// oldest first, the game the walk stopped at (the parent of the oldest one passed, or `None`
    /// when a link read failed), and the chain state of that game: the root or a resolved
    /// game (ready), or a game handled earlier in this scan. A handled game that is neither ready
    /// nor deferred and whose resolution this scan has not read, such as one an earlier capped
    /// walk recorded without reading, costs a read of its resolution, and is ready when that
    /// read finds it resolved. A walk that cannot continue because
    /// a read failed or the read budget ran out is waiting: its chain state is unknown, so the
    /// chain gets no resolve this scan. Failed reads are counted in
    /// `bond_evaluation_errors_total{error_type="ancestor_read"}`, and an exhausted scan budget
    /// in `error_type="ancestor_budget"`.
    ///
    /// A cached link costs nothing. An uncached link costs a read, plus a read of the new
    /// ancestor's resolution so the walk ends at the first resolved ancestor. A cached link to an
    /// ancestor whose cached resolution expired also costs a read of that resolution.
    /// `parent_checked` means the caller already read the resolution of `game_address`'s direct
    /// parent in this scan, so the walk does not read it again.
    async fn walk_links(
        &mut self,
        game_address: Address,
        parent_checked: bool,
        scan: &mut AncestorScan,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> (Vec<Address>, Option<Address>, ChainState) {
        let mut chain = Vec::new();
        let mut game = game_address;
        let mut stop;
        let state = loop {
            let cached = self.parent_links.contains_key(&game);
            let unread = !(parent_checked && game == game_address);
            let Some(parent) = self.parent_link(game, scan, verifier_client).await else {
                stop = None;
                break ChainState::Waiting;
            };
            stop = Some(parent);
            // The first game after the anchor has the `AnchorStateRegistry` as its parent.
            if parent.is_zero()
                || parent == self.anchor_state_registry
                || self.cached_resolved(parent, scan.now)
            {
                break ChainState::Ready;
            }
            if let Some(handled) = scan.visited.get(&parent).copied() {
                // A capped walk records ancestors whose resolution it never read. A resolved
                // one makes this chain ready whatever lies below it.
                if unread
                    && !matches!(handled, ChainState::Ready | ChainState::Deferred)
                    && !scan.unresolved.contains(&parent)
                    && self.is_resolved(parent, scan, verifier_client).await == Some(true)
                {
                    scan.visited.insert(parent, ChainState::Ready);
                    break ChainState::Ready;
                }
                // The game directly below a stalled game is the one that can resolve.
                break if scan.stalled.contains(&parent) {
                    self.record_stall(scan, game, parent);
                    ChainState::Stalled(game)
                } else {
                    handled
                };
            }
            // An expired cached resolution may have been undone by an L1 reorg; read it again.
            // `cached_resolved` above ruled out an unexpired entry, so a present entry is an
            // expired one (see the `resolved_games` field).
            if unread && (!cached || self.resolved_games.contains_key(&parent)) {
                match self.is_resolved(parent, scan, verifier_client).await {
                    Some(true) => break ChainState::Ready,
                    Some(false) => {}
                    None => break ChainState::Waiting,
                }
            }
            chain.push(parent);
            game = parent;
        };
        chain.reverse();
        (chain, stop, state)
    }

    /// Returns the chain state after `ancestor`, whose parent is `parent` when known and whose
    /// child on the walked chain is `child`.
    ///
    /// A resolved ancestor clears any stall. An unresolved game-over one is queued while the
    /// chain is ready, and so is an unresolved one that is not game-over when its parent resolved
    /// as `CHALLENGER_WINS`: `resolve()` then resolves it without a game-over check. Below a
    /// stalled ancestor only its resolution is read, which costs one read per ancestor, and a
    /// read that fails or exceeds the budget keeps the stall. A stall is confirmed only once the
    /// parent check reads cleanly: when it cannot tell whether the parent lost, the chain waits.
    async fn advance_ancestor(
        &mut self,
        ancestor: Address,
        parent: Option<Address>,
        child: Address,
        state: ChainState,
        scan: &mut AncestorScan,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> ChainState {
        if matches!(state, ChainState::Deferred | ChainState::Waiting) {
            return state;
        }
        let stalled = matches!(state, ChainState::Stalled(_));
        match self.is_resolved(ancestor, scan, verifier_client).await {
            Some(true) => return ChainState::Ready,
            Some(false) => {}
            // A confirmed stall point is kept when the rest of the walk cannot be read.
            None if stalled => return state,
            None => return ChainState::Waiting,
        }
        // Below a stalled ancestor only a resolved ancestor matters, so skip the `gameOver` read.
        if stalled {
            return state;
        }
        if scan.resolves.len() >= Self::MAX_RESOLVES_PER_SCAN {
            return ChainState::Deferred;
        }
        if scan.take_read().is_none() {
            return ChainState::Waiting;
        }
        match verifier_client.game_over(ancestor).await {
            Ok(true) => {
                if state == ChainState::Ready {
                    scan.queue_resolve(ancestor, parent);
                }
                state
            }
            Ok(false) => {
                if state == ChainState::Ready {
                    match self.parent_lost(ancestor, parent, scan, verifier_client).await {
                        ParentLoss::Lost => {
                            scan.queue_resolve(ancestor, parent);
                            return state;
                        }
                        // The stall is not confirmed, so the chain's state is unknown.
                        ParentLoss::Unknown => return ChainState::Waiting,
                        ParentLoss::NotLost => {}
                    }
                }
                debug!(game = %ancestor, "ancestor game not over, deferring descendant resolve");
                scan.stalled.insert(ancestor);
                self.record_stall(scan, child, ancestor);
                ChainState::Stalled(child)
            }
            Err(e) => {
                debug!(game = %ancestor, error = %e, "failed to read ancestor gameOver");
                Self::record_ancestor_read_error();
                ChainState::Waiting
            }
        }
    }

    /// Returns the chain state after `ancestor`, a game newer than the stalled ancestor directly
    /// above `target` and neither `target` nor the owned game's direct parent.
    ///
    /// Reads `ancestor`'s resolution only when the stall's [`StallWindow`] admits it. A resolved
    /// ancestor clears the stall; anything else keeps it.
    async fn read_past_stall(
        &mut self,
        ancestor: Address,
        target: Address,
        scan: &mut AncestorScan,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> ChainState {
        let stalled_state = ChainState::Stalled(target);
        let Some(stalled) = scan.stall_points.get(&target).copied() else {
            return stalled_state;
        };
        if self.read_in_stall_window(ancestor, stalled, scan, verifier_client).await == Some(true) {
            ChainState::Ready
        } else {
            stalled_state
        }
    }

    /// Returns whether `game` is resolved, reading it as the next position of the
    /// [`StallWindow`] of the stalled ancestor `stalled`. Returns `None` when the window does not
    /// admit it, the read fails, or the read budget ran out.
    async fn read_in_stall_window(
        &mut self,
        game: Address,
        stalled: Address,
        scan: &mut AncestorScan,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> Option<bool> {
        if !scan.stall_windows.get_mut(&stalled).is_some_and(StallWindow::admit) {
            return None;
        }
        // With no walk reads left, a `None` below means the read was never attempted.
        let walk_capped = scan.walk_capped();
        let resolved = self.is_resolved(game, scan, verifier_client).await;
        let read = match resolved {
            Some(_) => StallWindowRead::Read,
            None if walk_capped => StallWindowRead::WalkCapped,
            None => StallWindowRead::Failed,
        };
        if let Some(window) = scan.stall_windows.get_mut(&stalled) {
            window.record(read);
        }
        resolved
    }

    /// Records that `target` is the game directly below the stalled ancestor `stalled`, and opens
    /// the stall's [`StallWindow`] where the previous scan left it.
    fn record_stall(&self, scan: &mut AncestorScan, target: Address, stalled: Address) {
        scan.stall_points.insert(target, stalled);
        scan.stall_windows.entry(stalled).or_insert_with(|| {
            StallWindow::new(self.stall_cursors.get(&stalled).copied().unwrap_or(0))
        });
    }

    /// Returns whether `game_address`'s parent, `parent` when known, is resolved and makes the
    /// game resolve as `CHALLENGER_WINS` whether or not it is game-over.
    ///
    /// The contract treats a blacklisted or retired parent as `CHALLENGER_WINS` whatever status it
    /// stored, so a parent whose stored status is not `CHALLENGER_WINS` is checked by simulating
    /// the game's own `resolve()`: only a simulation that returns `CHALLENGER_WINS` counts. It
    /// succeeds that way only for such a parent, because the game is not game-over; a successful
    /// simulation that returns `IN_PROGRESS` means `resolve()` would clear a nullified proof and
    /// return without resolving the game. Reads the parent's status only when the parent is cached as resolved, so the
    /// walks that do not reach this case make no extra reads. Each read counts against the scan's
    /// budget. Returns [`ParentLoss::NotLost`] when the parent is unknown or not resolved, and
    /// [`ParentLoss::Unknown`] when the read budget ran out or a read fails; a failed read is
    /// counted in `bond_evaluation_errors_total{error_type="ancestor_read"}`. A simulation that
    /// reverts is the expected answer, not a failed read.
    async fn parent_lost(
        &self,
        game_address: Address,
        parent: Option<Address>,
        scan: &mut AncestorScan,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> ParentLoss {
        let Some(parent) = parent.filter(|parent| self.cached_resolved(*parent, scan.now)) else {
            return ParentLoss::NotLost;
        };
        if scan.take_read().is_none() {
            return ParentLoss::Unknown;
        }
        match verifier_client.status(parent).await {
            Ok(GameStatus::ChallengerWins) => return ParentLoss::Lost,
            Ok(_) => {}
            Err(e) => {
                debug!(game = %parent, error = %e, "failed to read ancestor status");
                Self::record_ancestor_read_error();
                return ParentLoss::Unknown;
            }
        }
        if scan.take_read().is_none() {
            return ParentLoss::Unknown;
        }
        match verifier_client.simulate_resolve(game_address).await {
            Ok(GameStatus::ChallengerWins) => ParentLoss::Lost,
            Ok(_) => ParentLoss::NotLost,
            Err(e) if e.is_execution_revert() => ParentLoss::NotLost,
            Err(e) => {
                debug!(game = %game_address, error = %e, "failed to simulate ancestor resolve");
                Self::record_ancestor_read_error();
                ParentLoss::Unknown
            }
        }
    }

    /// Counts a failed ancestor-walk read in `bond_evaluation_errors_total`.
    fn record_ancestor_read_error() {
        ChallengerMetrics::bond_evaluation_errors_total(
            ChallengerMetrics::EVAL_ERROR_ANCESTOR_READ,
        )
        .increment(1);
    }

    /// Returns `game_address`'s parent from the cache, or reads and caches it. Returns `None` when
    /// the read fails or the scan's read budget ran out.
    async fn parent_link(
        &mut self,
        game_address: Address,
        scan: &mut AncestorScan,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> Option<Address> {
        if let Some(parent) = self.parent_links.get(&game_address) {
            return Some(*parent);
        }
        scan.take_read()?;
        let parent = verifier_client
            .parent_address(game_address)
            .await
            .inspect_err(|e| {
                debug!(game = %game_address, error = %e, "failed to read parent game");
                Self::record_ancestor_read_error();
            })
            .ok()?;
        self.record_parent_link(game_address, parent);
        Some(parent)
    }

    /// Returns whether `game_address` is resolved, or `None` when a read fails or the scan's read
    /// budget ran out. A resolved game stays in the cache until [`Self::RESOLVED_GAME_TTL`] passes
    /// or [`Self::forget_resolved_ancestors`] expires it; an unresolved one is remembered for this
    /// scan only.
    async fn is_resolved(
        &mut self,
        game_address: Address,
        scan: &mut AncestorScan,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> Option<bool> {
        if self.cached_resolved(game_address, scan.now) {
            return Some(true);
        }
        if scan.unresolved.contains(&game_address) {
            return Some(false);
        }
        scan.take_read()?;
        let resolved_at = verifier_client
            .resolved_at(game_address)
            .await
            .inspect_err(|e| {
                debug!(game = %game_address, error = %e, "failed to read ancestor resolution");
                Self::record_ancestor_read_error();
            })
            .ok()?;
        if resolved_at == 0 {
            self.resolved_games.remove(&game_address);
            scan.unresolved.insert(game_address);
            return Some(false);
        }
        if self.resolved_games.len() >= Self::MAX_CACHED_RESOLVED_GAMES {
            debug!("resolved game cache full, clearing it");
            self.resolved_games.clear();
        }
        self.resolved_games.insert(game_address, scan.now.saturating_add(Self::RESOLVED_GAME_TTL));
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u8) -> Address {
        Address::with_last_byte(n)
    }

    #[test]
    fn admit_fallbacks_retains_non_suffix_unattempted_without_dropping() {
        let mut resolver = AncestorResolver::new(Address::repeat_byte(0xAA));
        let (f0, f1, f2, f3) = (addr(0), addr(1), addr(2), addr(3));

        // Scan 1: admits [F1, F2], attempts F1, leaves [F2].
        assert_eq!(resolver.admit_fallbacks(&[f1, f2, f3], &[], 2), vec![f1, f2]);
        // Scan 2: F0 appears at index 0; F2 is unattempted -> retains F2 and rotates to F3.
        assert_eq!(resolver.admit_fallbacks(&[f0, f1, f2, f3], &[f2], 2), vec![f2, f3]);
        // Scan 3: F2 was attempted, leaving F3 unattempted -> retains F3 and rotates to F0.
        assert_eq!(resolver.admit_fallbacks(&[f0, f1, f2, f3], &[f3], 2), vec![f3, f0]);
        // Scan 4: F3 was attempted, leaving F0 unattempted -> retains F0 and rotates to F1.
        assert_eq!(resolver.admit_fallbacks(&[f0, f1, f2, f3], &[f0], 2), vec![f0, f1]);
    }

    #[test]
    fn admit_fallbacks_retains_unattempted_across_wrap_and_candidate_len_changes() {
        let (f0, f1, f2, f3) = (addr(0), addr(1), addr(2), addr(3));

        // Shrinking candidate list after wrap-around: Scan 2 wraps [F2, F0], attempts F2, F2 resolves.
        let mut shrinking = AncestorResolver::new(Address::repeat_byte(0xAA));
        assert_eq!(shrinking.admit_fallbacks(&[f0, f1, f2], &[], 2), vec![f0, f1]);
        assert_eq!(shrinking.admit_fallbacks(&[f0, f1, f2], &[], 2), vec![f2, f0]);
        assert_eq!(shrinking.admit_fallbacks(&[f0, f1], &[f0], 1), vec![f0]);

        // Growing candidate list after wrap-around: Scan 2 wraps [F2, F0], attempts F2, F3 joins.
        let mut growing = AncestorResolver::new(Address::repeat_byte(0xAA));
        assert_eq!(growing.admit_fallbacks(&[f0, f1, f2], &[], 2), vec![f0, f1]);
        assert_eq!(growing.admit_fallbacks(&[f0, f1, f2], &[], 2), vec![f2, f0]);
        assert_eq!(growing.admit_fallbacks(&[f0, f1, f2, f3], &[f0], 1), vec![f0]);
    }

    #[test]
    fn admit_fallbacks_resumes_at_first_overflowed_unattempted_when_slots_shrink() {
        let mut resolver = AncestorResolver::new(Address::repeat_byte(0xAA));
        let (f1, f2, f3, f4) = (addr(1), addr(2), addr(3), addr(4));
        let candidates = [f1, f2, f3, f4];

        // Scan 1: admits [F1, F2] and moves cursor to F3.
        assert_eq!(resolver.admit_fallbacks(&candidates, &[], 2), vec![f1, f2]);
        // Scan 2: slots shrinks to 1 while both [F1, F2] are unattempted -> keeps F1 and sets
        // cursor back to F2 so F2 runs on the next scan rather than waiting a full rotation.
        assert_eq!(resolver.admit_fallbacks(&candidates, &[f1, f2], 1), vec![f1]);
        // Scan 3: F1 was attempted -> cursor resumes at F2, then F3 on Scan 4.
        assert_eq!(resolver.admit_fallbacks(&candidates, &[], 1), vec![f2]);
        assert_eq!(resolver.admit_fallbacks(&candidates, &[], 1), vec![f3]);
    }
}
