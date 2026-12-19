//! [`NodeActor`] implementation for the derivation sub-routine.

use std::sync::Arc;

use alloy_primitives::B256;
use async_trait::async_trait;
use base_consensus_derive::{
    ActivationSignal, Pipeline, PipelineError, PipelineErrorKind, ResetError, Signal,
    SignalReceiver, StepResult,
};
use base_consensus_safedb::{SafeDBError, SafeHeadListener};
use base_protocol::{AttributesWithParent, BlockInfo, L2BlockInfo};
use thiserror::Error;
use tokio::{
    select,
    sync::{mpsc, watch},
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

use crate::{
    CancellableContext, DerivationActorRequest, DerivationEngineClient, DerivationState,
    DerivationStateMachine, DerivationStateTransitionError, DerivationStateUpdate, Metrics,
    NodeActor, ResetReason, actors::derivation::L2Finalizer,
};

/// The [`NodeActor`] for the derivation sub-routine.
///
/// This actor is responsible for receiving messages from [`NodeActor`]s and stepping the
/// derivation pipeline forward to produce new payload attributes. The actor then sends the payload
/// to the [`NodeActor`] responsible for the execution sub-routine.
#[derive(Debug)]
pub struct DerivationActor<DerivationEngineClient_, PipelineSignalReceiver>
where
    DerivationEngineClient_: DerivationEngineClient,
    PipelineSignalReceiver: Pipeline + SignalReceiver,
{
    /// The cancellation token, shared between all tasks.
    cancellation_token: CancellationToken,
    /// The channel on which all inbound requests are received by the [`DerivationActor`].
    inbound_request_rx: mpsc::Receiver<DerivationActorRequest>,
    /// The Engine client used to interact with the engine.
    engine_client: DerivationEngineClient_,

    /// The derivation pipeline.
    pipeline: PipelineSignalReceiver,
    /// Publishes the L1 origin the derivation pipeline has advanced to.
    derivation_origin_tx: watch::Sender<Option<BlockInfo>>,
    /// The state machine controlling when derivation can occur.
    derivation_state_machine: DerivationStateMachine,
    /// The [`L2Finalizer`] tracks derived L2 blocks awaiting finalization.
    pub finalizer: L2Finalizer,
    /// The safe head database listener for recording L1→L2 safe head mappings.
    safe_head_listener: Arc<dyn SafeHeadListener>,
    /// L1 block zero, used to anchor L2 genesis in `SafeDB` on a genesis reset.
    ///
    /// `None` when `SafeDB` is disabled or not configured with an L1 block zero anchor.
    l1_block_zero: Option<BlockInfo>,
    /// The expected `(block_number, parent_hash, derived_from)` for the most recently sent
    /// (unconfirmed) derived payload attributes.
    ///
    /// Set in [`attempt_derivation`] when derived attributes are dispatched to the engine and
    /// consumed in [`ProcessEngineSafeHeadUpdateRequest`] so `SafeDB` only records blocks that
    /// confirm locally derived attributes, keyed by their L1 inclusion block rather than epoch
    /// origin. Cleared on reset.
    ///
    /// [`attempt_derivation`]: Self::attempt_derivation
    /// [`ProcessEngineSafeHeadUpdateRequest`]: DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest
    pending_derived_head: Option<(u64, B256, BlockInfo)>,
}

impl<DerivationEngineClient_, PipelineSignalReceiver> CancellableContext
    for DerivationActor<DerivationEngineClient_, PipelineSignalReceiver>
where
    DerivationEngineClient_: DerivationEngineClient,
    PipelineSignalReceiver: Pipeline + SignalReceiver + Send + Sync,
{
    fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.cancellation_token.cancelled()
    }
}

impl<DerivationEngineClient_, PipelineSignalReceiver>
    DerivationActor<DerivationEngineClient_, PipelineSignalReceiver>
