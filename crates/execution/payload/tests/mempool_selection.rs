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
//! with every transaction before a woken one popped first, and that `explains_evm_failure` marks
//! every funds or nonce failure an earlier write of the block caused as explained, and no other.
//! Transactions submitted after the view are never woken.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    num::NonZeroUsize,
    sync::{Arc, OnceLock},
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
    AccountState, Block, BudgetLimits, Changes, Condition, Conditional, Config, Env, Key, LaneKey,
    Op, Standing, Status, StorageSlot,
};
use base_mempool_actor::{
    BuildAttributes, ChainBlock, ChainSource, Mempool, MempoolConfig, Threads, Verdict,
};
use base_mempool_check::{CheckConfig, Head, Predicate, State, StateError, Submission, Validity};
use proptest::prelude::*;
use revm::{
    context::result::InvalidTransaction,
    database::{
        AccountStatus as TransitionStatus, StorageWithOriginalValues, TransitionAccount,
        TransitionState, states::StorageSlot as TransitionSlot,
    },
    state::{Account, AccountInfo, Bytecode, EvmState, EvmStorageSlot},
};

const CHAIN_ID: u64 = 8453;
const SENDERS: usize = 4;
/// The sender whose lane may arrive after the view: the selection must never wake it.
const LATE: usize = SENDERS - 1;
const NONCES: u64 = 3;
/// Tip cap and fee cap of each signed version of a nonce, all above [`BASE_FEE`].
const FEES: [(u128, u128); 3] = [(2, 40), (7, 15), (12, 30)];
const BASE_FEE: u64 = 10;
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

/// The L1 fee slots whose write explains a lack of funds, and one slot that does not.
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
    ADDRESSES.get_or_init(|| (0..SENDERS).map(|sender| signer(sender).address()).collect())[index]
}

