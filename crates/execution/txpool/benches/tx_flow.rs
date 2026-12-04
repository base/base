//! Criterion benchmarks measuring txpool selection latency for both validity and standard
//! transactions across a general matrix of pool compositions.
//!
//! Measures (observational wall-clock latency; deterministic correctness gating lives in
//! `crates/execution/txpool/tests/tx_flow_invariants.rs` and
//! `crates/execution/payload/tests/builder_tx_flow.rs`):
//! - `first_standard`: snapshot + selection work until the first eligible standard tx yields.
//! - `first_valid_validity`: snapshot + selection work until the first satisfied validity tx yields.
//! - `block_selection`: snapshot + yielding one block's worth of eligible transactions.
//!
//! Fixtures use EIP-1559 transactions carrying distinct-address [`ValidityPredicate::Balance`]
//! predicates at mainnet validity-pool scale (`40_000` by default; override with
//! `TX_FLOW_BENCH_VALIDITY_COUNT`):
//! ```sh
//! cargo bench -p base-execution-txpool --bench tx_flow
//! ```

use std::{
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_consensus::{Header, SignableTransaction, TxEip1559, transaction::SignerRecoverable};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{
    Address, B256, Bytes, TxKind, U256, keccak256,
    map::{B256Map, B256Set},
};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_chains::ChainConfig;
use base_common_consensus::{BasePrimitives, BaseTxEnvelope};
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::BaseEvmConfig;
use base_execution_txpool::{
    BaseL1BlockInfo, BaseOrdering, BasePooledTransaction, BaseTransactionPool,
    BaseTransactionValidator, BestTransactionsHold, GuardLimits, ParkableTransactionPool,
    ValidityDormancyMode, ValidityOperator, ValidityPoolLimits, ValidityPredicate,
};
use base_test_utils::build_test_genesis_everest;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_tasks::Runtime;
use reth_transaction_pool::{
    BestTransactionsAttributes, Pool, PoolConfig, PoolTransaction, SubPoolLimit, TransactionOrigin,
    TransactionPool, ValidPoolTransaction, blobstore::InMemoryBlobStore,
    validate::EthTransactionValidatorBuilder,
};
use revm::database::TransitionState;

type Client = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
type BenchPool = BaseTransactionPool<Client, InMemoryBlobStore, BaseEvmConfig>;

const BLOCK_TIMESTAMP: u64 = 1_700_000_000;

fn build_pool(pending_max: usize) -> (BenchPool, Client) {
    let mut genesis = build_test_genesis_everest();
    genesis.config.chain_id = chain_id();
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis));
    let client = MockEthProvider::<BasePrimitives>::new()
        .with_chain_spec(Arc::clone(&chain_spec))
        .with_genesis_block();
    let evm_config = BaseEvmConfig::base(Arc::clone(&chain_spec));
    let blob_store = InMemoryBlobStore::default();
    let validator = EthTransactionValidatorBuilder::new(client.clone(), evm_config)
        .no_shanghai()
        .no_cancun()
        .build_with_tasks(Runtime::test(), blob_store.clone())
        .map(|inner| {
            let validator =
                BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default());
            let header = Header { timestamp: BLOCK_TIMESTAMP, ..Default::default() };
            validator.update_l1_block_info::<_, TxEip1559>(&header, &[]);
            validator
        });
    let config = PoolConfig {
        pending_limit: SubPoolLimit::new(pending_max, 125 * MIB),
        queued_limit: SubPoolLimit::new(20_000, 50 * MIB),
        ..PoolConfig::default()
    };
    let ordering = BaseOrdering::default();
    let inner = Pool::new(validator, ordering.clone(), blob_store, config);
    let pool = BaseTransactionPool::new(inner, ordering).with_guard_limits(GuardLimits::default());
    (pool, client)
}

const ONE_ETHER: u128 = 1_000_000_000_000_000_000;
const MIB: usize = 1024 * 1024;
const DEFAULT_VALIDITY_POOL_FULL: usize = 40_000;
const PENDING_STANDARD: usize = 500;
const VALID_VALIDITY: usize = 200;
const BLOCK_CANDIDATES: usize = 120;

