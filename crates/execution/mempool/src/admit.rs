//! Admission: every decision is taken before anything is written.

use core::cmp::Reverse;

use alloy_primitives::{U256, map::HashSet};

use crate::{
    Admission, Checked, Effects, Entry, EntryId, Facts, Final, Key, LaneIdx, NotNow, Pool, Reads,
    Removal, Slot, Standing, Status, Test,
};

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
    /// Admits a checked transaction, in this order: known, stale, slot, replacement, field
    /// limit, account limit, budget.
    pub(crate) fn admit(&mut self, checked: Checked<T>, fx: &mut Effects<T>) -> Admission {
        if self.by_hash.contains_key(&checked.facts().hash()) {
            return Admission::Held;
        }
        if checked.at() != self.head {
            return Admission::Stale;
        }
        let (tx, facts, reads) = checked.into_parts();
        let slot = facts.slot();
        let lane = self.lane_ids.get(&slot.lane_key()).copied();

        if let Slot::Nonce { nonce, .. } = slot {
            let next = lane
                .and_then(|lane| self.lanes[lane.0].next)
                .or(reads.lane_nonce)
                .expect("checked nonce slot reads its lane");
            if nonce < next {
                return Admission::Final(Final::SlotConsumed);
            }
        }

        let builtins = self.builtin_conds(slot, facts.budget(), facts.fees());
        let mut unmet = false;
        let mut below_base_fee = false;
        for cond in builtins.iter().chain(facts.conds()) {
            let key = cond.subject.key();
            let value = cond.subject.field().read(self.value(key, &reads, fx));
            let test = cond.test();
            if test == Test::Always(false) || (key.is_monotone() && test.fails_from(value)) {
                return Admission::Final(Final::Expired);
            }
            if !test.holds(value) {
                if key == Key::BaseFee {
                    below_base_fee = true;
                } else {
                    unmet = true;
                }
            }
        }

        let mut room = Room::default();
        if let Some(lane) = lane {
            room.replaced = self.lanes[lane.0]
                .txs
                .iter()
                .copied()
                .find(|id| self.entries[id.0].nonce == slot.nonce());
        }
        if let Some(old) = room.replaced {
            let old = &self.entries[old.0];
            if !self
                .config
                .allows_replacement((old.budget, &old.fees), (facts.budget(), facts.fees()))
            {
                return Admission::NotNow(NotNow::Underpriced);
            }
        }

        if !self.has_field_room(&facts) {
            return Admission::NotNow(NotNow::SlotFieldsFull);
        }

        let standing = self.newcomer_standing(&facts, &reads, lane, &room, below_base_fee || unmet);

        for charge in facts.charges() {
            let Some(account) = self.account(charge.account) else { continue };
            let held = account.charged.iter().filter(|(id, _)| !room.frees(*id)).count();
            if held < self.config.max_account_txs {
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
                    let place = self.entries[id.0].place?;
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

        let flips = room.replaced.map_or(0, |old| self.entries[old.0].flips);
        if let Some(old) = room.replaced {
            self.unlink(old, Removal::Replaced, fx);
        }
        for victim in room.victims {
            self.unlink(victim, Removal::Evicted, fx);
        }
        self.link(tx, facts, &reads, flips, fx);
        Admission::Held
    }

    /// Whether every storage slot the facts watch has room for the fields they read. A
    /// condition that holds or fails for every value is never watched, so it takes no room.
    fn has_field_room(&self, facts: &Facts) -> bool {
        let mut new_fields = HashSet::<(Key, crate::Field)>::default();
        for cond in facts.conds().iter().filter(|cond| !matches!(cond.test(), Test::Always(_))) {
            let (key, field) = (cond.subject.key(), cond.subject.field());
            if matches!(key, Key::Storage(_)) && !self.watches.reads_field(key, field) {
                new_fields.insert((key, field));
            }
        }
        new_fields.iter().all(|(key, _)| {
            let added = new_fields.iter().filter(|(other, _)| other == key).count();
            self.watches.fields(*key) + added <= self.config.max_fields_per_slot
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
        waits: bool,
    ) -> Standing {
        let nonce = facts.slot().nonce();
        let seq = self.next_seq;
        let mut terms = Entry::<T>::own_terms(facts.fees(), seq);
        let mut in_order = true;
        if let Some(lane) = lane {
            let lane = &self.lanes[lane.0];
            let before = lane.txs.iter().take_while(|id| self.entries[id.0].nonce < nonce).count();
            if let Some(previous) = before.checked_sub(1).map(|index| lane.txs[index]) {
                let previous = self.entries[previous.0].terms;
                terms.tip = terms.tip.min(previous.tip);
                terms.cap = terms.cap.min(previous.cap);
            }
            if let Some(next) = lane.next {
                in_order = before <= usize::from(lane.ready) && nonce == next + before as u64;
            }
        } else if let Slot::Nonce { .. } = facts.slot() {
            in_order = reads.lane_nonce == Some(nonce);
        }

        let funded = facts.charges().iter().all(|charge| {
            let cost = charge.cost(facts.fees(), &self.env.prices);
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
                    let other = &self.entries[id.0];
                    !(Some(other.lane) == lane && other.nonce > nonce)
                })
                .fold(U256::ZERO, |sum, (id, index)| {
                    sum.saturating_add(self.entries[id.0].charges[*index as usize].cost)
                });
            let balance = account.state.balance;
            before.saturating_add(cost) <= balance
        });

        Standing {
            ready: in_order && funded && !waits,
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
            let entry = &self.entries[id.0];
            if entry.budget == budget {
                usage.count -= 1;
                usage.bytes -= entry.size as usize;
            }
        }
        let fits = |usage: &crate::Usage| {
            usage.count <= limits.max_count && usage.bytes <= limits.max_bytes
        };
        if fits(&usage) {
            return true;
        }
        let candidates = self
            .order
            .worst(budget, Status::Parked)
            .chain(self.order.worst(budget, Status::Ready))
            .take(self.config.max_eviction_scan);
        for id in candidates {
            let entry = &self.entries[id.0];
            let place = entry.place.expect("filed entry");
            if self.order.standing(&place) >= standing {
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
        let lane = &self.lanes[self.entries[id.0].lane.0];
        lane.txs.iter().rev().take_while(|other| **other != id).all(|other| room.frees(*other))
    }
}
