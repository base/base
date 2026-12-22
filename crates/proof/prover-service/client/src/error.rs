//! Shared prover-service client error types.

use base_prover_service_protocol::{
    PROOF_REQUEST_NOT_FOUND_MESSAGE, ProofRequestIdCollisionMessage,
};
use jsonrpsee::{
    core::{client::Error as JsonRpcClientError, http_helpers::HttpError},
    http_client::transport::Error as HttpTransportError,
    types::ErrorCode,
};
use thiserror::Error;

/// Errors that can occur when using prover-service clients.
#[derive(Debug, Error)]
pub enum ProverServiceClientError {
    /// A JSON-RPC client, server, or transport error occurred.
    #[error("prover-service RPC/transport failure: {0}")]
    RpcTransport(JsonRpcClientError),

    /// The requester cancelled this proof job.
    #[error("proof request was cancelled")]
    ProofCancelled,

    /// The prover service reached a terminal failed proof state.
    #[error("proof failed: {message}")]
    ProofFailure {
        /// Failure message returned by the prover service.
        message: String,
    },

    /// The prover service rejected a worker lease operation.
    #[error("worker lease rejected: {message}")]
    WorkerLeaseRejected {
        /// Rejection message returned by the prover service.
        message: String,
    },

    /// The local worker lease budget was exhausted before a successful heartbeat.
    #[error("worker lease budget exceeded: {0}")]
    LeaseBudgetExceeded(String),

    /// The client stopped waiting before the proof reached a terminal state.
    #[error("timed out waiting for prover-service result: {0}")]
    Timeout(String),

    /// The service reported success without returning the expected result.
    #[error("missing prover-service result: {0}")]
    MissingResult(String),

    /// The service returned a result payload that does not match the requested proof type.
    #[error("unexpected prover-service result payload: {0}")]
    UnexpectedResultPayload(String),
}

impl ProverServiceClientError {
    /// JSON-RPC code used by the prover service when the requested session does not exist.
    pub const ERROR_NOT_FOUND: i32 = -32004;

    /// JSON-RPC code used by the prover service when a dependency is unavailable.
    pub const ERROR_UNAVAILABLE: i32 = -32014;

    /// JSON-RPC code used by the prover service when the proof request retry budget is exhausted.
    pub const ERROR_RESOURCE_EXHAUSTED: i32 = -32016;

    /// JSON-RPC code used by the prover service for failed preconditions.
    pub const ERROR_FAILED_PRECONDITION: i32 = -32017;

    /// JSON-RPC code used when a requester cancelled a claimed proof job.
    pub const ERROR_PROOF_CANCELLED: i32 = -32018;

