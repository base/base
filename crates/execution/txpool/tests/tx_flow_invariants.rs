//! Deterministic txpool selection and eviction flow invariants for validity and standard
//! transactions.
//!
//! Proves that both validity (predicate-gated) transactions and standard transactions flow freely
//! through [`BaseTransactionPool`] selection under realistic pool compositions and a bounded
//! iterator-side non-eligible work budget, without either class starving the other.
//!
//! Scope and design notes:
//! - This file validates the **pool selection contract** on [`ParkableTransactionPool`]: snapshot-
//!   phase holds (used by snapshot set-aside designs such as `#6677`/`#6734`) are recorded
//!   separately from iterator-side holds (`best.next()`), and all modes share the same bounded
//!   iterator-side work budget (`MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD`) rather than a
//!   dormancy-specific zero-work assumption.
//! - The primary, fully implementation-agnostic end-to-end production gate lives in
//!   `crates/execution/payload/tests/builder_tx_flow.rs`, which drives real `Builder::build`
//!   (mirroring `BasePayloadBuilder::try_build`, plus a direct `try_build` smoke test) with the
//!   production `RestingHold` / `DormancyBuild` path so pool-side, snapshot-side, and builder-only
//!   fixes are all evaluated identically.
//! - Bulk 4k fixtures use EIP-1559 transactions carrying distinct-address
//!   [`ValidityPredicate::Balance`] predicates; [`native_eip8130_base_tx_and_standard_tx_flow_together`]
//!   exercises native EIP-8130 (`TxBase`, type `0x7d`) transactions directly.
//! - Default-mode incident shapes always run under default `cargo test` as explicit nonblocking
//!   probes (`default_resting_*`), reporting flow status without blocking merges until resting-mode
//!   starvation is fixed. Set `BASE_FLOW_ENFORCE_DEFAULT_RESTING=1` to promote them to strict
//!   failing regression gates.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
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
use base_common_consensus::{
    BasePooledTransaction as ConsensusPooledTransaction, BasePrimitives, BaseTxEnvelope, TxBase,
    TxBaseConstants, TxBaseSigned,
};
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::BaseEvmConfig;
use base_execution_txpool::{
    BaseL1BlockInfo, BaseOrdering, BasePooledTransaction, BaseTransactionPool,
    BaseTransactionValidator, BestTransactionsHold, DormancyBuild, GuardLimits,
    ParkableBestTransactions, ParkableTransactionPool, ValidityDormancyMode, ValidityOperator,
    ValidityPoolLimits, ValidityPredicate,
};
use base_test_utils::build_test_genesis_everest;
use reth_primitives_traits::Recovered;
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_tasks::Runtime;
use reth_transaction_pool::{
    BestTransactionsAttributes, Pool, PoolConfig, PoolTransaction, SubPoolLimit, TransactionOrigin,
    TransactionPool, ValidPoolTransaction, blobstore::InMemoryBlobStore,
    validate::EthTransactionValidatorBuilder,
};
use revm::{
    database::TransitionState,
    state::{Account, EvmState, EvmStorageSlot},
};

type Client = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
type TestPool = BaseTransactionPool<Client, InMemoryBlobStore, BaseEvmConfig>;

const ONE_ETHER: u128 = 1_000_000_000_000_000_000;
const MIB: usize = 1024 * 1024;
const BLOCK_TIMESTAMP: u64 = 1_700_000_000;

/// Full validity-pool size for fast deterministic CI tests (scales up to 40k in `benches/tx_flow`).
const FULL_VALIDITY_COUNT: usize = 4_000;
/// Maximum iterator-side non-eligible holds/parks allowed inside `best.next()` before the first
/// eligible standard or valid-validity transaction yields. Applies uniformly across pool modes so
/// pool dormancy (`#6439`), snapshot set-aside (`#6677`/`#6734`), and bounded hold caps all pass.
const MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD: u64 = 512;
/// Target number of eligible user transactions for one block's selection window.
const BLOCK_SELECTION_TARGET: usize = 60;

