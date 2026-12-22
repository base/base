//! Cost of admitting a gossip or RPC batch into `BaseTransactionPool`.
//!
//! Transaction admission runs for every gossiped and submitted transaction (see
//! `docs/guides/HOT_PATH_PERFORMANCE_REVIEW.md`), and reth hands the pool whole batches. Standard
//! transactions in a batch are validated together against one state snapshot; transactions
//! routed to a lane store (validity or sidecar) are admitted one by one. Each `batch` arm admits
//! a batch of fresh senders into an empty pool:
//!
//! - `standard`: every transaction is a standard EIP-1559 transaction.
//! - `mixed`: the same batch with one validity transaction in it, which must not push the
//!   standard transactions off the batched path.
//! - `dormant`: every transaction is a validity transaction failing its predicate, admitted
//!   while the pool has a dormancy tip, so each admission queues it for dormancy
//!   classification. Classification itself runs off the admission path.
//!
//! The `at_limit_rejection` group measures one more submission sponsored by a payer that is
//! already at its payment limit with every sponsored transaction still pooled, repeated with no
//! canonical block in between, as a client that keeps retrying does. The rejection must not
//! re-check the payer's pooled transactions on every retry. The time includes validating the
//! submission, which checks both of its signatures outside the admission lock and is most of
//! it. Each arm names the store that holds the payer's transactions and that the rejected
//! submission is bound for:
//!
//! - `protocol`: Base transactions on the protocol nonce, in the protocol pool.
//! - `sidecar`: Base transactions on a 2D nonce channel, in the sidecar.
//!
//! ```sh
//! cargo bench -p base-execution-txpool --bench admission
//! ```

mod support;

use std::{hint::black_box, time::Duration};

use alloy_consensus::transaction::Recovered;
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_chains::ChainConfig;
use base_common_consensus::{
    BasePooledTransaction as ConsensusPooledTransaction, TxBase, TxBaseConstants, TxBaseSigned,
};
use base_execution_txpool::{
    BasePooledTransaction, DEFAULT_PAYMENT_LIMIT, ParkableTransactionPool, ValidityOperator,
    ValidityPredicate,
};
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use reth_transaction_pool::{PoolTransaction, TransactionOrigin, TransactionPool};
use revm::database::{BundleState, TransitionState};
use support::{
    funded_signer,
    pool::{BenchPool, Client, build_pool},
    standard, validity,
};

/// Transactions per admitted batch.
const BATCH: usize = 256;
/// Queued subpool limit of the bench pool; nothing is queued here.
const QUEUED_LIMIT: usize = 1_000;
/// Tip of every transaction in the batch.
const TIP: u128 = 2;
/// Fee cap of every sponsored Base transaction.
const SPONSORED_MAX_FEE_PER_GAS: u128 = 1_000;
/// Gas limit of every sponsored Base transaction.
const SPONSORED_GAS_LIMIT: u64 = 1_000_000;

/// A Base transaction from `sender` on the first nonce of channel `nonce_key`, paid for by
/// `payer`.
fn sponsored(
    sender: &PrivateKeySigner,
    payer: &PrivateKeySigner,
    nonce_key: U256,
) -> BasePooledTransaction {
    let tx = TxBase {
        chain_id: ChainConfig::mainnet().chain_id,
        sender: None,
        nonce_key,
        nonce_sequence: 0,
        valid_after: 0,
        valid_before: 0,
        max_priority_fee_per_gas: TIP,
        max_fee_per_gas: SPONSORED_MAX_FEE_PER_GAS,
        gas_limit: SPONSORED_GAS_LIMIT,
        account_changes: Vec::new(),
        calls: Vec::new(),
        metadata: Bytes::new(),
        payer: Some(payer.address()),
    };
    let sender_auth = sender.sign_hash_sync(&tx.sender_signature_hash()).unwrap();
    let payer_signature = payer.sign_hash_sync(&tx.payer_signature_hash(sender.address())).unwrap();
    let mut payer_auth = TxBaseConstants::K1_AUTHENTICATOR.to_vec();
    payer_auth.extend_from_slice(&payer_signature.as_bytes());
    let signed = TxBaseSigned::new(
        tx,
        Bytes::from(sender_auth.as_bytes().to_vec()),
        Bytes::from(payer_auth),
    );
    BasePooledTransaction::from_pooled(Recovered::new_unchecked(
        ConsensusPooledTransaction::Base(signed),
        sender.address(),
    ))
}

