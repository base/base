//! JSON-RPC request and response types for the shared prover service protocol.

use std::{collections::HashMap, fmt, num::NonZeroU64};

use alloy_primitives::{Address, B256, Bytes};
use base_proof_primitives::{ProofRequest as PrimitiveProofRequest, Proposal};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// JSON-RPC error message returned when a proof request session cannot be found.
pub const PROOF_REQUEST_NOT_FOUND_MESSAGE: &str = "Proof request not found";

/// Failure message stored when a proof request is cancelled.
pub const PROOF_REQUEST_CANCELLED_MESSAGE: &str = "Proof request cancelled by requester";

/// JSON-RPC error message returned when a session id is reused for a different request.
#[derive(Debug, Clone, Copy)]
pub struct ProofRequestIdCollisionMessage;

impl ProofRequestIdCollisionMessage {
    /// Builds the proof request id collision message for the mismatched field.
    pub fn for_field(session_id: impl fmt::Display, field: &str) -> String {
        format!("session_id {session_id} already exists with a different {field}")
    }
}

/// Default JSON-RPC body size limits for the prover service protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcBodyLimits;

impl RpcBodyLimits {
    /// Default maximum body size for metadata-only JSON-RPC payloads (1 `MiB`).
    pub const DEFAULT_METADATA_MAX_BODY_BYTES: u32 = 1024 * 1024;
    /// Default maximum body size for proof-bearing JSON-RPC payloads (32 `MiB`).
    pub const DEFAULT_PROOF_MAX_BODY_BYTES: u32 = 32 * 1024 * 1024;
}

/// Type of proof requested from the prover service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "VARCHAR", rename_all = "snake_case")
)]
pub enum ProofType {
    /// Compressed ZK proof.
    Compressed,
    /// PLONK SNARK proof.
    SnarkPlonk,
    /// Trusted execution environment proof.
    Tee,
}

impl ProofType {
    /// Returns the canonical wire and database representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compressed => "compressed",
            Self::SnarkPlonk => "snark_plonk",
            Self::Tee => "tee",
        }
    }
}

impl fmt::Display for ProofType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Trusted execution environment implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "VARCHAR", rename_all = "snake_case")
)]
pub enum TeeKind {
    /// AWS Nitro Enclaves.
    AwsNitro,
}

impl TeeKind {
    /// Returns the canonical wire and database representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AwsNitro => "aws_nitro",
        }
    }
}

impl fmt::Display for TeeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// ZK virtual machine implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "VARCHAR", rename_all = "snake_case")
)]
pub enum ZkVm {
    /// Succinct SP1.
    Sp1,
}

impl ZkVm {
    /// Returns the canonical wire and database representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sp1 => "sp1",
        }
    }
}

impl fmt::Display for ZkVm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// ZK proving backend that executes a proof request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZkBackend {
    /// Local SP1 execution statistics without proof bytes.
    DryRun,
    /// Self-hosted SP1 cluster.
    #[default]
    Cluster,
    /// Succinct SP1 prover network.
    Network,
}

impl ZkBackend {
    /// Returns the canonical wire and database representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DryRun => "dry_run",
            Self::Cluster => "cluster",
            Self::Network => "network",
        }
    }
}

impl fmt::Display for ZkBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<&str> for ZkBackend {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "dry_run" => Ok(Self::DryRun),
            "cluster" => Ok(Self::Cluster),
            "network" => Ok(Self::Network),
            other => Err(format!("Unknown ZK backend: {other}")),
        }
    }
}

/// Status of a submitted proof request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofStatus {
    /// Proof request is queued.
    Queued,
    /// Proof request is running.
    Running,
    /// Proof request completed successfully.
    Succeeded,
    /// Proof request failed.
    Failed,
}

/// Status of a worker-owned proof job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "VARCHAR", rename_all = "SCREAMING_SNAKE_CASE")
)]
pub enum ProofJobStatus {
    /// Proof job is pending and not currently claimed by a worker.
    Pending,
    /// Proof job is currently claimed by a worker.
    Claimed,
    /// Proof job completed successfully.
    Succeeded,
    /// Proof job failed.
    Failed,
}

/// Order in which workers claim queued proof jobs.
///
/// Workers claim every pending [`ClaimPriority::Normal`] job of a proof type
/// before any [`ClaimPriority::Backfill`] job, then order by start block within
/// each priority.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimPriority {
    /// Proof needed for normal forward progress, such as a new proposal.
    #[default]
    Normal,
    /// Best-effort proof that repairs existing state and may wait behind normal jobs.
    Backfill,
}

impl ClaimPriority {
    /// Returns `true` for [`ClaimPriority::Normal`], the value omitted on the wire.
    pub const fn is_normal(&self) -> bool {
        matches!(self, Self::Normal)
    }

    /// Stored `proof_requests.claim_priority` value. Workers claim lower ranks
    /// first; migration 021 defaults the column to [`ClaimPriority::Normal`]'s rank.
    pub const fn rank(self) -> i16 {
        match self {
            Self::Normal => 0,
            Self::Backfill => 1,
        }
    }

    /// Inverse of [`ClaimPriority::rank`]; `None` for a rank with no priority.
    pub const fn from_rank(rank: i16) -> Option<Self> {
        match rank {
            0 => Some(Self::Normal),
            1 => Some(Self::Backfill),
            _ => None,
        }
    }

    /// Lowercase name, matching the wire encoding; used as a metric label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Backfill => "backfill",
        }
    }
}

/// Request to prove a block range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProveBlockRangeRequest {
    /// Proof request payload.
    pub proof: ProofRequest,
    /// Whether an existing failed session may be atomically requeued.
    ///
    /// Defaults to `true` when omitted for compatibility with clients that
    /// predate explicit failed-session retry control.
    #[serde(default = "ProveBlockRangeRequest::default_retry_failed")]
    pub retry_failed: bool,
    /// Worker claim priority for a newly queued or requeued request.
    ///
    /// Omitted when [`ClaimPriority::Normal`] so servers that predate the field
    /// accept the request, and defaults to normal when a client omits it.
    #[serde(default, skip_serializing_if = "ClaimPriority::is_normal")]
    pub priority: ClaimPriority,
}

