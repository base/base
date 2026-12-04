//! Property test: the pool against a naive model that recomputes every status, every funding
//! verdict and the whole order from scratch after each input.
//!
//! The model shares no code with the pool beyond the input types and the test chain: it keeps
//! a flat list of transactions and re-derives lanes, terms, funding, readiness, standings and
//! eviction choices by sorting everything, every time. It evaluates conditions from their
//! operators, not from the pool's normal form.

use std::{cmp::Reverse, collections::BTreeMap, sync::Arc};

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, TxHash, U256};
use base_mempool::{
    AccountState, Admission, Alert, Block, BudgetLimits, CodeHash, Cond, Config, Effects, Env,
    FactsError, Field, Final, Key, NotNow, Op, Pool, Prices, Ratio, Removal, Status, StorageSlot,
    Subject, Wait, Waits, Wakeable, Window,
    test_utils::{Edits, TestTx, World},
};
use proptest::prelude::*;

const LIMIT: u128 = 1 << 120;

/// A condition as the model evaluates it. The built-in ones are written out here rather than
/// taken from the pool.
#[derive(Debug, Clone, Copy)]
enum Check {
    /// The fee cap covers the base fee.
    BaseFee(u128),
    /// The gas limit fits in a block.
    Gas(u64),
    /// The block is at or after this time.
    After(u64),
    /// The block is at or before this time.
    Until(u64),
    /// A condition the sender wrote, as the model reads it.
    User(UserCheck),
}

/// A user condition as the model evaluates it. The model merges the ordered conditions on one
/// subject itself: the highest lower bound and the lowest upper bound. An equality on a value
/// that only grows is both bounds.
#[derive(Debug, Clone, Copy)]
enum UserCheck {
    /// `value >= bound`.
    AtLeast(Subject, U256),
    /// `value < bound`.
    Below(Subject, U256),
    /// A comparison the pool does not merge.
    Exact(Cond),
}

impl UserCheck {
    /// The checks the conditions `conds` reduce to. A condition that always holds is dropped
    /// first, so it does not decide where a merged bound stands.
    fn of(conds: &[Cond]) -> Vec<Self> {
        let mut checks: Vec<Self> = Vec::new();
        let mut bound = |check: Self| {
            let merged = checks.iter_mut().find_map(|other| match (other, check) {
                (Self::AtLeast(s, old), Self::AtLeast(subject, new)) if *s == subject => {
                    *old = (*old).max(new);
                    Some(())
                }
                (Self::Below(s, old), Self::Below(subject, new)) if *s == subject => {
                    *old = (*old).min(new);
                    Some(())
                }
                _ => None,
            });
            if merged.is_none() {
                checks.push(check);
            }
        };
        for cond in conds.iter().filter(|cond| !always(cond)) {
            let (subject, value) = (cond.subject, cond.value);
            let next = value.checked_add(U256::from(1));
            match cond.op {
                Op::Ge => bound(Self::AtLeast(subject, value)),
                Op::Gt => bound(Self::AtLeast(
                    subject,
                    next.expect("conditions that never hold are dropped"),
                )),
                Op::Lt => bound(Self::Below(subject, value)),
                Op::Le => {
                    if let Some(next) = next {
                        bound(Self::Below(subject, next));
                    }
                }
                Op::Eq if subject.key().is_monotone() => {
                    bound(Self::AtLeast(subject, value));
                    if let Some(next) = next {
                        bound(Self::Below(subject, next));
                    }
                }
                Op::Eq | Op::Ne => bound(Self::Exact(*cond)),
            }
        }
        checks
    }

    /// Whether checks from [`Self::of`] can never all hold: a subject's lower bound is at or
    /// above its upper bound.
    fn never(checks: &[Self]) -> bool {
        checks.iter().any(|low| {
            let Self::AtLeast(subject, from) = *low else { return false };
            checks
                .iter()
                .any(|high| matches!(*high, Self::Below(s, to) if s == subject && from >= to))
        })
    }

    const fn subject(&self) -> Subject {
        match *self {
            Self::AtLeast(subject, _) | Self::Below(subject, _) => subject,
            Self::Exact(cond) => cond.subject,
        }
    }

    fn holds(&self, world: &World) -> bool {
        let value = read(self.subject(), world);
        match *self {
            Self::AtLeast(_, from) => value >= from,
            Self::Below(_, to) => value < to,
            Self::Exact(cond) => compare(value, cond.op, cond.value),
        }
    }

    /// Whether it fails now and on every later block.
    fn expired(&self, world: &World) -> bool {
        match *self {
            Self::Below(subject, to) if subject.key().is_monotone() => read(subject, world) >= to,
            _ => false,
        }
    }
}

fn compare(value: U256, op: Op, rhs: U256) -> bool {
    match op {
        Op::Lt => value < rhs,
        Op::Le => value <= rhs,
        Op::Eq => value == rhs,
        Op::Ne => value != rhs,
        Op::Gt => value > rhs,
        Op::Ge => value >= rhs,
    }
}

fn read(subject: Subject, world: &World) -> U256 {
    subject.field().read(world.value(subject.key()))
}

impl Check {
    fn holds(&self, world: &World) -> bool {
        let env = &world.env;
        match *self {
            Self::BaseFee(cap) => u128::from(env.base_fee) <= cap,
            Self::Gas(gas) => env.tx_gas_limit >= gas,
            Self::After(time) => env.timestamp_ms >= time,
            Self::Until(time) => env.timestamp_ms <= time,
            Self::User(check) => check.holds(world),
        }
    }

    /// Whether the check fails now and on every later block.
    fn expired(&self, world: &World) -> bool {
        match *self {
            Self::Until(time) => world.env.timestamp_ms > time,
            Self::User(check) => check.expired(world),
            _ => false,
        }
    }
}

/// The largest value a condition's field can read.
fn field_max(cond: &Cond) -> U256 {
    cond.subject.field().read(U256::MAX)
}

/// Whether a condition holds for every value its field can read.
fn always(cond: &Cond) -> bool {
    let (v, max) = (cond.value, field_max(cond));
    match cond.op {
        Op::Ge => v.is_zero(),
        Op::Le => v >= max,
        Op::Lt | Op::Ne => v > max,
        Op::Gt | Op::Eq => false,
    }
}

/// Whether a condition holds for no value its field can read.
fn never(cond: &Cond) -> bool {
    let (v, max) = (cond.value, field_max(cond));
    match cond.op {
        Op::Lt => v.is_zero(),
        Op::Gt => v >= max,
        Op::Ge | Op::Eq => v > max,
        Op::Le | Op::Ne => false,
    }
}

