//! Benchmarks for the pool's hot paths: admitting transactions, applying a block, and reading
//! the Ready list.
//!
//! The pool holds 10,000 regular transactions (2,000 accounts, 5 nonces each) and 1,000
//! validity transactions that watch 64 storage slots, about the shape of a busy pool. Pools are
//! built in setup, so only the measured operation is timed.

use std::{hint::black_box, sync::Arc};

use alloy_primitives::{Address, U256};
use base_mempool::{
    AccountState, BudgetLimits, Cond, Config, Field, Input, Op, Pool, StorageSlot, Subject,
    test_utils::{Edits, TestTx, World},
};
use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};

const ACCOUNTS: u64 = 2_000;
const NONCES: u64 = 5;
const VALIDITY: u64 = 1_000;
const SLOTS: u64 = 64;
const NEWCOMERS: u64 = 1_000;
const INCLUDED: u64 = 1_000;

/// A deterministic spread of values in `0..range`.
const fn spread(i: u64, range: u64) -> u64 {
    i.wrapping_mul(0x9e37_79b9_7f4a_7c15) % range
}

fn address(i: u64) -> Address {
    let mut bytes = [0u8; 20];
    bytes[12..].copy_from_slice(&(i + 1).to_be_bytes());
    Address::from(bytes)
}

fn slot(i: u64) -> StorageSlot {
    StorageSlot { address: Address::repeat_byte(0xee), slot: U256::from(i) }
}

fn regular(id: u64, account: u64, nonce: u64) -> TestTx {
    let mut tx = TestTx::new(id, address(account), nonce);
    tx.max_fee = 20 + u128::from(spread(id, 80));
    tx.tip = 1 + u128::from(spread(id + 1, 19));
    tx.size = 200;
    tx
}

fn validity(id: u64, account: u64) -> TestTx {
    let mut tx = regular(id, account, 0);
    tx.conds = vec![Cond {
        subject: Subject::Storage(slot(account % SLOTS), Field::FULL),
        op: Op::Ge,
        value: U256::from(spread(id, 4)),
    }];
    tx
}

/// A world where every account can pay for its transactions, and the transactions of a pool.
fn world() -> (World, Vec<TestTx>) {
    let mut world = World::new();
    let rich = AccountState { balance: U256::from(u64::MAX), ..Default::default() };
    let accounts = ACCOUNTS + VALIDITY + NEWCOMERS;
    world.accounts.extend((0..accounts).map(|i| (address(i), rich)));
    world.storage.extend((0..SLOTS).map(|i| (slot(i), U256::from(spread(i, 4)))));
    let mut txs = Vec::new();
    for account in 0..ACCOUNTS {
        for nonce in 0..NONCES {
            txs.push(regular(account * NONCES + nonce, account, nonce));
        }
    }
    let first = ACCOUNTS * NONCES;
    txs.extend((0..VALIDITY).map(|i| validity(first + i, ACCOUNTS + i)));
    (world, txs)
}

fn newcomers(world: &World) -> Vec<Input<()>> {
    let first = ACCOUNTS * NONCES + VALIDITY;
    (0..NEWCOMERS)
        .map(|i| {
            let mut tx = regular(first + i, ACCOUNTS + VALIDITY + i, 0);
            // Outbids most of the pool, so a full pool evicts for every newcomer.
            tx.max_fee = 200;
            tx.tip = 50;
            world.admit(&tx)
        })
        .collect()
}

fn filled(config: Config, world: &World, txs: &[TestTx]) -> Pool<()> {
    let mut pool = Pool::new(config, world.head, world.env);
    for tx in txs {
        pool.apply(world.admit(tx));
    }
    pool
}

fn bench_admit(c: &mut Criterion) {
    let (world, txs) = world();
    let full = Config {
        regular: BudgetLimits { max_count: (ACCOUNTS * NONCES) as usize, max_bytes: usize::MAX },
        ..Config::default()
    };
    let mut group = c.benchmark_group("admit");
    group.sample_size(20);
    group.throughput(Throughput::Elements(NEWCOMERS));
    for (name, config) in [("room", Config::default()), ("full", full)] {
        group.bench_function(name, |b| {
            b.iter_batched(
                || (filled(config, &world, &txs), newcomers(&world)),
                |(mut pool, inputs)| {
                    for input in inputs {
                        black_box(pool.apply(input));
                    }
                    pool
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn bench_extend(c: &mut Criterion) {
    let (mut world, txs) = world();
    let pool_world = world.clone();
    // The block includes the first nonce of 1,000 accounts, charges them, and writes every
    // watched slot, flipping about half the validity conditions.
    let mut edits = Edits::default();
    for account in 0..INCLUDED {
        let address = address(account);
        let before = world.account(address);
        let after =
            AccountState { nonce: 1, balance: before.balance - U256::from(1_000_000), ..before };
        edits.accounts.push((address, after));
        edits.txs.push(txs[(account * NONCES) as usize].hash());
    }
    edits.storage = (0..SLOTS).map(|i| (slot(i), U256::from(spread(i + 7, 4)))).collect();
    let Input::Extend { block, env } = world.extend(edits) else { unreachable!() };

    let mut group = c.benchmark_group("extend");
    group.sample_size(20);
    group.throughput(Throughput::Elements(INCLUDED));
    group.bench_function("block", |b| {
        b.iter_batched(
            || filled(Config::default(), &pool_world, &txs),
            |mut pool| {
                black_box(pool.apply(Input::Extend { block: Arc::clone(&block), env }));
                pool
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

fn bench_ready(c: &mut Criterion) {
    let (world, txs) = world();
    let pool = filled(Config::default(), &world, &txs);
    let mut group = c.benchmark_group("ready");
    group.throughput(Throughput::Elements(pool.ready_len() as u64));
    group.bench_function("list", |b| {
        b.iter(|| pool.ready().map(|(hash, _)| hash).collect::<Vec<_>>());
    });
    group.bench_function("first_100", |b| {
        b.iter(|| pool.ready().take(100).map(|(hash, _)| hash).collect::<Vec<_>>());
    });
    group.finish();
}

criterion_group!(benches, bench_admit, bench_extend, bench_ready);
criterion_main!(benches);
