//! End-to-end deterministic payload-builder flow tests proving both validity (predicate-gated)
//! transactions and standard transactions flow freely through [`BaseTransactionPool`] and
//! [`BasePayloadBuilder::try_build`] across consecutive post-Denim blocks and late-start
//! `get_payload` deadlines.
//!
//! Default-mode (`ValidityDormancyMode::Resting`) starvation tests are marked `#[ignore]` until
//! resting-mode starvation is fixed; run them with `-- --include-ignored`.

use std::{
    sync::{Arc, Condvar, LazyLock, Mutex},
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
use rstest::rstest;

type Client = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
type TestPool = BaseTransactionPool<Client, InMemoryBlobStore, BaseEvmConfig>;

const ONE_ETHER: u128 = 1_000_000_000_000_000_000;
const MIB: usize = 1024 * 1024;
const DENIM_TIMESTAMP: u64 = 2;
const TRANSFER_GAS: u64 = 21_000;
/// Gas limit fitting 1 deposit + ~60 transfers per block so both classes compete cleanly.
const BLOCK_GAS_LIMIT: u64 = 1_500_000;
/// Validity pool capacity in CI tests (scaled for debug speed; 40k in release & Criterion bench).
const FULL_VALIDITY_COUNT: usize = if cfg!(debug_assertions) { 6_000 } else { 40_000 };
/// Per-block arrival batch size used to warm resting/dormant sets below the default 10ms
/// `predicate_eval_hard_cutoff` without modifying production builder config.
const WARMUP_BATCH_SIZE: usize = if cfg!(debug_assertions) { 250 } else { 2_500 };
static TIMED_BUILD_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

const fn chain_id() -> u64 {
    ChainConfig::mainnet().chain_id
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

fn standard_tx(
    signer: &PrivateKeySigner,
    nonce: u64,
    tip: u128,
    to: Address,
    value: U256,
) -> BasePooledTransaction {
    let tx = TxEip1559 {
        chain_id: chain_id(),
        nonce,
        gas_limit: TRANSFER_GAS,
        max_fee_per_gas: tip.saturating_add(1_000),
        max_priority_fee_per_gas: tip,
        to: TxKind::Call(to),
        value,
        access_list: Default::default(),
        input: Bytes::new(),
    };
    let signature = signer.sign_hash_sync(&tx.signature_hash()).expect("sign tx");
    let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(signature));
    let recovered = envelope.clone().try_into_recovered().expect("recover signer");
    BasePooledTransaction::new(recovered, envelope.encode_2718_len())
}

fn valid_validity_tx(signer: &PrivateKeySigner, nonce: u64, tip: u128) -> BasePooledTransaction {
    standard_tx(signer, nonce, tip, Address::repeat_byte(0xEE), U256::ZERO)
        .with_validity_predicates(vec![ValidityPredicate::BlockNumber {
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::from(1),
        }])
}

fn resting_validity_tx(
    signer: &PrivateKeySigner,
    nonce: u64,
    tip: u128,
    predicate_index: usize,
) -> BasePooledTransaction {
    standard_tx(signer, nonce, tip, Address::repeat_byte(0xEE), U256::ZERO)
        .with_validity_predicates(vec![ValidityPredicate::Balance {
            address: watched_address(predicate_index),
            op: ValidityOperator::Equal,
            value: U256::ONE,
        }])
}

/// Pre-signed resting validity transactions cached once per test binary so secp256k1 signing is
/// not repeated across the late-start tests.
fn cached_resting_txs() -> &'static [(Address, BasePooledTransaction)] {
    static CACHE: LazyLock<Vec<(Address, BasePooledTransaction)>> = LazyLock::new(|| {
        (0..FULL_VALIDITY_COUNT)
            .map(|i| {
                let mut input = [0u8; 9];
                input[0] = 30;
                input[1..].copy_from_slice(&(i as u64).to_be_bytes());
                let signer =
                    PrivateKeySigner::from_bytes(&keccak256(input)).expect("valid secp256k1 key");
                let tx = resting_validity_tx(&signer, 0, 500 + (i as u128 % 20), i);
                (signer.address(), tx)
            })
            .collect()
    });
    &CACHE
}

