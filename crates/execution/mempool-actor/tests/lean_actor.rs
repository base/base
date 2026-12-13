//! Differential test: the pool actor against the Lean model of it in `lean/mempool`
//! (`Mempool/Actor.lean`), on random runs.
//!
//! The model is the one its proofs are about. It runs as a process that reads one JSON message
//! per line and answers each with what it derived. This test drives a real mempool, started
//! with one check worker on a test chain, and the model through the same steps: submissions
//! (signed transactions and their validity predicates), resubmissions that take the read
//! table's fast path, new blocks, reorgs, walks the pool loses, builds on any block, and
//! reports, fresh and stale. After each step it compares every verdict, every build view (its
//! parent, its sequence and its transactions in order, with their standings), the wakes of
//! the last view on every state key, and the read table (`get`, `by_sender`, `page`, `len`,
//! `head`), and the actor audits its pool and its read table.
//!
//! The actor answers fire-and-forget messages and runs rechecks on its worker without telling
//! anyone, so each step ends on a barrier: sentinel submissions, each followed by an audit, the
//! lowest priority message, until two of them took exactly two state reads. A recheck runs
//! before a submission, and a recheck a returned batch queued runs before the second one, so no
//! recheck is left. A sentinel is a transaction whose nonce its sender's account has passed: the
//! check reads that account, which tells its state read apart, and refuses it. The order a worker checks a recheck batch in is the
//! order its transactions return to the pool, which no API shows: every transaction carries a
//! predicate that always holds on its own storage slot, and the test chain logs those reads.
//!
//! It is ignored by default because it needs the model built: run `lean/mempool/check.sh`.
//!
//! The pinned tests below check what the model leaves out: a check stale under a moving head,
//! a check that panics, and a node that panics serving state.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, VecDeque},
    io::{BufRead, BufReader, Write},
    num::NonZeroUsize,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::{BlockNumHash, eip2718::Encodable2718};
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use base_mempool::{
    AccountState, Admission, Block, BudgetLimits, Change, Changes, Config, Env, Final, Key, NotNow,
    Op, Status, StorageSlot,
};
use base_mempool_actor::{
    BuildAttributes, ChainBlock, ChainSource, CheckJob, CheckQueue, FinalReason, Mempool,
    MempoolConfig, NotNowReason, Report, Threads, Verdict,
};
use base_mempool_check::{
    Check, CheckConfig, CheckFinal, CheckNotNow, Head, PooledTx, Predicate, State, StateError,
    Submission, Validity, ValidityError,
};
use parking_lot::{Condvar, Mutex};
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::sync::oneshot;

const CHAIN_ID: u64 = 8453;
const SENDERS: usize = 3;
/// Nonces signed per sender.
const NONCES: u64 = 8;
/// Fee cap and tip cap of each signed version of a nonce: each replaces the one before.
const FEES: [(u128, u128); 3] = [(20, 1), (30, 5), (40, 10)];
const GAS: u64 = 21_000;
/// The contract whose storage predicates read and blocks write.
const CONTRACT: Address = Address::repeat_byte(0xee);
const SLOTS: u64 = 3;
/// The contract holding each transaction's tag slot, which it reads as its first predicate.
const TAGS: Address = Address::repeat_byte(0x7a);
/// The model's storage slot of tag slot 0: the model has one contract, so tags sit above.
const TAG_BASE: u64 = 1_000;
const BALANCES: [u64; 4] = [0, 1_000_000, 3_000_000, 1_000_000_000];
const START_BALANCE: u64 = 3_000_000;
const BASE_FEES: [u64; 4] = [5, 10, 20, 40];
const UPGRADE: BaseUpgrade = BaseUpgrade::Isthmus;
const GAS_LIMIT: u64 = 30_000_000;
/// The signer of the sentinel, whose account nonce is always past it.
const SENTINEL: usize = SENDERS;

/// One signed transaction of the corpus.
#[derive(Debug)]
struct Signed {
    sender: usize,
    nonce: u64,
    fees: (u128, u128),
    raw: Bytes,
    hash: TxHash,
}

fn signer(sender: usize) -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::repeat_byte(sender as u8 + 1)).unwrap()
}

/// The address of signer `sender`, the sentinel's included.
fn address(sender: usize) -> Address {
    static ADDRESSES: OnceLock<Vec<Address>> = OnceLock::new();
    ADDRESSES.get_or_init(|| (0..=SENTINEL).map(|sender| signer(sender).address()).collect())
        [sender]
}

/// Every transaction a run may submit, signed once per test binary: signing dominates the cost
/// of a case otherwise.
fn corpus() -> &'static [Signed] {
    static CORPUS: OnceLock<Vec<Signed>> = OnceLock::new();
    CORPUS.get_or_init(|| {
        let mut corpus = Vec::new();
        for sender in 0..SENDERS {
            let signer = signer(sender);
            for nonce in 0..NONCES {
                for fees in FEES {
                    let tx = TxEip1559 {
                        chain_id: CHAIN_ID,
                        nonce,
                        gas_limit: GAS,
                        max_fee_per_gas: fees.0,
                        max_priority_fee_per_gas: fees.1,
                        to: TxKind::Call(Address::repeat_byte(0x99)),
                        ..Default::default()
                    };
                    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
                    let signed = tx.into_signed(signature);
                    let hash = *signed.hash();
                    let raw = TxEnvelope::Eip1559(signed).encoded_2718().into();
                    corpus.push(Signed { sender, nonce, fees, raw, hash });
                }
            }
        }
        corpus
    })
}

const fn corpus_index(sender: usize, nonce: u64, fee: usize) -> usize {
    (sender * NONCES as usize + nonce as usize) * FEES.len() + fee
}

/// A transaction the check always refuses, after reading its sender's account.
fn sentinel() -> &'static Bytes {
    static SENTINEL_TX: OnceLock<Bytes> = OnceLock::new();
    SENTINEL_TX.get_or_init(|| {
        let tx = TxEip1559 {
            chain_id: CHAIN_ID,
            gas_limit: GAS,
            max_fee_per_gas: 100,
            to: TxKind::Call(Address::repeat_byte(0x99)),
            ..Default::default()
        };
        let signature = signer(SENTINEL).sign_hash_sync(&tx.signature_hash()).unwrap();
        TxEnvelope::Eip1559(tx.into_signed(signature)).encoded_2718().into()
    })
}

fn by_hash() -> &'static HashMap<TxHash, usize> {
    static BY_HASH: OnceLock<HashMap<TxHash, usize>> = OnceLock::new();
    BY_HASH.get_or_init(|| corpus().iter().enumerate().map(|(i, tx)| (tx.hash, i)).collect())
}

fn id_of(hash: TxHash) -> u64 {
    by_hash()[&hash] as u64
}

fn b256(id: u64) -> B256 {
    B256::from(U256::from(id))
}

fn block_id(hash: B256) -> u64 {
    U256::from_be_bytes(hash.0).to::<u64>()
}

/// A predicate on top of the tag: a subject (storage slots of [`CONTRACT`], then balances,
/// then nonces of the senders), a comparison and an index into the subject's values.
type PredSpec = (usize, Op, usize);

fn pred_value(subject: usize, value: usize) -> U256 {
    match subject {
        0..3 => U256::from(value % 5),
        3..6 => U256::from(BALANCES[value % BALANCES.len()]),
        _ => U256::from(value % 7),
    }
}

/// What a submission sends: a transaction of the corpus, the last block its predicates allow,
/// and its other predicates.
type Pick = (usize, u64, Vec<PredSpec>);

