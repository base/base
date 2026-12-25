//! Base payload builder implementation.
use std::{
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_consensus::{BlockHeader, Transaction, Typed2718, transaction::TxHashRef};
use alloy_primitives::{Address, B256, TxHash, U256, map::AddressMap};
use alloy_rpc_types_debug::ExecutionWitness;
use alloy_rpc_types_engine::PayloadId;
use base_common_chains::{BaseFeature, BaseUpgrade, BaseUpgradeExt, Upgrades};
use base_common_consensus::{DEPOSIT_TX_TYPE_ID, DepositReceiptExt, Predeploys};
use base_common_evm::{BaseTime, L1Block, MeteredGasEvmTypes, MeteredGasReport};
use base_common_flz::tx_estimated_size_fjord_bytes;
use base_common_rpc_types_engine::PayloadReady;
use base_execution_base_tx::IntrinsicGas;
use base_execution_evm::ClearStateHook;
use base_execution_lookahead::{
    DeadlineInspector, DeadlinePolicy, LookaheadAdmission, LookaheadBuildPath, LookaheadChannel,
    LookaheadMetrics, LookaheadProgress, LookaheadStopHandle, LookaheadTruncationCause,
};
use base_execution_txpool::{
    BasePooledTx, DormancyBuild, GuardMetrics, ParkableTransactionPool, PoolStore,
    PredicateContext, UnixMillis, ValidityClock, estimated_da_size::DataAvailabilitySized,
};
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};
use evm2::{
    evm::{AccountChanges, CacheDB, Db, DynDatabase},
    registry::HandlerError,
};
use parking_lot::Mutex;
use reth_basic_payload_builder::{
    BuildArguments, BuildOutcome, BuildOutcomeKind, MissingPayloadBehaviour, PayloadBuilder,
    PayloadConfig, is_better_payload,
};
use reth_chainspec::{ChainSpecProvider, EthChainSpec};
use reth_evm::{
    BlockExecutorFactory, BlockExecutorFor, BundleState, CommitChanges, ConfigureEvm, Database,
    Evm as _, EvmEnv, OnStateHook,
    database::StateProviderDatabase,
    execute::{
        BasicBlockBuilder, BlockBuilder, BlockBuilderOutcome, BlockExecutionError, BlockExecutor,
        BlockValidationError,
    },
    witness::ExecutionWitnessRecord,
};
use reth_execution_types::{BlockExecutionOutput, StateUpdate};
use reth_payload_builder_primitives::PayloadBuilderError;
use reth_payload_primitives::{BuildNextEnv, BuiltPayloadExecutedBlock};
use reth_payload_util::{NoopPayloadTransactions, PayloadTransactions};
use reth_primitives_traits::{
    HeaderTy, NodePrimitives, SealedHeader, SealedHeaderFor, SignedTransaction, TxTy, WithEncoded,
};
use reth_storage_api::{BlockReader, StateProvider, StateProviderFactory};
use reth_tasks::CancelOnDrop;
use reth_transaction_pool::{
    BestTransactionsAttributes, PoolTransaction, TransactionPool, ValidPoolTransaction,
};
use reth_trie_common::ExecutionWitnessMode;
use reth_trie_parallel::state_root_task::PayloadStateRootHandle;
use tokio::sync::broadcast;
use tracing::{debug, debug_span, info, instrument, trace, warn};

use crate::{
    Attributes, BasePayloadBuilderAttributes, BuilderMetrics, CoinbaseTipAffordability,
    InclusionTracker, LookaheadBuildHandle, LookaheadConsiderations, LookaheadCurrentSlot,
    LookaheadDropCap, LookaheadDropEviction, LookaheadFollower, LookaheadRuntime,
    LookaheadScoutError, LookaheadScoutOutput, LookaheadScoutResult, MeteringProvider,
    ParkableBestPayloadTransactions, ParkablePayloadTransactions, ParkedPredicateIndex,
    PayloadPrimitives, PredicateLoadTracker, PredicateReadRecorder, RejectionCacheMetrics,
    ResourceMeteringConfig, ScoutBlockBuilder, ScoutPublisher, ScoutRun, SlotRecordingTransactions,
    StateChangeEffects, StateView, ValidityEvaluationCounters, ValidityEvaluationOutcome,
    ValidityMetrics, ValidityPredicateEvaluation, config::BaseBuilderConfig,
    error::BasePayloadBuilderError, payload::BaseBuiltPayload,
};

macro_rules! emit_native_validity_event {
    ($ctx:expr, $event_type:expr, $tx_hash:expr, $attempt:expr, {
        $( $data_name:expr => $data_value:expr ),* $(,)?
    }) => {
        // `transaction_event!` builds the event only once a writer is available and its gate
        // is open, so no field is formatted for a disabled or inactive builder.
        if let Err(error) = transaction_event!(
            producer: TransactionEventProducer::BaseBuilder,
            event_type: $event_type,
            tx_hash: $tx_hash,
            block_number: $ctx.parent().number().saturating_add(1),
            payload_id: $ctx.payload_id().to_string(),
            id: {
                "validity_consideration_index" => $attempt,
            },
            data: {
                "builder_mode" => "native",
                "source_queue" => "txpool_best",
                "parent_hash" => format!("{:#x}", $ctx.parent().hash()),
                $( $data_name => $data_value ),*
            },
        ) {
            warn!(
                target: "payload_builder",
                error = %error,
                event_type = %$event_type,
                tx_hash = ?$tx_hash,
                "failed to enqueue native builder validity transaction event"
            );
        }
    };
}

/// Journals `BUILDER_REJECTED` for validity-gated candidates that an enforce-mode scout dropped.
///
/// Whether such a drop is permanent is known only once its run is settled, which can be after the
/// build has finished, so this keeps what the event needs from the build.
#[derive(Debug)]
pub struct LookaheadDropReporter<N: NodePrimitives> {
    /// Parent of the block being built.
    pub parent: Arc<SealedHeaderFor<N>>,
    /// Payload job that ran the scout.
    pub payload_id: PayloadId,
    /// Consideration indexes of the build's validity-gated candidates.
    pub considerations: LookaheadConsiderations,
}

impl<N: NodePrimitives> LookaheadDropReporter<N> {
    /// Returns the parent of the block being built.
    pub fn parent(&self) -> &SealedHeaderFor<N> {
        self.parent.as_ref()
    }

    /// Returns the id of the payload job that ran the scout.
    pub const fn payload_id(&self) -> PayloadId {
        self.payload_id
    }

    /// Journals the drop of `tx_hash` if it is validity-gated. `permanent` is whether it was evicted.
    pub fn report(&self, tx_hash: TxHash, permanent: bool) {
        let Some(consideration_index) = self.considerations.get(&tx_hash) else { return };
        emit_native_validity_event!(
            self,
            TransactionEventType::BuilderRejected,
            tx_hash,
            consideration_index,
            {
                "rejection_reason" => "execution_policy_dropped",
                "rejection_detail" => "transaction was dropped by the execution policy",
                "permanent" => permanent,
            }
        );
    }
}

/// Base payload builder
#[derive(Debug)]
pub struct BasePayloadBuilder<
    Pool,
    Client,
    Evm,
    Attrs = BasePayloadBuilderAttributes<TxTy<<Evm as ConfigureEvm>::Primitives>>,
> {
    /// The type responsible for creating the evm.
    pub evm_config: Evm,
    /// Transaction pool.
    pub pool: Pool,
    /// Node client.
    pub client: Client,
    /// Settings for the builder, e.g. DA settings.
    pub config: BaseBuilderConfig,
    /// Optional, non-blocking notifications for frozen sequencer payloads.
    pub payload_ready: Option<broadcast::Sender<PayloadReady>>,
    /// Marker for the payload attributes type.
    _pd: PhantomData<Attrs>,
}

impl<Pool, Client, Evm, Attrs> Clone for BasePayloadBuilder<Pool, Client, Evm, Attrs>
where
    Pool: Clone,
    Client: Clone,
    Evm: ConfigureEvm,
{
    fn clone(&self) -> Self {
        Self {
            evm_config: self.evm_config.clone(),
            pool: self.pool.clone(),
            client: self.client.clone(),
            config: self.config.clone(),
            payload_ready: self.payload_ready.clone(),
            _pd: PhantomData,
        }
    }
}

impl<Pool, Client, Evm, Attrs> BasePayloadBuilder<Pool, Client, Evm, Attrs> {
    /// `BasePayloadBuilder` constructor.
    ///
    /// Configures the builder with the default settings.
    pub fn new(pool: Pool, client: Client, evm_config: Evm) -> Self {
        Self::with_builder_config(pool, client, evm_config, Default::default())
    }

    /// Configures the builder with the given [`BaseBuilderConfig`].
    pub const fn with_builder_config(
        pool: Pool,
        client: Client,
        evm_config: Evm,
        config: BaseBuilderConfig,
    ) -> Self {
        Self { pool, client, evm_config, config, payload_ready: None, _pd: PhantomData }
    }

    /// Publishes a hint after a sequencer build returns a final, frozen payload.
    pub fn with_payload_ready(mut self, sender: Option<broadcast::Sender<PayloadReady>>) -> Self {
        self.payload_ready = sender;
        self
    }

    /// Tells the consensus layer that `payload_id`, built on `parent_hash`, is frozen.
    ///
    /// A missing or lagging consumer must never block payload production, so a hint nobody is
    /// subscribed to is counted and dropped.
    pub fn notify_payload_ready(&self, payload_id: PayloadId, parent_hash: B256) {
        let Some(sender) = &self.payload_ready else {
            return;
        };
        let delivered = sender.send(PayloadReady { payload_id, parent_hash }).is_ok();
        BuilderMetrics::record_payload_ready_hint(delivered);
    }
}

impl<Pool, Client, Evm, N, Attrs> BasePayloadBuilder<Pool, Client, Evm, Attrs>
where
    Pool: TransactionPool<Transaction: BasePooledTx<Consensus = N::SignedTx>> + Clone,
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec: Upgrades> + BlockReader,
    N: PayloadPrimitives,
    Evm: ConfigureEvm<
            Primitives = N,
            NextBlockEnvCtx: BuildNextEnv<Attrs, N::BlockHeader, Client::ChainSpec>,
        >,
    Attrs: Attributes<Transaction = TxTy<Evm::Primitives>>,
{
    /// Constructs a Base payload from the transactions sent via the
    /// Payload attributes by the sequencer. If the `no_tx_pool` argument is passed in
    /// the payload attributes, the transaction pool will be ignored and the only transactions
    /// included in the payload will be those sent through the attributes.
    ///
    /// Given build arguments including a Base client, transaction pool,
    /// and configuration, this function creates a transaction payload. Returns
    /// a result indicating success with the payload or an error in case of failure.
    #[instrument(
        skip_all,
        fields(payload_id = tracing::field::Empty, parent_num = tracing::field::Empty)
    )]
    fn build_payload<'a, Txs>(
        &self,
        args: BuildArguments<Attrs, BaseBuiltPayload<N>>,
        best: impl FnOnce(BestTransactionsAttributes, Option<&DormancyBuild>) -> Txs + Send + Sync + 'a,
        begin_dormancy: impl FnOnce(
            B256,
            u64,
            Option<&[StateUpdate]>,
            Duration,
        ) -> Option<DormancyBuild>
        + 'a,
    ) -> Result<BuildOutcome<BaseBuiltPayload<N>>, PayloadBuilderError>
    where
        Txs: ParkablePayloadTransactions<
            Pooled: PoolTransaction<Consensus = N::SignedTx> + BasePooledTx,
        >,
        <Evm::BlockExecutorFactory as BlockExecutorFactory>::EvmTypes: MeteredGasEvmTypes,
        for<'b> <Evm::BlockExecutorFactory as BlockExecutorFactory>::Executor<'b>: ClearStateHook,
    {
        let BuildArguments {
            mut cached_reads,
            execution_cache,
            state_root_handle,
            config,
            cancel,
            best_payload,
        } = args;

        let ctx = BasePayloadBuilderCtx {
            evm_config: self.evm_config.clone(),
            builder_config: self.config.clone(),
            chain_spec: self.client.chain_spec(),
            config,
            cancel,
            best_payload,
            build_role: Default::default(),
        };
        tracing::Span::current().record("payload_id", tracing::field::display(ctx.payload_id()));
        tracing::Span::current().record("parent_num", ctx.parent().number());

        let pool = self.pool.clone();
        let stale_nonce_pool = self.pool.clone();
        let builder = Builder::new(best)
            .with_permanent_eviction(move |hashes| {
                let _ = pool.remove_transactions(hashes);
            })
            // Pruned as mined: the nonce is already used, and an exact removal would park the
            // sender's later transactions behind a nonce gap.
            .with_nonce_too_low_eviction(move |hashes| {
                let _ = stale_nonce_pool.prune_transactions(hashes);
            })
            .with_dormancy(begin_dormancy);

        let state_provider = crate::BuilderStateProvider::new(
            self.client.state_by_block_hash(ctx.parent().hash())?,
            execution_cache.map(|cache| cache.cache().clone()),
            self.config.state_provider_metrics,
        );
        let state = StateProviderDatabase::new(state_provider.provider());
        // Execution decorators expose EVM reads; retain a full parent-state view for proofs.
        let proof_provider = self.client.state_by_block_hash(ctx.parent().hash())?;

        if ctx.attributes().no_tx_pool() {
            builder.build(state, proof_provider.as_ref(), state_root_handle, ctx)
        } else {
            // sequencer mode we can reuse cachedreads from previous runs
            builder.build(
                cached_reads.as_db_mut(state),
                proof_provider.as_ref(),
                state_root_handle,
                ctx,
            )
        }
        .map(|out| out.with_cached_reads(cached_reads))
    }

    /// Computes the witness for the payload.
    ///
    /// Stops early with [`BasePayloadBuilderError::Cancelled`] once `cancel` is cancelled. See
    /// [`Builder::witness`] for how `gas_cap` bounds the block's gas limit.
    pub fn payload_witness(
        &self,
        parent: SealedHeader<N::BlockHeader>,
        attributes: Attrs::RpcPayloadAttributes,
        cancel: CancelOnDrop,
        gas_cap: u64,
    ) -> Result<ExecutionWitness, PayloadBuilderError>
    where
        Attrs: Attributes,
    {
        let attributes =
            Attrs::try_new(parent.hash(), attributes, 3).map_err(PayloadBuilderError::other)?;

        let payload_id = attributes.payload_id(&parent.hash());
        let config = PayloadConfig::new(Arc::new(parent), attributes, payload_id);
        let ctx = BasePayloadBuilderCtx {
            evm_config: self.evm_config.clone(),
            builder_config: self.config.clone(),
            chain_spec: self.client.chain_spec(),
            config,
            cancel,
            best_payload: Default::default(),
            build_role: Default::default(),
        };

        let state_provider = self.client.state_by_block_hash(ctx.parent().hash())?;

        let builder = Builder::new(|_, _| NoopPayloadTransactions::<Pool::Transaction>::default());
        builder.witness(state_provider, &self.client, &ctx, gas_cap)
    }
}

/// Implementation of the [`PayloadBuilder`] trait for [`BasePayloadBuilder`].
fn apply_post_selection_evictions<Evm, ChainSpec, N, Attrs>(
    ctx: &BasePayloadBuilderCtx<Evm, ChainSpec, Attrs>,
    info: &mut ExecutionInfo,
    emit_rejection_cache_metrics: bool,
    evict_permanently_rejected: impl FnOnce(Vec<TxHash>),
    evict_nonce_too_low: impl FnOnce(Vec<TxHash>),
) where
    Evm: ConfigureEvm<
            Primitives = N,
            NextBlockEnvCtx: BuildNextEnv<Attrs, N::BlockHeader, ChainSpec>,
        >,
    ChainSpec: EthChainSpec + Upgrades,
    N: PayloadPrimitives,
    Attrs: Attributes<Transaction = N::SignedTx>,
{
    let mut evicted = std::mem::take(&mut info.unpayable_validity_txs);
    if !evicted.is_empty() {
        info!(
            target: "payload_builder",
            count = evicted.len(),
            "evicting validity transactions their sender cannot pay for",
        );
    }
    if !info.permanently_rejected_txs.is_empty() {
        let rejected = std::mem::take(&mut info.permanently_rejected_txs);
        let count = rejected.len();
        ctx.builder_config.rejection_cache.mark_rejected(&rejected);
        if emit_rejection_cache_metrics {
            RejectionCacheMetrics::insertions().increment(count as u64);
            RejectionCacheMetrics::size()
                .set(ctx.builder_config.rejection_cache.entry_count() as f64);
        }
        MeteringProvider::remove(ctx.builder_config.resource_metering.provider.as_ref(), &rejected);
        evicted.extend(rejected);
        info!(
            target: "payload_builder",
            count,
            "evicted permanently rejected transactions from pool",
        );
    }
    if !evicted.is_empty() {
        evict_permanently_rejected(evicted);
    }
    // Not cached: a reorg can lower the sender's nonce and make the transaction valid again.
    if !info.nonce_too_low_txs.is_empty() {
        let stale = std::mem::take(&mut info.nonce_too_low_txs);
        let count = stale.len();
        MeteringProvider::remove(ctx.builder_config.resource_metering.provider.as_ref(), &stale);
        evict_nonce_too_low(stale);
        debug!(
            target: "payload_builder",
            count,
            "evicted nonce too low transactions from pool",
        );
    }
}

/// Returns the closure that hands [`BlockBuilder::finish_with_state_root`] the parallel state-root
/// job's result, or nothing so that the root is computed synchronously.
fn state_root_from_job<R>(
    payload_id: PayloadId,
    state_root_handle: Option<PayloadStateRootHandle>,
) -> impl FnOnce(
    &BlockExecutionOutput<R>,
) -> Result<Option<(B256, reth_trie_common::updates::TrieUpdates)>, BlockExecutionError> {
    move |_| {
        Ok(state_root_handle.and_then(|mut task| match task.state_root() {
            Ok(outcome) => {
                debug!(
                    target: "payload_builder",
                    id = %payload_id,
                    state_root = ?outcome.state_root,
                    job = task.name(),
                    "received state root from state-root job"
                );
                Some((outcome.state_root, Arc::unwrap_or_clone(outcome.trie_updates)))
            }
            Err(error) => {
                warn!(
                    target: "payload_builder",
                    id = %payload_id,
                    error = %error,
                    "state-root job failed, falling back to synchronous state root"
                );
                None
            }
        }))
    }
}

fn finalize_payload<Evm, ChainSpec, N, Attrs>(
    ctx: &BasePayloadBuilderCtx<Evm, ChainSpec, Attrs>,
    outcome: BlockBuilderOutcome<N>,
    seal_dormancy: impl FnOnce(B256, &BundleState),
    info: ExecutionInfo,
    execution_duration: Duration,
    build_start: Instant,
) -> Result<BuildOutcomeKind<BaseBuiltPayload<N>>, PayloadBuilderError>
where
    Evm: ConfigureEvm<
            Primitives = N,
            NextBlockEnvCtx: BuildNextEnv<Attrs, N::BlockHeader, ChainSpec>,
        >,
    ChainSpec: EthChainSpec + Upgrades,
    N: PayloadPrimitives,
    Attrs: Attributes<Transaction = N::SignedTx>,
{
    let BlockBuilderOutcome {
        execution_result,
        execution_state,
        hashed_state,
        trie_updates,
        block,
        block_access_list,
    } = outcome;

    let sealed_block = Arc::new(block.sealed_block().clone());
    debug!(target: "payload_builder", id=%ctx.payload_id(), sealed_block_header = ?sealed_block.header(), "sealed built block");
    seal_dormancy(sealed_block.hash(), &execution_state);

    let execution_outcome =
        BlockExecutionOutput { state: execution_state, result: execution_result };

    // create the executed block data
    let executed: BuiltPayloadExecutedBlock<N> = BuiltPayloadExecutedBlock {
        recovered_block: Arc::new(block),
        execution_output: Arc::new(execution_outcome),
        hashed_state: Arc::new(hashed_state),
        trie_updates: Arc::new(trie_updates),
    };

    let no_tx_pool = ctx.attributes().no_tx_pool();

    let payload = BaseBuiltPayload::new(
        ctx.payload_id(),
        sealed_block,
        info.total_fees,
        Some(executed),
        block_access_list.map(|bal| alloy_rlp::encode(bal).into()),
    );
    // `no_tx_pool` builds replay consensus input; the payload-builder cutover also sends one
    // to the unselected builder for every block. Only the builder that composed the block
    // records its inclusion.
    if !no_tx_pool && ctx.build_role.emits_inclusion() {
        BuilderMetrics::record_inclusion(&info.inclusion);
        BuilderMetrics::record_native_build(execution_duration, build_start.elapsed());
    }

    if no_tx_pool || ctx.is_one_shot_building_active() {
        // if `no_tx_pool` is set only transactions from the payload attributes will be included
        // in the payload. In other words, the payload is deterministic and we can
        // freeze it once we've successfully built it.
        // Denim-active sequencer builds are one-shot, so this payload is also final.
        Ok(BuildOutcomeKind::Freeze(payload))
    } else {
        Ok(BuildOutcomeKind::Better { payload })
    }
}

impl<Pool, Client, Evm, N, Attrs> BasePayloadBuilder<Pool, Client, Evm, Attrs>
where
    N: PayloadPrimitives + 'static,
    Client: StateProviderFactory
        + ChainSpecProvider<ChainSpec: Upgrades>
        + BlockReader
        + Clone
        + 'static,
    Pool: ParkableTransactionPool<Transaction: BasePooledTx<Consensus = N::SignedTx>> + 'static,
    Evm: ConfigureEvm<
            Primitives = N,
            NextBlockEnvCtx: BuildNextEnv<Attrs, N::BlockHeader, Client::ChainSpec>,
            BlockExecutorFactory: BlockExecutorFactory<EvmTypes: MeteredGasEvmTypes>,
        > + 'static,
    for<'b> <Evm::BlockExecutorFactory as BlockExecutorFactory>::Executor<'b>: ClearStateHook,
    Attrs: Attributes<Transaction = N::SignedTx> + 'static,
{
    fn try_build_lookahead(
        &self,
        args: BuildArguments<Attrs, BaseBuiltPayload<N>>,
        runtime: Arc<LookaheadRuntime>,
        admission: LookaheadAdmission,
    ) -> Result<BuildOutcome<BaseBuiltPayload<N>>, PayloadBuilderError> {
        let build_start = Instant::now();
        let lookahead_config = *runtime.config();
        let (feed, rx) = LookaheadChannel::bounded(lookahead_config.queue_capacity);
        let progress = Arc::new(LookaheadProgress::new());
        let (stop_handle, stop_token) = LookaheadStopHandle::new();
        let scout_cancel = CancelOnDrop::default();
        let scout_cancel_for_thread = scout_cancel.clone();
        let slot = LookaheadCurrentSlot::<Pool::Transaction>::default();
        let considerations = LookaheadConsiderations::default();
        let scout_considerations = considerations.clone();
        let mut run = ScoutRun::new(Arc::clone(&runtime), admission);
        if lookahead_config.mode.is_enforce() {
            let eviction_pool = self.pool.clone();
            let reporter = LookaheadDropReporter::<N> {
                parent: Arc::clone(&args.config.parent_header),
                payload_id: args.config.payload_id(),
                considerations: considerations.clone(),
            };
            run = run.with_drop_eviction(LookaheadDropEviction::new(
                self.config.rejection_cache.clone(),
                Arc::clone(&self.config.resource_metering.provider),
                move |hashes| {
                    let _ = eviction_pool.remove_transactions(hashes);
                },
                move |tx_hash, evicted| reporter.report(tx_hash, evicted),
            ));
        }
        let run = Arc::new(run);
        let worker_run = Arc::clone(&run);
        let scout_run = Arc::clone(&run);
        let mut publisher =
            ScoutPublisher::new(Arc::clone(&run), feed.clone(), Arc::clone(&progress));

        let scout_ctx = BasePayloadBuilderCtx {
            evm_config: self.evm_config.clone(),
            builder_config: self.config.clone(),
            chain_spec: self.client.chain_spec(),
            config: args.config.clone(),
            cancel: scout_cancel_for_thread,
            best_payload: None,
            build_role: BuildRole::Scout,
        };
        let scout_pool = self.pool.clone();
        let scout_client = self.client.clone();
        let scout_exec_cache = args.execution_cache.as_ref().map(|cache| cache.cache().clone());
        let scout_state_provider_metrics = self.config.state_provider_metrics;
        let scout_progress = Arc::clone(&progress);
        let scout_runtime = Arc::clone(&runtime);
        let scout_slot = Arc::clone(&slot);
        let stop_token_for_check = stop_token.clone();
        let scout_config = lookahead_config;
        let drop_cap = Arc::new(LookaheadDropCap::new(stop_token.clone()));

        let scout = move || {
            let scout_start = Instant::now();
            let run_scout = || -> LookaheadScoutResult {
                let state_provider = crate::BuilderStateProvider::new_prewarm(
                    scout_client
                        .state_by_block_hash(scout_ctx.parent().hash())
                        .map_err(|err| LookaheadScoutError::Setup(err.to_string()))?,
                    scout_exec_cache,
                    scout_state_provider_metrics,
                );
                let inspector = DeadlineInspector::new(scout_config.deadline_check_interval_steps)
                    .with_stop_signal(stop_token_for_check.as_flag());
                let inner_builder = scout_ctx
                    .block_builder(StateProviderDatabase::new(state_provider.provider()))
                    .map_err(|err| LookaheadScoutError::Setup(err.to_string()))?;
                let policy = DeadlinePolicy::from_config(&scout_config);
                // Keep initial totals at (0, 0): `enable_feed` activates after sequencer
                // transactions, matching the follower's pool-only gas parity check.
                let mut scout_builder = ScoutBlockBuilder::new(
                    inner_builder,
                    policy,
                    vec![Arc::new(LookaheadMetrics)],
                    Some((feed, stop_token)),
                    scout_progress,
                    &scout_config,
                    Arc::clone(&scout_slot),
                )
                .with_inspector(inspector)
                .with_drop_cap(Arc::clone(&drop_cap))
                .with_run(scout_run);
                // System calls and deposits feed dormancy and the parent-vs-current account
                // deltas, as in the direct build.
                let pre_block_changes = PreBlockChanges::default();
                let recorder = pre_block_changes.clone();
                scout_builder.set_state_hook(move |update| recorder.record(&update));
                if let Err(err) = scout_builder.apply_pre_execution_changes() {
                    if stop_token_for_check.is_stopped() || scout_ctx.cancel.is_cancelled() {
                        return Ok(LookaheadScoutOutput::cancelled(scout_start.elapsed()));
                    }
                    return Err(LookaheadScoutError::Execution(err.to_string()));
                }
                let mut scout_info = match scout_ctx
                    .execute_sequencer_transactions(&mut scout_builder)
                {
                    Ok(info) => info,
                    Err(err) => {
                        if stop_token_for_check.is_stopped() || scout_ctx.cancel.is_cancelled() {
                            return Ok(LookaheadScoutOutput::cancelled(scout_start.elapsed()));
                        }
                        return Err(LookaheadScoutError::Execution(err.to_string()));
                    }
                };
                let pre_block_changes = pre_block_changes.finish();
                scout_builder.executor_mut().clear_state_hook();
                scout_info.account_deltas.record_state_updates(&pre_block_changes);
                // A stopped scout must not take the index away from the next build.
                if stop_token_for_check.is_stopped() {
                    return Ok(LookaheadScoutOutput::cancelled(scout_start.elapsed()));
                }
                let mut dormancy = if scout_ctx.is_one_shot_building_active() {
                    scout_runtime.begin_dormancy(|| {
                        scout_runtime.guard_dormancy(|| {
                            scout_pool.begin_dormancy_build(
                                scout_ctx.parent().hash(),
                                scout_ctx.parent().number().saturating_add(1),
                                Some(pre_block_changes.as_slice()),
                                scout_ctx.builder_config.predicate_eval_hard_cutoff,
                            )
                        })
                    })
                } else {
                    None
                };
                let raw_best = ParkableBestPayloadTransactions::new(
                    scout_pool.best_transactions_with_attributes_and_parking(
                        scout_ctx.best_transaction_attributes(scout_builder.evm_env()),
                        dormancy.as_deref(),
                    ),
                );
                let best_txs = SlotRecordingTransactions::new(raw_best, scout_slot)
                    .with_considerations(scout_considerations)
                    .with_drop_cap(drop_cap);
                scout_builder.enable_feed();
                let cancelled = match scout_ctx.execute_best_transactions(
                    &mut scout_info,
                    &mut scout_builder,
                    best_txs,
                    dormancy.as_deref_mut(),
                ) {
                    Ok(cancelled) => cancelled.is_some(),
                    Err(err) => {
                        if stop_token_for_check.is_stopped() || scout_ctx.cancel.is_cancelled() {
                            true
                        } else {
                            return Err(LookaheadScoutError::Execution(err.to_string()));
                        }
                    }
                };
                let summary = scout_builder.summary();
                let scout_duration = scout_start.elapsed();
                // Published before the scout's state is dropped, so the follower need not wait.
                publisher.publish(Ok(LookaheadScoutOutput {
                    would_drops: summary.would_drops,
                    accepted_count: summary.accepted_count,
                    cumulative_gas_used: summary.cumulative_gas_used,
                    cumulative_da_bytes: summary.cumulative_da_bytes,
                    stopped_at_drop_cap: summary.stopped_at_drop_cap,
                    permanently_rejected_txs: scout_info.permanently_rejected_txs,
                    unpayable_validity_txs: scout_info.unpayable_validity_txs,
                    nonce_too_low_txs: scout_info.nonce_too_low_txs,
                    dormancy,
                    cancelled,
                    scout_duration,
                }));
                drop(scout_builder);
                Ok(LookaheadScoutOutput::cancelled(scout_duration))
            };
            let result = run_scout();
            // Publishes errors and early stops. A completed scout has already published.
            publisher.publish(result);
        };
        let worker = match runtime.try_spawn(move || worker_run.supervise(scout)) {
            Ok(worker) => {
                runtime.record_build_path(LookaheadBuildPath::Lookahead);
                worker
            }
            Err(_) => {
                runtime.cancel_probe(admission);
                runtime.record_build_path(LookaheadBuildPath::NoWorker);
                LookaheadMetrics.record_truncated(LookaheadTruncationCause::StuckCap);
                return self.build_no_pool_payload(args);
            }
        };

        let stuck_timeout = lookahead_config.stuck_timeout();
        let eviction_runtime = Arc::clone(&runtime);
        let mut handle = LookaheadBuildHandle::new(
            worker,
            run,
            stop_handle,
            scout_cancel,
            Arc::clone(&progress),
            stuck_timeout,
            build_start,
        );

        let BuildArguments {
            mut cached_reads,
            execution_cache,
            mut state_root_handle,
            config,
            cancel,
            best_payload,
        } = args;
        let ctx = BasePayloadBuilderCtx {
            evm_config: self.evm_config.clone(),
            // The scout already metered every accepted transaction. Metering them again would
            // repeat the work and count each decision twice. The provider stays because evictions
            // on this thread remove their entries from it.
            builder_config: BaseBuilderConfig {
                resource_metering: ResourceMeteringConfig {
                    enabled: false,
                    ..self.config.resource_metering.clone()
                },
                ..self.config.clone()
            },
            chain_spec: self.client.chain_spec(),
            config,
            cancel,
            best_payload,
            build_role: BuildRole::Follower,
        };
        tracing::Span::current().record("payload_id", tracing::field::display(ctx.payload_id()));
        tracing::Span::current().record("parent_num", ctx.parent().number());

        let state_provider = crate::BuilderStateProvider::new(
            self.client.state_by_block_hash(ctx.parent().hash())?,
            execution_cache.map(|cache| cache.cache().clone()),
            self.config.state_provider_metrics,
        );
        let state = StateProviderDatabase::new(state_provider.provider());
        // Execution decorators expose EVM reads; retain a full parent-state view for proofs.
        let proof_provider = self.client.state_by_block_hash(ctx.parent().hash())?;

        let mut builder = ctx.block_builder(cached_reads.as_db_mut(state))?;
        if let Some(task) = state_root_handle.as_mut() {
            let mut hook = task.take_state_hook();
            builder.set_state_hook(move |update| hook.on_state(update));
        }
        builder.apply_pre_execution_changes().map_err(|err| {
            warn!(target: "payload_builder", %err, "failed to apply pre-execution changes");
            PayloadBuilderError::Internal(err.into())
        })?;
        let mut info = ctx.execute_sequencer_transactions(&mut builder)?;
        let pre_pool_gas = info.cumulative_gas_used;
        let mut follower = LookaheadFollower::new(rx, progress, &ctx.cancel, stuck_timeout)
            .with_considerations(considerations);
        let cancelled =
            ctx.execute_best_transactions(&mut info, &mut builder, &mut follower, None)?;
        let pool_gas = info.cumulative_gas_used.saturating_sub(pre_pool_gas);
        let gas_divergence = follower.check_gas_parity(pool_gas);
        let stitched = handle.finish_and_stitch(follower.stats(), gas_divergence, &ctx.cancel);
        info.unpayable_validity_txs = stitched.unpayable_validity_txs;
        info.permanently_rejected_txs = stitched.permanently_rejected_txs;
        info.nonce_too_low_txs = stitched.nonce_too_low_txs;
        let dormancy = stitched.dormancy;
        let pool = self.pool.clone();
        let stale_nonce_pool = self.pool.clone();
        apply_post_selection_evictions(
            &ctx,
            &mut info,
            !stitched.strict_prefix,
            |hashes| {
                let count = hashes.len();
                eviction_runtime.enqueue_eviction("remove", count, move || {
                    let _ = pool.remove_transactions(hashes);
                });
            },
            |hashes| {
                let count = hashes.len();
                eviction_runtime.enqueue_eviction("prune", count, move || {
                    let _ = stale_nonce_pool.prune_transactions(hashes);
                });
            },
        );
        if cancelled.is_some() {
            drop(builder);
            return Ok(BuildOutcomeKind::Cancelled.with_cached_reads(cached_reads));
        }
        if !ctx.is_one_shot_building_active() && !ctx.is_better_payload(info.total_fees) {
            drop(builder);
            return Ok(
                BuildOutcomeKind::Aborted { fees: info.total_fees }.with_cached_reads(cached_reads)
            );
        }
        let execution_duration = build_start.elapsed();
        let block_num = ctx.parent().number().saturating_add(1);
        let state_root = state_root_from_job(ctx.payload_id(), state_root_handle);
        let block_outcome = debug_span!("finish_payload", block_num)
            .in_scope(|| builder.finish_with_state_root(proof_provider.as_ref(), state_root))?;
        let outcome = finalize_payload(
            &ctx,
            block_outcome,
            |block_hash, written| {
                if let Some(dormancy) = dormancy {
                    dormancy.seal(block_hash, written);
                }
            },
            info,
            execution_duration,
            build_start,
        )?;
        Ok(outcome.with_cached_reads(cached_reads))
    }

    fn build_direct_payload(
        &self,
        args: BuildArguments<Attrs, BaseBuiltPayload<N>>,
    ) -> Result<BuildOutcome<BaseBuiltPayload<N>>, PayloadBuilderError> {
        self.build_payload(
            args,
            |attrs, dormancy| {
                // The pool snapshots every store here, so mid-build arrivals wait
                // for the next block.
                ParkableBestPayloadTransactions::new(
                    self.pool.best_transactions_with_attributes_and_parking(attrs, dormancy),
                )
            },
            |parent, block_number, pre_selection, cutoff| {
                let begin =
                    || self.pool.begin_dormancy_build(parent, block_number, pre_selection, cutoff);
                let Some(runtime) = &self.config.lookahead else { return begin() };
                runtime.begin_dormancy(begin)
            },
        )
    }

    fn build_no_pool_payload(
        &self,
        args: BuildArguments<Attrs, BaseBuiltPayload<N>>,
    ) -> Result<BuildOutcome<BaseBuiltPayload<N>>, PayloadBuilderError> {
        self.build_payload(
            args,
            |_, _| {
                NoopPayloadTransactions::<Arc<ValidPoolTransaction<Pool::Transaction>>>::default()
            },
            |_, _, _, _| None,
        )
    }
}

