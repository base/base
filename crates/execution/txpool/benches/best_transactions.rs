//! Per-build cost of `best_transactions` on a large `BaseTransactionPool`.
//!
//! The native builder creates one merged best-transactions iterator per block build. Each arm
//! measures that path with reth's pending and queued subpools and the validity pool filled to the
//! order of their configured limits:
//!
//! - `snapshot`: creating the iterator, which includes the cross-store lane bookkeeping the
//!   merge needs (validity lanes riding a standard run, standard transactions queued behind a
//!   validity run).
//! - `first_300`: the snapshot plus yielding a block's worth of candidates.
//! - `drain_shared`: the snapshot plus yielding every shared validity head and the standard
//!   transactions it releases, so the merge accumulates many released lanes at once.
//!
//! These arms take the builder's parking snapshot and commit every transaction they take, as a
//! build does: only that snapshot bridges standard transactions queued behind a validity run.
//!
//! The `isolated` pool has no sender with transactions in two stores. `shared` adds 1 000
//! senders whose standard transaction is queued right behind their validity transaction, which
//! is the case the merge has to bridge; there the standard successor outbids everything else, so
//! it is taken right after its validity head. `shared_waiting` prices those successors below
//! everything else instead, so every released successor waits in the merge while the rest of
//! the pool is selected. `shared_deep` queues a run of standard transactions behind each of
//! those validity transactions, so the snapshot's cost can be compared against the run length.
//!
//! `parked_runs/first_300` yields a block's worth of candidates through the parking iterator
//! while every validity head is parked, each with a run of standard transactions queued behind it.
//! It times the iteration only, not the snapshot.
//!
//! ```sh
//! cargo bench -p base-execution-txpool --bench best_transactions
//! ```

mod support;

use std::hint::black_box;

use base_execution_txpool::{
    BasePooledTransaction, DEFAULT_VALIDITY_BUDGET_CUTOFF, ParkableBestTransactions,
    ParkableTransactionPool, ValidityBudget,
};
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use reth_transaction_pool::{BestTransactionsAttributes, TransactionOrigin, TransactionPool};
use support::{
    funded_signer,
    pool::{BenchPool, build_pool},
    standard, validity,
};

/// Standard transactions pending in reth, one per sender.
const PENDING_STANDARD: usize = 10_000;
/// Standard transactions queued in reth behind a nonce gap; also the queued subpool limit.
const QUEUED_STANDARD: usize = 20_000;
/// Pending validity transactions, one per sender.
const VALIDITY: usize = 25_000;
/// Senders holding a validity transaction with a standard one queued behind it.
const SHARED_LANES: usize = 1_000;
/// Standard transactions queued behind each shared validity transaction in `shared_deep`.
const DEEP_RUN: usize = 16;
/// Candidates a block's worth of selection pulls from the iterator.
const BLOCK_CANDIDATES: usize = 300;
/// Tip of the standard successor in `shared`: above every other transaction in the pool.
const OUTBIDDING_TIP: u128 = 60;
/// Tip of the standard successor in `shared_waiting`: below every other transaction.
const WAITING_TIP: u128 = 1;
/// Standard transactions queued behind each held validity head in `parked_runs`; with the head
/// this fills reth's default of 16 slots per sender.
const PARKED_RUN: u64 = 15;

async fn add(pool: &BenchPool, transactions: Vec<BasePooledTransaction>) {
    for transaction in transactions {
        pool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
    }
}

/// A pool filled to the sizes above. `shared_lanes` senders hold both a pending validity
/// transaction at nonce 0 and `run` standard transactions from nonce 1 paying `successor_tip`,
/// which reth queues behind the gap.
///
/// The runtime hosting the validation tasks is returned with the pool so it outlives the
/// measurement.
fn large_pool(
    shared_lanes: usize,
    run: usize,
    successor_tip: u128,
) -> (BenchPool, tokio::runtime::Runtime) {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let pool = runtime.block_on(async {
        let (pool, client) = build_pool(QUEUED_STANDARD);
        let pending: Vec<_> = (0..PENDING_STANDARD)
            .map(|index| standard(&funded_signer(&client), 0, 2 + index as u128 % 50))
            .collect();
        add(&pool, pending).await;
        let queued: Vec<_> = (0..QUEUED_STANDARD - shared_lanes * run)
            .map(|index| standard(&funded_signer(&client), 1, 2 + index as u128 % 50))
            .collect();
        add(&pool, queued).await;
        let resident: Vec<_> = (0..VALIDITY - shared_lanes)
            .map(|index| validity(&funded_signer(&client), 0, 2 + index as u128 % 50))
            .collect();
        add(&pool, resident).await;
        let mut shared = Vec::with_capacity(shared_lanes * (run + 1));
        for index in 0..shared_lanes {
            let signer = funded_signer(&client);
            shared.push(validity(&signer, 0, 2 + index as u128 % 50));
            shared.extend((1..=run as u64).map(|nonce| standard(&signer, nonce, successor_tip)));
        }
        add(&pool, shared).await;
        pool
    });
    let size = pool.pool_size();
    assert_eq!(size.pending, PENDING_STANDARD + VALIDITY, "validity transactions are pending");
    assert_eq!(size.queued, QUEUED_STANDARD, "standard successors are queued");
    (pool, runtime)
}

