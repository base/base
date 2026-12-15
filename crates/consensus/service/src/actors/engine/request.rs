use alloy_primitives::B256;
use alloy_rpc_types_engine::PayloadId;
use alloy_transport::layers::{RateLimitRetryPolicy, RetryPolicy};
use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;
use base_consensus_engine::{
    BuildTaskError, EngineQueries, EngineResetError, InsertTaskError, SealTaskError, SyncStartError,
};
use base_protocol::{AttributesWithParent, L2BlockInfo};
use opentelemetry::Context;
use thiserror::Error;
use tokio::sync::mpsc;

use crate::EngineError;

/// The result of an Engine client call.
pub type EngineClientResult<T> = Result<T, EngineClientError>;

/// Error making requests to the `BlockEngine`.
#[derive(Debug, Error)]
pub enum EngineClientError {
    /// Error making a request to the engine. The request never made it there.
    #[error("Error making a request to the engine: {0}.")]
    RequestError(String),

    /// Error receiving response from the engine.
    /// This means the request may or may not have succeeded.
    #[error("Error receiving response from the engine: {0}.")]
    ResponseError(String),

    /// An error occurred starting to build a block.
    #[error(transparent)]
    StartBuildError(#[from] BuildTaskError),

    /// An error occurred sealing a block.
    #[error(transparent)]
    SealError(#[from] SealTaskError),

    /// An error occurred inserting an unsafe block.
    #[error(transparent)]
    InsertError(#[from] InsertTaskError),

    /// A temporary failure reading the starting forkchoice. The caller may retry the reset.
    #[error("Temporary forkchoice reset failure: {0}")]
    TemporaryResetForkchoiceError(String),

    /// The engine refused the reset or could not deliver its result. Do not retry.
    #[error("An error occurred performing the reset: {0}.")]
    ResetForkchoiceError(String),

    /// EL sync or canonical catch-up is incomplete; the reset cannot proceed yet.
    #[error("EL sync or canonical catch-up in progress; reset deferred")]
    ELSyncing,

    /// Shadow reconciliation is unavailable in this mode.
    #[error("shadow reconciliation is disabled")]
    ShadowReconciliationDisabled,

    /// The canonical reconciliation payload buffer can no longer be reconciled safely.
    #[error("canonical reconciliation payload buffer is faulted")]
    ShadowBufferFaulted,

    /// The requested shadow reconciliation range or payload chain is invalid.
    #[error("invalid shadow reconciliation range: {0}")]
    InvalidShadowReconciliation(String),

    /// A deferred safe or finalized forkchoice update failed during reconciliation.
    #[error("shadow reconciliation forkchoice update failed: {0}")]
    ShadowForkchoiceUpdate(String),
}

impl EngineClientError {
    /// Classify before formatting the error for the request channel. The engine already
    /// retries non-critical forkchoice updates internally. Only transient sync-start reads
    /// can be retried here, never a safety refusal or a failed derivation notification.
    pub fn from_reset_error(error: &EngineError) -> Self {
        let transient = match error {
            EngineError::EngineReset(EngineResetError::SyncStart(SyncStartError::RpcError(
                rpc,
            ))) => {
                RateLimitRetryPolicy::default().should_retry(rpc)
                    || rpc.as_transport_err().is_some_and(|kind| {
                        kind.is_backend_gone()
                            || kind
                                .as_http_error()
                                .is_some_and(|http| matches!(http.status, 500 | 502 | 504))
                            || kind
                                .as_custom()
                                .and_then(|err| err.downcast_ref::<reqwest::Error>())
                                .is_some_and(|err| {
                                    err.is_timeout()
                                        || err.is_connect()
                                        || err.is_request()
                                        || err.is_body()
                                })
                    })
            }
            EngineError::EngineReset(EngineResetError::SyncStart(
                SyncStartError::BlockNotFound(_) | SyncStartError::ForkchoiceCheckpoint(_),
            )) => true,
            _ => false,
        };
        if transient {
            Self::TemporaryResetForkchoiceError(error.to_string())
        } else {
            Self::ResetForkchoiceError(error.to_string())
        }
    }
}

/// Inbound requests that the [`crate::EngineActor`] can process.
#[derive(Debug)]
pub enum EngineActorRequest {
    /// Request to atomically validate and prepare a stopped sequencer for activation.
    PrepareSequencerStart {
        /// Unsafe head hash supplied by the administrator.
        expected_hash: B256,
        /// Channel on which readiness or rejection is returned.
        result_tx: mpsc::Sender<EngineClientResult<()>>,
    },
    /// Request to build.
    BuildRequest(Box<BuildRequest>),
    /// Request to get the sealed payload without inserting it.
    GetPayloadRequest(Box<GetPayloadRequest>),
    /// Request to consolidate the safe head with derived attributes.
    ProcessDerivedAttributesRequest(Box<AttributesWithParent>),
    /// Request to finalize the L2 block at the provided block number.
    ProcessFinalizedL2BlockNumberRequest(Box<u64>),
    /// Request to process an unsafe block authenticated by the P2P gossip layer.
    ProcessUnsafeL2BlockRequest(Box<BaseExecutionPayloadEnvelope>),
    /// Request to insert an unsafe block supplied through the admin API.
    ProcessAdminUnsafeL2BlockRequest(Box<BaseExecutionPayloadEnvelope>),
    /// Request to insert a locally produced sequencer unsafe block.
    ProcessLocalUnsafeL2BlockRequest(Box<InsertUnsafePayloadRequest>),
    /// Reconcile private blocks to an authenticated P2P payload range.
    ReconcileShadowRequest(Box<ReconcileShadowRequest>),
    /// Request to reset engine forkchoice.
    ResetRequest(Box<ResetRequest>),
}

/// Request to replace a private shadow range with the active sequencer's P2P branch.
#[derive(Debug)]
pub struct ReconcileShadowRequest {
    /// Last head built by the shadow sequencer before reconciliation.
    pub shadow_head: L2BlockInfo,
    /// Channel on which readiness, success, or failure is returned.
    pub result_tx: mpsc::Sender<EngineClientResult<Option<L2BlockInfo>>>,
}

/// RPC Request for the engine to handle.
#[derive(Debug)]
pub enum EngineRpcRequest {
    /// Engine RPC query.
    EngineQuery(Box<EngineQueries>),
}

/// A request to build a payload.
/// Contains the attributes to build and a channel to send back the resulting `PayloadId`.
#[derive(Debug)]
pub struct BuildRequest {
    /// The [`AttributesWithParent`] from which the block build should be started.
    pub attributes: AttributesWithParent,
    /// The channel on which the result, successful or not, will be sent.
    pub result_tx: mpsc::Sender<Result<PayloadId, BuildTaskError>>,
    /// [`opentelemetry::Context`] from the requester, for trace propagation.
    pub otel_cx: Context,
}

/// A request to reset engine forkchoice or complete coordinated shadow activation.
/// Optionally contains a channel to send back the response if the caller would like to know that
/// the request was successfully processed.
#[derive(Debug)]
pub struct ResetRequest {
    /// response will be sent to this channel, if `Some`.
    pub result_tx: mpsc::Sender<EngineClientResult<()>>,
    /// The subsystem and coordination path that requested the reset.
    pub origin: ResetOrigin,
    /// The condition that caused the reset request.
    pub reason: ResetReason,
}

/// Identifies the state owner coordinating an engine reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetOrigin {
    /// Derivation requested pipeline recovery.
    Derivation,
    /// The sequencer requested its ordinary startup or recovery reset.
    Sequencer,
    /// The shadow sequencer coordinated initial activation or its private-cycle reset.
    ShadowCycleCoordinated,
}

impl ResetOrigin {
    /// Returns the bounded metrics label for this reset origin.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Derivation => "derivation",
            Self::Sequencer => "sequencer",
            Self::ShadowCycleCoordinated => "shadow_cycle_coordinated",
        }
    }
}

