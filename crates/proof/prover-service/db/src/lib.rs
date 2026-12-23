#![doc = include_str!("../README.md")]

mod config;
pub use config::DatabaseConfig;

mod conversions;
pub use conversions::ConversionError;

mod migrations;
pub use migrations::{MigrationError, ProverServiceMigrator};

mod models;
pub use models::{
    AbandonProofJob, AbandonProofOutcome, ApiProofType, CancelProofRequestOutcome, ClaimAuth,
    ClaimProofJob, CompleteClaimedProofJob, CreateProofRequest, CreateProofRequestError,
    CreateProofRequestOutcome, CreateProofRequestValidationError, DeleteProofRequestOutcome,
    DerivedProofRequestFields, FailExpiredProofJobs, HeartbeatOutcome, HeartbeatProofJob,
    JobLockState, ProofJob, ProofJobStatus, ProofRequest, ProofRequestListItem, ProofRequestPage,
    ProofSession, ProofStatus, ProofType, RecordSessionOutcome, RetryOutcome, SessionStatus,
    SessionType, SubmitProofOutcome, TeeKind, WorkerSessionUpsert, ZkVmKind, canonical_session_id,
};

mod repo;
pub use repo::ProofRequestRepo;