fn admission_benches(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let mut group = c.benchmark_group("txpool/admission/batch");
    group.sample_size(100);
    for (arm, validity_count) in [("standard", 0), ("mixed", 1)] {
        group.bench_function(BenchmarkId::from_parameter(arm), |b| {
            b.iter_batched(
                || {
                    let _guard = runtime.enter();
                    let (pool, client) = build_pool(QUEUED_LIMIT);
                    let batch: Vec<_> = (0..BATCH)
                        .map(|index| {
                            let signer = funded_signer(&client);
                            if index < validity_count {
                                validity(&signer, 0, TIP)
                            } else {
                                standard(&signer, 0, TIP)
                            }
                        })
                        .collect();
                    (pool, batch)
                },
                |(pool, batch)| {
                    let results =
                        runtime.block_on(pool.add_transactions(TransactionOrigin::External, batch));
                    assert!(results.iter().all(Result::is_ok));
                    pool
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.bench_function(BenchmarkId::from_parameter("dormant"), |b| {
        b.iter_batched(
            || {
                let _guard = runtime.enter();
                let (pool, client) = dormancy_pool(&runtime);
                let batch: Vec<_> =
                    (0..BATCH).map(|_| dormant_validity(&funded_signer(&client), TIP)).collect();
                (pool, batch)
            },
            |(pool, batch)| {
                let results =
                    runtime.block_on(pool.add_transactions(TransactionOrigin::External, batch));
                assert!(results.iter().all(Result::is_ok));
                pool
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();

    let mut group = c.benchmark_group("txpool/admission/at_limit_rejection");
    group.sample_size(100);
    for (arm, nonce_key) in [("protocol", U256::ZERO), ("sidecar", U256::from(1))] {
        let _guard = runtime.enter();
        let (pool, client) = build_pool(QUEUED_LIMIT);
        let payer = funded_signer(&client);
        for _ in 0..DEFAULT_PAYMENT_LIMIT {
            let resident = sponsored(&funded_signer(&client), &payer, nonce_key);
            runtime.block_on(pool.add_transaction(TransactionOrigin::External, resident)).unwrap();
        }
        let rejected = sponsored(&funded_signer(&client), &payer, nonce_key);
        let error = runtime
            .block_on(pool.add_transaction(TransactionOrigin::External, rejected.clone()))
            .unwrap_err();
        assert!(error.to_string().contains("payment limit"), "{arm}: {error}");
        group.bench_function(BenchmarkId::from_parameter(arm), |b| {
            b.iter_batched(
                || rejected.clone(),
                |transaction| {
                    black_box(
                        runtime
                            .block_on(
                                pool.add_transaction(TransactionOrigin::External, transaction),
                            )
                            .is_err(),
                    )
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

/// A bench pool whose dormancy tip is a block this node sealed, after one dormant
/// admission so the measurement excludes starting dormancy classification.
fn dormancy_pool(runtime: &tokio::runtime::Runtime) -> (BenchPool, Client) {
    let (pool, client) = build_pool(QUEUED_LIMIT);
    let no_writes = TransitionState::default();
    let build = pool.begin_dormancy_build(B256::ZERO, 1, Some(&no_writes), Duration::MAX).unwrap();
    build.seal(B256::with_last_byte(1), &BundleState::default());
    let first = dormant_validity(&funded_signer(&client), TIP);
    runtime.block_on(pool.add_transaction(TransactionOrigin::External, first)).unwrap();
    (pool, client)
}

/// A validity transaction that also requires a storage slot nothing sets, so it fails its
/// predicate on top of any tip and dormancy classification makes it dormant.
fn dormant_validity(signer: &PrivateKeySigner, tip: u128) -> BasePooledTransaction {
    standard(signer, 0, tip).with_validity_predicates(vec![
        ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(1_000),
        },
        ValidityPredicate::Storage {
            address: Address::repeat_byte(0xC0),
            slot: U256::from(1),
            mask: U256::MAX,
            op: ValidityOperator::Equal,
            value: U256::from(1),
        },
    ])
}

criterion_group!(benches, admission_benches);
criterion_main!(benches);
