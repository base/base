//! Property tests that state user-facing contracts of the pool from first principles: what a
//! block producer executing the Ready transactions sees, what a sender expects of eviction and
//! refusals, and what a reorg round trip restores. Unlike `model.rs`, no property re-implements
//! the pool's rules: each derives the expected outcome from chain state and fee arithmetic.
//!
//! Raise the number of cases with `PROPTEST_CASES`.

use std::collections::{BTreeMap, BTreeSet};

use alloy_primitives::{Address, B256, TxHash, U256};
use base_mempool::{
    AccountState, Admission, Budget, BudgetLimits, Config, Effects, Env, Op, Pool, PoolRefusal,
    Predicate, Prices, Ratio, Removal, Status, StorageSlot, Subject, Window,
};
use common::{Edits, TestTx, World};
use proptest::prelude::*;

mod common;

const ADDRESSES: [Address; 4] = [
    Address::repeat_byte(0x11),
    Address::repeat_byte(0x22),
    Address::repeat_byte(0x33),
    Address::repeat_byte(0x44),
];

/// A sender no generated transaction uses, with plenty of balance, for probes.
const PROBE: Address = Address::repeat_byte(0x55);

/// Balances a block can set: none, about one transfer, about three, ten, and plenty.
const BALANCES: [u64; 5] = [0, 1_000_000, 3_000_000, 10_000_000, 1_000_000_000_000];

fn slot(index: u64) -> StorageSlot {
    StorageSlot { address: Address::repeat_byte(0x99), slot: U256::from(index) }
}

fn config() -> Config {
    Config {
        regular: BudgetLimits { max_count: 5, max_bytes: 1_000 },
        validity: BudgetLimits { max_count: 3, max_bytes: 4_000 },
        max_account_txs: 3.try_into().unwrap(),
        replacement_bump_percent: 10,
        max_eviction_scan: 6,
    }
}

// ---------------------------------------------------------------------------------------------
// First-principles helpers: fee arithmetic and chain reads, written without the pool.
// ---------------------------------------------------------------------------------------------

/// The most `tx` can take from `account` at `prices`: value and coinbase tip from the sender, gas
/// at the max fee, L1 and operator fees from whoever pays the fees.
fn cost(tx: &TestTx, account: Address, prices: &Prices) -> U256 {
    let gas = U256::from(tx.gas);
    let fees = gas * U256::from(tx.max_fee_per_gas)
        + U256::from(tx.l1_units) * prices.l1.num / U256::from(prices.l1.den.get())
        + gas * prices.operator.num / U256::from(prices.operator.den.get())
        + prices.operator_constant;
    let mut cost = U256::ZERO;
    if account == tx.sender {
        cost += tx.value + tx.coinbase_tip;
    }
    if account == tx.payer.unwrap_or(tx.sender) {
        cost += fees;
    }
    cost
}

/// Accounts `tx` takes from.
fn charged(tx: &TestTx) -> Vec<Address> {
    let mut accounts = vec![tx.sender];
    accounts.extend(tx.payer);
    accounts
}

/// What the block producer earns per gas from `tx` alone at `base_fee`: its priority fee plus its
/// coinbase tip per gas. Negative when the max fee is below the base fee.
fn payment(tx: &TestTx, base_fee: u64) -> i128 {
    let squeezed = tx.max_fee_per_gas as i128 - i128::from(base_fee);
    (tx.max_priority_fee_per_gas as i128).min(squeezed) + coinbase_per_gas(tx)
}

/// Payment per gas without the coinbase tip (the tip axis of replacement is a known finding).
fn gas_payment(tx: &TestTx, base_fee: u64) -> i128 {
    let squeezed = tx.max_fee_per_gas as i128 - i128::from(base_fee);
    (tx.max_priority_fee_per_gas as i128).min(squeezed)
}

fn coinbase_per_gas(tx: &TestTx) -> i128 {
    (tx.coinbase_tip / U256::from(tx.gas)).to::<u128>() as i128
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

fn predicate_holds(predicate: &Predicate, world: &World) -> bool {
    let subject = predicate.subject();
    let value = match subject {
        Subject::Number => U256::from(world.env.number),
        _ => subject.field().read(world.value(subject.key())),
    };
    compare(value, predicate.op(), predicate.value())
}

const fn window_open(tx: &TestTx, env: &Env) -> bool {
    tx.window.first_ms <= env.timestamp_ms && env.timestamp_ms <= tx.window.last_ms
}

/// Whether every condition the sender attached holds at the head: window and predicates.
fn conditions_hold(tx: &TestTx, world: &World) -> bool {
    window_open(tx, &world.env) && tx.predicates.iter().all(|p| predicate_holds(p, world))
}

/// Whether two transactions compete for one replay sequence.
fn same_lane(a: &TestTx, b: &TestTx) -> bool {
    match (a.one_time_id, b.one_time_id) {
        (Some(x), Some(y)) => x == y,
        (None, None) => a.sender == b.sender,
        _ => false,
    }
}

const fn lane_position(tx: &TestTx) -> u64 {
    if tx.one_time_id.is_some() { 0 } else { tx.nonce }
}

/// Its lane predecessors among `pooled`, in nonce order.
fn predecessors<'a>(tx: &TestTx, pooled: &'a [TestTx]) -> Vec<&'a TestTx> {
    let mut before: Vec<&TestTx> = pooled
        .iter()
        .filter(|other| same_lane(tx, other) && lane_position(other) < lane_position(tx))
        .collect();
    before.sort_by_key(|other| other.nonce);
    before
}

/// Whether no nonce is missing between the sender's account nonce and `tx` among `pooled`.
fn contiguous(tx: &TestTx, pooled: &[TestTx], world: &World) -> bool {
    if tx.one_time_id.is_some() {
        return true;
    }
    let next = world.account(tx.sender).nonce;
    tx.nonce >= next && predecessors(tx, pooled).len() as u64 == tx.nonce - next
}

/// What a builder earns per gas from `tx` once its lane predecessors run first: the least
/// payment over the lane up to it.
fn lane_rank(tx: &TestTx, pooled: &[TestTx], base_fee: u64) -> i128 {
    predecessors(tx, pooled)
        .into_iter()
        .chain(core::iter::once(tx))
        .map(|other| payment(other, base_fee))
        .min()
        .unwrap()
}

