//! The time budget one block build spends on validity transactions.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

/// The wall-clock time one block build may spend on validity transactions: pulling them from the
/// pool, evaluating and parking them, and waking dormant ones.
///
/// It is the only bound on that work. Whatever does a piece of that work charges the time it took
/// and checks the clock before starting more, so clones share one clock: the builder, its
/// best-transactions iterator and the pool's dormancy index each hold one.
///
/// The clock is spent once the charged work reaches the cutoff, and it stays spent for the rest of
/// the build. Work is charged after it is done, so a build always does its first piece of
/// validity work, and the clock overruns by at most the piece that spends it. Work is charged in
/// full, except the wakes that start a build: they are charged at most
/// [`Self::build_start_allowance`], so they cannot spend the clock before selection, and the
/// time they take beyond it is not charged.
#[derive(Debug, Clone)]
pub struct ValidityClock {
    cutoff: Duration,
    work: Arc<ChargedWork>,
}

/// The work charged to a [`ValidityClock`].
#[derive(Debug, Default)]
struct ChargedWork {
    /// Whether anything was charged; a zero cutoff is spent by the first charge, however short.
    charged: AtomicBool,
    nanos: AtomicU64,
}

impl ValidityClock {
    /// A clock that is spent once `cutoff` of work has been charged to it.
    pub fn new(cutoff: Duration) -> Self {
        Self { cutoff, work: Arc::default() }
    }

    /// Charges `work` to the clock.
    pub fn charge(&self, work: Duration) {
        let nanos = u64::try_from(work.as_nanos()).unwrap_or(u64::MAX);
        // One build charges from one thread at a time, so the read and the write need not be
        // one atomic step.
        let total = self.work.nanos.load(Ordering::Relaxed).saturating_add(nanos);
        self.work.nanos.store(total, Ordering::Relaxed);
        self.work.charged.store(true, Ordering::Relaxed);
    }

    /// Whether the charged work has reached the cutoff.
    pub fn is_spent(&self) -> bool {
        self.charged().is_some_and(|charged| charged >= self.cutoff)
    }

    /// The time left before the cutoff.
    pub fn remaining(&self) -> Duration {
        self.cutoff.saturating_sub(self.charged().unwrap_or_default())
    }

    /// The most the wakes that start a build are charged: half of the time left, so selection
    /// keeps the other half however long those wakes take. This caps the charge, not the time
    /// the wakes take: they start no batch once this much time has passed, but they collect
    /// what to wake before the first check and finish a batch they started.
    pub fn build_start_allowance(&self) -> Duration {
        self.remaining() / 2
    }

    /// The work charged so far, or `None` when nothing was charged.
    pub fn charged(&self) -> Option<Duration> {
        self.work
            .charged
            .load(Ordering::Relaxed)
            .then(|| Duration::from_nanos(self.work.nanos.load(Ordering::Relaxed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_is_spent_only_once_charged_work_reaches_the_cutoff() {
        let clock = ValidityClock::new(Duration::from_millis(10));
        assert!(!clock.is_spent());
        assert_eq!(clock.remaining(), Duration::from_millis(10));
        assert_eq!(clock.charged(), None);

        clock.charge(Duration::from_millis(4));
        assert!(!clock.is_spent());
        assert_eq!(clock.remaining(), Duration::from_millis(6));

        clock.charge(Duration::from_millis(7));
        assert!(clock.is_spent());
        assert_eq!(clock.remaining(), Duration::ZERO);
        assert_eq!(clock.charged(), Some(Duration::from_millis(11)));
    }

    #[test]
    fn clones_share_one_clock() {
        let clock = ValidityClock::new(Duration::from_millis(10));
        let shared = clock.clone();

        shared.charge(Duration::from_millis(10));

        assert!(clock.is_spent());
    }

    #[test]
    fn zero_cutoff_allows_the_first_piece_of_work() {
        let clock = ValidityClock::new(Duration::ZERO);
        assert!(!clock.is_spent());

        clock.charge(Duration::ZERO);
        assert!(clock.is_spent());
    }

    #[test]
    fn build_start_wakes_may_use_half_of_the_time_left() {
        let clock = ValidityClock::new(Duration::from_millis(10));
        assert_eq!(clock.build_start_allowance(), Duration::from_millis(5));

        clock.charge(Duration::from_millis(4));
        assert_eq!(clock.build_start_allowance(), Duration::from_millis(3));

        clock.charge(clock.build_start_allowance());
        assert!(!clock.is_spent());
        assert_eq!(clock.remaining(), Duration::from_millis(3));

        clock.charge(Duration::from_millis(3));
        assert_eq!(clock.build_start_allowance(), Duration::ZERO);
    }

    #[test]
    fn unbounded_cutoff_does_not_limit_build_start_wakes() {
        let clock = ValidityClock::new(Duration::MAX);
        clock.charge(Duration::from_secs(3600));
        assert!(clock.build_start_allowance() > Duration::from_secs(3600));
    }

    #[test]
    fn unbounded_cutoff_is_never_spent() {
        let clock = ValidityClock::new(Duration::MAX);
        clock.charge(Duration::MAX);
        clock.charge(Duration::from_secs(3600));
        assert!(!clock.is_spent());
    }
}
