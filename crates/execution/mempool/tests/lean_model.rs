//! Differential test: the pool against the Lean model in `lean/mempool`, on random inputs.
//!
//! The Lean model is the one its proofs are about: a naive recomputation of every derived value.
//! It runs as a process that reads one JSON input per line and answers each with everything it
//! derived. This test drives the pool and that process through the same inputs and compares
//! every answer and the full state after each input.
//!
//! It is ignored by default because it needs the model built: run `lean/mempool/check.sh`, or
//! build it with `lake build` and set `MEMPOOL_LEAN_MODEL` to `.lake/build/bin/mempool-model`.
//!
//! The inputs cover the model's scope: predicates on balances, nonces, storage slots (whole
//! words, flag bits and byte fields) and block number, predicates that always hold, nonce channels whose
//! words stay below `2^64`, and pool resyncs. After each input the pool also audits its own indexes.
//! Some transactions reach the edges of the values the model covers ([`Boundary`]): fees around
//! the rank clamp, funded by a balance far above them, a gas limit of one and a nonce one below
//! the largest. `U256` and `u64` saturation is outside the model.
//!
//! The wake index is also rebuilt from the effects alone: each input's `Effects::wake` changes
//! applied to the index before it must give the pool's full index after it, as the read table
//! relies on.
//!
//! A second test checks the conditions a change of one value flips, `Thresholds::flips`, against
//! the model's definition, on fields at the edges of the word and values at the edges of fields.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, TxHash, U256};
use base_mempool::{
    AccountState, Admission, Budget, BudgetLimits, CONDITION_BYTES, CodeHash, Condition,
    ConditionSource, Config, Effects, Env, Field, Key, LaneKey, Op, Pool, PoolRefusal, Predicate,
    Prices, Ratio, Removal, Status, StorageSlot, Subject, Terms, Test, Thresholds, Unmet, Wait,
    Wakeable, Window,
};
use common::{Edits, TestTx, World};
use proptest::prelude::*;
use serde_json::{Value, json};

mod common;

const ADDRESSES: [Address; 4] = [
    Address::repeat_byte(0xa1),
    Address::repeat_byte(0xb2),
    Address::repeat_byte(0xc3),
    Address::repeat_byte(0xd4),
];
const CONTRACT: Address = Address::repeat_byte(0xee);
/// Index of a balance a block can set beyond [`BALANCES`]: far above every fee, so a transaction
/// at the rank clamp can be paid for.
const WHALE: usize = BALANCES.len();
const BALANCES: [u64; 5] = [0, 1_000_000, 3_000_000, 10_000_000, 1_000_000_000_000];
/// The rank clamp, `MAX_RANK_TERM` in the pool and `rankLimit` in the model.
const RANK_LIMIT: u128 = 1 << 120;
const HASH_BASE: u64 = 1 << 32;
/// Senders with nonce channels, each with `CHANNELS` channels.
const CHANNEL_SENDERS: usize = 2;
const CHANNELS: usize = 2;
/// Storage slots of `CONTRACT` in play: two for predicates only, then the channels' slots.
/// Blocks write only the first two: a channel's word moves only forward, with its lane.
const SLOTS: u64 = 2 + (CHANNEL_SENDERS * CHANNELS) as u64;

/// The Lean model, as a child process answering one line per input.
struct Lean {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Lean {
    fn spawn() -> Self {
        let path = std::env::var("MEMPOOL_LEAN_MODEL")
            .expect("MEMPOOL_LEAN_MODEL must name the built model (lean/mempool/check.sh sets it)");
        let mut child = Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the Lean model");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout }
    }

