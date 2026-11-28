//! The derivation actor: base-consensus's `DerivationActor`, its state machine and its
//! `L2Finalizer` (crates/consensus/service/src/actors/derivation), without channels. Requests
//! come in as method calls; what base-consensus sends to the engine actor collects in
//! [`DerivationActor::out`] for the node loop to apply in order.

use std::{collections::BTreeMap, sync::Mutex};

use alloy_primitives::B256;
use base_consensus_derive::{
    ActivationSignal, PipelineError, PipelineErrorKind, PipelineResult, ResetError, ResetSignal,
    Signal, StepResult,
};
use base_protocol::{AttributesWithParent, BlockInfo, L2BlockInfo};

use crate::{RpcBlock, SafeDb};

/// The derivation pipeline, driven synchronously.
pub trait Pipeline {
    /// Steps the pipeline once on top of `cursor`, the confirmed safe head.
    fn step(&mut self, cursor: L2BlockInfo) -> StepResult;
    /// Takes the next prepared attributes.
    fn next(&mut self) -> Option<AttributesWithParent>;
    /// Signals the pipeline (reset, activation, flush).
    fn signal(&mut self, signal: Signal) -> PipelineResult<()>;
    /// The pipeline's L1 origin.
    fn origin(&self) -> Option<BlockInfo>;
    /// Offers an L2 block the engine already read, so the pipeline need not read it again.
    fn seed_l2_block(&self, _block: &RpcBlock) {}
}

/// The derivation state machine's states.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DerivationState {
    /// Waiting for the engine to finish EL sync.
    AwaitingElSyncCompletion,
    /// Waiting for a new L1 head.
    AwaitingL1Data,
    /// Waiting for the engine to confirm the last attributes.
    AwaitingSafeHeadConfirmation,
    /// Waiting for a reset signal.
    AwaitingSignal,
    /// A signal arrived; waiting for an update to resume.
    AwaitingUpdateAfterSignal,
    /// Deriving.
    Deriving,
}

/// The state machine's inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DerivationUpdate {
    /// EL sync completed at this safe head.
    ElSyncCompleted(L2BlockInfo),
    /// A new L1 head.
    L1DataReceived,
    /// The pipeline needs more L1 data.
    MoreDataNeeded,
    /// Attributes were derived.
    NewAttributesDerived,
    /// The engine confirmed this safe head.
    NewAttributesConfirmed(L2BlockInfo),
    /// The pipeline asked for a reset.
    SignalNeeded,
    /// A signal was processed.
    SignalProcessed,
}

impl DerivationState {
    /// base-consensus's transition function; `None` is an invalid transition.
    pub fn transition(self, update: &DerivationUpdate) -> Option<Self> {
        use DerivationState as S;
        use DerivationUpdate as U;
        Some(match (self, update) {
            (S::AwaitingElSyncCompletion, U::ElSyncCompleted(_)) => S::Deriving,
            (
                S::AwaitingElSyncCompletion,
                U::NewAttributesConfirmed(_) | U::SignalProcessed | U::L1DataReceived,
            ) => S::AwaitingElSyncCompletion,
            (S::AwaitingL1Data, U::L1DataReceived) => S::Deriving,
            (S::AwaitingL1Data, U::SignalProcessed) => S::AwaitingUpdateAfterSignal,
            (S::AwaitingSafeHeadConfirmation, U::NewAttributesConfirmed(_)) => S::Deriving,
            (S::AwaitingSafeHeadConfirmation, U::SignalProcessed) => S::AwaitingUpdateAfterSignal,
            (S::AwaitingSafeHeadConfirmation, U::L1DataReceived) => S::AwaitingSafeHeadConfirmation,
            (S::AwaitingSignal, U::SignalProcessed) => S::AwaitingUpdateAfterSignal,
            (S::AwaitingSignal, U::L1DataReceived | U::MoreDataNeeded) => S::AwaitingSignal,
            (S::AwaitingUpdateAfterSignal, U::L1DataReceived | U::NewAttributesConfirmed(_)) => {
                S::Deriving
            }
            (S::AwaitingUpdateAfterSignal, U::SignalProcessed) => S::AwaitingUpdateAfterSignal,
            (S::Deriving, U::NewAttributesDerived) => S::AwaitingSafeHeadConfirmation,
            (S::Deriving, U::SignalNeeded) => S::AwaitingSignal,
            (S::Deriving, U::MoreDataNeeded) => S::AwaitingL1Data,
            _ => return None,
        })
    }
}

