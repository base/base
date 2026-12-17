//! Cost of rejecting a validity submission at a full validity pool, with and without the
//! pool-full diagnosis (`ValidityPoolFullReason`, the detail behind a `-32003` `txpool is full`
//! error).
//!
//! Raw validity ingress (`base_sendRawTransactionValidity`) opts every submission into the
//! diagnosis. A pool pinned at its cap rejects most of them, so the diagnosis then runs at the
//! ingress rate, under the validity pool's write lock. Builder inserts never opt in. Each arm
//! submits one transaction that a pool of `RESIDENTS` validity transactions rejects and leaves
//! unchanged:
//!
//! - `count_cap`: the pool is at its transaction-count cap, so one eviction would make room.
//! - `byte_cap`: the pool is at its byte cap and the submission carries `LARGE_INPUT_BYTES` of
//!   calldata, close to the pool's 128-kilobyte transaction size limit: the most residents a single
//!   submission can have to displace, and so the most steps the diagnosis walks. Each step is
//!   the cheapest kind, a single-transaction lane of a funded sender.
//! - `byte_cap_unbacked_lanes`: the same submission against two-transaction lanes whose senders
//!   can pay for one of their transactions but not both. Every step of the walk displaces a
//!   lane's cheap tail, which restores the sender's backing and exposes a dear head that stays
//!   in the walk's working set: the costliest step the diagnosis takes for a standard
//!   transaction.
//!
//! `bare` is the rejection alone, which is what a builder insert pays. `diagnosed` adds the
//! diagnosis. The difference between the two is its cost.
//!
//! The `reader_under_rejections` group measures what a concurrent reader of the validity pool
//! pays while another thread keeps submitting such rejected transactions: a lookup by hash takes
//! the validity pool's read lock, as the block builder's best-transactions snapshot and its
//! per-commit dormancy wakes do. `idle` has no submitter; `bare` and `diagnosed` submit the
//! rejected transaction without and with the diagnosis. The diagnosis runs under a read guard,
//! so `diagnosed` should cost a reader no more than `bare`.
//!
//! ```sh
//! cargo bench -p base-execution-txpool --bench validity_pool_full
//! ```

mod support;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use alloy_consensus::{SignableTransaction, TxEip1559, transaction::SignerRecoverable};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, Bytes, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_chains::ChainConfig;
use base_common_consensus::BaseTxEnvelope;
use base_execution_txpool::{BasePooledTransaction, ValidityPoolFullReason, ValidityPoolLimits};
use base_mempool_rpc::{ValidityOperator, ValidityPredicate};
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use reth_primitives_traits::InMemorySize;
use reth_provider::test_utils::ExtendedAccount;
use reth_transaction_pool::{
    PoolTransaction, TransactionOrigin, TransactionPool, error::PoolErrorKind,
};
use support::{
    funded_signer,
    pool::{BenchPool, Client, build_pool},
    validity,
};

/// Validity transactions in the pool: a full production validity pool.
const RESIDENTS: usize = 40_000;
/// Queued subpool limit of the bench pool; nothing is queued here.
const QUEUED_LIMIT: usize = 1_000;
/// Lowest resident tip; residents spread over `RESIDENT_TIP_SPREAD` above it.
const RESIDENT_TIP: u128 = 100;
/// Number of distinct resident tips.
const RESIDENT_TIP_SPREAD: usize = 500;
/// Tip of the head of an unbacked lane, above every lane's tail.
const LANE_HEAD_TIP: u128 = 900;
/// Tip of the rejected submission, under every resident's.
const CHALLENGER_TIP: u128 = 2;
/// Calldata of the `byte_cap` submission.
const LARGE_INPUT_BYTES: usize = 120 * 1024;

/// Which cap the full pool is held at, and what rests in it.
#[derive(Clone, Copy, Debug)]
enum Cap {
    Count,
    Bytes,
    BytesUnbackedLanes,
}