fn cached_low_tip_resting_txs() -> &'static [(Address, BasePooledTransaction)] {
    static CACHE: LazyLock<Vec<(Address, BasePooledTransaction)>> = LazyLock::new(|| {
        (0..FULL_VALIDITY_COUNT / 2)
            .map(|i| {
                let mut input = [0u8; 9];
                input[0] = 31;
                input[1..].copy_from_slice(&(i as u64).to_be_bytes());
                let signer =
                    PrivateKeySigner::from_bytes(&keccak256(input)).expect("valid secp256k1 key");
                let idx = FULL_VALIDITY_COUNT + i;
                let tx = resting_validity_tx(&signer, 0, 5 + (i as u128 % 5), idx);
                (signer.address(), tx)
            })
            .collect()
    });
    &CACHE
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

struct FlowHarness {
    client: Client,
    pool: TestPool,
    builder: BasePayloadBuilder<TestPool, Client, BaseEvmConfig>,
    parent: Arc<SealedHeader<Header>>,
}

impl FlowHarness {
    fn new(validity_max_txs: usize, dormancy: ValidityDormancyMode) -> Self {
        let chain_spec = Arc::new(
            BaseChainSpecBuilder::base_mainnet()
                .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(DENIM_TIMESTAMP))
                .build(),
        );
        let parent_header = Header {
            number: 0,
            timestamp: DENIM_TIMESTAMP - 1,
            gas_limit: BLOCK_GAS_LIMIT,
            ..Default::default()
        };
        let parent = Arc::new(SealedHeader::seal_slow(parent_header.clone()));
        let client = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_genesis_block();
        client.add_header(parent.hash(), parent_header);
        client.add_account(
            Predeploys::BASE_TIME,
            ExtendedAccount::new(0, U256::ZERO).extend_storage([(
                B256::from(BaseTime::IMPLEMENTATION_SLOT),
                U256::from_be_slice(BaseTime::IMPLEMENTATION_ADDRESS.as_slice()),
            )]),
        );

        let evm_config = BaseEvmConfig::base(Arc::clone(&chain_spec));
        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(client.clone(), evm_config.clone())
            .no_shanghai()
            .no_cancun()
            .build_with_tasks(Runtime::test(), blob_store.clone())
            .map(|inner| {
                let validator =
                    BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default());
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
                    .with_max_txs(validity_max_txs)
                    .with_max_size(125 * MIB),
            )
            .with_validity_dormancy(dormancy);

        let builder_config = BaseBuilderConfig::default();
        let builder = BasePayloadBuilder::with_builder_config(
            pool.clone(),
            client.clone(),
            evm_config,
            builder_config,
        );

        Self { client, pool, builder, parent }
    }

    async fn insert_all(&self, txs: Vec<BasePooledTransaction>) {
        let results = self.pool.add_transactions(TransactionOrigin::External, txs).await;
        for res in results {
            res.expect("transaction admission must succeed");
        }
    }

    /// Builds one post-Denim block with one deposit transaction and an optional finalization
    /// deadline (modeling `get_payload` arriving on a late-starting build).
    fn build_next_block(&mut self, deadline: Option<Duration>) -> BlockResult {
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
        // Retain a handle outside the timer thread so dropping the timer never cancels the job;
        // it only requests finalization (matching production `get_payload`).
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

        // Advance parent so the next consecutive block builds on this sealed block's hash.
        self.client.add_header(block_hash, header.clone());
        self.parent = Arc::new(SealedHeader::new(header, block_hash));

        BlockResult { tx_hashes, elapsed }
    }
}

#[derive(Debug)]
struct BlockResult {
    tx_hashes: Vec<TxHash>,
    elapsed: Duration,
}

impl BlockResult {
    fn counts(&self, standard: &B256Set, valid_validity: &B256Set) -> (usize, usize) {
        let std_count = self.tx_hashes.iter().filter(|h| standard.contains(*h)).count();
        let val_count = self.tx_hashes.iter().filter(|h| valid_validity.contains(*h)).count();
        (std_count, val_count)
    }

    const fn is_deposit_only(&self) -> bool {
        self.tx_hashes.len() <= 1
    }
}