const fn chain_id() -> u64 {
    ChainConfig::mainnet().chain_id
}

fn validity_pool_full() -> usize {
    std::env::var("TX_FLOW_BENCH_VALIDITY_COUNT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n >= VALID_VALIDITY + 2)
        .unwrap_or(DEFAULT_VALIDITY_POOL_FULL)
}

fn seeded_signer(client: &Client, domain: u8, index: usize) -> PrivateKeySigner {
    let mut input = [0u8; 9];
    input[0] = domain;
    input[1..].copy_from_slice(&(index as u64).to_be_bytes());
    let signer = PrivateKeySigner::from_bytes(&keccak256(input)).expect("valid secp256k1 key");
    client.add_account(signer.address(), ExtendedAccount::new(0, U256::from(ONE_ETHER)));
    signer
}

fn watched_address(index: usize) -> Address {
    let mut input = [0u8; 9];
    input[0] = 0xFE;
    input[1..].copy_from_slice(&(index as u64).to_be_bytes());
    Address::from_word(keccak256(input))
}

fn standard_tx(signer: &PrivateKeySigner, tip: u128) -> BasePooledTransaction {
    let tx = TxEip1559 {
        chain_id: chain_id(),
        nonce: 0,
        gas_limit: 50_000,
        max_fee_per_gas: tip.saturating_add(1_000),
        max_priority_fee_per_gas: tip,
        to: TxKind::Call(Address::repeat_byte(0xEE)),
        value: U256::ZERO,
        access_list: Default::default(),
        input: Bytes::new(),
    };
    let signature = signer.sign_hash_sync(&tx.signature_hash()).expect("sign tx");
    let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(signature));
    let recovered = envelope.clone().try_into_recovered().expect("recover signer");
    BasePooledTransaction::new(recovered, envelope.encode_2718_len())
}

fn valid_validity_tx(signer: &PrivateKeySigner, tip: u128) -> BasePooledTransaction {
    standard_tx(signer, tip).with_validity_predicates(vec![ValidityPredicate::BlockNumber {
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::from(1),
    }])
}

fn resting_validity_tx(
    signer: &PrivateKeySigner,
    tip: u128,
    index: usize,
) -> (BasePooledTransaction, ValidityPredicate) {
    let predicate = ValidityPredicate::Balance {
        address: watched_address(index),
        op: ValidityOperator::Equal,
        value: U256::ONE,
    };
    let tx = standard_tx(signer, tip).with_validity_predicates(vec![predicate.clone()]);
    (tx, predicate)
}

#[derive(Clone)]
struct BenchHold {
    resting: Arc<B256Set>,
}

impl BestTransactionsHold<BasePooledTransaction> for BenchHold {
    fn hold(&mut self, transaction: &ValidPoolTransaction<BasePooledTransaction>) -> bool {
        self.resting.contains(transaction.hash())
    }

    fn record_duration(&mut self, _duration: Duration) {}
}

struct ScenarioPool {
    pool: BenchPool,
    _runtime: tokio::runtime::Runtime,
    dormancy: ValidityDormancyMode,
    standard_hashes: B256Set,
    valid_validity_hashes: B256Set,
    resting_hashes: Arc<B256Set>,
}

fn block_hash(n: u64) -> B256 {
    B256::from(U256::from(n))
}