    fn send(&mut self, input: &Value) -> Value {
        writeln!(self.stdin, "{input}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("model answered {line:?}"))
    }
}

impl Drop for Lean {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hash_id(hash: TxHash) -> u64 {
    (U256::from_be_bytes(hash.0) - U256::from(HASH_BASE)).to::<u64>()
}

fn address_index(address: Address) -> u64 {
    ADDRESSES.iter().position(|a| *a == address).expect("a test address") as u64
}

fn storage_slot(index: u64) -> StorageSlot {
    StorageSlot { address: CONTRACT, slot: U256::from(index) }
}

/// The storage slot of channel `channel` of sender `sender`. Each belongs to one sender.
fn channel_slot(sender: usize, channel: usize) -> StorageSlot {
    storage_slot((2 + sender * CHANNELS + channel) as u64)
}

const fn one_time_id(index: u8) -> B256 {
    B256::repeat_byte(index + 1)
}

fn subject(index: usize) -> Subject {
    match index {
        0..4 => Subject::Balance(ADDRESSES[index]),
        4..8 => Subject::Nonce(ADDRESSES[index - 4]),
        8 => Subject::Storage(storage_slot(0), Field::FULL),
        9 => Subject::Storage(storage_slot(0), Field::new(8, 8).unwrap()),
        10 => Subject::Storage(storage_slot(0), Field::new(0, 8).unwrap()),
        11 => Subject::Storage(storage_slot(1), Field::FULL),
        12 => Subject::Storage(storage_slot(1), Field::new(0, 8).unwrap()),
        13 => Subject::Number,
        _ => Subject::Storage(storage_slot(2 + (index - 14) as u64 % (SLOTS - 2)), Field::FULL),
    }
}

fn scale(subject: Subject, value: u64) -> U256 {
    match subject {
        Subject::Balance(_) => U256::from(BALANCES[value as usize % BALANCES.len()]),
        _ => U256::from(value),
    }
}

fn key_json(subject: Subject) -> (&'static str, u64) {
    match subject {
        Subject::Balance(address) => ("balance", address_index(address)),
        Subject::Nonce(address) => ("nonce", address_index(address)),
        Subject::Storage(slot, _) => ("storage", slot.slot.to::<u64>()),
        Subject::Number => ("number", 0),
    }
}

/// The offset and width of a field, in bits.
fn field_bits(field: Field) -> (u32, u32) {
    let mask = field.mask();
    (mask.trailing_zeros() as u32, mask.count_ones() as u32)
}

fn key_str(key: Key) -> String {
    match key {
        Key::Balance(address) => format!("balance:{}", address_index(address)),
        Key::Nonce(address) => format!("nonce:{}", address_index(address)),
        Key::Storage(slot) => format!("storage:{}", slot.slot),
        Key::Timestamp => "timestamp".into(),
        Key::Number => "number".into(),
        Key::BaseFeePerGas => "base_fee_per_gas".into(),
    }
}

fn test_str(test: Test) -> String {
    match test {
        Test::Below(t) => format!("below:{t}"),
        Test::NotBelow(t) => format!("not_below:{t}"),
        Test::Equal(v) => format!("equal:{v}"),
        Test::NotEqual(v) => format!("not_equal:{v}"),
    }
}

const fn op_str(op: Op) -> &'static str {
    match op {
        Op::Lt => "lt",
        Op::Le => "le",
        Op::Eq => "eq",
        Op::Ne => "ne",
        Op::Gt => "gt",
        Op::Ge => "ge",
    }
}

fn pool_refusal_str(why: PoolRefusal) -> String {
    match why {
        PoolRefusal::ReplaySlotConsumed { nonce, next_nonce } => {
            format!("replay_slot_consumed:{nonce}:{next_nonce}")
        }
        PoolRefusal::Expired(ConditionSource::MaxFee) => {
            panic!("the max fee condition never expires")
        }
        PoolRefusal::Expired(ConditionSource::Window) => "expired:window".into(),
        PoolRefusal::Expired(ConditionSource::Predicate(index)) => {
            format!("expired:predicate:{index}")
        }
        PoolRefusal::AccountFull { account, limit } => {
            format!("account_full:{}:{limit}", address_index(account))
        }
        PoolRefusal::PoolFull { min_coinbase_payment_per_gas: Some(payment) } => {
            format!("pool_full:{payment}")
        }
        PoolRefusal::PoolFull { min_coinbase_payment_per_gas: None } => "pool_full".into(),
        PoolRefusal::ReplacementUnderpriced {
            min_max_fee_per_gas,
            min_max_priority_fee_per_gas,
        } => {
            format!("replacement_underpriced:{min_max_fee_per_gas}:{min_max_priority_fee_per_gas}")
        }
        PoolRefusal::InsufficientFunds { account, balance, cost } => {
            format!("insufficient_funds:{}:{balance}:{cost}", address_index(account))
        }
        PoolRefusal::OtherPredicates => "other_predicates".into(),
    }
}

fn admission_str(admission: Admission) -> String {
    match admission {
        Admission::Held => "held".into(),
        Admission::Stale => "stale".into(),
        Admission::Refused(why) => format!("refused:pool:{}", pool_refusal_str(why)),
    }
}

const fn removal_str(removal: Removal) -> &'static str {
    match removal {
        Removal::Included => "included",
        Removal::ReplaySlotConsumed => "replay_slot_consumed",
        Removal::Expired => "expired",
        Removal::Replaced => "replaced",
        Removal::Evicted => "evicted",
        Removal::Rejected => "rejected",
        Removal::Discarded => "discarded",
        Removal::Recheck => "recheck",
        Removal::Resync => "resync",
    }
}

fn env_json(env: &Env) -> Value {
    json!({
        "number": env.number,
        "timestamp": env.timestamp_ms,
        "base_fee_per_gas": env.base_fee_per_gas,
        "l1_num": env.prices.l1.num.to::<u64>(),
        "l1_den": env.prices.l1.den.get(),
        "op_num": env.prices.operator.num.to::<u64>(),
        "op_den": env.prices.operator.den.get(),
        "op_const": env.prices.operator_constant.to::<u64>(),
        "rules": env.rules,
    })
}

fn world_json(world: &World) -> Value {
    let accounts: Vec<Value> = ADDRESSES
        .iter()
        .enumerate()
        .map(|(index, address)| {
            let state = world.account(*address);
            let code = if state.code_hash.has_code() { state.code_hash.get()[0] } else { 0 };
            json!([index, state.balance.to_string(), state.nonce, code])
        })
        .collect();
    let storage: Vec<Value> = (0..SLOTS)
        .map(|index| json!([index, world.value(Key::Storage(storage_slot(index))).to::<u64>()]))
        .collect();
    json!({ "accounts": accounts, "storage": storage, "env": env_json(&world.env) })
}

fn tx_json(tx: &TestTx) -> Value {
    let predicates: Vec<Value> = tx
        .predicates
        .iter()
        .map(|predicate| {
            let (key, arg) = key_json(predicate.subject());
            let value = predicate.value().to::<u64>();
            let (offset, width) = field_bits(predicate.subject().field());
            json!({
                "key": key,
                "arg": arg,
                "offset": offset,
                "width": width,
                "op": op_str(predicate.op()),
                "value": value,
            })
        })
        .collect();
    json!({
        "hash": tx.id,
        "sender": address_index(tx.sender),
        "payer": tx.payer.map(address_index),
        "nonce": tx.nonce,
        "one_time_id": tx.one_time_id.map(|id| u64::from(id[0]) - 1),
        "channel": tx.channel.map(|slot| slot.slot.to::<u64>()),
        "max_fee_per_gas": tx.max_fee_per_gas.to_string(),
        "max_priority_fee_per_gas": tx.max_priority_fee_per_gas.to_string(),
        "gas": tx.gas,
        "value": tx.value.to_string(),
        "coinbase_tip": tx.coinbase_tip.to_string(),
        "size": tx.size,
        "l1": tx.l1_units,
        "first": tx.window.first_ms,
        "last": tx.window.ends().then_some(tx.window.last_ms),
        "predicates": predicates,
    })
}

#[derive(Debug, Clone)]
struct AdmitSpec {
    sender: usize,
    payer: Option<usize>,
    nonce: u64,
    channel: Option<usize>,
    one_time_id: Option<u8>,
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
    boundary: Option<Boundary>,
}

/// A value at the edge of what the model covers, set on a transaction.
#[derive(Debug, Clone, Copy)]
enum Boundary {
    /// A max fee, with the max priority fee at most it.
    MaxFee(u128),
    /// A max priority fee, with the max fee raised to it.
    MaxPriorityFee(u128),
    /// A coinbase tip.
    CoinbaseTip(u128),
    /// A gas limit of one, so the coinbase tip per gas is the whole tip.
    GasOne,
    /// A nonce one below the largest, far ahead of its lane.
    FarNonce,
}

#[derive(Debug, Clone)]
struct BlockSpec {
    balances: Vec<(usize, usize)>,
    bumps: Vec<(usize, u64)>,
    include: bool,
    /// Writes to storage slots read by predicates: (slot, low byte, second byte).
    storage: Vec<(u64, u64, u64)>,
    /// Channels moved forward: (sender, channel, by).
    channels: Vec<(usize, usize, u64)>,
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
    Again {
        pick: usize,
        stale: bool,
        predicates_of: Option<usize>,
    },
    Reject {
        pick: usize,
    },
    /// A replacement of a pooled transaction: same replay slot, fees raised enough.
    Bump {
        pick: usize,
    },
    /// Drop every transaction and start again at the head.
    Resync,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![Just(Op::Lt), Just(Op::Le), Just(Op::Eq), Just(Op::Ne), Just(Op::Gt), Just(Op::Ge)]
}

/// A predicate that always holds, which the pool stores and charges as one condition: `>= 0` on
/// any subject, or on a byte field (subjects 9, 10 and 12) `<= 255`, `< 256` or `!= 256`.
fn always_true() -> impl Strategy<Value = (usize, Op, u64)> {
    prop_oneof![
        (0..19usize).prop_map(|index| (index, Op::Ge, 0)),
        (
            prop_oneof![Just(9usize), Just(10), Just(12)],
            prop_oneof![Just((Op::Le, 255u64)), Just((Op::Lt, 256)), Just((Op::Ne, 256))],
        )
            .prop_map(|(index, (op, value))| (index, op, value)),
    ]
}

/// Fees around and above the rank clamp, where the pool's terms stop growing.
fn boundary() -> impl Strategy<Value = Boundary> {
    let fee = prop::sample::select(vec![RANK_LIMIT - 1, RANK_LIMIT, RANK_LIMIT + 1, u128::MAX]);
    prop_oneof![
        fee.clone().prop_map(Boundary::MaxFee),
        fee.clone().prop_map(Boundary::MaxPriorityFee),
        fee.prop_map(Boundary::CoinbaseTip),
        Just(Boundary::GasOne),
        Just(Boundary::FarNonce),
    ]
}

fn admit_spec() -> impl Strategy<Value = AdmitSpec> {
    (
        (
            0..4usize,
            prop::option::weighted(0.2, 0..4usize),
            prop_oneof![4 => 0..5u64, 1 => 5..11u64],
        ),
        (
            prop::option::weighted(0.1, 0..3u8),
            prop::option::weighted(0.15, (0..3u64, prop::option::of(0..4u64))),
            prop::option::weighted(0.4, 0..CHANNELS),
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
                prop_oneof![3 => (0..19usize, op(), 0..6u64), 1 => always_true()],
                1..4,
            ),
        ],
        prop::bool::weighted(0.05),
        prop::option::weighted(0.15, boundary()),
    )
        .prop_map(
            |(
                (sender, payer, nonce),
                (one_time_id, window, channel),
                (max_fee_per_gas, max_priority_fee_per_gas, gas, value, coinbase_tip),
                (size, l1),
                predicates,
                stale,
                boundary,
            )| AdmitSpec {
                sender,
                payer,
                nonce,
                channel,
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
                boundary,
            },
        )
}

