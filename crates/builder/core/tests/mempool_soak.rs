//! A bounded soak of a node building from the mempool: thousands of transactions over many
//! blocks, with nonce gaps, replacements, same-block backruns and transactions no block may
//! include. Every valid transaction lands, a backrun lands right after the write it waits for,
//! no invalid transaction lands, and the pool drains to what can never be included and has not
//! expired. The test
//! prints the mempool's latency from submission to Ready and the round trip of its builds.

use core::time::Duration;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Instant,
};

use alloy_consensus::TxEip1559;
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, TxHash, TxKind, U256, keccak256};
use alloy_provider::Provider;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionArgs, BuilderApiExtensionConfig, BuilderConfig,
    MempoolFlag,
    test_utils::{
        ChainDriverExt, LocalInstanceBuilder, ONE_ETH, VALIDITY_EXPIRY_BLOCKS,
        generate_signer_from_seed, sign_base_tx, validity_expiry,
    },
};
use base_common_consensus::BaseTypedTransaction;
use base_mempool::Status;
use base_mempool_actor::MempoolMode;
use base_mempool_rpc::{
    InsertResponse, TransactionValidity, ValidatedTransaction, ValidityOperator, ValidityPredicate,
    WireVerdict,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use reth_node_metrics::recorder::install_prometheus_recorder;

const GWEI: u128 = 1_000_000_000;
const SEED: u64 = 0x50a4;
const ROUNDS: usize = 40;
/// Senders of plain transfers, each sending `PER_LANE` a round in nonce order.
const LANES: usize = 32;
const PER_LANE: u64 = 3;
/// Writer and backrunner pairs: each round, a writer funds a fresh address and its backrunner,
/// waiting on that balance and outbidding the writer, must land right after it.
const PAIRS: usize = 4;
/// Blocks after the last round for the pool to drain.
const DRAIN: usize = 10;

type Wire = ValidatedTransaction;

/// A transfer of one wei to `to`, tipping `tip` gwei, with `validity`.
fn transfer(
    signer: &PrivateKeySigner,
    chain_id: u64,
    nonce: u64,
    tip: u128,
    to: Address,
    validity: Vec<ValidityPredicate>,
) -> Wire {
    let tx = TxEip1559 {
        chain_id,
        nonce,
        gas_limit: 21_000,
        max_fee_per_gas: GWEI + tip * GWEI,
        max_priority_fee_per_gas: tip * GWEI,
        to: TxKind::Call(to),
        value: U256::from(1),
        ..Default::default()
    };
    let tx = sign_base_tx(signer, BaseTypedTransaction::Eip1559(tx)).expect("signs");
    ValidatedTransaction {
        sender: signer.address(),
        raw: tx.encoded_2718().into(),
        validity: TransactionValidity { validity, validity_signature: None },
    }
}

/// The node's metric series starting with `prefix`.
fn series(prefix: &str) -> BTreeMap<String, f64> {
    let text = install_prometheus_recorder().handle().render();
    text.lines()
        .filter(|line| line.starts_with(prefix))
        .filter_map(|line| {
            let (series, value) = line.rsplit_once(' ')?;
            Some((series.to_owned(), value.parse().ok()?))
        })
        .collect()
}

/// The `p`th percentile of `samples`, sorted.
fn percentile(samples: &[Duration], p: usize) -> Duration {
    samples[(samples.len() - 1) * p / 100]
}

#[tokio::test(flavor = "multi_thread")]
async fn once_on_a_bounded_soak_includes_every_valid_transaction_and_drains() -> eyre::Result<()> {
    let config = BuilderConfig::for_tests().with_mempool_flag(MempoolFlag::On);
    let rpc = BuilderApiExtensionArgs::from(BuilderApiExtensionConfig::default())
        .with_mempool(Arc::clone(&config.mempool));
    let instance =
        LocalInstanceBuilder::new(config).install_ext::<BuilderApiExtension>(rpc).build().await?;
    let Some(MempoolMode::On(mempool)) = instance.builder_config().mempool.get().cloned() else {
        panic!("the payload service starts the mempool");
    };
    let driver = instance.driver().await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let account = |kind: &str, n: usize| generate_signer_from_seed(&format!("soak/{kind}/{n}"));
    let lanes: Vec<_> = (0..LANES).map(|n| account("lane", n)).collect();
    let writers: Vec<_> = (0..PAIRS).map(|n| account("writer", n)).collect();
    let backrunners: Vec<_> = (0..PAIRS).map(|n| account("backrunner", n)).collect();
    let spare: Vec<_> = (0..ROUNDS * 2).map(|n| account("spare", n)).collect();
    let poor: Vec<_> = (0..ROUNDS).map(|n| account("poor", n)).collect();
    let rich = lanes.iter().chain(&writers).chain(&backrunners).chain(&spare);
    driver.fund_many(rich.map(PrivateKeySigner::address).collect(), ONE_ETH).await?;
    driver.fund_many(poor.iter().map(PrivateKeySigner::address).collect(), 1).await?;
    // The funding deposit is sent from each account, so each starts at nonce 1.
    let mut lane_nonce = [1u64; LANES];
    let mut pair_nonce = [1u64; PAIRS];
    let mut held: Vec<Option<Wire>> = vec![None; LANES];

    let mut rng = StdRng::seed_from_u64(SEED);
    let (mut valid, mut invalid) = (HashSet::<TxHash>::new(), HashSet::<TxHash>::new());
    // What no block may include, with the last block it may live to.
    let mut never = HashMap::<TxHash, u64>::new();
    let mut backruns = Vec::<(TxHash, TxHash)>::new();
    let mut included = HashMap::<TxHash, (u64, usize)>::new();
    let mut inserts = Vec::new();
    // Each submission's round, sender and answer, to explain a failure.
    let mut submitted = HashMap::<TxHash, (usize, Address, WireVerdict)>::new();
    let (mut sent, mut refused) = (0, 0);
    let started = Instant::now();
    let before = series("reth_mempool_");

    let mut head = driver.provider().get_block_number().await?;
    for round in 0..ROUNDS + DRAIN {
        let expiry = validity_expiry(head);
        let (mut first, mut second) = (Vec::new(), Vec::new());
        // A transaction held back opens a gap in its lane until the next round.
        first.extend(held.iter_mut().filter_map(Option::take));
        if round < ROUNDS {
            for lane in 0..LANES {
                for n in 0..PER_LANE {
                    let nonce = lane_nonce[lane];
                    lane_nonce[lane] += 1;
                    let tip = rng.random_range(1..=4);
                    let to = Address::random();
                    let tx = transfer(&lanes[lane], chain_id, nonce, tip, to, Vec::new());
                    valid.insert(keccak256(&tx.raw));
                    if n == 0 && rng.random_bool(0.1) {
                        held[lane] = Some(tx);
                    } else if n == PER_LANE - 1 && rng.random_bool(0.05) {
                        // Replaced before any block: only the replacement may land.
                        valid.remove(&keccak256(&tx.raw));
                        invalid.insert(keccak256(&tx.raw));
                        first.push(tx);
                        let to = Address::random();
                        let tx = transfer(&lanes[lane], chain_id, nonce, tip * 2, to, Vec::new());
                        valid.insert(keccak256(&tx.raw));
                        second.push(tx);
                    } else {
                        first.push(tx);
                    }
                }
            }
            for pair in 0..PAIRS {
                let target = Address::random();
                let nonce = pair_nonce[pair];
                pair_nonce[pair] += 1;
                let write = transfer(&writers[pair], chain_id, nonce, 1, target, Vec::new());
                let waits = vec![
                    ValidityPredicate::Balance {
                        address: target,
                        op: ValidityOperator::GreaterThanOrEqual,
                        value: U256::from(1),
                    },
                    expiry.clone(),
                ];
                let backrun = transfer(&backrunners[pair], chain_id, nonce, 10, target, waits);
                backruns.push((keccak256(&write.raw), keccak256(&backrun.raw)));
                valid.extend([keccak256(&write.raw), keccak256(&backrun.raw)]);
                first.extend([backrun, write]);
            }
            // What no block may include: another chain, a used nonce, a balance too low,
            // and a condition on an address nothing writes.
            let to = Address::random();
            let foreign = transfer(&spare[2 * round], chain_id + 1, 1, 1, to, Vec::new());
            let used = transfer(&lanes[round % LANES], chain_id, 0, 1, to, Vec::new());
            let poor = transfer(&poor[round], chain_id, 1, 1, to, Vec::new());
            let waits = vec![
                ValidityPredicate::Balance {
                    address: Address::repeat_byte(0xee),
                    op: ValidityOperator::Equal,
                    value: U256::from(1),
                },
                expiry.clone(),
            ];
            let waiting = transfer(&spare[2 * round + 1], chain_id, 1, 1, to, waits);
            never.insert(keccak256(&waiting.raw), head + VALIDITY_EXPIRY_BLOCKS);
            for tx in [foreign, used, poor, waiting] {
                invalid.insert(keccak256(&tx.raw));
                first.push(tx);
            }
        }
        for batch in [first, second] {
            if batch.is_empty() {
                continue;
            }
            sent += batch.len();
            let hashes: Vec<_> = batch.iter().map(|tx| keccak256(&tx.raw)).collect();
            let senders: Vec<_> = batch.iter().map(|tx| tx.sender).collect();
            let start = Instant::now();
            let response: InsertResponse = driver
                .provider()
                .raw_request("base_insertValidatedTransactionsV2".into(), (batch, false))
                .await?;
            inserts.push(start.elapsed());
            let verdicts = response.verdicts;
            refused += verdicts.iter().filter(|verdict| **verdict != WireVerdict::Held).count();
            for ((hash, sender), verdict) in hashes.into_iter().zip(senders).zip(verdicts) {
                submitted.insert(hash, (round, sender, verdict));
            }
        }

        let block = driver.build_new_block().await?;
        head = block.header.number;
        for (index, hash) in block.transactions.hashes().enumerate() {
            included.insert(hash, (block.header.number, index));
        }
        if round >= ROUNDS && valid.iter().all(|hash| included.contains_key(hash)) {
            break;
        }
    }
    let elapsed = started.elapsed();

    let missing: Vec<_> = valid
        .iter()
        .filter(|hash| !included.contains_key(*hash))
        .map(|hash| (hash, submitted.get(hash), mempool.get(hash).map(|record| record.status)))
        .collect();
    assert!(missing.is_empty(), "{} valid transactions never landed: {missing:?}", missing.len());
    let landed: Vec<_> = invalid.iter().filter(|hash| included.contains_key(*hash)).collect();
    assert!(landed.is_empty(), "invalid transactions landed: {landed:?}");
    for (write, backrun) in &backruns {
        let (write, backrun) = (included[write], included[backrun]);
        assert_eq!((backrun.0, backrun.1), (write.0, write.1 + 1), "a backrun follows its write");
    }
    // The next block is past the last block of an expired one.
    let alive: Vec<_> =
        never.iter().filter(|&(_, last)| *last > head).map(|(hash, _)| hash).collect();
    for _ in 0..500 {
        if mempool.len() == alive.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(mempool.len(), alive.len(), "the pool drains to what it can never include");
    assert!(alive.len() < never.len(), "the soak outlives the first expiries");
    for hash in alive {
        assert_eq!(mempool.get(hash).map(|record| record.status), Some(Status::Parked));
    }
    assert!(mempool.audit().expect("the pool runs").is_ok());
    let health = ["alerts", "resyncs", "rewinds", "busy", "build_parent_unknown"];
    for (series, value) in series("reth_mempool_") {
        if health.iter().any(|name| series.starts_with(&format!("reth_mempool_{name}"))) {
            let grown = value - before.get(&series).copied().unwrap_or_default();
            assert_eq!(grown, 0.0, "{series}");
        }
    }

    inserts.sort();
    println!(
        "soak: {sent} sent, {refused} refused, {} valid landed, {} blocks, {elapsed:?}",
        valid.len(),
        included.values().map(|(number, _)| number).collect::<HashSet<_>>().len()
    );
    println!(
        "insert round trip per batch: p50 {:?}, p99 {:?}, max {:?}",
        percentile(&inserts, 50),
        percentile(&inserts, 99),
        inserts.last().unwrap()
    );
    for (series, value) in
        series("reth_mempool_ready_latency").into_iter().chain(series("reth_mempool_build_seconds"))
    {
        println!("{series} {value}");
    }
    Ok(())
}
