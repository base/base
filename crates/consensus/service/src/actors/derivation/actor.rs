//! [`NodeActor`] implementation for the derivation sub-routine.

use std::{sync::Arc, time::Duration};

use alloy_primitives::B256;
use async_trait::async_trait;
use base_consensus_derive::{
    ActivationSignal, Pipeline, PipelineError, PipelineErrorKind, ResetError, ResetSignal, Signal,
    SignalReceiver, StepResult,
};
use base_consensus_safedb::SafeHeadListener;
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
    /// The L1 inclusion block for the most recently sent (unconfirmed) payload attributes.
    ///
    /// Set in [`attempt_derivation`] when attributes are dispatched to the engine; consumed in
    /// [`ProcessEngineSafeHeadUpdateRequest`] to key the `SafeDB` entry by inclusion block rather
    /// than epoch origin. `None` until the first derivation step, or after the value is consumed.
    ///
    /// [`attempt_derivation`]: Self::attempt_derivation
    /// [`ProcessEngineSafeHeadUpdateRequest`]: DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest
    pending_derived_from: Option<BlockInfo>,
    /// Retry deadline and the failed operation to repeat.
    reset_retry: Option<(Instant, DerivationResetRetry)>,
    /// Retries scheduled during this recovery, including engine round trips.
    reset_attempts: u32,
    /// A step requested a reset and has not yet produced attributes or yielded for data.
    recovering_step: bool,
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
            pending_derived_from: None,
            reset_retry: None,
            reset_attempts: 0,
            recovering_step: false,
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
        self.derivation_origin_tx.send_replace(None);
        self.finalizer.clear();
        self.pending_derived_from = None;
        Ok(())
    }

    fn finish_reset_recovery(&mut self) {
        self.recovering_step = false;
        self.reset_attempts = 0;
        Metrics::derivation_pending_reset_attempts().set(0.0);
    }

    fn schedule_reset_retry(&mut self, retry: DerivationResetRetry, error: impl std::fmt::Display) {
        const INITIAL_DELAY: Duration = Duration::from_millis(100);
        const MAX_DELAY: Duration = Duration::from_secs(10);

        let delay = (INITIAL_DELAY * 2u32.saturating_pow(self.reset_attempts)).min(MAX_DELAY);
        self.reset_attempts = self.reset_attempts.saturating_add(1);
        Metrics::derivation_pending_reset_attempts().set(f64::from(self.reset_attempts));
        warn!(target: "derivation", %error, attempt = self.reset_attempts, ?delay, ?retry, "Scheduling pipeline reset retry");
        self.reset_retry = Some((Instant::now() + delay, retry));
    }

    async fn request_engine_reset(&mut self, reason: ResetReason) -> Result<(), DerivationError> {
        match self.engine_client.reset_engine_forkchoice(reason).await {
            Ok(()) => Ok(()),
            Err(
                error @ (EngineClientError::ELSyncing
                | EngineClientError::TemporaryResetForkchoiceError(_)),
            ) => {
                self.schedule_reset_retry(DerivationResetRetry::Engine(reason), error);
                Ok(())
            }
            Err(error) => Err(DerivationError::Sender(Box::new(error))),
        }
    }

    /// Engine heads without local attributes have no known inclusion block. Use the epoch
    /// origin for those, including resets where the engine deduplicates the confirmation.
    async fn record_safe_head(&mut self, head: L2BlockInfo) {
        let inclusion = self.pending_derived_from.take().unwrap_or(BlockInfo {
            number: head.l1_origin.number,
            hash: head.l1_origin.hash,
            parent_hash: B256::ZERO,
            timestamp: 0,
        });
        if let Err(e) = self.safe_head_listener.safe_head_updated(head, inclusion).await {
            error!(target: "derivation", error = %e, "failed to record safe head update");
        }
    }

    /// A reset invalidates queued work immediately, but only a successful reset can supply
    /// the cursor for the next step. A new engine signal supersedes any scheduled retry.
    async fn reset_pipeline(&mut self, reset: ResetSignal) -> Result<(), DerivationError> {
        match self.pipeline.signal(reset.signal()).await {
            Ok(()) => {
                self.reset_retry = None;
                // Rewinding can succeed even when replay hits the same missing receipts.
                if !self.recovering_step {
                    self.finish_reset_recovery();
                }
                info!(target: "derivation", head = ?reset.l2_safe_head, "Pipeline accepted reset");
            }
            Err(error @ PipelineErrorKind::Critical(_)) => {
                error!(target: "derivation", %error, "Critical pipeline reset failure");
                Metrics::derivation_critical_errors().increment(1);
                return Err(error.into());
            }
            Err(PipelineErrorKind::Temporary(error)) => {
                self.schedule_reset_retry(DerivationResetRetry::Pipeline(reset), error);
                return Ok(());
            }
            Err(PipelineErrorKind::Reset(error)) => {
                self.schedule_reset_retry(
                    DerivationResetRetry::Engine(ResetReason::DerivationPipeline),
                    error,
                );
                return Ok(());
            }
        }

        let head = reset.l2_safe_head;
        self.record_safe_head(head).await;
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
                            if self.recovering_step {
                                self.finish_reset_recovery();
                            }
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
                                if self.recovering_step {
                                    self.schedule_reset_retry(
                                        DerivationResetRetry::Engine(reason),
                                        e,
                                    );
                                } else {
                                    self.recovering_step = true;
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
                if self.recovering_step {
                    self.finish_reset_recovery();
                }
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
                    // The engine has already rewound. Remove orphaned entries even if
                    // the pipeline needs to retry before it can use this cursor.
                    if let Err(e) =
                        self.safe_head_listener.safe_head_reset(reset.l2_safe_head).await
                    {
                        error!(target: "derivation", error = %e, "failed to reset safe head db");
                    }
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
                    if let Some((_, DerivationResetRetry::Pipeline(reset))) = &mut self.reset_retry
                        && safe_head.block_info.number > reset.l2_safe_head.block_info.number
                    {
                        reset.l2_safe_head = *safe_head;
                    }
                    return Ok(());
                }
                // A delayed echo of the reset head cannot confirm newly derived attributes.
                if *safe_head == self.derivation_state_machine.last_confirmed_safe_head() {
                    return Ok(());
                }

                self.record_safe_head(*safe_head).await;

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

                // Reset SafeDB when EL sync completes — the safe head may have advanced
                // without derivation, making prior SafeDB entries inaccurate.
                //
                // SafeDB only truncates at or after the reset origin and re-anchors there
                // if consistent with retained inclusions. Entries at L1 blocks
                // *before* l1_origin are preserved. If those earlier entries were produced on a
                // now-diverged chain (e.g. a reorg that triggered EL sync), they are stale;
                // derivation will overwrite them incrementally as it re-derives from genesis.
                // Queries for L1 blocks before l1_origin may return stale data until
                // derivation catches up to those blocks.
                if let Err(e) = self.safe_head_listener.safe_head_reset(*safe_head).await {
                    error!(target: "derivation", error = %e, "failed to reset safe head db on EL sync completion");
                } else {
                    debug!(target: "derivation", l1_origin = safe_head.l1_origin.number, "reset safedb on EL sync; entries before this L1 origin are not backfilled");
                }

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

        // Remember the L1 inclusion block so that when the engine confirms this safe head we
        // can key the SafeDB entry by inclusion block rather than epoch origin.
        self.pending_derived_from = payload_attributes.derived_from;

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
                    if let Some((deadline, retry)) = self.reset_retry {
                        sleep_until(deadline).await;
                        retry
                    } else {
                        std::future::pending().await
                    }
                } => {
                    recv_timer.disarm();
                    self.reset_retry = None;
                    match retry {
                        DerivationResetRetry::Pipeline(reset) => self.reset_pipeline(reset).await?,
                        DerivationResetRetry::Engine(reason) => self.request_engine_reset(reason).await?,
                    }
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
    //! `mockall` cannot mock the nested borrow in `Pipeline::peek`, so the pipeline
    //! implements that trait explicitly and delegates steps to a mock.

    use base_common_genesis::{RollupConfig, SystemConfig};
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
        impl OriginProvider for Pipeline {
            fn origin(&self) -> Option<BlockInfo>;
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
            unreachable!()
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
            Arc::new(FakeSafeDB::new()),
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
        pipeline.expect_origin().return_const(None);
        let (tx, token, task) = start(pipeline, MockDerivationEngineClient::new());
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

    #[tokio::test(start_paused = true)]
    async fn temporary_reset_holds_through_sync_and_retries_with_capped_backoff() {
        let head = reset(42);
        let mut pipeline = MockPipeline::new();
        let delays = [100, 200, 400, 800, 1600, 3200, 6400, 10000, 10000];
        let (attempt, mut attempts) = mpsc::unbounded_channel();
        pipeline.expect_signal_error().with(eq(head.signal())).times(delays.len()).returning(
            move |_| {
                attempt.send(()).unwrap();
                Some(PipelineError::Eof.temp())
            },
        );
        pipeline.expect_signal_error().with(eq(head.signal())).once().returning(|_| None);
        pipeline
            .expect_signal_error()
            .with(eq(head.signal()))
            .once()
            .returning(|_| Some(PipelineError::Eof.temp()));
        pipeline.expect_signal_error().with(eq(head.signal())).once().returning(|_| None);
        pipeline.expect_origin().return_const(None);
        pipeline
            .expect_step()
            .with(eq(head.l2_safe_head))
            .times(2)
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        let (tx, token, task) = start(pipeline, MockDerivationEngineClient::new());
        tx.send(ProcessEngineSignalRequest(Box::new(head.signal()))).await.unwrap();
        tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(head.l2_safe_head))).await.unwrap();
        tx.send(ProcessEngineSyncCompletionRequest(Box::default())).await.unwrap();
        for delay in delays {
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
            attempts.try_recv().unwrap();
            advance(Duration::from_millis(delay - 1)).await;
            tx.send(ProcessL1HeadUpdateRequest(Box::default())).await.unwrap();
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
            assert!(attempts.is_empty());
            advance(Duration::from_millis(1)).await;
            // Let the due retry run before enqueueing the next state query.
            tokio::task::yield_now().await;
        }
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);

        // Success clears even a capped delay, including for the same head.
        tx.send(ProcessEngineSignalRequest(Box::new(head.signal()))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
        advance(Duration::from_millis(99)).await;
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
        advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[rstest]
    #[case(PipelineError::Eof.temp())]
    #[case(PipelineErrorKind::Reset(ResetError::L1OriginMismatch(2, 3)))]
    #[tokio::test(start_paused = true)]
    async fn queued_reset_supersedes_due_retry_before_stepping(#[case] error: PipelineErrorKind) {
        let old = reset(42);
        let new = reset(37);
        let mut pipeline = MockPipeline::new();
        pipeline
            .expect_signal_error()
            .with(eq(old.signal()))
            .once()
            .return_once(move |_| Some(error));
        pipeline.expect_signal_error().with(eq(new.signal())).once().returning(|_| None);
        pipeline.expect_origin().return_const(None);
        pipeline
            .expect_step()
            .with(eq(new.l2_safe_head))
            .once()
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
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
            watch::channel(None).0,
        );
        let mut run = actor.start(());
        tx.try_send(ProcessEngineSignalRequest(Box::new(old.signal()))).unwrap();
        tx.try_send(ProcessEngineSyncCompletionRequest(Box::new(old.l2_safe_head))).unwrap();
        tx.try_send(ProcessEngineSafeHeadUpdateRequest(Box::new(old.l2_safe_head))).unwrap();
        assert!(poll!(&mut run).is_pending());
        assert!(handle.latest().await.is_none());

        // Hold the actor unpolled until both the deadline and the replacement are ready.
        advance(Duration::from_millis(101)).await;
        tx.try_send(ProcessL1HeadUpdateRequest(Box::default())).unwrap();
        tx.try_send(ProcessEngineSignalRequest(Box::new(new.signal()))).unwrap();
        tx.try_send(ProcessEngineSafeHeadUpdateRequest(Box::new(new.l2_safe_head))).unwrap();
        assert!(poll!(&mut run).is_pending());
        assert_eq!(handle.latest().await.unwrap().safe_head, new.l2_safe_head.block_info.id());
        token.cancel();
        run.await.unwrap();
    }

    #[rstest]
    #[case::empty(false)]
    #[case::reorg(true)]
    #[tokio::test(start_paused = true)]
    async fn reset_records_engine_head_and_accepts_confirmation_after_eof(#[case] reorg: bool) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SafeDB::open(dir.path().join("safe.db")).unwrap());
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
        pipeline.expect_origin().return_const(None);
        for cursor in [advanced.l2_safe_head, next] {
            pipeline
                .expect_step()
                .with(eq(cursor))
                .once()
                .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        }
        let (tx, rx) = mpsc::channel(8);
        let token = CancellationToken::new();
        let actor = DerivationActor::new(
            MockDerivationEngineClient::new(),
            token.clone(),
            rx,
            pipeline,
            Arc::<SafeDB>::clone(&db),
            watch::channel(None).0,
        );
        let task = tokio::spawn(actor.start(()));
        if reorg {
            tx.send(ProcessEngineSignalRequest(Box::new(head.signal()))).await.unwrap();
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignalAndELSync);
            assert_eq!(
                db.safe_head_at_l1(10).await.unwrap().safe_head,
                head.l2_safe_head.block_info.id()
            );
            tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(advanced.l2_safe_head)))
                .await
                .unwrap();
            assert_eq!(state(&tx).await, DerivationState::AwaitingSignalAndELSync);
            advance(Duration::from_millis(100)).await;
            tokio::task::yield_now().await;
        } else {
            tx.send(ProcessEngineSignalRequest(Box::new(advanced.signal()))).await.unwrap();
        }
        assert_eq!(state(&tx).await, DerivationState::AwaitingELSyncCompletion);
        assert_eq!(
            db.safe_head_at_l1(10).await.unwrap().safe_head,
            advanced.l2_safe_head.block_info.id()
        );
        tx.send(ProcessEngineSyncCompletionRequest(Box::new(advanced.l2_safe_head))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(next))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        assert_eq!(db.safe_head_at_l1(10).await.unwrap().safe_head, next.block_info.id());
        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[rstest]
    #[case::forward(false)]
    #[case::rewind(true)]
    #[tokio::test]
    async fn restart_preserves_later_inclusion_in_same_epoch(#[case] rewind: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("safe.db");
        let origin = BlockInfo { number: 100, ..Default::default() };
        let inclusion = BlockInfo { number: 110, hash: B256::repeat_byte(1), ..Default::default() };
        let mut head = reset(43);
        head.l2_safe_head.l1_origin = origin.id();
        let mut previous = head.l2_safe_head;
        previous.block_info.number = 42;
        {
            let db = SafeDB::open(&path).unwrap();
            db.safe_head_updated(previous, inclusion).await.unwrap();
            if rewind {
                let mut orphan = head.l2_safe_head;
                orphan.block_info.number = 50;
                db.safe_head_updated(orphan, BlockInfo { number: 120, ..Default::default() })
                    .await
                    .unwrap();
            }
        }
        let db = Arc::new(SafeDB::open(&path).unwrap());
        let mut pipeline = MockPipeline::new();
        pipeline.expect_signal_error().with(eq(head.signal())).once().returning(|_| None);
        pipeline.expect_origin().return_const(None);
        pipeline
            .expect_step()
            .with(eq(head.l2_safe_head))
            .once()
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        let (tx, rx) = mpsc::channel(4);
        let token = CancellationToken::new();
        let actor = DerivationActor::new(
            MockDerivationEngineClient::new(),
            token.clone(),
            rx,
            pipeline,
            Arc::<SafeDB>::clone(&db),
            watch::channel(None).0,
        );
        let task = tokio::spawn(actor.start(()));
        tx.send(ProcessEngineSignalRequest(Box::new(head.signal()))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingELSyncCompletion);
        let latest = db.safe_head_at_l1(120).await.unwrap();
        assert_eq!(latest.l1_block, inclusion.id());
        assert_eq!(latest.safe_head, previous.block_info.id());
        assert!(matches!(
            db.safe_head_at_l1(109).await,
            Err(base_consensus_safedb::SafeDBError::NotFound)
        ));
        tx.send(ProcessEngineSyncCompletionRequest(Box::new(head.l2_safe_head))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        assert_eq!(db.safe_head_at_l1(110).await.unwrap(), latest);
        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn delayed_reset_echo_preserves_pending_inclusion_block() {
        let head = reset(42);
        let next = reset(43).l2_safe_head;
        let inclusion = BlockInfo { number: 99, ..Default::default() };
        let mut pipeline = MockPipeline::new();
        pipeline.expect_origin().return_const(None);
        pipeline.expect_signal_error().with(eq(head.signal())).once().returning(|_| None);
        pipeline
            .expect_step()
            .with(eq(L2BlockInfo::default()))
            .once()
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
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
        pipeline
            .expect_step()
            .with(eq(next))
            .once()
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        let mut engine = MockDerivationEngineClient::new();
        engine.expect_send_derived_attributes().once().returning(|_| Ok(()));
        let (tx, rx) = mpsc::channel(4);
        let token = CancellationToken::new();
        let db = Arc::new(FakeSafeDB::new());
        let handle = db.handle();
        let actor =
            DerivationActor::new(engine, token.clone(), rx, pipeline, db, watch::channel(None).0);
        let task = tokio::spawn(actor.start(()));
        tx.send(ProcessEngineSyncCompletionRequest(Box::default())).await.unwrap();
        tx.send(ProcessEngineSignalRequest(Box::new(head.signal()))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSafeHeadConfirmation);
        tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(head.l2_safe_head))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSafeHeadConfirmation);
        tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(next))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        let latest = handle.latest().await.unwrap();
        assert_eq!(latest.safe_head, next.block_info.id());
        assert_eq!(latest.l1_block, inclusion.id());
        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[rstest]
    #[case(50)]
    #[case(100)]
    #[tokio::test(start_paused = true)]
    async fn retry_uses_safe_head_advanced_during_backoff(#[case] elapsed_ms: u64) {
        let old = reset(42);
        let advanced = reset(43);
        let mut pipeline = MockPipeline::new();
        pipeline
            .expect_signal_error()
            .with(eq(old.signal()))
            .once()
            .returning(|_| Some(PipelineError::Eof.temp()));
        pipeline.expect_signal_error().with(eq(advanced.signal())).once().returning(|_| None);
        pipeline.expect_origin().return_const(None);
        pipeline
            .expect_step()
            .with(eq(advanced.l2_safe_head))
            .once()
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        let (tx, rx) = mpsc::channel(4);
        let token = CancellationToken::new();
        let db = Arc::new(FakeSafeDB::new());
        let handle = db.handle();
        let actor = DerivationActor::new(
            MockDerivationEngineClient::new(),
            token.clone(),
            rx,
            pipeline,
            db,
            watch::channel(None).0,
        );
        let mut run = actor.start(());
        tx.try_send(ProcessEngineSignalRequest(Box::new(old.signal()))).unwrap();
        tx.try_send(ProcessEngineSyncCompletionRequest(Box::new(old.l2_safe_head))).unwrap();
        assert!(poll!(&mut run).is_pending());
        advance(Duration::from_millis(elapsed_ms)).await;
        tx.try_send(ProcessEngineSafeHeadUpdateRequest(Box::new(advanced.l2_safe_head))).unwrap();
        if elapsed_ms < 100 {
            assert!(poll!(&mut run).is_pending());
            assert!(handle.latest().await.is_none());
            advance(Duration::from_millis(100 - elapsed_ms)).await;
        }
        assert!(poll!(&mut run).is_pending());
        assert_eq!(handle.latest().await.unwrap().safe_head, advanced.l2_safe_head.block_info.id());
        token.cancel();
        run.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn reset_error_waits_for_fresh_engine_head() {
        let mut engine = MockDerivationEngineClient::new();
        let (requested, mut requests) = mpsc::unbounded_channel();
        let mut responses = [
            Err(EngineClientError::ELSyncing),
            Err(EngineClientError::TemporaryResetForkchoiceError("EL unavailable".into())),
            Ok(()),
        ]
        .into_iter();
        engine
            .expect_reset_engine_forkchoice()
            .with(eq(ResetReason::DerivationPipeline))
            .times(3)
            .returning(move |_| {
                requested.send(()).unwrap();
                responses.next().unwrap()
            });
        let mut pipeline = MockPipeline::new();
        pipeline
            .expect_step()
            .with(eq(L2BlockInfo::default()))
            .once()
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        pipeline
            .expect_signal_error()
            .with(eq(reset(42).signal()))
            .once()
            .returning(|_| Some(PipelineErrorKind::Reset(ResetError::L1OriginMismatch(2, 3))));
        pipeline.expect_signal_error().with(eq(Signal::FlushChannel)).once().returning(|_| None);
        pipeline.expect_signal_error().with(eq(reset(37).signal())).once().returning(|_| None);
        pipeline.expect_origin().return_const(None);
        pipeline
            .expect_step()
            .with(eq(reset(37).l2_safe_head))
            .once()
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        let (tx, token, task) = start(pipeline, engine);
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
        pipeline.expect_origin().return_const(None);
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
                Some(BlockInfo::default()),
                false,
            ))
        });
        pipeline.expect_step().with(eq(next)).once().returning(missing_receipts);
        let (tx, token, task) = start(pipeline, engine);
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
        tx.send(ProcessEngineSafeHeadUpdateRequest(Box::new(next))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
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
        let (tx, token, task) = start(pipeline, engine);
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
    async fn newer_engine_head_supersedes_scheduled_derivation_reset(
        #[case] error: PipelineErrorKind,
    ) {
        let mut engine = MockDerivationEngineClient::new();
        engine.expect_reset_engine_forkchoice().once().returning(|_| Ok(()));
        let mut pipeline = MockPipeline::new();
        pipeline.expect_step().with(eq(L2BlockInfo::default())).once().returning(|_| {
            StepResult::StepFailed(PipelineErrorKind::Reset(ResetError::BadTimestamp(1, 2)))
        });
        pipeline
            .expect_signal_error()
            .with(eq(reset(42).signal()))
            .once()
            .return_once(move |_| Some(error));
        pipeline.expect_signal_error().with(eq(reset(37).signal())).once().returning(|_| None);
        pipeline.expect_origin().return_const(None);
        pipeline
            .expect_step()
            .with(eq(reset(37).l2_safe_head))
            .once()
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        let (tx, token, task) = start(pipeline, engine);
        tx.send(ProcessEngineSyncCompletionRequest(Box::default())).await.unwrap();
        tx.send(ProcessEngineSignalRequest(Box::new(reset(42).signal()))).await.unwrap();
        tx.send(ProcessL1HeadUpdateRequest(Box::default())).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
        tx.send(ProcessEngineSignalRequest(Box::new(reset(37).signal()))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        advance(Duration::from_secs(1)).await;
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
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
        let (tx, token, task) = start(pipeline, MockDerivationEngineClient::new());
        tx.send(ProcessEngineSignalRequest(Box::new(reset(42).signal()))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignalAndELSync);
        token.cancel();
        advance(Duration::from_secs(1)).await;
        task.await.unwrap().unwrap();
    }

    #[rstest]
    #[case(EngineClientError::ELSyncing)]
    #[case(EngineClientError::TemporaryResetForkchoiceError("EL unavailable".into()))]
    #[tokio::test(start_paused = true)]
    async fn step_reorg_retries_engine_reset_without_stepping(#[case] error: EngineClientError) {
        let mut engine = MockDerivationEngineClient::new();
        let (requested, mut requests) = mpsc::unbounded_channel();
        let mut responses = [Err(error), Ok(())].into_iter();
        engine
            .expect_reset_engine_forkchoice()
            .with(eq(ResetReason::DerivationL1Reorg))
            .times(2)
            .returning(move |_| {
                requested.send(()).unwrap();
                responses.next().unwrap()
            });
        let mut pipeline = MockPipeline::new();
        pipeline.expect_step().with(eq(L2BlockInfo::default())).once().returning(|_| {
            StepResult::StepFailed(PipelineErrorKind::Reset(ResetError::ReorgDetected(
                B256::ZERO,
                B256::repeat_byte(1),
            )))
        });
        let fresh = reset(37);
        pipeline.expect_signal_error().with(eq(fresh.signal())).once().returning(|_| None);
        pipeline.expect_origin().return_const(None);
        pipeline
            .expect_step()
            .with(eq(fresh.l2_safe_head))
            .once()
            .returning(|_| StepResult::StepFailed(PipelineError::Eof.temp()));
        let (tx, token, task) = start(pipeline, engine);
        tx.send(ProcessEngineSyncCompletionRequest(Box::default())).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
        requests.try_recv().unwrap();
        advance(Duration::from_millis(99)).await;
        tx.send(ProcessL1HeadUpdateRequest(Box::default())).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingSignal);
        assert!(requests.is_empty());
        advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        requests.try_recv().unwrap();
        tx.send(ProcessEngineSignalRequest(Box::new(fresh.signal()))).await.unwrap();
        assert_eq!(state(&tx).await, DerivationState::AwaitingL1Data);
        token.cancel();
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
        let (tx, _token, task) = start(pipeline, engine);
        tx.send(ProcessEngineSignalRequest(Box::new(reset(42).signal()))).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
        assert!(matches!(result, Err(DerivationError::Sender(_))));
    }

    #[tokio::test]
    async fn critical_reset_failure_stops_derivation() {
        let mut pipeline = MockPipeline::new();
        pipeline
            .expect_signal_error()
            .once()
            .returning(|_| Some(PipelineError::MissingOrigin.crit()));
        let (tx, _token, task) = start(pipeline, MockDerivationEngineClient::new());
        tx.send(ProcessEngineSignalRequest(Box::new(reset(42).signal()))).await.unwrap();
        drop(tx);
        assert!(matches!(
            task.await.unwrap(),
            Err(DerivationError::Pipeline(PipelineErrorKind::Critical(
                PipelineError::MissingOrigin
            )))
        ));
    }
}