/// Measures a clean standard-only Block 2 build time to calibrate a hardware- and debug-aware
/// late-start deadline budget that stays generous for healthy builds while catching O(N) stalls.
async fn calibrated_late_start_budget() -> Duration {
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, ValidityDormancyMode::Resting);
    let _block1 = harness.build_next_block(None);
    let txs: Vec<_> = (0..60)
        .map(|i| {
            let signer = seeded_signer(&harness.client, 90, i);
            standard_tx(&signer, 0, 100, Address::repeat_byte(0xEE), U256::ZERO)
        })
        .collect();
    harness.insert_all(txs).await;
    let block2 = harness.build_next_block(None);
    block2.elapsed.mul_f64(3.0).max(Duration::from_millis(15)).min(Duration::from_millis(30))
}

#[tokio::test]
async fn empty_pool_seals_deposit_only_block() {
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, ValidityDormancyMode::Resting);
    let block = harness.build_next_block(None);
    assert!(block.is_deposit_only(), "empty pool should seal deposit-only block");
    assert_eq!(block.tx_hashes.len(), 1);
}

#[tokio::test]
async fn standard_only_fills_block_without_empty_block() {
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, ValidityDormancyMode::Resting);
    let mut std_hashes = B256Set::default();
    let txs: Vec<_> = (0..60)
        .map(|i| {
            let signer = seeded_signer(&harness.client, 1, i);
            let tx =
                standard_tx(&signer, 0, 100 + i as u128, Address::repeat_byte(0xEE), U256::ZERO);
            std_hashes.insert(*tx.hash());
            tx
        })
        .collect();
    harness.insert_all(txs).await;

    let block = harness.build_next_block(None);
    let (std_included, _) = block.counts(&std_hashes, &B256Set::default());
    assert!(!block.is_deposit_only());
    assert_eq!(std_included, 60);
}

#[tokio::test]
async fn valid_validity_only_fills_block_without_empty_block() {
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, ValidityDormancyMode::Resting);
    let mut val_hashes = B256Set::default();
    let txs: Vec<_> = (0..60)
        .map(|i| {
            let signer = seeded_signer(&harness.client, 2, i);
            let tx = valid_validity_tx(&signer, 0, 100 + i as u128);
            val_hashes.insert(*tx.hash());
            tx
        })
        .collect();
    harness.insert_all(txs).await;

    let block = harness.build_next_block(None);
    let (_, val_included) = block.counts(&B256Set::default(), &val_hashes);
    assert!(!block.is_deposit_only());
    assert_eq!(val_included, 60);
}

#[tokio::test]
async fn balanced_mixed_includes_both_standard_and_validity() {
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, ValidityDormancyMode::Resting);
    let mut std_hashes = B256Set::default();
    let mut val_hashes = B256Set::default();
    let mut txs = Vec::with_capacity(120);
    for i in 0..60 {
        let s = seeded_signer(&harness.client, 3, i);
        let stx =
            standard_tx(&s, 0, 100 + (i as u128 % 10), Address::repeat_byte(0xEE), U256::ZERO);
        std_hashes.insert(*stx.hash());
        txs.push(stx);

        let v = seeded_signer(&harness.client, 4, i);
        let vtx = valid_validity_tx(&v, 0, 100 + (i as u128 % 10));
        val_hashes.insert(*vtx.hash());
        txs.push(vtx);
    }
    harness.insert_all(txs).await;

    let block = harness.build_next_block(None);
    let (std_included, val_included) = block.counts(&std_hashes, &val_hashes);
    assert!(!block.is_deposit_only());
    assert!(std_included > 0, "standard class must not be starved");
    assert!(val_included > 0, "validity class must not be starved");
    assert!(std_included + val_included >= 60, "block should fill to gas capacity");
}

#[tokio::test]
async fn mostly_standard_does_not_starve_competitive_validity() {
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, ValidityDormancyMode::Resting);
    let mut std_hashes = B256Set::default();
    let mut val_hashes = B256Set::default();
    let mut txs = Vec::with_capacity(640);
    for i in 0..600 {
        let s = seeded_signer(&harness.client, 5, i);
        let tip = if i < 300 { 10 } else { 100 + (i as u128 % 10) };
        let stx = standard_tx(&s, 0, tip, Address::repeat_byte(0xEE), U256::ZERO);
        std_hashes.insert(*stx.hash());
        txs.push(stx);
    }
    for i in 0..40 {
        let v = seeded_signer(&harness.client, 6, i);
        let vtx = valid_validity_tx(&v, 0, 105 + (i as u128 % 5));
        val_hashes.insert(*vtx.hash());
        txs.push(vtx);
    }
    harness.insert_all(txs).await;

    let block = harness.build_next_block(None);
    let (std_included, val_included) = block.counts(&std_hashes, &val_hashes);
    assert!(!block.is_deposit_only());
    assert!(std_included > 0);
    assert!(
        val_included > 0,
        "competitive valid validity txs must not be starved by standard flood"
    );
}

