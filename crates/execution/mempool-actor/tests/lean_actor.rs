//! Differential test: the pool actor against the Lean model of it in `lean/mempool`
//! (`Mempool/Actor.lean`), on random runs.
//!
//! The model is the one its proofs are about. It runs as a process that reads one JSON message
//! per line and answers each with what it derived. This test drives a real mempool, started
//! with one check worker on a test chain, and the model through the same steps: submissions
//! (signed transactions and their validity predicates), resubmissions that take the read
//! table's fast path, new blocks, reorgs, walks the pool loses, builds on any block, and
//! reports, fresh and stale. After each step it compares every verdict, every build view (its
//! parent, sequence, ordered Ready transactions and keyed successors with standings and
//! unmet conditions), the wakes of the last view on every state key, and the read table
//! (`get`, `by_sender`, `page`, `len`, `head`), and the actor audits its pool and read table.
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
//! a check that panics, a state read that fails, and a node that panics serving state.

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
    time::{Duration, Instant},
};

use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::{BlockNumHash, eip2718::Encodable2718};
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use base_mempool::{
    AccountState, Block, BudgetLimits, Change, Changes, ConditionSource, Config, Env, Key, LaneKey,
    Op, PoolRefusal, Status, StorageSlot, Unmet,
};
use base_mempool_actor::{
    BuildAttributes, ChainBlock, ChainSource, CheckJob, CheckQueue, Failure, Mempool,
    MempoolConfig, Refusal, Report, Threads, Verdict,
};
use base_mempool_check::{
    Check, CheckConfig, CheckRefusal, Head, PooledTx, State, StateError, Submission,
    SubmittedPredicate, Validity, ValidityError,
};
use parking_lot::{Condvar, Mutex};
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::sync::oneshot;

const CHAIN_ID: u64 = 8453;
const SENDERS: usize = 3;
/// Nonces signed per sender.
const NONCES: u64 = 8;
/// Max fee and max priority fee of each signed version of a nonce: each replaces the one before.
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
type PredicateSpec = (usize, Op, usize);

fn pred_value(subject: usize, value: usize) -> U256 {
    match subject {
        0..3 => U256::from(value % 5),
        3..6 => U256::from(BALANCES[value % BALANCES.len()]),
        _ => U256::from(value % 7),
    }
}

/// What a submission sends: a transaction of the corpus, the last block its predicates allow,
/// and its other predicates.
type Pick = (usize, u64, Vec<PredicateSpec>);