    /// Returns a bounded label suitable for logs that must not expose
    /// transport URLs or server-provided error details.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::RpcTransport(_) => "rpc_transport",
            Self::ProofCancelled => "proof_cancelled",
            Self::ProofFailure { .. } => "proof_failure",
            Self::WorkerLeaseRejected { .. } => "worker_lease_rejected",
            Self::LeaseBudgetExceeded(_) => "lease_budget_exceeded",
            Self::Timeout(_) => "timeout",
            Self::MissingResult(_) => "missing_result",
            Self::UnexpectedResultPayload(_) => "unexpected_result_payload",
        }
    }

    /// Returns `true` when retrying the same client operation may succeed.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RpcTransport(err) => Self::is_retryable_rpc_error(err),
            Self::Timeout(_) => true,
            Self::ProofFailure { .. }
            | Self::ProofCancelled
            | Self::WorkerLeaseRejected { .. }
            | Self::LeaseBudgetExceeded(_)
            | Self::MissingResult(_)
            | Self::UnexpectedResultPayload(_) => false,
        }
    }

    /// Returns `true` when the prover service responded that the session does not exist.
    ///
    /// The proposer uses this to distinguish "no session yet, dispatch needed"
    /// from other `NOT_FOUND` cases, such as a succeeded session whose result
    /// payload is unexpectedly unavailable.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        let Self::RpcTransport(JsonRpcClientError::Call(call)) = self else { return false };
        call.code() == Self::ERROR_NOT_FOUND && call.message() == PROOF_REQUEST_NOT_FOUND_MESSAGE
    }

    /// Returns `true` when the service rejected a proof request because its retry budget
    /// is exhausted. This is terminal for replay; recovery requires deleting the failed
    /// request before submitting it again, not retrying the same RPC indefinitely.
    #[must_use]
    pub fn is_retry_exhausted(&self) -> bool {
        matches!(
            self,
            Self::RpcTransport(JsonRpcClientError::Call(call))
                if call.code() == Self::ERROR_RESOURCE_EXHAUSTED
        )
    }

    /// Returns `true` when the service refused a call due to a failed precondition — for
    /// example, a `deleteProofRequest` whose session is still queued or running or whose
    /// observed status or generation changed concurrently.
    #[must_use]
    pub fn is_failed_precondition(&self) -> bool {
        matches!(
            self,
            Self::RpcTransport(JsonRpcClientError::Call(call))
                if call.code() == Self::ERROR_FAILED_PRECONDITION
        )
    }

    /// Returns `true` when prover-service rejected a replay because the same
    /// session id is already bound to a request with a different L1 head.
    #[must_use]
    pub fn is_l1_head_conflict_for_session(&self, session_id: &str) -> bool {
        let Self::RpcTransport(JsonRpcClientError::Call(call)) = self else { return false };
        call.code() == Self::ERROR_FAILED_PRECONDITION
            && call.message() == ProofRequestIdCollisionMessage::for_field(session_id, "l1_head")
    }

    /// Returns `true` when the prover service does not implement the requested RPC method.
    #[must_use]
    pub fn is_method_not_found(&self) -> bool {
        matches!(
            self,
            Self::RpcTransport(JsonRpcClientError::Call(call))
                if call.code() == ErrorCode::MethodNotFound.code()
        )
    }

    /// Returns `true` when the requester cancelled the proof job.
    #[must_use]
    pub const fn is_proof_cancelled(&self) -> bool {
        matches!(self, Self::ProofCancelled)
    }

    /// Returns `true` when the JSON-RPC error is classified as transient.
    ///
    /// Deterministic payload-size rejections (`RequestTooLarge`, `HttpError::TooLarge`,
    /// and HTTP `413 Payload Too Large`) are classified as non-retryable.
    #[must_use]
    pub fn is_retryable_rpc_error(err: &JsonRpcClientError) -> bool {
        match err {
            JsonRpcClientError::Call(call) => Self::is_retryable_rpc_code(call.code()),
            JsonRpcClientError::Transport(transport_err) => !matches!(
                transport_err.downcast_ref::<HttpTransportError>(),
                Some(
                    HttpTransportError::RequestTooLarge
                        | HttpTransportError::Http(HttpError::TooLarge)
                        | HttpTransportError::Rejected { status_code: 413 }
                )
            ),
            JsonRpcClientError::RequestTimeout
            | JsonRpcClientError::RestartNeeded(_)
            | JsonRpcClientError::ServiceDisconnect => true,
            _ => false,
        }
    }

    /// Returns `true` when the JSON-RPC error code is classified as transient.
    #[must_use]
    pub const fn is_retryable_rpc_code(code: i32) -> bool {
        code == Self::ERROR_UNAVAILABLE || code == ErrorCode::InternalError.code()
    }
}