/// The predicates a submission carries: its tag, the block-number bound every transaction with
/// predicates needs, then `specs`.
fn predicates(index: usize, expiry: u64, specs: &[PredSpec]) -> Vec<Predicate> {
    let tag = Predicate::Storage {
        address: TAGS,
        slot: U256::from(index),
        mask: U256::MAX,
        op: Op::Ge,
        value: U256::ZERO,
    };
    let bound = Predicate::BlockNumber { op: Op::Le, value: U256::from(expiry) };
    let rest = specs.iter().map(|&(subject, op, value)| {
        let value = pred_value(subject, value);
        match subject {
            0..3 => Predicate::Storage {
                address: CONTRACT,
                slot: U256::from(subject),
                mask: U256::MAX,
                op,
                value,
            },
            3..6 => Predicate::Balance { address: address(subject - 3), op, value },
            _ => Predicate::Nonce { address: address(subject - 6), op, value },
        }
    });
    [tag, bound].into_iter().chain(rest).collect()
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

fn tx_json(index: usize, expiry: u64, specs: &[PredSpec]) -> Value {
    let tx = &corpus()[index];
    let predicate = |key: &str, arg: u64, op: &str, value: u64| json!({ "key": key, "arg": arg, "offset": 0, "width": 256, "op": op, "value": value });
    let tag = predicate("storage", TAG_BASE + index as u64, "ge", 0);
    let bound = predicate("number", 0, "le", expiry);
    let rest = specs.iter().map(|&(subject, op, value)| {
        let (key, arg) = match subject {
            0..3 => ("storage", subject),
            3..6 => ("balance", subject - 3),
            _ => ("nonce", subject - 6),
        };
        predicate(key, arg as u64, op_str(op), pred_value(subject, value).to::<u64>())
    });
    let predicates: Vec<Value> = [tag, bound].into_iter().chain(rest).collect();
    json!({
        "hash": index,
        "sender": tx.sender,
        "payer": null,
        "nonce": tx.nonce,
        "one_time_id": null,
        "channel": null,
        "max_fee": tx.fees.0.to_string(),
        "tip": tx.fees.1.to_string(),
        "gas": GAS,
        "value": "0",
        "coinbase": "0",
        "size": tx.raw.len(),
        "l1": 0,
        "first": 0,
        "last": null,
        "predicates": predicates,
    })
}

fn submission(index: usize, expiry: u64, specs: &[PredSpec]) -> Submission {
    Submission {
        raw: corpus()[index].raw.clone(),
        sender: None,
        validity: Validity { predicates: predicates(index, expiry, specs), signature: None },
    }
}

/// The state after a block, and the environment of its child.
#[derive(Debug, Clone)]
struct World {
    balances: [U256; SENDERS],
    nonces: [u64; SENDERS],
    storage: [U256; SLOTS as usize],
    number: u64,
    timestamp_ms: u64,
    base_fee: u64,
}

impl World {
    fn account(&self, address: Address) -> AccountState {
        if address == self::address(SENTINEL) {
            return AccountState { nonce: 1, ..Default::default() };
        }
        (0..SENDERS)
            .find(|sender| self::address(*sender) == address)
            .map(|sender| AccountState {
                balance: self.balances[sender],
                nonce: self.nonces[sender],
                ..Default::default()
            })
            .unwrap_or_default()
    }

    fn storage(&self, slot: StorageSlot) -> U256 {
        if slot.address == CONTRACT && slot.slot < U256::from(SLOTS) {
            self.storage[slot.slot.to::<usize>()]
        } else {
            U256::ZERO
        }
    }

    fn value(&self, key: Key) -> U256 {
        match key {
            Key::Balance(address) => self.account(address).balance,
            Key::Nonce(address) => U256::from(self.account(address).nonce),
            Key::Storage(slot) => self.storage(slot),
            _ => U256::ZERO,
        }
    }
}

/// One call of [`ChainSource::state`]: the block, whether it checked a sentinel, and the tag
/// slots read, in order.
#[derive(Debug, Default, Clone)]
struct StateCall {
    at: u64,
    sentinel: bool,
    tags: Vec<usize>,
}

/// Holds the next state reads until released, so a test moves the pool's head under a check.
#[derive(Debug, Default)]
struct Gate {
    /// Reads still to hold.
    hold: usize,
    /// Reads held so far, and of those, released.
    entered: usize,
    passed: usize,
    open: bool,
}

#[derive(Debug, Default)]
struct Node {
    head: u64,
    blocks: HashMap<u64, (Arc<ChainBlock>, World)>,
    held: Vec<u64>,
}

/// The test chain: blocks by hash, state at each, a log of every state read, and the faults the
/// pinned tests inject.
#[derive(Debug, Default)]
struct TestChain {
    node: Mutex<Node>,
    log: Arc<Mutex<Vec<StateCall>>>,
    gate: Mutex<Gate>,
    gate_moved: Condvar,
    /// Reading this account panics.
    panic_account: Option<Address>,
    /// Serving state panics.
    panic_state: AtomicBool,
}

impl TestChain {
    fn calls(&self) -> usize {
        self.log.lock().len()
    }

    fn hold(&self, calls: usize) {
        *self.gate.lock() = Gate { hold: calls, ..Gate::default() };
    }

    /// Waits until a held read waits for its release.
    fn wait_held(&self) {
        let mut gate = self.gate.lock();
        while gate.entered == gate.passed {
            self.gate_moved.wait(&mut gate);
        }
    }

    /// Releases the held read and waits until it went on.
    fn release(&self) {
        let mut gate = self.gate.lock();
        let passed = gate.passed + 1;
        gate.open = true;
        self.gate_moved.notify_all();
        while gate.passed < passed {
            self.gate_moved.wait(&mut gate);
        }
    }

    fn world(&self, id: u64) -> World {
        self.node.lock().blocks[&id].1.clone()
    }
}

struct TestState {
    world: World,
    call: usize,
    log: Arc<Mutex<Vec<StateCall>>>,
    panic_account: Option<Address>,
}

impl State for TestState {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        assert!(self.panic_account != Some(address), "test fault: reading this account panics");
        if address == self::address(SENTINEL) {
            self.log.lock()[self.call].sentinel = true;
        }
        Ok(self.world.account(address))
    }

    fn code(&self, _address: Address) -> Result<Bytes, StateError> {
        Ok(Bytes::new())
    }

    fn storage(&self, slot: StorageSlot) -> Result<U256, StateError> {
        if slot.address == TAGS {
            self.log.lock()[self.call].tags.push(slot.slot.to::<usize>());
        }
        Ok(self.world.storage(slot))
    }
}

impl ChainSource for TestChain {
    fn head(&self) -> B256 {
        b256(self.node.lock().head)
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        let node = self.node.lock();
        let id = block_id(hash);
        node.blocks.get(&id).filter(|_| node.held.contains(&id)).map(|(block, _)| Arc::clone(block))
    }

    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError> {
        assert!(!self.panic_state.load(Ordering::Relaxed), "test fault: serving state panics");
        let id = block_id(hash);
        let call = {
            let mut log = self.log.lock();
            log.push(StateCall { at: id, ..Default::default() });
            log.len() - 1
        };
        let mut gate = self.gate.lock();
        if gate.hold > 0 {
            gate.hold -= 1;
            gate.entered += 1;
            self.gate_moved.notify_all();
            while !gate.open {
                self.gate_moved.wait(&mut gate);
            }
            gate.open = false;
            gate.passed += 1;
            self.gate_moved.notify_all();
        }
        drop(gate);
        let world = self.world(id);
        Ok(Box::new(TestState {
            world,
            call,
            log: Arc::clone(&self.log),
            panic_account: self.panic_account,
        }))
    }
}

