use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use crate::ForwardingKey;

/// Number of [`RecentlySent::was_recently_sent`] calls between pruning sweeps.
const PRUNE_INTERVAL: u64 = 1000;

/// One transaction accepted by a destination's queue.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// When the transaction was queued.
    sent: Instant,
    /// Whether the transaction waits out the validity hold instead of the resend window.
    held: bool,
}

/// Per-destination deduplication tracker.
///
/// Tracks (transaction hash, predicate digest) pairs accepted by one destination's queue. A standard transaction becomes
/// due for a resend `resend_after` after it was queued. A validity transaction is held for
/// `validity_hold` instead, long enough to outlive any validity transaction, so it is never resent
/// on a timer: staying in the pool until its predicates hold is its expected state, and the
/// destination keeps it parked until its block expiry. Only a failed forward, reported through
/// [`Self::mark_failed`], puts it back on the standard schedule.
///
/// Entries are kept for at least `resend_after` past their due time, so a transaction due for a
/// resend can be told apart from one never sent. Older entries are pruned every
/// [`PRUNE_INTERVAL`] lookups to bound memory, so one can outlive that until the next sweep.
pub(super) struct RecentlySent {
    seen: HashMap<ForwardingKey, Entry>,
    resend_after: Duration,
    validity_hold: Duration,
    check_count: u64,
}

impl RecentlySent {
    /// Creates a new tracker.
    pub(super) fn new(resend_after: Duration, validity_hold: Duration) -> Self {
        Self { seen: HashMap::new(), resend_after, validity_hold, check_count: 0 }
    }

    /// Returns `true` if the hash was sent and is not yet due for a resend.
    ///
    /// Triggers a pruning sweep every [`PRUNE_INTERVAL`] calls.
    pub(super) fn was_recently_sent(&mut self, key: &ForwardingKey) -> bool {
        self.check_count += 1;
        if self.check_count.is_multiple_of(PRUNE_INTERVAL) {
            self.prune_expired();
        }

        self.resend_due(key).is_some_and(|due| Instant::now() < due)
    }

    /// Returns when a transaction sent earlier is or was due for a resend, or `None` if it has no
    /// entry. An entry lasts at least `resend_after` past its due time; see [`RecentlySent`].
    pub(super) fn resend_due(&self, key: &ForwardingKey) -> Option<Instant> {
        self.seen.get(key).map(|entry| self.due(entry))
    }

    /// Returns `true` if the hash has an entry, which lasts at least `resend_after` past its due
    /// time; see [`RecentlySent`].
    pub(super) fn was_sent(&self, key: &ForwardingKey) -> bool {
        self.seen.contains_key(key)
    }

    /// Records a hash as sent now. A validity transaction is held for the validity hold rather
    /// than resent after the standard window.
    pub(super) fn mark_sent(&mut self, key: ForwardingKey) {
        self.seen.insert(key, Entry { sent: Instant::now(), held: key.predicate_hash.is_some() });
    }

    /// Puts a transaction whose forward failed back on the standard resend schedule. Has no
    /// effect on a transaction without an entry or already on that schedule.
    pub(super) fn mark_failed(&mut self, key: &ForwardingKey) {
        if let Some(entry) = self.seen.get_mut(key) {
            entry.held = false;
        }
    }

    /// Returns the current cache size.
    pub(super) fn len(&self) -> usize {
        self.seen.len()
    }

    /// Returns `true` when the cache is empty.
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    fn due(&self, entry: &Entry) -> Instant {
        entry.sent + if entry.held { self.validity_hold } else { self.resend_after }
    }

    fn prune_expired(&mut self) {
        let now = Instant::now();
        let (resend_after, validity_hold) = (self.resend_after, self.validity_hold);
        self.seen.retain(|_, entry| {
            let window = if entry.held { validity_hold } else { resend_after };
            now < entry.sent + window + resend_after
        });
    }
}