/// Every transaction a case may submit, by sender, nonce and fee, signed once per test binary.
fn corpus() -> &'static [Bytes] {
    static CORPUS: OnceLock<Vec<Bytes>> = OnceLock::new();
    CORPUS.get_or_init(|| {
        let mut corpus = Vec::new();
        for index in 0..SENDERS {
            let signer = signer(index);
            for nonce in 0..NONCES {
                for (tip, cap) in FEES {
                    let tx = TxEip1559 {
                        chain_id: CHAIN_ID,
                        nonce,
                        gas_limit: GAS,
                        max_fee_per_gas: cap,
                        max_priority_fee_per_gas: tip,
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

/// The keys a write may move.
fn write_key(index: usize) -> Key {
    let storage = |address, slot| Key::Storage(StorageSlot { address, slot });
    match index {
        0..4 => storage(CONTRACT, U256::from(index)),
        4 => Key::Balance(TARGET),
        5 => Key::Nonce(TARGET),
        6 => Key::Balance(DOOMED),
        7 => storage(DOOMED, U256::ZERO),
        8..12 => Key::Balance(sender(index - 8)),
        12..16 => Key::Nonce(sender(index - 12)),
        16..20 => storage(Predeploys::L1_BLOCK_INFO, L1_FEE_SLOTS[index - 16]),
        _ => storage(Predeploys::L1_BLOCK_INFO, L1_OTHER_SLOT),
    }
}
const WRITE_KEYS: usize = 21;

/// A predicate subject: a contract slot, the target's balance or nonce, or the doomed account's
/// balance or slot.
fn predicate(subject: usize, op: Op, value: u64) -> Predicate {
    // `< 0` never holds, and the pool refuses a predicate that never holds.
    let value = U256::from(if op == Op::Lt { value.max(1) } else { value });
    match subject {
        0..4 => Predicate::Storage {
            address: CONTRACT,
            slot: U256::from(subject),
            mask: U256::MAX,
            op,
            value,
        },
        4 => Predicate::Balance { address: TARGET, op, value },
        5 => Predicate::Nonce { address: TARGET, op, value },
        6 => Predicate::Balance { address: DOOMED, op, value },
        _ => Predicate::Storage { address: DOOMED, slot: U256::ZERO, mask: U256::MAX, op, value },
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

fn start(world: World) -> (Mempool, Threads) {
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
        base_fee: BASE_FEE,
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

/// One transaction of a lane: its fee version and its predicates (subject, comparison, value).
#[derive(Debug, Clone)]
struct TxSpec {
    fee: usize,
    predicates: Vec<(usize, Op, u64)>,
}

/// What the builder does with a candidate whose conditions hold: the failures it asks the
/// selection to explain first (error kind, sender, payer), then whether the EVM fails it, and
/// otherwise its writes (key, value) and whether it creates and destroys [`DOOMED`].
#[derive(Debug, Clone)]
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
    lane: LaneKey,
    nonce: u64,
    standing: Standing,
    conditions: Vec<(usize, Condition)>,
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
}

impl Oracle {
    /// A write to `key`: what it wakes, by a rescan of every wakeable transaction.
    fn write(&mut self, key: Key, new: U256) {
        let old = self.world.get(key);
        if old == new {
            return;
        }
        self.written.insert(key);
        self.world.0.insert(key, new);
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

    /// Whether every condition of `tx` on a state key holds on the whole state.
    fn conditions_hold(&self, tx: &Tx) -> bool {
        tx.conditions
            .iter()
            .filter(|(_, condition)| condition.key.is_state())
            .all(|(_, condition)| condition.holds(self.world.get(condition.key)))
    }

    /// Whether a write of the block moved the value of `key` away from the parent's.
    fn changed(&self, key: Key) -> bool {
        self.world.get(key) != self.parent.get(key)
    }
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

fn group(world: &World, writes: &[(usize, u64)]) -> HashMap<Address, AccountWrites> {
    let mut accounts: HashMap<Address, AccountWrites> = HashMap::new();
    for &(index, value) in writes {
        let value = U256::from(value);
        match write_key(index) {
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

/// Runs one case: the selection and the oracle, side by side.
fn run(case: Case) -> Result<(), TestCaseError> {
    let mut parent = World::default();
    for (slot, value) in case.storage.iter().enumerate() {
        parent.0.insert(write_key(slot), U256::from(*value));
    }
    parent.0.insert(Key::Balance(TARGET), U256::from(case.target_balance));
    parent.0.insert(Key::Balance(DOOMED), U256::from(case.doomed_balance));
    for index in 0..SENDERS {
        parent.0.insert(Key::Balance(sender(index)), U256::from(SENDER_BALANCE));
    }
    let (mempool, threads) = start(parent.clone());
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();

    // Submissions, in an order that interleaves lanes and keeps each lane in nonce order.
    let submission = |index: usize, nonce: u64| {
        let spec = &case.lanes[index][nonce as usize];
        let mut predicates: Vec<Predicate> = spec
            .predicates
            .iter()
            .map(|&(subject, op, value)| predicate(subject, op, value))
            .collect();
        if !predicates.is_empty() {
            predicates.push(Predicate::BlockNumber { op: Op::Le, value: U256::from(EXPIRY) });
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
        .build(PARENT, BuildAttributes { timestamp_ms: TIMESTAMP_MS })
        .expect("the pool holds its head");
    if case.late {
        let late: Vec<Submission> =
            (0..case.lanes[LATE].len() as u64).map(|nonce| submission(LATE, nonce)).collect();
        let verdicts = runtime.block_on(mempool.submit(late));
        prop_assert!(verdicts.iter().all(|verdict| *verdict == Verdict::Held), "{verdicts:?}");
    }

    // The oracle's own reading of the parent: every pooled transaction's conditions, standing,
    // readiness, and the condition a wakeable one waits on.
    let mut txs: HashMap<(usize, u64), Tx> = HashMap::new();
    for (arrival, &(index, nonce)) in arrivals.iter().enumerate() {
        let hash =
            alloy_primitives::keccak256(raw(index, nonce, case.lanes[index][nonce as usize].fee));
        let record = mempool.get(&hash).expect("a held transaction is pooled");
        let lane_prefix = || (0..=nonce).map(|n| &case.lanes[index][n as usize]);
        let tip = lane_prefix().map(|spec| FEES[spec.fee].0).min().unwrap();
        let cap = lane_prefix().map(|spec| FEES[spec.fee].1).min().unwrap();
        // A lane arrives in nonce order, so a transaction arrived last of its lane prefix.
        let arrival = arrival as u64;
        let standing = Standing {
            ready: true,
            rank: (tip as i128).min(cap as i128 - i128::from(BASE_FEE)),
            arrival: Reverse(arrival),
            nonce: Reverse(nonce),
        };
        let conditions: Vec<(usize, Condition)> = record.tx.predicate_conditions().collect();
        txs.insert(
            (index, nonce),
            Tx { hash, lane: LaneKey::Nonce(sender(index)), nonce, standing, conditions },
        );
    }
    let mut ready_at_parent: HashSet<TxHash> = HashSet::new();
    let mut wakeable = Vec::new();
    for index in (0..SENDERS).filter(|&index| early(index)) {
        for nonce in 0..case.lanes[index].len() as u64 {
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
                ready_at_parent.insert(tx.hash);
                prop_assert_eq!(mempool.get(&tx.hash).unwrap().status, Status::Ready);
                continue;
            }
            prop_assert_eq!(mempool.get(&tx.hash).unwrap().status, Status::Parked);
            if unmet.iter().all(|condition| condition.key.is_state()) {
                wakeable.push((tx.clone(), unmet[0]));
            }
            break;
        }
    }
    let mut ready = VecDeque::new();
    for candidate in &view.txs {
        let tx = txs.values().find(|tx| tx.hash == candidate.tx.hash()).expect("a pooled tx");
        prop_assert!(ready_at_parent.contains(&tx.hash));
        prop_assert_eq!(candidate.standing, tx.standing, "standing of {}", tx.hash);
        prop_assert!(!candidate.is_woken());
        ready.push_back(tx.clone());
    }
    prop_assert_eq!(ready.len(), ready_at_parent.len());

    let mut oracle = Oracle {
        parent: parent.clone(),
        world: parent.clone(),
        written: HashSet::new(),
        ready,
        wakeable,
        consumed: HashSet::new(),
        woken: Vec::new(),
        skipped: HashSet::new(),
    };
    let mut selection = MempoolSelection::new(&mempool, view, BASE_FEE);

    // The system calls and deposits, before the pool transactions.
    let mut transitions = TransitionState::default();
    for (address, writes) in group(&oracle.world, &case.system_writes) {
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

    let mut steps = case.steps.iter();
    let mut popped: HashMap<LaneKey, Vec<u64>> = HashMap::new();
    loop {
        let expected = oracle.pop();
        let actual = selection.pop();
        let (tx, woken) = match (expected, actual) {
            (None, None) => break,
            (Some((tx, woken)), Some(candidate)) => {
                prop_assert_eq!(candidate.tx.hash(), tx.hash);
                prop_assert_eq!(candidate.standing, tx.standing);
                prop_assert_eq!(candidate.lane, tx.lane);
                prop_assert_eq!(candidate.is_woken(), woken);
                let holds = selection
                    .conditions_hold(
                        candidate.tx.state_conditions(candidate.unmet),
                        &mut oracle.world.clone(),
                    )
                    .unwrap();
                prop_assert_eq!(holds, oracle.conditions_hold(&tx), "conditions of {}", tx.hash);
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

        // A lane comes out in nonce order, and a woken transaction after every transaction before
        // it in its lane: they were all Ready at the parent.
        let lane = popped.entry(tx.lane).or_default();
        prop_assert!(lane.last().is_none_or(|last| *last < tx.nonce));
        if woken {
            prop_assert_eq!(lane.len() as u64, tx.nonce, "woken before its lane");
        }
        lane.push(tx.nonce);

        if !oracle.conditions_hold(&tx) {
            selection.skip(tx.lane);
            oracle.skipped.insert(tx.lane);
            continue;
        }
        let Some(step) = steps.next() else { continue };
        for &(kind, sender_index, payer_index) in &step.probes {
            let sender = sender(sender_index);
            let payer = if payer_index == SENDERS { TARGET } else { self::sender(payer_index) };
            let error = failure(kind);
            let explained =
                selection.explains_evm_failure(&error as &dyn InvalidTxError, sender, payer);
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
            selection.skip(tx.lane);
            oracle.skipped.insert(tx.lane);
            continue;
        }

        // The transaction's state, as revm returns it: each account with its values before the
        // transaction, and its slots with their original values.
        let accounts = group(&oracle.world, &step.writes);
        let doomed_fresh = oracle.world.get(Key::Nonce(DOOMED)).is_zero()
            && oracle.world.get(write_key(7)).is_zero();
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
                (write_key(7), U256::ZERO),
            ]);
        }
        selection.wake_by_state(&state);
        for (key, value) in wrote {
            oracle.write(key, value);
        }
    }

    // Nothing that arrived after the view was woken: the oracle never wakes it, and every pop
    // matched.
    prop_assert!(!case.late || !popped.contains_key(&LaneKey::Nonce(sender(LATE))));
    mempool.stop();
    threads.join().unwrap();
    Ok(())
}

proptest! {
    // 256 cases, or `PROPTEST_CASES`.
    #![proptest_config(ProptestConfig::default())]

    #[test]
    fn selection_matches_full_state_oracle(case in case()) {
        run(case)?;
    }
}