/// Writes of a new block.
#[derive(Debug, Clone, Default)]
struct Edits {
    balances: Vec<(usize, usize)>,
    storage: Vec<(u64, u64)>,
    /// Senders whose nonce moves, and by how much: the block includes their pooled
    /// transactions at the nonces it consumes.
    includes: Vec<(usize, u64)>,
    base_fee: usize,
}

fn head_of(id: u64, world: &World) -> Head {
    let fees = L1FeeParams {
        l1_base_fee: U256::ZERO,
        l1_fee_overhead: None,
        l1_base_fee_scalar: U256::ZERO,
        l1_blob_base_fee: Some(U256::ZERO),
        l1_blob_base_fee_scalar: Some(U256::ZERO),
        operator_fee_scalar: Some(U256::ZERO),
        operator_fee_constant: Some(U256::ZERO),
        empty_ecotone_scalars: false,
        da_footprint_gas_scalar: None,
    };
    let id = BlockNumHash { number: world.number, hash: b256(id) };
    Head::new(id, world.timestamp_ms, GAS_LIMIT, UPGRADE, fees).unwrap()
}

fn env_of(head: &Head, world: &World) -> Env {
    Env {
        number: world.number + 1,
        timestamp_ms: world.timestamp_ms,
        base_fee: world.base_fee,
        prices: head.prices(),
        rules: UPGRADE as u64,
    }
}

fn env_json(env: &Env) -> Value {
    json!({
        "number": env.number,
        "timestamp": env.timestamp_ms,
        "base_fee": env.base_fee,
        "l1_num": env.prices.l1.num.to::<u64>(),
        "l1_den": env.prices.l1.den.get(),
        "op_num": env.prices.operator.num.to::<u64>(),
        "op_den": env.prices.operator.den.get(),
        "op_const": env.prices.operator_constant.to::<u64>(),
        "rules": env.rules,
    })
}

fn world_json(world: &World, env: &Env) -> Value {
    let accounts: Vec<Value> = (0..SENDERS)
        .map(|s| json!([s, world.balances[s].to_string(), world.nonces[s], 0]))
        .collect();
    let storage: Vec<Value> =
        (0..SLOTS).map(|s| json!([s, world.storage[s as usize].to::<u64>()])).collect();
    json!({ "accounts": accounts, "storage": storage, "env": env_json(env) })
}

/// Every transaction of a run carries predicates and uses the validity budget, so the regular
/// budget only sets the ring's retain cap with it: a quarter of both, 1,850 bytes, about one or
/// two transactions. Blocks that include more trim the ring, and a reorg through them does not
/// recheck what was trimmed.
fn pool_config() -> Config {
    Config {
        regular: BudgetLimits { max_count: 6, max_bytes: 600 },
        validity: BudgetLimits { max_count: 4, max_bytes: 4 * 1_700 },
        max_account_txs: 3.try_into().unwrap(),
        replacement_bump_percent: 10,
        max_eviction_scan: 4,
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

/// The Lean model, as a child process answering one line per message.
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
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("model answered {line:?} to {input}"))
    }
}

impl Drop for Lean {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn u(value: &Value) -> u64 {
    value.as_u64().unwrap_or_else(|| panic!("not a u64: {value}"))
}

fn ids(value: &Value) -> Vec<u64> {
    value.as_array().unwrap().iter().map(u).collect()
}

fn admission_str(admission: Admission) -> String {
    let name = match admission {
        Admission::Held => "held",
        Admission::Stale => "stale",
        Admission::Final(Final::ReplaySlotConsumed) => "final:replay_slot_consumed",
        Admission::Final(Final::Expired) => "final:expired",
        Admission::NotNow(NotNow::AccountFull) => "not_now:account_full",
        Admission::NotNow(NotNow::PoolFull { min_tip: Some(min_tip) }) => {
            return format!("not_now:pool_full:{min_tip}");
        }
        Admission::NotNow(NotNow::PoolFull { min_tip: None }) => "not_now:pool_full",
        Admission::NotNow(NotNow::Underpriced) => "not_now:underpriced",
        Admission::NotNow(NotNow::InsufficientFunds) => "not_now:insufficient_funds",
        Admission::NotNow(NotNow::OtherPredicates) => "not_now:other_predicates",
    };
    name.to_string()
}

fn verdict_str(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Held => "held".into(),
        Verdict::NotNow(NotNowReason::Pool(why)) => admission_str(Admission::NotNow(*why)),
        Verdict::Final(FinalReason::Pool(why)) => admission_str(Admission::Final(*why)),
        Verdict::Final(FinalReason::Check(CheckFinal::Validity(ValidityError::MissingExpiry))) => {
            "final:missing_expiry".into()
        }
        Verdict::Final(FinalReason::Check(CheckFinal::Validity(ValidityError::Expired {
            ..
        }))) => "final:check_expired".into(),
        Verdict::NotNow(NotNowReason::Check(CheckNotNow::ExpiryTooFar { .. })) => {
            "not_now:expiry_too_far".into()
        }
        Verdict::Final(FinalReason::Check(CheckFinal::NonceTooLow { .. })) => {
            "final:nonce_too_low".into()
        }
        Verdict::NotNow(NotNowReason::Check(CheckNotNow::InsufficientFunds { .. })) => {
            "not_now:check_funds".into()
        }
        other => format!("{other:?}"),
    }
}

/// Where a build is asked.
#[derive(Debug, Clone)]
enum BuildAt {
    Head,
    /// An earlier block of the canonical chain: the pool moves back to it.
    Ancestor(usize),
    /// A block the node never held.
    Unknown,
}

#[derive(Debug, Clone)]
enum Step {
    /// Transactions, each with the last block its predicates allow, counted from the next block.
    Submit(Vec<(usize, i64, Vec<PredSpec>)>),
    /// A past submission again: the same predicates, which the read table answers, or the
    /// others reversed, which the actor checks and the pool compares.
    Again {
        pick: usize,
        reversed: bool,
    },
    Extend(Edits),
    /// A block on an earlier block of the canonical chain: a reorg.
    Fork {
        depth: usize,
        edits: Edits,
    },
    /// A reorg through a block the node no longer holds: the pool resyncs.
    Lost {
        depth: usize,
        edits: Edits,
    },
    /// A reorg whose rechecks the worker checks at the abandoned head, while the head moves on:
    /// the actor rechecks them again at the new head.
    StaleRecheck {
        depth: usize,
        edits: Edits,
    },
    /// A build `dt` milliseconds after its parent, at the parent's base fee or one of
    /// [`BASE_FEES`].
    Build {
        at: BuildAt,
        dt: u64,
        base_fee: Option<usize>,
    },
    Report {
        stale: bool,
        rejected: Vec<usize>,
        false_wakes: Vec<usize>,
    },
}

/// A run: the mempool on its test chain, and the model.
struct Run {
    chain: Arc<TestChain>,
    mempool: Mempool,
    threads: Option<Threads>,
    /// The model, but in the pinned tests.
    lean: Option<Lean>,
    /// The model's last observation of the actor.
    model: Value,
    /// The canonical chain, from the start block to the head.
    canonical: Vec<u64>,
    next_block: u64,
    /// The last build view: its parent and sequence.
    view: Option<(u64, u64)>,
    history: Vec<Pick>,
    runtime: tokio::runtime::Runtime,
}

