//! JSON-RPC server implementation for the prover service.

use std::fmt;

use base_prover_service_db::{ClaimProofJob, ProofRequestRepo};
use base_prover_service_protocol::{
    CancelProofRequest, DeleteProofRequest, DeleteProofsByTeeSignerRequest,
    DeleteStaleTeeProofsRequest, GetProofRequest, GetProofResponse, ListProofsRequest,
    ListProofsResponse, ProveBlockRangeRequest, ProveBlockRangeResponse, ProverRequesterApiServer,
};
use jsonrpsee::{
    core::{RpcResult, async_trait},
    types::{ErrorCode, ErrorObjectOwned},
};

use crate::WorkerQueueConfig;

mod cancel_proof_request;
mod delete_proof_request;
mod get_proof;
mod list_proofs;
mod prove_block_range;
mod worker_api;

const ERROR_NOT_FOUND: i32 = -32004;
const ERROR_UNAVAILABLE: i32 = -32014;
const ERROR_RESOURCE_EXHAUSTED: i32 = -32016;
const ERROR_FAILED_PRECONDITION: i32 = -32017;
const ERROR_PROOF_CANCELLED: i32 = -32018;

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

    /// Checks the tuning invariants without panicking.
    ///
    /// # Errors
    ///
    /// Returns a static message describing the violated bound.
    pub const fn check(&self) -> Result<(), &'static str> {
        if self.default_lock_duration_seconds == 0 {
            return Err("default lock duration must be greater than zero");
        }
        if self.default_lock_duration_seconds > self.max_lock_duration_seconds {
            return Err("default lock duration must not exceed max lock duration");
        }
        if self.max_tee_claim_age_seconds == 0 {
            return Err("max TEE claim age must be greater than zero");
        }
        if self.max_zk_claim_age_seconds == 0 {
            return Err("max ZK claim age must be greater than zero");
        }
        if self.max_lock_duration_seconds > self.max_tee_claim_age_seconds {
            return Err("max lock duration must not exceed max TEE claim age");
        }
        if self.max_lock_duration_seconds > self.max_zk_claim_age_seconds {
            return Err("max lock duration must not exceed max ZK claim age");
        }
        Ok(())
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
        if let Err(msg) = self.check() {
            panic!("{}", msg);
        }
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

impl ServerConfig {
    /// Validates server and worker-queue invariants before binding listeners or connecting to the
    /// database.
    ///
    /// # Errors
    ///
    /// Returns an error if `max_proof_retries` is negative, [`WorkerApiConfig::check`] fails,
    /// `worker_queue.reclaim_attempts` or `worker_queue.reaper_batch_size` is zero, or
    /// `worker_queue.abandon_cooldown_base_seconds` exceeds
    /// [`ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS`].
    pub fn validate(&self) -> eyre::Result<()> {
        if self.max_proof_retries < 0 {
            eyre::bail!("max_proof_retries must be non-negative");
        }
        if let Err(msg) = self.worker.check() {
            eyre::bail!("{msg}");
        }
        if self.worker_queue.reclaim_attempts == 0 {
            eyre::bail!("worker_queue.reclaim_attempts must be greater than 0");
        }
        if self.worker_queue.reaper_batch_size == 0 {
            eyre::bail!("worker_queue.reaper_batch_size must be greater than 0");
        }
        if self.worker_queue.abandon_cooldown_base_seconds
            > ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS
        {
            eyre::bail!(
                "worker_queue.abandon_cooldown_base_seconds must not exceed {}",
                ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS
            );
        }
        Ok(())
    }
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

    async fn delete_stale_tee_proofs(
        &self,
        request: DeleteStaleTeeProofsRequest,
    ) -> RpcResult<u64> {
        self.delete_stale_tee_proofs_impl(request).await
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

fn record_worker_rpc_result<T>(
    method: &str,
    start: std::time::Instant,
    result: &RpcResult<T>,
    worker_id: &str,
) {
    let (success, status_code) = match result {
        Ok(_) => (true, "OK"),
        Err(error) => (false, rpc_status_code_str(error.code())),
    };
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    crate::metrics::inc_worker_requests(method, success, status_code, worker_id);
    crate::metrics::record_response_latency(method, success, elapsed_ms);
}

#[cfg(test)]
mod tests {
    use super::{ClaimProofJob, ServerConfig, WorkerApiConfig, WorkerQueueConfig};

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
    fn server_config_validate_accepts_defaults_and_rejects_invalid_fields() {
        let valid = ServerConfig {
            max_proof_retries: 0,
            worker: WorkerApiConfig::default(),
            worker_queue: WorkerQueueConfig::default(),
        };
        valid.validate().expect("default server config should be valid");

        let mut negative_retries = valid;
        negative_retries.max_proof_retries = -1;
        assert!(negative_retries.validate().is_err());

        let mut invalid_worker = valid;
        invalid_worker.worker.default_lock_duration_seconds = 0;
        assert!(invalid_worker.validate().is_err());

        let mut zero_reclaim = valid;
        zero_reclaim.worker_queue.reclaim_attempts = 0;
        assert!(zero_reclaim.validate().is_err());

        let mut zero_batch = valid;
        zero_batch.worker_queue.reaper_batch_size = 0;
        assert!(zero_batch.validate().is_err());

        let mut excessive_cooldown = valid;
        excessive_cooldown.worker_queue.abandon_cooldown_base_seconds =
            ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS + 1;
        assert!(excessive_cooldown.validate().is_err());
    }
}