fn block_spec() -> impl Strategy<Value = BlockSpec> {
    (
        prop::collection::vec(
            (0..4usize, prop_oneof![2 => 0..3usize, 6 => 3..5usize, 1 => Just(WHALE)]),
            0..3,
        ),
        prop::collection::vec((0..4usize, 1..3u64), 0..3),
        any::<bool>(),
        prop::collection::vec((0..2u64, 0..6u64, 0..3u64), 0..3),
        prop::collection::vec((0..CHANNEL_SENDERS, 0..CHANNELS, 1..3u64), 0..3),
        prop::option::weighted(0.1, 0..4usize),
        prop::sample::select(vec![5u64, 10, 20, 40]),
        prop::collection::vec(0..3u8, 0..2),
    )
        .prop_map(
            |(
                balances,
                bumps,
                include,
                storage,
                channels,
                code,
                base_fee_per_gas,
                one_time_ids,
            )| {
                BlockSpec {
                    balances,
                    bumps,
                    include,
                    storage,
                    channels,
                    code,
                    base_fee_per_gas,
                    one_time_ids,
                }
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
        2 => (any::<usize>(), prop::bool::weighted(0.1), prop::option::weighted(0.3, any::<usize>()))
            .prop_map(|(pick, stale, predicates_of)| Action::Again { pick, stale, predicates_of }),
        1 => any::<usize>().prop_map(|pick| Action::Reject { pick }),
        1 => any::<usize>().prop_map(|pick| Action::Bump { pick }),
        1 => Just(Action::Resync),
    ]
}

/// A well-formed transaction from `spec`: no account named twice, no predicate that never
/// holds, a window that ends for a one-time id, and a channel only for a sender that has some.
fn test_tx(id: u64, spec: &AdmitSpec, world: &World) -> TestTx {
    let sender = ADDRESSES[spec.sender];
    let mut tx =
        TestTx::new(id, sender, (world.account(sender).nonce + spec.nonce).saturating_sub(1));
    tx.one_time_id = spec.one_time_id.map(one_time_id);
    tx.channel = spec
        .channel
        .filter(|_| spec.sender < CHANNEL_SENDERS && tx.one_time_id.is_none())
        .map(|channel| channel_slot(spec.sender, channel));
    if let Some(slot) = tx.channel {
        let next_nonce = world.value(Key::Storage(slot)).to::<u64>();
        tx.nonce = (next_nonce + spec.nonce).saturating_sub(1);
    }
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
    match spec.boundary {
        Some(Boundary::MaxFee(fee)) => {
            tx.max_fee_per_gas = fee;
            tx.max_priority_fee_per_gas = tx.max_priority_fee_per_gas.min(fee);
        }
        Some(Boundary::MaxPriorityFee(max_priority_fee)) => {
            tx.max_priority_fee_per_gas = max_priority_fee;
            tx.max_fee_per_gas = tx.max_fee_per_gas.max(max_priority_fee);
        }
        Some(Boundary::CoinbaseTip(coinbase_tip)) => tx.coinbase_tip = U256::from(coinbase_tip),
        Some(Boundary::GasOne) => tx.gas = 1,
        Some(Boundary::FarNonce) if tx.one_time_id.is_none() => tx.nonce = u64::MAX - 1,
        _ => {}
    }
    tx.predicates = spec
        .predicates
        .iter()
        .map(|(index, op, value)| {
            let subject = subject(*index);
            Predicate::new(subject, *op, scale(subject, *value))
        })
        // Values stay below every field's max but in the always true predicates, so only `< 0`
        // never holds.
        .filter(|predicate| !(predicate.op() == Op::Lt && predicate.value().is_zero()))
        .collect();
    tx
}

/// Limits small enough for random inputs to fill the budgets, reach the account cap with long
/// lanes, and end the eviction scan early.
fn config_strategy() -> impl Strategy<Value = Config> {
    (3..9usize, 300..1_500usize, 2..6usize, 1..6usize, 1..11usize, 1..5usize).prop_map(
        |(count, bytes, validity_count, validity_predicates, account, scan)| Config {
            regular: BudgetLimits { max_count: count, max_bytes: bytes },
            validity: BudgetLimits {
                max_count: validity_count,
                max_bytes: 300 + validity_predicates * CONDITION_BYTES as usize,
            },
            max_account_txs: account.try_into().unwrap(),
            replacement_bump_percent: 10,
            max_eviction_scan: scan,
        },
    )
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

fn config_json(config: &Config) -> Value {
    json!({
        "reg_count": config.regular.max_count,
        "reg_bytes": config.regular.max_bytes,
        "val_count": config.validity.max_count,
        "val_bytes": config.validity.max_bytes,
        "max_account": config.max_account_txs.get(),
        "bump": config.replacement_bump_percent,
        "max_scan": config.max_eviction_scan,
    })
}

/// The block edits `spec` describes, given the pooled transactions.
fn edits(spec: &BlockSpec, world: &World, pooled: &[&TestTx]) -> Edits {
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
        let balance =
            if *balance == WHALE { U256::from(1) << 200 } else { U256::from(BALANCES[*balance]) };
        edits.accounts.push((address, AccountState { balance, ..state(&edits, address) }));
    }
    // A sender or channel named twice moves on from where the edits before left it, so the block
    // includes each transaction once and its nonces match what it included.
    for (address, by) in &spec.bumps {
        let sender = ADDRESSES[*address];
        let before = state(&edits, sender).nonce;
        let next_nonce = before + by;
        edits.accounts.push((sender, AccountState { nonce: next_nonce, ..state(&edits, sender) }));
        if spec.include {
            edits.txs.extend(
                pooled
                    .iter()
                    .filter(|tx| {
                        tx.one_time_id.is_none()
                            && tx.channel.is_none()
                            && tx.sender == sender
                            && (before..next_nonce).contains(&tx.nonce)
                    })
                    .map(|tx| tx.hash()),
            );
        }
    }
    for (index, low, high) in &spec.storage {
        edits.storage.push((storage_slot(*index), U256::from(low + (high << 8))));
    }
    for (sender, channel, by) in &spec.channels {
        let slot = channel_slot(*sender, *channel);
        let before = edits
            .storage
            .iter()
            .rev()
            .find(|(written, _)| *written == slot)
            .map_or_else(|| world.value(Key::Storage(slot)), |(_, value)| *value)
            .to::<u64>();
        let next_nonce = before + by;
        edits.storage.push((slot, U256::from(next_nonce)));
        if spec.include {
            edits.txs.extend(
                pooled
                    .iter()
                    .filter(|tx| {
                        tx.one_time_id.is_none()
                            && tx.channel == Some(slot)
                            && (before..next_nonce).contains(&tx.nonce)
                    })
                    .map(|tx| tx.hash()),
            );
        }
    }
    if let Some(address) = spec.code {
        let address = ADDRESSES[address];
        let after = AccountState {
            code_hash: CodeHash::new(B256::repeat_byte(9)),
            ..state(&edits, address)
        };
        edits.accounts.push((address, after));
    }
    edits.one_time_ids = spec.one_time_ids.iter().map(|index| one_time_id(*index)).collect();
    if spec.include {
        edits.txs.extend(
            pooled
                .iter()
                .filter(|tx| tx.one_time_id.is_some_and(|id| edits.one_time_ids.contains(&id)))
                .map(|tx| tx.hash()),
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

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

fn u(value: &Value) -> u64 {
    value.as_u64().unwrap_or_else(|| panic!("not a u64: {value}"))
}

/// Statuses from a model answer: id to Ready.
fn statuses(answer: &Value) -> BTreeMap<u64, bool> {
    answer["txs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| (u(&entry[0]), entry[1].as_bool().unwrap()))
        .collect()
}

fn waits_bits(waits: base_mempool::Waits) -> u64 {
    [(Wait::BelowBaseFee, 1), (Wait::Funds, 2), (Wait::Condition, 4)]
        .into_iter()
        .filter(|(wait, _)| waits.contains(*wait))
        .map(|(_, bit)| bit)
        .sum()
}

/// Compares the pool after one input with the model's answer to it.
fn compare(
    pool: &Pool<TestTx>,
    fx: &Effects<TestTx>,
    admission: Option<Admission>,
    answer: &Value,
    before: &BTreeMap<u64, bool>,
) -> Result<(), TestCaseError> {
    let expected = answer["admission"].as_str().map(str::to_string);
    prop_assert_eq!(admission.map(admission_str), expected, "admission");

    let removed: Vec<(u64, String)> = sorted(
        fx.removed.iter().map(|r| (hash_id(r.hash), removal_str(r.reason).to_string())).collect(),
    );
    let expected: Vec<(u64, String)> = sorted(
        answer["removed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (u(&r[0]), r[1].as_str().unwrap().to_string()))
            .collect(),
    );
    prop_assert_eq!(removed, expected, "removed");
    prop_assert!(fx.alerts.is_empty(), "alerts: {:?}", fx.alerts);

    let txs = answer["txs"].as_array().unwrap();
    prop_assert_eq!(pool.len(), txs.len(), "pool size");
    for entry in txs {
        let id = u(&entry[0]);
        let hash = common::tx_hash(id);
        let info = pool.get(&hash);
        prop_assert!(info.is_some(), "tx {} missing from the pool", id);
        let info = info.unwrap();
        prop_assert_eq!(
            info.status == Status::Ready,
            entry[1].as_bool().unwrap(),
            "status of {}",
            id
        );
        prop_assert_eq!(waits_bits(info.waits), u(&entry[2]), "waits of {}", id);
    }

    let ready: Vec<(u64, i128, u64, u64)> = pool
        .ready()
        .map(|r| (hash_id(r.hash), r.standing.rank, r.standing.arrival.0, r.standing.nonce.0))
        .collect();
    let expected: Vec<(u64, i128, u64, u64)> = answer["ready"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (u(&r[0]), r[1].as_str().unwrap().parse().unwrap(), u(&r[2]), u(&r[3])))
        .collect();
    prop_assert_eq!(pool.ready_len(), expected.len(), "ready count");
    prop_assert_eq!(ready, expected, "ready list");

    let wake: Vec<(u64, String, String, String)> = sorted(
        pool.wakeable()
            .map(|w| {
                let (offset, width) = field_bits(w.waits_on.field);
                let field = format!("{offset}:{width}");
                (hash_id(w.hash), key_str(w.waits_on.key), field, test_str(w.waits_on.test))
            })
            .collect(),
    );
    let expected: Vec<(u64, String, String, String)> = sorted(
        answer["wake"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| {
                let text = |index: usize| w[index].as_str().unwrap().to_string();
                (u(&w[0]), text(1), text(2), text(3))
            })
            .collect(),
    );
    prop_assert_eq!(wake, expected, "wake index");

    for (budget, index) in [(Budget::Regular, 0), (Budget::Validity, 1)] {
        let usage = pool.usage(budget);
        let expected = &answer["usage"][index];
        prop_assert_eq!(
            (usage.count as u64, usage.bytes as u64),
            (u(&expected[0]), u(&expected[1])),
            "usage of {:?}",
            budget
        );
    }

    // A new transaction is listed only once Ready. Until then it counts as Parked.
    let after = statuses(answer);
    let expected: Vec<(u64, bool)> = after
        .iter()
        .filter(|(id, ready)| before.get(*id).copied().unwrap_or(false) != **ready)
        .map(|(id, ready)| (*id, *ready))
        .collect();
    let moved: Vec<(u64, bool)> = sorted(
        fx.moved.iter().map(|(hash, status)| (hash_id(*hash), *status == Status::Ready)).collect(),
    );
    prop_assert_eq!(moved, expected, "moved");
    Ok(())
}

/// What a wake record says of its transaction: its terms, nonce, lane, the condition it waits on
/// and its unmet conditions.
type WakeRecord = (Terms, u64, LaneKey, Condition, Unmet);

const fn wake_record(wakeable: &Wakeable<TestTx>) -> WakeRecord {
    (wakeable.terms, wakeable.nonce, wakeable.lane, wakeable.waits_on, wakeable.unmet)
}

/// Applies an input's wake changes to `shadow`, then checks it is the pool's full wake index.
fn follow_wakes(
    shadow: &mut BTreeMap<TxHash, WakeRecord>,
    fx: &Effects<TestTx>,
    pool: &Pool<TestTx>,
) -> Result<(), TestCaseError> {
    for (hash, record) in &fx.wake {
        match record {
            Some(record) => shadow.insert(*hash, wake_record(record)),
            None => shadow.remove(hash),
        };
    }
    let full: BTreeMap<TxHash, WakeRecord> =
        pool.wakeable().map(|wakeable| (wakeable.hash, wake_record(&wakeable))).collect();
    prop_assert_eq!(&*shadow, &full, "wake index from the effects");
    Ok(())
}

/// Runs `actions` on the pool and the model, and returns the pool's admission answers and the
/// final statuses, by id to Ready, on which the pool and the model agree.
fn run(
    config: Config,
    actions: Vec<Action>,
) -> Result<(Vec<Admission>, BTreeMap<u64, bool>), TestCaseError> {
    let mut world = World::new();
    let mut pool = Pool::new(config, world.head, world.env);
    let funded = AccountState { balance: U256::from(10_000_000u64), ..Default::default() };
    let funding = Edits {
        accounts: ADDRESSES.iter().map(|address| (*address, funded)).collect(),
        ..Default::default()
    };
    let block = world.extend(funding);
    let mut shadow = BTreeMap::new();
    let fx = pool.extend(&block, world.env);
    follow_wakes(&mut shadow, &fx, &pool)?;
    pool.audit().map_err(|error| TestCaseError::fail(error.to_string()))?;
    let mut lean = Lean::spawn();
    let mut answer =
        lean.send(&json!({ "config": config_json(&config), "world": world_json(&world) }));
    let mut next_id = 0;
    let mut admissions = Vec::new();
    // Every transaction submitted, by id, to send again.
    let mut history: Vec<TestTx> = Vec::new();

    for action in actions {
        let before = statuses(&answer);
        let pooled: Vec<&TestTx> =
            before.keys().map(|id| history.iter().find(|tx| tx.id == *id).unwrap()).collect();
        let stale_at = BlockNumHash { number: world.head.number, hash: B256::repeat_byte(5) };
        let (input, fx, admission) = match action {
            Action::Admit(spec) => {
                let tx = test_tx(next_id, &spec, &world);
                next_id += 1;
                history.push(tx.clone());
                let checked =
                    if spec.stale { world.check_at(&tx, stale_at) } else { world.check(&tx) };
                let (admission, fx) = pool.admit(checked);
                let input = json!({ "op": "admit", "tx": tx_json(&tx), "stale": spec.stale });
                (input, fx, Some(admission))
            }
            Action::Again { pick, stale, predicates_of } => {
                let Some(mut tx) =
                    (!history.is_empty()).then(|| history[pick % history.len()].clone())
                else {
                    continue;
                };
                match predicates_of {
                    Some(other) => {
                        tx.predicates = history[other % history.len()].predicates.clone();
                    }
                    None => tx.predicates.reverse(),
                }
                let checked = if stale { world.check_at(&tx, stale_at) } else { world.check(&tx) };
                let (admission, fx) = pool.admit(checked);
                let input = json!({ "op": "admit", "tx": tx_json(&tx), "stale": stale });
                (input, fx, Some(admission))
            }
            Action::Block(spec) => {
                let edits = edits(&spec, &world, &pooled);
                let block = world.extend(edits);
                let fx = pool.extend(&block, world.env);
                let input = json!({
                    "op": "step",
                    "world": world_json(&world),
                    "extend": true,
                    "included": block.txs.iter().map(|hash| hash_id(*hash)).collect::<Vec<_>>(),
                    "one_time_ids": block.one_time_ids.iter().map(|id| u64::from(id[0]) - 1).collect::<Vec<_>>(),
                });
                (input, fx, None)
            }
            Action::Rewind => {
                let Some(block) = world.rewind() else { continue };
                let fx = pool.rewind(&block, world.env);
                let input = json!({
                    "op": "step",
                    "world": world_json(&world),
                    "extend": false,
                    "included": [],
                    "one_time_ids": [],
                });
                (input, fx, None)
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
                world.env = Env {
                    base_fee_per_gas: spec.base_fee_per_gas,
                    timestamp_ms: world.env.timestamp_ms + spec.time_ms,
                    prices,
                    rules: world.env.rules + u64::from(spec.rules),
                    ..world.env
                };
                let fx = pool.set_env(world.env);
                (json!({ "op": "env", "env": env_json(&world.env) }), fx, None)
            }
            Action::Bump { pick } => {
                if pooled.is_empty() {
                    continue;
                }
                let mut tx = pooled[pick % pooled.len()].clone();
                tx.id = next_id;
                next_id += 1;
                tx.max_fee_per_gas = tx.max_fee_per_gas.saturating_add(tx.max_fee_per_gas / 5 + 1);
                tx.max_priority_fee_per_gas =
                    tx.max_priority_fee_per_gas.saturating_add(tx.max_priority_fee_per_gas / 5 + 1);
                history.push(tx.clone());
                let (admission, fx) = pool.admit(world.check(&tx));
                let input = json!({ "op": "admit", "tx": tx_json(&tx), "stale": false });
                (input, fx, Some(admission))
            }
            Action::Reject { pick } => {
                if history.is_empty() {
                    continue;
                }
                let hash = history[pick % history.len()].hash();
                let fx = pool.reject(hash);
                (json!({ "op": "reject", "hash": hash_id(hash) }), fx, None)
            }
            Action::Resync => {
                let fx = pool.resync(world.head, world.env);
                (json!({ "op": "resync", "world": world_json(&world) }), fx, None)
            }
        };
        answer = lean.send(&input);
        compare(&pool, &fx, admission, &answer, &before)
            .and_then(|()| follow_wakes(&mut shadow, &fx, &pool))
            .and_then(|()| pool.audit().map_err(|error| TestCaseError::fail(error.to_string())))
            .map_err(|error| TestCaseError::fail(format!("after {input}: {error}")))?;
        admissions.extend(admission);
    }
    Ok((admissions, statuses(&answer)))
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: ProptestConfig::default().cases.max(256),
        ..ProptestConfig::default()
    })]

    #[test]
    #[ignore = "needs the Lean model: run lean/mempool/check.sh"]
    fn pool_matches_lean_model(actions in prop::collection::vec(action(), 1..80)) {
        run(config(), actions)?;
    }

    // A resync empties the pool, so the crowded cases leave it out to keep reaching full
    // budgets and the eviction scan limit.
    #[test]
    #[ignore = "needs the Lean model: run lean/mempool/check.sh"]
    fn crowded_pool_matches_lean_model(
        config in config_strategy(),
        actions in prop::collection::vec(
            action().prop_filter("no resync", |action| !matches!(action, Action::Resync)),
            1..120,
        ),
    ) {
        run(config, actions)?;
    }
}

/// A flag or byte range, including both edges of the word.
fn field() -> impl Strategy<Value = Field> {
    prop_oneof![
        Just(Field::FULL),
        any::<u8>().prop_map(|bit| Field::new(bit, 1).unwrap()),
        Just(Field::new(0, 8).unwrap()),
        Just(Field::new(248, 8).unwrap()),
        (0..32u8, 1..=32u16).prop_filter_map("a run of bytes in the word", |(offset, width)| {
            Field::new(offset * 8, width * 8)
        }),
    ]
}

/// A threshold of a test on `field`: at its edges, or any value it holds.
fn threshold(field: Field) -> impl Strategy<Value = U256> {
    let max = field.max();
    let mut edges = vec![U256::ZERO, U256::from(1), max - U256::from(1), max];
    if max < U256::MAX {
        edges.push(max + U256::from(1));
    }
    prop_oneof![
        2 => prop::sample::select(edges),
        1 => any::<[u8; 32]>().prop_map(move |bytes| U256::from_be_bytes(bytes) & max),
    ]
}

fn test_on(field: Field) -> impl Strategy<Value = Test> {
    (0..4u8, threshold(field)).prop_map(|(kind, value)| match kind {
        0 => Test::Below(value),
        1 => Test::NotBelow(value),
        2 => Test::Equal(value),
        _ => Test::NotEqual(value),
    })
}

/// Words at the edges of the conditions' fields: zero, all ones, each field's mask and lowest bit
/// and the values one below, and each threshold placed in its field and one below it, where a
/// test changes.
fn words(conditions: &[(Field, Test)]) -> Vec<U256> {
    let mut words = vec![U256::ZERO, U256::from(1), U256::MAX];
    for &(field, test) in conditions {
        let mask = field.mask();
        let low = U256::from(1) << mask.trailing_zeros();
        words.extend([mask, mask - U256::from(1), low, low - U256::from(1)]);
        let (Test::Below(t) | Test::NotBelow(t) | Test::Equal(t) | Test::NotEqual(t)) = test;
        for value in [Some(t), t.checked_sub(U256::from(1)), t.checked_add(U256::from(1))] {
            if let Some(value) = value.filter(|value| *value <= field.max()) {
                words.push(field.place(value));
                words.push(field.place(value) | !mask);
            }
        }
    }
    words
}

fn test_json(test: Test) -> Value {
    let (name, value) = match test {
        Test::Below(t) => ("below", t),
        Test::NotBelow(t) => ("not_below", t),
        Test::Equal(v) => ("equal", v),
        Test::NotEqual(v) => ("not_equal", v),
    };
    json!({ "test": name, "value": value.to_string() })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: ProptestConfig::default().cases.max(256),
        ..ProptestConfig::default()
    })]

    /// `Thresholds::flips` finds by threshold the conditions whose truth differs between two
    /// words, which the model takes by definition, on one value with one or more conditions.
    #[test]
    #[ignore = "needs the Lean model: run lean/mempool/check.sh"]
    fn flips_matches_lean_model(
        (conditions, pairs) in prop::collection::vec(field().prop_flat_map(|f| (Just(f), test_on(f))), 1..7)
            .prop_flat_map(|conditions| {
                let words = words(&conditions);
                let word = prop_oneof![
                    3 => prop::sample::select(words),
                    1 => any::<[u8; 32]>().prop_map(U256::from_be_bytes),
                ];
                (Just(conditions), prop::collection::vec((word.clone(), word), 1..12))
            }),
    ) {
        let mut thresholds = Thresholds::default();
        for (index, (field, test)) in conditions.iter().enumerate() {
            thresholds.insert(Condition { key: Key::Number, field: *field, test: *test }, index);
        }
        let conditions: Vec<Value> = conditions
            .iter()
            .map(|(field, test)| {
                let (offset, width) = field_bits(*field);
                let mut condition = test_json(*test);
                condition["offset"] = json!(offset);
                condition["width"] = json!(width);
                condition
            })
            .collect();
        let mut lean = Lean::spawn();
        for (a, b) in pairs {
            let mut flipped = Vec::new();
            thresholds.flips(a, b, &mut flipped);
            flipped.sort_unstable();
            let answer = lean.send(&json!({
                "op": "flips",
                "conditions": conditions,
                "a": a.to_string(),
                "b": b.to_string(),
            }));
            let expected: Vec<usize> = answer["flips"]
                .as_array()
                .unwrap()
                .iter()
                .map(|index| u(index) as usize)
                .collect();
            prop_assert_eq!(flipped, expected, "flips from {} to {}", a, b);
        }
    }
}

