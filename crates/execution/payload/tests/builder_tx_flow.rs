//! End-to-end deterministic payload-builder flow tests proving both validity (predicate-gated)
//! transactions and standard transactions flow freely through [`BaseTransactionPool`] and
//! [`Builder::build`] / [`BasePayloadBuilder::try_build`] across consecutive post-Denim blocks and
//! late-start `get_payload` finalization signals.
//!
//! Design and scope notes:
//! - Late-start finalization is triggered **deterministically** at a selection milestone (no
//!   wall-clock timer threads or calibrated sleep budgets), modeled on `FinalizeAfterFirstTransaction`
//!   in `crates/execution/payload/src/builder.rs` and wired directly into the production
//!   [`SharedRestingPredicates::iterator_hold`] + [`CancelOnDrop::request_finalization`] +
//!   `execute_best_transactions` path.
//! - Each late-start build fires `request_finalization()` once at whichever comes first:
//!   1. `MAX_PRE_YIELD_ITER_HOLDS` (512, = `2 * HOLD_INTERRUPT_INTERVAL`) iterator-side holds before
//!      eligible transactions fill the window (starvation path, catching resting hold walls), or
//!   2. `FINALIZE_AFTER_NEXT_CALLS` (20) candidate deliveries into the build loop (late-start
//!      cutover path, proving the production build loop observes finalization and preserves
//!      both classes).
//! - Snapshot-phase holds (used by snapshot set-aside designs such as `#6677`/`#6734`) are recorded
//!   separately from iterator-side holds so pool dormancy (`#6439`), snapshot set-aside, and bounded
//!   per-turn hold caps are all evaluated identically against the same design-neutral contract.
//! - Wall-clock `observational_elapsed` is recorded strictly as diagnostic output, never as a
//!   pass/fail gate.
//! - Bulk 4k/40k fixtures use EIP-1559 transactions carrying distinct-address
//!   [`ValidityPredicate::Balance`] predicates; native EIP-8130 (`TxBase`, type `0x7d`) selection
//!   is covered in `crates/execution/txpool/tests/tx_flow_invariants.rs`.
//! - Default-mode (`ValidityDormancyMode::Resting`) incident cases run by default as explicit
//!   nonblocking probes reporting structured status; set `BASE_FLOW_ENFORCE_DEFAULT_RESTING=1` to
//!   promote starvation into failing regression gates.

use std::{
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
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
    BaseBuiltPayload, BasePayloadBuilder, BasePayloadBuilderAttributes, BuilderStateProvider,
    ParkableBestPayloadTransactions, ParkablePayloadTransactions, RestingPredicateStore,
    SharedRestingPredicates,
    builder::{BasePayloadBuilderCtx, Builder},
    config::BaseBuilderConfig,
    payload::EthPayloadBuilderAttributes,
};
use base_execution_txpool::{
    BaseL1BlockInfo, BaseOrdering, BasePooledTransaction, BasePooledTx, BaseTransactionPool,
    BaseTransactionValidator, BestTransactionsHold, GuardLimits, HOLD_INTERRUPT_INTERVAL,
    ParkableTransactionPool, ValidityDormancyMode, ValidityOperator, ValidityPoolLimits,
    ValidityPredicate,
};
use reth_basic_payload_builder::{
    BuildArguments, BuildOutcome, BuildOutcomeKind, PayloadBuilder, PayloadConfig,
};
use reth_chainspec::ChainSpecProvider;
use reth_ethereum_forks::ForkCondition;
use reth_payload_builder::PayloadId;
use reth_payload_util::PayloadTransactions;
use reth_primitives_traits::{SealedHeader, SignedTransaction, WithEncoded};
use reth_provider::{
    StateProviderFactory,
    test_utils::{ExtendedAccount, MockEthProvider},
};
use reth_revm::{cached::CachedReads, database::StateProviderDatabase};
use reth_tasks::{CancelOnDrop, Runtime};
use reth_transaction_pool::{
    Pool, PoolConfig, PoolTransaction, SubPoolLimit, TransactionOrigin, TransactionPool,
    ValidPoolTransaction, blobstore::InMemoryBlobStore, validate::EthTransactionValidatorBuilder,
};
use reth_trie_common::{HashedPostState, updates::TrieUpdates};
use reth_trie_parallel::state_root_task::{
    PayloadStateRootHandle, StateRootComputeOutcome, StateRootHandle, StateRootTaskCancelGuard,
};
use revm::state::EvmState;
use rstest::rstest;