/// Maps derived L2 blocks to the L1 blocks they came from, and finalizes them once that L1
/// block is finalized (base-consensus's `L2Finalizer`).
#[derive(Debug, Default)]
pub struct L2Finalizer {
    awaiting: BTreeMap<u64, u64>,
    finalized_l1: Option<BlockInfo>,
}

impl L2Finalizer {
    /// Records derived attributes.
    pub fn enqueue(&mut self, attributes: &AttributesWithParent) {
        let l1 = attributes.derived_from.expect("derived attributes carry their L1 block").number;
        let l2 = attributes.block_number();
        self.awaiting.entry(l1).and_modify(|n| *n = (*n).max(l2)).or_insert(l2);
    }

    /// A new finalized L1 block; returns the L2 block to finalize, if any.
    pub fn process_finalized_l1(&mut self, block: BlockInfo) -> Option<u64> {
        if self.finalized_l1.is_some_and(|previous| block.number < previous.number) {
            return None;
        }
        self.finalized_l1 = Some(block);
        self.try_finalize_pending()
    }

    /// Finalizes what the last finalized L1 block covers.
    pub fn try_finalize_pending(&mut self) -> Option<u64> {
        let finalized = self.finalized_l1?;
        let result = *self.awaiting.range(..=finalized.number).next_back()?.1;
        self.awaiting.retain(|&number, _| number > finalized.number);
        Some(result)
    }

    /// Forgets every pending block (on reset).
    pub fn clear(&mut self) {
        self.awaiting.clear();
    }
}

/// What the derivation actor sends to the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DerivationOutput {
    /// Consolidate these attributes.
    Attributes(Box<AttributesWithParent>),
    /// Finalize this L2 block.
    Finalized(u64),
    /// Reset the engine forkchoice (and then signal the pipeline).
    Reset {
        /// Whether an L1 reorg caused it.
        l1_reorg: bool,
    },
}

/// The derivation actor.
#[derive(Debug)]
pub struct DerivationActor<P: Pipeline> {
    /// The pipeline.
    pub pipeline: P,
    /// The state machine's state.
    pub state: DerivationState,
    /// The last safe head the engine confirmed.
    pub confirmed_safe_head: L2BlockInfo,
    /// Pending finalization.
    pub finalizer: L2Finalizer,
    /// The L1 block the last sent attributes came from.
    pub pending_derived_from: Option<BlockInfo>,
    /// The pipeline's last published origin.
    pub origin: Option<BlockInfo>,
    /// Messages for the engine, in order.
    pub out: Vec<DerivationOutput>,
}

impl<P: Pipeline> DerivationActor<P> {
    /// A new actor waiting for EL sync.
    pub const fn new(pipeline: P) -> Self {
        Self {
            pipeline,
            state: DerivationState::AwaitingElSyncCompletion,
            confirmed_safe_head: L2BlockInfo {
                block_info: BlockInfo { hash: B256::ZERO, number: 0, parent_hash: B256::ZERO, timestamp: 0 },
                l1_origin: alloy_eips::BlockNumHash { number: 0, hash: B256::ZERO },
                seq_num: 0,
            },
            finalizer: L2Finalizer { awaiting: BTreeMap::new(), finalized_l1: None },
            pending_derived_from: None,
            origin: None,
            out: Vec::new(),
        }
    }

    fn update(&mut self, update: DerivationUpdate) -> Result<(), String> {
        let next = self
            .state
            .transition(&update)
            .ok_or_else(|| format!("invalid derivation transition from {:?} on {update:?}", self.state))?;
        self.state = next;
        match update {
            DerivationUpdate::NewAttributesConfirmed(head) | DerivationUpdate::ElSyncCompleted(head) => {
                self.confirmed_safe_head = head;
            }
            _ => {}
        }
        Ok(())
    }

    /// A signal from the engine (reset or flush).
    pub fn on_signal(&mut self, signal: Signal, safedb: Option<&Mutex<SafeDb>>) -> Result<(), String> {
        if let Signal::Reset(reset) = signal {
            self.finalizer.clear();
            self.pending_derived_from = None;
            // The safe-head database rewinds to the safe head the pipeline resets to.
            if let Some(db) = safedb
                && let Err(error) = db.lock().expect("safedb lock").reset(reset.l2_safe_head)
            {
                eprintln!("tiger-cl: failed to reset safe head db: {error}");
            }
        }
        match self.pipeline.signal(signal) {
            Ok(()) => self.origin = self.pipeline.origin(),
            Err(error) => eprintln!("tiger-cl: failed to signal derivation pipeline: {error:?}"),
        }
        self.update(DerivationUpdate::SignalProcessed)
    }

