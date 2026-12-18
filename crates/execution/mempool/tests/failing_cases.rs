//! Failing cases: each test asserts the intended behavior of the pool in a scenario where the
//! current design does something else, so each fails today at the assertion that shows the gap.

use std::sync::Arc;

use alloy_primitives::{Address, B256, U256};
use base_mempool::{
    AccountState, Admission, BudgetLimits, Checked, CodeHash, Config, Env, Facts, Field, Op, Pool,
    PoolRefusal, Predicate, Reads, Removal, ReplaySlot, Status, StorageSlot, Subject, Wait, Window,
};
use common::{Edits, TestTx, World};

mod common;

const ALICE: Address = Address::repeat_byte(0xa1);
const BOB: Address = Address::repeat_byte(0xb0);
const PAYER: Address = Address::repeat_byte(0xaa);
const TARGET: StorageSlot = StorageSlot { address: Address::repeat_byte(0xc3), slot: U256::ZERO };
const CHANNEL: StorageSlot =
    StorageSlot { address: Address::repeat_byte(0x81), slot: U256::from_limbs([42, 0, 0, 0]) };

/// Cost of one 21,000-gas transfer at the default max fee of 100 wei per gas.
const TRANSFER_COST: u64 = 21_000 * 100;

/// Gives `account` a balance of `balance` wei in `world`.
fn fund(world: &mut World, account: Address, balance: u64) {
    world
        .accounts
        .insert(account, AccountState { balance: U256::from(balance), ..Default::default() });
}

/// A transfer from `sender` at `nonce` whose fees `payer` pays.
fn sponsored(id: u64, sender: Address, nonce: u64, payer: Address) -> TestTx {
    TestTx { payer: Some(payer), ..TestTx::new(id, sender, nonce) }
}

/// A predicate `TARGET >= value` on the whole word.
fn target_at_least(value: u64) -> Predicate {
    Predicate::new(Subject::Storage(TARGET, Field::FULL), Op::Ge, U256::from(value))
}

/// Checks `tx` at the head as a nonce-channel transaction at position `tx.nonce` of `slot`.
fn check_channel(world: &World, tx: &TestTx, slot: StorageSlot) -> Checked<TestTx> {
    let replay_slot = ReplaySlot::Channel(slot, tx.nonce);
    let facts = Facts::new(tx.hash(), tx.size, replay_slot, tx.fees(), tx.accounts(), tx)
        .expect("valid channel facts");
    let accounts = facts
        .charges()
        .iter()
        .map(|charge| (charge.account, world.account(charge.account)))
        .collect();
    let word = world.storage.get(&slot).copied().unwrap_or_default();
    let reads = Reads { accounts, storage: vec![(slot, word)] };
    Checked::new(Arc::new(tx.clone()), world.head, facts, reads).expect("consistent channel reads")
}

/// Admits `tx` checked at the head and asserts the pool holds it.
fn admit_held(pool: &mut Pool<TestTx>, world: &World, tx: &TestTx) {
    let (admission, _) = pool.admit(world.check(tx));
    assert_eq!(admission, Admission::Held, "setup: tx {} is admitted", tx.id);
}

/// A backrun waits on a storage write. One build woke it and the write was undone before it came
/// up (a false wake). Today it stays out of the wake index at every later head until it has been
/// Ready once, so later blocks whose own writes would make it Ready never wake it. It should be
/// wakeable again from the next head.
#[test]
fn false_wake_does_not_outlive_the_head_it_happened_at() {
    let mut world = World::new();
    fund(&mut world, ALICE, 1_000_000_000);
    let mut pool = Pool::new(Config::default(), world.head, world.env);
    let backrun = TestTx { predicates: vec![target_at_least(1)], ..TestTx::new(1, ALICE, 0) };
    admit_held(&mut pool, &world, &backrun);
    assert_eq!(pool.wakeable().count(), 1, "setup: the backrun is wakeable");

    pool.false_wake(backrun.hash());
    assert_eq!(pool.wakeable().count(), 0, "setup: a false wake takes it out of the wake index");

    // Later heads, a one-block reorg among them.
    for _ in 0..2 {
        let block = world.extend(Edits::default());
        pool.extend(&block, world.env);
    }
    let block = world.rewind().expect("setup: a block to rewind");
    pool.rewind(&block, world.env);
    let block = world.extend(Edits::default());
    pool.extend(&block, world.env);
    let info = pool.get(&backrun.hash()).expect("setup: the backrun is still pooled");
    assert_eq!(info.status, Status::Parked, "setup: the backrun still waits on its write");
    assert_eq!(
        pool.wakeable().count(),
        1,
        "a false wake should only last for the head it happened at, not every later head"
    );
}

