//! The engine driver: base-consensus's engine task queue (crates/consensus/engine) over the
//! in-process execution layer.
//!
//! Tasks are the ones a follower runs (insert, consolidate, finalize), drained in priority order
//! (insert, then consolidate, then finalize; FIFO within a kind), with base-consensus's error
//! severities: temporary errors retry in place, deferred ones wait for the next drain, reset
//! errors reset the forkchoice and the pipeline, flush errors flush the pipeline's channel,
//! critical errors stop the node.

use std::{cmp::Reverse, collections::BinaryHeap, sync::Arc, time::Duration};

use alloy_eips::eip7685::EMPTY_REQUESTS_HASH;
use alloy_primitives::{B256, Bytes};
use alloy_rpc_types_engine::{
    CancunPayloadFields, ExecutionPayload, ExecutionPayloadEnvelopeV2, ExecutionPayloadInputV2,
    ForkchoiceState, ForkchoiceUpdated, PayloadId, PayloadStatus, PayloadStatusEnum,
    PraguePayloadFields,
};
use base_common_consensus::BaseBlock;
use base_common_genesis::{BaseFeature, RollupConfig};
use base_common_rpc_types_engine::{
    BaseExecutionPayload, BaseExecutionPayloadEnvelope, BaseExecutionPayloadEnvelopeV3,
    BaseExecutionPayloadEnvelopeV4, BaseExecutionPayloadEnvelopeV5, BaseExecutionPayloadSidecar,
};
use base_protocol::{AttributesWithParent, BaseTimeUpdateTx, BlockInfo, L2BlockInfo};
use serde_json::{Value, json};

use crate::{
    Engine, EngineError, attributes_match,
    l2::{self, L2BlockId, RpcBlock},
};

/// `INVALID_FORK_CHOICE_STATE_ERROR` (-38002).
pub const INVALID_FORKCHOICE_STATE: i64 = -38002;

/// How far back a reset may walk the unsafe chain, in sequencing windows (base-consensus's
/// `MAX_REORG_SEQ_WINDOWS`).
pub const MAX_REORG_SEQ_WINDOWS: u64 = 5;

/// The pause before a temporary error is retried in place. base-consensus yields to its runtime;
/// a short sleep keeps a persistent error from spinning a core.
pub const TEMPORARY_RETRY_PAUSE: Duration = Duration::from_millis(1);

/// The four forkchoice labels the CL tracks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncState {
    /// The unsafe (latest) head.
    pub unsafe_head: L2BlockInfo,
    /// The local safe head.
    pub local_safe_head: L2BlockInfo,
    /// The safe head.
    pub safe_head: L2BlockInfo,
    /// The finalized head.
    pub finalized_head: L2BlockInfo,
}

/// A partial update of [`SyncState`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncUpdate {
    /// The new unsafe head.
    pub unsafe_head: Option<L2BlockInfo>,
    /// The new local safe head.
    pub local_safe_head: Option<L2BlockInfo>,
    /// The new safe head.
    pub safe_head: Option<L2BlockInfo>,
    /// The new finalized head.
    pub finalized_head: Option<L2BlockInfo>,
}

impl SyncState {
    /// The state with `update` applied.
    pub fn updated(self, update: SyncUpdate) -> Self {
        Self {
            unsafe_head: update.unsafe_head.unwrap_or(self.unsafe_head),
            local_safe_head: update.local_safe_head.unwrap_or(self.local_safe_head),
            safe_head: update.safe_head.unwrap_or(self.safe_head),
            finalized_head: update.finalized_head.unwrap_or(self.finalized_head),
        }
    }

    /// The forkchoice the EL is told about.
    pub const fn forkchoice(&self) -> ForkchoiceState {
        ForkchoiceState {
            head_block_hash: self.unsafe_head.block_info.hash,
            safe_block_hash: self.safe_head.block_info.hash,
            finalized_block_hash: self.finalized_head.block_info.hash,
        }
    }
}

/// The engine's view of the EL.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EngineState {
    /// The forkchoice labels.
    pub sync: SyncState,
    /// Whether a forkchoice update has returned `VALID` (the EL is not syncing).
    pub el_sync_finished: bool,
}

/// What base-consensus does with a failed task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Retry in place.
    Temporary,
    /// Keep the task and retry on the next drain.
    Deferred,
    /// Stop the node.
    Critical,
    /// Reset the engine forkchoice and the pipeline.
    Reset,
    /// Drop the task and flush the pipeline's current channel.
    Flush,
    /// Drop the task and leave every head and actor as it is.
    Drop,
}