impl Run {
    /// The most rounds of sentinels [`Self::quiesce`] sends before it fails.
    const QUIESCE_ROUNDS: usize = 100;

    /// Starts the mempool on `chain`, and the model with it if `with_model`.
    fn start(chain: TestChain, with_model: bool) -> Self {
        let start = World {
            balances: [U256::from(START_BALANCE); SENDERS],
            nonces: [0; SENDERS],
            storage: [U256::ZERO; SLOTS as usize],
            number: 0,
            timestamp_ms: 2_000,
            base_fee: 10,
        };
        let head = head_of(1, &start);
        let env = env_of(&head, &start);
        let block = Block {
            id: head.id(),
            parent: B256::ZERO,
            changes: Changes::default(),
            txs: Vec::new(),
            one_time_ids: Vec::new(),
        };
        let start_json = json!({
            "hash": 1, "parent": 0, "world": world_json(&start, &env), "included": [],
            "one_time_ids": [],
        });
        {
            let mut node = chain.node.lock();
            node.blocks.insert(1, (Arc::new(ChainBlock::new(block, head, env)), start));
            node.held.push(1);
            node.head = 1;
        }
        let chain = Arc::new(chain);
        let config = MempoolConfig {
            pool: pool_config(),
            check: CheckConfig::new(CHAIN_ID),
            workers: NonZeroUsize::MIN,
        };
        let (mempool, threads) = Mempool::start(config, Arc::clone(&chain) as _).unwrap();
        let mut lean = with_model.then(Lean::spawn);
        let init =
            json!({ "op": "actor", "config": config_json(&pool_config()), "start": start_json });
        let model = lean.as_mut().map_or(Value::Null, |lean| lean.send(&init));
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        Self {
            chain,
            mempool,
            threads: Some(threads),
            lean,
            model,
            canonical: vec![1],
            next_block: 2,
            view: None,
            history: Vec::new(),
            runtime,
        }
    }

    fn head(&self) -> u64 {
        *self.canonical.last().unwrap()
    }

    /// The pooled transactions, by corpus index, with whether each is Ready, in pool order.
    fn pooled(&self) -> Vec<(u64, bool)> {
        let Some(txs) = self.model["txs"].as_array() else { return Vec::new() };
        txs.iter().map(|entry| (u(&entry[0]), entry[1].as_bool().unwrap())).collect()
    }

    fn holds(&self) -> Vec<u64> {
        self.chain.node.lock().held.clone()
    }

    /// Adds a child of `parent` with `edits`, held by the node or not, to the chain and the model.
    fn add_block(&mut self, parent: u64, edits: &Edits, held: bool) -> u64 {
        let id = self.next_block;
        self.next_block += 1;
        let before = self.chain.world(parent);
        let mut world = before.clone();
        for &(sender, balance) in &edits.balances {
            world.balances[sender] = U256::from(BALANCES[balance]);
        }
        for &(slot, value) in &edits.storage {
            world.storage[slot as usize] = U256::from(value);
        }
        let pooled = self.pooled();
        let mut included = Vec::new();
        for &(sender, by) in &edits.includes {
            let from = world.nonces[sender];
            world.nonces[sender] = from + by;
            included.extend(pooled.iter().map(|(index, _)| *index).filter(|index| {
                let tx = &corpus()[*index as usize];
                tx.sender == sender && (from..from + by).contains(&tx.nonce)
            }));
        }
        world.number += 1;
        world.timestamp_ms += 2_000;
        world.base_fee = BASE_FEES[edits.base_fee];
        let mut changes = Changes::default();
        for sender in 0..SENDERS {
            let (old, new) = (before.account(address(sender)), world.account(address(sender)));
            if old != new {
                changes.accounts.push((address(sender), Change { before: old, after: new }));
            }
        }
        for slot in 0..SLOTS {
            let (old, new) = (before.storage[slot as usize], world.storage[slot as usize]);
            if old != new {
                let slot = StorageSlot { address: CONTRACT, slot: U256::from(slot) };
                changes.storage.push((slot, Change { before: old, after: new }));
            }
        }
        let head = head_of(id, &world);
        let env = env_of(&head, &world);
        let block = Block {
            id: head.id(),
            parent: b256(parent),
            changes,
            txs: included.iter().map(|index| corpus()[*index as usize].hash).collect(),
            one_time_ids: Vec::new(),
        };
        let block_json = json!({
            "hash": id, "parent": parent, "world": world_json(&world, &env),
            "included": included, "one_time_ids": [],
        });
        self.send_model(json!({ "msg": "block", "block": block_json }));
        let mut node = self.chain.node.lock();
        node.blocks.insert(id, (Arc::new(ChainBlock::new(block, head, env)), world));
        if held {
            node.held.push(id);
        }
        id
    }

    fn set_head(&self, id: u64) {
        self.chain.node.lock().head = id;
    }

    /// Sends `message` to the model, and keeps its observation of the actor.
    fn send_model(&mut self, message: Value) -> Value {
        let Some(lean) = self.lean.as_mut() else { return Value::Null };
        let answer = lean.send(&message);
        if !answer["head"].is_null() {
            self.model = answer.clone();
        }
        answer
    }

    /// Tells the pool and the model the head moved.
    fn chain_changed(&mut self) {
        let holds = self.holds();
        self.send_model(json!({ "msg": "chain", "head": self.head(), "holds": holds }));
        self.mempool.chain_changed();
    }

    fn audit(&self) -> Result<(), TestCaseError> {
        match self.mempool.audit() {
            Some(Ok(())) => Ok(()),
            other => Err(TestCaseError::fail(format!("audit: {other:?}"))),
        }
    }

    /// Waits until the actor handled every message and the worker checked every recheck.
    ///
    /// Each round sends two sentinels and ends the wait once they alone reached the chain. A run
    /// makes at most a few dozen rechecks per step, so a wait that takes more rounds than
    /// [`Self::QUIESCE_ROUNDS`] means the test and the mempool fell out of step, and it fails
    /// instead of hanging.
    fn quiesce(&self) -> Result<(), TestCaseError> {
        for _ in 0..Self::QUIESCE_ROUNDS {
            let before = self.chain.calls();
            for _ in 0..2 {
                let sentinel = Submission {
                    raw: sentinel().clone(),
                    sender: None,
                    validity: Validity::default(),
                };
                self.runtime.block_on(self.mempool.submit(vec![sentinel]));
                self.audit()?;
            }
            if self.chain.calls() - before == 2 {
                return Ok(());
            }
        }
        panic!("the mempool did not settle within {} rounds of sentinels", Self::QUIESCE_ROUNDS);
    }

    /// Ends a step that started at state read `from`: waits, replays the recheck batches the
    /// worker checked in the model, in the order it checked them, and compares.
    fn settle(&mut self, from: usize, submitted: bool) -> Result<(), TestCaseError> {
        self.quiesce()?;
        let calls: Vec<StateCall> =
            self.chain.log.lock()[from..].iter().filter(|call| !call.sentinel).cloned().collect();
        for call in calls.into_iter().skip(usize::from(submitted)) {
            let answer = self.send_model(json!({
                "msg": "rechecked", "head": call.at, "order": call.tags,
            }));
            let mut passed = ids(&answer["passed"]);
            let at_head = answer["head"] == json!(call.at);
            let mut tags: Vec<u64> = call.tags.iter().map(|tag| *tag as u64).collect();
            passed.sort_unstable();
            tags.sort_unstable();
            if at_head {
                prop_assert_eq!(passed, tags, "rechecked at {}", call.at);
            }
        }
        prop_assert!(
            self.model["inflight"].as_array().unwrap().is_empty(),
            "the model still waits for rechecks: {}",
            self.model["inflight"]
        );
        self.compare()
    }