/// The budget is full of one transaction that can execute once the base fee drops (max fee below
/// the base fee, no nonce gap). A newcomer behind a nonce gap, which cannot execute at all, ranks
/// higher and evicts it today. A transaction behind a gap should never evict one without a gap.
#[test]
fn gapped_newcomer_does_not_evict_executable_parked() {
    let mut world = World::new();
    fund(&mut world, ALICE, 1_000_000_000);
    fund(&mut world, BOB, 1_000_000_000);
    let config =
        Config { regular: BudgetLimits { max_count: 1, max_bytes: 1 << 20 }, ..Config::default() };
    let mut pool = Pool::new(config, world.head, world.env);
    let cheap =
        TestTx { max_fee_per_gas: 5, max_priority_fee_per_gas: 1, ..TestTx::new(1, ALICE, 0) };
    admit_held(&mut pool, &world, &cheap);
    let info = pool.get(&cheap.hash()).expect("setup: cheap is pooled");
    assert_eq!(info.status, Status::Parked, "setup: cheap is Parked");
    assert!(info.waits.contains(Wait::BelowBaseFee), "setup: cheap waits on the base fee only");

    // Bob's account nonce is 0, so nonce 5 sits behind a gap.
    let gapped = TestTx::new(2, BOB, 5);
    let (admission, _) = pool.admit(world.check(&gapped));
    assert!(
        pool.get(&cheap.hash()).is_some(),
        "a gapped tx must not evict an executable Parked tx (admission was {admission:?})"
    );
}

/// Alice has a nonce-lane transaction with a max fee below the base fee, and a separate nonce
/// channel transaction her balance covers alone. Today the Parked below-base-fee charge holds her
/// balance first, so the channel transaction waits on funds. The channel transaction should be
/// Ready: the only transaction ahead of it on her balance cannot run in the next block.
#[test]
fn below_base_fee_charge_does_not_hold_balance_from_other_lane() {
    let mut world = World::new();
    fund(&mut world, ALICE, TRANSFER_COST);
    let mut pool = Pool::new(Config::default(), world.head, world.env);
    let cheap =
        TestTx { max_fee_per_gas: 5, max_priority_fee_per_gas: 1, ..TestTx::new(1, ALICE, 0) };
    admit_held(&mut pool, &world, &cheap);
    let info = pool.get(&cheap.hash()).expect("setup: cheap is pooled");
    assert!(info.waits.contains(Wait::BelowBaseFee), "setup: cheap waits on the base fee");

    let channel = TestTx::new(2, ALICE, 0);
    let (admission, _) = pool.admit(check_channel(&world, &channel, CHANNEL));
    assert_eq!(admission, Admission::Held, "setup: the channel tx is admitted");
    let info = pool.get(&channel.hash()).expect("setup: the channel tx is pooled");
    assert_eq!(
        (info.status, info.waits.contains(Wait::Funds)),
        (Status::Ready, false),
        "a below-base-fee tx in another lane must not hold the balance a Ready tx needs"
    );
}

/// A sponsee parks its own nonce 0 below the base fee, then submits nonce 1 paid by a sponsor;
/// nonce 1 waits only on its lane yet counts against the sponsor's balance. Today a later honest
/// sponsorship from another sender waits on the sponsor's funds indefinitely. The honest
/// sponsorship should be Ready.
#[test]
fn parked_sponsee_does_not_freeze_payer_funds() {
    let mut world = World::new();
    let griefer = Address::repeat_byte(0x01);
    let honest = Address::repeat_byte(0x02);
    fund(&mut world, PAYER, TRANSFER_COST);
    fund(&mut world, griefer, 1_000_000_000);
    let mut pool = Pool::new(Config::default(), world.head, world.env);

    let head =
        TestTx { max_fee_per_gas: 5, max_priority_fee_per_gas: 1, ..TestTx::new(1, griefer, 0) };
    admit_held(&mut pool, &world, &head);
    let frozen = sponsored(2, griefer, 1, PAYER);
    admit_held(&mut pool, &world, &frozen);
    let info = pool.get(&frozen.hash()).expect("setup: the sponsored successor is pooled");
    assert_eq!(info.status, Status::Parked, "setup: the successor is Parked behind its lane");
    assert!(info.waits.is_empty(), "setup: the successor has no waits of its own");

    let victim = sponsored(3, honest, 0, PAYER);
    admit_held(&mut pool, &world, &victim);
    let info = pool.get(&victim.hash()).expect("setup: the honest sponsorship is pooled");
    assert_eq!(
        (info.status, info.waits.contains(Wait::Funds)),
        (Status::Ready, false),
        "a sponsorship stuck behind a Parked sponsee nonce must not hold the payer's balance"
    );
}

