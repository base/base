//! Per-build budget for validity-pool work that is not charged to block space.
//!
//! A build shares one [`ValidityBudget`] between its selection loop and the
//! merged best-transaction iterator it drives, so nested validity work stops at
//! a step or wall-clock bound instead of blocking standard transactions behind
//! it. Commit wakes and predicate-index state scans keep running after selection
//! exhaustion, bounded by the key/mask and root caps plus a soft cumulative per-build
//! wake-work allowance and a descendant cap. A wake-cap overflow cuts that wake short
//! without exhausting selection for other candidates. All numeric caps are unbenchmarked
//! engineering defaults.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Unbenchmarked cap on candidate pops inside one build's validity iterator.
pub const MAX_CANDIDATE_POPS: u32 = 65_536;

/// Unbenchmarked cap on invalid-lane skips and deferred validity heads scanned
/// inside one build's merged iterator.
pub const MAX_INNER_VALIDITY_SCANS: u32 = 65_536;

/// Unbenchmarked cap on watched account/slot/mask buckets inspected by one build's
/// validity wakeups.
pub const MAX_KEYS_AND_MASKS_SCANNED: u32 = 65_536;

/// Unbenchmarked cap on validity roots woken inside one build.
pub const MAX_ROOTS_WOKEN: u32 = 4_096;

/// Unbenchmarked cap on validity transactions parked into a build's predicate
/// index (and therefore rescanned after commits).
pub const MAX_NEW_PARKS_PER_BUILD: u32 = 2_048;

/// Default wall-clock ceiling for a build that did not configure one, or for a
/// validity iterator created outside a build.
pub const DEFAULT_VALIDITY_BUDGET_CUTOFF: Duration = Duration::from_millis(10);

/// Longest a validity-pool lock wait may take, also capped at a fifth of the
/// build's validity cutoff.
pub const LOCK_ACQUIRE_CAP: Duration = Duration::from_millis(2);

/// Soft accounting threshold for wall-clock work commit wakes may charge in one
/// build, including lock waits, empty dormancy scans, and lane reconstruction.
/// A wake already running may cross it before completing; later wakes do not start.
pub const MAX_WAKE_WORK: Duration = Duration::from_millis(10);

/// Maximum lane descendants commit wakes may reconstruct in one build.
pub const MAX_WAKE_DESCENDANTS: u32 = 4_096;

/// Shared handle to a build's [`ValidityBudget`].
pub type ValidityBudgetHandle = Arc<ValidityBudget>;

/// Tracks validity-owned work across one payload build.
///
/// The build thread is the only writer. Atomics keep the type `Send + Sync` so
/// the boxed iterator can carry a clone of the handle without adding a lock to
/// the hot path.
#[derive(Debug)]
pub struct ValidityBudget {
    cutoff: Duration,
    work_nanos: AtomicU64,
    candidate_pops: AtomicU32,
    inner_scans: AtomicU32,
    keys_and_masks: AtomicU32,
    roots_woken: AtomicU32,
    wake_work_nanos: AtomicU64,
    wake_descendants: AtomicU32,
    new_parks: AtomicU32,
    exhausted: AtomicBool,
    disabled: AtomicBool,
}

impl ValidityBudget {
    /// Creates a budget that exhausts after `cutoff` of accumulated validity
    /// work or any per-unit cap. A zero cutoff starts exhausted, so no validity
    /// work runs in the build.
    pub const fn new(cutoff: Duration) -> Self {
        Self {
            cutoff,
            work_nanos: AtomicU64::new(0),
            candidate_pops: AtomicU32::new(0),
            inner_scans: AtomicU32::new(0),
            keys_and_masks: AtomicU32::new(0),
            roots_woken: AtomicU32::new(0),
            wake_work_nanos: AtomicU64::new(0),
            wake_descendants: AtomicU32::new(0),
            new_parks: AtomicU32::new(0),
            exhausted: AtomicBool::new(cutoff.is_zero()),
            disabled: AtomicBool::new(false),
        }
    }

    /// Creates a shared handle with the same cutoff.
    pub fn shared(cutoff: Duration) -> ValidityBudgetHandle {
        Arc::new(Self::new(cutoff))
    }

    /// Returns the configured wall-clock cutoff for accumulated validity work.
    pub const fn cutoff(&self) -> Duration {
        self.cutoff
    }

    /// Longest a validity-pool lock acquisition may wait.
    pub fn lock_acquire_cap(&self) -> Duration {
        self.cutoff.div_f32(5.0).min(LOCK_ACQUIRE_CAP)
    }

    /// Returns the validity work accumulated so far.
    pub fn spent(&self) -> Duration {
        Duration::from_nanos(self.work_nanos.load(Ordering::Relaxed))
    }

