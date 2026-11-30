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
//! - Each late-start build separates two orthogonal invariants on `CancelOnDrop::request_finalization()`:
//!   1. **Consecutive no-progress work bound (`MAX_CONSECUTIVE_NO_PROGRESS_WORK = 512`, = `2 * HOLD_INTERRUPT_INTERVAL`):**
//!      tracks consecutive iterator-side holds/parks since the last eligible commit and resets to
//!      zero on every committed transaction (`mark_current_committed`). Unbounded resting walks
//!      (`v1.5.7-rc.5` / default `Resting`, where `#6256` moved the resting walk into the iterator
//!      and entered release ancestry via `#6403`) hit 512 consecutive holds with zero progress,
//!      whereas pool dormancy (`#6439`), snapshot set-aside (`#6677`/`#6734`), and per-turn hold
//!      caps (verified in [`per_turn_hold_cap_design_passes_builder_progress_invariant`]) stay below
//!      the consecutive bound even when cumulative holds exceed 512 across turns.
//!   2. **Positive late-start finalization cutover (`FINALIZE_AFTER_NEXT_CALLS = 20`):** requests
//!      finalization on call 21 with an otherwise-eligible sentinel candidate in hand and proves
//!      `execute_best_transactions` halts immediately without processing or parking that sentinel
//!      and without polling `next()` again (`late_start_no_signal_control_fails_finalization_observation`
//!      proves suppressing the request causes the sentinel to be included and the check to fail).
//! - Snapshot-phase holds (inside `best_transactions_with_attributes_and_parking`) are recorded
//!   separately from per-turn iterator consecutive no-progress holds because snapshot set-aside
//!   designs (`#6677`/`#6734`) intentionally perform one `O(N_resting)` upfront filtering pass before
//!   the build loop begins so `next()` pays zero holds. Snapshot-time finalization under a full
//!   resting backlog is measured explicitly in
//!   [`snapshot_phase_finalization_probe_records_behavior_under_full_resting_backlog`].
//! - Wall-clock `observational_elapsed` is recorded strictly as diagnostic output, never as a
//!   pass/fail gate.
//! - Bulk 4k/40k fixtures use EIP-1559 transactions carrying distinct-address
//!   [`ValidityPredicate::Balance`] predicates; native EIP-8130 (`TxBase`, type `0x7d`) selection
//!   is covered in `crates/execution/txpool/tests/tx_flow_invariants.rs`.
//! - Default-mode (`ValidityDormancyMode::Resting`) incident cases run by default as explicit
//!   nonblocking probes reporting structured status; set `BASE_FLOW_ENFORCE_DEFAULT_RESTING=1` to
//!   promote starvation into failing regression gates.

use std::{
    collections::VecDeque,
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
/// Maximum consecutive iterator-side resting holds/parks allowed without an eligible commit
/// (`2 * 256`). Resets to zero on every committed transaction so bounded per-turn hold caps pass.
const MAX_CONSECUTIVE_NO_PROGRESS_WORK: u64 = 2 * HOLD_INTERRUPT_INTERVAL as u64;
/// Number of candidate deliveries before firing deterministic late-start finalization on the
/// `(FINALIZE_AFTER_NEXT_CALLS + 1)`-th `next()` call. With 40 standard + 40 valid validity txs
/// interleaved at tips `50..59` (4 of each per tip level), the top 20 yields include both classes.
const FINALIZE_AFTER_NEXT_CALLS: usize = 20;

const DEFAULT_LATE_START_MILESTONE: FinalizationMilestone = FinalizationMilestone {
    max_consecutive_no_progress: MAX_CONSECUTIVE_NO_PROGRESS_WORK,
    finalize_after_next_calls: FINALIZE_AFTER_NEXT_CALLS,
    send_signal: true,
    interrupt_during_snapshot_at: None,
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
    /// Fire `request_finalization()` when consecutive iterator-side holds/parks without an
    /// eligible commit reach this bound (starvation path).
    max_consecutive_no_progress: u64,
    /// Fire `request_finalization()` on the `(finalize_after_next_calls + 1)`-th `next()` call
    /// (positive late-start cutover path).
    finalize_after_next_calls: usize,
    /// Whether to actually call `CancelOnDrop::request_finalization()` when the milestone hits.
    /// Set to `false` only in the negative-control test verifying that signal observation fails
    /// when no finalization signal is sent.
    send_signal: bool,
    /// Optional snapshot-phase hold count at which to fire `request_finalization()` during
    /// `best_transactions_with_attributes_and_parking` (used by the snapshot-time finalization
    /// probe to record `#6677`/`#6734` behavior under a full resting backlog).
    interrupt_during_snapshot_at: Option<u64>,
}

/// Which selection milestone fired `CancelOnDrop::request_finalization()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinalizationTrigger {
    SnapshotHoldMilestone { snapshot_holds: u64 },
    ConsecutiveNoProgressBudget { consecutive: u64, iter_holds: u64, next_call: usize },
    NextCallMilestone { call: usize, sentinel_tx: Option<TxHash> },
}

