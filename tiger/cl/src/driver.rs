//! The CL's core loop: base-consensus's engine processor (validator mode) and derivation actor,
//! run on one thread. Where base-consensus passes messages between the two actors over
//! channels, the driver keeps the derivation actor's inbox as a queue and applies both sides in
//! the order those channels deliver them.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;
use base_consensus_derive::Signal;
use base_common_consensus::BaseTxEnvelope;
use base_protocol::{BaseTimeUpdateTx, BlockInfo, L2BlockInfo};

use crate::{
    DerivationActor, DerivationOutput, EngineDriver, L1Blocks, Pipeline, SafeDb, Severity, SyncState,
    SyncUpdate, Task, TaskError,
    l2::{self, L2BlockId},
};

/// An input to the driver.
#[derive(Debug, Clone)]
pub enum Event {
    /// A new L1 head, and the block derivation may use (the head minus the verifier
    /// confirmations).
    L1Head {
        /// The L1 head.
        head: BlockInfo,
        /// The derivation head.
        derivation: BlockInfo,
    },
    /// A new L1 safe block.
    L1Safe(BlockInfo),
    /// A new L1 finalized block.
    L1Finalized(BlockInfo),
    /// A validated unsafe payload from gossip.
    UnsafePayload(Box<BaseExecutionPayloadEnvelope>),
    /// An unsafe payload posted to `admin_postUnsafePayload`, which skips gossip validation.
    AdminUnsafePayload(Box<BaseExecutionPayloadEnvelope>),
}

/// A message from the engine to the derivation actor.
#[derive(Debug, Clone)]
enum ToDerivation {
    Signal(Signal),
    SafeHead(L2BlockInfo),
    ElSyncCompleted(L2BlockInfo),
}

/// What the RPC reports: the forkchoice, the L1 heads and the derivation origin.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Heads {
    /// The engine's forkchoice labels.
    pub sync: SyncState,
    /// The latest L1 head the watcher saw.
    pub l1_head: Option<BlockInfo>,
    /// The latest L1 safe block.
    pub l1_safe: Option<BlockInfo>,
    /// The latest L1 finalized block.
    pub l1_finalized: Option<BlockInfo>,
    /// The derivation pipeline's origin.
    pub derivation_origin: Option<BlockInfo>,
    /// Whether EL sync finished.
    pub el_sync_finished: bool,
    /// Queued engine tasks.
    pub engine_queue: usize,
}

/// The engine processor and derivation actor.
pub struct Driver<P: Pipeline> {
    /// The engine task queue.
    pub engine: EngineDriver,
    /// The derivation actor.
    pub derivation: DerivationActor<P>,
    /// L1 reads for forkchoice resets.
    pub l1: Arc<dyn L1Blocks + Send + Sync>,
    /// The safe-head database, when enabled; the RPC reads it too.
    pub safedb: Option<Arc<Mutex<SafeDb>>>,
    /// The heads.
    pub heads: Heads,
    /// The heads as last published, for the RPC.
    pub published: Arc<Mutex<Heads>>,
    /// Resets signaled to the pipeline since this was last cleared (for the diff adapter).
    pub resets: Vec<L2BlockInfo>,
    inbox: VecDeque<ToDerivation>,
    el_sync_complete: bool,
    last_safe_head_sent: L2BlockInfo,
}

impl<P: Pipeline> std::fmt::Debug for Driver<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Driver").field("heads", &self.heads).finish_non_exhaustive()
    }
}

impl<P: Pipeline> Driver<P> {
    /// A driver that has not bootstrapped yet.
    pub fn new(
        engine: EngineDriver,
        pipeline: P,
        l1: Arc<dyn L1Blocks + Send + Sync>,
        safedb: Option<Arc<Mutex<SafeDb>>>,
    ) -> Self {
        Self {
            engine,
            derivation: DerivationActor::new(pipeline),
            l1,
            safedb,
            heads: Heads::default(),
            published: Arc::new(Mutex::new(Heads::default())),
            resets: Vec::new(),
            inbox: VecDeque::new(),
            el_sync_complete: false,
            last_safe_head_sent: L2BlockInfo::default(),
        }
    }

    /// The validator bootstrap: seeds the unsafe head with the EL's latest block, without a
    /// forkchoice update. Derivation starts once a forkchoice update returns `VALID`.
    pub fn bootstrap(&mut self) {
        match l2::block(&*self.engine.engine, L2BlockId::Latest) {
            Ok(Some(block)) => match l2::block_info(&self.engine.rollup, &block) {
                Ok(head) => {
                    self.engine.state.sync =
                        self.engine.state.sync.updated(SyncUpdate { unsafe_head: Some(head), ..Default::default() });
                }
                Err(error) => eprintln!("tiger-cl: bootstrap: latest block info: {error}"),
            },
            Ok(None) => {}
            Err(error) => eprintln!("tiger-cl: bootstrap: failed to query the EL head: {error}"),
        }
        self.publish();
    }

