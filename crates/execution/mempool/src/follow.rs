//! Following the chain: applying a block's changes in either direction, and the next block's
//! environment. Both go through one path that sets values and visits the conditions they flip.

use alloy_primitives::{B256, TxHash, U256, map::HashSet};

use crate::{
    AccountIdx, Alert, Block, CondKind, CondRef, Direction, Effects, EntryId, Env, Key, LaneId,
    LaneIdx, LaneKey, LiveCond, Pool, Removal,
};

impl<T> Pool<T> {
    /// Applies `block`, a child of the head, then sets `env` as the environment of the block
    /// after it.
    ///
    /// # Panics
    ///
    /// If `block` is not a child of the head: the caller walks parent links, so this is a bug
    /// in the caller.
    pub fn extend(&mut self, block: &Block, env: Env) -> Effects<T> {
        assert_eq!(block.parent, self.head.hash, "extended block must be a child of the head");
        self.head = block.id;
        self.step(block, Direction::Extend, env)
    }

    /// Undoes `block`, the head, then sets `env` as the environment of the block after its
    /// parent.
    ///
    /// # Panics
    ///
    /// If `block` is not the head: the caller walks parent links, so this is a bug in the
    /// caller.
    pub fn rewind(&mut self, block: &Block, env: Env) -> Effects<T> {
        assert_eq!(block.id, self.head, "rewound block must be the head");
        self.head = block.parent_id();
        self.step(block, Direction::Rewind, env)
    }

    /// Replaces the environment of the next block, for example with a build's real attributes.
    pub fn set_env(&mut self, env: Env) -> Effects<T> {
        let mut fx = Effects::default();
        self.apply_env(env, &mut fx);
        self.settle(&mut fx);
        fx
    }

    /// Parks a transaction the builder failed to include on `parent` without a reason its own
    /// block explains.
    pub fn report(&mut self, parent: B256, hash: TxHash) -> Effects<T> {
        let mut fx = Effects::default();
        if parent == self.head.hash
            && let Some(&id) = self.by_hash.get(&hash)
            && !self.entries[id].unexplained
        {
            let entry = &mut self.entries[id];
            entry.unexplained = true;
            let lane = entry.lane;
            self.unexplained.insert(id);
            self.touch_lane(lane);
            fx.alert(Alert::Unexplained(hash));
        }
        self.settle(&mut fx);
        fx
    }

