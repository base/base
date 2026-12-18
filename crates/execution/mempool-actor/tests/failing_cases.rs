//! Failing cases: each test asserts the intended behavior of the mempool actor where the current
//! code differs, so it fails until the bug it names is fixed. The chain is a fake
//! [`ChainSource`] whose block and state reads a test can hold, to catch the actor and its
//! workers mid-way deterministically.

use core::{num::NonZeroUsize, time::Duration};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, mpsc},
    thread,
    time::Instant,
};

use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_eips::{BlockNumHash, eip2718::Encodable2718};
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U256, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use base_mempool::{AccountState, Block, Change, Changes, CodeHash, Env, StorageSlot};
use base_mempool_actor::{
    BuildAttributes, ChainBlock, ChainSource, Mempool, MempoolConfig, Verdict,
};
use base_mempool_check::{Head, State, StateError, Submission, Validity};
use parking_lot::{Condvar, Mutex};

const CHAIN_ID: u64 = 8453;
const GAS_LIMIT: u64 = 30_000_000;
const MAX_FEE_PER_GAS: u128 = 1_000_000_000;

/// A read of the chain a test can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Read {
    Block,
    State,
}

/// The reads held, and how many callers wait on them.
#[derive(Debug, Default)]
struct Gates {
    closed: HashSet<(Read, B256)>,
    waiting: usize,
}

/// Accounts and their code, at one block.
type Accounts = HashMap<Address, (AccountState, Bytes)>;

/// The state at one block. Storage reads zero.
struct FakeState(Accounts);

impl State for FakeState {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        Ok(self.0.get(&address).map(|(account, _)| *account).unwrap_or_default())
    }

    fn code(&self, address: Address) -> Result<Bytes, StateError> {
        Ok(self.0.get(&address).map(|(_, code)| code.clone()).unwrap_or_default())
    }

    fn storage(&self, _slot: StorageSlot) -> Result<U256, StateError> {
        Ok(U256::ZERO)
    }
}

/// A chain the test extends block by block.
#[derive(Default)]
struct FakeChain {
    head: Mutex<B256>,
    blocks: Mutex<HashMap<B256, Arc<ChainBlock>>>,
    states: Mutex<HashMap<B256, Accounts>>,
    gates: Mutex<Gates>,
    opened: Condvar,
}

impl FakeChain {
    /// A chain whose genesis holds `accounts`.
    fn new(accounts: Accounts) -> Arc<Self> {
        let chain = Arc::new(Self::default());
        let genesis = chain.add_block(0, Changes::default(), Vec::new(), accounts);
        *chain.head.lock() = genesis;
        chain
    }

    fn hash(number: u64) -> B256 {
        B256::from(U256::from(number + 1))
    }

    /// Adds block `number` on block `number - 1`, with its changes, the transactions it
    /// included and the accounts it leaves. Does not make it the head.
    fn add_block(
        &self,
        number: u64,
        changes: Changes,
        txs: Vec<TxHash>,
        accounts: Accounts,
    ) -> B256 {
        let id = BlockNumHash { number, hash: Self::hash(number) };
        let parent = number.checked_sub(1).map_or(B256::ZERO, Self::hash);
        let fees = L1FeeParams {
            l1_blob_base_fee: Some(U256::ZERO),
            l1_blob_base_fee_scalar: Some(U256::ZERO),
            operator_fee_scalar: Some(U256::ZERO),
            operator_fee_constant: Some(U256::ZERO),
            ..L1FeeParams::default()
        };
        let timestamp_ms = 1_000_000 + number * 2_000;
        let head = Head::new(id, timestamp_ms, GAS_LIMIT, BaseUpgrade::Jovian, fees).unwrap();
        let env = Env {
            number: number + 1,
            timestamp_ms,
            base_fee_per_gas: 1,
            prices: head.prices(),
            rules: 0,
        };
        let block = Block { id, parent, changes, txs, one_time_ids: Vec::new() };
        self.blocks.lock().insert(id.hash, Arc::new(ChainBlock::new(block, head, env)));
        self.states.lock().insert(id.hash, accounts);
        id.hash
    }

    fn set_head(&self, hash: B256) {
        *self.head.lock() = hash;
    }

