//! The selection's waking and the state reads of its conditions, against a running mempool.

use core::convert::Infallible;
use std::{num::NonZeroUsize, sync::Arc};

use alloy_primitives::{Address, B256, U256};
use base_common_genesis::BaseUpgrade;
use base_execution_payload_builder::MempoolSelection;
use base_mempool::{Field, Key, Op, StorageSlot, Test};
use base_mempool_actor::{
    ChainSource, Mempool, MempoolConfig, Verdict,
    test_utils::{CHAIN_ID, EXPIRY, GWEI, MemoryChain, hash_of, signer, transfer, with_predicates},
};
use base_mempool_check::{Predicate, test_utils::MemoryState};
use revm::{
    bytecode::Bytecode,
    database::{CacheDB, EmptyDB},
    state::AccountInfo,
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
        let holds = selection.conditions_hold(&candidate.preds, &mut db).unwrap();
        assert_eq!(holds, candidate.tx.hash() != hash_of(&two_unmet));
    }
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
    assert_eq!(selection.conditions_hold(&untouched, &mut db), Ok(true));
    assert_eq!(selection.conditions_hold(&[(equals(1, 1), false)], &mut db), Ok(false));
    assert_eq!(db.reads, 0);

    assert_eq!(selection.conditions_hold(&[(equals(0, 0), true)], &mut db), Ok(false));
    assert_eq!(db.reads, 1);
    assert_eq!(selection.conditions_hold(&[(equals(0, 1), false)], &mut db), Ok(true));
    assert_eq!(db.reads, 2);
    mempool.stop();
    threads.join().unwrap();
}