fn build_scenario(
    dormancy: ValidityDormancyMode,
    validity_cap: usize,
    standard_spec: &[(usize, u128)],
    valid_validity_spec: &[(usize, u128)],
    resting_spec: &[(usize, u128)],
) -> ScenarioPool {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let (pool, standard_hashes, valid_validity_hashes, resting_predicates) =
        runtime.block_on(async {
            let (base_pool, client) = build_pool(20_000);
            let pool = base_pool
                .with_validity_pool_limits(
                    ValidityPoolLimits::inherit()
                        .with_max_txs(validity_cap)
                        .with_max_size(125 * MIB),
                )
                .with_validity_dormancy(dormancy);

            let mut standard_hashes = B256Set::default();
            let mut valid_validity_hashes = B256Set::default();
            let mut resting_predicates = B256Map::default();
            let mut txs = Vec::new();

            let mut s_idx = 0usize;
            for &(count, tip) in standard_spec {
                for offset in 0..count {
                    let signer = seeded_signer(&client, 1, s_idx);
                    let tx = standard_tx(&signer, tip + (offset as u128 % 10));
                    standard_hashes.insert(*tx.hash());
                    txs.push(tx);
                    s_idx += 1;
                }
            }
            let mut v_idx = 0usize;
            for &(count, tip) in valid_validity_spec {
                for offset in 0..count {
                    let signer = seeded_signer(&client, 2, v_idx);
                    let tx = valid_validity_tx(&signer, tip + (offset as u128 % 10));
                    valid_validity_hashes.insert(*tx.hash());
                    txs.push(tx);
                    v_idx += 1;
                }
            }
            let mut r_idx = 0usize;
            for &(count, tip) in resting_spec {
                for offset in 0..count {
                    let signer = seeded_signer(&client, 3, r_idx);
                    let (tx, pred) =
                        resting_validity_tx(&signer, tip + (offset as u128 % 20), r_idx);
                    resting_predicates.insert(*tx.hash(), pred);
                    txs.push(tx);
                    r_idx += 1;
                }
            }

            let results = pool.add_transactions(TransactionOrigin::External, txs).await;
            for res in results {
                res.expect("bench tx admission must succeed");
            }

            if dormancy == ValidityDormancyMode::Pool {
                let no_writes = TransitionState::default();
                let mut block1 =
                    pool.begin_dormancy_build(block_hash(0), 1, Some(&no_writes)).unwrap();
                for (hash, pred) in &resting_predicates {
                    block1.park(*hash, pred.clone());
                }
                block1.seal(block_hash(1));
            }

            (pool, standard_hashes, valid_validity_hashes, resting_predicates)
        });

    let resting_hashes = Arc::new(resting_predicates.keys().copied().collect());
    ScenarioPool {
        pool,
        _runtime: runtime,
        dormancy,
        standard_hashes,
        valid_validity_hashes,
        resting_hashes,
    }
}

impl ScenarioPool {
    fn select_until(
        &self,
        stop_on_standard: bool,
        stop_on_valid_validity: bool,
        max_yields: usize,
    ) -> (usize, usize) {
        let no_writes = TransitionState::default();
        let build = (self.dormancy == ValidityDormancyMode::Pool).then(|| {
            // Start block 2 on block_hash(1); the build is sealed back to block_hash(1) below
            // rather than dropped so the dormancy index stays intact across bench iterations.
            self.pool.begin_dormancy_build(block_hash(1), 2, Some(&no_writes)).unwrap()
        });
        let hold = (self.dormancy == ValidityDormancyMode::Resting)
            .then(|| Box::new(BenchHold { resting: Arc::clone(&self.resting_hashes) }) as _);

        let mut best = self.pool.best_transactions_with_attributes_and_parking(
            BestTransactionsAttributes::new(0, None),
            hold,
            build.as_ref(),
        );

        let mut std_seen = 0usize;
        let mut val_seen = 0usize;
        while std_seen + val_seen < max_yields {
            let Some(tx) = best.next() else { break };
            let hash = *tx.hash();
            if self.standard_hashes.contains(&hash) {
                std_seen += 1;
                best.mark_committed(&tx);
                if stop_on_standard {
                    break;
                }
            } else if self.valid_validity_hashes.contains(&hash) {
                val_seen += 1;
                best.mark_committed(&tx);
                if stop_on_valid_validity {
                    break;
                }
            } else {
                best.park(&tx);
            }
        }
        // Seal back to block_hash(1) so subsequent bench iterations keep the same dormant index.
        if let Some(build) = build {
            build.seal(block_hash(1));
        }
        (std_seen, val_seen)
    }
}

