//! [`NodeActor`] implementation for the derivation sub-routine.

use std::{sync::Arc, time::Duration};

use alloy_consensus::crypto::RecoveryError;
use alloy_primitives::{B256, Bytes};
use async_trait::async_trait;
use base_common_genesis::BaseFeature;
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_consensus_derive::{
    ActivationSignal, Pipeline, PipelineError, PipelineErrorKind, ResetError, ResetSignal, Signal,
    SignalReceiver, StepResult,
};
use base_consensus_safedb::{SafeDBError, SafeHeadListener};
use base_protocol::{AttributesWithParent, BlockInfo, L2BlockInfo};
use thiserror::Error;
use tokio::{
    select,
    sync::{mpsc, watch},
    time::{Instant, sleep_until},
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

use crate::{
    CancellableContext, DerivationActorRequest, DerivationEngineClient, DerivationState,
    DerivationStateMachine, DerivationStateTransitionError, DerivationStateUpdate,
    EngineClientError, Metrics, NodeActor, ResetReason, actors::derivation::L2Finalizer,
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
    /// Retry state of the current reset recovery.
    reset_recovery: ResetRecovery,
}

/// Backoff for one reset recovery. Ends when the pipeline accepts a reset that no step
/// requested, or when a step produces attributes or waits for L1 data.
#[derive(Debug, Default)]
pub struct ResetRecovery {
    /// Retry deadline and the failed operation to repeat.
    retry: Option<(Instant, DerivationResetRetry)>,
    /// Retries scheduled during this recovery, including engine round trips.
    attempts: u32,
    /// A step requested a reset during this recovery. Replaying earlier L1 origins can lead
    /// back to the same failure, so another step reset waits for the backoff.
    from_step: bool,
}

impl ResetRecovery {
    fn schedule(&mut self, retry: DerivationResetRetry, error: impl std::fmt::Display) {
        const INITIAL_DELAY: Duration = Duration::from_millis(100);
        const MAX_DELAY: Duration = Duration::from_secs(10);

        let delay = (INITIAL_DELAY * 2u32.saturating_pow(self.attempts)).min(MAX_DELAY);
        self.attempts = self.attempts.saturating_add(1);
        Metrics::derivation_pending_reset_attempts().set(f64::from(self.attempts));
        warn!(target: "derivation", %error, attempt = self.attempts, ?delay, ?retry, "Scheduling pipeline reset retry");
        self.retry = Some((Instant::now() + delay, retry));
    }

    fn finish(&mut self) {
        if self.attempts == 0 && !self.from_step {
            return;
        }
        *self = Self::default();
        Metrics::derivation_pending_reset_attempts().set(0.0);
    }
}

/// Which side of a derivation reset needs another attempt.
#[derive(Debug, Clone, Copy)]
pub enum DerivationResetRetry {
    /// Reapply the same engine head after a temporary pipeline failure.
    Pipeline(ResetSignal),
    /// Request a fresh head, retaining the original reset reason across attempts.
    Engine(ResetReason),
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
            reset_recovery: ResetRecovery::default(),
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

    const fn awaiting_reset(&self) -> bool {
        matches!(
            self.derivation_state_machine.current_state(),
            DerivationState::AwaitingSignal | DerivationState::AwaitingSignalAndELSync
        )
    }

    fn begin_reset(&mut self) -> Result<(), DerivationStateTransitionError> {
        self.derivation_state_machine.update(&DerivationStateUpdate::SignalNeeded)?;
        self.reset_recovery.retry = None;
        self.finalizer.clear();
        self.pending_derived_head = None;
        Ok(())
    }

    async fn request_engine_reset(&mut self, reason: ResetReason) -> Result<(), DerivationError> {
        match self.engine_client.reset_engine_forkchoice(reason).await {
            Ok(()) => Ok(()),
            Err(
                error @ (EngineClientError::ELSyncing
                | EngineClientError::TemporaryResetForkchoiceError(_)),
            ) => {
                self.reset_recovery.schedule(DerivationResetRetry::Engine(reason), error);
                Ok(())
            }
            Err(error) => Err(DerivationError::Sender(Box::new(error))),
        }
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

    /// Records a safe head in `SafeDB` keyed by `l1_block`.
    async fn record_safe_head(&self, safe_head: L2BlockInfo, l1_block: BlockInfo) {
        if let Err(e) = self.safe_head_listener.safe_head_updated(safe_head, l1_block).await {
            error!(target: "derivation", error = %e, "failed to record safe head update");
        }
    }

    /// Signals a pipeline reset and adopts the reset head once accepted.
    ///
    /// `SafeDB` is truncated once when the engine reset arrives, before calling this method, so
    /// retries only reapply `pipeline.signal(Reset)` without re-truncating or overwriting newer
    /// entries.
    async fn reset_pipeline(&mut self, reset: ResetSignal) -> Result<(), DerivationError> {
        match self.pipeline.signal(reset.signal()).await {
            Ok(()) => {
                if !self.reset_recovery.from_step {
                    self.reset_recovery.finish();
                }
                info!(target: "derivation", head = ?reset.l2_safe_head, "Pipeline accepted reset");
            }
            Err(error @ PipelineErrorKind::Critical(_)) => {
                error!(target: "derivation", %error, "Critical pipeline reset failure");
                Metrics::derivation_critical_errors().increment(1);
                return Err(error.into());
            }
            Err(PipelineErrorKind::Temporary(error)) => {
                self.reset_recovery.schedule(DerivationResetRetry::Pipeline(reset), error);
                return Ok(());
            }
            Err(PipelineErrorKind::Reset(error)) => {
                self.reset_recovery
                    .schedule(DerivationResetRetry::Engine(ResetReason::DerivationPipeline), error);
                return Ok(());
            }
        }

        let head = reset.l2_safe_head;
        Metrics::derivation_l1_origin().absolute(head.l1_origin.number);
        self.publish_derivation_origin();
        self.derivation_state_machine.update(&DerivationStateUpdate::SignalProcessed)?;
        // The engine only sends a separate safe-head update if the head changed, and that
        // update may already have arrived during backoff.
        self.derivation_state_machine
            .update(&DerivationStateUpdate::NewAttributesConfirmed(Box::new(head)))?;
        self.attempt_derivation().await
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
                            self.reset_recovery.finish();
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
                                self.begin_reset()?;
                                if self.reset_recovery.from_step {
                                    self.reset_recovery
                                        .schedule(DerivationResetRetry::Engine(reason), e);
                                } else {
                                    self.reset_recovery.from_step = true;
                                    self.request_engine_reset(reason).await?;
                                }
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
                self.reset_recovery.finish();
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
                if let Signal::Reset(reset) = *signal {
                    self.begin_reset()?;
                    // Truncate orphaned SafeDB entries immediately when the engine reset arrives
                    // so invalidated entries are never served during pipeline reset backoff.
                    self.reset_safe_db(reset.l2_safe_head, "engine reset").await;
                    return self.reset_pipeline(reset).await;
                }
                match self.pipeline.signal(*signal).await {
                    Ok(()) => {
                        info!(target: "derivation", ?signal, "Pipeline accepted signal");
                        if !self.awaiting_reset() {
                            self.publish_derivation_origin();
                            self.derivation_state_machine
                                .update(&DerivationStateUpdate::SignalProcessed)?;
                        }
                    }
                    Err(e) => {
                        error!(target: "derivation", ?e, ?signal, "Failed to signal derivation pipeline")
                    }
                }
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
                debug!(target: "derivation", safe_head = ?*safe_head, "Received safe head from engine.");
                if self.awaiting_reset() {
                    // The engine deduplicates confirmations. If it consolidated in-flight
                    // work during backoff, retry from that head instead of deriving it again.
                    // A rejected reset target still requires an explicit fresh engine reset.
                    // The advanced head has no known L1 inclusion block, so it is not recorded.
                    if let Some((_, DerivationResetRetry::Pipeline(reset))) =
                        &mut self.reset_recovery.retry
                        && safe_head.block_info.number > reset.l2_safe_head.block_info.number
                    {
                        reset.l2_safe_head = *safe_head;
                    }
                    return Ok(());
                }
                // A delayed echo of the reset head cannot confirm newly derived attributes or
                // consume `pending_derived_head`, and is not written to SafeDB.
                if *safe_head == self.derivation_state_machine.last_confirmed_safe_head() {
                    return Ok(());
                }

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
                        self.record_safe_head(*safe_head, l1_block).await;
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
                if self.awaiting_reset() {
                    self.derivation_state_machine
                        .update(&DerivationStateUpdate::ELSyncCompleted(safe_head))?;
                    return Ok(());
                }
                info!(target: "derivation", "Engine finished syncing, starting derivation.");

                // Truncate (or clear if EL sync skipped past recorded history) SafeDB when EL sync
                // completes, matching op-node and kona. This also runs when the head equals the
                // last confirmed one: an ordinary safe-head update confirms the head without
                // touching SafeDB, and truncating again after a reset changes nothing.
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

        debug!(target: "derivation", derivation_state=?self.derivation_state_machine, "Attempting derivation.");

        let payload_attributes = loop {
            // Advance the pipeline as much as possible, new data may be available or there still
            // may be payloads in the attributes queue.
            let attributes = match self.produce_next_attributes().await {
                Ok(attrs) => attrs,
                Err(DerivationError::Yield) if self.awaiting_reset() => {
                    info!(target: "derivation", "Pausing derivation until the pipeline accepts a reset.");
                    return Ok(());
                }
                Err(DerivationError::Yield) => {
                    info!(target: "derivation", "Yielding derivation until more data is available.");
                    self.derivation_state_machine.update(&DerivationStateUpdate::MoreDataNeeded)?;
                    return Ok(());
                }
                Err(e) => {
                    return Err(e);
                }
            };

            // The fault proof program rejects a block whose transactions it cannot decode or
            // recover a signer for. Run the same check here and take the same fork-gated
            // recovery, so the safe chain matches the proof instead of the engine retrying
            // attributes the execution layer will never accept.
            let Some((tx_index, error)) =
                first_invalid_transaction(attributes.attributes().transactions.clone()).await?
            else {
                break attributes;
            };
            let derived_from = attributes.derived_from.map(|block| block.number);

            if !self.pipeline.rollup_config().is_feature_active_cascading(
                BaseFeature::DepositsOnlyOnInvalidPayload,
                attributes.attributes().payload_attributes.timestamp,
            ) {
                // Pre-Holocene, the invalid attributes are dropped.
                warn!(
                    target: "derivation",
                    block_number = attributes.block_number(),
                    ?derived_from,
                    tx_index,
                    error = ?error,
                    "Dropping derived attributes with an invalid transaction"
                );
                Metrics::derived_invalid_transaction_total("dropped").increment(1);
                continue;
            }

            // Post-Holocene, the batch and channel are flushed and the block is replaced with
            // a deposit-only block.
            warn!(
                target: "derivation",
                block_number = attributes.block_number(),
                ?derived_from,
                tx_index,
                error = ?error,
                "Derived attributes have an invalid transaction; flushing channel and building a deposit-only block"
            );
            Metrics::derived_invalid_transaction_total("deposits_only").increment(1);
            self.pipeline.signal(Signal::FlushChannel).await?;
            break attributes.as_deposits_only();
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
                // Queued resets and safe-head updates can replace the due retry's target.
                req = self.inbound_request_rx.recv() => {
                    recv_timer.stop();
                    let Some(request_type) = req else {
                        error!(target: "derivation", "DerivationActor inbound request receiver closed unexpectedly");
                        self.cancellation_token.cancel();
                        return Err(DerivationError::RequestReceiveFailed);
                    };

                    self.handle_derivation_actor_request(request_type).await?;
                }
                retry = async {
                    if let Some((deadline, retry)) = self.reset_recovery.retry {
                        sleep_until(deadline).await;
                        retry
                    } else {
                        std::future::pending().await
                    }
                } => {
                    recv_timer.disarm();
                    self.reset_recovery.retry = None;
                    match retry {
                        DerivationResetRetry::Pipeline(reset) => self.reset_pipeline(reset).await?,
                        DerivationResetRetry::Engine(reason) => self.request_engine_reset(reason).await?,
                    }
                }
            }
        }
    }
}

/// Returns the index and error of the first transaction the fault proof program cannot decode or
/// recover a signer for.
///
/// Signer recovery dominates the cost, so it runs on a blocking thread rather than on the
/// derivation actor's task. It stays sequential: the execution client embedded in the same
/// process computes state roots on the global rayon pool.
async fn first_invalid_transaction(
    transactions: Option<Vec<Bytes>>,
) -> Result<Option<(usize, RecoveryError)>, DerivationError> {
    Ok(tokio::task::spawn_blocking(move || {
        transactions?.iter().enumerate().find_map(|(i, tx)| {
            BasePayloadAttributes::recover_transaction(tx).err().map(|error| (i, error))
        })
    })
    .await?)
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
    /// The derived transaction recovery task failed.
    #[error("Derived transaction recovery task failed: {0}")]
    RecoveryTask(#[from] tokio::task::JoinError),
}

#[cfg(test)]
mod tests {
    //! `mockall` cannot mock the nested borrow in `Pipeline::peek`, so the pipeline
    //! implements that trait explicitly and delegates steps to a mock.

    use std::{
        collections::VecDeque,
        sync::{LazyLock, Mutex},
    };

    use alloy_consensus::transaction::SignerRecoverable;
    use alloy_eips::{BlockNumHash, Decodable2718, Encodable2718};
    use alloy_primitives::{Address, B256, Bytes, U256};
    use base_common_consensus::{BaseTxEnvelope, Call, TxBase, TxBaseSigned, TxDeposit};
    use base_common_genesis::{BaseUpgrade, ChainGenesis, RollupConfig, SystemConfig};
    use base_consensus_derive::{OriginProvider, PipelineResult};
    use base_consensus_safedb::{SafeDB, SafeDBReader};
    use futures::poll;
    #[cfg(feature = "metrics")]
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use mockall::predicate::eq;
    use rstest::rstest;
    use tokio::{sync::oneshot, task::JoinHandle, time::advance};

    use super::{super::engine_client::MockDerivationEngineClient, *};
    use crate::{DerivationActorRequest::*, test_utils::FakeSafeDB};

    mockall::mock! {
        Pipeline {
            async fn step(&mut self, cursor: L2BlockInfo) -> StepResult;
            fn signal_error(&mut self, signal: Signal) -> Option<PipelineErrorKind>;
        }
        impl Iterator for Pipeline {
            type Item = AttributesWithParent;
            fn next(&mut self) -> Option<AttributesWithParent>;
        }
    }

    /// Rollup config served by every [`MockPipeline`]; `SafeDB` resets read its L2 genesis.
    static MOCK_ROLLUP_CONFIG: LazyLock<RollupConfig> = LazyLock::new(RollupConfig::default);

    impl OriginProvider for MockPipeline {
        fn origin(&self) -> Option<BlockInfo> {
            None
        }
    }

    impl MockPipeline {
        fn expect_eof(&mut self, cursor: L2BlockInfo) {
            self.expect_step()
                .with(eq(cursor))
                .once()
                .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        }
    }

    #[async_trait]
    impl SignalReceiver for MockPipeline {
        async fn signal(&mut self, signal: Signal) -> PipelineResult<()> {
            self.signal_error(signal).map_or(Ok(()), Err)
        }
    }

    #[async_trait]
    impl Pipeline for MockPipeline {
        fn peek(&self) -> Option<&AttributesWithParent> {
            None
        }

        async fn step(&mut self, cursor: L2BlockInfo) -> StepResult {
            self.step(cursor).await
        }

        fn rollup_config(&self) -> &RollupConfig {
            &MOCK_ROLLUP_CONFIG
        }

        async fn system_config_by_l2_hash(
            &mut self,
            _: B256,
        ) -> Result<SystemConfig, PipelineErrorKind> {
            unreachable!()
        }
    }

    fn reset(number: u64) -> ResetSignal {
        ResetSignal {
            l2_safe_head: L2BlockInfo {
                block_info: BlockInfo { number, ..Default::default() },
                ..Default::default()
            },
        }
    }

    fn start(
        pipeline: MockPipeline,
        engine: MockDerivationEngineClient,
        db: impl SafeHeadListener + 'static,
    ) -> (
        mpsc::Sender<DerivationActorRequest>,
        CancellationToken,
        JoinHandle<Result<(), DerivationError>>,
    ) {
        let (tx, rx) = mpsc::channel(16);
        let token = CancellationToken::new();
        let actor = DerivationActor::new(
            engine,
            token.clone(),
            rx,
            pipeline,
            Arc::new(db),
            None,
            watch::channel(None).0,
        );
        (tx, token, tokio::spawn(actor.start(())))
    }

    async fn state(tx: &mpsc::Sender<DerivationActorRequest>) -> DerivationState {
        let (reply, rx) = oneshot::channel();
        tx.send(CurrentStateRequest(reply)).await.unwrap();
        rx.await.unwrap()
    }

    #[cfg(feature = "metrics")]
    #[tokio::test(start_paused = true)]
    async fn reset_gauge_reports_only_this_actors_pending_attempts() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        // A previous actor exited during backoff without clearing the shared gauge.
        Metrics::derivation_pending_reset_attempts().set(7.0);
        let mut pipeline = MockPipeline::new();
        pipeline.expect_signal_error().times(2).returning(|_| Some(PipelineError::Eof.temp()));
        pipeline.expect_signal_error().once().returning(|_| None);
        let (tx, token, task) =
            start(pipeline, MockDerivationEngineClient::new(), FakeSafeDB::new());
        tx.send(ProcessEngineSignalRequest(Box::new(reset(42).signal()))).await.unwrap();
        for (elapsed, expected) in [(0, 1.0), (100, 2.0), (200, 0.0)] {
            advance(Duration::from_millis(elapsed)).await;
            tokio::task::yield_now().await;
            state(&tx).await;
            let (_, _, _, value) = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find(|(key, ..)| key.key().name() == "base_node.derivation_pending_reset_attempts")
                .unwrap();
            assert_eq!(value, DebugValue::Gauge(expected.into()));
        }
        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[rstest]
    #[case::replace_pipeline_retry(PipelineError::Eof.temp(), 37)]
    #[case::replace_engine_retry(ResetError::L1OriginMismatch(2, 3).reset(), 37)]
    #[case::advance_at_deadline(PipelineError::Eof.temp(), 43)]
    #[tokio::test(start_paused = true)]
    async fn queued_head_supersedes_due_retry(
        #[case] error: PipelineErrorKind,
        #[case] target: u64,
    ) {
        let old = reset(42);
        let new = reset(target);
        let mut pipeline = MockPipeline::new();
        pipeline
            .expect_signal_error()
            .with(eq(old.signal()))
            .once()
            .return_once(move |_| Some(error));
        pipeline.expect_signal_error().with(eq(new.signal())).once().returning(|_| None);
        pipeline.expect_eof(new.l2_safe_head);
        let (tx, rx) = mpsc::channel(16);
        let token = CancellationToken::new();
        let db = Arc::new(FakeSafeDB::new());
        let handle = db.handle();
        let actor = DerivationActor::new(
            MockDerivationEngineClient::new(),
            token.clone(),
            rx,
            pipeline,
            db,
            None,
            watch::channel(None).0,
        );
        let mut run = actor.start(());
        tx.try_send(ProcessEngineSignalRequest(Box::new(old.signal()))).unwrap();
        tx.try_send(ProcessEngineSyncCompletionRequest(Box::new(old.l2_safe_head))).unwrap();
        tx.try_send(ProcessEngineSafeHeadUpdateRequest(Box::new(old.l2_safe_head))).unwrap();
        assert!(poll!(&mut run).is_pending());

        // Hold the actor unpolled until both the deadline and the replacement are ready.
        advance(Duration::from_millis(101)).await;
        tx.try_send(ProcessL1HeadUpdateRequest(Box::default())).unwrap();
        if target < old.l2_safe_head.block_info.number {
            tx.try_send(ProcessEngineSignalRequest(Box::new(new.signal()))).unwrap();
        }
        tx.try_send(ProcessEngineSafeHeadUpdateRequest(Box::new(new.l2_safe_head))).unwrap();
        assert!(poll!(&mut run).is_pending());
        // Reset heads and their echoes confirm no derived attributes, so none is recorded.
        assert!(handle.latest().await.is_none());
        token.cancel();
        run.await.unwrap();
    }

    #[rstest]
    #[case::empty(false)]
    #[case::reorg(true)]
    #[tokio::test(start_paused = true)]
    async fn reset_truncates_safedb_and_accepts_confirmation_after_eof(#[case] reorg: bool) {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("safe.db")).unwrap();
        let head = reset(42);
        let advanced = reset(43);
        let next = reset(44).l2_safe_head;
        let mut pipeline = MockPipeline::new();
        if reorg {
            db.safe_head_updated(
                reset(100).l2_safe_head,
                BlockInfo { number: 10, ..Default::default() },
            )
            .await
            .unwrap();
            pipeline
                .expect_signal_error()
                .with(eq(head.signal()))
                .once()
                .returning(|_| Some(PipelineError::Eof.temp()));
        }
        pipeline.expect_signal_error().with(eq(advanced.signal())).once().returning(|_| None);
        pipeline.expect_eof(advanced.l2_safe_head);
        pipeline.expect_eof(next);
        let (tx, token, task) = start(pipeline, MockDerivationEngineClient::new(), db.clone());
        if reorg {
            tx.send(ProcessEngineSignalRequest(Box::new(head.signal()))).await.unwrap();
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignalAndELSync);
            // The orphaned entry is truncated; the reset head has no known inclusion block.
            assert!(matches!(db.safe_head_at_l1(10).await, Err(SafeDBError::NotFound)));
            advance(Duration::from_millis(50)).await;
            tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(advanced.l2_safe_head)))
                .await
                .unwrap();
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignalAndELSync);
            advance(Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
        } else {
            tx.send(ProcessEngineSignalRequest(Box::new(advanced.signal()))).await.unwrap();
            // The engine follows a reset signal with a safe-head update when the head changed.
            tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(advanced.l2_safe_head)))
                .await
                .unwrap();
        }
        assert_eq!(state(&tx).await, DerivationState::AwaitingELSyncCompletion);
        assert!(matches!(db.safe_head_at_l1(10).await, Err(SafeDBError::NotFound)));
        tx.send(ProcessEngineSyncCompletionRequest(Box::new(advanced.l2_safe_head))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(next))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        // A safe head that confirms no locally derived attributes is not recorded.
        assert!(matches!(db.safe_head_at_l1(10).await, Err(SafeDBError::NotFound)));
        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[rstest]
    #[case::el_syncing(|| EngineClientError::ELSyncing)]
    #[case::transient_read(|| EngineClientError::TemporaryResetForkchoiceError("503".into()))]
    #[tokio::test(start_paused = true)]
    async fn reset_error_waits_for_fresh_engine_head(#[case] retryable: fn() -> EngineClientError) {
        let mut engine = MockDerivationEngineClient::new();
        let (requested, mut requests) = mpsc::unbounded_channel();
        let mut responses = [Err(retryable()), Err(retryable()), Ok(())].into_iter();
        engine
            .expect_reset_engine_forkchoice()
            .with(eq(ResetReason::DerivationPipeline))
            .times(3)
            .returning(move |_| {
                requested.send(()).unwrap();
                responses.next().unwrap()
            });
        let mut pipeline = MockPipeline::new();
        pipeline.expect_eof(L2BlockInfo::default());
        pipeline
            .expect_signal_error()
            .with(eq(reset(42).signal()))
            .once()
            .returning(|_| Some(PipelineErrorKind::Reset(ResetError::L1OriginMismatch(2, 3))));
        pipeline.expect_signal_error().with(eq(Signal::FlushChannel)).once().returning(|_| None);
        pipeline.expect_signal_error().with(eq(reset(37).signal())).once().returning(|_| None);
        pipeline.expect_eof(reset(37).l2_safe_head);
        let (tx, token, task) = start(pipeline, engine, FakeSafeDB::new());
        tx.send(ProcessEngineSyncCompletionRequest(Box::default())).await.unwrap();
        tx.send(ProcessEngineSignalRequest(Box::new(reset(42).signal()))).await.unwrap();
        tx.send(ProcessEngineSignalRequest(Box::new(Signal::FlushChannel))).await.unwrap();
        tx.send(ProcessL1HeadUpdateRequest(Box::default())).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
        for delay in [100, 200, 400] {
            advance(Duration::from_millis(delay - 1)).await;
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
            assert!(requests.is_empty());
            advance(Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
            requests.try_recv().unwrap();
        }
        advance(Duration::from_secs(30)).await;
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
        tx.send(ProcessEngineSignalRequest(Box::new(reset(37).signal()))).await.unwrap();
        tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(reset(37).l2_safe_head)))
            .await
            .unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn successful_resets_back_off_until_derivation_makes_progress() {
        let delays = [100, 200, 400, 800, 1600, 3200, 6400, 10000, 10000];
        let head = reset(42);
        let next = reset(43).l2_safe_head;
        let (requested, mut requests) = mpsc::unbounded_channel();
        let mut engine = MockDerivationEngineClient::new();
        engine
            .expect_reset_engine_forkchoice()
            .with(eq(ResetReason::DerivationPipeline))
            .times(delays.len() + 2)
            .returning(move |_| {
                requested.send(()).unwrap();
                Ok(())
            });
        engine.expect_send_derived_attributes().once().returning(|_| Ok(()));
        let mut pipeline = MockPipeline::new();
        let inclusion = BlockInfo { number: 99, ..Default::default() };
        pipeline
            .expect_signal_error()
            .with(eq(head.signal()))
            .times(delays.len() + 1)
            .returning(|_| None);
        // Rewinding succeeds, but receipts for a later L1 block are still missing.
        let missing_receipts = |_| {
            StepResult::OriginAdvanceErr(
                ResetError::BlockNotFound(B256::repeat_byte(1).into()).reset(),
            )
        };
        pipeline
            .expect_step()
            .with(eq(head.l2_safe_head))
            .times(delays.len() + 1)
            .returning(missing_receipts);
        pipeline
            .expect_step()
            .with(eq(head.l2_safe_head))
            .once()
            .returning(|_| StepResult::PreparedAttributes);
        pipeline.expect_next().once().return_once(move || {
            Some(AttributesWithParent::new(
                Default::default(),
                head.l2_safe_head,
                Some(inclusion),
                false,
            ))
        });
        pipeline.expect_step().with(eq(next)).once().returning(missing_receipts);
        let db = FakeSafeDB::new();
        let handle = db.handle();
        let (tx, token, task) = start(pipeline, engine, db);
        tx.send(ProcessEngineSyncCompletionRequest(Box::new(head.l2_safe_head))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
        requests.try_recv().unwrap();
        for delay in delays {
            tx.send(ProcessEngineSignalRequest(Box::new(head.signal()))).await.unwrap();
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
            advance(Duration::from_millis(delay - 1)).await;
            tx.send(ProcessL1HeadUpdateRequest(Box::default())).await.unwrap();
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
            assert!(requests.is_empty(), "extra engine reset before {delay} ms");
            advance(Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
            requests.try_recv().unwrap();
        }
        tx.send(ProcessEngineSignalRequest(Box::new(head.signal()))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSafeHeadConfirmation);
        // A delayed reset echo must not consume the pending inclusion block.
        tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(head.l2_safe_head))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSafeHeadConfirmation);
        tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(next))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
        let latest = handle.latest().await.unwrap();
        assert_eq!(latest.safe_head, next.block_info.id());
        assert_eq!(latest.l1_block, inclusion.id());
        requests.try_recv().expect("a new failure after progress should reset immediately");
        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_reset_errors_rate_limit_engine_requests() {
        let delays = [100, 200, 400, 800, 1600, 3200, 6400, 10000, 10000];
        let (requested, mut requests) = mpsc::unbounded_channel();
        let mut engine = MockDerivationEngineClient::new();
        engine.expect_reset_engine_forkchoice().times(delays.len()).returning(move |_| {
            requested.send(()).unwrap();
            Ok(())
        });
        let mut pipeline = MockPipeline::new();
        pipeline
            .expect_signal_error()
            .with(eq(reset(42).signal()))
            .times(delays.len())
            .returning(|_| Some(PipelineErrorKind::Reset(ResetError::L1OriginMismatch(2, 3))));
        let (tx, token, task) = start(pipeline, engine, FakeSafeDB::new());
        for delay in delays {
            // The engine can rebuild the same head from unchanged EL labels.
            tx.send(ProcessEngineSignalRequest(Box::new(reset(42).signal()))).await.unwrap();
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignalAndELSync);
            advance(Duration::from_millis(delay - 1)).await;
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignalAndELSync);
            assert!(requests.is_empty());
            advance(Duration::from_millis(1)).await;
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignalAndELSync);
            requests.try_recv().unwrap();
        }
        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[rstest]
    #[case(PipelineError::Eof.temp())]
    #[case(PipelineErrorKind::Reset(ResetError::L1OriginMismatch(2, 3)))]
    #[tokio::test(start_paused = true)]
    async fn cancellation_stops_pending_reset(#[case] error: PipelineErrorKind) {
        let mut pipeline = MockPipeline::new();
        pipeline.expect_signal_error().once().return_once(move |_| Some(error));
        let (tx, rx) = mpsc::channel(16);
        let token = CancellationToken::new();
        let origin = BlockInfo { number: 7, ..Default::default() };
        let (origin_tx, origin_rx) = watch::channel(Some(origin));
        let actor = DerivationActor::new(
            MockDerivationEngineClient::new(),
            token.clone(),
            rx,
            pipeline,
            Arc::new(FakeSafeDB::new()),
            None,
            origin_tx,
        );
        let task = tokio::spawn(actor.start(()));
        tx.send(ProcessEngineSignalRequest(Box::new(reset(42).signal()))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignalAndELSync);
        // syncStatus keeps the last origin until the pipeline accepts the reset.
        assert_eq!(*origin_rx.borrow(), Some(origin));
        token.cancel();
        advance(Duration::from_secs(1)).await;
        task.await.unwrap().unwrap();
    }

    #[rstest]
    #[case(EngineClientError::RequestError("closed".into()))]
    #[case(EngineClientError::ResponseError("closed".into()))]
    #[case(EngineClientError::ResetForkchoiceError("unsafe reset".into()))]
    #[tokio::test(start_paused = true)]
    async fn terminal_engine_failures_stop_reset_retries(#[case] error: EngineClientError) {
        let mut engine = MockDerivationEngineClient::new();
        engine.expect_reset_engine_forkchoice().once().return_once(move |_| Err(error));
        let mut pipeline = MockPipeline::new();
        pipeline
            .expect_signal_error()
            .once()
            .returning(|_| Some(PipelineErrorKind::Reset(ResetError::L1OriginMismatch(2, 3))));
        let (tx, _token, task) = start(pipeline, engine, FakeSafeDB::new());
        tx.send(ProcessEngineSignalRequest(Box::new(reset(42).signal()))).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
        assert!(matches!(result, Err(DerivationError::Sender(_))));
    }

    /// Hand-rolled stub for `base_consensus_derive::{Pipeline, OriginProvider, SignalReceiver, Iterator}`.
    /// `mockall::automock` cannot mock this external multi-trait combination (`Iterator` + async traits).
    #[derive(Debug)]
    struct StubPipeline {
        rollup_config: RollupConfig,
        origin: Option<BlockInfo>,
        queued_attributes: VecDeque<AttributesWithParent>,
        next_attributes: Option<AttributesWithParent>,
        signals: Vec<Signal>,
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
                signals: Vec::new(),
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
        async fn signal(&mut self, signal: Signal) -> PipelineResult<()> {
            self.signals.push(signal);
            Ok(())
        }
    }

    fn deposit() -> Bytes {
        TxDeposit::default().encoded_2718().into()
    }

    /// A Base transaction whose sender is named, or recovered from `sender_auth` when `None`.
    fn base_tx(sender: Option<Address>, sender_auth: Bytes) -> Bytes {
        let tx = TxBase {
            chain_id: 8453,
            sender,
            gas_limit: 250_000,
            max_fee_per_gas: 5_000_000_000,
            calls: vec![vec![Call {
                to: Address::with_last_byte(0xbb),
                value: U256::ZERO,
                data: Bytes::new(),
            }]],
            ..Default::default()
        };
        BaseTxEnvelope::Base(TxBaseSigned::new(tx, sender_auth, Bytes::new())).encoded_2718().into()
    }

    fn valid_tx() -> Bytes {
        base_tx(Some(Address::with_last_byte(0xaa)), Bytes::new())
    }

    fn attributes(timestamp: u64, transactions: Vec<Bytes>) -> AttributesWithParent {
        let mut attributes = BasePayloadAttributes::default();
        attributes.payload_attributes.timestamp = timestamp;
        attributes.transactions = Some(transactions);
        AttributesWithParent::new(
            attributes,
            L2BlockInfo::default(),
            Some(BlockInfo { number: timestamp, ..Default::default() }),
            false,
        )
    }

    /// Starts derivation over the scripted attributes and returns the attributes sent to the
    /// engine along with the signals the pipeline received.
    async fn derive(
        holocene: bool,
        scripted: Vec<AttributesWithParent>,
    ) -> (Vec<AttributesWithParent>, Vec<Signal>) {
        let mut pipeline = StubPipeline::new(BlockNumHash::default());
        if holocene {
            pipeline.rollup_config.upgrades.set_activation_timestamp(BaseUpgrade::Holocene, 0);
        }
        pipeline.queued_attributes = scripted.into();

        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut engine_client = MockDerivationEngineClient::new();
        let recorded = Arc::clone(&sent);
        engine_client.expect_send_derived_attributes().returning(move |attributes| {
            recorded.lock().unwrap().push(attributes);
            Ok(())
        });

        let (_request_tx, request_rx) = mpsc::channel(1);
        let mut actor = DerivationActor::new(
            engine_client,
            CancellationToken::new(),
            request_rx,
            pipeline,
            Arc::new(FakeSafeDB::new()),
            None,
            watch::channel(None).0,
        );
        actor
            .handle_derivation_actor_request(ProcessEngineSyncCompletionRequest(Box::default()))
            .await
            .expect("derivation starts");

        let sent = sent.lock().unwrap().clone();
        (sent, actor.pipeline.signals)
    }

    #[test]
    fn unrecoverable_base_tx_decodes_but_has_no_signer() {
        let tx = BaseTxEnvelope::decode_2718_exact(&base_tx(None, Bytes::from(vec![0u8; 64])))
            .expect("the transaction decodes");
        assert!(tx.try_into_recovered().is_err());
    }

    #[rstest]
    #[case::pre_holocene(false)]
    #[case::post_holocene(true)]
    #[tokio::test]
    async fn valid_attributes_are_sent_unchanged(#[case] holocene: bool) {
        let valid = attributes(1, vec![deposit(), valid_tx()]);

        let (sent, signals) = derive(holocene, vec![valid.clone()]).await;

        assert_eq!(sent, vec![valid]);
        assert!(signals.is_empty());
    }

    #[rstest]
    #[case::undecodable(Bytes::from_static(&[0x02, 0xff]))]
    #[case::unrecoverable_base_tx_signer(base_tx(None, Bytes::from(vec![0u8; 64])))]
    #[tokio::test]
    async fn invalid_attributes_are_dropped_before_holocene(#[case] invalid_tx: Bytes) {
        let invalid = attributes(1, vec![deposit(), valid_tx(), invalid_tx]);
        let next = attributes(2, vec![deposit(), valid_tx()]);

        let (sent, signals) = derive(false, vec![invalid, next.clone()]).await;

        assert_eq!(sent, vec![next]);
        assert!(signals.is_empty());
    }

    #[rstest]
    #[case::undecodable(Bytes::from_static(&[0x02, 0xff]))]
    #[case::unrecoverable_base_tx_signer(base_tx(None, Bytes::from(vec![0u8; 64])))]
    #[tokio::test]
    async fn invalid_attributes_flush_and_become_deposit_only_after_holocene(
        #[case] invalid_tx: Bytes,
    ) {
        let invalid = attributes(1, vec![deposit(), valid_tx(), invalid_tx]);

        let (sent, signals) = derive(true, vec![invalid]).await;

        assert_eq!(sent, vec![attributes(1, vec![deposit()])]);
        assert_eq!(signals, vec![Signal::FlushChannel]);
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

    /// The engine reports the synced safe head before it reports sync completion, so the head is
    /// already the last confirmed one when completion arrives. `SafeDB` must still be cleared.
    #[tokio::test]
    async fn el_sync_jump_ahead_clears_stale_safedb_after_safe_head_update() {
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
                DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest(Box::new(jumped_head)),
            )
            .await
            .unwrap();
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
