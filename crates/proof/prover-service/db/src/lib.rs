#![doc = include_str!("../README.md")]

mod config;
pub use config::DatabaseConfig;

mod conversions;
pub use conversions::ConversionError;

mod models;
pub use models::{
    AbandonProofJob, AbandonProofOutcome, ApiProofType, CancelProofRequestOutcome, ClaimAuth,
    ClaimProofJob, CompleteClaimedProofJob, CreateProofRequest, CreateProofRequestError,
    CreateProofRequestOutcome, CreateProofRequestValidationError, DeleteProofRequestOutcome,
    DerivedProofRequestFields, FailExpiredProofJobs, HeartbeatOutcome, HeartbeatProofJob,
    JobLockState, ProofJob, ProofJobStatus, ProofRequest, ProofRequestListItem, ProofRequestPage,
    ProofSession, ProofStatus, ProofType, ProofTypeQueueStats, PruneTerminalProofRequests,
    RecordSessionOutcome, SessionStatus, SessionType, SubmitProofOutcome, TeeKind,
    WorkerSessionUpsert, ZkVmKind, canonical_session_id,
};

mod repo;
pub use repo::ProofRequestRepo;