impl ProveBlockRangeRequest {
    /// Returns the legacy failed-session retry behavior used when the wire
    /// request omits `retry_failed`.
    pub const fn default_retry_failed() -> bool {
        true
    }
}

/// Response returned after a prove-block-range request is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProveBlockRangeResponse {
    /// Accepted client-supplied session identifier.
    pub session_id: String,
}

/// Request to cancel a queued or running proof request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelProofRequest {
    /// Proof session identifier.
    pub session_id: String,
}

/// Request to delete a completed proof request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteProofRequest {
    /// Proof session identifier.
    pub session_id: String,
    /// Optional terminal status the caller observed before requesting deletion.
    ///
    /// Optional for rolling-upgrade compatibility with older callers and manual
    /// administrative deletes (such as `basectl`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_status: Option<ProofStatus>,
    /// Optional opaque monotonic generation token the caller observed before requesting deletion.
    ///
    /// Optional for rolling-upgrade compatibility with older callers and manual
    /// administrative deletes (such as `basectl`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<u64>,
}

/// Request to delete completed TEE proofs produced by one signer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteProofsByTeeSignerRequest {
    /// TEE signer whose completed proof requests should be deleted.
    pub tee_signer: Address,
}

/// Request to delete stale TEE proof requests for one proposer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteStaleTeeProofsRequest {
    /// Proposer address whose stale TEE proof requests should be deleted.
    pub proposer: Address,
    /// Inclusive lower bound on `claimed_l2_block_number`, preserving historical
    /// already-submitted proofs below the failing target.
    pub min_l2_block_number: u64,
    /// Inclusive upper bound on `l1_origin_number`; stale TEE requests at or below
    /// this L1 block are deleted.
    pub max_l1_origin_number: u64,
}

/// Submitted proof request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRequest {
    /// Client-provided idempotency key.
    pub session_id: String,
    /// Proof request details.
    pub request: ProofRequestKind,
}

/// Concrete proof request variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "proof_type", content = "payload", rename_all = "snake_case")]
pub enum ProofRequestKind {
    /// Request a compressed ZK proof.
    Compressed(ZkProofRequest),
    /// Request a PLONK SNARK proof.
    SnarkPlonk(SnarkPlonkProofRequest),
    /// Request a TEE proof.
    Tee(TeeProofRequest),
}

/// ZK proof request parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZkProofRequest {
    /// L2 block immediately before the range to prove.
    pub start_block_number: u64,
    /// Nonzero number of consecutive L2 blocks to prove.
    ///
    /// Must be a multiple of `intermediate_block_interval`, and its sum with
    /// `start_block_number` must fit in `u64`.
    pub number_of_blocks_to_prove: u64,
    /// Optional sequencing window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence_window: Option<u64>,
    /// Optional L1 head hash used for witness generation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub l1_head: Option<B256>,
    /// L2 block used to pin the upgrade schedule; defaults to the claimed block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_l2_block_number: Option<u64>,
    /// Number of L2 blocks between two intermediate output roots of the game being proven.
    ///
    /// `number_of_blocks_to_prove` must be a nonzero multiple of it.
    pub intermediate_block_interval: NonZeroU64,
    /// ZK virtual machine implementation to use.
    pub zk_vm: ZkVm,
    /// Proving backend that should execute this request.
    ///
    /// Defaults to [`ZkBackend::Cluster`] when omitted so older clients keep working.
    #[serde(default)]
    pub zk_backend: ZkBackend,
}

/// Invalid block range in a ZK proof request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ZkRangeError {
    /// The range contains no blocks.
    #[error("number_of_blocks_to_prove must be greater than zero")]
    EmptyRange,
    /// The inclusive end block exceeds the block number limit.
    #[error(
        "start block {start_block_number} plus block count {number_of_blocks_to_prove} overflows u64"
    )]
    EndBlockOverflow {
        /// Starting block number.
        start_block_number: u64,
        /// Requested block count.
        number_of_blocks_to_prove: u64,
    },
    /// The block count is not a multiple of the intermediate block interval.
    #[error(
        "block count {number_of_blocks_to_prove} must be a multiple of intermediate block interval {intermediate_block_interval}"
    )]
    MisalignedRange {
        /// Requested block count.
        number_of_blocks_to_prove: u64,
        /// Required block interval.
        intermediate_block_interval: NonZeroU64,
    },
}

impl ZkProofRequest {
    /// Validates the proof range and returns its inclusive end block.
    pub fn validate_range(&self) -> Result<u64, ZkRangeError> {
        if self.number_of_blocks_to_prove == 0 {
            return Err(ZkRangeError::EmptyRange);
        }
        if !self.number_of_blocks_to_prove.is_multiple_of(self.intermediate_block_interval.get()) {
            return Err(ZkRangeError::MisalignedRange {
                number_of_blocks_to_prove: self.number_of_blocks_to_prove,
                intermediate_block_interval: self.intermediate_block_interval,
            });
        }
        self.start_block_number.checked_add(self.number_of_blocks_to_prove).ok_or(
            ZkRangeError::EndBlockOverflow {
                start_block_number: self.start_block_number,
                number_of_blocks_to_prove: self.number_of_blocks_to_prove,
            },
        )
    }
}

/// PLONK SNARK proof request parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnarkPlonkProofRequest {
    /// Underlying ZK proof request.
    pub proof: ZkProofRequest,
    /// On-chain prover address.
    pub prover_address: Address,
}

