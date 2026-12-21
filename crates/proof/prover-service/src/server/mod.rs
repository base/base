//! JSON-RPC server implementation for the prover service.

use std::fmt;

use base_prover_service_db::{ProofRequestRepo, canonical_session_id};
use base_prover_service_protocol::{
    CancelProofRequest, DeleteProofRequest, DeleteProofsByTeeSignerRequest,
    ERROR_FAILED_PRECONDITION, ERROR_NOT_FOUND, ERROR_PROOF_CANCELLED, ERROR_RESOURCE_EXHAUSTED,
    ERROR_UNAVAILABLE, GetProofRequest, GetProofResponse, ListProofsRequest, ListProofsResponse,
    ProveBlockRangeRequest, ProveBlockRangeResponse, ProverRequesterApiServer,
};
use jsonrpsee::{
    core::{RpcResult, async_trait},
    types::{ErrorCode, ErrorObjectOwned},
};
use tracing::error;

use crate::WorkerQueueConfig;

mod cancel_proof_request;
mod delete_proof_request;
mod get_proof;
mod list_proofs;
mod prove_block_range;
mod worker_api;

/// Maximum accepted length in Unicode scalar values for a `session_id` at the RPC boundary.
const MAX_SESSION_ID_CHARS: usize = 256;
/// Maximum accepted length in Unicode scalar values for a `worker_id` at the RPC boundary.
const MAX_WORKER_ID_CHARS: usize = 256;
/// Maximum accepted byte length for `backend_session_id`, matching the `VARCHAR(255)` column.
const MAX_BACKEND_SESSION_ID_BYTES: usize = 255;
/// Maximum accepted byte length for an `abandon_proof` error message.
const MAX_ABANDON_ERROR_MESSAGE_BYTES: usize = 8192;
/// Opaque JSON-RPC error message returned when a database operation fails.
const INTERNAL_DATABASE_ERROR_MESSAGE: &str = "Internal database error";

/// Lock duration tuning for the worker job API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerApiConfig {
    /// Lock duration applied when a worker requests `0` seconds.
    pub default_lock_duration_seconds: u32,
    /// Upper bound a worker-requested lock duration is clamped to.
    pub max_lock_duration_seconds: u32,
    /// Maximum total age of a claim on a TEE job; the first heartbeat after the claim
    /// reaches it ends the claim instead of renewing the lease.
    pub max_tee_claim_age_seconds: u32,
    /// Maximum total age of a claim on a ZK job; the first heartbeat after the claim
    /// reaches it ends the claim instead of renewing the lease.
    pub max_zk_claim_age_seconds: u32,
}

impl WorkerApiConfig {
    /// Default maximum TEE claim age: 24 hours.
    ///
    /// Like every claim-age cap, this is a last-resort ceiling on how long a stalled
    /// worker holds a job, not a proving deadline; a proof still running at that age
    /// costs one attempt. A live worker's claim can outlive the cap by up to one
    /// heartbeat interval, because the cap is enforced on the next heartbeat; a worker
    /// that stops heartbeating loses the job when its ordinary lease lapses.
    pub const DEFAULT_MAX_TEE_CLAIM_AGE_SECONDS: u32 = 24 * 60 * 60;

    /// Default maximum ZK claim age: 72 hours.
    ///
    /// A `SnarkPlonk` job runs two backend stages inside one claim, the range proof and
    /// then the PLONK aggregation, and each stage gets its own SP1 deadline from the moment
    /// it is submitted (`SP1_CLUSTER_TIMEOUT_HOURS` or `SP1_NETWORK_TIMEOUT_HOURS`, 24 hours
    /// each by default). One claim can therefore legitimately run two 24-hour stages back to
    /// back, plus witness generation and artifact upload. 72 hours covers that with margin.
    /// Same ceiling semantics as [`Self::DEFAULT_MAX_TEE_CLAIM_AGE_SECONDS`].
    pub const DEFAULT_MAX_ZK_CLAIM_AGE_SECONDS: u32 = 72 * 60 * 60;

    /// Create worker API tuning.
    ///
    /// # Panics
    ///
    /// Panics if the values violate any rule checked by [`Self::validate`].
    pub const fn new(
        default_lock_duration_seconds: u32,
        max_lock_duration_seconds: u32,
        max_tee_claim_age_seconds: u32,
        max_zk_claim_age_seconds: u32,
    ) -> Self {
        let config = Self {
            default_lock_duration_seconds,
            max_lock_duration_seconds,
            max_tee_claim_age_seconds,
            max_zk_claim_age_seconds,
        };
        config.validate();
        config
    }