/// Whether a transaction uses the validity budget: it has a condition that can fail.
fn is_validity(tx: &TestTx) -> bool {
    tx.conds.iter().any(|cond| !always(cond))
}

/// One transaction in the model.
#[derive(Debug, Clone)]
struct ModelTx {
    tx: TestTx,
    seq: u64,
    flips: u16,
    unexplained: bool,
    /// Whether it waits for a check again.
    recheck: bool,
    /// Deadline the pool adds to a validity transaction at admission.
    lifetime: Option<u64>,
    /// Whether each user condition held when last evaluated.
    truths: Vec<bool>,
}

impl ModelTx {
    fn checks(&self) -> Vec<Check> {
        checks(&self.tx, self.lifetime)
    }

    const fn lane(&self) -> LaneOf {
        match self.tx.once {
            Some(id) => LaneOf::Once(id),
            None => LaneOf::Nonce(self.tx.sender),
        }
    }

    const fn nonce(&self) -> u64 {
        if self.tx.once.is_some() { 0 } else { self.tx.nonce }
    }
}

fn checks(tx: &TestTx, lifetime: Option<u64>) -> Vec<Check> {
    let until = tx.window.last_ms.min(lifetime.unwrap_or(u64::MAX));
    [Check::BaseFee(tx.max_fee), Check::Gas(tx.gas), Check::After(tx.window.first_ms)]
        .into_iter()
        .chain((until != u64::MAX).then_some(Check::Until(until)))
        .chain(UserCheck::of(&tx.conds).into_iter().map(Check::User))
        .collect()
}

fn cost(tx: &TestTx, account: Address, prices: &Prices) -> U256 {
    let gas = U256::from(tx.gas);
    let fees = gas * U256::from(tx.max_fee)
        + U256::from(tx.l1_units) * prices.l1.num / U256::from(prices.l1.den.get())
        + gas * prices.operator.num / U256::from(prices.operator.den.get())
        + prices.operator_constant;
    let payer = tx.sponsor.unwrap_or(tx.sender);
    let mut cost = U256::ZERO;
    if account == tx.sender {
        cost += tx.value + tx.coinbase_tip;
    }
    if account == payer {
        cost += fees;
    }
    cost
}

fn accounts(tx: &TestTx) -> Vec<Address> {
    let mut accounts = vec![tx.sender];
    accounts.extend(tx.sponsor);
    accounts.extend(&tx.named);
    accounts
}

/// Everything derived from the transactions and the chain.
#[derive(Debug, Clone)]
struct Derived {
    status: Vec<Status>,
    waits: Vec<Waits>,
    standing: Vec<(bool, i128, Reverse<u64>, Reverse<u64>)>,
    /// The state key it is filed under, when it is its lane's first Parked transaction, in
    /// order, and fails only user checks on state keys: the key of the first one.
    wakeable: Vec<Option<Key>>,
}

fn own_terms(tx: &TestTx) -> (u128, u128) {
    let coinbase =
        u128::try_from(tx.coinbase_tip / U256::from(tx.gas)).unwrap_or(u128::MAX).min(LIMIT);
    (tx.tip.min(LIMIT) + coinbase, tx.max_fee.min(LIMIT) + coinbase)
}

/// A lane as the model keys it: a sender's nonce sequence, or a one-time id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LaneOf {
    Nonce(Address),
    Once(B256),
}

fn lanes(txs: &[ModelTx]) -> BTreeMap<LaneOf, Vec<usize>> {
    let mut lanes: BTreeMap<LaneOf, Vec<usize>> = BTreeMap::new();
    for (i, tx) in txs.iter().enumerate() {
        lanes.entry(tx.lane()).or_default().push(i);
    }
    for members in lanes.values_mut() {
        members.sort_by_key(|i| txs[*i].nonce());
    }
    lanes
}

fn derive(txs: &[ModelTx], world: &World) -> Derived {
    let n = txs.len();
    let mut waits = vec![Waits::NONE; n];
    for (i, tx) in txs.iter().enumerate() {
        for check in tx.checks() {
            if !check.holds(world) {
                let wait = match check {
                    Check::BaseFee(_) => Wait::BelowBaseFee,
                    _ => Wait::Condition,
                };
                waits[i].insert(wait);
            }
        }
        if tx.unexplained {
            waits[i].insert(Wait::Unexplained);
        }
        if tx.recheck {
            waits[i].insert(Wait::Recheck);
        }
    }

    let lanes = lanes(txs);
    let mut terms = vec![(0u128, 0u128, 0u64); n];
    for members in lanes.values() {
        let mut prefix: Option<(u128, u128, u64)> = None;
        for &i in members {
            let (tip, cap) = own_terms(&txs[i].tx);
            let own = (tip, cap, txs[i].seq);
            let next = prefix.map_or(own, |p| (p.0.min(own.0), p.1.min(own.1), p.2.max(own.2)));
            terms[i] = next;
            prefix = Some(next);
        }
    }

    let mut by_account: BTreeMap<Address, Vec<usize>> = BTreeMap::new();
    for (i, tx) in txs.iter().enumerate() {
        for account in accounts(&tx.tx) {
            by_account.entry(account).or_default().push(i);
        }
    }
    for (account, mut members) in by_account {
        members.sort_by_key(|i| (terms[*i].2, txs[*i].nonce()));
        let balance = world.account(account).balance;
        let mut sum = U256::ZERO;
        for i in members {
            sum = sum.saturating_add(cost(&txs[i].tx, account, &world.env.prices));
            if sum > balance {
                waits[i].insert(Wait::Funds);
            }
        }
    }

    let mut status = vec![Status::Parked; n];
    let mut wakeable = vec![None; n];
    for (lane, members) in &lanes {
        let next = match lane {
            LaneOf::Nonce(sender) => Some(world.account(*sender).nonce),
            LaneOf::Once(_) => None,
        };
        let in_order = |position: usize, i: usize| {
            next.is_none_or(|next| txs[i].nonce() == next + position as u64)
        };
        let ready = members
            .iter()
            .enumerate()
            .take_while(|(position, i)| in_order(*position, **i) && waits[**i].is_empty())
            .count();
        for &i in &members[..ready] {
            status[i] = Status::Ready;
        }
        if let Some(&i) = members.get(ready).filter(|i| in_order(ready, **i)) {
            let checks = txs[i].checks();
            let unmet: Vec<_> = checks
                .iter()
                .filter(|check| !check.holds(world))
                .map(|check| match check {
                    Check::User(user) if user.subject().key().is_state() => {
                        Some(user.subject().key())
                    }
                    _ => None,
                })
                .collect();
            wakeable[i] = match unmet.first() {
                Some(&first)
                    if waits[i] == Waits::from(Wait::Condition)
                        && unmet.iter().all(Option::is_some) =>
                {
                    first
                }
                _ => None,
            };
        }
    }

    let base_fee = i128::from(world.env.base_fee);
    let standing = (0..n)
        .map(|i| {
            let rank = (terms[i].0 as i128).min(terms[i].1 as i128 - base_fee);
            (status[i] == Status::Ready, rank, Reverse(terms[i].2), Reverse(txs[i].nonce()))
        })
        .collect();
    Derived { status, waits, standing, wakeable }
}