/// An admission of a transaction with an account nonce, no payer and no window.
const fn admit(
    sender: usize,
    nonce: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    coinbase_tip: u64,
    size: u32,
    predicates: Vec<(usize, Op, u64)>,
) -> Action {
    Action::Admit(AdmitSpec {
        sender,
        payer: None,
        nonce,
        channel: None,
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
        boundary: None,
    })
}

/// Both wait for the same storage write, but only the cheap transaction can run once it
/// happens. The more expensive one also needs nonces 0..5, which a higher fee cannot fix.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn eviction_preserves_in_block_opportunities() {
    let limits = Config { validity: BudgetLimits { max_count: 1, max_bytes: 1 << 20 }, ..config() };
    let cheap = || admit(0, 1, 100, 1, 0, 100, vec![(8, Op::Ge, 1)]);
    let gapped = || admit(1, 6, 100, 10, 0, 100, vec![(8, Op::Ge, 1)]);

    let (admissions, held) = run(limits, vec![cheap(), gapped()]).unwrap();
    assert_eq!(
        admissions,
        [
            Admission::Held,
            Admission::Refused(PoolRefusal::PoolFull { min_coinbase_payment_per_gas: None }),
        ]
    );
    assert_eq!(held, BTreeMap::from([(0, false)]));

    let (admissions, held) = run(limits, vec![gapped(), cheap()]).unwrap();
    assert_eq!(admissions, [Admission::Held; 2]);
    assert_eq!(held, BTreeMap::from([(1, false)]));
}

