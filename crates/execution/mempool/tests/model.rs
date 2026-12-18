//! Property test: the pool against a naive model that recomputes every status, every funding
//! verdict and the whole order from scratch after each input.
//!
//! The model shares no code with the pool beyond the input types and the test chain: it keeps
//! a flat list of transactions and re-derives lanes, terms, funding, readiness, standings and
//! eviction choices by sorting everything, every time. It evaluates predicates from their
//! operators, not from the pool's normal form.

use std::{cmp::Reverse, collections::BTreeMap, sync::Arc};

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, TxHash, U256};
use base_mempool::{
    AccountState, Admission, Block, BudgetLimits, CONDITION_BYTES, CodeHash, Condition,
    ConditionSource, Conditional, Config, Effects, Env, Field, Key, Op, Pool, PoolRefusal,
    Predicate, Prices, Ratio, Removal, Status, StorageSlot, Subject, Wait, Waits, Wakeable, Window,
};
use common::{Edits, TestTx, World};
use proptest::prelude::*;

mod common;

const LIMIT: u128 = 1 << 120;

/// A condition as the model evaluates it. The built-in ones are written out here rather than
/// taken from the pool.
#[derive(Debug, Clone, Copy)]
enum Check {
    /// The max fee covers the base fee.
    MaxFee(u128),
    /// The block is at or after this time.
    After(u64),
    /// The block is at or before this time.
    Until(u64),
    /// A submitted predicate evaluated directly with its operator.
    Predicate(Predicate),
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
            Self::MaxFee(max_fee_per_gas) => u128::from(env.base_fee_per_gas) <= max_fee_per_gas,
            Self::After(time) => env.timestamp_ms >= time,
            Self::Until(time) => env.timestamp_ms <= time,
            Self::Predicate(predicate) => {
                compare(read(predicate.subject(), world), predicate.op(), predicate.value())
            }
        }
    }

    /// Whether the check fails now and on every later block.
    fn expired(&self, world: &World) -> bool {
        match *self {
            Self::Until(time) => world.env.timestamp_ms > time,
            // It fails now, and a value that only grows can never make it hold again.
            Self::Predicate(predicate) if predicate.subject().key().is_monotone() => {
                let value = read(predicate.subject(), world);
                match predicate.op() {
                    Op::Lt => value >= predicate.value(),
                    Op::Le | Op::Eq => value > predicate.value(),
                    Op::Gt | Op::Ge | Op::Ne => false,
                }
            }
            _ => false,
        }
    }
}

/// The largest value a predicate's field can read.
fn field_max(predicate: &Predicate) -> U256 {
    predicate.subject().field().read(U256::MAX)
}

/// Whether a predicate holds for every value its field can read.
fn always(predicate: &Predicate) -> bool {
    let (v, max) = (predicate.value(), field_max(predicate));
    match predicate.op() {
        Op::Ge => v.is_zero(),
        Op::Le => v >= max,
        Op::Lt | Op::Ne => v > max,
        Op::Gt | Op::Eq => false,
    }
}

/// Whether a predicate holds for no value its field can read.
fn never(predicate: &Predicate) -> bool {
    let (v, max) = (predicate.value(), field_max(predicate));
    match predicate.op() {
        Op::Lt => v.is_zero(),
        Op::Gt => v >= max,
        Op::Ge | Op::Eq => v > max,
        Op::Le | Op::Ne => false,
    }
}

/// The bytes a transaction holds in the pool: its encoding and its conditions, as the pool
/// normalizes them.
fn pooled_size(tx: &TestTx) -> usize {
    tx.facts().size() as usize
}

/// Whether a transaction has a predicate that can fail and uses the validity budget.
fn is_validity(tx: &TestTx) -> bool {
    tx.predicates.iter().any(|predicate| !always(predicate))
}

/// One transaction in the model.
#[derive(Debug, Clone)]
struct ModelTx {
    tx: TestTx,
    seq: u64,
}

impl ModelTx {
    fn checks(&self) -> Vec<Check> {
        checks(&self.tx)
    }

    const fn lane(&self) -> LaneOf {
        match self.tx.one_time_id {
            Some(id) => LaneOf::OneTimeId(id),
            None => LaneOf::Nonce(self.tx.sender),
        }
    }

    const fn nonce(&self) -> u64 {
        if self.tx.one_time_id.is_some() { 0 } else { self.tx.nonce }
    }
}