    /// Compares the read table and the head with the model.
    fn compare(&mut self) -> Result<(), TestCaseError> {
        let pooled = self.pooled();
        prop_assert_eq!(block_id(self.mempool.head().id().hash), u(&self.model["head"]), "head");
        prop_assert_eq!(self.mempool.len(), pooled.len(), "pool size");
        let status: BTreeMap<u64, bool> = pooled.iter().copied().collect();
        for (index, tx) in corpus().iter().enumerate() {
            let record = self.mempool.get(&tx.hash).map(|record| record.status == Status::Ready);
            prop_assert_eq!(record, status.get(&(index as u64)).copied(), "get {}", index);
        }
        for sender in 0..SENDERS {
            let got: Vec<u64> = self
                .mempool
                .by_sender(address(sender))
                .iter()
                .map(|r| id_of(r.tx.hash()))
                .collect();
            let expected: Vec<u64> = pooled
                .iter()
                .map(|(index, _)| *index)
                .filter(|index| corpus()[*index as usize].sender == sender)
                .collect();
            prop_assert_eq!(got, expected, "by_sender {}", sender);
        }
        let mut hashes: Vec<TxHash> =
            pooled.iter().map(|(index, _)| corpus()[*index as usize].hash).collect();
        hashes.sort_unstable();
        for max_bytes in [0, 1, 150, 400, usize::MAX] {
            self.check_pages(&hashes, max_bytes)?;
        }
        self.wakes()
    }

    /// Pages cover the pool once, by hash, each stopping once its encodings reach `max_bytes`,
    /// its first transaction always taken.
    fn check_pages(&self, hashes: &[TxHash], max_bytes: usize) -> Result<(), TestCaseError> {
        let mut seen = Vec::new();
        let mut after = None;
        for _ in 0..=hashes.len() {
            let (txs, next) = self.mempool.page(after, max_bytes);
            let sizes: Vec<usize> = txs.iter().map(|r| r.tx.raw().len()).collect();
            let before_last: usize = sizes.iter().rev().skip(1).sum();
            prop_assert!(
                sizes.len() <= 1 || before_last < max_bytes,
                "a page went on past {} bytes",
                max_bytes
            );
            seen.extend(txs.iter().map(|r| r.tx.hash()));
            match next {
                Some(last) => {
                    prop_assert_eq!(Some(last), seen.last().copied(), "next page starts after");
                    after = Some(last);
                }
                None => break,
            }
        }
        prop_assert_eq!(seen, hashes.to_vec(), "pages at {} bytes", max_bytes);
        Ok(())
    }

    /// The wakes the last view gets on every state key, from the head's values to each value
    /// a predicate compares with, on that view's parent and on the head.
    fn wakes(&mut self) -> Result<(), TestCaseError> {
        let Some((parent, seq)) = self.view else { return Ok(()) };
        let head = u(&self.model["head"]);
        let world = self.chain.world(head);
        let mut queries = Vec::new();
        let mut keys = Vec::new();
        for slot in 0..SLOTS {
            let key = Key::Storage(StorageSlot { address: CONTRACT, slot: U256::from(slot) });
            keys.push((key, format!("storage:{slot}"), (0..5).map(U256::from).collect::<Vec<_>>()));
        }
        for sender in 0..SENDERS {
            let balances =
                BALANCES.iter().flat_map(|b| [U256::from(*b), U256::from(b + 1)]).collect();
            keys.push((Key::Balance(address(sender)), format!("balance:{sender}"), balances));
            let nonces = (0..8).map(U256::from).collect();
            keys.push((Key::Nonce(address(sender)), format!("nonce:{sender}"), nonces));
        }
        let mut got = Vec::new();
        for at in [parent, head] {
            for (key, name, values) in &keys {
                let old = world.value(*key);
                for new in values {
                    queries.push(json!({
                        "key": name, "parent": at, "seq": seq,
                        "old": old.to_string(), "new": new.to_string(),
                    }));
                    let mut woken: Vec<u64> = self
                        .mempool
                        .wakeables(*key, b256(at), seq)
                        .wake(old, *new)
                        .iter()
                        .map(|record| id_of(record.hash))
                        .collect();
                    woken.sort_unstable();
                    got.push(woken);
                }
            }
        }
        let answer = self.send_model(json!({ "msg": "wake", "queries": queries }));
        for (index, expected) in answer["wakes"].as_array().unwrap().iter().enumerate() {
            let mut expected = ids(expected);
            expected.sort_unstable();
            prop_assert_eq!(&got[index], &expected, "wake {}", queries[index]);
        }
        Ok(())
    }

    fn step(&mut self, step: Step) -> Result<(), TestCaseError> {
        let from = self.chain.calls();
        match step {
            Step::Submit(txs) => {
                let next = self.chain.world(u(&self.model["head"])).number + 1;
                let txs: Vec<Pick> = txs
                    .into_iter()
                    .map(|(index, after, specs)| (index, next.saturating_add_signed(after), specs))
                    .collect();
                self.history.extend(txs.iter().cloned());
                self.submit(&txs)?;
                self.settle(from, true)
            }
            Step::Again { pick, reversed } => {
                if self.history.is_empty() {
                    return Ok(());
                }
                let (index, expiry, mut specs) = self.history[pick % self.history.len()].clone();
                if reversed {
                    specs.reverse();
                }
                self.submit(&[(index, expiry, specs)])?;
                let submitted = self.chain.calls() > from;
                self.settle(from, submitted)
            }
            Step::Extend(edits) => {
                let id = self.add_block(self.head(), &edits, true);
                self.canonical.push(id);
                self.set_head(id);
                self.chain_changed();
                self.settle(from, false)
            }
            Step::Fork { depth, edits } => {
                self.fork(depth, &edits, true);
                self.chain_changed();
                self.settle(from, false)
            }
            Step::Lost { depth, edits } => {
                self.fork(depth, &edits, false);
                let id = self.add_block(self.head(), &Edits::default(), true);
                self.canonical.push(id);
                self.set_head(id);
                self.chain_changed();
                self.settle(from, false)
            }
            Step::StaleRecheck { depth, edits } => {
                self.fork(depth, &edits, true);
                let holds = self.holds();
                let answer =
                    self.send_model(json!({ "msg": "chain", "head": self.head(), "holds": holds }));
                if answer["inflight"].as_array().unwrap().is_empty() {
                    self.mempool.chain_changed();
                    return self.settle(from, false);
                }
                self.chain.hold(1);
                self.mempool.chain_changed();
                self.audit()?;
                self.chain.wait_held();
                let id = self.add_block(self.head(), &Edits::default(), true);
                self.canonical.push(id);
                self.set_head(id);
                self.chain_changed();
                self.audit()?;
                self.chain.release();
                self.settle(from, false)
            }
            Step::Build { at, dt, base_fee } => {
                self.build(at, dt, base_fee)?;
                self.settle(from, false)
            }
            Step::Report { stale, rejected, false_wakes } => {
                if rejected.is_empty() && false_wakes.is_empty() {
                    return Ok(());
                }
                let head = u(&self.model["head"]);
                let parent = match (stale, self.view) {
                    (true, Some((parent, _))) => parent,
                    _ => head,
                };
                let pick = |picks: &[usize]| -> Vec<usize> {
                    picks.iter().map(|pick| pick % corpus().len()).collect()
                };
                let (rejected, false_wakes) = (pick(&rejected), pick(&false_wakes));
                self.send_model(json!({
                    "msg": "report", "parent": parent, "rejected": rejected,
                    "false_wakes": false_wakes,
                }));
                self.mempool.report(Report {
                    parent: b256(parent),
                    rejected: rejected.iter().map(|i| corpus()[*i].hash).collect(),
                    false_wakes: false_wakes.iter().map(|i| corpus()[*i].hash).collect(),
                });
                self.settle(from, false)
            }
        }
    }

