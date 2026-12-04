//! Admission: every decision is taken before anything is written.

use core::cmp::Reverse;
use std::sync::Arc;

use alloy_primitives::{
    TxHash, U256,
    map::{HashMap, HashSet},
};

use crate::{
    Admission, Budget, Checked, CondKind, Effects, EntryId, Facts, Field, Final, Key, Lane,
    LaneIdx, LiveCond, NotNow, Pool, Predicate, Removal, Removed, Slot, Standing, Status, Terms,
    Test, Usage, Wait, Waits,
};

/// What a transaction keeps from its first entry until it leaves the pool: its arrival, its
/// flips and the end of its lifetime. Checking it again keeps them; so does replacing it, for
/// the flips and the lifetime.
#[derive(Debug, Clone, Copy, Default)]
pub struct Identity {
    /// Arrival order.
    pub seq: u64,
    /// Flips counted so far.
    pub flips: u16,
    /// End of its lifetime, for a validity transaction.
    pub lifetime_ms: Option<u64>,
}

/// A newcomer's conditions as admission evaluated them, kept so that inserting it evaluates
/// nothing again.
#[derive(Debug, Default)]
pub struct Newcomer {
    /// What it keeps until it leaves.
    pub identity: Identity,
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
#[derive(Debug)]
pub struct Room {
    /// The transaction holding the newcomer's slot.
    pub replaced: Option<EntryId>,
    /// Transactions to evict, in the order they were picked.
    pub victims: Vec<EntryId>,
    /// The replaced transaction and every victim.
    pub freed: HashSet<EntryId>,
}

impl Room {
    /// Room that frees only `replaced`.
    pub fn new(replaced: Option<EntryId>) -> Self {
        Self { replaced, victims: Vec::new(), freed: replaced.into_iter().collect() }
    }

    fn frees(&self, id: EntryId) -> bool {
        self.freed.contains(&id)
    }
}

impl<T> Pool<T> {
    /// Admits a checked transaction, in this order: known, stale, slot, expiry, funds,
    /// replacement, field limit, account limit, budget.
    pub fn admit(&mut self, checked: Checked<T>) -> (Admission, Effects<T>) {
        let mut fx = Effects::default();
        let admission = self.insert(checked, None, &mut fx);
        self.settle(&mut fx);
        (admission, fx)
    }

    /// Answers a check again of a transaction, made at the head. A pooled transaction waiting
    /// for it is filed again as it now checks, keeping its [`Identity`]; refused, it leaves
    /// with [`Removal::Refused`]. A pooled transaction not waiting for it is already settled,
    /// and one the pool does not hold comes in as a new arrival. An unexplained failure is not
    /// carried over: the check is a fresh look at the head, which is what releasing it waits
    /// for.
    pub fn rechecked(&mut self, checked: Checked<T>) -> (Admission, Effects<T>) {
        let mut fx = Effects::default();
        if checked.at() != self.head {
            return (Admission::Stale, fx);
        }
        let admission = match self.by_hash.get(&checked.facts().hash()).copied() {
            Some(id) if self.entries[id].recheck => {
                let old = self.detach(id, &mut fx);
                let admission = self.insert(checked, Some(old.identity), &mut fx);
                if admission != Admission::Held {
                    let reason = Removal::Refused;
                    fx.removed.push(Removed { hash: old.hash, tx: old.tx, reason });
                }
                admission
            }
            Some(_) => Admission::Held,
            None => self.insert(checked, None, &mut fx),
        };
        self.settle(&mut fx);
        (admission, fx)
    }

    /// Removes a pooled transaction waiting for a check again that the check refused, or could
    /// not finish. Anything else is left as it is.
    pub fn refused(&mut self, hash: TxHash) -> Effects<T> {
        if self.by_hash.get(&hash).is_some_and(|id| self.entries[*id].recheck) {
            return self.refuse(hash);
        }
        Effects::default()
    }

    /// Removes a pooled transaction no block can include, whatever the state: the builder
    /// refuses one its resource limits exclude for good. Otherwise every build would skip it,
    /// and it would stay Ready, holding a place among the transactions a build is offered.
    pub fn refuse(&mut self, hash: TxHash) -> Effects<T> {
        let mut fx = Effects::default();
        if let Some(&id) = self.by_hash.get(&hash) {
            self.remove(id, Removal::Refused, &mut fx);
        }
        self.settle(&mut fx);
        fx
    }