    /// Checks the tuning invariants.
    ///
    /// # Panics
    ///
    /// Panics if the default lock duration is zero (an initial claim would already be
    /// expired), if the default lock duration exceeds the max lock duration, if either
    /// max claim age is zero, or if the max lock duration exceeds either max claim age
    /// (an initial lease would then outlive the claim-age bound).
    pub const fn validate(&self) {
        assert!(
            self.default_lock_duration_seconds > 0,
            "default lock duration must be greater than zero"
        );
        assert!(
            self.default_lock_duration_seconds <= self.max_lock_duration_seconds,
            "default lock duration must not exceed max lock duration"
        );
        assert!(self.max_tee_claim_age_seconds > 0, "max TEE claim age must be greater than zero");
        assert!(self.max_zk_claim_age_seconds > 0, "max ZK claim age must be greater than zero");
        assert!(
            self.max_lock_duration_seconds <= self.max_tee_claim_age_seconds,
            "max lock duration must not exceed max TEE claim age"
        );
        assert!(
            self.max_lock_duration_seconds <= self.max_zk_claim_age_seconds,
            "max lock duration must not exceed max ZK claim age"
        );
    }
}

impl Default for WorkerApiConfig {
    fn default() -> Self {
        Self::new(
            300,
            3600,
            Self::DEFAULT_MAX_TEE_CLAIM_AGE_SECONDS,
            Self::DEFAULT_MAX_ZK_CLAIM_AGE_SECONDS,
        )
    }
}

/// Tuning for the prover service JSON-RPC server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerConfig {
    /// Shared `retry_count` cap with [`crate::worker::StatusPoller`].
    pub max_proof_retries: i32,
    /// Worker job lock-duration tuning.
    pub worker: WorkerApiConfig,
    /// Shared worker-claim reclaim budget.
    pub worker_queue: WorkerQueueConfig,
}

/// JSON-RPC server implementing the requester and worker API traits.
#[derive(Clone)]
pub struct ProverServiceServer {
    repo: ProofRequestRepo,
    config: ServerConfig,
}

impl fmt::Debug for ProverServiceServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProverServiceServer").field("config", &self.config).finish_non_exhaustive()
    }
}

impl ProverServiceServer {
    /// Create a new prover service server.
    pub const fn new(repo: ProofRequestRepo, config: ServerConfig) -> Self {
        config.worker.validate();
        Self { repo, config }
    }
}

#[async_trait]
impl ProverRequesterApiServer for ProverServiceServer {
    async fn prove_block_range(
        &self,
        request: ProveBlockRangeRequest,
    ) -> RpcResult<ProveBlockRangeResponse> {
        self.prove_block_range_impl(request).await
    }

    async fn get_proof(&self, request: GetProofRequest) -> RpcResult<GetProofResponse> {
        self.get_proof_impl(request).await
    }

    async fn cancel_proof_request(&self, request: CancelProofRequest) -> RpcResult<()> {
        self.cancel_proof_request_impl(request).await
    }

    async fn delete_proof_request(&self, request: DeleteProofRequest) -> RpcResult<()> {
        self.delete_proof_request_impl(request).await
    }

    async fn delete_proofs_by_tee_signer(
        &self,
        request: DeleteProofsByTeeSignerRequest,
    ) -> RpcResult<u64> {
        self.delete_proofs_by_tee_signer_impl(request).await
    }

    async fn list_proofs(&self, request: ListProofsRequest) -> RpcResult<ListProofsResponse> {
        self.list_proofs_impl(request).await
    }
}

fn invalid_argument(message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ErrorCode::InvalidParams.code(), message.into(), None::<()>)
}

fn not_found(message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ERROR_NOT_FOUND, message.into(), None::<()>)
}

fn internal(message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ErrorCode::InternalError.code(), message.into(), None::<()>)
}

fn database_error(operation: &str, error: impl fmt::Display) -> ErrorObjectOwned {
    error!(operation = %operation, error = %error, "prover-service database operation failed");
    internal(INTERNAL_DATABASE_ERROR_MESSAGE)
}

fn validate_session_id(session_id: &str) -> RpcResult<String> {
    if session_id.trim().is_empty() {
        return Err(invalid_argument("session_id must not be empty or whitespace-only"));
    }
    if session_id.chars().count() > MAX_SESSION_ID_CHARS {
        return Err(invalid_argument(format!(
            "session_id must not exceed {MAX_SESSION_ID_CHARS} characters"
        )));
    }
    canonical_session_id(session_id).map_err(|e| invalid_argument(format!("{e}")))
}

fn validate_worker_id(worker_id: &str) -> RpcResult<()> {
    if worker_id.trim().is_empty() {
        return Err(invalid_argument("worker_id must not be empty or whitespace-only"));
    }
    if worker_id.chars().count() > MAX_WORKER_ID_CHARS {
        return Err(invalid_argument(format!(
            "worker_id must not exceed {MAX_WORKER_ID_CHARS} characters"
        )));
    }
    Ok(())
}