/// Shared deterministic milestone controller kept alive across `Builder::build` so its
/// `CancelOnDrop` clone never drops mid-build (modeling the resolver retaining its handle while
/// calling `request_finalization()`).
struct MilestoneState {
    in_selection_loop: AtomicBool,
    snapshot_holds: AtomicU64,
    iter_holds: AtomicU64,
    consecutive_no_progress: AtomicU64,
    max_consecutive_no_progress: AtomicU64,
    next_calls: AtomicUsize,
    next_yields: AtomicUsize,
    park_calls: AtomicUsize,
    parked_hashes: Mutex<B256Set>,
    hold_interrupt_observed: AtomicBool,
    trigger: Mutex<Option<FinalizationTrigger>>,
    cancel: CancelOnDrop,
    milestone: Option<FinalizationMilestone>,
}

impl MilestoneState {
    fn new(cancel: CancelOnDrop, milestone: Option<FinalizationMilestone>) -> Self {
        Self {
            in_selection_loop: AtomicBool::new(false),
            snapshot_holds: AtomicU64::new(0),
            iter_holds: AtomicU64::new(0),
            consecutive_no_progress: AtomicU64::new(0),
            max_consecutive_no_progress: AtomicU64::new(0),
            next_calls: AtomicUsize::new(0),
            next_yields: AtomicUsize::new(0),
            park_calls: AtomicUsize::new(0),
            parked_hashes: Mutex::new(B256Set::default()),
            hold_interrupt_observed: AtomicBool::new(false),
            trigger: Mutex::new(None),
            cancel,
            milestone,
        }
    }

    fn record_no_progress(&self) -> u64 {
        let current = self.consecutive_no_progress.fetch_add(1, Ordering::Relaxed) + 1;
        self.max_consecutive_no_progress.fetch_max(current, Ordering::Relaxed);
        current
    }

    fn reset_consecutive_no_progress(&self) {
        self.consecutive_no_progress.store(0, Ordering::Relaxed);
    }