/// A failed task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskError {
    /// What to do about it.
    pub severity: Severity,
    /// What went wrong.
    pub message: String,
}

impl TaskError {
    fn new(severity: Severity, message: impl Into<String>) -> Self {
        Self { severity, message: message.into() }
    }
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.severity, self.message)
    }
}

/// Whether an inserted payload becomes safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Safety {
    /// An unsafe payload (gossip or admin).
    Unsafe,
    /// A payload built from derived attributes.
    Safe,
}

/// A queued task.
#[derive(Debug, Clone)]
pub enum Task {
    /// Insert an externally received unsafe payload. Invalid payloads are dropped.
    InsertUnsafe(Box<BaseExecutionPayloadEnvelope>),
    /// Consolidate derived attributes with the unsafe chain, or build them.
    Consolidate(Box<AttributesWithParent>),
    /// Finalize the safe block at this number.
    Finalize(u64),
}

impl Task {
    const fn priority(&self) -> u8 {
        match self {
            Self::InsertUnsafe(_) => 3,
            Self::Consolidate(_) => 2,
            Self::Finalize(_) => 1,
        }
    }
}

#[derive(Debug)]
struct Queued {
    priority: u8,
    sequence: Reverse<u64>,
    task: Task,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        (self.priority, self.sequence) == (other.priority, other.sequence)
    }
}

impl Eq for Queued {}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.priority, self.sequence).cmp(&(other.priority, other.sequence))
    }
}

/// An L1 block label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L1Label {
    /// The head.
    Latest,
    /// The safe block.
    Safe,
    /// The finalized block.
    Finalized,
}

/// The L1 reads the driver and the L1 watcher make (forkchoice resets, head polling, system
/// config logs).
pub trait L1Blocks {
    /// The canonical L1 block at `number`, or `None` beyond the L1 head.
    fn block_by_number(&self, number: u64) -> Result<Option<BlockInfo>, String>;
    /// The block with this label, `None` when the node has none (no finalized block yet).
    fn block_by_label(&self, label: L1Label) -> Result<Option<BlockInfo>, String>;
    /// The logs emitted by `address` in the block with hash `block_hash`.
    fn logs(&self, address: alloy_primitives::Address, block_hash: B256)
    -> Result<Vec<alloy_primitives::Log>, String>;
}

/// The engine task queue and state.
pub struct EngineDriver {
    /// The rollup config.
    pub rollup: Arc<RollupConfig>,
    /// The execution layer.
    pub engine: Arc<dyn Engine>,
    /// The engine state.
    pub state: EngineState,
    /// Blocks consolidation found matching and made safe, for the caller to seed derivation's
    /// system config cache with; the caller drains it.
    pub consolidated: Vec<RpcBlock>,
    tasks: BinaryHeap<Queued>,
    next_sequence: u64,
}

impl std::fmt::Debug for EngineDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineDriver")
            .field("state", &self.state)
            .field("tasks", &self.tasks.len())
            .finish_non_exhaustive()
    }
}

fn engine_error(error: &EngineError) -> String {
    format!("{} ({})", error.message, error.code)
}

impl EngineDriver {
    /// A driver with an empty queue.
    pub fn new(rollup: Arc<RollupConfig>, engine: Arc<dyn Engine>) -> Self {
        Self { rollup, engine, state: EngineState::default(), consolidated: Vec::new(), tasks: BinaryHeap::new(), next_sequence: 0 }
    }

    /// Queues a task.
    pub fn enqueue(&mut self, task: Task) {
        let sequence = Reverse(self.next_sequence);
        self.next_sequence = self.next_sequence.checked_add(1).expect("task sequence overflow");
        self.tasks.push(Queued { priority: task.priority(), sequence, task });
    }

    /// The number of queued tasks.
    pub fn queue_len(&self) -> usize {
        self.tasks.len()
    }

    /// Drops every queued task.
    pub fn clear(&mut self) {
        self.tasks.clear();
        self.next_sequence = 0;
    }

