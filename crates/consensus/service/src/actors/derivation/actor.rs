//! [`NodeActor`] implementation for the derivation sub-routine.

use std::sync::Arc;

use alloy_consensus::crypto::RecoveryError;
use alloy_primitives::{B256, Bytes};
use async_trait::async_trait;
use base_common_genesis::BaseFeature;
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_consensus_derive::{
    ActivationSignal, Pipeline, PipelineError, PipelineErrorKind, ResetError, ResetSignal, Signal,
    SignalReceiver, StepResult,
};
use base_consensus_safedb::SafeHeadListener;
use base_protocol::{AttributesWithParent, BlockInfo};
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
    /// The L1 inclusion block for the most recently sent (unconfirmed) payload attributes.
    ///
    /// Set in [`attempt_derivation`] when attributes are dispatched to the engine; consumed in
    /// [`ProcessEngineSafeHeadUpdateRequest`] to key the `SafeDB` entry by inclusion block rather
    /// than epoch origin. `None` until the first derivation step, or after the value is consumed.
    ///
    /// [`attempt_derivation`]: Self::attempt_derivation
    /// [`ProcessEngineSafeHeadUpdateRequest`]: DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest
    pending_derived_from: Option<BlockInfo>,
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

    /// Handles a [`Signal`] received over the derivation signal receiver channel.
    async fn signal(&mut self, signal: Signal) {
        if let Signal::Reset(ResetSignal { l2_safe_head: _reset_safe_head }) = signal {
            Metrics::derivation_l1_origin().absolute(_reset_safe_head.l1_origin.number);
            // Clear the finalization queue on reset.
            self.finalizer.clear();
            // Discard any in-flight derived_from so that a stale pre-reset L1 inclusion
            // block is never recorded for a post-reset safe head confirmation.
            self.pending_derived_from = None;

            // Reset the SafeDB on pipeline reset.
            //
            // On the very first reset (before any block is confirmed),
            // `last_confirmed_safe_head()` returns `L2BlockInfo::default()` (genesis / all
            // zeros), which causes the DB to wipe all entries and re-anchor at L1=0. This
            // is the correct full-truncation behaviour for a genesis reset.
            //
            // If this fails (disk full, corrupted DB), derivation continues but the DB may
            // be in an inconsistent state — subsequent RPC queries could return stale data.
            if let Err(e) = self
                .safe_head_listener
                .safe_head_reset(self.derivation_state_machine.last_confirmed_safe_head())
                .await
            {
                error!(target: "derivation", error = %e, "failed to reset safe head db — DB may be inconsistent");
            }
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
                debug!(target: "derivation", safe_head = ?*safe_head, "Received safe head from engine.");

                // Key the SafeDB entry by the L1 inclusion block (the L1 block whose data
                // contained the batch), not the L2 block's epoch origin. This gives finer
                // granularity: each batch's outcome is tracked at the L1 block where it landed.
                //
                // `pending_derived_from` is set in `attempt_derivation` just before the attrs
                // are sent to the engine. It is `None` only for EL-sync safe heads that were
                // not produced by local derivation; in that case fall back to epoch origin.
                let l1_block = self.pending_derived_from.take().unwrap_or(BlockInfo {
                    number: safe_head.l1_origin.number,
                    hash: safe_head.l1_origin.hash,
                    parent_hash: B256::ZERO,
                    timestamp: 0,
                });
                if let Err(e) =
                    self.safe_head_listener.safe_head_updated(*safe_head, l1_block).await
                {
                    error!(target: "derivation", error = %e, "failed to record safe head update");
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

                // Reset SafeDB when EL sync completes — the safe head may have advanced
                // without derivation, making prior SafeDB entries inaccurate.
                //
                // Note: this only deletes entries at or after reset_safe_head.l1_origin and
                // re-anchors there. Entries written by prior derivation runs at L1 blocks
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

        let payload_attributes = loop {
            // Advance the pipeline as much as possible, new data may be available or there still
            // may be payloads in the attributes queue.
            let attributes = match self.produce_next_attributes().await {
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
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    use alloy_consensus::transaction::SignerRecoverable;
    use alloy_eips::{Decodable2718, Encodable2718};
    use alloy_primitives::{Address, Bytes, U256};
    use async_trait::async_trait;
    use base_common_consensus::{BaseTxEnvelope, Call, TxBase, TxBaseSigned, TxDeposit};
    use base_common_genesis::{BaseUpgrade, RollupConfig, SystemConfig};
    use base_common_rpc_types_engine::BasePayloadAttributes;
    use base_consensus_derive::{OriginProvider, PipelineResult};
    use base_protocol::L2BlockInfo;
    use rstest::rstest;
    use tokio::sync::{mpsc, watch};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        actors::derivation::engine_client::MockDerivationEngineClient, test_utils::FakeSafeDB,
    };

    /// Hand-rolled because a `mockall` mock of `Pipeline` fails `clippy::result_large_err`, and
    /// the pipeline must hand out scripted attributes through its `Iterator` supertrait.
    #[derive(Debug)]
    struct ScriptedPipeline {
        config: RollupConfig,
        attributes: VecDeque<AttributesWithParent>,
        signals: Vec<Signal>,
    }

    impl Iterator for ScriptedPipeline {
        type Item = AttributesWithParent;

        fn next(&mut self) -> Option<Self::Item> {
            self.attributes.pop_front()
        }
    }

    impl OriginProvider for ScriptedPipeline {
        fn origin(&self) -> Option<BlockInfo> {
            Some(BlockInfo::default())
        }
    }

    #[async_trait]
    impl Pipeline for ScriptedPipeline {
        fn peek(&self) -> Option<&AttributesWithParent> {
            self.attributes.front()
        }

        async fn step(&mut self, _cursor: L2BlockInfo) -> StepResult {
            if self.attributes.is_empty() {
                StepResult::StepFailed(PipelineError::Eof.temp())
            } else {
                StepResult::PreparedAttributes
            }
        }

        fn rollup_config(&self) -> &RollupConfig {
            &self.config
        }

        async fn system_config_by_l2_hash(
            &mut self,
            _hash: B256,
        ) -> Result<SystemConfig, PipelineErrorKind> {
            Ok(SystemConfig::default())
        }
    }

    #[async_trait]
    impl SignalReceiver for ScriptedPipeline {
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
        let mut config = RollupConfig::default();
        if holocene {
            config.upgrades.set_activation_timestamp(BaseUpgrade::Holocene, 0);
        }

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
            ScriptedPipeline { config, attributes: scripted.into(), signals: Vec::new() },
            Arc::new(FakeSafeDB::new()),
            watch::channel(None).0,
        );
        actor
            .handle_derivation_actor_request(
                DerivationActorRequest::ProcessEngineSyncCompletionRequest(Box::default()),
            )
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
}