fn truths(tx: &TestTx, world: &World) -> Vec<bool> {
    UserCheck::of(&tx.conds).iter().map(|check| check.holds(world)).collect()
}

fn allows_replacement(config: &Config, old: &TestTx, new: &TestTx) -> bool {
    if is_validity(old) && is_validity(new) {
        return new.max_fee > old.max_fee;
    }
    let bump = |fee: u128| fee + fee * u128::from(config.replacement_bump_percent) / 100;
    new.max_fee >= bump(old.max_fee) && new.tip >= bump(old.tip)
}

fn same_slot(a: &TestTx, b: &TestTx) -> bool {
    match (a.once, b.once) {
        (Some(x), Some(y)) => x == y,
        (None, None) => a.sender == b.sender && a.nonce == b.nonce,
        _ => false,
    }
}

/// The naive model of the pool.
#[derive(Debug, Clone)]
struct Model {
    config: Config,
    txs: Vec<ModelTx>,
    next_seq: u64,
    /// Transactions marked for a check again, ever.
    marked: usize,
    /// Transactions reported since the last block, in order.
    reported: Vec<TxHash>,
}

type Removed = Vec<(TxHash, Removal)>;

impl Model {
    /// Admits `tx`. `kept` is the transaction it was before a check again, whose arrival,
    /// flips and lifetime it keeps.
    fn admit(
        &mut self,
        world: &World,
        tx: &TestTx,
        stale: bool,
        kept: Option<&ModelTx>,
    ) -> (Admission, Removed) {
        let refuse = |admission| (admission, Vec::new());
        if self.txs.iter().any(|other| other.tx.hash() == tx.hash()) {
            return refuse(Admission::Held);
        }
        if stale {
            return refuse(Admission::Stale);
        }
        if tx.once.is_none() && tx.nonce < world.account(tx.sender).nonce {
            return refuse(Admission::Final(Final::SlotConsumed));
        }
        let validity = is_validity(tx);
        let replaced = self.txs.iter().position(|other| same_slot(&other.tx, tx));
        // A replacement keeps the flips and the lifetime, which runs from the first admission
        // into the slot; a check again keeps the arrival too.
        let (seq, flips, lifetime) = match kept {
            Some(old) => (old.seq, old.flips, old.lifetime),
            None => (
                self.next_seq,
                replaced.map_or(0, |old| self.txs[old].flips),
                replaced.and_then(|old| self.txs[old].lifetime),
            ),
        };
        let lifetime = validity.then(|| {
            lifetime
                .unwrap_or_else(|| world.env.timestamp_ms + self.config.max_validity_lifetime_ms)
        });
        if checks(tx, lifetime).iter().any(|check| check.expired(world)) {
            return refuse(Admission::Final(Final::Expired));
        }
        let prices = &world.env.prices;
        if accounts(tx)
            .into_iter()
            .any(|account| cost(tx, account, prices) > world.account(account).balance)
        {
            return refuse(Admission::NotNow(NotNow::InsufficientFunds));
        }
        if let Some(old) = replaced
            && !allows_replacement(&self.config, &self.txs[old].tx, tx)
        {
            return refuse(Admission::NotNow(NotNow::Underpriced));
        }

        let mut wanted: BTreeMap<StorageSlot, Vec<Field>> = BTreeMap::new();
        let staying = self.txs.iter().enumerate().filter(|(i, _)| Some(*i) != replaced);
        for cond in staying.flat_map(|(_, other)| &other.tx.conds).chain(&tx.conds) {
            // A condition that always holds is never watched, so its field takes no room.
            if let Subject::Storage(slot, field) = cond.subject
                && !always(cond)
            {
                wanted.entry(slot).or_default().push(field);
            }
        }
        for fields in wanted.values_mut() {
            fields.sort();
            fields.dedup();
            if fields.len() > self.config.max_fields_per_slot {
                return refuse(Admission::NotNow(NotNow::SlotFieldsFull));
            }
        }

        let newcomer = ModelTx {
            tx: tx.clone(),
            seq,
            flips,
            unexplained: false,
            recheck: false,
            lifetime,
            truths: truths(tx, world),
        };
        let current = derive(&self.txs, world);
        let mut hypothetical: Vec<ModelTx> = self
            .txs
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != replaced)
            .map(|(_, tx)| tx.clone())
            .collect();
        hypothetical.push(newcomer.clone());
        let standing = *derive(&hypothetical, world).standing.last().unwrap();

        let mut victims: Vec<usize> = Vec::new();
        let frees = |victims: &[usize], i: usize| Some(i) == replaced || victims.contains(&i);
        for account in accounts(tx) {
            let named: Vec<usize> = (0..self.txs.len())
                .filter(|i| accounts(&self.txs[*i].tx).contains(&account) && !frees(&victims, *i))
                .collect();
            if named.len() < self.config.max_account_txs.get() {
                continue;
            }
            if !standing.0 {
                return refuse(Admission::NotNow(NotNow::AccountFull));
            }
            // Outside the newcomer's lane first: its own lane only when nothing else is Parked.
            let victim = named
                .into_iter()
                .filter(|i| current.status[*i] == Status::Parked)
                .min_by_key(|i| (self.txs[*i].lane() == newcomer.lane(), current.standing[*i]));
            match victim {
                Some(victim) => self.evict(victim, &mut victims),
                None => return refuse(Admission::NotNow(NotNow::AccountFull)),
            }
        }

