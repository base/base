//! Property test: the pool against a naive model that recomputes every status, every funding
//! verdict and the whole order from scratch after each input.
//!
//! The model shares no code with the pool beyond the input types and the test chain: it keeps
//! a flat list of transactions and re-derives lanes, terms, funding, readiness, standings and
//! eviction choices by sorting everything, every time.

use std::{cmp::Reverse, collections::BTreeMap};

use alloy_primitives::{Address, B256, TxHash, U256};
use base_mempool::{
    Admission, Alert, Block, BudgetLimits, Cond, Config, Effects, Env, Field, Final, Input, Key,
    LaneId, NotNow, Op, Pool, Prices, Ratio, Removal, Status, StorageSlot, Subject, Wait, Waits,
    test_utils::{Edits, TestTx, World},
};
use proptest::prelude::*;

const LIMIT: u128 = 1 << 120;

/// One transaction in the model.
#[derive(Debug, Clone)]
struct ModelTx {
    tx: TestTx,
    seq: u64,
    flips: u16,
    unexplained: bool,
    /// Deadline the pool adds to a validity transaction at admission.
    lifetime_deadline: Option<u64>,
    /// Last verdict of the transaction's user conditions, per key.
    verdicts: BTreeMap<Key, bool>,
}

impl ModelTx {
    fn conds(&self) -> Vec<(Cond, bool)> {
        builtins(&self.tx, self.lifetime_deadline)
            .into_iter()
            .map(|cond| (cond, false))
            .chain(self.tx.conds.iter().map(|cond| (*cond, true)))
            .collect()
    }

    const fn budget_is_validity(&self) -> bool {
        !self.tx.conds.is_empty()
    }

    const fn lane(&self) -> (Address, U256, Option<B256>) {
        match self.tx.once {
            Some((id, _)) => (Address::ZERO, U256::ZERO, Some(id)),
            None => (self.tx.sender, self.tx.key, None),
        }
    }

    const fn nonce(&self) -> u64 {
        if self.tx.once.is_some() { 0 } else { self.tx.nonce }
    }
}

fn builtins(tx: &TestTx, lifetime_deadline: Option<u64>) -> Vec<Cond> {
    let mut conds = vec![
        Cond { subject: Subject::BaseFee, op: Op::Le, value: U256::from(tx.max_fee) },
        Cond { subject: Subject::TxGasLimit, op: Op::Ge, value: U256::from(tx.gas) },
    ];
    if let Some((_, deadline)) = tx.once {
        conds.push(Cond { subject: Subject::Timestamp, op: Op::Le, value: U256::from(deadline) });
    }
    if let Some(deadline) = lifetime_deadline {
        conds.push(Cond { subject: Subject::Timestamp, op: Op::Le, value: U256::from(deadline) });
    }
    conds
}

fn holds(cond: &Cond, world: &World) -> bool {
    let value = cond.subject.field().read(world.value(cond.subject.key()));
    match cond.op {
        Op::Lt => value < cond.value,
        Op::Le => value <= cond.value,
        Op::Eq => value == cond.value,
        Op::Ne => value != cond.value,
        Op::Gt => value > cond.value,
        Op::Ge => value >= cond.value,
    }
}

/// Whether `cond`, on a value that only grows, fails now and forever.
fn expired(cond: &Cond, world: &World) -> bool {
    if !cond.subject.key().is_monotone() {
        return false;
    }
    let value = cond.subject.field().read(world.value(cond.subject.key()));
    match cond.op {
        Op::Lt => value >= cond.value,
        Op::Le | Op::Eq => value > cond.value,
        Op::Ne | Op::Gt | Op::Ge => false,
    }
}

fn never(cond: &Cond) -> bool {
    matches!((cond.op, cond.value), (Op::Lt, v) if v.is_zero())
        || matches!((cond.op, cond.value), (Op::Gt, v) if v == U256::MAX)
}