fn checks(tx: &TestTx) -> Vec<Check> {
    let until = tx.window.last_ms;
    [Check::MaxFee(tx.max_fee_per_gas), Check::After(tx.window.first_ms)]
        .into_iter()
        .chain((until != u64::MAX).then_some(Check::Until(until)))
        .chain(
            tx.predicates
                .iter()
                .filter(|predicate| !always(predicate))
                .copied()
                .map(Check::Predicate),
        )
        .collect()
}

/// A transaction's conditions as the pool compares the same bytes sent with other ones, and as
/// the validity signature binds them: in normal form, as a multiset. The normal form is the one
/// piece of the pool the model takes, since the rule is written on it.
fn predicate_conditions(tx: &TestTx) -> Vec<Condition> {
    sorted(
        tx.predicates
            .iter()
            .flat_map(|predicate| predicate.conditions().expect("a predicate that can hold"))
            .collect(),
    )
}

fn cost(tx: &TestTx, account: Address, prices: &Prices) -> U256 {
    let gas = U256::from(tx.gas);
    let fees = gas * U256::from(tx.max_fee_per_gas)
        + U256::from(tx.l1_units) * prices.l1.num / U256::from(prices.l1.den.get())
        + gas * prices.operator.num / U256::from(prices.operator.den.get())
        + prices.operator_constant;
    let payer = tx.payer.unwrap_or(tx.sender);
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
    accounts.extend(tx.payer);
    accounts
}

/// Everything derived from the transactions and the chain.
#[derive(Debug, Clone)]
struct Derived {
    status: Vec<Status>,
    waits: Vec<Waits>,
    standing: Vec<(bool, i128, Reverse<u64>, Reverse<u64>)>,
    /// What eviction spares it for: 2 when Ready, 1 when Parked but every member of its lane
    /// through it reserves and is funded, 0 otherwise.
    class: Vec<u8>,
    /// The state key it is filed under, when it is its lane's first Parked transaction, in
    /// order, and fails only predicate conditions on state keys: the key of the first one.
    wakeable: Vec<Option<Key>>,
}

fn own_terms(tx: &TestTx) -> (u128, u128) {
    let coinbase_tip_per_gas =
        u128::try_from(tx.coinbase_tip / U256::from(tx.gas)).unwrap_or(u128::MAX).min(LIMIT);
    (
        tx.max_priority_fee_per_gas.min(LIMIT) + coinbase_tip_per_gas,
        tx.max_fee_per_gas.min(LIMIT) + coinbase_tip_per_gas,
    )
}

