//! The selection's waking and the state reads of its conditions, against a running mempool.

use core::convert::Infallible;
use std::{
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, U256};
use base_common_genesis::BaseUpgrade;
use base_execution_payload_builder::MempoolSelection;
use base_mempool::{Field, Key, Op, StorageSlot, Test};
use base_mempool_actor::{
    ChainSource, Mempool, MempoolConfig, Report, Verdict,
    test_utils::{CHAIN_ID, EXPIRY, GWEI, MemoryChain, hash_of, signer, transfer, with_predicates},
};
use base_mempool_check::{Predicate, test_utils::MemoryState};
use revm::{
    DatabaseCommit,
    bytecode::Bytecode,
    database::{CacheDB, EmptyDB},
    state::{Account, AccountInfo, EvmState},
};
use tokio::runtime::Runtime;

const CONTRACT: Address = Address::repeat_byte(0xc0);
const WAITING: u64 = 100;

/// A block whose writes toggle a key many times wakes each transaction filed under it once, so
/// its waking work is bounded by the number of waiting transactions, not by the number of
/// writes. A transaction with a second unmet condition is filed under its first, woken once
/// too, and its conditions do not hold when it comes up.
#[test]
fn toggling_a_key_wakes_each_waiting_transaction_once() {
    let mut state = MemoryState::default();
    for n in 0..=WAITING {
        state.fund(signer(n).address(), U256::from(10u128.pow(24)));
    }
    let chain = Arc::new(MemoryChain::new(state, BaseUpgrade::Jovian, &[]));
    let config =
        MempoolConfig { workers: NonZeroUsize::new(1).unwrap(), ..MempoolConfig::new(CHAIN_ID) };
    let (mempool, threads) =
        Mempool::start(config, Arc::clone(&chain) as Arc<dyn ChainSource>).unwrap();
    let equals_one = |slot: u64| Predicate::Storage {
        address: CONTRACT,
        slot: U256::from(slot),
        mask: U256::MAX,
        op: Op::Eq,
        value: U256::from(1),
    };
    let mut txs: Vec<_> = (0..WAITING)
        .map(|n| {
            with_predicates(transfer(&signer(n), 0, 2 * GWEI, GWEI), vec![equals_one(7), EXPIRY])
        })
        .collect();
    let two_unmet = with_predicates(
        transfer(&signer(WAITING), 0, 2 * GWEI, GWEI),
        vec![equals_one(7), equals_one(8), EXPIRY],
    );
    txs.push(two_unmet.clone());
    let verdicts = Runtime::new().unwrap().block_on(mempool.submit(txs));
    assert_eq!(verdicts, vec![Verdict::Held; WAITING as usize + 1]);

    let head = chain.tip_hash();
    let view = mempool.build(head, chain.attributes_after(head)).expect("the mempool runs");
    assert!(view.txs.is_empty());
    let base_fee = view.env.base_fee;
    let mut selection = MempoolSelection::new(&mempool, view, base_fee);
    let key = Key::Storage(StorageSlot { address: CONTRACT, slot: U256::from(7) });
    for _ in 0..1_000 {
        selection.wake(key, U256::ZERO, U256::from(1));
        selection.wake(key, U256::from(1), U256::ZERO);
    }

    let woken: Vec<_> = core::iter::from_fn(|| selection.pop()).collect();
    assert_eq!(woken.len(), WAITING as usize + 1);
    let mut hashes: Vec<_> = woken.iter().map(|candidate| candidate.tx.hash()).collect();
    hashes.sort();
    hashes.dedup();
    assert_eq!(hashes.len(), woken.len(), "each is woken once");

    let mut db = CacheDB::new(EmptyDB::default());
    db.insert_account_storage(CONTRACT, U256::from(7), U256::from(1)).unwrap();
    for candidate in &woken {
        let holds = selection.conditions_hold(candidate.preds(), &mut db).unwrap();
        assert_eq!(holds, candidate.tx.hash() != hash_of(&two_unmet));
    }
    mempool.stop();
    threads.join().unwrap();
}

/// A transaction that creates a contract at a funded address and destroys it leaves the
/// address's balance as it found it in the account's final fields, but the commit deletes the
/// account. The selection takes the committed values, so a condition on that balance is read
/// after the commit, and no longer holds.
#[test]
fn a_destroyed_account_wakes_with_its_committed_values() {
    let chain = Arc::new(MemoryChain::new(MemoryState::default(), BaseUpgrade::Jovian, &[]));
    let (mempool, threads) =
        Mempool::start(MempoolConfig::new(CHAIN_ID), Arc::clone(&chain) as Arc<dyn ChainSource>)
            .unwrap();
    let head = chain.tip_hash();
    let view = mempool.build(head, chain.attributes_after(head)).expect("the mempool runs");
    let mut selection = MempoolSelection::new(&mempool, view, 1);
    let funds = U256::from(1_000);
    let mut db = CacheDB::new(EmptyDB::default());
    db.insert_account_info(CONTRACT, AccountInfo { balance: funds, ..AccountInfo::default() });

    let mut account = Account::default();
    account.info.balance = funds;
    account.set_current_info_as_original();
    account.mark_touch();
    account.mark_selfdestruct();
    let state = EvmState::from_iter([(CONTRACT, account)]);
    selection.wake_by_state(&state);
    db.commit(state);

    let funded = base_mempool::Predicate {
        key: Key::Balance(CONTRACT),
        field: Field::FULL,
        test: Test::Equal(funds),
    };
    assert_eq!(selection.conditions_hold([(funded, true)], &mut db), Ok(false));
    mempool.stop();
    threads.join().unwrap();
}

