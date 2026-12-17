use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use alloy_primitives::B256;

/// One transaction accepted by a destination's queue.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// When the transaction was queued.
    sent: Instant,
    /// When a lookup last found the transaction in the pool.
    looked_up: Instant,
    /// Whether the transaction waits out the validity hold instead of the resend window.
    held: bool,
}

/// Per-destination deduplication tracker.
///
/// Tracks transaction hashes accepted by one destination's queue. A standard transaction becomes
/// due for a resend `resend_after` after it was queued. A validity transaction is held for
/// `validity_hold` instead, long enough to outlive any validity transaction, so it is never resent
/// on a timer: staying in the pool until its predicates hold is its expected state, and the
/// destination keeps it parked until its block expiry. Only a failed forward, reported through
/// [`Self::mark_failed`], puts it back on the standard schedule.
///
/// Each full read ends with [`Self::prune_expired`], which keeps every entry that read found, so a
/// transaction due for a resend can be told apart from one never sent for as long as it stays
/// pooled, however long reads take. An entry the read did not find is kept until `resend_after`
/// past its due time.
pub(super) struct RecentlySent {
    seen: HashMap<B256, Entry>,
    resend_after: Duration,
    validity_hold: Duration,
}

impl RecentlySent {
    /// Creates a new tracker.
    pub(super) fn new(resend_after: Duration, validity_hold: Duration) -> Self {
        Self { seen: HashMap::new(), resend_after, validity_hold }
    }

    /// Returns `true` if the hash was sent and is not yet due for a resend, and records the lookup.
    pub(super) fn was_recently_sent(&mut self, hash: &B256) -> bool {
        let now = Instant::now();
        let (resend_after, validity_hold) = (self.resend_after, self.validity_hold);
        self.seen.get_mut(hash).is_some_and(|entry| {
            entry.looked_up = now;
            now < entry.sent + if entry.held { validity_hold } else { resend_after }
        })
    }

    /// Returns when a transaction sent earlier is or was due for a resend, or `None` if it has no
    /// entry. An entry lasts at least `resend_after` past its due time; see [`RecentlySent`].
    pub(super) fn resend_due(&self, hash: &B256) -> Option<Instant> {
        self.seen.get(hash).map(|entry| self.due(entry))
    }

    /// Returns `true` if the hash has an entry, which lasts at least `resend_after` past its due
    /// time; see [`RecentlySent`].
    pub(super) fn was_sent(&self, hash: &B256) -> bool {
        self.seen.contains_key(hash)
    }

    /// Records a hash as sent now. A validity transaction is held for the validity hold rather
    /// than resent after the standard window.
    pub(super) fn mark_sent(&mut self, hash: B256, is_validity: bool) {
        let now = Instant::now();
        self.seen.insert(hash, Entry { sent: now, looked_up: now, held: is_validity });
    }