    /// Runs queued tasks in priority order until the queue is empty or a task fails. A failed
    /// task stays queued (to be retried) unless it failed with a flush error. A task that fails
    /// with a drop error is logged and removed, and draining continues.
    pub fn drain(&mut self) -> Result<(), TaskError> {
        while let Some(queued) = self.tasks.peek() {
            let task = queued.task.clone();
            let outcome = loop {
                match self.execute(&task) {
                    Ok(()) => break Ok(()),
                    Err(error) if error.severity == Severity::Temporary => {
                        std::thread::sleep(TEMPORARY_RETRY_PAUSE);
                    }
                    Err(error) if error.severity == Severity::Flush => break Err(error),
                    Err(error) if error.severity == Severity::Drop => {
                        eprintln!("tiger-cl: dropped engine task: {}", error.message);
                        break Ok(());
                    }
                    Err(error) => return Err(error),
                }
            };
            self.tasks.pop();
            outcome?;
        }
        Ok(())
    }

    fn execute(&mut self, task: &Task) -> Result<(), TaskError> {
        match task {
            Task::InsertUnsafe(envelope) => match self.insert(envelope, Safety::Unsafe) {
                // Externally received payloads the EL rejects are dropped.
                Err(InsertError::Status(PayloadStatusEnum::Invalid { .. })) => Ok(()),
                // So are payloads that do not decode into a block.
                Err(InsertError::Decode(message)) => Err(TaskError::new(
                    Severity::Drop,
                    format!(
                        "kind=unsafe_payload number={} hash={} error={message:?}",
                        envelope.execution_payload.block_number(),
                        envelope.execution_payload.block_hash()
                    ),
                )),
                result => result.map(|_| ()).map_err(InsertError::into_task_error),
            },
            Task::Consolidate(attributes) => self.consolidate_task(attributes),
            Task::Finalize(number) => self.finalize(*number),
        }
    }

    // ---- Engine API calls ----

    fn call(&self, method: &str, params: Value) -> Result<Value, EngineError> {
        self.engine.call(method, &params)
    }

    fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, EngineError> {
        serde_json::from_value(value)
            .map_err(|error| EngineError { code: -32700, message: format!("decode: {error}") })
    }

    fn forkchoice_updated(
        &self,
        method: &str,
        forkchoice: ForkchoiceState,
        attributes: Option<&base_common_rpc_types_engine::BasePayloadAttributes>,
    ) -> Result<ForkchoiceUpdated, EngineError> {
        Self::decode(self.call(method, json!([forkchoice, attributes]))?)
    }

    fn new_payload(
        &self,
        payload: &BaseExecutionPayload,
        parent_beacon_block_root: B256,
    ) -> Result<PayloadStatus, EngineError> {
        let no_hashes: Vec<B256> = Vec::new();
        let value = match payload {
            BaseExecutionPayload::V1(payload) => {
                let input =
                    ExecutionPayloadInputV2 { execution_payload: payload.clone(), withdrawals: None };
                self.call("engine_newPayloadV2", json!([input]))?
            }
            BaseExecutionPayload::V2(payload) => {
                let input = ExecutionPayloadInputV2 {
                    execution_payload: payload.payload_inner.clone(),
                    withdrawals: Some(payload.withdrawals.clone()),
                };
                self.call("engine_newPayloadV2", json!([input]))?
            }
            BaseExecutionPayload::V3(payload) => self
                .call("engine_newPayloadV3", json!([payload, no_hashes, parent_beacon_block_root]))?,
            BaseExecutionPayload::V4(payload) => {
                let no_requests: Vec<Bytes> = Vec::new();
                self.call(
                    "engine_newPayloadV4",
                    json!([payload, no_hashes, parent_beacon_block_root, no_requests]),
                )?
            }
        };
        Self::decode(value)
    }