    /// Holds every `read` of block `hash` until [`Self::open`].
    fn close(&self, read: Read, hash: B256) {
        self.gates.lock().closed.insert((read, hash));
    }

    fn open(&self, read: Read, hash: B256) {
        self.gates.lock().closed.remove(&(read, hash));
        self.opened.notify_all();
    }

    /// Whether a caller waits on a held read.
    fn holding(&self) -> bool {
        self.gates.lock().waiting > 0
    }

    fn pass(&self, read: Read, hash: B256) {
        let mut gates = self.gates.lock();
        if !gates.closed.contains(&(read, hash)) {
            return;
        }
        gates.waiting += 1;
        while gates.closed.contains(&(read, hash)) {
            self.opened.wait(&mut gates);
        }
        gates.waiting -= 1;
    }
}

impl ChainSource for FakeChain {
    fn head(&self) -> B256 {
        *self.head.lock()
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        self.pass(Read::Block, hash);
        self.blocks.lock().get(&hash).cloned()
    }

    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError> {
        self.pass(Read::State, hash);
        Ok(Box::new(FakeState(self.states.lock().get(&hash).cloned().unwrap_or_default())))
    }
}

/// One check worker, so the workers' order is deterministic.
fn config() -> MempoolConfig {
    MempoolConfig { workers: NonZeroUsize::MIN, ..MempoolConfig::new(CHAIN_ID) }
}

fn funded() -> AccountState {
    AccountState { balance: U256::from(10_u128.pow(18)), nonce: 0, code_hash: CodeHash::NONE }
}

/// A test key's address and the bytes of an EIP-1559 transfer it signed with `nonce`.
fn signed_transfer(nonce: u64) -> (Address, Bytes) {
    let signer = PrivateKeySigner::from_bytes(&B256::repeat_byte(0x11)).unwrap();
    let tx = TxEip1559 {
        chain_id: CHAIN_ID,
        nonce,
        gas_limit: 21_000,
        max_fee_per_gas: MAX_FEE_PER_GAS,
        max_priority_fee_per_gas: 1_000_000,
        to: TxKind::Call(Address::repeat_byte(0x22)),
        value: U256::from(1),
        ..TxEip1559::default()
    };
    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
    (signer.address(), tx.into_signed(signature).encoded_2718().into())
}

fn submission(raw: &Bytes) -> Submission {
    Submission { raw: raw.clone(), sender: None, validity: Validity::default() }
}