    /// Admission proper. `identity` is the one a transaction checked again keeps; without it,
    /// the transaction arrives now.
    fn insert(
        &mut self,
        checked: Checked<T>,
        identity: Option<Identity>,
        fx: &mut Effects<T>,
    ) -> Admission {
        if self.by_hash.contains_key(&checked.facts().hash()) {
            return Admission::Held;
        }
        if checked.at() != self.head {
            return Admission::Stale;
        }
        let (tx, facts, reads) = checked.into_parts();
        let lane = self.lane_ids.get(&facts.lane_key()).copied();
        let (nonce, next) = match facts.slot() {
            Slot::Nonce(nonce) => {
                let next = self.value(Key::Nonce(facts.sender()), &reads, fx).to::<u64>();
                if nonce < next {
                    return Admission::Final(Final::SlotConsumed);
                }
                (nonce, Some(next))
            }
            Slot::Once(_) => (0, None),
        };

        let mut room = Room::new(lane.and_then(|lane| {
            self.lanes[lane].txs.iter().copied().find(|id| self.entries[*id].nonce == nonce)
        }));

        // A replacement inherits the flips and the lifetime of the transaction it replaces, so
        // re-bidding resets neither.
        let mut identity = identity.unwrap_or_else(|| {
            let replaced = room.replaced.map(|id| self.entries[id].identity);
            Identity { seq: self.next_seq, ..replaced.unwrap_or_default() }
        });
        identity.lifetime_ms = (facts.budget() == Budget::Validity).then(|| {
            identity.lifetime_ms.unwrap_or_else(|| {
                self.env.timestamp_ms.saturating_add(self.config.max_validity_lifetime_ms)
            })
        });
        let mut newcomer = Newcomer { identity, ..Newcomer::default() };
        let users = facts.preds().iter().map(|pred| (*pred, CondKind::User));
        for (pred, kind) in Newcomer::builtins(&facts, identity.lifetime_ms).chain(users) {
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

        // An account that cannot pay for the transaction alone refuses it at this head, as
        // execution would. Only a shortfall the account's other pooled transactions cause makes
        // it wait for funds, so an unfunded sender cannot fill the pool for free.
        for (index, charge) in facts.charges().iter().enumerate() {
            let balance = self.value(Key::Balance(charge.account), &reads, fx);
            if facts.cost(index, &self.env.prices) > balance {
                return Admission::NotNow(NotNow::InsufficientFunds);
            }
        }

        if let Some(old) = room.replaced {
            let old = &self.entries[old];
            if !self.config.allows_replacement(old.budget, &old.fees, facts.budget(), facts.fees())
            {
                return Admission::NotNow(NotNow::Underpriced);
            }
        }

        if !self.has_field_room(&facts, room.replaced) {
            return Admission::NotNow(NotNow::SlotFieldsFull);
        }

        let standing = self.newcomer_standing(&facts, lane, next, &room, &newcomer);

        // At the account cap, a Ready newcomer evicts the lowest Parked transaction naming the
        // account, with its whole lane suffix in any budget. A victim outside the newcomer's
        // lane comes first, so the newcomer prefers not to evict a transaction it would make
        // Ready; its own lane is taken only when nothing else is Parked, so filling a gap stays
        // possible.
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
                    let entry = &self.entries[id];
                    let own = Some(entry.lane) == lane;
                    (entry.place.status == Status::Parked)
                        .then(|| (own, self.order.standing(&entry.place), id))
                })
                .min();
            match victim {
                Some((_, _, id)) => self.evict(id, &mut room),
                None => return Admission::NotNow(NotNow::AccountFull),
            }
        }

        if !self.make_room(&facts, lane, standing, &mut room) {
            return Admission::NotNow(NotNow::PoolFull);
        }