/// At the payer's cap, both sponsored transactions are outside the payer's own lane.
/// Keep the cheaper one that can still wake in this block.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn payer_cap_preserves_in_block_opportunities() {
    let limits = Config { max_account_txs: 2.try_into().unwrap(), ..config() };
    let mut waiting = admit(0, 1, 100, 1, 0, 100, vec![(8, Op::Ge, 1)]);
    let mut gapped = admit(1, 3, 100, 10, 0, 100, Vec::new());
    for action in [&mut waiting, &mut gapped] {
        if let Action::Admit(spec) = action {
            spec.payer = Some(3);
        }
    }
    let payer = admit(3, 1, 100, 1, 0, 100, Vec::new());
    let (admissions, held) = run(limits, vec![waiting, gapped, payer]).unwrap();
    assert_eq!(admissions, [Admission::Held; 3]);
    assert_eq!(held, BTreeMap::from([(0, false), (2, true)]));
}

/// A Ready gap filler needs room from its own successors and a second lane. A suffix
/// already freed by a previous pick must not consume the scan budget twice.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn eviction_scan_counts_lane_suffixes() {
    let (admissions, _) = run(
        config(),
        vec![
            admit(3, 2, 1, 0, 21_000, 50, Vec::new()),
            admit(2, 0, 10, 0, 0, 185, Vec::new()),
            admit(1, 2, 11, 1, 0, 84, Vec::new()),
            admit(2, 2, 2, 0, 0, 50, Vec::new()),
            admit(2, 3, 1, 0, 0, 50, vec![(0, Op::Lt, 1)]),
            admit(1, 0, 11, 1, 0, 213, Vec::new()),
            admit(3, 3, 1, 0, 21_000, 273, Vec::new()),
            admit(3, 0, 10, 0, 21_000, 600, Vec::new()),
        ],
    )
    .unwrap();
    assert_eq!(admissions.last(), Some(&Admission::Held));
}

