//! Linux process RSS and wall time for a validity pool with a `4 GiB` size limit.
//! Run each size in a fresh process so the allocator cannot reuse the previous pool:
//!
//! ```sh
//! for n in 40000 600000 750000 1000000; do
//!   VALIDITY_RESIDENTS=$n cargo bench -p base-execution-txpool --bench validity_capacity
//! done
//! # Bind on measured order bytes instead of count:
//! VALIDITY_BYTE_BOUND=1 VALIDITY_RESIDENTS=40000 cargo bench -p base-execution-txpool --bench validity_capacity
//! ```
//!
//! One funded sender per order, all waiting on distinct zero storage slots of the same
//! contract. This measures the pool after recovery, not cryptography, RPC, predicate
//! evaluation or builder parking. RSS deltas exclude prefunding the mock state provider.

mod support;

use std::{
    env, fs,
    time::{Duration, Instant},
};

use alloy_consensus::{Header, SignableTransaction, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, Signature, TxKind, U256};
use base_common_chains::ChainConfig;
use base_common_consensus::{BaseBlock, BaseTxEnvelope};
use base_execution_txpool::{
    BasePooledTransaction, ParkableTransactionPool, ValidityDormancyMode, ValidityOperator,
    ValidityPoolLimits, ValidityPredicate,
};
use reth_primitives_traits::{InMemorySize, Recovered, SealedBlock};
use reth_provider::test_utils::ExtendedAccount;
use reth_transaction_pool::{
    BestTransactionsAttributes, CanonicalStateUpdate, PoolTransaction, PoolUpdateKind,
    TransactionOrigin, TransactionPool, TransactionPoolExt,
};
use support::{BenchPool, build_pool, funded_signer, validity};

const BATCH: usize = 1_000;
const BETTER: usize = 256;
const MAX_BYTES: usize = 4 * 1024 * 1024 * 1024;
const CONTRACT: Address = Address::repeat_byte(0xEE);

fn rss_kib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let rss = status.lines().find_map(|line| line.strip_prefix("VmRSS:")).unwrap();
    rss.split_whitespace().next().unwrap().parse().unwrap()
}

fn sender(id: usize) -> Address {
    Address::from_word(U256::from(id + 1_000_000).into())
}

fn order(id: usize, tip: u128, cap: u128, last_block: u64) -> BasePooledTransaction {
    // A unique order ID in four ABI words keeps hashes distinct even with the fixture
    // signature. Construct already-recovered inputs to keep setup cheap at a million lanes.
    let mut input = vec![0; 4 + 4 * 32];
    input[4..36].copy_from_slice(&U256::from(id).to_be_bytes::<32>());
    let tx = TxEip1559 {
        chain_id: ChainConfig::mainnet().chain_id,
        gas_limit: 150_000,
        max_fee_per_gas: cap,
        max_priority_fee_per_gas: tip,
        to: TxKind::Call(CONTRACT),
        input: input.into(),
        ..Default::default()
    };
    let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(Signature::test_signature()));
    let len = envelope.encode_2718_len();
    BasePooledTransaction::new(Recovered::new_unchecked(envelope, sender(id)), len)
        .with_validity_predicates(vec![
            ValidityPredicate::Storage {
                address: CONTRACT,
                slot: U256::from(id),
                mask: U256::MAX,
                op: ValidityOperator::GreaterThan,
                value: U256::ZERO,
            },
            ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(last_block),
            },
        ])
}

async fn admit(pool: &BenchPool, orders: Vec<BasePooledTransaction>) -> Duration {
    let count = orders.len();
    let start = Instant::now();
    let outcomes = pool.add_transactions(TransactionOrigin::Private, orders).await;
    let elapsed = start.elapsed();
    assert_eq!(outcomes.len(), count);
    for outcome in outcomes {
        outcome.unwrap();
    }
    elapsed
}

fn commit(pool: &BenchPool, number: u64, fee: u64) -> Duration {
    let block = SealedBlock::seal_slow(BaseBlock {
        header: Header {
            number,
            gas_limit: pool.block_info().block_gas_limit,
            timestamp: 1_700_000_000 + number * 2,
            ..Default::default()
        },
        body: Default::default(),
    });
    let start = Instant::now();
    pool.on_canonical_state_change(CanonicalStateUpdate {
        new_tip: &block,
        pending_block_base_fee: fee,
        pending_block_blob_fee: None,
        changed_accounts: Vec::new(),
        mined_transactions: Vec::new(),
        update_kind: PoolUpdateKind::Commit,
    });
    start.elapsed()
}

