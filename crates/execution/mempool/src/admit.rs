//! Admission: every decision is taken before anything is written.

use core::{cmp::Reverse, ops::Range};
use std::sync::Arc;

use alloy_primitives::{Address, TxHash, U256, map::HashSet};

use crate::{
    Admission, Checked, Class, Condition, Conditional, Effects, EntryId, Facts, Key, Lane, LaneIdx,
    Pool, PoolRefusal, Removal, Standing, Status, Terms, Unmet, Usage,
};

/// A newcomer's conditions as admission evaluated them, kept so that inserting it evaluates
/// nothing again.
#[derive(Debug, Default)]
pub struct Newcomer {
    /// Its conditions in number order (see [`Conditional`]), each with the current value of its
    /// key.
    pub conditions: Vec<(Condition, U256)>,
    /// Its conditions that do not hold.
    pub unmet: Unmet,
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

impl<T: Conditional> Pool<T> {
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
        self.remove_hash(hash, Removal::Rejected)
    }

    /// Removes a pooled transaction an operator dropped, if the pool holds it.
    pub fn discard(&mut self, hash: TxHash) -> Effects<T> {
        self.remove_hash(hash, Removal::Discarded)
    }

    /// Removes every pooled transaction `sender` sent, as an operator asks, in one input: a
    /// transaction it only pays for, as another sender's payer, stays.
    pub fn discard_sender(&mut self, sender: Address) -> Effects<T> {
        let mut fx = Effects::default();
        if let Some(&account) = self.account_ids.get(&sender) {
            // The sender is each transaction's first charge.
            let sent: Vec<EntryId> = self.accounts[account]
                .charged
                .iter()
                .filter(|(_, index)| *index == 0)
                .map(|(id, _)| *id)
                .collect();
            for id in sent {
                self.remove(id, Removal::Discarded, &mut fx);
            }
        }
        self.settle(&mut fx);
        fx
    }

    /// Removes every pooled transaction, as an operator asks, and keeps the pool's head and
    /// environment.
    pub fn discard_all(&mut self) -> Effects<T> {
        self.drain(Removal::Discarded, self.head, self.env)
    }

    fn remove_hash(&mut self, hash: TxHash, reason: Removal) -> Effects<T> {
        let mut fx = Effects::default();
        if let Some(&id) = self.by_hash.get(&hash) {
            self.remove(id, reason, &mut fx);
        }
        self.settle(&mut fx);
        fx
    }