    /// Moves the canonical head to a child of the block `depth` before it.
    fn fork(&mut self, depth: usize, edits: &Edits, held: bool) {
        let keep = self.canonical.len().saturating_sub(depth).max(1);
        self.canonical.truncate(keep);
        let id = self.add_block(self.head(), edits, held);
        self.canonical.push(id);
        self.set_head(id);
    }

    fn submit(&mut self, txs: &[Pick]) -> Result<(), TestCaseError> {
        let json: Vec<Value> =
            txs.iter().map(|(index, expiry, specs)| tx_json(*index, *expiry, specs)).collect();
        let answer = self.send_model(json!({ "msg": "submit", "txs": json }));
        let submissions =
            txs.iter().map(|(index, expiry, specs)| submission(*index, *expiry, specs)).collect();
        let verdicts = self.runtime.block_on(self.mempool.submit(submissions));
        let got: Vec<String> = verdicts.iter().map(verdict_str).collect();
        let expected: Vec<String> = answer["verdicts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        prop_assert_eq!(got, expected, "verdicts of {:?}", txs);
        Ok(())
    }

    fn build(
        &mut self,
        at: BuildAt,
        dt: u64,
        base_fee: Option<usize>,
    ) -> Result<(), TestCaseError> {
        let parent = match at {
            BuildAt::Head => self.head(),
            BuildAt::Ancestor(depth) => {
                self.canonical[self.canonical.len().saturating_sub(depth + 1)]
            }
            BuildAt::Unknown => 1 << 40,
        };
        let (parent_ms, parent_fee) = self
            .chain
            .node
            .lock()
            .blocks
            .get(&parent)
            .map_or((0, 0), |(_, world)| (world.timestamp_ms, world.base_fee));
        let timestamp_ms = parent_ms + dt;
        let base_fee = base_fee.map_or(parent_fee, |index| BASE_FEES[index]);
        let holds = self.holds();
        let answer = self.send_model(json!({
            "msg": "build", "head": self.head(), "holds": holds, "parent": parent,
            "timestamp": timestamp_ms, "base_fee": base_fee,
        }));
        let view = self.mempool.build(b256(parent), BuildAttributes { timestamp_ms, base_fee });
        let expected = &answer["view"];
        match view {
            None => prop_assert!(expected.is_null(), "no view, the model has {}", expected),
            Some(view) => {
                prop_assert!(!expected.is_null(), "a view, the model has none");
                prop_assert_eq!(block_id(view.parent.hash), u(&expected["parent"]), "view parent");
                prop_assert_eq!(view.seq, u(&expected["seq"]), "view sequence");
                let got: Vec<(u64, i128, u64, u64)> = view
                    .txs
                    .iter()
                    .map(|c| {
                        let Reverse(arrival) = c.standing.arrival;
                        let Reverse(nonce) = c.standing.nonce;
                        (id_of(c.tx.hash()), c.standing.rank, arrival, nonce)
                    })
                    .collect();
                let want: Vec<(u64, i128, u64, u64)> = expected["txs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| {
                        (u(&t[0]), t[1].as_str().unwrap().parse().unwrap(), u(&t[2]), u(&t[3]))
                    })
                    .collect();
                prop_assert_eq!(got, want, "view transactions");
                self.view = Some((block_id(view.parent.hash), view.seq));
            }
        }
        Ok(())
    }

    fn stop(mut self) {
        self.mempool.stop();
        if let Some(threads) = self.threads.take() {
            threads.join().unwrap();
        }
    }
}

/// Stops the mempool and joins its threads when a run ends early, on a failed step or while
/// proptest shrinks a case, so no run leaves its actor and check worker behind.
impl Drop for Run {
    fn drop(&mut self) {
        self.mempool.stop();
        if let Some(threads) = self.threads.take() {
            let _ = threads.join();
        }
    }
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![Just(Op::Lt), Just(Op::Le), Just(Op::Eq), Just(Op::Ne), Just(Op::Gt), Just(Op::Ge)]
}

/// Predicates that can hold: `< 0` never does, and the check refuses it for good.
fn pred_specs() -> impl Strategy<Value = Vec<PredSpec>> {
    prop_oneof![
        2 => Just(Vec::new()),
        1 => prop::collection::vec((0..9usize, op(), 0..8usize), 1..3).prop_map(|specs| {
            specs
                .into_iter()
                .filter(|&(subject, op, value)| {
                    !(op == Op::Lt && pred_value(subject, value).is_zero())
                })
                .collect()
        }),
    ]
}

fn edits() -> impl Strategy<Value = Edits> {
    (
        prop::collection::vec((0..SENDERS, 0..BALANCES.len()), 0..3),
        prop::collection::vec((0..SLOTS, 0..5u64), 0..3),
        prop::collection::vec((0..SENDERS, 1..3u64), 0..2),
        0..BASE_FEES.len(),
    )
        .prop_map(|(balances, storage, includes, base_fee)| Edits {
            balances,
            storage,
            includes,
            base_fee,
        })
}

/// A transaction of the corpus, mostly with a block-number bound the check accepts, sometimes
/// one already passed or too far ahead.
fn tx_pick() -> impl Strategy<Value = (usize, i64, Vec<PredSpec>)> {
    (
        (0..SENDERS, 0..NONCES, 0..FEES.len()),
        prop_oneof![1 => Just(-1i64), 3 => 0..4i64, 6 => 4..31i64, 1 => Just(31i64)],
        pred_specs(),
    )
        .prop_map(|((sender, nonce, fee), after, specs)| {
            (corpus_index(sender, nonce, fee), after, specs)
        })
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        8 => prop::collection::vec(tx_pick(), 1..4).prop_map(Step::Submit),
        2 => (any::<usize>(), any::<bool>()).prop_map(|(pick, reversed)| Step::Again { pick, reversed }),
        3 => edits().prop_map(Step::Extend),
        1 => (1..4usize, edits()).prop_map(|(depth, edits)| Step::Fork { depth, edits }),
        1 => (1..4usize, edits()).prop_map(|(depth, edits)| Step::Lost { depth, edits }),
        1 => (1..4usize, edits()).prop_map(|(depth, edits)| Step::StaleRecheck { depth, edits }),
        3 => (
            prop_oneof![4 => Just(BuildAt::Head), 1 => (1..3usize).prop_map(BuildAt::Ancestor), 1 => Just(BuildAt::Unknown)],
            0..3_000u64,
            prop_oneof![2 => Just(None), 1 => (0..BASE_FEES.len()).prop_map(Some)],
        )
            .prop_map(|(at, dt, base_fee)| Step::Build { at, dt, base_fee }),
        1 => (
            any::<bool>(),
            prop::collection::vec(any::<usize>(), 0..2),
            prop::collection::vec(any::<usize>(), 0..2),
        )
            .prop_map(|(stale, rejected, false_wakes)| Step::Report { stale, rejected, false_wakes }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        // 64 cases unless `PROPTEST_CASES` asks for another count.
        cases: if std::env::var_os("PROPTEST_CASES").is_some() {
            ProptestConfig::default().cases
        } else {
            64
        },
        ..ProptestConfig::default()
    })]

    #[test]
    #[ignore = "needs the Lean model: run lean/mempool/check.sh"]
    fn actor_matches_lean_model(steps in prop::collection::vec(step(), 1..60)) {
        let mut run = Run::start(TestChain::default(), true);
        for step in steps {
            let described = format!("{step:?}");
            run.step(step).map_err(|error| TestCaseError::fail(format!("after {described}: {error}")))?;
        }
        run.stop();
    }
}