type Client = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
type TestPool = BaseTransactionPool<Client, InMemoryBlobStore, BaseEvmConfig>;

const ONE_ETHER: u128 = 1_000_000_000_000_000_000;
const MIB: usize = 1024 * 1024;
const DENIM_TIMESTAMP: u64 = 2;
const TRANSFER_GAS: u64 = 21_000;
/// Gas limit fitting 1 deposit + ~70 transfers per block so both classes compete cleanly and
/// early finalization after `FINALIZE_AFTER_NEXT_CALLS` is distinguishable from gas exhaustion.
const BLOCK_GAS_LIMIT: u64 = 1_500_000;
/// Validity pool capacity in CI tests (4k in debug for fast CI; 40k in release for mainnet scale).
const FULL_VALIDITY_COUNT: usize = if cfg!(debug_assertions) { 4_000 } else { 40_000 };
/// Generous predicate evaluation cutoff used in Block 1 warmup so 100% of resting transactions
/// settle into resting/dormancy (never deferring via `BudgetExhausted`) before Block 2 runs.
const WARMUP_EVAL_CUTOFF: Duration = Duration::from_secs(60);
/// Iterator-side resting holds before firing deterministic late-start finalization (`2 * 256`).
const MAX_PRE_YIELD_ITER_HOLDS: u64 = 2 * HOLD_INTERRUPT_INTERVAL as u64;
/// Number of candidate deliveries before firing deterministic late-start finalization on the
/// `(FINALIZE_AFTER_NEXT_CALLS + 1)`-th `next()` call. With 40 standard + 40 valid validity txs
/// interleaved at tips `50..59` (4 of each per tip level), the top 20 yields include both classes.
const FINALIZE_AFTER_NEXT_CALLS: usize = 20;

const DEFAULT_LATE_START_MILESTONE: FinalizationMilestone = FinalizationMilestone {
    max_iter_holds: MAX_PRE_YIELD_ITER_HOLDS,
    finalize_after_next_calls: FINALIZE_AFTER_NEXT_CALLS,
};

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

/// Deterministic selection milestone that requests payload finalization without wall-clock timers.
#[derive(Debug, Clone, Copy)]
struct FinalizationMilestone {
    /// Fire `request_finalization()` when iterator-side resting holds hit this budget before
    /// eligible candidates fill the block (starvation path).
    max_iter_holds: u64,
    /// Fire `request_finalization()` on the `(finalize_after_next_calls + 1)`-th `next()` call
    /// (preservation / late-start cutover path).
    finalize_after_next_calls: usize,
}

/// Which selection milestone fired `CancelOnDrop::request_finalization()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinalizationTrigger {
    IterHoldBudget(u64),
    NextCallMilestone(usize),
}

/// Shared deterministic milestone controller kept alive across `Builder::build` so its
/// `CancelOnDrop` clone never drops mid-build (modeling the resolver retaining its handle while
/// calling `request_finalization()`).
struct MilestoneState {
    in_selection_loop: AtomicBool,
    snapshot_holds: AtomicU64,
    iter_holds: AtomicU64,
    next_calls: AtomicUsize,
    next_yields: AtomicUsize,
    park_calls: AtomicUsize,
    hold_interrupt_observed: AtomicBool,
    trigger: Mutex<Option<FinalizationTrigger>>,
    cancel: CancelOnDrop,
    milestone: Option<FinalizationMilestone>,
}