/// Identifies the condition that caused an engine reset request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetReason {
    /// The derivation pipeline encountered a generic reset condition.
    DerivationPipeline,
    /// Derivation detected an L1 reorganization.
    DerivationL1Reorg,
    /// The accepted L1 origin could not be fetched.
    L1OriginUnavailable,
    /// The canonical L1 successor does not extend the accepted origin.
    L1OriginOrphaned,
    /// The selected L1 origin is inconsistent with the unsafe L2 head.
    L1OriginInconsistent,
    /// The sequencer is performing its initial engine reset.
    SequencerStartup,
    /// An administrator explicitly requested a reset.
    Admin,
    /// A shadow sequencer is beginning a new private production cycle.
    ShadowCycle,
    /// Inserting a sealed payload failed with an invalid or unexpected forkchoice state.
    InsertForkchoiceInvalid,
}

impl ResetReason {
    /// Returns the bounded metrics label for this reset reason.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DerivationPipeline => "derivation_pipeline",
            Self::DerivationL1Reorg => "derivation_l1_reorg",
            Self::L1OriginUnavailable => "l1_origin_unavailable",
            Self::L1OriginOrphaned => "l1_origin_orphaned",
            Self::L1OriginInconsistent => "l1_origin_inconsistent",
            Self::SequencerStartup => "sequencer_startup",
            Self::Admin => "admin",
            Self::ShadowCycle => "shadow_cycle",
            Self::InsertForkchoiceInvalid => "insert_forkchoice_invalid",
        }
    }
}