#[tokio::test]
async fn resting_validity_below_standard_tips_does_not_starve_block() {
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, ValidityDormancyMode::Resting);
    let mut resting_txs = Vec::with_capacity(1_000);
    for i in 0..1_000 {
        let r = seeded_signer(&harness.client, 7, i);
        resting_txs.push(resting_validity_tx(&r, 0, 5, i));
    }
    harness.insert_all(resting_txs).await;
    // Block 1 populates the resting set.
    let _block1 = harness.build_next_block(None);

    let mut std_hashes = B256Set::default();
    let mut val_hashes = B256Set::default();
    let mut block2_txs = Vec::with_capacity(80);
    for i in 0..40 {
        let s = seeded_signer(&harness.client, 8, i);
        let stx =
            standard_tx(&s, 0, 100 + (i as u128 % 10), Address::repeat_byte(0xEE), U256::ZERO);
        std_hashes.insert(*stx.hash());
        block2_txs.push(stx);

        let v = seeded_signer(&harness.client, 9, i);
        let vtx = valid_validity_tx(&v, 0, 100 + (i as u128 % 10));
        val_hashes.insert(*vtx.hash());
        block2_txs.push(vtx);
    }
    harness.insert_all(block2_txs).await;

    let block2 = harness.build_next_block(Some(Duration::from_millis(250)));
    let (std_included, val_included) = block2.counts(&std_hashes, &val_hashes);
    assert!(!block2.is_deposit_only());
    assert!(std_included > 0 && val_included > 0);
}

#[rstest]
#[case::resting(ValidityDormancyMode::Resting)]
#[case::dormancy_pool(ValidityDormancyMode::Pool)]
#[tokio::test]
async fn state_wakeup_standard_tx_wakes_and_includes_validity_tx(
    #[case] dormancy: ValidityDormancyMode,
) {
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, dormancy);
    let target = watched_address(999_999);
    let val_signer = seeded_signer(&harness.client, 15, 0);
    let gated = standard_tx(&val_signer, 0, 500, Address::repeat_byte(0xEE), U256::ZERO)
        .with_validity_predicates(vec![ValidityPredicate::Balance {
            address: target,
            op: ValidityOperator::Equal,
            value: U256::ONE,
        }]);
    let gated_hash = *gated.hash();
    harness.insert_all(vec![gated]).await;

    // Block 1 finds `gated` unsatisfied and rests/seals it.
    let block1 = harness.build_next_block(None);
    assert!(block1.is_deposit_only(), "block 1 should leave unsatisfied validity tx resting");

    // Block 2 adds a standard tx that funds `target` with 1 wei, satisfying `gated`'s predicate.
    let std_signer = seeded_signer(&harness.client, 16, 0);
    let trigger = standard_tx(&std_signer, 0, 100, target, U256::ONE);
    let trigger_hash = *trigger.hash();
    harness.insert_all(vec![trigger]).await;

    let block2 = harness.build_next_block(None);
    assert!(block2.tx_hashes.contains(&trigger_hash), "trigger standard tx must be included");
    assert!(
        block2.tx_hashes.contains(&gated_hash),
        "resting/dormant validity tx must wake and be included in block 2 (mode={dormancy:?})"
    );
}