where
    DerivationEngineClient_: DerivationEngineClient,
    PipelineSignalReceiver: Pipeline + SignalReceiver,
{
    /// Creates a new instance of the [`DerivationActor`].
    pub fn new(
        engine_client: DerivationEngineClient_,
        cancellation_token: CancellationToken,
        inbound_request_rx: mpsc::Receiver<DerivationActorRequest>,
        pipeline: PipelineSignalReceiver,
        safe_head_listener: Arc<dyn SafeHeadListener>,
        l1_block_zero: Option<BlockInfo>,
        derivation_origin_tx: watch::Sender<Option<BlockInfo>>,
    ) -> Self {
        Self {
            cancellation_token,
            pipeline,
            derivation_origin_tx,
            inbound_request_rx,
            engine_client,
            derivation_state_machine: DerivationStateMachine::default(),
            finalizer: L2Finalizer::default(),
            safe_head_listener,
            l1_block_zero,
            pending_derived_head: None,
        }
    }

    fn publish_derivation_origin(&self) {
        self.derivation_origin_tx.send_replace(self.pipeline.origin());
    }

    /// Sends a finalized L2 block to the engine when the retained finalized L1 signal makes one
    /// eligible.
    async fn try_finalize_pending(&mut self) -> Result<(), DerivationError> {
        if let Some(l2_block_number) = self.finalizer.try_finalize_pending() {
            self.engine_client
                .send_finalized_l2_block(l2_block_number)
                .await
                .map_err(|e| DerivationError::Sender(Box::new(e)))?;
        }

        Ok(())
    }

    /// Truncates `SafeDB` to match the resume point of an engine reset or EL sync completion.
    ///
    /// Matches `op-node` and `kona`: on a genesis reset, clears prior history and anchors L2
    /// genesis at L1 block zero; if the recorded `SafeDB` tip is strictly behind `resume_head`
    /// (for example after EL snap-sync skipped ahead of older history), clears the database to
    /// avoid leaving a gap; otherwise truncates entries at or above `resume_head`.
    async fn reset_safe_db(&self, resume_head: L2BlockInfo, reason: &'static str) {
        if resume_head.block_info.id() == self.pipeline.rollup_config().genesis.l2 {
            if let Err(e) = self.safe_head_listener.clear().await {
                error!(target: "derivation", error = %e, reason, "failed to clear safe head db on genesis reset — DB may be inconsistent");
            } else if let Some(l1_block_zero) = self.l1_block_zero
                && let Err(e) =
                    self.safe_head_listener.safe_head_updated(resume_head, l1_block_zero).await
            {
                error!(target: "derivation", error = %e, reason, "failed to record genesis safe head");
            }
            return;
        }

        match self.safe_head_listener.last_entry().await {
            Ok(tip) if tip.safe_head.number < resume_head.block_info.number => {
                warn!(
                    target: "derivation",
                    reason,
                    resume_head = resume_head.block_info.number,
                    tip = tip.safe_head.number,
                    "SafeDB tip is below the resume point; clearing history to avoid a gap"
                );
                if let Err(e) = self.safe_head_listener.clear().await {
                    error!(target: "derivation", error = %e, reason, "failed to clear safe head db — DB may be inconsistent");
                }
                return;
            }
            Ok(_) | Err(SafeDBError::NotFound | SafeDBError::Disabled) => {}
            Err(e) => {
                warn!(
                    target: "derivation",
                    error = %e,
                    reason,
                    resume_head = resume_head.block_info.number,
                    "failed to read safe head db tip before reset"
                );
            }
        }

        if let Err(e) = self.safe_head_listener.safe_head_reset(resume_head).await {
            error!(target: "derivation", error = %e, reason, "failed to reset safe head db — DB may be inconsistent");
        }
    }

    /// Handles a [`Signal`] received over the derivation signal receiver channel.
    async fn signal(&mut self, signal: Signal) {
        if let Signal::Reset(reset) = signal {
            Metrics::derivation_l1_origin().absolute(reset.l2_safe_head.l1_origin.number);
            // Clear the finalization queue on reset.
            self.finalizer.clear();
            // Discard any in-flight derived attributes so that a stale pre-reset L1 inclusion
            // block is never recorded for a post-reset safe head confirmation.
            self.pending_derived_head = None;

            self.reset_safe_db(reset.l2_safe_head, "engine reset").await;
        }

        match self.pipeline.signal(signal).await {
            Ok(_) => {
                self.publish_derivation_origin();
                info!(target: "derivation", ?signal, "[SIGNAL] Executed Successfully");
            }
            Err(e) => {
                error!(target: "derivation", ?e, ?signal, "Failed to signal derivation pipeline")
            }
        }
    }

    /// Attempts to step the derivation pipeline forward as much as possible in order to produce the
    /// next safe payload.
    async fn produce_next_attributes(&mut self) -> Result<AttributesWithParent, DerivationError> {
        // As we start the safe head at the disputed block's parent, we step the pipeline until the
        // first attributes are produced. All batches at and before the safe head will be
        // dropped, so the first payload will always be the disputed one.
        loop {
            let step_result =
                base_metrics::time!(Metrics::derivation_pipeline_step_duration_seconds(), {
                    self.pipeline
                        .step(self.derivation_state_machine.last_confirmed_safe_head())
                        .await
                });
            match step_result {
                StepResult::PreparedAttributes => { /* continue; attributes will be sent off. */ }
                StepResult::AdvancedOrigin => {
                    let origin =
                        self.pipeline.origin().ok_or(PipelineError::MissingOrigin.crit())?;

                    Metrics::derivation_l1_origin().absolute(origin.number);
                    self.derivation_origin_tx.send_replace(Some(origin));
                    debug!(target: "derivation", l1_block = origin.number, "Advanced L1 origin");
                }
                StepResult::OriginAdvanceErr(e) | StepResult::StepFailed(e) => {
                    match e {
                        PipelineErrorKind::Temporary(e) => {
                            // NotEnoughData is transient, and doesn't imply we need to wait for
                            // more data. We can continue stepping until we receive an Eof.
                            if matches!(e, PipelineError::NotEnoughData) {
                                continue;
                            }

                            debug!(
                                target: "derivation",
                                "Exhausted data source for now; Yielding until the chain has extended."
                            );
                            return Err(DerivationError::Yield);
                        }
                        PipelineErrorKind::Reset(e) => {
                            warn!(target: "derivation", error = %e, "Derivation pipeline is being reset");

                            if matches!(e, ResetError::HoloceneActivation) {
                                self.pipeline
                                    .signal(
                                        ActivationSignal {
                                            l2_safe_head: self
                                                .derivation_state_machine
                                                .last_confirmed_safe_head(),
                                        }
                                        .signal(),
                                    )
                                    .await?;
                            } else {
                                let reason = if matches!(&e, ResetError::ReorgDetected(..)) {
                                    ResetReason::DerivationL1Reorg
                                } else {
                                    ResetReason::DerivationPipeline
                                };
                                if let ResetError::ReorgDetected(expected, new) = e {
                                    warn!(
                                        target: "derivation",
                                        %expected,
                                        %new,
                                        "L1 reorg detected"
                                    );

                                    Metrics::l1_reorg_count().increment(1);
                                }
                                self.finalizer.clear();
                                self.engine_client
                                    .reset_engine_forkchoice(reason)
                                    .await
                                    .map_err(|e| {
                                        error!(target: "derivation", ?e, "Failed to send reset request");
                                        DerivationError::Sender(Box::new(e))
                                    })?;
                                self.derivation_state_machine
                                    .update(&DerivationStateUpdate::SignalNeeded)?;
                                return Err(DerivationError::Yield);
                            }
                        }
                        PipelineErrorKind::Critical(_) => {
                            error!(target: "derivation", error = %e, "Critical derivation error");
                            Metrics::derivation_critical_errors().increment(1);
                            return Err(e.into());
                        }
                    }
                }
            }

            // If there are any new attributes, send them to the execution actor.
            if let Some(attrs) = self.pipeline.next() {
                return Ok(attrs);
            }
        }
    }

    async fn handle_derivation_actor_request(
        &mut self,
        request_type: DerivationActorRequest,
    ) -> Result<(), DerivationError> {
        match request_type {
            DerivationActorRequest::ProcessEngineSignalRequest(signal) => {
                self.signal(*signal).await;
                self.derivation_state_machine.update(&DerivationStateUpdate::SignalProcessed)?;
            }
            DerivationActorRequest::ProcessFinalizedL1Block(finalized_l1_block) => {
                // Retain the signal even when no derived L2 blocks are currently queued. The
                // finalizer will retry it after derivation rebuilds the safe head.
                if let Some(l2_block_number) =
                    self.finalizer.process_finalized_l1_block(*finalized_l1_block)
                {
                    self.engine_client
                        .send_finalized_l2_block(l2_block_number)
                        .await
                        .map_err(|e| DerivationError::Sender(Box::new(e)))?;
                }
            }
            DerivationActorRequest::ProcessL1HeadUpdateRequest(l1_head) => {
                info!(target: "derivation", l1_head = ?*l1_head, "Processing l1 head update");

                self.derivation_state_machine.update(&DerivationStateUpdate::L1DataReceived)?;

                self.attempt_derivation().await?;
            }
            DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest(safe_head) => {
                info!(target: "derivation", safe_head = ?*safe_head, "Received safe head from engine.");

                // Record only safe heads that confirm locally derived attributes, keyed by the L1
                // inclusion block (`derived_from`). Non-derived engine safe head updates (such as
                // the post-reset safe head notification) are not written to SafeDB (matching
                // op-node and kona).
                if let Some((expected_number, expected_parent_hash, l1_block)) =
                    self.pending_derived_head.take()
                {
                    if safe_head.block_info.number == expected_number
                        && safe_head.block_info.parent_hash == expected_parent_hash
                    {
                        if let Err(e) =
                            self.safe_head_listener.safe_head_updated(*safe_head, l1_block).await
                        {
                            error!(target: "derivation", error = %e, "failed to record safe head update");
                        }
                    } else {
                        warn!(
                            target: "derivation",
                            expected_number,
                            safe_head = safe_head.block_info.number,
                            "safe head does not match derived attributes awaiting confirmation; skipping SafeDB update"
                        );
                    }
                }

                self.derivation_state_machine
                    .update(&DerivationStateUpdate::NewAttributesConfirmed(safe_head))?;

                // A reset clears derived candidates, but the finalized L1 signal is retained.
                // Retry after the rebuilt safe head is confirmed, matching op-node's
                // safe-derived finalization trigger.
                self.try_finalize_pending().await?;

                self.attempt_derivation().await?;
            }
            DerivationActorRequest::ProcessEngineSyncCompletionRequest(safe_head) => {
                info!(target: "derivation", "Engine finished syncing, starting derivation.");

                // Truncate (or clear if EL sync skipped past recorded history) SafeDB when EL sync
                // completes, matching op-node and kona.
                self.reset_safe_db(*safe_head, "EL sync completion").await;

                self.derivation_state_machine
                    .update(&DerivationStateUpdate::ELSyncCompleted(safe_head))?;

                self.attempt_derivation().await?;
            }
            #[cfg(test)]
            DerivationActorRequest::CurrentStateRequest(result_tx) => {
                if result_tx.send(self.derivation_state_machine.current_state()).is_err() {
                    warn!(target: "derivation", "failed to return derivation state to test observer");
                }
            }
        }

        Ok(())
    }

    /// Attempts to process the next payload attributes.
    async fn attempt_derivation(&mut self) -> Result<(), DerivationError> {
        if self.derivation_state_machine.current_state() != DerivationState::Deriving {
            info!(target: "derivation", derivation_state=?self.derivation_state_machine, "Skipping derivation.");
            return Ok(());
        }

        info!(target: "derivation", derivation_state=self.derivation_state_machine.confirmed_safe_head.block_info.number, "Attempting derivation.");
        debug!(target: "derivation", derivation_state=?self.derivation_state_machine, "Attempting derivation.");

        // Advance the pipeline as much as possible, new data may be available or there still may be
        // payloads in the attributes queue.
        let payload_attributes = match self.produce_next_attributes().await {
            Ok(attrs) => attrs,
            Err(DerivationError::Yield) => {
                info!(target: "derivation", "Yielding derivation until more data is available.");
                self.derivation_state_machine.update(&DerivationStateUpdate::MoreDataNeeded)?;
                return Ok(());
            }
            Err(e) => {
                return Err(e);
            }
        };
        trace!(target: "derivation", ?payload_attributes, "Produced payload attributes.");

        self.derivation_state_machine.update(&DerivationStateUpdate::NewAttributesDerived(
            Box::new(payload_attributes.clone()),
        ))?;

        // Enqueue the payload attributes for finalization tracking.
        self.finalizer.enqueue_for_finalization(&payload_attributes);

        // Remember the derived block identity and its L1 inclusion block so that when the engine
        // confirms this safe head we key the SafeDB entry by inclusion block rather than epoch
        // origin.
        self.pending_derived_head = payload_attributes.derived_from.map(|derived_from| {
            (
                payload_attributes.parent.block_info.number + 1,
                payload_attributes.parent.block_info.hash,
                derived_from,
            )
        });

        // Send payload attributes out for processing.
        self.engine_client
            .send_derived_attributes(payload_attributes)
            .await
            .map_err(|e| DerivationError::Sender(Box::new(e)))?;

        Ok(())
    }
}

