//! Admission: every decision is taken before anything is written.

use core::cmp::Reverse;

use alloy_primitives::{U256, map::HashSet};

use crate::{
    Admission, Budget, Checked, CondKind, Effects, EntryId, Facts, Field, Final, Key, LaneIdx,
    LiveCond, NotNow, Pool, Predicate, Reads, Removal, Standing, Status, Terms, Test, Usage, Wait,
    Waits,
};

/// A newcomer's conditions as admission evaluated them, kept so that inserting it evaluates
/// nothing again.
#[derive(Debug, Default)]
pub struct Newcomer {
    /// Built-in conditions, then user conditions, with whether each holds now.
    pub conds: Vec<LiveCond>,
    /// The current value of each condition's key.
    pub values: Vec<U256>,
    /// Whether its fee cap is below the base fee.
    pub below_base_fee: bool,
    /// Number of conditions that do not hold.
    pub unmet: u16,
}

impl Newcomer {
    /// The conditions the pool adds to a transaction: its fee cap against the base fee, its gas
    /// against the block, and its protocol window, ended early by its lifetime if any.
    pub fn builtins(
        facts: &Facts,
        lifetime_ms: Option<u64>,
    ) -> impl Iterator<Item = (Predicate, CondKind)> + use<> {
        let pred = |key, test| Predicate { key, field: Field::FULL, test };
        let one = U256::from(1);
        let fees = facts.fees();
        let window = facts.window();
        let last_ms = window.last_ms.min(lifetime_ms.unwrap_or(u64::MAX));
        let base_fee = pred(Key::BaseFee, Test::Below(U256::from(fees.max_fee_per_gas) + one));
        let gas = pred(Key::TxGasLimit, Test::NotBelow(U256::from(fees.gas_limit)));
        let first = pred(Key::Timestamp, Test::NotBelow(U256::from(window.first_ms)));
        let last = pred(Key::Timestamp, Test::Below(U256::from(last_ms) + one));
        [
            Some((base_fee, CondKind::BaseFee)),
            Some((gas, CondKind::Builtin)),
            (window.first_ms > 0).then_some((first, CondKind::Builtin)),
            (last_ms != u64::MAX).then_some((last, CondKind::Builtin)),
        ]
        .into_iter()
        .flatten()
    }

    /// Its own reasons to wait.
    pub const fn waits(&self) -> Waits {
        let mut waits = Waits::NONE;
        if self.below_base_fee {
            waits.insert(Wait::BelowBaseFee);
        }
        if self.unmet > 0 {
            waits.insert(Wait::Condition);
        }
        waits
    }
}

/// What admission decided to remove to make room for a newcomer.
#[derive(Debug, Default)]
pub struct Room {
    /// The transaction holding the newcomer's slot.
    pub replaced: Option<EntryId>,
    /// Transactions to evict.
    pub victims: Vec<EntryId>,
}

impl Room {
    fn frees(&self, id: EntryId) -> bool {
        self.replaced == Some(id) || self.victims.contains(&id)
    }
}

impl<T> Pool<T> {
    /// Admits a checked transaction, in this order: known, stale, slot, expiry, replacement,
    /// field limit, account limit, budget.
    pub fn admit(&mut self, checked: Checked<T>) -> (Admission, Effects<T>) {
        let mut fx = Effects::default();
        let admission = self.insert(checked, &mut fx);
        self.settle(&mut fx);
        (admission, fx)
    }

    fn insert(&mut self, checked: Checked<T>, fx: &mut Effects<T>) -> Admission {
        if self.by_hash.contains_key(&checked.facts().hash()) {
            return Admission::Held;
        }
        if checked.at() != self.head {
            return Admission::Stale;
        }
        let (tx, facts, reads) = checked.into_parts();
        let lane = self.lane_ids.get(&facts.lane_key()).copied();
        let nonce = facts.slot().nonce();

        if let Some(next) = lane.map_or(reads.lane_nonce, |lane| self.lanes[lane].next)
            && nonce < next
        {
            return Admission::Final(Final::SlotConsumed);
        }

        let lifetime_ms = (facts.budget() == Budget::Validity)
            .then(|| self.env.timestamp_ms.saturating_add(self.config.max_validity_lifetime_ms));
        let mut newcomer = Newcomer::default();
        let users = facts.preds().iter().map(|pred| (*pred, CondKind::User));
        for (pred, kind) in Newcomer::builtins(&facts, lifetime_ms).chain(users) {
            let value = self.value(pred.key, &reads, fx);
            if pred.expired(value) {
                return Admission::Final(Final::Expired);
            }
            let holds = pred.holds(value);
            match kind {
                CondKind::BaseFee => newcomer.below_base_fee |= !holds,
                CondKind::Builtin | CondKind::User => newcomer.unmet += u16::from(!holds),
            }
            newcomer.conds.push(LiveCond { pred, kind, holds });
            newcomer.values.push(value);
        }

        let mut room = Room {
            replaced: lane.and_then(|lane| {
                self.lanes[lane].txs.iter().copied().find(|id| self.entries[*id].nonce == nonce)
            }),
            victims: Vec::new(),
        };
        if let Some(old) = room.replaced {
            let old = &self.entries[old];
            if !self.config.allows_replacement(old.budget, &old.fees, facts.budget(), facts.fees())
            {
                return Admission::NotNow(NotNow::Underpriced);
            }
        }

        if !self.has_field_room(&facts) {
            return Admission::NotNow(NotNow::SlotFieldsFull);
        }

        let standing = self.newcomer_standing(&facts, &reads, lane, &room, newcomer.waits());

        for charge in facts.charges() {
            let Some(account) = self.account(charge.account) else { continue };
            let held = account.charged.iter().filter(|(id, _)| !room.frees(*id)).count();
            if held < self.config.max_account_txs.get() {
                continue;
            }
            if !standing.ready {
                return Admission::NotNow(NotNow::AccountFull);
            }
            let victim = account
                .charged
                .iter()
                .map(|(id, _)| *id)
                .filter(|id| !room.frees(*id))
                .filter_map(|id| {
                    let place = self.entries[id].place;
                    (place.status == Status::Parked).then(|| (self.order.standing(&place), id))
                })
                .min();
            match victim {
                Some((_, id)) => room.victims.push(id),
                None => return Admission::NotNow(NotNow::AccountFull),
            }
        }

        if !self.make_room(&facts, lane, standing, &mut room) {
            return Admission::NotNow(NotNow::PoolFull);
        }

        let flips = room.replaced.map_or(0, |old| self.entries[old].flips);
        if let Some(old) = room.replaced {
            self.unlink(old, Removal::Replaced, fx);
        }
        for victim in room.victims {
            self.unlink(victim, Removal::Evicted, fx);
        }
        self.link(tx, facts, &reads, newcomer, flips);
        Admission::Held
    }

