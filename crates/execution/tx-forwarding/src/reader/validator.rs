use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use base_execution_txpool::InsertRejectionClass;

/// Maximum capacity-discard probes before falling back to [`SLOW_RETRY`].
const MAX_DISCARD_RETRIES: u8 = 2;

/// Maximum head-skew retries before falling back to [`SLOW_RETRY`].
const MAX_HEAD_SKEW_RETRIES: u8 = 3;

/// Retry interval for rejections that can still clear, once any faster probes are exhausted. Keeps
/// nonce chains self-healing without hammering a full sequencer pool, and leaves a validity
/// transaction, which lives at most 60 seconds, another attempt before it expires.
const SLOW_RETRY: Duration = Duration::from_secs(30);

/// One transaction accepted by a destination's queue.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// When the transaction was last queued.
    sent: Instant,
    /// When a lookup last found the transaction in the pool.
    looked_up: Instant,
    /// Earliest instant this transaction becomes eligible for resend.
    due: Instant,
    /// Whether this transaction carries validity predicates.
    is_validity: bool,
    /// Number of capacity-discard rejections observed for this hash on this destination.
    discard_retries: u8,
    /// Number of head-skew rejections observed for this hash on this destination.
    head_skew_retries: u8,
}

/// Per-destination deduplication and rejection-backoff tracker.
///
/// Tracks transaction hashes accepted by one destination's queue. A standard transaction becomes
/// due for a resend `resend_after` after it was queued. A validity transaction is held for
/// `validity_hold` instead, long enough to outlive any validity transaction, so it is never resent
/// on a timer.
///
/// Each full read ends with [`Self::prune_expired`], which keeps every entry that read found, so a
/// transaction due for a resend can be told apart from one never sent for as long as it stays
/// pooled, however long reads take. An entry the read did not find is kept until `resend_after`
/// past its due time.
///
/// Rejection feedback from the forwarder classifies why a destination rejected a transaction:
/// - [`InsertRejectionClass::AlreadyImported`]: delivered; keep current schedule.
/// - [`InsertRejectionClass::PermanentInvalid`]: held for `validity_hold` on validity transactions,
///   or retried every `SLOW_RETRY` (30s) for standard transactions so reorged nonce chains
///   self-heal.
/// - [`InsertRejectionClass::ReplacementUnderpriced`]: retried every `SLOW_RETRY`, since the
///   transaction it failed to replace can leave the pool. A fee-bumped replacement has a new hash
///   and forwards immediately.
/// - [`InsertRejectionClass::DiscardedOnInsert`]: bounded exponential backoff (`max(2*resend_after, 2s)`
///   doubling per probe, capped at `SLOW_RETRY`), then every `SLOW_RETRY`.
/// - [`InsertRejectionClass::HeadDependentInvalid`]: fast bounded backoff (500ms -> 2s -> 8s) for
///   head skew, then every `SLOW_RETRY`.
/// - [`InsertRejectionClass::Transient`]: released back onto the standard `resend_after` schedule.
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

    /// Returns `true` if the hash was sent and is not yet due for a resend at `Instant::now()`,
    /// and records the lookup.
    #[cfg(test)]
    pub(super) fn was_recently_sent(&mut self, hash: &B256) -> bool {
        self.was_recently_sent_at(hash, Instant::now())
    }

    /// Returns `true` if the hash was sent and is not yet due for a resend at `now`, and records
    /// the lookup.
    pub(super) fn was_recently_sent_at(&mut self, hash: &B256, now: Instant) -> bool {
        self.seen.get_mut(hash).is_some_and(|entry| {
            entry.looked_up = now;
            now < entry.due
        })
    }

    /// Returns when a transaction sent earlier is or was due for a resend, or `None` if it has no
    /// entry. An entry lasts at least `resend_after` past its due time; see [`RecentlySent`].
    pub(super) fn resend_due(&self, hash: &B256) -> Option<Instant> {
        self.seen.get(hash).map(|entry| entry.due)
    }

    /// Returns `true` if the hash has an entry, which lasts at least `resend_after` past its due
    /// time; see [`RecentlySent`].
    pub(super) fn was_sent(&self, hash: &B256) -> bool {
        self.seen.contains_key(hash)
    }

    /// Non-mutating check for whether `hash` is currently terminally suppressed or parked.
    pub(super) fn is_suppressed(&self, hash: &B256) -> bool {
        self.seen.get(hash).is_some_and(|entry| entry.suppressed)
    }

    /// Records a hash as sent at `Instant::now()`.
    #[cfg(test)]
    pub(super) fn mark_sent(&mut self, hash: B256, is_validity: bool) {
        self.mark_sent_at(hash, is_validity, Instant::now());
    }

    /// Records a hash as sent at `now`. A validity transaction is held for the validity hold
    /// rather than resent after the standard window.
    pub(super) fn mark_sent_at(&mut self, hash: B256, is_validity: bool, now: Instant) {
        let (discard_retries, head_skew_retries) =
            self.seen.get(&hash).map_or((0, 0), |e| (e.discard_retries, e.head_skew_retries));
        let window = if is_validity { self.validity_hold } else { self.resend_after };
        self.seen.insert(
            hash,
            Entry {
                sent: now,
                looked_up: now,
                due: now + window,
                is_validity,
                discard_retries,
                head_skew_retries,
            },
        );
    }

    /// Puts a transaction whose forward failed transiently back on the standard resend schedule.
    #[cfg(test)]
    pub(super) fn mark_failed(&mut self, hash: &B256) {
        self.mark_rejected(hash, InsertRejectionClass::Transient, Instant::now());
    }

    /// Updates a transaction's resend schedule according to the destination's typed rejection class.
    pub(super) fn mark_rejected(&mut self, hash: &B256, class: InsertRejectionClass, now: Instant) {
        let Some(entry) = self.seen.get_mut(hash) else { return };
        let slow_retry = SLOW_RETRY.max(self.resend_after);
        entry.due = match class {
            InsertRejectionClass::AlreadyImported => return,
            InsertRejectionClass::PermanentInvalid if entry.is_validity => now + self.validity_hold,
            InsertRejectionClass::PermanentInvalid
            | InsertRejectionClass::ReplacementUnderpriced => now + slow_retry,
            InsertRejectionClass::DiscardedOnInsert => {
                entry.discard_retries = entry.discard_retries.saturating_add(1);
                if entry.discard_retries > MAX_DISCARD_RETRIES {
                    now + slow_retry
                } else {
                    let base = self.resend_after.saturating_mul(2).max(Duration::from_secs(2));
                    let shift = u32::from(entry.discard_retries - 1);
                    now + base.saturating_mul(1 << shift).min(slow_retry)
                }
            }
            InsertRejectionClass::HeadDependentInvalid => {
                entry.head_skew_retries = entry.head_skew_retries.saturating_add(1);
                if entry.head_skew_retries > MAX_HEAD_SKEW_RETRIES {
                    now + slow_retry
                } else {
                    let shift = 2 * u32::from(entry.head_skew_retries - 1);
                    now + Duration::from_millis(500).saturating_mul(1 << shift)
                }
            }
            InsertRejectionClass::Transient => entry.sent + self.resend_after,
        };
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

    /// Drops entries neither looked up nor sent since `read_started` that are `resend_after` past
    /// their due time at `now`. Called after each full read, which looks up every pooled
    /// transaction.
    pub(super) fn prune_expired(&mut self, read_started: Instant, now: Instant) {
        let resend_after = self.resend_after;
        let validity_hold = self.validity_hold;
        self.seen.retain(|_, entry| {
            if entry.looked_up >= read_started || now < entry.due + resend_after {
                return true;
            }
            // Keep backed-off retry counters across backpressure pauses until `validity_hold`
            // elapses so probe caps cannot reset to 0 mid-storm while memory stays bounded.
            (entry.discard_retries > 0 || entry.head_skew_retries > 0)
                && now < entry.sent + validity_hold + resend_after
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

    /// Every rejection that can still clear retries a validity transaction as often as a standard
    /// one: after its bounded probes, every `SLOW_RETRY`.
    #[test]
    fn recoverable_rejections_fall_back_to_the_slow_retry_for_every_transaction() {
        const RESEND_AFTER: Duration = Duration::from_millis(200);
        let secs = Duration::from_secs;
        for (class, probes) in [
            (InsertRejectionClass::ReplacementUnderpriced, vec![]),
            (InsertRejectionClass::DiscardedOnInsert, vec![secs(2), secs(4)]),
            (
                InsertRejectionClass::HeadDependentInvalid,
                vec![Duration::from_millis(500), secs(2), secs(8)],
            ),
        ] {
            for is_validity in [false, true] {
                let mut tracker = RecentlySent::new(RESEND_AFTER, HOLD);
                let hash = B256::random();
                let mut now = Instant::now();
                for delay in probes.iter().copied().chain([SLOW_RETRY, SLOW_RETRY]) {
                    tracker.mark_sent_at(hash, is_validity, now);
                    tracker.mark_rejected(&hash, class, now);
                    let due = now + delay;
                    assert!(
                        tracker.was_recently_sent_at(&hash, due - Duration::from_millis(1)),
                        "{class:?} (validity: {is_validity}) is due before {delay:?}"
                    );
                    assert!(
                        !tracker.was_recently_sent_at(&hash, due),
                        "{class:?} (validity: {is_validity}) is still held after {delay:?}"
                    );
                    now = due;
                }
            }
        }
    }

    /// With the default 4s window, discard probes stay at or below the slow retry interval.
    #[test]
    fn discard_probes_scale_with_the_resend_window() {
        let mut tracker = RecentlySent::new(Duration::from_secs(4), HOLD);
        let hash = B256::random();
        let t0 = Instant::now();
        tracker.mark_sent_at(hash, false, t0);
        for delay in [Duration::from_secs(8), Duration::from_secs(16), SLOW_RETRY] {
            tracker.mark_rejected(&hash, InsertRejectionClass::DiscardedOnInsert, t0);
            assert_eq!(tracker.resend_due(&hash), Some(t0 + delay));
        }
    }

    #[test]
    fn a_permanent_rejection_holds_only_that_validity_hash() {
        let mut tracker = RecentlySent::new(WINDOW, HOLD);
        let (validity, standard, replacement) = (B256::random(), B256::random(), B256::random());
        let t0 = Instant::now();
        for (hash, is_validity) in [(validity, true), (standard, false)] {
            tracker.mark_sent_at(hash, is_validity, t0);
            tracker.mark_rejected(&hash, InsertRejectionClass::PermanentInvalid, t0);
        }

        assert!(tracker.was_recently_sent_at(&validity, t0 + HOLD - Duration::from_millis(1)));
        assert!(!tracker.was_recently_sent_at(&validity, t0 + HOLD));
        assert!(
            !tracker.was_recently_sent_at(&standard, t0 + SLOW_RETRY),
            "a standard transaction keeps retrying so reorged nonce chains self-heal"
        );
        assert!(
            !tracker.was_recently_sent_at(&replacement, t0),
            "a fee-bumped replacement has a new hash and forwards immediately"
        );
    }

    #[test]
    fn retry_counters_survive_a_backpressure_prune() {
        let mut tracker = RecentlySent::new(Duration::from_millis(200), HOLD);
        let validity = B256::random();
        let t0 = Instant::now();

        // Backed-off validity retries survive pruning past `due + resend_after`, and head-skew
        // retries do not consume the discard probe budget.
        tracker.mark_sent_at(validity, true, t0);
        tracker.mark_rejected(&validity, InsertRejectionClass::HeadDependentInvalid, t0);
        tracker.mark_rejected(&validity, InsertRejectionClass::DiscardedOnInsert, t0);
        // Advance past `due + resend_after` (2s + 200ms) without re-sending (simulating backpressure).
        tracker.prune_expired(t0 + Duration::from_secs(5), t0 + Duration::from_secs(5));
        assert!(tracker.was_sent(&validity), "backed-off entry keeps retry count across prune");
        tracker.mark_rejected(
            &validity,
            InsertRejectionClass::DiscardedOnInsert,
            t0 + Duration::from_secs(5),
        );
        assert_eq!(
            tracker.resend_due(&validity),
            Some(t0 + Duration::from_secs(9)),
            "second discard probe uses 4s backoff independently of earlier head-skew retry"
        );
    }
}