        let limits = if validity { self.config.validity } else { self.config.regular };
        let in_budget = |i: usize| is_validity(&self.txs[i].tx) == validity;
        let fits = |victims: &[usize]| {
            let held = (0..self.txs.len()).filter(|i| in_budget(*i) && !frees(victims, *i));
            let (count, bytes) = held.fold((1, tx.size as usize), |(count, bytes), i| {
                (count + 1, bytes + self.txs[i].tx.size as usize)
            });
            count <= limits.max_count && bytes <= limits.max_bytes
        };
        if !fits(&victims) {
            let mut candidates: Vec<usize> =
                (0..self.txs.len()).filter(|i| in_budget(*i)).collect();
            candidates.sort_by_key(|i| current.standing[*i]);
            // Every entry looked at counts toward the scan: each candidate, and every later
            // member of a victim's lane, freed already or not.
            let mut scan = self.config.max_eviction_scan;
            let mut made_room = false;
            for i in candidates {
                let Some(left) = scan.checked_sub(1) else { break };
                scan = left;
                if current.standing[i] >= standing {
                    break;
                }
                if frees(&victims, i) || self.txs[i].lane() == newcomer.lane() {
                    continue;
                }
                let suffix = self.txs.iter().filter(|other| {
                    other.lane() == self.txs[i].lane() && other.nonce() > self.txs[i].nonce()
                });
                let Some(left) = scan.checked_sub(suffix.count()) else { break };
                scan = left;
                self.evict(i, &mut victims);
                if fits(&victims) {
                    made_room = true;
                    break;
                }
            }
            if !made_room {
                return refuse(Admission::NotNow(NotNow::PoolFull));
            }
        }

        let mut drop: Vec<(usize, Removal)> =
            victims.iter().map(|i| (*i, Removal::Evicted)).collect();
        if let Some(old) = replaced {
            drop.push((old, Removal::Replaced));
        }
        drop.sort_by_key(|(i, _)| Reverse(*i));
        let removed = drop.into_iter().map(|(i, reason)| (self.txs.remove(i).tx.hash(), reason));
        let removed = removed.collect();
        self.txs.push(newcomer);
        if kept.is_none() {
            self.next_seq += 1;
        }
        (Admission::Held, removed)
    }

    /// A check again of `tx` at the head, or at another head when `stale`.
    fn recheck(&mut self, world: &World, tx: &TestTx, stale: bool) -> (Admission, Removed) {
        if stale {
            return (Admission::Stale, Vec::new());
        }
        match self.txs.iter().position(|other| other.tx.hash() == tx.hash()) {
            Some(i) if self.txs[i].recheck => {
                let old = self.txs.remove(i);
                let (admission, mut removed) = self.admit(world, tx, false, Some(&old));
                if admission != Admission::Held {
                    removed.push((old.tx.hash(), Removal::Refused));
                }
                (admission, removed)
            }
            Some(_) => (Admission::Held, Vec::new()),
            None => self.admit(world, tx, false, None),
        }
    }

    /// A check again refused `hash`, or, if `build`, the builder did.
    fn refuse(&mut self, hash: TxHash, build: bool) -> Removed {
        let mut removed = Vec::new();
        self.remove_where(&mut removed, |tx| {
            (tx.tx.hash() == hash && (build || tx.recheck)).then_some(Removal::Refused)
        });
        removed
    }

    /// Marks the transactions `which` selects for a check again.
    fn mark(&mut self, which: impl Fn(&ModelTx) -> bool) {
        for tx in &mut self.txs {
            if !tx.recheck && which(tx) {
                tx.recheck = true;
                self.marked += 1;
            }
        }
    }

    /// Adds transaction `i` and every transaction after it in its lane, in any budget.
    fn evict(&self, i: usize, victims: &mut Vec<usize>) {
        for (j, other) in self.txs.iter().enumerate() {
            if other.lane() == self.txs[i].lane()
                && other.nonce() >= self.txs[i].nonce()
                && !victims.contains(&j)
            {
                victims.push(j);
            }
        }
    }

    /// Counts the flips of the keys `keys` selects: one per key on which at least one user
    /// condition changed truth, whatever the conjunction does.
    fn count_flips(&mut self, world: &World, keys: impl Fn(Key) -> bool + Copy) {
        for tx in &mut self.txs {
            let now = truths(&tx.tx, world);
            let checks = UserCheck::of(&tx.tx.conds);
            let mut flipped: Vec<Key> = checks
                .iter()
                .zip(tx.truths.iter().zip(&now))
                .filter(|(check, (before, after))| keys(check.subject().key()) && before != after)
                .map(|(check, _)| check.subject().key())
                .collect();
            flipped.sort();
            flipped.dedup();
            tx.flips += flipped.len() as u16;
            for (i, check) in checks.iter().enumerate() {
                if keys(check.subject().key()) {
                    tx.truths[i] = now[i];
                }
            }
        }
    }

    fn remove_where(
        &mut self,
        removed: &mut Removed,
        reason: impl Fn(&ModelTx) -> Option<Removal>,
    ) {
        self.txs.retain(|tx| {
            let reason = reason(tx);
            if let Some(reason) = reason {
                removed.push((tx.tx.hash(), reason));
            }
            reason.is_none()
        });
    }

    fn env_stage(&mut self, world: &World, old: &Env, removed: &mut Removed) {
        // Only the user conditions on time and block number release an unexplained failure:
        // the base fee, the gas limit, the window and the prices have their own waits.
        let new = &world.env;
        for tx in &mut self.txs {
            let reads = |subject: Subject| {
                tx.tx.conds.iter().any(|cond| cond.subject == subject && !always(cond))
            };
            if old.timestamp_ms != new.timestamp_ms && reads(Subject::Timestamp)
                || old.number != new.number && reads(Subject::Number)
            {
                tx.unexplained = false;
            }
        }
        self.count_flips(world, |key| matches!(key, Key::Timestamp | Key::Number));
        let max_flips = self.config.max_flips.get();
        self.remove_where(removed, |tx| {
            if tx.checks().iter().any(|check| check.expired(world)) {
                Some(Removal::Expired)
            } else {
                (tx.flips >= max_flips).then_some(Removal::Flapping)
            }
        });
        if old.rules != new.rules {
            self.mark(|_| true);
        }
    }

    /// Moves across `block`; returns what it removed, and, when it extends, an alert for each
    /// transaction reported on its parent that it leaves unexplained.
    fn step(
        &mut self,
        world: &World,
        old: &Env,
        block: &Block,
        extend: bool,
    ) -> (Removed, Vec<Alert>) {
        let mut removed = Vec::new();
        self.count_flips(world, |key| {
            matches!(key, Key::Balance(_) | Key::Nonce(_) | Key::Storage(_))
        });
        let max_flips = self.config.max_flips.get();
        let flapping: Vec<TxHash> =
            self.txs.iter().filter(|tx| tx.flips >= max_flips).map(|tx| tx.tx.hash()).collect();

        let reason = |hash: TxHash| {
            if extend && block.txs.contains(&hash) {
                Removal::Included
            } else {
                Removal::SlotConsumed
            }
        };
        self.remove_where(&mut removed, |tx| {
            let consumed = tx.tx.once.map_or_else(
                || tx.tx.nonce < world.account(tx.tx.sender).nonce,
                |id| extend && block.onces.contains(&id),
            );
            consumed.then(|| reason(tx.tx.hash()))
        });

        let code_changed: Vec<Address> = block
            .changes
            .accounts
            .iter()
            .filter(|(_, change)| change.before.code_hash != change.after.code_hash)
            .map(|(address, _)| *address)
            .collect();
        self.mark(|tx| accounts(&tx.tx).iter().any(|account| code_changed.contains(account)));

        let changed_accounts: Vec<Address> = block
            .changes
            .accounts
            .iter()
            .filter(|(_, change)| change.before != change.after)
            .map(|(address, _)| *address)
            .collect();
        let mut changed_keys: Vec<Key> = changed_accounts
            .iter()
            .flat_map(|address| [Key::Balance(*address), Key::Nonce(*address)])
            .collect();
        changed_keys.extend(
            block
                .changes
                .storage
                .iter()
                .filter(|(_, change)| change.before != change.after)
                .map(|(slot, _)| Key::Storage(*slot)),
        );
        for tx in &mut self.txs {
            let released =
                accounts(&tx.tx).iter().any(|account| changed_accounts.contains(account))
                    || tx
                        .tx
                        .conds
                        .iter()
                        .any(|cond| !always(cond) && changed_keys.contains(&cond.subject.key()));
            if released {
                tx.unexplained = false;
            }
        }

        self.remove_where(&mut removed, |tx| {
            flapping.contains(&tx.tx.hash()).then_some(Removal::Flapping)
        });
        self.env_stage(world, old, &mut removed);
        let mut alerts = Vec::new();
        for hash in core::mem::take(&mut self.reported) {
            let alert = Alert::Unexplained(hash);
            let unexplained = self.txs.iter().any(|tx| tx.tx.hash() == hash && tx.unexplained);
            if extend && unexplained && !alerts.contains(&alert) {
                alerts.push(alert);
            }
        }
        (removed, alerts)
    }

    /// Parks a reported transaction, Ready or wakeable; the next block decides whether it
    /// alerts.
    fn report(&mut self, world: &World, parent: B256, hash: TxHash) {
        if parent != world.head.hash {
            return;
        }
        let derived = derive(&self.txs, world);
        match self.txs.iter().position(|tx| tx.tx.hash() == hash) {
            Some(i) if derived.status[i] == Status::Ready || derived.wakeable[i].is_some() => {
                self.txs[i].unexplained = true;
                self.reported.push(hash);
            }
            _ => {}
        }
    }
}