/// A submission whose check reads state at a head the pool has left is checked again at the
/// new head, at most twice, then answered `HeadMoving`. Moving the head once under the check
/// gets it held at the new head.
#[test]
fn stale_check_is_checked_again_until_the_head_moves_too_often() {
    for (moves, expected) in [(1, Verdict::Held), (3, Verdict::NotNow(NotNowReason::HeadMoving))] {
        let mut run = Run::start(TestChain::default(), false);
        run.chain.hold(moves);
        let mempool = run.mempool.clone();
        let submitter = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            runtime.block_on(mempool.submit(vec![submission(corpus_index(0, 0, 0), 10, &[])]))
        });
        for _ in 0..moves {
            run.chain.wait_held();
            let id = run.add_block(run.head(), &Edits::default(), true);
            run.canonical.push(id);
            run.set_head(id);
            run.mempool.chain_changed();
            run.audit().unwrap();
            run.chain.release();
        }
        assert_eq!(submitter.join().unwrap(), core::slice::from_ref(&expected));
        assert_eq!(run.mempool.len(), usize::from(expected == Verdict::Held));
        run.audit().unwrap();
        run.stop();
    }
}

/// A check that panics refuses only its transaction, for good, and the pool goes on.
#[test]
fn panicking_check_refuses_its_transaction_only() {
    let chain = TestChain { panic_account: Some(address(1)), ..TestChain::default() };
    let run = Run::start(chain, false);
    let verdicts = run.runtime.block_on(run.mempool.submit(vec![
        submission(corpus_index(1, 0, 0), 10, &[]),
        submission(corpus_index(0, 0, 0), 10, &[]),
    ]));
    assert_eq!(verdicts, [Verdict::Final(FinalReason::Check(CheckFinal::Internal)), Verdict::Held]);
    assert_eq!(run.mempool.audit().map(|audit| audit.is_ok()), Some(true));
    run.stop();
}

/// A node that panics serving state stops the mempool: the panic unwinds the worker, outside
/// the check's guard. Submissions are answered `Stopping` and the actor no longer audits.
#[test]
fn panicking_state_stops_the_mempool() {
    let mut run = Run::start(TestChain::default(), false);
    run.chain.panic_state.store(true, Ordering::Relaxed);
    let verdicts =
        run.runtime.block_on(run.mempool.submit(vec![submission(corpus_index(0, 0, 0), 10, &[])]));
    assert_eq!(verdicts, [Verdict::NotNow(NotNowReason::Stopping)]);
    assert!(run.mempool.audit().is_none());
    assert!(run.threads.take().unwrap().join().is_err());
}

/// One call on a [`CheckQueue`].
#[derive(Debug, Clone)]
enum QueueOp {
    /// A submission of transactions, each `(raw bytes, predicates)`.
    Submit(Vec<(usize, usize)>),
    /// The submitter of a live submission, picked by index, stops waiting.
    Cancel(usize),
    /// A batch of pooled transactions to recheck, distinct from every other batch of the run.
    Recheck,
    Next,
}

/// A submission whose submitter still waits: its tag, its transactions as `(raw bytes,
/// predicates)`, what it counts against [`CheckQueue::MAX_SUBMIT_BYTES`], and its verdicts'
/// receiver.
#[derive(Debug)]
struct LiveSubmit {
    tag: u64,
    txs: Vec<(usize, usize)>,
    bytes: usize,
    reply: oneshot::Receiver<Vec<Verdict>>,
}

/// The kind of the last job a worker took, and whether a job of the other kind waited then.
#[derive(Debug, Clone, Copy)]
enum Taken {
    Submit { rechecks_waited: bool },
    Recheck { submits_waited: bool },
}

/// Zeroes the submissions slice their encodings from: the queue only counts their length.
fn zeroes() -> &'static Bytes {
    static ZEROES: OnceLock<Bytes> = OnceLock::new();
    ZEROES.get_or_init(|| Bytes::from(vec![0; CheckQueue::MAX_SUBMIT_BYTES]))
}

/// The claimed sender that tags transaction `index` of submission `tag`: the queue never reads
/// it, so it tells every queued transaction apart.
fn queue_sender(tag: u64, index: usize) -> Address {
    let mut bytes = [0; 20];
    bytes[..8].copy_from_slice(&tag.to_be_bytes());
    bytes[8..16].copy_from_slice(&(index as u64).to_be_bytes());
    Address::from(bytes)
}

fn queue_submissions(tag: u64, txs: &[(usize, usize)]) -> Vec<Submission> {
    txs.iter()
        .enumerate()
        .map(|(index, &(raw, predicates))| Submission {
            raw: Bytes(zeroes().0.slice(..raw)),
            sender: Some(queue_sender(tag, index)),
            validity: Validity {
                predicates: vec![
                    Predicate::BlockNumber { op: Op::Le, value: U256::ZERO };
                    predicates
                ],
                signature: None,
            },
        })
        .collect()
}

/// What tells a queued transaction apart: its tag, its encoding's length and its predicates.
fn queued_identity(tx: &Submission) -> (Option<Address>, usize, usize) {
    (tx.sender, tx.raw.len(), tx.validity.predicates.len())
}

/// What a submission counts against [`CheckQueue::MAX_SUBMIT_BYTES`], as its documentation
/// states it: each transaction's encoding, its predicates and 256 bytes.
fn queue_bytes(txs: &[(usize, usize)]) -> usize {
    txs.iter().map(|&(raw, predicates)| raw + predicates * size_of::<Predicate>() + 256).sum()
}

/// The corpus as pooled transactions, the parts of each a recheck batch carries.
fn pooled_corpus() -> &'static [Arc<PooledTx>] {
    static POOLED: OnceLock<Vec<Arc<PooledTx>>> = OnceLock::new();
    POOLED.get_or_init(|| {
        let check = Check::new(CheckConfig::new(CHAIN_ID));
        (0..corpus().len())
            .map(|index| {
                let submission = submission(index, 10, &[]);
                let shaped = check.shape(&submission).expect("a corpus transaction shapes");
                Arc::new(PooledTx::new(
                    shaped.tx,
                    shaped.sender,
                    shaped.payer,
                    submission.raw,
                    0,
                    Vec::new(),
                    None,
                ))
            })
            .collect()
    })
}

/// The recheck batch tagged `tag`: one to three pooled transactions, the first one's index the
/// tag, so the batches of a run, fewer than the corpus, all differ.
fn recheck_batch(tag: usize) -> Vec<Arc<PooledTx>> {
    let pooled = pooled_corpus();
    (0..=tag % 3).map(|offset| Arc::clone(&pooled[(tag + offset) % pooled.len()])).collect()
}

