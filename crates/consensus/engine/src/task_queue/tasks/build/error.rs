//! Contains error types for direct engine build operations.

use alloy_rpc_types_engine::{INVALID_PAYLOAD_ATTRIBUTES_ERROR, PayloadStatusEnum};
use alloy_transport::{RpcError, TransportErrorKind};
use reth_jsonrpsee::types::error::{
    INVALID_PARAMS_CODE, INVALID_REQUEST_CODE, METHOD_NOT_FOUND_CODE,
};
use thiserror::Error;

use crate::{EngineTaskError, task_queue::tasks::task::EngineTaskErrorSeverity};

/// Engine API error code for an unsupported fork (`-38005`).
const UNSUPPORTED_FORK_ERROR_CODE: i64 = -38005;
const INVALID_PAYLOAD_ATTRIBUTES_CODE: i64 = INVALID_PAYLOAD_ATTRIBUTES_ERROR as i64;
const INVALID_REQUEST_ERR_CODE: i64 = INVALID_REQUEST_CODE as i64;
const METHOD_NOT_FOUND_ERR_CODE: i64 = METHOD_NOT_FOUND_CODE as i64;
const INVALID_PARAMS_ERR_CODE: i64 = INVALID_PARAMS_CODE as i64;

/// An error that occurs during payload building within the engine.
///
/// This error type is specific to the block building process and represents failures
/// that can occur during the automatic forkchoice update phase of [`crate::Engine::build`].
/// Unlike [`BuildTaskError`], which handles higher-level build orchestration errors,
/// `EngineBuildError` focuses on low-level engine API communication failures.
///
/// ## Error Categories
///
/// - **State Validation**: Errors related to inconsistent chain state
/// - **Engine Communication**: RPC failures during forkchoice updates
/// - **Payload Validation**: Invalid payload status responses from the execution layer
///
#[derive(Debug, Error)]
pub enum EngineBuildError {
    /// The finalized head is ahead of the unsafe head.
    #[error("Finalized head is ahead of unsafe head")]
    FinalizedAheadOfUnsafe(u64, u64),
    /// The forkchoice update call to the engine api failed.
    #[error("Failed to build payload attributes in the engine. Forkchoice RPC error: {0}")]
    AttributesInsertionFailed(#[from] RpcError<TransportErrorKind>),
    /// The engine returned an invalid forkchoice state error.
    #[error("Invalid forkchoice state")]
    ForkchoiceStateInvalid,
    /// The inserted payload is invalid.
    #[error("The inserted payload is invalid: {0}")]
    InvalidPayload(String),
    /// The inserted payload status is unexpected.
    #[error("The inserted payload status is unexpected: {0}")]
    UnexpectedPayloadStatus(PayloadStatusEnum),
    /// The payload ID is missing.
    #[error("The inserted payload ID is missing")]
    MissingPayloadId,
    /// The engine is syncing.
    #[error("The engine is syncing")]
    EngineSyncing,
}

/// An error that occurs when starting an execution-layer build.
#[derive(Debug, Error)]
pub enum BuildTaskError {
    /// An error occurred when building the payload attributes in the engine.
    #[error("An error occurred when building the payload attributes to the engine.")]
    EngineBuildError(EngineBuildError),
}

impl BuildTaskError {
    /// Whether this error is fatal from the sequencer's perspective.
    ///
    /// The execution layer answering the forkchoice update with a deterministic request/attribute
    /// rejection error code or an `INVALID` status rejects the attributes deterministically, so
    /// rebuilding them would fail the same way. Transient JSON-RPC server/internal errors (such as
    /// `-32603` or `-32000`) remain non-fatal so the sequencer retries. Like
    /// [`crate::SealTaskError::is_fatal`], this is intentionally separate from
    /// [`EngineTaskError::severity`], and the exhaustive match forces new variants to be
    /// classified here.
    pub const fn is_fatal(&self) -> bool {
        match self {
            Self::EngineBuildError(
                EngineBuildError::FinalizedAheadOfUnsafe(_, _)
                | EngineBuildError::InvalidPayload(_),
            ) => true,
            Self::EngineBuildError(EngineBuildError::AttributesInsertionFailed(error)) => {
                matches!(
                    error,
                    RpcError::ErrorResp(payload)
                        if matches!(
                            payload.code,
                            INVALID_PAYLOAD_ATTRIBUTES_CODE
                                | UNSUPPORTED_FORK_ERROR_CODE
                                | INVALID_REQUEST_ERR_CODE
                                | METHOD_NOT_FOUND_ERR_CODE
                                | INVALID_PARAMS_ERR_CODE
                        )
                )
            }
            Self::EngineBuildError(
                EngineBuildError::ForkchoiceStateInvalid
                | EngineBuildError::UnexpectedPayloadStatus(_)
                | EngineBuildError::MissingPayloadId
                | EngineBuildError::EngineSyncing,
            ) => false,
        }
    }
}

impl EngineTaskError for BuildTaskError {
    fn severity(&self) -> EngineTaskErrorSeverity {
        match self {
            Self::EngineBuildError(EngineBuildError::FinalizedAheadOfUnsafe(_, _)) => {
                EngineTaskErrorSeverity::Critical
            }
            // The execution layer rejected the payload attributes derived from the current
            // batch (e.g. malformed transaction bytes, invalid state transition).
            //
            // Per the derivation spec, the attributes must be dropped and the forkchoice
            // state must be left unchanged. Surfacing this as `Flush` causes the engine
            // processor to signal `FlushChannel` to the derivation pipeline (clearing the
            // poisoned batch + upstream channel state) while `Engine::drain` removes this
            // task from the head of the queue. Without this, the build task is retried
            // in-place forever, starving every later engine request behind it.
            Self::EngineBuildError(EngineBuildError::InvalidPayload(_)) => {
                EngineTaskErrorSeverity::Flush
            }
            Self::EngineBuildError(EngineBuildError::AttributesInsertionFailed(_))
            | Self::EngineBuildError(EngineBuildError::UnexpectedPayloadStatus(_))
            | Self::EngineBuildError(EngineBuildError::MissingPayloadId)
            | Self::EngineBuildError(EngineBuildError::EngineSyncing) => {
                EngineTaskErrorSeverity::Temporary
            }
            Self::EngineBuildError(EngineBuildError::ForkchoiceStateInvalid) => {
                EngineTaskErrorSeverity::Reset
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_json_rpc::ErrorPayload;
    use alloy_rpc_types_engine::{
        INVALID_PAYLOAD_ATTRIBUTES_ERROR, INVALID_PAYLOAD_ATTRIBUTES_ERROR_MSG,
    };
    use reth_jsonrpsee::types::error::INTERNAL_ERROR_CODE;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::finalized_ahead(EngineBuildError::FinalizedAheadOfUnsafe(2, 1), true)]
    #[case::invalid_payload(EngineBuildError::InvalidPayload(String::new()), true)]
    #[case::rejected_attributes(
        EngineBuildError::AttributesInsertionFailed(RpcError::err_resp(ErrorPayload {
            code: INVALID_PAYLOAD_ATTRIBUTES_ERROR.into(),
            message: INVALID_PAYLOAD_ATTRIBUTES_ERROR_MSG.into(),
            data: None,
        })),
        true
    )]
    #[case::unsupported_fork(
        EngineBuildError::AttributesInsertionFailed(RpcError::err_resp(ErrorPayload {
            code: UNSUPPORTED_FORK_ERROR_CODE,
            message: "Unsupported fork".into(),
            data: None,
        })),
        true
    )]
    #[case::invalid_params(
        EngineBuildError::AttributesInsertionFailed(RpcError::err_resp(ErrorPayload {
            code: INVALID_PARAMS_ERR_CODE,
            message: "Invalid params".into(),
            data: None,
        })),
        true
    )]
    #[case::internal_error(
        EngineBuildError::AttributesInsertionFailed(RpcError::err_resp(ErrorPayload {
            code: INTERNAL_ERROR_CODE.into(),
            message: "Internal error".into(),
            data: None,
        })),
        false
    )]
    #[case::server_error(
        EngineBuildError::AttributesInsertionFailed(RpcError::err_resp(ErrorPayload {
            code: -32000,
            message: "EL busy".into(),
            data: None,
        })),
        false
    )]
    #[case::transport(
        EngineBuildError::AttributesInsertionFailed(TransportErrorKind::custom_str("reset")),
        false
    )]
    #[case::invalid_forkchoice(EngineBuildError::ForkchoiceStateInvalid, false)]
    #[case::accepted(EngineBuildError::UnexpectedPayloadStatus(PayloadStatusEnum::Accepted), false)]
    #[case::missing_payload_id(EngineBuildError::MissingPayloadId, false)]
    #[case::syncing(EngineBuildError::EngineSyncing, false)]
    fn is_fatal_only_for_deterministic_rejections(
        #[case] error: EngineBuildError,
        #[case] fatal: bool,
    ) {
        assert_eq!(BuildTaskError::EngineBuildError(error).is_fatal(), fatal);
    }

    /// `InvalidPayload` must surface `Flush` (so the engine processor flushes
    /// the derivation channel and the poisoned task is popped from the head
    /// of the queue) AND carry the EL's `validation_error` so operators can
    /// identify which batch poisoned the pipeline.
    #[test]
    fn invalid_payload_is_flush_and_preserves_validation_error() {
        let err = BuildTaskError::EngineBuildError(EngineBuildError::InvalidPayload(
            "malformed transaction at index 3".to_string(),
        ));

        assert_eq!(err.severity(), EngineTaskErrorSeverity::Flush);
        assert!(
            format!("{err:?}").contains("malformed transaction at index 3"),
            "Debug must surface the EL validation error, got: {err:?}",
        );
    }
}
