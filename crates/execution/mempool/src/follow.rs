//! Following the chain: applying a block's changes in either direction, and the next block's
//! environment. Both go through one path that sets values and visits the conditions they flip.

use alloy_primitives::{Address, B256, TxHash, U256, map::HashSet};

use crate::{
    Alert, Block, CondKind, CondRef, Direction, Effects, EntryId, Env, Key, LaneId, LaneIdx,
    LaneKey, Pool, Removal,
};

/// Scratch state of one chain step.
#[derive(Debug, Default)]
pub struct StepScratch {
    flipped: Vec<CondRef>,
    doomed: Vec<(EntryId, Removal)>,
    moved_lanes: Vec<LaneIdx>,
    changed_keys: HashSet<Key>,
    changed_accounts: HashSet<Address>,
}

impl<T> Pool<T> {
    /// Moves the head across `block` and sets the environment of the next block.
    ///
    /// # Panics
    ///
    /// If `block` does not extend the head (extend) or is not the head (rewind): the caller walks
    /// parent links, so this is a bug in the caller.
    pub(crate) fn step(
        &mut self,
        block: &Block,
        direction: Direction,
        env: Env,
        fx: &mut Effects<T>,
    ) {
        match direction {
            Direction::Extend => {
                assert_eq!(
                    block.parent, self.head.hash,
                    "extended block must be a child of the head"
                );
                self.head = block.id;
            }
            Direction::Rewind => {
                assert_eq!(block.id, self.head, "rewound block must be the head");
                self.head = block.parent_id();
            }
        }
        let track_unexplained = !self.unexplained.is_empty();
        let mut scratch = StepScratch::default();
        let mut recheck = Vec::new();

        for (address, change) in &block.changes.accounts {
            let (expected, value) = change.toward(direction);
            if track_unexplained && expected != value {
                scratch.changed_accounts.insert(*address);
                scratch.changed_keys.extend([Key::Balance(*address), Key::Nonce(*address)]);
            }
            if let Some(&id) = self.account_ids.get(address) {
                let account = &mut self.accounts[id.0];
                if account.state != expected {
                    fx.alerts.push(Alert::Diverged(Key::Balance(*address)));
                }
                let balance_changed = account.state.balance != value.balance;
                if account.state.code_hash != value.code_hash {
                    recheck.push(id);
                }
                account.state = value;
                if balance_changed {
                    self.touch_account(id);
                }
            }
            self.set_lane_next(LaneId::account(*address), value.nonce, &mut scratch);
            self.set_value(
                Key::Balance(*address),
                expected.balance,
                value.balance,
                &mut scratch,
                fx,
            );
            let (expected_nonce, nonce) = (U256::from(expected.nonce), U256::from(value.nonce));
            self.set_value(Key::Nonce(*address), expected_nonce, nonce, &mut scratch, fx);
        }
        for (slot, change) in &block.changes.storage {
            let (expected, value) = change.toward(direction);
            if track_unexplained && expected != value {
                scratch.changed_keys.insert(Key::Storage(*slot));
            }
            self.set_value(Key::Storage(*slot), expected, value, &mut scratch, fx);
        }
        for (lane, change) in &block.changes.sequences {
            if !lane.key.is_zero() {
                self.set_lane_next(*lane, change.toward(direction).1, &mut scratch);
            }
        }

        let included: HashSet<TxHash> = match direction {
            Direction::Extend => block.txs.iter().copied().collect(),
            Direction::Rewind => HashSet::default(),
        };
        let consumed = |pool: &Self, id: EntryId| {
            if included.contains(&pool.entries[id.0].hash) {
                Removal::Included
            } else {
                Removal::SlotConsumed
            }
        };
        for &lane in &scratch.moved_lanes {
            while let Some(state) = self.lanes.get(lane.0)
                && let (Some(&first), Some(next)) = (state.txs.front(), state.next)
                && self.entries[first.0].nonce < next
            {
                let reason = consumed(self, first);
                self.unlink(first, reason, fx);
            }
        }
        if direction == Direction::Extend {
            for id in &block.onces {
                self.consume_once(*id, &consumed, fx);
            }
        }

        for account in recheck {
            let Some(state) = self.accounts.get(account.0) else { continue };
            let charged: Vec<EntryId> = state.charged.iter().map(|(id, _)| *id).collect();
            for id in charged {
                if self.entries.get(id.0).is_some() {
                    self.unlink(id, Removal::Recheck, fx);
                }
            }
        }

        if track_unexplained {
            self.release_unexplained(&scratch);
        }
        let doomed = core::mem::take(&mut scratch.doomed);
        self.bury(doomed, fx);
        self.set_env(env, fx);
    }

    fn consume_once(
        &mut self,
        id: B256,
        consumed: &impl Fn(&Self, EntryId) -> Removal,
        fx: &mut Effects<T>,
    ) {
        let Some(&lane) = self.lane_ids.get(&LaneKey::Once(id)) else { return };
        if let Some(&entry) = self.lanes[lane.0].txs.front() {
            let reason = consumed(self, entry);
            self.unlink(entry, reason, fx);
        }
    }

