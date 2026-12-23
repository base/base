//! Deferred parent-commitment adapter with private, ready-only trie publication.
//!
//! This adapter is not installed on ordinary nodes. Experimental launch admission must reject
//! incompatible sync, witness and service configurations before selecting it.

use std::sync::{Arc, Mutex};

use alloy_consensus::Header;
use alloy_primitives::B256;
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{BaseBlock, BasePrimitives};
use base_common_rpc_types_engine::ExecutionData;
use base_execution_consensus::BaseConsensusError;
use base_execution_payload_builder::{
    BaseBuiltPayload, PostStateRootData, PostStateRootKey, PostStateRootManager,
    PostStateRootOperation, PostStateRootService, PostStateRootSource,
};
use reth_chain_state::ExecutedBlock;
use reth_chainspec::ChainSpecProvider;
use reth_consensus::ConsensusError;
use reth_engine_tree::tree::{
    CacheWaitDurations, EngineApiTreeState, EngineValidator, ValidationOutcome, WaitForCaches,
    error::InsertBlockError,
    payload_validator::TreeCtx,
    state_root_strategy::{
        DefaultStateRootStrategy, LazyHashedPostState, PayloadStateRootJobContext,
        PreparedStateRootJob, StateRootJob, StateRootJobContext, StateRootJobOutcome,
        StateRootStrategy,
    },
};
use reth_evm::{ConfigureEvm, EvmEnv};
use reth_network_p2p::full_block::SealedBlockWithAccessList;
use reth_payload_builder::PayloadBuilderResources;
use reth_payload_primitives::{
    BuiltPayloadExecutedBlock, InvalidPayloadAttributesError, NewPayloadError, PayloadTypes,
};
use reth_primitives_traits::{RecoveredBlock, SealedBlock};
use reth_provider::{
    BlockExecutionOutput, BlockNumReader, ChangeSetReader, DatabaseProviderFactory,
    DatabaseProviderROFactory, PruneCheckpointReader, StageCheckpointReader, StateRootProvider,
    StorageChangeSetReader, StorageSettingsCache,
};
use reth_storage_api::errors::ProviderResult;
use reth_storage_overlay::{OverlayManager, OverlayStateProviderFactory};
use reth_trie_common::{HashedPostState, LazyTrieData};
use reth_trie_parallel::state_root_task::PayloadStateRootHandle;

/// One validator result, not yet certified for tree insertion.
#[derive(Debug)]
pub struct DeferredStateRootStaged {
    /// Exact sealed identity.
    pub key: PostStateRootKey,
    /// How the actual current root is produced.
    pub root: DeferredStateRootPending,
    /// Recovered activation-parent root, kept for the later headers that still commit to it.
    pub activation_parent: Option<(PostStateRootKey, PostStateRootData)>,
    /// Expected lagged `L2ToL1MessagePasser` storage root (`W(n - k)`) when deferred.
    pub expected_withdrawals_root: Option<B256>,
}

/// The actual current root of a validated block, complete or still to be computed.
pub enum DeferredStateRootPending {
    /// S/R: computed before the stock equality check, which needs the current root.
    Computed(PostStateRootData),
    /// D: queued on certification; validation never waits for it.
    Queue(PostStateRootOperation),
    /// D: adopts the selected builder root for identical finalized state.
    Builder,
}

impl std::fmt::Debug for DeferredStateRootPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Computed(data) => f.debug_tuple("Computed").field(&data.root).finish(),
            Self::Queue(_) => f.write_str("Queue"),
            Self::Builder => f.write_str("Builder"),
        }
    }
}

/// Shared lazy state for one validator and its root strategy.
#[derive(Debug, Default)]
pub struct DeferredStateRootState {
    /// Shared lazy worker and configuration for independent builder/validator execution.
    pub service: Arc<PostStateRootService>,
    /// Only a successful inner validation may consume and publish this data.
    pub staged: Mutex<Option<DeferredStateRootStaged>>,
}

