//! Per-build budget for validity-pool work that is not charged to block space.
//!
//! A build shares one [`ValidityBudget`] between its selection loop and the
//! merged best-transaction iterator it drives, so nested validity work stops at
//! a step or wall-clock bound instead of blocking standard transactions behind
//! it. Commit wakes keep running after selection exhaustion with a fresh
//! per-wake allowance for every commit: scan-step, key/mask, root, descendant
//! and wall-clock caps reset on each commit, so one wake's overflow cuts only
//! that wake short and never saturates a shared counter or silently disables
//! wakes for the rest of the build. A bounded selection scan still charges the
//! build's shared counters and exhausts selection on overflow. All numeric caps
//! are unbenchmarked engineering defaults.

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

/// Unbenchmarked cap on watched account/slot/mask buckets inspected by one wake
/// (or by one bounded selection scan).
pub const MAX_KEYS_AND_MASKS_SCANNED: u32 = 65_536;

/// Unbenchmarked cap on state entries inspected by one wake scan. This counts
/// every visited account and storage slot, including unwatched keys.
pub const MAX_WAKE_SCAN_STEPS: u32 = 65_536;

/// Unbenchmarked cap on validity roots woken by one wake (or by one bounded
/// selection scan).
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

/// Wall-clock allowance for one commit wake, including its state scan, lock
/// waits and lane reconstruction. A wake that hits it is cut short for that
/// commit only; the next commit gets a fresh allowance.
pub const MAX_WAKE_WORK: Duration = Duration::from_millis(10);

/// Maximum lane descendants one commit wake may reconstruct.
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
    scan_steps: AtomicU32,
    keys_and_masks: AtomicU32,
    roots_woken: AtomicU32,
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
            scan_steps: AtomicU32::new(0),
            keys_and_masks: AtomicU32::new(0),
            roots_woken: AtomicU32::new(0),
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

    /// Returns the root-wake allowance remaining before this selection budget's cap.
    pub(crate) fn roots_remaining(&self) -> u32 {
        MAX_ROOTS_WOKEN.saturating_sub(self.roots_woken.load(Ordering::Relaxed))
    }

    /// Creates a fresh budget for build-lifecycle work such as dormancy wakeups
    /// and discards. It shares this build's cutoff capped at the default lifecycle
    /// cutoff, so that work cannot exhaust the build's selection budget.
    pub(crate) fn fresh_lifecycle_budget(&self) -> Self {
        Self::new(self.cutoff.min(DEFAULT_VALIDITY_BUDGET_CUTOFF))
    }

    /// Charges one candidate pop before the iterator inspects the popped entry.
    pub fn charge_candidate_pop(&self) -> bool {
        self.charge_counter(&self.candidate_pops, 1, MAX_CANDIDATE_POPS)
    }

    /// Charges one inner validity scan (invalid skip or deferred head).
    pub fn charge_inner_scan(&self) -> bool {
        self.charge_counter(&self.inner_scans, 1, MAX_INNER_VALIDITY_SCANS)
    }

    /// Charges `count` raw state entries inspected by a bounded selection scan.
    /// Exhausts selection when the cap is exceeded.
    pub fn charge_scan_step(&self, count: u32) -> bool {
        self.charge_counter(&self.scan_steps, count, MAX_WAKE_SCAN_STEPS)
    }

    /// Charges `count` watched account/slot/mask buckets inspected by a bounded
    /// selection scan. Exhausts selection when the cap is exceeded.
    pub fn charge_keys_and_masks(&self, count: u32) -> bool {
        self.charge_counter(&self.keys_and_masks, count, MAX_KEYS_AND_MASKS_SCANNED)
    }

    /// Charges `count` woken validity roots in a bounded selection scan.
    /// Exhausts selection when the cap is exceeded.
    pub fn charge_roots(&self, count: u32) -> bool {
        self.charge_counter(&self.roots_woken, count, MAX_ROOTS_WOKEN)
    }

    fn charge_counter(&self, counter: &AtomicU32, count: u32, cap: u32) -> bool {
        if self.is_exhausted() {
            return false;
        }
        let previous = counter.fetch_add(count, Ordering::Relaxed);
        if previous.saturating_add(count) > cap {
            self.exhaust();
            return false;
        }
        true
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
    fn bounded_scan_step_cap_exhausts_selection() {
        let budget = ValidityBudget::new(Duration::from_secs(60));
        assert!(budget.charge_scan_step(MAX_WAKE_SCAN_STEPS));
        assert!(!budget.charge_scan_step(1));
        assert!(budget.is_exhausted());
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
}