    fn get_payload(
        &self,
        payload_id: PayloadId,
        attributes: &AttributesWithParent,
    ) -> Result<BaseExecutionPayloadEnvelope, TaskError> {
        let timestamp = attributes.attributes.payload_attributes.timestamp;
        let failed = |error: EngineError| {
            TaskError::new(Severity::Temporary, format!("get payload failed: {}", engine_error(&error)))
        };
        let rollup = &self.rollup;
        let envelope = if rollup.is_feature_active_cascading(BaseFeature::EngineApiV5, timestamp) {
            let payload: BaseExecutionPayloadEnvelopeV5 =
                Self::decode(self.call("engine_getPayloadV5", json!([payload_id])).map_err(failed)?)
                    .map_err(failed)?;
            BaseExecutionPayloadEnvelope {
                parent_beacon_block_root: attributes.attributes.payload_attributes.parent_beacon_block_root,
                execution_payload: BaseExecutionPayload::V4(payload.execution_payload),
            }
        } else if rollup.is_feature_active_cascading(BaseFeature::EngineApiV4, timestamp) {
            let payload: BaseExecutionPayloadEnvelopeV4 =
                Self::decode(self.call("engine_getPayloadV4", json!([payload_id])).map_err(failed)?)
                    .map_err(failed)?;
            BaseExecutionPayloadEnvelope {
                parent_beacon_block_root: Some(payload.parent_beacon_block_root),
                execution_payload: BaseExecutionPayload::V4(payload.execution_payload),
            }
        } else if rollup.is_feature_active_cascading(BaseFeature::EngineApiV3, timestamp) {
            let payload: BaseExecutionPayloadEnvelopeV3 =
                Self::decode(self.call("engine_getPayloadV3", json!([payload_id])).map_err(failed)?)
                    .map_err(failed)?;
            BaseExecutionPayloadEnvelope {
                parent_beacon_block_root: Some(payload.parent_beacon_block_root),
                execution_payload: BaseExecutionPayload::V3(payload.execution_payload),
            }
        } else {
            let payload: ExecutionPayloadEnvelopeV2 =
                Self::decode(self.call("engine_getPayloadV2", json!([payload_id])).map_err(failed)?)
                    .map_err(failed)?;
            let execution_payload = match payload.execution_payload.into_payload() {
                ExecutionPayload::V1(payload) => BaseExecutionPayload::V1(payload),
                ExecutionPayload::V2(payload) => BaseExecutionPayload::V2(payload),
                other => {
                    return Err(TaskError::new(
                        Severity::Temporary,
                        format!("unexpected payload version {other:?}"),
                    ));
                }
            };
            BaseExecutionPayloadEnvelope { parent_beacon_block_root: None, execution_payload }
        };
        Ok(envelope)
    }

    // ---- SynchronizeTask ----

    /// Sends a forkchoice update for `update` and applies it as base-consensus's
    /// `SynchronizeTask` does: all of it when the EL answers `VALID`, only the safe labels that
    /// are not ahead of the unsafe head when it answers `SYNCING` after EL sync finished.
    pub fn synchronize(&mut self, update: SyncUpdate, force: bool) -> Result<(), TaskError> {
        let new_sync = self.state.sync.updated(update);
        if !force && self.state.sync != SyncState::default() && self.state.sync == new_sync {
            return Ok(());
        }
        if new_sync.unsafe_head.block_info.number < new_sync.finalized_head.block_info.number {
            return Err(TaskError::new(
                Severity::Critical,
                format!(
                    "finalized head {} ahead of unsafe head {}",
                    new_sync.finalized_head.block_info.number, new_sync.unsafe_head.block_info.number
                ),
            ));
        }
        let response = self
            .forkchoice_updated("engine_forkchoiceUpdatedV3", new_sync.forkchoice(), None)
            .map_err(|error| {
                if error.code == INVALID_FORKCHOICE_STATE {
                    TaskError::new(Severity::Reset, "invalid forkchoice state")
                } else {
                    TaskError::new(
                        Severity::Temporary,
                        format!("forkchoice update failed: {}", engine_error(&error)),
                    )
                }
            })?;
        let confirmed = match response.payload_status.status {
            PayloadStatusEnum::Valid => {
                self.state.el_sync_finished = true;
                true
            }
            PayloadStatusEnum::Syncing => false,
            status => {
                return Err(TaskError::new(
                    Severity::Reset,
                    format!("unexpected forkchoice status {status:?}"),
                ));
            }
        };
        let applied = if confirmed { update } else { self.safe_only_update(update) };
        self.state.sync = self.state.sync.updated(applied);
        Ok(())
    }

    fn safe_only_update(&self, update: SyncUpdate) -> SyncUpdate {
        if !self.state.el_sync_finished {
            return SyncUpdate::default();
        }
        let current = self.state.sync.unsafe_head.block_info;
        let not_ahead = |head: &L2BlockInfo| {
            head.block_info.number < current.number
                || (head.block_info.number == current.number && head.block_info.hash == current.hash)
        };
        SyncUpdate {
            unsafe_head: None,
            local_safe_head: update.local_safe_head.filter(not_ahead),
            safe_head: update.safe_head.filter(not_ahead),
            finalized_head: update.finalized_head.filter(not_ahead),
        }
    }

    // ---- InsertTask ----

