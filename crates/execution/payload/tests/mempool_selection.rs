//! Property test: the builder's pick from the mempool ([`MempoolSelection`]) against a naive
//! oracle that keeps the whole state of the block and rescans every pooled transaction on each
//! write.
//!
//! Each case starts a real mempool on a one-block test chain, submits random lanes of signed
//! transactions whose validity predicates read a few storage slots and accounts, and asks for a
//! build view. The oracle derives on its own, from the parent state alone, which transactions are
//! Ready, which are wakeable and the condition each waits on, and the standing of each. Then a
//! random block runs through the selection and the oracle side by side: system writes before the
//! pool transactions, then for each candidate either a lane skip or a write set, with accounts
//! created and destroyed in one transaction, and the same keys moved back and forth.
//!
//! After every step the test checks that the selection pops what the oracle pops, that its
//! conditions read the block's state as the full state does, that a lane comes out in nonce order
//! with earlier nonces popped first or consumed by writes, and that `explains_evm_failure` marks
//! every funds or nonce failure an earlier write of the block caused as explained, and no other.
//! Transactions submitted after the view are never woken. Each case draws the block's base fee
//! from two values, so woken standings cross from the squeezed band of the rank to the flat band.
//!
//! The same cases, run by `selection_matches_lean_model`, also drive the Lean model of the
//! selection in `lean/mempool` (`Mempool/Selection.lean`), the one its proofs are about, as a
//! process that reads one JSON message per line. It gets the view, the base fee and the actor's
//! wake records, those set after the view included, then every write, skip and pop, and every
//! `explains_evm_failure` and `conditions_hold` question the selection gets, and the test
//! compares each answer. That test is ignored by default because it needs the model built: run
//! `lean/mempool/check.sh`.
//!
//! The same cases also run in repark mode (`repark_matches_*`), where the harness does what the
//! builder does with a candidate whose conditions a write of the block falsified: it reparks it on
//! the selection's `first_unmet` condition, and it reports every transaction it includes to
//! `MempoolSelection::advance`. The oracle then rescans, on each pop, every transaction submitted
//! before the view, with no queue of its own and whatever its standing at the parent: each pop must
//! be the best of every one whose conditions hold on the full state, whose nonce matches its
//! lane's committed nonce and that was funded and paid the base fee at the parent. Its first unmet
//! condition must be the full state's, a candidate comes up again only after a write met the
//! condition it was reparked on, and once the selection is empty nothing is left eligible. A
//! transaction behind a Parked head becomes eligible when a write reaches its nonce and its
//! conditions hold, even when another account consumed its predecessors' nonces. With
//! the Lean model, the independent spec of `Mempool/Selection/Eligibility.lean` gets every write
//! and every check of the same trace and predicts each check's answer and rearmed condition, that
//! no check is stale, and that nothing is left available. `rearming_case` is a fixed trace of
//! the same harness where lane heads fail, rearm and fail again on another condition while the
//! transactions behind them wait, and `dormant_case` one where the transactions behind a Parked
//! lane head have their conditions met before the head is woken, or only after it is in.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    io::{BufRead, BufReader, Write},
    num::NonZeroUsize,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, OnceLock},
    time::Duration,
};

use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::{BlockNumHash, eip2718::Encodable2718};
use alloy_evm::InvalidTxError;
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_consensus::Predeploys;
use base_common_evm::{BaseTransactionError, BaseUpgrade, L1BlockInfo};
use base_common_l1_fees::L1FeeParams;
use base_execution_payload_builder::MempoolSelection;
use base_mempool::{
    AccountState, Block, BudgetLimits, Changes, Condition, Conditional, Config, Env, Field, Key,
    LaneKey, Op, Standing, Status, StorageSlot, Test,
};
use base_mempool_actor::{
    BuildAttributes, ChainBlock, ChainSource, Mempool, MempoolConfig, Threads, Verdict,
};
use base_mempool_check::{
    CheckConfig, Head, State, StateError, Submission, SubmittedPredicate, Validity,
};
use proptest::prelude::*;
use revm::{
    context::result::InvalidTransaction,
    database::{
        AccountStatus as TransitionStatus, StorageWithOriginalValues, TransitionAccount,
        TransitionState, states::StorageSlot as TransitionSlot,
    },
    state::{Account, AccountInfo, Bytecode, EvmState, EvmStorageSlot},
};
use serde_json::{Value, json};

const CHAIN_ID: u64 = 8453;
const SENDERS: usize = 4;
/// The sender whose lane may arrive after the view: the selection must never wake it.
const LATE: usize = SENDERS - 1;
const NONCES: u64 = 3;
/// Max priority fee and max fee of each signed version of a nonce, all above every base fee in
/// [`BASE_FEES`].
const FEES: [(u128, u128); 3] = [(2, 40), (7, 15), (12, 30)];
/// The base fees a block may have. A rank is the max priority fee, or the max fee less the base
/// fee when that is lower: at 10 the version `(7, 15)` is squeezed, at 4 it is flat.
const BASE_FEES: [u64; 2] = [10, 4];
const GAS: u64 = 21_000;
const GAS_LIMIT: u64 = 30_000_000;
const UPGRADE: BaseUpgrade = BaseUpgrade::Isthmus;
const PARENT: B256 = B256::repeat_byte(0x01);
const TIMESTAMP_MS: u64 = 2_000;
/// Every predicate set carries this block-number bound: it holds in the block built.
const EXPIRY: u64 = 5;
/// Funds every transaction, so no transaction waits on funds.
const SENDER_BALANCE: u64 = 1_000_000_000_000;

/// The contract whose storage predicates read and blocks write.
const CONTRACT: Address = Address::repeat_byte(0xc0);
const SLOTS: u64 = 4;
/// An account whose balance and nonce predicates read.
const TARGET: Address = Address::repeat_byte(0x7a);
/// An account a transaction may create and destroy: its balance, nonce and slots become zero.
const DOOMED: Address = Address::repeat_byte(0xd0);

/// The L1 fee storage slots whose write explains a lack of funds, and one slot that does not.
const L1_FEE_SLOTS: [U256; 4] = [
    L1BlockInfo::L1_BASE_FEE_SLOT,
    L1BlockInfo::ECOTONE_L1_BLOB_BASE_FEE_SLOT,
    L1BlockInfo::ECOTONE_L1_FEE_SCALARS_SLOT,
    L1BlockInfo::OPERATOR_FEE_SCALARS_SLOT,
];
const L1_OTHER_SLOT: U256 = U256::ZERO;

fn signer(sender: usize) -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::repeat_byte(sender as u8 + 1)).unwrap()
}

fn sender(index: usize) -> Address {
    static ADDRESSES: OnceLock<Vec<Address>> = OnceLock::new();
    ADDRESSES.get_or_init(|| (0..2 * SENDERS).map(|i| signer(i).address()).collect())[index]
}