impl<Pool, Client, Evm, N, Attrs> PayloadBuilder for BasePayloadBuilder<Pool, Client, Evm, Attrs>
where
    N: PayloadPrimitives + 'static,
    Client: StateProviderFactory
        + ChainSpecProvider<ChainSpec: Upgrades>
        + BlockReader
        + Clone
        + 'static,
    Pool: ParkableTransactionPool<Transaction: BasePooledTx<Consensus = N::SignedTx>> + 'static,
    Evm: ConfigureEvm<
            Primitives = N,
            NextBlockEnvCtx: BuildNextEnv<Attrs, N::BlockHeader, Client::ChainSpec>,
            BlockExecutorFactory: BlockExecutorFactory<EvmTypes: MeteredGasEvmTypes>,
        > + 'static,
    for<'b> <Evm::BlockExecutorFactory as BlockExecutorFactory>::Executor<'b>: ClearStateHook,
    Attrs: Attributes<Transaction = N::SignedTx> + 'static,
{
    type Attributes = Attrs;
    type BuiltPayload = BaseBuiltPayload<N>;

    fn try_build(
        &self,
        args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> Result<BuildOutcome<Self::BuiltPayload>, PayloadBuilderError> {
        let no_tx_pool = args.config.attributes.no_tx_pool();
        let outcome = if !no_tx_pool && let Some(runtime) = self.config.lookahead.clone() {
            let decision = runtime.decide_path();
            match decision.path {
                LookaheadBuildPath::Direct => {
                    runtime.record_build_path(LookaheadBuildPath::Direct);
                    self.build_direct_payload(args)?
                }
                LookaheadBuildPath::BreakerOpen => {
                    runtime.record_build_path(LookaheadBuildPath::BreakerOpen);
                    self.build_direct_payload(args)?
                }
                LookaheadBuildPath::NoWorker => {
                    runtime.record_build_path(LookaheadBuildPath::NoWorker);
                    LookaheadMetrics.record_truncated(LookaheadTruncationCause::StuckCap);
                    self.build_no_pool_payload(args)?
                }
                LookaheadBuildPath::Lookahead => {
                    self.try_build_lookahead(args, runtime, decision.admission)?
                }
            }
        } else {
            self.build_direct_payload(args)?
        };
        if !no_tx_pool && let BuildOutcome::Freeze(payload) = &outcome {
            // The payload is fully assembled, including its state root. Reth may still be
            // installing this result into the job; on_missing_payload awaits that same build.
            self.notify_payload_ready(payload.id(), payload.block().parent_hash());
        }
        Ok(outcome)
    }

    fn on_missing_payload(
        &self,
        _args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> MissingPayloadBehaviour<Self::BuiltPayload> {
        // we want to await the job that's already in progress because that should be returned as
        // is, there's no benefit in racing another job
        MissingPayloadBehaviour::AwaitInProgress
    }

    // NOTE: this should only be used for testing purposes because this doesn't have access to L1
    // system txs, hence on_missing_payload we return [MissingPayloadBehaviour::AwaitInProgress].
    fn build_empty_payload(
        &self,
        config: PayloadConfig<Self::Attributes, N::BlockHeader>,
    ) -> Result<Self::BuiltPayload, PayloadBuilderError> {
        let args = BuildArguments {
            config,
            cached_reads: Default::default(),
            execution_cache: None,
            state_root_handle: None,
            cancel: Default::default(),
            best_payload: None,
        };
        self.build_payload(
            args,
            |_, _| {
                NoopPayloadTransactions::<Arc<ValidPoolTransaction<Pool::Transaction>>>::default()
            },
            |_, _, _, _| None,
        )?
        .into_payload()
        .ok_or_else(|| PayloadBuilderError::MissingPayload)
    }
}

/// Creates the candidate iterator from fee attributes and optional dormancy index ownership.
pub type BestTransactionsFactory<'a, Txs> =
    dyn FnOnce(BestTransactionsAttributes, Option<&DormancyBuild>) -> Txs + 'a;

/// Starts a build against the validity pool's dormancy index from the parent's hash, the number of
/// the block being built, the writes made before selection and the build's validity time budget;
/// see [`ParkableTransactionPool::begin_dormancy_build`].
pub type BeginDormancyFn<'a> =
    dyn FnOnce(B256, u64, Option<&[StateUpdate]>, Duration) -> Option<DormancyBuild> + 'a;

/// The type that builds the payload.
///
/// Payload building for Base is composed of several steps.
/// The first steps are mandatory and defined by the protocol.
///
/// 1. first all System calls are applied.
/// 2. After canyon the forced deployed `create2deployer` must be loaded
/// 3. all sequencer transactions are executed (part of the payload attributes)
///
/// Depending on whether the node acts as a sequencer and is allowed to include additional
/// transactions (`no_tx_pool == false`):
/// 4. include additional transactions
///
/// And finally
/// 5. build the block: compute all roots (txs, state)
#[derive(derive_more::Debug)]
pub struct Builder<'a, Txs> {
    /// Yields the best transaction to include if transactions from the mempool are allowed.
    #[debug(skip)]
    best: Box<BestTransactionsFactory<'a, Txs>>,
    /// Removes mempool transactions the build found it should not retry: those that exceeded a
    /// per-transaction resource limit, and validity transactions their sender cannot pay for.
    #[debug(skip)]
    evict_permanently_rejected: Box<dyn FnOnce(Vec<TxHash>) + 'a>,
    /// Removes standard protocol-nonce mempool transactions whose nonce is below the sender's
    /// nonce.
    #[debug(skip)]
    evict_nonce_too_low: Box<dyn FnOnce(Vec<TxHash>) + 'a>,
    /// Starts the build against the validity pool's dormancy index; used from Denim on.
    #[debug(skip)]
    begin_dormancy: Box<BeginDormancyFn<'a>>,
}

impl<'a, Txs> Builder<'a, Txs> {
    /// Creates a new [`Builder`].
    pub fn new(
        best: impl FnOnce(BestTransactionsAttributes, Option<&DormancyBuild>) -> Txs + Send + Sync + 'a,
    ) -> Self {
        Self {
            best: Box::new(best),
            evict_permanently_rejected: Box::new(|_| {}),
            evict_nonce_too_low: Box::new(|_| {}),
            begin_dormancy: Box::new(|_, _, _, _| None),
        }
    }

    /// Sets the callback used to remove mempool transactions the build found it should not retry.
    pub fn with_permanent_eviction(mut self, evict: impl FnOnce(Vec<TxHash>) + 'a) -> Self {
        self.evict_permanently_rejected = Box::new(evict);
        self
    }

    /// Sets the callback used to remove standard protocol-nonce mempool transactions whose nonce
    /// is below the sender's nonce.
    pub fn with_nonce_too_low_eviction(mut self, evict: impl FnOnce(Vec<TxHash>) + 'a) -> Self {
        self.evict_nonce_too_low = Box::new(evict);
        self
    }

    /// Sets the callback that starts the build against the validity pool's dormancy index.
    pub fn with_dormancy(
        mut self,
        begin: impl FnOnce(B256, u64, Option<&[StateUpdate]>, Duration) -> Option<DormancyBuild> + 'a,
    ) -> Self {
        self.begin_dormancy = Box::new(begin);
        self
    }
}

impl<Txs> Builder<'_, Txs> {
    /// Builds the payload on top of the state.
    pub fn build<Evm, ChainSpec, N, Attrs>(
        self,
        db: impl Database,
        state_provider: &dyn StateProvider,
        mut state_root_handle: Option<PayloadStateRootHandle>,
        ctx: BasePayloadBuilderCtx<Evm, ChainSpec, Attrs>,
    ) -> Result<BuildOutcomeKind<BaseBuiltPayload<N>>, PayloadBuilderError>
    where
        Evm: ConfigureEvm<
                Primitives = N,
                NextBlockEnvCtx: BuildNextEnv<Attrs, N::BlockHeader, ChainSpec>,
                BlockExecutorFactory: BlockExecutorFactory<EvmTypes: MeteredGasEvmTypes>,
            >,
        for<'b> <Evm::BlockExecutorFactory as BlockExecutorFactory>::Executor<'b>: ClearStateHook,
        ChainSpec: EthChainSpec + Upgrades,
        N: PayloadPrimitives,
        Txs: ParkablePayloadTransactions<
            Pooled: PoolTransaction<Consensus = N::SignedTx> + BasePooledTx,
        >,
        Attrs: Attributes<Transaction = N::SignedTx>,
    {
        let Self { best, evict_permanently_rejected, evict_nonce_too_low, begin_dormancy } = self;
        let build_start = Instant::now();
        debug!(target: "payload_builder", id=%ctx.payload_id(), parent_header = ?ctx.parent().hash(), parent_number = ctx.parent().number(), "building new payload");

        let mut builder = ctx.block_builder(db)?;

        // Pre-block changes (system calls and deposits) feed dormancy (from Denim on) and track
        // parent-vs-current account deltas for pool eviction decisions.
        let pre_block_changes = (!ctx.attributes().no_tx_pool()).then(PreBlockChanges::default);
        let mut state_root_hook = state_root_handle.as_mut().map(|task| task.take_state_hook());
        let has_state_root_hook = state_root_hook.is_some();
        if has_state_root_hook || pre_block_changes.is_some() {
            let pre_block_changes = pre_block_changes.clone();
            builder.set_state_hook(move |update| {
                if let Some(pre_block_changes) = &pre_block_changes {
                    pre_block_changes.record(&update);
                }
                if let Some(hook) = state_root_hook.as_mut() {
                    hook.on_state(update);
                }
            });
        }

        // 1. apply pre-execution changes
        builder.apply_pre_execution_changes().map_err(|err| {
            warn!(target: "payload_builder", %err, "failed to apply pre-execution changes");
            PayloadBuilderError::Internal(err.into())
        })?;

        // 2. execute sequencer transactions
        let mut info = ctx.execute_sequencer_transactions(&mut builder)?;

        // 3. if mem pool transactions are requested we execute them
        let mut dormancy = None;
        if !ctx.attributes().no_tx_pool() {
            let pre_block_changes = pre_block_changes.map(|changes| changes.finish());
            if !has_state_root_hook {
                builder.executor_mut().clear_state_hook();
            }
            if let Some(updates) = pre_block_changes.as_deref() {
                info.account_deltas.record_state_updates(updates);
            }
            // Parked transactions stay dormant in the pool across blocks, from Denim on, when the
            // no other build owns the index. The pre-block changes hold the system calls and
            // deposits applied on top of the parent state.
            if ctx.is_one_shot_building_active() {
                dormancy = begin_dormancy(
                    ctx.parent().hash(),
                    ctx.parent().number().saturating_add(1),
                    pre_block_changes.as_deref(),
                    ctx.builder_config.predicate_eval_hard_cutoff,
                );
            }
            let best_txs =
                best(ctx.best_transaction_attributes(builder.evm_env()), dormancy.as_ref());
            let cancelled = ctx.execute_best_transactions(
                &mut info,
                &mut builder,
                best_txs,
                dormancy.as_mut(),
            )?;
            apply_post_selection_evictions(
                &ctx,
                &mut info,
                ctx.build_role.emits_selection(),
                evict_permanently_rejected,
                evict_nonce_too_low,
            );
            if cancelled.is_some() {
                return Ok(BuildOutcomeKind::Cancelled);
            }

            // check if the new payload is even more valuable
            if !ctx.is_one_shot_building_active() && !ctx.is_better_payload(info.total_fees) {
                // can skip building the block
                return Ok(BuildOutcomeKind::Aborted { fees: info.total_fees });
            }
        }
        let execution_duration = build_start.elapsed();
        let block_num = ctx.parent().number().saturating_add(1);
        // Finishing drops the executor and its state hook, which closes the update stream so the
        // parallel state-root task can finish before its root is requested.
        let state_root = state_root_from_job(ctx.payload_id(), state_root_handle);
        let outcome = debug_span!("finish_payload", block_num)
            .in_scope(|| builder.finish_with_state_root(state_provider, state_root))?;
        finalize_payload(
            &ctx,
            outcome,
            |block_hash, written| {
                if let Some(dormancy) = dormancy {
                    dormancy.seal(block_hash, written);
                }
            },
            info,
            execution_duration,
            build_start,
        )
    }

    /// Builds the payload and returns its [`ExecutionWitness`] based on the state after execution.
    ///
    /// Callers choose the block's gas limit and timestamp through the payload attributes, so the
    /// work is bounded before execution: blocks above the parent's gas limit, `gas_cap` (zero
    /// meaning uncapped) and the gas limit of the node's own block at that height are rejected,
    /// and so are timestamps before deposit gas accounting, which is what makes forced deposits
    /// count against the block gas limit.
    pub fn witness<Evm, ChainSpec, N, Attrs>(
        self,
        state_provider: impl StateProvider,
        header_provider: impl reth_storage_api::HeaderProvider,
        ctx: &BasePayloadBuilderCtx<Evm, ChainSpec, Attrs>,
        gas_cap: u64,
    ) -> Result<ExecutionWitness, PayloadBuilderError>
    where
        Evm: ConfigureEvm<
                Primitives = N,
                NextBlockEnvCtx: BuildNextEnv<Attrs, N::BlockHeader, ChainSpec>,
            >,
        ChainSpec: EthChainSpec + Upgrades,
        N: PayloadPrimitives,
        Txs: PayloadTransactions<Transaction: PoolTransaction<Consensus = N::SignedTx>>,
        Attrs: Attributes<Transaction = N::SignedTx>,
    {
        if ctx.cancel.is_cancelled() {
            return Err(PayloadBuilderError::other(BasePayloadBuilderError::Cancelled));
        }

        let timestamp = ctx.attributes().timestamp();
        if !ctx
            .chain_spec
            .is_feature_active_at_timestamp(BaseFeature::DepositGasAccounting, timestamp)
        {
            return Err(PayloadBuilderError::other(
                BasePayloadBuilderError::DepositGasNotAccounted(timestamp),
            ));
        }
        let mut db = CacheDB::new(Db::new(StateProviderDatabase::new(
            (&state_provider).into_evm_state_provider(),
        )));
        let block_number = ctx.parent().number().saturating_add(1);
        let output = {
            let mut builder = ctx.block_builder(&mut db)?;
            let gas_limit = builder.evm_env().block_env().gas_limit.saturating_to::<u64>();
            let gas_cap =
                if gas_cap == 0 { u64::MAX } else { gas_cap.max(ctx.parent().gas_limit()) };
            if gas_limit > gas_cap
                && header_provider
                    .header_by_number(block_number)?
                    .is_none_or(|header| header.gas_limit() < gas_limit)
            {
                return Err(PayloadBuilderError::other(
                    BasePayloadBuilderError::GasLimitExceedsCap { gas_limit, gas_cap },
                ));
            }
            builder.apply_pre_execution_changes()?;
            ctx.execute_sequencer_transactions(&mut builder)?;
            builder.into_executor().finish()?
        };

        if ctx.cancel.is_cancelled() {
            return Err(PayloadBuilderError::other(BasePayloadBuilderError::Cancelled));
        }

        let codes = ExecutionWitnessRecord::commit_execution(&mut db, &output.state);
        if ctx.chain_spec.is_feature_active_at_timestamp(
            BaseFeature::L2ToL1MessageRoot,
            ctx.attributes().timestamp(),
        ) {
            // force load `L2ToL1MessagePasser.sol` so l2 withdrawals root can be computed even if
            // no l2 withdrawals in block
            DynDatabase::get_account(&mut db, &Predeploys::L2_TO_L1_MESSAGE_PASSER)
                .map_err(PayloadBuilderError::other)?;
        }

        let witness =
            ExecutionWitnessRecord::new(&db).with_canonical_codes(codes).into_execution_witness(
                &state_provider,
                &header_provider,
                block_number,
                ExecutionWitnessMode::default(),
            )?;
        Ok(witness)
    }
}

/// State updates a build commits before its selection loop starts: the pre-execution system calls
/// and the sequencer transactions.
///
/// Clones share one recording. Updates are recorded until [`Self::finish`] takes them.
#[derive(Debug, Clone)]
pub struct PreBlockChanges {
    recording: Arc<AtomicBool>,
    updates: Arc<Mutex<Option<Vec<StateUpdate>>>>,
}

impl Default for PreBlockChanges {
    fn default() -> Self {
        Self {
            recording: Arc::new(AtomicBool::new(true)),
            updates: Arc::new(Mutex::new(Some(Vec::new()))),
        }
    }
}

impl PreBlockChanges {
    /// Records `update` unless recording has finished.
    pub fn record(&self, update: &StateUpdate) {
        if !self.recording.load(Ordering::Relaxed) {
            return;
        }
        if let Some(updates) = self.updates.lock().as_mut() {
            updates.push(update.clone());
        }
    }

    /// Stops recording and returns the recorded updates.
    pub fn finish(&self) -> Vec<StateUpdate> {
        self.recording.store(false, Ordering::Relaxed);
        self.updates.lock().take().unwrap_or_default()
    }
}

/// Parent-state and current-state summary for an account modified during a block build.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockAccountDelta {
    /// Account balance at the parent block before any transaction in this block ran.
    pub parent_balance: U256,
    /// Account balance after the latest committed change in this block.
    pub current_balance: U256,
    /// Account nonce at the parent block before any transaction in this block ran.
    pub parent_nonce: u64,
}

/// Net parent-to-current account deltas accumulated over a block build's committed changes.
#[derive(Debug, Clone, Default)]
pub struct BlockAccountDeltas(AddressMap<BlockAccountDelta>);

impl BlockAccountDeltas {
    /// Records a slice of committed [`StateUpdate`]s into these deltas.
    pub fn record_state_updates(&mut self, updates: &[StateUpdate]) {
        for account in updates.iter().flat_map(|update| &update.accounts) {
            let current_balance = account.current.as_ref().map_or(U256::ZERO, |info| info.balance);
            self.0
                .entry(account.address)
                .and_modify(|delta| delta.current_balance = current_balance)
                .or_insert_with(|| BlockAccountDelta {
                    parent_balance: account
                        .original
                        .as_ref()
                        .map_or(U256::ZERO, |info| info.balance),
                    current_balance,
                    parent_nonce: account.original.as_ref().map_or(0, |info| info.nonce),
                });
        }
    }

    /// Records one committed transaction's [`AccountChanges`] into these deltas.
    pub fn record_account_changes<'a>(
        &mut self,
        changes: impl IntoIterator<Item = AccountChanges<'a>>,
    ) {
        for account in changes {
            let current_balance = account.current.map_or(U256::ZERO, |info| info.balance);
            self.0
                .entry(account.address)
                .and_modify(|delta| delta.current_balance = current_balance)
                .or_insert_with(|| BlockAccountDelta {
                    parent_balance: account.original.map_or(U256::ZERO, |info| info.balance),
                    current_balance,
                    parent_nonce: account.original.map_or(0, |info| info.nonce),
                });
        }
    }

    /// Returns the recorded delta for `address`, if any commit in this block touched it.
    pub fn get(&self, address: &Address) -> Option<&BlockAccountDelta> {
        self.0.get(address)
    }
}

/// This acts as the container for executed transactions and its byproducts (receipts, gas used)
#[derive(Default, Debug)]
pub struct ExecutionInfo {
    /// All gas used so far
    pub cumulative_gas_used: u64,
    /// Estimated DA size of the non-deposit transactions included so far. Deposits are exempt,
    /// as in the block executor's DA footprint.
    pub cumulative_da_bytes_used: u64,
    /// Uncompressed (EIP-2718 encoded) bytes of the transactions included so far.
    pub cumulative_uncompressed_bytes: u64,
    /// Tracks fees from executed mempool transactions
    pub total_fees: U256,
    /// Inclusion and fee revenue from executed mempool transactions.
    pub inclusion: InclusionTracker,
    /// Cumulative resource-metering units for the current payload, aligned with the snapped schedule.
    pub resource_metering_usage: Vec<u128>,
    /// Transaction hashes that exceeded a per-transaction resource limit and should be
    /// permanently removed from the pool and recorded in the shared rejection cache.
    pub permanently_rejected_txs: Vec<TxHash>,
    /// Self-paid validity transactions their sender cannot pay for, for example after an L1 fee
    /// rise or a balance drop. They are removed from the pool so later builds do not retry them,
    /// but are not cached as rejected: once funded, the sender can resubmit.
    pub unpayable_validity_txs: Vec<TxHash>,
    /// Standard protocol-nonce transactions whose nonce the parent state already used. They are
    /// removed from the pool but not cached, since a reorg can make them valid again.
    ///
    /// Validity and 2D-nonce transactions are skipped but never listed. A validity transaction
    /// can be the pool's only link to the sender's later standard transactions, which pruning it
    /// would leave queued; its block-number expiry removes it instead.
    pub nonce_too_low_txs: Vec<TxHash>,
    /// Net parent-to-current account deltas for commits applied so far in this block.
    pub account_deltas: BlockAccountDeltas,
}

impl ExecutionInfo {
    /// Create a new instance with allocated slots.
    pub fn new() -> Self {
        Self {
            cumulative_gas_used: 0,
            cumulative_da_bytes_used: 0,
            cumulative_uncompressed_bytes: 0,
            total_fees: U256::ZERO,
            inclusion: InclusionTracker::default(),
            resource_metering_usage: Vec::new(),
            permanently_rejected_txs: Vec::new(),
            unpayable_validity_txs: Vec::new(),
            nonce_too_low_txs: Vec::new(),
            account_deltas: BlockAccountDeltas::default(),
        }
    }

    /// Records a self-paid validity transaction its sender cannot pay for, so the build removes
    /// it from the pool, when the shortfall also holds before this block: `deltas`, this
    /// block's changes so far, did not lower the sender's balance. A sender drawn down earlier in
    /// this block, by its own transaction, one it sponsors, or its delegated code, may be short
    /// only here if this block never lands, so its transaction is not recorded. Returns whether
    /// it was recorded, which is the rejection's `permanent` flag.
    pub fn record_unpayable_validity_tx(
        &mut self,
        tx_hash: TxHash,
        sender: Address,
        deltas: Option<&BlockAccountDeltas>,
    ) -> bool {
        let holds_at_parent = deltas.is_some_and(|deltas| {
            deltas.get(&sender).is_none_or(|delta| delta.current_balance >= delta.parent_balance)
        });
        if holds_at_parent {
            self.unpayable_validity_txs.push(tx_hash);
        }
        holds_at_parent
    }

    /// Records a nonce-too-low transaction so the build removes it from the pool, when the parent
    /// state already used its nonce: `deltas`, this block's changes so far, either did not
    /// touch the sender or started from a parent nonce above `nonce`. An earlier transaction in
    /// this block, such as an EIP-7702 authorization, can raise the sender's nonce in a block
    /// that never lands, so its transaction is not recorded. Returns whether it was recorded.
    pub fn record_nonce_too_low_tx(
        &mut self,
        tx_hash: TxHash,
        sender: Address,
        nonce: u64,
        deltas: Option<&BlockAccountDeltas>,
    ) -> bool {
        let used_at_parent = deltas.is_some_and(|deltas| {
            deltas.get(&sender).is_none_or(|delta| delta.parent_nonce > nonce)
        });
        if used_at_parent {
            self.nonce_too_low_txs.push(tx_hash);
        }
        used_at_parent
    }