/// What a user sees of the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    status: BTreeMap<TxHash, Status>,
    ready: Vec<TxHash>,
}

// ---------------------------------------------------------------------------------------------
// Inputs.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct TxSpec {
    sender: usize,
    payer: Option<usize>,
    /// Nonce above the sender's account nonce.
    nonce: u64,
    one_time_id: Option<u8>,
    /// Window start and length, in blocks from the next one.
    window: Option<(u64, Option<u64>)>,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    coinbase_tip: u64,
    value: u64,
    size: u32,
    l1_units: u64,
    /// Subject index, operator, value index.
    predicates: Vec<(usize, Op, u64)>,
}

#[derive(Debug, Clone)]
struct BlockSpec {
    balances: Vec<(usize, usize)>,
    bumps: Vec<(usize, u64)>,
    include: bool,
    storage: Vec<(u64, u64)>,
    base_fee_per_gas: u64,
    blocks: u64,
}

#[derive(Debug, Clone)]
enum Action {
    Admit(TxSpec),
    /// Resubmits the pooled transaction `pick` with its fees scaled by `percent`.
    Replace {
        pick: usize,
        percent: u128,
    },
    Block(BlockSpec),
    /// Extends a block and rewinds it at once.
    RoundTrip(BlockSpec),
    Rewind,
    Env {
        base_fee_per_gas: u64,
        time_ms: u64,
        l1: u64,
        operator: u64,
    },
    Reject {
        pick: usize,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![Just(Op::Lt), Just(Op::Le), Just(Op::Eq), Just(Op::Ne), Just(Op::Gt), Just(Op::Ge)]
}

fn tx_spec() -> impl Strategy<Value = TxSpec> {
    (
        (
            0..4usize,
            prop::option::weighted(0.25, 0..4usize),
            prop_oneof![4 => 0..2u64, 1 => 2..4u64],
        ),
        (
            prop::option::weighted(0.1, 0..3u8),
            prop::option::weighted(0.15, (0..2u64, prop::option::of(0..3u64))),
        ),
        (1..60u128, 0..60u128, prop_oneof![4 => Just(0u64), 1 => 1..2_000_000u64]),
        (prop_oneof![3 => Just(0u64), 1 => 1..3_000_000u64], 50..400u32, 0..1_000u64),
        prop_oneof![
            3 => Just(Vec::new()),
            1 => prop::collection::vec((0..11usize, op(), 0..5u64), 1..3),
        ],
    )
        .prop_map(
            |(
                (sender, payer, nonce),
                (one_time_id, window),
                (max_fee_per_gas, priority, coinbase_tip),
                (value, size, l1_units),
                predicates,
            )| TxSpec {
                sender,
                payer,
                nonce,
                one_time_id,
                window,
                max_fee_per_gas,
                max_priority_fee_per_gas: priority.min(max_fee_per_gas),
                coinbase_tip,
                value,
                size,
                l1_units,
                predicates,
            },
        )
}

fn block_spec() -> impl Strategy<Value = BlockSpec> {
    (
        prop::collection::vec((0..4usize, 0..5usize), 0..3),
        prop::collection::vec((0..4usize, 1..3u64), 0..2),
        any::<bool>(),
        prop::collection::vec((0..2u64, 0..5u64), 0..2),
        prop::sample::select(vec![5u64, 10, 20, 40]),
        1..3u64,
    )
        .prop_map(|(balances, bumps, include, storage, base_fee_per_gas, blocks)| BlockSpec {
            balances,
            bumps,
            include,
            storage,
            base_fee_per_gas,
            blocks,
        })
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        10 => tx_spec().prop_map(Action::Admit),
        2 => (any::<usize>(), prop_oneof![Just(100u128), 90..140u128])
            .prop_map(|(pick, percent)| Action::Replace { pick, percent }),
        3 => block_spec().prop_map(Action::Block),
        2 => block_spec().prop_map(Action::RoundTrip),
        1 => Just(Action::Rewind),
        2 => (
            prop::sample::select(vec![5u64, 10, 20, 40]),
            prop_oneof![Just(0u64), 0..4_000u64],
            prop_oneof![2 => Just(0u64), 1 => 1..20u64],
            prop_oneof![3 => Just(0u64), 1 => 1..20u64],
        )
            .prop_map(|(base_fee_per_gas, time_ms, l1, operator)| Action::Env {
                base_fee_per_gas,
                time_ms,
                l1,
                operator,
            }),
        1 => any::<usize>().prop_map(|pick| Action::Reject { pick }),
    ]
}

fn initial_balances() -> impl Strategy<Value = [usize; 4]> {
    [1..5usize, 1..5usize, 1..5usize, 1..5usize]
}

fn predicate(index: usize, op: Op, value: u64, world: &World) -> Predicate {
    let (subject, value) = match index {
        0..4 => (
            Subject::Balance(ADDRESSES[index]),
            U256::from(BALANCES[value as usize % BALANCES.len()]),
        ),
        4..8 => (Subject::Nonce(ADDRESSES[index - 4]), U256::from(value)),
        8..10 => {
            (Subject::Storage(slot(index as u64 - 8), base_mempool::Field::FULL), U256::from(value))
        }
        _ => (Subject::Number, U256::from(world.env.number + value)),
    };
    Predicate::new(subject, op, value)
}

/// The transaction `spec` describes at the head of `world`.
fn test_tx(id: u64, spec: &TxSpec, world: &World) -> TestTx {
    let sender = ADDRESSES[spec.sender];
    let mut tx = TestTx::new(id, sender, world.account(sender).nonce + spec.nonce);
    tx.one_time_id = spec.one_time_id.map(|index| B256::repeat_byte(index + 1));
    let at = |blocks: u64| world.env.timestamp_ms + blocks * 2_000;
    tx.window = match spec.window {
        Some((start, length)) => Window {
            first_ms: at(start),
            last_ms: length.map_or(u64::MAX, |length| at(start + length)),
        },
        None => Window::ANY,
    };
    if tx.one_time_id.is_some() && !tx.window.ends() {
        tx.window.last_ms = at(1 + spec.nonce).max(tx.window.first_ms);
    }
    tx.max_fee_per_gas = spec.max_fee_per_gas;
    tx.max_priority_fee_per_gas = spec.max_priority_fee_per_gas;
    tx.coinbase_tip = U256::from(spec.coinbase_tip);
    tx.value = U256::from(spec.value);
    tx.payer = spec.payer.map(|payer| ADDRESSES[payer]).filter(|payer| *payer != sender);
    tx.size = spec.size;
    tx.l1_units = spec.l1_units;
    tx.predicates = spec
        .predicates
        .iter()
        .map(|(index, op, value)| predicate(*index, *op, *value, world))
        .filter(|predicate| predicate.conditions().is_some())
        .collect();
    tx
}

