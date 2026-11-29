//! End-to-end Criterion benchmark measuring steady-state native payload builder flow for both
//! validity (predicate-gated) and standard transactions through [`BaseTransactionPool`] and
//! [`BasePayloadBuilder::try_build`].
//!
//! Point timings and the late-start deadline probe are **observational** performance measurements;
//! deterministic milestone-gated correctness checks live in
//! `crates/execution/payload/tests/builder_tx_flow.rs`. Block 1 warmup uses a generous 60s
//! `predicate_eval_hard_cutoff` so 100% of resting transactions settle before Block 2 is measured.
//! Fixtures use EIP-1559 transactions carrying distinct-address [`ValidityPredicate::Balance`]
//! predicates.
//!
//! Defaults to mainnet validity-pool scale (`40_000`) and a `20 ms` observational late-start probe.
//! Override via `BUILDER_FLOW_BENCH_VALIDITY_COUNT` and `BUILDER_FLOW_BENCH_DEADLINE_MS`.
//!
//! ```sh
//! cargo bench -p base-execution-payload-builder --bench builder_tx_flow
//! ```

use std::{
    hint::black_box,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use alloy_consensus::{Header, SignableTransaction, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{
    Address, B256, Bytes, Sealed, TxHash, TxKind, U256, keccak256, map::B256Set,
};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_chains::{BaseUpgrade, ChainConfig};
use base_common_consensus::{
    BasePrimitives, BaseTransactionSigned, BaseTxEnvelope, Predeploys, TxDeposit,
};
use base_common_evm::BaseTime;
use base_execution_chainspec::{BaseChainSpec, BaseChainSpecBuilder};
use base_execution_evm::BaseEvmConfig;
use base_execution_payload_builder::{
    BaseBuiltPayload, BasePayloadBuilder, BasePayloadBuilderAttributes, config::BaseBuilderConfig,
    payload::EthPayloadBuilderAttributes,
};
use base_execution_txpool::{
    BaseL1BlockInfo, BaseOrdering, BasePooledTransaction, BaseTransactionPool,
    BaseTransactionValidator, GuardLimits, ValidityDormancyMode, ValidityOperator,
    ValidityPoolLimits, ValidityPredicate,
};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use reth_basic_payload_builder::{BuildArguments, BuildOutcome, PayloadBuilder, PayloadConfig};
use reth_ethereum_forks::ForkCondition;
use reth_payload_builder::PayloadId;
use reth_primitives_traits::{SealedHeader, SignedTransaction, WithEncoded};
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_revm::cached::CachedReads;
use reth_tasks::{CancelOnDrop, Runtime};
use reth_transaction_pool::{
    Pool, PoolConfig, PoolTransaction, SubPoolLimit, TransactionOrigin, TransactionPool,
    blobstore::InMemoryBlobStore, validate::EthTransactionValidatorBuilder,
};
use reth_trie_common::{HashedPostState, updates::TrieUpdates};
use reth_trie_parallel::state_root_task::{
    PayloadStateRootHandle, StateRootComputeOutcome, StateRootHandle, StateRootTaskCancelGuard,
};

type Client = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
type BenchPool = BaseTransactionPool<Client, InMemoryBlobStore, BaseEvmConfig>;

const ONE_ETHER: u128 = 1_000_000_000_000_000_000;
const MIB: usize = 1024 * 1024;
const DENIM_TIMESTAMP: u64 = 2;
const TRANSFER_GAS: u64 = 21_000;
const BLOCK_GAS_LIMIT: u64 = 2_500_000;
const DEFAULT_VALIDITY_POOL_FULL: usize = 40_000;
const DEFAULT_LATE_START_DEADLINE_MS: u64 = 20;
const DEMAND_PER_CLASS: usize = 60;

const fn chain_id() -> u64 {
    ChainConfig::mainnet().chain_id
}

fn validity_pool_full() -> usize {
    std::env::var("BUILDER_FLOW_BENCH_VALIDITY_COUNT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n >= DEMAND_PER_CLASS + 2)
        .unwrap_or(DEFAULT_VALIDITY_POOL_FULL)
}

fn late_start_deadline() -> Duration {
    let ms = std::env::var("BUILDER_FLOW_BENCH_DEADLINE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_LATE_START_DEADLINE_MS);
    Duration::from_millis(ms)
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
    input[0] = 0xFD;
    input[1..].copy_from_slice(&(index as u64).to_be_bytes());
    Address::from_word(keccak256(input))
}

fn standard_tx(signer: &PrivateKeySigner, tip: u128) -> BasePooledTransaction {
    let tx = TxEip1559 {
        chain_id: chain_id(),
        nonce: 0,
        gas_limit: TRANSFER_GAS,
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
) -> BasePooledTransaction {
    standard_tx(signer, tip).with_validity_predicates(vec![ValidityPredicate::Balance {
        address: watched_address(index),
        op: ValidityOperator::Equal,
        value: U256::ONE,
    }])
}

fn deposit_tx(block_number: u64) -> WithEncoded<BaseTransactionSigned> {
    let deposit = TxDeposit {
        source_hash: keccak256(block_number.to_be_bytes()),
        from: Address::repeat_byte(0x11),
        to: TxKind::Call(Address::repeat_byte(0x22)),
        mint: 0,
        value: U256::ZERO,
        gas_limit: TRANSFER_GAS,
        is_system_transaction: false,
        input: Bytes::new(),
    };
    let envelope = BaseTxEnvelope::Deposit(Sealed::new(deposit));
    let raw = Bytes::from(envelope.encoded_2718());
    WithEncoded::new(raw, BaseTransactionSigned::from(envelope))
}

fn instant_state_root_handle() -> PayloadStateRootHandle {
    let (updates_tx, _updates_rx) = crossbeam_channel::unbounded();
    let (cancel_guard, _cancel_rx) = StateRootTaskCancelGuard::channel();
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let (_hashed_state_tx, hashed_state_rx) = std::sync::mpsc::channel();
    result_tx
        .send(Ok(StateRootComputeOutcome {
            state_root: B256::repeat_byte(0x42),
            trie_updates: Arc::new(TrieUpdates::default()),
            hashed_state: Arc::new(HashedPostState::default()),
        }))
        .unwrap();
    StateRootHandle::new(B256::ZERO, updates_tx, cancel_guard, result_rx, hashed_state_rx)
        .into_payload_state_root_handle()
}

struct SteadyStateBench {
    runtime: tokio::runtime::Runtime,
    client: Client,
    builder: BasePayloadBuilder<BenchPool, Client, BaseEvmConfig>,
    parent: Arc<SealedHeader<Header>>,
    standard_hashes: B256Set,
    valid_validity_hashes: B256Set,
}

impl SteadyStateBench {
    fn setup(
        validity_cap: usize,
        dormancy: ValidityDormancyMode,
        standard_spec: &[(usize, u128)],
        valid_validity_spec: &[(usize, u128)],
        resting_spec: &[(usize, u128)],
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let chain_spec = Arc::new(
            BaseChainSpecBuilder::base_mainnet()
                .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(DENIM_TIMESTAMP))
                .build(),
        );
        let genesis_header = Header {
            number: 0,
            timestamp: DENIM_TIMESTAMP - 1,
            gas_limit: BLOCK_GAS_LIMIT,
            ..Default::default()
        };
        let genesis_parent = Arc::new(SealedHeader::seal_slow(genesis_header.clone()));
        let client = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_genesis_block();
        client.add_header(genesis_parent.hash(), genesis_header);
        client.add_account(
            Predeploys::BASE_TIME,
            ExtendedAccount::new(0, U256::ZERO).extend_storage([(
                B256::from(BaseTime::IMPLEMENTATION_SLOT),
                U256::from_be_slice(BaseTime::IMPLEMENTATION_ADDRESS.as_slice()),
            )]),
        );

        let evm_config = BaseEvmConfig::base(Arc::clone(&chain_spec));
        let (pool, builder, resting_txs) = runtime.block_on(async {
            let blob_store = InMemoryBlobStore::default();
            let validator = EthTransactionValidatorBuilder::new(client.clone(), evm_config.clone())
                .no_shanghai()
                .no_cancun()
                .build_with_tasks(Runtime::test(), blob_store.clone())
                .map(|inner| {
                    let validator = BaseTransactionValidator::with_block_info(
                        inner,
                        BaseL1BlockInfo::default(),
                    );
                    let header = Header { timestamp: DENIM_TIMESTAMP, ..Default::default() };
                    validator.update_l1_block_info::<_, TxEip1559>(&header, &[]);
                    validator
                });
            let config = PoolConfig {
                pending_limit: SubPoolLimit::new(50_000, 125 * MIB),
                queued_limit: SubPoolLimit::new(20_000, 50 * MIB),
                ..PoolConfig::default()
            };
            let ordering = BaseOrdering::default();
            let inner = Pool::new(validator, ordering.clone(), blob_store, config);
            let pool = BaseTransactionPool::new(inner, ordering)
                .with_guard_limits(GuardLimits::default())
                .with_validity_pool_limits(
                    ValidityPoolLimits::inherit()
                        .with_max_txs(validity_cap)
                        .with_max_size(125 * MIB),
                )
                .with_validity_dormancy(dormancy);

            // Build resting txs before warmup; they are admitted in per-block batches below the
            // default 10ms `predicate_eval_hard_cutoff` so every tx actually rests/becomes dormant.
            let mut resting_txs = Vec::new();
            let mut r_idx = 0usize;
            for &(count, tip) in resting_spec {
                for offset in 0..count {
                    let signer = seeded_signer(&client, 3, r_idx);
                    resting_txs.push(resting_validity_tx(
                        &signer,
                        tip + (offset as u128 % 20),
                        r_idx,
                    ));
                    r_idx += 1;
                }
            }

            // Ensure Block 1 evaluates and parks 100% of seeded resting txs without hitting the
            // 10ms `predicate_eval_hard_cutoff` so steady-state measurements never see un-parked
            // leftovers.
            let builder_config = BaseBuilderConfig {
                predicate_eval_hard_cutoff: Duration::from_secs(60),
                ..BaseBuilderConfig::default()
            };
            let builder = BasePayloadBuilder::with_builder_config(
                pool.clone(),
                client.clone(),
                evm_config,
                builder_config,
            );
            (pool, builder, resting_txs)
        });

        let mut bench = Self {
            runtime,
            client,
            builder,
            parent: genesis_parent,
            standard_hashes: B256Set::default(),
            valid_validity_hashes: B256Set::default(),
        };

        // Warm the resting set / pool dormancy index across realistic per-block arrival batches
        // so all resting txs are evaluated and parked without hitting the 10ms eval cutoff.
        if !resting_txs.is_empty() {
            bench.runtime.block_on(async {
                for res in pool.add_transactions(TransactionOrigin::External, resting_txs).await {
                    res.expect("resting admission must succeed");
                }
            });
        }
        let _ = bench.build_one(None);

        // Now add eligible steady-state demand for Block 2+ iterations.
        bench.runtime.block_on(async {
            let mut demand = Vec::new();
            let mut s_idx = 0usize;
            for &(count, tip) in standard_spec {
                for offset in 0..count {
                    let signer = seeded_signer(&bench.client, 1, s_idx);
                    let tx = standard_tx(&signer, tip + (offset as u128 % 10));
                    bench.standard_hashes.insert(*tx.hash());
                    demand.push(tx);
                    s_idx += 1;
                }
            }
            let mut v_idx = 0usize;
            for &(count, tip) in valid_validity_spec {
                for offset in 0..count {
                    let signer = seeded_signer(&bench.client, 2, v_idx);
                    let tx = valid_validity_tx(&signer, tip + (offset as u128 % 10));
                    bench.valid_validity_hashes.insert(*tx.hash());
                    demand.push(tx);
                    v_idx += 1;
                }
            }
            for res in pool.add_transactions(TransactionOrigin::External, demand).await {
                res.expect("demand admission must succeed");
            }
        });

        bench
    }

    fn build_one(&mut self, deadline: Option<Duration>) -> (Duration, usize, usize, bool) {
        let next_number = self.parent.number + 1;
        let next_timestamp = self.parent.timestamp + 1;
        let payload_id = PayloadId::new(next_number.to_be_bytes());
        let attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope> {
            payload_attributes: EthPayloadBuilderAttributes {
                id: payload_id,
                parent: self.parent.hash(),
                timestamp: next_timestamp,
                parent_beacon_block_root: Some(B256::ZERO),
                ..Default::default()
            },
            transactions: vec![deposit_tx(next_number)],
            gas_limit: Some(BLOCK_GAS_LIMIT),
            ..Default::default()
        };
        let config = PayloadConfig::new(Arc::clone(&self.parent), attributes, payload_id);
        let cancel = CancelOnDrop::default();
        let cancel_handle = cancel.clone();
        let args = BuildArguments::new(
            CachedReads::default(),
            None,
            Some(instant_state_root_handle()),
            config,
            cancel,
            None,
        );

        let start = Instant::now();
        let outcome = if let Some(budget) = deadline {
            let done = (Mutex::new(false), Condvar::new());
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let (lock, cvar) = &done;
                    let guard = lock.lock().unwrap();
                    let (guard, _) =
                        cvar.wait_timeout_while(guard, budget, |finished| !*finished).unwrap();
                    if !*guard {
                        cancel_handle.request_finalization();
                    }
                });
                let result = self.builder.try_build(args);
                let (lock, cvar) = &done;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
                result
            })
        } else {
            self.builder.try_build(args)
        };
        let elapsed = start.elapsed();
        drop(cancel_handle);

        let payload: BaseBuiltPayload<BasePrimitives> =
            match outcome.expect("try_build must succeed") {
                BuildOutcome::Freeze(payload) | BuildOutcome::Better { payload, .. } => payload,
                other => panic!("expected built payload, got {other:?}"),
            };

        let header = payload.block().header().clone();
        let block_hash = payload.block().hash();
        let tx_hashes: Vec<TxHash> =
            payload.block().body().transactions.iter().map(|tx| tx.tx_hash()).collect();
        let std_count = tx_hashes.iter().filter(|h| self.standard_hashes.contains(*h)).count();
        let val_count =
            tx_hashes.iter().filter(|h| self.valid_validity_hashes.contains(*h)).count();
        let deposit_only = tx_hashes.len() <= 1;

        self.client.add_header(block_hash, header.clone());
        self.parent = Arc::new(SealedHeader::new(header, block_hash));

        (elapsed, std_count, val_count, deposit_only)
    }
}