    /// Returns true if the transaction would exceed the block limits:
    /// - block gas limit: ensures the transaction still fits into the block. `tx_reserved_gas` is
    ///   the gas reserved against the block budget: `gas_limit` for ordinary transactions, and
    ///   `gas_limit + payer_auth` for Base transactions, since payer authentication is metered on
    ///   top of the declared gas limit (see `IntrinsicGas::payer_auth_cost_of`).
    /// - tx DA limit: if configured, ensures the tx does not exceed the maximum allowed DA limit
    ///   per tx.
    /// - block DA limit: if configured, ensures the transaction's DA size does not exceed the
    ///   maximum allowed DA limit per block.
    pub fn is_tx_over_limits(
        &self,
        tx_da_size: u64,
        block_gas_limit: u64,
        tx_data_limit: Option<u64>,
        block_data_limit: Option<u64>,
        tx_reserved_gas: u64,
        da_footprint_gas_scalar: Option<u16>,
    ) -> bool {
        if tx_data_limit.is_some_and(|da_limit| tx_da_size > da_limit) {
            return true;
        }

        let total_da_bytes_used = self.cumulative_da_bytes_used.saturating_add(tx_da_size);

        if block_data_limit.is_some_and(|da_limit| total_da_bytes_used > da_limit) {
            return true;
        }

        // Post Jovian: the tx DA footprint must be less than the block gas limit
        if let Some(da_footprint_gas_scalar) = da_footprint_gas_scalar {
            let tx_da_footprint =
                total_da_bytes_used.saturating_mul(da_footprint_gas_scalar as u64);
            if tx_da_footprint > block_gas_limit {
                return true;
            }
        }

        self.cumulative_gas_used.saturating_add(tx_reserved_gas) > block_gas_limit
    }

    /// Returns true if adding a transaction of `tx_uncompressed_size` EIP-2718 encoded bytes
    /// would push the block past `block_uncompressed_limit`, when one is configured.
    pub fn is_tx_over_uncompressed_limit(
        &self,
        tx_uncompressed_size: u64,
        block_uncompressed_limit: Option<u64>,
    ) -> bool {
        block_uncompressed_limit.is_some_and(|limit| {
            self.cumulative_uncompressed_bytes.saturating_add(tx_uncompressed_size) > limit
        })
    }
}

/// Selects which build-loop telemetry and transaction events a payload builder emits.
///
/// Split execution runs a scout thread for candidate selection and a follower thread for
/// inclusion, so each role emits only its half of the telemetry.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuildRole {
    /// Single-threaded build that emits both selection and inclusion telemetry.
    #[default]
    Direct,
    /// Selection pass that emits selection metrics and rejection/expiration events only.
    Scout,
    /// Commit pass that emits inclusion metrics and accepted events only.
    Follower,
}

impl BuildRole {
    /// Returns `true` when this role emits selection metrics, rejections, and expirations.
    pub const fn emits_selection(self) -> bool {
        matches!(self, Self::Direct | Self::Scout)
    }

    /// Returns `true` when this role emits inclusion metrics and accepted events.
    pub const fn emits_inclusion(self) -> bool {
        matches!(self, Self::Direct | Self::Follower)
    }

    /// Returns a stable lowercase label for logs and metrics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Scout => "scout",
            Self::Follower => "follower",
        }
    }
}

/// Container type that holds all necessities to build a new payload.
#[derive(derive_more::Debug)]
pub struct BasePayloadBuilderCtx<
    Evm: ConfigureEvm,
    ChainSpec,
    Attrs = BasePayloadBuilderAttributes<TxTy<<Evm as ConfigureEvm>::Primitives>>,
> {
    /// The type that knows how to perform system calls and configure the evm.
    pub evm_config: Evm,
    /// Additional config for the builder/sequencer, e.g. DA and gas limit
    pub builder_config: BaseBuilderConfig,
    /// The chainspec
    pub chain_spec: Arc<ChainSpec>,
    /// How to build the payload.
    pub config: PayloadConfig<Attrs, HeaderTy<Evm::Primitives>>,
    /// Marker to check whether the job has been cancelled.
    pub cancel: CancelOnDrop,
    /// The currently best payload.
    pub best_payload: Option<BaseBuiltPayload<Evm::Primitives>>,
    /// Controls which build-loop metrics and transaction events this build emits.
    pub build_role: BuildRole,
}