fn validate_backend_session_id(backend_session_id: &str) -> RpcResult<()> {
    if backend_session_id.trim().is_empty() {
        return Err(invalid_argument("backend_session_id must not be empty or whitespace-only"));
    }
    if backend_session_id.len() > MAX_BACKEND_SESSION_ID_BYTES {
        return Err(invalid_argument(format!(
            "backend_session_id must not exceed {MAX_BACKEND_SESSION_ID_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_abandon_error_message(error_message: &str) -> RpcResult<()> {
    if error_message.len() > MAX_ABANDON_ERROR_MESSAGE_BYTES {
        return Err(invalid_argument(format!(
            "error_message must not exceed {MAX_ABANDON_ERROR_MESSAGE_BYTES} bytes"
        )));
    }
    Ok(())
}

fn unavailable(message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ERROR_UNAVAILABLE, message.into(), None::<()>)
}

fn resource_exhausted(message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ERROR_RESOURCE_EXHAUSTED, message.into(), None::<()>)
}

fn failed_precondition(message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ERROR_FAILED_PRECONDITION, message.into(), None::<()>)
}

fn proof_cancelled(message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ERROR_PROOF_CANCELLED, message.into(), None::<()>)
}

const fn rpc_status_code_str(code: i32) -> &'static str {
    match code {
        code if code == ErrorCode::InvalidParams.code() => "INVALID_ARGUMENT",
        code if code == ErrorCode::InternalError.code() => "INTERNAL",
        ERROR_NOT_FOUND => "NOT_FOUND",
        ERROR_UNAVAILABLE => "UNAVAILABLE",
        ERROR_RESOURCE_EXHAUSTED => "RESOURCE_EXHAUSTED",
        ERROR_FAILED_PRECONDITION => "FAILED_PRECONDITION",
        ERROR_PROOF_CANCELLED => "CANCELLED",
        _ => "ERROR",
    }
}

fn record_rpc_result<T>(method: &str, start: std::time::Instant, result: &RpcResult<T>) {
    let (success, status_code) = match result {
        Ok(_) => (true, "OK"),
        Err(error) => (false, rpc_status_code_str(error.code())),
    };
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    crate::metrics::inc_requests(method, success, status_code);
    crate::metrics::record_response_latency(method, success, elapsed_ms);
}

#[cfg(test)]
mod tests {
    use jsonrpsee::types::ErrorCode;
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use uuid::Uuid;

    use super::{
        INTERNAL_DATABASE_ERROR_MESSAGE, MAX_ABANDON_ERROR_MESSAGE_BYTES,
        MAX_BACKEND_SESSION_ID_BYTES, MAX_SESSION_ID_CHARS, MAX_WORKER_ID_CHARS, WorkerApiConfig,
        database_error, record_rpc_result, validate_abandon_error_message,
        validate_backend_session_id, validate_session_id, validate_worker_id,
    };
    use crate::metrics::REQUESTS;

    const VALID: WorkerApiConfig = WorkerApiConfig {
        default_lock_duration_seconds: 300,
        max_lock_duration_seconds: 3600,
        max_tee_claim_age_seconds: 7200,
        max_zk_claim_age_seconds: 10_800,
    };

    #[test]
    fn worker_api_config_new_accepts_valid_durations() {
        assert_eq!(WorkerApiConfig::new(300, 3600, 7200, 10_800), VALID);
    }

    #[test]
    fn worker_api_config_default_is_valid() {
        let config = WorkerApiConfig::default();

        config.validate();
        assert_eq!(
            config.max_tee_claim_age_seconds,
            WorkerApiConfig::DEFAULT_MAX_TEE_CLAIM_AGE_SECONDS
        );
        assert_eq!(
            config.max_zk_claim_age_seconds,
            WorkerApiConfig::DEFAULT_MAX_ZK_CLAIM_AGE_SECONDS
        );
    }

    #[test]
    fn worker_api_config_validate_accepts_equal_bounds() {
        WorkerApiConfig {
            default_lock_duration_seconds: 3600,
            max_lock_duration_seconds: 3600,
            max_tee_claim_age_seconds: 3600,
            max_zk_claim_age_seconds: 3600,
        }
        .validate();
    }

    #[test]
    #[should_panic(expected = "default lock duration must not exceed max lock duration")]
    fn worker_api_config_validate_rejects_default_greater_than_max() {
        WorkerApiConfig { default_lock_duration_seconds: 3601, ..VALID }.validate();
    }

    #[test]
    #[should_panic(expected = "default lock duration must be greater than zero")]
    fn worker_api_config_validate_rejects_zero_default_lock_duration() {
        WorkerApiConfig { default_lock_duration_seconds: 0, ..VALID }.validate();
    }