/// The builder's snapshot of `pool`, the only one that bridges queued standard successors.
fn builder_snapshot(pool: &BenchPool) -> Box<dyn ParkableBestTransactions<BasePooledTransaction>> {
    pool.best_transactions_with_attributes_and_parking(
        BestTransactionsAttributes::new(0, None),
        None,
        ValidityBudget::shared(DEFAULT_VALIDITY_BUDGET_CUTOFF),
    )
}

/// Takes up to `limit` candidates from `best`, committing each as a build does so that a
/// committed validity head releases its bridged successors. Returns how many were taken.
fn take_committing(
    best: &mut dyn ParkableBestTransactions<BasePooledTransaction>,
    limit: usize,
) -> usize {
    let mut taken = 0;
    while taken < limit {
        let Some(transaction) = best.next() else { break };
        best.mark_committed(black_box(&transaction));
        taken += 1;
    }
    taken
}

/// `PENDING_STANDARD` pending standard transactions plus `SHARED_LANES` senders, each with a
/// validity transaction at nonce 0 and `PARKED_RUN` standard transactions queued behind it, all
/// outbidding the pending ones.
fn parked_runs_pool() -> (BenchPool, tokio::runtime::Runtime) {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let pool = runtime.block_on(async {
        let (pool, client) = build_pool(QUEUED_STANDARD);
        let pending: Vec<_> = (0..PENDING_STANDARD)
            .map(|index| standard(&funded_signer(&client), 0, 2 + index as u128 % 50))
            .collect();
        add(&pool, pending).await;
        for _ in 0..SHARED_LANES {
            let signer = funded_signer(&client);
            let mut lane = vec![validity(&signer, 0, OUTBIDDING_TIP)];
            lane.extend((1..=PARKED_RUN).map(|nonce| standard(&signer, nonce, OUTBIDDING_TIP)));
            add(&pool, lane).await;
        }
        pool
    });
    assert_eq!(pool.pool_size().queued, SHARED_LANES * PARKED_RUN as usize, "runs are queued");
    (pool, runtime)
}

fn best_transactions_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("txpool/best_transactions");
    group.sample_size(20);
    for (name, shared_lanes, run, successor_tip) in [
        ("isolated", 0, 1, OUTBIDDING_TIP),
        ("shared", SHARED_LANES, 1, OUTBIDDING_TIP),
        ("shared_waiting", SHARED_LANES, 1, WAITING_TIP),
        ("shared_deep", SHARED_LANES, DEEP_RUN, WAITING_TIP),
    ] {
        let (pool, _runtime) = large_pool(shared_lanes, run, successor_tip);
        group.bench_with_input(BenchmarkId::new("snapshot", name), &pool, |b, pool| {
            b.iter(|| black_box(builder_snapshot(pool)));
        });
        group.bench_with_input(BenchmarkId::new("first_300", name), &pool, |b, pool| {
            b.iter(|| {
                let mut best = builder_snapshot(pool);
                assert_eq!(take_committing(best.as_mut(), BLOCK_CANDIDATES), BLOCK_CANDIDATES);
            });
        });
        if shared_lanes == 0 {
            continue;
        }
        // Every pending transaction plus the shared successors; the whole pool
        // is drained, so each released successor is yielded wherever its tip
        // ranks it.
        let drained = PENDING_STANDARD + VALIDITY + shared_lanes * run;
        group.bench_with_input(BenchmarkId::new("drain_shared", name), &pool, |b, pool| {
            b.iter(|| {
                let mut best = builder_snapshot(pool);
                assert_eq!(take_committing(best.as_mut(), usize::MAX), drained);
            });
        });
    }
    let (pool, _runtime) = parked_runs_pool();
    group.bench_function(BenchmarkId::new("first_300", "parked_runs"), |b| {
        b.iter_batched(
            || {
                pool.best_transactions_with_attributes_and_parking(
                    BestTransactionsAttributes::new(0, None),
                    None,
                    ValidityBudget::shared(DEFAULT_VALIDITY_BUDGET_CUTOFF),
                )
            },
            |mut best| {
                let mut parked = 0;
                let mut selected = 0;
                while selected < BLOCK_CANDIDATES {
                    let tx = best.next().expect("enough standard candidates");
                    if tx.transaction.validity_conditions().is_empty() {
                        best.mark_committed(&tx);
                        selected += 1;
                    } else {
                        best.park(&tx);
                        parked += 1;
                    }
                }
                assert_eq!(parked, SHARED_LANES);
            },
            BatchSize::LargeInput,
        );
    });
    group.finish();
}

criterion_group!(benches, best_transactions_benches);
criterion_main!(benches);
