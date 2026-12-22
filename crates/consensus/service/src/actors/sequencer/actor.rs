//! The [`SequencerActor`].

use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::B256;
use async_trait::async_trait;
use base_common_genesis::{BaseFeature, RollupConfig};
use base_common_rpc_types_engine::PayloadReady;
use base_consensus_derive::AttributesBuilder;
use base_consensus_engine::{InsertTaskError, SynchronizeTaskError};
use base_consensus_rpc::SequencerAdminAPIError;
use base_protocol::{L2BlockInfo, to_system_config_from_payload};
use futures::future::BoxFuture;
use tokio::{
    select,
    sync::{broadcast, mpsc, oneshot},
    task::JoinError,
    time::Interval,
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};
use tracing::Instrument;

use crate::{
    CancellableContext, Metrics, NodeActor, NodeOperatingMode, ResetReason, SequencerAdminQuery,
    UnsafePayloadGossipClient, UnsafePayloadGossipClientError,
    actors::{
        SequencerEngineClient,
        engine::{EngineClientError, EngineClientResult},
        sequencer::{
            BuildPipelineState, ReadyHintDropReason, ScheduledTicker, ShadowSequencingState,
            build::{BuildOutcome, PayloadBuilder, UnsealedPayloadHandle},
            conductor::Conductor,
            error::SequencerActorError,
            l1_origin::OriginSelector,
            recovery::RecoveryModeGuard,
            seal::{PayloadSealer, SealState, SealStepError, SealStepOutcome},
            shadow_funding::ShadowFunding,
        },
    },
};

/// Sender stashed by `stop_sequencer` when waiting for an in-flight seal pipeline to drain.
pub type PendingStopSender = oneshot::Sender<Result<B256, SequencerAdminAPIError>>;

/// The [`SequencerActor`] is responsible for building L2 blocks on top of the current unsafe head
/// and scheduling them to be signed and gossipped by the P2P layer, extending the L2 chain with new
/// blocks.
#[derive(Debug)]
pub struct SequencerActor<
    AttributesBuilder_,
    Conductor_,
    OriginSelector_,
    SequencerEngineClient_,
    UnsafePayloadGossipClient_,
> where
    AttributesBuilder_: AttributesBuilder,
    Conductor_: Conductor,
    OriginSelector_: OriginSelector,
    SequencerEngineClient_: SequencerEngineClient,
    UnsafePayloadGossipClient_: UnsafePayloadGossipClient,
{
    /// Receiver for admin API requests.
    pub admin_api_rx: mpsc::Receiver<SequencerAdminQuery>,
    /// Drives L1 origin selection, attribute preparation, and block build initiation.
    pub builder: PayloadBuilder<AttributesBuilder_, OriginSelector_, SequencerEngineClient_>,
    /// The cancellation token, shared between all tasks.
    pub cancellation_token: CancellationToken,
    /// The optional conductor RPC client.
    pub conductor: Option<Conductor_>,
    /// The struct used to interact with the engine.
    pub engine_client: Arc<SequencerEngineClient_>,
    /// Whether the sequencer is active.
    ///
    /// When a conductor is configured the sequencer always starts inactive, whatever this is set
    /// to: only the conductor may start it, through `admin_startSequencer`, after it has checked
    /// leadership and the expected unsafe head. Otherwise a restarted leader whose execution
    /// layer lost unpersisted blocks would build on its stale head and re-seal heights the
    /// conductor already committed.
    pub is_active: bool,
    /// The node's operating mode.
    pub mode: NodeOperatingMode,
    /// Optional account funding injected into the first private block of every shadow cycle.
    pub shadow_funding: Option<ShadowFunding>,
    /// Shared recovery mode flag.
    pub recovery_mode: RecoveryModeGuard,
    /// The rollup configuration.
    pub rollup_config: Arc<RollupConfig>,
    /// Fallback offset for requesting a Denim payload if no matching frozen-payload hint arrives.
    /// See [`SequencerConfig::seal_offset`].
    ///
    /// [`SequencerConfig::seal_offset`]: crate::SequencerConfig::seal_offset
    pub seal_offset: Duration,
    /// Delay added to scheduled block timestamps only in isolated sequencer mode.
    ///
    /// Other modes ignore this value and follow absolute chain time. An isolated sequencer
    /// extending historical state sets the head's age to pace blocks without changing timestamps.
    pub schedule_delay: Duration,
    /// A client to asynchronously sign and gossip built payloads to the network actor.
    pub unsafe_payload_gossip_client: Arc<UnsafePayloadGossipClient_>,
    /// In-flight seal pipeline. [`Some`] while a sealed payload is being committed,
    /// inserted. [`None`] when no local seal is in flight.
    pub sealer: Option<PayloadSealer>,
    /// Stashed response sender for a pending `stop_sequencer` call that is waiting
    /// for the in-flight seal pipeline to complete before responding.
    pub pending_stop: Option<PendingStopSender>,
    /// Optional frozen-payload hints from the embedded EL; the seal ticker remains the fallback.
    pub payload_ready: Option<broadcast::Receiver<PayloadReady>>,
}

impl<
    AttributesBuilder_,
    Conductor_,
    OriginSelector_,
    SequencerEngineClient_,
    UnsafePayloadGossipClient_,
>
    SequencerActor<
        AttributesBuilder_,
        Conductor_,
        OriginSelector_,
        SequencerEngineClient_,
        UnsafePayloadGossipClient_,
    >