impl std::fmt::Debug for RecentlySent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecentlySent")
            .field("resend_after", &self.resend_after)
            .field("validity_hold", &self.validity_hold)
            .field("entries", &self.seen.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::B256;

    use super::*;

    fn standard_key() -> ForwardingKey {
        ForwardingKey { tx_hash: B256::random(), predicate_hash: None }
    }

    fn validity_key() -> ForwardingKey {
        ForwardingKey { predicate_hash: Some(B256::random()), ..standard_key() }
    }

    const WINDOW: Duration = Duration::from_secs(5);
    const HOLD: Duration = Duration::from_secs(60);

    #[test]
    fn unseen_hash_is_not_recent() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);
        assert!(!tracker.was_recently_sent(&standard_key()));
    }

    #[test]
    fn sent_hash_is_recent() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);
        let hash = standard_key();

        tracker.mark_sent(hash);
        assert!(tracker.was_recently_sent(&hash));
    }

    #[test]
    fn trackers_deduplicate_independently() {
        let mut first_destination = RecentlySent::new(WINDOW, HOLD);
        let mut second_destination = RecentlySent::new(WINDOW, HOLD);
        let hash = standard_key();

        first_destination.mark_sent(hash);

        assert!(first_destination.was_recently_sent(&hash));
        assert!(!second_destination.was_recently_sent(&hash));
    }

    #[test]
    fn expired_hash_is_not_recent() {
        let mut tracker = RecentlySent::new(Duration::from_millis(10), HOLD);
        let hash = standard_key();

        tracker.mark_sent(hash);
        std::thread::sleep(Duration::from_millis(15));
        assert!(!tracker.was_recently_sent(&hash));
        assert!(tracker.was_sent(&hash), "a due entry is kept to mark the resend");
    }

    /// A validity transaction is held after a standard transaction sent at the same time has
    /// become due.
    #[test]
    fn a_validity_transaction_is_held_past_the_resend_window() {
        let mut tracker = RecentlySent::new(Duration::from_millis(10), HOLD);
        let (standard, validity) = (standard_key(), validity_key());

        tracker.mark_sent(standard);
        tracker.mark_sent(validity);
        std::thread::sleep(Duration::from_millis(15));

        assert!(!tracker.was_recently_sent(&standard));
        assert!(tracker.was_recently_sent(&validity));
    }

    /// A failed forward releases a held validity transaction onto the standard schedule, counted
    /// from when it was sent.
    #[test]
    fn a_failed_validity_transaction_follows_the_resend_window() {
        let mut tracker = RecentlySent::new(Duration::from_millis(10), HOLD);
        let hash = validity_key();

        tracker.mark_sent(hash);
        tracker.mark_failed(&hash);
        assert!(tracker.was_recently_sent(&hash), "still inside the standard window");

        std::thread::sleep(Duration::from_millis(15));
        assert!(!tracker.was_recently_sent(&hash));
    }

    #[test]
    fn marking_an_unsent_hash_failed_adds_nothing() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);

        tracker.mark_failed(&standard_key());

        assert!(tracker.is_empty());
    }

    #[test]
    fn resend_due_follows_the_entry_schedule() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);
        let (standard, validity) = (standard_key(), validity_key());
        let before = Instant::now();

        tracker.mark_sent(standard);
        tracker.mark_sent(validity);

        let after = Instant::now();
        let due = tracker.resend_due(&standard).unwrap();
        assert!(due >= before + WINDOW && due <= after + WINDOW);
        let due = tracker.resend_due(&validity).unwrap();
        assert!(due >= before + HOLD && due <= after + HOLD);
    }

    #[test]
    fn len_tracks_entries() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);
        assert!(tracker.is_empty());

        tracker.mark_sent(standard_key());
        tracker.mark_sent(standard_key());
        tracker.mark_sent(validity_key());

        assert_eq!(tracker.len(), 3);
    }

    #[test]
    fn predicate_variants_keep_independent_holds_and_failures() {
        let mut tracker = RecentlySent::new(Duration::ZERO, HOLD);
        let first = validity_key();
        let updated = ForwardingKey { tx_hash: first.tx_hash, ..validity_key() };
        tracker.mark_sent(first);
        assert!(!tracker.was_recently_sent(&updated));
        tracker.mark_sent(updated);
        assert!(tracker.was_recently_sent(&first));
        tracker.mark_failed(&first);
        assert!(!tracker.was_recently_sent(&first));
        assert!(tracker.was_recently_sent(&updated));
    }

    #[test]
    fn prune_removes_expired() {
        let mut tracker = RecentlySent::new(Duration::from_millis(10), HOLD);

        for _ in 0..5 {
            tracker.mark_sent(standard_key());
        }
        assert_eq!(tracker.len(), 5);

        std::thread::sleep(Duration::from_millis(25));
        tracker.prune_expired();

        assert_eq!(tracker.len(), 0);
    }

    #[test]
    fn prune_keeps_held_entries() {
        let mut tracker = RecentlySent::new(Duration::from_millis(10), HOLD);
        tracker.mark_sent(validity_key());

        std::thread::sleep(Duration::from_millis(25));
        tracker.prune_expired();

        assert_eq!(tracker.len(), 1);
    }
}