impl DeferredStateRootState {
    /// Owns health reporting and bounded worker drain on both shutdown and operational failure.
    pub fn spawn_health_monitor(&self, runtime: &reth_tasks::Runtime) {
        let service = Arc::clone(&self.service);
        runtime.spawn_critical_with_graceful_shutdown_signal("deferred-state-root-health", async move |shutdown| {
                tokio::pin!(shutdown);
                loop {
                    tokio::select! {
                        guard = &mut shutdown => {
                            if let Some(manager) = service.manager.get().cloned() {
                                tokio::task::spawn_blocking(move || manager.drain()).await
                                    .expect("root worker drain task must not panic")
                                    .expect("root worker must drain within its configured deadline");
                            }
                            drop(guard); break;
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {
                            if service.manager.get().is_some_and(|manager| manager.check_health().is_err()) {
                                if let Some(manager) = service.manager.get().cloned() {
                                    let _ = tokio::task::spawn_blocking(move || manager.drain()).await;
                                }
                                panic!("deferred state root operational failure; node advancement stopped");
                            }
                        }
                    }
                }
            });
    }
}

/// Strategy capturing the same public provider and overlay manager as `BasicEngineValidator`.
#[derive(Debug)]
pub struct DeferredStateRootStrategy<P> {
    /// Stable database provider factory.
    pub provider: P,
    /// Branch-specific overlay ownership shared with the engine.
    pub overlay: OverlayManager<BasePrimitives>,
    /// Lazy worker and private completion slot.
    pub state: Arc<DeferredStateRootState>,
    /// Untouched ordinary stock options and sharing behavior.
    pub stock: DefaultStateRootStrategy,
}

impl<P, Evm> StateRootStrategy<BasePrimitives, P, Evm> for DeferredStateRootStrategy<P>
where
    Evm: ConfigureEvm<Primitives = BasePrimitives> + 'static,
    P: DatabaseProviderFactory
        + ChainSpecProvider<ChainSpec: Upgrades>
        + Clone
        + Send
        + Sync
        + 'static,
    P::Provider: BlockNumReader
        + PruneCheckpointReader
        + StageCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + StorageSettingsCache
        + 'static,
{
    fn prepare(
        &self,
        ctx: StateRootJobContext<'_, BasePrimitives, P, Evm>,
    ) -> ProviderResult<PreparedStateRootJob<BasePrimitives>> {
        let timestamp = ctx.env().evm_env.block_env().timestamp.saturating_to();
        if !self.state.service.controlled(timestamp, ctx.parent_header().number + 1) {
            return self.stock.prepare(ctx);
        }
        let parent = ctx.parent_header();
        let key = PostStateRootKey {
            hash: parent.hash(),
            parent_hash: parent.parent_hash,
            number: parent.number,
        };
        let factory = OverlayStateProviderFactory::new(
            self.provider.clone(),
            self.overlay.overlay_builder(parent.hash()),
        );
        let deferred = self.state.service.active(timestamp, ctx.parent_header().number + 1);
        let defer_withdrawals_root = deferred
            && self
                .provider
                .chain_spec()
                .is_feature_active_at_timestamp(BaseFeature::L2ToL1MessageRoot, timestamp);
        base_execution_payload_builder::PostStateRootMetrics::validator_executions().increment(1);
        Ok(PreparedStateRootJob::new(
            Box::new(DeferredStateRootJob {
                factory,
                parent: key,
                state: Arc::clone(&self.state),
                deferred,
                defer_withdrawals_root,
                execution_started: std::time::Instant::now(),
            }),
            None,
        ))
    }

    fn prepare_payload_builder(
        &self,
        ctx: PayloadStateRootJobContext<'_, BasePrimitives, P>,
    ) -> ProviderResult<Option<PayloadStateRootHandle>> {
        if self.state.service.controlled(ctx.timestamp(), ctx.parent_header().number + 1) {
            Ok(None)
        } else {
            <DefaultStateRootStrategy as StateRootStrategy<BasePrimitives, P, Evm>>::prepare_payload_builder(&self.stock, ctx)
        }
    }
}

/// Active serial job without stock sparse sharing or header-derived post-state fallbacks.
#[derive(Debug)]
pub struct DeferredStateRootJob<P> {
    /// Pinned parent overlay factory, opened on the provider worker.
    pub factory: OverlayStateProviderFactory<P, BasePrimitives>,
    /// Exact parent identity, independent of height collisions.
    pub parent: PostStateRootKey,
    /// Preparation-to-finalization wall-clock anchor, excluding current-root work.
    pub execution_started: std::time::Instant,
    /// D checks the parent commitment; S/R check the actual current root.
    pub deferred: bool,
    /// Whether `L2ToL1MessageRoot` is active and deferred alongside `state_root`.
    pub defer_withdrawals_root: bool,
    /// Private publication and worker state.
    pub state: Arc<DeferredStateRootState>,
}

impl<P> StateRootJob<BasePrimitives> for DeferredStateRootJob<P>
where
    P: DatabaseProviderFactory + Clone + Send + Sync + 'static,
    P::Provider: BlockNumReader
        + PruneCheckpointReader
        + StageCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + StorageSettingsCache
        + 'static,
{
    fn name(&self) -> &'static str {
        "base-deferred-parent-commitment"
    }

