#![doc = include_str!("../README.md")]

#[cfg(any(feature = "rpc-server", feature = "rpc-client"))]
mod api;
#[cfg(feature = "rpc-client")]
pub use api::{ProverRequesterApiClient, ProverWorkerApiClient};
#[cfg(feature = "rpc-server")]
pub use api::{ProverRequesterApiServer, ProverWorkerApiServer};

mod session;
pub use session::ProofSessionId;

mod types;
pub use types::{
    AbandonProofRequest, AbandonProofResponse, BackendSession, BackendSessionState,
    CancelProofRequest, DeleteProofRequest, DeleteProofsByTeeSignerRequest,
    ERROR_FAILED_PRECONDITION, ERROR_NOT_FOUND, ERROR_PROOF_CANCELLED, ERROR_RESOURCE_EXHAUSTED,
    ERROR_UNAVAILABLE, ExecutionStats, GetNextProofRequest, GetNextProofResponse, GetProofRequest,
    GetProofResponse, GetProofSessionRequest, GetProofSessionResponse, HeartbeatRequest,
    HeartbeatResponse, ListProofsRequest, ListProofsResponse, PROOF_REQUEST_CANCELLED_MESSAGE,
    PROOF_REQUEST_NOT_FOUND_MESSAGE, ProofJob, ProofJobStatus, ProofRequest,
    ProofRequestIdCollisionMessage, ProofRequestKind, ProofResult, ProofStatus, ProofSummary,
    ProofType, ProveBlockRangeRequest, ProveBlockRangeResponse, RecordProofSessionRequest,
    RecordProofSessionResponse, SessionType, SnarkPlonkProofRequest, SnarkPlonkProofResult,
    TeeKind, TeeProofRequest, TeeProofResult, WorkerSubmitProofRequest, WorkerSubmitProofResponse,
    ZkBackend, ZkProofRequest, ZkProofResult, ZkRangeError, ZkVm,
};