const ADDRESSES: [Address; 4] = [
    Address::repeat_byte(0xa1),
    Address::repeat_byte(0xb2),
    Address::repeat_byte(0xc3),
    Address::repeat_byte(0xd4),
];
const CONTRACT: Address = Address::repeat_byte(0xee);
const BALANCES: [u64; 5] = [0, 1_000_000, 3_000_000, 10_000_000, 1_000_000_000_000];
const GAS_LIMITS: [u64; 3] = [30_000_000, 21_000, 20_000];

fn slot(index: u64) -> StorageSlot {
    StorageSlot { address: CONTRACT, slot: U256::from(index) }
}

fn subject(index: usize) -> Subject {
    match index {
        0..4 => Subject::Balance(ADDRESSES[index]),
        4..8 => Subject::Nonce(ADDRESSES[index - 4]),
        8 => Subject::Storage(slot(0), Field::FULL),
        9 => Subject::Storage(slot(0), Field::new(8, 8).unwrap()),
        10 => Subject::Storage(slot(0), Field::new(0, 4).unwrap()),
        11 => Subject::Storage(slot(1), Field::FULL),
        12 => Subject::Storage(slot(1), Field::new(0, 4).unwrap()),
        13 => Subject::Number,
        _ => Subject::Timestamp,
    }
}

fn scale(subject: Subject, value: u64) -> U256 {
    match subject {
        Subject::Balance(_) => U256::from(BALANCES[value as usize % BALANCES.len()]),
        Subject::Timestamp => U256::from(value * 2_000),
        _ => U256::from(value),
    }
}

#[derive(Debug, Clone)]
struct AdmitSpec {
    sender: usize,
    sponsor: Option<usize>,
    named: Vec<usize>,
    nonce: u64,
    once: Option<u8>,
    /// Start and length of the window, in blocks from the next one; no end if `None`.
    window: Option<(u64, Option<u64>)>,
    max_fee: u128,
    tip: u128,
    gas: u64,
    value: u64,
    coinbase: u64,
    size: u32,
    l1: u64,
    conds: Vec<(usize, Op, u64)>,
    stale: bool,
}

#[derive(Debug, Clone)]
struct BlockSpec {
    balances: Vec<(usize, usize)>,
    bumps: Vec<(usize, u64)>,
    include: bool,
    storage: Vec<(u64, u64)>,
    code: Option<usize>,
    base_fee: u64,
    onces: Vec<u8>,
}

#[derive(Debug, Clone)]
struct EnvSpec {
    base_fee: u64,
    time_ms: u64,
    l1: u64,
    operator: u64,
    gas_limit: usize,
    rules: bool,
}