/// A lane as the model keys it: a sender's nonce sequence, or a one-time id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LaneOf {
    Nonce(Address),
    OneTimeId(B256),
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
                    Check::MaxFee(_) => Wait::BelowBaseFee,
                    _ => Wait::Condition,
                };
                waits[i].insert(wait);
            }
        }
    }

    let lanes = lanes(txs);
    let next_nonce = |lane: &LaneOf| match lane {
        LaneOf::Nonce(sender) => Some(world.account(*sender).nonce),
        LaneOf::OneTimeId(_) => None,
    };
    // Whether no nonce gap is ahead of it in its lane: only those can wait for funds.
    let mut contiguous = vec![false; n];
    for (lane, members) in &lanes {
        let next_nonce = next_nonce(lane);
        for (position, &i) in members.iter().enumerate() {
            contiguous[i] =
                next_nonce.is_none_or(|next_nonce| txs[i].nonce() == next_nonce + position as u64);
        }
    }
    let mut terms = vec![(0u128, 0u128, 0u64); n];
    for members in lanes.values() {
        let mut prefix: Option<(u128, u128, u64)> = None;
        for &i in members {
            let (flat_rank, squeezed_rank_offset) = own_terms(&txs[i].tx);
            let own = (flat_rank, squeezed_rank_offset, txs[i].seq);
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
    // Whether its charges hold balance ahead of later ones: it is contiguous, and every member of
    // its lane up to it meets the fixed block conditions and has each charge covered by its account alone.
    let prices = &world.env.prices;
    let mut reserves = vec![false; n];
    for members in lanes.values() {
        let mut runnable = true;
        for &i in members {
            runnable &= txs[i].checks().iter().all(|check| {
                check.holds(world)
                    || matches!(check, Check::Predicate(p) if p.subject().key().is_state())
            }) && accounts(&txs[i].tx)
                .into_iter()
                .all(|account| cost(&txs[i].tx, account, prices) <= world.account(account).balance);
            reserves[i] = contiguous[i] && runnable;
        }
    }
    for (account, mut members) in by_account {
        members.sort_by_key(|i| (terms[*i].2, txs[*i].nonce()));
        let balance = world.account(account).balance;
        let mut sum = U256::ZERO;
        for i in members.into_iter().filter(|i| contiguous[*i]) {
            let cost = cost(&txs[i].tx, account, prices);
            if sum.saturating_add(cost) > balance {
                waits[i].insert(Wait::Funds);
            }
            if reserves[i] {
                sum = sum.saturating_add(cost);
            }
        }
    }

    let mut status = vec![Status::Parked; n];
    let mut wakeable = vec![None; n];
    let mut class = vec![0; n];
    for (lane, members) in &lanes {
        let next_nonce = next_nonce(lane);
        let in_order = |position: usize, i: usize| {
            next_nonce.is_none_or(|next_nonce| txs[i].nonce() == next_nonce + position as u64)
        };
        let ready = members
            .iter()
            .enumerate()
            .take_while(|(position, i)| in_order(*position, **i) && waits[**i].is_empty())
            .count();
        let follows = members
            .iter()
            .take_while(|i| reserves[**i] && !waits[**i].contains(Wait::Funds))
            .count();
        for &i in &members[..follows] {
            class[i] = 1;
        }
        for &i in &members[..ready] {
            status[i] = Status::Ready;
            class[i] = 2;
        }
        if let Some(&i) = members.get(ready).filter(|i| in_order(ready, **i)) {
            let checks = txs[i].checks();
            let unmet: Vec<_> = checks
                .iter()
                .filter(|check| !check.holds(world))
                .map(|check| match check {
                    Check::Predicate(predicate) if predicate.subject().key().is_state() => {
                        Some(predicate.subject().key())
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

    let base_fee_per_gas = i128::from(world.env.base_fee_per_gas);
    let standing = (0..n)
        .map(|i| {
            let rank = (terms[i].0 as i128).min(terms[i].1 as i128 - base_fee_per_gas);
            (status[i] == Status::Ready, rank, Reverse(terms[i].2), Reverse(txs[i].nonce()))
        })
        .collect();
    Derived { status, waits, standing, class, wakeable }
}

/// The least max fee and max priority fee that replace `old`: a raise of the percent, and of at
/// least 1 wei; a zero max priority fee may stay zero.
fn replacement_floor(config: &Config, old: &TestTx) -> (u128, u128) {
    let bump = |fee: u128| fee + (fee * config.replacement_bump_percent / 100).max(1);
    (
        bump(old.max_fee_per_gas),
        if old.max_priority_fee_per_gas == 0 { 0 } else { bump(old.max_priority_fee_per_gas) },
    )
}

/// The first condition of `tx` that can never hold again, by where it comes from: the end of
/// its window, then its predicates in order.
fn expired(tx: &TestTx, world: &World) -> Option<ConditionSource> {
    if Check::Until(tx.window.last_ms).expired(world) {
        return Some(ConditionSource::Window);
    }
    tx.predicates
        .iter()
        .position(|predicate| !always(predicate) && Check::Predicate(*predicate).expired(world))
        .map(ConditionSource::Predicate)
}

fn same_replay_slot(a: &TestTx, b: &TestTx) -> bool {
    match (a.one_time_id, b.one_time_id) {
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
}

type Removed = Vec<(TxHash, Removal)>;

impl Model {
    /// Admits `tx`.
    fn admit(&mut self, world: &World, tx: &TestTx, stale: bool) -> (Admission, Removed) {
        let refuse = |admission| (admission, Vec::new());
        if let Some(pooled) = self.txs.iter().find(|other| other.tx.hash() == tx.hash()) {
            return refuse(if predicate_conditions(&pooled.tx) == predicate_conditions(tx) {
                Admission::Held
            } else {
                Admission::Refused(PoolRefusal::OtherPredicates)
            });
        }
        if stale {
            return refuse(Admission::Stale);
        }
        let next_nonce = world.account(tx.sender).nonce;
        if tx.one_time_id.is_none() && tx.nonce < next_nonce {
            let consumed = PoolRefusal::ReplaySlotConsumed { nonce: tx.nonce, next_nonce };
            return refuse(Admission::Refused(consumed));
        }
        let validity = is_validity(tx);
        let replaced = self.txs.iter().position(|other| same_replay_slot(&other.tx, tx));
        let seq = self.next_seq;
        if let Some(source) = expired(tx, world) {
            return refuse(Admission::Refused(PoolRefusal::Expired(source)));
        }
        let prices = &world.env.prices;
        for account in accounts(tx) {
            let (cost, balance) = (cost(tx, account, prices), world.account(account).balance);
            if cost > balance {
                let short = PoolRefusal::InsufficientFunds { account, balance, cost };
                return refuse(Admission::Refused(short));
            }
        }
        if let Some(old) = replaced {
            let (min_max_fee_per_gas, min_max_priority_fee_per_gas) =
                replacement_floor(&self.config, &self.txs[old].tx);
            if tx.max_fee_per_gas < min_max_fee_per_gas
                || tx.max_priority_fee_per_gas < min_max_priority_fee_per_gas
            {
                return refuse(Admission::Refused(PoolRefusal::ReplacementUnderpriced {
                    min_max_fee_per_gas,
                    min_max_priority_fee_per_gas,
                }));
            }
        }

        let newcomer = ModelTx { tx: tx.clone(), seq };
        let current = derive(&self.txs, world);
        let mut hypothetical: Vec<ModelTx> = self
            .txs
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != replaced)
            .map(|(_, tx)| tx.clone())
            .collect();
        hypothetical.push(newcomer.clone());
        let derived = derive(&hypothetical, world);
        let (class, standing) = (*derived.class.last().unwrap(), *derived.standing.last().unwrap());

        let mut victims: Vec<usize> = Vec::new();
        let frees = |victims: &[usize], i: usize| Some(i) == replaced || victims.contains(&i);
        for account in accounts(tx) {
            let named: Vec<usize> = (0..self.txs.len())
                .filter(|i| accounts(&self.txs[*i].tx).contains(&account))
                .filter(|i| !frees(&victims, *i))
                .collect();
            let limit = self.config.max_account_txs.get();
            if named.len() < limit {
                continue;
            }
            let full = Admission::Refused(PoolRefusal::AccountFull { account, limit });
            if !standing.0 {
                return refuse(full);
            }
            // Outside the newcomer's lane first: its own lane only when nothing else is Parked.
            let victim = named
                .into_iter()
                .filter(|i| current.status[*i] == Status::Parked)
                .min_by_key(|i| {
                    (
                        self.txs[*i].lane() == newcomer.lane(),
                        current.class[*i],
                        current.standing[*i],
                    )
                });
            match victim {
                Some(victim) => self.evict(victim, &mut victims),
                None => return refuse(full),
            }
        }

        let limits = if validity { self.config.validity } else { self.config.regular };
        let in_budget = |i: usize| is_validity(&self.txs[i].tx) == validity;
        let fits = |victims: &[usize]| {
            let held = (0..self.txs.len()).filter(|i| in_budget(*i) && !frees(victims, *i));
            let (count, bytes) = held.fold((1, pooled_size(tx)), |(count, bytes), i| {
                (count + 1, bytes + pooled_size(&self.txs[i].tx))
            });
            count <= limits.max_count && bytes <= limits.max_bytes
        };
        if !fits(&victims) {
            let mut candidates: Vec<usize> =
                (0..self.txs.len()).filter(|i| in_budget(*i)).collect();
            let key = |i: usize| (current.class[i], current.standing[i]);
            candidates.sort_by_key(|i| key(*i));
            // Every entry looked at counts toward the scan: each candidate, and every later
            // member of a victim's lane not freed already. A victim whose suffix does not fit
            // the scan left is passed over. A Ready newcomer may take its own lane's later
            // transactions, never its earlier ones.
            let mut scan = self.config.max_eviction_scan;
            let mut made_room = false;
            // Stopped by an entry that does not rank below the newcomer, the refusal names the
            // rank one above it, of the same class, capped by the newcomer's lane.
            let mut needed = None;
            for i in candidates {
                let Some(left) = scan.checked_sub(1) else { break };
                scan = left;
                if key(i) >= (class, standing) {
                    // Below the base fee, its max fee keeps it out, not its coinbase payment.
                    if current.class[i] == class
                        && tx.max_fee_per_gas >= u128::from(world.env.base_fee_per_gas)
                    {
                        needed = Some(current.standing[i].1 + 1);
                    }
                    break;
                }
                let own = self.txs[i].lane() == newcomer.lane();
                let later = self.txs[i].nonce() > newcomer.nonce();
                if frees(&victims, i) || (own && !(standing.0 && later)) {
                    continue;
                }
                let suffix = (0..self.txs.len()).filter(|j| {
                    self.txs[*j].lane() == self.txs[i].lane()
                        && self.txs[*j].nonce() > self.txs[i].nonce()
                        && !frees(&victims, *j)
                });
                let Some(left) = scan.checked_sub(suffix.count()) else { continue };
                scan = left;
                self.evict(i, &mut victims);
                if fits(&victims) {
                    made_room = true;
                    break;
                }
            }
            if !made_room {
                let Some(needed) = needed else {
                    let full = PoolRefusal::PoolFull { min_coinbase_payment_per_gas: None };
                    return refuse(Admission::Refused(full));
                };
                // The newcomer ranks at most as the last earlier transaction of its lane.
                let ceiling = (0..self.txs.len())
                    .filter(|i| self.txs[*i].lane() == newcomer.lane())
                    .filter(|i| self.txs[*i].nonce() < newcomer.nonce())
                    .max_by_key(|i| self.txs[*i].nonce())
                    .map(|i| current.standing[i].1);
                let min_coinbase_payment_per_gas =
                    ceiling.is_none_or(|ceiling| ceiling >= needed).then(|| needed.unsigned_abs());
                return refuse(Admission::Refused(PoolRefusal::PoolFull {
                    min_coinbase_payment_per_gas,
                }));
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
        self.next_seq += 1;
        (Admission::Held, removed)
    }

    /// The builder rejected `hash`.
    fn reject(&mut self, hash: TxHash) -> Removed {
        let mut removed = Vec::new();
        self.remove_where(&mut removed, |tx| (tx.tx.hash() == hash).then_some(Removal::Rejected));
        removed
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
        self.remove_where(removed, |tx| {
            tx.checks().iter().any(|check| check.expired(world)).then_some(Removal::Expired)
        });
        if old.rules != world.env.rules {
            self.remove_where(removed, |_| Some(Removal::Recheck));
        }
    }

    /// Moves across `block`; returns what it removed.
    fn step(&mut self, world: &World, old: &Env, block: &Block, extend: bool) -> Removed {
        let mut removed = Vec::new();

        let reason = |hash: TxHash| {
            if extend && block.txs.contains(&hash) {
                Removal::Included
            } else {
                Removal::ReplaySlotConsumed
            }
        };
        self.remove_where(&mut removed, |tx| {
            let consumed = tx.tx.one_time_id.map_or_else(
                || tx.tx.nonce < world.account(tx.tx.sender).nonce,
                |id| extend && block.one_time_ids.contains(&id),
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
        self.remove_where(&mut removed, |tx| {
            code_changed.contains(&tx.tx.sender).then_some(Removal::Recheck)
        });

        self.env_stage(world, old, &mut removed);
        removed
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

fn slot(index: u64) -> StorageSlot {
    StorageSlot { address: CONTRACT, slot: U256::from(index) }
}

fn subject(index: usize) -> Subject {
    match index {
        0..4 => Subject::Balance(ADDRESSES[index]),
        4..8 => Subject::Nonce(ADDRESSES[index - 4]),
        8 => Subject::Storage(slot(0), Field::FULL),
        9 => Subject::Storage(slot(0), Field::new(8, 8).unwrap()),
        10 => Subject::Storage(slot(0), Field::new(0, 8).unwrap()),
        11 => Subject::Storage(slot(1), Field::FULL),
        12 => Subject::Storage(slot(1), Field::new(0, 8).unwrap()),
        _ => Subject::Number,
    }
}

fn scale(subject: Subject, value: u64) -> U256 {
    match subject {
        Subject::Balance(_) => U256::from(BALANCES[value as usize % BALANCES.len()]),
        _ => U256::from(value),
    }
}

#[derive(Debug, Clone)]
struct AdmitSpec {
    sender: usize,
    payer: Option<usize>,
    nonce: u64,
    one_time_id: Option<u8>,
    /// Start and length of the window, in blocks from the next one; no end if `None`.
    window: Option<(u64, Option<u64>)>,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    gas: u64,
    value: u64,
    coinbase_tip: u64,
    size: u32,
    l1: u64,
    predicates: Vec<(usize, Op, u64)>,
    stale: bool,
}

#[derive(Debug, Clone)]
struct BlockSpec {
    balances: Vec<(usize, usize)>,
    bumps: Vec<(usize, u64)>,
    include: bool,
    storage: Vec<(u64, u64)>,
    code: Option<usize>,
    base_fee_per_gas: u64,
    one_time_ids: Vec<u8>,
}

#[derive(Debug, Clone)]
struct EnvSpec {
    base_fee_per_gas: u64,
    time_ms: u64,
    l1: u64,
    operator: u64,
    rules: bool,
}

#[derive(Debug, Clone)]
enum Action {
    Admit(AdmitSpec),
    Block(BlockSpec),
    Rewind,
    Env(EnvSpec),
    /// A transaction ever submitted comes again, as one the pool dropped to recheck does: with its
    /// predicates in reverse order, or with those of the transaction `predicates_of` picks.
    Again {
        pick: usize,
        stale: bool,
        predicates_of: Option<usize>,
    },
    /// The builder rejected a transaction ever submitted.
    Reject {
        pick: usize,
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
                (sender, payer, nonce),
                (one_time_id, window),
                (max_fee_per_gas, max_priority_fee_per_gas, gas, value, coinbase_tip),
                (size, l1),
                predicates,
                stale,
            )| AdmitSpec {
                sender,
                payer,
                nonce,
                one_time_id,
                window,
                max_fee_per_gas,
                max_priority_fee_per_gas: max_priority_fee_per_gas.min(max_fee_per_gas),
                gas,
                value,
                coinbase_tip,
                size,
                l1,
                predicates,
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
        .prop_map(
            |(balances, bumps, include, storage, code, base_fee_per_gas, one_time_ids)| BlockSpec {
                balances,
                bumps,
                include,
                storage,
                code,
                base_fee_per_gas,
                one_time_ids,
            },
        )
}

fn env_spec() -> impl Strategy<Value = EnvSpec> {
    (
        prop::sample::select(vec![5u64, 10, 20, 40]),
        0..5_000u64,
        0..2_000u64,
        prop_oneof![3 => Just(0u64), 1 => 1..20u64],
        prop::bool::weighted(0.2),
    )
        .prop_map(|(base_fee_per_gas, time_ms, l1, operator, rules)| EnvSpec {
            base_fee_per_gas,
            time_ms,
            l1,
            operator,
            rules,
        })
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        8 => admit_spec().prop_map(Action::Admit),
        3 => block_spec().prop_map(Action::Block),
        1 => Just(Action::Rewind),
        1 => env_spec().prop_map(Action::Env),
        2 => (
            any::<usize>(),
            prop::bool::weighted(0.1),
            prop::option::weighted(0.3, any::<usize>()),
        )
            .prop_map(|(pick, stale, predicates_of)| Action::Again { pick, stale, predicates_of }),
        1 => any::<usize>().prop_map(|pick| Action::Reject { pick }),
    ]
}

const fn one_time_id_of(index: u8) -> B256 {
    B256::repeat_byte(index + 1)
}

/// A transaction from `spec`, made well formed: no account named twice, no condition that can
/// never hold, and a window that ends for a one-time id.
fn test_tx(id: u64, spec: &AdmitSpec, world: &World) -> TestTx {
    let sender = ADDRESSES[spec.sender];
    let mut tx =
        TestTx::new(id, sender, (world.account(sender).nonce + spec.nonce).saturating_sub(1));
    tx.one_time_id = spec.one_time_id.map(one_time_id_of);
    let block = |blocks: u64| world.env.timestamp_ms + blocks * 2_000;
    tx.window = match spec.window {
        Some((start, length)) => Window {
            first_ms: block(start),
            last_ms: length.map_or(u64::MAX, |length| block(start + length)),
        },
        None => Window::ANY,
    };
    if tx.one_time_id.is_some() && !tx.window.ends() {
        tx.window.last_ms = block(spec.nonce).max(tx.window.first_ms);
    }
    tx.max_fee_per_gas = spec.max_fee_per_gas;
    tx.max_priority_fee_per_gas = spec.max_priority_fee_per_gas;
    tx.gas = spec.gas;
    tx.value = U256::from(spec.value);
    tx.coinbase_tip = U256::from(spec.coinbase_tip);
    tx.payer = spec.payer.map(|payer| ADDRESSES[payer]).filter(|s| *s != tx.sender);
    tx.size = spec.size;
    tx.l1_units = spec.l1;
    tx.predicates = spec
        .predicates
        .iter()
        .map(|(index, op, value)| {
            let subject = subject(*index);
            Predicate::new(subject, *op, scale(subject, *value))
        })
        .filter(|predicate| !never(predicate))
        .collect();
    tx
}

fn config() -> Config {
    Config {
        regular: BudgetLimits { max_count: 6, max_bytes: 1_000 },
        validity: BudgetLimits { max_count: 4, max_bytes: 700 + 8 * CONDITION_BYTES as usize },
        max_account_txs: 3.try_into().unwrap(),
        replacement_bump_percent: 10,
        max_eviction_scan: 6,
    }
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

fn removed_of(fx: &Effects<TestTx>) -> Removed {
    sorted(fx.removed.iter().map(|removed| (removed.hash, removed.reason)).collect())
}

/// The wake index folded from every input's [`Effects::wake`], which emits a record only when
/// it changes.
type WakeIndex = BTreeMap<TxHash, Arc<Wakeable<TestTx>>>;

fn fold_wake(index: &mut WakeIndex, fx: &Effects<TestTx>) -> Result<(), TestCaseError> {
    for (hash, record) in &fx.wake {
        match record {
            Some(record) => {
                let old = index.insert(*hash, Arc::clone(record));
                prop_assert!(
                    old.is_none_or(|old| {
                        (old.terms, old.waits_on, old.unmet)
                            != (record.terms, record.waits_on, record.unmet)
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
    pool: &Pool<TestTx>,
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
            let keys = tx
                .predicates
                .iter()
                .filter(|predicate| !always(predicate))
                .map(|predicate| predicate.subject().key());
            let keys = state_keys(keys);
            let unmet = tx
                .predicates
                .iter()
                .filter(|predicate| {
                    !compare(read(predicate.subject(), world), predicate.op(), predicate.value())
                })
                .map(|predicate| predicate.subject().key());
            (tx.hash(), (true, rank, arrival, nonce), keys, state_keys(unmet), waits_on)
        })
        .collect();
    expected.sort_by_key(|(hash, ..)| *hash);
    let actual: Vec<_> = wake
        .iter()
        .map(|(hash, record)| {
            let standing = record.standing(world.env.base_fee_per_gas);
            let keys = state_keys(
                record.tx.state_conditions(record.unmet).map(|(condition, _)| condition.key),
            );
            let unmet = record
                .tx
                .state_conditions(record.unmet)
                .filter(|(_, holds)| !holds)
                .map(|(condition, _)| condition.key);
            let standing = (standing.ready, standing.rank, standing.arrival, standing.nonce);
            (*hash, standing, keys, state_keys(unmet), record.waits_on.key)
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
        let next_nonce = world.account(sender).nonce + by;
        edits.accounts.push((sender, AccountState { nonce: next_nonce, ..state(&edits, sender) }));
        if spec.include {
            edits.txs.extend(
                model
                    .txs
                    .iter()
                    .filter(|tx| {
                        tx.tx.one_time_id.is_none()
                            && tx.tx.sender == sender
                            && tx.tx.nonce < next_nonce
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
    edits.one_time_ids = spec.one_time_ids.iter().map(|index| one_time_id_of(*index)).collect();
    if spec.include {
        edits.txs.extend(
            model
                .txs
                .iter()
                .filter(|tx| tx.tx.one_time_id.is_some_and(|id| edits.one_time_ids.contains(&id)))
                .map(|tx| tx.tx.hash()),
        );
    }
    edits.env = Some(Env {
        number: world.head.number + 2,
        timestamp_ms: world.env.timestamp_ms + 2_000,
        base_fee_per_gas: spec.base_fee_per_gas,
        ..world.env
    });
    edits
}

fn run(actions: Vec<Action>) -> Result<(), TestCaseError> {
    let mut world = World::new();
    let mut pool = Pool::new(config(), world.head, world.env);
    let mut model = Model { config: config(), txs: Vec::new(), next_seq: 0 };
    let funded = AccountState { balance: U256::from(10_000_000u64), ..Default::default() };
    let funding = Edits {
        accounts: ADDRESSES.iter().map(|address| (*address, funded)).collect(),
        ..Default::default()
    };
    let block = world.extend(funding);
    pool.extend(&block, world.env);
    let mut next_id = 0;
    let mut wake = WakeIndex::new();
    // Every transaction submitted, to send again.
    let mut history: Vec<TestTx> = Vec::new();

    for action in actions {
        let before = statuses(&model, &world);
        let stale_at = BlockNumHash { number: world.head.number, hash: B256::repeat_byte(5) };
        let (fx, admission, removed) = match action {
            Action::Admit(spec) => {
                let tx = test_tx(next_id, &spec, &world);
                next_id += 1;
                history.push(tx.clone());
                let checked =
                    if spec.stale { world.check_at(&tx, stale_at) } else { world.check(&tx) };
                let (admission, removed) = model.admit(&world, &tx, spec.stale);
                let (answer, fx) = pool.admit(checked);
                prop_assert_eq!(answer, admission, "admission of tx {}", tx.id);
                let added = answer == Admission::Held && !before.contains_key(&tx.hash());
                prop_assert_eq!(fx.added.is_some(), added, "added tx {}", tx.id);
                (fx, admission, removed)
            }
            Action::Block(spec) => {
                let edits = edits(&spec, &world, &model);
                let old = world.env;
                let block = world.extend(edits);
                let removed = model.step(&world, &old, &block, true);
                (pool.extend(&block, world.env), Admission::Held, removed)
            }
            Action::Rewind => {
                let old = world.env;
                let Some(block) = world.rewind() else { continue };
                let removed = model.step(&world, &old, &block, false);
                (pool.rewind(&block, world.env), Admission::Held, removed)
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
                    base_fee_per_gas: spec.base_fee_per_gas,
                    timestamp_ms: world.env.timestamp_ms + spec.time_ms,
                    prices,
                    rules: world.env.rules + u64::from(spec.rules),
                    ..world.env
                };
                let mut removed = Vec::new();
                model.env_stage(&world, &old, &mut removed);
                (pool.set_env(world.env), Admission::Held, removed)
            }
            Action::Again { pick, stale, predicates_of } => {
                let Some(mut tx) =
                    (!history.is_empty()).then(|| history[pick % history.len()].clone())
                else {
                    continue;
                };
                match predicates_of {
                    Some(other) => {
                        tx.predicates = history[other % history.len()].predicates.clone()
                    }
                    None => tx.predicates.reverse(),
                }
                let checked = if stale { world.check_at(&tx, stale_at) } else { world.check(&tx) };
                let (admission, removed) = model.admit(&world, &tx, stale);
                let (answer, fx) = pool.admit(checked);
                prop_assert_eq!(answer, admission, "tx {} again", tx.id);
                (fx, admission, removed)
            }
            Action::Reject { pick } => {
                let Some(tx) = (!history.is_empty()).then(|| history[pick % history.len()].clone())
                else {
                    continue;
                };
                let removed = model.reject(tx.hash());
                (pool.reject(tx.hash()), Admission::Held, removed)
            }
        };
        prop_assert_eq!(removed_of(&fx), sorted(removed));
        prop_assert!(fx.alerts.is_empty(), "alerts: {:?}", fx.alerts);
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

/// A lane suffix counts toward the eviction scan once. The newcomer, Ready on sender 3's empty
/// nonce 0, needs pool room in a full regular budget; the scan is six. It takes its own Parked
/// nonce 2 (scan left 5), then sender 2's Parked nonce 1 with its validity successor (left 3),
/// then its own nonce 1, whose suffix was freed already (left 2), then sender 2's Ready nonce 0,
/// whose two later transactions were freed already (left 1), which makes room. Counting freed
/// members again, nonce 0 would bring three and be passed over; skipping its own lane, the
/// newcomer would be refused at sender 1's Ready transactions.
#[test]
fn eviction_scan_counts_lane_suffixes() {
    let admit = |sender,
                 nonce,
                 max_fee_per_gas,
                 max_priority_fee_per_gas,
                 coinbase_tip,
                 size,
                 predicates: Vec<(usize, Op, u64)>| {
        Action::Admit(AdmitSpec {
            sender,
            payer: None,
            nonce,
            one_time_id: None,
            window: None,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            gas: 21_000,
            value: 0,
            coinbase_tip,
            size,
            l1: 0,
            predicates,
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
        admit(3, 0, 10, 0, 21_000, 600, Vec::new()),
    ])
    .unwrap();
}