// ---------------------------------------------------------------------------------------------
// Harness.
// ---------------------------------------------------------------------------------------------

struct Harness {
    world: World,
    pool: Pool<TestTx>,
    /// Every transaction ever submitted.
    txs: Vec<TestTx>,
    next_id: u64,
}

/// What one action did, for the checks.
enum Applied {
    Admitted {
        tx: Box<TestTx>,
        admission: Admission,
        fx: Effects<TestTx>,
        /// Pooled transactions and the snapshot just before.
        pooled: Vec<TestTx>,
        before: Snapshot,
    },
    RoundTrip {
        before: Snapshot,
        after: Snapshot,
        /// Whether the extend removed nothing, so the rewind should restore everything.
        clean: bool,
        /// Whether every transaction the extend removed was included or had its nonce consumed,
        /// was admitted again after the rewind, and no transaction waited on funds before: then
        /// every status should be restored.
        restorable: bool,
    },
    /// Another single input, with what it reported.
    Other(Option<Effects<TestTx>>),
}

impl Harness {
    fn new(balances: [usize; 4]) -> Self {
        let mut world = World::new();
        let mut pool = Pool::new(config(), world.head, world.env);
        let accounts = ADDRESSES
            .iter()
            .zip(balances)
            .map(|(address, balance)| {
                (
                    *address,
                    AccountState { balance: U256::from(BALANCES[balance]), ..Default::default() },
                )
            })
            .chain([(
                PROBE,
                AccountState { balance: U256::from(BALANCES[4]), ..Default::default() },
            )])
            .collect();
        let block = world.extend(Edits { accounts, ..Default::default() });
        pool.extend(&block, world.env);
        Self { world, pool, txs: Vec::new(), next_id: 0 }
    }