    fn finish(
        &mut self,
        block: &RecoveredBlock<BaseBlock>,
        _output: Arc<
            BlockExecutionOutput<
                <BasePrimitives as reth_primitives_traits::NodePrimitives>::Receipt,
            >,
        >,
        hashed: &LazyHashedPostState,
    ) -> ProviderResult<StateRootJobOutcome> {
        base_execution_payload_builder::PostStateRootMetrics::validator_execution_duration()
            .record(self.execution_started.elapsed().as_secs_f64());
        let manager = self.state.service.manager()?;
        let lag = self.state.service.lag;
        let mut activation_parent = None;
        let (parent_root, expected_withdrawals_root) = if !self.deferred {
            (block.state_root, None)
        } else {
            let committed = manager.committed_ancestor(self.parent, lag)?;
            let (root, withdrawals_root) = if let Some(data) = manager.wait_validator(committed)? {
                (data.root, data.withdrawals_root)
            } else if committed != self.parent {
                return Err(PostStateRootManager::error(
                    "committed ancestor root is no longer retained",
                ));
            } else {
                let factory = self.factory.clone();
                // Persisted/evicted parent recovery reads actual MPT plus ordered overlays. It
                // never reads delayed parent.header.state_root as an actual root.
                let data = manager
                    .enqueue(Box::new(move || {
                        let provider = factory.database_provider_ro()?;
                        let root = provider.state_root(HashedPostState::default())?;
                        let withdrawals_root = PostStateRootData::compute_withdrawals_root(
                            &provider,
                            &HashedPostState::default(),
                        )?;
                        Ok(PostStateRootData::new(
                            root,
                            withdrawals_root,
                            &HashedPostState::default(),
                            Default::default(),
                        ))
                    }))?
                    .wait()?;
                let root = data.root;
                let withdrawals_root = data.withdrawals_root;
                activation_parent = (lag > 1).then_some((self.parent, data));
                (root, withdrawals_root)
            };
            (root, self.defer_withdrawals_root.then_some(withdrawals_root))
        };
        if parent_root != block.state_root {
            // The stock equality check must see the computed parent on mismatch, never an echo.
            return Ok(StateRootJobOutcome::new(parent_root, Default::default()));
        }
        let hashed = Arc::clone(hashed.get());
        let key = PostStateRootKey {
            hash: block.hash(),
            parent_hash: block.parent_hash,
            number: block.number,
        };
        if self.deferred {
            // The header commits only to an ancestor, so N's root runs while later blocks
            // execute. Consumers of N's trie data wait for it after certification.
            let root = if manager.selected_builder_root(key, &hashed)? {
                DeferredStateRootPending::Builder
            } else {
                DeferredStateRootPending::Queue(self.current_root(hashed))
            };
            *self.state.staged.lock().map_err(PostStateRootManager::error)? =
                Some(DeferredStateRootStaged {
                    key,
                    root,
                    activation_parent,
                    expected_withdrawals_root,
                });
            return Ok(StateRootJobOutcome::new(parent_root, Default::default()));
        }
        let data = manager.enqueue(self.current_root(hashed))?.wait()?;
        if data.root != block.state_root {
            return Ok(StateRootJobOutcome::new(data.root, data.updates));
        }
        let updates = Arc::clone(&data.updates);
        *self.state.staged.lock().map_err(PostStateRootManager::error)? =
            Some(DeferredStateRootStaged {
                key,
                root: DeferredStateRootPending::Computed(data),
                activation_parent: None,
                expected_withdrawals_root: None,
            });
        Ok(StateRootJobOutcome::new(parent_root, updates))
    }
}

impl<P> DeferredStateRootJob<P>
where
    P: DatabaseProviderFactory + Clone + Send + Sync + 'static,
    P::Provider: BlockNumReader
        + PruneCheckpointReader
        + StageCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + StorageSettingsCache
        + 'static,
{
    /// Owned job computing the actual current root over the pinned parent overlay.
    pub fn current_root(&self, hashed: Arc<HashedPostState>) -> PostStateRootOperation {
        let factory = self.factory.clone();
        Box::new(move || {
            base_execution_payload_builder::PostStateRootMetrics::current_roots_started(
                "validator",
            )
            .increment(1);
            let provider = factory.database_provider_ro()?;
            let start = std::time::Instant::now();
            let (root, updates) = provider.state_root_with_updates((*hashed).clone())?;
            let withdrawals_root = PostStateRootData::compute_withdrawals_root(&provider, &hashed)?;
            base_execution_payload_builder::PostStateRootMetrics::calculation_duration()
                .record(start.elapsed().as_secs_f64());
            Ok(PostStateRootData::new(root, withdrawals_root, &hashed, updates))
        })
    }
}