    /// Puts a transaction whose forward failed back on the standard resend schedule. Has no
    /// effect on a transaction without an entry or already on that schedule.
    pub(super) fn mark_failed(&mut self, hash: &B256) {
        if let Some(entry) = self.seen.get_mut(hash) {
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

    /// Drops entries neither looked up nor sent since `read_started` that are `resend_after` past
    /// their due time at `now`. Called after each full read, which looks up every pooled
    /// transaction.
    pub(super) fn prune_expired(&mut self, read_started: Instant, now: Instant) {
        let (resend_after, validity_hold) = (self.resend_after, self.validity_hold);
        self.seen.retain(|_, entry| {
            let window = if entry.held { validity_hold } else { resend_after };
            entry.looked_up >= read_started || now < entry.sent + window + resend_after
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
    use super::*;

    const WINDOW: Duration = Duration::from_secs(5);
    const HOLD: Duration = Duration::from_secs(60);

    #[test]
    fn unseen_hash_is_not_recent() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);
        assert!(!tracker.was_recently_sent(&B256::random()));
    }

    #[test]
    fn sent_hash_is_recent() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);
        let hash = B256::random();

        tracker.mark_sent(hash, false);
        assert!(tracker.was_recently_sent(&hash));
    }

    #[test]
    fn trackers_deduplicate_independently() {
        let mut first_destination = RecentlySent::new(WINDOW, HOLD);
        let mut second_destination = RecentlySent::new(WINDOW, HOLD);
        let hash = B256::random();

        first_destination.mark_sent(hash, false);

        assert!(first_destination.was_recently_sent(&hash));
        assert!(!second_destination.was_recently_sent(&hash));
    }

    #[test]
    fn expired_hash_is_not_recent() {
        let mut tracker = RecentlySent::new(Duration::from_millis(10), HOLD);
        let hash = B256::random();

        tracker.mark_sent(hash, false);
        std::thread::sleep(Duration::from_millis(15));
        assert!(!tracker.was_recently_sent(&hash));
        assert!(tracker.was_sent(&hash), "a due entry is kept to mark the resend");
    }

    /// A validity transaction is held after a standard transaction sent at the same time has
    /// become due.
    #[test]
    fn a_validity_transaction_is_held_past_the_resend_window() {
        let mut tracker = RecentlySent::new(Duration::from_millis(10), HOLD);
        let (standard, validity) = (B256::random(), B256::random());

        tracker.mark_sent(standard, false);
        tracker.mark_sent(validity, true);
        std::thread::sleep(Duration::from_millis(15));

        assert!(!tracker.was_recently_sent(&standard));
        assert!(tracker.was_recently_sent(&validity));
    }

    /// A failed forward releases a held validity transaction onto the standard schedule, counted
    /// from when it was sent.
    #[test]
    fn a_failed_validity_transaction_follows_the_resend_window() {
        let mut tracker = RecentlySent::new(Duration::from_millis(10), HOLD);
        let hash = B256::random();

        tracker.mark_sent(hash, true);
        tracker.mark_failed(&hash);
        assert!(tracker.was_recently_sent(&hash), "still inside the standard window");

        std::thread::sleep(Duration::from_millis(15));
        assert!(!tracker.was_recently_sent(&hash));
    }

    #[test]
    fn marking_an_unsent_hash_failed_adds_nothing() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);

        tracker.mark_failed(&B256::random());

        assert!(tracker.is_empty());
    }

    #[test]
    fn resend_due_follows_the_entry_schedule() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);
        let (standard, validity) = (B256::random(), B256::random());
        let before = Instant::now();

        tracker.mark_sent(standard, false);
        tracker.mark_sent(validity, true);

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

        tracker.mark_sent(B256::random(), false);
        tracker.mark_sent(B256::random(), false);
        tracker.mark_sent(B256::random(), true);

        assert_eq!(tracker.len(), 3);
    }

    /// An entry a read did not find is pruned `resend_after` past its due time, for both the
    /// standard window and the validity hold.
    #[test]
    fn an_entry_a_read_did_not_find_is_pruned_resend_after_past_its_due_time() {
        for (held, window) in [(false, WINDOW), (true, HOLD)] {
            let mut tracker = RecentlySent::new(WINDOW, HOLD);
            let hash = B256::random();
            let before = Instant::now();
            tracker.mark_sent(hash, held);
            let after = Instant::now();
            let read_started = after + Duration::from_nanos(1);

            tracker.prune_expired(read_started, before + window + WINDOW - Duration::from_nanos(1));
            assert!(tracker.was_sent(&hash), "kept just before the cutoff (held: {held})");
            tracker.prune_expired(read_started, after + window + WINDOW);
            assert!(!tracker.was_sent(&hash), "pruned at the cutoff (held: {held})");
        }
    }

    /// A read keeps every entry it looked up or that was sent after it started, however long past
    /// the cutoff, with its due time unchanged. A later read that finds neither drops both.
    #[test]
    fn a_read_keeps_the_entries_it_finds() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);
        let (found, sent_during) = (B256::random(), B256::random());
        tracker.mark_sent(found, false);
        let due = tracker.resend_due(&found).unwrap();
        let read_started = Instant::now();
        tracker.was_recently_sent(&found);
        tracker.mark_sent(sent_during, false);

        let long_after = due + 100 * WINDOW;
        tracker.prune_expired(read_started, long_after);
        assert_eq!(tracker.resend_due(&found), Some(due), "kept, with its due time unchanged");
        assert!(tracker.was_sent(&sent_during));

        tracker.prune_expired(Instant::now() + Duration::from_nanos(1), long_after);
        assert!(tracker.is_empty());
    }
}