/// Alice has two pending transfers; a block changes her code (an EIP-7702 delegation) without
/// including either. Today the block removes both with `Removal::Recheck`, so until the caller
/// readmits them they are invisible and later lose their arrival order. They should stay pooled,
/// but out of `ready()` until rechecked: the check reads the sender's code, so a build must not
/// get them on the old verdict.
#[test]
fn code_change_keeps_sender_txs_pooled() {
    let mut world = World::new();
    fund(&mut world, ALICE, 1_000_000_000);
    let mut pool = Pool::new(Config::default(), world.head, world.env);
    let txs = [TestTx::new(1, ALICE, 0), TestTx::new(2, ALICE, 1)];
    for tx in &txs {
        admit_held(&mut pool, &world, tx);
    }
    let mut delegated = world.account(ALICE);
    delegated.code_hash = CodeHash::new(B256::repeat_byte(0xde));
    let block = world.extend(Edits { accounts: vec![(ALICE, delegated)], ..Edits::default() });
    let fx = pool.extend(&block, world.env);
    let rechecked = fx.removed.iter().filter(|removed| removed.reason == Removal::Recheck).count();
    assert!(
        txs.iter().all(|tx| pool.get(&tx.hash()).is_some()),
        "a code change must not remove the sender's pending txs ({rechecked} removed for recheck)"
    );
    assert!(
        pool.ready().all(|ranked| ranked.tx.sender != ALICE),
        "a tx whose sender's code changed must not be Ready before it is rechecked"
    );
}

/// The next block runs under new rules (a network upgrade). Today `set_env` removes every pooled
/// transaction for a recheck, emptying the pool at every upgrade. Transactions should stay pooled,
/// but out of `ready()` until rechecked under the new rules, so a build never gets a transaction
/// on a verdict the new rules may reverse.
#[test]
fn rules_change_keeps_pool() {
    let mut world = World::new();
    fund(&mut world, ALICE, 1_000_000_000);
    fund(&mut world, BOB, 1_000_000_000);
    let mut pool = Pool::new(Config::default(), world.head, world.env);
    admit_held(&mut pool, &world, &TestTx::new(1, ALICE, 0));
    admit_held(&mut pool, &world, &TestTx::new(2, BOB, 0));
    assert_eq!(pool.len(), 2, "setup: two txs pooled");

    let fx = pool.set_env(Env { rules: world.env.rules + 1, ..world.env });
    assert_eq!(
        pool.len(),
        2,
        "a rules change must not empty the pool ({} removed)",
        fx.removed.len()
    );
    assert_eq!(
        pool.ready().count(),
        0,
        "a tx checked under the old rules must not be Ready before it is rechecked"
    );
}

/// A nonceless transaction whose window ends after the head's timestamp but before any next block
/// can be built. Today it is answered `Held`, then the very next build's `set_env` removes it as
/// `Expired`: the client got a hash no block could include. It should be refused at admission,
/// or survive until a block could have included it.
#[test]
fn held_nonceless_tx_is_not_expired_by_the_next_block() {
    let mut world = World::new();
    fund(&mut world, ALICE, 1_000_000_000);
    let mut pool = Pool::new(Config::default(), world.head, world.env);
    let head_ms = world.env.timestamp_ms;
    let tx = TestTx {
        one_time_id: Some(B256::repeat_byte(7)),
        window: Window { first_ms: 0, last_ms: head_ms + 100 },
        ..TestTx::new(1, ALICE, 0)
    };
    let (admission, _) = pool.admit(world.check(&tx));

    // The build of the very next block sets its real timestamp, one block time after the head.
    let fx = pool.set_env(Env { timestamp_ms: head_ms + 2_000, ..world.env });
    let expired = fx.removed.iter().any(|r| r.hash == tx.hash() && r.reason == Removal::Expired);
    assert!(
        admission != Admission::Held || !expired,
        "a tx answered Held must not be removed as Expired by the very next block's environment"
    );
}

