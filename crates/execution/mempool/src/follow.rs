//! Following the chain: applying a block's changes in either direction, and the next block's
//! environment. Both go through one path that sets values and visits the conditions they flip.

use std::sync::Arc;

use alloy_eips::BlockNumHash;
use alloy_primitives::{B256, TxHash, U256, map::HashSet};

use crate::{
    AccountIdx, Alert, Block, ConditionKind, ConditionRef, Direction, Effects, EntryId, Env, Key,
    LaneKey, Pool, Removal, Removed, Status,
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

    /// Drops every transaction, with [`Removal::Resync`], and starts again at `head`, a block
    /// that does not follow the pool's blocks, for a next block with environment `env`. For when
    /// the pool lost track of the chain: the values it tracks may be from another chain. The
    /// caller checks each dropped transaction again at `head`, and each returns as a new arrival.
    pub fn restart(&mut self, head: BlockNumHash, env: Env) -> Effects<T> {
        let mut fx = Effects::default();
        fx.removed = self
            .entries
            .iter()
            .map(|(_, entry)| Removed {
                hash: entry.hash,
                tx: Arc::clone(&entry.tx),
                reason: Removal::Resync,
            })
            .collect();
        fx.wake = self
            .lanes
            .iter()
            .filter_map(|(_, lane)| lane.wakeable)
            .map(|(hash, ..)| (hash, None))
            .collect();
        *self = Self::new(self.config, head, env);
        fx
    }

    /// Records that a build on `parent` woke a Parked transaction and left it out because its
    /// conditions did not hold when it came up. It is not woken again until it has been Ready
    /// at a head, so a build evaluates a woken transaction at most once until then, however its
    /// keys move. A report on another parent, or about a transaction that is not Parked, is
    /// ignored.
    pub fn left_out(&mut self, parent: B256, hash: TxHash) -> Effects<T> {
        let mut fx = Effects::default();
        if parent == self.head.hash
            && let Some(&id) = self.by_hash.get(&hash)
            && self.entries[id].status() == Status::Parked
        {
            let entry = &mut self.entries[id];
            entry.left_out = true;
            let lane = entry.lane;
            self.touch_lane(lane);
        }
        self.settle(&mut fx);
        fx
    }

    /// Moves across `block` in `direction`, then sets the environment of the next block.
    fn step(&mut self, block: &Block, direction: Direction, env: Env) -> Effects<T> {
        let mut fx = Effects::default();
        // The lanes whose next nonce moved: a sender's account nonce, or a nonce channel's word.
        let mut moved_lanes = Vec::new();
        let mut doomed = Vec::new();
        let mut code_changed = Vec::new();

        for (address, change) in &block.changes.accounts {
            let (expected, value) = change.toward(direction);
            if let Some(&id) = self.account_ids.get(address) {
                let account = &mut self.accounts[id];
                if account.state.balance != expected.balance {
                    fx.alert(Alert::Diverged(Key::Balance(*address)));
                }
                if account.state.nonce != expected.nonce {
                    fx.alert(Alert::Diverged(Key::Nonce(*address)));
                }
                if account.state.code_hash != expected.code_hash {
                    fx.alert(Alert::CodeDiverged(*address));
                }
                let balance_changed = account.state.balance != value.balance;
                let nonce_moved = account.state.nonce != value.nonce;
                if account.state.code_hash != value.code_hash {
                    code_changed.push(id);
                }
                account.state = value;
                if balance_changed {
                    self.touch_account(id);
                }
                if nonce_moved && let Some(&lane) = self.lane_ids.get(&LaneKey::Nonce(*address)) {
                    moved_lanes.push(lane);
                    self.touch_lane(lane);
                }
            }
            let balance = (expected.balance, value.balance);
            self.set_value(Key::Balance(*address), balance, &mut doomed, &mut fx);
            let nonce = (U256::from(expected.nonce), U256::from(value.nonce));
            self.set_value(Key::Nonce(*address), nonce, &mut doomed, &mut fx);
        }
        for (slot, change) in &block.changes.storage {
            let (expected, value) = change.toward(direction);
            if let Some(&lane) = self.lane_ids.get(&LaneKey::Channel(*slot)) {
                let state = &mut self.lanes[lane];
                if state.next_nonce != expected.saturating_to::<u64>() {
                    fx.alert(Alert::Diverged(Key::Storage(*slot)));
                }
                let next = value.saturating_to::<u64>();
                if state.next_nonce != next {
                    state.next_nonce = next;
                    moved_lanes.push(lane);
                    self.touch_lane(lane);
                }
            }
            self.set_value(Key::Storage(*slot), (expected, value), &mut doomed, &mut fx);
        }

        let included: HashSet<TxHash> = match direction {
            Direction::Extend => block.txs.iter().copied().collect(),
            Direction::Rewind => HashSet::default(),
        };
        let consumed = |pool: &Self, id: EntryId| {
            if included.contains(&pool.entries[id].hash) {
                Removal::Included
            } else {
                Removal::ReplaySlotConsumed
            }
        };
        for lane in moved_lanes {
            while let Some(state) = self.lanes.get(lane)
                && let (Some(&first), Some(next)) = (state.txs.front(), self.lane_next_nonce(state))
                && self.entries[first].nonce < next
            {
                let reason = consumed(self, first);
                self.remove(first, reason, &mut fx);
            }
        }
        if direction == Direction::Extend {
            for id in &block.one_time_ids {
                if let Some(&lane) = self.lane_ids.get(&LaneKey::OneTimeId(*id))
                    && let Some(&entry) = self.lanes[lane].txs.front()
                {
                    let reason = consumed(self, entry);
                    self.remove(entry, reason, &mut fx);
                }
            }
        }

        // A check reads its sender's code: a transaction whose sender's code changed is checked
        // again, and returns as a new arrival.
        for account in code_changed {
            let Some(state) = self.accounts.get(account) else { continue };
            let sent: Vec<EntryId> =
                state.charged.iter().filter(|(_, index)| *index == 0).map(|(id, _)| *id).collect();
            for id in sent {
                self.remove(id, Removal::Resync, &mut fx);
            }
        }

        self.bury(doomed, &mut fx);
        self.apply_env(env, &mut fx);
        self.settle(&mut fx);
        fx
    }

    /// Sets a watched value and updates the conditions it flips. `values` holds the value the
    /// pool should hold before the change, where a difference raises an alert, and the new
    /// value. Transactions the change expired are pushed to `doomed`.
    fn set_value(
        &mut self,
        key: Key,
        (expected, value): (U256, U256),
        doomed: &mut Vec<EntryId>,
        fx: &mut Effects<T>,
    ) {
        let mut flipped = Vec::new();
        let Some(old) = self.condition_index.set(key, value, &mut flipped) else { return };
        if old != expected {
            fx.alert(Alert::Diverged(key));
        }
        flipped.sort_unstable();
        for run in flipped.chunk_by(|a: &ConditionRef, b: &ConditionRef| a.entry == b.entry) {
            let id = run[0].entry;
            let entry = &mut self.entries[id];
            let conditions = Arc::make_mut(&mut entry.conditions);
            for reference in run {
                let live = &mut conditions[reference.index as usize];
                live.holds = !live.holds;
                match live.kind {
                    ConditionKind::BaseFee => entry.below_base_fee = !live.holds,
                    ConditionKind::Window | ConditionKind::Predicate if live.holds => {
                        entry.unmet -= 1
                    }
                    ConditionKind::Window | ConditionKind::Predicate => entry.unmet += 1,
                }
            }
            let expired = entry
                .conditions
                .iter()
                .any(|live| live.condition.key == key && live.condition.expired(value));
            if expired {
                doomed.push(id);
            }
            let lane = entry.lane;
            self.touch_lane(lane);
        }
    }

    /// Removes the transactions a value change expired, once each.
    fn bury(&mut self, mut doomed: Vec<EntryId>, fx: &mut Effects<T>) {
        doomed.sort_unstable();
        doomed.dedup();
        for id in doomed {
            if self.entries.get(id).is_some() {
                self.remove(id, Removal::Expired, fx);
            }
        }
    }

    /// Sets the environment of the next block. New rules check every transaction again: each
    /// leaves and returns as a new arrival.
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
        if old.rules != env.rules {
            let ids: Vec<EntryId> = self.entries.ids().collect();
            for id in ids {
                self.remove(id, Removal::Resync, fx);
            }
        }
    }
}