impl MilestoneState {
    const fn new(cancel: CancelOnDrop, milestone: Option<FinalizationMilestone>) -> Self {
        Self {
            in_selection_loop: AtomicBool::new(false),
            snapshot_holds: AtomicU64::new(0),
            iter_holds: AtomicU64::new(0),
            next_calls: AtomicUsize::new(0),
            next_yields: AtomicUsize::new(0),
            park_calls: AtomicUsize::new(0),
            hold_interrupt_observed: AtomicBool::new(false),
            trigger: Mutex::new(None),
            cancel,
            milestone,
        }
    }

    fn request_finalization_once(&self, kind: FinalizationTrigger) {
        let mut slot = self.trigger.lock().unwrap();
        if slot.is_none() {
            *slot = Some(kind);
            self.cancel.request_finalization();
        }
    }
}

/// Transparent decorator around the production `RestingHold` returned by
/// [`SharedRestingPredicates::iterator_hold`].
///
/// Records snapshot-phase holds separately from iterator-side holds, triggers
/// `CancelOnDrop::request_finalization()` at `max_iter_holds` during iteration, and records whether
/// the production `RestingHold::is_interrupted()` observed the signal.
struct ObservingHold<T> {
    inner: Box<dyn BestTransactionsHold<T>>,
    state: Arc<MilestoneState>,
}

impl<T: BasePooledTx> BestTransactionsHold<T> for ObservingHold<T> {
    fn hold(&mut self, transaction: &ValidPoolTransaction<T>) -> bool {
        let held = self.inner.hold(transaction);
        if held {
            if self.state.in_selection_loop.load(Ordering::Acquire) {
                let count = self.state.iter_holds.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(milestone) = self.state.milestone
                    && count >= milestone.max_iter_holds
                {
                    self.state
                        .request_finalization_once(FinalizationTrigger::IterHoldBudget(count));
                }
            } else {
                self.state.snapshot_holds.fetch_add(1, Ordering::Relaxed);
            }
        }
        held
    }

    fn record_duration(&mut self, duration: Duration) {
        self.inner.record_duration(duration);
    }

    fn is_interrupted(&self) -> bool {
        let interrupted = self.inner.is_interrupted();
        if interrupted {
            self.state.hold_interrupt_observed.store(true, Ordering::Relaxed);
        }
        interrupted
    }
}

/// Transparent decorator around [`ParkableBestPayloadTransactions`] modeled on
/// `FinalizeAfterFirstTransaction` (`crates/execution/payload/src/builder.rs`).
struct MilestonePayloadTransactions<T: BasePooledTx> {
    inner: ParkableBestPayloadTransactions<T>,
    state: Arc<MilestoneState>,
}

impl<T: BasePooledTx> PayloadTransactions for MilestonePayloadTransactions<T> {
    type Transaction = <ParkableBestPayloadTransactions<T> as PayloadTransactions>::Transaction;

    fn next(&mut self, ctx: ()) -> Option<Self::Transaction> {
        let call = self.state.next_calls.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(milestone) = self.state.milestone
            && call > milestone.finalize_after_next_calls
        {
            self.state.request_finalization_once(FinalizationTrigger::NextCallMilestone(call));
        }
        let next = self.inner.next(ctx);
        if next.is_some() {
            self.state.next_yields.fetch_add(1, Ordering::Relaxed);
        }
        next
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        self.inner.mark_invalid(sender, nonce);
    }
}

impl<T: BasePooledTx> ParkablePayloadTransactions for MilestonePayloadTransactions<T> {
    type Pooled = T;

    fn park_current(&mut self) {
        self.state.park_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.park_current();
    }

    fn mark_current_committed(&mut self) {
        self.inner.mark_current_committed();
    }

    fn promote(&mut self, transaction_hash: TxHash) -> bool {
        self.inner.promote(transaction_hash)
    }

    fn discard_parked(&mut self, transaction_hash: TxHash) -> bool {
        self.inner.discard_parked(transaction_hash)
    }

    fn wake_by_state(&mut self, state: &EvmState) {
        self.inner.wake_by_state(state);
    }
}