    /// Applies one input; [`Self::settle`] then runs everything it caused.
    pub fn handle(&mut self, event: Event) -> Result<(), String> {
        match event {
            Event::L1Head { head, derivation: _ } => {
                self.heads.l1_head = Some(head);
                self.derivation.on_l1_head()?;
            }
            Event::L1Safe(block) => self.heads.l1_safe = Some(block),
            Event::L1Finalized(block) => {
                self.heads.l1_finalized = Some(block);
                self.derivation.on_finalized_l1(block);
            }
            Event::UnsafePayload(envelope) => {
                let payload = &envelope.execution_payload;
                self.engine.rollup.log_upgrade_activation(
                    payload.block_number(),
                    payload.timestamp(),
                    self.engine.rollup.l2_block_timestamp(payload.block_number().saturating_sub(1)),
                );
                self.engine.enqueue(Task::InsertUnsafe(envelope));
            }
            Event::AdminUnsafePayload(envelope) => {
                // The BaseTime schedule is checked at ingress, as gossip validation checks it; a
                // payload that does not convert into a block is left to the insert task.
                if let Ok(block) = envelope.execution_payload.clone().try_into_block::<BaseTxEnvelope>()
                    && let Err(error) = BaseTimeUpdateTx::validate_block_timestamp(
                        &self.engine.rollup,
                        &block.body.transactions,
                        block.header.number,
                        block.header.timestamp,
                    )
                {
                    eprintln!(
                        "tiger-cl: dropped admin payload: number={} error={:?}",
                        block.header.number,
                        error.to_string()
                    );
                    return Ok(());
                }
                return self.handle(Event::UnsafePayload(envelope));
            }
        }
        Ok(())
    }

    /// Runs the engine and derivation until neither has anything left to do. An error is fatal,
    /// as it stops base-consensus.
    pub fn settle(&mut self) -> Result<(), String> {
        while self.step()? {}
        Ok(())
    }

    /// Drains the engine, applies the derivation actor's messages, and delivers one message to
    /// the derivation actor. Returns whether more work is pending, so a caller can take new
    /// inputs between steps.
    pub fn step(&mut self) -> Result<bool, String> {
        self.drain_engine()?;
        let applied = self.apply_derivation_outputs()?;
        let Some(message) = self.inbox.pop_front() else {
            // Tasks just enqueued from derivation outputs still need a drain. A deferred task
            // stays queued until the next input, as in base-consensus.
            self.publish();
            return Ok(applied);
        };
        match message {
            ToDerivation::Signal(signal) => self.derivation.on_signal(signal, self.safedb.as_deref())?,
            ToDerivation::SafeHead(head) => self.derivation.on_safe_head(head, self.safedb.as_deref())?,
            ToDerivation::ElSyncCompleted(head) => {
                self.derivation.on_el_sync_completed(head, self.safedb.as_deref())?;
            }
        }
        self.publish();
        Ok(true)
    }

    fn publish(&mut self) {
        self.heads.sync = self.engine.state.sync;
        self.heads.el_sync_finished = self.engine.state.el_sync_finished;
        self.heads.derivation_origin = self.derivation.origin;
        self.heads.engine_queue = self.engine.queue_len();
        *self.published.lock().expect("heads lock") = self.heads;
    }

    /// What the derivation actor sent, applied as the engine actor receives it. Returns whether
    /// there was any output.
    fn apply_derivation_outputs(&mut self) -> Result<bool, String> {
        let outputs = std::mem::take(&mut self.derivation.out);
        let applied = !outputs.is_empty();
        for output in outputs {
            match output {
                DerivationOutput::Attributes(attributes) => self.engine.enqueue(Task::Consolidate(attributes)),
                DerivationOutput::Finalized(number) => self.engine.enqueue(Task::Finalize(number)),
                DerivationOutput::Reset { .. } => {
                    // The derivation actor waits for the result; an error stops it.
                    if !self.engine.state.el_sync_finished {
                        return Err("engine reset deferred: EL sync not complete".into());
                    }
                    self.reset()?;
                }
            }
        }
        Ok(applied)
    }

    /// The engine processor's `drain`: runs the queue, handles a failure by severity, reports a
    /// new safe head, and finishes EL sync.
    fn drain_engine(&mut self) -> Result<(), String> {
        let result = self.engine.drain();
        for block in std::mem::take(&mut self.engine.consolidated) {
            self.derivation.pipeline.seed_l2_block(&block);
        }
        if let Err(error) = result {
            self.handle_task_error(error)?;
        }
        self.send_safe_head_if_updated();
        if !self.el_sync_complete && self.engine.state.el_sync_finished {
            self.el_sync_complete = true;
            if self.engine.state.sync.finalized_head == L2BlockInfo::default() {
                self.reset()?;
            }
            self.inbox.push_back(ToDerivation::ElSyncCompleted(self.engine.state.sync.safe_head));
        }
        Ok(())
    }

    fn handle_task_error(&mut self, error: TaskError) -> Result<(), String> {
        match error.severity {
            Severity::Critical => Err(format!("critical engine task error: {}", error.message)),
            Severity::Reset => {
                eprintln!("tiger-cl: engine reset: {}", error.message);
                self.reset()
            }
            Severity::Flush => {
                eprintln!("tiger-cl: invalid payload, flushing the derivation pipeline: {}", error.message);
                self.inbox.push_back(ToDerivation::Signal(Signal::FlushChannel));
                Ok(())
            }
            Severity::Temporary | Severity::Deferred | Severity::Drop => Ok(()),
        }
    }

    /// Resets the engine forkchoice and signals the pipeline (`reset` +
    /// `notify_derivation_of_reset`).
    fn reset(&mut self) -> Result<(), String> {
        let safe_head = self.engine.reset(&*self.l1).map_err(|error| format!("engine reset failed: {error}"))?;
        eprintln!(
            "tiger-cl: reset to safe {} unsafe {} finalized {}",
            safe_head.block_info.number,
            self.engine.state.sync.unsafe_head.block_info.number,
            self.engine.state.sync.finalized_head.block_info.number
        );
        self.resets.push(safe_head);
        self.inbox.push_back(ToDerivation::Signal(DerivationActor::<P>::reset_signal(safe_head)));
        self.send_safe_head_if_updated();
        Ok(())
    }

    fn send_safe_head_if_updated(&mut self) {
        let safe_head = self.engine.state.sync.safe_head;
        if safe_head != self.last_safe_head_sent {
            self.inbox.push_back(ToDerivation::SafeHead(safe_head));
            self.last_safe_head_sent = safe_head;
        }
    }
}