fn cost(tx: &TestTx, account: Address, prices: &Prices) -> U256 {
    let fees = || {
        let gas = U256::from(tx.gas);
        gas * U256::from(tx.max_fee)
            + U256::from(tx.l1_units) * prices.l1.num / U256::from(prices.l1.den.get())
            + gas * prices.operator.num / U256::from(prices.operator.den.get())
            + prices.operator_constant
    };
    let sponsored = tx.payer.is_some_and(|payer| payer != tx.sender);
    if account == tx.sender {
        tx.value + tx.coinbase_tip + if sponsored { U256::ZERO } else { fees() }
    } else {
        fees()
    }
}

fn accounts(tx: &TestTx) -> Vec<Address> {
    let mut accounts = vec![tx.sender];
    if let Some(payer) = tx.payer
        && payer != tx.sender
    {
        accounts.push(payer);
    }
    accounts
}

/// Everything derived from the transactions and the chain.
#[derive(Debug, Clone)]
struct Derived {
    status: Vec<Status>,
    waits: Vec<Waits>,
    standing: Vec<(bool, i128, Reverse<u64>, Reverse<u64>)>,
}

fn own_terms(tx: &TestTx) -> (u128, u128) {
    let coinbase =
        u128::try_from(tx.coinbase_tip / U256::from(tx.gas)).unwrap_or(u128::MAX).min(LIMIT);
    (tx.tip.min(LIMIT) + coinbase, tx.max_fee.min(LIMIT) + coinbase)
}

fn derive(txs: &[ModelTx], world: &World) -> Derived {
    let n = txs.len();
    let mut waits = vec![Waits::NONE; n];
    for (i, tx) in txs.iter().enumerate() {
        for (cond, _) in tx.conds() {
            if !holds(&cond, world) {
                let wait = if cond.subject == Subject::BaseFee {
                    Wait::BelowBaseFee
                } else {
                    Wait::Condition
                };
                waits[i] = waits[i].with(wait, true);
            }
        }
        waits[i] = waits[i].with(Wait::Unexplained, tx.unexplained);
    }

    let mut lanes: BTreeMap<(Address, U256, Option<B256>), Vec<usize>> = BTreeMap::new();
    for (i, tx) in txs.iter().enumerate() {
        lanes.entry(tx.lane()).or_default().push(i);
    }
    let mut terms = vec![(0u128, 0u128, 0u64); n];
    for members in lanes.values_mut() {
        members.sort_by_key(|i| txs[*i].nonce());
        let mut prefix: Option<(u128, u128, u64)> = None;
        for &i in members.iter() {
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
                waits[i] = waits[i].with(Wait::Funds, true);
            }
        }
    }

    let mut status = vec![Status::Parked; n];
    for (lane, members) in &lanes {
        let next = match lane.2 {
            Some(_) => None,
            None => Some(world.lane_nonce(LaneId { sender: lane.0, key: lane.1 })),
        };
        for (position, &i) in members.iter().enumerate() {
            let in_order = next.is_none_or(|next| txs[i].nonce() == next + position as u64);
            if !in_order || !waits[i].is_empty() {
                break;
            }
            status[i] = Status::Ready;
        }
    }

    let base_fee = i128::from(world.env.base_fee);
    let standing = (0..n)
        .map(|i| {
            let rank = (terms[i].0 as i128).min(terms[i].1 as i128 - base_fee);
            (status[i] == Status::Ready, rank, Reverse(terms[i].2), Reverse(txs[i].nonce()))
        })
        .collect();
    Derived { status, waits, standing }
}

fn verdicts(tx: &TestTx, world: &World, keys: impl Fn(Key) -> bool) -> BTreeMap<Key, bool> {
    let mut verdicts = BTreeMap::new();
    for cond in &tx.conds {
        let key = cond.subject.key();
        if keys(key) {
            let verdict = verdicts.entry(key).or_insert(true);
            *verdict &= holds(cond, world);
        }
    }
    verdicts
}

