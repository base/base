#![doc = include_str!("../README.md")]

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;

mod claimed_job;
pub use claimed_job::{
    ClaimedProofJobHandler, ClaimedProofJobMetadata, ClaimedProofJobMetadataError,
};

mod heartbeat;
pub use heartbeat::{
    ASSUMED_DEFAULT_WORKER_LOCK_DURATION_SECONDS, ClaimLease, DEFAULT_WORKER_HEARTBEAT_INTERVAL,
    DEFAULT_WORKER_HEARTBEAT_LOCK_DURATION_SECONDS,
    DEFAULT_WORKER_MAX_CONSECUTIVE_HEARTBEAT_FAILURES, DELIVERY_HEARTBEAT_RETRY_FLOOR,
    DeliveryRenewalStop, MIN_WORKER_HEARTBEAT_INTERVAL, WorkerHeartbeat, WorkerHeartbeatConfig,
};

mod job_discovery;
pub use job_discovery::{
    DEFAULT_JOB_DISCOVERY_LOCK_DURATION_SECONDS, DEFAULT_JOB_DISCOVERY_MAX_CONCURRENT_JOBS,
    DEFAULT_JOB_DISCOVERY_POLL_INTERVAL, JobClaimFilter, JobDiscovery, JobDiscoveryConfig,
    JobDiscoveryPollOutcome, JobDiscoveryTask, MIN_JOB_DISCOVERY_POLL_INTERVAL, ZK_PROOF_TYPES,
};

mod proof_submitter;
pub use proof_submitter::{ProofSubmitter, ProofSubmitterError};

mod task;
pub use task::{
    DEFAULT_MAX_DELIVERY_LEASE_RENEWAL, DEFAULT_MAX_PENDING_SUBMISSIONS,
    DEFAULT_SUBMISSION_SHUTDOWN_GRACE, ProofGeneration, ProofTaskController,
};
