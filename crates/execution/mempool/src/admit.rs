//! Admission: every decision is taken before anything is written.

use core::cmp::Reverse;
use std::sync::Arc;

use alloy_primitives::{TxHash, U256, map::HashSet};

use crate::{
    Admission, Checked, Condition, ConditionKind, Effects, EntryId, Facts, Field, Final, Key, Lane,
    LaneIdx, LiveCondition, NotNow, Pool, Removal, Standing, Status, Terms, Test, Usage, Wait,
    Waits,
};

/// A newcomer's conditions as admission evaluated them, kept so that inserting it evaluates
/// nothing again.
#[derive(Debug, Default)]
pub struct Newcomer {
    /// Built-in conditions, then predicate conditions, with whether each holds now.
    pub conditions: Vec<LiveCondition>,
    /// The current value of each condition's key.
    pub values: Vec<U256>,
    /// Whether its fee cap is below the base fee.
    pub below_base_fee: bool,
    /// Number of conditions that do not hold.
    pub unmet: u16,
}

impl Newcomer {
    /// The conditions the pool adds to a transaction: its fee cap against the base fee, and its
    /// protocol window. A validity transaction's end is its
    /// block-number bound, a predicate condition the check requires.
    pub fn builtins(facts: &Facts) -> impl Iterator<Item = (Condition, ConditionKind)> + use<> {
        let condition = |key, test| Condition { key, field: Field::FULL, test };
        let one = U256::from(1);
        let fees = facts.fees();
        let window = facts.window();
        let base_fee = condition(Key::BaseFee, Test::Below(U256::from(fees.max_fee_per_gas) + one));
        let first = condition(Key::Timestamp, Test::NotBelow(U256::from(window.first_ms)));
        let last = condition(Key::Timestamp, Test::Below(U256::from(window.last_ms) + one));
        [
            Some((base_fee, ConditionKind::BaseFee)),
            (window.first_ms > 0).then_some((first, ConditionKind::Window)),
            (window.last_ms != u64::MAX).then_some((last, ConditionKind::Window)),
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

/// What admission decided to remove to make pool room for a newcomer.
#[derive(Debug)]
pub struct PoolRoom {
    /// The transaction holding the newcomer's replay slot.
    pub replaced: Option<EntryId>,
    /// Transactions to evict, in the order they were picked.
    pub victims: Vec<EntryId>,
    /// The replaced transaction and every victim.
    pub freed: HashSet<EntryId>,
}

impl PoolRoom {
    /// Pool room that frees only `replaced`.
    pub fn new(replaced: Option<EntryId>) -> Self {
        Self { replaced, victims: Vec::new(), freed: replaced.into_iter().collect() }
    }

    fn frees(&self, id: EntryId) -> bool {
        self.freed.contains(&id)
    }
}

impl<T> Pool<T> {
    /// Admits a checked transaction, in this order: known, stale, replay slot, expiry, funds,
    /// replacement, account limit, budget.
    pub fn admit(&mut self, checked: Checked<T>) -> (Admission, Effects<T>) {
        let mut fx = Effects::default();
        let admission = self.insert(checked, &mut fx);
        self.settle(&mut fx);
        (admission, fx)
    }

    /// Removes a pooled transaction the builder rejected: the EVM rejected it, or its resource
    /// limits exclude it for good. Otherwise every build would try it again, and it would stay
    /// Ready, holding a place among the transactions a build is offered.
    pub fn reject(&mut self, hash: TxHash) -> Effects<T> {
        let mut fx = Effects::default();
        if let Some(&id) = self.by_hash.get(&hash) {
            self.remove(id, Removal::Rejected, &mut fx);
        }
        self.settle(&mut fx);
        fx
    }

    /// Admission proper.
    fn insert(&mut self, checked: Checked<T>, fx: &mut Effects<T>) -> Admission {
        if let Some(&id) = self.by_hash.get(&checked.facts().hash()) {
            // Compared as the validity signature binds them (`Validity::signing_hash`): as a
            // set, duplicates kept, whatever the order they come in.
            let mut pooled: Vec<Condition> = self.entries[id]
                .conditions
                .iter()
                .filter(|live| live.kind == ConditionKind::Predicate)
                .map(|live| live.condition)
                .collect();
            let mut conditions = checked.facts().conditions().to_vec();
            pooled.sort_unstable();
            conditions.sort_unstable();
            return if pooled == conditions {
                Admission::Held
            } else {
                Admission::NotNow(NotNow::OtherPredicates)
            };
        }
        if checked.at() != self.head {
            return Admission::Stale;
        }
        let (tx, facts, reads) = checked.into_parts();
        let lane = self.lane_ids.get(&facts.lane_key()).copied();
        let nonce = facts.replay_slot().nonce();
        // A word above `u64::MAX` saturates: every position below `u64::MAX` is then consumed,
        // as execution refuses every transaction on such a sequence. The check refuses the
        // position `u64::MAX` itself.
        let next = facts
            .lane_key()
            .next_nonce_key()
            .map(|key| self.value(key, &reads, fx).saturating_to::<u64>());
        if next.is_some_and(|next| nonce < next) {
            return Admission::Final(Final::ReplaySlotConsumed);
        }

        let mut room = PoolRoom::new(lane.and_then(|lane| {
            self.lanes[lane].txs.iter().copied().find(|id| self.entries[*id].nonce == nonce)
        }));

        let mut newcomer = Newcomer::default();
        let signed =
            facts.conditions().iter().map(|condition| (*condition, ConditionKind::Predicate));
        for (condition, kind) in Newcomer::builtins(&facts).chain(signed) {
            let value = self.value(condition.key, &reads, fx);
            if condition.expired(value) {
                return Admission::Final(Final::Expired);
            }
            let holds = condition.holds(value);
            match kind {
                ConditionKind::BaseFee => newcomer.below_base_fee |= !holds,
                ConditionKind::Window | ConditionKind::Predicate => {
                    newcomer.unmet += u16::from(!holds)
                }
            }
            newcomer.conditions.push(LiveCondition { condition, kind, holds });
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

        if let Some(old) = room.replaced
            && !self.config.allows_replacement(&self.entries[old].fees, facts.fees())
        {
            return Admission::NotNow(NotNow::Underpriced);
        }

        let standing = self.newcomer_standing(&facts, lane, next, &room, &newcomer);

        // At the cap of an account, a Ready newcomer evicts the lowest Parked transaction
        // charging the account, as sender or payer, with its whole lane suffix in any budget.
        // A victim outside the newcomer's lane comes first, so the newcomer prefers not to evict
        // a transaction it would make Ready; its own lane is taken only when nothing else is
        // Parked, so filling a gap stays possible.
        for charge in facts.charges() {
            let Some(account) = self.account(charge.account) else { continue };
            let held = |(id, _): &&(EntryId, u8)| !room.frees(*id);
            if account.charged.iter().filter(held).count() < self.config.max_account_txs.get() {
                continue;
            }
            if !standing.ready {
                return Admission::NotNow(NotNow::AccountFull);
            }
            let victim = account
                .charged
                .iter()
                .filter(held)
                .map(|(id, _)| *id)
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

        if let Err(why) = self.make_room(&facts, lane, standing, &mut room) {
            return Admission::NotNow(why);
        }

        if let Some(old) = room.replaced {
            self.remove(old, Removal::Replaced, fx);
        }
        for victim in room.victims {
            self.remove(victim, Removal::Evicted, fx);
        }
        fx.added = Some(Arc::clone(&tx));
        self.link(tx, facts, &reads, newcomer, next);
        Admission::Held
    }

    /// Where the newcomer would stand once inserted, before any eviction, with `next` its
    /// lane's next nonce in state. Evictions can only lower the sums its funding is checked
    /// against, so this never overstates it.
    fn newcomer_standing(
        &self,
        facts: &Facts,
        lane: Option<LaneIdx>,
        next: Option<u64>,
        room: &PoolRoom,
        newcomer: &Newcomer,
    ) -> Standing {
        let nonce = facts.replay_slot().nonce();
        let seq = self.next_seq;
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

    /// Picks victims until the newcomer's budget has pool room, from the bottom of that budget's
    /// order: Parked first, then Ready, each strictly below the newcomer and outside its lane. Each
    /// pick takes the victim's whole lane suffix, whatever the budget of its members, so it can
    /// also remove Ready transactions and transactions of the other budget, each ranked below the
    /// victim. Every entry looked at, lane suffixes included, counts toward
    /// [`Config::max_eviction_scan`](crate::Config::max_eviction_scan), so a refusal costs at most
    /// that many steps.
    ///
    /// A refusal at the first entry that does not rank below the newcomer names the least tip that
    /// outranks that entry: no lower tip could have made pool room, a higher one may still not.
    fn make_room(
        &self,
        facts: &Facts,
        lane: Option<LaneIdx>,
        standing: Standing,
        room: &mut PoolRoom,
    ) -> Result<(), NotNow> {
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
            return Ok(());
        }
        let full = |min_tip| Err(NotNow::PoolFull { min_tip });
        let mut scan = self.config.max_eviction_scan;
        let candidates =
            self.order.worst(budget, Status::Parked).chain(self.order.worst(budget, Status::Ready));
        for id in candidates {
            let Some(left) = scan.checked_sub(1) else { return full(None) };
            scan = left;
            let entry = &self.entries[id];
            let other = self.order.standing(&entry.place);
            if other >= standing {
                // No rank lifts a Parked newcomer above a Ready transaction, nor above the
                // rank of its lane's earlier transactions. A fee cap below the base fee is what
                // keeps a newcomer out, not its tip: raised to the base fee, it may be Ready and
                // pass every Parked transaction whatever its tip.
                if other.ready != standing.ready
                    || facts.fees().max_fee_per_gas < u128::from(self.env.base_fee)
                {
                    return full(None);
                }
                let needed = other.rank + 1;
                let nonce = facts.replay_slot().nonce();
                let ceiling = lane.and_then(|lane| {
                    let txs = &self.lanes[lane].txs;
                    let before = txs.partition_point(|other| self.entries[*other].nonce < nonce);
                    let previous = txs.get(before.checked_sub(1)?)?;
                    Some(self.entries[*previous].terms.rank(self.env.base_fee))
                });
                // With its fee cap at the base fee or above, the newcomer ranks at least 0 unless
                // its lane caps it, so a min tip at or below 0 meets the ceiling test.
                return full(
                    ceiling.is_none_or(|ceiling| ceiling >= needed).then(|| needed.unsigned_abs()),
                );
            }
            if room.frees(id) || Some(entry.lane) == lane {
                continue;
            }
            let suffix = self.lane_suffix(id);
            let Some(left) = scan.checked_sub(suffix.len() - 1) else { return full(None) };
            scan = left;
            for member in suffix {
                if room.freed.insert(*member) {
                    room.victims.push(*member);
                    free(&mut usage, member);
                }
            }
            if fits(&usage) {
                return Ok(());
            }
        }
        full(None)
    }

    /// Adds `id` to the victims with every later transaction of its lane, so an eviction never
    /// opens a gap. Each of them stands below `id`: lane terms are prefix minimums and the
    /// Ready set is a prefix.
    fn evict(&self, id: EntryId, room: &mut PoolRoom) {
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