    /// Clears [`crate::Wait::Unexplained`] on transactions whose lane nonce, charged balances or
    /// condition values changed: the only events that can change the builder's verdict.
    fn release_unexplained(&mut self, scratch: &StepScratch) {
        let released: Vec<EntryId> = self
            .unexplained
            .iter()
            .copied()
            .filter(|id| {
                let entry = &self.entries[id.0];
                scratch.moved_lanes.contains(&entry.lane)
                    || entry.charges.iter().any(|live| {
                        scratch.changed_accounts.contains(&self.accounts[live.account.0].address)
                    })
                    || entry
                        .conds
                        .iter()
                        .any(|live| scratch.changed_keys.contains(&live.cond.subject.key()))
            })
            .collect();
        for id in released {
            self.unexplained.remove(&id);
            self.entries[id.0].unexplained = false;
            let lane = self.entries[id.0].lane;
            self.touch_lane(lane);
        }
    }

    fn set_lane_next(&mut self, lane: LaneId, next: u64, scratch: &mut StepScratch) {
        let Some(&id) = self.lane_ids.get(&LaneKey::Nonce(lane)) else { return };
        let state = &mut self.lanes[id.0];
        if state.next != Some(next) {
            state.next = Some(next);
            scratch.moved_lanes.push(id);
            self.touch_lane(id);
        }
    }

    /// Sets a watched value and updates the conditions it flips. `expected` is the value the
    /// pool should hold before the change; a difference raises an alert.
    fn set_value(
        &mut self,
        key: Key,
        expected: U256,
        value: U256,
        scratch: &mut StepScratch,
        fx: &mut Effects<T>,
    ) {
        scratch.flipped.clear();
        let Some(old) = self.watches.set(key, value, &mut scratch.flipped) else { return };
        if old != expected {
            fx.alerts.push(Alert::Diverged(key));
        }
        if scratch.flipped.is_empty() {
            return;
        }
        scratch.flipped.sort_unstable();
        let flipped = core::mem::take(&mut scratch.flipped);
        for run in flipped.chunk_by(|a, b| a.entry == b.entry) {
            let id = run[0].entry;
            let max_flips = self.config.max_flips;
            let entry = &mut self.entries[id.0];
            let user_holds = |conds: &[crate::LiveCond]| {
                conds
                    .iter()
                    .filter(|live| live.kind == CondKind::User && live.cond.subject.key() == key)
                    .all(|live| live.holds)
            };
            let before = user_holds(&entry.conds);
            for cond in run {
                let live = &mut entry.conds[cond.index as usize];
                live.holds = !live.holds;
                match live.kind {
                    CondKind::BaseFee => entry.below_base_fee = !live.holds,
                    CondKind::Builtin | CondKind::User if live.holds => entry.unmet -= 1,
                    CondKind::Builtin | CondKind::User => entry.unmet += 1,
                }
            }
            if user_holds(&entry.conds) != before {
                entry.flips = entry.flips.saturating_add(1);
            }
            let expired = key.is_monotone()
                && entry.conds.iter().any(|live| {
                    live.cond.subject.key() == key
                        && live.test.fails_from(live.cond.subject.field().read(value))
                });
            if expired {
                scratch.doomed.push((id, Removal::Expired));
            } else if entry.flips >= max_flips {
                scratch.doomed.push((id, Removal::Flapping));
            }
            let lane = entry.lane;
            self.touch_lane(lane);
        }
        scratch.flipped = flipped;
    }

    /// Removes the transactions a value change condemned, once each.
    fn bury(&mut self, mut doomed: Vec<(EntryId, Removal)>, fx: &mut Effects<T>) {
        doomed.sort_unstable();
        doomed.dedup_by_key(|(id, _)| *id);
        for (id, reason) in doomed {
            if self.entries.get(id.0).is_some() {
                self.unlink(id, reason, fx);
            }
        }
    }

    /// Sets the environment of the next block.
    pub(crate) fn set_env(&mut self, env: Env, fx: &mut Effects<T>) {
        let old = self.env;
        self.env = env;
        if old.prices != env.prices {
            for entry in self.entries.values_mut() {
                for live in &mut entry.charges {
                    live.cost = live.charge.cost(&entry.fees, &env.prices);
                }
            }
            let accounts: Vec<u32> = self.accounts.iter().map(|(id, _)| id).collect();
            for id in accounts {
                self.touch_account(crate::AccountIdx(id));
            }
        }
        if old.base_fee != env.base_fee {
            for id in self.order.set_base_fee(env.base_fee) {
                let entry = &mut self.entries[id.0];
                let old_place = entry.place.expect("filed entry");
                let place = self.order.place(
                    old_place.budget,
                    old_place.status,
                    entry.terms,
                    entry.nonce,
                    id,
                );
                self.order.remove(old_place);
                self.order.insert(place);
                entry.place = Some(place);
            }
        }
        let mut scratch = StepScratch::default();
        for key in Env::KEYS {
            let (expected, value) = (old.value(key), env.value(key));
            if let (Some(expected), Some(value)) = (expected, value) {
                self.set_value(key, expected, value, &mut scratch, fx);
            }
        }
        self.bury(scratch.doomed, fx);
    }

    /// Parks a transaction the builder failed to include without a reason its block explains.
    pub(crate) fn report(&mut self, parent: B256, hash: TxHash, fx: &mut Effects<T>) {
        if parent != self.head.hash {
            return;
        }
        let Some(&id) = self.by_hash.get(&hash) else { return };
        let entry = &mut self.entries[id.0];
        if entry.unexplained {
            return;
        }
        entry.unexplained = true;
        let lane = entry.lane;
        self.unexplained.insert(id);
        self.touch_lane(lane);
        fx.alerts.push(Alert::Unexplained(hash));
    }
}