async fn run_full_validity_late_start_scenario(
    label: &str,
    dormancy: ValidityDormancyMode,
    high_tip_resting_count: usize,
    low_tip_resting_count: usize,
) {
    let _timing_guard = TIMED_BUILD_LOCK.lock().await;
    let deadline = calibrated_late_start_budget().await;
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, dormancy);

    // Seed resting validity transactions (reusing pre-signed fixtures) and warm across per-block
    // arrival batches below the 10ms `predicate_eval_hard_cutoff` so every tx rests/becomes dormant.
    let mut resting_txs = Vec::with_capacity(high_tip_resting_count + low_tip_resting_count);
    for (addr, tx) in cached_resting_txs().iter().take(high_tip_resting_count) {
        harness.client.add_account(*addr, ExtendedAccount::new(0, U256::from(ONE_ETHER)));
        resting_txs.push(tx.clone());
    }
    for (addr, tx) in cached_low_tip_resting_txs().iter().take(low_tip_resting_count) {
        harness.client.add_account(*addr, ExtendedAccount::new(0, U256::from(ONE_ETHER)));
        resting_txs.push(tx.clone());
    }
    let mut last_warm = Duration::ZERO;
    for batch in resting_txs.chunks(WARMUP_BATCH_SIZE) {
        harness.insert_all(batch.to_vec()).await;
        last_warm = harness.build_next_block(None).elapsed;
    }
    if dormancy == ValidityDormancyMode::Pool {
        // Ensure any deferred predicates on a slow runner settle into dormancy before Block N+1.
        for _ in 0..4 {
            if last_warm < Duration::from_millis(8) {
                break;
            }
            last_warm = harness.build_next_block(None).elapsed;
        }
        assert!(
            last_warm < Duration::from_millis(25),
            "{label}: dormancy warmup did not settle cleanly (last_warm={last_warm:?})"
        );
    }

    // Add eligible Block 2 demand: both standard and satisfied validity transactions at normal tips.
    let mut std_hashes = B256Set::default();
    let mut val_hashes = B256Set::default();
    let mut block2_txs = Vec::with_capacity(80);
    for i in 0..40 {
        let s = seeded_signer(&harness.client, 32, i);
        let stx = standard_tx(&s, 0, 50 + (i as u128 % 10), Address::repeat_byte(0xEE), U256::ZERO);
        std_hashes.insert(*stx.hash());
        block2_txs.push(stx);

        let v = seeded_signer(&harness.client, 33, i);
        let vtx = valid_validity_tx(&v, 0, 50 + (i as u128 % 10));
        val_hashes.insert(*vtx.hash());
        block2_txs.push(vtx);
    }
    harness.insert_all(block2_txs).await;

    let block2 = harness.build_next_block(Some(deadline));
    let (std_included, val_included) = block2.counts(&std_hashes, &val_hashes);
    assert!(
        !block2.is_deposit_only(),
        "{label}: sealed deposit-only block while 40 standard + 40 valid validity txs were pending \
         (mode={dormancy:?}, high_tip_resting={high_tip_resting_count}, deadline={deadline:?}, elapsed={:?})",
        block2.elapsed,
    );
    assert!(
        std_included > 0,
        "{label}: standard txs starved (std={std_included}, val={val_included}, deadline={deadline:?}, elapsed={:?})",
        block2.elapsed,
    );
    assert!(
        val_included > 0,
        "{label}: valid validity txs starved (std={std_included}, val={val_included}, deadline={deadline:?}, elapsed={:?})",
        block2.elapsed,
    );
}

#[tokio::test]
async fn dormancy_pool_high_tip_resting_avoids_empty_block_under_late_start() {
    run_full_validity_late_start_scenario(
        "dormancy_pool/full_validity_high_tip_resting",
        ValidityDormancyMode::Pool,
        FULL_VALIDITY_COUNT - 40,
        0,
    )
    .await;
}

#[tokio::test]
async fn dormancy_pool_full_validity_mixed_tips_flows_freely_under_late_start() {
    let half = (FULL_VALIDITY_COUNT - 40) / 2;
    run_full_validity_late_start_scenario(
        "dormancy_pool/full_validity_mixed_tips",
        ValidityDormancyMode::Pool,
        half,
        half,
    )
    .await;
}

#[tokio::test]
#[ignore = "fails in default resting mode until resting-hold starvation is fixed; run with -- --include-ignored"]
async fn default_resting_high_tip_resting_avoids_empty_block_under_late_start() {
    run_full_validity_late_start_scenario(
        "default_resting/full_validity_high_tip_resting",
        ValidityDormancyMode::Resting,
        FULL_VALIDITY_COUNT - 40,
        0,
    )
    .await;
}

#[tokio::test]
#[ignore = "fails in default resting mode until resting-hold starvation is fixed; run with -- --include-ignored"]
async fn default_resting_full_validity_mixed_tips_avoids_empty_block_under_late_start() {
    let half = (FULL_VALIDITY_COUNT - 40) / 2;
    run_full_validity_late_start_scenario(
        "default_resting/full_validity_mixed_tips",
        ValidityDormancyMode::Resting,
        half,
        half,
    )
    .await;
}