#[derive(Debug, Clone)]
enum Action {
    Admit(AdmitSpec),
    Block(BlockSpec),
    Rewind,
    Env(EnvSpec),
    Report {
        pick: usize,
        stale: bool,
    },
    /// A check again: of a transaction waiting for one if `marked` and there is one, else of
    /// any transaction ever submitted.
    Recheck {
        pick: usize,
        marked: bool,
        stale: bool,
    },
    /// A check again refused a transaction waiting for one if `marked`, else any; or, if
    /// `build`, the builder refused it.
    Refuse {
        pick: usize,
        marked: bool,
        build: bool,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![Just(Op::Lt), Just(Op::Le), Just(Op::Eq), Just(Op::Ne), Just(Op::Gt), Just(Op::Ge)]
}

fn admit_spec() -> impl Strategy<Value = AdmitSpec> {
    (
        (
            0..4usize,
            prop::option::weighted(0.2, 0..4usize),
            prop::collection::vec(0..4usize, 0..2),
            0..5u64,
        ),
        (
            prop::option::weighted(0.1, 0..3u8),
            prop::option::weighted(0.15, (0..3u64, prop::option::of(0..4u64))),
        ),
        (
            1..60u128,
            0..60u128,
            prop_oneof![9 => Just(21_000u64), 1 => Just(25_000u64)],
            prop_oneof![3 => Just(0u64), 1 => 1..2_000_000u64],
            prop_oneof![3 => Just(0u64), 1 => 1..2_000_000u64],
        ),
        (50..300u32, 0..1_000u64),
        prop_oneof![
            2 => Just(Vec::new()),
            1 => prop::collection::vec(
                (0..15usize, op(), prop_oneof![9 => 0..6u64, 1 => prop::sample::select(vec![15u64, 16, 255, 256])]),
                1..4,
            ),
        ],
        prop::bool::weighted(0.05),
    )
        .prop_map(
            |(
                (sender, sponsor, named, nonce),
                (once, window),
                (max_fee, tip, gas, value, coinbase),
                (size, l1),
                conds,
                stale,
            )| AdmitSpec {
                sender,
                sponsor,
                named,
                nonce,
                once,
                window,
                max_fee,
                tip: tip.min(max_fee),
                gas,
                value,
                coinbase,
                size,
                l1,
                conds,
                stale,
            },
        )
}

fn block_spec() -> impl Strategy<Value = BlockSpec> {
    (
        prop::collection::vec((0..4usize, prop_oneof![1 => 0..3usize, 3 => 3..5usize]), 0..3),
        prop::collection::vec((0..4usize, 1..3u64), 0..3),
        any::<bool>(),
        prop::collection::vec((0..2u64, 0..0x600u64), 0..3),
        prop::option::weighted(0.1, 0..4usize),
        prop::sample::select(vec![5u64, 10, 20, 40]),
        prop::collection::vec(0..3u8, 0..2),
    )
        .prop_map(|(balances, bumps, include, storage, code, base_fee, onces)| BlockSpec {
            balances,
            bumps,
            include,
            storage,
            code,
            base_fee,
            onces,
        })
}

fn env_spec() -> impl Strategy<Value = EnvSpec> {
    (
        prop::sample::select(vec![5u64, 10, 20, 40]),
        0..5_000u64,
        0..2_000u64,
        prop_oneof![3 => Just(0u64), 1 => 1..20u64],
        prop_oneof![4 => Just(0usize), 1 => 1..GAS_LIMITS.len()],
        prop::bool::weighted(0.2),
    )
        .prop_map(|(base_fee, time_ms, l1, operator, gas_limit, rules)| EnvSpec {
            base_fee,
            time_ms,
            l1,
            operator,
            gas_limit,
            rules,
        })
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        8 => admit_spec().prop_map(Action::Admit),
        3 => block_spec().prop_map(Action::Block),
        1 => Just(Action::Rewind),
        1 => env_spec().prop_map(Action::Env),
        1 => (any::<usize>(), prop::bool::weighted(0.2))
            .prop_map(|(pick, stale)| Action::Report { pick, stale }),
        2 => (any::<usize>(), prop::bool::weighted(0.8), prop::bool::weighted(0.1))
            .prop_map(|(pick, marked, stale)| Action::Recheck { pick, marked, stale }),
        1 => (any::<usize>(), any::<bool>(), prop::bool::weighted(0.3))
            .prop_map(|(pick, marked, build)| Action::Refuse { pick, marked, build }),
    ]
}

const fn once_id(index: u8) -> B256 {
    B256::repeat_byte(index + 1)
}

/// A transaction from `spec`, made well formed: no account named twice, no condition that can
/// never hold, and a window that ends for a one-time id.
fn test_tx(id: u64, spec: &AdmitSpec, world: &World) -> TestTx {
    let sender = ADDRESSES[spec.sender];
    let mut tx =
        TestTx::new(id, sender, (world.account(sender).nonce + spec.nonce).saturating_sub(1));
    tx.once = spec.once.map(once_id);
    let block = |blocks: u64| world.env.timestamp_ms + blocks * 2_000;
    tx.window = match spec.window {
        Some((start, length)) => Window {
            first_ms: block(start),
            last_ms: length.map_or(u64::MAX, |length| block(start + length)),
        },
        None => Window::ANY,
    };
    if tx.once.is_some() && !tx.window.ends() {
        tx.window.last_ms = block(spec.nonce).max(tx.window.first_ms);
    }
    tx.max_fee = spec.max_fee;
    tx.tip = spec.tip;
    tx.gas = spec.gas;
    tx.value = U256::from(spec.value);
    tx.coinbase_tip = U256::from(spec.coinbase);
    tx.sponsor = spec.sponsor.map(|sponsor| ADDRESSES[sponsor]).filter(|s| *s != tx.sender);
    for named in &spec.named {
        let named = ADDRESSES[*named];
        if !accounts(&tx).contains(&named) {
            tx.named.push(named);
        }
    }
    tx.size = spec.size;
    tx.l1_units = spec.l1;
    tx.conds = spec
        .conds
        .iter()
        .map(|(index, op, value)| {
            let subject = subject(*index);
            Cond { subject, op: *op, value: scale(subject, *value) }
        })
        .filter(|cond| !never(cond))
        .collect();
    tx
}