where
    AttributesBuilder_: AttributesBuilder,
    Conductor_: Conductor,
    OriginSelector_: OriginSelector,
    SequencerEngineClient_: SequencerEngineClient,
    UnsafePayloadGossipClient_: UnsafePayloadGossipClient,
{
    /// Returns whether this actor is running as a shadow sequencer.
    pub const fn is_shadow_sequencer(&self) -> bool {
        self.mode.is_shadow_sequencer()
    }

    /// Fetches the sealed payload envelope from the engine for the given unsealed handle.
    pub(super) async fn seal_payload(
        &self,
        handle: &UnsealedPayloadHandle,
    ) -> Result<PayloadSealer, SequencerActorError> {
        let seal_request_start = Instant::now();

        let envelope = self
            .engine_client
            .get_sealed_payload(handle.payload_id, handle.attributes_with_parent.clone())
            .await?;

        let get_payload_duration = seal_request_start.elapsed();
        Metrics::sequencer_block_building_seal_task_duration().record(get_payload_duration);
        Metrics::sequencer_total_transactions_sequenced()
            .increment(handle.attributes_with_parent.count_transactions());

        let mut sealer = match self.mode {
            NodeOperatingMode::ShadowSequencer { .. } => {
                PayloadSealer::new_private(envelope, "shadow")
            }
            NodeOperatingMode::IsolatedSequencer => {
                PayloadSealer::new_private(envelope, "isolated")
            }
            NodeOperatingMode::Validator | NodeOperatingMode::Sequencer => {
                PayloadSealer::new(envelope)
            }
        };
        sealer.block_overhead =
            Some((handle.seal_trigger(), handle.overhead + get_payload_duration));
        Ok(sealer)
    }

    /// Attempts to seal a pre-built payload, first checking whether it is still fresh.
    ///
    /// If the unsafe head has advanced past the handle's parent since build time (a P2P block
    /// arrived while the build was in-flight), the handle is discarded and `Ok(None)` is
    /// returned so the caller can restart with [`PayloadBuilder::build`].
    ///
    /// On success returns the new [`PayloadSealer`] together with the elapsed seal duration so
    /// the caller can reschedule the ticker accurately. On a non-fatal seal error returns
    /// `Ok(None)`. On a fatal error the cancellation token is triggered and `Err` is returned.
    pub(super) async fn try_seal_handle(
        &self,
        handle: UnsealedPayloadHandle,
    ) -> Result<Option<(PayloadSealer, Duration)>, SequencerActorError> {
        let current_head = self.engine_client.get_unsafe_head().await?;
        let build_parent = handle.attributes_with_parent.parent().block_info;

        if current_head.block_info.number > build_parent.number {
            warn!(
                target: "sequencer",
                parent_num = build_parent.number,
                current_head_num = current_head.block_info.number,
                "Stale build detected: unsafe head advanced past build parent, discarding"
            );
            Metrics::sequencer_stale_build_discarded_total().increment(1);
            return Ok(None);
        }

        if current_head.block_info.number == build_parent.number
            && current_head.block_info.hash != build_parent.hash
        {
            warn!(
                target: "sequencer",
                parent_num = build_parent.number,
                expected_hash = %build_parent.hash,
                actual_hash = %current_head.block_info.hash,
                "Stale build detected: unsafe head reorged at same height, discarding"
            );
            Metrics::sequencer_stale_build_discarded_total().increment(1);
            return Ok(None);
        }

        // Staleness check above is best-effort: if the unsafe head advances between the
        // get_unsafe_head() call and seal_payload() below, the EL's own validation is
        // the final safety gate.
        let seal_start = Instant::now();
        match self.seal_payload(&handle).await {
            Ok(sealer) => Ok(Some((sealer, seal_start.elapsed()))),
            Err(SequencerActorError::EngineError(EngineClientError::SealError(err))) => {
                if err.is_fatal() {
                    error!(target: "sequencer", error = ?err, "Critical seal task error occurred");
                    Metrics::sequencer_seal_errors_total("true").increment(1);
                    self.cancellation_token.cancel();
                    return Err(SequencerActorError::EngineError(EngineClientError::SealError(
                        err,
                    )));
                }
                warn!(target: "sequencer", error = ?err, "Non-fatal seal error, dropping block");
                Metrics::sequencer_seal_errors_total("false").increment(1);
                Ok(None)
            }
            Err(other_err) => {
                error!(target: "sequencer", error = ?other_err, "Unexpected error sealing payload");
                self.cancellation_token.cancel();
                Err(other_err)
            }
        }
    }

    /// Schedules the initial engine reset request and waits for the unsafe head to be updated.
    ///
    /// If EL sync or canonical catch-up is still in progress, the engine will defer the reset and
    /// return [`EngineClientError::ELSyncing`]. In that case we wait one block time and retry. This
    /// avoids aborting reth's in-progress EL sync and activating before canonical catch-up.
    /// Regular sequencers use the same wait for transient forkchoice read failures.
    ///
    /// Admin API queries are serviced throughout — both during reset attempts and during the
    /// backoff sleep — so that control can reach the sequencer while EL sync is in progress.
    /// A successful non-shadow admin start already validated the engine's takeover head; do not
    /// follow it with a startup reset that could replace that head.
    async fn schedule_initial_reset(
        &mut self,
        next_payload: &mut Option<UnsealedPayloadHandle>,
    ) -> Result<(), SequencerActorError> {
        loop {
            let engine_client = Arc::clone(&self.engine_client);
            let shadow_cycle_coordinated = self.is_shadow_sequencer();
            let reset = async {
                if shadow_cycle_coordinated {
                    engine_client
                        .reset_engine_forkchoice_coordinated(ResetReason::ShadowCycle)
                        .await
                } else {
                    engine_client.reset_engine_forkchoice(ResetReason::SequencerStartup).await
                }
            };
            // Once queued, the engine reset outlives this future. Keep its response receiver
            // across admin queries so they cannot discard completion and trigger another reset.
            tokio::pin!(reset);
            let result = loop {
                select! {
                    biased;
                    _ = self.cancellation_token.cancelled() => return Ok(()),
                    Some(query) = self.admin_api_rx.recv() => {
                        let was_active = self.is_active;
                        self.handle_admin_query(next_payload, query).await;
                        if !was_active && self.is_active && !shadow_cycle_coordinated {
                            return Ok(());
                        }
                    }
                    result = &mut reset => break result,
                }
            };
            match result {
                Ok(()) => return Ok(()),
                Err(EngineClientError::ELSyncing) => {
                    info!(target: "sequencer", "EL sync or canonical catch-up in progress; deferring initial engine reset");
                }
                Err(EngineClientError::TemporaryResetForkchoiceError(error))
                    if self.mode == NodeOperatingMode::Sequencer =>
                {
                    warn!(target: "sequencer", %error, "Retrying initial engine reset after transient failure");
                }
                Err(err) => {
                    error!(target: "sequencer", error = ?err, "Failed to send reset request to engine");
                    return Err(err.into());
                }
            }
            // Wait one block time before retrying the reset, but service admin queries
            // and honour cancellation throughout the backoff window.
            let sleep = tokio::time::sleep(Duration::from_secs(self.rollup_config.block_time));
            tokio::pin!(sleep);
            loop {
                select! {
                    biased;
                    _ = self.cancellation_token.cancelled() => return Ok(()),
                    Some(query) = self.admin_api_rx.recv() => {
                        let was_active = self.is_active;
                        self.handle_admin_query(next_payload, query).await;
                        if !was_active && self.is_active && !shadow_cycle_coordinated {
                            return Ok(());
                        }
                    }
                    _ = &mut sleep => break,
                }
            }
        }
    }

    /// Answers a deferred `stop_sequencer` caller with the current stop head, if one is waiting.
    async fn respond_pending_stop(&mut self) {
        if let Some(tx) = self.pending_stop.take() {
            let result = self.resolve_stop_head().await;
            if tx.send(result).is_err() {
                warn!(target: "sequencer", "Failed to send deferred stop_sequencer response");
            }
        }
    }

    /// Discards private work after a coordinated admin reset and starts a fresh canonical cycle.
    /// The engine reset clears and reanchors its reconciliation gate, so any in-flight seal,
    /// reconciliation attempt, or actor-side cycle state from before the reset is stale.
    async fn reset_shadow_cycle_after_admin(
        &mut self,
        shadow: &mut Option<ShadowSequencingState>,
        pipeline: &mut BuildPipelineState,
        build_ticker: &mut ScheduledTicker,
    ) -> Result<(), SequencerActorError> {
        // A reset discards the in-flight seal outright, so resolve any pending stop response
        // now rather than leaving it stranded until actor teardown.
        self.respond_pending_stop().await;
        if let Some(shadow_state) = shadow.as_mut() {
            shadow_state.abort_reconciliation();
        }
        self.sealer = None;
        pipeline.pending_build_parent = None;
        let canonical_head = self.engine_client.get_unsafe_head().await?;
        *shadow = Some(ShadowSequencingState::new(canonical_head)?);
        if self.is_active {
            let outcome = self.builder.build_on(canonical_head, self.shadow_funding).await?;
            self.apply_eager_build_outcome(outcome, pipeline, build_ticker);
        } else {
            pipeline.next_payload_to_seal = None;
        }
        Ok(())
    }

    /// Validates and records a private insertion acknowledgement against the current shadow
    /// cycle, cancelling the node on cycle corruption. Returns whether the cycle has reached its
    /// private block limit and reconciliation should start.
    fn on_shadow_insertion(
        &self,
        shadow_state: &mut ShadowSequencingState,
        inserted_head: L2BlockInfo,
    ) -> Result<bool, EngineClientError> {
        let sealer = self.sealer.as_ref().expect("inserted payload must have an active sealer");
        shadow_state
            .cycle
            .validate_insertion(sealer, inserted_head)
            .inspect_err(|_| self.cancellation_token.cancel())?;
        shadow_state
            .cycle
            .record_insertion(
                inserted_head,
                self.mode.shadow_blocks_per_cycle().expect("shadow mode checked").get(),
            )
            .inspect_err(|_| self.cancellation_token.cancel())
    }

    /// Wall-clock deadline for sealing `block_number` if it has not already frozen.
    ///
    /// Denim-active blocks fall back to a fixed offset into their 200ms slot, computed as
    /// `T_N − (interval − seal_offset)` so the first Denim block still seals relative to
    /// its own timestamp. The target ignores how long the previous seal took: lateness
    /// shrinks the current build window instead of shifting the schedule.
    ///
    /// Pre-Denim blocks compensate for the previous seal duration, capped at half the
    /// block interval so one slow seal cannot collapse the next build window to zero and
    /// trigger a fat/thin block oscillation.
    pub(super) fn block_seal_target(
        &self,
        block_number: u64,
        last_seal_duration: Duration,
    ) -> SystemTime {
        let target = self.block_deadline(block_number);
        if self.rollup_config.is_feature_active_cascading(
            BaseFeature::SubsecondBlocks,
            self.rollup_config.l2_block_timestamp(block_number),
        ) {
            let interval =
                Duration::from_millis(RollupConfig::NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS);
            return target - interval.saturating_sub(self.seal_offset);
        }
        let block_interval = Duration::from_secs(self.rollup_config.block_time);
        target - last_seal_duration.min(block_interval / 2)
    }

    /// Local wall-clock time of `block_number`'s scheduled timestamp.
    fn block_deadline(&self, block_number: u64) -> SystemTime {
        let delay = match self.mode {
            NodeOperatingMode::IsolatedSequencer => self.schedule_delay,
            NodeOperatingMode::Validator
            | NodeOperatingMode::Sequencer
            | NodeOperatingMode::ShadowSequencer { .. } => Duration::ZERO,
        };
        UNIX_EPOCH
            + delay
            + Duration::from_millis(self.rollup_config.l2_block_timestamp_millis(block_number))
    }

    /// Wall-clock time `handle`'s build was scheduled to start: its parent's timestamp.
    pub fn slot_start(&self, handle: &UnsealedPayloadHandle) -> SystemTime {
        self.block_deadline(handle.attributes_with_parent.parent().block_info.number)
    }

    /// Records how long after its scheduled start `handle`'s build was requested from the engine.
    pub fn record_build_start(&self, handle: &UnsealedPayloadHandle) {
        let offset = handle
            .build_requested_at
            .duration_since(self.slot_start(handle))
            .unwrap_or(Duration::ZERO);
        Metrics::sequencer_build_start_offset_seconds().record(offset);
    }

    /// Handles one admin API query received while the main loop is running, applying any
    /// resulting shadow-cycle reset and active-state bookkeeping.
    async fn handle_admin_query_tick(
        &mut self,
        pipeline: &mut BuildPipelineState,
        shadow: &mut Option<ShadowSequencingState>,
        build_ticker: &mut ScheduledTicker,
        query: SequencerAdminQuery,
    ) -> Result<(), SequencerActorError> {
        let active_before = self.is_active;

        let reset_requested =
            self.handle_admin_query(&mut pipeline.next_payload_to_seal, query).await;

        if reset_requested && self.is_shadow_sequencer() {
            self.reset_shadow_cycle_after_admin(shadow, pipeline, build_ticker).await?;
        }

        if active_before && !self.is_active {
            pipeline.pending_build_parent = None;
        }

        if !active_before && self.is_active {
            // Clear the previous completion timestamp so the first block after a stop->start
            // cycle does not record the entire idle period as sequencer_block_to_block_duration.
            pipeline.clear_for_active_transition();
            build_ticker.reset_l1_origin_retry_budget();
            build_ticker.reset_immediately();
        }

        Ok(())
    }

    /// Handles the outcome of a completed reconciliation attempt.
    async fn handle_reconciliation_result(
        &mut self,
        pipeline: &mut BuildPipelineState,
        shadow: &mut Option<ShadowSequencingState>,
        reconciliation_ticker: &mut Interval,
        build_ticker: &mut ScheduledTicker,
        task_result: Result<EngineClientResult<Option<L2BlockInfo>>, JoinError>,
    ) -> Result<(), SequencerActorError> {
        if let Some(shadow_state) = shadow.as_mut() {
            shadow_state.reconciliation_task = None;
        }
        let result = task_result.map_err(|error| {
            self.cancellation_token.cancel();
            EngineClientError::ResponseError(format!("shadow reconciliation task failed: {error}"))
        })?;
        match result {
            Ok(Some(head)) => {
                shadow
                    .as_mut()
                    .expect("shadow reconciliation requires cycle state")
                    .cycle
                    .reconcile(head)?;
                if self.is_active {
                    let outcome = self.builder.build_on(head, self.shadow_funding).await?;
                    self.apply_eager_build_outcome(outcome, pipeline, build_ticker);
                }
            }
            // The gate is not ready until every canonical P2P payload has arrived. Back off one
            // block interval instead of hot-looping reconciliation RPCs.
            Ok(None) => reconciliation_ticker
                .reset_after(Duration::from_secs(self.rollup_config.block_time)),
            Err(err) => {
                error!(target: "sequencer", error = ?err, "Shadow reconciliation failed");
                self.cancellation_token.cancel();
                return Err(err.into());
            }
        }
        Ok(())
    }

    /// Handles the outcome of one seal pipeline step.
    async fn handle_seal_step_result(
        &mut self,
        pipeline: &mut BuildPipelineState,
        shadow: &mut Option<ShadowSequencingState>,
        reconciliation_ticker: &mut Interval,
        build_ticker: &mut ScheduledTicker,
        result: Result<SealStepOutcome, SealStepError>,
    ) -> Result<(), SequencerActorError> {
        // A refusal applies only to this attempt. If an earlier attempt may have committed
        // the payload, keep retrying rather than reporting a successful stop at the old head.
        if !self.is_active
            && let Err(SealStepError::Conductor(err)) = &result
            && let Some(reason) = err.rejection_reason()
            && self.sealer.as_ref().is_some_and(|sealer| !sealer.commit_outcome_unknown)
        {
            if let Some(sealer) = self.sealer.take() {
                let payload = &sealer.envelope.execution_payload;
                warn!(
                    target: "sequencer",
                    reason,
                    block_number = payload.block_number(),
                    block_hash = %payload.block_hash(),
                    "Dropping uncommitted sealed payload after sequencer stop"
                );
            }
            Metrics::sequencer_stop_dropped_seals_total().increment(1);
            self.respond_pending_stop().await;
            return Ok(());
        }

        match result {
            Ok(SealStepOutcome::Inserted(inserted_head)) => {
                let reconcile = match shadow.as_mut() {
                    Some(shadow_state) => self.on_shadow_insertion(shadow_state, inserted_head)?,
                    None => false,
                };

                if let Some(sealer) = self
                    .sealer
                    .as_ref()
                    .filter(|sealer| sealer.matches_inserted_head(inserted_head))
                {
                    match to_system_config_from_payload(
                        &sealer.envelope.execution_payload,
                        &self.rollup_config,
                    ) {
                        Ok(config) => self
                            .builder
                            .attributes_builder
                            .seed_parent_system_config(inserted_head, config),
                        Err(error) => warn!(
                            target: "sequencer",
                            error = %error,
                            block_number = inserted_head.block_info.number,
                            block_hash = %inserted_head.block_info.hash,
                            "Failed to cache acknowledged parent system config"
                        ),
                    }
                    self.builder.attributes_builder.acknowledge_inserted_transactions(
                        sealer.envelope.execution_payload.transactions(),
                    );
                }

                if let Some(sealer) = self.sealer.take() {
                    let seal_pipeline_dur = sealer.started_at.elapsed();
                    Metrics::sequencer_seal_pipeline_duration().record(seal_pipeline_dur);
                    // The engine acknowledges a superseded payload with the existing head
                    // without inserting it, so only this exact payload completes its sample.
                    if sealer.matches_inserted_head(inserted_head)
                        && let Some((trigger, pre_seal_overhead)) = sealer.block_overhead
                    {
                        Metrics::sequencer_block_overhead_seconds(trigger.as_str())
                            .record(pre_seal_overhead + seal_pipeline_dur);
                    }
                }

                if reconcile {
                    pipeline.next_payload_to_seal = None;
                    reconciliation_ticker.reset_immediately();
                }

                if let Some(elapsed) = pipeline.record_block_complete() {
                    Metrics::sequencer_block_to_block_duration().record(elapsed);
                }

                // Respond to a pending stop_sequencer request now that the in-flight seal is
                // complete.
                self.respond_pending_stop().await;

                let awaiting_reconciliation =
                    shadow.as_ref().is_some_and(ShadowSequencingState::is_awaiting_reconciliation);
                if self.is_active && !awaiting_reconciliation {
                    // Queue the acknowledged parent instead of starting its child build here. Its
                    // timestamp is a hard lower bound for the steady-state child build because
                    // variable getPayload durations can make insertion complete early.
                    pipeline.pending_build_parent = Some(inserted_head);
                    build_ticker.reset_at(self.block_deadline(inserted_head.block_info.number));
                }
            }
            Ok(SealStepOutcome::Committed) => {}
            Err(err) => {
                // Never drop a seal the conductor already committed, or the next tick could build a
                // conflicting block at that height.
                let committed_to_conductor = self.conductor.is_some()
                    && self.sealer.as_ref().is_some_and(|s| s.state != SealState::Private);
                if let SealStepError::Insert(EngineClientError::InsertError(error)) = &err
                    && shadow.is_none()
                    && !committed_to_conductor
                    && let Ok(unsafe_head) = self.engine_client.get_unsafe_head().await
                    && self
                        .sealer
                        .as_ref()
                        .is_some_and(|sealer| sealer.is_uninsertable(error, unsafe_head))
                {
                    warn!(target: "sequencer", error = ?error, "Engine cannot insert the sealed payload, rebuilding on the unsafe head");
                    self.sealer = None;
                    if matches!(
                        error,
                        InsertTaskError::ForkchoiceUpdateFailed(
                            SynchronizeTaskError::InvalidForkchoiceState
                                | SynchronizeTaskError::UnexpectedPayloadStatus(_)
                        )
                    ) && let Err(reset_err) = self
                        .engine_client
                        .reset_engine_forkchoice(ResetReason::InsertForkchoiceInvalid)
                        .await
                    {
                        warn!(target: "sequencer", error = ?reset_err, "Failed to reset engine after uninsertable seal forkchoice error");
                    }
                    self.respond_pending_stop().await;
                    build_ticker.reset_immediately();
                } else {
                    let step = self.sealer.as_ref().map(|s| s.state.label()).unwrap_or("unknown");
                    Metrics::sequencer_seal_step_retries_total(step).increment(1);
                    warn!(target: "sequencer", error = ?err, step, "Seal step failed, will retry");
                }
            }
        }
        Ok(())
    }

    /// Stores a build started outside the normal ticker path, scheduling only outcomes that need
    /// another attempt. A ready payload keeps the ticker target already owned by the caller.
    fn apply_eager_build_outcome(
        &self,
        outcome: BuildOutcome<UnsealedPayloadHandle>,
        pipeline: &mut BuildPipelineState,
        build_ticker: &mut ScheduledTicker,
    ) {
        match outcome {
            BuildOutcome::Ready(payload) => {
                self.record_build_start(&payload);
                build_ticker.reset_l1_origin_retry_budget();
                pipeline.next_payload_to_seal = Some(payload);
            }
            BuildOutcome::RetryL1OriginReset => {
                pipeline.next_payload_to_seal = None;
                build_ticker.reset_at(
                    SystemTime::now() + Duration::from_secs(self.rollup_config.block_time),
                );
            }
            BuildOutcome::Deferred | BuildOutcome::AwaitingL1Origin => {
                pipeline.next_payload_to_seal = None;
                build_ticker.schedule_l1_origin_retry();
            }
        }
    }

    /// Stores and schedules the result of a ticker-driven build attempt. `wake_delay` is how late
    /// the tick that started this build fired, charged to the build's overhead.
    fn schedule_build_outcome(
        &self,
        outcome: BuildOutcome<UnsealedPayloadHandle>,
        wake_delay: Duration,
        pipeline: &mut BuildPipelineState,
        build_ticker: &mut ScheduledTicker,
    ) {
        match outcome {
            BuildOutcome::Ready(mut payload) => {
                payload.overhead += wake_delay;
                self.record_build_start(&payload);
                let target =
                    self.block_seal_target(payload.block_number(), pipeline.last_seal_duration);
                build_ticker.reset_l1_origin_retry_budget();
                pipeline.next_payload_to_seal = Some(payload);
                build_ticker.schedule_after_build(Some(target));
            }
            BuildOutcome::RetryL1OriginReset => {
                pipeline.next_payload_to_seal = None;
                build_ticker.reset_at(
                    SystemTime::now() + Duration::from_secs(self.rollup_config.block_time),
                );
            }
            BuildOutcome::Deferred | BuildOutcome::AwaitingL1Origin => {
                pipeline.next_payload_to_seal = None;
                build_ticker.schedule_l1_origin_retry();
            }
        }
    }

    /// Starts building the queued child on its acknowledged parent. Does not start this build
    /// before its inserted parent's timestamp: if it is already past, the ticker is immediately
    /// runnable.
    async fn start_pending_child_build(
        &mut self,
        pipeline: &mut BuildPipelineState,
        build_ticker: &mut ScheduledTicker,
        wake_delay: Duration,
        shadow_funding: Option<ShadowFunding>,
    ) -> Result<(), SequencerActorError> {
        let parent = pipeline.pending_build_parent.take().expect("caller checked Some");
        let outcome = self.builder.build_on(parent, shadow_funding).await?;
        self.schedule_build_outcome(outcome, wake_delay, pipeline, build_ticker);
        Ok(())
    }

    /// Advances the in-flight pre-built payload through sealing, or rebuilds on the current
    /// unsafe head if the seal attempt discarded it as stale.
    async fn advance_seal_or_rebuild(
        &mut self,
        pipeline: &mut BuildPipelineState,
        build_ticker: &mut ScheduledTicker,
        wake_delay: Duration,
        shadow_funding: Option<ShadowFunding>,
    ) -> Result<(), SequencerActorError> {
        let mut handle = pipeline.next_payload_to_seal.take().expect("caller checked Some");
        handle.overhead += wake_delay.min(handle.built_at.elapsed());
        let handle_block_number = handle.block_number();
        let payload_id = handle.payload_id;
        let trigger = handle.seal_trigger();
        let request_offset =
            SystemTime::now().duration_since(self.slot_start(&handle)).unwrap_or(Duration::ZERO);
        match self.try_seal_handle(handle).await? {
            Some((new_sealer, dur)) => {
                Metrics::sequencer_seals_total(trigger.as_str()).increment(1);
                Metrics::sequencer_get_payload_offset_seconds(trigger.as_str())
                    .record(request_offset);
                pipeline.sealed_payload_id = Some(payload_id);
                pipeline.last_seal_duration = dur;
                self.sealer = Some(new_sealer);
                let target = self.block_seal_target(
                    handle_block_number.saturating_add(1),
                    pipeline.last_seal_duration,
                );
                // Do not call build() here. The next payload is built after the engine
                // acknowledges insertion of the sealed payload.
                build_ticker.reset_at(target);
            }
            None => {
                // Stale build or non-fatal seal error: rebuild immediately on the current unsafe
                // head. The tick was late for the discarded seal, not for this rebuild.
                let outcome = self.builder.build(shadow_funding).await?;
                self.schedule_build_outcome(outcome, Duration::ZERO, pipeline, build_ticker);
            }
        }
        Ok(())
    }

    /// Builds fresh on the current unsafe head.
    async fn build_fresh(
        &mut self,
        pipeline: &mut BuildPipelineState,
        build_ticker: &mut ScheduledTicker,
        wake_delay: Duration,
        shadow_funding: Option<ShadowFunding>,
    ) -> Result<(), SequencerActorError> {
        let outcome = self.builder.build(shadow_funding).await?;
        self.schedule_build_outcome(outcome, wake_delay, pipeline, build_ticker);
        Ok(())
    }

    /// Wakes the seal ticker only for a frozen payload belonging to the active Denim build, and
    /// counts every other hint by the reason it was dropped.
    pub fn handle_payload_ready(
        &self,
        ready: PayloadReady,
        pipeline: &mut BuildPipelineState,
        build_ticker: &mut ScheduledTicker,
    ) {
        match self.ready_hint_drop_reason(ready, pipeline) {
            Some(reason) => {
                Metrics::sequencer_payload_ready_hints_dropped_total(reason.as_str()).increment(1);
            }
            None => {
                if let Some(handle) = &mut pipeline.next_payload_to_seal {
                    handle.frozen = true;
                }
                build_ticker.reset_immediately();
            }
        }
    }

    /// Returns why `ready` cannot seal the active build, or `None` if it matches that build.
    pub fn ready_hint_drop_reason(
        &self,
        ready: PayloadReady,
        pipeline: &BuildPipelineState,
    ) -> Option<ReadyHintDropReason> {
        if self.sealer.is_some() {
            return Some(ReadyHintDropReason::AlreadySealing);
        }
        if !self.is_active {
            return Some(ReadyHintDropReason::Inactive);
        }
        let active_build = pipeline
            .next_payload_to_seal
            .as_ref()
            .filter(|handle| handle.payload_id == ready.payload_id);
        let Some(handle) = active_build else {
            // Only a hint that matches no active build can have lost the race to the deadline:
            // a rebuild of the last sealed block reuses its payload id and must still seal early.
            return Some(if pipeline.sealed_payload_id == Some(ready.payload_id) {
                ReadyHintDropReason::AlreadySealing
            } else if pipeline.next_payload_to_seal.is_none() {
                ReadyHintDropReason::NoBuild
            } else {
                ReadyHintDropReason::PayloadIdMismatch
            });
        };
        if ready.parent_hash != handle.attributes_with_parent.parent().block_info.hash {
            return Some(ReadyHintDropReason::ParentMismatch);
        }
        if !self.rollup_config.is_feature_active_cascading(
            BaseFeature::SubsecondBlocks,
            self.rollup_config.l2_block_timestamp(handle.block_number()),
        ) {
            return Some(ReadyHintDropReason::PreDenim);
        }
        None
    }

    /// Dispatches one build-ticker tick to whichever of the three build states is active:
    /// a queued child build gated on its parent's timestamp, an in-flight payload ready to seal,
    /// or neither, in which case a fresh build is started on the current unsafe head.
    /// `wake_delay` is how late the tick fired past its scheduled deadline.
    async fn handle_build_tick(
        &mut self,
        pipeline: &mut BuildPipelineState,
        build_ticker: &mut ScheduledTicker,
        wake_delay: Duration,
        shadow_funding: Option<ShadowFunding>,
    ) -> Result<(), SequencerActorError> {
        if pipeline.pending_build_parent.is_some() {
            self.start_pending_child_build(pipeline, build_ticker, wake_delay, shadow_funding).await
        } else if pipeline.next_payload_to_seal.is_some() {
            self.advance_seal_or_rebuild(pipeline, build_ticker, wake_delay, shadow_funding).await
        } else {
            self.build_fresh(pipeline, build_ticker, wake_delay, shadow_funding).await
        }
    }
}