#[async_trait]
impl<DerivationEngineClient_, PipelineSignalReceiver> NodeActor
    for DerivationActor<DerivationEngineClient_, PipelineSignalReceiver>
where
    DerivationEngineClient_: DerivationEngineClient + 'static,
    PipelineSignalReceiver: Pipeline + SignalReceiver + Send + Sync + 'static,
{
    type Error = DerivationError;
    type StartData = ();

    async fn start(mut self, _: Self::StartData) -> Result<(), Self::Error> {
        info!(target: "derivation", "Starting derivation");
        loop {
            let mut recv_timer = base_metrics::timed!(
                Metrics::derivation_actor_inbound_recv_wait_duration_seconds()
            );
            select! {
                biased;

                _ = self.cancellation_token.cancelled() => {
                    recv_timer.disarm();
                    info!(
                        target: "derivation",
                        "Received shutdown signal. Exiting derivation task."
                    );
                    return Ok(());
                }
                req = self.inbound_request_rx.recv() => {
                    recv_timer.stop();
                    let Some(request_type) = req else {
                        error!(target: "derivation", "DerivationActor inbound request receiver closed unexpectedly");
                        self.cancellation_token.cancel();
                        return Err(DerivationError::RequestReceiveFailed);
                    };

                    self.handle_derivation_actor_request(request_type).await?;
                }
            }
        }
    }
}