fn config() -> Config {
    Config {
        regular: BudgetLimits { max_count: 6, max_bytes: 1_000 },
        validity: BudgetLimits { max_count: 4, max_bytes: 700 },
        max_account_txs: 3.try_into().unwrap(),
        max_flips: 4.try_into().unwrap(),
        replacement_bump_percent: 10,
        max_fields_per_slot: 2,
        max_validity_lifetime_ms: 8_000,
        max_eviction_scan: 6,
    }
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

fn removed_of(fx: &Effects<()>) -> Removed {
    sorted(fx.removed.iter().map(|removed| (removed.hash, removed.reason)).collect())
}

/// The wake index folded from every input's [`Effects::wake`], which emits a record only when
/// it changes.
type WakeIndex = BTreeMap<TxHash, Arc<Wakeable<()>>>;

fn fold_wake(index: &mut WakeIndex, fx: &Effects<()>) -> Result<(), TestCaseError> {
    for (hash, record) in &fx.wake {
        match record {
            Some(record) => {
                let old = index.insert(*hash, Arc::clone(record));
                prop_assert!(
                    old.is_none_or(|old| {
                        (old.terms, old.waits_on) != (record.terms, record.waits_on)
                    }),
                    "re-emitted an unchanged record"
                );
            }
            None => prop_assert!(index.remove(hash).is_some(), "dropped an unknown record"),
        }
    }
    Ok(())
}

fn state_keys(keys: impl Iterator<Item = Key>) -> Vec<Key> {
    let mut keys: Vec<Key> = keys.filter(|key| key.is_state()).collect();
    keys.sort();
    keys.dedup();
    keys
}

fn check(
    pool: &Pool<()>,
    model: &Model,
    world: &World,
    wake: &WakeIndex,
) -> Result<(), TestCaseError> {
    pool.audit().map_err(|error| TestCaseError::fail(error.to_string()))?;
    prop_assert_eq!(pool.head(), world.head);
    prop_assert_eq!(pool.len(), model.txs.len());
    let derived = derive(&model.txs, world);
    for (i, tx) in model.txs.iter().enumerate() {
        let info = pool.get(&tx.tx.hash());
        prop_assert!(info.is_some(), "missing {:?}", tx.tx.hash());
        let info = info.unwrap();
        prop_assert_eq!(info.status, derived.status[i], "status of tx {}", tx.tx.id);
        prop_assert_eq!(info.waits, derived.waits[i], "waits of tx {}", tx.tx.id);
    }
    let mut ready: Vec<usize> =
        (0..model.txs.len()).filter(|i| derived.status[*i] == Status::Ready).collect();
    ready.sort_by_key(|i| Reverse(derived.standing[*i]));
    let expected: Vec<_> =
        ready.iter().map(|i| (model.txs[*i].tx.hash(), derived.standing[*i])).collect();
    let actual: Vec<_> = pool
        .ready()
        .map(|ranked| {
            let standing = ranked.standing;
            (ranked.hash, (standing.ready, standing.rank, standing.arrival, standing.nonce))
        })
        .collect();
    prop_assert_eq!(pool.ready_len(), expected.len());
    prop_assert_eq!(actual, expected);

    let mut expected: Vec<_> = (0..model.txs.len())
        .filter_map(|i| Some((i, derived.wakeable[i]?)))
        .map(|(i, waits_on)| {
            let tx = &model.txs[i].tx;
            let (_, rank, arrival, nonce) = derived.standing[i];
            // The pool drops the conditions that always hold.
            let keys = tx.conds.iter().filter(|cond| !always(cond)).map(|cond| cond.subject.key());
            let keys = state_keys(keys);
            (tx.hash(), (true, rank, arrival, nonce), keys, waits_on)
        })
        .collect();
    expected.sort_by_key(|(hash, ..)| *hash);
    let actual: Vec<_> = wake
        .iter()
        .map(|(hash, record)| {
            let standing = record.standing(world.env.base_fee);
            let keys = state_keys(record.preds.iter().map(|pred| pred.key));
            let standing = (standing.ready, standing.rank, standing.arrival, standing.nonce);
            (*hash, standing, keys, record.waits_on.key)
        })
        .collect();
    prop_assert_eq!(actual, expected, "wake index");
    Ok(())
}

fn statuses(model: &Model, world: &World) -> BTreeMap<TxHash, Status> {
    let derived = derive(&model.txs, world);
    model.txs.iter().zip(derived.status).map(|(tx, status)| (tx.tx.hash(), status)).collect()
}

/// The block edits `spec` describes, at the current state of `world` and `model`.
fn edits(spec: &BlockSpec, world: &World, model: &Model) -> Edits {
    let mut edits = Edits::default();
    let state = |edits: &Edits, address: Address| {
        edits
            .accounts
            .iter()
            .rev()
            .find(|(changed, _)| *changed == address)
            .map_or_else(|| world.account(address), |(_, state)| *state)
    };
    for (address, balance) in &spec.balances {
        let address = ADDRESSES[*address];
        let balance = U256::from(BALANCES[*balance]);
        edits.accounts.push((address, AccountState { balance, ..state(&edits, address) }));
    }
    for (address, by) in &spec.bumps {
        let sender = ADDRESSES[*address];
        let next = world.account(sender).nonce + by;
        edits.accounts.push((sender, AccountState { nonce: next, ..state(&edits, sender) }));
        if spec.include {
            edits.txs.extend(
                model
                    .txs
                    .iter()
                    .filter(|tx| {
                        tx.tx.once.is_none() && tx.tx.sender == sender && tx.tx.nonce < next
                    })
                    .map(|tx| tx.tx.hash()),
            );
        }
    }
    for (index, value) in &spec.storage {
        edits.storage.push((slot(*index), U256::from(*value)));
    }
    if let Some(address) = spec.code {
        let address = ADDRESSES[address];
        let after = AccountState {
            code_hash: CodeHash::new(B256::repeat_byte(9)),
            ..state(&edits, address)
        };
        edits.accounts.push((address, after));
    }
    edits.onces = spec.onces.iter().map(|index| once_id(*index)).collect();
    if spec.include {
        edits.txs.extend(
            model
                .txs
                .iter()
                .filter(|tx| tx.tx.once.is_some_and(|id| edits.onces.contains(&id)))
                .map(|tx| tx.tx.hash()),
        );
    }
    edits.env = Some(Env {
        number: world.head.number + 2,
        timestamp_ms: world.env.timestamp_ms + 2_000,
        base_fee: spec.base_fee,
        ..world.env
    });
    edits
}

/// A transaction waiting for a check again if `marked` and there is one, else one ever
/// submitted.
fn pick_tx(model: &Model, history: &[TestTx], pick: usize, marked: bool) -> Option<TestTx> {
    let waiting: Vec<&ModelTx> = model.txs.iter().filter(|tx| tx.recheck).collect();
    if marked && !waiting.is_empty() {
        return Some(waiting[pick % waiting.len()].tx.clone());
    }
    (!history.is_empty()).then(|| history[pick % history.len()].clone())
}

fn run(actions: Vec<Action>) -> Result<(), TestCaseError> {
    let mut world = World::new();
    let mut pool = Pool::new(config(), world.head, world.env);
    let mut model =
        Model { config: config(), txs: Vec::new(), next_seq: 0, marked: 0, reported: Vec::new() };
    let funded = AccountState { balance: U256::from(10_000_000u64), ..Default::default() };
    let funding = Edits {
        accounts: ADDRESSES.iter().map(|address| (*address, funded)).collect(),
        ..Default::default()
    };
    let block = world.extend(funding);
    pool.extend(&block, world.env);
    let mut next_id = 0;
    let mut wake = WakeIndex::new();
    // Every transaction submitted, for checks again of transactions the pool no longer holds.
    let mut history: Vec<TestTx> = Vec::new();

    for action in actions {
        let before = statuses(&model, &world);
        let marked = model.marked;
        let stale_at = BlockNumHash { number: world.head.number, hash: B256::repeat_byte(5) };
        let (fx, admission, removed, alerts) = match action {
            Action::Admit(spec) => {
                let tx = test_tx(next_id, &spec, &world);
                next_id += 1;
                if UserCheck::never(&UserCheck::of(&tx.conds)) {
                    prop_assert_eq!(tx.try_facts().err(), Some(FactsError::NeverHolds));
                    continue;
                }
                history.push(tx.clone());
                let checked =
                    if spec.stale { world.check_at(&tx, stale_at) } else { world.check(&tx) };
                let (admission, removed) = model.admit(&world, &tx, spec.stale, None);
                let (answer, fx) = pool.admit(checked);
                prop_assert_eq!(answer, admission, "admission of tx {}", tx.id);
                let added = answer == Admission::Held && !before.contains_key(&tx.hash());
                prop_assert_eq!(fx.added.is_some(), added, "added tx {}", tx.id);
                (fx, admission, removed, Vec::new())
            }
            Action::Block(spec) => {
                let edits = edits(&spec, &world, &model);
                let old = world.env;
                let block = world.extend(edits);
                let (removed, alerts) = model.step(&world, &old, &block, true);
                (pool.extend(&block, world.env), Admission::Held, removed, alerts)
            }
            Action::Rewind => {
                let old = world.env;
                let Some(block) = world.rewind() else { continue };
                let (removed, alerts) = model.step(&world, &old, &block, false);
                (pool.rewind(&block, world.env), Admission::Held, removed, alerts)
            }
            Action::Env(spec) => {
                let prices = Prices {
                    l1: Ratio { num: U256::from(spec.l1), den: core::num::NonZeroU64::MIN },
                    operator: Ratio {
                        num: U256::from(spec.operator),
                        den: core::num::NonZeroU64::MIN,
                    },
                    operator_constant: U256::from(spec.operator * 1_000),
                };
                let old = world.env;
                world.env = Env {
                    base_fee: spec.base_fee,
                    timestamp_ms: world.env.timestamp_ms + spec.time_ms,
                    tx_gas_limit: GAS_LIMITS[spec.gas_limit],
                    prices,
                    rules: world.env.rules + u64::from(spec.rules),
                    ..world.env
                };
                let mut removed = Vec::new();
                model.env_stage(&world, &old, &mut removed);
                (pool.set_env(world.env), Admission::Held, removed, Vec::new())
            }
            Action::Report { pick, stale } => {
                if model.txs.is_empty() {
                    continue;
                }
                let hash = model.txs[pick % model.txs.len()].tx.hash();
                let parent = if stale { B256::repeat_byte(5) } else { world.head.hash };
                model.report(&world, parent, hash);
                (pool.report(parent, hash), Admission::Held, Vec::new(), Vec::new())
            }
            Action::Recheck { pick, marked, stale } => {
                let Some(tx) = pick_tx(&model, &history, pick, marked) else { continue };
                let checked = if stale { world.check_at(&tx, stale_at) } else { world.check(&tx) };
                let (admission, removed) = model.recheck(&world, &tx, stale);
                let (answer, fx) = pool.rechecked(checked);
                prop_assert_eq!(answer, admission, "check again of tx {}", tx.id);
                (fx, admission, removed, Vec::new())
            }
            Action::Refuse { pick, marked, build } => {
                let Some(tx) = pick_tx(&model, &history, pick, marked) else { continue };
                let removed = model.refuse(tx.hash(), build);
                let fx = if build { pool.refuse(tx.hash()) } else { pool.refused(tx.hash()) };
                (fx, Admission::Held, removed, Vec::new())
            }
        };
        prop_assert_eq!(fx.rechecks.len(), model.marked - marked, "marked after {:?}", admission);
        prop_assert_eq!(removed_of(&fx), sorted(removed));
        prop_assert_eq!(&fx.alerts, &alerts);
        let after = statuses(&model, &world);
        // A new transaction is listed only once Ready; until then it counts as Parked.
        let expected_moved: Vec<(TxHash, Status)> = after
            .iter()
            .filter(|(hash, status)| before.get(*hash).unwrap_or(&Status::Parked) != *status)
            .map(|(hash, status)| (*hash, *status))
            .collect();
        let mut actual_moved: Vec<(TxHash, Status)> = fx.moved.clone();
        actual_moved.sort_by_key(|(hash, _)| *hash);
        prop_assert_eq!(actual_moved, expected_moved, "moved after {:?}", admission);
        fold_wake(&mut wake, &fx)?;
        check(&pool, &model, &world, &wake)?;
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: ProptestConfig::default().cases.max(512),
        ..ProptestConfig::default()
    })]

    #[test]
    fn pool_matches_naive_model(actions in prop::collection::vec(action(), 1..80)) {
        run(actions)?;
    }
}