fn batch_hashes(txs: &[Arc<PooledTx>]) -> Vec<TxHash> {
    txs.iter().map(|tx| tx.hash()).collect()
}

fn queue_op() -> impl Strategy<Value = QueueOp> {
    // Encodings up to a third of the bound, so a few submissions reach it, and now and then one
    // past the bound on its own.
    let raw = prop_oneof![
        4 => 0..1_024usize,
        8 => 0..CheckQueue::MAX_SUBMIT_BYTES / 3,
        1 => CheckQueue::MAX_SUBMIT_BYTES - 255..=CheckQueue::MAX_SUBMIT_BYTES,
    ];
    prop_oneof![
        4 => prop::collection::vec((raw, 0..4usize), 1..3).prop_map(QueueOp::Submit),
        2 => any::<usize>().prop_map(QueueOp::Cancel),
        2 => Just(QueueOp::Recheck),
        4 => Just(QueueOp::Next),
    ]
}

/// Runs `ops` on a fresh [`CheckQueue`] and checks its contract on what the submitters and the
/// workers see, without the queue's own bookkeeping: see `check_queue_bounds_and_fairness`.
fn check_queue(ops: Vec<QueueOp>) -> Result<(), TestCaseError> {
    let queue = CheckQueue::default();
    let mut submits: VecDeque<LiveSubmit> = VecDeque::new();
    let mut rechecks: VecDeque<usize> = VecDeque::new();
    let mut last: Option<Taken> = None;
    let mut next_submit = 0_u64;
    let mut next_recheck = 0_usize;
    for op in ops {
        match op {
            QueueOp::Submit(txs) => {
                let tag = next_submit;
                next_submit += 1;
                let bytes = queue_bytes(&txs);
                let (reply, receiver) = oneshot::channel();
                let result = queue.submit(queue_submissions(tag, &txs), Instant::now(), reply);
                let live_bytes: usize = submits.iter().map(|job| job.bytes).sum();
                if live_bytes + bytes > CheckQueue::MAX_SUBMIT_BYTES {
                    prop_assert_eq!(
                        result,
                        Err(NotNowReason::Busy),
                        "{} bytes over {} live bytes",
                        bytes,
                        live_bytes
                    );
                } else {
                    prop_assert_eq!(
                        result,
                        Ok(()),
                        "{} bytes over {} live bytes",
                        bytes,
                        live_bytes
                    );
                    submits.push_back(LiveSubmit { tag, txs, bytes, reply: receiver });
                }
            }
            QueueOp::Cancel(pick) => {
                if !submits.is_empty() {
                    let index = pick % submits.len();
                    submits.remove(index);
                }
            }
            QueueOp::Recheck => {
                let tag = next_recheck;
                next_recheck += 1;
                queue.recheck(recheck_batch(tag));
                rechecks.push_back(tag);
            }
            QueueOp::Next => {
                // With no live job, the queue holds at most jobs whose submitters stopped
                // waiting, which it may have dropped already: a worker could wait forever.
                if submits.is_empty() && rechecks.is_empty() {
                    continue;
                }
                let submits_waited = !submits.is_empty();
                let rechecks_waited = !rechecks.is_empty();
                match queue.next() {
                    Some(CheckJob::Recheck { txs }) => {
                        let Some(tag) = rechecks.pop_front() else {
                            return Err(TestCaseError::fail("a recheck nobody queued"));
                        };
                        prop_assert_eq!(
                            batch_hashes(&txs),
                            batch_hashes(&recheck_batch(tag)),
                            "rechecks out of order"
                        );
                        prop_assert!(
                            !(submits_waited
                                && matches!(last, Some(Taken::Recheck { submits_waited: true }))),
                            "two rechecks in a row while submissions wait"
                        );
                        last = Some(Taken::Recheck { submits_waited });
                    }
                    Some(CheckJob::Submit { txs, reply, .. }) => {
                        // The job of a submitter that stopped waiting may come out or not.
                        if !reply.is_closed() {
                            let Some(expected) = submits.pop_front() else {
                                return Err(TestCaseError::fail("a submission nobody waits on"));
                            };
                            let identities: Vec<_> = txs.iter().map(queued_identity).collect();
                            let expected_identities: Vec<_> = expected
                                .txs
                                .iter()
                                .enumerate()
                                .map(|(index, &(raw, predicates))| {
                                    (Some(queue_sender(expected.tag, index)), raw, predicates)
                                })
                                .collect();
                            prop_assert_eq!(
                                identities,
                                expected_identities,
                                "submissions out of order"
                            );
                            prop_assert!(
                                !(rechecks_waited
                                    && matches!(
                                        last,
                                        Some(Taken::Submit { rechecks_waited: true })
                                    )),
                                "two submissions in a row while rechecks wait"
                            );
                        }
                        last = Some(Taken::Submit { rechecks_waited });
                    }
                    None => prop_assert!(
                        submits.is_empty() && rechecks.is_empty(),
                        "no job while jobs wait"
                    ),
                }
            }
        }
    }

    // Once every submitter stopped waiting, a submission one byte past the bound is refused on
    // its own, one of the whole bound fits, and then nothing more does.
    submits.clear();
    let (reply, _receiver) = oneshot::channel();
    let over = queue_submissions(next_submit, &[(CheckQueue::MAX_SUBMIT_BYTES - 255, 0)]);
    prop_assert_eq!(queue.submit(over, Instant::now(), reply), Err(NotNowReason::Busy));
    let whole_txs = vec![(CheckQueue::MAX_SUBMIT_BYTES - 256, 0)];
    let (reply, receiver) = oneshot::channel();
    let whole = queue_submissions(next_submit + 1, &whole_txs);
    prop_assert_eq!(queue.submit(whole, Instant::now(), reply), Ok(()));
    submits.push_back(LiveSubmit {
        tag: next_submit + 1,
        bytes: queue_bytes(&whole_txs),
        txs: whole_txs,
        reply: receiver,
    });
    let (reply, _receiver) = oneshot::channel();
    let more = queue_submissions(next_submit + 2, &[(0, 0)]);
    prop_assert_eq!(queue.submit(more, Instant::now(), reply), Err(NotNowReason::Busy));

    // Once stopped, the queue refuses submissions, gives no job, and drops the queued ones.
    queue.stop();
    let (reply, _receiver) = oneshot::channel();
    let late = queue_submissions(next_submit + 3, &[(0, 0)]);
    prop_assert_eq!(queue.submit(late, Instant::now(), reply), Err(NotNowReason::Stopping));
    queue.recheck(recheck_batch(next_recheck));
    prop_assert!(queue.next().is_none());
    for mut job in submits {
        prop_assert!(
            matches!(job.reply.try_recv(), Err(oneshot::error::TryRecvError::Closed)),
            "submission {} outlived the stop",
            job.tag
        );
    }
    Ok(())
}

proptest! {
    /// The check queue's contract, on what submitters and workers see. A submission is refused
    /// `Busy` exactly when it would take the submissions still waited on past
    /// [`CheckQueue::MAX_SUBMIT_BYTES`], so those of submitters that stopped waiting never hold
    /// the queue full. Live submissions and rechecks come out in order, never two of a kind in a
    /// row while the other kind waits. Once stopped, the queue refuses submissions `Stopping`,
    /// gives no job, and drops the queued ones.
    #[test]
    fn check_queue_bounds_and_fairness(ops in prop::collection::vec(queue_op(), 1..48)) {
        check_queue(ops)?;
    }
}