    /// Whether every storage slot the facts watch has room for the fields they read.
    fn has_field_room(&self, facts: &Facts) -> bool {
        let mut new_fields = HashSet::<(Key, Field)>::default();
        for pred in facts.preds() {
            if matches!(pred.key, Key::Storage(_))
                && !self.watches.fields(pred.key).any(|(field, _)| field == pred.field)
            {
                new_fields.insert((pred.key, pred.field));
            }
        }
        new_fields.iter().all(|(key, _)| {
            let added = new_fields.iter().filter(|(other, _)| other == key).count();
            self.watches.fields(*key).count() + added <= self.config.max_fields_per_slot
        })
    }

    /// Where the newcomer would stand once inserted, before any eviction. Evictions can only
    /// lower the sums its funding is checked against, so this never overstates it.
    fn newcomer_standing(
        &self,
        facts: &Facts,
        reads: &Reads,
        lane: Option<LaneIdx>,
        room: &Room,
        waits: Waits,
    ) -> Standing {
        let nonce = facts.slot().nonce();
        let seq = self.next_seq;
        let mut terms = Terms::own(facts.fees(), seq);
        let in_order = lane.map_or_else(
            || reads.lane_nonce.is_none_or(|next| next == nonce),
            |lane| {
                let lane = &self.lanes[lane];
                let before =
                    lane.txs.iter().take_while(|id| self.entries[**id].nonce < nonce).count();
                if let Some(previous) = before.checked_sub(1).map(|index| lane.txs[index]) {
                    terms = self.entries[previous].terms.then(terms);
                }
                before <= usize::from(lane.ready) && lane.in_order(before, nonce)
            },
        );

        let funded = facts.charges().iter().enumerate().all(|(index, charge)| {
            let cost = facts.cost(index, &self.env.prices);
            let Some(account) = self.account(charge.account) else {
                let balance =
                    reads.account(charge.account).map(|state| state.balance).unwrap_or_default();
                return cost <= balance;
            };
            let before = account
                .charged
                .iter()
                .filter(|(id, _)| !room.frees(*id))
                .filter(|(id, _)| {
                    let other = &self.entries[*id];
                    !(Some(other.lane) == lane && other.nonce > nonce)
                })
                .fold(U256::ZERO, |sum, (id, index)| {
                    sum.saturating_add(self.entries[*id].charges[*index as usize].cost)
                });
            before.saturating_add(cost) <= account.state.balance
        });

        Standing {
            ready: in_order && funded && waits.is_empty(),
            rank: terms.rank(self.env.base_fee),
            arrival: Reverse(seq),
            nonce: Reverse(nonce),
        }
    }

    /// Picks victims until the newcomer's budget has room, from the bottom of that budget's
    /// order: Parked first, then Ready, each strictly below the newcomer. Only lane tails are
    /// taken, so an eviction never opens a gap; the newcomer's own lane is never touched.
    fn make_room(
        &self,
        facts: &Facts,
        lane: Option<LaneIdx>,
        standing: Standing,
        room: &mut Room,
    ) -> bool {
        let budget = facts.budget();
        let limits = self.config.limits(budget);
        let mut usage = self.usage[budget.index()];
        usage.count += 1;
        usage.bytes += facts.size() as usize;
        for id in room.replaced.iter().chain(&room.victims) {
            let entry = &self.entries[*id];
            if entry.budget == budget {
                usage.count -= 1;
                usage.bytes -= entry.size as usize;
            }
        }
        let fits =
            |usage: &Usage| usage.count <= limits.max_count && usage.bytes <= limits.max_bytes;
        if fits(&usage) {
            return true;
        }
        let candidates = self
            .order
            .worst(budget, Status::Parked)
            .chain(self.order.worst(budget, Status::Ready))
            .take(self.config.max_eviction_scan);
        for id in candidates {
            let entry = &self.entries[id];
            if self.order.standing(&entry.place) >= standing {
                return false;
            }
            if room.frees(id) || Some(entry.lane) == lane || !self.is_tail(id, room) {
                continue;
            }
            room.victims.push(id);
            usage.count -= 1;
            usage.bytes -= entry.size as usize;
            if fits(&usage) {
                return true;
            }
        }
        false
    }

    /// Whether every transaction after `id` in its lane is already being removed.
    fn is_tail(&self, id: EntryId, room: &Room) -> bool {
        let lane = &self.lanes[self.entries[id].lane];
        lane.txs.iter().rev().take_while(|other| **other != id).all(|other| room.frees(*other))
    }
}