    /// A new finalized L1 block.
    pub fn on_finalized_l1(&mut self, block: BlockInfo) {
        if let Some(number) = self.finalizer.process_finalized_l1(block) {
            self.out.push(DerivationOutput::Finalized(number));
        }
    }

    /// A new L1 head.
    pub fn on_l1_head(&mut self) -> Result<(), String> {
        self.update(DerivationUpdate::L1DataReceived)?;
        self.attempt_derivation()
    }

    /// The engine's safe head changed.
    pub fn on_safe_head(&mut self, safe_head: L2BlockInfo, safedb: Option<&Mutex<SafeDb>>) -> Result<(), String> {
        let l1_block = self.pending_derived_from.take().unwrap_or(BlockInfo {
            number: safe_head.l1_origin.number,
            hash: safe_head.l1_origin.hash,
            parent_hash: B256::ZERO,
            timestamp: 0,
        });
        if let Some(db) = safedb
            && let Err(error) = db.lock().expect("safedb lock").update(safe_head, l1_block)
        {
            eprintln!("tiger-cl: failed to record safe head update: {error}");
        }
        self.update(DerivationUpdate::NewAttributesConfirmed(safe_head))?;
        if let Some(number) = self.finalizer.try_finalize_pending() {
            self.out.push(DerivationOutput::Finalized(number));
        }
        self.attempt_derivation()
    }

    /// The engine finished EL sync.
    pub fn on_el_sync_completed(
        &mut self,
        safe_head: L2BlockInfo,
        safedb: Option<&Mutex<SafeDb>>,
    ) -> Result<(), String> {
        if let Some(db) = safedb
            && let Err(error) = db.lock().expect("safedb lock").reset(safe_head)
        {
            eprintln!("tiger-cl: failed to reset safe head db on EL sync completion: {error}");
        }
        self.update(DerivationUpdate::ElSyncCompleted(safe_head))?;
        self.attempt_derivation()
    }

    fn attempt_derivation(&mut self) -> Result<(), String> {
        if self.state != DerivationState::Deriving {
            return Ok(());
        }
        let Some(attributes) = self.produce_next_attributes()? else {
            return self.update(DerivationUpdate::MoreDataNeeded);
        };
        self.update(DerivationUpdate::NewAttributesDerived)?;
        self.finalizer.enqueue(&attributes);
        self.pending_derived_from = attributes.derived_from;
        self.out.push(DerivationOutput::Attributes(Box::new(attributes)));
        Ok(())
    }

    /// Steps until attributes are ready (`Some`) or the pipeline yields (`None`).
    fn produce_next_attributes(&mut self) -> Result<Option<AttributesWithParent>, String> {
        loop {
            match self.pipeline.step(self.confirmed_safe_head) {
                StepResult::PreparedAttributes => {}
                StepResult::AdvancedOrigin => {
                    let origin = self.pipeline.origin().ok_or("pipeline advanced to no origin")?;
                    self.origin = Some(origin);
                }
                StepResult::OriginAdvanceErr(error) | StepResult::StepFailed(error) => match error {
                    PipelineErrorKind::Temporary(PipelineError::NotEnoughData) => continue,
                    PipelineErrorKind::Temporary(_) => return Ok(None),
                    PipelineErrorKind::Reset(ResetError::HoloceneActivation) => {
                        self.pipeline
                            .signal(ActivationSignal { l2_safe_head: self.confirmed_safe_head }.signal())
                            .map_err(|error| format!("activation signal failed: {error:?}"))?;
                    }
                    PipelineErrorKind::Reset(error) => {
                        let l1_reorg = matches!(error, ResetError::ReorgDetected(..));
                        self.out.push(DerivationOutput::Reset { l1_reorg });
                        self.update(DerivationUpdate::SignalNeeded)?;
                        return Ok(None);
                    }
                    PipelineErrorKind::Critical(error) => {
                        return Err(format!("critical derivation error: {error}"));
                    }
                },
            }
            if let Some(attributes) = self.pipeline.next() {
                return Ok(Some(attributes));
            }
        }
    }

    /// A reset signal for the pipeline at `safe_head`.
    pub const fn reset_signal(safe_head: L2BlockInfo) -> Signal {
        ResetSignal { l2_safe_head: safe_head }.signal()
    }
}