/// An error from the [`DerivationActor`].
#[derive(Error, Debug)]
pub enum DerivationError {
    /// An error originating from the derivation pipeline.
    #[error(transparent)]
    Pipeline(#[from] PipelineErrorKind),
    /// Waiting for more data to be available.
    #[error("Waiting for more data to be available")]
    Yield,
    /// An error originating from the broadcast sender.
    #[error("Failed to send event to broadcast sender: {0}")]
    Sender(Box<dyn std::error::Error + Send>),
    /// Failed to receive inbound request
    #[error("Failed to receive inbound request")]
    RequestReceiveFailed,
    /// An invalid state transition occurred.
    #[error(transparent)]
    StateTransitionError(#[from] DerivationStateTransitionError),
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Arc};

    use alloy_eips::BlockNumHash;
    use alloy_primitives::B256;
    use async_trait::async_trait;
    use base_common_genesis::{ChainGenesis, RollupConfig, SystemConfig};
    use base_common_rpc_types_engine::BasePayloadAttributes;
    use base_consensus_derive::{
        OriginProvider, Pipeline, PipelineError, PipelineErrorKind, PipelineResult, ResetSignal,
        Signal, SignalReceiver, StepResult,
    };
    use base_consensus_safedb::{SafeDB, SafeDBError, SafeDBReader, SafeHeadListener};
    use base_protocol::{AttributesWithParent, BlockInfo, L2BlockInfo};
    use tokio::sync::{mpsc, watch};
    use tokio_util::sync::CancellationToken;

    use super::DerivationActor;
    use crate::{
        DerivationActorRequest, actors::derivation::engine_client::MockDerivationEngineClient,
    };

    /// Hand-rolled stub for `base_consensus_derive::{Pipeline, OriginProvider, SignalReceiver, Iterator}`.
    /// `mockall::automock` cannot mock this external multi-trait combination (`Iterator` + async traits).
    #[derive(Debug)]
    struct StubPipeline {
        rollup_config: RollupConfig,
        origin: Option<BlockInfo>,
        queued_attributes: VecDeque<AttributesWithParent>,
        next_attributes: Option<AttributesWithParent>,
    }

    impl StubPipeline {
        fn new(genesis_l2: BlockNumHash) -> Self {
            Self {
                rollup_config: RollupConfig {
                    genesis: ChainGenesis { l2: genesis_l2, ..Default::default() },
                    ..Default::default()
                },
                origin: None,
                queued_attributes: VecDeque::new(),
                next_attributes: None,
            }
        }
    }

    impl Iterator for StubPipeline {
        type Item = AttributesWithParent;

        fn next(&mut self) -> Option<Self::Item> {
            self.next_attributes.take()
        }
    }

    impl OriginProvider for StubPipeline {
        fn origin(&self) -> Option<BlockInfo> {
            self.origin
        }
    }

    #[async_trait]
    impl Pipeline for StubPipeline {
        fn peek(&self) -> Option<&AttributesWithParent> {
            self.next_attributes.as_ref()
        }

        async fn step(&mut self, _cursor: L2BlockInfo) -> StepResult {
            if let Some(attrs) = self.queued_attributes.pop_front() {
                self.next_attributes = Some(attrs);
                StepResult::PreparedAttributes
            } else {
                StepResult::StepFailed(PipelineError::Eof.temp())
            }
        }

        fn rollup_config(&self) -> &RollupConfig {
            &self.rollup_config
        }

        async fn system_config_by_l2_hash(
            &mut self,
            _hash: B256,
        ) -> Result<SystemConfig, PipelineErrorKind> {
            Ok(SystemConfig::default())
        }
    }

    #[async_trait]
    impl SignalReceiver for StubPipeline {
        async fn signal(&mut self, _signal: Signal) -> PipelineResult<()> {
            Ok(())
        }
    }

    fn l1_block(hash: u8, number: u64) -> BlockInfo {
        BlockInfo {
            hash: B256::from([hash; 32]),
            number,
            parent_hash: B256::ZERO,
            timestamp: number * 12,
        }
    }

    fn l2_block(
        hash: u8,
        number: u64,
        parent_hash: u8,
        l1_origin_hash: u8,
        l1_origin_number: u64,
    ) -> L2BlockInfo {
        L2BlockInfo {
            block_info: BlockInfo {
                hash: B256::from([hash; 32]),
                number,
                parent_hash: B256::from([parent_hash; 32]),
                timestamp: number * 2,
            },
            l1_origin: BlockNumHash {
                number: l1_origin_number,
                hash: B256::from([l1_origin_hash; 32]),
            },
            seq_num: 0,
        }
    }

    fn make_actor(
        engine_client: MockDerivationEngineClient,
        pipeline: StubPipeline,
        safe_db: Arc<SafeDB>,
        l1_block_zero: Option<BlockInfo>,
    ) -> DerivationActor<MockDerivationEngineClient, StubPipeline> {
        let (_tx, rx) = mpsc::channel(8);
        let (origin_tx, _origin_rx) = watch::channel(None);
        DerivationActor::new(
            engine_client,
            CancellationToken::new(),
            rx,
            pipeline,
            safe_db,
            l1_block_zero,
            origin_tx,
        )
    }

    /// Regression test for IMMF-724: a plain restart sends `Signal::Reset`, a safe-head update,
    /// and `ELSyncCompleted` before any new block is derived. `SafeDB` must retain all historical
    /// entries (including genesis) and never fabricate a zero-hash record at L1 block 0.
    #[tokio::test]
    async fn restart_reset_preserves_safedb_history_and_avoids_zero_anchor() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SafeDB::open(dir.path().join("safe.redb")).unwrap());
        let l1_zero = l1_block(0xE9, 0);
        let genesis = l2_block(0x5A, 0, 0x00, 0xE9, 0);
        let l2_18 = l2_block(0x18, 18, 0x17, 0x03, 3);
        let l2_79 = l2_block(0x79, 79, 0x78, 0x05, 5);
        let l2_199 = l2_block(0xC7, 199, 0xC6, 0x07, 7);
        let l2_379 = l2_block(0xDF, 379, 0xDE, 0x08, 8);