    /// Whether validity work may no longer run in this build.
    pub fn is_exhausted(&self) -> bool {
        self.exhausted.load(Ordering::Relaxed) || self.disabled.load(Ordering::Relaxed)
    }

    /// Whether the validity source was disabled for this build.
    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Relaxed)
    }

    /// Marks the budget exhausted.
    pub fn exhaust(&self) {
        self.exhausted.store(true, Ordering::Relaxed);
    }

    /// Disables validity work for the rest of this build.
    pub fn disable(&self) {
        self.disabled.store(true, Ordering::Relaxed);
        self.exhausted.store(true, Ordering::Relaxed);
    }

    /// Charges accumulated validity work and exhausts the budget once the
    /// cutoff is reached.
    pub fn charge_work(&self, duration: Duration) {
        let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        let previous = self.work_nanos.fetch_add(nanos, Ordering::Relaxed);
        if previous.saturating_add(nanos)
            >= u64::try_from(self.cutoff.as_nanos()).unwrap_or(u64::MAX)
        {
            self.exhaust();
        }
    }

    /// Returns the wall-clock commit-wake work charged in this build.
    pub fn wake_work_spent(&self) -> Duration {
        Duration::from_nanos(self.wake_work_nanos.load(Ordering::Relaxed))
    }

    /// The per-build wake-work allowance: constant `MAX_WAKE_WORK`, capped at
    /// this budget's cutoff so a shorter configured cutoff also shortens wakes.
    const fn wake_work_limit(&self) -> Duration {
        if self.cutoff.as_nanos() < MAX_WAKE_WORK.as_nanos() { self.cutoff } else { MAX_WAKE_WORK }
    }

    /// Returns the commit-wake wall-clock allowance left in this build.
    pub fn wake_work_remaining(&self) -> Duration {
        self.wake_work_limit().saturating_sub(self.wake_work_spent())
    }

    /// Charges `duration` of commit-wake work and reports whether the per-build
    /// wake-work allowance remains positive afterward. This is a soft accounting
    /// threshold: a wake already running can cross it and finish without the
    /// selection budget being exhausted; later wakes see no remaining allowance.
    pub fn charge_wake_work(&self, duration: Duration) -> bool {
        let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        let previous = self.wake_work_nanos.fetch_add(nanos, Ordering::Relaxed);
        previous.saturating_add(nanos)
            < u64::try_from(self.wake_work_limit().as_nanos()).unwrap_or(u64::MAX)
    }

    /// Returns the root-wake allowance remaining before the per-build cap.
    pub(crate) fn roots_remaining(&self) -> u32 {
        MAX_ROOTS_WOKEN.saturating_sub(self.roots_woken.load(Ordering::Relaxed))
    }

    /// Creates a fresh budget for build-lifecycle work such as dormancy wakeups
    /// and discards. It shares this build's cutoff capped at the default lifecycle
    /// cutoff, so that work cannot exhaust the build's selection budget.
    pub(crate) fn fresh_lifecycle_budget(&self) -> Self {
        Self::new(self.cutoff.min(DEFAULT_VALIDITY_BUDGET_CUTOFF))
    }

    /// Charges one lane descendant reconstructed by a commit wake.
    pub fn charge_wake_descendant(&self) -> bool {
        self.charge_wake_descendants(1)
    }

    /// Charges `count` lane descendants reconstructed by commit wakes in this
    /// build. Only the per-build descendant cap stops it; a cap overflow cuts the
    /// wake short without exhausting selection.
    pub fn charge_wake_descendants(&self, count: u32) -> bool {
        self.charge_counter_below_cap(&self.wake_descendants, count, MAX_WAKE_DESCENDANTS)
    }

    /// Charges one candidate pop before the iterator inspects the popped entry.
    pub fn charge_candidate_pop(&self) -> bool {
        self.charge_counter(&self.candidate_pops, 1, MAX_CANDIDATE_POPS)
    }

    /// Charges one inner validity scan (invalid skip or deferred head).
    pub fn charge_inner_scan(&self) -> bool {
        self.charge_counter(&self.inner_scans, 1, MAX_INNER_VALIDITY_SCANS)
    }

    /// Charges `count` watched account/slot/mask buckets inspected by a bounded
    /// wakeup. Exhausts selection when the cap is exceeded.
    pub fn charge_keys_and_masks(&self, count: u32) -> bool {
        self.charge_counter(&self.keys_and_masks, count, MAX_KEYS_AND_MASKS_SCANNED)
    }

    /// Charges `count` watched account/slot/mask buckets inspected by a commit wake
    /// that keeps running after selection exhaustion. Only the per-build key/mask
    /// cap stops it; a cap overflow cuts the wake short without exhausting selection.
    pub fn charge_wake_keys_and_masks(&self, count: u32) -> bool {
        self.charge_counter_below_cap(&self.keys_and_masks, count, MAX_KEYS_AND_MASKS_SCANNED)
    }

    /// Charges `count` woken validity roots. Exhausts selection when the cap is
    /// exceeded.
    pub fn charge_roots(&self, count: u32) -> bool {
        self.charge_counter(&self.roots_woken, count, MAX_ROOTS_WOKEN)
    }

    /// Charges `count` woken validity roots for a commit wake that keeps running
    /// after selection exhaustion. Only the per-build root cap stops it; a cap
    /// overflow cuts the wake short without exhausting selection.
    pub fn charge_wake_roots(&self, count: u32) -> bool {
        self.charge_counter_below_cap(&self.roots_woken, count, MAX_ROOTS_WOKEN)
    }

    fn charge_counter(&self, counter: &AtomicU32, count: u32, cap: u32) -> bool {
        if self.is_exhausted() {
            return false;
        }
        if !self.charge_counter_below_cap(counter, count, cap) {
            self.exhaust();
            return false;
        }
        true
    }

    /// Charges `counter` without touching selection exhaustion so a wake cap can
    /// cut only the current wake short.
    fn charge_counter_below_cap(&self, counter: &AtomicU32, count: u32, cap: u32) -> bool {
        let previous = counter.fetch_add(count, Ordering::Relaxed);
        previous.saturating_add(count) <= cap
    }

    /// Charges one validity transaction parked into this build's predicate index.
    ///
    /// Time exhaustion does not block this charge: a transaction whose predicate was
    /// evaluated before the cutoff still needs an index entry so its deferred count stays
    /// observable. Only the per-build park cap stops it.
    pub fn charge_new_park(&self) -> bool {
        if self.disabled.load(Ordering::Relaxed) {
            return false;
        }
        let previous = self.new_parks.fetch_add(1, Ordering::Relaxed);
        if previous >= MAX_NEW_PARKS_PER_BUILD {
            self.exhaust();
            return false;
        }
        true
    }
}