    /// Inserts a payload with `newPayload` and makes it the head (and safe, for derived
    /// payloads), as base-consensus's `InsertTask`.
    pub fn insert(
        &mut self,
        envelope: &BaseExecutionPayloadEnvelope,
        safety: Safety,
    ) -> Result<L2BlockInfo, InsertError> {
        let parent_beacon_block_root = envelope.parent_beacon_block_root.unwrap_or_default();
        let payload = envelope.execution_payload.clone();
        let block: BaseBlock = match payload.clone() {
            payload @ (BaseExecutionPayload::V1(_) | BaseExecutionPayload::V2(_)) => payload.try_into_block(),
            payload @ BaseExecutionPayload::V3(_) => payload.try_into_block_with_sidecar(
                &BaseExecutionPayloadSidecar::v3(CancunPayloadFields::new(parent_beacon_block_root, vec![])),
            ),
            payload @ BaseExecutionPayload::V4(_) => payload.try_into_block_with_sidecar(
                &BaseExecutionPayloadSidecar::v4(
                    CancunPayloadFields::new(parent_beacon_block_root, vec![]),
                    PraguePayloadFields::new(EMPTY_REQUESTS_HASH),
                ),
            ),
        }
        .map_err(|error| InsertError::Decode(format!("payload to block: {error}")))?;
        let new_ref = L2BlockInfo::from_block_and_genesis(&block, &self.rollup.genesis)
            .map_err(|error| InsertError::Decode(format!("block info: {error}")))?;
        if safety == Safety::Unsafe && !self.unsafe_applicable(&new_ref) {
            return Ok(self.state.sync.unsafe_head);
        }
        BaseTimeUpdateTx::validate_block_timestamp(
            &self.rollup,
            &block.body.transactions,
            block.header.number,
            block.header.timestamp,
        )
        .map_err(|error| InsertError::Critical(format!("BaseTime schedule: {error}")))?;
        let status = self
            .new_payload(&payload, parent_beacon_block_root)
            .map_err(|error| InsertError::Failed(engine_error(&error)))?;
        if !matches!(status.status, PayloadStatusEnum::Valid | PayloadStatusEnum::Syncing) {
            return Err(InsertError::Status(status.status));
        }
        let safe = safety == Safety::Safe;
        self.synchronize(
            SyncUpdate {
                unsafe_head: Some(new_ref),
                local_safe_head: safe.then_some(new_ref),
                safe_head: safe.then_some(new_ref),
                finalized_head: None,
            },
            false,
        )
        .map_err(InsertError::Forkchoice)?;
        Ok(new_ref)
    }

    fn unsafe_applicable(&self, new_ref: &L2BlockInfo) -> bool {
        let head = self.state.sync.unsafe_head.block_info;
        let new = new_ref.block_info;
        if new.hash == head.hash || new.number <= head.number {
            return false;
        }
        !(new.number == head.number.saturating_add(1) && new.parent_hash != head.hash)
    }

    // ---- Build and seal ----

    fn build_and_seal(&mut self, attributes: &AttributesWithParent) -> Result<(), TaskError> {
        let payload_id = self.start_build(attributes)?;
        let envelope = self.get_payload(payload_id, attributes)?;
        L2BlockInfo::from_payload_and_genesis(
            envelope.execution_payload.clone(),
            attributes.attributes.payload_attributes.parent_beacon_block_root,
            &self.rollup.genesis,
        )
        .map_err(|error| TaskError::new(Severity::Critical, format!("built block info: {error}")))?;
        match self.insert(&envelope, Safety::Safe) {
            Ok(_) => Ok(()),
            Err(InsertError::Status(status)) if attributes.is_deposits_only() => Err(TaskError::new(
                Severity::Critical,
                format!("deposit-only payload import failed: {status:?}"),
            )),
            Err(InsertError::Status(_))
                if self.rollup.is_feature_active_cascading(
                    BaseFeature::DepositsOnlyOnInvalidPayload,
                    attributes.attributes.payload_attributes.timestamp,
                ) =>
            {
                match self.build_and_seal(&attributes.as_deposits_only()) {
                    Ok(()) => Err(TaskError::new(Severity::Flush, "Holocene invalid payload flush")),
                    Err(_) => Err(TaskError::new(
                        Severity::Critical,
                        "deposit-only payload re-attempt failed",
                    )),
                }
            }
            Err(error) => Err(error.into_task_error()),
        }
    }