        db.safe_head_updated(genesis, l1_zero).await.unwrap();
        db.safe_head_updated(l2_18, l1_block(0x04, 4)).await.unwrap();
        db.safe_head_updated(l2_79, l1_block(0x06, 6)).await.unwrap();
        db.safe_head_updated(l2_199, l1_block(0x08, 8)).await.unwrap();
        db.safe_head_updated(l2_379, l1_block(0x0A, 10)).await.unwrap();

        let mut actor = make_actor(
            MockDerivationEngineClient::new(),
            StubPipeline::new(genesis.block_info.id()),
            Arc::clone(&db),
            Some(l1_zero),
        );

        // Exact startup sequence sent by EngineProcessor on restart: Reset -> SafeHead -> SyncDone.
        actor
            .handle_derivation_actor_request(DerivationActorRequest::ProcessEngineSignalRequest(
                Box::new(ResetSignal { l2_safe_head: l2_379 }.signal()),
            ))
            .await
            .unwrap();
        actor
            .handle_derivation_actor_request(
                DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest(Box::new(l2_379)),
            )
            .await
            .unwrap();
        actor
            .handle_derivation_actor_request(
                DerivationActorRequest::ProcessEngineSyncCompletionRequest(Box::new(l2_379)),
            )
            .await
            .unwrap();

