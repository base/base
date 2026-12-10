//! Benchmarks for the pool's hot paths: admitting transactions, applying a block, and reading
//! the Ready list.
//!
//! The pool holds 10,000 regular transactions (2,000 accounts, 5 nonces each) and 1,000
//! validity transactions that watch 64 storage slots, about the shape of a busy pool. Pools are
//! built in setup, so only the measured operation is timed.
//!
//! Two worst cases are measured apart: admission on a full pool where an eviction scans as far
//! as it may (`admit_full_scan`, with the scan bound and without), and the work of one account
//! with many charges (`account_charges`): admitting its next transaction, and one balance write
//! that flips half of them.

use std::{hint::black_box, num::NonZeroUsize};

use alloy_primitives::{Address, U256};
use base_mempool::{
    AccountState, BudgetLimits, Checked, Cond, Config, Field, Op, Pool, StorageSlot, Subject,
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

fn newcomers(world: &World) -> Vec<Checked<()>> {
    let first = ACCOUNTS * NONCES + VALIDITY;
    (0..NEWCOMERS)
        .map(|i| {
            let mut tx = regular(first + i, ACCOUNTS + VALIDITY + i, 0);
            // Outbids most of the pool, so a full pool evicts for every newcomer.
            tx.max_fee = 200;
            tx.tip = 50;
            world.check(&tx)
        })
        .collect()
}

fn filled(config: Config, world: &World, txs: &[TestTx]) -> Pool<()> {
    let mut pool = Pool::new(config, world.head, world.env);
    for tx in txs {
        pool.admit(world.check(tx));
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
                |(mut pool, newcomers)| {
                    for checked in newcomers {
                        black_box(pool.admit(checked));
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
    let block = world.extend(edits);
    let env = world.env;

    let mut group = c.benchmark_group("extend");
    group.sample_size(20);
    group.throughput(Throughput::Elements(INCLUDED));
    group.bench_function("block", |b| {
        b.iter_batched(
            || filled(Config::default(), &pool_world, &txs),
            |mut pool| {
                black_box(pool.extend(&block, env));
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
        b.iter(|| pool.ready().map(|ranked| ranked.hash).collect::<Vec<_>>());
    });
    group.bench_function("first_100", |b| {
        b.iter(|| pool.ready().take(100).map(|ranked| ranked.hash).collect::<Vec<_>>());
    });
    group.finish();
}

/// Newcomers to the full-pool scans: each outbids every pooled transaction.
const SCAN_NEWCOMERS: u64 = 100;

/// Admission on a full pool of about 100k transactions that all rank the same, so the lowest
/// is anywhere: 100k accounts of one transaction, or 1,560 accounts of 64. Each newcomer evicts;
/// with the scan bound at 1,024 entries and without one.
fn bench_admit_full_scan(c: &mut Criterion) {
    let mut group = c.benchmark_group("admit_full_scan");
    group.sample_size(10);
    group.throughput(Throughput::Elements(SCAN_NEWCOMERS));
    for (shape, accounts, nonces) in [("one_rank_100k", 100_000, 1), ("lanes_1560x64", 1_560, 64)] {
        let mut world = World::new();
        let rich = AccountState { balance: U256::from(u64::MAX), ..Default::default() };
        world.accounts.extend((0..accounts + SCAN_NEWCOMERS).map(|i| (address(i), rich)));
        let txs: Vec<TestTx> = (0..accounts)
            .flat_map(|account| {
                (0..nonces).map(move |nonce| {
                    TestTx::new(account * nonces + nonce, address(account), nonce)
                })
            })
            .collect();
        let newcomers: Vec<TestTx> = (0..SCAN_NEWCOMERS)
            .map(|i| {
                let mut tx = TestTx::new(accounts * nonces + i, address(accounts + i), 0);
                tx.max_fee = 200;
                tx.tip = 50;
                tx
            })
            .collect();
        for (bound, scan) in [("bound_1024", 1_024), ("unbounded", usize::MAX)] {
            let config = Config {
                regular: BudgetLimits {
                    max_count: (accounts * nonces) as usize,
                    max_bytes: usize::MAX,
                },
                max_account_txs: NonZeroUsize::new(nonces as usize).unwrap(),
                max_eviction_scan: scan,
                ..Config::default()
            };
            group.bench_function(format!("{shape}/{bound}"), |b| {
                b.iter_batched(
                    || {
                        let pool = filled(config, &world, &txs);
                        (pool, newcomers.iter().map(|tx| world.check(tx)).collect::<Vec<_>>())
                    },
                    |(mut pool, newcomers)| {
                        for checked in newcomers {
                            black_box(pool.admit(checked));
                        }
                        pool
                    },
                    BatchSize::PerIteration,
                );
            });
        }
    }
    group.finish();
}

/// One account with `n` pooled transactions, in 16 to 16k: admitting its next one with funds for
/// all and with funds for half, and one balance write that takes it from funds for all to funds
/// for half, flipping half of its transactions. The account cap is `n + 1`.
fn bench_account_charges(c: &mut Criterion) {
    let mut group = c.benchmark_group("account_charges");
    group.sample_size(10);
    for n in [16u64, 256, 1_024, 4_096, 16_384] {
        let txs: Vec<TestTx> = (0..=n).map(|nonce| TestTx::new(nonce, address(0), nonce)).collect();
        let cost = U256::from(txs[0].gas) * U256::from(txs[0].max_fee);
        let config = Config {
            max_account_txs: NonZeroUsize::new(n as usize + 1).unwrap(),
            ..Config::default()
        };
        let world_with = |covered: u64| {
            let mut world = World::new();
            let state = AccountState { balance: cost * U256::from(covered), ..Default::default() };
            world.accounts.insert(address(0), state);
            world
        };
        for (funding, covered) in [("funded", n + 1), ("half_funded", n / 2)] {
            let world = world_with(covered);
            group.bench_function(format!("admit/{n}/{funding}"), |b| {
                b.iter_batched(
                    || (filled(config, &world, &txs[..n as usize]), world.check(&txs[n as usize])),
                    |(mut pool, next)| {
                        black_box(pool.admit(next));
                        pool
                    },
                    BatchSize::PerIteration,
                );
            });
        }
        let mut world = world_with(n + 1);
        let pool_world = world.clone();
        let mut edits = Edits::default();
        let half = AccountState { balance: cost * U256::from(n / 2), ..world.account(address(0)) };
        edits.accounts.push((address(0), half));
        let block = world.extend(edits);
        let env = world.env;
        group.bench_function(format!("balance_write/{n}"), |b| {
            b.iter_batched(
                || filled(config, &pool_world, &txs[..n as usize]),
                |mut pool| {
                    black_box(pool.extend(&block, env));
                    pool
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_admit,
    bench_extend,
    bench_ready,
    bench_admit_full_scan,
    bench_account_charges
);
criterion_main!(benches);
