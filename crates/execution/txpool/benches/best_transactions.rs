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
//! `dormant_scaling` holds 1 000 ready validity transactions and a growing number of others that
//! the build of block 1 parked, and times the snapshot of the build owning the dormancy index,
//! which leaves the dormant ones out; it should stay flat as the dormant count grows. In
//! `dormant_scaling_shared` every sender also has a standard transaction queued behind its
//! validity one, so the snapshot bridges the 1 000 ready lanes and still walks the dormant ones,
//! the known gap for shared lanes; `dormant_scaling_nonce_free` holds nonce-free Base
//! transactions instead.
//!
//! `dormancy_commit_wake` times what each commit of the build owning the index pays to find the
//! dormant transactions it may wake, when it wakes none, as the dormant count grows.
//!
//! ```sh
//! cargo bench -p base-execution-txpool --bench best_transactions
//! ```

mod support;

use std::{
    hint::black_box,
    time::{Duration, Instant},
};

use alloy_consensus::transaction::Recovered;
use alloy_primitives::{Address, B256, Bytes, TxHash, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_chains::ChainConfig;
use base_common_consensus::{
    BasePooledTransaction as ConsensusPooledTransaction, TxBase, TxBaseConstants, TxBaseSigned,
};
use base_execution_txpool::{
    BasePooledTransaction, DormancyBuild, ParkableBestTransactions, ParkableTransactionPool,
    ValidityOperator, ValidityPredicate,
};
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use reth_transaction_pool::{
    BestTransactionsAttributes, PoolTransaction, TransactionOrigin, TransactionPool,
};
use revm::{
    database::{BundleState, TransitionState},
    state::{Account, EvmState, EvmStorageSlot},
};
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

/// Ready validity transactions in every `dormant_scaling` pool.
const SCALING_READY: usize = 1_000;
/// Dormant transaction counts the `dormant_scaling` arms hold.
const DORMANT_SCALING: [usize; 3] = [0, 25_000, 75_000];
/// Nonce-free expiry a few seconds past the bench pool's clock, in milliseconds.
const NONCE_FREE_VALID_BEFORE_MS: u64 = 1_700_000_005_000;
/// The block the build that parks the dormant transactions seals, which becomes the tip.
const TIP: B256 = B256::repeat_byte(1);

/// The validity transactions a `dormant_scaling` pool holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalingKind {
    /// Lane roots.
    Lanes,
    /// Lane roots, each with a standard transaction queued behind.
    SharedLanes,
    /// Nonce-free Base transactions.
    NonceFree,
}

/// The block-number bound every `dormant_scaling` transaction carries, as [`validity`] does.
const fn expiry_bound() -> ValidityPredicate {
    ValidityPredicate::BlockNumber {
        op: ValidityOperator::LessThanOrEqual,
        value: U256::from_limbs([1_000, 0, 0, 0]),
    }
}

/// A storage slot nobody writes holding one: the predicate dormant transactions are blocked on.
const fn blocked_slot() -> ValidityPredicate {
    ValidityPredicate::Storage {
        address: Address::repeat_byte(0xcc),
        slot: U256::ZERO,
        mask: U256::MAX,
        op: ValidityOperator::Equal,
        value: U256::ONE,
    }
}

/// A nonce-free Base transaction from `signer` paying `fee` per gas and carrying `predicates`.
fn nonce_free(
    signer: &PrivateKeySigner,
    fee: u128,
    predicates: Vec<ValidityPredicate>,
) -> BasePooledTransaction {
    let tx = TxBase {
        chain_id: ChainConfig::mainnet().chain_id,
        sender: None,
        nonce_key: TxBaseConstants::NONCE_KEY_MAX,
        nonce_sequence: 0,
        valid_after: 0,
        valid_before: NONCE_FREE_VALID_BEFORE_MS,
        max_priority_fee_per_gas: 0,
        max_fee_per_gas: fee,
        gas_limit: 50_000,
        account_changes: Vec::new(),
        calls: Vec::new(),
        metadata: Bytes::new(),
        payer: None,
    };
    let signature = signer.sign_hash_sync(&tx.sender_signature_hash()).unwrap();
    let signed = TxBaseSigned::new(tx, Bytes::from(signature.as_bytes().to_vec()), Bytes::new());
    BasePooledTransaction::from_pooled(Recovered::new_unchecked(
        ConsensusPooledTransaction::Base(signed),
        signer.address(),
    ))
    .with_validity_predicates(predicates)
}

/// The snapshot of `build`, which owns the dormancy index.
fn owner_snapshot(
    pool: &BenchPool,
    build: &DormancyBuild,
) -> Box<dyn ParkableBestTransactions<BasePooledTransaction>> {
    pool.best_transactions_with_attributes_and_parking(
        BestTransactionsAttributes::new(0, None),
        Some(build),
    )
}