/// Every transaction a case may submit, by sender, nonce and fee, signed once per test binary.
fn corpus() -> &'static [Bytes] {
    static CORPUS: OnceLock<Vec<Bytes>> = OnceLock::new();
    CORPUS.get_or_init(|| {
        let mut corpus = Vec::new();
        for index in 0..SENDERS {
            let signer = signer(index);
            for nonce in 0..NONCES {
                for (max_priority_fee_per_gas, max_fee_per_gas) in FEES {
                    let tx = TxEip1559 {
                        chain_id: CHAIN_ID,
                        nonce,
                        gas_limit: GAS,
                        max_fee_per_gas,
                        max_priority_fee_per_gas,
                        to: TxKind::Call(Address::repeat_byte(0x99)),
                        ..Default::default()
                    };
                    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
                    corpus
                        .push(TxEnvelope::Eip1559(tx.into_signed(signature)).encoded_2718().into());
                }
            }
        }
        corpus
    })
}

fn raw(sender: usize, nonce: u64, fee: usize) -> &'static Bytes {
    &corpus()[(sender * NONCES as usize + nonce as usize) * FEES.len() + fee]
}

// First-offer traces have no inclusion feedback. Probe nonce failures on accounts without
// candidates so these writes cannot consume a lane outside the first-offer model.
fn nonce_subject(index: usize, repark: bool) -> Address {
    sender(if repark { index } else { SENDERS + index })
}

/// The keys a write may move.
fn write_key(index: usize, repark: bool) -> Key {
    let storage = |address, slot| Key::Storage(StorageSlot { address, slot });
    match index {
        0..4 => storage(CONTRACT, U256::from(index)),
        4 => Key::Balance(TARGET),
        5 => Key::Nonce(TARGET),
        6 => Key::Balance(DOOMED),
        7 => storage(DOOMED, U256::ZERO),
        8..12 => Key::Balance(sender(index - 8)),
        12..16 => Key::Nonce(nonce_subject(index - 12, repark)),
        16..20 => storage(Predeploys::L1_BLOCK_INFO, L1_FEE_SLOTS[index - 16]),
        _ => storage(Predeploys::L1_BLOCK_INFO, L1_OTHER_SLOT),
    }
}
const WRITE_KEYS: usize = 21;

/// A predicate subject: a storage slot, the target's balance or nonce, or the doomed account's
/// balance or slot.
fn predicate(subject: usize, op: Op, value: u64) -> SubmittedPredicate {
    // `< 0` never holds, and the pool refuses a predicate that never holds.
    let value = U256::from(if op == Op::Lt { value.max(1) } else { value });
    match subject {
        0..4 => SubmittedPredicate::Storage {
            address: CONTRACT,
            slot: U256::from(subject),
            mask: U256::MAX,
            op,
            value,
        },
        4 => SubmittedPredicate::Balance { address: TARGET, op, value },
        5 => SubmittedPredicate::Nonce { address: TARGET, op, value },
        6 => SubmittedPredicate::Balance { address: DOOMED, op, value },
        _ => SubmittedPredicate::Storage {
            address: DOOMED,
            slot: U256::ZERO,
            mask: U256::MAX,
            op,
            value,
        },
    }
}

/// The whole state the block reads and writes. A missing key is zero.
#[derive(Debug, Clone, Default)]
struct World(HashMap<Key, U256>);

impl World {
    fn get(&self, key: Key) -> U256 {
        self.0.get(&key).copied().unwrap_or_default()
    }

    fn info(&self, address: Address) -> AccountInfo {
        AccountInfo {
            balance: self.get(Key::Balance(address)),
            nonce: self.get(Key::Nonce(address)).to(),
            ..Default::default()
        }
    }
}

impl State for World {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        let info = self.info(address);
        Ok(AccountState { balance: info.balance, nonce: info.nonce, ..Default::default() })
    }

    fn code(&self, _address: Address) -> Result<Bytes, StateError> {
        Ok(Bytes::new())
    }

    fn storage(&self, slot: StorageSlot) -> Result<U256, StateError> {
        Ok(self.get(Key::Storage(slot)))
    }
}

impl revm::Database for World {
    type Error = Infallible;

    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Infallible> {
        Ok(Some(self.info(address)))
    }

    fn code_by_hash(&mut self, _code_hash: B256) -> Result<Bytecode, Infallible> {
        Ok(Bytecode::default())
    }

    fn storage(&mut self, address: Address, slot: U256) -> Result<U256, Infallible> {
        Ok(self.get(Key::Storage(StorageSlot { address, slot })))
    }

    fn block_hash(&mut self, _number: u64) -> Result<B256, Infallible> {
        Ok(B256::ZERO)
    }
}

/// The test chain: the parent block alone.
#[derive(Debug)]
struct TestChain {
    block: Arc<ChainBlock>,
    world: World,
}

impl ChainSource for TestChain {
    fn head(&self) -> B256 {
        PARENT
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        (hash == PARENT).then(|| Arc::clone(&self.block))
    }

    fn state(&self, _hash: B256) -> Result<Box<dyn State>, StateError> {
        Ok(Box::new(self.world.clone()))
    }
}

fn start(world: World, base_fee_per_gas: u64) -> (Mempool, Threads) {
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
    let id = BlockNumHash { number: 0, hash: PARENT };
    let head = Head::new(id, TIMESTAMP_MS, GAS_LIMIT, UPGRADE, fees).unwrap();
    let env = Env {
        number: 1,
        timestamp_ms: TIMESTAMP_MS,
        base_fee_per_gas,
        prices: head.prices(),
        rules: UPGRADE as u64,
    };
    let block = Block {
        id,
        parent: B256::ZERO,
        changes: Changes::default(),
        txs: Vec::new(),
        one_time_ids: Vec::new(),
    };
    let chain = TestChain { block: Arc::new(ChainBlock::new(block, head, env)), world };
    let pool = Config {
        regular: BudgetLimits { max_count: 64, max_bytes: 1 << 20 },
        validity: BudgetLimits { max_count: 64, max_bytes: 1 << 20 },
        max_account_txs: 8.try_into().unwrap(),
        replacement_bump_percent: 10,
        max_eviction_scan: 8,
    };
    let config =
        MempoolConfig { pool, check: CheckConfig::new(CHAIN_ID), workers: NonZeroUsize::MIN };
    Mempool::start(config, Arc::new(chain)).unwrap()
}

/// The mempool of one case, stopped with its threads joined when the case ends, also on a failed
/// check or while proptest shrinks the case, so no case leaves its actor and check worker behind.
struct Running {
    mempool: Mempool,
    threads: Option<Threads>,
}