/// Measures elapsed iterator work in bounded chunks for one iterator call.
#[derive(Debug)]
pub struct ValidityWorkTimer {
    last_check: Instant,
    last_spent: Duration,
}

impl ValidityWorkTimer {
    pub(crate) fn new(budget: &ValidityBudget) -> Self {
        Self { last_check: Instant::now(), last_spent: budget.spent() }
    }

    /// Charges the work elapsed since the previous charge, excluding work another
    /// active timer already charged.
    pub(crate) fn charge(&mut self, budget: &ValidityBudget) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_check);
        let spent_now = budget.spent();
        let charged_elsewhere = spent_now.saturating_sub(self.last_spent);
        budget.charge_work(elapsed.saturating_sub(charged_elsewhere));
        self.last_check = now;
        self.last_spent = budget.spent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_timers_do_not_double_charge_elapsed_work() {
        let budget = ValidityBudget::new(Duration::from_millis(100));
        let start = std::time::Instant::now();
        let mut outer = ValidityWorkTimer::new(&budget);
        let mut inner = ValidityWorkTimer::new(&budget);
        std::thread::sleep(Duration::from_millis(20));
        inner.charge(&budget);
        outer.charge(&budget);
        let spent = budget.spent();
        let elapsed = start.elapsed();
        assert!(spent > Duration::ZERO);
        assert!(spent <= elapsed, "nested timers charged {spent:?} for an interval of {elapsed:?}");
    }

    #[test]
    fn work_accumulates_to_the_cutoff_and_exhausts() {
        let budget = ValidityBudget::new(Duration::from_millis(10));
        budget.charge_work(Duration::from_millis(4));
        assert!(!budget.is_exhausted());
        budget.charge_work(Duration::from_millis(6));
        assert!(budget.is_exhausted());
        assert_eq!(budget.spent(), Duration::from_millis(10));
    }

    #[test]
    fn zero_cutoff_starts_exhausted() {
        let budget = ValidityBudget::new(Duration::ZERO);
        assert!(budget.is_exhausted());
        assert!(!budget.charge_candidate_pop());
    }

    #[test]
    fn unit_caps_exhaust_before_unbounded_work() {
        let budget = ValidityBudget::new(Duration::from_secs(60));
        for _ in 0..MAX_CANDIDATE_POPS {
            assert!(budget.charge_candidate_pop());
        }
        assert!(!budget.charge_candidate_pop());
        assert!(budget.is_exhausted());
    }

    #[test]
    fn lock_cap_is_a_fifth_of_the_cutoff_or_two_millis() {
        assert_eq!(
            ValidityBudget::new(Duration::from_millis(10)).lock_acquire_cap(),
            Duration::from_millis(2)
        );
        assert_eq!(
            ValidityBudget::new(Duration::from_millis(5)).lock_acquire_cap(),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn disabled_budget_stops_all_charges() {
        let budget = ValidityBudget::new(Duration::from_secs(60));
        budget.disable();
        assert!(budget.is_disabled());
        assert!(budget.is_exhausted());
        assert!(!budget.charge_new_park());
    }

    #[test]
    fn wake_charges_continue_after_selection_exhaustion() {
        let budget = ValidityBudget::new(Duration::ZERO);
        assert!(budget.is_exhausted());
        assert!(!budget.charge_keys_and_masks(1));
        assert!(budget.charge_wake_keys_and_masks(1));
        assert!(budget.charge_wake_roots(1));
    }

    #[test]
    fn wake_charges_stop_at_their_caps_without_exhausting_selection() {
        let budget = ValidityBudget::new(Duration::from_secs(60));
        assert!(budget.charge_wake_roots(MAX_ROOTS_WOKEN));
        assert!(!budget.charge_wake_roots(1));
        assert!(
            !budget.is_exhausted(),
            "a wake root cap cuts the wake short without exhausting selection"
        );
        assert!(budget.charge_candidate_pop());

        let budget = ValidityBudget::new(Duration::from_secs(60));
        assert!(budget.charge_wake_keys_and_masks(MAX_KEYS_AND_MASKS_SCANNED));
        assert!(!budget.charge_wake_keys_and_masks(1));
        assert!(!budget.is_exhausted());
        assert!(budget.charge_candidate_pop());

        let budget = ValidityBudget::new(Duration::from_secs(60));
        assert!(budget.charge_wake_descendants(MAX_WAKE_DESCENDANTS));
        assert!(!budget.charge_wake_descendant());
        assert!(!budget.is_exhausted());
        assert!(budget.charge_candidate_pop());
    }

    #[test]
    fn repeated_near_cap_wake_lock_waits_exhaust_the_allowance() {
        let budget = ValidityBudget::new(DEFAULT_VALIDITY_BUDGET_CUTOFF);
        let near_cap = budget.lock_acquire_cap().saturating_sub(Duration::from_nanos(1));
        assert!(!near_cap.is_zero());
        let charges = MAX_WAKE_WORK.as_nanos() / near_cap.as_nanos();
        for _ in 0..charges {
            assert!(budget.charge_wake_work(near_cap));
        }
        assert!(!budget.charge_wake_work(near_cap));
        assert_eq!(budget.wake_work_remaining(), Duration::ZERO);
        assert!(!budget.is_exhausted(), "the wake allowance is separate from selection")
    }

    #[test]
    fn wake_work_allowance_is_capped_at_a_shorter_cutoff() {
        let budget = ValidityBudget::new(Duration::from_millis(2));
        assert_eq!(budget.wake_work_remaining(), Duration::from_millis(2));
        assert!(!budget.charge_wake_work(Duration::from_millis(2)));
        assert_eq!(budget.wake_work_remaining(), Duration::ZERO);
        assert!(!budget.is_exhausted());
    }

    #[test]
    fn fresh_lifecycle_budget_shares_the_cutoff_without_sharing_charges() {
        let selection = ValidityBudget::new(Duration::from_secs(60));
        selection.charge_roots(MAX_ROOTS_WOKEN);
        assert!(!selection.is_exhausted());
        let lifecycle = selection.fresh_lifecycle_budget();
        assert_eq!(lifecycle.cutoff(), DEFAULT_VALIDITY_BUDGET_CUTOFF);
        assert_eq!(lifecycle.roots_remaining(), MAX_ROOTS_WOKEN);
        assert!(lifecycle.charge_roots(MAX_ROOTS_WOKEN));
        assert!(!lifecycle.charge_roots(1));
        assert!(lifecycle.is_exhausted());
        assert!(!selection.is_exhausted());
        assert_eq!(selection.roots_woken.load(Ordering::Relaxed), MAX_ROOTS_WOKEN);
    }

    #[test]
    fn wake_work_allowance_does_not_exhaust_selection_budget() {
        let budget = ValidityBudget::new(DEFAULT_VALIDITY_BUDGET_CUTOFF);
        let remaining = budget.wake_work_remaining();
        assert!(!budget.charge_wake_work(remaining));
        assert_eq!(budget.wake_work_remaining(), Duration::ZERO);
        assert!(!budget.is_exhausted());
        assert!(budget.charge_candidate_pop());
    }

    #[test]
    fn wake_descendants_stop_at_the_build_cap() {
        let budget = ValidityBudget::new(Duration::from_secs(60));
        assert!(budget.charge_wake_descendants(MAX_WAKE_DESCENDANTS - 1));
        assert!(budget.charge_wake_descendant());
        assert!(!budget.charge_wake_descendant());
        assert!(!budget.is_exhausted());
        assert!(budget.charge_candidate_pop());
    }
}