    /// Admission proper.
    fn insert(&mut self, checked: Checked<T>, fx: &mut Effects<T>) -> Admission {
        if let Some(&id) = self.by_hash.get(&checked.facts().hash()) {
            // Compare the conditions derived from the predicates, ignoring order but keeping
            // duplicates. The signature binds the predicates themselves.
            let predicate_conditions = |tx: &T| -> Vec<Condition> {
                tx.predicate_conditions().map(|(_, condition)| condition).collect()
            };
            let mut pooled = predicate_conditions(&self.entries[id].tx);
            let mut conditions = predicate_conditions(checked.tx());
            pooled.sort_unstable();
            conditions.sort_unstable();
            return if pooled == conditions {
                Admission::Held
            } else {
                Admission::Refused(PoolRefusal::OtherPredicates)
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
        let next_nonce = facts
            .lane_key()
            .next_nonce_key()
            .map(|key| self.value(key, &reads, fx).saturating_to::<u64>());
        if let Some(next_nonce) = next_nonce.filter(|next_nonce| nonce < *next_nonce) {
            return Admission::Refused(PoolRefusal::ReplaySlotConsumed { nonce, next_nonce });
        }

        let mut room = PoolRoom::new(lane.and_then(|lane| {
            self.lanes[lane].txs.iter().copied().find(|id| self.entries[*id].nonce == nonce)
        }));

        let mut newcomer = Newcomer::default();
        for (index, condition) in tx.conditions(facts.fees().max_fee_per_gas).enumerate() {
            let value = self.value(condition.key, &reads, fx);
            if condition.expired(value) {
                return Admission::Refused(PoolRefusal::Expired(tx.source(index)));
            }
            if !condition.holds(value) {
                newcomer.unmet.insert(index);
            }
            newcomer.conditions.push((condition, value));
        }

        // An account that cannot pay for the transaction alone refuses it at this head, as
        // execution would. Only a shortfall the account's other pooled transactions cause makes
        // it wait for funds, so an unfunded sender cannot fill the pool for free.
        for (index, charge) in facts.charges().iter().enumerate() {
            let balance = self.value(Key::Balance(charge.account), &reads, fx);
            let cost = facts.cost(index, &self.env.prices);
            if cost > balance {
                let account = charge.account;
                return Admission::Refused(PoolRefusal::InsufficientFunds {
                    account,
                    balance,
                    cost,
                });
            }
        }

        if let Some(old) = room.replaced {
            let (min_max_fee_per_gas, min_max_priority_fee_per_gas) =
                self.config.replacement_floor(&self.entries[old].fees);
            let fees = facts.fees();
            if fees.max_fee_per_gas < min_max_fee_per_gas
                || fees.max_priority_fee_per_gas < min_max_priority_fee_per_gas
            {
                return Admission::Refused(PoolRefusal::ReplacementUnderpriced {
                    min_max_fee_per_gas,
                    min_max_priority_fee_per_gas,
                });
            }
        }

        let (class, standing) = self.newcomer_standing(&facts, lane, next_nonce, &room, &newcomer);

        // At the cap of an account, a Ready newcomer evicts the lowest Parked transaction
        // charging the account, as sender or payer, with its whole lane suffix in any budget.
        // A victim outside the newcomer's lane comes first, so the newcomer prefers not to evict
        // a transaction it would make Ready; its own lane is taken only when nothing else is
        // Parked, so filling a gap stays possible.
        for charge in facts.charges() {
            let Some(account) = self.account(charge.account) else { continue };
            let held = |(id, _): &&(EntryId, u8)| !room.frees(*id);
            let limit = self.config.max_account_txs.get();
            if account.charged.iter().filter(held).count() < limit {
                continue;
            }
            let full = PoolRefusal::AccountFull { account: charge.account, limit };
            if !standing.ready {
                return Admission::Refused(full);
            }
            let victim = account
                .charged
                .iter()
                .filter(held)
                .map(|(id, _)| *id)
                .filter_map(|id| {
                    let entry = &self.entries[id];
                    let own = Some(entry.lane) == lane;
                    (entry.status() == Status::Parked)
                        .then(|| (own, entry.place.class, self.order.standing(&entry.place), id))
                })
                .min();
            match victim {
                Some((_, _, _, id)) => self.evict(id, &mut room),
                None => return Admission::Refused(full),
            }
        }

        if let Err(why) = self.make_room(&facts, lane, class, standing, &mut room) {
            return Admission::Refused(why);
        }

        if let Some(old) = room.replaced {
            self.remove(old, Removal::Replaced, fx);
        }
        for victim in room.victims {
            self.remove(victim, Removal::Evicted, fx);
        }
        fx.added = Some(Arc::clone(&tx));
        self.link(tx, facts, &reads, newcomer, next_nonce);
        Admission::Held
    }

    /// Where the newcomer would stand once inserted, with its class, before any eviction, with
    /// `next_nonce` its lane's next nonce in state. Evictions can only lower the sums its funding
    /// is checked against, so this never overstates it.
    fn newcomer_standing(
        &self,
        facts: &Facts,
        lane: Option<LaneIdx>,
        next_nonce: Option<u64>,
        room: &PoolRoom,
        newcomer: &Newcomer,
    ) -> (Class, Standing) {
        let nonce = facts.replay_slot().nonce();
        let seq = self.next_seq;
        let mut terms = Terms::own(facts.fees(), seq);
        // Whether it follows its lane's Ready prefix, and its lane's prefix that can follow, with
        // no gap.
        let (after_ready, after_follows) = lane.map_or_else(
            || {
                let in_order = Lane::in_order(next_nonce, 0, nonce);
                (in_order, in_order)
            },
            |lane| {
                let lane = &self.lanes[lane];
                let before = lane.txs.partition_point(|id| self.entries[*id].nonce < nonce);
                let previous = before.checked_sub(1).map(|i| &self.entries[lane.txs[i]]);
                if let Some(entry) = previous {
                    terms = entry.terms.then(terms);
                }
                let in_order = Lane::in_order(next_nonce, before, nonce);
                // The previous entry's class already accounts for its entire prefix.
                let follows = previous.is_none_or(|entry| entry.place.class != Class::Blocked);
                (in_order && before <= lane.ready, in_order && follows)
            },
        );

        let funded = facts.charges().iter().enumerate().all(|(index, charge)| {
            // An account no pooled transaction charges pays for this one: admission checked it.
            // Otherwise it comes last in funding order, behind every reservation but those of its
            // own lane's later transactions, which come after it.
            let Some(account) = self.account(charge.account) else { return true };
            let cost = facts.cost(index, &self.env.prices);
            let before = account
                .charged
                .iter()
                .filter(|(id, _)| !room.frees(*id))
                .filter(|(id, _)| {
                    let other = &self.entries[*id];
                    other.reserves && !(Some(other.lane) == lane && other.nonce > nonce)
                })
                .fold(U256::ZERO, |sum, (id, index)| {
                    sum.saturating_add(self.entries[*id].charges[*index as usize].cost)
                });
            before.saturating_add(cost) <= account.state.balance
        });

        let unmet = newcomer.unmet;
        let ready = after_ready && funded && unmet.is_empty();
        // Each charge fits its account alone, or admission would have refused it.
        let follows =
            !ready
                && after_follows
                && funded
                && !unmet.below_base_fee()
                && newcomer.conditions.iter().enumerate().all(|(index, (condition, _))| {
                    !unmet.contains(index) || condition.key.is_state()
                });
        let class = if ready {
            Class::Ready
        } else if follows {
            Class::Follows
        } else {
            Class::Blocked
        };
        let standing = Standing {
            ready,
            rank: terms.rank(self.env.base_fee_per_gas),
            arrival: Reverse(seq),
            nonce: Reverse(nonce),
        };
        (class, standing)
    }

    /// Picks transactions of a lower [`Class`], or of the newcomer's class and lower rank, in the
    /// same budget, worst first. A Ready newcomer can displace its successors, never a
    /// predecessor. Each pick also removes the rest of its lane
    /// across both budgets. Charge each candidate examined and each additional suffix member
    /// against `max_eviction_scan`. Skip a suffix that does not fit the remaining scan.
    /// If rank stops the scan, the next rank is a lower bound, not a guarantee of admission.
    fn make_room(
        &self,
        facts: &Facts,
        lane: Option<LaneIdx>,
        class: Class,
        standing: Standing,
        room: &mut PoolRoom,
    ) -> Result<(), PoolRefusal> {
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
        let full = |min_coinbase_payment_per_gas| {
            Err(PoolRefusal::PoolFull { min_coinbase_payment_per_gas })
        };
        let nonce = facts.replay_slot().nonce();
        let mut scan = self.config.max_eviction_scan;
        let candidates = [Class::Blocked, Class::Follows, Class::Ready]
            .into_iter()
            .flat_map(|class| self.order.worst(budget, class));
        for id in candidates {
            let Some(left) = scan.checked_sub(1) else { return full(None) };
            scan = left;
            let entry = &self.entries[id];
            let other = (entry.place.class, self.order.standing(&entry.place));
            if other >= (class, standing) {
                // No rank lifts a newcomer above a better class, nor above the rank of its
                // lane's earlier transactions. A max fee below the base fee is what keeps a
                // newcomer out, not its coinbase payment: raised to the base fee, it may be in a
                // better class and pass every transaction of its own whatever its payment.
                if other.0 != class
                    || facts.fees().max_fee_per_gas < u128::from(self.env.base_fee_per_gas)
                {
                    return full(None);
                }
                let needed = other.1.rank + 1;
                let ceiling = lane.and_then(|lane| {
                    let txs = &self.lanes[lane].txs;
                    let before = txs.partition_point(|other| self.entries[*other].nonce < nonce);
                    let previous = txs.get(before.checked_sub(1)?)?;
                    Some(self.entries[*previous].terms.rank(self.env.base_fee_per_gas))
                });
                // With its max fee at the base fee or above, the newcomer ranks at least 0 unless
                // its lane caps it, and then it stands at the ceiling, below `needed`. So `needed`
                // is at least 1 whenever the ceiling test passes.
                return full(
                    ceiling.is_none_or(|ceiling| ceiling >= needed).then(|| needed.unsigned_abs()),
                );
            }
            let own = Some(entry.lane) == lane;
            if room.frees(id) || (own && !(standing.ready && entry.nonce > nonce)) {
                continue;
            }
            // A suffix the scan left cannot take is passed over: a long lane, its other budget's
            // members included, must not shield the cheaper victims behind it.
            let Some(left) = scan.checked_sub(self.fresh_suffix(id, room).len() - 1) else {
                continue;
            };
            scan = left;
            let freed = room.victims.len();
            self.evict(id, room);
            room.victims[freed..].iter().for_each(|member| free(&mut usage, member));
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
        let txs = &self.lanes[self.entries[id].lane].txs;
        let fresh = self.fresh_suffix(id, room);
        for other in txs.range(fresh.clone()) {
            if room.freed.insert(*other) {
                room.victims.push(*other);
            }
        }
        debug_assert!(
            txs.range(fresh.start..).all(|other| room.frees(*other)),
            "eviction left a gap"
        );
    }

    /// Positions in its lane of `id`, which `room` does not free, and of every later transaction
    /// up to the first one `room` frees, found by binary search on the nonce and on being freed.
    /// Past that, `room` frees the rest of the lane: every pick takes a whole lane suffix, and the
    /// replaced transaction holds the newcomer's nonce, below any victim of its lane (a Ready
    /// newcomer's earlier transactions are Ready, and only later ones are picked). So this is
    /// what evicting `id` adds to the victims.
    fn fresh_suffix(&self, id: EntryId, room: &PoolRoom) -> Range<usize> {
        let nonce = self.entries[id].nonce;
        let txs = &self.lanes[self.entries[id].lane].txs;
        let start = txs.partition_point(|other| self.entries[*other].nonce < nonce);
        let end =
            txs.partition_point(|other| self.entries[*other].nonce < nonce || !room.frees(*other));
        start..end
    }
}