/// A lane suffix counts toward the eviction scan. The newcomer, Ready on sender 3's empty
/// nonce, needs room in a full regular budget. Sender 2's Parked nonce 1 is evicted with its
/// validity successor, which is not enough, and the next candidate, sender 2's Ready nonce 0,
/// would bring a suffix of three: the scan of six ends before it.
#[test]
fn eviction_scan_counts_lane_suffixes() {
    let admit = |sender, nonce, max_fee, tip, coinbase, size, conds: Vec<(usize, Op, u64)>| {
        Action::Admit(AdmitSpec {
            sender,
            sponsor: None,
            named: Vec::new(),
            nonce,
            once: None,
            window: None,
            max_fee,
            tip,
            gas: 21_000,
            value: 0,
            coinbase,
            size,
            l1: 0,
            conds,
            stale: false,
        })
    };
    run(vec![
        admit(3, 2, 1, 0, 21_000, 50, Vec::new()),
        admit(2, 0, 10, 0, 0, 185, Vec::new()),
        admit(1, 2, 11, 1, 0, 84, Vec::new()),
        admit(2, 2, 2, 0, 0, 50, Vec::new()),
        admit(2, 3, 1, 0, 0, 50, vec![(0, Op::Lt, 1)]),
        admit(1, 0, 11, 1, 0, 213, Vec::new()),
        admit(3, 3, 1, 0, 21_000, 273, Vec::new()),
        admit(3, 0, 10, 0, 21_000, 196, Vec::new()),
    ])
    .unwrap();
}