impl<Evm, ChainSpec, Attrs> BasePayloadBuilderCtx<Evm, ChainSpec, Attrs>
where
    Evm: ConfigureEvm<
            Primitives: PayloadPrimitives,
            NextBlockEnvCtx: BuildNextEnv<Attrs, HeaderTy<Evm::Primitives>, ChainSpec>,
        >,
    ChainSpec: EthChainSpec + Upgrades,
    Attrs: Attributes<Transaction = TxTy<Evm::Primitives>>,
{
    /// Returns the parent block the payload will be build on.
    pub fn parent(&self) -> &SealedHeaderFor<Evm::Primitives> {
        self.config.parent_header.as_ref()
    }

    /// Returns the builder attributes.
    pub const fn attributes(&self) -> &Attrs {
        &self.config.attributes
    }

    /// Returns whether this payload uses one-shot building rather than fee-based replacement.
    pub fn is_one_shot_building_active(&self) -> bool {
        self.chain_spec.is_feature_active_at_timestamp(
            BaseFeature::OneShotPayloadBuilding,
            self.attributes().timestamp(),
        )
    }

    /// Returns the current fee settings for transactions from the mempool
    pub fn best_transaction_attributes(&self, evm_env: &impl EvmEnv) -> BestTransactionsAttributes {
        BestTransactionsAttributes::new(
            evm_env.block_base_fee(),
            Some(evm_env.block_blob_base_fee()),
        )
    }

    /// Returns the unique id for this payload job.
    pub const fn payload_id(&self) -> PayloadId {
        self.config.payload_id()
    }

    /// Returns true if the fees are higher than the previous payload.
    pub fn is_better_payload(&self, total_fees: U256) -> bool {
        is_better_payload(self.best_payload.as_ref(), total_fees)
    }

    /// Prepares a [`BlockBuilder`] for the next block, reading parent state from `db`.
    pub fn block_builder<'a, DB: Database + 'a>(
        &'a self,
        db: DB,
    ) -> Result<
        impl BlockBuilder<Primitives = Evm::Primitives, Executor = BlockExecutorFor<'a, Evm>> + 'a,
        PayloadBuilderError,
    > {
        let attributes = Evm::NextBlockEnvCtx::build_next_env(
            self.attributes(),
            self.parent(),
            self.chain_spec.as_ref(),
        )
        .map_err(PayloadBuilderError::other)?;
        let evm_env = self
            .evm_config
            .next_evm_env(self.parent(), &attributes)
            .map_err(PayloadBuilderError::other)?;
        let evm = self.evm_config.evm_with_env(db, evm_env.clone());
        let execution_ctx = self
            .evm_config
            .context_for_next_block(self.parent(), attributes)
            .map_err(PayloadBuilderError::other)?;
        Ok(BasicBlockBuilder::new(
            self.evm_config.block_executor_factory(),
            self.evm_config.block_assembler(),
            evm,
            evm_env,
            self.parent(),
            execution_ctx,
        ))
    }

    /// Closes the iterator's current candidate.
    ///
    /// Replay-ID entries are independent, so they are skipped rather than
    /// invalidating the sender's nonce lane.
    fn skip_current<B>(best_txs: &mut B, sender: Address, nonce: u64, replay_independent: bool)
    where
        B: ParkablePayloadTransactions,
    {
        if replay_independent {
            best_txs.mark_current_skipped();
        } else {
            best_txs.mark_invalid(sender, nonce);
        }
    }

    /// Journals `BUILDER_REJECTED` for a validity-gated candidate that passed its predicates but
    /// was skipped for another reason. With no `BUILDER_CONSIDERED`, this is the only builder
    /// event such a candidate gets.
    fn emit_validity_rejection(
        &self,
        tx_hash: TxHash,
        consideration_index: u64,
        reason: &'static str,
        detail: &'static str,
        permanent: bool,
    ) {
        if !self.build_role.emits_selection() {
            return;
        }
        emit_native_validity_event!(
            self,
            TransactionEventType::BuilderRejected,
            tx_hash,
            consideration_index,
            {
                "rejection_reason" => reason,
                "rejection_detail" => detail,
                "permanent" => permanent,
            }
        );
    }

    /// Executes all sequencer transactions that are included in the payload attributes.
    ///
    /// When `no_tx_pool` is set the attribute-supplied transaction list is the consensus input
    /// for the payload (derived from L1 batches by `base-consensus`), not a list of optional
    /// pre-include candidates. In that mode an `InvalidTx` from any sequencer transaction must
    /// be propagated as a fatal error so the EL rejects the payload, matching the strictness of
    /// the proof executor. Silently skipping the offending transaction would diverge the EL
    /// safe-head from the proof-derived state and break Holocene's deposit-only fallback (the
    /// EL would freeze a skip-and-continue block while the proof path produces a deposit-only
    /// replacement root).
    ///
    /// When `no_tx_pool` is `false` the builder is composing a new block from mempool plus
    /// attribute pre-includes; pre-includes there may legitimately be skipped on `InvalidTx`,
    /// so the historical skip-and-continue behavior is preserved.
    #[instrument(
        skip_all,
        fields(phase = "sequencer_txs", block_number = tracing::field::Empty)
    )]
    pub fn execute_sequencer_transactions(
        &self,
        builder: &mut impl BlockBuilder<Primitives = Evm::Primitives>,
    ) -> Result<ExecutionInfo, PayloadBuilderError> {
        tracing::Span::current().record("block_number", self.parent().number().saturating_add(1));
        let mut info = ExecutionInfo::new();
        let no_tx_pool = self.attributes().no_tx_pool();
        let resource_metering = &self.builder_config.resource_metering;

        for sequencer_tx in self.attributes().sequencer_transactions() {
            // A sequencer's block should never contain blob transactions.
            if sequencer_tx.value().is_eip4844() {
                return Err(PayloadBuilderError::other(
                    BasePayloadBuilderError::BlobTransactionRejected,
                ));
            }

            let tx_uncompressed_size = sequencer_tx.encoded_bytes().len() as u64;
            // Deposits are exempt from the DA footprint, as in the block executor.
            let tx_da_size = if sequencer_tx.value().is_type(DEPOSIT_TX_TYPE_ID) {
                0
            } else {
                tx_estimated_size_fjord_bytes(sequencer_tx.encoded_bytes())
            };

            // Convert the transaction to a [RecoveredTx]. This is
            // purely for the purposes of utilizing the `evm_config.tx_env`` function.
            // Deposit transactions do not have signatures, so if the tx is a deposit, this
            // will just pull in its `from` address.
            let sequencer_tx = sequencer_tx.value().try_clone_into_recovered().map_err(|_| {
                PayloadBuilderError::other(BasePayloadBuilderError::TransactionEcRecoverFailed)
            })?;

            let mut pending_resource_usage = None;
            let tx_hash = *sequencer_tx.tx_hash();
            let gas_output = match builder.execute_transaction_with_commit_condition(
                sequencer_tx.clone(),
                |result, changes| {
                    pending_resource_usage = resource_metering.unthrottled_usage(
                        &tx_hash,
                        result.tx_gas_used(),
                        changes.account_changes(),
                    );
                    CommitChanges::Yes
                },
            ) {
                Ok(Some(gas_output)) => gas_output,
                // Resource metering always returns [`CommitChanges::Yes`]. This arm
                // is the BlockBuilder commit-condition contract, not a metering skip.
                // Under `no_tx_pool` the attribute list is consensus input, so a
                // refused commit is fatal — same as `InvalidTx` in that mode.
                Ok(None) if !no_tx_pool => {
                    warn!(
                        target: "payload_builder",
                        tx_hash = %tx_hash,
                        "sequencer transaction commit was refused"
                    );
                    continue;
                }
                Ok(None) => {
                    return Err(PayloadBuilderError::other(
                        BasePayloadBuilderError::SequencerTransactionCommitRefused,
                    ));
                }
                Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                    error,
                    ..
                })) if !no_tx_pool => {
                    trace!(target: "payload_builder", %error, ?sequencer_tx, "Error in sequencer transaction, skipping.");
                    continue;
                }
                Err(err) => {
                    return Err(PayloadBuilderError::EvmExecutionError(Box::new(err)));
                }
            };

            info.cumulative_gas_used += gas_output.tx_gas_used();
            // Sequencer transactions cannot be skipped, so they count toward the DA and
            // uncompressed block sizes even when they alone exceed the limits.
            info.cumulative_da_bytes_used += tx_da_size;
            info.cumulative_uncompressed_bytes += tx_uncompressed_size;
            if let Some(usage) = pending_resource_usage {
                resource_metering.apply_accounted_usage(
                    &tx_hash,
                    &usage,
                    &mut info.resource_metering_usage,
                );
            }
        }
        Ok(info)
    }

    /// Executes the given best transactions and updates the execution info.
    ///
    /// Transaction-scope resource-throttling excludes are recorded on
    /// [`ExecutionInfo::permanently_rejected_txs`] for the payload job to remove from the
    /// pool and insert into [`crate::config::BaseBuilderConfig::rejection_cache`] after this scan.
    /// Later jobs sharing that cache skip the hash even if the pool has it again.
    /// Nonce-too-low standard protocol-nonce transactions whose nonce the parent state already
    /// used are recorded on [`ExecutionInfo::nonce_too_low_txs`] for the payload job to remove.
    /// Nonce-lane descendants are skipped for this scan via `mark_invalid`.
    /// Block-scope excludes only skip the current iterator.
    ///
    /// A build that owns the validity pool's `dormancy` index wakes dormant transactions after
    /// each commit and hands it the transactions still parked on a predicate when selection
    /// stops.
    ///
    /// Returns `Ok(Some(()))` if the job was cancelled.
    #[instrument(skip_all, fields(phase = "mempool_txs"))]
    pub fn execute_best_transactions(
        &self,
        info: &mut ExecutionInfo,
        builder: &mut impl BlockBuilder<
            Primitives = Evm::Primitives,
            Executor: BlockExecutor<Evm: reth_evm::Evm<EvmTypes: MeteredGasEvmTypes>>,
        >,
        mut best_txs: impl ParkablePayloadTransactions<
            Pooled: PoolTransaction<Consensus = TxTy<Evm::Primitives>> + BasePooledTx,
        >,
        dormancy: Option<&mut DormancyBuild>,
    ) -> Result<Option<()>, PayloadBuilderError> {
        let block_env = builder.evm_env().block_env();
        let gas_limit = block_env.gas_limit.saturating_to::<u64>();
        // If a gas limit is configured, use that limit as target if it's smaller, otherwise use
        // the block's actual gas limit.
        let block_gas_limit = self
            .builder_config
            .gas_limit_config
            .gas_limit()
            .map_or(gas_limit, |cfg| cfg.min(gas_limit));
        let block_da_limit = self.builder_config.da_config.max_da_block_size();
        let tx_da_limit = self.builder_config.da_config.max_da_tx_size();
        let block_uncompressed_limit = self.builder_config.max_uncompressed_block_size;
        let base_fee = builder.evm_env().block_base_fee();
        let block_number = block_env.number.try_into().expect("block number must fit in u64");
        let predicate_context = PredicateContext { block_number };
        let owns_dormancy = dormancy.is_some();
        let mut predicate_index =
            ParkedPredicateIndex::new(self.builder_config.predicate_bucket_ordered_threshold);
        let mut predicate_loads = PredicateLoadTracker::default();
        let mut evaluation_counters = ValidityEvaluationCounters::default();
        // The one budget for this build's validity work. A build that owns the dormancy index
        // continues the clock its build-start wakes were charged to. The iterator shares it: it
        // charges the validity transactions it pulls from the pool, and once the clock is spent
        // it offers none and wakes none, at no cost per transaction left in the pool.
        let validity_clock = dormancy.as_ref().map_or_else(
            || {
                // The follower replays scout-accepted transactions without a second cutoff clock.
                let cutoff = if matches!(self.build_role, BuildRole::Follower) {
                    Duration::MAX
                } else {
                    self.builder_config.predicate_eval_hard_cutoff
                };
                ValidityClock::new(cutoff)
            },
            |dormancy| dormancy.clock(),
        );
        best_txs.set_validity_clock(validity_clock.clone());
        let mut predicate_bucket_wakeups = 0;
        let mut validity_consideration_index = 0_u64;
        let pre_pool_gas = info.cumulative_gas_used;
        let mut validity_candidates_evaluated = 0_u64;
        let mut validity_candidates_deferred = 0_u64;
        let mut predicate_eval_cutoff_hit = false;

        let block_timestamp = self.attributes().timestamp();
        let upgrade = BaseUpgrade::from_timestamp(&*self.chain_spec, block_timestamp);
        let mut block_deltas = std::mem::take(&mut info.account_deltas);
        let coinbase_tip_affordability = CoinbaseTipAffordability::load(
            builder.evm_mut().state_db_mut(),
            upgrade,
            u128::from(base_fee),
        );
        // Only deposits write the `L1Block` predeploy, so the scalar holds for the whole scan.
        let da_footprint_gas_scalar = self
            .chain_spec
            .is_feature_active_at_timestamp(BaseFeature::DaFootprint, block_timestamp)
            .then(|| {
                let packed = builder
                    .evm_mut()
                    .state_db_mut()
                    .get_storage(&Predeploys::L1_BLOCK_INFO, &L1Block::OPERATOR_FEE_SCALARS_SLOT)
                    .map_err(PayloadBuilderError::other)?
                    .to_be_bytes::<32>();
                Ok::<_, PayloadBuilderError>(u16::from_be_bytes([
                    packed[L1Block::DA_FOOTPRINT_GAS_SCALAR_OFFSET],
                    packed[L1Block::DA_FOOTPRINT_GAS_SCALAR_OFFSET + 1],
                ]))
            })
            .transpose()?;
        let can_finalize_early = self.is_one_shot_building_active();
        let emits_selection = self.build_role.emits_selection();
        let emits_inclusion = self.build_role.emits_inclusion();
        let is_scout = self.build_role == BuildRole::Scout;
        let resource_metering = &self.builder_config.resource_metering;
        let mut resource_throttled = 0u64;
        // Only deposits write the `BaseTime` predeploy, so the millisecond part left in state by
        // the sequencer transactions is this block's for every pool candidate, as in execution. A
        // failed read falls back to the start of the header second, which can only let the
        // manifest precheck pass a transaction that execution then rejects.
        let timestamp_millis_part = builder
            .evm_mut()
            .state_db_mut()
            .get_storage(&Predeploys::BASE_TIME, &BaseTime::TIMESTAMP_MILLIS_PART_SLOT)
            .map(BaseTime::decode_timestamp_millis_part)
            .unwrap_or_else(|error| {
                warn!(
                    target: "payload_builder",
                    error = %error,
                    "failed to load BaseTime millisecond part for the manifest precheck"
                );
                0
            });
        let block_timestamp_ms = UnixMillis::from_millis(
            block_timestamp.wrapping_mul(1_000).wrapping_add(u64::from(timestamp_millis_part)),
        );
        // Set when the job is cancelled mid-scan. The loop breaks instead of returning so the
        // per-build validity metrics below are still recorded for scans cut short.
        let mut cancelled = false;
        loop {
            // Read before the pull, as the iterator does: the candidate whose pull spends the
            // clock is still evaluated.
            let validity_open = !validity_clock.is_spent();
            let Some(pooled) = best_txs.next(()) else { break };
            let tx = &pooled.transaction;
            if self.cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            if can_finalize_early && self.cancel.is_finalization_requested() {
                break;
            }

            let tx_hash = *tx.hash();
            let replay_independent = tx.is_base_tx_nonce_free();
            let has_validity_predicates = !tx.validity_conditions().is_empty();
            if self.builder_config.rejection_cache.is_rejected(&tx_hash) {
                if emits_selection {
                    RejectionCacheMetrics::hits().increment(1);
                    RejectionCacheMetrics::size()
                        .set(self.builder_config.rejection_cache.entry_count() as f64);
                }
                trace!(
                    target: "payload_builder",
                    tx_hash = %tx_hash,
                    "skipping previously rejected transaction"
                );
                Self::skip_current(&mut best_txs, tx.sender(), tx.nonce(), replay_independent);
                continue;
            }

            let coinbase_tip = tx.coinbase_tip();
            let has_coinbase_tip = coinbase_tip.is_some();
            // Every validity candidate ends parked or with a decision event, so there is no
            // separate `BUILDER_CONSIDERED`.
            if has_validity_predicates {
                validity_consideration_index += 1;
                match best_txs.consideration_index() {
                    Some(index) => validity_consideration_index = index,
                    None => best_txs.set_consideration_index(validity_consideration_index),
                }
            }

            // Reached only for an iterator that ignores the clock.
            if has_validity_predicates && !validity_open {
                if emits_selection {
                    evaluation_counters.increment(ValidityEvaluationOutcome::BudgetExhausted, 1);
                }
                validity_candidates_deferred += 1;
                predicate_eval_cutoff_hit = true;
                trace!(
                    target: "payload_builder",
                    tx_hash = ?tx_hash,
                    "deferring validity-gated transaction: predicate evaluation budget exhausted"
                );
                best_txs.park_current();
                continue;
            }

            if has_validity_predicates {
                validity_candidates_evaluated += 1;
                let evaluation_start = Instant::now();
                let evaluation = {
                    let mut recorder = PredicateReadRecorder::new(
                        builder.evm_mut().state_db_mut(),
                        &mut predicate_loads,
                    );
                    ValidityPredicateEvaluation::evaluate(
                        tx.validity_conditions(),
                        &mut recorder,
                        &predicate_context,
                    )
                };
                validity_clock.charge(evaluation_start.elapsed());
                match evaluation {
                    Ok(ValidityPredicateEvaluation::Matched) => {
                        if emits_selection {
                            evaluation_counters.increment(ValidityEvaluationOutcome::Matched, 1);
                        }
                    }
                    Ok(ValidityPredicateEvaluation::Unsatisfied { expired: true, .. }) => {
                        if emits_selection {
                            evaluation_counters.increment(ValidityEvaluationOutcome::Expired, 1);
                            emit_native_validity_event!(
                                self,
                                TransactionEventType::BuilderExpired,
                                tx_hash,
                                validity_consideration_index,
                                {
                                    "expire_reason" => "validity_predicate_expired",
                                    "expire_detail" => "a validity predicate can no longer be satisfied at or after the current block",
                                }
                            );
                        }
                        trace!(
                            target: "payload_builder",
                            tx_hash = ?tx_hash,
                            "skipping transaction with expired validity predicate"
                        );
                        Self::skip_current(
                            &mut best_txs,
                            tx.sender(),
                            tx.nonce(),
                            replay_independent,
                        );
                        continue;
                    }
                    Ok(ValidityPredicateEvaluation::Unsatisfied {
                        blocker,
                        predicate,
                        expired: false,
                    }) => {
                        if emits_selection {
                            evaluation_counters
                                .increment(ValidityEvaluationOutcome::NotSatisfied, 1);
                        }
                        // Parking is the most frequent validity decision and rarely precedes an
                        // inclusion, so it is counted above and not journaled.
                        trace!(
                            target: "payload_builder",
                            tx_hash = ?tx_hash,
                            ?blocker,
                            "parking transaction with unsatisfied validity predicate"
                        );
                        let park_start = Instant::now();
                        best_txs.park_current();
                        predicate_index.park(tx_hash, pooled, predicate);
                        validity_clock.charge(park_start.elapsed());
                        continue;
                    }
                    Err(error) => {
                        if emits_selection {
                            evaluation_counters.increment(ValidityEvaluationOutcome::ReadError, 1);
                            emit_native_validity_event!(
                                self,
                                TransactionEventType::BuilderRejected,
                                tx_hash,
                                validity_consideration_index,
                                {
                                    "rejection_reason" => "validity_predicate_read_failed",
                                    "rejection_detail" => "failed to read state required by a validity predicate",
                                    "permanent" => false,
                                }
                            );
                        }
                        warn!(
                            target: "payload_builder",
                            tx_hash = ?tx_hash,
                            error = ?error,
                            "failed to read validity predicate state"
                        );
                        Self::skip_current(
                            &mut best_txs,
                            tx.sender(),
                            tx.nonce(),
                            replay_independent,
                        );
                        continue;
                    }
                }
            }

            if self.builder_config.manifest_precheck_enabled
                && let Some(manifest) = tx.watch_manifest()
                && let Err(stale) = manifest.revalidate(
                    &mut StateView(builder.evm_mut().state_db_mut()),
                    block_timestamp_ms,
                )
            {
                trace!(
                    target: "payload_builder",
                    tx_hash = ?tx.hash(),
                    cause = stale.cause(),
                    "skipping Base transaction with a stale admission manifest"
                );
                if emits_selection {
                    GuardMetrics::record_builder_precheck_drop(&stale);
                }
                if has_validity_predicates {
                    self.emit_validity_rejection(
                        tx_hash,
                        validity_consideration_index,
                        "manifest_precheck_stale",
                        stale.cause(),
                        false,
                    );
                }
                Self::skip_current(&mut best_txs, tx.sender(), tx.nonce(), replay_independent);
                continue;
            }

            let tx_da_size = tx.estimated_da_size();
            let tx_uncompressed_size = tx.encoded_length() as u64;

            // Base transactions meter payer authentication gas on top of the declared gas limit, so
            // it must be reserved against the block gas budget in addition to `gas_limit` (`0` for
            // non-Base / self-pay); see `IntrinsicGas::payer_auth_cost_of`.
            let tx_payer_auth = tx.as_base_tx().map_or(0, IntrinsicGas::payer_auth_cost_of);
            // Only a self-paid shortfall is evicted: the sender is then the party that is short.
            // A sponsor can be drained by other senders' transactions earlier in this block and
            // topped up before the next one, so those are only skipped.
            let evict_if_unpayable = has_validity_predicates
                && tx.as_base_tx().is_none_or(|signed| signed.tx().payer.is_none());

            if coinbase_tip_affordability.unaffordable(
                tx,
                tx_payer_auth,
                builder.evm_mut().state_db_mut(),
            ) {
                trace!(
                    target: "payload_builder",
                    tx_hash = ?tx.hash(),
                    "skipping transaction unable to pay gas plus declared coinbase tip"
                );
                // Admission does not require the tip, and the pool holds a transaction whose
                // sender covers the prepay but not the tip until it funds the tip, so only a
                // prepay shortfall is evicted.
                let evict = evict_if_unpayable
                    && coinbase_tip_affordability.unaffordable_prepay(
                        tx,
                        tx_payer_auth,
                        builder.evm_mut().state_db_mut(),
                    )
                    && info.record_unpayable_validity_tx(tx_hash, tx.sender(), Some(&block_deltas));
                if has_validity_predicates {
                    self.emit_validity_rejection(
                        tx_hash,
                        validity_consideration_index,
                        "unaffordable_coinbase_tip",
                        "sender and gas payer cannot cover worst-case gas plus the declared coinbase tip",
                        evict,
                    );
                }
                Self::skip_current(&mut best_txs, tx.sender(), tx.nonce(), replay_independent);
                continue;
            }

            let (simulated, admission) =
                resource_metering.check_simulated_usage(&tx_hash, &info.resource_metering_usage);
            if admission.should_exclude() {
                resource_throttled += 1;
                // Transaction-scope excludes cannot fit any block and are collected for
                // permanent pool eviction after this scan. Block-scope excludes only skip
                // the current iterator.
                if admission.is_permanent() {
                    info.permanently_rejected_txs.push(tx_hash);
                }
                trace!(
                    target: "payload_builder",
                    tx_hash = %tx_hash,
                    "skipping transaction excluded by simulated resource metering"
                );
                if has_validity_predicates {
                    self.emit_validity_rejection(
                        tx_hash,
                        validity_consideration_index,
                        "resource_metering_excluded",
                        "simulated resource usage exceeds the resource metering budget",
                        admission.is_permanent(),
                    );
                }
                Self::skip_current(&mut best_txs, tx.sender(), tx.nonce(), replay_independent);
                continue;
            }

            // Checked before cloning the candidate: in a full block most candidates stop here.
            if info.is_tx_over_limits(
                tx_da_size,
                block_gas_limit,
                tx_da_limit,
                block_da_limit,
                tx.gas_limit().saturating_add(tx_payer_auth),
                da_footprint_gas_scalar,
            ) {
                // we can't fit this transaction into the block, so we need to mark it as
                // invalid which also removes all dependent transaction from
                // the iterator before we can continue
                if has_validity_predicates {
                    self.emit_validity_rejection(
                        tx_hash,
                        validity_consideration_index,
                        "block_limits_exceeded",
                        "transaction does not fit the remaining block gas or DA budget",
                        false,
                    );
                }
                Self::skip_current(&mut best_txs, tx.sender(), tx.nonce(), replay_independent);
                continue;
            }

            if info.is_tx_over_uncompressed_limit(tx_uncompressed_size, block_uncompressed_limit) {
                if has_validity_predicates {
                    self.emit_validity_rejection(
                        tx_hash,
                        validity_consideration_index,
                        "block_uncompressed_size_exceeded",
                        "transaction does not fit the remaining uncompressed block size budget",
                        false,
                    );
                }
                Self::skip_current(&mut best_txs, tx.sender(), tx.nonce(), replay_independent);
                continue;
            }

            // A sequencer's block should never contain blob or deposit transactions from the pool.
            if tx.is_eip4844() || tx.is_type(DEPOSIT_TX_TYPE_ID) {
                if has_validity_predicates {
                    self.emit_validity_rejection(
                        tx_hash,
                        validity_consideration_index,
                        "sequencer_transaction",
                        "blob and deposit transactions are not built from the pool",
                        true,
                    );
                }
                Self::skip_current(&mut best_txs, tx.sender(), tx.nonce(), replay_independent);
                continue;
            }

            if coinbase_tip_affordability.insolvent_sender(tx, builder.evm_mut().state_db_mut()) {
                trace!(
                    target: "payload_builder",
                    tx_hash = ?tx.hash(),
                    "skipping transaction whose sender cannot cover its maximum cost"
                );
                let evict = evict_if_unpayable
                    && info.record_unpayable_validity_tx(tx_hash, tx.sender(), Some(&block_deltas));
                if has_validity_predicates {
                    self.emit_validity_rejection(
                        tx_hash,
                        validity_consideration_index,
                        "insufficient_funds",
                        "sender cannot cover L1 fees plus gas at the fee cap and value",
                        evict,
                    );
                }
                Self::skip_current(&mut best_txs, tx.sender(), tx.nonce(), replay_independent);
                continue;
            }

            let tx_encoded = tx.encoded_2718().into_owned();
            let tx = tx.clone_into_consensus();

            if self.cancel.is_cancelled() {
                cancelled = true;
                break;
            }

            let mut state_change_effects = StateChangeEffects::default();
            let mut pending_resource_usage = None;
            let mut executed_decision = None;
            let mut metered_gas = None;
            let gas_output = match builder.execute_transaction_with_commit_condition(
                WithEncoded::new(tx_encoded, tx.clone()),
                |result, changes| {
                    // The gas this transaction metered, for the accepted event. `None` only if
                    // the transaction never reached settlement, which an included user
                    // transaction always does; the event then reports `null` rather than a
                    // figure that would pass for a transaction using its whole limit.
                    metered_gas = result.ext.metered_gas();
                    let decision = resource_metering.check_executed_usage(
                        &tx_hash,
                        result.tx_gas_used(),
                        changes.account_changes(),
                        simulated.as_ref(),
                        &info.resource_metering_usage,
                    );
                    if decision.should_exclude() {
                        executed_decision = Some(decision);
                        CommitChanges::No
                    } else {
                        pending_resource_usage = decision.committed_usage();
                        let wake_start = Instant::now();
                        if !predicate_index.is_empty() {
                            state_change_effects =
                                predicate_index.affected_by_state(changes.account_changes());
                            predicate_bucket_wakeups += state_change_effects.woken_buckets as u64;
                        }
                        // Waking dormant transactions is best-effort: a wake the spent clock
                        // skips or cuts short is settled when the build seals.
                        let dormancy_woke = owns_dormancy
                            && !validity_clock.is_spent()
                            && best_txs.wake_by_state(changes);
                        // A commit that wakes nothing is not charged, so plain commits and lock
                        // waits shared with the pool never spend the budget.
                        if !state_change_effects.affected_transactions.is_empty() || dormancy_woke {
                            validity_clock.charge(wake_start.elapsed());
                        }
                        block_deltas.record_account_changes(changes.account_changes());
                        CommitChanges::Yes
                    }
                },
            ) {
                Ok(Some(gas_output)) => gas_output,
                Ok(None) => {
                    if is_scout && executed_decision.is_none() {
                        // Its validity event is journaled when the run is settled, because only
                        // then is it known whether the transaction is evicted.
                        trace!(
                            target: "payload_builder",
                            tx_hash = %tx_hash,
                            "skipping transaction dropped by execution policy"
                        );
                    } else {
                        resource_throttled += 1;
                        let is_permanent =
                            executed_decision.is_some_and(|decision| decision.is_permanent());
                        if is_permanent {
                            info.permanently_rejected_txs.push(tx_hash);
                        }
                        trace!(
                            target: "payload_builder",
                            tx_hash = %tx_hash,
                            "skipping transaction excluded by resource metering"
                        );
                        if has_validity_predicates {
                            self.emit_validity_rejection(
                                tx_hash,
                                validity_consideration_index,
                                "resource_metering_excluded",
                                "executed resource usage exceeds the resource metering budget",
                                is_permanent,
                            );
                        }
                    }
                    Self::skip_current(&mut best_txs, tx.signer(), tx.nonce(), replay_independent);
                    continue;
                }
                Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                    error,
                    ..
                })) => {
                    if error.is_nonce_too_low() {
                        trace!(target: "payload_builder", %error, ?tx, "skipping nonce too low transaction");
                        if PoolStore::of(&pooled.transaction) == PoolStore::Protocol {
                            info.record_nonce_too_low_tx(
                                tx_hash,
                                tx.signer(),
                                tx.nonce(),
                                Some(&block_deltas),
                            );
                        }
                        if has_validity_predicates {
                            self.emit_validity_rejection(
                                tx_hash,
                                validity_consideration_index,
                                "nonce_too_low",
                                "transaction nonce is below the sender's current nonce",
                                true,
                            );
                        }
                        best_txs.mark_current_skipped();
                    } else {
                        trace!(target: "payload_builder", %error, ?tx, "skipping invalid transaction and its descendants");
                        if has_validity_predicates {
                            // Admission prices the L1 and operator fees at the head it saw, so a
                            // later fee rise or balance drop can leave the sender short. Remove
                            // the transaction rather than retry it every build.
                            let unpayable = evict_if_unpayable
                                && matches!(
                                    error.as_any().downcast_ref::<HandlerError>(),
                                    Some(HandlerError::InsufficientFunds { .. })
                                )
                                && info.record_unpayable_validity_tx(
                                    tx_hash,
                                    tx.signer(),
                                    Some(&block_deltas),
                                );
                            self.emit_validity_rejection(
                                tx_hash,
                                validity_consideration_index,
                                "invalid_transaction",
                                "transaction failed EVM validation",
                                unpayable,
                            );
                        }
                        Self::skip_current(
                            &mut best_txs,
                            tx.signer(),
                            tx.nonce(),
                            replay_independent,
                        );
                    }
                    continue;
                }
                Err(err) => {
                    return Err(PayloadBuilderError::EvmExecutionError(Box::new(err)));
                }
            };

            info.cumulative_gas_used += gas_output.tx_gas_used();
            info.cumulative_da_bytes_used += tx_da_size;
            info.cumulative_uncompressed_bytes += tx_uncompressed_size;
            if let Some(usage) = pending_resource_usage {
                resource_metering.apply_accounted_usage(
                    &tx_hash,
                    &usage,
                    &mut info.resource_metering_usage,
                );
            }

            best_txs.mark_current_committed();
            best_txs.check_committed_gas(info.cumulative_gas_used.saturating_sub(pre_pool_gas));
            let predicates_need_rescan = !state_change_effects.affected_transactions.is_empty();
            let predicate_rescan_start = Instant::now();
            for (rescanned, parked_hash) in
                state_change_effects.affected_transactions.iter().copied().enumerate()
            {
                if validity_clock.is_spent() {
                    let remaining = state_change_effects.affected_transactions.len() - rescanned;
                    if emits_selection {
                        evaluation_counters.increment(
                            ValidityEvaluationOutcome::RescanBudgetExhausted,
                            remaining as u64,
                        );
                    }
                    // They cannot be rescanned in this build. Dropping them keeps later commits
                    // from waking them again and keeps them from becoming dormant although their
                    // predicates may hold now.
                    for parked_hash in &state_change_effects.affected_transactions[rescanned..] {
                        predicate_index.remove(*parked_hash);
                    }
                    predicate_eval_cutoff_hit = true;
                    break;
                }
                let Some(parked_transaction) = predicate_index.transaction(parked_hash) else {
                    continue;
                };
                let evaluation_start = Instant::now();
                let evaluation = {
                    let mut recorder = PredicateReadRecorder::new(
                        builder.evm_mut().state_db_mut(),
                        &mut predicate_loads,
                    );
                    ValidityPredicateEvaluation::evaluate(
                        parked_transaction.transaction.validity_conditions(),
                        &mut recorder,
                        &predicate_context,
                    )
                };
                match evaluation {
                    Ok(ValidityPredicateEvaluation::Matched) => {
                        if emits_selection {
                            evaluation_counters
                                .increment(ValidityEvaluationOutcome::RescanMatched, 1);
                        }
                        predicate_index.remove(parked_hash);
                        best_txs.promote(parked_hash);
                    }
                    Ok(ValidityPredicateEvaluation::Unsatisfied { predicate, .. }) => {
                        if emits_selection {
                            evaluation_counters
                                .increment(ValidityEvaluationOutcome::RescanNotSatisfied, 1);
                        }
                        predicate_index.reindex(parked_hash, predicate);
                    }
                    Err(error) => {
                        if emits_selection {
                            evaluation_counters
                                .increment(ValidityEvaluationOutcome::RescanReadError, 1);
                        }
                        warn!(
                            target: "payload_builder",
                            tx_hash = ?parked_hash,
                            error = ?error,
                            "failed to re-read validity predicate state"
                        );
                        predicate_index.remove(parked_hash);
                        best_txs.discard_parked(parked_hash);
                    }
                }
                validity_clock.charge(evaluation_start.elapsed());
            }
            if predicates_need_rescan && emits_selection {
                ValidityMetrics::validity_predicate_rescan_duration()
                    .record(predicate_rescan_start.elapsed().as_secs_f64());
            }

            let miner_fee = tx
                .effective_tip_per_gas(base_fee)
                .expect("fee is always valid; execution succeeded");
            let gas_used = gas_output.tx_gas_used();
            info.total_fees += U256::from(miner_fee) * U256::from(gas_used);
            // The tip is a phase-0 transfer, so it is revenue only if that phase
            // committed; a reverted phase pays nothing.
            let coinbase_tip = coinbase_tip.filter(|_| {
                builder
                    .executor()
                    .receipts()
                    .last()
                    .and_then(DepositReceiptExt::as_base_tx_receipt)
                    .is_some_and(|receipt| receipt.phase_committed(0))
            });
            info.inclusion.record(
                has_validity_predicates,
                gas_used,
                miner_fee,
                base_fee,
                coinbase_tip.unwrap_or_default(),
            );
            if emits_inclusion {
                BuilderMetrics::record_tip_per_gas(
                    has_validity_predicates,
                    has_coinbase_tip,
                    miner_fee as f64,
                );
            }
            if has_validity_predicates {
                if metered_gas.is_none() {
                    warn!(
                        target: "payload_builder",
                        tx_hash = %tx_hash,
                        "executed transaction published no metered gas"
                    );
                }
                if emits_inclusion {
                    emit_native_validity_event!(
                        self,
                        TransactionEventType::BuilderAccepted,
                        tx_hash,
                        validity_consideration_index,
                        {
                            "tx_gas_limit" => tx.gas_limit(),
                            "gas_used" => gas_used,
                            "metered_gas_used" => metered_gas.map(|(gas_used, _)| gas_used),
                            "payer_auth_gas_reserved" =>
                                metered_gas.and_then(|(_, payer_auth)| payer_auth),
                        }
                    );
                }
            }
        }

        info.account_deltas = block_deltas;
        if self.build_role.emits_selection() {
            if let Some(validity_work) = validity_clock.charged() {
                ValidityMetrics::record_predicate_eval_duration(validity_work);
            }
            ValidityMetrics::record_predicate_evaluation_coverage(
                validity_candidates_evaluated,
                validity_candidates_deferred,
                predicate_eval_cutoff_hit || validity_clock.is_spent(),
            );
            ValidityMetrics::record_predicate_loads(&predicate_loads);
            ValidityMetrics::record_predicate_index_diagnostics(
                predicate_bucket_wakeups,
                &predicate_index,
            );
        }
        if let Some(dormancy) = dormancy {
            for (hash, predicate) in predicate_index.parked() {
                dormancy.park(hash, predicate.clone());
            }
        }
        if resource_throttled > 0 {
            info!(
                target: "payload_builder",
                throttled = resource_throttled,
                permanently_rejected = info.permanently_rejected_txs.len(),
                "resource metering throttled transactions during payload scan"
            );
        }

        if cancelled {
            return Ok(Some(()));
        }
        // A cancellation that raced the finalization break (or an empty iterator) must still
        // win, so re-check it before the finalized payload is assembled. Gated on Denim so
        // pre-Denim control flow is unchanged.
        if can_finalize_early && self.cancel.is_cancelled() {
            return Ok(Some(()));
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap, VecDeque},
        mem::ManuallyDrop,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use alloy_consensus::{
        BlockHeader, Header, Sealed, SignableTransaction, Transaction, TxEip1559,
        transaction::Recovered,
    };
    use alloy_eips::eip2718::Encodable2718;
    use alloy_genesis::{Genesis, GenesisAccount};
    use alloy_primitives::{
        Address, B64, B256, Bytes, Signature, StorageKey, TxHash, TxKind, U256,
    };
    use base_bundles::{MeterBundleResponse, OpcodeGas, TransactionResult};
    use base_common_chains::{BaseUpgrade, ChainConfig};
    use base_common_consensus::{
        BasePrimitives, BaseTxEnvelope, Call, Predeploys, TxBase, TxBaseSigned, TxDeposit,
    };
    use base_common_evm::{BaseTime, L1Block};
    use base_execution_chainspec::{BaseChainSpec, BaseChainSpecBuilder};
    use base_execution_evm::BaseEvmConfig;
    use base_execution_lookahead::{
        AcceptedTx, DeadlineInspector, DeadlinePolicy, LookaheadAdmission, LookaheadChannel,
        LookaheadConfig, LookaheadMetrics, LookaheadMode, LookaheadProgress, LookaheadStopHandle,
    };
    use base_execution_txpool::{
        BaseL1BlockInfo, BaseOrdering, BasePooledTransaction, BasePooledTx, BaseTransactionPool,
        BaseTransactionValidator, DormancyBuild, ParkableBestTransactions, ParkableTransactionPool,
        UnixMillis, ValidityClock, ValidityOperator, ValidityPredicate, WatchManifest,
    };
    use base_node_core::BaseNode;
    use base_observability_events::{TransactionEventCapture, TransactionEventType};
    use base_test_utils::build_test_genesis_everest;
    use evm2::evm::TxStateChanges;
    use metrics_exporter_prometheus::PrometheusBuilder;
    use reth_basic_payload_builder::{
        BuildArguments, BuildOutcome, BuildOutcomeKind, PayloadBuilder, PayloadConfig,
    };
    use reth_chainspec::{ChainSpec, EthChainSpec};
    use reth_db_common::init::init_genesis;
    use reth_ethereum_forks::ForkCondition;
    use reth_evm::{Evm as _, database::StateProviderDatabase, execute::BlockBuilder};
    use reth_payload_builder::PayloadId;
    use reth_payload_util::{NoopPayloadTransactions, PayloadTransactions};
    use reth_primitives_traits::{SealedHeader, SignedTransaction, WithEncoded};
    use reth_provider::{
        noop::NoopProvider,
        providers::BlockchainProvider,
        test_utils::{
            ExtendedAccount, MockEthProvider, create_test_provider_factory_with_node_types,
        },
    };
    use reth_storage_api::StateProvider;
    use reth_tasks::CancelOnDrop;
    use reth_transaction_pool::{
        Pool, PoolConfig, PoolTransaction, TransactionOrigin, TransactionPool,
        ValidPoolTransaction, blobstore::InMemoryBlobStore, identifier::TransactionId,
        validate::EthTransactionValidatorBuilder,
    };
    use reth_trie_common::{HashedPostState, updates::TrieUpdates};
    use reth_trie_parallel::state_root_task::{
        PayloadStateRootHandle, StateRootComputeOutcome, StateRootHandle, StateRootTaskCancelGuard,
    };

    #[cfg(feature = "metrics")]
    use super::{BasePayloadBuilder, PayloadReady, broadcast};
    use super::{BasePayloadBuilderCtx, BuildRole, Builder, ExecutionInfo};
    use crate::{
        BasePayloadBuilderAttributes, LookaheadBuildHandle, LookaheadConsiderations,
        LookaheadDropCap, LookaheadFollower, LookaheadFollowerDivergence, LookaheadFollowerStop,
        LookaheadRuntime, LookaheadScoutOutput, MeteringProvider, NoopMeteringProvider,
        ParkableBestPayloadTransactions, ParkablePayloadTransactions, ResourceMeteringConfig,
        ResourceMeteringDimension, ResourceMeteringOperation, ResourceMeteringSchedule,
        ScoutBlockBuilder, ScoutRun, SharedMeteringProvider, SlotRecordingTransactions,
        config::BaseBuilderConfig,
        metering::MockMeteringProvider,
        payload::EthPayloadBuilderAttributes,
        test_utils::{PooledCandidate, ScriptedLookaheadPool},
    };

    fn state_root_handle() -> PayloadStateRootHandle {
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

    fn build_empty_payload(state_root_handle: PayloadStateRootHandle) -> B256 {
        let chain_spec = Arc::new(BaseChainSpec::from(ChainSpec::default()));
        let parent = Arc::new(SealedHeader::seal_slow(Header {
            gas_limit: 30_000_000,
            ..Default::default()
        }));
        let payload_id = PayloadId::new([0; 8]);
        let attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope> {
            payload_attributes: EthPayloadBuilderAttributes {
                id: payload_id,
                parent: parent.hash(),
                timestamp: 2,
                parent_beacon_block_root: Some(B256::ZERO),
                ..Default::default()
            },
            no_tx_pool: true,
            gas_limit: Some(parent.gas_limit),
            ..Default::default()
        };
        let ctx = BasePayloadBuilderCtx {
            evm_config: BaseEvmConfig::<_, BasePrimitives>::base(Arc::clone(&chain_spec)),
            builder_config: BaseBuilderConfig::default(),
            chain_spec,
            config: PayloadConfig::new(parent, attributes, payload_id),
            cancel: Default::default(),
            best_payload: None,
            build_role: Default::default(),
        };
        let provider = NoopProvider::default();
        let builder = Builder::new(|_, _| NoopPayloadTransactions::<PooledCandidate>::default());
        let outcome = builder
            .build(
                StateProviderDatabase::new((&provider).into_evm_state_provider()),
                &provider,
                Some(state_root_handle),
                ctx,
            )
            .expect("empty payload must build");
        let BuildOutcomeKind::Freeze(payload) = outcome else {
            panic!("no-tx-pool payload must freeze")
        };
        payload.block().state_root
    }

    /// The block gas reservation must include Base transaction `payer_auth` on top of the
    /// declared `gas_limit`: a transaction that fits on `gas_limit` alone is still
    /// over the block limit once payer authentication is metered on top.
    #[test]
    fn is_tx_over_limits_reserves_base_tx_payer_auth() {
        let mut info = ExecutionInfo::new();
        info.cumulative_gas_used = 979_000;
        let block_gas_limit = 1_000_000;

        // gas_limit alone fits exactly (979_000 + 21_000 = 1_000_000).
        assert!(!info.is_tx_over_limits(0, block_gas_limit, None, None, 21_000, None));

        // payer_auth metered on top (reserved = 21_000 + 2_100) pushes over the block limit.
        assert!(info.is_tx_over_limits(0, block_gas_limit, None, None, 21_000 + 2_100, None));
    }

    #[test]
    fn is_tx_over_uncompressed_limit_counts_cumulative_bytes() {
        let mut info = ExecutionInfo::new();
        info.cumulative_uncompressed_bytes = 90_000;

        assert!(!info.is_tx_over_uncompressed_limit(u64::MAX, None));
        assert!(!info.is_tx_over_uncompressed_limit(10_000, Some(100_000)));
        assert!(info.is_tx_over_uncompressed_limit(10_001, Some(100_000)));
    }

    /// Pool transactions that would push the block past the uncompressed size limit are left
    /// out, and the block still includes the transactions that fit. Sequencer transactions count
    /// toward the limit and are never left out.
    #[test]
    fn native_builder_enforces_max_uncompressed_block_size() {
        // Distinct recipients give each transaction its own recovered sender at nonce zero.
        let transactions: Vec<_> =
            (1..=4).map(|i| pool_transaction_to(0, Address::repeat_byte(i), U256::ZERO)).collect();
        let senders: Vec<_> = transactions.iter().map(|tx| tx.sender()).collect();
        let tx_size = transactions[0].encoded_length() as u64;
        let (sequencer, pool) = transactions.split_first().expect("four transactions");
        let build = |limit, with_sequencer: bool| {
            let mut ctx = pool_payload_context(DENIM_TIMESTAMP);
            ctx.builder_config.max_uncompressed_block_size = limit;
            if with_sequencer {
                ctx.config.attributes.transactions = vec![sequencer_attribute_tx(sequencer)];
            }
            included_tx_count(build_parkable_pool_payload(
                ctx,
                TestParkableTransactions::new(pool.to_vec()),
                &senders,
            ))
        };

        assert_eq!(build(None, false), 3);
        assert_eq!(build(Some(2 * tx_size), false), 2);
        assert_eq!(build(Some(tx_size - 1), false), 0);
        // The sequencer transaction takes one of the three slots, leaving room for two pool
        // transactions.
        assert_eq!(build(Some(3 * tx_size), true), 3);
        // A sequencer transaction over the limit is still included, and no pool transaction fits.
        assert_eq!(build(Some(tx_size - 1), true), 1);
    }

    /// Non-deposit sequencer transactions count toward the DA footprint the block executor
    /// enforces, and deposits do not, so a pool transaction that would overflow the footprint is
    /// left out instead of failing the build.
    #[test]
    fn native_builder_counts_non_deposit_sequencer_transactions_against_da_footprint() {
        const DA_FOOTPRINT_GAS_SCALAR: u16 = 4_000;
        const BLOCK_GAS_LIMIT: u64 = 1_000_000;

        // Distinct recipients give each transaction its own recovered sender at nonce zero.
        let transactions: Vec<_> =
            (1..=3).map(|i| pool_transaction_to(0, Address::repeat_byte(i), U256::ZERO)).collect();
        let senders: Vec<_> = transactions.iter().map(|tx| tx.sender()).collect();
        // Each transfer is below the minimum DA size, so its footprint is two fifths of the block
        // gas limit and the block fits two of them.
        assert_eq!(transactions[0].estimated_compressed_size(), 100);
        let (sequencer, pool) = transactions.split_first().expect("three transactions");
        let deposit = BaseTxEnvelope::Deposit(Sealed::new(TxDeposit {
            from: Address::repeat_byte(0x58),
            to: TxKind::Call(Address::repeat_byte(0x59)),
            gas_limit: 100_000,
            ..Default::default()
        }));
        let deposit = WithEncoded::new(deposit.encoded_2718().into(), deposit);
        let build = |sequencer_tx: WithEncoded<BaseTxEnvelope>| {
            let mut ctx = pool_payload_context(DENIM_TIMESTAMP);
            let chain_spec = Arc::new(
                BaseChainSpecBuilder::base_mainnet()
                    .with_fork(BaseUpgrade::Jovian, ForkCondition::Timestamp(0))
                    .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(DENIM_TIMESTAMP))
                    .build(),
            );
            ctx.evm_config = BaseEvmConfig::<_, BasePrimitives>::base(Arc::clone(&chain_spec));
            ctx.chain_spec = chain_spec;
            ctx.config.attributes.gas_limit = Some(BLOCK_GAS_LIMIT);
            ctx.config.attributes.eip_1559_params = Some(B64::ZERO);
            ctx.config.attributes.min_base_fee = Some(0);
            ctx.config.attributes.transactions = vec![sequencer_tx];
            let provider = funded_provider(&senders);
            let mut scalars = [0u8; 32];
            scalars[L1Block::DA_FOOTPRINT_GAS_SCALAR_OFFSET..][..2]
                .copy_from_slice(&DA_FOOTPRINT_GAS_SCALAR.to_be_bytes());
            provider.add_account(
                Predeploys::L1_BLOCK_INFO,
                ExtendedAccount::new(0, U256::ZERO).extend_storage([(
                    StorageKey::from(L1Block::OPERATOR_FEE_SCALARS_SLOT.to_be_bytes::<32>()),
                    U256::from_be_bytes(scalars),
                )]),
            );
            let outcome = Builder::new(|_, _| TestParkableTransactions::new(pool.to_vec()))
                .build(
                    StateProviderDatabase::new((&provider).into_evm_state_provider()),
                    &provider,
                    Some(state_root_handle()),
                    ctx,
                )
                .expect("payload must build");
            included_tx_count(outcome)
        };

        // The sequencer transaction takes one of the two footprint slots, leaving room for one
        // pool transaction.
        assert_eq!(build(sequencer_attribute_tx(sequencer)), 2);
        // A deposit takes none, so both pool transactions fit.
        assert_eq!(build(deposit), 3);
    }

    #[test]
    fn parallel_state_root_is_used() {
        assert_eq!(build_empty_payload(state_root_handle()), B256::repeat_byte(0x42));
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn frozen_payload_hints_are_counted_by_whether_a_receiver_was_subscribed() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let payload_id = PayloadId::new([7; 8]);
        let parent_hash = B256::repeat_byte(8);
        let (sender, mut receiver) = broadcast::channel(4);
        let builder = BasePayloadBuilder::<(), (), (), ()>::new((), (), ());

        metrics::with_local_recorder(&recorder, || {
            // Split EL/CL deployments configure no channel and must not report hints.
            builder.notify_payload_ready(payload_id, parent_hash);
            assert!(!handle.render().contains("payload_ready_hints_sent_total"));

            let builder = builder.with_payload_ready(Some(sender));
            builder.notify_payload_ready(payload_id, parent_hash);
            builder.notify_payload_ready(payload_id, parent_hash);
            assert_eq!(receiver.try_recv(), Ok(PayloadReady { payload_id, parent_hash }));
            drop(receiver);
            builder.notify_payload_ready(payload_id, parent_hash);
        });

        let rendered = handle.render();
        for expected in [
            r#"base_builder_payload_ready_hints_sent_total{result="delivered"} 2"#,
            r#"base_builder_payload_ready_hints_sent_total{result="no_receiver"} 1"#,
        ] {
            assert!(rendered.contains(expected), "expected `{expected}`, got: {rendered}");
        }
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn only_pool_builds_record_per_block_inclusion_and_build_timings() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            build_empty_payload(state_root_handle());
            let rendered = handle.render();
            assert!(!rendered.contains("txs_included_per_block"));
            assert!(!rendered.contains("native_payload"));

            build_pool_payload(
                pool_payload_context(DENIM_TIMESTAMP),
                TestParkableTransactions::new(vec![pool_transaction(0)]),
            );
        });

        let rendered = handle.render();
        assert!(
            rendered.contains(r#"base_builder_txs_included_per_block_count{flow="standard"} 1"#)
        );
        assert!(rendered.contains(r#"base_builder_txs_included_per_block_sum{flow="standard"} 1"#));
        for stage in ["build", "execution", "state_root"] {
            assert!(
                rendered.contains(&format!("base_builder_native_payload_{stage}_duration_count 1"))
            );
        }
    }

    const DENIM_TIMESTAMP: u64 = 1;

    fn pool_payload_context(timestamp: u64) -> BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec> {
        let chain_spec = Arc::new(
            BaseChainSpecBuilder::base_mainnet()
                .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(DENIM_TIMESTAMP))
                .build(),
        );
        let parent = Arc::new(SealedHeader::seal_slow(Header {
            gas_limit: 30_000_000,
            ..Default::default()
        }));
        let payload_id = PayloadId::new([0; 8]);
        let attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope> {
            payload_attributes: EthPayloadBuilderAttributes {
                id: payload_id,
                parent: parent.hash(),
                timestamp,
                parent_beacon_block_root: Some(B256::ZERO),
                ..Default::default()
            },
            gas_limit: Some(parent.gas_limit),
            ..Default::default()
        };
        BasePayloadBuilderCtx {
            evm_config: BaseEvmConfig::<_, BasePrimitives>::base(Arc::clone(&chain_spec)),
            builder_config: BaseBuilderConfig::default(),
            chain_spec,
            config: PayloadConfig::new(parent, attributes, payload_id),
            cancel: Default::default(),
            best_payload: None,
            build_role: Default::default(),
        }
    }

    fn build_pool_payload<Txs>(
        ctx: BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
        transactions: Txs,
    ) -> BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>>
    where
        Txs: ParkablePayloadTransactions<Pooled = BasePooledTransaction> + Send + Sync,
    {
        let funded_sender = pool_transaction(0).sender();
        build_parkable_pool_payload(ctx, transactions, &[funded_sender])
    }

    fn build_parkable_pool_payload<Txs>(
        ctx: BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
        transactions: Txs,
        funded_senders: &[Address],
    ) -> BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>>
    where
        Txs: ParkablePayloadTransactions<Pooled = BasePooledTransaction> + Send + Sync,
    {
        let provider = funded_provider(funded_senders);
        Builder::new(|_, _| transactions)
            .build(
                StateProviderDatabase::new((&provider).into_evm_state_provider()),
                &provider,
                Some(state_root_handle()),
                ctx,
            )
            .expect("payload must build")
    }

    /// A parent state with the `BaseTime` predeploy and `funded_senders` holding the maximum
    /// balance.
    fn funded_provider(funded_senders: &[Address]) -> MockEthProvider {
        let provider = MockEthProvider::default();
        provider.add_account(
            Predeploys::BASE_TIME,
            ExtendedAccount::new(0, U256::ZERO)
                .with_bytecode(BaseTime::proxy_bytecode())
                .extend_storage([(
                    StorageKey::from(BaseTime::ADMIN_SLOT.to_be_bytes::<32>()),
                    U256::from_be_slice(Predeploys::PROXY_ADMIN.as_slice()),
                )]),
        );
        for sender in funded_senders {
            provider.add_account(*sender, ExtendedAccount::new(0, U256::MAX));
        }
        provider
    }

    fn build_pool_payload_with<Txs>(
        ctx: BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
        transactions: Txs,
        evict: impl FnOnce(Vec<TxHash>),
    ) -> BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>>
    where
        Txs: ParkablePayloadTransactions<Pooled = BasePooledTransaction> + Send + Sync,
    {
        let funded_sender = pool_transaction(0).sender();
        build_parkable_pool_payload_with(ctx, transactions, &[funded_sender], evict)
    }

    fn build_parkable_pool_payload_with<Txs>(
        ctx: BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
        transactions: Txs,
        funded_senders: &[Address],
        evict: impl FnOnce(Vec<TxHash>),
    ) -> BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>>
    where
        Txs: ParkablePayloadTransactions<Pooled = BasePooledTransaction> + Send + Sync,
    {
        let provider = funded_provider(funded_senders);
        Builder::new(|_, _| transactions)
            .with_permanent_eviction(evict)
            .build(
                StateProviderDatabase::new((&provider).into_evm_state_provider()),
                &provider,
                Some(state_root_handle()),
                ctx,
            )
            .expect("payload must build")
    }

    fn pool_transaction(nonce: u64) -> BasePooledTransaction {
        pool_transaction_to(nonce, Address::repeat_byte(0x11), U256::ZERO)
    }

    fn pool_transaction_to(nonce: u64, to: Address, value: U256) -> BasePooledTransaction {
        let envelope = BaseTxEnvelope::Eip1559(
            TxEip1559 {
                chain_id: 8_453,
                nonce,
                gas_limit: 100_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1,
                to: TxKind::Call(to),
                value,
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let encoded_len = envelope.encode_2718_len();
        BasePooledTransaction::new(
            envelope.try_into_recovered().expect("test signature must recover"),
            encoded_len,
        )
    }

    /// A transfer attributed to `sender`, so several transactions can share one sender.
    fn pool_transaction_from(sender: Address, nonce: u64, value: U256) -> BasePooledTransaction {
        let transaction = pool_transaction_to(nonce, Address::repeat_byte(0x11), value);
        let encoded_len = transaction.encoded_length();
        BasePooledTransaction::new(
            Recovered::new_unchecked(transaction.into_consensus().into_inner(), sender),
            encoded_len,
        )
    }

    fn pooled_candidate(transaction: BasePooledTransaction) -> PooledCandidate {
        Arc::new(ValidPoolTransaction {
            transaction_id: TransactionId::new(0.into(), transaction.nonce()),
            transaction,
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    /// Scripted iterator is required here because predicate promotion mutates which transaction
    /// `next` returns while the build is in flight, which a static mock cannot express.
    struct TestParkableTransactions {
        queued: VecDeque<PooledCandidate>,
        ready: VecDeque<PooledCandidate>,
        parked: HashMap<B256, PooledCandidate>,
        current: Option<PooledCandidate>,
        invalid: Arc<Mutex<Vec<(Address, u64)>>>,
        /// Reports a dormancy wake for every commit that writes this account.
        wake_on: Option<Address>,
        /// When set, the iterator records what the builder asked of it and, as the pool's
        /// iterator does, yields no validity transaction once the clock the builder gave it is
        /// spent.
        calls: Option<Arc<Mutex<IteratorCalls>>>,
        validity_clock: Option<ValidityClock>,
    }

    /// What the builder asked of a [`TestParkableTransactions`].
    #[derive(Debug, Default, PartialEq, Eq)]
    struct IteratorCalls {
        /// The candidates pulled, in order.
        pulled: Vec<TxHash>,
        /// Dormancy wakes requested.
        wakes: usize,
        /// Validity clocks received.
        clocks: usize,
    }

    impl TestParkableTransactions {
        fn new(transactions: Vec<BasePooledTransaction>) -> Self {
            Self::recording(transactions, Arc::default())
        }

        /// Records every `(sender, nonce)` the builder marks invalid into `invalid`.
        fn recording(
            transactions: Vec<BasePooledTransaction>,
            invalid: Arc<Mutex<Vec<(Address, u64)>>>,
        ) -> Self {
            Self {
                queued: transactions.into_iter().map(pooled_candidate).collect(),
                ready: VecDeque::new(),
                parked: HashMap::default(),
                current: None,
                invalid,
                wake_on: None,
                calls: None,
                validity_clock: None,
            }
        }

        /// Honours the validity clock and records the builder's calls into `calls`.
        fn observed(mut self, calls: Arc<Mutex<IteratorCalls>>) -> Self {
            self.calls = Some(calls);
            self
        }

        /// Reports a dormancy wake for every commit that writes `account`.
        fn with_wake_on(mut self, account: Option<Address>) -> Self {
            self.wake_on = account;
            self
        }
    }

    impl PayloadTransactions for TestParkableTransactions {
        type Transaction = PooledCandidate;

        fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
            assert!(self.current.is_none(), "current transaction was not lifecycle-managed");
            let validity_open = self.validity_clock.as_ref().is_none_or(|clock| !clock.is_spent());
            let transaction = loop {
                let transaction = self.ready.pop_front().or_else(|| self.queued.pop_front())?;
                if validity_open || transaction.transaction.validity_conditions().is_empty() {
                    break transaction;
                }
            };
            if let Some(calls) = &self.calls {
                calls.lock().unwrap().pulled.push(*transaction.hash());
            }
            self.current = Some(Arc::clone(&transaction));
            Some(transaction)
        }

        fn mark_invalid(&mut self, sender: Address, nonce: u64) {
            self.current = None;
            self.invalid.lock().unwrap().push((sender, nonce));
        }
    }

    impl ParkablePayloadTransactions for TestParkableTransactions {
        type Pooled = BasePooledTransaction;

        fn park_current(&mut self) {
            if let Some(transaction) = self.current.take() {
                self.parked.insert(*transaction.hash(), transaction);
            }
        }

        fn mark_current_committed(&mut self) {
            self.current = None;
        }

        fn promote(&mut self, transaction_hash: B256) -> bool {
            let Some(transaction) = self.parked.remove(&transaction_hash) else {
                return false;
            };
            self.ready.push_back(transaction);
            true
        }

        fn discard_parked(&mut self, transaction_hash: B256) -> bool {
            self.parked.remove(&transaction_hash).is_some()
        }

        fn wake_by_state(&mut self, state: TxStateChanges<'_>) -> bool {
            if let Some(calls) = &self.calls {
                calls.lock().unwrap().wakes += 1;
            }
            self.wake_on.is_some_and(|account| {
                state.account_changes().any(|change| change.address == account)
            })
        }

        fn set_validity_clock(&mut self, clock: ValidityClock) {
            if let Some(calls) = &self.calls {
                calls.lock().unwrap().clocks += 1;
                self.validity_clock = Some(clock);
            }
        }
    }

    struct FinalizeAfterFirstTransaction {
        transactions: TestParkableTransactions,
        calls: usize,
        // Models the resolver retaining its clone until the finalized payload is returned.
        cancel: ManuallyDrop<CancelOnDrop>,
    }

    impl PayloadTransactions for FinalizeAfterFirstTransaction {
        type Transaction = PooledCandidate;

        fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
            self.calls += 1;
            if self.calls == 2 {
                self.cancel.request_finalization();
            }
            self.transactions.next(())
        }

        fn mark_invalid(&mut self, sender: Address, nonce: u64) {
            self.transactions.mark_invalid(sender, nonce);
        }
    }

    impl ParkablePayloadTransactions for FinalizeAfterFirstTransaction {
        type Pooled = BasePooledTransaction;

        fn park_current(&mut self) {
            self.transactions.park_current();
        }

        fn mark_current_committed(&mut self) {
            self.transactions.mark_current_committed();
        }

        fn promote(&mut self, transaction_hash: B256) -> bool {
            self.transactions.promote(transaction_hash)
        }

        fn discard_parked(&mut self, transaction_hash: B256) -> bool {
            self.transactions.discard_parked(transaction_hash)
        }
    }

    #[test]
    fn pre_denim_ignores_finalization_requests() {
        let ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.cancel.request_finalization();
        let transactions = FinalizeAfterFirstTransaction {
            transactions: TestParkableTransactions::new(vec![pool_transaction(0)]),
            calls: 0,
            cancel: ManuallyDrop::new(ctx.cancel.clone()),
        };

        let BuildOutcomeKind::Better { payload } = build_pool_payload(ctx, transactions) else {
            panic!("pre-Denim payload must remain eligible for improvement")
        };
        assert_eq!(payload.block().body().transactions.len(), 1);
    }

    #[test]
    fn denim_finalization_preserves_completed_pool_transactions() {
        let ctx = pool_payload_context(DENIM_TIMESTAMP);
        let transactions = FinalizeAfterFirstTransaction {
            transactions: TestParkableTransactions::new(vec![
                pool_transaction(0),
                pool_transaction(1),
            ]),
            calls: 0,
            cancel: ManuallyDrop::new(ctx.cancel.clone()),
        };

        let BuildOutcomeKind::Freeze(payload) = build_pool_payload(ctx, transactions) else {
            panic!("Denim payload must freeze")
        };
        assert_eq!(payload.block().body().transactions.len(), 1);
    }

    #[test]
    fn native_builder_includes_transaction_with_matching_block_predicate() {
        let event_capture = TransactionEventCapture::install();
        // Event capture is process-global, so this transaction must not share a hash with other
        // tests, such as the expired-predicate test that uses `pool_transaction(0)`.
        let transaction = pool_transaction_to(0, Address::repeat_byte(0x4d), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let sender = transaction.sender();
        let transaction_hash = *transaction.hash();

        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![transaction]),
            &[sender],
        ) else {
            panic!("Denim payload must freeze")
        };

        assert_eq!(payload.block().body().transactions.len(), 1);
        assert_eq!(*payload.block().body().transactions[0].tx_hash(), transaction_hash);

        let transaction_events = event_capture
            .events()
            .into_iter()
            .filter(|event| event.tx_hash == Some(transaction_hash))
            .collect::<Vec<_>>();
        let event_types =
            transaction_events.iter().map(|event| event.event_type).collect::<Vec<_>>();
        assert_eq!(event_types, [TransactionEventType::BuilderAccepted]);
        assert_eq!(transaction_events[0].data["builder_mode"], "native");
    }

    #[test]
    fn native_builder_rejects_validity_candidate_that_fails_after_its_predicates_match() {
        let event_capture = TransactionEventCapture::install();
        // The funded sender is at nonce 0, so nonce 5 fails EVM validation after the predicate
        // has matched.
        let transaction =
            pool_transaction(5).with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let sender = transaction.sender();
        let transaction_hash = *transaction.hash();

        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![transaction]),
            &[sender],
        ) else {
            panic!("Denim payload must freeze")
        };

        assert!(payload.block().body().transactions.is_empty());
        let rejections = event_capture
            .events()
            .into_iter()
            .filter(|event| event.tx_hash == Some(transaction_hash))
            .map(|event| (event.event_type, event.data["rejection_reason"].clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            rejections,
            [(TransactionEventType::BuilderRejected, "invalid_transaction".into())]
        );
    }

    #[test]
    fn build_role_gates_selection_and_inclusion_capabilities() {
        assert_eq!(BuildRole::default(), BuildRole::Direct);
        assert!(BuildRole::Direct.emits_selection());
        assert!(BuildRole::Direct.emits_inclusion());
        assert_eq!(BuildRole::Direct.as_str(), "direct");

        assert!(BuildRole::Scout.emits_selection());
        assert!(!BuildRole::Scout.emits_inclusion());
        assert_eq!(BuildRole::Scout.as_str(), "scout");

        assert!(!BuildRole::Follower.emits_selection());
        assert!(BuildRole::Follower.emits_inclusion());
        assert_eq!(BuildRole::Follower.as_str(), "follower");
    }

    #[test]
    fn scout_role_suppresses_accepted_event_while_emitting_rejections() {
        let event_capture = TransactionEventCapture::install();
        let accepted_tx = pool_transaction_to(0, Address::repeat_byte(0x91), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let accepted_sender = accepted_tx.sender();
        let accepted_hash = *accepted_tx.hash();

        let mut accepted_ctx = pool_payload_context(DENIM_TIMESTAMP);
        accepted_ctx.build_role = BuildRole::Scout;
        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            accepted_ctx,
            TestParkableTransactions::new(vec![accepted_tx]),
            &[accepted_sender],
        ) else {
            panic!("Denim payload must freeze")
        };
        assert_eq!(payload.block().body().transactions.len(), 1);
        let accepted_events = event_capture
            .events()
            .into_iter()
            .filter(|event| event.tx_hash == Some(accepted_hash))
            .collect::<Vec<_>>();
        assert!(accepted_events.is_empty());

        let rejected_tx = pool_transaction_to(5, Address::repeat_byte(0x92), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let rejected_sender = rejected_tx.sender();
        let rejected_hash = *rejected_tx.hash();

        let mut rejected_ctx = pool_payload_context(DENIM_TIMESTAMP);
        rejected_ctx.build_role = BuildRole::Scout;
        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            rejected_ctx,
            TestParkableTransactions::new(vec![rejected_tx]),
            &[rejected_sender],
        ) else {
            panic!("Denim payload must freeze")
        };
        assert!(payload.block().body().transactions.is_empty());
        let rejections = event_capture
            .events()
            .into_iter()
            .filter(|event| event.tx_hash == Some(rejected_hash))
            .map(|event| event.event_type)
            .collect::<Vec<_>>();
        assert_eq!(rejections, [TransactionEventType::BuilderRejected]);
    }

    #[test]
    fn follower_role_suppresses_rejection_event_while_emitting_accepted() {
        let event_capture = TransactionEventCapture::install();
        let accepted_tx = pool_transaction_to(0, Address::repeat_byte(0x93), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let accepted_sender = accepted_tx.sender();
        let accepted_hash = *accepted_tx.hash();

        let mut accepted_ctx = pool_payload_context(DENIM_TIMESTAMP);
        accepted_ctx.build_role = BuildRole::Follower;
        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            accepted_ctx,
            TestParkableTransactions::new(vec![accepted_tx]),
            &[accepted_sender],
        ) else {
            panic!("Denim payload must freeze")
        };
        assert_eq!(payload.block().body().transactions.len(), 1);
        let accepted_events = event_capture
            .events()
            .into_iter()
            .filter(|event| event.tx_hash == Some(accepted_hash))
            .map(|event| event.event_type)
            .collect::<Vec<_>>();
        assert_eq!(accepted_events, [TransactionEventType::BuilderAccepted]);

        let rejected_tx = pool_transaction_to(5, Address::repeat_byte(0x94), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let rejected_sender = rejected_tx.sender();
        let rejected_hash = *rejected_tx.hash();

        let mut rejected_ctx = pool_payload_context(DENIM_TIMESTAMP);
        rejected_ctx.build_role = BuildRole::Follower;
        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            rejected_ctx,
            TestParkableTransactions::new(vec![rejected_tx]),
            &[rejected_sender],
        ) else {
            panic!("Denim payload must freeze")
        };
        assert!(payload.block().body().transactions.is_empty());
        let rejections = event_capture
            .events()
            .into_iter()
            .filter(|event| event.tx_hash == Some(rejected_hash))
            .collect::<Vec<_>>();
        assert!(rejections.is_empty());
    }

    /// Builds from `provider` and returns the outcome with the hashes passed to the pool eviction
    /// callback.
    fn build_recording_evictions<Txs>(
        provider: &MockEthProvider,
        ctx: BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
        transactions: Txs,
    ) -> (BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>>, Vec<TxHash>)
    where
        Txs: ParkablePayloadTransactions<Pooled = BasePooledTransaction> + Send + Sync,
    {
        let mut evicted = Vec::new();
        let outcome = Builder::new(|_, _| transactions)
            .with_permanent_eviction(|hashes| evicted = hashes)
            .build(
                StateProviderDatabase::new((&provider).into_evm_state_provider()),
                provider,
                Some(state_root_handle()),
                ctx,
            )
            .expect("payload must build");
        (outcome, evicted)
    }

    /// A Base transaction from `sender` that tips the sequencer fee vault, with gas paid by
    /// `payer` or, when `None`, by the sender.
    fn tipped_base_transaction(sender: Address, payer: Option<Address>) -> BasePooledTransaction {
        let tx = TxBase {
            chain_id: 8_453,
            gas_limit: 100_000,
            max_fee_per_gas: 2_000_000_000,
            // Test blocks have a zero base fee, so the priority fee makes the gas prepay non-zero.
            max_priority_fee_per_gas: 1,
            payer,
            calls: vec![vec![Call {
                to: Predeploys::SEQUENCER_FEE_VAULT,
                value: U256::from(1_000),
                data: Bytes::new(),
            }]],
            ..Default::default()
        };
        let envelope = BaseTxEnvelope::Base(TxBaseSigned::new(
            tx,
            Bytes::from(vec![0u8; 65]),
            Bytes::from(vec![0u8; 65]),
        ));
        let encoded_len = envelope.encode_2718_len();
        BasePooledTransaction::new(Recovered::new_unchecked(envelope, sender), encoded_len)
    }

    fn block_one_predicate() -> Vec<ValidityPredicate> {
        vec![ValidityPredicate::BlockNumber { op: ValidityOperator::Equal, value: U256::ONE }]
    }

    #[test]
    fn native_builder_evicts_validity_candidate_after_an_l1_fee_rise() {
        // Covers the transaction's L2 gas (100k gas at 2 gwei) plus a margin that pays the L1 data
        // fee at a 1 gwei L1 base fee but not at a 10^24 wei one.
        let balance = U256::from(100_000u64 * 2_000_000_000 + 10u64.pow(14));
        let build_with_l1_base_fee = |l1_base_fee: U256| {
            // Event capture is process-global, so this hash must be unique across tests.
            let transaction = pool_transaction_to(0, Address::repeat_byte(0x4e), U256::ZERO)
                .with_validity_predicates(block_one_predicate());
            let transaction_hash = *transaction.hash();
            let provider = funded_provider(&[]);
            provider.add_account(transaction.sender(), ExtendedAccount::new(0, balance));
            let l1_block_storage = [
                (StorageKey::from(L1Block::L1_BASE_FEE_SLOT.to_be_bytes::<32>()), l1_base_fee),
                // Base fee scalar 1 (bytes 16..20 of the slot), blob base fee scalar 0.
                (
                    StorageKey::from(L1Block::ECOTONE_L1_FEE_SCALARS_SLOT.to_be_bytes::<32>()),
                    U256::from_limbs([0, 1 << 32, 0, 0]),
                ),
            ];
            provider.add_account(
                Predeploys::L1_BLOCK_INFO,
                ExtendedAccount::new(0, U256::ZERO).extend_storage(l1_block_storage),
            );
            let ctx = pool_payload_context(DENIM_TIMESTAMP);
            let rejection_cache = ctx.builder_config.rejection_cache.clone();
            let event_capture = TransactionEventCapture::install();
            let (outcome, evicted) = build_recording_evictions(
                &provider,
                ctx,
                TestParkableTransactions::new(vec![transaction]),
            );
            let permanent_rejections = event_capture
                .events()
                .into_iter()
                .filter(|event| {
                    event.tx_hash == Some(transaction_hash)
                        && event.event_type == TransactionEventType::BuilderRejected
                })
                .map(|event| event.data["permanent"].clone())
                .collect::<Vec<_>>();
            assert!(!rejection_cache.is_rejected(&transaction_hash));
            (included_tx_count(outcome), evicted, permanent_rejections, transaction_hash)
        };

        let (included, evicted, rejections, _) = build_with_l1_base_fee(U256::from(10u64.pow(9)));
        assert_eq!(included, 1);
        assert!(evicted.is_empty());
        assert!(rejections.is_empty());

        // Same sender balance; only the L1 base fee rose. The sender can resubmit once funded,
        // so the transaction leaves the pool without entering the rejection cache.
        let (included, evicted, rejections, hash) =
            build_with_l1_base_fee(U256::from(10u64.pow(12)) * U256::from(10u64.pow(12)));
        assert_eq!(included, 0);
        assert_eq!(evicted, vec![hash]);
        assert_eq!(rejections, [serde_json::Value::Bool(true)]);
    }

    #[test]
    fn native_builder_evicts_only_unpayable_validity_candidates() {
        // The sender holds less than `gas_limit * max_fee_per_gas`, as after a balance drop.
        let unpayable = pool_transaction_to(0, Address::repeat_byte(0x4f), U256::ZERO)
            .with_validity_predicates(block_one_predicate());
        // Fails EVM validation for a reason unrelated to funds, so it stays pooled.
        let nonce_gap = pool_transaction(7).with_validity_predicates(block_one_predicate());
        // Caught by the coinbase tip check before execution. The self-paid one is evicted. The
        // sponsored one is only skipped: its unfunded gas payer may be topped up. The one whose
        // sender covers the gas but not the tip is only skipped too, since admission does not
        // require the tip and the pool holds it until the sender funds it.
        let self_paid_tip = tipped_base_transaction(Address::repeat_byte(0x51), None)
            .with_validity_predicates(block_one_predicate());
        let sponsored_tip =
            tipped_base_transaction(Address::repeat_byte(0x52), Some(Address::repeat_byte(0x53)))
                .with_validity_predicates(block_one_predicate());
        let tip_short = tipped_base_transaction(Address::repeat_byte(0x54), None)
            .with_validity_predicates(block_one_predicate());
        let unpayable_hashes = vec![*unpayable.hash(), *self_paid_tip.hash()];
        let provider = funded_provider(&[sponsored_tip.sender()]);
        // 100k gas at 1 wei covers the prepay; the 1,000 wei tip is not covered.
        provider.add_account(tip_short.sender(), ExtendedAccount::new(0, U256::from(100_500)));
        provider
            .add_account(unpayable.sender(), ExtendedAccount::new(0, U256::from(10u64.pow(14))));

        let (outcome, evicted) = build_recording_evictions(
            &provider,
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![
                unpayable,
                nonce_gap,
                self_paid_tip,
                sponsored_tip,
                tip_short,
            ]),
        );
        assert_eq!(included_tx_count(outcome), 0);
        assert_eq!(evicted, unpayable_hashes);

        // The same shortfall on a transaction without validity predicates is only skipped.
        let (outcome, evicted) = build_recording_evictions(
            &provider,
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![pool_transaction_to(
                0,
                Address::repeat_byte(0x50),
                U256::ZERO,
            )]),
        );
        assert_eq!(included_tx_count(outcome), 0);
        assert!(evicted.is_empty());
    }

    #[test]
    fn native_builder_keeps_validity_candidate_its_sender_spent_for_earlier_in_the_block() {
        // The balance covers either transaction's worst-case gas (100k gas at a 2 gwei fee cap).
        // The first one pays its full fee cap for the gas it uses, which leaves too little for
        // the second. Against the parent state the second is still payable. A transfer to the
        // sender after the failure must not hide that the failure saw an in-block drain.
        let sender = Address::repeat_byte(0x54);
        let sender_balance = U256::from(100_000u64 * 2_000_000_000);
        let from_sender = |nonce, max_priority_fee_per_gas| {
            let envelope = BaseTxEnvelope::Eip1559(
                TxEip1559 {
                    chain_id: 8_453,
                    nonce,
                    gas_limit: 100_000,
                    max_fee_per_gas: 2_000_000_000,
                    max_priority_fee_per_gas,
                    to: TxKind::Call(Address::repeat_byte(0x55)),
                    ..Default::default()
                }
                .into_signed(Signature::test_signature()),
            );
            let encoded_len = envelope.encode_2718_len();
            BasePooledTransaction::new(Recovered::new_unchecked(envelope, sender), encoded_len)
        };
        let first = from_sender(0, 2_000_000_000);
        let second = from_sender(1, 1).with_validity_predicates(block_one_predicate());
        let top_up = pool_transaction_to(0, sender, U256::from(10u64.pow(15)));
        let provider = funded_provider(&[top_up.sender()]);
        provider.add_account(sender, ExtendedAccount::new(0, sender_balance));

        let second_hash = *second.hash();
        let event_capture = TransactionEventCapture::install();
        let (outcome, evicted) = build_recording_evictions(
            &provider,
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![first, second, top_up]),
        );
        assert_eq!(included_tx_count(outcome), 2);
        assert!(evicted.is_empty());
        let permanent_rejections = event_capture
            .events()
            .into_iter()
            .filter(|event| {
                event.tx_hash == Some(second_hash)
                    && event.event_type == TransactionEventType::BuilderRejected
            })
            .map(|event| event.data["permanent"].clone())
            .collect::<Vec<_>>();
        assert_eq!(permanent_rejections, [serde_json::Value::Bool(false)]);
    }

    fn builder_rejections(
        event_capture: &TransactionEventCapture,
        tx_hash: TxHash,
    ) -> Vec<(serde_json::Value, serde_json::Value)> {
        event_capture
            .events()
            .into_iter()
            .filter(|event| {
                event.tx_hash == Some(tx_hash)
                    && event.event_type == TransactionEventType::BuilderRejected
            })
            .map(|event| (event.data["rejection_reason"].clone(), event.data["permanent"].clone()))
            .collect()
    }

    /// A validity candidate whose sender cannot cover its maximum cost is rejected before execution
    /// and evicted without entering the rejection cache, like an execution-time lack of funds. A
    /// standard transaction from such a sender is only skipped.
    #[test]
    fn native_builder_evicts_insolvent_validity_sender_before_execution() {
        let event_capture = TransactionEventCapture::install();
        let insolvent = pool_transaction_to(0, Address::repeat_byte(0x54), U256::ZERO)
            .with_validity_predicates(block_one_predicate());
        let insolvent_hash = *insolvent.hash();
        let standard = pool_transaction_to(0, Address::repeat_byte(0x5a), U256::ZERO);
        let ctx = pool_payload_context(DENIM_TIMESTAMP);
        let rejection_cache = ctx.builder_config.rejection_cache.clone();

        let (outcome, evicted) = build_recording_evictions(
            &funded_provider(&[]),
            ctx,
            TestParkableTransactions::new(vec![insolvent, standard]),
        );

        assert_eq!(included_tx_count(outcome), 0);
        assert_eq!(
            builder_rejections(&event_capture, insolvent_hash),
            [("insufficient_funds".into(), true.into())]
        );
        assert_eq!(evicted, vec![insolvent_hash]);
        assert!(!rejection_cache.is_rejected(&insolvent_hash));
    }

    /// Pool deposits are never built and are rejected permanently, even when their sender is
    /// unfunded.
    #[test]
    fn native_builder_rejects_unfunded_pool_deposit_as_sequencer_transaction() {
        let event_capture = TransactionEventCapture::install();
        let sender = Address::repeat_byte(0x58);
        let envelope = BaseTxEnvelope::Deposit(Sealed::new(TxDeposit {
            from: sender,
            to: TxKind::Call(Address::repeat_byte(0x59)),
            value: U256::ONE,
            gas_limit: 100_000,
            ..Default::default()
        }));
        let encoded_len = envelope.encode_2718_len();
        let deposit =
            BasePooledTransaction::new(Recovered::new_unchecked(envelope, sender), encoded_len)
                .with_validity_predicates(block_one_predicate());
        let deposit_hash = *deposit.hash();

        let outcome = build_parkable_pool_payload(
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![deposit]),
            &[],
        );

        assert_eq!(included_tx_count(outcome), 0);
        assert_eq!(
            builder_rejections(&event_capture, deposit_hash),
            [("sequencer_transaction".into(), true.into())]
        );
    }

    /// Execution checks the nonce before the balance, so an unfunded candidate with a nonce gap
    /// is left to execution and rejected on its nonce.
    #[test]
    fn native_builder_leaves_insolvent_nonce_gap_to_execution() {
        let event_capture = TransactionEventCapture::install();
        let gapped = pool_transaction_to(1, Address::repeat_byte(0x55), U256::ZERO)
            .with_validity_predicates(block_one_predicate());
        let gapped_hash = *gapped.hash();

        let outcome = build_parkable_pool_payload(
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![gapped]),
            &[],
        );

        assert_eq!(included_tx_count(outcome), 0);
        assert_eq!(
            builder_rejections(&event_capture, gapped_hash),
            [("invalid_transaction".into(), false.into())]
        );
    }

    /// The balance check reads the block's state, not the parent's: a candidate whose sender an
    /// earlier transaction funds enough is included, and one it funds too little is evicted, as
    /// its sender was short before the block too.
    #[test]
    fn native_builder_checks_sender_balance_against_in_block_state() {
        const CANDIDATE_SENDER: Address = Address::repeat_byte(0x56);
        // Gas at the fee cap is 100_000 * 2 gwei; the parent balance covers half of it.
        const PARENT_BALANCE: u64 = 100_000_000_000_000;
        let build = |top_up: u64| {
            let event_capture = TransactionEventCapture::install();
            let funding = pool_transaction_to(0, CANDIDATE_SENDER, U256::from(top_up));
            let envelope = pool_transaction_to(0, Address::repeat_byte(0x57), U256::ZERO)
                .clone_into_consensus()
                .into_inner();
            let encoded_len = envelope.encode_2718_len();
            let candidate = BasePooledTransaction::new(
                Recovered::new_unchecked(envelope, CANDIDATE_SENDER),
                encoded_len,
            )
            .with_validity_predicates(block_one_predicate());
            let candidate_hash = *candidate.hash();
            let provider = funded_provider(&[funding.sender()]);
            provider
                .add_account(CANDIDATE_SENDER, ExtendedAccount::new(0, U256::from(PARENT_BALANCE)));
            let (outcome, evicted) = build_recording_evictions(
                &provider,
                pool_payload_context(DENIM_TIMESTAMP),
                TestParkableTransactions::new(vec![funding, candidate]),
            );
            (
                included_tx_count(outcome),
                evicted == [candidate_hash],
                builder_rejections(&event_capture, candidate_hash),
            )
        };

        assert_eq!(build(PARENT_BALANCE), (2, false, vec![]));
        assert_eq!(
            build(PARENT_BALANCE / 2),
            (1, true, vec![("insufficient_funds".into(), true.into())])
        );
    }

    #[test]
    fn native_builder_expires_flashblock_index_predicates() {
        let event_capture = TransactionEventCapture::install();
        let transaction = pool_transaction_to(0, Address::repeat_byte(0x4e), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::FlashblockIndex {
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            }]);
        let sender = transaction.sender();
        let transaction_hash = *transaction.hash();

        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![transaction]),
            &[sender],
        ) else {
            panic!("Denim payload must freeze")
        };

        assert!(payload.block().body().transactions.is_empty());
        let event_types = event_capture
            .events()
            .into_iter()
            .filter(|event| event.tx_hash == Some(transaction_hash))
            .map(|event| event.event_type)
            .collect::<Vec<_>>();
        assert_eq!(event_types, [TransactionEventType::BuilderExpired]);
    }

    #[test]
    fn native_builder_skips_expired_block_predicates() {
        let transaction =
            pool_transaction(0).with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            }]);
        let sender = transaction.sender();

        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![transaction]),
            &[sender],
        ) else {
            panic!("Denim payload must freeze")
        };

        assert!(payload.block().body().transactions.is_empty());
    }

    #[test]
    fn manifest_precheck_applies_expiry_at_the_block_millisecond() {
        // Blocks are 200 ms apart, so several share a header second: the precheck must compare
        // the deadline against the block's exact millisecond time, as execution does.
        const MILLIS_PART: u16 = 400;
        let block_ms = DENIM_TIMESTAMP * 1_000 + u64::from(MILLIS_PART);
        let included = |deadline: UnixMillis| {
            let transaction = pool_transaction_to(0, Address::repeat_byte(0x8a), U256::ZERO);
            transaction.set_watch_manifest(WatchManifest::new(Address::ZERO, U256::ZERO, deadline));
            let provider = funded_provider(&[transaction.sender()]);
            provider.add_account(
                Predeploys::BASE_TIME,
                ExtendedAccount::new(0, U256::ZERO)
                    .with_bytecode(BaseTime::proxy_bytecode())
                    .extend_storage([
                        (
                            StorageKey::from(BaseTime::ADMIN_SLOT.to_be_bytes::<32>()),
                            U256::from_be_slice(Predeploys::PROXY_ADMIN.as_slice()),
                        ),
                        (
                            StorageKey::from(
                                BaseTime::TIMESTAMP_MILLIS_PART_SLOT.to_be_bytes::<32>(),
                            ),
                            U256::from(MILLIS_PART),
                        ),
                    ]),
            );
            let BuildOutcomeKind::Freeze(payload) =
                Builder::new(|_, _| TestParkableTransactions::new(vec![transaction]))
                    .build(
                        StateProviderDatabase::new((&provider).into_evm_state_provider()),
                        &provider,
                        Some(state_root_handle()),
                        pool_payload_context(DENIM_TIMESTAMP),
                    )
                    .expect("payload must build")
            else {
                panic!("Denim payload must freeze")
            };
            payload.block().body().transactions.len() == 1
        };

        assert!(
            !included(UnixMillis::from_millis(block_ms - 100)),
            "a deadline earlier in the same second has passed"
        );
        assert!(
            included(UnixMillis::from_millis(block_ms)),
            "a transaction is valid through its deadline millisecond"
        );
    }

    #[test]
    fn native_builder_promotes_transaction_after_watched_nonce_advances() {
        let trigger = pool_transaction_to(0, Address::repeat_byte(0x64), U256::ZERO);
        let gated = pool_transaction_to(0, Address::repeat_byte(0x65), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::Nonce {
                address: trigger.sender(),
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let funded_senders = [gated.sender(), trigger.sender()];
        let gated_hash = *gated.hash();
        let trigger_hash = *trigger.hash();

        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![gated, trigger]),
            &funded_senders,
        ) else {
            panic!("Denim payload must freeze")
        };

        let included_hashes = payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|transaction| *transaction.tx_hash())
            .collect::<Vec<_>>();
        assert_eq!(included_hashes, vec![trigger_hash, gated_hash]);
    }

    #[test]
    fn native_builder_promotes_transaction_after_predicate_state_changes() {
        let watched_address = Address::repeat_byte(0x44);
        let gated = pool_transaction_to(0, Address::repeat_byte(0x55), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::Balance {
                address: watched_address,
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let trigger = pool_transaction_to(0, watched_address, U256::ONE);
        let funded_senders = [gated.sender(), trigger.sender()];
        let gated_hash = *gated.hash();
        let trigger_hash = *trigger.hash();

        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            pool_payload_context(DENIM_TIMESTAMP),
            TestParkableTransactions::new(vec![gated, trigger]),
            &funded_senders,
        ) else {
            panic!("Denim payload must freeze")
        };

        let included_hashes = payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|transaction| *transaction.tx_hash())
            .collect::<Vec<_>>();
        assert_eq!(included_hashes, vec![trigger_hash, gated_hash]);
    }

    /// From Denim on, a native build that owns the dormancy index
    /// seals into the index the transactions still parked on a predicate when selection stopped:
    /// not one a commit woke but the exhausted evaluation budget left unchecked. Before Denim it
    /// never starts one.
    #[rstest::rstest]
    #[case::denim(DENIM_TIMESTAMP, None, Some(true))]
    #[case::rescan_budget_exhausted(DENIM_TIMESTAMP, Some(Duration::from_nanos(1)), Some(false))]
    #[case::before_denim(DENIM_TIMESTAMP - 1, None, None)]
    fn native_build_seals_its_parked_transactions_into_the_dormancy_index(
        #[case] timestamp: u64,
        #[case] predicate_eval_hard_cutoff: Option<Duration>,
        #[case] sealed_parked: Option<bool>,
    ) {
        let watched_address = Address::repeat_byte(0x4c);
        let blocker = ValidityPredicate::Balance {
            address: watched_address,
            op: ValidityOperator::Equal,
            value: U256::ONE,
        };
        let gated = pool_transaction_to(0, Address::repeat_byte(0x5d), U256::ZERO)
            .with_validity_predicates(vec![blocker.clone()]);
        // Wakes `gated` without satisfying it.
        let trigger = pool_transaction_to(0, watched_address, U256::from(2));
        let gated_hash = *gated.hash();
        let mut ctx = pool_payload_context(timestamp);
        if let Some(cutoff) = predicate_eval_hard_cutoff {
            ctx.builder_config.predicate_eval_hard_cutoff = cutoff;
        }
        let (parent, block_number) = (ctx.parent().hash(), ctx.parent().number + 1);
        let provider = funded_provider(&[gated.sender(), trigger.sender()]);
        let sealed = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&sealed);

        let outcome = Builder::new(|_, _| TestParkableTransactions::new(vec![gated, trigger]))
            .with_dormancy(move |begun_on, number, pre_selection, cutoff| {
                assert_eq!(
                    (begun_on, number, pre_selection.is_some()),
                    (parent, block_number, true)
                );
                Some(DormancyBuild::new(1, ValidityClock::new(cutoff), move |seal| {
                    record.lock().unwrap().extend(seal.map(|(hash, written, parked)| {
                        // The seal carries the block's writes, which settle the index.
                        assert!(written.state.contains_key(&watched_address));
                        (hash, parked)
                    }));
                }))
            })
            .build(
                StateProviderDatabase::new((&provider).into_evm_state_provider()),
                &provider,
                Some(state_root_handle()),
                ctx,
            )
            .expect("payload must build");

        let (BuildOutcomeKind::Better { payload } | BuildOutcomeKind::Freeze(payload)) = outcome
        else {
            panic!("expected a built payload, got {outcome:?}")
        };
        let expected = sealed_parked.map(|parked| {
            let parks = if parked { vec![(gated_hash, blocker)] } else { Vec::new() };
            (payload.block().hash(), parks)
        });
        assert_eq!(*sealed.lock().unwrap(), Vec::from_iter(expected));
    }

    /// A commit is charged to the predicate budget only when it wakes something. With a 1 ns budget
    /// and no evaluation before it, a validity transaction after a plain commit is still evaluated
    /// regardless of index ownership, but a dormancy wake defers it.
    #[rstest::rstest]
    #[case::non_owner_plain_commit(false, false, true)]
    #[case::dormancy_plain_commit(true, false, true)]
    #[case::dormancy_wake(true, true, false)]
    fn native_builder_charges_only_commits_that_wake_something(
        #[case] dormancy: bool,
        #[case] wakes: bool,
        #[case] evaluated: bool,
    ) {
        let matching =
            pool_transaction(0).with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let written = Address::repeat_byte(0x61);
        let plain = pool_transaction_to(0, written, U256::ONE);
        let provider = funded_provider(&[matching.sender(), plain.sender()]);
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP);
        ctx.builder_config.predicate_eval_hard_cutoff = Duration::from_nanos(1);
        let transactions = vec![plain.clone(), matching.clone()];

        let mut builder = Builder::new(move |_, _| {
            TestParkableTransactions::new(transactions).with_wake_on(wakes.then_some(written))
        });
        if dormancy {
            builder = builder.with_dormancy(|_, _, _, cutoff| {
                Some(DormancyBuild::new(1, ValidityClock::new(cutoff), |_| {}))
            });
        }
        let outcome = builder
            .build(
                StateProviderDatabase::new((&provider).into_evm_state_provider()),
                &provider,
                Some(state_root_handle()),
                ctx,
            )
            .expect("payload must build");

        let (BuildOutcomeKind::Better { payload } | BuildOutcomeKind::Freeze(payload)) = outcome
        else {
            panic!("expected a built payload, got {outcome:?}")
        };
        let included = payload.block().body().transactions.iter().map(|tx| tx.tx_hash());
        let expected =
            if evaluated { vec![*plain.hash(), *matching.hash()] } else { vec![*plain.hash()] };
        assert_eq!(included.collect::<Vec<_>>(), expected);
    }

    /// The builder gives its iterator the validity clock it charges, so a spent clock stops
    /// validity transactions at the iterator. The candidates behind the one that spent the clock
    /// are never pulled, however many the pool holds, and the standard transaction behind them is
    /// still included.
    #[test]
    fn native_builder_stops_validity_transactions_once_the_clock_is_spent() {
        let watched = Address::repeat_byte(0x71);
        let gated = (1..=16_u8)
            .map(|index| {
                pool_transaction_to(0, Address::with_last_byte(index), U256::ZERO)
                    .with_validity_predicates(vec![ValidityPredicate::Balance {
                        address: watched,
                        op: ValidityOperator::Equal,
                        value: U256::ONE,
                    }])
            })
            .collect::<Vec<_>>();
        let plain = pool_transaction_to(0, Address::repeat_byte(0x72), U256::ONE);
        let funded_senders = gated
            .iter()
            .chain([&plain])
            .map(|transaction| transaction.sender())
            .collect::<Vec<_>>();
        let (first_gated, plain_hash) = (*gated[0].hash(), *plain.hash());
        let calls = Arc::new(Mutex::new(IteratorCalls::default()));
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP);
        // Any charged work spends a zero cutoff, so the first evaluation does.
        ctx.builder_config.predicate_eval_hard_cutoff = Duration::ZERO;
        let transactions =
            TestParkableTransactions::new(gated.into_iter().chain([plain]).collect())
                .observed(Arc::clone(&calls));

        let BuildOutcomeKind::Freeze(payload) =
            build_parkable_pool_payload(ctx, transactions, &funded_senders)
        else {
            panic!("Denim payload must freeze")
        };

        let included = payload.block().body().transactions.iter().map(|tx| tx.tx_hash());
        assert_eq!(included.collect::<Vec<_>>(), vec![plain_hash]);
        assert_eq!(
            *calls.lock().unwrap(),
            IteratorCalls { pulled: vec![first_gated, plain_hash], wakes: 0, clocks: 1 }
        );
    }

    /// A build that owns the dormancy index asks for a dormancy wake after each commit only
    /// while its validity clock is open. Once the clock is spent the wake is skipped and left to
    /// the seal.
    #[rstest::rstest]
    #[case::open_clock(Duration::MAX, 1)]
    #[case::spent_clock(Duration::ZERO, 0)]
    fn native_builder_wakes_dormant_transactions_only_while_the_clock_is_open(
        #[case] cutoff: Duration,
        #[case] wakes: usize,
    ) {
        let gated = pool_transaction_to(0, Address::repeat_byte(0x73), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::Balance {
                address: Address::repeat_byte(0x74),
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let written = Address::repeat_byte(0x75);
        let plain = pool_transaction_to(0, written, U256::ONE);
        let provider = funded_provider(&[gated.sender(), plain.sender()]);
        let calls = Arc::new(Mutex::new(IteratorCalls::default()));
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP);
        ctx.builder_config.predicate_eval_hard_cutoff = cutoff;
        let transactions = TestParkableTransactions::new(vec![gated, plain])
            .with_wake_on(Some(written))
            .observed(Arc::clone(&calls));

        Builder::new(move |_, _| transactions)
            .with_dormancy(|_, _, _, cutoff| {
                Some(DormancyBuild::new(1, ValidityClock::new(cutoff), |_| {}))
            })
            .build(
                StateProviderDatabase::new((&provider).into_evm_state_provider()),
                &provider,
                Some(state_root_handle()),
                ctx,
            )
            .expect("payload must build");

        assert_eq!(calls.lock().unwrap().wakes, wakes);
    }

    /// Builds a gated transaction, a predicate-matching transaction, and two triggers that each
    /// change the gated one's watched balance, with a 1 ns evaluation budget. Returns the trigger
    /// hashes and the included hashes.
    fn build_with_exhausted_predicate_budget() -> ([TxHash; 2], Vec<TxHash>) {
        let watched_address = Address::repeat_byte(0x44);
        let gated = pool_transaction_to(0, Address::repeat_byte(0x55), U256::ZERO)
            .with_validity_predicates(vec![ValidityPredicate::Balance {
                address: watched_address,
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let matching =
            pool_transaction(1).with_validity_predicates(vec![ValidityPredicate::BlockNumber {
                op: ValidityOperator::Equal,
                value: U256::ONE,
            }]);
        let trigger = pool_transaction_to(0, watched_address, U256::ONE);
        let second_trigger = pool_transaction_to(0, watched_address, U256::from(2));
        let funded_senders =
            [gated.sender(), matching.sender(), trigger.sender(), second_trigger.sender()];
        let trigger_hashes = [*trigger.hash(), *second_trigger.hash()];
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP);
        ctx.builder_config.predicate_eval_hard_cutoff = Duration::from_nanos(1);

        let BuildOutcomeKind::Freeze(payload) = build_parkable_pool_payload(
            ctx,
            TestParkableTransactions::new(vec![gated, matching, trigger, second_trigger]),
            &funded_senders,
        ) else {
            panic!("Denim payload must freeze")
        };

        let included_hashes = payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|transaction| transaction.tx_hash())
            .collect::<Vec<_>>();
        (trigger_hashes, included_hashes)
    }

    #[test]
    fn native_builder_bounds_initial_and_rescan_predicate_evaluation() {
        let (trigger_hashes, included_hashes) = build_with_exhausted_predicate_budget();
        assert_eq!(included_hashes, trigger_hashes);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn native_builder_counts_validity_evaluation_outcomes() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, build_with_exhausted_predicate_budget);

        let rendered = handle.render();
        // Both triggers change the gated transaction's balance, but the first drops it from the
        // index unchecked, so the second does not wake it again.
        for outcome in ["not_satisfied", "budget_exhausted", "rescan_budget_exhausted"] {
            assert!(
                rendered.contains(&format!(
                    r#"validity_predicate_evaluations_total{{outcome="{outcome}"}} 1"#
                )),
                "{outcome} missing from:\n{rendered}"
            );
        }
        assert!(!rendered.contains(r#"outcome="matched""#));
    }

    #[test]
    fn cancellation_takes_precedence_over_finalization() {
        let ctx = pool_payload_context(DENIM_TIMESTAMP);
        ctx.cancel.request_finalization();
        drop(ctx.cancel.clone());

        assert!(matches!(
            build_pool_payload(ctx, NoopPayloadTransactions::<PooledCandidate>::default()),
            BuildOutcomeKind::Cancelled
        ));
    }

    #[test]
    fn cancelled_ctx_stops_witness() {
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.config.attributes.transactions = vec![sequencer_attribute_tx(&pool_transaction(0))];
        drop(ctx.cancel.clone());

        let err = Builder::new(|_, _| NoopPayloadTransactions::<BasePooledTransaction>::default())
            .witness(
                funded_provider(&[pool_transaction(0).sender()]),
                NoopProvider::default(),
                &ctx,
                u64::MAX,
            )
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
    }

    #[test]
    fn witness_bounds_caller_gas_limit() {
        let mut ctx = pool_payload_context(ChainConfig::MAINNET.regolith_timestamp);
        // With `no_tx_pool`, a nonce gap fails the block once it executes, so accepted requests
        // surface as a nonce error instead of reaching witness generation, which the test
        // provider lacks.
        ctx.config.attributes.no_tx_pool = true;
        ctx.config.attributes.transactions = vec![sequencer_attribute_tx(&pool_transaction(1))];
        let witness = |ctx: &BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
                       headers: &MockEthProvider<BasePrimitives>,
                       gas_cap| {
            Builder::new(|_, _| NoopPayloadTransactions::<BasePooledTransaction>::default())
                .witness(funded_provider(&[]), headers.clone(), ctx, gas_cap)
                .unwrap_err()
                .to_string()
        };
        let headers = MockEthProvider::<BasePrimitives>::new();

        // The parent's gas limit (30M) is always allowed, even above a smaller cap.
        let err = witness(&ctx, &headers, 1);
        assert!(err.contains("nonce"), "{err}");

        ctx.config.attributes.gas_limit = Some(60_000_000);
        let err = witness(&ctx, &headers, 59_999_999);
        assert!(err.contains("block gas limit 60000000 exceeds the gas cap 59999999"), "{err}");
        let err = witness(&ctx, &headers, 60_000_000);
        assert!(err.contains("nonce"), "{err}");
        // A zero cap is uncapped.
        let err = witness(&ctx, &headers, 0);
        assert!(err.contains("nonce"), "{err}");

        // The gas limit of the node's own block at this height is allowed, as after a gas limit
        // increase.
        let child = Header { number: 1, gas_limit: 60_000_000, ..Default::default() };
        headers.add_header(child.hash_slow(), child);
        let err = witness(&ctx, &headers, 1);
        assert!(err.contains("nonce"), "{err}");
        ctx.config.attributes.gas_limit = Some(60_000_001);
        let err = witness(&ctx, &headers, 1);
        assert!(err.contains("block gas limit 60000001 exceeds the gas cap 30000000"), "{err}");
    }

    #[test]
    fn witness_counts_forced_deposits_against_the_block_gas_limit() {
        const BLOCK_GAS_LIMIT: u64 = 30_000_000;
        let regolith = ChainConfig::MAINNET.regolith_timestamp;
        let mut ctx = pool_payload_context(regolith - 1);
        ctx.config.attributes.no_tx_pool = true;
        ctx.config.attributes.gas_limit = Some(BLOCK_GAS_LIMIT);
        let deposit = |gas_limit| {
            let tx = BaseTxEnvelope::from(TxDeposit {
                from: Address::repeat_byte(1),
                to: TxKind::Call(Address::repeat_byte(2)),
                gas_limit,
                ..Default::default()
            });
            WithEncoded::new(tx.encoded_2718().into(), tx)
        };
        // Accepted blocks end at a nonce gap after the deposit, before witness generation, which
        // the test provider lacks.
        let witness = |ctx: &mut BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
                       deposit_gas_limit| {
            ctx.config.attributes.transactions =
                vec![deposit(deposit_gas_limit), sequencer_attribute_tx(&pool_transaction(1))];
            Builder::new(|_, _| NoopPayloadTransactions::<BasePooledTransaction>::default())
                .witness(funded_provider(&[]), NoopProvider::default(), ctx, u64::MAX)
                .unwrap_err()
                .to_string()
        };

        // One second before Regolith, deposits would not count against the block gas limit.
        let err = witness(&mut ctx, BLOCK_GAS_LIMIT + 1);
        assert!(
            err.contains(&format!("deposit gas is not accounted at timestamp {}", regolith - 1)),
            "{err}"
        );

        ctx.config.attributes.payload_attributes.timestamp = regolith;
        let err = witness(&mut ctx, BLOCK_GAS_LIMIT + 1);
        assert!(
            err.contains(
                "transaction gas limit 30000001 is more than blocks available gas 30000000"
            ),
            "{err}"
        );
        let err = witness(&mut ctx, BLOCK_GAS_LIMIT);
        assert!(err.contains("nonce"), "{err}");
    }

    #[derive(Debug)]
    struct MapProvider(Mutex<HashMap<TxHash, MeterBundleResponse>>);

    impl MeteringProvider for MapProvider {
        fn get(&self, tx_hash: &TxHash) -> Option<Arc<MeterBundleResponse>> {
            self.0.lock().unwrap().get(tx_hash).cloned().map(Arc::new)
        }

        fn remove(&self, tx_hashes: &[TxHash]) {
            let mut samples = self.0.lock().unwrap();
            for tx_hash in tx_hashes {
                samples.remove(tx_hash);
            }
        }
    }

    fn cpu_schedule(
        block_limit: u64,
        transaction_limit: Option<u64>,
        dry_run: bool,
    ) -> ResourceMeteringSchedule {
        ResourceMeteringSchedule::new(vec![ResourceMeteringDimension {
            name: "cpu".to_string(),
            block_limit,
            transaction_limit: transaction_limit.unwrap_or(block_limit),
            base_gas_weight: 1,
            operations: Vec::new(),
            dry_run,
        }])
    }

    fn metering_config(
        schedule: ResourceMeteringSchedule,
        provider: SharedMeteringProvider,
    ) -> ResourceMeteringConfig {
        ResourceMeteringConfig {
            enabled: true,
            schedule: Arc::new(schedule.compile().unwrap()),
            provider,
        }
    }

    fn meter_for(tx_hash: TxHash, gas_used: u64) -> MeterBundleResponse {
        MeterBundleResponse {
            results: vec![TransactionResult {
                coinbase_diff: Default::default(),
                eth_sent_to_coinbase: Default::default(),
                from_address: Default::default(),
                gas_fees: Default::default(),
                gas_price: Default::default(),
                gas_used,
                to_address: None,
                tx_hash,
                value: Default::default(),
                execution_time_us: 0,
                opcode_gas: Vec::new(),
            }],
            ..Default::default()
        }
    }

    fn overflowing_schedule() -> ResourceMeteringSchedule {
        ResourceMeteringSchedule::new(vec![ResourceMeteringDimension {
            name: "cpu".to_string(),
            block_limit: 1,
            transaction_limit: 1,
            base_gas_weight: u64::MAX,
            operations: vec![ResourceMeteringOperation {
                name: "SSTORE".to_string(),
                gas_used_weight: u64::MAX,
                count_cost: 0,
            }],
            dry_run: false,
        }])
    }

    fn overflowing_meter(tx_hash: TxHash) -> MeterBundleResponse {
        MeterBundleResponse {
            results: vec![TransactionResult {
                coinbase_diff: Default::default(),
                eth_sent_to_coinbase: Default::default(),
                from_address: Default::default(),
                gas_fees: Default::default(),
                gas_price: Default::default(),
                gas_used: u64::MAX,
                to_address: None,
                tx_hash,
                value: Default::default(),
                execution_time_us: 0,
                opcode_gas: vec![OpcodeGas {
                    contract_address: Default::default(),
                    opcode: "SSTORE".to_string(),
                    count: 1,
                    gas_used: u64::MAX,
                }],
            }],
            ..Default::default()
        }
    }

    fn pool_scan_outcome(
        resource_metering: ResourceMeteringConfig,
        tx: BasePooledTransaction,
        evicted: Arc<Mutex<Vec<TxHash>>>,
        invalid: Arc<Mutex<Vec<(Address, u64)>>>,
    ) -> BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>> {
        pool_scan_outcomes(resource_metering, vec![tx], evicted, invalid)
    }

    fn pool_scan_outcomes(
        resource_metering: ResourceMeteringConfig,
        txs: Vec<BasePooledTransaction>,
        evicted: Arc<Mutex<Vec<TxHash>>>,
        invalid: Arc<Mutex<Vec<(Address, u64)>>>,
    ) -> BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>> {
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.builder_config.resource_metering = resource_metering;
        let transactions = TestParkableTransactions::recording(txs, invalid);
        build_pool_payload_with(ctx, transactions, move |hashes| {
            evicted.lock().unwrap().extend(hashes);
        })
    }

    fn included_tx_count(
        outcome: BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>>,
    ) -> usize {
        match outcome {
            BuildOutcomeKind::Better { payload } | BuildOutcomeKind::Freeze(payload) => {
                payload.block().body().transactions.len()
            }
            other => panic!("expected a built payload, got {other:?}"),
        }
    }

    #[test]
    fn predicted_transaction_scope_exclude_evicts_from_pool() {
        let tx = pool_transaction(0);
        let tx_hash = *tx.hash();
        let provider: SharedMeteringProvider =
            Arc::new(MapProvider(Mutex::new(HashMap::from([(
                tx_hash,
                meter_for(tx_hash, 21_000),
            )]))));
        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome = pool_scan_outcome(
            metering_config(cpu_schedule(1_000_000, Some(100), false), provider),
            tx,
            Arc::clone(&evicted),
            Arc::clone(&invalid),
        );

        assert_eq!(included_tx_count(outcome), 0);
        assert_eq!(*evicted.lock().unwrap(), vec![tx_hash]);
        assert_eq!(invalid.lock().unwrap().len(), 1);
    }

    #[test]
    fn executed_transaction_scope_exclude_evicts_from_pool() {
        let tx = pool_transaction(0);
        let tx_hash = *tx.hash();
        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome = pool_scan_outcome(
            metering_config(
                cpu_schedule(1_000_000, Some(100), false),
                Arc::new(NoopMeteringProvider),
            ),
            tx,
            Arc::clone(&evicted),
            Arc::clone(&invalid),
        );

        assert_eq!(included_tx_count(outcome), 0);
        assert_eq!(*evicted.lock().unwrap(), vec![tx_hash]);
        assert_eq!(invalid.lock().unwrap().len(), 1);
    }

    /// A parent state where the sender of `pool_transaction(0)` has already used nonce 0 and
    /// `funded_senders` hold the maximum balance.
    fn advanced_sender_provider(funded_senders: &[Address]) -> MockEthProvider {
        let provider = funded_provider(funded_senders);
        provider.add_account(pool_transaction(0).sender(), ExtendedAccount::new(1, U256::MAX));
        provider
    }

    fn build_over_with_eviction(
        provider: &MockEthProvider,
        ctx: BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
        txs: Vec<BasePooledTransaction>,
    ) -> (BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>>, Vec<TxHash>, Vec<TxHash>) {
        let rejected = Arc::new(Mutex::new(Vec::new()));
        let stale = Arc::new(Mutex::new(Vec::new()));
        let transactions =
            TestParkableTransactions::recording(txs, Arc::new(Mutex::new(Vec::new())));
        let outcome = Builder::new(|_, _| transactions)
            .with_permanent_eviction({
                let rejected = Arc::clone(&rejected);
                move |hashes| rejected.lock().unwrap().extend(hashes)
            })
            .with_nonce_too_low_eviction({
                let stale = Arc::clone(&stale);
                move |hashes| stale.lock().unwrap().extend(hashes)
            })
            .build(
                StateProviderDatabase::new(provider.into_evm_state_provider()),
                provider,
                Some(state_root_handle()),
                ctx,
            )
            .expect("payload must build");
        let rejected = rejected.lock().unwrap().clone();
        let stale = stale.lock().unwrap().clone();
        (outcome, rejected, stale)
    }

    #[test]
    fn nonce_too_low_transaction_is_pruned_but_not_cached() {
        let stale = pool_transaction(0);
        let stale_hash = *stale.hash();
        let valid = pool_transaction_to(0, Address::repeat_byte(0x22), U256::ZERO);
        let provider = advanced_sender_provider(&[valid.sender()]);
        let ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        let cache = ctx.builder_config.rejection_cache.clone();
        let (outcome, rejected, evicted) =
            build_over_with_eviction(&provider, ctx, vec![stale, valid]);

        // A valid transaction in the same build is included and not evicted.
        assert_eq!(included_tx_count(outcome), 1);
        assert_eq!(evicted, vec![stale_hash]);
        assert!(rejected.is_empty());
        assert!(!cache.is_rejected(&stale_hash));

        // Once the sender is back at nonce 0, a later job sharing the cache includes it.
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.builder_config.rejection_cache = cache;
        let transactions = TestParkableTransactions::recording(
            vec![pool_transaction(0)],
            Arc::new(Mutex::new(Vec::new())),
        );
        let outcome = build_pool_payload_with(ctx, transactions, |_| {});
        assert_eq!(included_tx_count(outcome), 1);
    }

    #[test]
    fn nonce_and_resource_rejections_use_their_own_eviction_and_are_unmetered() {
        let stale = pool_transaction(0);
        let over_budget = pool_transaction(1);
        let stale_hash = *stale.hash();
        let over_budget_hash = *over_budget.hash();
        // The stale sample fits the per-transaction budget, so that transaction reaches execution
        // and fails the nonce check; the other sample exceeds it before execution.
        let samples = Arc::new(MapProvider(Mutex::new(HashMap::from([
            (stale_hash, meter_for(stale_hash, 50)),
            (over_budget_hash, meter_for(over_budget_hash, 21_000)),
        ]))));
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.builder_config.resource_metering = metering_config(
            cpu_schedule(1_000_000, Some(100), false),
            Arc::clone(&samples) as SharedMeteringProvider,
        );
        let cache = ctx.builder_config.rejection_cache.clone();
        let (outcome, rejected, evicted) =
            build_over_with_eviction(&advanced_sender_provider(&[]), ctx, vec![stale, over_budget]);

        assert_eq!(included_tx_count(outcome), 0);
        assert_eq!(rejected, vec![over_budget_hash]);
        assert_eq!(evicted, vec![stale_hash]);
        assert!(samples.0.lock().unwrap().is_empty());
        assert!(cache.is_rejected(&over_budget_hash));
        assert!(!cache.is_rejected(&stale_hash));
    }

    #[test]
    fn nonce_used_only_in_this_build_is_not_pruned() {
        // The sender's nonce 0 is used by the first transaction in this build, so the second
        // transaction at nonce 0 fails against the in-build state but not the parent state.
        let fresh_sender = Address::repeat_byte(0xa1);
        let first = pool_transaction_from(fresh_sender, 0, U256::ZERO);
        let same_nonce = pool_transaction_from(fresh_sender, 0, U256::from(1));
        // This sender's parent nonce is 1; its nonce-1 transaction runs first in this build, and
        // its nonce-0 transaction was already used before it.
        let advanced_sender = Address::repeat_byte(0xa2);
        let advanced = pool_transaction_from(advanced_sender, 1, U256::ZERO);
        let used = pool_transaction_from(advanced_sender, 0, U256::ZERO);
        let used_hash = *used.hash();
        let provider = funded_provider(&[fresh_sender]);
        provider.add_account(advanced_sender, ExtendedAccount::new(1, U256::MAX));
        let (outcome, rejected, evicted) = build_over_with_eviction(
            &provider,
            pool_payload_context(DENIM_TIMESTAMP - 1),
            vec![first, same_nonce, advanced, used],
        );

        assert_eq!(included_tx_count(outcome), 2);
        assert!(rejected.is_empty());
        assert_eq!(evicted, vec![used_hash]);
    }

    #[test]
    fn nonce_too_low_tx_is_recorded_only_with_transition_tracking() {
        let sender = Address::repeat_byte(0xa5);
        let mut info = ExecutionInfo::new();

        // Without bundle tracking the build cannot tell an in-block nonce rise from a used
        // parent nonce, so it keeps the transaction.
        assert!(!info.record_nonce_too_low_tx(B256::repeat_byte(1), sender, 0, None));
        assert!(info.nonce_too_low_txs.is_empty());

        // Tracked and untouched in this block: the parent state used the nonce.
        let untouched = super::BlockAccountDeltas::default();
        assert!(info.record_nonce_too_low_tx(B256::repeat_byte(2), sender, 0, Some(&untouched)));
        assert_eq!(info.nonce_too_low_txs, vec![B256::repeat_byte(2)]);
    }

    #[test]
    fn nonce_too_low_validity_transaction_is_skipped_but_not_pruned() {
        // The pool can hold this sender's nonce 1 as queued, reachable only behind the validity
        // transaction at the used nonce 0. Pruning the validity transaction would strand it.
        // The transfer values keep these hashes apart from other tests' transactions.
        let lane_sender = Address::repeat_byte(0xa3);
        let stale_validity = pool_transaction_from(lane_sender, 0, U256::from(7))
            .with_validity_predicates(block_one_predicate());
        let descendant = pool_transaction_from(lane_sender, 1, U256::from(7));
        let stale_sender = Address::repeat_byte(0xa4);
        let stale_standard = pool_transaction_from(stale_sender, 0, U256::from(8));
        let stale_standard_hash = *stale_standard.hash();
        let provider = funded_provider(&[]);
        for sender in [lane_sender, stale_sender] {
            provider.add_account(sender, ExtendedAccount::new(1, U256::MAX));
        }
        let (outcome, rejected, evicted) = build_over_with_eviction(
            &provider,
            pool_payload_context(DENIM_TIMESTAMP),
            vec![stale_validity, descendant, stale_standard],
        );

        assert_eq!(included_tx_count(outcome), 1);
        assert!(rejected.is_empty());
        assert_eq!(evicted, vec![stale_standard_hash]);
    }

    #[test]
    fn block_scope_exclude_skips_scan_without_pool_eviction() {
        let first = pool_transaction(0);
        let second = pool_transaction(1);
        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        // Own cost (~21_000) is ≤ block_limit so an omitted transaction limit still
        // classifies the second tx as block-scope after the first fills the budget.
        let outcome = pool_scan_outcomes(
            metering_config(cpu_schedule(30_000, None, false), Arc::new(NoopMeteringProvider)),
            vec![first, second],
            Arc::clone(&evicted),
            Arc::clone(&invalid),
        );

        assert_eq!(included_tx_count(outcome), 1);
        assert!(evicted.lock().unwrap().is_empty());
        assert_eq!(invalid.lock().unwrap().len(), 1);
    }

    #[test]
    fn predicted_block_scope_exclude_skips_scan_without_pool_eviction() {
        let first = pool_transaction(0);
        let second = pool_transaction(1);
        let first_hash = *first.hash();
        let second_hash = *second.hash();
        let provider: SharedMeteringProvider = Arc::new(MapProvider(Mutex::new(HashMap::from([
            (first_hash, meter_for(first_hash, 21_000)),
            (second_hash, meter_for(second_hash, 21_000)),
        ]))));
        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome = pool_scan_outcomes(
            metering_config(cpu_schedule(30_000, None, false), provider),
            vec![first, second],
            Arc::clone(&evicted),
            Arc::clone(&invalid),
        );

        assert_eq!(included_tx_count(outcome), 1);
        assert!(evicted.lock().unwrap().is_empty());
        assert_eq!(invalid.lock().unwrap().len(), 1);
    }

    #[test]
    fn dry_run_transaction_scope_does_not_evict() {
        let tx = pool_transaction(0);
        let tx_hash = *tx.hash();
        let provider: SharedMeteringProvider =
            Arc::new(MapProvider(Mutex::new(HashMap::from([(
                tx_hash,
                meter_for(tx_hash, 21_000),
            )]))));
        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome = pool_scan_outcome(
            metering_config(cpu_schedule(1_000_000, Some(100), true), provider),
            tx,
            Arc::clone(&evicted),
            Arc::clone(&invalid),
        );

        assert_eq!(included_tx_count(outcome), 1);
        assert!(evicted.lock().unwrap().is_empty());
        assert!(invalid.lock().unwrap().is_empty());
    }

    #[test]
    fn calculation_failure_does_not_evict() {
        let tx = pool_transaction(0);
        let tx_hash = *tx.hash();
        let provider: SharedMeteringProvider =
            Arc::new(MapProvider(Mutex::new(HashMap::from([(
                tx_hash,
                overflowing_meter(tx_hash),
            )]))));
        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome = pool_scan_outcome(
            metering_config(overflowing_schedule(), provider),
            tx,
            Arc::clone(&evicted),
            Arc::clone(&invalid),
        );

        assert_eq!(included_tx_count(outcome), 1);
        assert!(evicted.lock().unwrap().is_empty());
        assert!(invalid.lock().unwrap().is_empty());
    }

    fn pool_scan_with_ctx(
        ctx: BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
        tx: BasePooledTransaction,
        evicted: Arc<Mutex<Vec<TxHash>>>,
        invalid: Arc<Mutex<Vec<(Address, u64)>>>,
    ) -> BuildOutcomeKind<crate::BaseBuiltPayload<BasePrimitives>> {
        let transactions = TestParkableTransactions::recording(vec![tx], invalid);
        build_pool_payload_with(ctx, transactions, move |hashes| {
            evicted.lock().unwrap().extend(hashes);
        })
    }

    #[test]
    fn rejected_hash_skipped_on_subsequent_job_even_if_in_pool() {
        let tx = pool_transaction(0);
        let tx_hash = *tx.hash();
        let provider: SharedMeteringProvider =
            Arc::new(MapProvider(Mutex::new(HashMap::from([(
                tx_hash,
                meter_for(tx_hash, 21_000),
            )]))));
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.builder_config.resource_metering =
            metering_config(cpu_schedule(1_000_000, Some(100), false), provider);
        let cache = ctx.builder_config.rejection_cache.clone();

        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome =
            pool_scan_with_ctx(ctx, tx.clone(), Arc::clone(&evicted), Arc::clone(&invalid));

        assert_eq!(included_tx_count(outcome), 0);
        assert_eq!(*evicted.lock().unwrap(), vec![tx_hash]);
        assert!(cache.is_rejected(&tx_hash));

        // Later job: the tx is in the iterator again (P2P re-insert). Metering is
        // fail-open without a sample, so a skip must come from the shared cache.
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.builder_config.rejection_cache = cache;
        ctx.builder_config.resource_metering = metering_config(
            cpu_schedule(1_000_000, Some(100), false),
            Arc::new(NoopMeteringProvider),
        );
        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome = pool_scan_with_ctx(ctx, tx, Arc::clone(&evicted), Arc::clone(&invalid));

        assert_eq!(included_tx_count(outcome), 0);
        assert!(evicted.lock().unwrap().is_empty());
        assert_eq!(invalid.lock().unwrap().len(), 1);
    }

    #[test]
    fn block_scope_exclude_is_not_cached() {
        let first = pool_transaction(0);
        let second = pool_transaction(1);
        let second_hash = *second.hash();
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.builder_config.resource_metering =
            metering_config(cpu_schedule(30_000, None, false), Arc::new(NoopMeteringProvider));
        let cache = ctx.builder_config.rejection_cache.clone();

        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let transactions = TestParkableTransactions::recording(vec![first, second], invalid);
        let outcome = build_pool_payload_with(ctx, transactions, {
            let evicted = Arc::clone(&evicted);
            move |hashes| {
                evicted.lock().unwrap().extend(hashes);
            }
        });

        assert_eq!(included_tx_count(outcome), 1);
        assert!(evicted.lock().unwrap().is_empty());
        assert!(!cache.is_rejected(&second_hash));
    }

    #[test]
    fn dry_run_transaction_scope_is_not_cached() {
        let tx = pool_transaction(0);
        let tx_hash = *tx.hash();
        let provider: SharedMeteringProvider =
            Arc::new(MapProvider(Mutex::new(HashMap::from([(
                tx_hash,
                meter_for(tx_hash, 21_000),
            )]))));
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.builder_config.resource_metering =
            metering_config(cpu_schedule(1_000_000, Some(100), true), provider);
        let cache = ctx.builder_config.rejection_cache.clone();

        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome = pool_scan_with_ctx(ctx, tx, Arc::clone(&evicted), Arc::clone(&invalid));

        assert_eq!(included_tx_count(outcome), 1);
        assert!(evicted.lock().unwrap().is_empty());
        assert!(!cache.is_rejected(&tx_hash));
    }

    #[test]
    fn calculation_failure_is_not_cached() {
        let tx = pool_transaction(0);
        let tx_hash = *tx.hash();
        let provider: SharedMeteringProvider =
            Arc::new(MapProvider(Mutex::new(HashMap::from([(
                tx_hash,
                overflowing_meter(tx_hash),
            )]))));
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.builder_config.resource_metering = metering_config(overflowing_schedule(), provider);
        let cache = ctx.builder_config.rejection_cache.clone();

        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome = pool_scan_with_ctx(ctx, tx, Arc::clone(&evicted), Arc::clone(&invalid));

        assert_eq!(included_tx_count(outcome), 1);
        assert!(evicted.lock().unwrap().is_empty());
        assert!(!cache.is_rejected(&tx_hash));
    }

    fn sequencer_attribute_tx(tx: &BasePooledTransaction) -> WithEncoded<BaseTxEnvelope> {
        let encoded = tx.encoded_2718().clone();
        let envelope = tx.clone_into_consensus().into_inner();
        WithEncoded::new(encoded, envelope)
    }

    fn meter_with_sstore(tx_hash: TxHash, gas_used: u64, sstore_count: u64) -> MeterBundleResponse {
        MeterBundleResponse {
            results: vec![TransactionResult {
                coinbase_diff: Default::default(),
                eth_sent_to_coinbase: Default::default(),
                from_address: Default::default(),
                gas_fees: Default::default(),
                gas_price: Default::default(),
                gas_used,
                to_address: None,
                tx_hash,
                value: Default::default(),
                execution_time_us: 0,
                opcode_gas: vec![OpcodeGas {
                    contract_address: Default::default(),
                    opcode: "SSTORE".to_string(),
                    count: sstore_count,
                    gas_used: 0,
                }],
            }],
            ..Default::default()
        }
    }

    fn cpu_schedule_with_sstore(
        block_limit: u64,
        transaction_limit: Option<u64>,
        sstore_count_cost: u64,
    ) -> ResourceMeteringSchedule {
        ResourceMeteringSchedule::new(vec![ResourceMeteringDimension {
            name: "cpu".to_string(),
            block_limit,
            transaction_limit: transaction_limit.unwrap_or(block_limit),
            base_gas_weight: 1,
            operations: vec![ResourceMeteringOperation {
                name: "SSTORE".to_string(),
                gas_used_weight: 0,
                count_cost: sstore_count_cost,
            }],
            dry_run: false,
        }])
    }

    #[test]
    fn sequencer_over_budget_is_included_and_counted_against_mempool() {
        let sequencer = pool_transaction(0);
        let mempool = pool_transaction(1);
        let sequencer_hash = *sequencer.hash();
        let provider: SharedMeteringProvider =
            Arc::new(MapProvider(Mutex::new(HashMap::from([(
                sequencer_hash,
                meter_with_sstore(sequencer_hash, 21_000, 3),
            )]))));
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.config.attributes.transactions = vec![sequencer_attribute_tx(&sequencer)];
        // Sequencer cost is 21_000 + 3 * 10_000 = 51_000, which exceeds block_limit.
        // Mempool cost is ~21_000, which would fit an empty block.
        ctx.builder_config.resource_metering =
            metering_config(cpu_schedule_with_sstore(40_000, None, 10_000), provider);

        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let transactions = TestParkableTransactions::recording(vec![mempool], Arc::clone(&invalid));
        let outcome = build_pool_payload_with(ctx, transactions, {
            let evicted = Arc::clone(&evicted);
            move |hashes| {
                evicted.lock().unwrap().extend(hashes);
            }
        });

        let payload = match outcome {
            BuildOutcomeKind::Better { payload } | BuildOutcomeKind::Freeze(payload) => payload,
            other => panic!("expected a built payload, got {other:?}"),
        };
        let hashes: Vec<_> =
            payload.block().body().transactions.iter().map(|tx| *tx.tx_hash()).collect();
        assert_eq!(hashes, vec![sequencer_hash]);
        assert!(evicted.lock().unwrap().is_empty());
        assert_eq!(invalid.lock().unwrap().len(), 1);
    }

    #[test]
    fn executed_throttle_discards_state_and_usage() {
        let tx = pool_transaction(0);
        let sender = tx.sender();
        let mut ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        ctx.builder_config.resource_metering = metering_config(
            cpu_schedule(1_000_000, Some(100), false),
            Arc::new(NoopMeteringProvider),
        );
        let provider = funded_provider(&[sender]);
        let mut builder = ctx
            .block_builder(StateProviderDatabase::new((&provider).into_evm_state_provider()))
            .expect("block builder");
        builder.apply_pre_execution_changes().expect("pre-execution changes");
        let mut info = ctx.execute_sequencer_transactions(&mut builder).expect("sequencer");
        let usage_before = info.resource_metering_usage.clone();
        let nonce_before = builder
            .evm_mut()
            .state_db_mut()
            .get_account(&sender)
            .ok()
            .flatten()
            .map(|account| account.nonce)
            .unwrap_or(0);

        let invalid = Arc::new(Mutex::new(Vec::new()));
        let transactions = TestParkableTransactions::recording(vec![tx], invalid);
        ctx.execute_best_transactions(&mut info, &mut builder, transactions, None)
            .expect("mempool scan");
        let nonce_after = builder
            .evm_mut()
            .state_db_mut()
            .get_account(&sender)
            .ok()
            .flatten()
            .map(|account| account.nonce)
            .unwrap_or(0);

        assert_eq!(info.resource_metering_usage, usage_before);
        assert_eq!(nonce_after, nonce_before);
        assert_eq!(info.cumulative_gas_used, 0);
        assert!(!info.permanently_rejected_txs.is_empty());
    }

    #[test]
    fn da_footprint_gas_scalar_db_error_aborts_best_transactions() {
        #[derive(Debug)]
        struct FailingL1BlockStorageDb;

        impl evm2::evm::Database for FailingL1BlockStorageDb {
            type Error = reth_provider::ProviderError;

            fn get_account(
                &mut self,
                address: &Address,
            ) -> Result<Option<evm2::evm::AccountInfo>, Self::Error> {
                if *address == Predeploys::L1_BLOCK_INFO {
                    return Ok(Some(evm2::evm::AccountInfo::default()));
                }
                Ok(None)
            }

            fn get_code_by_hash(
                &mut self,
                _code_hash: &B256,
            ) -> Result<evm2::bytecode::Bytecode, Self::Error> {
                Ok(evm2::bytecode::Bytecode::default())
            }

            fn get_storage(&mut self, address: &Address, slot: &U256) -> Result<U256, Self::Error> {
                if *address == Predeploys::L1_BLOCK_INFO
                    && *slot == L1Block::OPERATOR_FEE_SCALARS_SLOT
                {
                    return Err(reth_provider::ProviderError::BestBlockNotFound);
                }
                Ok(U256::ZERO)
            }

            fn get_block_hash(&mut self, _number: &U256) -> Result<B256, Self::Error> {
                Ok(B256::ZERO)
            }
        }

        // Use a post-Jovian timestamp so `BaseFeature::DaFootprint` is active on `base_mainnet`.
        let mut ctx = pool_payload_context(2_000_000_000);
        ctx.config.attributes.min_base_fee = Some(0);
        ctx.config.attributes.eip_1559_params = Some(Default::default());
        let mut builder = ctx.block_builder(FailingL1BlockStorageDb).expect("block builder");
        let mut info = ExecutionInfo::new();
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let transactions = TestParkableTransactions::recording(vec![], invalid);

        let err = ctx
            .execute_best_transactions(&mut info, &mut builder, transactions, None)
            .expect_err("L1Block storage failure must abort best-transaction execution");
        assert!(
            matches!(err, reth_payload_builder::PayloadBuilderError::Other(_)),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn base_invalid_tx_error_skips_pool_tx_without_aborting_payload() {
        let underfunded_sender = Address::repeat_byte(0xb1);
        let valid_sender = Address::repeat_byte(0xb2);
        let underfunded_tx = pool_transaction_from(underfunded_sender, 0, U256::ZERO);
        let valid_tx = pool_transaction_from(valid_sender, 0, U256::ZERO);

        let provider = funded_provider(&[valid_sender]);
        // Give `underfunded_sender` enough balance for execution gas, but less than the L1 data
        // fee configured on `L1Block`, so execution rejects it with `BaseInvalidTxError`.
        provider.add_account(
            underfunded_sender,
            ExtendedAccount::new(0, U256::from(100_000_000_000_000u128)),
        );
        // Configure non-zero L1 base fee and Ecotone base-fee scalar so L1 fee exceeds 1e14 wei.
        let mut scalars = [0u8; 32];
        scalars[24..28].copy_from_slice(&1_000_000u32.to_be_bytes());
        provider.add_account(
            Predeploys::L1_BLOCK_INFO,
            ExtendedAccount::new(0, U256::ZERO).extend_storage([
                (
                    StorageKey::from(L1Block::L1_BASE_FEE_SLOT.to_be_bytes::<32>()),
                    U256::from(1_000_000_000_000u64),
                ),
                (
                    StorageKey::from(L1Block::ECOTONE_L1_FEE_SCALARS_SLOT.to_be_bytes::<32>()),
                    U256::from_be_bytes(scalars),
                ),
            ]),
        );

        let ctx = pool_payload_context(DENIM_TIMESTAMP - 1);
        let mut builder = ctx
            .block_builder(StateProviderDatabase::new((&provider).into_evm_state_provider()))
            .expect("block builder");
        builder.apply_pre_execution_changes().expect("pre-execution changes");
        let mut info = ctx.execute_sequencer_transactions(&mut builder).expect("sequencer");
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let transactions = TestParkableTransactions::recording(
            vec![underfunded_tx, valid_tx],
            Arc::clone(&invalid),
        );

        let cancelled = ctx
            .execute_best_transactions(&mut info, &mut builder, transactions, None)
            .expect("BaseInvalidTxError must skip the failing tx rather than aborting");
        assert!(cancelled.is_none());
        assert_eq!(invalid.lock().unwrap().as_slice(), &[(underfunded_sender, 0)]);
        assert_eq!(info.cumulative_gas_used, 21_000);
    }

    #[test]
    fn check_simulated_usage_missing_meter_data_still_executes() {
        let tx = pool_transaction(0);
        let evicted = Arc::new(Mutex::new(Vec::new()));
        let invalid = Arc::new(Mutex::new(Vec::new()));
        let outcome = pool_scan_outcome(
            metering_config(
                cpu_schedule(1_000_000, Some(1_000_000), false),
                Arc::new(NoopMeteringProvider),
            ),
            tx,
            Arc::clone(&evicted),
            Arc::clone(&invalid),
        );

        assert_eq!(included_tx_count(outcome), 1);
        assert!(evicted.lock().unwrap().is_empty());
        assert!(invalid.lock().unwrap().is_empty());
    }

    /// The build loop wraps its state provider in `InstrumentedStateProvider` *outside*
    /// `CachedStateProvider`, so the recorded latency is the total cost of a read as the builder
    /// experiences it. This asserts the consequence: a cache hit and a read-through are both
    /// timed. Wrapping the other way round would record only the read-through, and a warm cache
    /// would then look like no improvement rather than a faster one.
    ///
    /// Hits are told apart from read-throughs by value: the cache and the provider underneath
    /// hold different balances for the same address, so the returned balance names the source.
    /// `CachedStateProvider::new` is lookup-only and never populates on a miss, so the cached
    /// entry here stands in for one the engine placed there.
    #[test]
    fn instrumentation_times_both_cache_hits_and_read_throughs() {
        const FROM_CACHE: u64 = 1;
        const FROM_PROVIDER: u64 = 999;

        let cached_address = Address::with_last_byte(0x11);
        let uncached_address = Address::with_last_byte(0x22);

        let provider = MockEthProvider::default();
        for address in [cached_address, uncached_address] {
            provider.add_account(address, ExtendedAccount::new(0, U256::from(FROM_PROVIDER)));
        }

        let cache = reth_execution_cache::ExecutionCache::new(1_000_000);
        cache.insert_account(
            cached_address,
            Some(reth_primitives_traits::Account {
                balance: U256::from(FROM_CACHE),
                ..Default::default()
            }),
        );

        let instrumented = crate::BuilderStateProvider::new(provider, Some(cache), true);
        let stats = Arc::clone(instrumented.stats().expect("instrumentation enabled"));

        let hit = reth_storage_api::EvmStateProvider::basic_account(
            instrumented.provider(),
            &cached_address,
        )
        .unwrap()
        .expect("cached account");
        assert_eq!(
            hit.balance,
            U256::from(FROM_CACHE),
            "read should have been served by the cache, not the provider underneath"
        );

        let miss = reth_storage_api::EvmStateProvider::basic_account(
            instrumented.provider(),
            &uncached_address,
        )
        .unwrap()
        .expect("uncached account");
        assert_eq!(
            miss.balance,
            U256::from(FROM_PROVIDER),
            "read should have fallen through to the provider underneath"
        );

        assert_eq!(
            stats.total_account_fetches(),
            2,
            "the cache hit must be timed as well as the read-through; recording only the \
             read-through would hide the benefit of a warm cache"
        );
    }

    /// Storage slot 0 is set to 1 by any call.
    const STORE_CONTRACT_CODE: [u8; 6] = [0x60, 0x01, 0x60, 0x00, 0x55, 0x00];
    const STORE_CONTRACT: Address = Address::repeat_byte(0x99);
    const ACTIVE_SENDER: Address = Address::repeat_byte(0x41);
    const OTHER_SENDER: Address = Address::repeat_byte(0x42);
    /// Its account nonce is already 1, so its nonce 0 transaction is stale.
    const STALE_SENDER: Address = Address::repeat_byte(0x43);

    /// Counts down from 500,000, which takes about 13M gas and 3.5M steps.
    const LOOP_CONTRACT_CODE: [u8; 14] =
        [0x62, 0x07, 0xa1, 0x20, 0x5b, 0x60, 0x01, 0x90, 0x03, 0x80, 0x60, 0x04, 0x57, 0x00];
    const LOOP_CONTRACT: Address = Address::repeat_byte(0x98);

    fn lookahead_chain_spec() -> Arc<BaseChainSpec> {
        let funded = |nonce| GenesisAccount {
            balance: U256::from(10_000_000_000_000_000_000_u128),
            nonce: Some(nonce),
            ..Default::default()
        };
        let genesis = Genesis {
            gas_limit: 30_000_000,
            alloc: BTreeMap::from([
                (ACTIVE_SENDER, funded(0)),
                (OTHER_SENDER, funded(0)),
                (STALE_SENDER, funded(1)),
                (
                    STORE_CONTRACT,
                    GenesisAccount {
                        nonce: Some(1),
                        code: Some(Bytes::from_static(&STORE_CONTRACT_CODE)),
                        ..Default::default()
                    },
                ),
                (
                    LOOP_CONTRACT,
                    GenesisAccount {
                        nonce: Some(1),
                        code: Some(Bytes::from_static(&LOOP_CONTRACT_CODE)),
                        ..Default::default()
                    },
                ),
                (
                    Predeploys::BASE_TIME,
                    GenesisAccount {
                        code: Some(BaseTime::proxy_bytecode()),
                        storage: Some(BTreeMap::from([(
                            B256::from(BaseTime::ADMIN_SLOT.to_be_bytes::<32>()),
                            Predeploys::PROXY_ADMIN.into_word(),
                        )])),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };
        Arc::new(
            BaseChainSpecBuilder::base_mainnet()
                .genesis(genesis)
                .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(DENIM_TIMESTAMP))
                .build(),
        )
    }

    /// Builder over a database holding the genesis state trie, so builds compute real roots.
    fn lookahead_builder<P>(
        chain_spec: &Arc<BaseChainSpec>,
        pool: &P,
        config: BaseBuilderConfig,
    ) -> impl PayloadBuilder<
        Attributes = BasePayloadBuilderAttributes<BaseTxEnvelope>,
        BuiltPayload = crate::BaseBuiltPayload<BasePrimitives>,
    > + use<P>
    where
        P: ParkableTransactionPool<Transaction = BasePooledTransaction> + 'static,
    {
        let factory =
            create_test_provider_factory_with_node_types::<BaseNode>(Arc::clone(chain_spec));
        init_genesis(&factory).expect("genesis must initialize");
        super::BasePayloadBuilder::with_builder_config(
            pool.clone(),
            BlockchainProvider::new(factory).expect("provider must open"),
            BaseEvmConfig::<_, BasePrimitives>::base(Arc::clone(chain_spec)),
            config,
        )
    }

    fn lookahead_args(
        chain_spec: &BaseChainSpec,
        timestamp: u64,
    ) -> BuildArguments<
        BasePayloadBuilderAttributes<BaseTxEnvelope>,
        crate::BaseBuiltPayload<BasePrimitives>,
    > {
        let parent = Arc::new(SealedHeader::new(
            chain_spec.genesis_header().clone(),
            chain_spec.genesis_hash(),
        ));
        let payload_id = PayloadId::new([0; 8]);
        let attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope> {
            payload_attributes: EthPayloadBuilderAttributes {
                id: payload_id,
                parent: parent.hash(),
                timestamp,
                parent_beacon_block_root: Some(B256::ZERO),
                ..Default::default()
            },
            gas_limit: Some(parent.gas_limit),
            ..Default::default()
        };
        BuildArguments {
            cached_reads: Default::default(),
            execution_cache: None,
            state_root_handle: None,
            config: PayloadConfig::new(parent, attributes, payload_id),
            cancel: CancelOnDrop::default(),
            best_payload: None,
        }
    }

    fn observe_runtime() -> Arc<LookaheadRuntime> {
        Arc::new(
            LookaheadRuntime::new(LookaheadConfig {
                mode: LookaheadMode::Observe,
                deadline: Duration::from_secs(5),
                breaker_failures: 1,
                ..LookaheadConfig::default()
            })
            .expect("valid lookahead config"),
        )
    }

    fn observe_config(runtime: &Arc<LookaheadRuntime>) -> BaseBuilderConfig {
        BaseBuilderConfig { lookahead: Some(Arc::clone(runtime)), ..Default::default() }
    }

    fn call_from(sender: Address, nonce: u64, to: Address) -> PooledCandidate {
        let transaction = pool_transaction_to(nonce, to, U256::ZERO);
        let encoded_len = transaction.encoded_length();
        pooled_candidate(BasePooledTransaction::new(
            Recovered::new_unchecked(transaction.into_consensus().into_inner(), sender),
            encoded_len,
        ))
    }

    /// Two dependent transactions and one independent one, all includable.
    fn includable_candidates() -> Vec<PooledCandidate> {
        vec![
            pooled_candidate(pool_transaction_from(ACTIVE_SENDER, 0, U256::from(1))),
            call_from(ACTIVE_SENDER, 1, STORE_CONTRACT),
            pooled_candidate(pool_transaction_from(OTHER_SENDER, 0, U256::from(2))),
        ]
    }

    fn scripted_pool(txs: Vec<PooledCandidate>) -> ScriptedLookaheadPool {
        let pool = ScriptedLookaheadPool::default();
        pool.set_txs(txs);
        pool.enable_dormancy();
        pool
    }

    fn built_payload(
        outcome: BuildOutcome<crate::BaseBuiltPayload<BasePrimitives>>,
    ) -> crate::BaseBuiltPayload<BasePrimitives> {
        match outcome {
            BuildOutcome::Better { payload, .. } | BuildOutcome::Freeze(payload) => payload,
            other => panic!("expected built payload, got {other:?}"),
        }
    }

    fn block_hashes(payload: &crate::BaseBuiltPayload<BasePrimitives>) -> Vec<TxHash> {
        payload.block().body().transactions.iter().map(|tx| tx.tx_hash()).collect()
    }

    /// Builds `txs` in direct mode, as the reference for a lookahead build.
    fn direct_payload(
        chain_spec: &Arc<BaseChainSpec>,
        timestamp: u64,
        txs: Vec<PooledCandidate>,
    ) -> crate::BaseBuiltPayload<BasePrimitives> {
        let builder =
            lookahead_builder(chain_spec, &scripted_pool(txs), BaseBuilderConfig::default());
        built_payload(
            builder.try_build(lookahead_args(chain_spec, timestamp)).expect("direct build"),
        )
    }

    /// Waits until every scout worker has exited, the dormancy index is released, and queued
    /// evictions have run.
    fn wait_until_settled(runtime: &LookaheadRuntime) {
        let give_up = Instant::now() + Duration::from_secs(10);
        while runtime.running_scouts() > 0 {
            assert!(Instant::now() < give_up, "scout worker must exit");
            std::thread::yield_now();
        }
        while runtime.scout_holds_dormancy() {
            assert!(Instant::now() < give_up, "dormancy index must be released");
            std::thread::yield_now();
        }
        while runtime.eviction_stats().completed < runtime.eviction_stats().enqueued {
            assert!(Instant::now() < give_up, "queued evictions must finish");
            std::thread::yield_now();
        }
    }

    fn rendered_counter(rendered: &str, name: &str) -> u64 {
        rendered
            .lines()
            .find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
            .unwrap_or(0)
    }

    #[rstest::rstest]
    #[case::before_denim(DENIM_TIMESTAMP - 1, false)]
    #[case::after_denim(DENIM_TIMESTAMP, true)]
    fn lookahead_observe_build_matches_direct_build(
        #[case] timestamp: u64,
        #[case] seals_dormancy: bool,
    ) {
        let chain_spec = lookahead_chain_spec();
        let stale = pooled_candidate(pool_transaction_from(STALE_SENDER, 0, U256::from(3)));
        let mut txs = includable_candidates();
        let includable: Vec<_> = txs.iter().map(|tx| *tx.hash()).collect();
        txs.insert(1, Arc::clone(&stale));

        let direct_pool = scripted_pool(txs.clone());
        let direct = built_payload(
            lookahead_builder(&chain_spec, &direct_pool, BaseBuilderConfig::default())
                .try_build(lookahead_args(&chain_spec, timestamp))
                .expect("direct build"),
        );

        let runtime = observe_runtime();
        let observe_pool = scripted_pool(txs);
        let observed = built_payload(
            lookahead_builder(&chain_spec, &observe_pool, observe_config(&runtime))
                .try_build(lookahead_args(&chain_spec, timestamp))
                .expect("observe build"),
        );
        wait_until_settled(&runtime);

        assert_eq!(block_hashes(&observed), includable);
        assert_ne!(
            observed.block().header().state_root(),
            chain_spec.genesis_header().state_root(),
            "the build must compute a new state root"
        );
        assert_eq!(observed.block().header().state_root(), direct.block().header().state_root());
        assert_eq!(observed.block().hash(), direct.block().hash());
        assert_eq!(observed.fees(), direct.fees());

        assert_eq!(direct_pool.pruned(), vec![*stale.hash()]);
        assert_eq!(observe_pool.pruned(), direct_pool.pruned());
        assert_eq!(observe_pool.removed(), direct_pool.removed());
        let sealed = seals_dormancy.then(|| observed.block().hash());
        assert_eq!(direct_pool.dormancy_sealed(), sealed);
        assert_eq!(observe_pool.dormancy_sealed(), sealed);
        assert!(!observe_pool.dormancy_dropped());
        assert!(!runtime.is_breaker_open());
    }

    /// A transaction whose tip sets its place in the production pool's order.
    fn tipped_transaction(
        sender: Address,
        nonce: u64,
        max_priority_fee_per_gas: u128,
        to: Address,
        value: U256,
    ) -> BasePooledTransaction {
        let envelope = BaseTxEnvelope::Eip1559(
            TxEip1559 {
                chain_id: 8_453,
                nonce,
                gas_limit: 100_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas,
                to: TxKind::Call(to),
                value,
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let encoded_len = envelope.encode_2718_len();
        BasePooledTransaction::new(Recovered::new_unchecked(envelope, sender), encoded_len)
    }

    /// Admits `txs` to a production pool, whose view of every sender has funds and the
    /// transaction's nonce. The returned runtime drives validation and must outlive the pool.
    fn production_pool(
        txs: Vec<BasePooledTransaction>,
    ) -> (
        impl ParkableTransactionPool<Transaction = BasePooledTransaction> + 'static,
        tokio::runtime::Runtime,
    ) {
        let runtime = tokio::runtime::Runtime::new().expect("validation runtime");
        let pool = runtime.block_on(async {
            let mut genesis = build_test_genesis_everest();
            genesis.config.chain_id = 8_453;
            let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis));
            let client = MockEthProvider::<BasePrimitives>::new()
                .with_chain_spec(Arc::clone(&chain_spec))
                .with_genesis_block();
            let blob_store = InMemoryBlobStore::default();
            let evm_config = BaseEvmConfig::<_, BasePrimitives>::base(chain_spec);
            let validator = EthTransactionValidatorBuilder::new(client.clone(), evm_config)
                .no_shanghai()
                .no_cancun()
                .build_with_tasks(reth_tasks::Runtime::test(), blob_store.clone())
                .map(|inner| {
                    let validator = BaseTransactionValidator::with_block_info(
                        inner,
                        BaseL1BlockInfo::default(),
                    );
                    let header = Header { timestamp: 1_700_000_000, ..Default::default() };
                    validator.update_l1_block_info::<_, TxEip1559>(&header, &[]);
                    validator
                });
            let ordering = BaseOrdering::default();
            let pool = BaseTransactionPool::new(
                Pool::new(validator, ordering.clone(), blob_store, PoolConfig::default()),
                ordering,
            );
            for tx in txs {
                client.add_account(
                    tx.sender(),
                    ExtendedAccount::new(tx.nonce(), U256::from(u128::MAX)),
                );
                pool.add_transaction(TransactionOrigin::External, tx)
                    .await
                    .expect("admit transaction");
            }
            pool
        });
        (pool, runtime)
    }

    /// Unlike the scripted pool, the production pool orders transactions itself, parks and wakes
    /// validity transactions, and withholds them once the validity budget is spent.
    #[rstest::rstest]
    #[case::within_budget(Duration::MAX, true)]
    #[case::budget_spent(Duration::from_nanos(1), false)]
    fn lookahead_observe_build_matches_direct_build_with_production_pool(
        #[case] validity_budget: Duration,
        #[case] wakes: bool,
    ) {
        let watched = Address::repeat_byte(0x44);
        // Funded in the pool's view of the state but not in the parent block.
        let unfunded =
            tipped_transaction(Address::repeat_byte(0x45), 0, 40, STORE_CONTRACT, U256::ZERO);
        // First seen before the watched balance matches, so it is parked until `trigger` commits.
        let gated = tipped_transaction(STALE_SENDER, 1, 30, STORE_CONTRACT, U256::ZERO)
            .with_validity_predicates(vec![
                ValidityPredicate::BlockNumber {
                    op: ValidityOperator::LessThanOrEqual,
                    value: U256::from(1_000),
                },
                ValidityPredicate::Balance {
                    address: watched,
                    op: ValidityOperator::Equal,
                    value: U256::ONE,
                },
            ]);
        let trigger = tipped_transaction(ACTIVE_SENDER, 0, 20, watched, U256::ONE);
        let last = tipped_transaction(OTHER_SENDER, 0, 10, STORE_CONTRACT, U256::ZERO);
        let mut expected = vec![*trigger.hash()];
        expected.extend(wakes.then_some(*gated.hash()));
        expected.push(*last.hash());

        let chain_spec = lookahead_chain_spec();
        let build = |lookahead: Option<Arc<LookaheadRuntime>>| {
            let (pool, _validation) = production_pool(vec![
                last.clone(),
                trigger.clone(),
                gated.clone(),
                unfunded.clone(),
            ]);
            let config = BaseBuilderConfig {
                lookahead,
                predicate_eval_hard_cutoff: validity_budget,
                ..Default::default()
            };
            built_payload(
                lookahead_builder(&chain_spec, &pool, config)
                    .try_build(lookahead_args(&chain_spec, DENIM_TIMESTAMP))
                    .expect("build from the production pool"),
            )
        };

        let direct = build(None);
        assert_eq!(block_hashes(&direct), expected);
        let runtime = observe_runtime();
        let observed = build(Some(Arc::clone(&runtime)));
        wait_until_settled(&runtime);
        assert_eq!(block_hashes(&observed), expected);
        assert_eq!(observed.block().hash(), direct.block().hash());
        assert_eq!(runtime.dormancy_discards(), 0, "the build sealed the index");
        assert!(!runtime.is_breaker_open());
    }

    /// Every candidate exceeds a 1 ns deadline, so the first one reaches the cap of one drop.
    /// The cap is not reported as the cause if the build had already stopped the scout.
    #[rstest::rstest]
    #[case::cap_ends_selection(false)]
    #[case::build_already_stopped_scout(true)]
    fn scout_stops_selecting_at_drop_cap_and_counts_each_drop_once(#[case] stopped: bool) {
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_nanos(1),
            deadline_min_gas_limit: u64::MAX,
            max_drops_per_build: 1,
            ..LookaheadConfig::default()
        };
        let senders = [ACTIVE_SENDER, OTHER_SENDER, STALE_SENDER];
        let txs = senders.map(|sender| pool_transaction_from(sender, 0, U256::ZERO));
        let first = *txs[0].hash();
        let calls = Arc::new(Mutex::new(IteratorCalls::default()));
        let candidates = TestParkableTransactions::new(txs.into()).observed(Arc::clone(&calls));

        let provider = funded_provider(&senders);
        let ctx = pool_payload_context(DENIM_TIMESTAMP);
        let slot = Arc::new(Mutex::new(None));
        let (stop_handle, stop_token) = LookaheadStopHandle::new();
        if stopped {
            stop_handle.stop();
        }
        let drop_cap = Arc::new(LookaheadDropCap::new(stop_token));

        let runtime = observe_runtime();
        let run = Arc::new(ScoutRun::new(Arc::clone(&runtime), LookaheadAdmission::default()));
        let recorder = PrometheusBuilder::new().build_recorder();
        let metrics_handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let mut builder = ScoutBlockBuilder::new(
                ctx.block_builder(StateProviderDatabase::new(
                    (&provider).into_evm_state_provider(),
                ))
                .expect("block builder"),
                DeadlinePolicy::from_config(&config),
                vec![Arc::new(LookaheadMetrics)],
                None,
                Arc::new(LookaheadProgress::new()),
                &config,
                Arc::clone(&slot),
            )
            .with_inspector(DeadlineInspector::new(1))
            .with_drop_cap(Arc::clone(&drop_cap))
            .with_run(Arc::clone(&run));
            builder.apply_pre_execution_changes().expect("pre-execution changes");
            builder.enable_feed();
            let mut info = ExecutionInfo::default();
            ctx.execute_best_transactions(
                &mut info,
                &mut builder,
                SlotRecordingTransactions::new(candidates, slot).with_drop_cap(drop_cap),
                None,
            )
            .expect("selection");
            let summary = builder.summary();
            assert_eq!(calls.lock().unwrap().pulled, vec![first], "selection stops at the cap");
            assert_eq!(summary.accepted_count, 0);
            assert_eq!(summary.stopped_at_drop_cap, !stopped);

            // Stitching the reported drops must not count them again.
            let worker = runtime.try_spawn(|| ()).ok().expect("spawn scout");
            run.publish(Ok(LookaheadScoutOutput {
                stopped_at_drop_cap: summary.stopped_at_drop_cap,
                cancelled: false,
                ..LookaheadScoutOutput::cancelled(Duration::ZERO)
            }));
            let mut handle = LookaheadBuildHandle::new(
                worker,
                run,
                LookaheadStopHandle::new().0,
                CancelOnDrop::default(),
                Arc::new(LookaheadProgress::new()),
                None,
                Instant::now(),
            );
            let stitched =
                handle.finish_and_stitch(&Default::default(), None, &CancelOnDrop::default());
            assert_eq!(stitched.drops.len(), 1);
        });
        let rendered = metrics_handle.render();
        assert_eq!(
            rendered_counter(
                &rendered,
                "base_builder_lookahead_deadline_drops_total{reason=\"overran\"} "
            ),
            1
        );
        assert_eq!(
            rendered_counter(
                &rendered,
                "base_builder_lookahead_truncated_builds_total{cause=\"drop_cap\"} "
            ),
            u64::from(!stopped)
        );
    }

    #[rstest::rstest]
    #[case::returns(false)]
    #[case::panics(true)]
    fn lookahead_stitches_published_result_before_scout_job_returns(#[case] panics: bool) {
        let chain_spec = lookahead_chain_spec();
        let runtime = observe_runtime();
        let pool = scripted_pool(includable_candidates());
        let builder = lookahead_builder(&chain_spec, &pool, observe_config(&runtime));
        // Holds the scout after it published its result and closed the feed.
        let exit = pool.gate_scout_exit(panics);

        let payload = built_payload(
            builder.try_build(lookahead_args(&chain_spec, DENIM_TIMESTAMP)).expect("observe build"),
        );
        assert_eq!(block_hashes(&payload).len(), 3);
        assert_eq!(pool.dormancy_sealed(), Some(payload.block().hash()));
        assert_eq!(runtime.running_scouts(), 1, "the job has not returned yet");
        assert!(!runtime.is_breaker_open());

        exit.wait_started();
        exit.release();
        wait_until_settled(&runtime);
        // No later build runs, so the worker itself must have recorded the panic.
        assert_eq!(runtime.is_breaker_open(), panics, "a late panic must reach the breaker");
        assert!(!pool.dormancy_dropped());
        assert_eq!(runtime.dormancy_discards(), 0);
    }

    #[test]
    fn lookahead_seal_builds_scout_prefix_without_waiting_on_scout() {
        let chain_spec = lookahead_chain_spec();
        let runtime = observe_runtime();
        let txs = includable_candidates();
        let pool = scripted_pool(txs.clone());
        let builder = lookahead_builder(&chain_spec, &pool, observe_config(&runtime));
        let blocked = pool.gate_iterator(1, false);
        let args = lookahead_args(&chain_spec, DENIM_TIMESTAMP);
        // Kept until the build is done, because dropping any clone cancels the job.
        let seal = args.cancel.clone();

        let payload = {
            let outcome = std::thread::scope(|scope| {
                scope.spawn(|| {
                    blocked.wait_started();
                    seal.request_finalization();
                });
                builder.try_build(args).expect("sealed build")
            });
            let payload = built_payload(outcome);
            assert_eq!(runtime.running_scouts(), 1, "sealed while the scout was blocked");
            assert!(pool.dormancy_sealed().is_none());

            // The blocked scout still owns the index, so the next build runs without it.
            let next = built_payload(
                builder
                    .try_build(lookahead_args(&chain_spec, DENIM_TIMESTAMP))
                    .expect("build while the index is held"),
            );
            assert_eq!(block_hashes(&next).len(), txs.len());
            assert_eq!(runtime.dormancy_held_builds(), 1);
            assert!(!pool.dormancy_dropped());

            blocked.release();
            wait_until_settled(&runtime);
            payload
        };
        drop(seal);

        let included = block_hashes(&payload);
        assert!(included.len() <= 1, "only the first transaction was accepted");
        let prefix = txs[..included.len()].to_vec();
        let direct = direct_payload(&chain_spec, DENIM_TIMESTAMP, prefix);
        assert_eq!(payload.block().hash(), direct.block().hash());
        assert!(pool.dormancy_dropped());
        assert!(pool.dormancy_sealed().is_none());
        assert!(pool.removed().is_empty());
        assert!(!runtime.is_breaker_open(), "a seal is not a worker failure");
        assert_eq!(runtime.dormancy_discards(), 1);
    }

    #[test]
    fn lookahead_cancel_returns_without_waiting_on_scout() {
        let chain_spec = lookahead_chain_spec();
        let runtime = observe_runtime();
        let stale = pooled_candidate(pool_transaction_from(STALE_SENDER, 0, U256::from(3)));
        let mut txs = includable_candidates();
        txs.insert(0, stale);
        let pool = scripted_pool(txs);
        let builder = lookahead_builder(&chain_spec, &pool, observe_config(&runtime));
        let blocked = pool.gate_iterator(2, false);
        let args = lookahead_args(&chain_spec, DENIM_TIMESTAMP);
        let cancel = args.cancel.clone();

        let outcome = std::thread::scope(|scope| {
            let blocked = &blocked;
            scope.spawn(move || {
                blocked.wait_started();
                drop(cancel);
            });
            builder.try_build(args).expect("cancelled build")
        });
        assert!(matches!(outcome, BuildOutcome::Cancelled));
        assert_eq!(runtime.running_scouts(), 1, "cancelled while the scout was blocked");

        blocked.release();
        wait_until_settled(&runtime);
        assert!(pool.dormancy_dropped());
        assert!(pool.dormancy_sealed().is_none());
        assert!(pool.pruned().is_empty(), "a cancelled build must not evict");
        assert!(!runtime.is_breaker_open());
    }

    #[test]
    fn lookahead_scout_panic_builds_accepted_prefix_and_opens_breaker() {
        let chain_spec = lookahead_chain_spec();
        let runtime = observe_runtime();
        let txs = includable_candidates();
        let pool = scripted_pool(txs.clone());
        let builder = lookahead_builder(&chain_spec, &pool, observe_config(&runtime));
        pool.gate_iterator(1, true).release();

        let payload = built_payload(
            builder
                .try_build(lookahead_args(&chain_spec, DENIM_TIMESTAMP))
                .expect("build must survive a scout panic"),
        );
        wait_until_settled(&runtime);

        let direct = direct_payload(&chain_spec, DENIM_TIMESTAMP, txs[..1].to_vec());
        assert_eq!(payload.block().hash(), direct.block().hash());
        assert!(pool.dormancy_dropped());
        assert!(pool.dormancy_sealed().is_none());
        assert!(runtime.is_breaker_open());
    }

    #[test]
    fn lookahead_meters_each_transaction_once_and_evicts_rejected() {
        let chain_spec = lookahead_chain_spec();
        let mut txs = includable_candidates();
        let rejected = pooled_candidate(pool_transaction_from(STALE_SENDER, 1, U256::from(4)));
        let rejected_hash = *rejected.hash();
        txs.push(rejected);

        let build = |lookahead: Option<Arc<LookaheadRuntime>>| {
            let runtime = lookahead.clone();
            let lookups = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&lookups);
            let mut provider = MockMeteringProvider::new();
            provider.expect_get().returning(move |tx_hash| {
                counted.fetch_add(1, Ordering::Relaxed);
                (*tx_hash == rejected_hash).then(|| Arc::new(meter_for(*tx_hash, 2_000_000)))
            });
            provider
                .expect_remove()
                .withf(move |hashes: &[TxHash]| hashes == [rejected_hash])
                .times(1)
                .return_const(());
            let pool = scripted_pool(txs.clone());
            let config = BaseBuilderConfig { lookahead, ..Default::default() }
                .with_resource_metering(metering_config(
                    cpu_schedule(10_000_000, Some(1_000_000), false),
                    Arc::new(provider),
                ));
            let payload = built_payload(
                lookahead_builder(&chain_spec, &pool, config)
                    .try_build(lookahead_args(&chain_spec, DENIM_TIMESTAMP))
                    .expect("metered build"),
            );
            if let Some(runtime) = &runtime {
                wait_until_settled(runtime);
            }
            assert_eq!(pool.removed(), vec![rejected_hash]);
            (payload.block().hash(), lookups.load(Ordering::Relaxed))
        };

        let direct = build(None);
        let observed = build(Some(observe_runtime()));
        assert_eq!(observed, direct);
    }

    #[test]
    fn lookahead_follower_stops_before_executing_past_gas_mismatch() {
        let first = pooled_candidate(pool_transaction_from(ACTIVE_SENDER, 0, U256::from(1)));
        let second = pooled_candidate(pool_transaction_from(ACTIVE_SENDER, 1, U256::from(1)));
        let (feed, rx) = LookaheadChannel::bounded(4);
        let (_stop, stop_token) = LookaheadStopHandle::new();
        for (position, tx, cumulative_gas_used) in [(0, first, 20_999), (1, second, 42_000)] {
            feed.send_accepted_with_stop(
                AcceptedTx { tx, position, cumulative_gas_used, cumulative_da_bytes: 0 },
                &stop_token,
            )
            .expect("queue accepted transaction");
        }
        let progress = Arc::new(LookaheadProgress::new());
        progress.mark_finished();
        drop(feed);

        let mut ctx = pool_payload_context(DENIM_TIMESTAMP);
        ctx.build_role = BuildRole::Follower;
        let provider = funded_provider(&[ACTIVE_SENDER]);
        let mut builder = ctx
            .block_builder(StateProviderDatabase::new((&provider).into_evm_state_provider()))
            .expect("builder");
        builder.apply_pre_execution_changes().expect("pre-execution changes");
        let mut info = ctx.execute_sequencer_transactions(&mut builder).expect("sequencer txs");
        let mut follower: LookaheadFollower<'_, BasePooledTransaction> =
            LookaheadFollower::new(rx, progress, &ctx.cancel, None);
        ctx.execute_best_transactions(&mut info, &mut builder, &mut follower, None)
            .expect("follower build loop");

        assert_eq!(info.cumulative_gas_used, 21_000, "the second transaction must not execute");
        assert_eq!(follower.stats().yielded, 1);
        assert_eq!(
            follower.stats().stop_reason,
            Some(LookaheadFollowerStop::Diverged(LookaheadFollowerDivergence::GasMismatch))
        );
    }

    #[test]
    fn scout_consideration_index_reaches_follower() {
        let tx = pooled_candidate(pool_transaction_from(ACTIVE_SENDER, 0, U256::ZERO));
        let considerations = LookaheadConsiderations::default();
        let pool = scripted_pool(vec![Arc::clone(&tx)]);
        let mut scout = SlotRecordingTransactions::new(
            ParkableBestPayloadTransactions::new(Box::new(pool.scripted_best())
                as Box<dyn ParkableBestTransactions<BasePooledTransaction>>),
            Arc::new(Mutex::new(None)),
        )
        .with_considerations(considerations.clone());
        assert!(scout.next(()).is_some());
        scout.set_consideration_index(7);

        let (feed, rx) = LookaheadChannel::bounded(1);
        let (_stop, stop_token) = LookaheadStopHandle::new();
        feed.send_accepted_with_stop(
            AcceptedTx { tx, position: 0, cumulative_gas_used: 21_000, cumulative_da_bytes: 0 },
            &stop_token,
        )
        .expect("queue accepted transaction");
        let cancel = CancelOnDrop::default();
        let mut follower: LookaheadFollower<'_, BasePooledTransaction> =
            LookaheadFollower::new(rx, Arc::new(LookaheadProgress::new()), &cancel, None)
                .with_considerations(considerations);
        let mut borrowed = &mut follower;
        assert_eq!(ParkablePayloadTransactions::consideration_index(&borrowed), None);
        assert!(PayloadTransactions::next(&mut borrowed, ()).is_some());
        assert_eq!(ParkablePayloadTransactions::consideration_index(&borrowed), Some(7));
    }

    fn enforce_runtime(max_drops_per_build: usize) -> Arc<LookaheadRuntime> {
        Arc::new(
            LookaheadRuntime::new(LookaheadConfig {
                mode: LookaheadMode::Enforce,
                deadline: Duration::from_millis(50),
                deadline_check_interval_steps: 1,
                deadline_min_gas_limit: 200_000,
                stuck_grace: Duration::from_secs(5),
                max_drops_per_build,
                breaker_failures: 1,
                ..LookaheadConfig::default()
            })
            .expect("valid lookahead config"),
        )
    }

    /// A transaction that always exceeds the deadline of [`enforce_runtime`].
    fn overrunning_call(sender: Address, nonce: u64) -> PooledCandidate {
        pooled_candidate(overrunning_transaction(sender, nonce))
    }

    fn overrunning_transaction(sender: Address, nonce: u64) -> BasePooledTransaction {
        let envelope = BaseTxEnvelope::Eip1559(
            TxEip1559 {
                chain_id: 8_453,
                nonce,
                gas_limit: 16_000_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1,
                to: TxKind::Call(LOOP_CONTRACT),
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let encoded_len = envelope.encode_2718_len();
        BasePooledTransaction::new(Recovered::new_unchecked(envelope, sender), encoded_len)
    }

    #[test]
    fn lookahead_enforce_reports_evicted_validity_drop_as_permanent() {
        let event_capture = TransactionEventCapture::install();
        let chain_spec = lookahead_chain_spec();
        let runtime = enforce_runtime(4);
        let slow = overrunning_transaction(ACTIVE_SENDER, 0)
            .with_validity_predicates(block_one_predicate());
        let slow_hash = *slow.hash();
        let pool = scripted_pool(vec![pooled_candidate(slow)]);
        let samples = Arc::new(MapProvider(Mutex::new(HashMap::from([(
            slow_hash,
            meter_for(slow_hash, 21_000),
        )]))));
        let mut config = observe_config(&runtime);
        config.resource_metering.provider = Arc::clone(&samples) as SharedMeteringProvider;
        let rejection_cache = config.rejection_cache.clone();
        let builder = lookahead_builder(&chain_spec, &pool, config);

        let payload = built_payload(
            builder.try_build(lookahead_args(&chain_spec, DENIM_TIMESTAMP)).expect("enforce build"),
        );
        wait_until_settled(&runtime);

        assert!(block_hashes(&payload).is_empty());
        assert!(rejection_cache.is_rejected(&slow_hash));
        assert_eq!(pool.removed(), vec![slow_hash]);
        assert!(samples.0.lock().unwrap().is_empty(), "metering data goes with the transaction");
        let events = event_capture
            .events()
            .into_iter()
            .filter(|event| event.tx_hash == Some(slow_hash))
            .map(|event| {
                (
                    event.event_type,
                    event.data["rejection_reason"].clone(),
                    event.data["permanent"].clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            [(
                TransactionEventType::BuilderRejected,
                "execution_policy_dropped".into(),
                true.into()
            )]
        );
    }

    #[test]
    fn lookahead_build_at_stuck_cap_is_counted_as_truncated() {
        let chain_spec = lookahead_chain_spec();
        let runtime = Arc::new(
            LookaheadRuntime::new(LookaheadConfig {
                mode: LookaheadMode::Observe,
                max_stuck_workers: 1,
                ..LookaheadConfig::default()
            })
            .expect("valid lookahead config"),
        );
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(0);
        let worker = runtime
            .try_spawn(move || {
                let _ = release_rx.recv();
            })
            .ok()
            .expect("spawn scout");
        assert!(runtime.mark_stuck(&worker));

        let pool = scripted_pool(includable_candidates());
        let builder = lookahead_builder(&chain_spec, &pool, observe_config(&runtime));
        let recorder = PrometheusBuilder::new().build_recorder();
        let metrics_handle = recorder.handle();
        let payload = metrics::with_local_recorder(&recorder, || {
            built_payload(
                builder
                    .try_build(lookahead_args(&chain_spec, DENIM_TIMESTAMP))
                    .expect("build without a scout"),
            )
        });
        assert!(block_hashes(&payload).is_empty());
        assert_eq!(
            rendered_counter(
                &metrics_handle.render(),
                "base_builder_lookahead_truncated_builds_total{cause=\"stuck_cap\"} "
            ),
            1
        );
        drop(release_tx);
        wait_until_settled(&runtime);
    }

    #[rstest::rstest]
    #[case::cap_reached(1, false)]
    #[case::below_cap(2, true)]
    fn lookahead_enforce_stops_selecting_at_drop_cap(
        #[case] max_drops_per_build: usize,
        #[case] includes_next: bool,
    ) {
        let chain_spec = lookahead_chain_spec();
        let runtime = enforce_runtime(max_drops_per_build);
        let slow = overrunning_call(ACTIVE_SENDER, 0);
        let next = pooled_candidate(pool_transaction_from(OTHER_SENDER, 0, U256::from(2)));
        let pool = scripted_pool(vec![Arc::clone(&slow), Arc::clone(&next)]);
        let builder = lookahead_builder(&chain_spec, &pool, observe_config(&runtime));

        let recorder = PrometheusBuilder::new().build_recorder();
        let metrics_handle = recorder.handle();
        let payload = metrics::with_local_recorder(&recorder, || {
            let payload = built_payload(
                builder
                    .try_build(lookahead_args(&chain_spec, DENIM_TIMESTAMP))
                    .expect("enforce build"),
            );
            wait_until_settled(&runtime);
            payload
        });

        let expected = if includes_next { vec![next] } else { Vec::new() };
        let direct = direct_payload(&chain_spec, DENIM_TIMESTAMP, expected);
        assert_eq!(payload.block().hash(), direct.block().hash());
        assert_eq!(pool.removed(), vec![*slow.hash()]);
        assert_eq!(pool.dormancy_sealed(), Some(payload.block().hash()));
        assert!(!runtime.is_breaker_open(), "a policy drop is not a worker failure");
        let rendered = metrics_handle.render();
        assert_eq!(
            rendered_counter(
                &rendered,
                "base_builder_lookahead_truncated_builds_total{cause=\"drop_cap\"} "
            ),
            u64::from(!includes_next)
        );
        // The scout's metrics consumer already counted the drop on its own thread.
        assert!(!rendered.contains("base_builder_lookahead_deadline_drops_total"));
    }

    #[test]
    fn lookahead_enforce_drop_neither_blocks_seal_nor_penalizes_sender() {
        let chain_spec = lookahead_chain_spec();
        let runtime = enforce_runtime(4);
        let slow = overrunning_call(ACTIVE_SENDER, 0);
        let other = pooled_candidate(pool_transaction_from(OTHER_SENDER, 0, U256::from(2)));
        let pool = scripted_pool(vec![Arc::clone(&slow), Arc::clone(&other)]);
        let config = observe_config(&runtime);
        let rejection_cache = config.rejection_cache.clone();
        let builder = lookahead_builder(&chain_spec, &pool, config);
        let removal = pool.gate_removal();
        let build = || {
            block_hashes(&built_payload(
                builder
                    .try_build(lookahead_args(&chain_spec, DENIM_TIMESTAMP))
                    .expect("enforce build"),
            ))
        };

        assert_eq!(build(), vec![*other.hash()]);
        assert!(rejection_cache.is_rejected(slow.hash()));
        removal.wait_started();
        assert!(pool.removed().is_empty(), "sealed while the removal was blocked");

        // The dropped transaction is still in the pool, so only the rejection cache skips it.
        assert_eq!(build(), vec![*other.hash()]);

        removal.release();
        wait_until_settled(&runtime);
        assert!(pool.removed().contains(slow.hash()));

        let replacement = pooled_candidate(pool_transaction_from(ACTIVE_SENDER, 0, U256::from(1)));
        pool.set_txs(vec![Arc::clone(&replacement)]);
        assert_eq!(build(), vec![*replacement.hash()]);
    }

    #[test]
    fn lookahead_enforce_seals_while_scout_and_eviction_are_blocked() {
        let chain_spec = lookahead_chain_spec();
        let runtime = enforce_runtime(4);
        let pool = scripted_pool(includable_candidates());
        let builder = lookahead_builder(&chain_spec, &pool, observe_config(&runtime));
        let blocked = pool.gate_iterator(0, false);
        let (evict_started_tx, evict_started_rx) = crossbeam_channel::bounded::<()>(1);
        let (evict_release_tx, evict_release_rx) = crossbeam_channel::bounded::<()>(0);
        assert!(runtime.enqueue_eviction("enforce_drop", 1, move || {
            let _ = evict_started_tx.send(());
            let _ = evict_release_rx.recv();
        }));
        evict_started_rx.recv_timeout(Duration::from_secs(10)).expect("eviction worker blocked");

        let args = lookahead_args(&chain_spec, DENIM_TIMESTAMP);
        // Kept until the build is done, because dropping any clone cancels the job.
        let seal = args.cancel.clone();
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                blocked.wait_started();
                seal.request_finalization();
            });
            builder.try_build(args).expect("sealed build")
        });
        assert!(block_hashes(&built_payload(outcome)).is_empty());
        assert_eq!(runtime.running_scouts(), 1, "sealed while the scout was blocked");
        assert_eq!(runtime.eviction_stats().completed, 0, "sealed while the eviction was blocked");
        drop(seal);

        drop(evict_release_tx);
        blocked.release();
        wait_until_settled(&runtime);
        assert!(pool.dormancy_dropped());
        assert!(pool.dormancy_sealed().is_none());
    }
}