    fn start_build(&mut self, attributes: &AttributesWithParent) -> Result<PayloadId, TaskError> {
        let sync = self.state.sync;
        if sync.unsafe_head.block_info.number < sync.finalized_head.block_info.number {
            return Err(TaskError::new(Severity::Critical, "finalized head ahead of unsafe head"));
        }
        let forkchoice =
            sync.updated(SyncUpdate { unsafe_head: Some(attributes.parent), ..Default::default() }).forkchoice();
        let method = if self.rollup.is_feature_active_cascading(
            BaseFeature::EngineApiV3,
            attributes.attributes.payload_attributes.timestamp,
        ) {
            "engine_forkchoiceUpdatedV3"
        } else {
            "engine_forkchoiceUpdatedV2"
        };
        let update = self
            .forkchoice_updated(method, forkchoice, Some(&attributes.attributes))
            .map_err(|error| {
                if error.code == INVALID_FORKCHOICE_STATE {
                    TaskError::new(Severity::Reset, "invalid forkchoice state")
                } else {
                    TaskError::new(
                        Severity::Temporary,
                        format!("attributes insertion failed: {}", engine_error(&error)),
                    )
                }
            })?;
        match update.payload_status.status {
            PayloadStatusEnum::Valid => {}
            PayloadStatusEnum::Invalid { validation_error } => {
                return Err(TaskError::new(Severity::Flush, format!("invalid payload: {validation_error}")));
            }
            PayloadStatusEnum::Syncing => return Err(TaskError::new(Severity::Temporary, "EL syncing")),
            status @ PayloadStatusEnum::Accepted => {
                return Err(TaskError::new(Severity::Temporary, format!("unexpected status {status:?}")));
            }
        }
        update.payload_id.ok_or_else(|| TaskError::new(Severity::Temporary, "missing payload id"))
    }

    // ---- ConsolidateTask ----

    fn consolidate_task(&mut self, attributes: &AttributesWithParent) -> Result<(), TaskError> {
        if self.state.sync.safe_head.block_info.number < self.state.sync.unsafe_head.block_info.number {
            self.consolidate(attributes)
        } else if self.reconcile_existing(attributes)? {
            Ok(())
        } else {
            self.build_and_seal(attributes)
        }
    }

    fn reconcile_existing(&mut self, attributes: &AttributesWithParent) -> Result<bool, TaskError> {
        let block = match l2::block(&*self.engine, L2BlockId::Number(attributes.block_number())) {
            Ok(Some(block)) => block,
            Ok(None) => return Ok(false),
            Err(error) => {
                return Err(TaskError::new(Severity::Temporary, format!("fetch derived block: {error}")));
            }
        };
        if attributes_match::check(&self.rollup, attributes, &block).is_some() {
            return Ok(false);
        }
        let Ok(info) = l2::block_info(&self.rollup, &block) else { return Ok(false) };
        self.synchronize(
            SyncUpdate {
                unsafe_head: Some(info),
                local_safe_head: Some(info),
                safe_head: Some(info),
                finalized_head: None,
            },
            false,
        )?;
        let sync = self.state.sync;
        if sync.unsafe_head != info || sync.local_safe_head != info || sync.safe_head != info {
            return Err(TaskError::new(Severity::Deferred, "forkchoice update did not apply"));
        }
        self.consolidated.push(block);
        Ok(true)
    }

    fn consolidate(&mut self, attributes: &AttributesWithParent) -> Result<(), TaskError> {
        let number = attributes.block_number();
        let block = match l2::block(&*self.engine, L2BlockId::Number(number)) {
            Ok(Some(block)) => block,
            Ok(None) => {
                return Err(TaskError::new(Severity::Reset, format!("missing unsafe block {number}")));
            }
            Err(error) => {
                return Err(TaskError::new(Severity::Temporary, format!("fetch unsafe block: {error}")));
            }
        };
        if attributes_match::check(&self.rollup, attributes, &block).is_none()
            && let Ok(info) = l2::block_info(&self.rollup, &block)
        {
            let update = SyncUpdate {
                local_safe_head: Some(info),
                safe_head: Some(info),
                ..Default::default()
            };
            if attributes.is_last_in_span {
                self.synchronize(update, false)?;
            } else {
                self.state.sync = self.state.sync.updated(update);
            }
            self.consolidated.push(block);
            return Ok(());
        }
        self.build_and_seal(attributes)
    }