impl Running {
    /// Stops the mempool, and fails if one of its threads panicked.
    fn stop(mut self) {
        self.mempool.stop();
        if let Some(threads) = self.threads.take() {
            threads.join().unwrap();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.mempool.stop();
        if let Some(threads) = self.threads.take() {
            let _ = threads.join();
        }
    }
}

/// One transaction of a lane: its fee version and its predicates (subject, comparison, value).
#[derive(Debug, Clone)]
struct TxSpec {
    fee: usize,
    predicates: Vec<(usize, Op, u64)>,
}

/// What the builder does with a candidate whose conditions hold: the failures it asks the
/// selection to explain first (error kind, sender, payer), then whether the EVM fails it, and
/// otherwise its writes (key, value) and whether it creates and destroys [`DOOMED`].
#[derive(Debug, Clone, Default)]
struct StepSpec {
    probes: Vec<(usize, usize, usize)>,
    fails: bool,
    writes: Vec<(usize, u64)>,
    destroy: bool,
}

#[derive(Debug, Clone)]
struct Case {
    storage: [u64; SLOTS as usize],
    target_balance: u64,
    doomed_balance: u64,
    lanes: Vec<Vec<TxSpec>>,
    /// Picks the lane each submission comes from, so arrivals interleave.
    order: Vec<usize>,
    /// Whether [`LATE`]'s lane arrives after the view.
    late: bool,
    /// The block's base fee, one of [`BASE_FEES`].
    base_fee_per_gas: u64,
    system_writes: Vec<(usize, u64)>,
    steps: Vec<StepSpec>,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![Just(Op::Lt), Just(Op::Le), Just(Op::Eq), Just(Op::Ne), Just(Op::Gt), Just(Op::Ge),]
}

fn tx_spec() -> impl Strategy<Value = TxSpec> {
    let subject = prop_oneof![1 => Just(0usize), 2 => 0usize..8];
    let predicates = prop::collection::vec((subject, op(), 0u64..4), 1..=2);
    (0..FEES.len(), prop_oneof![2 => Just(Vec::new()), 3 => predicates])
        .prop_map(|(fee, predicates)| TxSpec { fee, predicates })
}

/// Writes, mostly to the keys predicates read, so that they wake and falsify conditions, and
/// move the same key back and forth.
fn writes() -> impl Strategy<Value = Vec<(usize, u64)>> {
    // Slot 0 of the contract is hot: it moves back and forth between two values most often.
    let key = prop_oneof![2 => Just(0usize), 3 => 0usize..8, 1 => 8..WRITE_KEYS];
    let value = prop_oneof![2 => 0u64..2, 1 => 0u64..4];
    prop::collection::vec((key, value), 0..=6)
}

fn step() -> impl Strategy<Value = StepSpec> {
    (
        prop::collection::vec((0usize..6, 0..SENDERS, 0..SENDERS + 1), 0..=2),
        prop::bool::weighted(0.2),
        writes(),
        prop::bool::weighted(0.2),
    )
        .prop_map(|(probes, fails, writes, destroy)| StepSpec {
            probes,
            fails,
            writes,
            destroy,
        })
}

fn case() -> impl Strategy<Value = Case> {
    (
        [0u64..4, 0u64..4, 0u64..4, 0u64..4],
        0u64..4,
        0u64..4,
        prop::collection::vec(prop::collection::vec(tx_spec(), 0..=NONCES as usize), SENDERS),
        prop::collection::vec(0usize..SENDERS, SENDERS * NONCES as usize),
        any::<bool>(),
        prop::sample::select(BASE_FEES.to_vec()),
        writes(),
        prop::collection::vec(step(), 0..24),
    )
        .prop_map(
            |(
                storage,
                target_balance,
                doomed_balance,
                lanes,
                order,
                late,
                base_fee_per_gas,
                system_writes,
                steps,
            )| {
                Case {
                    storage,
                    target_balance,
                    doomed_balance,
                    lanes,
                    order,
                    late,
                    base_fee_per_gas,
                    system_writes,
                    steps,
                }
            },
        )
}

/// A pooled transaction as the oracle sees it.
#[derive(Debug, Clone)]
struct Tx {
    hash: TxHash,
    /// Its number for the Lean model: its arrival in the pool.
    id: u64,
    /// Least flat rank and squeezed rank offset over its lane prefix, and its arrival (`Terms`).
    terms: (u128, u128, u64),
    lane: LaneKey,
    nonce: u64,
    standing: Standing,
    conditions: Vec<(usize, Condition)>,
    /// Whether its sender could pay its max fee and its max fee covered the base fee, at the
    /// parent: every pooled transaction of these cases is.
    admissible: bool,
}

/// The oracle: the whole state, every pooled transaction, and the selection's contract computed
/// by rescanning them.
#[derive(Debug)]
struct Oracle {
    parent: World,
    world: World,
    /// Keys a write of the block moved, at least once.
    written: HashSet<Key>,
    ready: VecDeque<Tx>,
    /// Each wakeable transaction, with the condition it waits on.
    wakeable: Vec<(Tx, Condition)>,
    consumed: HashSet<TxHash>,
    woken: Vec<Tx>,
    skipped: HashSet<LaneKey>,
    /// Every write since the last drain, with the value it moved its key from: the calls of
    /// `MempoolSelection::wake` its writes make, which the Lean model gets.
    writes: Vec<(Key, U256, U256)>,
    /// Repark mode: every transaction submitted before the view, by lane and nonce.
    candidates: Vec<Tx>,
    /// Repark mode: each reparked transaction's condition, and whether a write met it since.
    reparked: HashMap<TxHash, (Condition, bool)>,
    /// Repark mode: every transaction checked at least once.
    checked: HashSet<TxHash>,
    /// Only non-account lanes advance by inclusion. Account nonces live in `world`.
    next_nonce: HashMap<LaneKey, u64>,
}

impl Oracle {
    /// A write to `key`: what it wakes, by a rescan of every wakeable transaction.
    fn write(&mut self, key: Key, new: U256) {
        let old = self.world.get(key);
        self.writes.push((key, old, new));
        if old == new {
            return;
        }
        self.written.insert(key);
        self.world.0.insert(key, new);
        for (condition, rearmed) in self.reparked.values_mut() {
            *rearmed |= condition.key == key && condition.holds(new);
        }
        for (tx, waits_on) in &self.wakeable {
            if waits_on.key == key
                && !waits_on.holds(old)
                && waits_on.holds(new)
                && self.consumed.insert(tx.hash)
                && !self.skipped.contains(&tx.lane)
            {
                self.woken.push(tx.clone())
            }
        }
    }

    /// The best transaction left, a woken one first when it stands above the next Ready one.
    fn pop(&mut self) -> Option<(Tx, bool)> {
        loop {
            let best = (0..self.woken.len()).max_by_key(|&i| self.woken[i].standing);
            let woken_first = match (self.ready.front(), best) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(ready), Some(i)) => self.woken[i].standing > ready.standing,
            };
            let tx = if woken_first {
                self.woken.swap_remove(best.unwrap())
            } else {
                self.ready.pop_front()?
            };
            if !self.skipped.contains(&tx.lane) {
                return Some((tx, woken_first));
            }
        }
    }

    /// The first condition of `tx` on a state key that fails on the whole state, in its order.
    fn first_unmet(&self, tx: &Tx) -> Option<Condition> {
        tx.conditions
            .iter()
            .map(|(_, condition)| *condition)
            .filter(|condition| condition.key.is_state())
            .find(|condition| !condition.holds(self.world.get(condition.key)))
    }

    /// Whether every condition of `tx` on a state key holds on the whole state.
    fn conditions_hold(&self, tx: &Tx) -> bool {
        self.first_unmet(tx).is_none()
    }

    /// Repark mode: committed writes can consume several nonces, even in another lane.
    fn lane_ready(&self, tx: &Tx) -> bool {
        let nonce = match tx.lane {
            LaneKey::Nonce(address) => self.world.get(Key::Nonce(address)).to::<u64>(),
            _ => self.next_nonce.get(&tx.lane).copied().unwrap_or_default(),
        };
        !self.skipped.contains(&tx.lane) && nonce == tx.nonce
    }

    /// Repark mode: the transactions a pop may pass now, by a scan of every transaction submitted
    /// before the view, whatever it waited on at the parent.
    fn eligible(&self) -> impl Iterator<Item = &Tx> {
        self.candidates
            .iter()
            .filter(move |tx| tx.admissible && self.lane_ready(tx) && self.conditions_hold(tx))
    }

    /// Whether a write of the block moved the value of `key` away from the parent's.
    fn changed(&self, key: Key) -> bool {
        self.world.get(key) != self.parent.get(key)
    }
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

    /// Hands over the writes the oracle logged, each as one wake call.
    fn wake(&mut self, oracle: &mut Oracle) {
        for (key, old, new) in oracle.writes.drain(..) {
            self.send(&json!({
                "msg": "wake",
                "key": lean_key(key),
                "old": old.to_string(),
                "new": new.to_string(),
            }));
        }
    }
}