/// Polls `condition` for at most `within`.
fn wait_until(within: Duration, condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while !condition() {
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

/// The actor is busy (here, on a block read the test holds) when the builder asks
/// for a build. Today `Mempool::build` waits for the actor with no bound (`Mailbox::build`'s
/// `answer.recv()`), so the payload job blocks for as long as the actor is busy. Intended: the
/// build gives up within a block interval (2 s) and returns `None`: no pool transactions. The test
/// waits 3 s, so a fix that times out at the block interval does not race it.
#[test]
fn a_build_returns_within_a_block_interval_while_the_actor_is_busy() {
    let (sender, _) = signed_transfer(0);
    let chain = FakeChain::new(HashMap::from([(sender, (funded(), Bytes::new()))]));
    let genesis = chain.head();
    let (mempool, threads) = Mempool::start(config(), Arc::clone(&chain) as _).unwrap();
    let next = chain.add_block(1, Changes::default(), Vec::new(), HashMap::new());
    chain.close(Read::Block, next);
    chain.set_head(next);
    mempool.chain_changed();
    assert!(
        wait_until(Duration::from_secs(5), || chain.holding()),
        "precondition: the actor is busy reading the new head"
    );

    let (answer, answered) = mpsc::channel();
    let builder = {
        let mempool = mempool.clone();
        let attributes = BuildAttributes { timestamp_ms: 1_002_000, base_fee_per_gas: 1 };
        thread::spawn(move || answer.send(mempool.build(genesis, attributes).is_some()).unwrap())
    };
    let started = Instant::now();
    let built = answered.recv_timeout(Duration::from_secs(3));
    let waited = started.elapsed();
    mempool.stop();
    chain.open(Read::Block, next);
    builder.join().unwrap();
    threads.join().unwrap();
    assert!(built.is_ok(), "the build was still blocked after {waited:?}: {built:?}");
}

/// A block installs code (an EIP-7702 delegation) on a sender with a pending
/// transaction. Today the actor removes it from the read table until its recheck lands, so
/// `get` and `by_sender` (the pending nonce) lose it meanwhile. Intended: pending reads keep it
/// while it is rechecked.
#[tokio::test]
async fn pending_reads_keep_a_transaction_whose_sender_got_code_until_rechecked() {
    let (sender, raw) = signed_transfer(0);
    let hash = keccak256(&raw);
    let chain = FakeChain::new(HashMap::from([(sender, (funded(), Bytes::new()))]));
    let (mempool, threads) = Mempool::start(config(), Arc::clone(&chain) as _).unwrap();
    assert_eq!(mempool.submit(vec![submission(&raw)]).await, vec![Verdict::Held], "precondition");
    assert_eq!(mempool.by_sender(sender).len(), 1, "precondition: the pending read sees it");

    let code: Bytes =
        [&[0xef, 0x01, 0x00][..], Address::repeat_byte(0x33).as_slice()].concat().into();
    let delegated = AccountState { code_hash: CodeHash::new(keccak256(&code)), ..funded() };
    let changes = Changes {
        accounts: vec![(sender, Change { before: funded(), after: delegated })],
        storage: Vec::new(),
    };
    let next =
        chain.add_block(1, changes, Vec::new(), HashMap::from([(sender, (delegated, code))]));
    chain.close(Read::State, next);
    chain.set_head(next);
    mempool.chain_changed();
    assert!(
        wait_until(Duration::from_secs(5), || chain.holding()),
        "precondition: the recheck at the new head is in flight"
    );
    assert_eq!(mempool.head().id().hash, next, "precondition: the pool moved to the new head");
    let (by_sender, get) = (mempool.by_sender(sender).len(), mempool.get(&hash).is_some());
    chain.open(Read::State, next);
    mempool.stop();
    threads.join().unwrap();
    assert_eq!(
        (by_sender, get),
        (1, true),
        "the pending transaction left the read table while rechecked (by_sender count, get)"
    );
}

/// The same bytes are submitted again after a block included them. The check refuses them
/// `NonceTooLow`, as the old txpool does (`agree_duplicate_of_included_tx_is_nonce_too_low` in the
/// txpool differential test), and that refusal is right for the check. But the mempool's verdict
/// passes it on, so the replica RPC sends a final `-32000` "nonce too low", though a lost answer
/// told the user that resubmitting the same bytes is safe. Intended: the mempool's verdict for an
/// included transaction is Held (its hash), whatever the check answers.
#[tokio::test]
async fn resubmitting_an_included_transaction_is_not_a_final_refusal() {
    let (sender, raw) = signed_transfer(0);
    let hash = keccak256(&raw);
    let chain = FakeChain::new(HashMap::from([(sender, (funded(), Bytes::new()))]));
    let (mempool, threads) = Mempool::start(config(), Arc::clone(&chain) as _).unwrap();
    assert_eq!(mempool.submit(vec![submission(&raw)]).await, vec![Verdict::Held], "precondition");

    let cost = U256::from(21_000 * MAX_FEE_PER_GAS + 1);
    let after = AccountState { balance: funded().balance - cost, nonce: 1, ..funded() };
    let changes = Changes {
        accounts: vec![(sender, Change { before: funded(), after })],
        storage: Vec::new(),
    };
    let accounts = HashMap::from([(sender, (after, Bytes::new()))]);
    let next = chain.add_block(1, changes, vec![hash], accounts);
    chain.set_head(next);
    mempool.chain_changed();
    assert!(
        wait_until(Duration::from_secs(5), || mempool.head().id().hash == next
            && mempool.get(&hash).is_none()),
        "precondition: the block included the transaction and the pool dropped it"
    );

    let verdicts = mempool.submit(vec![submission(&raw)]).await;
    mempool.stop();
    threads.join().unwrap();
    assert_eq!(
        verdicts,
        vec![Verdict::Held],
        "the resubmission of an included transaction got a final refusal"
    );
}