/// Trusted execution environment proof request parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeeProofRequest {
    /// Underlying TEE proof request.
    pub proof: PrimitiveProofRequest,
    /// Trusted execution environment implementation.
    pub tee_kind: TeeKind,
}

/// Proof result payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "proof_type", content = "payload", rename_all = "snake_case")]
pub enum ProofResult {
    /// Compressed ZK proof result.
    Compressed(ZkProofResult),
    /// PLONK SNARK proof result.
    SnarkPlonk(SnarkPlonkProofResult),
    /// TEE proof result.
    Tee(TeeProofResult),
}

/// ZK proof result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZkProofResult {
    /// ZK virtual machine implementation that produced the proof.
    pub zk_vm: ZkVm,
    /// Serialized proof bytes.
    pub proof: Bytes,
    /// Local execution statistics, present for dry-run ZK results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_stats: Option<ExecutionStats>,
}

/// Local SP1 execution statistics for a dry-run ZK proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionStats {
    /// Total RISC-V instruction cycles reported by SP1.
    pub total_instruction_cycles: u64,
    /// Total SP1 gas reported by SP1.
    pub total_sp1_gas: u64,
    /// Per-section cycle tracker values reported by the range program.
    pub cycle_tracker: HashMap<String, u64>,
    /// Time spent generating the witness, in milliseconds.
    pub witness_generation_ms: u64,
    /// Time spent executing the SP1 range program, in milliseconds.
    pub execution_ms: u64,
}

/// PLONK SNARK proof result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnarkPlonkProofResult {
    /// Wrapped ZK proof result.
    pub proof: ZkProofResult,
}

/// TEE proof result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeeProofResult {
    /// Signed proposal covering the entire proven block range.
    pub aggregate_proposal: Proposal,
    /// Intermediate output roots committed by the aggregate signature.
    pub intermediate_roots: Vec<B256>,
    /// Trusted execution environment implementation that produced the proof.
    pub tee_kind: TeeKind,
    /// Signer that produced the proof, recovered host-side from the proof
    /// signature.
    pub tee_signer: Address,
}

/// Request to fetch proof status and result data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetProofRequest {
    /// Proof session identifier.
    pub session_id: String,
}

/// Proof status and result data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetProofResponse {
    /// Current proof status.
    pub status: ProofStatus,
    /// Error message when the proof failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Proof result, present only after the proof succeeds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<ProofResult>,
    /// Opaque monotonic generation token for the proof request, used to guard subsequent cleanup
    /// requests.
    ///
    /// Optional for rolling-upgrade compatibility with older servers that do not populate this
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

/// Request to list submitted proofs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListProofsRequest {
    /// Number of rows to skip.
    pub offset: u64,
    /// Maximum rows to return. Zero uses the server default.
    pub limit: u32,
    /// Optional status filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_filter: Option<ProofStatus>,
}

/// Summary of a submitted proof request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofSummary {
    /// Proof session identifier.
    pub session_id: String,
    /// Proof type.
    pub proof_type: ProofType,
    /// Current proof status.
    pub status: ProofStatus,
    /// Timestamp when the proof request was created.
    pub created_at: DateTime<Utc>,
    /// Timestamp when the proof request was last updated.
    pub updated_at: DateTime<Utc>,
    /// Timestamp when the proof request completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    /// Error message when the proof failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// TEE implementation for TEE proofs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tee_kind: Option<TeeKind>,
    /// ZK virtual machine for ZK proofs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zk_vm: Option<ZkVm>,
}

/// Response containing proof summaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListProofsResponse {
    /// Proof summaries.
    pub proofs: Vec<ProofSummary>,
    /// Total matching proof count.
    pub total_count: u64,
}

/// Worker-owned proof job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofJob {
    /// Proof session identifier.
    pub session_id: String,
    /// Current proof job status.
    pub status: ProofJobStatus,
    /// Submitted proof request.
    pub request: ProofRequest,
    /// Current attempt number.
    pub attempt: u32,
    /// Number of times the request was requeued after failing or getting stuck.
    ///
    /// Unlike `attempt`, this does not change when a worker reclaims an expired lock, so it
    /// identifies one requeue of the request together with `created_at`. Payloads from servers
    /// that predate this field decode it as `0`.
    #[serde(default)]
    pub retry_count: u32,
    /// Server-issued lock identifier, if the job is claimed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_id: Option<String>,
    /// Worker identifier, if the job is claimed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    /// Timestamp when the worker claim expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_expires_at: Option<DateTime<Utc>>,
    /// Timestamp when the job was created.
    pub created_at: DateTime<Utc>,
    /// Timestamp when the job was last updated.
    pub updated_at: DateTime<Utc>,
    /// Timestamp when the job completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    /// Error message when the job failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

/// Request to claim the next available proof job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetNextProofRequest {
    /// Worker identifier.
    pub worker_id: String,
    /// Proof type this worker can execute.
    pub proof_type: ProofType,
    /// TEE implementations this worker can execute for TEE proofs.
    #[serde(default)]
    pub tee_kinds: Vec<TeeKind>,
    /// ZK virtual machines this worker can execute for ZK proofs.
    #[serde(default)]
    pub zk_vms: Vec<ZkVm>,
    /// ZK proving backends this worker can execute for ZK proofs.
    #[serde(default)]
    pub zk_backends: Vec<ZkBackend>,
    /// Requested lock duration in seconds. Zero uses the server default.
    pub lock_duration_seconds: u32,
}

/// Response returned when a worker claims the next proof job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetNextProofResponse {
    /// Claimed proof job, if one was available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<ProofJob>,
}

/// Request to extend a proof job lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    /// Proof session identifier.
    pub session_id: String,
    /// Server-issued lock identifier for this worker claim.
    pub lock_id: String,
    /// Worker identifier.
    pub worker_id: String,
    /// Requested lock duration in seconds. Zero uses the server default.
    pub lock_duration_seconds: u32,
}