    // ---- FinalizeTask ----

    fn finalize(&mut self, number: u64) -> Result<(), TaskError> {
        if number < self.state.sync.finalized_head.block_info.number {
            return Ok(());
        }
        if self.state.sync.safe_head.block_info.number < number {
            return Err(TaskError::new(Severity::Critical, format!("finalize {number}: block not safe")));
        }
        let block = match l2::block(&*self.engine, L2BlockId::Number(number)) {
            Ok(Some(block)) => block,
            Ok(None) => {
                return Err(TaskError::new(Severity::Critical, format!("finalize {number}: not found")));
            }
            Err(error) => {
                return Err(TaskError::new(Severity::Temporary, format!("finalize {number}: {error}")));
            }
        };
        let info = l2::block_info(&self.rollup, &block)
            .map_err(|error| TaskError::new(Severity::Critical, format!("finalize {number}: {error}")))?;
        self.synchronize(SyncUpdate { finalized_head: Some(info), ..Default::default() }, false)
    }

    // ---- Reset ----

    /// Resets to a plausible starting forkchoice (base-consensus's `Engine::reset`): clears the
    /// queue, finds the start, and synchronizes the EL to it. Returns the new safe head.
    pub fn reset(&mut self, l1: &dyn L1Blocks) -> Result<L2BlockInfo, String> {
        self.clear();
        let mut start = self.find_starting_forkchoice(l1)?;
        loop {
            let update = SyncUpdate {
                unsafe_head: Some(start.unsafe_head),
                local_safe_head: Some(start.safe_head),
                safe_head: Some(start.safe_head),
                finalized_head: Some(start.finalized_head),
            };
            match self.synchronize(update, false) {
                Ok(()) => break,
                Err(error) if error.severity == Severity::Critical => return Err(error.message),
                Err(_) => start = self.find_starting_forkchoice(l1)?,
            }
        }
        Ok(start.safe_head)
    }

    fn l2_info(&self, id: L2BlockId) -> Result<Option<L2BlockInfo>, String> {
        let Some(block) = l2::block(&*self.engine, id).map_err(|error| error.to_string())? else {
            return Ok(None);
        };
        l2::block_info(&self.rollup, &block).map(Some).map_err(|error| error.to_string())
    }

    /// The EL's labeled forkchoice (latest, safe, finalized), as base-consensus's
    /// `L2ForkchoiceState::current` reads it.
    pub fn current_forkchoice(&self) -> Result<SyncState, String> {
        let finalized = match self.l2_info(L2BlockId::Finalized)? {
            Some(info) => info,
            None => L2BlockInfo::from_l2_genesis(&self.rollup.genesis),
        };
        let safe = self.l2_info(L2BlockId::Safe)?.unwrap_or(finalized);
        let unsafe_head = self.l2_info(L2BlockId::Latest)?.ok_or("latest block not found")?;
        Ok(SyncState { unsafe_head, local_safe_head: safe, safe_head: safe, finalized_head: finalized })
    }

