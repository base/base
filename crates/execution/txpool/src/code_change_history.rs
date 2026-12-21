//! Bounded history tracking recent account code-change epochs for validity
//! pool consistency checks.

use alloy_primitives::{Address, map::HashMap};

/// Number of code-change batches whose changed accounts stay recorded for
/// ordering validity admissions against their validation snapshots.
pub const RECENT_CODE_CHANGE_BATCHES: usize = 8;

/// Hard cap on distinct accounts retained in the recent code-change history.
/// Overflow drops the history and marks the batch epoch so validations from
/// earlier epochs fail closed.
pub const MAX_RECENT_CODE_CHANGES: usize = 16_384;

/// Tracks the code-change epoch and the bounded set of accounts recently
/// changed, so a validity admission can be ordered against its validation
/// snapshot.
#[derive(Debug, Default)]
pub struct CodeChangeHistory {
    /// Advanced by every batch that records changed account code, so a
    /// validation can be ordered against code changes it may not have seen.
    code_epoch: u64,
    /// Each account whose code changed in a retained batch, and the epoch it
    /// last changed at. Pruned every [`RECENT_CODE_CHANGE_BATCHES`] epochs.
    recent_code_changes: HashMap<Address, u64>,
    /// Epoch of the latest code-change batch whose history overflowed the
    /// entry cap, if any. Validations from earlier epochs fail closed.
    code_change_overflow_epoch: Option<u64>,
}

impl CodeChangeHistory {
    /// The current code-change epoch. Read it before validating a transaction
    /// and pass it to [`Self::sender_code_changed_since`].
    pub const fn epoch(&self) -> u64 {
        self.code_epoch
    }

    /// Number of accounts currently retained in the recent code-change history.
    pub fn len(&self) -> usize {
        self.recent_code_changes.len()
    }

    /// Whether the recent code-change history currently retains no accounts.
    pub fn is_empty(&self) -> bool {
        self.recent_code_changes.is_empty()
    }

    /// Allocated entry capacity of the retained code-change map.
    pub fn capacity(&self) -> usize {
        self.recent_code_changes.capacity()
    }

    /// Records a batch of accounts whose code changed and advances the code
    /// epoch. Pruning is batched so the map holds at most two windows; a hard
    /// entry cap fails closed by dropping the history and recording the
    /// overflow epoch.
    pub fn apply_code_changes(&mut self, addresses: impl IntoIterator<Item = Address>) {
        let mut addresses = addresses.into_iter().peekable();
        if addresses.peek().is_none() {
            return;
        }
        self.code_epoch += 1;
        if self.code_epoch.is_multiple_of(RECENT_CODE_CHANGE_BATCHES as u64) {
            let oldest_retained = self.code_epoch - RECENT_CODE_CHANGE_BATCHES as u64;
            self.recent_code_changes.retain(|_, changed| *changed > oldest_retained);
            self.recent_code_changes.shrink_to_fit();
        }
        for address in addresses {
            if let Some(changed) = self.recent_code_changes.get_mut(&address) {
                *changed = self.code_epoch;
            } else if self.recent_code_changes.len() >= MAX_RECENT_CODE_CHANGES {
                self.recent_code_changes.clear();
                self.recent_code_changes.shrink_to_fit();
                self.code_change_overflow_epoch = Some(self.code_epoch);
                return;
            } else {
                self.recent_code_changes.insert(address, self.code_epoch);
            }
        }
    }

    /// Distrusts every validation in flight, for when a code change may have
    /// gone unrecorded.
    pub fn forget_code_changes(&mut self) {
        self.code_epoch += RECENT_CODE_CHANGE_BATCHES as u64 + 1;
        self.recent_code_changes.clear();
        self.recent_code_changes.shrink_to_fit();
        self.code_change_overflow_epoch = None;
    }

    /// Whether the code of `sender` changed after `epoch`, or whether changes
    /// since then are no longer retained.
    pub fn sender_code_changed_since(&self, sender: Address, epoch: u64) -> bool {
        if self.code_epoch.saturating_sub(epoch) > RECENT_CODE_CHANGE_BATCHES as u64 {
            return true;
        }
        if self.code_change_overflow_epoch.is_some_and(|overflowed| overflowed > epoch) {
            return true;
        }
        self.recent_code_changes.get(&sender).is_some_and(|changed| *changed > epoch)
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, U256};

    use super::*;

    #[test]
    fn code_changes_are_retained_for_a_bounded_window() {
        let mut history = CodeChangeHistory::default();
        let sender = Address::repeat_byte(0x11);
        let other = Address::repeat_byte(0x42);

        history.apply_code_changes([]);
        assert_eq!(history.epoch(), 0, "an empty batch changes nothing");

        history.apply_code_changes([sender]);
        assert_eq!(history.epoch(), 1);
        assert!(history.sender_code_changed_since(sender, 0));
        assert!(!history.sender_code_changed_since(other, 0));
        assert!(
            !history.sender_code_changed_since(sender, 1),
            "a change at the captured epoch was observed by that validation"
        );

        for i in 1..=(3 * RECENT_CODE_CHANGE_BATCHES) {
            history.apply_code_changes([Address::repeat_byte(i as u8)]);
        }
        assert!(history.len() <= 2 * RECENT_CODE_CHANGE_BATCHES);
        assert!(
            history.sender_code_changed_since(sender, 2),
            "a validation older than the retained window is rejected conservatively"
        );

        let before_forget = history.epoch();
        history.forget_code_changes();
        assert!(history.is_empty());
        assert!(history.epoch() > before_forget);
        assert!(history.sender_code_changed_since(other, before_forget));
    }

    #[test]
    fn code_change_history_enforces_entry_cap_and_fails_closed() {
        let mut history = CodeChangeHistory::default();
        let cap = MAX_RECENT_CODE_CHANGES;
        let addresses = (0..=cap).map(|i| Address::from_word(B256::from(U256::from(i as u64 + 1))));
        history.apply_code_changes(addresses);

        assert_eq!(history.epoch(), 1);
        assert!(history.is_empty(), "overflow drops the history");
        assert!(history.capacity() < cap, "capacity shrinks after overflow");
        assert!(history.sender_code_changed_since(Address::repeat_byte(0xEE), 0));
        assert!(!history.sender_code_changed_since(Address::repeat_byte(0xEE), 1));
    }

    #[test]
    fn code_change_history_shrinks_capacity_after_retention_spike() {
        let mut history = CodeChangeHistory::default();
        history.apply_code_changes(
            (0..MAX_RECENT_CODE_CHANGES)
                .map(|i| Address::from_word(B256::from(U256::from(i as u64 + 1)))),
        );
        let peak_capacity = history.capacity();
        assert!(peak_capacity >= MAX_RECENT_CODE_CHANGES);

        for _ in 0..(2 * RECENT_CODE_CHANGE_BATCHES) {
            history.apply_code_changes([Address::repeat_byte(0xF0)]);
        }

        assert!(history.len() <= 1);
        assert!(history.capacity() < peak_capacity);
        let latest_epoch = history.epoch();
        assert!(history.sender_code_changed_since(Address::repeat_byte(0xF0), latest_epoch - 1));
        assert!(!history.sender_code_changed_since(Address::repeat_byte(0xF1), latest_epoch - 1));
    }
}