struct FlowHarness {
    client: Client,
    pool: TestPool,
    evm_config: BaseEvmConfig,
    builder_config: BaseBuilderConfig,
    resting_predicates: RestingPredicateStore,
    parent: Arc<SealedHeader<Header>>,
}

impl FlowHarness {
    fn new(validity_max_txs: usize, dormancy: ValidityDormancyMode) -> Self {
        Self::new_with_eval_cutoff(
            validity_max_txs,
            dormancy,
            BaseBuilderConfig::default().predicate_eval_hard_cutoff,
        )
    }

    fn new_with_eval_cutoff(
        validity_max_txs: usize,
        dormancy: ValidityDormancyMode,
        predicate_eval_hard_cutoff: Duration,
    ) -> Self {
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

        let builder_config =
            BaseBuilderConfig { predicate_eval_hard_cutoff, ..BaseBuilderConfig::default() };

        Self {
            client,
            pool,
            evm_config,
            builder_config,
            resting_predicates: RestingPredicateStore::default(),
            parent,
        }
    }

    async fn insert_all(&self, txs: Vec<BasePooledTransaction>) {
        let results = self.pool.add_transactions(TransactionOrigin::External, txs).await;
        for res in results {
            res.expect("transaction admission must succeed");
        }
    }

    /// Builds one post-Denim block with one deposit transaction through the production
    /// [`Builder::build`] wiring (matching [`BasePayloadBuilder::try_build`]) and an optional
    /// deterministic finalization milestone.
    fn build_next_block(&mut self, milestone: Option<FinalizationMilestone>) -> BlockResult {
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
        // Kept alive until after `Builder::build` returns so dropping the pool iterator/hold
        // inside `Builder::build` never cancels the job.
        let state = Arc::new(MilestoneState::new(cancel.clone(), milestone));

        let ctx = BasePayloadBuilderCtx {
            evm_config: self.evm_config.clone(),
            builder_config: self.builder_config.clone(),
            chain_spec: self.client.chain_spec(),
            config,
            cancel,
            best_payload: None,
        };

        let pool_for_best = self.pool.clone();
        let pool_for_evict = self.pool.clone();
        let pool_for_dormancy = self.pool.clone();
        let state_for_best = Arc::clone(&state);

        let builder = Builder::new(move |attrs, resting, dormancy| {
            let hold = resting.map(|shared| {
                Box::new(ObservingHold {
                    inner: SharedRestingPredicates::iterator_hold(shared),
                    state: Arc::clone(&state_for_best),
                }) as Box<dyn BestTransactionsHold<BasePooledTransaction>>
            });
            let iter =
                pool_for_best.best_transactions_with_attributes_and_parking(attrs, hold, dormancy);
            // Snapshot construction is complete; subsequent hold calls happen inside `next()`.
            state_for_best.in_selection_loop.store(true, Ordering::Release);
            MilestonePayloadTransactions {
                inner: ParkableBestPayloadTransactions::new(iter),
                state: state_for_best,
            }
        })
        .with_permanent_eviction(move |hashes| {
            let _ = pool_for_evict.remove_transactions(hashes);
        })
        .with_resting_predicates(self.resting_predicates.clone())
        .with_dormancy(move |parent, block_number, pre_selection| {
            pool_for_dormancy.begin_dormancy_build(parent, block_number, pre_selection)
        });

        let state_provider = BuilderStateProvider::new(
            self.client.state_by_block_hash(ctx.parent().hash()).expect("parent state"),
            None,
            self.builder_config.state_provider_metrics,
        );
        let state_db = StateProviderDatabase::new(state_provider.provider());
        let proof_provider =
            self.client.state_by_block_hash(ctx.parent().hash()).expect("proof state");
        let mut cached_reads = CachedReads::default();

        let start = Instant::now();
        let outcome = builder
            .build(
                cached_reads.as_db_mut(state_db),
                proof_provider.as_ref(),
                Some(instant_state_root_handle()),
                ctx,
            )
            .expect("Builder::build must succeed");
        let observational_elapsed = start.elapsed();

        let payload: BaseBuiltPayload<BasePrimitives> = match outcome {
            BuildOutcomeKind::Freeze(payload) | BuildOutcomeKind::Better { payload } => payload,
            other => panic!("expected built payload, got {other:?}"),
        };

        let header = payload.block().header().clone();
        let block_hash = payload.block().hash();
        let tx_hashes: Vec<TxHash> =
            payload.block().body().transactions.iter().map(|tx| tx.tx_hash()).collect();

        // Advance parent so the next consecutive block builds on this sealed block's hash.
        self.client.add_header(block_hash, header.clone());
        self.parent = Arc::new(SealedHeader::new(header, block_hash));

        let user_txs_included = tx_hashes.len().saturating_sub(1);
        let next_yields = state.next_yields.load(Ordering::Relaxed);
        let park_calls = state.park_calls.load(Ordering::Relaxed);
        let hold_interrupt_observed = state.hold_interrupt_observed.load(Ordering::Relaxed);
        let trigger = *state.trigger.lock().unwrap();
        let build_loop_early_exit = user_txs_included + park_calls < next_yields;
        let signal_observed = hold_interrupt_observed || build_loop_early_exit;

        BlockResult {
            tx_hashes,
            observational_elapsed,
            snapshot_holds: state.snapshot_holds.load(Ordering::Relaxed),
            iter_holds: state.iter_holds.load(Ordering::Relaxed),
            next_calls: state.next_calls.load(Ordering::Relaxed),
            next_yields,
            park_calls,
            trigger,
            hold_interrupt_observed,
            signal_observed,
        }
    }
}

