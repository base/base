//! ZK proving abstraction used by the host worker.

use alloy_primitives::B256;
use async_trait::async_trait;
use base_prover_service_protocol::{
    ProofJob, ProofResult, SnarkPlonkProofRequest, ZkBackend, ZkProofRequest,
};
use chrono::{DateTime, Utc};
use thiserror::Error;

/// Concrete ZK proof request claimed from the prover service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZkProofRequestKind {
    /// Request for a compressed ZK proof.
    Compressed(ZkProofRequest),
    /// Request for a PLONK SNARK proof.
    SnarkPlonk(SnarkPlonkProofRequest),
}

impl ZkProofRequestKind {
    /// Returns the first L2 block number covered by this request.
    pub const fn start_block_number(&self) -> u64 {
        match self {
            Self::Compressed(request) => request.start_block_number,
            Self::SnarkPlonk(request) => request.proof.start_block_number,
        }
    }

    /// Returns the number of consecutive L2 blocks to prove.
    pub const fn number_of_blocks_to_prove(&self) -> u64 {
        match self {
            Self::Compressed(request) => request.number_of_blocks_to_prove,
            Self::SnarkPlonk(request) => request.proof.number_of_blocks_to_prove,
        }
    }

    /// Returns the proving backend selected for this request.
    pub const fn zk_backend(&self) -> ZkBackend {
        match self {
            Self::Compressed(request) => request.zk_backend,
            Self::SnarkPlonk(request) => request.proof.zk_backend,
        }
    }
}

/// Completed backend session(s) to download and verify for a claimed ZK proof job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZkDownloadRequest {
    /// Download and verify a compressed (STARK) range proof.
    Compressed {
        /// Requested range proof parameters.
        request: ZkProofRequest,
        /// Completed range backend session identifier.
        backend_session_id: String,
    },
    /// Download and verify a PLONK aggregation (SNARK) proof.
    SnarkPlonk {
        /// Requested SNARK proof parameters.
        request: SnarkPlonkProofRequest,
        /// Completed SNARK backend session identifier.
        backend_session_id: String,
        /// Completed range backend session identifier aggregated into this SNARK.
        range_backend_session_id: String,
        /// Expected 32-byte aggregation journal digest persisted at SNARK submission, if available.
        ///
        /// When present, PLONK download verifies directly against this digest without re-fetching
        /// the range proof artifact.
        expected_journal_digest: Option<B256>,
    },
}

impl ZkDownloadRequest {
    /// Returns the completed backend session identifier whose proof artifact is downloaded.
    pub fn backend_session_id(&self) -> &str {
        match self {
            Self::Compressed { backend_session_id, .. }
            | Self::SnarkPlonk { backend_session_id, .. } => backend_session_id,
        }
    }
}

/// Backend proving session returned by a stage submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmittedBackendSession {
    /// Backend-issued proving session identifier.
    pub backend_session_id: String,
    /// Expected 32-byte journal digest committed by this stage's proof, when known at submission.
    pub expected_journal_digest: Option<B256>,
}

impl SubmittedBackendSession {
    /// Creates a submitted session without a precomputed expected journal digest.
    pub const fn new(backend_session_id: String) -> Self {
        Self { backend_session_id, expected_journal_digest: None }
    }
}

/// One prover-service job attempt: a requeue of a proof request row.
///
/// A requeue increments `retry_count`, and deleting and resubmitting a request creates a new row
/// with a new `created_at`, so either starts a new job attempt. Reclaiming an expired lock or a
/// worker restart changes neither, so the claim stays on the same job attempt. A server that
/// predates `retry_count` reports `0`, so only `created_at` tells its job attempts apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProofJobAttempt {
    /// Time the proof request row was created.
    pub created_at: DateTime<Utc>,
    /// Number of times the proof request row was requeued.
    pub retry_count: u32,
}

impl From<&ProofJob> for ProofJobAttempt {
    fn from(job: &ProofJob) -> Self {
        Self { created_at: job.created_at, retry_count: job.retry_count }
    }
}

/// Current state of a backend proving session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZkSessionState {
    /// The backend session is still running.
    Running,
    /// The backend session completed successfully and the proof can be downloaded.
    Completed,
    /// The backend session failed with the given reason.
    Failed(String),
    /// The backend has no record of the session id.
    NotFound,
}