/// A long lane suffix does not shield the cheaper victims behind it. With a scan of three and an
/// account cap of three, the regular budget is full by bytes. Sender 0's Parked nonce 1 is the
/// lowest and is evicted, which is not enough. Sender 1's Parked nonce 1 comes next, with two
/// Parked validity successors: its suffix of two is more than the scan has left, so it is passed
/// over. Sender 2's Ready nonce 0 is evicted next, and the Ready newcomer of sender 3, with the
/// highest max priority fee, is held.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn eviction_scan_passes_over_a_long_suffix() {
    let config = Config {
        regular: BudgetLimits { max_count: 6, max_bytes: 1_000 },
        max_account_txs: 3.try_into().unwrap(),
        max_eviction_scan: 3,
        ..config()
    };
    let (admissions, _) = run(
        config,
        vec![
            admit(0, 2, 20, 1, 0, 300, Vec::new()),
            admit(1, 2, 20, 2, 0, 300, Vec::new()),
            admit(1, 3, 20, 2, 0, 50, vec![(0, Op::Lt, 1)]),
            admit(1, 4, 20, 2, 0, 50, vec![(0, Op::Lt, 1)]),
            admit(2, 1, 20, 3, 0, 350, Vec::new()),
            admit(3, 1, 20, 10, 0, 400, Vec::new()),
        ],
    )
    .unwrap();
    assert_eq!(admissions, [Admission::Held; 6]);
}