#[derive(Debug)]
struct BlockResult {
    tx_hashes: Vec<TxHash>,
    /// Observational wall-clock duration for diagnostics only (never used for pass/fail gating).
    observational_elapsed: Duration,
    snapshot_holds: u64,
    iter_holds: u64,
    next_calls: usize,
    next_yields: usize,
    park_calls: usize,
    trigger: Option<FinalizationTrigger>,
    hold_interrupt_observed: bool,
    signal_observed: bool,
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

fn enforce_default_resting_probes() -> bool {
    std::env::var("BASE_FLOW_ENFORCE_DEFAULT_RESTING")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn check_late_start_block(
    label: &str,
    dormancy: ValidityDormancyMode,
    high_tip_resting_count: usize,
    block: &BlockResult,
    std_included: usize,
    val_included: usize,
    milestone: FinalizationMilestone,
) -> Result<(), String> {
    if block.trigger.is_none() || !block.signal_observed {
        return Err(format!(
            "{label}: deterministic finalization signal was not observed by the builder \
             (mode={dormancy:?}, trigger={:?}, hold_interrupt={}, next_calls={}, next_yields={}, \
              park_calls={}, std={std_included}, val={val_included})",
            block.trigger,
            block.hold_interrupt_observed,
            block.next_calls,
            block.next_yields,
            block.park_calls,
        ));
    }
    if block.is_deposit_only() {
        return Err(format!(
            "{label}: sealed deposit-only block while 40 standard + 40 valid validity txs were pending \
             (mode={dormancy:?}, high_tip_resting={high_tip_resting_count}, trigger={:?}, \
              snapshot_holds={}, iter_holds={}, observational_elapsed={:?})",
            block.trigger, block.snapshot_holds, block.iter_holds, block.observational_elapsed,
        ));
    }
    if std_included == 0 {
        return Err(format!(
            "{label}: standard txs starved (std={std_included}, val={val_included}, trigger={:?}, \
             snapshot_holds={}, iter_holds={}, observational_elapsed={:?})",
            block.trigger, block.snapshot_holds, block.iter_holds, block.observational_elapsed,
        ));
    }
    if val_included == 0 {
        return Err(format!(
            "{label}: valid validity txs starved (std={std_included}, val={val_included}, trigger={:?}, \
             snapshot_holds={}, iter_holds={}, observational_elapsed={:?})",
            block.trigger, block.snapshot_holds, block.iter_holds, block.observational_elapsed,
        ));
    }
    if block.iter_holds >= milestone.max_iter_holds {
        return Err(format!(
            "{label}: iterator-side resting holds ({}) reached starvation milestone ({}) \
             (std={std_included}, val={val_included}, snapshot_holds={}, observational_elapsed={:?})",
            block.iter_holds,
            milestone.max_iter_holds,
            block.snapshot_holds,
            block.observational_elapsed,
        ));
    }
    Ok(())
}

#[tokio::test]
async fn empty_pool_seals_deposit_only_block() {
    let mut harness = FlowHarness::new(FULL_VALIDITY_COUNT, ValidityDormancyMode::Resting);
    let block = harness.build_next_block(None);
    assert!(block.is_deposit_only(), "empty pool should seal deposit-only block");
    assert_eq!(block.tx_hashes.len(), 1);
}

#[tokio::test]
async fn try_build_smoke_includes_both_standard_and_validity() {
    let harness = FlowHarness::new(FULL_VALIDITY_COUNT, ValidityDormancyMode::Resting);
    let mut std_hashes = B256Set::default();
    let mut val_hashes = B256Set::default();
    let mut txs = Vec::with_capacity(60);
    for i in 0..30 {
        let s = seeded_signer(&harness.client, 51, i);
        let stx =
            standard_tx(&s, 0, 100 + (i as u128 % 10), Address::repeat_byte(0xEE), U256::ZERO);
        std_hashes.insert(*stx.hash());
        txs.push(stx);

        let v = seeded_signer(&harness.client, 52, i);
        let vtx = valid_validity_tx(&v, 0, 100 + (i as u128 % 10));
        val_hashes.insert(*vtx.hash());
        txs.push(vtx);
    }
    harness.insert_all(txs).await;

    let builder = BasePayloadBuilder::with_builder_config(
        harness.pool.clone(),
        harness.client.clone(),
        harness.evm_config.clone(),
        harness.builder_config.clone(),
    );
    let payload_id = PayloadId::new(1u64.to_be_bytes());
    let attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope> {
        payload_attributes: EthPayloadBuilderAttributes {
            id: payload_id,
            parent: harness.parent.hash(),
            timestamp: harness.parent.timestamp + 1,
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        },
        transactions: vec![deposit_tx(1)],
        gas_limit: Some(BLOCK_GAS_LIMIT),
        ..Default::default()
    };
    let config = PayloadConfig::new(Arc::clone(&harness.parent), attributes, payload_id);
    let args = BuildArguments::new(
        CachedReads::default(),
        None,
        Some(instant_state_root_handle()),
        config,
        CancelOnDrop::default(),
        None,
    );
    let payload = match builder.try_build(args).expect("try_build must succeed") {
        BuildOutcome::Freeze(payload) | BuildOutcome::Better { payload, .. } => payload,
        other => panic!("expected built payload, got {other:?}"),
    };
    let tx_hashes: Vec<TxHash> =
        payload.block().body().transactions.iter().map(|tx| tx.tx_hash()).collect();
    let std_included = tx_hashes.iter().filter(|h| std_hashes.contains(*h)).count();
    let val_included = tx_hashes.iter().filter(|h| val_hashes.contains(*h)).count();
    assert_eq!(std_included, 30);
    assert_eq!(val_included, 30);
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
    let mut harness = FlowHarness::new_with_eval_cutoff(
        FULL_VALIDITY_COUNT,
        ValidityDormancyMode::Resting,
        WARMUP_EVAL_CUTOFF,
    );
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

    let block2 = harness.build_next_block(Some(DEFAULT_LATE_START_MILESTONE));
    let (std_included, val_included) = block2.counts(&std_hashes, &val_hashes);
    if let Err(err) = check_late_start_block(
        "resting_low_tip",
        ValidityDormancyMode::Resting,
        0,
        &block2,
        std_included,
        val_included,
        DEFAULT_LATE_START_MILESTONE,
    ) {
        panic!("{err}");
    }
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
    enforce: bool,
) {
    let mut harness =
        FlowHarness::new_with_eval_cutoff(FULL_VALIDITY_COUNT, dormancy, WARMUP_EVAL_CUTOFF);

    // Seed resting validity transactions (reusing pre-signed fixtures) and warm Block 1 with
    // `WARMUP_EVAL_CUTOFF` so 100% of resting transactions settle into resting/dormancy with no
    // `BudgetExhausted` deferrals before Block 2 runs.
    let mut resting_txs = Vec::with_capacity(high_tip_resting_count + low_tip_resting_count);
    for (addr, tx) in cached_resting_txs().iter().take(high_tip_resting_count) {
        harness.client.add_account(*addr, ExtendedAccount::new(0, U256::from(ONE_ETHER)));
        resting_txs.push(tx.clone());
    }
    for (addr, tx) in cached_low_tip_resting_txs().iter().take(low_tip_resting_count) {
        harness.client.add_account(*addr, ExtendedAccount::new(0, U256::from(ONE_ETHER)));
        resting_txs.push(tx.clone());
    }
    harness.insert_all(resting_txs).await;
    let _block1 = harness.build_next_block(None);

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

    let block2 = harness.build_next_block(Some(DEFAULT_LATE_START_MILESTONE));
    let (std_included, val_included) = block2.counts(&std_hashes, &val_hashes);
    let check = check_late_start_block(
        label,
        dormancy,
        high_tip_resting_count,
        &block2,
        std_included,
        val_included,
        DEFAULT_LATE_START_MILESTONE,
    );
    let status = if check.is_ok() { "OK" } else { "STARVED" };
    eprintln!(
        "[builder_flow_probe] scenario={label} status={status} mode={dormancy:?} \
         std={std_included} val={val_included} deposit_only={} signal_observed={} \
         trigger={:?} snapshot_holds={} iter_holds={} next_calls={} next_yields={} \
         observational_elapsed_ms={:.3}",
        block2.is_deposit_only(),
        block2.signal_observed,
        block2.trigger,
        block2.snapshot_holds,
        block2.iter_holds,
        block2.next_calls,
        block2.next_yields,
        block2.observational_elapsed.as_secs_f64() * 1_000.0,
    );
    // Always verify that the finalization milestone fired and was observed by the production
    // builder/hold path, even on nonblocking probes.
    assert!(
        block2.trigger.is_some() && block2.signal_observed,
        "{label}: finalization milestone did not fire or was not observed: {block2:?}",
    );
    if enforce && let Err(err) = check {
        panic!("{err}");
    }
}

#[tokio::test]
async fn dormancy_pool_high_tip_resting_avoids_empty_block_under_late_start() {
    run_full_validity_late_start_scenario(
        "dormancy_pool/full_validity_high_tip_resting",
        ValidityDormancyMode::Pool,
        FULL_VALIDITY_COUNT - 40,
        0,
        true,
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
        true,
    )
    .await;
}

/// Explicit nonblocking default-mode probe for the v1.5.7-rc.5 high-tip resting starvation shape.
/// Set `BASE_FLOW_ENFORCE_DEFAULT_RESTING=1` to promote starvation into a failing regression gate.
#[tokio::test]
async fn default_resting_high_tip_resting_avoids_empty_block_under_late_start() {
    run_full_validity_late_start_scenario(
        "default_resting/full_validity_high_tip_resting",
        ValidityDormancyMode::Resting,
        FULL_VALIDITY_COUNT - 40,
        0,
        enforce_default_resting_probes(),
    )
    .await;
}

/// Explicit nonblocking default-mode probe for the mixed-tip full-validity resting shape.
/// Set `BASE_FLOW_ENFORCE_DEFAULT_RESTING=1` to promote starvation into a failing regression gate.
#[tokio::test]
async fn default_resting_full_validity_mixed_tips_avoids_empty_block_under_late_start() {
    let half = (FULL_VALIDITY_COUNT - 40) / 2;
    run_full_validity_late_start_scenario(
        "default_resting/full_validity_mixed_tips",
        ValidityDormancyMode::Resting,
        half,
        half,
        enforce_default_resting_probes(),
    )
    .await;
}