        let at_1 = db.safe_head_at_l1(1).await.unwrap();
        assert_eq!(at_1.l1_block, l1_zero.id());
        assert_eq!(at_1.safe_head, genesis.block_info.id());

        let at_4 = db.safe_head_at_l1(4).await.unwrap();
        assert_eq!(at_4.l1_block, l1_block(0x04, 4).id());
        assert_eq!(at_4.safe_head, l2_18.block_info.id());

        let at_6 = db.safe_head_at_l1(6).await.unwrap();
        assert_eq!(at_6.l1_block, l1_block(0x06, 6).id());
        assert_eq!(at_6.safe_head, l2_79.block_info.id());

        let at_8 = db.safe_head_at_l1(8).await.unwrap();
        assert_eq!(at_8.l1_block, l1_block(0x08, 8).id());
        assert_eq!(at_8.safe_head, l2_199.block_info.id());

        let at_10 = db.safe_head_at_l1(10).await.unwrap();
        assert_eq!(at_10.l1_block, l1_block(0x0A, 10).id());
        assert_eq!(at_10.safe_head, l2_379.block_info.id());
    }

    /// Regression test for IMMF-724 + IMMF-1462 on a mid-run reorg reset: `DerivationActor::signal`
    /// must truncate to the rewound `ResetSignal::l2_safe_head` (not the stale pre-reset
    /// `last_confirmed_safe_head`), and `SafeDB` must re-anchor at the inclusion block rather than
    /// `l1_origin`.
    #[tokio::test]
    async fn mid_run_reorg_reset_truncates_to_signal_target_preserving_monotonicity() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SafeDB::open(dir.path().join("safe.redb")).unwrap());
        let l1_zero = l1_block(0xE9, 0);
        let genesis = l2_block(0x5A, 0, 0x00, 0xE9, 0);
        let l2_950 = l2_block(0xAA, 950, 0xA9, 0x98, 98);
        let l2_1000 = l2_block(0xBB, 1000, 0xBA, 0x64, 100);
        let l2_1010 = l2_block(0xCC, 1010, 0xCB, 0x65, 101);

        db.safe_head_updated(genesis, l1_zero).await.unwrap();
        db.safe_head_updated(l2_950, l1_block(0x66, 102)).await.unwrap();
        db.safe_head_updated(l2_1000, l1_block(0x69, 105)).await.unwrap();
        db.safe_head_updated(l2_1010, l1_block(0x6A, 106)).await.unwrap();

        let mut actor = make_actor(
            MockDerivationEngineClient::new(),
            StubPipeline::new(genesis.block_info.id()),
            Arc::clone(&db),
            Some(l1_zero),
        );
        actor
            .handle_derivation_actor_request(
                DerivationActorRequest::ProcessEngineSyncCompletionRequest(Box::new(l2_1010)),
            )
            .await
            .unwrap();

        // Reorg back to L2 1000 (origin 100, included at L1 105) while last_confirmed is L2 1010.
        actor
            .handle_derivation_actor_request(DerivationActorRequest::ProcessEngineSignalRequest(
                Box::new(ResetSignal { l2_safe_head: l2_1000 }.signal()),
            ))
            .await
            .unwrap();
        actor
            .handle_derivation_actor_request(
                DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest(Box::new(l2_1000)),
            )
            .await
            .unwrap();

        // L1 100 must NOT claim L2 1000; it still resolves to genesis.
        let at_100 = db.safe_head_at_l1(100).await.unwrap();
        assert_eq!(at_100.l1_block, l1_zero.id());
        assert_eq!(at_100.safe_head, genesis.block_info.id());

        // Surviving L1 102 -> L2 950 remains monotonic below L1 105 -> L2 1000.
        let at_103 = db.safe_head_at_l1(103).await.unwrap();
        assert_eq!(at_103.l1_block, l1_block(0x66, 102).id());
        assert_eq!(at_103.safe_head, l2_950.block_info.id());

        // L1 105 preserves its inclusion block hash; orphaned L1 106 -> L2 1010 was truncated.
        let at_106 = db.safe_head_at_l1(106).await.unwrap();
        assert_eq!(at_106.l1_block, l1_block(0x69, 105).id());
        assert_eq!(at_106.safe_head, l2_1000.block_info.id());
    }

    #[tokio::test]
    async fn genesis_reset_records_genesis_at_l1_block_zero() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SafeDB::open(dir.path().join("safe.redb")).unwrap());
        let l1_zero = l1_block(0xE9, 0);
        let genesis = l2_block(0x5A, 0, 0x00, 0x10, 100);
        let mut actor = make_actor(
            MockDerivationEngineClient::new(),
            StubPipeline::new(genesis.block_info.id()),
            Arc::clone(&db),
            Some(l1_zero),
        );

        // Fresh start at genesis records genesis at L1 block 0 (even when genesis.l1 > 0).
        actor
            .handle_derivation_actor_request(DerivationActorRequest::ProcessEngineSignalRequest(
                Box::new(ResetSignal { l2_safe_head: genesis }.signal()),
            ))
            .await
            .unwrap();
        let at_0 = db.safe_head_at_l1(0).await.unwrap();
        assert_eq!(at_0.l1_block, l1_zero.id());
        assert_eq!(at_0.safe_head, genesis.block_info.id());

        // Resetting back to genesis after later writes wipes them and re-anchors genesis at L1 0.
        db.safe_head_updated(l2_block(0x18, 18, 0x17, 0x11, 105), l1_block(0x12, 108))
            .await
            .unwrap();
        actor
            .handle_derivation_actor_request(DerivationActorRequest::ProcessEngineSignalRequest(
                Box::new(ResetSignal { l2_safe_head: genesis }.signal()),
            ))
            .await
            .unwrap();
        let at_108 = db.safe_head_at_l1(108).await.unwrap();
        assert_eq!(at_108.l1_block, l1_zero.id());
        assert_eq!(at_108.safe_head, genesis.block_info.id());
    }

    #[tokio::test]
    async fn el_sync_jump_ahead_clears_stale_safedb() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SafeDB::open(dir.path().join("safe.redb")).unwrap());
        let l1_zero = l1_block(0xE9, 0);
        let genesis = l2_block(0x5A, 0, 0x00, 0xE9, 0);
        db.safe_head_updated(genesis, l1_zero).await.unwrap();
        db.safe_head_updated(l2_block(0x11, 100, 0x10, 0x30, 48), l1_block(0x32, 50))
            .await
            .unwrap();

        let mut actor = make_actor(
            MockDerivationEngineClient::new(),
            StubPipeline::new(genesis.block_info.id()),
            Arc::clone(&db),
            Some(l1_zero),
        );
        let jumped_head = l2_block(0xFF, 500, 0xFE, 0xC8, 200);
        actor
            .handle_derivation_actor_request(
                DerivationActorRequest::ProcessEngineSyncCompletionRequest(Box::new(jumped_head)),
            )
            .await
            .unwrap();

        assert!(matches!(db.last_entry().await, Err(SafeDBError::NotFound)));
        assert!(matches!(db.safe_head_at_l1(50).await, Err(SafeDBError::NotFound)));
    }

    #[tokio::test]
    async fn derived_confirmation_records_inclusion_block_while_non_derived_update_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SafeDB::open(dir.path().join("safe.redb")).unwrap());
        let l1_zero = l1_block(0xE9, 0);
        let genesis = l2_block(0x5A, 0, 0x00, 0xE9, 0);
        let l1_5 = l1_block(0x05, 5);
        let derived_l2_1 = l2_block(0x01, 1, 0x5A, 0x03, 3);
        let unrequested_l2_2 = l2_block(0x02, 2, 0x01, 0x06, 6);

        let mut pipeline = StubPipeline::new(genesis.block_info.id());
        pipeline.queued_attributes.push_back(AttributesWithParent {
            attributes: BasePayloadAttributes::default(),
            parent: genesis,
            derived_from: Some(l1_5),
            is_last_in_span: true,
        });

        let mut engine_client = MockDerivationEngineClient::new();
        engine_client.expect_send_derived_attributes().times(1).returning(|_| Ok(()));

        let mut actor = make_actor(engine_client, pipeline, Arc::clone(&db), Some(l1_zero));
        actor
            .handle_derivation_actor_request(
                DerivationActorRequest::ProcessEngineSyncCompletionRequest(Box::new(genesis)),
            )
            .await
            .unwrap();
        // Engine confirms the locally derived block 1.
        actor
            .handle_derivation_actor_request(
                DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest(Box::new(derived_l2_1)),
            )
            .await
            .unwrap();
        // A post-reset safe head update (no pending derived attributes) must not write by l1_origin.
        actor
            .handle_derivation_actor_request(DerivationActorRequest::ProcessEngineSignalRequest(
                Box::new(ResetSignal { l2_safe_head: derived_l2_1 }.signal()),
            ))
            .await
            .unwrap();
        actor
            .handle_derivation_actor_request(
                DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest(Box::new(
                    unrequested_l2_2,
                )),
            )
            .await
            .unwrap();

        let at_4 = db.safe_head_at_l1(4).await.unwrap();
        assert_eq!(at_4.l1_block, l1_zero.id());
        assert_eq!(at_4.safe_head, genesis.block_info.id());

        let at_6 = db.safe_head_at_l1(6).await.unwrap();
        assert_eq!(at_6.l1_block, l1_5.id());
        assert_eq!(at_6.safe_head, derived_l2_1.block_info.id());
    }
}