fn builder_tx_flow_benches(c: &mut Criterion) {
    let full = validity_pool_full();
    let deadline = late_start_deadline();
    let resting_full = full - DEMAND_PER_CLASS;
    let half_resting = resting_full / 2;

    struct ScenarioSpec {
        name: &'static str,
        standard: Vec<(usize, u128)>,
        valid_validity: Vec<(usize, u128)>,
        resting: Vec<(usize, u128)>,
    }

    let scenarios = vec![
        ScenarioSpec {
            name: "standard_only",
            standard: vec![(DEMAND_PER_CLASS, 100)],
            valid_validity: vec![],
            resting: vec![],
        },
        ScenarioSpec {
            name: "valid_validity_only",
            standard: vec![],
            valid_validity: vec![(DEMAND_PER_CLASS, 100)],
            resting: vec![],
        },
        ScenarioSpec {
            name: "balanced_mixed",
            standard: vec![(DEMAND_PER_CLASS, 100)],
            valid_validity: vec![(DEMAND_PER_CLASS, 100)],
            resting: vec![],
        },
        ScenarioSpec {
            name: "resting_low_tip",
            standard: vec![(DEMAND_PER_CLASS, 100)],
            valid_validity: vec![(DEMAND_PER_CLASS, 100)],
            resting: vec![(resting_full, 5)],
        },
        ScenarioSpec {
            name: "full_validity_mixed_tips",
            standard: vec![(DEMAND_PER_CLASS, 100)],
            valid_validity: vec![(DEMAND_PER_CLASS, 100)],
            resting: vec![(half_resting, 500), (resting_full - half_resting, 5)],
        },
        ScenarioSpec {
            name: "full_validity_high_tip_resting",
            standard: vec![(DEMAND_PER_CLASS, 50)],
            valid_validity: vec![(DEMAND_PER_CLASS, 50)],
            resting: vec![(resting_full, 500)],
        },
    ];

    let mut group = c.benchmark_group("payload_builder/tx_flow");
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
            let mut bench = SteadyStateBench::setup(
                full,
                dormancy,
                &spec.standard,
                &spec.valid_validity,
                &spec.resting,
            );
            let id = format!("{}/{mode_label}", spec.name);

            // Late-start deadline probe (single steady-state block under `deadline`).
            let (probe_elapsed, std_n, val_n, deposit_only) = bench.build_one(Some(deadline));
            eprintln!(
                "[builder_tx_flow late_start={:?}] {id}: elapsed={:.2}ms std={std_n} valid_val={val_n} deposit_only={deposit_only}",
                deadline,
                probe_elapsed.as_secs_f64() * 1_000.0,
            );

            group.bench_function(BenchmarkId::new("steady_block", &id), |b| {
                b.iter(|| {
                    let (_, s, v, d) = bench.build_one(None);
                    black_box((s, v, d));
                });
            });
        }
    }

    group.finish();
}

criterion_group!(benches, builder_tx_flow_benches);
criterion_main!(benches);