#[tokio::main]
async fn main() {
    // Keep routine all-targets test runs and unrelated bench runs small.
    let Ok(size) = env::var("VALIDITY_RESIDENTS") else { return };
    let residents: usize = size.parse().unwrap();
    assert!(residents >= BETTER);
    let (pool, client) = build_pool(1_000);
    let order_bytes = order(0, 1_000_000, 1_000_000_000, 1_000).size();
    let (max_txs, max_bytes) = if env::var("VALIDITY_BYTE_BOUND").as_deref() == Ok("1") {
        (residents + BETTER, residents * order_bytes)
    } else {
        (residents, MAX_BYTES)
    };
    let pool = pool
        .with_validity_pool_limits(
            ValidityPoolLimits::inherit().with_max_txs(max_txs).with_max_size(max_bytes),
        )
        .with_validity_dormancy(ValidityDormancyMode::Pool);
    // Warm validation workers before sampling the baseline.
    let warmup = validity(&funded_signer(&client), 0, 100);
    let hash = *warmup.hash();
    pool.add_transaction(TransactionOrigin::Private, warmup).await.unwrap();
    assert_eq!(pool.remove_transactions(vec![hash]).len(), 1);
    for id in 0..residents + BETTER {
        client.add_account(sender(id), ExtendedAccount::new(0, U256::from(10u64.pow(18))));
    }
    let baseline = rss_kib();
    println!(
        "residents={residents} max_txs={max_txs} max_bytes={max_bytes} prefunded_rss_kib={baseline}"
    );
    let mut fill = Duration::ZERO;
    for start in (0..residents).step_by(BATCH) {
        let orders = (start..residents.min(start + BATCH))
            .map(|id| order(id, 1_000_000 + (id % 500) as u128 * 1_000, 1_000_000_000, 1_000))
            .collect();
        fill += admit(&pool, orders).await;
    }
    let (count, bytes) = pool.validity_pool_occupancy();
    assert_eq!(count, residents);
    assert_eq!(bytes, residents * order_bytes);
    let full = rss_kib();
    println!(
        "pool_bytes={bytes} full_rss_kib={full} delta_kib={} fill_us={} fill_tps={:.1}",
        full - baseline,
        fill.as_micros(),
        residents as f64 / fill.as_secs_f64()
    );

    let cases = [
        ("stable", 10_000_000, 10_000_001, 5),
        ("one_tip", 997_999_999, 998_000_000, 5),
        ("one_cap", 999_999_999, 1_000_000_000, 5),
        ("all", 10_000_000, 1_000_000_001, 1),
    ];
    // The better orders survive every fee change and expire together on the next commit.
    let expiry = 1 + cases.iter().map(|(_, _, _, rounds)| 1 + 2 * rounds).sum::<usize>() as u64;
    let orders: Vec<_> = (residents..residents + BETTER)
        .map(|id| match id - residents {
            0 => order(id, 2_000_001, 1_000_000_000, expiry),
            1 => order(id, 1_999_999, 999_999_999, expiry),
            _ => order(id, 2_000_000, 1_000_000_000, expiry),
        })
        .collect();
    let hashes: Vec<_> = orders.iter().map(|tx| *tx.hash()).collect();
    let saturated = admit(&pool, orders).await;
    assert_eq!(pool.validity_pool_occupancy().0, residents);
    assert!(hashes.iter().all(|hash| pool.get(hash).is_some()));
    println!(
        "better={BETTER} saturated_us={} saturated_tps={:.1}",
        saturated.as_micros(),
        BETTER as f64 / saturated.as_secs_f64()
    );

    // Only the first better order switches to cap pricing at 998_000_000. Only the
    // second becomes unexecutable at 1_000_000_000. Each initial low fee positions
    // the pool for the timed round trips, and can itself cross many boundaries.
    let mut number = 0;
    for (case, low, high, rounds) in cases {
        for fee in std::iter::once(low).chain([high, low].into_iter().cycle().take(2 * rounds)) {
            number += 1;
            let elapsed = commit(&pool, number, fee);
            assert_eq!(pool.validity_pool_occupancy().0, residents);
            println!("commit={number} case={case} fee={fee} canonical_ns={}", elapsed.as_nanos());
        }
    }
    let tip = pool.block_info();
    assert_eq!(tip.last_seen_block_number + 1, expiry);
    {
        let build = pool.begin_dormancy_build(tip.last_seen_block_hash, expiry, None).unwrap();
        let start = Instant::now();
        let mut best = pool.best_transactions_with_attributes_and_parking(
            BestTransactionsAttributes::new(tip.pending_basefee, None),
            None,
            Some(&build),
        );
        let snapshot = start.elapsed();
        println!("cold_snapshot_us={} snapshot_rss_kib={}", snapshot.as_micros(), rss_kib());
        assert!(hashes.contains(best.next().unwrap().hash()));
    }
    let elapsed = commit(&pool, expiry, tip.pending_basefee);
    assert_eq!(pool.validity_pool_occupancy(), (residents - BETTER, bytes - BETTER * order_bytes));
    assert!(hashes.iter().all(|hash| pool.get(hash).is_none()));
    println!("commit={expiry} case=expiry expired={BETTER} canonical_ns={}", elapsed.as_nanos());
}