    /// Moves across `block` in `direction`, then sets the environment of the next block.
    fn step(&mut self, block: &Block, direction: Direction, env: Env) -> Effects<T> {
        let mut fx = Effects::default();
        let track_unexplained = !self.unexplained.is_empty();
        let mut changed_keys = HashSet::<Key>::default();
        let mut moved_lanes = HashSet::<LaneIdx>::default();
        let mut doomed = Vec::new();
        let mut recheck = Vec::new();

        for (address, change) in &block.changes.accounts {
            let (expected, value) = change.toward(direction);
            if track_unexplained && expected != value {
                changed_keys.extend([Key::Balance(*address), Key::Nonce(*address)]);
            }
            if let Some(&id) = self.account_ids.get(address) {
                let account = &mut self.accounts[id];
                if account.state != expected {
                    fx.alert(Alert::Diverged(Key::Balance(*address)));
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
            self.set_lane_next(LaneId::account(*address), value.nonce, &mut moved_lanes);
            let balance = (expected.balance, value.balance);
            self.set_value(Key::Balance(*address), balance, &mut doomed, &mut fx);
            let nonce = (U256::from(expected.nonce), U256::from(value.nonce));
            self.set_value(Key::Nonce(*address), nonce, &mut doomed, &mut fx);
        }
        for (slot, change) in &block.changes.storage {
            let (expected, value) = change.toward(direction);
            if track_unexplained && expected != value {
                changed_keys.insert(Key::Storage(*slot));
            }
            self.set_value(Key::Storage(*slot), (expected, value), &mut doomed, &mut fx);
        }
        for (lane, change) in &block.changes.sequences {
            if !lane.key.is_zero() {
                self.set_lane_next(*lane, change.toward(direction).1, &mut moved_lanes);
            }
        }

        let included: HashSet<TxHash> = match direction {
            Direction::Extend => block.txs.iter().copied().collect(),
            Direction::Rewind => HashSet::default(),
        };
        let consumed = |pool: &Self, id: EntryId| {
            if included.contains(&pool.entries[id].hash) {
                Removal::Included
            } else {
                Removal::SlotConsumed
            }
        };
        for &lane in &moved_lanes {
            while let Some(state) = self.lanes.get(lane)
                && let (Some(&first), Some(next)) = (state.txs.front(), state.next)
                && self.entries[first].nonce < next
            {
                let reason = consumed(self, first);
                self.unlink(first, reason, &mut fx);
            }
        }
        if direction == Direction::Extend {
            for id in &block.onces {
                if let Some(&lane) = self.lane_ids.get(&LaneKey::Once(*id))
                    && let Some(&entry) = self.lanes[lane].txs.front()
                {
                    let reason = consumed(self, entry);
                    self.unlink(entry, reason, &mut fx);
                }
            }
        }

        for account in recheck {
            let Some(state) = self.accounts.get(account) else { continue };
            let charged: Vec<EntryId> = state.charged.iter().map(|(id, _)| *id).collect();
            for id in charged {
                if self.entries.get(id).is_some() {
                    self.unlink(id, Removal::Recheck, &mut fx);
                }
            }
        }

        if track_unexplained {
            self.release_unexplained(|pool, id| {
                let entry = &pool.entries[id];
                moved_lanes.contains(&entry.lane)
                    || entry.charges.iter().any(|live| {
                        changed_keys.contains(&Key::Balance(pool.accounts[live.account].address))
                    })
                    || entry.conds.iter().any(|live| changed_keys.contains(&live.pred.key))
            });
        }
        self.bury(doomed, &mut fx);
        self.apply_env(env, &mut fx);
        self.settle(&mut fx);
        fx
    }

    /// Clears [`crate::Wait::Unexplained`] on the transactions `released` selects.
    fn release_unexplained(&mut self, released: impl Fn(&Self, EntryId) -> bool) {
        let released: Vec<EntryId> =
            self.unexplained.iter().copied().filter(|id| released(self, *id)).collect();
        for id in released {
            self.unexplained.remove(&id);
            self.entries[id].unexplained = false;
            let lane = self.entries[id].lane;
            self.touch_lane(lane);
        }
    }

    fn set_lane_next(&mut self, lane: LaneId, next: u64, moved: &mut HashSet<LaneIdx>) {
        let Some(&id) = self.lane_ids.get(&LaneKey::Nonce(lane)) else { return };
        let state = &mut self.lanes[id];
        if state.next != Some(next) {
            state.next = Some(next);
            moved.insert(id);
            self.touch_lane(id);
        }
    }

    /// Sets a watched value and updates the conditions it flips. `values` holds the value the
    /// pool should hold before the change, where a difference raises an alert, and the new
    /// value. Transactions the change expired or made flap too often are pushed to `doomed`.
    fn set_value(
        &mut self,
        key: Key,
        (expected, value): (U256, U256),
        doomed: &mut Vec<(EntryId, Removal)>,
        fx: &mut Effects<T>,
    ) {
        let mut flipped = Vec::new();
        let Some(old) = self.watches.set(key, value, &mut flipped) else { return };
        if old != expected {
            fx.alert(Alert::Diverged(key));
        }
        flipped.sort_unstable();
        for run in flipped.chunk_by(|a: &CondRef, b: &CondRef| a.entry == b.entry) {
            let id = run[0].entry;
            let max_flips = self.config.max_flips.get();
            let entry = &mut self.entries[id];
            let user_holds = |conds: &[LiveCond]| {
                conds
                    .iter()
                    .filter(|live| live.kind == CondKind::User && live.pred.key == key)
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
            let expired =
                entry.conds.iter().any(|live| live.pred.key == key && live.pred.expired(value));
            if expired {
                doomed.push((id, Removal::Expired));
            } else if entry.flips >= max_flips {
                doomed.push((id, Removal::Flapping));
            }
            let lane = entry.lane;
            self.touch_lane(lane);
        }
    }

    /// Removes the transactions a value change condemned, once each, with the first reason in
    /// [`Removal`] order.
    fn bury(&mut self, mut doomed: Vec<(EntryId, Removal)>, fx: &mut Effects<T>) {
        doomed.sort_unstable();
        doomed.dedup_by_key(|(id, _)| *id);
        for (id, reason) in doomed {
            if self.entries.get(id).is_some() {
                self.unlink(id, reason, fx);
            }
        }
    }

    /// Sets the environment of the next block.
    fn apply_env(&mut self, env: Env, fx: &mut Effects<T>) {
        let old = self.env;
        self.env = env;
        if old.prices != env.prices {
            for entry in self.entries.values_mut() {
                for live in &mut entry.charges {
                    live.cost = live.cost_at(&entry.fees, &env.prices);
                }
            }
            let accounts: Vec<AccountIdx> = self.accounts.ids().collect();
            for id in accounts {
                self.touch_account(id);
            }
        }
        if old.base_fee != env.base_fee {
            for id in self.order.set_base_fee(env.base_fee) {
                let entry = &mut self.entries[id];
                let old_place = entry.place;
                let place = self.order.place(
                    old_place.budget,
                    old_place.status,
                    entry.terms,
                    entry.nonce,
                    id,
                );
                self.order.remove(old_place);
                self.order.insert(place);
                entry.place = place;
            }
        }
        let mut doomed = Vec::new();
        for key in Env::KEYS {
            if let (Some(expected), Some(value)) = (old.value(key), env.value(key)) {
                self.set_value(key, (expected, value), &mut doomed, fx);
            }
        }
        self.bury(doomed, fx);
    }
}