/// Fully delegating validator wrapper that replaces pending trie data before tree admission.
#[derive(Debug)]
pub struct DeferredEngineValidator<V> {
    /// Stock validator with all consensus/layout/execution checks and hooks preserved.
    pub inner: V,
    /// Lazy active-only strategy state.
    pub state: Arc<DeferredStateRootState>,
}

impl<V> DeferredEngineValidator<V> {
    /// Certifies a fully validated block and returns its trie data. S/R data is already
    /// complete; D data resolves when the background root lands, which also holds persistence of
    /// this block and every later one.
    pub fn certify(
        &self,
        staged: DeferredStateRootStaged,
        block: &RecoveredBlock<BaseBlock>,
    ) -> ProviderResult<LazyTrieData> {
        let manager = self.state.service.manager()?;
        let key = staged.key;
        if let Some((parent, data)) = staged.activation_parent {
            manager.publish(parent, PostStateRootSource::Validator, data)?;
        }
        let operation = match staged.root {
            DeferredStateRootPending::Computed(data) => {
                manager.wait_builder(key)?;
                manager.publish(key, PostStateRootSource::Validator, data.clone())?;
                manager.complete_candidate(key)?;
                tracing::info!(target: "base_root_experiment", hash = %block.hash(), number = block.number, commitment_root = %block.state_root, actual_current_root = %data.root, "ready validator output; Engine response and canonical acceptance follow");
                return Ok(LazyTrieData::ready(data.sorted));
            }
            DeferredStateRootPending::Queue(operation) => Some(operation),
            DeferredStateRootPending::Builder => None,
        };
        let adopted_builder_root = operation.is_none();
        manager.certify_validator(key, operation)?;
        manager.complete_candidate(key)?;
        tracing::info!(target: "base_root_experiment", hash = %block.hash(), number = block.number, commitment_root = %block.state_root, adopted_builder_root, "certified validator output; current root follows in the background");
        // The tree takes an infallible handle, so a failed root stops the node at its first
        // reader, as the health monitor would.
        Ok(LazyTrieData::deferred(move || match manager.wait_validator(key) {
            Ok(Some(data)) => data.sorted,
            Ok(None) => panic!("certified deferred state root {key:?} is no longer retained"),
            Err(error) => panic!("deferred state root {key:?} failed: {error}"),
        }))
    }

    /// Publishes private ready data only after every inner validation check succeeded.
    pub fn publish(
        &self,
        outcome: ValidationOutcome<BasePrimitives>,
    ) -> ValidationOutcome<BasePrimitives> {
        let mut output = match outcome {
            Ok(output) => output,
            Err(error) => {
                self.state.staged.lock().map(|mut slot| slot.take()).ok();
                return Err(error);
            }
        };
        let block = output.executed_block.recovered_block();
        if !self.state.service.controlled(block.timestamp, block.number) {
            return Ok(output);
        }
        base_execution_payload_builder::PostStateRootMetrics::redundant_stock_sorts().increment(1);
        let error = |message: &str| {
            InsertBlockError::new(
                output.executed_block.sealed_block().clone(),
                PostStateRootManager::error(message).into(),
            )
        };
        let staged = self
            .state
            .staged
            .lock()
            .map_err(|_| error("root staging mutex poisoned"))?
            .take()
            .ok_or_else(|| error("missing ready current root"))?;
        if staged.key.hash != block.hash()
            || staged.key.parent_hash != block.parent_hash
            || staged.key.number != block.number
        {
            return Err(error("ready root identity mismatch").into());
        }
        if let Some(expected) = staged.expected_withdrawals_root {
            let got = block.withdrawals_root.ok_or_else(|| {
                InsertBlockError::consensus_error(
                    ConsensusError::other(BaseConsensusError::L2WithdrawalsRootMissing),
                    output.executed_block.sealed_block().clone(),
                )
            })?;
            if got != expected {
                return Err(InsertBlockError::consensus_error(
                    ConsensusError::other(BaseConsensusError::L2WithdrawalsRootMismatch {
                        header: got,
                        exec_res: expected,
                    }),
                    output.executed_block.sealed_block().clone(),
                )
                .into());
            }
        }
        let trie_data = self.certify(staged, block).map_err(|e| {
            InsertBlockError::new(output.executed_block.sealed_block().clone(), e.into())
        })?;
        // Do not read the stock pending handle. The runtime still owns its redundant sorting task;
        // replacing this handle does not cancel it or remove its cost from measurements.
        base_execution_payload_builder::PostStateRootMetrics::validator_ready_outputs()
            .increment(1);
        output.executed_block = ExecutedBlock::with_deferred_trie_data(
            Arc::clone(&output.executed_block.recovered_block),
            Arc::clone(&output.executed_block.execution_output),
            trie_data,
        )
        .with_bal(output.executed_block.bal.clone());
        Ok(output)
    }
}