impl From<JsonRpcClientError> for ProverServiceClientError {
    fn from(error: JsonRpcClientError) -> Self {
        if matches!(
            &error,
            JsonRpcClientError::Call(call) if call.code() == Self::ERROR_PROOF_CANCELLED
        ) {
            Self::ProofCancelled
        } else {
            Self::RpcTransport(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use jsonrpsee::{
        core::http_helpers::HttpError, http_client::transport::Error as HttpTransportError,
        types::ErrorObjectOwned,
    };
    use rstest::rstest;

    use super::*;

    fn rpc_call_error(code: i32, message: &str) -> ProverServiceClientError {
        ProverServiceClientError::from(JsonRpcClientError::Call(ErrorObjectOwned::owned(
            code, message, None::<()>,
        )))
    }

    #[rstest]
    #[case::request_timeout(
        ProverServiceClientError::from(JsonRpcClientError::RequestTimeout),
        true
    )]
    #[case::transport(
        ProverServiceClientError::from(JsonRpcClientError::Transport(
            io::Error::other("connection refused").into(),
        )),
        true
    )]
    #[case::transport_request_too_large(
        ProverServiceClientError::from(JsonRpcClientError::Transport(
            HttpTransportError::RequestTooLarge.into(),
        )),
        false
    )]
    #[case::transport_response_too_large(
        ProverServiceClientError::from(JsonRpcClientError::Transport(
            HttpTransportError::Http(HttpError::TooLarge).into(),
        )),
        false
    )]
    #[case::transport_http_413(
        ProverServiceClientError::from(JsonRpcClientError::Transport(
            HttpTransportError::Rejected { status_code: 413 }.into(),
        )),
        false
    )]
    #[case::transport_http_503(
        ProverServiceClientError::from(JsonRpcClientError::Transport(
            HttpTransportError::Rejected { status_code: 503 }.into(),
        )),
        true
    )]
    #[case::unavailable(
        rpc_call_error(ProverServiceClientError::ERROR_UNAVAILABLE, "service unavailable"),
        true
    )]
    #[case::timeout(ProverServiceClientError::Timeout("proof not ready".to_owned()), true)]
    #[case::proof_failure(
        ProverServiceClientError::ProofFailure { message: "proof failed".to_owned() },
        false
    )]
    #[case::worker_lease_rejected(
        ProverServiceClientError::WorkerLeaseRejected { message: "lease mismatch".to_owned() },
        false
    )]
    #[case::lease_budget_exceeded(
        ProverServiceClientError::LeaseBudgetExceeded("lock expired".to_owned()),
        false
    )]
    #[case::missing_result(
        ProverServiceClientError::MissingResult("succeeded response had no result".to_owned()),
        false
    )]
    #[case::unexpected_payload(
        ProverServiceClientError::UnexpectedResultPayload("expected TEE proof".to_owned()),
        false
    )]
    #[case::resource_exhausted(
        rpc_call_error(
            ProverServiceClientError::ERROR_RESOURCE_EXHAUSTED,
            "proof retries exhausted; use get_proof"
        ),
        false
    )]
    #[case::failed_precondition(
        rpc_call_error(
            ProverServiceClientError::ERROR_FAILED_PRECONDITION,
            "lease is not owned by this worker"
        ),
        false
    )]
    fn retry_classification_matches_expected(
        #[case] error: ProverServiceClientError,
        #[case] expected_retryable: bool,
    ) {
        assert_eq!(error.is_retryable(), expected_retryable);
    }

    #[test]
    fn method_not_found_classification() {
        let method_not_found = rpc_call_error(ErrorCode::MethodNotFound.code(), "Method not found");
        assert!(method_not_found.is_method_not_found());
        assert!(!method_not_found.is_retryable());
        assert!(
            !rpc_call_error(ProverServiceClientError::ERROR_NOT_FOUND, "not found")
                .is_method_not_found()
        );
        assert!(!ProverServiceClientError::Timeout("timed out".to_owned()).is_method_not_found());
    }

    #[test]
    fn is_retry_exhausted_matches_only_resource_exhausted_rpc_calls() {
        let exhausted = rpc_call_error(
            ProverServiceClientError::ERROR_RESOURCE_EXHAUSTED,
            "proof request retry budget exhausted",
        );
        assert!(exhausted.is_retry_exhausted());
        assert!(!exhausted.is_retryable());

        for error in [
            rpc_call_error(ProverServiceClientError::ERROR_FAILED_PRECONDITION, "cancelled"),
            rpc_call_error(ProverServiceClientError::ERROR_UNAVAILABLE, "down"),
            ProverServiceClientError::from(JsonRpcClientError::RequestTimeout),
            ProverServiceClientError::ProofCancelled,
            ProverServiceClientError::ProofFailure { message: "failed".into() },
        ] {
            assert!(!error.is_retry_exhausted());
        }
    }

    #[test]
    fn is_failed_precondition_matches_only_failed_precondition_rpc_calls() {
        let stale = rpc_call_error(
            ProverServiceClientError::ERROR_FAILED_PRECONDITION,
            "proof request no longer matches expected state",
        );
        assert!(stale.is_failed_precondition());
        assert!(!stale.is_retryable());

        let not_completed = rpc_call_error(
            ProverServiceClientError::ERROR_FAILED_PRECONDITION,
            "proof request status is RUNNING, expected SUCCEEDED or FAILED",
        );
        assert!(not_completed.is_failed_precondition());
        assert!(!not_completed.is_retryable());

        for error in [
            rpc_call_error(ProverServiceClientError::ERROR_RESOURCE_EXHAUSTED, "exhausted"),
            rpc_call_error(ProverServiceClientError::ERROR_UNAVAILABLE, "down"),
            rpc_call_error(ProverServiceClientError::ERROR_PROOF_CANCELLED, "cancelled"),
            ProverServiceClientError::from(JsonRpcClientError::RequestTimeout),
            ProverServiceClientError::ProofCancelled,
            ProverServiceClientError::ProofFailure { message: "failed".into() },
        ] {
            assert!(!error.is_failed_precondition());
        }
    }

    #[test]
    fn is_not_found_matches_only_missing_session_not_found() {
        let not_found = rpc_call_error(
            ProverServiceClientError::ERROR_NOT_FOUND,
            PROOF_REQUEST_NOT_FOUND_MESSAGE,
        );
        assert!(not_found.is_not_found());

        let missing_result =
            rpc_call_error(ProverServiceClientError::ERROR_NOT_FOUND, "proof result not available");
        assert!(!missing_result.is_not_found());

        let other_call = rpc_call_error(ProverServiceClientError::ERROR_UNAVAILABLE, "down");
        assert!(!other_call.is_not_found());

        let transport: ProverServiceClientError =
            JsonRpcClientError::Transport(io::Error::other("connection refused").into()).into();
        assert!(!transport.is_not_found());

        let timeout = ProverServiceClientError::Timeout("not ready".into());
        assert!(!timeout.is_not_found());
    }

    #[test]
    fn is_l1_head_conflict_matches_only_exact_session_conflict() {
        let session_id = "e89da79a-8b92-5274-ba97-54a90170cee7";
        let conflict = rpc_call_error(
            ProverServiceClientError::ERROR_FAILED_PRECONDITION,
            &ProofRequestIdCollisionMessage::for_field(session_id, "l1_head"),
        );

        assert!(conflict.is_l1_head_conflict_for_session(session_id));
        assert!(!conflict.is_l1_head_conflict_for_session("other-session"));

        let other_precondition =
            rpc_call_error(ProverServiceClientError::ERROR_FAILED_PRECONDITION, "lease mismatch");
        assert!(!other_precondition.is_l1_head_conflict_for_session(session_id));
    }

    #[test]
    fn proof_cancelled_code_is_detected() {
        let cancelled =
            rpc_call_error(ProverServiceClientError::ERROR_PROOF_CANCELLED, "cancelled");
        assert!(cancelled.is_proof_cancelled());
        assert!(!cancelled.is_retryable());

        let other_precondition =
            rpc_call_error(ProverServiceClientError::ERROR_FAILED_PRECONDITION, "cancelled");
        assert!(!other_precondition.is_proof_cancelled());
    }
}