/// The budget holds one lane of two Ready transactions, and a better newcomer needs both slots
/// (byte limit). Evicting the worst (nonce 1) and then nonce 0 looks at two entries and removes
/// two. Today the second step recounts the already-freed nonce 1 in nonce 0's lane suffix, so
/// a scan limit of 2 refuses the newcomer as `PoolFull`. It should be held.
#[test]
fn eviction_scan_does_not_recount_freed_suffix() {
    let mut world = World::new();
    fund(&mut world, ALICE, 1_000_000_000);
    fund(&mut world, BOB, 1_000_000_000);
    let config = Config {
        regular: BudgetLimits { max_count: 100, max_bytes: 200 },
        max_eviction_scan: 2,
        ..Config::default()
    };
    let mut pool = Pool::new(config, world.head, world.env);
    let lane = [TestTx::new(1, ALICE, 0), TestTx::new(2, ALICE, 1)];
    for tx in &lane {
        admit_held(&mut pool, &world, tx);
        assert_eq!(pool.get(&tx.hash()).map(|info| info.status), Some(Status::Ready), "setup");
    }
    let newcomer = TestTx { size: 200, max_priority_fee_per_gas: 20, ..TestTx::new(3, BOB, 0) };
    let (admission, _) = pool.admit(world.check(&newcomer));
    assert_eq!(
        admission,
        Admission::Held,
        "two evictions looking at two entries fit a scan limit of 2"
    );
}

/// A backrun watches one flag bit of a packed storage word (mask `0x1`), or two bytes split by a
/// gap (mask `0x0101`). The production txpool accepts any mask; today `Field::from_mask` refuses
/// both, so such predicates cannot be expressed. Both masks should select a field.
#[test]
fn storage_field_accepts_any_mask() {
    for mask in [U256::from(0x1), U256::from(0x0101)] {
        assert!(Field::from_mask(mask).is_some(), "storage mask {mask:#x} should be supported");
    }
}

/// Design expectation. Replica A sees the original O, an under-bumped R1 (refused) and R2 (10% over
/// O); replica B misses O and sees R1 then R2 (refused, under 10% over R1). Reloading each other's
/// transactions is refused as underpriced both ways, so A holds R2 and B holds R1 forever. Both
/// replicas should converge on one transaction for the nonce.
#[test]
fn replicas_converge_on_one_replacement() {
    let mut world = World::new();
    fund(&mut world, ALICE, 1_000_000_000);
    let mut a = Pool::new(Config::default(), world.head, world.env);
    let mut b = Pool::new(Config::default(), world.head, world.env);
    let o = TestTx::new(1, ALICE, 0);
    let r1 =
        TestTx { max_fee_per_gas: 105, max_priority_fee_per_gas: 11, ..TestTx::new(2, ALICE, 0) };
    let r2 =
        TestTx { max_fee_per_gas: 110, max_priority_fee_per_gas: 11, ..TestTx::new(3, ALICE, 0) };

    for tx in [&o, &r1, &r2] {
        a.admit(world.check(tx));
    }
    for tx in [&r1, &r2] {
        b.admit(world.check(tx));
    }
    // Each replica reloads every transaction the other ever saw.
    for tx in [&r1, &r2] {
        a.admit(world.check(tx));
    }
    for tx in [&o, &r1, &r2] {
        b.admit(world.check(tx));
    }
    let held = |pool: &Pool<TestTx>| {
        [&o, &r1, &r2].into_iter().find(|tx| pool.get(&tx.hash()).is_some()).map(|tx| tx.id)
    };
    assert!(held(&a).is_some() && held(&b).is_some(), "setup: each replica holds a tx at nonce 0");
    assert_eq!(held(&a), held(&b), "replicas should converge on one tx for the same nonce");
}

/// Alice's pooled transfer pays a large coinbase tip. A "bumped" replacement raises the max fee
/// and the max priority fee by 10% but drops the coinbase tip, so it pays the producer far less.
/// Today it replaces the original. A replacement should not lower the coinbase payment per gas.
#[test]
fn replacement_does_not_drop_coinbase_tip() {
    let mut world = World::new();
    fund(&mut world, ALICE, 1_000_000_000_000);
    let mut pool = Pool::new(Config::default(), world.head, world.env);
    let original = TestTx { coinbase_tip: U256::from(21_000 * 50), ..TestTx::new(1, ALICE, 0) };
    admit_held(&mut pool, &world, &original);

    let bumped =
        TestTx { max_fee_per_gas: 110, max_priority_fee_per_gas: 11, ..TestTx::new(2, ALICE, 0) };
    let (admission, _) = pool.admit(world.check(&bumped));
    assert!(
        matches!(admission, Admission::Refused(PoolRefusal::ReplacementUnderpriced { .. })),
        "a replacement that drops the coinbase tip (60 -> 11 per gas) must be underpriced, got {admission:?}"
    );
}