impl<T, V> EngineValidator<T> for DeferredEngineValidator<V>
where
    T: PayloadTypes<BuiltPayload = BaseBuiltPayload, ExecutionData = ExecutionData>,
    V: EngineValidator<T>,
{
    fn validate_payload_attributes_against_header(
        &self,
        attributes: &T::PayloadAttributes,
        header: &Header,
    ) -> Result<(), InvalidPayloadAttributesError> {
        self.inner.validate_payload_attributes_against_header(attributes, header)
    }
    fn convert_payload_to_block(
        &self,
        payload: ExecutionData,
    ) -> Result<SealedBlock<BaseBlock>, NewPayloadError> {
        self.inner.convert_payload_to_block(payload)
    }
    fn validate_payload(
        &mut self,
        payload: ExecutionData,
        ctx: TreeCtx<'_, BasePrimitives>,
    ) -> ValidationOutcome<BasePrimitives> {
        let outcome = self.inner.validate_payload(payload, ctx);
        self.publish(outcome)
    }
    fn validate_block(
        &mut self,
        block: SealedBlockWithAccessList<BaseBlock>,
        ctx: TreeCtx<'_, BasePrimitives>,
    ) -> ValidationOutcome<BasePrimitives> {
        let outcome = self.inner.validate_block(block, ctx);
        self.publish(outcome)
    }
    fn on_inserted_executed_block(
        &self,
        block: BuiltPayloadExecutedBlock<BasePrimitives>,
    ) -> ProviderResult<ExecutedBlock<BasePrimitives>> {
        let service = &self.state.service;
        let (timestamp, number) = (block.recovered_block.timestamp, block.recovered_block.number);
        let deferred = service.active(timestamp, number);
        if !deferred && service.reexecution(timestamp, number) {
            return Err(PostStateRootManager::error(
                "trusted insertion is unsupported for serial re-execution",
            ));
        }
        let controlled = service.controlled(timestamp, number);
        let key = PostStateRootKey {
            hash: block.recovered_block.hash(),
            parent_hash: block.recovered_block.parent_hash,
            number,
        };
        if deferred {
            // The sequencer trusts its own builder's execution, as ordinary insertion does;
            // other nodes re-execute and check the commitment. A known ancestor root still
            // guards against a header built under a different lag.
            let manager = service.manager()?;
            if let Some(parent) = manager.certified(key.parent_hash)? {
                let committed = manager.committed_ancestor(parent, service.lag)?;
                if manager.wait_validator(committed)?.is_some_and(|data| {
                    data.root != block.recovered_block.state_root
                        || block
                            .recovered_block
                            .withdrawals_root
                            .is_some_and(|root| root != data.withdrawals_root)
                }) {
                    return Err(PostStateRootManager::error(
                        "trusted block commitment differs from its lagged ancestor root",
                    ));
                }
            }
            // The stock hook saves the execution cache from the bundle, then sorts the hashed
            // state into trie data that is replaced below; an empty state keeps that sort free.
            let inserted = self.inner.on_inserted_executed_block(BuiltPayloadExecutedBlock {
                hashed_state: Default::default(),
                ..block
            })?;
            let trie_data = self.certify(
                DeferredStateRootStaged {
                    key,
                    root: DeferredStateRootPending::Builder,
                    activation_parent: None,
                    expected_withdrawals_root: None,
                },
                inserted.recovered_block(),
            )?;
            base_execution_payload_builder::PostStateRootMetrics::trusted_insertions().increment(1);
            return Ok(ExecutedBlock::with_deferred_trie_data(
                inserted.recovered_block,
                inserted.execution_output,
                trie_data,
            )
            .with_bal(inserted.bal));
        }
        let inserted = self.inner.on_inserted_executed_block(block)?;
        if controlled {
            let manager = self.state.service.manager()?;
            manager.retire_trusted_builder(key)?;
            manager.complete_candidate(key)?;
            base_execution_payload_builder::PostStateRootMetrics::trusted_insertions().increment(1);
        }
        Ok(inserted)
    }
    fn on_canonical_head_changed(&self, hash: B256, state: &EngineApiTreeState<BasePrimitives>) {
        self.inner.on_canonical_head_changed(hash, state);
    }
    fn payload_builder_resources(
        &self,
        parent: B256,
        header: &Header,
        timestamp: u64,
        state: &mut EngineApiTreeState<BasePrimitives>,
    ) -> PayloadBuilderResources {
        self.inner.payload_builder_resources(parent, header, timestamp, state)
    }
}