#[async_trait]
impl<
    AttributesBuilder_,
    Conductor_,
    OriginSelector_,
    SequencerEngineClient_,
    UnsafePayloadGossipClient_,
> NodeActor
    for SequencerActor<
        AttributesBuilder_,
        Conductor_,
        OriginSelector_,
        SequencerEngineClient_,
        UnsafePayloadGossipClient_,
    >
where
    AttributesBuilder_: AttributesBuilder + Sync + 'static,
    Conductor_: Conductor + Sync + 'static,
    OriginSelector_: OriginSelector + Sync + 'static,
    SequencerEngineClient_: SequencerEngineClient + Sync + 'static,
    UnsafePayloadGossipClient_: UnsafePayloadGossipClient + Sync + 'static,
{
    type Error = SequencerActorError;
    type StartData = ();

    async fn start(mut self, _: Self::StartData) -> Result<(), Self::Error> {
        let mut build_ticker =
            ScheduledTicker::new(Duration::from_secs(self.rollup_config.block_time));

        if self.conductor.is_some() && self.is_active {
            info!(target: "sequencer", "Conductor configured, starting sequencer stopped until the conductor starts it");
            self.is_active = false;
        }
        self.update_metrics();

        let mut pipeline = BuildPipelineState::default();

        // Reset the engine state prior to beginning block building.
        // Admin API queries are serviced during this phase (see schedule_initial_reset).
        self.schedule_initial_reset(&mut pipeline.next_payload_to_seal).await?;
        let mut shadow: Option<ShadowSequencingState> = if self.is_shadow_sequencer() {
            Some(ShadowSequencingState::new(self.engine_client.get_unsafe_head().await?)?)
        } else {
            None
        };
        // Reconciliation readiness is polled at block cadence. Skipping missed ticks avoids a
        // retry burst after the actor is delayed by sealing or engine work.
        let mut reconciliation_ticker =
            tokio::time::interval(Duration::from_secs(self.rollup_config.block_time));
        reconciliation_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // One owned send, polled by this actor. Dropping the loop drops a blocked send.
        let mut pending_gossip: Option<BoxFuture<'_, Result<(), UnsafePayloadGossipClientError>>> =
            None;
        let mut gossip_error = None;

        loop {
            // The queue cannot recover from a closed receiver. Finish local insertion and its
            // completion bookkeeping before reporting the failure to the node supervisor.
            if self.sealer.is_none()
                && let Some(error) = gossip_error.take()
            {
                return Err(SequencerActorError::PayloadGossip(error));
            }
            let gossip_in_flight = pending_gossip.is_some();
            let seal_in_flight = self.sealer.is_some();
            select! {
                biased;
                _ = self.cancellation_token.cancelled() => {
                    if let Some(shadow_state) = shadow.as_mut() {
                        shadow_state.abort_reconciliation();
                    }
                    info!(target: "sequencer", "Received shutdown signal. Exiting sequencer task.");
                    return Ok(());
                }
                _ = reconciliation_ticker.tick(), if shadow.as_ref().is_some_and(|s| s.is_awaiting_reconciliation() && s.reconciliation_task.is_none()) && self.sealer.is_none() => {
                    let shadow_state = shadow.as_mut().expect("reconciliation target checked");
                    shadow_state.reconciliation_task =
                        Some(shadow_state.cycle.start_reconciliation(Arc::clone(&self.engine_client))?);
                }
                task_result = async {
                    match shadow.as_mut().and_then(|s| s.reconciliation_task.as_mut()) {
                        Some(task) => task.await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.handle_reconciliation_result(
                        &mut pipeline,
                        &mut shadow,
                        &mut reconciliation_ticker,
                        &mut build_ticker,
                        task_result,
                    ).await?;
                }
                // Poll gossip first to preserve early handoff when the queue has room. A full
                // queue leaves the send pending without blocking insertion or admin requests.
                _ = async {
                    let send = pending_gossip.as_mut().expect("pending gossip checked");
                    gossip_error = send.await.err();
                    pending_gossip = None;
                    if seal_in_flight {
                        // A completed send must not cancel an insertion awaiting its engine ack.
                        std::future::pending::<()>().await;
                    }
                }, if gossip_in_flight => {}
                // Keep one commit or insertion future alive across read-only queries. Poll
                // the step first so status reads cannot delay an already-ready completion.
                event = async {
                    let Some(sealer) = self.sealer.as_mut() else {
                        return match self.admin_api_rx.recv().await {
                            Some(query) => Err(query),
                            None => std::future::pending().await,
                        };
                    };
                    let step = sealer.step(&self.conductor, &self.engine_client);
                    tokio::pin!(step);
                    loop {
                        select! {
                            biased;
                            result = &mut step => break Ok(result),
                            Some(query) = self.admin_api_rx.recv() => {
                                let response = match query {
                                    SequencerAdminQuery::SequencerActive(tx) => tx.send(Ok(self.is_active)),
                                    SequencerAdminQuery::ConductorEnabled(tx) => tx.send(Ok(self.conductor.is_some())),
                                    SequencerAdminQuery::RecoveryMode(tx) => tx.send(Ok(self.recovery_mode.get())),
                                    query => break Err(query),
                                };
                                if response.is_err() {
                                    warn!(target: "sequencer", "Failed to send response for read-only admin query");
                                }
                            }
                        }
                        // Keep the nested loop cooperative even when the admin queue stays ready.
                        tokio::task::consume_budget().await;
                    }
                } => {
                    let result = match event {
                        Ok(result) => result,
                        Err(query) => {
                            self.handle_admin_query_tick(&mut pipeline, &mut shadow, &mut build_ticker, query).await?;
                            continue;
                        }
                    };
                    if matches!(result, Ok(SealStepOutcome::Committed)) {
                        debug_assert!(pending_gossip.is_none());
                        let sealer = self.sealer.as_ref().expect("commit requires an active sealer");
                        let payload = sealer.envelope.clone();
                        let client = Arc::clone(&self.unsafe_payload_gossip_client);
                        let seal_span = sealer.seal_span.clone();
                        pending_gossip = Some(Box::pin(async move {
                            let start = Instant::now();
                            client.schedule_execution_payload_gossip(payload).await?;
                            Metrics::sequencer_seal_step_duration("gossip").record(start.elapsed());
                            Ok(())
                        }.instrument(seal_span)));
                    }
                    let step_failed = result.is_err();
                    self.handle_seal_step_result(
                        &mut pipeline,
                        &mut shadow,
                        &mut reconciliation_ticker,
                        &mut build_ticker,
                        result,
                    ).await?;
                    // A failed step clears the sealer only when the engine cannot insert the
                    // payload. Drop its undelivered handoff too, so the rejected payload is not
                    // published and the rebuild does not wait for the queue.
                    if step_failed && self.sealer.is_none() {
                        pending_gossip = None;
                    }
                }
                ready = async {
                    match self.payload_ready.as_mut() {
                        Some(receiver) => receiver.recv().await,
                        None => std::future::pending().await,
                    }
                }, if self.sealer.is_none() && !gossip_in_flight => {
                    match ready {
                        Ok(ready) => self.handle_payload_ready(ready, &mut pipeline, &mut build_ticker),
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            Metrics::sequencer_payload_ready_hints_dropped_total(
                                ReadyHintDropReason::Lagged.as_str(),
                            )
                            .increment(skipped);
                            debug!(target: "sequencer", skipped, "Lagged frozen-payload hints; seal deadline remains active");
                        }
                        Err(broadcast::error::RecvError::Closed) => self.payload_ready = None,
                    }
                }
                // Do not start another seal while one is in flight or its gossip send is still
                // pending. This bounds memory and preserves FIFO without delaying insertion.
                wake_delay = build_ticker.tick(), if self.is_active && self.sealer.is_none() && !gossip_in_flight && shadow.as_ref().is_none_or(|s| !s.is_awaiting_reconciliation()) => {
                    let shadow_funding = shadow
                        .as_ref()
                        .filter(|state| state.cycle.is_at_start())
                        .and(self.shadow_funding);
                    self.handle_build_tick(&mut pipeline, &mut build_ticker, wake_delay, shadow_funding).await?;
                }
            }
        }
    }
}