/// Response returned after a proof job heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    /// Updated proof job.
    pub job: ProofJob,
}

/// Request to abandon a claimed proof job after generation fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbandonProofRequest {
    /// Proof session identifier.
    pub session_id: String,
    /// Server-issued lock identifier for this worker claim.
    pub lock_id: String,
    /// Worker identifier.
    pub worker_id: String,
    /// Proof generation failure message.
    pub error_message: String,
}

/// Response returned after abandoning a claimed proof job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbandonProofResponse {
    /// Requeued or terminally failed proof job.
    pub job: ProofJob,
}

/// Request to submit a proof result for a proof job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSubmitProofRequest {
    /// Proof session identifier.
    pub session_id: String,
    /// Server-issued lock identifier for this worker claim.
    pub lock_id: String,
    /// Worker identifier.
    pub worker_id: String,
    /// Proof result.
    pub result: ProofResult,
}

/// Response returned after a worker proof submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSubmitProofResponse {
    /// Completed proof job.
    pub job: ProofJob,
}

/// Kind of backend session tracked for a proof job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "VARCHAR", rename_all = "SCREAMING_SNAKE_CASE")
)]
pub enum SessionType {
    /// STARK proving session.
    Stark,
    /// SNARK proving session.
    Snark,
}

/// Lifecycle state of a tracked backend session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "VARCHAR", rename_all = "SCREAMING_SNAKE_CASE")
)]
pub enum BackendSessionState {
    /// Reservation placeholder before the backend job has been submitted.
    Submitting,
    /// Backend session is actively running.
    Running,
    /// Backend session completed successfully.
    Completed,
    /// Backend session failed.
    Failed,
}

impl BackendSessionState {
    /// Whether this status represents a terminal backend session.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

/// A backend session tracked in the prover service for a proof job.
///
/// Workers record the backend-issued identifier (for example an SP1 cluster or
/// network proof id) so a restart or reclaim resumes the in-flight backend job
/// rather than re-running it. The worker itself holds no local state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendSession {
    /// Backend-specific session identifier used to resume polling.
    pub backend_session_id: String,
    /// Current backend session lifecycle state.
    pub state: BackendSessionState,
    /// Expected 32-byte journal digest committed by this session's proof, when known at submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_journal_digest: Option<B256>,
}

/// Request to look up the active backend session for a proof job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetProofSessionRequest {
    /// Proof session identifier.
    pub session_id: String,
    /// Backend session type to look up.
    pub session_type: SessionType,
}

/// Response carrying the active backend session, if one exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetProofSessionResponse {
    /// Active backend session, if one is recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<BackendSession>,
}

/// Request to record (insert or update) the backend session for a proof job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordProofSessionRequest {
    /// Proof session identifier.
    pub session_id: String,
    /// Server-issued lock identifier for this worker claim.
    pub lock_id: String,
    /// Worker identifier.
    pub worker_id: String,
    /// Backend session type being recorded.
    pub session_type: SessionType,
    /// Backend-specific session identifier to persist.
    pub backend_session_id: String,
    /// Backend session lifecycle state to persist.
    pub state: BackendSessionState,
    /// Expected 32-byte journal digest committed by this session's proof, when known at submission.
    ///
    /// When updating an existing active session, `Some(digest)` sets or replaces the stored digest
    /// and `None` clears any previously recorded digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_journal_digest: Option<B256>,
}