impl<V: WaitForCaches> WaitForCaches for DeferredEngineValidator<V> {
    fn wait_for_caches(&self) -> CacheWaitDurations {
        self.inner.wait_for_caches()
    }
}

/// Base's engine builder preserving stock hook and prewarming installation.
#[derive(Debug, Clone, Default)]
pub struct BaseDeferredEngineValidatorBuilder<EV> {
    /// Existing payload layout and post-execution validator builder.
    pub payload_validator_builder: EV,
    /// Shared custom-chain service. None delegates root work to the untouched stock strategy.
    pub service: Option<Arc<PostStateRootService>>,
}

impl<Node, EV> reth_node_builder::rpc::EngineValidatorBuilder<Node>
    for BaseDeferredEngineValidatorBuilder<EV>
where
    Node: reth_node_api::FullNodeComponents<
            Types: crate::BaseNodeTypes,
            Evm: reth_node_api::ConfigureEngineEvm<ExecutionData, Primitives = BasePrimitives>,
        >,
    EV: reth_node_builder::rpc::PayloadValidatorBuilder<Node>,
    EV::Validator:
        reth_node_api::PayloadValidator<crate::BaseEngineTypes, Block = BaseBlock> + Clone,
{
    type EngineValidator = DeferredEngineValidator<
        reth_engine_tree::tree::BasicEngineValidator<Node::Provider, Node::Evm, EV::Validator>,
    >;

    async fn build_tree_validator(
        self,
        ctx: &reth_node_api::AddOnsContext<'_, Node>,
        tree_config: reth_engine_tree::tree::TreeConfig,
        overlay_manager: OverlayManager<BasePrimitives>,
    ) -> eyre::Result<Self::EngineValidator> {
        let configured_activation = ctx.config.chain.validate_deferred_state_root_schedule()?;
        if configured_activation != self.service.as_ref().and_then(|service| service.activation) {
            eyre::bail!(
                "DeferredStateRoot requires matching builder/validator configuration from the guarded disposable runner"
            );
        }
        if self.service.as_ref().is_some_and(|service| {
            service.activation.is_some()
                || service.cohort != base_execution_payload_builder::PostStateRootCohort::Ordinary
        }) {
            if ctx.config.debug.skip_state_root {
                eyre::bail!("DeferredStateRoot is incompatible with debug.skip-state-root");
            }
            if ctx.config.debug.invalid_block_hook.as_ref().is_some_and(|hooks| !hooks.is_empty()) {
                eyre::bail!(
                    "DeferredStateRoot is incompatible with configured invalid-block diagnostic hooks, including witness"
                );
            }
        }
        // Delegate construction itself, not a copy of its setup. This preserves the exact
        // stock invalid-block hook, txpool prewarming source and every future stock option.
        let mut inner = reth_node_builder::rpc::BasicEngineValidatorBuilder::new(
            self.payload_validator_builder,
        )
        .build_tree_validator(ctx, tree_config, overlay_manager.clone())
        .await?;
        let state = Arc::new(DeferredStateRootState {
            service: self.service.unwrap_or_default(),
            ..Default::default()
        });
        if state.service.activation.is_some()
            || state.service.cohort != base_execution_payload_builder::PostStateRootCohort::Ordinary
        {
            inner = inner.with_state_root_strategy(Arc::new(DeferredStateRootStrategy {
                provider: ctx.node.provider().clone(),
                overlay: overlay_manager,
                state: Arc::clone(&state),
                stock: Default::default(),
            }));
        }
        if state.service.activation.is_some()
            || state.service.cohort != base_execution_payload_builder::PostStateRootCohort::Ordinary
        {
            state.spawn_health_monitor(ctx.node.task_executor());
        }
        Ok(DeferredEngineValidator { inner, state })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reth_primitives_traits::Block;

    use super::*;

    /// External pinned `EngineValidator` cannot be annotated with automock; this insertion-only
    /// double injects the error that the stock implementation currently never returns.
    #[derive(Debug)]
    struct FailedTrustedInsertion;
    impl EngineValidator<base_execution_payload_builder::BasePayloadTypes> for FailedTrustedInsertion {
        fn validate_payload_attributes_against_header(
            &self,
            _: &base_execution_payload_builder::BasePayloadBuilderAttributes<
                base_common_consensus::BaseTxEnvelope,
            >,
            _: &Header,
        ) -> Result<(), InvalidPayloadAttributesError> {
            unreachable!("insertion-only fixture")
        }
        fn convert_payload_to_block(
            &self,
            _: ExecutionData,
        ) -> Result<SealedBlock<BaseBlock>, NewPayloadError> {
            unreachable!("insertion-only fixture")
        }
        fn validate_payload(
            &mut self,
            _: ExecutionData,
            _: TreeCtx<'_, BasePrimitives>,
        ) -> ValidationOutcome<BasePrimitives> {
            unreachable!("insertion-only fixture")
        }
        fn validate_block(
            &mut self,
            _: SealedBlockWithAccessList<BaseBlock>,
            _: TreeCtx<'_, BasePrimitives>,
        ) -> ValidationOutcome<BasePrimitives> {
            unreachable!("insertion-only fixture")
        }
        fn on_inserted_executed_block(
            &self,
            _: BuiltPayloadExecutedBlock<BasePrimitives>,
        ) -> ProviderResult<ExecutedBlock<BasePrimitives>> {
            Err(PostStateRootManager::error("injected inner trusted insertion failure"))
        }
        fn payload_builder_resources(
            &self,
            _: B256,
            _: &Header,
            _: u64,
            _: &mut EngineApiTreeState<BasePrimitives>,
        ) -> PayloadBuilderResources {
            unreachable!("insertion-only fixture")
        }
    }

    /// Failed S insertion must retain builder provenance, with no independent certification.
    #[test]
    fn failed_trusted_insertion_preserves_builder_provenance() {
        let block = BaseBlock::new(
            Header { number: 1, timestamp: 2, ..Default::default() },
            Default::default(),
        )
        .try_into_recovered()
        .unwrap();
        let key = PostStateRootKey {
            hash: block.hash(),
            parent_hash: block.parent_hash,
            number: block.number,
        };
        let state = Arc::new(DeferredStateRootState {
            service: Arc::new(PostStateRootService {
                cohort: base_execution_payload_builder::PostStateRootCohort::SerialTrusted,
                ..Default::default()
            }),
            ..Default::default()
        });
        let manager = state.service.manager().unwrap();
        manager
            .publish(
                key,
                PostStateRootSource::Builder,
                PostStateRootData::new(
                    B256::ZERO,
                    B256::ZERO,
                    &Default::default(),
                    Default::default(),
                ),
            )
            .unwrap();
        let validator = DeferredEngineValidator { inner: FailedTrustedInsertion, state };
        let input = BuiltPayloadExecutedBlock {
            recovered_block: Arc::new(block),
            execution_output: Default::default(),
            hashed_state: Default::default(),
            trie_updates: Default::default(),
        };
        let error = <DeferredEngineValidator<_> as EngineValidator<
            base_execution_payload_builder::BasePayloadTypes,
        >>::on_inserted_executed_block(&validator, input)
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "injected inner trusted insertion failure",
            "inner insertion error must propagate unchanged"
        );
        assert!(
            manager.get(key, PostStateRootSource::Builder).unwrap().is_some(),
            "failed trusted insertion must retain the builder root"
        );
        assert!(
            manager.get(key, PostStateRootSource::Validator).unwrap().is_none(),
            "failed trusted insertion must never fabricate independent validator provenance"
        );
        assert_eq!(
            manager.ready.lock().unwrap().entries.len(),
            1,
            "exactly the original builder entry remains"
        );
        assert_eq!(
            manager.ready.lock().unwrap().order.len(),
            1,
            "failed insertion must preserve the FIFO identity"
        );
        manager.drain().unwrap();
    }

    /// The pinned engine must classify local root failures as fatal, never invalid ancestry.
    #[test]
    fn provider_root_failure_is_engine_fatal_not_consensus_invalid() {
        let kind: reth_engine_tree::tree::error::InsertBlockErrorKind =
            PostStateRootManager::error("injected provider root failure").into();
        assert!(
            matches!(
                kind.ensure_validation_error(),
                Err(reth_engine_tree::tree::error::InsertBlockProcessingError::Fatal(
                    reth_engine_tree::tree::error::InsertBlockFatalError::Provider(_)
                ))
            ),
            "local root errors must reach exactly engine-fatal provider handling, not INVALID ancestry caching"
        );
    }

    /// A real provider-worker panic reaches the runtime's fatal task monitor automatically.
    #[test]
    fn worker_failure_reports_unhealthy_and_drains_without_manual_engine_stop() {
        let runtime = reth_tasks::Runtime::test();
        let fatal = runtime.take_task_manager_handle().unwrap();
        let state = DeferredStateRootState {
            service: Arc::new(PostStateRootService { activation: Some(1), ..Default::default() }),
            ..Default::default()
        };
        state.spawn_health_monitor(&runtime);
        let manager = state.service.manager().unwrap();
        let failed = manager
            .enqueue(Box::new(|| panic!("injected actual root worker failure")))
            .unwrap()
            .wait();
        assert!(failed.is_err(), "actual worker failure must remain an operational error");
        let result = runtime.handle().block_on(async {
            tokio::time::timeout(Duration::from_secs(2), fatal)
                .await
                .expect("health stop must be automatically bounded")
                .unwrap()
        });
        assert!(
            result.is_err(),
            "root health failure must reach the runtime fatal channel without manual terminate"
        );
        assert!(
            manager.worker.lock().unwrap().is_none(),
            "fatal health reporting must account for and join the owned serial worker first"
        );
        assert_eq!(
            manager.ready.lock().unwrap().entries.len(),
            0,
            "failed root must publish exactly zero ready entries"
        );
        runtime.shutdown_timeout(Duration::from_secs(2));
    }

    /// Detached current-root timeouts stop health even if no caller submits newPayload.
    #[test]
    fn detached_builder_timeout_automatically_stops_health_without_validator() {
        let runtime = reth_tasks::Runtime::test();
        let fatal = runtime.take_task_manager_handle().unwrap();
        let state = DeferredStateRootState {
            service: Arc::new(PostStateRootService {
                activation: Some(1),
                limits: base_execution_payload_builder::PostStateRootLimits {
                    timeout: Duration::from_millis(50),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        state.spawn_health_monitor(&runtime);
        let manager = state.service.manager().unwrap();
        let (release, blocked) = std::sync::mpsc::channel();
        let key =
            PostStateRootKey { hash: B256::repeat_byte(1), parent_hash: B256::ZERO, number: 1 };
        manager
            .enqueue_builder(
                key,
                Box::new(move || {
                    blocked.recv_timeout(Duration::from_secs(2)).unwrap();
                    Ok(PostStateRootData::new(
                        B256::ZERO,
                        B256::ZERO,
                        &Default::default(),
                        Default::default(),
                    ))
                }),
            )
            .unwrap();
        let result = runtime.handle().block_on(async {
            tokio::time::timeout(Duration::from_secs(2), fatal)
                .await
                .expect(
                    "detached deadline must automatically stop health without a validator waiter",
                )
                .unwrap()
        });
        assert!(result.is_err(), "detached provider timeout must reach the runtime fatal channel");
        assert!(
            manager.failed.load(std::sync::atomic::Ordering::Acquire),
            "detached timeout must mark the run terminally unhealthy"
        );
        release.send(()).unwrap();
        manager.drain().unwrap();
        assert!(
            manager.worker.lock().unwrap().is_none(),
            "indivisible provider work must remain owned and join after release, never be described as forcibly cancelled"
        );
        assert_eq!(
            manager.ready.lock().unwrap().entries.len(),
            0,
            "late timed-out detached completion must publish exactly zero ready roots"
        );
        runtime.shutdown_timeout(Duration::from_secs(2));
    }

    /// Graceful runtime exit owns all serial root work, rather than dropping its join handle.
    #[test]
    fn graceful_shutdown_drains_root_worker() {
        let runtime = reth_tasks::Runtime::test();
        let state = DeferredStateRootState {
            service: Arc::new(PostStateRootService { activation: Some(1), ..Default::default() }),
            ..Default::default()
        };
        state.spawn_health_monitor(&runtime);
        let manager = state.service.manager().unwrap();
        assert!(
            runtime.graceful_shutdown_with_timeout(Duration::from_secs(2)),
            "graceful shutdown must complete within the configured worker drain bound"
        );
        assert!(
            manager.worker.lock().unwrap().is_none(),
            "graceful shutdown must join the serial root worker exactly once"
        );
        runtime.shutdown_timeout(Duration::from_secs(2));
    }
}