impl<
    AttributesBuilder_,
    Conductor_,
    OriginSelector_,
    SequencerEngineClient_,
    UnsafePayloadGossipClient_,
> CancellableContext
    for SequencerActor<
        AttributesBuilder_,
        Conductor_,
        OriginSelector_,
        SequencerEngineClient_,
        UnsafePayloadGossipClient_,
    >
where
    AttributesBuilder_: AttributesBuilder,
    Conductor_: Conductor,
    OriginSelector_: OriginSelector,
    SequencerEngineClient_: SequencerEngineClient,
    UnsafePayloadGossipClient_: UnsafePayloadGossipClient,
{
    fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.cancellation_token.cancelled()
    }
}

#[cfg(test)]
mod tests {
    use alloy_eips::BlockNumberOrTag;
    use alloy_primitives::{B256, Sealed};
    use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadId, PayloadStatus, PayloadStatusEnum};
    use base_common_consensus::{BaseBlock, BaseTxEnvelope, TxDeposit};
    use base_common_genesis::{
        BaseUpgradeConfig, ChainGenesis, RollupConfig, SystemConfig, UpgradeConfig,
    };
    use base_common_rpc_types_engine::{
        BaseExecutionPayload, BaseExecutionPayloadEnvelope, BasePayloadAttributes,
    };
    use base_consensus_derive::test_utils::TestAttributesBuilder;
    use base_consensus_engine::{Engine, test_utils::TestEngineStateBuilder};
    use base_protocol::{AttributesWithParent, BlockInfo, L1BlockInfoBedrock};
    use futures::FutureExt;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        CompositeKey,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use rstest::rstest;
    use tokio::sync::watch;

    use super::*;
    #[cfg(feature = "metrics")]
    use crate::L1OriginSelectorError;
    use crate::{
        EngineActorRequest, EngineProcessor, EngineRequestReceiver, MockConductor,
        MockEngineDerivationClient, MockOriginSelector, MockSequencerEngineClient,
        MockUnsafePayloadGossipClient, QueuedSequencerEngineClient,
        SequencerEngineRequestCoordinator,
        actors::sequencer::tests::test_actor,
        test_utils::{EngineClientCall, FakeEngineClient, ScriptedForkchoiceResponse},
    };

    #[tokio::test(start_paused = true)]
    async fn startup_reset_survives_admin_queries() {
        let config = Arc::new(RollupConfig { block_time: 2, ..Default::default() });
        let (request_tx, mut request_rx) = mpsc::channel(8);
        let (_head_tx, head_rx) = watch::channel(L2BlockInfo::default());
        let (_state_tx, state_rx) = watch::channel(TestEngineStateBuilder::new().build());
        let engine_client =
            Arc::new(QueuedSequencerEngineClient::new(request_tx, head_rx, state_rx));
        let (admin_tx, admin_rx) = mpsc::channel(8);
        let cancellation = CancellationToken::new();
        let recovery_mode = RecoveryModeGuard::new(false);
        let actor = SequencerActor {
            admin_api_rx: admin_rx,
            builder: PayloadBuilder {
                attributes_builder: TestAttributesBuilder::default(),
                engine_client: Arc::clone(&engine_client),
                origin_selector: MockOriginSelector::new(),
                recovery_mode: recovery_mode.clone(),
                rollup_config: Arc::clone(&config),
                pending_l1_origin_reset: None,
            },
            cancellation_token: cancellation.clone(),
            conductor: None::<MockConductor>,
            engine_client,
            is_active: false,
            mode: NodeOperatingMode::Sequencer,
            shadow_funding: None,
            recovery_mode,
            rollup_config: config,
            seal_offset: base_protocol::DEFAULT_SEAL_OFFSET,
            schedule_delay: Duration::ZERO,
            unsafe_payload_gossip_client: Arc::new(MockUnsafePayloadGossipClient::new()),
            sealer: None,
            pending_stop: None,
            payload_ready: None,
        };
        let actor = tokio::spawn(actor.start(()));
        let EngineActorRequest::ResetRequest(reset) =
            tokio::time::timeout(Duration::from_secs(1), request_rx.recv()).await.unwrap().unwrap()
        else {
            panic!("expected the startup reset");
        };
        assert_eq!(reset.reason, ResetReason::SequencerStartup);

        // Receiving the request first ensures that the reset is in flight, rather than
        // the admin query winning before it is ever submitted. Hold its reply beyond
        // the retry backoff while checking that read-only admin queries stay responsive.
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            let (result_tx, result_rx) = oneshot::channel();
            admin_tx.send(SequencerAdminQuery::SequencerActive(result_tx)).await.unwrap();
            assert!(
                !tokio::time::timeout(Duration::from_secs(1), result_rx)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
            );
        }

        let delivered = reset.result_tx.send(Ok(())).await;
        let next_request = tokio::time::timeout(Duration::from_secs(4), request_rx.recv()).await;
        cancellation.cancel();
        actor.await.unwrap().unwrap();

        assert!(delivered.is_ok(), "admin queries must not abandon the in-flight startup reset");
        assert!(next_request.is_err(), "a successful startup reset must not be resubmitted");
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn conductor_takeover_without_gossip_starts_building(
        #[values(false, true)] shadow: bool,
        #[values(false, true)] during_backoff: bool,
    ) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let head = L2BlockInfo {
            block_info: BlockInfo {
                number: 100,
                hash: B256::with_last_byte(100),
                timestamp: now,
                ..Default::default()
            },
            ..Default::default()
        };
        let config = Arc::new(RollupConfig {
            block_time: 2,
            genesis: ChainGenesis { l2_time: now - 200, ..Default::default() },
            upgrades: UpgradeConfig { ecotone_time: Some(0), ..Default::default() },
            ..Default::default()
        });
        let el = Arc::new(FakeEngineClient::new(Arc::clone(&config)));
        el.set_l2_block_info_by_label(BlockNumberOrTag::Latest, head);
        let el_handle = el.handle();
        el_handle.push_scripted_fcu_v3([None, Some(PayloadId::new([1; 8]))].map(|payload_id| {
            ScriptedForkchoiceResponse::Ok(ForkchoiceUpdated {
                payload_status: PayloadStatus {
                    status: PayloadStatusEnum::Valid,
                    latest_valid_hash: Some(head.block_info.hash),
                },
                payload_id,
            })
        }));
        let safe = L2BlockInfo {
            block_info: BlockInfo {
                number: 90,
                hash: B256::with_last_byte(90),
                ..Default::default()
            },
            ..Default::default()
        };
        let state = TestEngineStateBuilder::new()
            .with_unsafe_head(head)
            .with_safe_head(safe)
            .with_finalized_head(safe)
            .build();
        let (state_tx, state_rx) = watch::channel(state);
        let (queue_tx, _) = watch::channel(0usize);
        let mut derivation = MockEngineDerivationClient::new();
        derivation.expect_send_new_engine_safe_head().returning(|_| Ok(()));
        derivation.expect_notify_sync_completed().returning(|_| Ok(()));
        derivation.expect_send_signal().returning(|_| Ok(()));
        let processor = EngineProcessor::new(
            el,
            Arc::clone(&config),
            derivation,
            Engine::new(state, state_tx, queue_tx),
        );
        let (request_tx, request_rx) = mpsc::channel(8);
        let (head_tx, mut head_rx) = watch::channel(L2BlockInfo::default());
        let coordinator = SequencerEngineRequestCoordinator::new(
            processor,
            if shadow {
                NodeOperatingMode::ShadowSequencer { blocks_per_cycle: std::num::NonZeroU64::MIN }
            } else {
                NodeOperatingMode::Sequencer
            },
            false,
            true,
            head_tx,
        )
        .start(request_rx);
        tokio::time::timeout(Duration::from_secs(1), head_rx.wait_for(|value| *value == head))
            .await
            .unwrap()
            .unwrap();
        let engine_client =
            Arc::new(QueuedSequencerEngineClient::new(request_tx, head_rx, state_rx));
        assert!(matches!(
            engine_client.reset_engine_forkchoice(ResetReason::SequencerStartup).await,
            Err(EngineClientError::ELSyncing)
        ));

        let mut conductor = MockConductor::new();
        conductor.expect_leader().once().returning(|| Ok(true));
        let mut origin_selector = MockOriginSelector::new();
        origin_selector.expect_next_l1_origin().returning(|_| Ok(BlockInfo::default()));
        let gossip = MockUnsafePayloadGossipClient::new();
        let mut attributes = BasePayloadAttributes::default();
        attributes.payload_attributes.timestamp = now + 2;
        let recovery_mode = RecoveryModeGuard::new(false);
        let cancellation = CancellationToken::new();
        let (admin_tx, admin_rx) = mpsc::channel(8);
        let actor = SequencerActor {
            admin_api_rx: admin_rx,
            builder: PayloadBuilder {
                attributes_builder: TestAttributesBuilder {
                    attributes: vec![Ok(attributes)],
                    ..Default::default()
                },
                engine_client: Arc::clone(&engine_client),
                origin_selector,
                recovery_mode: recovery_mode.clone(),
                rollup_config: Arc::clone(&config),
                pending_l1_origin_reset: None,
            },
            cancellation_token: cancellation.clone(),
            conductor: Some(conductor),
            engine_client: Arc::clone(&engine_client),
            is_active: false,
            mode: if shadow {
                NodeOperatingMode::ShadowSequencer {
                    blocks_per_cycle: std::num::NonZeroU64::new(1).unwrap(),
                }
            } else {
                NodeOperatingMode::Sequencer
            },
            shadow_funding: None,
            recovery_mode,
            rollup_config: config,
            seal_offset: base_protocol::DEFAULT_SEAL_OFFSET,
            schedule_delay: Duration::ZERO,
            unsafe_payload_gossip_client: Arc::new(gossip),
            sealer: None,
            pending_stop: None,
            payload_ready: None,
        };
        let actor = tokio::spawn(actor.start(()));
        if during_backoff {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (result_tx, result_rx) = oneshot::channel();
        admin_tx
            .send(SequencerAdminQuery::StartSequencer(head.block_info.hash, result_tx))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), result_rx).await.unwrap().unwrap().unwrap();

        let built = tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                if let Some(fcs) = el_handle.calls().into_iter().find_map(|call| match call {
                    EngineClientCall::ForkChoiceUpdatedV3 { fcs, payload_attributes }
                        if payload_attributes.is_some() =>
                    {
                        Some(fcs)
                    }
                    _ => None,
                }) {
                    break fcs;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        cancellation.cancel();
        actor.await.unwrap().unwrap();
        drop(engine_client);
        assert!(matches!(coordinator.await.unwrap(), Err(crate::EngineError::ChannelClosed)));
        if shadow {
            assert!(built.is_err(), "admin start must not bypass shadow catch-up");
        } else {
            assert_eq!(
                built.expect("takeover must build without gossip").head_block_hash,
                head.block_info.hash
            );
        }
    }

    #[cfg(feature = "metrics")]
    type RecordedMetric =
        (CompositeKey, Option<metrics::Unit>, Option<metrics::SharedString>, DebugValue);

    /// Returns what was recorded for the `base_node` metric `name` carrying `label`, if anything.
    #[cfg(feature = "metrics")]
    fn recorded<'a>(
        metrics: &'a [RecordedMetric],
        name: &str,
        label: (&str, &str),
    ) -> Option<&'a DebugValue> {
        metrics
            .iter()
            .find(|(key, ..)| {
                key.key().name() == format!("base_node.{name}")
                    && key.key().labels().any(|l| (l.key(), l.value()) == label)
            })
            .map(|(.., value)| value)
    }

    /// Returns the samples of a histogram recorded exactly once per label.
    #[cfg(feature = "metrics")]
    fn recorded_samples(metrics: &[RecordedMetric], name: &str, label: (&str, &str)) -> Vec<f64> {
        match recorded(metrics, name, label) {
            Some(DebugValue::Histogram(samples)) => {
                samples.iter().map(|sample| sample.into_inner()).collect()
            }
            other => panic!("expected a {name} histogram for {label:?}, got {other:?}"),
        }
    }

    #[rstest]
    #[case("ready", true)]
    #[case("lagged", true)]
    #[case("closed", false)]
    #[case("missing", false)]
    #[tokio::test(start_paused = true)]
    async fn actor_receives_ready_hints_or_uses_deadline(
        #[case] delivery: &'static str,
        #[case] early: bool,
    ) {
        #[cfg(feature = "metrics")]
        let recorder = DebuggingRecorder::new();
        #[cfg(feature = "metrics")]
        let snapshotter = recorder.snapshotter();
        #[cfg(feature = "metrics")]
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut actor = test_actor();
        let future = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 10;
        let config = Arc::new(RollupConfig {
            genesis: ChainGenesis { l2_time: future, ..Default::default() },
            block_time: 2,
            upgrades: UpgradeConfig {
                base: BaseUpgradeConfig { denim: Some(0), ..Default::default() },
                ..Default::default()
            },
            ..Default::default()
        });
        actor.rollup_config = Arc::clone(&config);
        actor.builder.rollup_config = config;
        let mut attributes = BasePayloadAttributes::default();
        attributes.payload_attributes.timestamp = future;
        actor.builder.attributes_builder.attributes = vec![Ok(attributes)];
        actor
            .builder
            .origin_selector
            .expect_next_l1_origin()
            .times(1)
            .return_once(|_| Ok(BlockInfo::default()));
        let (tx, rx) = broadcast::channel(1);
        actor.payload_ready = Some(rx);
        let keepalive = (delivery == "missing").then(|| tx.clone());
        let (built_tx, built_rx) = oneshot::channel();
        let (sealed_tx, mut sealed_rx) = oneshot::channel();
        let cancel = actor.cancellation_token.clone();
        let mut engine = MockSequencerEngineClient::new();
        engine.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
        engine.expect_get_unsafe_head().times(2).returning(|| Ok(L2BlockInfo::default()));
        engine.expect_start_build_block().times(1).return_once(move |attributes| {
            let id = PayloadId::new([7; 8]);
            let ready =
                PayloadReady { payload_id: id, parent_hash: attributes.parent().block_info.hash };
            if delivery == "ready" || delivery == "lagged" {
                tx.send(ready).unwrap();
                if delivery == "lagged" {
                    tx.send(ready).unwrap();
                }
            }
            // Notify before FCU returns: the actor must retain this fast-build signal.
            built_tx.send(()).unwrap();
            Ok(id)
        });
        engine.expect_get_sealed_payload().times(1).return_once(move |id, _| {
            assert_eq!(id, PayloadId::new([7; 8]));
            sealed_tx.send(()).unwrap();
            cancel.cancel();
            Ok(valid_sealer().0.envelope)
        });
        let engine = Arc::new(engine);
        actor.engine_client = Arc::clone(&engine);
        actor.builder.engine_client = engine;
        let task = tokio::spawn(actor.start(()));
        built_rx.await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(1), &mut sealed_rx).await;
        if early {
            first.expect("ready hint must fetch before the seal deadline").unwrap();
        } else {
            assert!(first.is_err(), "no hint must preserve the scheduled seal");
            tokio::time::timeout(Duration::from_secs(20), sealed_rx).await.unwrap().unwrap();
        }
        task.await.unwrap().unwrap();
        drop(keepalive);

        #[cfg(feature = "metrics")]
        {
            let metrics = snapshotter.snapshot().into_vec();
            let (trigger, other) =
                if early { ("ready_hint", "deadline") } else { ("deadline", "ready_hint") };
            assert_eq!(
                recorded(&metrics, "sequencer_seals_total", ("trigger", trigger)),
                Some(&DebugValue::Counter(1))
            );
            assert_eq!(recorded(&metrics, "sequencer_seals_total", ("trigger", other)), None);
            // Two hints into a one-slot channel overwrite the first before the actor reads it.
            let lagged = (delivery == "lagged").then_some(DebugValue::Counter(1));
            assert_eq!(
                recorded(
                    &metrics,
                    "sequencer_payload_ready_hints_dropped_total",
                    ("reason", "lagged")
                ),
                lagged.as_ref()
            );
        }
    }

    /// Seals block 1, whose slot began when its parent's timestamp passed about five seconds
    /// ago.
    #[cfg(feature = "metrics")]
    #[rstest]
    #[case::ready_hint(true, "ready_hint", "deadline")]
    #[case::deadline(false, "deadline", "ready_hint")]
    #[tokio::test(start_paused = true)]
    async fn seal_records_its_trigger_and_get_payload_offset_from_slot_start(
        #[case] hinted: bool,
        #[case] trigger: &str,
        #[case] other: &str,
    ) {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut actor = test_actor();
        let slot_start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - 5;
        let config = Arc::make_mut(&mut actor.rollup_config);
        config.block_time = 2;
        config.genesis.l2_time = slot_start;
        config.upgrades.base.denim = Some(0);
        let (ready, mut pipeline) = ready_build();
        let parent =
            *pipeline.next_payload_to_seal.as_ref().unwrap().attributes_with_parent.parent();
        let (sealer, _, _) = valid_sealer();
        let since_slot_start =
            move || (UNIX_EPOCH + Duration::from_secs(slot_start)).elapsed().unwrap().as_secs_f64();
        let (at_request_tx, at_request_rx) = std::sync::mpsc::channel();
        let mut engine = MockSequencerEngineClient::new();
        engine.expect_get_unsafe_head().times(1).return_once(move || Ok(parent));
        engine.expect_get_sealed_payload().times(1).return_once(move |_, _| {
            at_request_tx.send(since_slot_start()).unwrap();
            // Make an offset taken after the engine responds measurably later than the request.
            std::thread::sleep(Duration::from_millis(2));
            Ok(sealer.envelope)
        });
        actor.engine_client = Arc::new(engine);
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));

        let before = since_slot_start();
        if hinted {
            actor.handle_payload_ready(ready, &mut pipeline, &mut ticker);
        }
        actor.handle_build_tick(&mut pipeline, &mut ticker, Duration::ZERO, None).await.unwrap();
        let at_request = at_request_rx.try_recv().unwrap();

        let metrics = snapshotter.snapshot().into_vec();
        assert_eq!(
            recorded(&metrics, "sequencer_seals_total", ("trigger", trigger)),
            Some(&DebugValue::Counter(1))
        );
        let requested = recorded_samples(
            &metrics,
            "sequencer_get_payload_offset_seconds",
            ("trigger", trigger),
        );
        assert_eq!(requested.len(), 1);
        // The offset counts from the parent's timestamp, 200 ms before the block's own.
        assert!((before..=at_request).contains(&requested[0]), "getPayload offset {requested:?}");
        for name in ["sequencer_seals_total", "sequencer_get_payload_offset_seconds"] {
            assert_eq!(recorded(&metrics, name, ("trigger", other)), None);
        }
    }

    /// How the engine acknowledges the block sealed by the block overhead test.
    #[cfg(feature = "metrics")]
    #[derive(Debug, Clone, Copy)]
    enum Acknowledgement {
        Inserted,
        /// The engine skipped the payload as superseded and returned its existing head.
        Superseded,
        /// The sequencer was stopped and restarted while the seal was in flight.
        InsertedAfterRestart,
    }

    /// Builds and seals block 1 on a parent whose timestamp passed five seconds ago, as after a
    /// late previous block, then acknowledges its insertion.
    #[cfg(feature = "metrics")]
    #[rstest]
    #[case::inserted(Acknowledgement::Inserted, true)]
    #[case::superseded(Acknowledgement::Superseded, false)]
    #[case::restarted_while_sealing(Acknowledgement::InsertedAfterRestart, true)]
    #[tokio::test(start_paused = true)]
    async fn block_overhead_is_recorded_once_per_inserted_block(
        #[case] acknowledgement: Acknowledgement,
        #[case] recorded_sample: bool,
    ) {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut actor = test_actor();
        let parent_lateness = Duration::from_secs(5);
        let config = Arc::make_mut(&mut actor.rollup_config);
        config.block_time = 2;
        config.genesis.l2_time =
            (SystemTime::now() - parent_lateness).duration_since(UNIX_EPOCH).unwrap().as_secs();
        config.upgrades.base.denim = Some(0);
        actor.builder.rollup_config = Arc::clone(&actor.rollup_config);
        actor.builder.attributes_builder.attributes = vec![Ok(BasePayloadAttributes::default())];
        actor
            .builder
            .origin_selector
            .expect_next_l1_origin()
            .times(1)
            .return_once(|_| Ok(BlockInfo::default()));
        let parent = L2BlockInfo::default();
        let (sealer, head, _) = valid_sealer();
        let mut engine = MockSequencerEngineClient::new();
        engine.expect_start_build_block().times(1).return_once(|_| Ok(PayloadId::new([7; 8])));
        engine.expect_get_unsafe_head().returning(move || Ok(parent));
        engine.expect_get_sealed_payload().times(1).return_once(move |_, _| Ok(sealer.envelope));
        engine.expect_prepare_sequencer_start().returning(|_| Ok(()));
        let engine = Arc::new(engine);
        actor.engine_client = Arc::clone(&engine);
        actor.builder.engine_client = engine;
        let mut pipeline = BuildPipelineState::default();
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));
        let mut reconciliation = tokio::time::interval(Duration::from_secs(2));

        // Inserting the late parent makes its child's build immediately due.
        pipeline.pending_build_parent = Some(parent);
        ticker.reset_at(actor.block_deadline(parent.block_info.number));
        let wake_delay = ticker.tick().await;
        actor.handle_build_tick(&mut pipeline, &mut ticker, wake_delay, None).await.unwrap();
        let wake_delay = ticker.tick().await;
        actor.handle_build_tick(&mut pipeline, &mut ticker, wake_delay, None).await.unwrap();
        assert!(actor.sealer.is_some());

        let inserted_head = match acknowledgement {
            Acknowledgement::Inserted => head,
            Acknowledgement::Superseded => parent,
            Acknowledgement::InsertedAfterRestart => {
                let (stop_tx, _stop_rx) = oneshot::channel();
                let (start_tx, start_rx) = oneshot::channel();
                for query in [
                    SequencerAdminQuery::StopSequencer(stop_tx),
                    SequencerAdminQuery::StartSequencer(parent.block_info.hash, start_tx),
                ] {
                    actor
                        .handle_admin_query_tick(&mut pipeline, &mut None, &mut ticker, query)
                        .await
                        .unwrap();
                }
                start_rx.await.unwrap().unwrap();
                head
            }
        };
        actor
            .handle_seal_step_result(
                &mut pipeline,
                &mut None,
                &mut reconciliation,
                &mut ticker,
                Ok(SealStepOutcome::Inserted(inserted_head)),
            )
            .await
            .unwrap();

        assert!(actor.sealer.is_none());
        let metrics = snapshotter.snapshot().into_vec();
        let samples =
            recorded(&metrics, "sequencer_block_overhead_seconds", ("trigger", "deadline"));
        if !recorded_sample {
            assert_eq!(samples, None);
            return;
        }
        let Some(DebugValue::Histogram(samples)) = samples else {
            panic!("expected one block overhead sample, got {samples:?}");
        };
        assert_eq!(samples.len(), 1);
        // The parent's lateness belongs to the parent, not to this block's overhead.
        assert!(
            samples[0].into_inner() < parent_lateness.as_secs_f64() / 2.0,
            "block overhead {samples:?}"
        );
    }

    /// Shadow reconciliation holds the seal tick back past its deadline, then stores an eagerly
    /// built payload without rescheduling it. Only the wait since that payload was built is its own.
    #[tokio::test(start_paused = true)]
    async fn eager_build_is_not_charged_for_a_tick_held_back_before_it() {
        let mut actor = test_actor();
        let (_, mut pipeline) = ready_build();
        let mut payload = pipeline.next_payload_to_seal.take().unwrap();
        let parent = *payload.attributes_with_parent.parent();
        let (sealer, _, _) = valid_sealer();
        let mut engine = MockSequencerEngineClient::new();
        engine.expect_get_unsafe_head().returning(move || Ok(parent));
        engine.expect_get_sealed_payload().times(1).return_once(move |_, _| Ok(sealer.envelope));
        actor.engine_client = Arc::new(engine);
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));
        ticker.reset_immediately();
        tokio::time::advance(Duration::from_secs(10)).await;

        payload.built_at = tokio::time::Instant::now();
        actor.apply_eager_build_outcome(BuildOutcome::Ready(payload), &mut pipeline, &mut ticker);
        tokio::time::advance(Duration::from_millis(100)).await;
        let wake_delay = ticker.tick().await;
        assert!(wake_delay >= Duration::from_secs(10));
        actor.handle_build_tick(&mut pipeline, &mut ticker, wake_delay, None).await.unwrap();

        let (_, overhead) = actor.sealer.unwrap().block_overhead.unwrap();
        assert!(
            (Duration::from_millis(100)..Duration::from_secs(5)).contains(&overhead),
            "block overhead {overhead:?}"
        );
    }

    /// Returns every recorded build start offset, in seconds.
    #[cfg(feature = "metrics")]
    fn build_start_offsets(metrics: &[RecordedMetric]) -> Vec<f64> {
        let mut offsets = Vec::new();
        for (key, .., value) in metrics {
            if key.key().name() != "base_node.sequencer_build_start_offset_seconds" {
                continue;
            }
            let DebugValue::Histogram(samples) = value else {
                panic!("build start offset must be a histogram, got {value:?}");
            };
            offsets.extend(samples.iter().map(|sample| sample.into_inner()));
        }
        offsets
    }

    /// Builds block 1 on a parent whose timestamp passed about five seconds ago.
    #[cfg(feature = "metrics")]
    #[tokio::test(start_paused = true)]
    async fn build_records_when_it_was_requested_relative_to_its_parents_timestamp() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut actor = test_actor();
        let slot_start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - 5;
        let config = Arc::make_mut(&mut actor.rollup_config);
        config.block_time = 2;
        config.genesis.l2_time = slot_start;
        config.upgrades.base.denim = Some(0);
        actor.builder.rollup_config = Arc::clone(&actor.rollup_config);
        actor.builder.attributes_builder.attributes = vec![Ok(BasePayloadAttributes::default())];
        actor
            .builder
            .origin_selector
            .expect_next_l1_origin()
            .times(1)
            .return_once(|_| Ok(BlockInfo::default()));
        let since_slot_start =
            move || (UNIX_EPOCH + Duration::from_secs(slot_start)).elapsed().unwrap().as_secs_f64();
        let (at_request_tx, at_request_rx) = std::sync::mpsc::channel();
        let mut engine = MockSequencerEngineClient::new();
        engine.expect_start_build_block().times(1).return_once(move |_| {
            at_request_tx.send(since_slot_start()).unwrap();
            // Make an offset taken after the engine responds measurably later than the request.
            std::thread::sleep(Duration::from_millis(2));
            Ok(PayloadId::new([7; 8]))
        });
        actor.builder.engine_client = Arc::new(engine);
        let mut pipeline = BuildPipelineState {
            pending_build_parent: Some(L2BlockInfo::default()),
            ..Default::default()
        };
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));

        let before = since_slot_start();
        actor.handle_build_tick(&mut pipeline, &mut ticker, Duration::ZERO, None).await.unwrap();

        assert!(pipeline.next_payload_to_seal.is_some());
        let offsets = build_start_offsets(&snapshotter.snapshot().into_vec());
        let at_request = at_request_rx.try_recv().unwrap();
        // The offset counts from the parent's timestamp, 200 ms before the block's own.
        assert_eq!(offsets.len(), 1);
        assert!((before..=at_request).contains(&offsets[0]), "build start offset {offsets:?}");
    }

    #[rstest]
    #[case::ticker_driven(false)]
    #[case::eager(true)]
    #[tokio::test(start_paused = true)]
    async fn transient_l1_origin_reset_waits_one_block(#[case] eager: bool) {
        let mut actor = test_actor();
        Arc::make_mut(&mut actor.rollup_config).block_time = 2;
        let block_time = Duration::from_secs(actor.rollup_config.block_time);
        let mut ticker = ScheduledTicker::new(block_time);
        let mut pipeline = BuildPipelineState::default();
        let before = SystemTime::now();

        if eager {
            actor.apply_eager_build_outcome(
                BuildOutcome::RetryL1OriginReset,
                &mut pipeline,
                &mut ticker,
            );
        } else {
            actor.schedule_build_outcome(
                BuildOutcome::RetryL1OriginReset,
                Duration::ZERO,
                &mut pipeline,
                &mut ticker,
            );
        }

        assert!(ticker.target().is_some_and(|target| target >= before + block_time));
        assert!(ticker.tick().now_or_never().is_none());
        tokio::time::advance(block_time).await;
        ticker.tick().await;
    }

    /// Builds started outside the ticker, as after a shadow reset, report their start too.
    #[cfg(feature = "metrics")]
    #[rstest]
    #[case::ready(true, vec![0.03])]
    #[case::deferred(false, vec![])]
    #[tokio::test(start_paused = true)]
    async fn eager_build_records_its_start_only_when_requested(
        #[case] requested: bool,
        #[case] expected: Vec<f64>,
    ) {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut actor = test_actor();
        let config = Arc::make_mut(&mut actor.rollup_config);
        config.block_time = 2;
        config.genesis.l2_time = 100;
        let (_, mut pipeline) = ready_build();
        // The parent is genesis, whose timestamp is 100 s; the build was requested 30 ms later.
        let mut handle = pipeline.next_payload_to_seal.take().unwrap();
        handle.build_requested_at = UNIX_EPOCH + Duration::from_millis(100_030);
        let outcome =
            if requested { BuildOutcome::Ready(handle) } else { BuildOutcome::AwaitingL1Origin };
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));

        actor.apply_eager_build_outcome(outcome, &mut pipeline, &mut ticker);

        assert_eq!(pipeline.next_payload_to_seal.is_some(), requested);
        assert_eq!(build_start_offsets(&snapshotter.snapshot().into_vec()), expected);
    }

    /// A tick that cannot start a build, here for want of an L1 origin, has no build to time.
    #[cfg(feature = "metrics")]
    #[tokio::test(start_paused = true)]
    async fn deferred_build_records_no_build_start() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut actor = test_actor();
        actor
            .builder
            .origin_selector
            .expect_next_l1_origin()
            .times(1)
            .return_once(|_| Err(L1OriginSelectorError::NotEnoughData(BlockInfo::default())));
        let mut pipeline = BuildPipelineState {
            pending_build_parent: Some(L2BlockInfo::default()),
            ..Default::default()
        };
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));

        actor.handle_build_tick(&mut pipeline, &mut ticker, Duration::ZERO, None).await.unwrap();

        assert!(pipeline.next_payload_to_seal.is_none());
        assert_eq!(build_start_offsets(&snapshotter.snapshot().into_vec()), Vec::<f64>::new());
    }

    /// A rebuild of the hinted block reuses its payload id, but seals on its own schedule until
    /// the execution layer reports the rebuild frozen.
    #[cfg(feature = "metrics")]
    #[tokio::test(start_paused = true)]
    async fn hint_for_a_replaced_build_does_not_mark_its_rebuild() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut actor = test_actor();
        Arc::make_mut(&mut actor.rollup_config).upgrades.base.denim = Some(0);
        let (ready, mut pipeline) = ready_build();
        let parent =
            *pipeline.next_payload_to_seal.as_ref().unwrap().attributes_with_parent.parent();
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));
        actor.handle_payload_ready(ready, &mut pipeline, &mut ticker);
        // A stop and restart rebuilds the same block before the woken ticker is serviced.
        pipeline.next_payload_to_seal = ready_build().1.next_payload_to_seal;
        let (sealer, _, _) = valid_sealer();
        let mut engine = MockSequencerEngineClient::new();
        engine.expect_get_unsafe_head().times(1).return_once(move || Ok(parent));
        engine.expect_get_sealed_payload().times(1).return_once(move |_, _| Ok(sealer.envelope));
        actor.engine_client = Arc::new(engine);

        actor.handle_build_tick(&mut pipeline, &mut ticker, Duration::ZERO, None).await.unwrap();

        let metrics = snapshotter.snapshot().into_vec();
        assert_eq!(
            recorded(&metrics, "sequencer_seals_total", ("trigger", "deadline")),
            Some(&DebugValue::Counter(1))
        );
        assert_eq!(recorded(&metrics, "sequencer_seals_total", ("trigger", "ready_hint")), None);
    }

    fn ready_build() -> (PayloadReady, BuildPipelineState) {
        let ready =
            PayloadReady { payload_id: PayloadId::new([7; 8]), parent_hash: B256::repeat_byte(8) };
        let parent = L2BlockInfo {
            block_info: BlockInfo { hash: ready.parent_hash, ..Default::default() },
            ..Default::default()
        };
        let handle = UnsealedPayloadHandle {
            payload_id: ready.payload_id,
            attributes_with_parent: AttributesWithParent::new(
                BasePayloadAttributes::default(),
                parent,
                None,
                false,
            ),
            frozen: false,
            build_requested_at: SystemTime::now(),
            overhead: Duration::ZERO,
            built_at: tokio::time::Instant::now(),
        };
        (ready, BuildPipelineState { next_payload_to_seal: Some(handle), ..Default::default() })
    }

    #[tokio::test(start_paused = true)]
    async fn frozen_hint_fetches_payload_before_deadline_once() {
        let mut actor = test_actor();
        Arc::make_mut(&mut actor.rollup_config).upgrades.base.denim = Some(0);
        let (ready, mut pipeline) = ready_build();
        let parent =
            *pipeline.next_payload_to_seal.as_ref().unwrap().attributes_with_parent.parent();
        let (sealer, _, _) = valid_sealer();
        let mut engine = MockSequencerEngineClient::new();
        engine.expect_get_unsafe_head().times(1).return_once(move || Ok(parent));
        engine
            .expect_get_sealed_payload()
            .times(1)
            .withf(move |id, _| *id == ready.payload_id)
            .return_once(move |_, _| Ok(sealer.envelope));
        actor.engine_client = Arc::new(engine);
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));
        ticker.reset_at(SystemTime::now() + Duration::from_secs(10));
        assert!(ticker.tick().now_or_never().is_none());
        actor.handle_payload_ready(ready, &mut pipeline, &mut ticker);
        assert!(ticker.tick().now_or_never().is_some());
        actor.handle_build_tick(&mut pipeline, &mut ticker, Duration::ZERO, None).await.unwrap();
        assert!(actor.sealer.is_some());
        assert!(pipeline.next_payload_to_seal.is_none());
        // A duplicate cannot wake the ticker while the payload is already sealing.
        ticker.reset_at(SystemTime::now() + Duration::from_secs(10));
        actor.handle_payload_ready(ready, &mut pipeline, &mut ticker);
        assert!(ticker.tick().now_or_never().is_none());
    }

    #[rstest]
    #[case("wrong_id", "payload_id_mismatch")]
    #[case("wrong_parent", "parent_mismatch")]
    #[case("stopped", "inactive")]
    #[case("already_sealing", "already_sealing")]
    #[case("sealed_before_next_build", "already_sealing")]
    #[case("sealed_after_next_build", "already_sealing")]
    #[case("pre_denim", "pre_denim")]
    #[case("no_build", "no_build")]
    #[tokio::test(start_paused = true)]
    async fn unrelated_ready_hints_preserve_seal_deadline(
        #[case] scenario: &str,
        #[case] reason: &str,
    ) {
        #[cfg(feature = "metrics")]
        let recorder = DebuggingRecorder::new();
        #[cfg(feature = "metrics")]
        let snapshotter = recorder.snapshotter();
        #[cfg(feature = "metrics")]
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut actor = test_actor();
        Arc::make_mut(&mut actor.rollup_config).upgrades.base.denim = Some(0);
        let (mut ready, mut pipeline) = ready_build();
        match scenario {
            "wrong_id" => ready.payload_id = PayloadId::new([9; 8]),
            "wrong_parent" => ready.parent_hash = B256::repeat_byte(9),
            "stopped" => actor.is_active = false,
            "already_sealing" => actor.sealer = Some(valid_sealer().0),
            // The seal deadline fetched this payload before its hint was read.
            "sealed_before_next_build" => {
                pipeline.sealed_payload_id =
                    pipeline.next_payload_to_seal.take().map(|handle| handle.payload_id);
            }
            "sealed_after_next_build" => {
                pipeline.sealed_payload_id = Some(ready.payload_id);
                pipeline.next_payload_to_seal.as_mut().unwrap().payload_id = PayloadId::new([9; 8]);
            }
            "pre_denim" => {
                Arc::make_mut(&mut actor.rollup_config).upgrades.base = BaseUpgradeConfig::default()
            }
            "no_build" => pipeline.next_payload_to_seal = None,
            _ => unreachable!(),
        }
        assert_eq!(
            actor.ready_hint_drop_reason(ready, &pipeline).map(ReadyHintDropReason::as_str),
            Some(reason)
        );
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));
        ticker.reset_at(SystemTime::now() + Duration::from_secs(10));
        actor.handle_payload_ready(ready, &mut pipeline, &mut ticker);
        assert!(ticker.tick().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(ticker.tick().now_or_never().is_some());

        #[cfg(feature = "metrics")]
        {
            let dropped: Vec<_> = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| {
                    key.key().name() == "base_node.sequencer_payload_ready_hints_dropped_total"
                })
                .map(|(key, .., value)| {
                    (key.key().labels().next().unwrap().value().to_owned(), value)
                })
                .collect();
            assert_eq!(dropped, [(reason.to_owned(), DebugValue::Counter(1))]);
        }
    }

    /// Payload ids are derived from the parent and attributes, so rebuilding the block that was
    /// sealed last, as after an engine reset, reuses its id.
    #[tokio::test(start_paused = true)]
    async fn hint_for_a_rebuild_of_the_last_sealed_payload_seals_early() {
        let mut actor = test_actor();
        Arc::make_mut(&mut actor.rollup_config).upgrades.base.denim = Some(0);
        let (ready, mut pipeline) = ready_build();
        pipeline.sealed_payload_id = Some(ready.payload_id);
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));
        ticker.reset_at(SystemTime::now() + Duration::from_secs(10));

        actor.handle_payload_ready(ready, &mut pipeline, &mut ticker);

        assert!(ticker.tick().now_or_never().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn early_insertion_keeps_next_build_at_parent_timestamp() {
        let mut actor = test_actor();
        let future = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 30;
        Arc::make_mut(&mut actor.rollup_config).genesis.l2_time = future;
        Arc::make_mut(&mut actor.rollup_config).upgrades.base.denim = Some(0);
        let (sealer, head, _) = valid_sealer();
        actor.sealer = Some(sealer);
        let mut pipeline = BuildPipelineState::default();
        let mut ticker = ScheduledTicker::new(Duration::from_secs(2));
        let mut reconciliation = tokio::time::interval(Duration::from_secs(2));
        actor
            .handle_seal_step_result(
                &mut pipeline,
                &mut None,
                &mut reconciliation,
                &mut ticker,
                Ok(SealStepOutcome::Inserted(head)),
            )
            .await
            .unwrap();
        assert_eq!(pipeline.pending_build_parent, Some(head));
        assert!(ticker.tick().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(ticker.tick().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(ticker.tick().now_or_never().is_some());
    }

    fn valid_sealer() -> (PayloadSealer, L2BlockInfo, SystemConfig) {
        let block = BaseBlock {
            header: alloy_consensus::Header { number: 1, ..Default::default() },
            body: alloy_consensus::BlockBody {
                transactions: vec![BaseTxEnvelope::Deposit(Sealed::new(TxDeposit {
                    input: L1BlockInfoBedrock::default().encode_calldata(),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        };
        let (payload, _) = BaseExecutionPayload::from_block_slow(&block);
        let config = to_system_config_from_payload(&payload, &RollupConfig::default()).unwrap();
        let head = L2BlockInfo {
            block_info: BlockInfo {
                hash: payload.block_hash(),
                number: payload.block_number(),
                ..Default::default()
            },
            ..Default::default()
        };
        let envelope = BaseExecutionPayloadEnvelope {
            execution_payload: payload,
            parent_beacon_block_root: None,
        };
        (PayloadSealer::new(envelope), head, config)
    }

    #[tokio::test]
    async fn acknowledged_payload_seeds_only_an_exact_decodable_parent() {
        let (sealer, head, config) = valid_sealer();
        let mut actor = test_actor();
        actor.sealer = Some(sealer);
        let mut pipeline = BuildPipelineState::default();
        let mut shadow = None;
        let mut reconciliation_ticker = tokio::time::interval(Duration::from_secs(1));
        let mut build_ticker = ScheduledTicker::new(Duration::from_secs(2));

        actor
            .handle_seal_step_result(
                &mut pipeline,
                &mut shadow,
                &mut reconciliation_ticker,
                &mut build_ticker,
                Ok(SealStepOutcome::Inserted(head)),
            )
            .await
            .unwrap();
        assert_eq!(actor.builder.attributes_builder.parent_system_configs, vec![(head, config)]);
        let inserted = actor.builder.attributes_builder.inserted_transactions.clone();
        assert_eq!(inserted.len(), 1);
        assert_eq!(inserted[0].len(), 1);

        let (sealer, mut mismatched_head, _) = valid_sealer();
        mismatched_head.block_info.hash = B256::left_padding_from(&[1]);
        actor.sealer = Some(sealer);
        actor
            .handle_seal_step_result(
                &mut pipeline,
                &mut shadow,
                &mut reconciliation_ticker,
                &mut build_ticker,
                Ok(SealStepOutcome::Inserted(mismatched_head)),
            )
            .await
            .unwrap();
        assert_eq!(actor.builder.attributes_builder.parent_system_configs.len(), 1);
        assert_eq!(actor.builder.attributes_builder.inserted_transactions, inserted);

        let (mut sealer, head, _) = valid_sealer();
        sealer.envelope.execution_payload.transactions_mut().clear();
        actor.sealer = Some(sealer);
        actor
            .handle_seal_step_result(
                &mut pipeline,
                &mut shadow,
                &mut reconciliation_ticker,
                &mut build_ticker,
                Ok(SealStepOutcome::Inserted(head)),
            )
            .await
            .unwrap();
        assert_eq!(actor.builder.attributes_builder.parent_system_configs.len(), 1);
    }
}