/// Response returned after recording a backend session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordProofSessionResponse {
    /// The recorded backend session.
    pub session: BackendSession,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use alloy_primitives::{Address, Bytes, address};
    use serde_json::json;

    use super::*;

    #[test]
    fn proof_request_serializes_as_json_rpc_payload() {
        let request = ProveBlockRangeRequest {
            proof: ProofRequest {
                session_id: "proof-session".to_owned(),
                request: ProofRequestKind::Compressed(ZkProofRequest {
                    start_block_number: 10,
                    number_of_blocks_to_prove: 20,
                    sequence_window: None,
                    l1_head: Some(B256::repeat_byte(0xab)),
                    schedule_l2_block_number: None,
                    intermediate_block_interval: NonZeroU64::new(10).unwrap(),
                    zk_vm: ZkVm::Sp1,
                    zk_backend: ZkBackend::Cluster,
                }),
            },
            retry_failed: true,
            priority: ClaimPriority::Normal,
        };

        let value = serde_json::to_value(request).expect("proof request should serialize");

        assert_eq!(
            value,
            json!({
                "proof": {
                    "session_id": "proof-session",
                    "request": {
                        "proof_type": "compressed",
                        "payload": {
                            "start_block_number": 10,
                            "number_of_blocks_to_prove": 20,
                            "l1_head": format!("{:#x}", B256::repeat_byte(0xab)),
                            "intermediate_block_interval": 10,
                            "zk_vm": "sp1",
                            "zk_backend": "cluster"
                        }
                    }
                },
                "retry_failed": true
            })
        );
    }

    #[test]
    fn proof_request_defaults_retry_failed_for_legacy_clients() {
        let request = serde_json::from_value::<ProveBlockRangeRequest>(json!({
            "proof": {
                "session_id": "proof-session",
                "request": {
                    "proof_type": "compressed",
                    "payload": {
                        "start_block_number": 10,
                        "number_of_blocks_to_prove": 20,
                        "intermediate_block_interval": 10,
                        "zk_vm": "sp1"
                    }
                }
            }
        }))
        .expect("legacy request should deserialize");

        assert!(request.retry_failed);
        assert_eq!(request.priority, ClaimPriority::Normal);
    }

    #[test]
    fn backfill_priority_round_trips_on_the_wire() {
        let request = ProveBlockRangeRequest {
            proof: ProofRequest {
                session_id: "proof-session".to_owned(),
                request: ProofRequestKind::Compressed(ZkProofRequest {
                    start_block_number: 10,
                    number_of_blocks_to_prove: 20,
                    sequence_window: None,
                    l1_head: None,
                    schedule_l2_block_number: None,
                    intermediate_block_interval: NonZeroU64::new(10).unwrap(),
                    zk_vm: ZkVm::Sp1,
                    zk_backend: ZkBackend::Cluster,
                }),
            },
            retry_failed: false,
            priority: ClaimPriority::Backfill,
        };

        let value = serde_json::to_value(&request).expect("proof request should serialize");
        assert_eq!(value["priority"], json!("backfill"));

        let decoded = serde_json::from_value::<ProveBlockRangeRequest>(value)
            .expect("proof request should deserialize");
        assert_eq!(decoded, request);
    }

    #[test]
    fn normal_priority_ranks_ahead_of_backfill() {
        assert_eq!(ClaimPriority::Normal.rank(), 0, "matches the migration 021 column default");
        assert!(ClaimPriority::Normal.rank() < ClaimPriority::Backfill.rank());
    }

    #[test]
    fn claim_priority_rank_and_name_round_trip() {
        for priority in [ClaimPriority::Normal, ClaimPriority::Backfill] {
            assert_eq!(ClaimPriority::from_rank(priority.rank()), Some(priority));
            assert_eq!(json!(priority.as_str()), serde_json::to_value(priority).unwrap());
        }
        assert_eq!(ClaimPriority::from_rank(2), None);
        assert_eq!(ClaimPriority::from_rank(-1), None);
    }

    #[test]
    fn unknown_claim_priority_is_rejected() {
        let error = serde_json::from_value::<ClaimPriority>(json!("urgent"))
            .expect_err("unknown priority should not deserialize");

        assert!(error.to_string().contains("unknown variant"));
    }

    #[test]
    fn proof_request_requires_session_id() {
        let result = serde_json::from_value::<ProofRequest>(json!({
            "request": {
                "proof_type": "compressed",
                "payload": {
                    "start_block_number": 10,
                    "number_of_blocks_to_prove": 20,
                    "intermediate_block_interval": 10,
                    "zk_vm": "sp1"
                }
            }
        }));

        assert!(result.is_err());
    }

    #[test]
    fn zk_result_omits_execution_stats_unless_present() {
        let result = ProofResult::Compressed(ZkProofResult {
            zk_vm: ZkVm::Sp1,
            proof: Bytes::from_static(&[0xab, 0xcd]),
            execution_stats: None,
        });
        let value = serde_json::to_value(result).expect("zk result should serialize");
        assert!(value["payload"].get("execution_stats").is_none());

        let result = ProofResult::Compressed(ZkProofResult {
            zk_vm: ZkVm::Sp1,
            proof: Bytes::new(),
            execution_stats: Some(ExecutionStats {
                total_instruction_cycles: 10,
                total_sp1_gas: 20,
                cycle_tracker: HashMap::from([("section".to_owned(), 30)]),
                witness_generation_ms: 40,
                execution_ms: 50,
            }),
        });
        let value = serde_json::to_value(result).expect("zk result should serialize");
        assert_eq!(
            value,
            json!({
                "proof_type": "compressed",
                "payload": {
                    "zk_vm": "sp1",
                    "proof": "0x",
                    "execution_stats": {
                        "total_instruction_cycles": 10,
                        "total_sp1_gas": 20,
                        "cycle_tracker": {
                            "section": 30
                        },
                        "witness_generation_ms": 40,
                        "execution_ms": 50
                    }
                }
            })
        );
    }

    #[test]
    fn tee_request_uses_hex_encoded_fixed_values() {
        let request = TeeProofRequest {
            proof: PrimitiveProofRequest {
                l1_head: B256::repeat_byte(1),
                agreed_l2_head_hash: B256::repeat_byte(2),
                agreed_l2_output_root: B256::repeat_byte(3),
                claimed_l2_output_root: B256::repeat_byte(4),
                claimed_l2_block_number: 5,
                proposer: address!("0000000000000000000000000000000000000006"),
                l1_head_number: 8,
                schedule_l2_block_number: None,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
            },
            tee_kind: TeeKind::AwsNitro,
        };

        let value = serde_json::to_value(request).expect("tee request should serialize");

        assert_eq!(
            value,
            json!({
                "proof": {
                    "l1_head": format!("{:#x}", B256::repeat_byte(1)),
                    "agreed_l2_head_hash": format!("{:#x}", B256::repeat_byte(2)),
                    "agreed_l2_output_root": format!("{:#x}", B256::repeat_byte(3)),
                    "claimed_l2_output_root": format!("{:#x}", B256::repeat_byte(4)),
                    "claimed_l2_block_number": 5,
                    "proposer": "0x0000000000000000000000000000000000000006",
                    "l1_head_number": 8,
                    "intermediate_block_interval": 5,
                },
                "tee_kind": "aws_nitro",
            })
        );
    }

    #[test]
    fn tee_request_requires_tee_kind() {
        let result = serde_json::from_value::<TeeProofRequest>(json!({
            "proof": {
                "l1_head": format!("{:#x}", B256::repeat_byte(1)),
                "agreed_l2_head_hash": format!("{:#x}", B256::repeat_byte(2)),
                "agreed_l2_output_root": format!("{:#x}", B256::repeat_byte(3)),
                "claimed_l2_output_root": format!("{:#x}", B256::repeat_byte(4)),
                "claimed_l2_block_number": 5,
                "proposer": "0x0000000000000000000000000000000000000006",
                "intermediate_block_interval": 7,
                "l1_head_number": 8,
            }
        }));

        assert!(result.is_err());
    }

    #[test]
    fn tee_request_rejects_flat_shape() {
        let result = serde_json::from_value::<TeeProofRequest>(json!({
            "l1_head": format!("{:#x}", B256::repeat_byte(1)),
            "agreed_l2_head_hash": format!("{:#x}", B256::repeat_byte(2)),
            "agreed_l2_output_root": format!("{:#x}", B256::repeat_byte(3)),
            "claimed_l2_output_root": format!("{:#x}", B256::repeat_byte(4)),
            "claimed_l2_block_number": 5,
            "proposer": "0x0000000000000000000000000000000000000006",
            "intermediate_block_interval": 7,
            "l1_head_number": 8,
            "tee_kind": "aws_nitro"
        }));

        assert!(result.is_err());
    }

    #[test]
    fn tee_result_uses_flat_proposal_shape() {
        let aggregate_proposal = tee_proposal(1, 20);
        let result = ProofResult::Tee(TeeProofResult {
            aggregate_proposal: aggregate_proposal.clone(),
            intermediate_roots: vec![B256::repeat_byte(9), aggregate_proposal.output_root],
            tee_kind: TeeKind::AwsNitro,
            tee_signer: Address::repeat_byte(0x11),
        });

        let value = serde_json::to_value(result).expect("tee result should serialize");

        assert_eq!(value["proof_type"], json!("tee"));
        assert_eq!(value["payload"]["tee_kind"], json!("aws_nitro"));
        assert_eq!(
            value["payload"]["aggregate_proposal"],
            json!({
                "output_root": format!("{:#x}", aggregate_proposal.output_root),
                "signature": "0x010101",
                "l1_origin_hash": format!("{:#x}", aggregate_proposal.l1_origin_hash),
                "l1_origin_number": aggregate_proposal.l1_origin_number,
                "l2_block_number": aggregate_proposal.l2_block_number,
                "prev_output_root": format!("{:#x}", aggregate_proposal.prev_output_root),
                "config_hash": format!("{:#x}", aggregate_proposal.config_hash),
                "schedule_id": format!("{:#x}", aggregate_proposal.schedule_id),
            })
        );
        assert_eq!(
            value["payload"]["intermediate_roots"],
            json!([
                format!("{:#x}", B256::repeat_byte(9)),
                format!("{:#x}", aggregate_proposal.output_root),
            ])
        );
    }

    #[test]
    fn tee_result_rejects_nested_proof_shape() {
        let aggregate_proposal = tee_proposal(1, 20);
        let result = serde_json::from_value::<ProofResult>(json!({
            "proof_type": "tee",
            "payload": {
                "proof": {
                    "aggregate_proposal": {
                        "output_root": format!("{:#x}", aggregate_proposal.output_root),
                        "signature": "0x010101",
                        "l1_origin_hash": format!("{:#x}", aggregate_proposal.l1_origin_hash),
                        "l1_origin_number": aggregate_proposal.l1_origin_number,
                        "l2_block_number": aggregate_proposal.l2_block_number,
                        "prev_output_root": format!("{:#x}", aggregate_proposal.prev_output_root),
                        "config_hash": format!("{:#x}", aggregate_proposal.config_hash),
                    },
                    "intermediate_roots": []
                },
                "tee_kind": "aws_nitro"
            }
        }));

        assert!(result.is_err());
    }

    #[test]
    fn tee_result_requires_aggregate_proposal() {
        let result = serde_json::from_value::<ProofResult>(json!({
            "proof_type": "tee",
            "payload": {
                "intermediate_roots": [format!("{:#x}", B256::repeat_byte(2))],
                "tee_kind": "aws_nitro",
                "tee_signer": "0x1111111111111111111111111111111111111111"
            }
        }));

        assert!(result.is_err());
    }

    #[test]
    fn tee_proof_payload_uses_hex_encoded_fixed_values() {
        let request = PrimitiveProofRequest {
            l1_head: B256::repeat_byte(1),
            agreed_l2_head_hash: B256::repeat_byte(2),
            agreed_l2_output_root: B256::repeat_byte(3),
            claimed_l2_output_root: B256::repeat_byte(4),
            claimed_l2_block_number: 5,
            proposer: address!("0000000000000000000000000000000000000006"),
            l1_head_number: 8,
            schedule_l2_block_number: None,
            intermediate_block_interval: NonZeroU64::new(5).unwrap(),
        };

        let value = serde_json::to_value(request).expect("tee request payload should serialize");

        assert_eq!(
            value,
            json!({
                "l1_head": format!("{:#x}", B256::repeat_byte(1)),
                "agreed_l2_head_hash": format!("{:#x}", B256::repeat_byte(2)),
                "agreed_l2_output_root": format!("{:#x}", B256::repeat_byte(3)),
                "claimed_l2_output_root": format!("{:#x}", B256::repeat_byte(4)),
                "claimed_l2_block_number": 5,
                "proposer": "0x0000000000000000000000000000000000000006",
                "l1_head_number": 8,
                "intermediate_block_interval": 5,
            })
        );
    }

    #[test]
    fn tee_proposal_uses_hex_encoded_fixed_values() {
        let aggregate_proposal = tee_proposal(1, 20);
        let result = TeeProofResult {
            aggregate_proposal: aggregate_proposal.clone(),
            intermediate_roots: vec![aggregate_proposal.output_root],
            tee_kind: TeeKind::AwsNitro,
            tee_signer: Address::repeat_byte(0x11),
        };

        let value = serde_json::to_value(result).expect("tee result payload should serialize");

        assert_eq!(
            value["aggregate_proposal"],
            json!({
                "output_root": format!("{:#x}", aggregate_proposal.output_root),
                "signature": "0x010101",
                "l1_origin_hash": format!("{:#x}", aggregate_proposal.l1_origin_hash),
                "l1_origin_number": aggregate_proposal.l1_origin_number,
                "l2_block_number": aggregate_proposal.l2_block_number,
                "prev_output_root": format!("{:#x}", aggregate_proposal.prev_output_root),
                "config_hash": format!("{:#x}", aggregate_proposal.config_hash),
                "schedule_id": format!("{:#x}", aggregate_proposal.schedule_id),
            })
        );
    }

    #[test]
    fn omitted_optional_fields_deserialize_to_none() {
        let request: ZkProofRequest = serde_json::from_value(json!({
            "start_block_number": 10,
            "number_of_blocks_to_prove": 20,
            "intermediate_block_interval": 10,
            "zk_vm": "sp1"
        }))
        .expect("zk request should accept omitted optional fields");

        assert_eq!(
            request,
            ZkProofRequest {
                start_block_number: 10,
                number_of_blocks_to_prove: 20,
                sequence_window: None,
                l1_head: None,
                schedule_l2_block_number: None,
                intermediate_block_interval: NonZeroU64::new(10).unwrap(),
                zk_vm: ZkVm::Sp1,
                zk_backend: ZkBackend::Cluster,
            }
        );
    }

    #[test]
    fn proof_job_without_retry_count_decodes_as_zero() {
        let now = Utc::now();
        let job = ProofJob {
            session_id: "session-1".to_owned(),
            status: ProofJobStatus::Claimed,
            request: ProofRequest {
                session_id: "session-1".to_owned(),
                request: ProofRequestKind::Compressed(ZkProofRequest {
                    start_block_number: 10,
                    number_of_blocks_to_prove: 20,
                    sequence_window: None,
                    l1_head: None,
                    schedule_l2_block_number: None,
                    intermediate_block_interval: NonZeroU64::new(10).unwrap(),
                    zk_vm: ZkVm::Sp1,
                    zk_backend: ZkBackend::Cluster,
                }),
            },
            attempt: 1,
            retry_count: 2,
            lock_id: Some("lock-1".to_owned()),
            worker_id: Some("worker-1".to_owned()),
            lock_expires_at: None,
            created_at: now,
            updated_at: now,
            completed_at: None,
            error_message: None,
        };
        let mut value = serde_json::to_value(&job).expect("proof job should serialize");
        assert_eq!(value["retry_count"], json!(2));
        value.as_object_mut().expect("proof job serializes as an object").remove("retry_count");

        let decoded: ProofJob =
            serde_json::from_value(value).expect("proof job from an older server should decode");

        assert_eq!(decoded, ProofJob { retry_count: 0, ..job });
    }

    #[test]
    fn schedule_l2_block_number_round_trips_through_json() {
        let request = ZkProofRequest {
            start_block_number: 10,
            number_of_blocks_to_prove: 20,
            sequence_window: None,
            l1_head: None,
            schedule_l2_block_number: Some(42),
            intermediate_block_interval: NonZeroU64::new(10).unwrap(),
            zk_vm: ZkVm::Sp1,
            zk_backend: ZkBackend::Cluster,
        };

        let value = serde_json::to_value(&request).expect("zk request should serialize");
        assert_eq!(value["schedule_l2_block_number"], json!(42));

        let round_tripped: ZkProofRequest =
            serde_json::from_value(value).expect("zk request should deserialize");
        assert_eq!(round_tripped, request);
    }

    #[test]
    fn zk_l1_head_rejects_malformed_hash() {
        let result = serde_json::from_value::<ZkProofRequest>(json!({
            "start_block_number": 10,
            "number_of_blocks_to_prove": 20,
            "l1_head": "0xabc",
            "intermediate_block_interval": 10,
            "zk_vm": "sp1"
        }));

        assert!(result.is_err());
    }

    #[test]
    fn get_next_proof_request_serializes_as_worker_claim() {
        let request = GetNextProofRequest {
            worker_id: "worker-1".to_owned(),
            proof_type: ProofType::Compressed,
            tee_kinds: Vec::new(),
            zk_vms: vec![ZkVm::Sp1],
            zk_backends: vec![ZkBackend::Cluster, ZkBackend::DryRun],
            lock_duration_seconds: 30,
        };

        let value = serde_json::to_value(request).expect("get next proof request should serialize");

        assert_eq!(
            value,
            json!({
                "worker_id": "worker-1",
                "proof_type": "compressed",
                "tee_kinds": [],
                "zk_vms": ["sp1"],
                "zk_backends": ["cluster", "dry_run"],
                "lock_duration_seconds": 30
            })
        );
    }

    #[test]
    fn get_next_proof_request_defaults_omitted_capability_lists() {
        let request: GetNextProofRequest = serde_json::from_value(json!({
            "worker_id": "worker-1",
            "proof_type": "compressed",
            "lock_duration_seconds": 30
        }))
        .expect("get next proof request should accept omitted capability lists");

        assert_eq!(request.tee_kinds, Vec::new());
        assert_eq!(request.zk_vms, Vec::new());
        assert_eq!(request.zk_backends, Vec::new());
    }

    #[test]
    fn worker_ownership_requests_require_lock_fencing_token() {
        let heartbeat = HeartbeatRequest {
            session_id: "session-1".to_owned(),
            lock_id: "lock-1".to_owned(),
            worker_id: "worker-1".to_owned(),
            lock_duration_seconds: 30,
        };

        let heartbeat_value = serde_json::to_value(heartbeat).expect("heartbeat should serialize");
        assert_eq!(heartbeat_value["lock_id"], json!("lock-1"));
        assert!(
            serde_json::from_value::<HeartbeatRequest>(json!({
                "session_id": "session-1",
                "worker_id": "worker-1",
                "lock_duration_seconds": 30,
            }))
            .is_err()
        );

        let submit = WorkerSubmitProofRequest {
            session_id: "session-1".to_owned(),
            lock_id: "lock-1".to_owned(),
            worker_id: "worker-1".to_owned(),
            result: ProofResult::Compressed(ZkProofResult {
                zk_vm: ZkVm::Sp1,
                proof: vec![1, 2, 3].into(),
                execution_stats: None,
            }),
        };

        let submit_value = serde_json::to_value(submit).expect("submit should serialize");
        assert_eq!(submit_value["lock_id"], json!("lock-1"));
        assert!(
            serde_json::from_value::<WorkerSubmitProofRequest>(json!({
                "session_id": "session-1",
                "worker_id": "worker-1",
                "result": {
                    "proof_type": "compressed",
                    "payload": {
                        "zk_vm": "sp1",
                        "proof": "0x010203"
                    }
                }
            }))
            .is_err()
        );
    }

    #[test]
    fn delete_proof_request_serde_round_trip_and_optional_guards() {
        let unguarded = DeleteProofRequest {
            session_id: "session-1".to_owned(),
            expected_status: None,
            expected_generation: None,
        };
        let unguarded_json = serde_json::to_value(&unguarded).expect("should serialize");
        assert_eq!(unguarded_json, json!({ "session_id": "session-1" }));
        let decoded_legacy: DeleteProofRequest = serde_json::from_value(json!({
            "session_id": "session-1"
        }))
        .expect("legacy JSON without guard fields should deserialize");
        assert_eq!(decoded_legacy, unguarded);

        let guarded = DeleteProofRequest {
            session_id: "session-2".to_owned(),
            expected_status: Some(ProofStatus::Failed),
            expected_generation: Some(42),
        };
        let guarded_json = serde_json::to_value(&guarded).expect("should serialize");
        assert_eq!(
            guarded_json,
            json!({
                "session_id": "session-2",
                "expected_status": "failed",
                "expected_generation": 42,
            })
        );
        let decoded_guarded: DeleteProofRequest =
            serde_json::from_value(guarded_json).expect("guarded JSON should deserialize");
        assert_eq!(decoded_guarded, guarded);
    }

    #[test]
    fn get_proof_response_serde_round_trip_and_optional_generation() {
        let legacy = GetProofResponse {
            status: ProofStatus::Queued,
            error_message: None,
            result: None,
            generation: None,
        };
        let legacy_json = serde_json::to_value(&legacy).expect("should serialize");
        assert_eq!(legacy_json, json!({ "status": "queued" }));
        let decoded_legacy: GetProofResponse = serde_json::from_value(json!({
            "status": "queued"
        }))
        .expect("legacy JSON without generation should deserialize");
        assert_eq!(decoded_legacy, legacy);

        let with_generation = GetProofResponse {
            status: ProofStatus::Failed,
            error_message: Some("worker lease expired".to_owned()),
            result: None,
            generation: Some(99),
        };
        let with_generation_json =
            serde_json::to_value(&with_generation).expect("should serialize");
        assert_eq!(
            with_generation_json,
            json!({
                "status": "failed",
                "error_message": "worker lease expired",
                "generation": 99,
            })
        );
        let decoded: GetProofResponse = serde_json::from_value(with_generation_json)
            .expect("response with generation should deserialize");
        assert_eq!(decoded, with_generation);
    }

    #[test]
    fn backend_session_and_record_request_serde_optional_expected_journal_digest() {
        let digest = B256::repeat_byte(0xcd);

        let without_digest = BackendSession {
            backend_session_id: "backend-1".to_owned(),
            state: BackendSessionState::Running,
            expected_journal_digest: None,
        };
        let without_digest_json =
            serde_json::to_value(&without_digest).expect("backend session should serialize");
        assert_eq!(
            without_digest_json,
            json!({
                "backend_session_id": "backend-1",
                "state": "running",
            })
        );
        let decoded_legacy: BackendSession = serde_json::from_value(without_digest_json)
            .expect("legacy backend session without digest should deserialize");
        assert_eq!(decoded_legacy, without_digest);

        let with_digest =
            BackendSession { expected_journal_digest: Some(digest), ..without_digest };
        let with_digest_json = serde_json::to_value(&with_digest)
            .expect("backend session with digest should serialize");
        assert_eq!(
            with_digest_json,
            json!({
                "backend_session_id": "backend-1",
                "state": "running",
                "expected_journal_digest": format!("{digest:#x}"),
            })
        );
        let decoded_with_digest: BackendSession = serde_json::from_value(with_digest_json)
            .expect("backend session with digest should deserialize");
        assert_eq!(decoded_with_digest, with_digest);

        let req_without_digest = RecordProofSessionRequest {
            session_id: "session-1".to_owned(),
            lock_id: "lock-1".to_owned(),
            worker_id: "worker-1".to_owned(),
            session_type: SessionType::Snark,
            backend_session_id: "backend-1".to_owned(),
            state: BackendSessionState::Running,
            expected_journal_digest: None,
        };
        let req_without_json =
            serde_json::to_value(&req_without_digest).expect("record request should serialize");
        assert!(req_without_json.get("expected_journal_digest").is_none());
        let decoded_req_legacy: RecordProofSessionRequest =
            serde_json::from_value(req_without_json)
                .expect("legacy record request without digest should deserialize");
        assert_eq!(decoded_req_legacy, req_without_digest);

        let req_with_digest = RecordProofSessionRequest {
            expected_journal_digest: Some(digest),
            ..req_without_digest
        };
        let req_with_json = serde_json::to_value(&req_with_digest)
            .expect("record request with digest should serialize");
        assert_eq!(req_with_json["expected_journal_digest"], json!(format!("{digest:#x}")));
        let decoded_req_with: RecordProofSessionRequest = serde_json::from_value(req_with_json)
            .expect("record request with digest should deserialize");
        assert_eq!(decoded_req_with, req_with_digest);
    }

    fn tee_proposal(byte: u8, l2_block_number: u64) -> Proposal {
        Proposal {
            output_root: B256::repeat_byte(byte),
            signature: Bytes::from(vec![byte; 3]),
            l1_origin_hash: B256::repeat_byte(byte + 1),
            l1_origin_number: u64::from(byte) + 100,
            l2_block_number,
            prev_output_root: B256::repeat_byte(byte + 2),
            config_hash: B256::repeat_byte(byte + 3),
            schedule_id: B256::repeat_byte(byte + 4),
        }
    }
}