impl Drop for Lean {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An account's number for the Lean model.
fn lean_address(address: Address) -> u64 {
    match address {
        TARGET => 10,
        DOOMED => 11,
        CONTRACT => 12,
        address if address == Predeploys::L1_BLOCK_INFO => 13,
        address => {
            let mut accounts = 0..2 * SENDERS;
            1 + accounts.find(|&i| sender(i) == address).expect("a known account") as u64
        }
    }
}

/// A storage slot's number for the Lean model, which names it alone.
fn lean_storage_slot(slot: StorageSlot) -> u64 {
    let index = |slots: &[U256]| slots.iter().position(|held| *held == slot.slot).unwrap() as u64;
    match slot.address {
        CONTRACT => 100 + slot.slot.to::<u64>(),
        DOOMED => 200 + slot.slot.to::<u64>(),
        address if address == Predeploys::L1_BLOCK_INFO => {
            if slot.slot == L1_OTHER_SLOT {
                310
            } else {
                300 + index(&L1_FEE_SLOTS)
            }
        }
        address => panic!("no storage of {address} is read or written"),
    }
}

fn lean_key(key: Key) -> String {
    match key {
        Key::Balance(address) => format!("balance:{}", lean_address(address)),
        Key::Nonce(address) => format!("nonce:{}", lean_address(address)),
        Key::Storage(slot) => format!("storage:{}", lean_storage_slot(slot)),
        key => panic!("no write moves {key:?}"),
    }
}

fn lean_lane(lane: LaneKey) -> u64 {
    match lane {
        LaneKey::Nonce(address) => lean_address(address),
        lane => panic!("every lane is an account's nonces, not {lane:?}"),
    }
}

/// A condition for the Lean model: every predicate reads its whole value.
fn lean_condition(condition: Condition) -> Value {
    assert_eq!(condition.field, Field::FULL);
    let (test, value) = match condition.test {
        Test::Below(value) => ("below", value),
        Test::NotBelow(value) => ("not_below", value),
        Test::Equal(value) => ("equal", value),
        Test::NotEqual(value) => ("not_equal", value),
    };
    json!({ "key": lean_key(condition.key), "test": test, "value": value.to_string() })
}

/// The failure an EVM reports, by kind.
fn failure(kind: usize) -> BaseTransactionError {
    match kind {
        0 => InvalidTransaction::LackOfFundForMaxFee {
            fee: Box::new(U256::from(10)),
            balance: Box::new(U256::from(1)),
        }
        .into(),
        1 => InvalidTransaction::NonceTooLow { tx: 0, state: 1 }.into(),
        2 => InvalidTransaction::NonceTooHigh { tx: 2, state: 1 }.into(),
        3 => InvalidTransaction::GasPriceLessThanBasefee.into(),
        4 => BaseTransactionError::base_tx("nonce too low"),
        _ => {
            InvalidTransaction::CallGasCostMoreThanGasLimit { initial_gas: 2 * GAS, gas_limit: GAS }
                .into()
        }
    }
}

/// The values a step writes, by account: a missing field keeps its value. A nonce only grows:
/// its written value is how much it grows by.
#[derive(Debug, Default)]
struct AccountWrites {
    balance: Option<U256>,
    nonce: Option<U256>,
    slots: Vec<(U256, U256)>,
}

fn group(world: &World, writes: &[(usize, u64)], repark: bool) -> HashMap<Address, AccountWrites> {
    let mut accounts: HashMap<Address, AccountWrites> = HashMap::new();
    for &(index, value) in writes {
        let value = U256::from(value);
        match write_key(index, repark) {
            Key::Balance(address) => accounts.entry(address).or_default().balance = Some(value),
            key @ Key::Nonce(address) => {
                accounts.entry(address).or_default().nonce = Some(world.get(key) + value)
            }
            Key::Storage(slot) => {
                let account = accounts.entry(slot.address).or_default();
                account.slots.retain(|(held, _)| *held != slot.slot);
                account.slots.push((slot.slot, value));
            }
            _ => unreachable!("writes move state keys only"),
        }
    }
    accounts
}

/// Runs one case: the selection and the oracle, side by side, and the Lean model with them when
/// there is one. In repark mode a candidate whose conditions fail is reparked, not skipped, and
/// the Lean model is the eligibility spec. Returns how many candidates were checked again.
fn run(case: Case, repark: bool, mut lean: Option<Lean>) -> Result<usize, TestCaseError> {
    let mut parent = World::default();
    for (slot, value) in case.storage.iter().enumerate() {
        parent.0.insert(write_key(slot, repark), U256::from(*value));
    }
    parent.0.insert(Key::Balance(TARGET), U256::from(case.target_balance));
    parent.0.insert(Key::Balance(DOOMED), U256::from(case.doomed_balance));
    for index in 0..SENDERS {
        parent.0.insert(Key::Balance(sender(index)), U256::from(SENDER_BALANCE));
    }
    let (mempool, threads) = start(parent.clone(), case.base_fee_per_gas);
    let running = Running { mempool: mempool.clone(), threads: Some(threads) };
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();

    // Submissions, in an order that interleaves lanes and keeps each lane in nonce order.
    let submission = |index: usize, nonce: u64| {
        let spec = &case.lanes[index][nonce as usize];
        let mut predicates: Vec<SubmittedPredicate> = spec
            .predicates
            .iter()
            .map(|&(subject, op, value)| predicate(subject, op, value))
            .collect();
        if !predicates.is_empty() {
            predicates
                .push(SubmittedPredicate::BlockNumber { op: Op::Le, value: U256::from(EXPIRY) });
        }
        Submission {
            raw: raw(index, nonce, spec.fee).clone(),
            sender: None,
            validity: Validity { predicates, signature: None },
        }
    };
    let early = |index: usize| !(case.late && index == LATE);
    let mut next = [0u64; SENDERS];
    let mut arrivals: Vec<(usize, u64)> = Vec::new();
    for pick in &case.order {
        let index = (0..SENDERS)
            .map(|offset| (pick + offset) % SENDERS)
            .find(|&index| early(index) && (next[index] as usize) < case.lanes[index].len());
        let Some(index) = index else { break };
        arrivals.push((index, next[index]));
        next[index] += 1;
    }
    let submissions: Vec<Submission> =
        arrivals.iter().map(|&(index, nonce)| submission(index, nonce)).collect();
    let verdicts = runtime.block_on(mempool.submit(submissions));
    prop_assert!(verdicts.iter().all(|verdict| *verdict == Verdict::Held), "{verdicts:?}");

    let view = mempool
        .build(
            PARENT,
            BuildAttributes { timestamp_ms: TIMESTAMP_MS, base_fee_per_gas: case.base_fee_per_gas },
        )
        .expect("the pool holds its head");
    if case.late {
        let late: Vec<Submission> =
            (0..case.lanes[LATE].len() as u64).map(|nonce| submission(LATE, nonce)).collect();
        let verdicts = runtime.block_on(mempool.submit(late));
        prop_assert!(verdicts.iter().all(|verdict| *verdict == Verdict::Held), "{verdicts:?}");
    }

    // The oracle's own reading of the parent: every pooled transaction's conditions, standing,
    // readiness, and the condition a wakeable one waits on. Those of the late lane arrived after
    // the others, in nonce order.
    let late: Vec<(usize, u64)> = if case.late {
        (0..case.lanes[LATE].len() as u64).map(|nonce| (LATE, nonce)).collect()
    } else {
        Vec::new()
    };
    let mut txs: HashMap<(usize, u64), Tx> = HashMap::new();
    for (arrival, &(index, nonce)) in arrivals.iter().chain(&late).enumerate() {
        let hash =
            alloy_primitives::keccak256(raw(index, nonce, case.lanes[index][nonce as usize].fee));
        let record = mempool.get(&hash).expect("a held transaction is pooled");
        let lane_prefix = || (0..=nonce).map(|n| &case.lanes[index][n as usize]);
        let flat_rank = lane_prefix().map(|spec| FEES[spec.fee].0).min().unwrap();
        let squeezed_rank_offset = lane_prefix().map(|spec| FEES[spec.fee].1).min().unwrap();
        // A lane arrives in nonce order, so a transaction arrived last of its lane prefix.
        let arrival = arrival as u64;
        let standing = Standing {
            ready: true,
            rank: (flat_rank as i128)
                .min(squeezed_rank_offset as i128 - i128::from(case.base_fee_per_gas)),
            arrival: Reverse(arrival),
            nonce: Reverse(nonce),
        };
        let conditions: Vec<(usize, Condition)> = record.tx.predicate_conditions().collect();
        let max_fee = FEES[case.lanes[index][nonce as usize].fee].1;
        let admissible = max_fee >= u128::from(case.base_fee_per_gas)
            && parent.get(Key::Balance(sender(index))) >= U256::from(u128::from(GAS) * max_fee);
        txs.insert(
            (index, nonce),
            Tx {
                hash,
                id: arrival,
                terms: (flat_rank, squeezed_rank_offset, arrival),
                lane: LaneKey::Nonce(sender(index)),
                nonce,
                standing,
                conditions,
                admissible,
            },
        );
    }
    let mut ready_at_parent: HashSet<TxHash> = HashSet::new();
    let mut wakeable = Vec::new();
    // The late lane's wake record, set after the view: no write may wake it.
    let mut late_wakeable = Vec::new();
    for index in 0..SENDERS {
        for nonce in 0..case.lanes[index].len() as u64 {
            if !txs.contains_key(&(index, nonce)) {
                break;
            }
            let tx = &txs[&(index, nonce)];
            let unmet: Vec<Condition> = tx
                .conditions
                .iter()
                .filter(|(_, condition)| {
                    let value = if condition.key.is_state() {
                        parent.get(condition.key)
                    } else {
                        U256::ONE
                    };
                    !condition.holds(value)
                })
                .map(|(_, condition)| *condition)
                .collect();
            if unmet.is_empty() {
                if early(index) {
                    ready_at_parent.insert(tx.hash);
                }
                prop_assert_eq!(mempool.get(&tx.hash).unwrap().status, Status::Ready);
                continue;
            }
            prop_assert_eq!(mempool.get(&tx.hash).unwrap().status, Status::Parked);
            if unmet.iter().all(|condition| condition.key.is_state()) {
                if early(index) {
                    wakeable.push((tx.clone(), unmet[0]));
                } else {
                    late_wakeable.push((tx.clone(), unmet[0]));
                }
            }
            break;
        }
    }
    // The view holds exactly the transactions ready at the parent, once each, best first. Every
    // transaction arrived alone, so standings never tie and the order is the only one.
    let mut ready: Vec<Tx> =
        txs.values().filter(|tx| ready_at_parent.contains(&tx.hash)).cloned().collect();
    ready.sort_by_key(|tx| Reverse(tx.standing));
    prop_assert_eq!(
        view.txs.iter().map(|candidate| candidate.tx.hash()).collect::<Vec<_>>(),
        ready.iter().map(|tx| tx.hash).collect::<Vec<_>>(),
        "the view's transactions and order"
    );
    for (candidate, tx) in view.txs.iter().zip(&ready) {
        prop_assert_eq!(candidate.standing, tx.standing, "standing of {}", tx.hash);
        prop_assert!(!candidate.is_woken());
    }
    let ready = VecDeque::from(ready);
    let mut candidates: Vec<Tx> =
        txs.iter().filter(|((index, _), _)| early(*index)).map(|(_, tx)| tx.clone()).collect();
    candidates.sort_by_key(|tx| (lean_lane(tx.lane), tx.nonce));

    // A late record a build's write flips is dropped at the first flip, never woken, however
    // often the write moves its key back and forth. At the table's own sequence it wakes.
    for (tx, waits_on) in &late_wakeable {
        let old = parent.get(waits_on.key);
        let new = (0..8u64)
            .map(U256::from)
            .chain([U256::MAX])
            .find(|value| waits_on.holds(*value))
            .expect("probe value for late record");
        let mut table = mempool.wakeables(waits_on.key, PARENT, u64::MAX);
        prop_assert!(
            table.wake(old, new).iter().any(|record| record.hash == tx.hash),
            "the late record of {} wakes at the table's sequence",
            tx.hash
        );
        let mut build = mempool.wakeables(waits_on.key, PARENT, view.seq);
        let before = build.len();
        let woken = build.wake(old, new);
        prop_assert!(woken.iter().all(|record| record.hash != tx.hash), "late {} woken", tx.hash);
        prop_assert!(build.len() + woken.len() < before, "the first flip kept late {}", tx.hash);
        for (from, to) in [(new, old), (old, new)] {
            let woken = build.wake(from, to);
            prop_assert!(
                woken.iter().all(|record| record.hash != tx.hash),
                "late {} woken",
                tx.hash
            );
        }
    }

    let mut oracle = Oracle {
        parent: parent.clone(),
        world: parent.clone(),
        written: HashSet::new(),
        ready,
        wakeable,
        consumed: HashSet::new(),
        woken: Vec::new(),
        skipped: HashSet::new(),
        writes: Vec::new(),
        reparked: HashMap::new(),
        checked: HashSet::new(),
        next_nonce: HashMap::new(),
        candidates,
    };
    let by_id: HashMap<u64, Tx> = txs.values().map(|tx| (tx.id, tx.clone())).collect();
    let by_hash: HashMap<TxHash, Tx> = txs.values().map(|tx| (tx.hash, tx.clone())).collect();
    if let Some(lean) = lean.as_mut().filter(|_| repark) {
        let values: Vec<Value> = parent
            .0
            .iter()
            .map(|(key, value)| json!([lean_key(*key), value.to_string()]))
            .collect();
        let conds: Vec<Value> = txs
            .values()
            .map(|tx| {
                let conditions: Vec<Value> = tx
                    .conditions
                    .iter()
                    .filter(|(_, condition)| condition.key.is_state())
                    .map(|(_, condition)| lean_condition(*condition))
                    .collect();
                json!([tx.id, conditions])
            })
            .collect();
        lean.send(&json!({ "op": "eligibility", "values": values, "conds": conds }));
    }
    if let Some(lean) = lean.as_mut().filter(|_| !repark) {
        let ready: Vec<Value> = oracle
            .ready
            .iter()
            .map(|tx| {
                json!({
                    "hash": tx.id,
                    "lane": lean_lane(tx.lane),
                    "nonce": tx.nonce,
                    "rank": tx.standing.rank.to_string(),
                    "arrival": tx.standing.arrival.0,
                })
            })
            .collect();
        let record = |(tx, waits_on): &(Tx, Condition), set_seq: u64| {
            let mut record = lean_condition(*waits_on);
            record["hash"] = json!(tx.id);
            record["lane"] = json!(lean_lane(tx.lane));
            record["nonce"] = json!(tx.nonce);
            record["flat_rank"] = json!(tx.terms.0.to_string());
            record["squeezed_rank_offset"] = json!(tx.terms.1.to_string());
            record["arrival"] = json!(tx.terms.2);
            record["set_seq"] = json!(set_seq);
            record
        };
        let records: Vec<Value> = oracle
            .wakeable
            .iter()
            .map(|wakeable| record(wakeable, view.seq))
            .chain(late_wakeable.iter().map(|wakeable| record(wakeable, view.seq + 1)))
            .collect();
        let l1_slots: Vec<u64> = L1_FEE_SLOTS
            .iter()
            .map(|slot| {
                lean_storage_slot(StorageSlot { address: Predeploys::L1_BLOCK_INFO, slot: *slot })
            })
            .collect();
        lean.send(&json!({
            "op": "selection",
            "base_fee_per_gas": case.base_fee_per_gas,
            "seq": view.seq,
            "l1_slots": l1_slots,
            "ready": ready,
            "records": records,
        }));
    }
    let mut selection = MempoolSelection::new(&mempool, view, Duration::MAX);

    // The system calls and deposits, before the pool transactions.
    let mut transitions = TransitionState::default();
    for (address, writes) in group(&oracle.world, &case.system_writes, repark) {
        let before = oracle.world.info(address);
        let mut after = before.clone();
        after.balance = writes.balance.unwrap_or(before.balance);
        after.nonce = writes.nonce.map_or(before.nonce, |nonce| nonce.to());
        let mut storage = StorageWithOriginalValues::default();
        for &(slot, value) in &writes.slots {
            let key = Key::Storage(StorageSlot { address, slot });
            storage.insert(
                slot,
                TransitionSlot {
                    previous_or_original_value: oracle.world.get(key),
                    present_value: value,
                },
            );
        }
        let account = TransitionAccount {
            info: Some(after.clone()),
            status: TransitionStatus::Changed,
            previous_info: (!before.is_empty()).then_some(before),
            previous_status: TransitionStatus::Loaded,
            storage,
            storage_was_destroyed: false,
        };
        transitions.transitions.insert(address, account);
        oracle.write(Key::Balance(address), after.balance);
        oracle.write(Key::Nonce(address), U256::from(after.nonce));
        for (slot, value) in writes.slots {
            oracle.write(Key::Storage(StorageSlot { address, slot }), value);
        }
    }
    selection.wake_by_transitions(&transitions);
    if let Some(lean) = &mut lean {
        lean.wake(&mut oracle);
    }

    let empty_step = StepSpec::default();
    let mut steps = case.steps.iter();
    let mut popped: HashMap<LaneKey, Vec<u64>> = HashMap::new();
    let mut rechecks = 0;
    loop {
        let tx = if repark {
            let Some(candidate) = selection.pop() else {
                // Nothing the full state makes eligible is left behind.
                let left: Vec<TxHash> = oracle.eligible().map(|tx| tx.hash).collect();
                prop_assert!(left.is_empty(), "the selection ended with {:?} eligible", left);
                if let Some(lean) = &mut lean {
                    let lane_ready: Vec<u64> = oracle
                        .candidates
                        .iter()
                        .filter(|tx| tx.admissible && oracle.lane_ready(tx))
                        .map(|tx| tx.id)
                        .collect();
                    let answer = lean.send(&json!({ "msg": "pending", "hashes": lane_ready }));
                    prop_assert_eq!(&answer["pending"], &json!([]), "left available in Lean");
                }
                break;
            };
            let tx = by_hash[&candidate.tx.hash()].clone();
            prop_assert!(
                oracle.candidates.iter().any(|held| held.hash == tx.hash),
                "{} popped, not submitted before the view",
                tx.hash
            );
            prop_assert!(oracle.lane_ready(&tx), "{} popped out of its lane's order", tx.hash);
            prop_assert_eq!(candidate.standing, tx.standing);
            prop_assert_eq!(candidate.lane, tx.lane);
            // What the view held comes out Ready, and a lane head Parked at the parent woken once
            // a write met its condition. One behind a Parked head may come out either way.
            let at_view = oracle.ready.iter().any(|ready| ready.hash == tx.hash);
            let parked_head = oracle.wakeable.iter().any(|(head, _)| head.hash == tx.hash);
            if at_view {
                prop_assert!(!candidate.is_woken(), "{} of the view popped as woken", tx.hash);
            } else if parked_head {
                prop_assert!(candidate.is_woken(), "Parked {} popped as Ready", tx.hash);
                prop_assert!(
                    oracle.woken.iter().any(|woken| woken.hash == tx.hash),
                    "Parked {} popped before a write met its condition",
                    tx.hash
                );
            }
            let recheck = !oracle.checked.insert(tx.hash);
            if recheck {
                let rearmed = oracle.reparked.remove(&tx.hash).is_some_and(|(_, rearmed)| rearmed);
                prop_assert!(rearmed, "{} checked again, no write met its condition", tx.hash);
                rechecks += 1;
            }
            if let Some(above) = oracle.eligible().find(|other| other.standing > tx.standing) {
                return Err(TestCaseError::fail(format!(
                    "{} popped below eligible {}",
                    tx.hash, above.hash
                )));
            }
            let conditions: Vec<(Condition, bool)> =
                candidate.tx.state_conditions(candidate.unmet).collect();
            let unmet = selection
                .first_unmet(conditions.iter().copied(), &mut oracle.world.clone())
                .unwrap();
            prop_assert_eq!(unmet, oracle.first_unmet(&tx), "first unmet of {}", tx.hash);
            if let Some(lean) = &mut lean {
                let answer = lean.send(&json!({ "msg": "select", "hash": tx.id }));
                // A transaction behind a Parked head was never watched before its first check,
                // so only a check of one the view held, a woken head, or a recheck can be stale.
                if recheck || at_view || parked_head {
                    prop_assert_eq!(
                        answer["was_queued"].as_bool(),
                        Some(true),
                        "stale {}",
                        tx.hash
                    );
                }
                prop_assert_eq!(
                    answer["picked"].as_bool(),
                    Some(unmet.is_none()),
                    "check of {} in Lean",
                    tx.hash
                );
                let blocker = unmet.and_then(|unmet| {
                    conditions.iter().position(|(condition, _)| *condition == unmet)
                });
                prop_assert_eq!(
                    answer["blocker"].as_u64(),
                    blocker.map(|index| index as u64),
                    "blocker of {} in Lean",
                    tx.hash
                );
            }
            if let Some(condition) = unmet {
                selection.repark(candidate, condition);
                oracle.reparked.insert(tx.hash, (condition, false));
                continue;
            }
            popped.entry(tx.lane).or_default().push(tx.nonce);
            tx
        } else {
            let expected = oracle.pop();
            let actual = selection.pop();
            if let Some(lean) = &mut lean {
                let popped = &lean.send(&json!({ "msg": "pop" }))["pop"];
                let model = (!popped.is_null()).then(|| {
                    let tx = &by_id[&popped[0].as_u64().unwrap()];
                    let rank: i128 = popped[2].as_str().unwrap().parse().unwrap();
                    let standing = Standing {
                        ready: true,
                        rank,
                        arrival: Reverse(popped[3].as_u64().unwrap()),
                        nonce: Reverse(popped[4].as_u64().unwrap()),
                    };
                    (tx.hash, popped[1].as_bool().unwrap(), standing)
                });
                let real = actual.as_ref().map(|candidate| {
                    (candidate.tx.hash(), candidate.is_woken(), candidate.standing)
                });
                prop_assert_eq!(real, model, "the selection and the Lean model popped apart");
            }
            let (tx, woken) = match (expected, actual) {
                (None, None) => break,
                (Some((tx, woken)), Some(candidate)) => {
                    prop_assert_eq!(candidate.tx.hash(), tx.hash);
                    prop_assert_eq!(candidate.standing, tx.standing);
                    prop_assert_eq!(candidate.lane, tx.lane);
                    prop_assert_eq!(candidate.is_woken(), woken);
                    let conditions: Vec<(Condition, bool)> =
                        candidate.tx.state_conditions(candidate.unmet).collect();
                    let holds = selection
                        .conditions_hold(conditions.iter().copied(), &mut oracle.world.clone())
                        .unwrap();
                    prop_assert_eq!(
                        holds,
                        oracle.conditions_hold(&tx),
                        "conditions of {}",
                        tx.hash
                    );
                    if let Some(lean) = &mut lean {
                        let model: Vec<Value> = conditions
                            .iter()
                            .map(|(condition, at_parent)| {
                                let mut model = lean_condition(*condition);
                                model["at_parent"] = json!(at_parent);
                                model
                            })
                            .collect();
                        let values: Vec<Value> = conditions
                            .iter()
                            .map(|(condition, _)| {
                                json!([
                                    lean_key(condition.key),
                                    oracle.world.get(condition.key).to_string()
                                ])
                            })
                            .collect();
                        let answer = lean.send(&json!({
                            "msg": "holds",
                            "conditions": model,
                            "values": values,
                        }));
                        prop_assert_eq!(
                            answer["holds"].as_bool(),
                            Some(holds),
                            "conditions in Lean"
                        );
                    }
                    (tx, woken)
                }
                (expected, actual) => {
                    return Err(TestCaseError::fail(format!(
                        "oracle popped {:?}, selection {:?}",
                        expected.map(|(tx, _)| tx.hash),
                        actual.map(|candidate| candidate.tx.hash())
                    )));
                }
            };

            // A lane comes out in nonce order, and a woken transaction after every transaction
            // before it in its lane: they were all Ready at the parent.
            let lane = popped.entry(tx.lane).or_default();
            prop_assert!(lane.last().is_none_or(|last| *last < tx.nonce));
            if woken {
                prop_assert_eq!(lane.len() as u64, tx.nonce, "woken before its lane");
            }
            lane.push(tx.nonce);

            if !oracle.conditions_hold(&tx) {
                skip(&mut selection, &mut oracle, lean.as_mut(), tx.lane);
                continue;
            }
            tx
        };
        // Even after the scripted writes run out, inclusion commits a sender nonce.
        let step = steps.next().unwrap_or(&empty_step);
        for &(kind, sender_index, payer_index) in &step.probes {
            let sender =
                if kind == 1 { nonce_subject(sender_index, repark) } else { sender(sender_index) };
            let payer = if payer_index == SENDERS { TARGET } else { self::sender(payer_index) };
            let error = failure(kind);
            let explained =
                selection.explains_evm_failure(&error as &dyn InvalidTxError, sender, payer);
            if let Some(lean) = lean.as_mut().filter(|_| !repark) {
                let answer = lean.send(&json!({
                    "msg": "explains",
                    "kind": kind.min(2),
                    "sender": lean_address(sender),
                    "payer": lean_address(payer),
                }));
                prop_assert_eq!(answer["explains"].as_bool(), Some(explained), "{} in Lean", error);
            }
            let l1 = |world: &dyn Fn(Key) -> bool| {
                L1_FEE_SLOTS.iter().any(|slot| {
                    world(Key::Storage(StorageSlot {
                        address: Predeploys::L1_BLOCK_INFO,
                        slot: *slot,
                    }))
                })
            };
            let (caused, wrote) = match kind {
                0 => (
                    oracle.changed(Key::Balance(sender))
                        || oracle.changed(Key::Balance(payer))
                        || l1(&|key| oracle.changed(key)),
                    oracle.written.contains(&Key::Balance(sender))
                        || oracle.written.contains(&Key::Balance(payer))
                        || l1(&|key| oracle.written.contains(&key)),
                ),
                1 => (
                    oracle.changed(Key::Nonce(sender)),
                    oracle.written.contains(&Key::Nonce(sender)),
                ),
                _ => (false, false),
            };
            // A failure an earlier write caused is skipped, never rejected for good.
            prop_assert!(!caused || explained, "{error} caused by a write and rejected");
            // A failure no write of the block can cause, or caused by none, is rejected.
            prop_assert_eq!(explained, wrote, "{} explained", error);
        }
        if step.fails {
            skip(&mut selection, &mut oracle, lean.as_mut(), tx.lane);
            continue;
        }

        // The transaction's state, as revm returns it: each account with its values before the
        // transaction, and its slots with their original values.
        let mut accounts = group(&oracle.world, &step.writes, repark);
        if repark && let LaneKey::Nonce(address) = tx.lane {
            // A scripted authorization can move the nonce further than the inclusion alone.
            let nonce = &mut accounts.entry(address).or_default().nonce;
            *nonce = Some(nonce.unwrap_or_default().max(U256::from(tx.nonce + 1)));
        }
        let doomed_fresh = oracle.world.get(Key::Nonce(DOOMED)).is_zero()
            && oracle.world.get(write_key(7, repark)).is_zero();
        let mut state = EvmState::default();
        let mut wrote = Vec::new();
        for (address, writes) in accounts {
            if step.destroy && address == DOOMED && doomed_fresh {
                continue;
            }
            let mut account = Account::from(oracle.world.info(address));
            account.info.balance = writes.balance.unwrap_or(account.info.balance);
            account.info.nonce = writes.nonce.map_or(account.info.nonce, |nonce| nonce.to());
            for (slot, value) in writes.slots {
                let key = Key::Storage(StorageSlot { address, slot });
                let mut entry = EvmStorageSlot::new(oracle.world.get(key), Default::default());
                entry.present_value = value;
                account.storage.insert(slot, entry);
                wrote.push((key, value));
            }
            account.mark_touch();
            wrote.push((Key::Balance(address), account.info.balance));
            wrote.push((Key::Nonce(address), U256::from(account.info.nonce)));
            state.insert(address, account);
        }
        // Created and destroyed in this transaction, which EIP-6780 allows: it held no nonce and
        // no storage before (EIP-7610), and whatever its fields say after, it is deleted.
        if step.destroy && doomed_fresh {
            let mut account = Account::from(oracle.world.info(DOOMED));
            account.info.nonce = 1;
            account.info.balance = U256::from(step.writes.len() as u64);
            let mut slot = EvmStorageSlot::new(U256::ZERO, Default::default());
            slot.present_value = U256::from(3);
            account.storage.insert(U256::ZERO, slot);
            account.mark_touch();
            account.mark_selfdestruct();
            state.insert(DOOMED, account);
            wrote.extend([
                (Key::Balance(DOOMED), U256::ZERO),
                (Key::Nonce(DOOMED), U256::ZERO),
                (write_key(7, repark), U256::ZERO),
            ]);
        }
        selection.wake_by_state(&state);
        for (key, value) in wrote {
            oracle.write(key, value);
        }
        if let Some(lean) = &mut lean {
            lean.wake(&mut oracle);
        }
        if repark {
            selection.advance(tx.lane, tx.nonce);
            if !matches!(tx.lane, LaneKey::Nonce(_)) {
                oracle.next_nonce.insert(tx.lane, tx.nonce + 1);
            }
        }
    }

    // Nothing that arrived after the view was woken: the oracle never wakes it, and every pop
    // matched.
    prop_assert!(!case.late || !popped.contains_key(&LaneKey::Nonce(sender(LATE))));
    running.stop();
    Ok(rechecks)
}

/// Leaves `lane` out of the block, in the selection, the oracle and the Lean model.
fn skip(
    selection: &mut MempoolSelection<'_>,
    oracle: &mut Oracle,
    lean: Option<&mut Lean>,
    lane: LaneKey,
) {
    selection.skip(lane);
    oracle.skipped.insert(lane);
    if let Some(lean) = lean {
        lean.send(&json!({ "msg": "skip", "lane": lean_lane(lane) }));
    }
}

/// Two lane heads the system writes block, on the hot slot and another: lane 0's head fails on
/// slot 0, is rearmed by lane 1's write and fails on slot 1, is rearmed and fails on slot 0
/// again, and passes on the third write, while lane 2's head waits on slot 2. The transactions
/// behind both heads must wait for them, and come before lane 1's lower ones once they pass.
fn rearming_case() -> Case {
    let tx = |fee, predicates| TxSpec { fee, predicates };
    let step = |writes| StepSpec { probes: Vec::new(), fails: false, writes, destroy: false };
    Case {
        storage: [0, 1, 0, 0],
        target_balance: 0,
        doomed_balance: 0,
        lanes: vec![
            vec![tx(2, vec![(0, Op::Eq, 0), (1, Op::Eq, 1)]), tx(2, Vec::new())],
            vec![tx(0, Vec::new()); 3],
            vec![tx(1, vec![(2, Op::Eq, 0)]), tx(1, Vec::new())],
            Vec::new(),
        ],
        order: vec![0, 0, 1, 1, 1, 2, 2],
        late: false,
        base_fee_per_gas: BASE_FEES[0],
        system_writes: vec![(0, 1), (1, 0), (2, 1)],
        steps: vec![step(vec![(0, 0)]), step(vec![(1, 1), (0, 1)]), step(vec![(0, 0), (2, 0)])],
    }
}

/// Lane 0's head is checked again three times and lane 2's once.
const REARMING_RECHECKS: usize = 4;

/// Lane 0's head waits on slot 0, Parked at the parent, with two transactions behind it: the first
/// waits on slots 1 and 2, the second on nothing. Slot 1 is met while the head still sleeps, then
/// slot 0 wakes the head, which goes in with slot 2 unmet, and slot 2 is met only after. Both
/// transactions behind the head must go in once their conditions hold, though no write met slot 1
/// after the head went in, and the last two go in after the steps run out.
fn dormant_case() -> Case {
    let tx = |fee, predicates| TxSpec { fee, predicates };
    let step = |writes| StepSpec { probes: Vec::new(), fails: false, writes, destroy: false };
    Case {
        storage: [0; SLOTS as usize],
        target_balance: 0,
        doomed_balance: 0,
        lanes: vec![
            vec![
                tx(2, vec![(0, Op::Eq, 1)]),
                tx(1, vec![(1, Op::Eq, 1), (2, Op::Eq, 1)]),
                tx(2, Vec::new()),
            ],
            vec![tx(0, Vec::new()); 3],
            Vec::new(),
            Vec::new(),
        ],
        order: vec![0, 0, 0, 1, 1, 1],
        late: false,
        base_fee_per_gas: BASE_FEES[0],
        system_writes: Vec::new(),
        steps: vec![step(vec![(1, 1)]), step(vec![(0, 1)]), step(Vec::new()), step(vec![(2, 1)])],
    }
}

/// A system write consumes the Parked head without waking it. Its successor must be
/// offered at nonce one, repark on slot one, then release nonce two on inclusion.
#[test]
fn system_nonce_jump_releases_dormant_successor() {
    let mut case = dormant_case();
    case.system_writes = vec![(12, 1), (2, 1)];
    assert_eq!(run(case, true, None).unwrap(), 1);
}

/// Lane one consumes the reparked head and its first held successor. The remaining
/// successor reparks on slot three. Meeting the old head's conditions must not wake it.
#[test]
fn nonce_jump_consumes_reparked_and_held_candidates() {
    let mut case = rearming_case();
    case.lanes[0].push(TxSpec { fee: 2, predicates: vec![(3, Op::Eq, 0)] });
    case.order.push(0);
    case.system_writes.push((3, 1));
    case.steps[0].writes = vec![(12, 2)];
    case.steps[1].writes = vec![(0, 0), (1, 1)];
    case.steps[2].writes = vec![(3, 0)];
    assert_eq!(run(case, true, None).unwrap(), 1);
}

proptest! {
    // 256 cases, or `PROPTEST_CASES`.
    #![proptest_config(ProptestConfig::default())]

    #[test]
    fn selection_matches_full_state_oracle(case in case()) {
        run(case, false, None)?;
    }

    #[test]
    #[ignore = "needs the Lean model: run lean/mempool/check.sh"]
    fn selection_matches_lean_model(case in case()) {
        run(case, false, Some(Lean::spawn()))?;
    }

    #[test]
    fn repark_matches_full_state_scan(case in case()) {
        run(case, true, None)?;
    }

    #[test]
    #[ignore = "needs the Lean model: run lean/mempool/check.sh"]
    fn repark_matches_lean_eligibility(case in case()) {
        run(case, true, Some(Lean::spawn()))?;
    }
}

#[test]
fn rearming_matches_full_state_scan() {
    assert_eq!(run(rearming_case(), true, None).unwrap(), REARMING_RECHECKS);
}

#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn rearming_matches_lean_eligibility() {
    assert_eq!(run(rearming_case(), true, Some(Lean::spawn())).unwrap(), REARMING_RECHECKS);
}

#[test]
fn dormant_successors_match_full_state_scan() {
    run(dormant_case(), true, None).unwrap();
}

#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn dormant_successors_match_lean_eligibility() {
    run(dormant_case(), true, Some(Lean::spawn())).unwrap();
}