/// A database that counts the reads of a build and holds `written` in every slot.
#[derive(Debug)]
struct CountingDb {
    reads: usize,
    written: U256,
}

impl revm::Database for CountingDb {
    type Error = Infallible;

    fn basic(&mut self, _: Address) -> Result<Option<AccountInfo>, Infallible> {
        self.reads += 1;
        Ok(None)
    }

    fn code_by_hash(&mut self, _: B256) -> Result<Bytecode, Infallible> {
        Ok(Bytecode::default())
    }

    fn storage(&mut self, _: Address, _: U256) -> Result<U256, Infallible> {
        self.reads += 1;
        Ok(self.written)
    }

    fn block_hash(&mut self, _: u64) -> Result<B256, Infallible> {
        Ok(B256::ZERO)
    }
}

/// A build reads a condition only on a key its block wrote: a candidate with 64 conditions on
/// keys the block left alone costs no read and keeps their truth at the parent, and one on the
/// written key costs one read and is left out when the write falsified it.
#[test]
fn a_build_reads_only_the_conditions_on_keys_its_block_wrote() {
    let chain = Arc::new(MemoryChain::new(MemoryState::default(), BaseUpgrade::Jovian, &[]));
    let (mempool, threads) =
        Mempool::start(MempoolConfig::new(CHAIN_ID), Arc::clone(&chain) as Arc<dyn ChainSource>)
            .unwrap();
    let head = chain.tip_hash();
    let view = mempool.build(head, chain.attributes_after(head)).expect("the mempool runs");
    let mut selection = MempoolSelection::new(&mempool, view, 1);
    let equals = |slot: u64, value: u64| base_mempool::Predicate {
        key: Key::Storage(StorageSlot { address: CONTRACT, slot: U256::from(slot) }),
        field: Field::FULL,
        test: Test::Equal(U256::from(value)),
    };
    selection.wake(equals(0, 0).key, U256::ZERO, U256::from(1));
    let mut db = CountingDb { reads: 0, written: U256::from(1) };

    let untouched: Vec<_> = (1..=64).map(|slot| (equals(slot, 0), true)).collect();
    assert_eq!(selection.conditions_hold(untouched.iter().copied(), &mut db), Ok(true));
    assert_eq!(selection.conditions_hold([(equals(1, 1), false)], &mut db), Ok(false));
    assert_eq!(db.reads, 0);

    assert_eq!(selection.conditions_hold([(equals(0, 0), true)], &mut db), Ok(false));
    assert_eq!(db.reads, 1);
    assert_eq!(selection.conditions_hold([(equals(0, 1), false)], &mut db), Ok(true));
    assert_eq!(db.reads, 2);
    mempool.stop();
    threads.join().unwrap();
}

/// The bound of a build's work on a transaction no write can make Ready: 20 transactions wait
/// on `X == 0` and `X == 1`, and every block toggles `X`. The first build wakes and evaluates
/// each once, leaves it out and reports it; no later build wakes it again, since none was Ready
/// at a head in between. Nothing waits for the reports before the next block.
#[test]
fn a_transaction_left_out_is_not_woken_again_until_ready() {
    const TXS: u64 = 20;
    let mut state = MemoryState::default();
    for n in 0..TXS {
        state.fund(signer(n).address(), U256::from(10u128.pow(24)));
    }
    let chain = Arc::new(MemoryChain::new(state, BaseUpgrade::Jovian, &[]));
    let (mempool, threads) =
        Mempool::start(MempoolConfig::new(CHAIN_ID), Arc::clone(&chain) as Arc<dyn ChainSource>)
            .unwrap();
    let x = |value: u64| Predicate::Storage {
        address: CONTRACT,
        slot: U256::from(7),
        mask: U256::MAX,
        op: Op::Eq,
        value: U256::from(value),
    };
    let txs: Vec<_> = (0..TXS)
        .map(|n| with_predicates(transfer(&signer(n), 0, 2 * GWEI, GWEI), vec![x(0), x(1), EXPIRY]))
        .collect();
    let verdicts = Runtime::new().unwrap().block_on(mempool.submit(txs));
    assert_eq!(verdicts, vec![Verdict::Held; TXS as usize]);
    let key = Key::Storage(StorageSlot { address: CONTRACT, slot: U256::from(7) });
    let wait_for = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    let (mut evaluated, mut reads) = (0, 0);
    let mut head = chain.tip_hash();
    for block in 0..6u64 {
        let view = mempool.build(head, chain.attributes_after(head)).expect("the mempool runs");
        let mut selection = MempoolSelection::new(&mempool, view, 1);
        let (old, new) = (block % 2, (block + 1) % 2);
        selection.wake(key, U256::from(old), U256::from(new));
        let mut db = CountingDb { reads: 0, written: U256::from(new) };
        let mut report = Report { parent: head, ..Report::default() };
        while let Some(candidate) = selection.pop() {
            evaluated += 1;
            assert!(candidate.is_woken());
            assert_eq!(selection.conditions_hold(candidate.preds(), &mut db), Ok(false));
            report.left_out.push(candidate.tx.hash());
        }
        reads += db.reads;
        // The report and the block built may be queued together: the pool files the report
        // first, at the build's parent.
        mempool.report(report);
        head = chain.child(head, Vec::new(), move |state| {
            state.set_storage(CONTRACT, U256::from(7), U256::from(new));
        });
        chain.set_tip(head);
        mempool.chain_changed();
        wait_for("the pool to reach the tip", &|| mempool.head().id().hash == head);
    }
    assert_eq!((evaluated, reads), (TXS, TXS as usize), "one build evaluates each, once");
    mempool.stop();
    threads.join().unwrap();
}