/// The predicates a submission carries: its tag, the block-number bound every transaction with
/// predicates needs, then `specs`.
fn predicates(index: usize, expiry: u64, specs: &[PredicateSpec]) -> Vec<SubmittedPredicate> {
    let tag = SubmittedPredicate::Storage {
        address: TAGS,
        slot: U256::from(index),
        mask: U256::MAX,
        op: Op::Ge,
        value: U256::ZERO,
    };
    let bound = SubmittedPredicate::BlockNumber { op: Op::Le, value: U256::from(expiry) };
    let rest = specs.iter().map(|&(subject, op, value)| {
        let value = pred_value(subject, value);
        match subject {
            0..3 => SubmittedPredicate::Storage {
                address: CONTRACT,
                slot: U256::from(subject),
                mask: U256::MAX,
                op,
                value,
            },
            3..6 => SubmittedPredicate::Balance { address: address(subject - 3), op, value },
            _ => SubmittedPredicate::Nonce { address: address(subject - 6), op, value },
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

fn tx_json(index: usize, expiry: u64, specs: &[PredicateSpec]) -> Value {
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
        "max_fee_per_gas": tx.fees.0.to_string(),
        "max_priority_fee_per_gas": tx.fees.1.to_string(),
        "gas": GAS,
        "value": "0",
        "coinbase_tip": "0",
        "size": tx.raw.len(),
        "l1": 0,
        "first": 0,
        "last": null,
        "predicates": predicates,
    })
}

fn submission(index: usize, expiry: u64, specs: &[PredicateSpec]) -> Submission {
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
    base_fee_per_gas: u64,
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
    /// Every read goes on, held or not: the run is tearing down.
    freed: bool,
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
    /// Reading this account fails, on every state the chain serves, until a test clears it.
    unavailable_account: Mutex<Option<Address>>,
    /// Serving state panics.
    panic_state: AtomicBool,
    failed_opens: Mutex<usize>,
    fail_next_account: AtomicBool,
}

impl TestChain {
    fn calls(&self) -> usize {
        self.log.lock().len()
    }

    fn hold(&self, calls: usize) {
        *self.gate.lock() = Gate { hold: calls, ..Gate::default() };
    }

    /// How long [`Self::wait_held`] waits for a read to reach the gate before it fails.
    const HOLD_TIMEOUT: Duration = Duration::from_secs(5);

    /// Waits until a held read waits for its release, and fails instead of hanging when none
    /// comes within [`Self::HOLD_TIMEOUT`].
    fn wait_held(&self) -> Result<(), TestCaseError> {
        let deadline = Instant::now() + Self::HOLD_TIMEOUT;
        let mut gate = self.gate.lock();
        while gate.entered == gate.passed {
            if self.gate_moved.wait_until(&mut gate, deadline).timed_out()
                && gate.entered == gate.passed
            {
                return Err(TestCaseError::fail(format!(
                    "no state read reached the gate within {:?}",
                    Self::HOLD_TIMEOUT
                )));
            }
        }
        Ok(())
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

    /// Lets every read go on, a held one included, without waiting: a run that ends early must
    /// not leave its check worker parked at the gate, or joining it hangs.
    fn free(&self) {
        let mut gate = self.gate.lock();
        gate.hold = 0;
        gate.freed = true;
        self.gate_moved.notify_all();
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
    unavailable_account: Option<Address>,
}

impl State for TestState {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        assert!(self.panic_account != Some(address), "test fault: reading this account panics");
        if self.unavailable_account == Some(address) {
            return Err(StateError("test fault: account unavailable".into()));
        }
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
            while !gate.open && !gate.freed {
                self.gate_moved.wait(&mut gate);
            }
            gate.open = false;
            gate.passed += 1;
            self.gate_moved.notify_all();
        }
        drop(gate);
        let mut remaining = self.failed_opens.lock();
        if *remaining != 0 {
            *remaining -= 1;
            return Err(StateError("test fault: provider unavailable".into()));
        }
        drop(remaining);
        let world = self.world(id);
        Ok(Box::new(TestState {
            world,
            call,
            log: Arc::clone(&self.log),
            panic_account: self.panic_account,
            unavailable_account: if self.fail_next_account.swap(false, Ordering::Relaxed) {
                Some(address(0))
            } else {
                *self.unavailable_account.lock()
            },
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
    base_fee_per_gas: usize,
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
        base_fee_per_gas: world.base_fee_per_gas,
        prices: head.prices(),
        rules: UPGRADE as u64,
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

fn world_json(world: &World, env: &Env) -> Value {
    let accounts: Vec<Value> = (0..SENDERS)
        .map(|s| json!([s, world.balances[s].to_string(), world.nonces[s], 0]))
        .collect();
    let storage: Vec<Value> =
        (0..SLOTS).map(|s| json!([s, world.storage[s as usize].to::<u64>()])).collect();
    json!({ "accounts": accounts, "storage": storage, "env": env_json(env) })
}

/// Every transaction of a run carries predicates and uses the validity budget, so the regular
/// budget only sets the ring's retain cap with it: both budgets, 7,400 bytes. Blocks that include
/// more trim the ring, and a reorg through them does not recheck what was trimmed.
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

fn address_index(account: Address) -> usize {
    (0..SENDERS).find(|&i| address(i) == account).expect("a corpus sender")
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

fn verdict_str(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Held => "held".into(),
        Verdict::Refused(Refusal::Pool(why)) => format!("refused:pool:{}", pool_refusal_str(*why)),
        Verdict::Refused(Refusal::Check(why)) => {
            let detail = match why {
                CheckRefusal::Validity(ValidityError::MissingExpiry) => "missing_expiry".into(),
                CheckRefusal::Validity(ValidityError::Expired { index, bound }) => {
                    format!("expired:{index}:{bound}")
                }
                CheckRefusal::Validity(ValidityError::ExpiryTooFar { index, bound }) => {
                    format!("expiry_too_far:{index}:{bound}")
                }
                CheckRefusal::NonceTooLow { nonce, next_nonce } => {
                    format!("nonce_too_low:{nonce}:{next_nonce}")
                }
                CheckRefusal::InsufficientFunds { account, balance, cost } => {
                    format!("insufficient_funds:{}:{balance}:{cost}", address_index(*account))
                }
                other => format!("{other:?}"),
            };
            format!("refused:check:{detail}")
        }
        Verdict::Failed(why) => format!("failed:{why:?}"),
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
    Submit(Vec<(usize, i64, Vec<PredicateSpec>)>),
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
    /// the actor rechecks them at the new head.
    StaleRecheck {
        depth: usize,
        edits: Edits,
    },
    /// A build `dt` milliseconds after its parent, at the parent's base fee or one of
    /// [`BASE_FEES`].
    Build {
        at: BuildAt,
        dt: u64,
        base_fee_per_gas: Option<usize>,
    },
    Report {
        stale: bool,
        rejected: Vec<usize>,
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
        Self::configured(chain, with_model, NonZeroUsize::MIN, pool_config())
    }

    fn configured(chain: TestChain, with_model: bool, workers: NonZeroUsize, pool: Config) -> Self {
        let start = World {
            balances: [U256::from(START_BALANCE); SENDERS],
            nonces: [0; SENDERS],
            storage: [U256::ZERO; SLOTS as usize],
            number: 0,
            timestamp_ms: 2_000,
            base_fee_per_gas: 10,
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
            "block_interval_ms": head.block_interval_ms(), "one_time_id_expiries": [],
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
        let config = MempoolConfig { pool, check: CheckConfig::new(CHAIN_ID), workers };
        let (mempool, threads) = Mempool::start(config, Arc::clone(&chain) as _).unwrap();
        let mut lean = with_model.then(Lean::spawn);
        let init = json!({ "op": "actor", "config": config_json(&pool), "start": start_json });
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
        world.base_fee_per_gas = BASE_FEES[edits.base_fee_per_gas];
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
            "block_interval_ms": head.block_interval_ms(), "one_time_id_expiries": [],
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
                "msg": "rechecked", "head": call.at, "index": 0, "order": call.tags,
            }));
            let passed = ids(&answer["passed"]);
            let at_head = answer["head"] == json!(call.at);
            let tags: Vec<u64> = call.tags.iter().map(|tag| *tag as u64).collect();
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
                self.chain.wait_held()?;
                let id = self.add_block(self.head(), &Edits::default(), true);
                self.canonical.push(id);
                self.set_head(id);
                self.chain_changed();
                self.audit()?;
                self.chain.release();
                self.settle(from, false)
            }
            Step::Build { at, dt, base_fee_per_gas } => {
                self.build(at, dt, base_fee_per_gas)?;
                self.settle(from, false)
            }
            Step::Report { stale, rejected } => {
                if rejected.is_empty() {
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
                let rejected = pick(&rejected);
                self.send_model(json!({
                    "msg": "report", "parent": parent, "rejected": rejected,
                }));
                self.mempool.report(Report {
                    parent: b256(parent),
                    rejected: rejected.iter().map(|i| corpus()[*i].hash).collect(),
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
        base_fee_per_gas: Option<usize>,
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
            .map_or((0, 0), |(_, world)| (world.timestamp_ms, world.base_fee_per_gas));
        let timestamp_ms = parent_ms + dt;
        let base_fee_per_gas = base_fee_per_gas.map_or(parent_fee, |index| BASE_FEES[index]);
        let holds = self.holds();
        let answer = self.send_model(json!({
            "msg": "build", "head": self.head(), "holds": holds, "parent": parent,
            "timestamp": timestamp_ms, "base_fee_per_gas": base_fee_per_gas,
        }));
        let view =
            self.mempool.build(b256(parent), BuildAttributes { timestamp_ms, base_fee_per_gas });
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
                let mut successors = view.successors;
                for entry in expected["successors"].as_array().unwrap() {
                    let lane = LaneKey::Nonce(address(u(&entry["sender"]) as usize));
                    let key = (lane, u(&entry["nonce"]));
                    let Some(candidate) = successors.remove(&key) else {
                        return Err(TestCaseError::fail(format!("missing successor {key:?}")));
                    };
                    let st = &entry["standing"];
                    prop_assert_eq!(candidate.lane, lane);
                    prop_assert_eq!(id_of(candidate.tx.hash()), u(&st[0]));
                    prop_assert_eq!(candidate.standing.ready, entry["ready"].as_bool().unwrap());
                    let rank = st[1].as_str().unwrap().parse::<i128>().unwrap();
                    prop_assert_eq!(candidate.standing.rank, rank);
                    prop_assert_eq!(candidate.standing.arrival, Reverse(u(&st[2])));
                    prop_assert_eq!(candidate.standing.nonce, Reverse(u(&st[3])));
                    let mut unmet = Unmet::default();
                    for (i, bit) in entry["unmet"].as_array().unwrap().iter().enumerate() {
                        if bit.as_bool().unwrap() {
                            unmet.insert(i);
                        }
                    }
                    prop_assert_eq!(candidate.unmet, unmet);
                }
                prop_assert!(successors.is_empty(), "extra successors: {:?}", successors.keys());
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
/// proptest shrinks a case, so no run leaves its actor and check worker behind. It frees the gate
/// first, so a check worker held there by a step that failed midway goes on and can be joined.
impl Drop for Run {
    fn drop(&mut self) {
        self.chain.free();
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
fn predicate_specs() -> impl Strategy<Value = Vec<PredicateSpec>> {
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
        .prop_map(|(balances, storage, includes, base_fee_per_gas)| Edits {
            balances,
            storage,
            includes,
            base_fee_per_gas,
        })
}

/// A transaction of the corpus, mostly with a block-number bound the check accepts, sometimes
/// one already passed or too far ahead.
fn tx_pick() -> impl Strategy<Value = (usize, i64, Vec<PredicateSpec>)> {
    (
        (0..SENDERS, 0..NONCES, 0..FEES.len()),
        prop_oneof![1 => Just(-1i64), 3 => 0..4i64, 6 => 4..31i64, 1 => Just(31i64)],
        predicate_specs(),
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
            .prop_map(|(at, dt, base_fee_per_gas)| Step::Build { at, dt, base_fee_per_gas }),
        1 => (
            any::<bool>(),
            prop::collection::vec(any::<usize>(), 0..2),
        )
            .prop_map(|(stale, rejected)| Step::Report { stale, rejected }),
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

/// Nonce 0 is Ready, 1 waits for storage, 2 has its own unmet predicate and 3 has none.
/// Nonces 4 and 5 are first behind a gap, then unfunded: the balance covers four at 630,000 each.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn actor_matches_lean_model_successors() {
    let pool = Config {
        validity: BudgetLimits { max_count: 6, max_bytes: 6 * 2_100 },
        max_account_txs: 6.try_into().unwrap(),
        ..pool_config()
    };
    let mut run = Run::configured(TestChain::default(), true, NonZeroUsize::MIN, pool);
    let pick = |nonce| {
        let specs = match nonce {
            1 => vec![(0, Op::Ge, 1)],
            2 => vec![(1, Op::Ge, 2)],
            _ => Vec::new(),
        };
        (corpus_index(0, nonce, 1), 30, specs)
    };
    let build = || Step::Build { at: BuildAt::Head, dt: 2_000, base_fee_per_gas: None };
    run.step(Step::Submit([0, 1, 2, 4, 5].into_iter().map(pick).collect())).unwrap();
    run.step(build()).unwrap();
    assert_eq!(run.pooled().len(), 5);
    let successors = run.model["view"]["successors"].as_array().unwrap();
    assert_eq!(successors.len(), 1);
    assert_eq!(u(&successors[0]["nonce"]), 2);

    run.step(Step::Submit(vec![pick(3)])).unwrap();
    run.step(build()).unwrap();
    assert_eq!(run.pooled().len(), 6);
    let view = &run.model["view"];
    assert_eq!(view["txs"].as_array().unwrap().len(), 1);
    assert_eq!(u(&view["txs"][0][3]), 0);
    let mut nonces: Vec<_> =
        view["successors"].as_array().unwrap().iter().map(|entry| u(&entry["nonce"])).collect();
    nonces.sort_unstable();
    assert_eq!(nonces, [2, 3]);
    run.stop();
}

/// Blocks that include more than the ring's retain cap trim it: two blocks of three
/// transactions of four predicates each, about 6,100 bytes a block against a cap of 7,400, trim
/// the first one, so a lost walk through both rechecks the second one's alone. The random runs
/// rarely include that much before a reorg.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn actor_matches_lean_model_past_the_retain_cap() {
    let specs = vec![(0, Op::Ge, 0), (3, Op::Ge, 0)];
    let mut run = Run::start(TestChain::default(), true);
    let mut steps = Vec::new();
    for nonces in [0..3, 3..6] {
        let txs = nonces.map(|nonce| (corpus_index(0, nonce, 0), 30, specs.clone())).collect();
        let edits = Edits { includes: vec![(0, 3)], ..Edits::default() };
        steps.extend([Step::Submit(txs), Step::Extend(edits)]);
    }
    steps.push(Step::Lost { depth: 3, edits: Edits::default() });
    for step in steps {
        let described = format!("{step:?}");
        run.step(step).unwrap_or_else(|error| panic!("after {described}: {error}"));
    }
    run.stop();
}

/// A submission whose check reads state at a head the pool has left is rechecked at the
/// new head, at most twice, then answered `HeadMoving`. Moving the head once under the check
/// gets it held at the new head.
#[test]
fn stale_check_retries_are_bounded() {
    for (moves, expected) in [(1, Verdict::Held), (3, Verdict::Failed(Failure::HeadMoving))] {
        let mut run = Run::start(TestChain::default(), false);
        run.chain.hold(moves);
        let mempool = run.mempool.clone();
        let submitter = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            runtime.block_on(mempool.submit(vec![submission(corpus_index(0, 0, 0), 10, &[])]))
        });
        for _ in 0..moves {
            run.chain.wait_held().unwrap();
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

/// Hold one job across a head change while its sibling finishes. A fast-path hit between
/// unknowns must not shift the answers returned by either worker.
#[test]
fn concurrent_jobs_preserve_submission_order() {
    let mut run =
        Run::configured(TestChain::default(), false, NonZeroUsize::new(2).unwrap(), pool_config());
    let tx = |sender| submission(corpus_index(sender, 0, 0), 10, &[]);
    assert_eq!(run.runtime.block_on(run.mempool.submit(vec![tx(2)])), [Verdict::Held]);
    let mut batch = vec![tx(0)];
    let mut expected = vec![Verdict::Held];
    for _ in 1..Mempool::ADMIT_BATCH {
        batch.push(Submission {
            raw: sentinel().clone(),
            sender: None,
            validity: Validity::default(),
        });
        expected.push(Verdict::Refused(Refusal::Check(CheckRefusal::NonceTooLow {
            nonce: 0,
            next_nonce: 1,
        })));
    }
    batch.insert(2, tx(2));
    expected.insert(2, Verdict::Held);
    batch.push(tx(1));
    expected.push(Verdict::Held);

    run.chain.hold(1);
    let mempool = run.mempool.clone();
    let submitter = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(mempool.submit(batch))
    });
    run.chain.wait_held().unwrap();
    let deadline = Instant::now() + TestChain::HOLD_TIMEOUT;
    while run.mempool.len() < 2 {
        assert!(Instant::now() < deadline, "the other job did not finish");
        std::thread::yield_now();
    }
    let id = run.add_block(run.head(), &Edits::default(), true);
    run.set_head(id);
    run.mempool.chain_changed();
    run.audit().unwrap();
    run.chain.release();
    assert_eq!(submitter.join().unwrap(), expected);
    for sender in 0..SENDERS {
        assert!(run.mempool.get(&corpus()[corpus_index(sender, 0, 0)].hash).is_some());
    }
    run.audit().unwrap();
    run.stop();
}

/// A panic or a failed state read fails only its own submission and the pool goes on.
#[test]
fn check_failures_are_isolated_per_submission() {
    let chain = TestChain {
        panic_account: Some(address(1)),
        unavailable_account: Mutex::new(Some(address(2))),
        ..TestChain::default()
    };
    let run = Run::start(chain, false);
    let verdicts = run.runtime.block_on(run.mempool.submit(vec![
        submission(corpus_index(1, 0, 0), 10, &[]),
        submission(corpus_index(0, 0, 0), 10, &[]),
        submission(corpus_index(2, 0, 0), 10, &[]),
    ]));
    assert_eq!(
        verdicts,
        [
            Verdict::Failed(Failure::CheckPanicked),
            Verdict::Held,
            Verdict::Failed(Failure::StateUnavailable)
        ]
    );
    assert_eq!(run.mempool.len(), 1);
    assert_eq!(run.mempool.audit().map(|audit| audit.is_ok()), Some(true));
    run.stop();
}

/// Losing the path to the next head forces a full recheck. Neither a failed provider open
/// nor one failed account read is a reason to lose a previously held transaction.
#[test]
fn transient_read_during_resync() {
    for (failed_opens, account_fault) in [(1, false), (0, true), (2, false)] {
        let mut run = Run::start(TestChain::default(), false);
        let txs = [0, 1].map(|sender| submission(corpus_index(sender, 0, 0), 10, &[]));
        let hashes = txs.each_ref().map(|tx| alloy_primitives::keccak256(&tx.raw));
        let verdicts = run.runtime.block_on(run.mempool.submit(txs.into()));
        assert_eq!(verdicts, [Verdict::Held, Verdict::Held]);
        run.fork(1, &Edits::default(), false);
        let id = run.add_block(run.head(), &Edits::default(), true);
        run.canonical.push(id);
        run.set_head(id);
        *run.chain.failed_opens.lock() = failed_opens;
        run.chain.fail_next_account.store(account_fault, Ordering::Relaxed);
        run.chain_changed();
        run.audit().unwrap();
        run.quiesce().unwrap();
        assert_eq!(*run.chain.failed_opens.lock(), 0);
        assert!(!run.chain.fail_next_account.load(Ordering::Relaxed));
        assert_eq!(run.mempool.head().id().hash, b256(id));
        let mut reload = Box::pin(run.mempool.reload_asked());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert_eq!(reload.as_mut().poll(&mut cx).is_ready(), failed_opens == 2);
        drop(reload);
        for hash in hashes {
            assert_eq!(run.mempool.get(&hash).is_some(), failed_opens < 2);
        }
        run.stop();
    }
}

/// A recheck whose state read keeps failing for one of its transactions, on the first provider
/// and on the fresh one, drops only that one and asks for a reload. The others come back as new
/// arrivals in the order the worker checked them, which its reads of their tag slots log: the
/// failing sender's account read comes before its tag, so it logs none.
#[test]
fn persistent_partial_read_failure_on_recheck_keeps_the_rest_in_order() {
    let mut run = Run::start(TestChain::default(), false);
    let indices = [0, 1, 2].map(|sender| corpus_index(sender, 0, 0));
    let txs = indices.map(|index| submission(index, 10, &[]));
    let verdicts = run.runtime.block_on(run.mempool.submit(txs.into()));
    assert_eq!(verdicts, [Verdict::Held, Verdict::Held, Verdict::Held]);

    // A walk the pool loses: it resyncs, rechecking all three in one batch.
    run.fork(1, &Edits::default(), false);
    let id = run.add_block(run.head(), &Edits::default(), true);
    run.canonical.push(id);
    run.set_head(id);
    let from = run.chain.calls();
    *run.chain.unavailable_account.lock() = Some(address(1));
    run.chain_changed();
    run.audit().unwrap();
    run.quiesce().unwrap();

    let calls: Vec<StateCall> =
        run.chain.log.lock()[from..].iter().filter(|call| !call.sentinel).cloned().collect();
    assert_eq!(calls.len(), 2, "one open for the batch, one retry for its failed read: {calls:?}");
    assert!(calls.iter().all(|call| call.at == id));
    let checked = calls[0].tags.clone();
    let mut survivors = checked.clone();
    survivors.sort_unstable();
    assert_eq!(survivors, [indices[0], indices[2]], "the batch checked the other two");
    assert!(calls[1].tags.is_empty(), "the retry rereads only the failing account");

    let mut reload = Box::pin(run.mempool.reload_asked());
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(reload.as_mut().poll(&mut cx).is_ready(), "a failed recheck read asks for a reload");
    drop(reload);
    assert_eq!(run.mempool.len(), 2);
    assert!(run.mempool.get(&corpus()[indices[1]].hash).is_none());
    run.audit().unwrap();

    let world = run.chain.world(id);
    let attributes = BuildAttributes {
        timestamp_ms: world.timestamp_ms + 2_000,
        base_fee_per_gas: world.base_fee_per_gas,
    };
    let view = run.mempool.build(b256(id), attributes).expect("a view on the head");
    let arrival = |index: usize| {
        let hash = corpus()[index].hash;
        let candidate = view.txs.iter().find(|c| c.tx.hash() == hash).expect("in the view");
        let Reverse(arrival) = candidate.standing.arrival;
        arrival
    };
    assert!(arrival(checked[0]) < arrival(checked[1]), "readmitted in checked order");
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
    assert_eq!(verdicts, [Verdict::Failed(Failure::Stopping)]);
    assert!(run.mempool.audit().is_none());
    assert!(run.threads.take().unwrap().join().is_err());
}

/// One call on a [`CheckQueue`].
#[derive(Debug, Clone)]
enum QueueOp {
    /// A submission of one transaction, tagged with its order among the run's submissions.
    Submit,
    /// The caller of a queued submission, picked by index, stops waiting.
    Cancel(usize),
    /// A batch of pooled transactions to recheck, distinct from every other batch of the run.
    Recheck,
    Next,
}

/// The kind of a job a worker took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Submit,
    Recheck,
}

/// The submission tagged `tag`: one transaction whose claimed sender, which the queue never
/// reads, is the tag.
fn queue_submission(tag: u64) -> Vec<Submission> {
    let sender = Address::left_padding_from(&tag.to_be_bytes());
    vec![Submission { raw: Bytes::new(), sender: Some(sender), validity: Validity::default() }]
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

/// The recheck batch tagged `tag`: one pooled transaction of the corpus, the tag's, so the
/// batches of a run, fewer than the corpus, all differ.
fn recheck_batch(tag: usize) -> Vec<Arc<PooledTx>> {
    vec![Arc::clone(&pooled_corpus()[tag])]
}

fn queue_op() -> impl Strategy<Value = QueueOp> {
    prop_oneof![
        3 => Just(QueueOp::Submit),
        1 => any::<usize>().prop_map(QueueOp::Cancel),
        2 => Just(QueueOp::Recheck),
        4 => Just(QueueOp::Next),
    ]
}

/// Runs `ops` on a fresh [`CheckQueue`] and checks it against a model of its contract: the
/// queued submissions in order, each with its caller's receiver until that caller stops waiting,
/// and the queued rechecks in order.
fn check_queue(ops: Vec<QueueOp>) -> Result<(), TestCaseError> {
    let queue = CheckQueue::default();
    let mut submits: VecDeque<(u64, Option<oneshot::Receiver<Vec<Verdict>>>)> = VecDeque::new();
    let mut rechecks: VecDeque<usize> = VecDeque::new();
    let mut last: Option<JobKind> = None;
    let (mut next_submit, mut next_recheck) = (0_u64, 0_usize);
    for op in ops {
        match op {
            QueueOp::Submit => {
                let (reply, receiver) = oneshot::channel();
                prop_assert!(queue.submit(queue_submission(next_submit), Instant::now(), reply));
                // Each submission drops the queued ones whose callers stopped waiting.
                submits.retain(|(_, receiver)| receiver.is_some());
                submits.push_back((next_submit, Some(receiver)));
                next_submit += 1;
            }
            QueueOp::Cancel(pick) => {
                let live = submits.iter().filter(|(_, receiver)| receiver.is_some()).count();
                if live > 0 {
                    let mut waiting = submits.iter_mut().filter(|(_, receiver)| receiver.is_some());
                    waiting.nth(pick % live).unwrap().1 = None;
                }
            }
            QueueOp::Recheck => {
                queue.recheck(recheck_batch(next_recheck));
                rechecks.push_back(next_recheck);
                next_recheck += 1;
            }
            // With nothing queued, a worker would wait forever.
            QueueOp::Next if submits.is_empty() && rechecks.is_empty() => {}
            QueueOp::Next => {
                let (submits_waited, rechecks_waited) = (!submits.is_empty(), !rechecks.is_empty());
                let (kind, other_waited) = match queue.next() {
                    Some(CheckJob::Recheck { txs }) => {
                        let tag = rechecks.pop_front();
                        prop_assert!(tag.is_some(), "a recheck nobody queued");
                        let hashes = |txs: &[Arc<PooledTx>]| -> Vec<TxHash> {
                            txs.iter().map(|tx| tx.hash()).collect()
                        };
                        prop_assert_eq!(
                            hashes(&txs),
                            hashes(&recheck_batch(tag.unwrap())),
                            "rechecks out of order"
                        );
                        (JobKind::Recheck, submits_waited)
                    }
                    Some(CheckJob::Submit { txs, reply, .. }) => {
                        let expected = submits.pop_front();
                        prop_assert!(expected.is_some(), "a submission nobody queued");
                        let (tag, receiver) = expected.unwrap();
                        prop_assert_eq!(txs, queue_submission(tag), "submissions out of order");
                        prop_assert_eq!(reply.is_closed(), receiver.is_none());
                        (JobKind::Submit, rechecks_waited)
                    }
                    None => return Err(TestCaseError::fail("no job while jobs wait")),
                };
                prop_assert!(
                    !(last == Some(kind) && other_waited),
                    "two jobs of a kind in a row while the other kind waits"
                );
                last = Some(kind);
            }
        }
    }

    // Once stopped, the queue refuses submissions, gives no job, and drops the queued ones.
    queue.stop();
    let (reply, _receiver) = oneshot::channel();
    prop_assert!(!queue.submit(queue_submission(next_submit), Instant::now(), reply));
    queue.recheck(recheck_batch(next_recheck));
    prop_assert!(queue.next().is_none());
    for (tag, receiver) in submits {
        if let Some(mut receiver) = receiver {
            prop_assert!(
                matches!(receiver.try_recv(), Err(oneshot::error::TryRecvError::Closed)),
                "submission {} outlived the stop",
                tag
            );
        }
    }
    Ok(())
}

proptest! {
    /// The check queue's contract, on what callers and workers see. Submissions and rechecks
    /// come out in order, never two of a kind in a row while the other kind waits. A submission
    /// drops the queued ones whose callers stopped waiting, so a worker never takes them after
    /// it. Once stopped, the queue refuses submissions, gives no job, and drops the queued ones.
    #[test]
    fn check_queue_fairness_and_purge(ops in prop::collection::vec(queue_op(), 1..48)) {
        check_queue(ops)?;
    }
}