fn allows_replacement(config: &Config, old: &ModelTx, new: &TestTx) -> bool {
    if old.budget_is_validity() && !new.conds.is_empty() {
        return new.max_fee > old.tx.max_fee;
    }
    let bump = |fee: u128| fee + fee * u128::from(config.replacement_bump_percent) / 100;
    new.max_fee >= bump(old.tx.max_fee) && new.tip >= bump(old.tx.tip)
}

fn same_slot(a: &TestTx, b: &TestTx) -> bool {
    match (a.once, b.once) {
        (Some((x, _)), Some((y, _))) => x == y,
        (None, None) => a.sender == b.sender && a.key == b.key && a.nonce == b.nonce,
        _ => false,
    }
}

fn same_lane(a: &ModelTx, b: &ModelTx) -> bool {
    a.lane() == b.lane()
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
    fn admit(&mut self, world: &World, tx: &TestTx, stale: bool) -> (Admission, Removed) {
        let refuse = |admission| (admission, Vec::new());
        if self.txs.iter().any(|other| other.tx.hash() == tx.hash()) {
            return refuse(Admission::Held);
        }
        if stale {
            return refuse(Admission::Stale);
        }
        if tx.once.is_none()
            && tx.nonce < world.lane_nonce(LaneId { sender: tx.sender, key: tx.key })
        {
            return refuse(Admission::Final(Final::SlotConsumed));
        }
        let lifetime = (!tx.conds.is_empty())
            .then(|| world.env.timestamp_ms + self.config.max_validity_lifetime_ms);
        if builtins(tx, lifetime)
            .iter()
            .chain(&tx.conds)
            .any(|cond| never(cond) || expired(cond, world))
        {
            return refuse(Admission::Final(Final::Expired));
        }
        let replaced = self.txs.iter().position(|other| same_slot(&other.tx, tx));
        if let Some(old) = replaced
            && !allows_replacement(&self.config, &self.txs[old], tx)
        {
            return refuse(Admission::NotNow(NotNow::Underpriced));
        }

        let mut wanted: BTreeMap<StorageSlot, Vec<Field>> = BTreeMap::new();
        for cond in self.txs.iter().flat_map(|other| &other.tx.conds).chain(&tx.conds) {
            // A condition that always holds is never watched, so its field takes no room.
            let always = matches!((cond.op, cond.value), (Op::Ge, v) if v.is_zero())
                || matches!((cond.op, cond.value), (Op::Le, v) if v == U256::MAX);
            if let Subject::Storage(slot, field) = cond.subject
                && !always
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
            seq: self.next_seq,
            flips: replaced.map_or(0, |old| self.txs[old].flips),
            unexplained: false,
            lifetime_deadline: lifetime,
            verdicts: verdicts(tx, world, |_| true),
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
            if named.len() < self.config.max_account_txs {
                continue;
            }
            if !standing.0 {
                return refuse(Admission::NotNow(NotNow::AccountFull));
            }
            let victim = named
                .into_iter()
                .filter(|i| current.status[*i] == Status::Parked)
                .min_by_key(|i| current.standing[*i]);
            match victim {
                Some(victim) => victims.push(victim),
                None => return refuse(Admission::NotNow(NotNow::AccountFull)),
            }
        }

        let validity = !tx.conds.is_empty();
        let limits = if validity { self.config.validity } else { self.config.regular };
        let in_budget = |i: usize| self.txs[i].budget_is_validity() == validity;
        let usage = |victims: &[usize]| {
            let held = (0..self.txs.len()).filter(|i| in_budget(*i) && !frees(victims, *i));
            let (count, bytes) = held.fold((1, tx.size as usize), |(count, bytes), i| {
                (count + 1, bytes + self.txs[i].tx.size as usize)
            });
            count <= limits.max_count && bytes <= limits.max_bytes
        };
        if !usage(&victims) {
            let mut candidates: Vec<usize> =
                (0..self.txs.len()).filter(|i| in_budget(*i)).collect();
            candidates.sort_by_key(|i| current.standing[*i]);
            let mut fits = false;
            for i in candidates.into_iter().take(self.config.max_eviction_scan) {
                if current.standing[i] >= standing {
                    break;
                }
                let tail = self.txs.iter().enumerate().all(|(j, other)| {
                    !same_lane(other, &self.txs[i])
                        || other.nonce() <= self.txs[i].nonce()
                        || frees(&victims, j)
                });
                if frees(&victims, i) || same_lane(&self.txs[i], &newcomer) || !tail {
                    continue;
                }
                victims.push(i);
                if usage(&victims) {
                    fits = true;
                    break;
                }
            }
            if !fits {
                return refuse(Admission::NotNow(NotNow::PoolFull));
            }
        }

        let mut removed: Removed = Vec::new();
        let mut drop: Vec<(usize, Removal)> =
            victims.iter().map(|i| (*i, Removal::Evicted)).collect();
        if let Some(old) = replaced {
            drop.push((old, Removal::Replaced));
        }
        drop.sort_by_key(|(i, _)| Reverse(*i));
        for (i, reason) in drop {
            removed.push((self.txs.remove(i).tx.hash(), reason));
        }
        self.txs.push(newcomer);
        self.next_seq += 1;
        (Admission::Held, removed)
    }

    /// Counts the flips of the keys `keys` selects and returns who reached the cap.
    fn count_flips(&mut self, world: &World, keys: impl Fn(Key) -> bool + Copy) {
        for tx in &mut self.txs {
            for (key, verdict) in verdicts(&tx.tx, world, keys) {
                let previous = tx.verdicts.insert(key, verdict);
                if previous != Some(verdict) {
                    tx.flips += 1;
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

    fn env_stage(&mut self, world: &World, removed: &mut Removed) {
        self.count_flips(world, Key::is_monotone);
        let max_flips = self.config.max_flips;
        self.remove_where(removed, |tx| {
            if tx.conds().iter().any(|(cond, _)| expired(cond, world)) {
                Some(Removal::Expired)
            } else {
                (tx.flips >= max_flips).then_some(Removal::Flapping)
            }
        });
    }

    fn step(&mut self, world: &World, block: &Block, extend: bool) -> Removed {
        let mut removed = Vec::new();
        self.count_flips(world, Key::is_state);
        let max_flips = self.config.max_flips;
        let flapping: Vec<TxHash> =
            self.txs.iter().filter(|tx| tx.flips >= max_flips).map(|tx| tx.tx.hash()).collect();

        self.remove_where(&mut removed, |tx| match tx.tx.once {
            Some((id, _)) => (extend && block.onces.contains(&id)).then(|| {
                if block.txs.contains(&tx.tx.hash()) {
                    Removal::Included
                } else {
                    Removal::SlotConsumed
                }
            }),
            None => (tx.tx.nonce
                < world.lane_nonce(LaneId { sender: tx.tx.sender, key: tx.tx.key }))
            .then(|| {
                if extend && block.txs.contains(&tx.tx.hash()) {
                    Removal::Included
                } else {
                    Removal::SlotConsumed
                }
            }),
        });

        let code_changed: Vec<Address> = block
            .changes
            .accounts
            .iter()
            .filter(|(_, change)| change.before.code_hash != change.after.code_hash)
            .map(|(address, _)| *address)
            .collect();
        self.remove_where(&mut removed, |tx| {
            accounts(&tx.tx)
                .iter()
                .any(|account| code_changed.contains(account))
                .then_some(Removal::Recheck)
        });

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
        let mut moved_lanes: Vec<LaneId> = block
            .changes
            .accounts
            .iter()
            .filter(|(_, change)| change.before.nonce != change.after.nonce)
            .map(|(address, _)| LaneId::account(*address))
            .collect();
        moved_lanes.extend(
            block
                .changes
                .sequences
                .iter()
                .filter(|(lane, change)| !lane.key.is_zero() && change.before != change.after)
                .map(|(lane, _)| *lane),
        );
        for tx in &mut self.txs {
            let released = tx.tx.once.is_none()
                && moved_lanes.contains(&LaneId { sender: tx.tx.sender, key: tx.tx.key })
                || accounts(&tx.tx).iter().any(|account| changed_accounts.contains(account))
                || tx.tx.conds.iter().any(|cond| changed_keys.contains(&cond.subject.key()));
            if released {
                tx.unexplained = false;
            }
        }

        self.remove_where(&mut removed, |tx| {
            flapping.contains(&tx.tx.hash()).then_some(Removal::Flapping)
        });
        self.env_stage(world, &mut removed);
        removed
    }

    fn report(&mut self, hash: TxHash) -> Vec<Alert> {
        match self.txs.iter_mut().find(|tx| tx.tx.hash() == hash) {
            Some(tx) if !tx.unexplained => {
                tx.unexplained = true;
                vec![Alert::Unexplained(hash)]
            }
            _ => Vec::new(),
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
    payer: Option<usize>,
    key: u64,
    nonce: u64,
    once: Option<(u8, u64)>,
    max_fee: u128,
    tip: u128,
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
    bumps: Vec<(usize, u64, u64)>,
    include: bool,
    storage: Vec<(u64, u64)>,
    code: Option<usize>,
    base_fee: u64,
    onces: Vec<u8>,
}

#[derive(Debug, Clone)]
enum Action {
    Admit(AdmitSpec),
    Block(BlockSpec),
    Rewind,
    Env { base_fee: u64, time_ms: u64, l1: u64 },
    Report(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![Just(Op::Lt), Just(Op::Le), Just(Op::Eq), Just(Op::Ne), Just(Op::Gt), Just(Op::Ge)]
}

fn admit_spec() -> impl Strategy<Value = AdmitSpec> {
    (
        (0..4usize, prop::option::weighted(0.2, 0..4usize), prop_oneof![4 => Just(0u64), 1 => Just(1u64)], 0..5u64),
        prop::option::weighted(0.1, (0..3u8, 0..4u64)),
        (1..60u128, 0..60u128, prop_oneof![3 => Just(0u64), 1 => 1..2_000_000u64], prop_oneof![3 => Just(0u64), 1 => 1..2_000_000u64]),
        (50..300u32, 0..1_000u64),
        prop_oneof![2 => Just(Vec::new()), 1 => prop::collection::vec((0..15usize, op(), 0..6u64), 1..3)],
        prop::bool::weighted(0.05),
    )
        .prop_map(|((sender, payer, key, nonce), once, (max_fee, tip, value, coinbase), (size, l1), conds, stale)| {
            AdmitSpec { sender, payer, key, nonce, once, max_fee, tip: tip.min(max_fee), value, coinbase, size, l1, conds, stale }
        })
}

fn block_spec() -> impl Strategy<Value = BlockSpec> {
    (
        prop::collection::vec((0..4usize, prop_oneof![1 => 0..3usize, 3 => 3..5usize]), 0..3),
        prop::collection::vec(
            (0..4usize, prop_oneof![3 => Just(0u64), 1 => Just(1u64)], 1..3u64),
            0..3,
        ),
        any::<bool>(),
        prop::collection::vec((0..2u64, 0..0x600u64), 0..3),
        prop::option::weighted(0.03, 0..4usize),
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

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        8 => admit_spec().prop_map(Action::Admit),
        3 => block_spec().prop_map(Action::Block),
        1 => Just(Action::Rewind),
        1 => (prop::sample::select(vec![5u64, 10, 20, 40]), 0..5_000u64, 0..2_000u64)
            .prop_map(|(base_fee, time_ms, l1)| Action::Env { base_fee, time_ms, l1 }),
        1 => any::<usize>().prop_map(Action::Report),
    ]
}

const fn once_id(index: u8) -> B256 {
    B256::repeat_byte(index + 1)
}

fn test_tx(id: u64, spec: &AdmitSpec, world: &World) -> TestTx {
    let lane = LaneId { sender: ADDRESSES[spec.sender], key: U256::from(spec.key) };
    let mut tx =
        TestTx::new(id, lane.sender, (world.lane_nonce(lane) + spec.nonce).saturating_sub(1));
    tx.key = lane.key;
    tx.once =
        spec.once.map(|(index, offset)| (once_id(index), world.env.timestamp_ms + offset * 2_000));
    tx.max_fee = spec.max_fee;
    tx.tip = spec.tip;
    tx.value = U256::from(spec.value);
    tx.coinbase_tip = U256::from(spec.coinbase);
    tx.payer = spec.payer.map(|payer| ADDRESSES[payer]);
    tx.size = spec.size;
    tx.l1_units = spec.l1;
    tx.conds = spec
        .conds
        .iter()
        .map(|(index, op, value)| {
            let subject = subject(*index);
            Cond { subject, op: *op, value: scale(subject, *value) }
        })
        .collect();
    tx
}

const fn config() -> Config {
    Config {
        regular: BudgetLimits { max_count: 6, max_bytes: 1_000 },
        validity: BudgetLimits { max_count: 4, max_bytes: 700 },
        max_account_txs: 3,
        max_flips: 4,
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

fn check(pool: &Pool<()>, model: &Model, world: &World) -> Result<(), TestCaseError> {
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
    let expected: Vec<TxHash> = ready.iter().map(|i| model.txs[*i].tx.hash()).collect();
    let actual: Vec<TxHash> = pool.ready().map(|(hash, _)| hash).collect();
    prop_assert_eq!(actual, expected);
    Ok(())
}

fn statuses(model: &Model, world: &World) -> BTreeMap<TxHash, Status> {
    let derived = derive(&model.txs, world);
    model.txs.iter().zip(derived.status).map(|(tx, status)| (tx.tx.hash(), status)).collect()
}

fn run(actions: Vec<Action>) -> Result<(), TestCaseError> {
    let mut world = World::new();
    let mut pool = Pool::new(config(), world.head, world.env);
    let mut model = Model { config: config(), txs: Vec::new(), next_seq: 0 };
    let funding = Edits {
        accounts: ADDRESSES
            .iter()
            .map(|address| {
                (
                    *address,
                    base_mempool::AccountState {
                        balance: U256::from(10_000_000u64),
                        ..Default::default()
                    },
                )
            })
            .collect(),
        ..Default::default()
    };
    let input = world.extend(funding);
    pool.apply(input);
    let mut next_id = 0;

    for action in actions {
        let before = statuses(&model, &world);
        let (input, admission, removed, alerts) = match action {
            Action::Admit(spec) => {
                let tx = test_tx(next_id, &spec, &world);
                next_id += 1;
                let input = if spec.stale {
                    let at = alloy_eips::BlockNumHash {
                        number: world.head.number,
                        hash: B256::repeat_byte(0x55),
                    };
                    Input::Admit(Box::new(world.check_at(&tx, at)))
                } else {
                    world.admit(&tx)
                };
                let (admission, removed) = model.admit(&world, &tx, spec.stale);
                (input, Some(admission), removed, Vec::new())
            }
            Action::Block(spec) => {
                let mut edits = Edits::default();
                for (address, balance) in &spec.balances {
                    let address = ADDRESSES[*address];
                    let state = world.account(address);
                    edits.accounts.push((
                        address,
                        base_mempool::AccountState {
                            balance: U256::from(BALANCES[*balance]),
                            ..state
                        },
                    ));
                }
                for (address, key, by) in &spec.bumps {
                    let lane = LaneId { sender: ADDRESSES[*address], key: U256::from(*key) };
                    let next = world.lane_nonce(lane) + by;
                    if *key == 0 {
                        let state = edits
                            .accounts
                            .iter()
                            .rev()
                            .find(|(changed, _)| *changed == lane.sender)
                            .map_or_else(|| world.account(lane.sender), |(_, state)| *state);
                        edits.accounts.push((
                            lane.sender,
                            base_mempool::AccountState { nonce: next, ..state },
                        ));
                    } else {
                        edits.sequences.push((lane, next));
                    }
                    if spec.include {
                        edits.txs.extend(
                            model
                                .txs
                                .iter()
                                .filter(|tx| {
                                    tx.tx.once.is_none()
                                        && tx.tx.sender == lane.sender
                                        && tx.tx.key == lane.key
                                        && tx.tx.nonce < next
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
                    let state = world.account(address);
                    edits.accounts.push((
                        address,
                        base_mempool::AccountState { code_hash: B256::repeat_byte(9), ..state },
                    ));
                }
                edits.onces = spec.onces.iter().map(|index| once_id(*index)).collect();
                if spec.include {
                    edits.txs.extend(
                        model
                            .txs
                            .iter()
                            .filter(|tx| {
                                tx.tx.once.is_some_and(|(id, _)| edits.onces.contains(&id))
                            })
                            .map(|tx| tx.tx.hash()),
                    );
                }
                edits.env = Some(Env {
                    number: world.head.number + 2,
                    timestamp_ms: world.env.timestamp_ms + 2_000,
                    base_fee: spec.base_fee,
                    ..world.env
                });
                let input = world.extend(edits);
                let Input::Extend { block, .. } = &input else { unreachable!() };
                let removed = model.step(&world, block, true);
                (input, None, removed, Vec::new())
            }
            Action::Rewind => {
                let Some(input) = world.rewind() else { continue };
                let Input::Rewind { block, .. } = &input else { unreachable!() };
                let removed = model.step(&world, block, false);
                (input, None, removed, Vec::new())
            }
            Action::Env { base_fee, time_ms, l1 } => {
                let prices = Prices {
                    l1: Ratio { num: U256::from(l1), den: core::num::NonZeroU64::MIN },
                    ..Prices::ZERO
                };
                world.env = Env {
                    base_fee,
                    timestamp_ms: world.env.timestamp_ms + time_ms,
                    prices,
                    ..world.env
                };
                let mut removed = Vec::new();
                model.env_stage(&world, &mut removed);
                (Input::Env(world.env), None, removed, Vec::new())
            }
            Action::Report(pick) => {
                if model.txs.is_empty() {
                    continue;
                }
                let hash = model.txs[pick % model.txs.len()].tx.hash();
                let alerts = model.report(hash);
                (Input::Report { parent: world.head.hash, hash }, None, Vec::new(), alerts)
            }
        };
        let fx = pool.apply(input);
        prop_assert_eq!(fx.admission, admission);
        prop_assert_eq!(removed_of(&fx), sorted(removed));
        prop_assert_eq!(&fx.alerts, &alerts);
        let after = statuses(&model, &world);
        let expected_moved: Vec<(TxHash, Status)> = after
            .iter()
            .filter(|(hash, status)| before.get(*hash) != Some(*status))
            .map(|(hash, status)| (*hash, *status))
            .collect();
        let mut actual_moved: Vec<(TxHash, Status)> = fx.moved.clone();
        actual_moved.sort_by_key(|(hash, _)| *hash);
        prop_assert_eq!(actual_moved, expected_moved);
        check(&pool, &model, &world)?;
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: ProptestConfig::default().cases.max(512), ..ProptestConfig::default() })]

    #[test]
    fn pool_matches_naive_model(actions in prop::collection::vec(action(), 1..80)) {
        run(actions)?;
    }
}