        if let Some(old) = room.replaced {
            self.remove(old, Removal::Replaced, fx);
        }
        for victim in room.victims {
            self.remove(victim, Removal::Evicted, fx);
        }
        fx.added = Some(Arc::clone(&tx));
        self.link(tx, facts, &reads, newcomer);
        Admission::Held
    }

    /// Whether every storage slot the facts watch has room for the fields they read, once the
    /// transaction they replace, if any, has left.
    fn has_field_room(&self, facts: &Facts, replaced: Option<EntryId>) -> bool {
        let mut leaving = HashMap::<(Key, Field), usize>::default();
        for live in replaced.iter().flat_map(|id| &self.entries[*id].conds) {
            *leaving.entry((live.pred.key, live.pred.field)).or_default() += 1;
        }
        let mut keys: Vec<Key> =
            facts.keys().filter(|key| matches!(key, Key::Storage(_))).collect();
        keys.sort_unstable();
        keys.dedup();
        keys.into_iter().all(|key| {
            let mut fields: Vec<Field> = facts
                .preds()
                .iter()
                .filter(|pred| pred.key == key)
                .map(|pred| pred.field)
                .collect();
            fields.extend(
                self.watches
                    .fields(key)
                    .filter(|(field, readers)| {
                        *readers > leaving.get(&(key, *field)).copied().unwrap_or_default()
                    })
                    .map(|(field, _)| field),
            );
            fields.sort_unstable();
            fields.dedup();
            fields.len() <= self.config.max_fields_per_slot
        })
    }

    /// Where the newcomer would stand once inserted, before any eviction, with `next` its
    /// lane's next nonce in state. Evictions can only lower the sums its funding is checked
    /// against, so this never overstates it.
    fn newcomer_standing(
        &self,
        facts: &Facts,
        lane: Option<LaneIdx>,
        next: Option<u64>,
        room: &Room,
        newcomer: &Newcomer,
    ) -> Standing {
        let nonce = facts.slot().nonce();
        let seq = newcomer.identity.seq;
        let mut terms = Terms::own(facts.fees(), seq);
        let in_order = lane.map_or_else(
            || Lane::in_order(next, 0, nonce),
            |lane| {
                let lane = &self.lanes[lane];
                let before =
                    lane.txs.iter().take_while(|id| self.entries[**id].nonce < nonce).count();
                if let Some(previous) = before.checked_sub(1).map(|index| lane.txs[index]) {
                    terms = self.entries[previous].terms.then(terms);
                }
                before <= usize::from(lane.ready) && Lane::in_order(next, before, nonce)
            },
        );

        let funded = facts.charges().iter().enumerate().all(|(index, charge)| {
            // An account no pooled transaction charges pays for this one: admission checked it.
            let Some(account) = self.account(charge.account) else { return true };
            let cost = facts.cost(index, &self.env.prices);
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
            ready: in_order && funded && newcomer.waits().is_empty(),
            rank: terms.rank(self.env.base_fee),
            arrival: Reverse(seq),
            nonce: Reverse(nonce),
        }
    }

    /// Picks victims until the newcomer's budget has room, from the bottom of that budget's
    /// order: Parked first, then Ready, each strictly below the newcomer and outside its lane.
    /// Each pick takes the victim's whole lane suffix, whatever the budget of its members, so
    /// it can also remove Ready transactions and transactions of the other budget, each ranked
    /// below the victim. Every entry looked at, lane suffixes included, counts toward
    /// [`Config::max_eviction_scan`](crate::Config::max_eviction_scan), so a refusal costs at
    /// most that many steps. A transaction being checked again is Parked, so it goes first;
    /// eviction ends its identity, and it returns from its check as a new arrival.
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
        let free = |usage: &mut Usage, id: &EntryId| {
            let entry = &self.entries[*id];
            if entry.budget == budget {
                usage.count -= 1;
                usage.bytes -= entry.size as usize;
            }
        };
        let fits =
            |usage: &Usage| usage.count <= limits.max_count && usage.bytes <= limits.max_bytes;
        room.freed.iter().for_each(|id| free(&mut usage, id));
        if fits(&usage) {
            return true;
        }
        let mut scan = self.config.max_eviction_scan;
        let candidates =
            self.order.worst(budget, Status::Parked).chain(self.order.worst(budget, Status::Ready));
        for id in candidates {
            let Some(left) = scan.checked_sub(1) else { return false };
            scan = left;
            let entry = &self.entries[id];
            if self.order.standing(&entry.place) >= standing {
                return false;
            }
            if room.frees(id) || Some(entry.lane) == lane {
                continue;
            }
            let suffix = self.lane_suffix(id);
            let Some(left) = scan.checked_sub(suffix.len() - 1) else { return false };
            scan = left;
            for member in suffix {
                if room.freed.insert(*member) {
                    room.victims.push(*member);
                    free(&mut usage, member);
                }
            }
            if fits(&usage) {
                return true;
            }
        }
        false
    }

    /// Adds `id` to the victims with every later transaction of its lane, so an eviction never
    /// opens a gap. Each of them stands below `id`: lane terms are prefix minimums and the
    /// Ready set is a prefix.
    fn evict(&self, id: EntryId, room: &mut Room) {
        for other in self.lane_suffix(id) {
            if room.freed.insert(*other) {
                room.victims.push(*other);
            }
        }
    }

    /// `id` and every later transaction of its lane, found by binary search on the nonce.
    fn lane_suffix(&self, id: EntryId) -> impl ExactSizeIterator<Item = &EntryId> {
        let entry = &self.entries[id];
        let txs = &self.lanes[entry.lane].txs;
        let start = txs.partition_point(|other| self.entries[*other].nonce < entry.nonce);
        txs.range(start..)
    }
}