/// Errors raised while generating a ZK proof.
#[derive(Debug, Error)]
pub enum ZkProverError {
    /// ZK proving is not yet implemented for this prover.
    #[error("zk proving is not yet implemented")]
    Unimplemented,
    /// The backend session failed before proof download.
    #[error("backend session {backend_session_id} failed: {reason}")]
    BackendSessionFailed {
        /// Backend proving session identifier.
        backend_session_id: String,
        /// Backend-provided failure reason.
        reason: String,
    },
    /// The backend has no record of the expected session.
    #[error("backend session {backend_session_id} not found")]
    BackendSessionNotFound {
        /// Backend proving session identifier.
        backend_session_id: String,
    },
    /// The proof of a completed backend session could not be downloaded, for example because
    /// the backend purged its artifact.
    ///
    /// The worker marks the session for resubmission and abandons the job so the next claim
    /// generates fresh proving work without reusing this backend session.
    #[error("backend session {backend_session_id} proof download failed: {source}")]
    BackendDownloadFailed {
        /// Backend proving session identifier.
        backend_session_id: String,
        /// Underlying download error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The downloaded proof of a completed backend session failed pre-submission verification.
    ///
    /// The worker marks the session for resubmission and abandons the job so the next claim
    /// generates fresh proving work without reusing this backend session.
    #[error("backend session {backend_session_id} proof verification failed: {source}")]
    Verification {
        /// Backend proving session identifier.
        backend_session_id: String,
        /// Underlying verification error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The proving backend selected by the request is not configured on this host.
    #[error("zk backend {backend} is not configured on this host")]
    UnsupportedBackend {
        /// Backend requested by the proof job.
        backend: ZkBackend,
    },
    /// The proving backend failed to produce a proof.
    #[error("zk proving backend failed")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// Recording or reading backend session state via the prover service failed.
    #[error("zk session tracking failed")]
    Session(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Drives a single ZK proving job on a backend.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ZkProver: Send + Sync + std::fmt::Debug {
    /// Submit the range (STARK) proof to the backend and return its backend session id.
    ///
    /// Every job's first stage is a compressed range proof; SNARK aggregation (when required) is
    /// driven separately via [`ZkProver::submit_next`]. `job_attempt` identifies the claimed
    /// prover-service job attempt, so a backend that derives its own ids can start fresh ones for
    /// each job attempt. When `resubmit_after` is `Some`, it carries the previous backend session
    /// id that was rejected (for example after verification or download failure) so deterministic-id
    /// backends skip past it instead of reusing the same completed proof.
    async fn submit(
        &self,
        request: &ZkProofRequest,
        request_session_id: &str,
        job_attempt: &ProofJobAttempt,
        resubmit_after: Option<String>,
    ) -> Result<String, ZkProverError>;

    /// Submit the next proof stage for a completed prior stage, returning its backend session id.
    ///
    /// Implementations should be idempotent for a given `(request_session_id, job_attempt,
    /// completed_backend_session_id)` where the backend supports it; backends whose provider
    /// assigns the session id (e.g. the SP1 Network) cannot, and document the deviation.
    /// Implementations that download the completed stage's proof should report a failed download
    /// as [`ZkProverError::BackendDownloadFailed`] and a verification failure as
    /// [`ZkProverError::Verification`]. When `resubmit_after` is `Some`, deterministic-id backends
    /// should skip past that previously rejected backend session id.
    async fn submit_next(
        &self,
        _request: &SnarkPlonkProofRequest,
        _request_session_id: &str,
        _job_attempt: &ProofJobAttempt,
        _completed_backend_session_id: &str,
        _resubmit_after: Option<String>,
    ) -> Result<SubmittedBackendSession, ZkProverError> {
        Err(ZkProverError::Unimplemented)
    }

    /// Poll the backend session, returning its current state.
    async fn poll(&self, backend_session_id: &str) -> Result<ZkSessionState, ZkProverError>;

    /// Request cancellation of a running backend session.
    async fn cancel(&self, _backend_session_id: &str) -> Result<(), ZkProverError> {
        Err(ZkProverError::Unimplemented)
    }

    /// Download and verify the completed proof for a backend session against its request.
    ///
    /// Implementations should report a failed artifact fetch as
    /// [`ZkProverError::BackendDownloadFailed`] and a proof that fails verification as
    /// [`ZkProverError::Verification`].
    async fn download(&self, request: &ZkDownloadRequest) -> Result<ProofResult, ZkProverError>;
}