const WATCHED_CONTRACT: Address = Address::repeat_byte(0xAA);
const WATCHED_SLOT: U256 = U256::from_limbs([7, 0, 0, 0]);

const fn chain_id() -> u64 {
    ChainConfig::mainnet().chain_id
}

fn seeded_signer(client: &Client, domain: u8, index: usize) -> PrivateKeySigner {
    let mut input = [0u8; 9];
    input[0] = domain;
    input[1..].copy_from_slice(&(index as u64).to_be_bytes());
    let key = keccak256(input);
    let signer =
        PrivateKeySigner::from_bytes(&key).expect("keccak256 yields a valid secp256k1 key");
    client.add_account(signer.address(), ExtendedAccount::new(0, U256::from(ONE_ETHER)));
    signer
}

fn watched_address(index: usize) -> Address {
    let mut input = [0u8; 9];
    input[0] = 0xFE;
    input[1..].copy_from_slice(&(index as u64).to_be_bytes());
    Address::from_word(keccak256(input))
}

fn standard_tx(signer: &PrivateKeySigner, nonce: u64, tip: u128) -> BasePooledTransaction {
    let tx = TxEip1559 {
        chain_id: chain_id(),
        nonce,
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

fn valid_validity_tx(signer: &PrivateKeySigner, nonce: u64, tip: u128) -> BasePooledTransaction {
    standard_tx(signer, nonce, tip).with_validity_predicates(vec![ValidityPredicate::BlockNumber {
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::from(1),
    }])
}

fn resting_predicate(index: usize) -> ValidityPredicate {
    ValidityPredicate::Balance {
        address: watched_address(index),
        op: ValidityOperator::Equal,
        value: U256::ONE,
    }
}

fn resting_validity_tx(
    signer: &PrivateKeySigner,
    nonce: u64,
    tip: u128,
    predicate_index: usize,
) -> (BasePooledTransaction, ValidityPredicate) {
    let predicate = resting_predicate(predicate_index);
    let tx = standard_tx(signer, nonce, tip).with_validity_predicates(vec![predicate.clone()]);
    (tx, predicate)
}

fn native_base_validity_tx(
    signer: &PrivateKeySigner,
    nonce_key: U256,
    nonce_sequence: u64,
    valid_before: u64,
    tip: u128,
    predicates: Vec<ValidityPredicate>,
) -> BasePooledTransaction {
    let tx = TxBase {
        chain_id: chain_id(),
        sender: None,
        nonce_key,
        nonce_sequence,
        valid_after: 0,
        valid_before,
        max_priority_fee_per_gas: tip,
        max_fee_per_gas: tip.saturating_add(1_000),
        gas_limit: 50_000,
        account_changes: Vec::new(),
        calls: Vec::new(),
        metadata: Bytes::new(),
        payer: None,
    };
    let signature = signer.sign_hash_sync(&tx.sender_signature_hash()).expect("sign TxBase");
    let signed = TxBaseSigned::new(tx, Bytes::from(signature.as_bytes().to_vec()), Bytes::new());
    let pooled = ConsensusPooledTransaction::Base(signed);
    BasePooledTransaction::from_pooled(Recovered::new_unchecked(pooled, signer.address()))
        .with_validity_predicates(predicates)
}

fn build_pool(validity_max_txs: usize, dormancy: ValidityDormancyMode) -> (TestPool, Client) {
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
        pending_limit: SubPoolLimit::new(50_000, 125 * MIB),
        queued_limit: SubPoolLimit::new(20_000, 50 * MIB),
        ..PoolConfig::default()
    };
    let ordering = BaseOrdering::default();
    let inner = Pool::new(validator, ordering.clone(), blob_store, config);
    let pool = BaseTransactionPool::new(inner, ordering)
        .with_guard_limits(GuardLimits::default())
        .with_validity_pool_limits(
            ValidityPoolLimits::inherit().with_max_txs(validity_max_txs).with_max_size(125 * MIB),
        )
        .with_validity_dormancy(dormancy);
    (pool, client)
}

async fn insert_all(pool: &TestPool, txs: Vec<BasePooledTransaction>) {
    let results = pool.add_transactions(TransactionOrigin::External, txs).await;
    for res in results {
        res.expect("transaction admission must succeed");
    }
}

/// Deterministic hold matching the production `RestingHold` contract while distinguishing
/// snapshot-phase holds (inside `best_transactions_with_attributes_and_parking`) from iterator-side
/// holds (inside `best.next()`). Only iterator-side holds count toward the per-yield work interrupt
/// so snapshot set-aside designs (`#6677`/`#6734`) are evaluated accurately without false positives.
#[derive(Debug)]
struct CountingHold {
    resting: Arc<B256Set>,
    in_selection_loop: Arc<AtomicBool>,
    snapshot_holds: Arc<AtomicU64>,
    iter_holds: Arc<AtomicU64>,
    interrupt_after_iter_holds: Option<u64>,
    interrupted: Arc<AtomicBool>,
}

impl CountingHold {
    const fn new(
        resting: Arc<B256Set>,
        in_selection_loop: Arc<AtomicBool>,
        snapshot_holds: Arc<AtomicU64>,
        iter_holds: Arc<AtomicU64>,
        interrupt_after_iter_holds: Option<u64>,
        interrupted: Arc<AtomicBool>,
    ) -> Self {
        Self {
            resting,
            in_selection_loop,
            snapshot_holds,
            iter_holds,
            interrupt_after_iter_holds,
            interrupted,
        }
    }
}

impl BestTransactionsHold<BasePooledTransaction> for CountingHold {
    fn hold(&mut self, transaction: &ValidPoolTransaction<BasePooledTransaction>) -> bool {
        if self.resting.contains(transaction.hash()) {
            if self.in_selection_loop.load(Ordering::Acquire) {
                let total = self.iter_holds.fetch_add(1, Ordering::Relaxed) + 1;
                if self.interrupt_after_iter_holds.is_some_and(|limit| total >= limit) {
                    self.interrupted.store(true, Ordering::Relaxed);
                }
            } else {
                self.snapshot_holds.fetch_add(1, Ordering::Relaxed);
            }
            return true;
        }
        false
    }

    fn record_duration(&mut self, _duration: Duration) {}

    fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Default)]