/// A predicate that always holds is charged one condition: it stands for none, so the transaction
/// takes the regular budget, but it is still stored. Sender 1's transaction of 50 bytes with
/// `<= 255` on a byte field holds 530 bytes, more than the 500 the regular budget has.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn always_true_predicate_is_charged() {
    let config = Config { regular: BudgetLimits { max_count: 6, max_bytes: 500 }, ..config() };
    let (admissions, _) = run(
        config,
        vec![
            admit(1, 1, 20, 1, 0, 50, vec![(9, Op::Le, 255)]),
            admit(2, 1, 20, 1, 0, 450, Vec::new()),
        ],
    )
    .unwrap();
    assert_ne!(admissions[0], Admission::Held);
    assert_eq!(admissions[1], Admission::Held);
}

const fn sponsored(sender: usize, nonce: u64, max_fee_per_gas: u128, value: u64) -> Action {
    Action::Admit(AdmitSpec {
        sender,
        payer: Some(3),
        nonce,
        channel: None,
        one_time_id: None,
        window: None,
        max_fee_per_gas,
        max_priority_fee_per_gas: 1,
        gas: 10_000,
        value,
        coinbase_tip: 0,
        size: 100,
        l1: 0,
        predicates: Vec::new(),
        stale: false,
        boundary: None,
    })
}