    #[test]
    #[should_panic(expected = "max TEE claim age must be greater than zero")]
    fn worker_api_config_validate_rejects_zero_tee_claim_age() {
        WorkerApiConfig { max_tee_claim_age_seconds: 0, ..VALID }.validate();
    }

    #[test]
    #[should_panic(expected = "max ZK claim age must be greater than zero")]
    fn worker_api_config_validate_rejects_zero_zk_claim_age() {
        WorkerApiConfig { max_zk_claim_age_seconds: 0, ..VALID }.validate();
    }

    #[test]
    #[should_panic(expected = "max lock duration must not exceed max TEE claim age")]
    fn worker_api_config_validate_rejects_max_lock_greater_than_tee_claim_age() {
        WorkerApiConfig { max_tee_claim_age_seconds: 3599, ..VALID }.validate();
    }

    #[test]
    #[should_panic(expected = "max lock duration must not exceed max ZK claim age")]
    fn worker_api_config_validate_rejects_max_lock_greater_than_zk_claim_age() {
        WorkerApiConfig { max_zk_claim_age_seconds: 3599, ..VALID }.validate();
    }

    #[test]
    #[should_panic(expected = "max lock duration must not exceed max ZK claim age")]
    fn worker_api_config_new_validates() {
        let _ = WorkerApiConfig::new(300, 3600, 7200, 1800);
    }

    #[test]
    fn database_error_redacts_underlying_error_details() {
        let err = database_error(
            "get_proof",
            "error returned from database: relation \"proof_requests\" does not exist (host=10.0.0.5)",
        );
        assert_eq!(err.code(), ErrorCode::InternalError.code());
        assert_eq!(err.message(), INTERNAL_DATABASE_ERROR_MESSAGE);
        assert!(err.data().is_none());
        assert!(!err.message().contains("proof_requests"));
        assert!(!err.message().contains("10.0.0.5"));
    }

    #[test]
    fn validate_session_id_enforces_non_empty_and_length_bounds() {
        let id = Uuid::new_v4();
        assert_eq!(validate_session_id(&id.to_string().to_uppercase()).unwrap(), id.to_string());
        assert_eq!(
            validate_session_id(&"s".repeat(MAX_SESSION_ID_CHARS)).unwrap().len(),
            MAX_SESSION_ID_CHARS
        );

        for invalid in ["", "   ", "\t\n", &"s".repeat(MAX_SESSION_ID_CHARS + 1)] {
            let err = validate_session_id(invalid).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidParams.code());
        }
    }

    #[test]
    fn validate_worker_id_enforces_non_empty_and_length_bounds() {
        assert!(validate_worker_id("worker-1").is_ok());
        assert!(validate_worker_id(&"w".repeat(MAX_WORKER_ID_CHARS)).is_ok());

        for invalid in ["", "   ", "\n\t", &"w".repeat(MAX_WORKER_ID_CHARS + 1)] {
            let err = validate_worker_id(invalid).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidParams.code());
        }
    }

    #[test]
    fn validate_backend_session_id_enforces_non_empty_and_byte_bounds() {
        assert!(validate_backend_session_id("sp1-req-123").is_ok());
        assert!(validate_backend_session_id(&"b".repeat(MAX_BACKEND_SESSION_ID_BYTES)).is_ok());

        for invalid in ["", "   ", &"b".repeat(MAX_BACKEND_SESSION_ID_BYTES + 1)] {
            let err = validate_backend_session_id(invalid).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidParams.code());
        }
    }

    #[test]
    fn validate_abandon_error_message_enforces_byte_bound() {
        assert!(validate_abandon_error_message("").is_ok());
        assert!(
            validate_abandon_error_message(&"e".repeat(MAX_ABANDON_ERROR_MESSAGE_BYTES)).is_ok()
        );

        let err = validate_abandon_error_message(&"e".repeat(MAX_ABANDON_ERROR_MESSAGE_BYTES + 1))
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidParams.code());
    }

    #[test]
    fn record_rpc_result_emits_uniform_bounded_request_labels() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let ok: jsonrpsee::core::RpcResult<()> = Ok(());

        metrics::with_local_recorder(&recorder, || {
            record_rpc_result("Heartbeat", std::time::Instant::now(), &ok);
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(
            snapshot.iter().find_map(|(ck, _, _, value)| {
                if ck.kind() != MetricKind::Counter || ck.key().name() != REQUESTS {
                    return None;
                }
                let labels: Vec<_> =
                    ck.key().labels().map(|label| (label.key(), label.value())).collect();
                assert_eq!(
                    labels,
                    [("method", "Heartbeat"), ("success", "true"), ("status_code", "OK")],
                );
                match value {
                    DebugValue::Counter(value) => Some(*value),
                    _ => None,
                }
            }),
            Some(1),
        );
    }
}