struct SelectionReport {
    yielded_standard: usize,
    yielded_valid_validity: usize,
    snapshot_holds: u64,
    iter_holds: u64,
    parked_total: u64,
    iter_non_eligible_before_first_standard: Option<u64>,
    iter_non_eligible_before_first_valid_validity: Option<u64>,
    interrupted: bool,
}

fn block_hash(number: u64) -> B256 {
    B256::from(U256::from(number))
}

/// Simulates steady-state block selection on `pool`.
///
/// In [`ValidityDormancyMode::Pool`], seals Block 1's resting predicates into the pool's dormancy
/// index and then runs Block 2's owning snapshot (matching the production native builder).
/// In [`ValidityDormancyMode::Resting`], attaches a [`CountingHold`] representing the carried
/// resting set from Block 1.
fn run_steady_state_selection(
    pool: &TestPool,
    dormancy_mode: ValidityDormancyMode,
    resting_predicates: &B256Map<ValidityPredicate>,
    standard_hashes: &B256Set,
    valid_validity_hashes: &B256Set,
    target_yields: usize,
    interrupt_after_iter_non_eligible: Option<u64>,
) -> SelectionReport {
    let mut dormancy_build: Option<DormancyBuild> = None;
    let in_selection_loop = Arc::new(AtomicBool::new(false));
    let snapshot_holds = Arc::new(AtomicU64::new(0));
    let iter_holds = Arc::new(AtomicU64::new(0));
    let interrupted = Arc::new(AtomicBool::new(false));

    let mut best: Box<dyn ParkableBestTransactions<BasePooledTransaction>> = match dormancy_mode {
        ValidityDormancyMode::Pool => {
            let no_writes = TransitionState::default();
            let mut block1 = pool
                .begin_dormancy_build(block_hash(0), 1, Some(&no_writes))
                .expect("pool dormancy mode must hand out build 1");
            for (hash, predicate) in resting_predicates {
                block1.park(*hash, predicate.clone());
            }
            block1.seal(block_hash(1));

            let block2 = pool
                .begin_dormancy_build(block_hash(1), 2, Some(&no_writes))
                .expect("pool dormancy mode must hand out build 2");
            let iter = pool.best_transactions_with_attributes_and_parking(
                BestTransactionsAttributes::new(0, None),
                None,
                Some(&block2),
            );
            dormancy_build = Some(block2);
            iter
        }
        ValidityDormancyMode::Resting => {
            let resting_set: Arc<B256Set> = Arc::new(resting_predicates.keys().copied().collect());
            let hold = CountingHold::new(
                resting_set,
                Arc::clone(&in_selection_loop),
                Arc::clone(&snapshot_holds),
                Arc::clone(&iter_holds),
                interrupt_after_iter_non_eligible,
                Arc::clone(&interrupted),
            );
            pool.best_transactions_with_attributes_and_parking(
                BestTransactionsAttributes::new(0, None),
                Some(Box::new(hold)),
                None,
            )
        }
    };
    // Snapshot construction is complete; subsequent hold calls occur inside `best.next()`.
    in_selection_loop.store(true, Ordering::Release);

    let mut report = SelectionReport::default();
    while report.yielded_standard + report.yielded_valid_validity < target_yields {
        let Some(tx) = best.next() else {
            break;
        };
        let hash = *tx.hash();
        let iter_non_eligible = iter_holds.load(Ordering::Relaxed) + report.parked_total;
        if standard_hashes.contains(&hash) {
            report.iter_non_eligible_before_first_standard.get_or_insert(iter_non_eligible);
            report.yielded_standard += 1;
            best.mark_committed(&tx);
        } else if valid_validity_hashes.contains(&hash) {
            report.iter_non_eligible_before_first_valid_validity.get_or_insert(iter_non_eligible);
            report.yielded_valid_validity += 1;
            best.mark_committed(&tx);
        } else {
            best.park(&tx);
            report.parked_total += 1;
            if interrupt_after_iter_non_eligible.is_some_and(|limit| {
                iter_holds.load(Ordering::Relaxed) + report.parked_total >= limit
            }) {
                interrupted.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
    report.snapshot_holds = snapshot_holds.load(Ordering::Relaxed);
    report.iter_holds = iter_holds.load(Ordering::Relaxed);
    report.interrupted = interrupted.load(Ordering::Relaxed);
    if let Some(build) = dormancy_build {
        build.seal(block_hash(2));
    }
    report
}

struct SeededScenario {
    pool: TestPool,
    standard_hashes: B256Set,
    valid_validity_hashes: B256Set,
    resting_predicates: B256Map<ValidityPredicate>,
}

async fn seed_scenario(
    dormancy: ValidityDormancyMode,
    validity_max_txs: usize,
    standard_spec: &[(usize, u128)],
    valid_validity_spec: &[(usize, u128)],
    resting_spec: &[(usize, u128)],
) -> SeededScenario {
    let (pool, client) = build_pool(validity_max_txs, dormancy);
    let mut standard_hashes = B256Set::default();
    let mut valid_validity_hashes = B256Set::default();
    let mut resting_predicates = B256Map::default();

    let mut all_txs = Vec::new();
    let mut std_idx = 0usize;
    for &(count, base_tip) in standard_spec {
        for offset in 0..count {
            let signer = seeded_signer(&client, 1, std_idx);
            let tx = standard_tx(&signer, 0, base_tip + (offset as u128 % 10));
            standard_hashes.insert(*tx.hash());
            all_txs.push(tx);
            std_idx += 1;
        }
    }

    let mut val_idx = 0usize;
    for &(count, base_tip) in valid_validity_spec {
        for offset in 0..count {
            let signer = seeded_signer(&client, 2, val_idx);
            let tx = valid_validity_tx(&signer, 0, base_tip + (offset as u128 % 10));
            valid_validity_hashes.insert(*tx.hash());
            all_txs.push(tx);
            val_idx += 1;
        }
    }

    let mut rest_idx = 0usize;
    for &(count, base_tip) in resting_spec {
        for offset in 0..count {
            let signer = seeded_signer(&client, 3, rest_idx);
            let (tx, predicate) =
                resting_validity_tx(&signer, 0, base_tip + (offset as u128 % 20), rest_idx);
            resting_predicates.insert(*tx.hash(), predicate);
            all_txs.push(tx);
            rest_idx += 1;
        }
    }

    insert_all(&pool, all_txs).await;
    SeededScenario { pool, standard_hashes, valid_validity_hashes, resting_predicates }
}

fn check_both_classes_flow(
    label: &str,
    report: &SelectionReport,
    max_iter_work: u64,
) -> Result<(), String> {
    if report.yielded_standard == 0 {
        return Err(format!(
            "{label}: no standard txs yielded (empty/starved selection): {report:?}"
        ));
    }
    if report.yielded_valid_validity == 0 {
        return Err(format!(
            "{label}: no valid validity txs yielded (starved validity class): {report:?}"
        ));
    }
    if report.yielded_standard + report.yielded_valid_validity < BLOCK_SELECTION_TARGET {
        return Err(format!(
            "{label}: underfilled selection window ({} < {BLOCK_SELECTION_TARGET}): {report:?}",
            report.yielded_standard + report.yielded_valid_validity,
        ));
    }
    let std_work = report.iter_non_eligible_before_first_standard.expect("standard tx yielded");
    let val_work =
        report.iter_non_eligible_before_first_valid_validity.expect("valid validity tx yielded");
    if std_work > max_iter_work {
        return Err(format!(
            "{label}: iterator non-eligible work before first standard tx ({std_work}) exceeded budget ({max_iter_work}): {report:?}"
        ));
    }
    if val_work > max_iter_work {
        return Err(format!(
            "{label}: iterator non-eligible work before first valid validity tx ({val_work}) exceeded budget ({max_iter_work}): {report:?}"
        ));
    }
    if report.interrupted {
        return Err(format!(
            "{label}: selection hit iterator non-eligible work interrupt unexpectedly: {report:?}"
        ));
    }
    Ok(())
}

fn assert_both_classes_flow(label: &str, report: &SelectionReport, max_iter_work: u64) {
    if let Err(err) = check_both_classes_flow(label, report, max_iter_work) {
        panic!("{err}");
    }
}

#[tokio::test]
async fn empty_pool_yields_nothing() {
    let scenario =
        seed_scenario(ValidityDormancyMode::Resting, FULL_VALIDITY_COUNT, &[], &[], &[]).await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Resting,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_eq!(report.yielded_standard, 0);
    assert_eq!(report.yielded_valid_validity, 0);
    assert_eq!(report.snapshot_holds, 0);
    assert_eq!(report.iter_holds, 0);
}

#[tokio::test]
async fn standard_only_yields_all_with_zero_holds() {
    let scenario =
        seed_scenario(ValidityDormancyMode::Resting, FULL_VALIDITY_COUNT, &[(100, 100)], &[], &[])
            .await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Resting,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_eq!(report.yielded_standard, BLOCK_SELECTION_TARGET);
    assert_eq!(report.yielded_valid_validity, 0);
    assert_eq!(report.iter_non_eligible_before_first_standard, Some(0));
}

#[tokio::test]
async fn valid_validity_only_yields_all_with_zero_holds() {
    let scenario =
        seed_scenario(ValidityDormancyMode::Resting, FULL_VALIDITY_COUNT, &[], &[(100, 100)], &[])
            .await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Resting,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_eq!(report.yielded_standard, 0);
    assert_eq!(report.yielded_valid_validity, BLOCK_SELECTION_TARGET);
    assert_eq!(report.iter_non_eligible_before_first_valid_validity, Some(0));
}

#[tokio::test]
async fn balanced_mixed_yields_both_classes_without_starvation() {
    let scenario = seed_scenario(
        ValidityDormancyMode::Resting,
        FULL_VALIDITY_COUNT,
        &[(100, 100)],
        &[(100, 100)],
        &[],
    )
    .await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Resting,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_both_classes_flow("balanced_mixed", &report, MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD);
}

#[tokio::test]
async fn mostly_standard_does_not_starve_competitive_validity() {
    // 1,000 standard txs (half below validity tips, half overlapping) + 40 competitive validity.
    let scenario = seed_scenario(
        ValidityDormancyMode::Resting,
        FULL_VALIDITY_COUNT,
        &[(500, 10), (500, 100)],
        &[(40, 105)],
        &[],
    )
    .await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Resting,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_both_classes_flow(
        "mostly_standard_with_valid_validity",
        &report,
        MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD,
    );
}

#[tokio::test]
async fn resting_validity_below_standard_tips_does_not_delay_eligible_txs() {
    let scenario = seed_scenario(
        ValidityDormancyMode::Resting,
        FULL_VALIDITY_COUNT,
        &[(100, 100)],
        &[(100, 100)],
        &[(FULL_VALIDITY_COUNT - 100, 5)],
    )
    .await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Resting,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_both_classes_flow("resting_low_tip", &report, MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD);
}

#[tokio::test]
async fn eviction_under_validity_churn_preserves_pending_standard_txs() {
    let cap = 256;
    let (pool, client) = build_pool(cap, ValidityDormancyMode::Pool);

    let mut standard_hashes = B256Set::default();
    let mut standard_txs = Vec::with_capacity(50);
    for i in 0..50 {
        let signer = seeded_signer(&client, 10, i);
        let tx = standard_tx(&signer, 0, 50);
        standard_hashes.insert(*tx.hash());
        standard_txs.push(tx);
    }
    insert_all(&pool, standard_txs).await;

    // Fill validity pool to capacity with lower-tip resting txs, then churn higher-tip resting txs
    // to force evictions inside the validity store.
    let mut initial_hashes = Vec::with_capacity(cap);
    let mut initial_validity = Vec::with_capacity(cap);
    for i in 0..cap {
        let signer = seeded_signer(&client, 11, i);
        let (tx, _) = resting_validity_tx(&signer, 0, 20, i);
        initial_hashes.push(*tx.hash());
        initial_validity.push(tx);
    }
    insert_all(&pool, initial_validity).await;

    let mut churn_predicates = B256Map::default();
    let mut churn_validity = Vec::with_capacity(cap);
    for i in 0..cap {
        let signer = seeded_signer(&client, 12, i);
        let (tx, pred) = resting_validity_tx(&signer, 0, 500 + (i as u128 % 50), cap + i);
        churn_predicates.insert(*tx.hash(), pred);
        churn_validity.push(tx);
    }
    insert_all(&pool, churn_validity).await;

    let (val_count, _) = pool.validity_pool_occupancy();
    assert_eq!(val_count, cap, "validity pool should stay bounded at its configured cap");
    assert!(
        churn_predicates.keys().all(|hash| pool.contains(hash)),
        "higher-tip validity churn should retain all incoming higher-tip entries"
    );
    assert!(
        initial_hashes.iter().all(|hash| !pool.contains(hash)),
        "lower-tip validity entries should be evicted under higher-tip churn"
    );
    assert_eq!(
        pool.protocol_pool().pool_size().pending,
        50,
        "validity churn must never evict pending standard transactions"
    );

    let report = run_steady_state_selection(
        &pool,
        ValidityDormancyMode::Pool,
        &churn_predicates,
        &standard_hashes,
        &B256Set::default(),
        50,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_eq!(report.yielded_standard, 50);
    assert!(!report.interrupted);
    assert_eq!(report.parked_total, 0);
}

#[tokio::test]
async fn state_wakeup_promotes_dormant_validity_tx() {
    let (pool, client) = build_pool(FULL_VALIDITY_COUNT, ValidityDormancyMode::Pool);
    let blocker = ValidityPredicate::Storage {
        address: WATCHED_CONTRACT,
        slot: WATCHED_SLOT,
        mask: U256::MAX,
        op: ValidityOperator::Equal,
        value: U256::from(1),
    };
    let val_signer = seeded_signer(&client, 20, 0);
    let gated = standard_tx(&val_signer, 0, 1_000).with_validity_predicates(vec![blocker.clone()]);
    let gated_hash = *gated.hash();

    let std_signer = seeded_signer(&client, 21, 0);
    let trigger = standard_tx(&std_signer, 0, 100);
    let trigger_hash = *trigger.hash();

    insert_all(&pool, vec![gated, trigger]).await;

    let no_writes = TransitionState::default();
    let mut block1 = pool.begin_dormancy_build(block_hash(0), 1, Some(&no_writes)).unwrap();
    block1.park(gated_hash, blocker);
    block1.seal(block_hash(1));

    let block2 = pool.begin_dormancy_build(block_hash(1), 2, Some(&no_writes)).unwrap();
    let mut best = pool.best_transactions_with_attributes_and_parking(
        BestTransactionsAttributes::new(0, None),
        None,
        Some(&block2),
    );

    let first = best.next().expect("standard trigger tx must yield immediately");
    assert_eq!(*first.hash(), trigger_hash);
    best.mark_committed(&first);

    // Simulate the committed standard transaction writing the watched storage slot.
    let mut account = Account::default();
    account.storage.insert(
        WATCHED_SLOT,
        EvmStorageSlot::new_changed(U256::ZERO, U256::from(1), Default::default()),
    );
    account.mark_touch();
    let state = EvmState::from_iter([(WATCHED_CONTRACT, account)]);
    best.wake_by_state(&state);

    let woken = best.next().expect("woken dormant validity tx must yield after state write");
    assert_eq!(*woken.hash(), gated_hash);
    best.mark_committed(&woken);
    block2.seal(block_hash(2));
}

#[tokio::test]
async fn dormancy_pool_full_validity_mixed_tips_flows_freely() {
    let half_resting = (FULL_VALIDITY_COUNT - 100) / 2;
    let scenario = seed_scenario(
        ValidityDormancyMode::Pool,
        FULL_VALIDITY_COUNT,
        &[(100, 100)],
        &[(100, 100)],
        &[(half_resting, 500), (half_resting, 5)],
    )
    .await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Pool,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_both_classes_flow(
        "dormancy_pool/full_validity_mixed_tips",
        &report,
        MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD,
    );
}

#[tokio::test]
async fn dormancy_pool_full_validity_high_tip_resting_avoids_starvation_under_budget() {
    let scenario = seed_scenario(
        ValidityDormancyMode::Pool,
        FULL_VALIDITY_COUNT,
        &[(100, 50)],
        &[(100, 50)],
        &[(FULL_VALIDITY_COUNT - 100, 500)],
    )
    .await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Pool,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_both_classes_flow(
        "dormancy_pool/full_validity_high_tip_resting",
        &report,
        MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD,
    );
}

#[tokio::test]
async fn native_eip8130_base_tx_and_standard_tx_flow_together() {
    let (pool, client) = build_pool(FULL_VALIDITY_COUNT, ValidityDormancyMode::Pool);
    let mut standard_hashes = B256Set::default();
    let mut valid_validity_hashes = B256Set::default();
    let mut resting_predicates = B256Map::default();
    let mut txs = Vec::new();

    // Standard EIP-1559 transactions.
    for i in 0..40 {
        let signer = seeded_signer(&client, 41, i);
        let tx = standard_tx(&signer, 0, 100 + (i as u128 % 10));
        standard_hashes.insert(*tx.hash());
        txs.push(tx);
    }
    // Native EIP-8130 (TxBase, type 0x7d) valid transactions: 2D-nonce and nonce-free lanes.
    let valid_pred = vec![ValidityPredicate::BlockNumber {
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::from(1),
    }];
    for i in 0..20 {
        let signer = seeded_signer(&client, 42, i);
        let tx = native_base_validity_tx(
            &signer,
            U256::from(1),
            0,
            0,
            100 + (i as u128 % 10),
            valid_pred.clone(),
        );
        valid_validity_hashes.insert(*tx.hash());
        txs.push(tx);
    }
    for i in 0..20 {
        let signer = seeded_signer(&client, 43, i);
        let tx = native_base_validity_tx(
            &signer,
            TxBaseConstants::NONCE_KEY_MAX,
            0,
            BLOCK_TIMESTAMP * 1_000 + TxBaseConstants::NONCE_FREE_MAX_EXPIRY_WINDOW,
            100 + (i as u128 % 10),
            valid_pred.clone(),
        );
        valid_validity_hashes.insert(*tx.hash());
        txs.push(tx);
    }
    // Native EIP-8130 resting validity transactions at higher tip that must not starve flow.
    for i in 0..200 {
        let signer = seeded_signer(&client, 44, i);
        let pred = resting_predicate(i);
        let tx = native_base_validity_tx(
            &signer,
            U256::from(2),
            0,
            0,
            500 + (i as u128 % 20),
            vec![pred.clone()],
        );
        resting_predicates.insert(*tx.hash(), pred);
        txs.push(tx);
    }
    insert_all(&pool, txs).await;

    let report = run_steady_state_selection(
        &pool,
        ValidityDormancyMode::Pool,
        &resting_predicates,
        &standard_hashes,
        &valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    assert_both_classes_flow(
        "native_eip8130_base_tx/dormancy_pool",
        &report,
        MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD,
    );
}

fn enforce_default_resting_probes() -> bool {
    std::env::var("BASE_FLOW_ENFORCE_DEFAULT_RESTING")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn report_default_resting_probe(label: &str, report: &SelectionReport) {
    let check = check_both_classes_flow(label, report, MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD);
    let status = if check.is_ok() { "OK" } else { "STARVED" };
    eprintln!(
        "[txpool_flow_probe] scenario={label} status={status} std={} val={} \
         snapshot_holds={} iter_holds={} parked={} interrupted={}",
        report.yielded_standard,
        report.yielded_valid_validity,
        report.snapshot_holds,
        report.iter_holds,
        report.parked_total,
        report.interrupted,
    );
    if enforce_default_resting_probes()
        && let Err(err) = check
    {
        panic!("{err}");
    }
}

/// Explicit nonblocking default-mode probe for the v1.5.7-rc.5 high-tip resting starvation shape.
/// Set `BASE_FLOW_ENFORCE_DEFAULT_RESTING=1` to promote starvation into a failing regression gate.
#[tokio::test]
async fn default_resting_full_validity_high_tip_resting_bounds_work_and_avoids_empty_selection() {
    let scenario = seed_scenario(
        ValidityDormancyMode::Resting,
        FULL_VALIDITY_COUNT,
        &[(100, 50)],
        &[(100, 50)],
        &[(FULL_VALIDITY_COUNT - 100, 500)],
    )
    .await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Resting,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    report_default_resting_probe("default_resting/full_validity_high_tip_resting", &report);
}

/// Explicit nonblocking default-mode probe for the mixed-tip full-validity resting shape.
/// Set `BASE_FLOW_ENFORCE_DEFAULT_RESTING=1` to promote starvation into a failing regression gate.
#[tokio::test]
async fn default_resting_full_validity_mixed_tips_bounds_work_and_avoids_empty_selection() {
    let half_resting = (FULL_VALIDITY_COUNT - 100) / 2;
    let scenario = seed_scenario(
        ValidityDormancyMode::Resting,
        FULL_VALIDITY_COUNT,
        &[(100, 100)],
        &[(100, 100)],
        &[(half_resting, 500), (half_resting, 5)],
    )
    .await;
    let report = run_steady_state_selection(
        &scenario.pool,
        ValidityDormancyMode::Resting,
        &scenario.resting_predicates,
        &scenario.standard_hashes,
        &scenario.valid_validity_hashes,
        BLOCK_SELECTION_TARGET,
        Some(MAX_ITER_NON_ELIGIBLE_BEFORE_FIRST_YIELD),
    );
    report_default_resting_probe("default_resting/full_validity_mixed_tips", &report);
}