impl Cap {
    const fn name(self) -> &'static str {
        match self {
            Self::Count => "count_cap",
            Self::Bytes => "byte_cap",
            Self::BytesUnbackedLanes => "byte_cap_unbacked_lanes",
        }
    }

    /// `RESIDENTS` validity transactions: one per funded sender, or for
    /// [`Self::BytesUnbackedLanes`] a dear head and a cheap tail per sender, whose balance covers
    /// either but not both.
    fn residents(self, client: &Client) -> Vec<BasePooledTransaction> {
        let tip = |index: usize| RESIDENT_TIP + (index % RESIDENT_TIP_SPREAD) as u128;
        match self {
            Self::Count | Self::Bytes => (0..RESIDENTS)
                .map(|index| validity(&funded_signer(client), 0, tip(index)))
                .collect(),
            Self::BytesUnbackedLanes => (0..RESIDENTS / 2)
                .flat_map(|index| {
                    let signer = PrivateKeySigner::random();
                    let lane =
                        [validity(&signer, 0, LANE_HEAD_TIP), validity(&signer, 1, tip(index))];
                    let cost = *lane[0].cost();
                    client.add_account(
                        signer.address(),
                        ExtendedAccount::new(0, cost + cost / U256::from(2)),
                    );
                    lane
                })
                .collect(),
        }
    }

    /// A pool filled to this cap and the submission it rejects.
    fn full_pool(self, runtime: &tokio::runtime::Runtime) -> (BenchPool, BasePooledTransaction) {
        let _guard = runtime.enter();
        let (pool, client) = build_pool(QUEUED_LIMIT);
        let residents = self.residents(&client);
        let challenger = funded_signer(&client);
        let (limits, challenger) = match self {
            Self::Count => (
                ValidityPoolLimits::inherit().with_max_txs(RESIDENTS),
                validity(&challenger, 0, CHALLENGER_TIP),
            ),
            Self::Bytes | Self::BytesUnbackedLanes => (
                ValidityPoolLimits::inherit()
                    .with_max_size(residents.iter().map(InMemorySize::size).sum()),
                Self::large_validity(&challenger),
            ),
        };
        let pool = pool.with_validity_pool_limits(limits);
        let admitted =
            runtime.block_on(pool.add_transactions(TransactionOrigin::Private, residents));
        assert!(admitted.iter().all(Result::is_ok));
        (pool, challenger)
    }

    /// A validity transaction with [`LARGE_INPUT_BYTES`] of calldata paying [`CHALLENGER_TIP`].
    fn large_validity(signer: &PrivateKeySigner) -> BasePooledTransaction {
        let tx = TxEip1559 {
            chain_id: ChainConfig::mainnet().chain_id,
            nonce: 0,
            gas_limit: 2_000_000,
            max_fee_per_gas: 1_000,
            max_priority_fee_per_gas: CHALLENGER_TIP,
            to: TxKind::Call(Address::repeat_byte(0xEE)),
            value: U256::ZERO,
            access_list: Default::default(),
            input: Bytes::from(vec![0; LARGE_INPUT_BYTES]),
        };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(signature));
        let recovered = envelope.clone().try_into_recovered().unwrap();
        BasePooledTransaction::new(recovered, envelope.encode_2718_len()).with_validity_predicates(
            vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(1_000),
            }],
        )
    }
}

fn validity_pool_full_benches(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let mut group = c.benchmark_group("txpool/validity_pool_full/reject");
    for cap in [Cap::Count, Cap::Bytes, Cap::BytesUnbackedLanes] {
        let (pool, challenger) = cap.full_pool(&runtime);
        for (arm, challenger) in
            [("bare", challenger.clone()), ("diagnosed", challenger.with_pool_full_diagnosis())]
        {
            // Each arm measures the rejection it claims to, and the rejection leaves the pool as
            // it found it, so every iteration meets the same full pool.
            let error = runtime
                .block_on(pool.add_transaction(TransactionOrigin::Private, challenger.clone()))
                .unwrap_err();
            match arm {
                "bare" => assert!(matches!(error.kind, PoolErrorKind::DiscardedOnInsert)),
                _ => assert!(matches!(
                    ValidityPoolFullReason::from_pool_error(&error),
                    Some(ValidityPoolFullReason::PriorityFeeTooLow { .. })
                )),
            }
            assert_eq!(pool.pool_size().total, RESIDENTS);

            group.bench_function(BenchmarkId::new(cap.name(), arm), |b| {
                b.iter_batched(
                    || challenger.clone(),
                    |challenger| {
                        let result = runtime
                            .block_on(pool.add_transaction(TransactionOrigin::Private, challenger));
                        assert!(result.is_err());
                    },
                    BatchSize::SmallInput,
                );
            });
        }
    }
    group.finish();
}

fn reader_under_rejections_benches(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let mut group = c.benchmark_group("txpool/validity_pool_full/reader_under_rejections");
    for cap in [Cap::Count, Cap::BytesUnbackedLanes] {
        let (pool, challenger) = cap.full_pool(&runtime);
        let resident = *pool.pending_transactions().first().expect("a resident").hash();
        for arm in ["idle", "bare", "diagnosed"] {
            let stop = Arc::new(AtomicBool::new(false));
            let submitter = (arm != "idle").then(|| {
                let (pool, stop) = (pool.clone(), Arc::clone(&stop));
                let challenger = if arm == "diagnosed" {
                    challenger.clone().with_pool_full_diagnosis()
                } else {
                    challenger.clone()
                };
                let handle = runtime.handle().clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let result = handle.block_on(
                            pool.add_transaction(TransactionOrigin::Private, challenger.clone()),
                        );
                        assert!(result.is_err());
                    }
                })
            });
            group.bench_function(BenchmarkId::new(cap.name(), arm), |b| {
                b.iter(|| assert!(pool.get(&resident).is_some()));
            });
            stop.store(true, Ordering::Relaxed);
            if let Some(submitter) = submitter {
                submitter.join().unwrap();
            }
            assert_eq!(pool.pool_size().total, RESIDENTS);
        }
    }
    group.finish();
}

criterion_group!(benches, validity_pool_full_benches, reader_under_rejections_benches);
criterion_main!(benches);