/// A pool holding [`SCALING_READY`] ready validity transactions and `dormant` dormant ones of
/// `kind`, each from its own sender, with the build of block 2 owning the index. The build of
/// block 1 parks the dormant ones and seals.
///
/// The runtime hosting the validation tasks is returned with the pool so it outlives the
/// measurement.
fn dormant_scaling_pool(
    dormant: usize,
    kind: ScalingKind,
) -> (BenchPool, DormancyBuild, tokio::runtime::Runtime) {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (pool, parked) = runtime.block_on(async {
        let (pool, client) = build_pool(SCALING_READY + DORMANT_SCALING[2]);
        let mut transactions = Vec::new();
        let mut parked = Vec::with_capacity(dormant);
        for index in 0..SCALING_READY + dormant {
            let signer = funded_signer(&client);
            let tip = 2 + index as u128 % 50;
            let mut predicates = vec![expiry_bound()];
            if index >= SCALING_READY {
                predicates.push(blocked_slot());
            }
            let transaction = match kind {
                ScalingKind::NonceFree => nonce_free(&signer, 1_000 + tip, predicates),
                _ => standard(&signer, 0, tip).with_validity_predicates(predicates),
            };
            if index >= SCALING_READY {
                parked.push(*transaction.hash());
            }
            transactions.push(transaction);
            if kind == ScalingKind::SharedLanes {
                transactions.push(standard(&signer, 1, tip));
            }
        }
        add(&pool, transactions).await;
        (pool, parked)
    });
    let size = pool.pool_size();
    let shared = if kind == ScalingKind::SharedLanes { SCALING_READY + dormant } else { 0 };
    assert_eq!(size.pending, SCALING_READY + dormant, "every validity transaction is admitted");
    assert_eq!(size.queued, shared, "standard successors are queued");
    let build = park(&pool, parked);
    let offered = if kind == ScalingKind::SharedLanes { 2 * SCALING_READY } else { SCALING_READY };
    let mut best = owner_snapshot(&pool, &build);
    assert_eq!(take_committing(best.as_mut(), usize::MAX), offered, "dormant ones are left out");
    (pool, build, runtime)
}

/// Longest [`park`] waits for the parks of block 1 to merge.
const MERGE_DEADLINE: Duration = Duration::from_secs(60);

/// Builds block 1 parking `parked` on [`blocked_slot`] and seals it as [`TIP`], then starts the
/// build of block 2 on it, which owns the index once the parks have merged.
fn park(pool: &BenchPool, parked: Vec<TxHash>) -> DormancyBuild {
    let no_writes = TransitionState::default();
    let mut build =
        pool.begin_dormancy_build(B256::ZERO, 1, Some(&no_writes), Duration::MAX).unwrap();
    for hash in parked {
        build.park(hash, blocked_slot());
    }
    build.seal(TIP, &BundleState::default());
    let deadline = Instant::now() + MERGE_DEADLINE;
    loop {
        if let Some(build) = pool.begin_dormancy_build(TIP, 2, Some(&no_writes), Duration::MAX) {
            return build;
        }
        assert!(
            Instant::now() < deadline,
            "block 1's parks did not merge within {MERGE_DEADLINE:?}"
        );
    }
}

fn dormant_scaling_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("txpool/best_transactions");
    group.sample_size(20);
    for (name, kind) in [
        ("dormant_scaling", ScalingKind::Lanes),
        ("dormant_scaling_shared", ScalingKind::SharedLanes),
        ("dormant_scaling_nonce_free", ScalingKind::NonceFree),
    ] {
        for dormant in DORMANT_SCALING {
            let (pool, build, _runtime) = dormant_scaling_pool(dormant, kind);
            let id = BenchmarkId::new(format!("{name}/snapshot"), dormant);
            group.bench_function(id, |b| b.iter(|| black_box(owner_snapshot(&pool, &build))));
        }
    }
    group.finish();
}

/// One committed transaction's state: a storage write no dormant transaction is blocked on.
fn unrelated_commit() -> EvmState {
    let mut account = Account::default();
    account.storage.insert(
        U256::from(7),
        EvmStorageSlot::new_changed(U256::ZERO, U256::from(1), Default::default()),
    );
    account.mark_touch();
    EvmState::from_iter([(Address::repeat_byte(0xdd), account)])
}

fn dormancy_commit_wake_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("txpool/dormancy_commit_wake");
    let commit = unrelated_commit();
    for dormant in DORMANT_SCALING {
        let (pool, build, _runtime) = dormant_scaling_pool(dormant, ScalingKind::Lanes);
        let mut best = owner_snapshot(&pool, &build);
        group.bench_function(BenchmarkId::new("commit", dormant), |b| {
            b.iter(|| best.wake_by_state(black_box(&commit)));
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    best_transactions_benches,
    dormant_scaling_benches,
    dormancy_commit_wake_benches
);
criterion_main!(benches);