    fn pooled(&self) -> Vec<TestTx> {
        self.txs.iter().filter(|tx| self.pool.get(&tx.hash()).is_some()).cloned().collect()
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            status: self
                .txs
                .iter()
                .filter_map(|tx| Some((tx.hash(), self.pool.get(&tx.hash())?.status)))
                .collect(),
            ready: self.pool.ready().map(|ranked| ranked.hash).collect(),
        }
    }

    fn admit(&mut self, tx: TestTx) -> Applied {
        let pooled = self.pooled();
        let before = self.snapshot();
        self.txs.push(tx.clone());
        let (admission, fx) = self.pool.admit(self.world.check(&tx));
        Applied::Admitted { tx: Box::new(tx), admission, fx, pooled, before }
    }

    fn edits(&self, spec: &BlockSpec) -> Edits {
        let world = &self.world;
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
            let nonce = world.account(sender).nonce + by;
            edits.accounts.push((sender, AccountState { nonce, ..state(&edits, sender) }));
            if spec.include {
                edits.txs.extend(
                    self.pooled()
                        .iter()
                        .filter(|tx| {
                            tx.one_time_id.is_none() && tx.sender == sender && tx.nonce < nonce
                        })
                        .map(TestTx::hash),
                );
            }
        }
        for (index, value) in &spec.storage {
            edits.storage.push((slot(*index), U256::from(*value)));
        }
        edits.env = Some(Env {
            number: world.head.number + 2,
            timestamp_ms: world.env.timestamp_ms + 2_000 * spec.blocks,
            base_fee_per_gas: spec.base_fee_per_gas,
            ..world.env
        });
        edits
    }

    fn apply(&mut self, action: &Action) -> Applied {
        match action {
            Action::Admit(spec) => {
                let tx = test_tx(self.next_id, spec, &self.world);
                self.next_id += 1;
                self.admit(tx)
            }
            Action::Replace { pick, percent } => {
                let pooled = self.pooled();
                if pooled.is_empty() {
                    return Applied::Other(None);
                }
                let old = &pooled[pick % pooled.len()];
                let mut tx = old.clone();
                tx.id = self.next_id;
                self.next_id += 1;
                tx.max_fee_per_gas = (old.max_fee_per_gas * percent / 100).max(1);
                tx.max_priority_fee_per_gas =
                    (old.max_priority_fee_per_gas * percent / 100).min(tx.max_fee_per_gas);
                self.admit(tx)
            }
            Action::Block(spec) => {
                let block = self.world.extend(self.edits(spec));
                Applied::Other(Some(self.pool.extend(&block, self.world.env)))
            }
            Action::RoundTrip(spec) => {
                let before = self.snapshot();
                let funds = self.pooled().iter().any(|tx| {
                    self.pool.get(&tx.hash()).unwrap().waits.contains(base_mempool::Wait::Funds)
                });
                let block = self.world.extend(self.edits(spec));
                let fx = self.pool.extend(&block, self.world.env);
                let clean = fx.removed.is_empty();
                let block = self.world.rewind().expect("just extended");
                self.pool.rewind(&block, self.world.env);
                // The caller admits again what the rewound block took, in nonce order.
                let mut restorable = !funds
                    && fx.removed.iter().all(|removed| {
                        matches!(removed.reason, Removal::Included | Removal::ReplaySlotConsumed)
                    });
                let mut returning: Vec<TestTx> =
                    fx.removed.iter().map(|removed| (*removed.tx).clone()).collect();
                returning.sort_by_key(|tx| (tx.sender, tx.nonce));
                for tx in returning {
                    restorable &= self.pool.admit(self.world.check(&tx)).0 == Admission::Held;
                }
                Applied::RoundTrip { before, after: self.snapshot(), clean, restorable }
            }
            Action::Rewind => {
                // Never rewind the funding block.
                if self.world.head.number > 1
                    && let Some(block) = self.world.rewind()
                {
                    return Applied::Other(Some(self.pool.rewind(&block, self.world.env)));
                }
                Applied::Other(None)
            }
            Action::Env { base_fee_per_gas, time_ms, l1, operator } => {
                let one = core::num::NonZeroU64::MIN;
                self.world.env = Env {
                    base_fee_per_gas: *base_fee_per_gas,
                    timestamp_ms: self.world.env.timestamp_ms + time_ms,
                    prices: Prices {
                        l1: Ratio { num: U256::from(*l1), den: one },
                        operator: Ratio { num: U256::from(*operator), den: one },
                        operator_constant: U256::from(operator * 1_000),
                    },
                    ..self.world.env
                };
                Applied::Other(Some(self.pool.set_env(self.world.env)))
            }
            Action::Reject { pick } => {
                let pooled = self.pooled();
                if pooled.is_empty() {
                    return Applied::Other(None);
                }
                Applied::Other(Some(self.pool.reject(pooled[pick % pooled.len()].hash())))
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Properties checked after every action.
// ---------------------------------------------------------------------------------------------

/// Executing the Ready transactions best first against the head state never fails: each one's
/// nonce is the sender's next, its max fee covers the base fee, its window is open, its predicates
/// hold, and every account it charges still covers its cost after everything before it.
fn check_executable(h: &Harness) -> Result<(), TestCaseError> {
    let world = &h.world;
    let env = &world.env;
    let mut nonces: BTreeMap<Address, u64> = BTreeMap::new();
    let mut balances: BTreeMap<Address, U256> = BTreeMap::new();
    for ranked in h.pool.ready() {
        let tx: &TestTx = ranked.tx;
        if tx.one_time_id.is_none() {
            let next = nonces.entry(tx.sender).or_insert_with(|| world.account(tx.sender).nonce);
            prop_assert_eq!(*next, tx.nonce, "Ready tx {} out of nonce order", tx.id);
            *next += 1;
        }
        prop_assert!(
            tx.max_fee_per_gas >= u128::from(env.base_fee_per_gas),
            "Ready tx {} below the base fee",
            tx.id
        );
        prop_assert!(conditions_hold(tx, world), "Ready tx {} with a failing condition", tx.id);
        for account in charged(tx) {
            let balance = balances.entry(account).or_insert_with(|| world.account(account).balance);
            let cost = cost(tx, account, &env.prices);
            prop_assert!(
                *balance >= cost,
                "Ready tx {} overdraws {account}: {balance} left, costs {cost}",
                tx.id
            );
            *balance -= cost;
        }
    }
    Ok(())
}

/// The Ready transactions come best paying first, where a transaction pays the least payment over
/// its lane up to it (it runs after its predecessors).
fn check_order(h: &Harness) -> Result<(), TestCaseError> {
    let pooled = h.pooled();
    let base_fee = h.world.env.base_fee_per_gas;
    let ranks: Vec<(u64, i128)> = h
        .pool
        .ready()
        .map(|ranked| (ranked.tx.id, lane_rank(ranked.tx, &pooled, base_fee)))
        .collect();
    for pair in ranks.windows(2) {
        prop_assert!(pair[0].1 >= pair[1].1, "Ready order {:?} not by payment", ranks);
    }
    Ok(())
}

/// A Parked transaction that could run next is Ready: its lane predecessors are Ready, its max
/// fee covers the base fee, its conditions hold, and every account it charges covers it on top of
/// every Ready transaction charging that account.
///
/// Excluded: a stranding explained by a charge on the same account from a transaction that cannot
/// run, which funding still counts (known findings, and the found bugs
/// `unaffordable_parked_charge_does_not_freeze_payer` and
/// `sponsee_short_on_its_own_balance_does_not_freeze_payer`). A transaction cannot run when it is
/// below the base fee, a lane predecessor is not Ready, a condition fails, or it waits on funds
/// that some account it charges cannot cover on top of that account's Ready charges and the
/// charges of transactions that cannot run, to a fixed point. Two transactions that could each run
/// never excuse each other.
fn check_no_stranding(h: &Harness) -> Result<(), TestCaseError> {
    let world = &h.world;
    let env = &world.env;
    let pooled = h.pooled();
    let status = |tx: &TestTx| h.pool.get(&tx.hash()).unwrap().status;
    let ready_cost = |account: Address| -> U256 {
        pooled
            .iter()
            .filter(|other| status(other) == Status::Ready && charged(other).contains(&account))
            .map(|other| cost(other, account, &env.prices))
            .sum()
    };
    let parked: Vec<&TestTx> = pooled
        .iter()
        .filter(|tx| status(tx) == Status::Parked && contiguous(tx, &pooled, world))
        .collect();
    let statically_blocked = |tx: &TestTx| {
        predecessors(tx, &pooled).iter().any(|p| status(p) != Status::Ready)
            || tx.max_fee_per_gas < u128::from(env.base_fee_per_gas)
            || !conditions_hold(tx, world)
    };
    // Transactions that cannot run, to a fixed point.
    let mut blocked: BTreeSet<u64> =
        parked.iter().filter(|tx| statically_blocked(tx)).map(|tx| tx.id).collect();
    loop {
        let before = blocked.len();
        for tx in &parked {
            if blocked.contains(&tx.id)
                || !h.pool.get(&tx.hash()).unwrap().waits.contains(base_mempool::Wait::Funds)
            {
                continue;
            }
            let short = charged(tx).into_iter().any(|account| {
                let held: U256 = parked
                    .iter()
                    .filter(|other| {
                        blocked.contains(&other.id) && charged(other).contains(&account)
                    })
                    .map(|other| cost(other, account, &env.prices))
                    .sum();
                ready_cost(account) + held + cost(tx, account, &env.prices)
                    > world.account(account).balance
            });
            if short {
                blocked.insert(tx.id);
            }
        }
        if blocked.len() == before {
            break;
        }
    }
    for tx in &parked {
        if statically_blocked(tx) {
            continue;
        }
        // Excused only when the account cannot cover it on top of its Ready charges and the charges
        // of transactions that cannot run, which funding wrongly counts.
        let excused = charged(tx).into_iter().any(|account| {
            let held: U256 = parked
                .iter()
                .filter(|other| {
                    other.id != tx.id
                        && blocked.contains(&other.id)
                        && charged(other).contains(&account)
                })
                .map(|other| cost(other, account, &env.prices))
                .sum();
            ready_cost(account) + held + cost(tx, account, &env.prices)
                > world.account(account).balance
        });
        if excused {
            continue;
        }
        // Every pooled transaction charging one of `tx`'s accounts, with every account it charges:
        // (account, balance, Ready cost, its cost).
        let charges: Vec<_> = pooled
            .iter()
            .map(|other| {
                let info = h.pool.get(&other.hash()).unwrap();
                let accounts: Vec<_> = charged(other)
                    .into_iter()
                    .map(|account| {
                        (
                            account,
                            world.account(account).balance,
                            ready_cost(account),
                            cost(other, account, &env.prices),
                        )
                    })
                    .collect();
                (other.id, other.sender, other.nonce, info.status, info.waits, accounts)
            })
            .collect();
        prop_assert!(
            false,
            "tx {} could run next but is Parked ({:?}); charges (id, sender, nonce, status, waits, \
             [(account, balance, Ready cost, cost)]) {:?}",
            tx.id,
            h.pool.get(&tx.hash()).unwrap().waits,
            charges
        );
    }
    Ok(())
}

/// No budget holds more than its limits, and no account is charged by more than the cap.
fn check_limits(h: &Harness) -> Result<(), TestCaseError> {
    let config = config();
    let pooled = h.pooled();
    for budget in [Budget::Regular, Budget::Validity] {
        let held: Vec<_> =
            pooled.iter().map(TestTx::facts).filter(|f| f.budget() == budget).collect();
        let bytes: usize = held.iter().map(|f| f.size() as usize).sum();
        let limits = config.limits(budget);
        prop_assert!(held.len() <= limits.max_count, "{budget:?} holds {} txs", held.len());
        prop_assert!(bytes <= limits.max_bytes, "{budget:?} holds {bytes} bytes");
    }
    for account in ADDRESSES {
        let count = pooled.iter().filter(|tx| charged(tx).contains(&account)).count();
        prop_assert!(count <= config.max_account_txs.get(), "{account} charged by {count} txs");
    }
    Ok(())
}

/// A transaction to offer at the state just before a refused admission, which must be refused
/// too, and why.
struct Probe {
    tx: TestTx,
    why: &'static str,
}

/// Eviction, refusal and replacement contracts of one admission. Returns the probes a
/// `PoolFull` refusal calls for.
fn check_admission(h: &Harness, applied: &Applied) -> Result<Vec<Probe>, TestCaseError> {
    let Applied::Admitted { tx, admission, fx, pooled, before } = applied else {
        return Ok(Vec::new());
    };
    let world = &h.world;
    let base_fee = world.env.base_fee_per_gas;
    if let Admission::Refused(refusal) = admission {
        prop_assert!(fx.removed.is_empty(), "refused tx {} removed {:?}", tx.id, fx.removed.len());
        prop_assert_eq!(
            &h.snapshot().status,
            &before.status,
            "refused tx {} changed the pool",
            tx.id
        );
        prop_assert_eq!(&h.snapshot().ready, &before.ready, "refused tx {} reordered", tx.id);
        let mut probes = Vec::new();
        let PoolRefusal::PoolFull { min_coinbase_payment_per_gas } = refusal else {
            return Ok(probes);
        };
        if let Some(min) = min_coinbase_payment_per_gas {
            let min = *min as i128;
            let tip = coinbase_per_gas(tx);
            // One below the bound, when that is above the newcomer's own payment.
            if payment(tx, base_fee) < min - 1 && min - 1 - tip >= 0 {
                let mut probe = TestTx::clone(tx);
                probe.id = 1_000_000 + tx.id;
                probe.max_priority_fee_per_gas = (min - 1 - tip) as u128;
                probe.max_fee_per_gas = probe
                    .max_fee_per_gas
                    .max(u128::from(base_fee) + probe.max_priority_fee_per_gas);
                probes.push(Probe { tx: probe, why: "pays below the PoolFull bound" });
            }
        }
        // A newcomer that could run next, refused for room: a fresh sender's transfer of the same
        // size paying less must not get the room it was denied. Skipped when the newcomer's own
        // lane holds a later transaction, which eviction never takes for it while it takes it for
        // anyone else: a found bug
        // (`gap_filler_is_not_refused_while_its_parked_successor_makes_room_for_others`).
        let own_successor = pooled
            .iter()
            .any(|other| same_lane(tx, other) && lane_position(other) > lane_position(tx));
        let mut lane = pooled.clone();
        lane.push(TestTx::clone(tx));
        let funded = charged(tx).into_iter().all(|account| {
            let all: U256 = lane
                .iter()
                .filter(|other| {
                    charged(other).contains(&account) && contiguous(other, &lane, world)
                })
                .map(|other| cost(other, account, &world.env.prices))
                .sum();
            all <= world.account(account).balance
        });
        let rank = lane_rank(tx, &lane, base_fee);
        if tx.facts().budget() == Budget::Regular
            && !own_successor
            && contiguous(tx, &lane, world)
            && predecessors(tx, &lane)
                .iter()
                .all(|p| before.status.get(&p.hash()) == Some(&Status::Ready))
            && tx.max_fee_per_gas >= u128::from(base_fee)
            && conditions_hold(tx, world)
            && funded
            && rank >= 1
        {
            let mut probe = TestTx::new(2_000_000 + tx.id, PROBE, 0);
            probe.max_priority_fee_per_gas = (rank - 1) as u128;
            probe.max_fee_per_gas = u128::from(base_fee) + probe.max_priority_fee_per_gas;
            probe.size = tx.facts().size();
            probes.push(Probe {
                tx: probe,
                why: "a fresh sender paying less than the refused newcomer",
            });
        }
        return Ok(probes);
    }
    if *admission == Admission::Held {
        prop_assert!(h.pool.get(&tx.hash()).is_some(), "tx {} answered Held but not pooled", tx.id);
    }
    if *admission != Admission::Held || before.status.contains_key(&tx.hash()) {
        return Ok(Vec::new());
    }
    let after = h.pooled();
    let newcomer = h.pool.get(&tx.hash()).map(|info| info.status);
    // Eviction reads its budget from the bottom, Parked first: once it takes a Ready transaction,
    // no Parked one outside the newcomer's lane is left in the budget. Checked where the budget
    // holds at most three transactions, so the scan limit cannot pass a victim over.
    let budget = tx.facts().budget();
    let in_budget = |other: &&TestTx| other.facts().budget() == budget;
    let took_ready = fx.removed.iter().any(|removed| {
        removed.reason == Removal::Evicted && before.status[&removed.hash] == Status::Ready
    });
    if took_ready && pooled.iter().filter(in_budget).count() <= 3 {
        for other in after.iter().filter(in_budget) {
            prop_assert!(
                same_lane(tx, other) || h.pool.get(&other.hash()).unwrap().status == Status::Ready,
                "newcomer {} evicted a Ready tx while Parked tx {} stays",
                tx.id,
                other.id
            );
        }
    }
    for removed in &fx.removed {
        let victim = pooled.iter().find(|other| other.hash() == removed.hash).unwrap();
        match removed.reason {
            Removal::Replaced => {
                prop_assert!(
                    gas_payment(tx, base_fee) >= gas_payment(victim, base_fee),
                    "replacement {} pays less per gas than {}",
                    tx.id,
                    victim.id
                );
            }
            Removal::Evicted => {
                let Some(newcomer) = newcomer else { continue };
                let was = before.status[&victim.hash()];
                prop_assert!(
                    !(was == Status::Ready && newcomer == Status::Parked),
                    "Parked newcomer {} evicted Ready tx {}",
                    tx.id,
                    victim.id
                );
                if was == newcomer {
                    let victim_rank = lane_rank(victim, pooled, base_fee);
                    let rank = lane_rank(tx, &after, base_fee);
                    prop_assert!(
                        victim_rank < rank,
                        "newcomer {} ({newcomer:?}, rank {rank}) evicted tx {} (rank {victim_rank})",
                        tx.id,
                        victim.id
                    );
                }
            }
            _ => prop_assert!(false, "admission removed tx {} for {:?}", victim.id, removed.reason),
        }
    }
    Ok(Vec::new())
}

/// Every change of status and every departure is reported, and nothing else: the read table and
/// listeners follow the pool from these reports alone.
fn check_effects(h: &Harness, before: &Snapshot, applied: &Applied) -> Result<(), TestCaseError> {
    let fx = match applied {
        Applied::Admitted { fx, .. } | Applied::Other(Some(fx)) => fx,
        _ => return Ok(()),
    };
    let after = h.snapshot();
    let mut gone: Vec<TxHash> =
        before.status.keys().filter(|hash| !after.status.contains_key(*hash)).copied().collect();
    gone.sort();
    let mut removed: Vec<TxHash> = fx.removed.iter().map(|removed| removed.hash).collect();
    removed.sort();
    prop_assert_eq!(removed, gone, "removals reported");
    // A newcomer counts as Parked until reported Ready.
    let mut changed: Vec<(TxHash, Status)> = after
        .status
        .iter()
        .filter(|(hash, status)| before.status.get(*hash).unwrap_or(&Status::Parked) != *status)
        .map(|(hash, status)| (*hash, *status))
        .collect();
    changed.sort_by_key(|(hash, _)| *hash);
    let mut moved = fx.moved.clone();
    moved.sort_by_key(|(hash, _)| *hash);
    prop_assert_eq!(moved, changed, "status changes reported");
    Ok(())
}

/// No pooled transaction is dead: its nonce is not consumed, and no window or block-number
/// predicate it carries has passed for good.
fn check_no_dead(h: &Harness) -> Result<(), TestCaseError> {
    let env = &h.world.env;
    for tx in h.pooled() {
        if tx.one_time_id.is_none() {
            let next = h.world.account(tx.sender).nonce;
            prop_assert!(tx.nonce >= next, "tx {} pooled with consumed nonce {}", tx.id, tx.nonce);
        }
        prop_assert!(tx.window.last_ms >= env.timestamp_ms, "tx {} pooled past its window", tx.id);
        for predicate in &tx.predicates {
            if predicate.subject() == Subject::Number {
                let (number, value) = (U256::from(env.number), predicate.value());
                let expired = match predicate.op() {
                    Op::Lt => number >= value,
                    Op::Le | Op::Eq => number > value,
                    Op::Gt | Op::Ge | Op::Ne => false,
                };
                prop_assert!(!expired, "tx {} pooled past its block-number predicate", tx.id);
            }
        }
    }
    Ok(())
}

/// A refusal states a fact true at the head.
fn check_refusal(h: &Harness, applied: &Applied) -> Result<(), TestCaseError> {
    let Applied::Admitted { tx, admission: Admission::Refused(refusal), pooled, .. } = applied
    else {
        return Ok(());
    };
    let world = &h.world;
    let held = pooled
        .iter()
        .find(|other| same_lane(tx, other) && lane_position(other) == lane_position(tx));
    let others: Vec<&TestTx> =
        pooled.iter().filter(|other| Some(other.hash()) != held.map(TestTx::hash)).collect();
    match *refusal {
        PoolRefusal::InsufficientFunds { account, balance, cost: wanted } => {
            prop_assert_eq!(balance, world.account(account).balance);
            prop_assert_eq!(wanted, cost(tx, account, &world.env.prices));
            prop_assert!(wanted > balance, "tx {} refused for funds it has", tx.id);
        }
        PoolRefusal::ReplaySlotConsumed { nonce, next_nonce } => {
            prop_assert_eq!(next_nonce, world.account(tx.sender).nonce);
            prop_assert!(nonce < next_nonce && nonce == tx.nonce);
        }
        PoolRefusal::ReplacementUnderpriced { .. } => {
            prop_assert!(held.is_some(), "tx {} refused as a replacement of nothing", tx.id);
        }
        PoolRefusal::AccountFull { account, limit } => {
            prop_assert!(charged(tx).contains(&account));
            let count = others.iter().filter(|other| charged(other).contains(&account)).count();
            prop_assert!(
                count >= limit,
                "tx {} refused at {account}'s cap with {count} txs",
                tx.id
            );
        }
        PoolRefusal::PoolFull { .. } => {
            let budget = tx.facts().budget();
            let limits = config().limits(budget);
            let same: Vec<_> =
                others.iter().map(|other| other.facts()).filter(|f| f.budget() == budget).collect();
            let bytes: usize = same.iter().map(|f| f.size() as usize).sum();
            prop_assert!(
                same.len() + 1 > limits.max_count
                    || bytes + tx.facts().size() as usize > limits.max_bytes,
                "tx {} refused PoolFull with room in its budget",
                tx.id
            );
        }
        PoolRefusal::Expired(_) => {
            let env = &world.env;
            let window = tx.window.last_ms < env.timestamp_ms;
            let number = tx.predicates.iter().any(|predicate| {
                predicate.subject() == Subject::Number && {
                    let (number, value) = (U256::from(env.number), predicate.value());
                    match predicate.op() {
                        Op::Lt => number >= value,
                        Op::Le | Op::Eq => number > value,
                        _ => false,
                    }
                }
            });
            prop_assert!(window || number, "tx {} refused as expired", tx.id);
        }
        PoolRefusal::OtherPredicates => {
            prop_assert!(false, "fresh tx {} refused for predicates", tx.id)
        }
    }
    Ok(())
}

fn check_round_trip(applied: &Applied) -> Result<(), TestCaseError> {
    match applied {
        Applied::RoundTrip { before, after, clean: true, .. } => {
            prop_assert_eq!(&after.status, &before.status, "statuses after extend and rewind");
            prop_assert_eq!(&after.ready, &before.ready, "Ready order after extend and rewind");
        }
        Applied::RoundTrip { before, after, restorable: true, .. } => {
            prop_assert_eq!(
                &after.status,
                &before.status,
                "statuses after extend, rewind and admitting the block's transactions again"
            );
        }
        _ => {}
    }
    Ok(())
}

fn run(balances: [usize; 4], actions: &[Action]) -> Result<(), TestCaseError> {
    let mut h = Harness::new(balances);
    let mut replays = 0;
    for (step, action) in actions.iter().enumerate() {
        let before = h.snapshot();
        let applied = h.apply(action);
        h.pool.audit().map_err(|error| TestCaseError::fail(error.to_string()))?;
        check_effects(&h, &before, &applied)?;
        check_refusal(&h, &applied)?;
        check_no_dead(&h)?;
        check_round_trip(&applied)?;
        let probes = check_admission(&h, &applied)?;
        check_executable(&h)?;
        check_order(&h)?;
        check_no_stranding(&h)?;
        check_limits(&h)?;
        for probe in probes {
            if replays == 3 {
                break;
            }
            replays += 1;
            // The refused admission changed nothing: replay up to it and offer the probe there.
            let mut replay = Harness::new(balances);
            for action in &actions[..step] {
                replay.apply(action);
            }
            let (answer, _) = replay.pool.admit(replay.world.check(&probe.tx));
            prop_assert_ne!(
                answer,
                Admission::Held,
                "probe {} ({}), paying {} per gas, was admitted",
                probe.tx.id,
                probe.why,
                payment(&probe.tx, h.world.env.base_fee_per_gas)
            );
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Random admissions, replacements, blocks, round trips, rewinds, environment changes and
    /// rejections; after each, every contract above holds.
    #[test]
    fn pool_keeps_user_facing_contracts(
        balances in initial_balances(),
        actions in prop::collection::vec(action(), 1..60),
    ) {
        run(balances, &actions)?;
    }
}

// ---------------------------------------------------------------------------------------------
// Order independence.
// ---------------------------------------------------------------------------------------------

/// Admits `txs` in order into a fresh pool whose accounts can pay for everything, then offers
/// every transaction not pooled again, as its sender would after a refusal or an eviction, until
/// nothing changes. Returns the pooled and the Ready transaction ids.
fn admit_all(txs: &[TestTx]) -> (BTreeSet<u64>, BTreeSet<u64>) {
    let mut h = Harness::new([4; 4]);
    for tx in txs {
        h.admit(tx.clone());
    }
    for _ in 0..txs.len() {
        let mut changed = false;
        for tx in txs {
            if h.pool.get(&tx.hash()).is_none() {
                changed |= h.pool.admit(h.world.check(tx)).0 == Admission::Held;
            }
        }
        if !changed {
            break;
        }
    }
    let pooled = h.pooled().iter().map(|tx| tx.id).collect();
    let ready = h.pool.ready().map(|ranked| ranked.tx.id).collect();
    (pooled, ready)
}

/// Up to three transactions per sender, nonces from 0 without a gap, with distinct payments so no
/// tie needs arrival order. Gaps would trip the own-lane shield already found
/// (`gap_filler_is_not_refused_while_its_parked_successor_makes_room_for_others`).
fn slot_set() -> impl Strategy<Value = Vec<TestTx>> {
    prop::collection::vec(prop::collection::vec((1..400u32, 50..300u32), 0..4), 4).prop_map(
        |lanes| {
            let base_fee = u128::from(World::new().env.base_fee_per_gas);
            let mut txs = Vec::new();
            for (sender, lane) in lanes.into_iter().enumerate() {
                for (nonce, (fee, size)) in lane.into_iter().enumerate() {
                    let id = txs.len() as u64;
                    let mut tx = TestTx::new(id, ADDRESSES[sender], nonce as u64);
                    // Distinct payments: the priority fee modulo 16 is the id, and ids stay below
                    // 12 (four senders, three transactions each).
                    tx.max_priority_fee_per_gas = u128::from(fee) * 16 + u128::from(id);
                    tx.max_fee_per_gas = base_fee + tx.max_priority_fee_per_gas;
                    tx.size = size;
                    txs.push(tx);
                }
            }
            txs
        },
    )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Admitting the same transactions in two orders at one head, with every sender retrying what
    /// is not pooled, ends with the same Ready set, when funding never binds, no two payments tie
    /// and neither pool is left holding a Parked transaction.
    #[test]
    fn ready_set_does_not_depend_on_arrival_order(
        (first, second) in slot_set().prop_flat_map(|txs| (Just(txs.clone()), Just(txs).prop_shuffle())),
    ) {
        let (pooled_a, ready_a) = admit_all(&first);
        let (pooled_b, ready_b) = admit_all(&second);
        // A Parked transaction left in either pool is the own-lane shield already found.
        if pooled_a != ready_a || pooled_b != ready_b {
            return Ok(());
        }
        prop_assert_eq!(ready_a, ready_b, "Ready sets differ; pooled {:?} vs {:?}", pooled_a, pooled_b);
    }
}

// ---------------------------------------------------------------------------------------------
// Regressions for the bugs the properties found. Each fails on the current code.
// ---------------------------------------------------------------------------------------------

const SPONSOR: Address = Address::repeat_byte(0xa0);
const ALICE: Address = Address::repeat_byte(0xa1);
const BOB: Address = Address::repeat_byte(0xb0);
const CAROL: Address = Address::repeat_byte(0xc0);
const DAVE: Address = Address::repeat_byte(0xd0);

/// A world where each of `accounts` holds `balance` wei, and an empty pool at its head.
fn funded(config: Config, accounts: &[Address], balance: u64) -> (World, Pool<TestTx>) {
    let mut world = World::new();
    for account in accounts {
        world
            .accounts
            .insert(*account, AccountState { balance: U256::from(balance), ..Default::default() });
    }
    let pool = Pool::new(config, world.head, world.env);
    (world, pool)
}

/// A transfer paying `priority` wei per gas over a base fee of 10.
const fn paying(id: u64, sender: Address, nonce: u64, priority: u128) -> TestTx {
    let mut tx = TestTx::new(id, sender, nonce);
    tx.max_priority_fee_per_gas = priority;
    tx
}

/// The sponsor's own pooled transfer costs 2.1M wei (21,000 gas at 100 wei). A block drains the
/// sponsor's balance to 1M, so that transfer cannot run at this balance even alone, and admission
/// would refuse it today. Bob then submits a transfer the sponsor pays, costing 420k wei, which
/// the sponsor's 1M covers. Today Bob's transfer waits on funds: the unaffordable charge stays
/// first in the sponsor's funding walk and holds the balance for as long as it is pooled, which no
/// rule bounds. Bob's transfer should be Ready, since the only charge ahead of it cannot run.
#[test]
fn unaffordable_parked_charge_does_not_freeze_payer() {
    let (mut world, mut pool) = funded(Config::default(), &[SPONSOR], 3_000_000);
    let own = TestTx::new(0, SPONSOR, 0);
    assert_eq!(pool.admit(world.check(&own)).0, Admission::Held);
    let drained = AccountState { balance: U256::from(1_000_000u64), ..world.account(SPONSOR) };
    let block = world.extend(Edits { accounts: vec![(SPONSOR, drained)], ..Default::default() });
    pool.extend(&block, world.env);
    assert_eq!(pool.get(&own.hash()).unwrap().status, Status::Parked);

    let mut sponsored = TestTx::new(1, BOB, 0);
    sponsored.max_fee_per_gas = 20;
    sponsored.payer = Some(SPONSOR);
    assert_eq!(pool.admit(world.check(&sponsored)).0, Admission::Held);
    assert_eq!(
        pool.get(&sponsored.hash()).unwrap().status,
        Status::Ready,
        "Bob's 420k sponsored transfer waits on the sponsor's 1M balance, held by the sponsor's own \
         2.1M transfer that cannot run"
    );
}

/// The regular budget holds three transactions: Alice's nonce 1, Parked behind her missing
/// nonce 0, and Ready transfers from Bob and Carol paying 5 wei per gas. Alice's nonce 0 arrives
/// paying 2 wei per gas: it could run next, and needs one slot. Today eviction passes over Alice's
/// own Parked nonce 1 and stops at Carol's Ready transfer, so Alice is refused `PoolFull`; Dave
/// then sends a transfer paying 1 wei per gas, which evicts Alice's nonce 1 and is held. A
/// transaction that could run next should not be refused the room a lower-paying newcomer gets in
/// the same state: Alice's nonce 0 should be held, evicting a Parked transaction.
#[test]
fn gap_filler_is_not_refused_while_its_parked_successor_makes_room_for_others() {
    let mut config = Config::default();
    config.regular.max_count = 3;
    let (world, _) = funded(config, &[ALICE, BOB, CAROL, DAVE], 1_000_000_000);
    // The same full budget, built once per newcomer.
    let full = || {
        let mut pool = Pool::new(config, world.head, world.env);
        for tx in [paying(0, ALICE, 1, 5), paying(1, BOB, 0, 5), paying(2, CAROL, 0, 5)] {
            assert_eq!(pool.admit(world.check(&tx)).0, Admission::Held, "setup: tx {} held", tx.id);
        }
        pool
    };

    let cheaper = paying(4, DAVE, 0, 1);
    assert_eq!(
        full().admit(world.check(&cheaper)).0,
        Admission::Held,
        "setup: in this state, Dave's transfer paying 1 per gas gets room by evicting Alice's \
         Parked nonce 1"
    );

    let gap_filler = paying(3, ALICE, 0, 2);
    assert_eq!(
        full().admit(world.check(&gap_filler)).0,
        Admission::Held,
        "Alice's nonce 0 paying 2 per gas is refused room that Dave's transfer paying 1 per gas \
         gets in the same state"
    );
}

/// Alice sends a transfer the sponsor pays (420k wei of fees), with a coinbase tip Alice pays
/// herself. A block then drains Alice's balance, so her transfer waits on funds: Alice cannot pay
/// her own tip. Bob then sends a transfer the sponsor pays, costing 630k wei, which the sponsor's
/// 1M covers alone. Today Bob's transfer waits on funds too: Alice's transfer cannot run, yet its
/// 420k charge still counts against the sponsor ahead of Bob's. Bob's transfer should be Ready.
#[test]
fn sponsee_short_on_its_own_balance_does_not_freeze_payer() {
    let (mut world, mut pool) = funded(Config::default(), &[SPONSOR, ALICE], 1_000_000);
    let mut alice = TestTx::new(0, ALICE, 0);
    alice.max_fee_per_gas = 20;
    alice.payer = Some(SPONSOR);
    alice.coinbase_tip = U256::from(1_000u64);
    assert_eq!(pool.admit(world.check(&alice)).0, Admission::Held, "setup: Alice's tx held");
    let drained = AccountState { balance: U256::ZERO, ..world.account(ALICE) };
    let block = world.extend(Edits { accounts: vec![(ALICE, drained)], ..Default::default() });
    pool.extend(&block, world.env);
    let info = pool.get(&alice.hash()).expect("setup: Alice's tx still pooled");
    assert!(info.waits.contains(base_mempool::Wait::Funds), "setup: Alice's tx waits on funds");

    let mut bob = TestTx::new(1, BOB, 0);
    bob.max_fee_per_gas = 30;
    bob.payer = Some(SPONSOR);
    assert_eq!(pool.admit(world.check(&bob)).0, Admission::Held, "setup: Bob's tx held");
    assert_eq!(
        pool.get(&bob.hash()).unwrap().status,
        Status::Ready,
        "Bob's 630k sponsored transfer waits on the sponsor's 1M balance, held by Alice's 420k \
         sponsored transfer that cannot run because Alice cannot pay her own tip"
    );
}