    fn request_finalization_once(&self, kind: FinalizationTrigger) {
        let mut slot = self.trigger.lock().unwrap();
        if slot.is_none() {
            *slot = Some(kind);
            if self.milestone.is_none_or(|m| m.send_signal) {
                self.cancel.request_finalization();
            }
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
                let iter_holds = self.state.iter_holds.fetch_add(1, Ordering::Relaxed) + 1;
                let consecutive = self.state.record_no_progress();
                if let Some(milestone) = self.state.milestone
                    && consecutive >= milestone.max_consecutive_no_progress
                {
                    let next_call = self.state.next_calls.load(Ordering::Relaxed);
                    self.state.request_finalization_once(
                        FinalizationTrigger::ConsecutiveNoProgressBudget {
                            consecutive,
                            iter_holds,
                            next_call,
                        },
                    );
                }
            } else {
                let snapshot_holds = self.state.snapshot_holds.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(milestone) = self.state.milestone
                    && milestone
                        .interrupt_during_snapshot_at
                        .is_some_and(|limit| snapshot_holds >= limit)
                {
                    self.state.request_finalization_once(
                        FinalizationTrigger::SnapshotHoldMilestone { snapshot_holds },
                    );
                }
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
    last_yielded_hash: Option<TxHash>,
}

impl<T: BasePooledTx> PayloadTransactions for MilestonePayloadTransactions<T> {
    type Transaction = <ParkableBestPayloadTransactions<T> as PayloadTransactions>::Transaction;

    fn next(&mut self, ctx: ()) -> Option<Self::Transaction> {
        let call = self.state.next_calls.fetch_add(1, Ordering::Relaxed) + 1;
        let next = self.inner.next(ctx);
        self.last_yielded_hash = next.as_ref().map(|tx| *tx.transaction.hash());
        if next.is_some() {
            self.state.next_yields.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(milestone) = self.state.milestone
            && call > milestone.finalize_after_next_calls
        {
            self.state.request_finalization_once(FinalizationTrigger::NextCallMilestone {
                call,
                sentinel_tx: self.last_yielded_hash,
            });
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
        if let Some(hash) = self.last_yielded_hash {
            self.state.parked_hashes.lock().unwrap().insert(hash);
        }
        let consecutive = self.state.record_no_progress();
        if let Some(milestone) = self.state.milestone
            && consecutive >= milestone.max_consecutive_no_progress
        {
            let next_call = self.state.next_calls.load(Ordering::Relaxed);
            let iter_holds = self.state.iter_holds.load(Ordering::Relaxed);
            self.state.request_finalization_once(
                FinalizationTrigger::ConsecutiveNoProgressBudget {
                    consecutive,
                    iter_holds,
                    next_call,
                },
            );
        }
        self.inner.park_current();
    }

    fn mark_current_committed(&mut self) {
        self.state.reset_consecutive_no_progress();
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
                last_yielded_hash: None,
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

        let next_calls = state.next_calls.load(Ordering::Relaxed);
        let next_yields = state.next_yields.load(Ordering::Relaxed);
        let park_calls = state.park_calls.load(Ordering::Relaxed);
        let parked_hashes = state.parked_hashes.lock().unwrap().clone();
        let hold_interrupt_observed = state.hold_interrupt_observed.load(Ordering::Relaxed);
        let trigger = *state.trigger.lock().unwrap();
        let signal_observed = match trigger {
            Some(FinalizationTrigger::NextCallMilestone {
                call,
                sentinel_tx: Some(sentinel_hash),
            }) => {
                // Finalization fired with an otherwise-eligible candidate in hand:
                // `execute_best_transactions` must break on `is_finalization_requested()` before
                // executing or parking `sentinel_hash` and without issuing another `next()` call.
                next_calls == call
                    && !tx_hashes.contains(&sentinel_hash)
                    && !parked_hashes.contains(&sentinel_hash)
            }
            Some(FinalizationTrigger::NextCallMilestone { sentinel_tx: None, .. }) | None => false,
            Some(FinalizationTrigger::ConsecutiveNoProgressBudget { next_call, .. }) => {
                // Starvation path: production `RestingHold::is_interrupted()` observed the signal
                // and `execute_best_transactions` did not advance past the interrupted `next()` call.
                hold_interrupt_observed && next_calls == next_call
            }
            Some(FinalizationTrigger::SnapshotHoldMilestone { .. }) => {
                // Snapshot-phase finalization probe: observed either by snapshot-side
                // `RestingHold::is_interrupted()` or by `execute_best_transactions` breaking on the
                // very first candidate (`next_calls <= 1`, deposit-only).
                hold_interrupt_observed || (next_calls <= 1 && tx_hashes.len() <= 1)
            }
        };

        BlockResult {
            tx_hashes,
            observational_elapsed,
            snapshot_holds: state.snapshot_holds.load(Ordering::Relaxed),
            iter_holds: state.iter_holds.load(Ordering::Relaxed),
            max_consecutive_no_progress: state.max_consecutive_no_progress.load(Ordering::Relaxed),
            next_calls,
            next_yields,
            park_calls,
            parked_hashes,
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
    max_consecutive_no_progress: u64,
    next_calls: usize,
    next_yields: usize,
    park_calls: usize,
    parked_hashes: B256Set,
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

#[expect(clippy::too_many_arguments)]
fn check_late_start_block(
    label: &str,
    dormancy: ValidityDormancyMode,
    high_tip_resting_count: usize,
    block: &BlockResult,
    std_hashes: &B256Set,
    val_hashes: &B256Set,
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
    if let Some(FinalizationTrigger::NextCallMilestone { call, sentinel_tx }) = block.trigger {
        let Some(sentinel_hash) = sentinel_tx else {
            return Err(format!(
                "{label}: milestone call {call} yielded no sentinel candidate (trigger={:?})",
                block.trigger
            ));
        };
        if !std_hashes.contains(&sentinel_hash) && !val_hashes.contains(&sentinel_hash) {
            return Err(format!(
                "{label}: milestone sentinel {sentinel_hash} was not an eligible standard or valid-validity candidate"
            ));
        }
        if block.tx_hashes.contains(&sentinel_hash) || block.parked_hashes.contains(&sentinel_hash)
        {
            return Err(format!(
                "{label}: first eligible candidate past milestone ({sentinel_hash}) was processed instead of halted by finalization"
            ));
        }
        if block.next_calls != call {
            return Err(format!(
                "{label}: builder continued calling next() after finalization milestone (next_calls={}, milestone_call={call})",
                block.next_calls
            ));
        }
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
    if block.max_consecutive_no_progress >= milestone.max_consecutive_no_progress {
        return Err(format!(
            "{label}: consecutive no-progress iterator work ({}) reached starvation bound ({}) \
             (std={std_included}, val={val_included}, snapshot_holds={}, iter_holds={}, \
              observational_elapsed={:?})",
            block.max_consecutive_no_progress,
            milestone.max_consecutive_no_progress,
            block.snapshot_holds,
            block.iter_holds,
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
    let block1 = harness.build_next_block(None);
    assert_warmup_populated("resting_low_tip", &block1, 1_000);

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
        &std_hashes,
        &val_hashes,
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
    let total_resting = high_tip_resting_count + low_tip_resting_count;
    let block1 = harness.build_next_block(None);
    assert_warmup_populated(label, &block1, total_resting);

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
        &std_hashes,
        &val_hashes,
        std_included,
        val_included,
        DEFAULT_LATE_START_MILESTONE,
    );
    let status = if check.is_ok() { "OK" } else { "STARVED" };
    eprintln!(
        "[builder_flow_probe] scenario={label} status={status} mode={dormancy:?} \
         std={std_included} val={val_included} deposit_only={} signal_observed={} \
         trigger={:?} snapshot_holds={} iter_holds={} max_consecutive_no_progress={} \
         next_calls={} next_yields={} park_calls={} observational_elapsed_ms={:.3}",
        block2.is_deposit_only(),
        block2.signal_observed,
        block2.trigger,
        block2.snapshot_holds,
        block2.iter_holds,
        block2.max_consecutive_no_progress,
        block2.next_calls,
        block2.next_yields,
        block2.park_calls,
        block2.observational_elapsed.as_secs_f64() * 1_000.0,
    );
    // Always verify that the finalization milestone fired and was observed by the production
    // builder/hold path, even on nonblocking probes.
    assert!(
        block2.trigger.is_some() && block2.signal_observed,
        "{label}: finalization milestone did not fire or was not observed: {block2:?}",
    );
    if check.is_ok() {
        assert_eq!(
            block2.park_calls, 0,
            "{label}: resting txs must not leak past resting/dormancy into block 2 re-evaluation (proving warmup populated all resting entries): {block2:?}",
        );
    }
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

/// Negative control for deterministic late-start finalization: if `request_finalization()` is NOT
/// sent at the milestone, signal observation must report `false` and `check_late_start_block` must
/// reject the build (proving ordinary gas-limit skips cannot masquerade as finalization).
#[tokio::test]
async fn late_start_no_signal_control_fails_finalization_observation() {
    let mut harness = FlowHarness::new_with_eval_cutoff(
        FULL_VALIDITY_COUNT,
        ValidityDormancyMode::Pool,
        WARMUP_EVAL_CUTOFF,
    );
    let high_tip_resting_count = FULL_VALIDITY_COUNT - 40;
    let mut resting_txs = Vec::with_capacity(high_tip_resting_count);
    for (addr, tx) in cached_resting_txs().iter().take(high_tip_resting_count) {
        harness.client.add_account(*addr, ExtendedAccount::new(0, U256::from(ONE_ETHER)));
        resting_txs.push(tx.clone());
    }
    harness.insert_all(resting_txs).await;
    let block1 = harness.build_next_block(None);
    assert_warmup_populated("no_signal_control", &block1, high_tip_resting_count);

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

    let no_signal_milestone =
        FinalizationMilestone { send_signal: false, ..DEFAULT_LATE_START_MILESTONE };
    let block2 = harness.build_next_block(Some(no_signal_milestone));
    let (std_included, val_included) = block2.counts(&std_hashes, &val_hashes);
    let check = check_late_start_block(
        "no_signal_control",
        ValidityDormancyMode::Pool,
        high_tip_resting_count,
        &block2,
        &std_hashes,
        &val_hashes,
        std_included,
        val_included,
        no_signal_milestone,
    );
    let sentinel_hash = match block2.trigger {
        Some(FinalizationTrigger::NextCallMilestone { sentinel_tx: Some(hash), .. }) => hash,
        other => panic!("expected NextCallMilestone with eligible sentinel, got {other:?}"),
    };
    assert!(
        std_hashes.contains(&sentinel_hash) || val_hashes.contains(&sentinel_hash),
        "sentinel candidate {sentinel_hash} must be an eligible standard or valid-validity tx",
    );
    assert!(
        block2.tx_hashes.contains(&sentinel_hash),
        "without request_finalization(), the otherwise-eligible sentinel {sentinel_hash} must be included",
    );
    assert!(
        block2.next_calls > no_signal_milestone.finalize_after_next_calls + 1,
        "without request_finalization(), builder must continue polling past milestone call {} (got {})",
        no_signal_milestone.finalize_after_next_calls + 1,
        block2.next_calls,
    );
    assert!(
        !block2.signal_observed,
        "no-signal control must NOT report signal_observed=true when request_finalization() was suppressed: {block2:?}",
    );
    assert!(
        check.is_err(),
        "no-signal control must fail check_late_start_block when request_finalization() was suppressed: {block2:?}",
    );
}

/// Test-only payload-transactions double modeling a valid per-turn hold-cap design on top of the
/// real production `RestingHold` + `ObservingHold` + `Builder::build` path: performs 32 resting
/// holds per turn before yielding one eligible candidate, accumulating >512 cumulative holds over
/// 20 turns while never exceeding 32 consecutive no-progress holds.
struct PerTurnHoldCapPayloadTransactions {
    resting: Vec<Arc<ValidPoolTransaction<BasePooledTransaction>>>,
    eligible: VecDeque<Arc<ValidPoolTransaction<BasePooledTransaction>>>,
    hold: Box<dyn BestTransactionsHold<BasePooledTransaction>>,
    holds_per_turn: usize,
    resting_cursor: usize,
    state: Arc<MilestoneState>,
    last_yielded_hash: Option<TxHash>,
}

impl PayloadTransactions for PerTurnHoldCapPayloadTransactions {
    type Transaction = Arc<ValidPoolTransaction<BasePooledTransaction>>;

    fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
        let call = self.state.next_calls.fetch_add(1, Ordering::Relaxed) + 1;
        for _ in 0..self.holds_per_turn {
            let tx = &self.resting[self.resting_cursor % self.resting.len()];
            self.resting_cursor += 1;
            let _ = self.hold.hold(tx);
            if self.hold.is_interrupted() {
                self.last_yielded_hash = None;
                return None;
            }
        }
        let next = self.eligible.pop_front();
        self.last_yielded_hash = next.as_ref().map(|tx| *tx.transaction.hash());
        if next.is_some() {
            self.state.next_yields.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(milestone) = self.state.milestone
            && call > milestone.finalize_after_next_calls
        {
            self.state.request_finalization_once(FinalizationTrigger::NextCallMilestone {
                call,
                sentinel_tx: self.last_yielded_hash,
            });
        }
        next
    }

    fn mark_invalid(&mut self, _sender: Address, _nonce: u64) {}
}

impl ParkablePayloadTransactions for PerTurnHoldCapPayloadTransactions {
    type Pooled = BasePooledTransaction;

    fn park_current(&mut self) {
        self.state.park_calls.fetch_add(1, Ordering::Relaxed);
        if let Some(hash) = self.last_yielded_hash {
            self.state.parked_hashes.lock().unwrap().insert(hash);
        }
        let consecutive = self.state.record_no_progress();
        if let Some(milestone) = self.state.milestone
            && consecutive >= milestone.max_consecutive_no_progress
        {
            let next_call = self.state.next_calls.load(Ordering::Relaxed);
            let iter_holds = self.state.iter_holds.load(Ordering::Relaxed);
            self.state.request_finalization_once(
                FinalizationTrigger::ConsecutiveNoProgressBudget {
                    consecutive,
                    iter_holds,
                    next_call,
                },
            );
        }
    }

    fn mark_current_committed(&mut self) {
        self.state.reset_consecutive_no_progress();
    }

    fn promote(&mut self, _transaction_hash: TxHash) -> bool {
        false
    }

    fn discard_parked(&mut self, _transaction_hash: TxHash) -> bool {
        false
    }
}

/// Design-neutrality guard on real `Builder::build`: a valid per-turn hold-cap iterator that runs
/// 32 resting holds through production `RestingHold` before each eligible candidate accumulates
/// 640+ cumulative holds across 20 commits (>512), yet never exceeds 32 consecutive no-progress
/// holds and must pass `check_late_start_block`.
#[tokio::test]
async fn per_turn_hold_cap_design_passes_builder_progress_invariant() {
    let mut harness =
        FlowHarness::new_with_eval_cutoff(1_024, ValidityDormancyMode::Resting, WARMUP_EVAL_CUTOFF);
    let resting_count = 256;
    let mut resting_hashes = Vec::with_capacity(resting_count);
    let mut resting_txs = Vec::with_capacity(resting_count);
    for (addr, tx) in cached_resting_txs().iter().take(resting_count) {
        harness.client.add_account(*addr, ExtendedAccount::new(0, U256::from(ONE_ETHER)));
        resting_hashes.push(*tx.hash());
        resting_txs.push(tx.clone());
    }
    harness.insert_all(resting_txs).await;
    let block1 = harness.build_next_block(None);
    assert_warmup_populated("per_turn_hold_cap_double", &block1, resting_count);

    let mut std_hashes = B256Set::default();
    let mut val_hashes = B256Set::default();
    let mut eligible_hashes = Vec::with_capacity(80);
    let mut block2_txs = Vec::with_capacity(80);
    for i in 0..40 {
        let s = seeded_signer(&harness.client, 34, i);
        let stx = standard_tx(&s, 0, 50 + (i as u128 % 10), Address::repeat_byte(0xEE), U256::ZERO);
        std_hashes.insert(*stx.hash());
        eligible_hashes.push(*stx.hash());
        block2_txs.push(stx);

        let v = seeded_signer(&harness.client, 35, i);
        let vtx = valid_validity_tx(&v, 0, 50 + (i as u128 % 10));
        val_hashes.insert(*vtx.hash());
        eligible_hashes.push(*vtx.hash());
        block2_txs.push(vtx);
    }
    harness.insert_all(block2_txs).await;

    let resting_pool_txs: Vec<_> =
        resting_hashes.iter().map(|h| harness.pool.get(h).expect("resting tx")).collect();
    let eligible_pool_txs: VecDeque<_> =
        eligible_hashes.iter().map(|h| harness.pool.get(h).expect("eligible tx")).collect();

    let block_number = harness.parent.number + 1;
    let timestamp = DENIM_TIMESTAMP + block_number;
    let payload_id = PayloadId::new(block_number.to_be_bytes());
    let attributes = BasePayloadBuilderAttributes {
        payload_attributes: EthPayloadBuilderAttributes {
            id: payload_id,
            parent: harness.parent.hash(),
            timestamp,
            suggested_fee_recipient: Address::repeat_byte(0x99),
            prev_randao: B256::ZERO,
            withdrawals: Default::default(),
            parent_beacon_block_root: Some(B256::ZERO),
            has_withdrawals: false,
            slot_number: None,
        },
        transactions: vec![deposit_tx(block_number)],
        no_tx_pool: false,
        gas_limit: Some(BLOCK_GAS_LIMIT),
        eip_1559_params: None,
        min_base_fee: None,
    };
    let config = PayloadConfig::new(Arc::clone(&harness.parent), attributes, payload_id);
    let cancel = CancelOnDrop::default();
    let state = Arc::new(MilestoneState::new(cancel.clone(), Some(DEFAULT_LATE_START_MILESTONE)));
    let ctx = BasePayloadBuilderCtx {
        evm_config: harness.evm_config.clone(),
        builder_config: harness.builder_config.clone(),
        chain_spec: harness.client.chain_spec(),
        config,
        cancel,
        best_payload: None,
    };
    let state_for_best = Arc::clone(&state);
    let builder = Builder::new(move |_attrs, resting, _dormancy| {
        let hold = Box::new(ObservingHold {
            inner: SharedRestingPredicates::iterator_hold(
                resting.expect("resting mode must pass SharedRestingPredicates"),
            ),
            state: Arc::clone(&state_for_best),
        }) as Box<dyn BestTransactionsHold<BasePooledTransaction>>;
        state_for_best.in_selection_loop.store(true, Ordering::Release);
        PerTurnHoldCapPayloadTransactions {
            resting: resting_pool_txs,
            eligible: eligible_pool_txs,
            hold,
            holds_per_turn: 32,
            resting_cursor: 0,
            state: state_for_best,
            last_yielded_hash: None,
        }
    })
    .with_resting_predicates(harness.resting_predicates.clone());

    let state_provider = BuilderStateProvider::new(
        harness.client.state_by_block_hash(ctx.parent().hash()).expect("parent state"),
        None,
        harness.builder_config.state_provider_metrics,
    );
    let state_db = StateProviderDatabase::new(state_provider.provider());
    let proof_provider =
        harness.client.state_by_block_hash(ctx.parent().hash()).expect("proof state");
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
    let tx_hashes: Vec<TxHash> =
        payload.block().body().transactions.iter().map(|tx| tx.tx_hash()).collect();
    let next_calls = state.next_calls.load(Ordering::Relaxed);
    let next_yields = state.next_yields.load(Ordering::Relaxed);
    let park_calls = state.park_calls.load(Ordering::Relaxed);
    let parked_hashes = state.parked_hashes.lock().unwrap().clone();
    let hold_interrupt_observed = state.hold_interrupt_observed.load(Ordering::Relaxed);
    let trigger = *state.trigger.lock().unwrap();
    let signal_observed = match trigger {
        Some(FinalizationTrigger::NextCallMilestone { call, sentinel_tx: Some(sentinel_hash) }) => {
            next_calls == call
                && !tx_hashes.contains(&sentinel_hash)
                && !parked_hashes.contains(&sentinel_hash)
        }
        Some(FinalizationTrigger::NextCallMilestone { sentinel_tx: None, .. }) | None => false,
        Some(FinalizationTrigger::ConsecutiveNoProgressBudget { next_call, .. }) => {
            hold_interrupt_observed && next_calls == next_call
        }
        Some(FinalizationTrigger::SnapshotHoldMilestone { .. }) => {
            hold_interrupt_observed || (next_calls <= 1 && tx_hashes.len() <= 1)
        }
    };
    let block2 = BlockResult {
        tx_hashes,
        observational_elapsed,
        snapshot_holds: state.snapshot_holds.load(Ordering::Relaxed),
        iter_holds: state.iter_holds.load(Ordering::Relaxed),
        max_consecutive_no_progress: state.max_consecutive_no_progress.load(Ordering::Relaxed),
        next_calls,
        next_yields,
        park_calls,
        parked_hashes,
        trigger,
        hold_interrupt_observed,
        signal_observed,
    };
    let (std_included, val_included) = block2.counts(&std_hashes, &val_hashes);
    assert!(
        block2.iter_holds > DEFAULT_LATE_START_MILESTONE.max_consecutive_no_progress,
        "per-turn hold-cap test must exceed cumulative 512 holds across 20 turns: {block2:?}",
    );
    assert_eq!(
        block2.max_consecutive_no_progress, 32,
        "consecutive no-progress count must reset on every committed tx: {block2:?}",
    );
    if let Err(err) = check_late_start_block(
        "per_turn_hold_cap_double",
        ValidityDormancyMode::Resting,
        resting_count,
        &block2,
        &std_hashes,
        &val_hashes,
        std_included,
        val_included,
        DEFAULT_LATE_START_MILESTONE,
    ) {
        panic!("{err}");
    }
}

fn assert_warmup_populated(label: &str, block1: &BlockResult, expected_resting: usize) {
    assert!(block1.is_deposit_only(), "{label}: warmup block 1 must seal deposit-only");
    assert_eq!(
        block1.park_calls, expected_resting,
        "{label}: warmup block 1 must evaluate and park all {expected_resting} resting validity txs",
    );
    assert!(
        block1.observational_elapsed < WARMUP_EVAL_CUTOFF,
        "{label}: warmup block 1 elapsed ({:?}) reached WARMUP_EVAL_CUTOFF ({WARMUP_EVAL_CUTOFF:?}), \
         risking BudgetExhausted deferrals instead of resting/dormancy population",
        block1.observational_elapsed,
    );
}

/// Snapshot-phase finalization probe: requests finalization DURING snapshot construction
/// (`snapshot_holds == 512`) on a full high-tip resting backlog (`4k` debug / `40k` release).
///
/// Records what snapshot set-aside designs (`#6677`/`#6734`) do when `request_finalization()`
/// arrives mid-snapshot (whether snapshot filtering aborts early at 512 holds and whether standard
/// transactions still make it into the block or the block seals deposit-only), while verifying
/// `Resting` mode observes the finalization signal in whichever phase holds occur.
#[tokio::test]
async fn snapshot_phase_finalization_probe_records_behavior_under_full_resting_backlog() {
    let mut harness = FlowHarness::new_with_eval_cutoff(
        FULL_VALIDITY_COUNT,
        ValidityDormancyMode::Resting,
        WARMUP_EVAL_CUTOFF,
    );
    let high_tip_resting_count = FULL_VALIDITY_COUNT - 40;
    let mut resting_txs = Vec::with_capacity(high_tip_resting_count);
    for (addr, tx) in cached_resting_txs().iter().take(high_tip_resting_count) {
        harness.client.add_account(*addr, ExtendedAccount::new(0, U256::from(ONE_ETHER)));
        resting_txs.push(tx.clone());
    }
    harness.insert_all(resting_txs).await;
    let block1 = harness.build_next_block(None);
    assert_warmup_populated("snapshot_phase_finalization_probe", &block1, high_tip_resting_count);

    let mut std_hashes = B256Set::default();
    let mut val_hashes = B256Set::default();
    let mut block2_txs = Vec::with_capacity(80);
    for i in 0..40 {
        let s = seeded_signer(&harness.client, 36, i);
        let stx = standard_tx(&s, 0, 50 + (i as u128 % 10), Address::repeat_byte(0xEE), U256::ZERO);
        std_hashes.insert(*stx.hash());
        block2_txs.push(stx);

        let v = seeded_signer(&harness.client, 37, i);
        let vtx = valid_validity_tx(&v, 0, 50 + (i as u128 % 10));
        val_hashes.insert(*vtx.hash());
        block2_txs.push(vtx);
    }
    harness.insert_all(block2_txs).await;

    let snapshot_milestone = FinalizationMilestone {
        interrupt_during_snapshot_at: Some(MAX_CONSECUTIVE_NO_PROGRESS_WORK),
        ..DEFAULT_LATE_START_MILESTONE
    };
    let block2 = harness.build_next_block(Some(snapshot_milestone));
    let (std_included, val_included) = block2.counts(&std_hashes, &val_hashes);
    eprintln!(
        "[builder_snapshot_probe] resting={high_tip_resting_count} std={std_included} \
         val={val_included} deposit_only={} signal_observed={} hold_interrupt_observed={} \
         trigger={:?} snapshot_holds={} iter_holds={} next_calls={} next_yields={} \
         observational_elapsed_ms={:.3}",
        block2.is_deposit_only(),
        block2.signal_observed,
        block2.hold_interrupt_observed,
        block2.trigger,
        block2.snapshot_holds,
        block2.iter_holds,
        block2.next_calls,
        block2.next_yields,
        block2.observational_elapsed.as_secs_f64() * 1_000.0,
    );
    assert!(
        block2.trigger.is_some() && block2.signal_observed,
        "snapshot-phase finalization probe must trigger and observe finalization: {block2:?}",
    );
}