/// Sender 3 pays for both transactions. The first could spend the entire balance but has a
/// nonce gap. Its charge must not keep the second transaction from becoming Ready.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn gapped_sponsored_tx_does_not_freeze_payer() {
    let fund_payer = Action::Block(BlockSpec {
        balances: vec![(3, 1)],
        bumps: Vec::new(),
        include: false,
        storage: Vec::new(),
        channels: Vec::new(),
        code: None,
        base_fee_per_gas: 10,
        one_time_ids: Vec::new(),
    });
    let (admissions, ready) =
        run(config(), vec![fund_payer, sponsored(1, 2, 100, 0), sponsored(2, 1, 50, 0)]).unwrap();
    assert_eq!(admissions, [Admission::Held; 2]);
    assert_eq!(ready, BTreeMap::from([(0, false), (1, true)]));
}

/// A sender shortfall, a base fee increase or a future window blocks sender 1's head. Its
/// payable successor must also release payer 3's balance for sender 2.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn blocked_prefix_releases_sponsor() {
    for (balance, base_fee_per_gas, future) in [(0, 10, false), (3, 30, false), (3, 10, true)] {
        let mut head = sponsored(1, 1, 20, 1);
        if future && let Action::Admit(spec) = &mut head {
            spec.window = Some((3, None));
        }
        let (admissions, ready) = run(
            config(),
            vec![
                head,
                sponsored(1, 2, 80, 0),
                sponsored(2, 1, 100, 0),
                Action::Block(BlockSpec {
                    balances: vec![(1, balance), (3, 1)],
                    bumps: Vec::new(),
                    include: false,
                    storage: Vec::new(),
                    channels: Vec::new(),
                    code: None,
                    base_fee_per_gas,
                    one_time_ids: Vec::new(),
                }),
            ],
        )
        .unwrap();
        assert_eq!(admissions, [Admission::Held; 3]);
        assert_eq!(ready, BTreeMap::from([(0, false), (1, false), (2, true)]));
    }
}

/// A max fee at the `u128` limit is replaced by an equal one: the bump a replacement needs
/// saturates at the limit, in the pool and in the model. The boundary cases found the model
/// refusing it while its bump did not saturate. Only a balance far above any real one pays for
/// such a transaction.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn replacement_bump_saturates_at_the_fee_limit() {
    let whale = Action::Block(BlockSpec {
        balances: vec![(1, WHALE)],
        bumps: Vec::new(),
        include: false,
        storage: Vec::new(),
        channels: Vec::new(),
        code: None,
        base_fee_per_gas: 5,
        one_time_ids: Vec::new(),
    });
    // At half the limit a 10% raise still fits, although ten times the fee does not.
    let fee = u128::MAX / 2;
    let floor = fee + fee / 10;
    let (admissions, _) = run(
        config(),
        vec![
            whale.clone(),
            admit(1, 1, fee, 10, 0, 50, Vec::new()),
            admit(1, 1, floor - 1, 11, 0, 50, Vec::new()),
            admit(1, 1, floor, 11, 0, 50, Vec::new()),
        ],
    )
    .unwrap();
    assert_eq!(
        admissions,
        [
            Admission::Held,
            Admission::Refused(PoolRefusal::ReplacementUnderpriced {
                min_max_fee_per_gas: floor,
                min_max_priority_fee_per_gas: 11,
            }),
            Admission::Held,
        ]
    );
    let (admissions, _) = run(
        config(),
        vec![whale, admit(1, 1, u128::MAX, u128::MAX, 0, 50, Vec::new()), Action::Bump { pick: 0 }],
    )
    .unwrap();
    assert_eq!(admissions, [Admission::Held; 2]);
}