    /// base-consensus's `find_starting_forkchoice`: walks back from the EL's latest block to one
    /// whose L1 origin is canonical, then back to a safe block beyond the sequencing window (or
    /// the labeled safe, finalized or genesis block).
    pub fn find_starting_forkchoice(&self, l1: &dyn L1Blocks) -> Result<SyncState, String> {
        let mut fc = self.current_forkchoice()?;
        let previous_unsafe_origin = fc.unsafe_head.l1_origin.number;
        let max_reorg_depth = self.rollup.seq_window_size.saturating_mul(MAX_REORG_SEQ_WINDOWS);
        let mut l1_head_number = None;
        loop {
            let head = fc.unsafe_head.block_info;
            let finalized = fc.finalized_head.block_info;
            if head.number <= finalized.number && head.hash != finalized.hash {
                return Err(format!("mismatched finalized block {} vs {}", finalized.hash, head.hash));
            }
            let origin = fc.unsafe_head.l1_origin;
            if origin.number.saturating_add(max_reorg_depth) < previous_unsafe_origin {
                return Err(format!(
                    "too deep reorg: previous unsafe origin {previous_unsafe_origin}, walked to {}",
                    origin.number
                ));
            }
            let plausible = match l1.block_by_number(origin.number)? {
                Some(block) => block.hash == origin.hash,
                None => {
                    let number = match l1_head_number {
                        Some(number) => number,
                        None => {
                            let latest = l1.block_by_label(L1Label::Latest)?.ok_or("L1 head not found")?;
                            *l1_head_number.insert(latest.number)
                        }
                    };
                    origin.number > number
                }
            };
            if plausible {
                break;
            }
            if head.number <= finalized.number {
                return Err(format!("finalized L1 origin not canonical: {}", finalized.hash));
            }
            fc.unsafe_head = self
                .l2_info(L2BlockId::Hash(head.parent_hash))?
                .ok_or_else(|| format!("block {} not found", head.parent_hash))?;
        }
        let mut cursor = fc.unsafe_head;
        loop {
            let behind_window = fc.unsafe_head.l1_origin.number.saturating_sub(self.rollup.seq_window_size)
                > cursor.l1_origin.number;
            if behind_window
                || cursor.block_info.hash == fc.safe_head.block_info.hash
                || cursor.block_info.hash == fc.finalized_head.block_info.hash
                || cursor.block_info.hash == self.rollup.genesis.l2.hash
            {
                fc.safe_head = cursor;
                fc.local_safe_head = cursor;
                break;
            }
            if cursor.block_info.parent_hash == fc.safe_head.block_info.hash {
                cursor = fc.safe_head;
                continue;
            }
            if cursor.block_info.parent_hash == fc.finalized_head.block_info.hash {
                cursor = fc.finalized_head;
                continue;
            }
            cursor = self
                .l2_info(L2BlockId::Hash(cursor.block_info.parent_hash))?
                .ok_or_else(|| format!("block {} not found", cursor.block_info.parent_hash))?;
        }
        Ok(fc)
    }
}

/// Why an insert failed, with base-consensus's `InsertTaskError` severities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertError {
    /// The payload does not decode or convert into a block.
    Decode(String),
    /// The block breaks the BaseTime schedule.
    Critical(String),
    /// `newPayload` failed.
    Failed(String),
    /// `newPayload` answered neither `VALID` nor `SYNCING`.
    Status(PayloadStatusEnum),
    /// The forkchoice update after the insert failed.
    Forkchoice(TaskError),
}

impl InsertError {
    /// The task error base-consensus reports for it.
    pub fn into_task_error(self) -> TaskError {
        match self {
            Self::Decode(message) | Self::Critical(message) => TaskError::new(Severity::Critical, message),
            Self::Failed(message) => TaskError::new(Severity::Temporary, format!("insert failed: {message}")),
            Self::Status(status) => {
                TaskError::new(Severity::Temporary, format!("unexpected payload status {status:?}"))
            }
            Self::Forkchoice(error) => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils;

    /// An EL that fails the test on any call: a payload that does not decode never reaches it.
    struct NoEngine;

    impl Engine for NoEngine {
        fn call(&self, method: &str, _params: &Value) -> Result<Value, EngineError> {
            panic!("unexpected engine call {method}");
        }
    }

    fn envelope(transactions: &[&str]) -> Box<BaseExecutionPayloadEnvelope> {
        let zero = format!("0x{}", "00".repeat(32));
        Box::new(
            serde_json::from_value(json!({
                "parentBeaconBlockRoot": zero,
                "executionPayload": {
                    "parentHash": zero, "feeRecipient": format!("0x{}", "00".repeat(20)),
                    "stateRoot": zero, "receiptsRoot": zero, "logsBloom": format!("0x{}", "00".repeat(256)),
                    "prevRandao": zero, "blockNumber": "0x1", "gasLimit": "0x1c9c380", "gasUsed": "0x0",
                    "timestamp": "0x2", "extraData": "0x", "baseFeePerGas": "0x1", "blockHash": zero,
                    "transactions": transactions, "withdrawals": [], "blobGasUsed": "0x0", "excessBlobGas": "0x0",
                },
            }))
            .expect("envelope"),
        )
    }

    #[test]
    fn undecodable_unsafe_payloads_are_dropped() {
        let mut driver = EngineDriver::new(Arc::new(test_utils::rollup_config(None, None)), Arc::new(NoEngine));
        let state = driver.state;
        // An empty typed transaction, and an unknown transaction type.
        driver.enqueue(Task::InsertUnsafe(envelope(&["0x00"])));
        driver.enqueue(Task::InsertUnsafe(envelope(&["0x7f01"])));
        assert_eq!(driver.drain(), Ok(()));
        assert_eq!(driver.queue_len(), 0);
        assert_eq!(driver.state, state);
    }
}