/// Outcome of one engine reset request handling attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetRequestOutcome {
    /// The reset completed without changing the unsafe L2 head.
    Unchanged,
    /// The reset changed the unsafe L2 head.
    Rewound,
    /// The reset was deferred until engine synchronization completes.
    Deferred,
    /// The engine reset completed, but derivation could not be notified.
    DerivationNotificationFailed,
    /// The engine reset did not complete.
    Failed,
}

impl ResetRequestOutcome {
    /// Classifies a successful reset from its unsafe heads before and after processing.
    pub fn from_unsafe_heads(before: L2BlockInfo, after: L2BlockInfo) -> Self {
        if before.block_info.number == after.block_info.number
            && before.block_info.hash == after.block_info.hash
        {
            Self::Unchanged
        } else {
            Self::Rewound
        }
    }

    /// Returns the bounded metrics label for this reset outcome.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Rewound => "rewound",
            Self::Deferred => "deferred",
            Self::DerivationNotificationFailed => "derivation_notification_failed",
            Self::Failed => "failed",
        }
    }
}

/// A request to insert a local unsafe payload.
#[derive(Debug)]
pub struct InsertUnsafePayloadRequest {
    /// The payload envelope to insert.
    pub envelope: BaseExecutionPayloadEnvelope,
    /// Optional response channel used by the sequencer to wait for actual insertion.
    pub result_tx: Option<mpsc::Sender<Result<L2BlockInfo, InsertTaskError>>>,
    /// [`opentelemetry::Context`] from the requester, for trace propagation.
    pub otel_cx: Context,
}

/// A request to get the sealed payload without inserting it into the engine.
/// Contains the `PayloadId`, attributes, and a channel to send back the result.
#[derive(Debug)]
pub struct GetPayloadRequest {
    /// The `PayloadId` to fetch.
    pub payload_id: PayloadId,
    /// The attributes associated with the payload.
    pub attributes: AttributesWithParent,
    /// The channel on which the result, successful or not, will be sent.
    pub result_tx: mpsc::Sender<Result<BaseExecutionPayloadEnvelope, SealTaskError>>,
    /// [`opentelemetry::Context`] from the requester, for trace propagation.
    pub otel_cx: Context,
}

#[cfg(test)]
mod tests {
    use alloy_transport::TransportErrorKind;
    use base_consensus_engine::{ForkchoiceCheckpointError, SynchronizeTaskError};
    use base_protocol::BaseBlockConversionError;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(SyncStartError::RpcError(TransportErrorKind::backend_gone()))]
    #[case(SyncStartError::RpcError(TransportErrorKind::http_error(500, String::new())))]
    #[case(SyncStartError::RpcError(TransportErrorKind::http_error(502, String::new())))]
    #[case(SyncStartError::RpcError(TransportErrorKind::http_error(503, String::new())))]
    #[case(SyncStartError::RpcError(TransportErrorKind::http_error(504, String::new())))]
    #[case(SyncStartError::BlockNotFound(Default::default()))]
    #[case(SyncStartError::ForkchoiceCheckpoint(ForkchoiceCheckpointError::Unavailable("offline".into())))]
    fn transient_reset_reads_are_retryable(#[case] error: SyncStartError) {
        assert!(matches!(
            EngineClientError::from_reset_error(&EngineError::EngineReset(error.into())),
            EngineClientError::TemporaryResetForkchoiceError(_)
        ));
    }

    #[rstest]
    #[case(SyncStartError::RpcError(TransportErrorKind::http_error(401, String::new())).into())]
    #[case(SyncStartError::RpcError(TransportErrorKind::http_error(501, String::new())).into())]
    #[case(SyncStartError::RpcError(TransportErrorKind::non_retryable_str("invalid request")).into())]
    #[case(SyncStartError::TooDeepReorg { previous_unsafe_origin: 100, walked_origin: 1 }.into())]
    #[case(SyncStartError::FinalizedL1OriginNotCanonical(B256::ZERO).into())]
    #[case(SynchronizeTaskError::FinalizedAheadOfUnsafe(1, 2).into())]
    #[case(BaseBlockConversionError::MissingSystemConfigGenesis.into())]
    fn terminal_resets_are_not_retryable(#[case] error: EngineResetError) {
        assert!(matches!(
            EngineClientError::from_reset_error(&EngineError::EngineReset(error)),
            EngineClientError::ResetForkchoiceError(_)
        ));
    }
}