fn tx_flow_benches(c: &mut Criterion) {
    let full = validity_pool_full();
    let resting_full = full - VALID_VALIDITY;
    let half_resting = resting_full / 2;

    struct ScenarioSpec {
        name: &'static str,
        standard: Vec<(usize, u128)>,
        valid_validity: Vec<(usize, u128)>,
        resting: Vec<(usize, u128)>,
        has_standard: bool,
        has_valid_validity: bool,
    }

    let scenarios = vec![
        ScenarioSpec {
            name: "standard_only",
            standard: vec![(PENDING_STANDARD, 100)],
            valid_validity: vec![],
            resting: vec![],
            has_standard: true,
            has_valid_validity: false,
        },
        ScenarioSpec {
            name: "valid_validity_only",
            standard: vec![],
            valid_validity: vec![(VALID_VALIDITY, 100)],
            resting: vec![],
            has_standard: false,
            has_valid_validity: true,
        },
        ScenarioSpec {
            name: "balanced_mixed",
            standard: vec![(PENDING_STANDARD, 100)],
            valid_validity: vec![(VALID_VALIDITY, 100)],
            resting: vec![],
            has_standard: true,
            has_valid_validity: true,
        },
        ScenarioSpec {
            name: "resting_low_tip",
            standard: vec![(PENDING_STANDARD, 100)],
            valid_validity: vec![(VALID_VALIDITY, 100)],
            resting: vec![(resting_full, 5)],
            has_standard: true,
            has_valid_validity: true,
        },
        ScenarioSpec {
            name: "full_validity_mixed_tips",
            standard: vec![(PENDING_STANDARD, 100)],
            valid_validity: vec![(VALID_VALIDITY, 100)],
            resting: vec![(half_resting, 500), (resting_full - half_resting, 5)],
            has_standard: true,
            has_valid_validity: true,
        },
        ScenarioSpec {
            name: "full_validity_high_tip_resting",
            standard: vec![(PENDING_STANDARD, 50)],
            valid_validity: vec![(VALID_VALIDITY, 50)],
            resting: vec![(resting_full, 500)],
            has_standard: true,
            has_valid_validity: true,
        },
    ];

    let mut group = c.benchmark_group("txpool/tx_flow");
    group.sample_size(10);

    for spec in scenarios {
        let modes: &[(&str, ValidityDormancyMode)] = if spec.resting.is_empty() {
            &[("resting", ValidityDormancyMode::Resting)]
        } else {
            &[
                ("resting", ValidityDormancyMode::Resting),
                ("dormancy_pool", ValidityDormancyMode::Pool),
            ]
        };

        for &(mode_label, dormancy) in modes {
            let scenario =
                build_scenario(dormancy, full, &spec.standard, &spec.valid_validity, &spec.resting);
            let id_prefix = format!("{}/{mode_label}", spec.name);

            // Single probe summary printed for quick inspection.
            let t0 = Instant::now();
            let (s_cnt, v_cnt) = scenario.select_until(false, false, BLOCK_CANDIDATES);
            let probe_ms = t0.elapsed().as_secs_f64() * 1_000.0;
            eprintln!(
                "[tx_flow probe] {id_prefix}: validity_cap={full} block_select={probe_ms:.2}ms std={s_cnt} valid_val={v_cnt}"
            );

            if spec.has_standard {
                group.bench_with_input(
                    BenchmarkId::new("first_standard", &id_prefix),
                    &scenario,
                    |b, sc| {
                        b.iter(|| {
                            let (s, _) = sc.select_until(true, false, usize::MAX);
                            assert_eq!(black_box(s), 1);
                        });
                    },
                );
            }
            if spec.has_valid_validity {
                group.bench_with_input(
                    BenchmarkId::new("first_valid_validity", &id_prefix),
                    &scenario,
                    |b, sc| {
                        b.iter(|| {
                            let (_, v) = sc.select_until(false, true, usize::MAX);
                            assert_eq!(black_box(v), 1);
                        });
                    },
                );
            }
            group.bench_with_input(
                BenchmarkId::new("block_selection", &id_prefix),
                &scenario,
                |b, sc| {
                    b.iter(|| {
                        let (s, v) = sc.select_until(false, false, BLOCK_CANDIDATES);
                        black_box((s, v));
                    });
                },
            );
        }
    }

    group.finish();
}

criterion_group!(benches, tx_flow_benches);
criterion_main!(benches);
