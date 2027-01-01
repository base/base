//! Integration tests for [`ProofRequestRepo`] against a real `PostgreSQL` database.
//!
//! These tests require a running Postgres instance with the prover schema applied.
//!
//! Run with:
//!   ```sh
//!   DATABASE_URL=postgres://prover:prover@localhost:5433/prover \
//!     cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1
//!   ```
//!
//! Tests are marked `#[ignore]` so they're skipped by default (no Postgres in CI)
//! and must be opted into explicitly via `--run-ignored all`.
//! They run sequentially (`--test-threads=1`) because they share the same database;
//! each test creates unique UUIDs so they don't collide.

use std::{num::NonZeroU64, time::Duration};

use alloy_primitives::Address;
use base_proof_primitives::{ProofRequest as PrimitiveProofRequest, Proposal};
use base_prover_service_db::{
    AbandonProofJob, AbandonProofOutcome, ApiProofType, CancelProofRequestOutcome, ClaimProofJob,
    CompleteClaimedProofJob, CreateProofRequest, CreateProofRequestError,
    CreateProofRequestOutcome, DeleteProofRequestOutcome, FailExpiredProofJobs, HeartbeatOutcome,
    HeartbeatProofJob, ProofJob, ProofJobStatus, ProofRequestPage, ProofRequestRepo, ProofStatus,
    ProofType, RecordSessionOutcome, RetryOutcome, SessionStatus, SessionType, SubmitProofOutcome,
    TeeKind, WorkerSessionUpsert, ZkVmKind,
};
use base_prover_service_protocol::{
    ClaimPriority, PROOF_REQUEST_CANCELLED_MESSAGE, ProofRequest as ProtocolProofRequest,
    ProofRequestKind as ProtocolProofRequestKind, ProofResult as ProtocolProofResult,
    SnarkPlonkProofRequest, SnarkPlonkProofResult, TeeKind as ProtocolTeeKind, TeeProofRequest,
    TeeProofResult, ZkBackend, ZkProofRequest, ZkProofResult, ZkVm,
};
use chrono::TimeDelta;
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

/// Proof request retry cap; must match prover `MAX_PROOF_RETRIES` default (`3`).
const TEST_MAX_PROOF_RETRIES: i32 = 3;

/// Claim-age bound for heartbeats in tests that do not exercise it (24 hours).
const TEST_MAX_CLAIM_AGE_SECONDS: u32 = 86_400;

/// Claim-age bound for tests that exercise it (1 hour).
const SHORT_MAX_CLAIM_AGE_SECONDS: u32 = 3600;

/// Lease requested by heartbeats in the claim-age tests (5 minutes).
const CLAIM_AGE_TEST_LOCK_SECONDS: u32 = 300;

/// Abandon cooldown base used by test claims; matches the prover service default.
const TEST_ABANDON_COOLDOWN_BASE_SECONDS: u32 = 30;

/// Reclaim budget for abandon-cooldown tests, large enough that abandons requeue.
const COOLDOWN_TEST_MAX_ATTEMPTS: u32 = 5;

/// Connect to the test database using `DATABASE_URL` env var.
async fn test_pool() -> PgPool {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://prover:prover@localhost:5433/prover".to_string());

    PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&url)
        .await
        .expect("Failed to connect to test database — is Postgres running?")
}

const fn test_repo(pool: PgPool) -> ProofRequestRepo {
    ProofRequestRepo::new(pool)
}

/// Insert a new proof request through the worker queue and return its id.
async fn enqueue(repo: &ProofRequestRepo, request: CreateProofRequest) -> Uuid {
    let outcome =
        repo.create_for_worker_queue(request, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    let CreateProofRequestOutcome::Created(id) = outcome else {
        panic!("expected a new request, got {outcome:?}")
    };
    id
}

fn compressed_request() -> CreateProofRequest {
    compressed_request_at(100)
}

fn compressed_request_at(start_block_number: u64) -> CreateProofRequest {
    compressed_request_at_with_backend(start_block_number, ZkBackend::Cluster)
}

fn compressed_request_at_with_backend(
    start_block_number: u64,
    zk_backend: ZkBackend,
) -> CreateProofRequest {
    CreateProofRequest::new(ProtocolProofRequest {
        session_id: Uuid::new_v4().to_string(),
        request: ProtocolProofRequestKind::Compressed(ZkProofRequest {
            start_block_number,
            number_of_blocks_to_prove: 5,
            sequence_window: Some(50),
            l1_head: None,
            schedule_l2_block_number: None,
            intermediate_block_interval: NonZeroU64::new(5).unwrap(),
            zk_vm: ZkVm::Sp1,
            zk_backend,
        }),
    })
    .expect("compressed request should validate")
}

fn compressed_request_with_l1_head(l1_head: &str) -> CreateProofRequest {
    CreateProofRequest::new(ProtocolProofRequest {
        session_id: Uuid::new_v4().to_string(),
        request: ProtocolProofRequestKind::Compressed(ZkProofRequest {
            start_block_number: 100,
            number_of_blocks_to_prove: 5,
            sequence_window: Some(50),
            l1_head: Some(l1_head.parse().expect("valid hash")),
            schedule_l2_block_number: None,
            intermediate_block_interval: NonZeroU64::new(5).unwrap(),
            zk_vm: ZkVm::Sp1,
            zk_backend: ZkBackend::Cluster,
        }),
    })
    .expect("compressed request should validate")
}

fn snark_request() -> CreateProofRequest {
    CreateProofRequest::new(ProtocolProofRequest {
        session_id: Uuid::new_v4().to_string(),
        request: ProtocolProofRequestKind::SnarkPlonk(SnarkPlonkProofRequest {
            proof: ZkProofRequest {
                start_block_number: 200,
                number_of_blocks_to_prove: 10,
                sequence_window: Some(100),
                l1_head: Some(
                    "0xabcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890"
                        .parse()
                        .expect("valid hash"),
                ),
                schedule_l2_block_number: None,
                intermediate_block_interval: NonZeroU64::new(10).unwrap(),
                zk_vm: ZkVm::Sp1,
                zk_backend: ZkBackend::Cluster,
            },
            prover_address: "0x1234567890abcdef1234567890abcdef12345678"
                .parse()
                .expect("valid address"),
        }),
    })
    .expect("snark request should validate")
}

fn tee_request() -> CreateProofRequest {
    tee_request_at(600)
}

fn tee_request_at(target: u64) -> CreateProofRequest {
    CreateProofRequest::new(ProtocolProofRequest {
        session_id: Uuid::new_v4().to_string(),
        request: ProtocolProofRequestKind::Tee(TeeProofRequest {
            proof: PrimitiveProofRequest::for_tests(target, 30),
            tee_kind: ProtocolTeeKind::AwsNitro,
        }),
    })
    .expect("TEE request should validate")
}

fn set_request_session_id(req: &mut CreateProofRequest, session_id: impl Into<String>) {
    let session_id = session_id.into();
    req.session_id = session_id.clone();
    req.request_payload.session_id = session_id;
}

/// Set `status` and `job_status` directly, bypassing the repo.
async fn set_request_state(
    pool: &PgPool,
    id: Uuid,
    status: ProofStatus,
    job_status: ProofJobStatus,
) {
    sqlx::query("UPDATE proof_requests SET status = $1, job_status = $2 WHERE id = $3")
        .bind(status)
        .bind(job_status)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// Read the worker-owned `job_status` column directly.
async fn job_status(pool: &PgPool, id: Uuid) -> ProofJobStatus {
    sqlx::query_scalar("SELECT job_status FROM proof_requests WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Insert a RUNNING proof session row directly.
async fn insert_running_session(
    pool: &PgPool,
    proof_request_id: Uuid,
    session_type: SessionType,
    backend_session_id: &str,
) {
    sqlx::query(
        "INSERT INTO proof_sessions (proof_request_id, session_type, backend_session_id, status) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(proof_request_id)
    .bind(session_type)
    .bind(backend_session_id)
    .bind(SessionStatus::Running)
    .execute(pool)
    .await
    .unwrap();
}

/// Create a request in RUNNING state with an associated proof session.
/// Returns `(request_id, backend_session_id)`.
async fn setup_running_request(pool: &PgPool, repo: &ProofRequestRepo) -> (Uuid, String) {
    let id = enqueue(repo, compressed_request()).await;
    set_request_state(pool, id, ProofStatus::Running, ProofJobStatus::Pending).await;
    let backend_id = format!("session-{}", Uuid::new_v4());
    insert_running_session(pool, id, SessionType::Stark, &backend_id).await;
    (id, backend_id)
}

// ============================================================
// Basic CRUD tests
// ============================================================

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_and_get_compressed() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    let id = enqueue(&repo, compressed_request()).await;
    let req = repo.get_by_session_id(&id.to_string()).await.unwrap().expect("should find request");

    assert_eq!(req.id, id);
    assert_eq!(req.session_id, id.to_string());
    assert_eq!(req.api_proof_type, ApiProofType::Compressed);
    assert_eq!(req.zk_vm, Some(ZkVmKind::Sp1));
    assert!(req.tee_kind.is_none());
    serde_json::from_value::<ProtocolProofRequest>(req.request_payload.clone())
        .expect("stored protocol request payload should deserialize");
    assert_eq!(req.start_block_number, 100);
    assert_eq!(req.number_of_blocks_to_prove, 5);
    assert_eq!(req.sequence_window, Some(50));
    assert_eq!(req.proof_type, Some(ProofType::OpSuccinctSp1ClusterCompressed));
    assert_eq!(req.status, ProofStatus::Created);
    assert!(req.stark_receipt.is_none());
    assert!(req.snark_receipt.is_none());
    assert!(req.error_message.is_none());
    assert!(req.prover_address.is_none());
    assert!(req.l1_head.is_none());
    assert!(req.completed_at.is_none());
    assert_eq!(req.retry_count, 0);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_and_get_snark() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    let id = enqueue(&repo, snark_request()).await;
    let req = repo.get_by_session_id(&id.to_string()).await.unwrap().expect("should find request");

    assert_eq!(req.start_block_number, 200);
    assert_eq!(req.number_of_blocks_to_prove, 10);
    assert_eq!(req.proof_type, Some(ProofType::OpSuccinctSp1ClusterSnarkPlonk));
    assert_eq!(req.prover_address.as_deref(), Some("0x1234567890abcdef1234567890abcdef12345678"));
    assert_eq!(
        req.l1_head.as_deref(),
        Some("0xabcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890")
    );
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_with_session_id() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    let id = enqueue(&repo, req).await;
    assert_eq!(id, explicit_id);

    let fetched =
        repo.get_by_session_id(&id.to_string()).await.unwrap().expect("should find request");
    assert_eq!(fetched.id, explicit_id);
    assert_eq!(fetched.session_id, explicit_id.to_string());
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_with_uppercase_session_id_is_canonicalized() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string().to_uppercase());

    let id = enqueue(&repo, req).await;
    assert_eq!(id, explicit_id);

    let fetched = repo
        .get_by_session_id(&id.to_string())
        .await
        .unwrap()
        .expect("should find request by UUID session ID");
    assert_eq!(fetched.id, explicit_id);
    assert_eq!(fetched.session_id, explicit_id.to_string());

    let (proofs, _) =
        repo.list_with_offset(&[], ProofRequestPage::try_new(100, 0).unwrap()).await.unwrap();
    assert!(proofs.iter().any(|proof| proof.session_id == fetched.session_id));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_legacy_rollout_request_without_protocol_storage_is_readable_and_replayable() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    sqlx::query(
        r#"
        INSERT INTO proof_requests (
            id, start_block_number, number_of_blocks_to_prove, sequence_window, proof_type, status,
            prover_address, l1_head
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        "#,
    )
    .bind(explicit_id)
    .bind(i64::try_from(req.start_block_number).unwrap())
    .bind(i64::try_from(req.number_of_blocks_to_prove).unwrap())
    .bind(req.sequence_window.map(|value| i64::try_from(value).unwrap()))
    .bind(req.proof_type.expect("compressed request has proof_type"))
    .bind(ProofStatus::Created)
    .bind(&req.prover_address)
    .bind(&req.l1_head)
    .execute(&pool)
    .await
    .unwrap();

    // A missing payload cannot safely supply the proof interval. Only the API type, VM and
    // session ID have fallbacks.
    let error = repo.get_by_session_id(&explicit_id.to_string()).await.unwrap_err();
    assert!(
        matches!(error, sqlx::Error::Protocol(message) if message.contains("no request_payload"))
    );
    sqlx::query("UPDATE proof_requests SET request_payload = $1 WHERE id = $2")
        .bind(serde_json::to_value(&req.request_payload).unwrap())
        .bind(explicit_id)
        .execute(&pool)
        .await
        .unwrap();

    let fetched = repo
        .get_by_session_id(&explicit_id.to_string())
        .await
        .unwrap()
        .expect("should synthesize protocol fields");
    assert_eq!(fetched.api_proof_type, ApiProofType::Compressed);
    assert_eq!(fetched.zk_vm, Some(ZkVmKind::Sp1));
    serde_json::from_value::<ProtocolProofRequest>(fetched.request_payload)
        .expect("stored protocol request payload should deserialize");

    let (proofs, _) = repo
        .list_with_offset(&[ProofStatus::Created], ProofRequestPage::try_new(10_000, 0).unwrap())
        .await
        .unwrap();
    let listed = proofs
        .iter()
        .find(|proof| proof.id == explicit_id)
        .expect("list should synthesize protocol fields");
    assert_eq!(listed.api_proof_type, ApiProofType::Compressed);
    assert_eq!(listed.zk_vm, Some(ZkVmKind::Sp1));

    let outcome = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert_eq!(outcome, CreateProofRequestOutcome::Replayed(explicit_id));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_get_nonexistent_returns_none() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    let result = repo.get_by_session_id(&Uuid::new_v4().to_string()).await.unwrap();
    assert!(result.is_none());
}

// ============================================================
// Proof session tests
// ============================================================

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_get_sessions_for_request() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let req_id = enqueue(&repo, snark_request()).await;

    insert_running_session(&pool, req_id, SessionType::Stark, &format!("stark-{}", Uuid::new_v4()))
        .await;
    insert_running_session(&pool, req_id, SessionType::Snark, &format!("snark-{}", Uuid::new_v4()))
        .await;

    let sessions = repo.get_sessions_for_request(req_id).await.unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].session_type, SessionType::Stark);
    assert_eq!(sessions[1].session_type, SessionType::Snark);
}

// ============================================================
// Retry logic tests
// ============================================================

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_retry_or_fail_stuck_request_retries() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let id = enqueue(&repo, compressed_request()).await;
    set_request_state(&pool, id, ProofStatus::Pending, ProofJobStatus::Pending).await;
    sqlx::query(
        r#"
        UPDATE proof_requests
        SET stark_receipt = $1,
            snark_receipt = $2,
            result_payload = $3,
            submitted_by_worker_id = $4,
            submitted_lock_id = $5,
            completed_at = NOW()
        WHERE id = $6
        "#,
    )
    .bind(vec![0x01u8, 0x02u8])
    .bind(vec![0x03u8, 0x04u8])
    .bind(serde_json::json!({"proof_type": "compressed"}))
    .bind("stale-worker")
    .bind("stale-lock")
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();

    let outcome = repo.retry_or_fail_stuck_request(id, 3, "stuck in PENDING").await.unwrap();
    assert!(matches!(outcome, RetryOutcome::Retried));

    let req = repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap();
    assert_eq!(req.status, ProofStatus::Created);
    assert_eq!(req.retry_count, 1);
    assert!(req.error_message.is_none());
    assert!(req.stark_receipt.is_none());
    assert!(req.snark_receipt.is_none());
    assert!(req.result_payload.is_none());
    assert!(req.submitted_by_worker_id.is_none());
    assert!(req.submitted_lock_id.is_none());
    assert!(req.completed_at.is_none());
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_retry_or_fail_stuck_request_retries_tee_request() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let id = enqueue(&repo, tee_request()).await;
    set_request_state(&pool, id, ProofStatus::Pending, ProofJobStatus::Pending).await;

    let stuck_requests = repo.get_stuck_requests(-1).await.unwrap();
    assert!(
        stuck_requests.iter().any(|request| request.id == id),
        "TEE requests should enter generic worker stuck detection"
    );

    let outcome = repo.retry_or_fail_stuck_request(id, 3, "stuck in PENDING").await.unwrap();
    assert!(matches!(outcome, RetryOutcome::Retried));

    let req = repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap();
    assert_eq!(req.status, ProofStatus::Created);
    assert_eq!(req.retry_count, 1);
    assert!(req.proof_type.is_none());
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_retry_or_fail_stuck_request_exhausted() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let id = enqueue(&repo, compressed_request()).await;

    // Retry 3 times: each cycle is claim → retry (resets to CREATED) → claim again
    for i in 0..3 {
        set_request_state(&pool, id, ProofStatus::Pending, ProofJobStatus::Pending).await;
        let outcome = repo.retry_or_fail_stuck_request(id, 3, "stuck").await.unwrap();
        assert!(matches!(outcome, RetryOutcome::Retried), "retry {i} should succeed");
    }

    // retry_count is now 3, claim once more
    set_request_state(&pool, id, ProofStatus::Pending, ProofJobStatus::Pending).await;

    // This time should permanently fail (retry_count >= max_retries)
    let outcome = repo.retry_or_fail_stuck_request(id, 3, "stuck").await.unwrap();
    let RetryOutcome::PermanentlyFailed(job) = outcome else {
        panic!("expected permanent failure outcome");
    };
    assert_eq!(job.id, id);
    assert_eq!(job.job_status, ProofJobStatus::Failed);
    assert_eq!(job.retry_count, 3, "the worker job reports every requeue");
    assert!(job.completed_at.is_some());

    let req = repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap();
    assert_eq!(req.status, ProofStatus::Failed);
    assert!(req.error_message.as_deref().unwrap().contains("max retries exceeded"));
    assert!(req.completed_at.is_some());
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_retry_or_fail_stuck_request_wrong_state() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let (id, _backend_id) = setup_running_request(&pool, &repo).await;

    // Request is RUNNING, not PENDING — should be skipped
    let outcome = repo.retry_or_fail_stuck_request(id, 3, "stuck").await.unwrap();
    assert!(matches!(outcome, RetryOutcome::Skipped));

    let req = repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap();
    assert_eq!(req.status, ProofStatus::Running); // unchanged
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_get_stuck_requests_includes_migration_parked_running_request() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let (id, _backend_id) = setup_running_request(&pool, &repo).await;
    sqlx::query(
        "UPDATE proof_requests SET job_status = 'CLAIMED', lock_expires_at = NULL WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();

    let stuck_requests = repo.get_stuck_requests(-1).await.unwrap();

    assert!(
        stuck_requests.iter().any(|request| request.id == id),
        "migration-parked RUNNING request should be recovered by stuck detection"
    );
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_retry_or_fail_stuck_request_requeues_migration_parked_running_request() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let (id, backend_id) = setup_running_request(&pool, &repo).await;
    sqlx::query(
        "UPDATE proof_requests SET job_status = 'CLAIMED', lock_expires_at = NULL WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();

    let outcome =
        repo.retry_or_fail_stuck_request(id, 3, "migration-parked RUNNING request").await.unwrap();

    assert!(matches!(outcome, RetryOutcome::Retried));

    let req = repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap();
    assert_eq!(req.status, ProofStatus::Created);
    assert_eq!(req.retry_count, 1);
    assert!(req.error_message.is_none());
    assert!(req.completed_at.is_none());

    let (job_status, lock_expires_at, attempt): (
        ProofJobStatus,
        Option<chrono::DateTime<chrono::Utc>>,
        i32,
    ) = sqlx::query_as(
        "SELECT job_status, lock_expires_at, attempt FROM proof_requests WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();

    assert_eq!(job_status, ProofJobStatus::Pending);
    assert!(lock_expires_at.is_none());
    assert_eq!(attempt, 0);

    let session_status: SessionStatus =
        sqlx::query_scalar("SELECT status FROM proof_sessions WHERE backend_session_id = $1")
            .bind(backend_id)
            .fetch_one(&pool)
            .await
            .unwrap();

    assert_eq!(session_status, SessionStatus::Failed);
}

// ============================================================
// Worker queue create tests
// ============================================================

/// Mark a request `FAILED` directly (same end state as a failed worker attempt).
async fn drive_to_failed(pool: &PgPool, id: Uuid, error_message: &str) {
    sqlx::query(
        "UPDATE proof_requests SET status = $1, error_message = $2, completed_at = NOW() \
         WHERE id = $3",
    )
    .bind(ProofStatus::Failed)
    .bind(error_message)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_for_worker_queue_creates_claimable_job() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    drain_claimable_compressed_jobs(&repo).await;
    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    let outcome = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(outcome, CreateProofRequestOutcome::Created(id) if id == explicit_id));

    let job = repo
        .claim_next_proof_job(compressed_claim("worker-queue-create", 3))
        .await
        .unwrap()
        .expect("worker-created compressed job should be claimable");
    assert_eq!(job.id, explicit_id);
    assert_eq!(job.job_status, ProofJobStatus::Claimed);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_for_worker_queue_accepts_tee_requests() {
    let repo = test_repo(test_pool().await);

    drain_claimable_tee_jobs(&repo).await;
    let explicit_id = format!("tee-worker-queue-{}", Uuid::new_v4());
    let mut req = tee_request();
    set_request_session_id(&mut req, explicit_id.clone());

    let outcome = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    let id = outcome.id();

    let row =
        repo.get_by_session_id(&explicit_id).await.unwrap().expect("TEE request should be stored");
    assert_eq!(row.session_id, explicit_id);
    assert_eq!(row.api_proof_type, ApiProofType::Tee);
    assert!(row.proof_type.is_none());

    let job = repo
        .claim_next_proof_job(tee_claim("tee-worker-queue-create", 3))
        .await
        .unwrap()
        .expect("worker-created TEE job should be claimable");
    assert_eq!(job.id, id);
    assert_eq!(job.job_status, ProofJobStatus::Claimed);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_for_worker_queue_idempotent_for_legacy_null_backend() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());
    drain_claimable_compressed_jobs(&repo).await;

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    let first =
        repo.create_for_worker_queue(req.clone(), TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    sqlx::query("UPDATE proof_requests SET zk_backend = NULL WHERE id = $1")
        .bind(explicit_id)
        .execute(&pool)
        .await
        .unwrap();
    let second = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();

    assert!(matches!(first, CreateProofRequestOutcome::Created(id) if id == explicit_id));
    assert!(matches!(second, CreateProofRequestOutcome::Replayed(id) if id == explicit_id));
    let claimed = repo
        .claim_next_proof_job(compressed_claim("legacy-cluster-worker", 3))
        .await
        .unwrap()
        .expect("legacy NULL backend should be claimable as cluster");
    assert_eq!(claimed.id, explicit_id);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_for_worker_queue_rejects_backend_collision() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    let explicit_id = Uuid::new_v4();
    let mut cluster = compressed_request_at_with_backend(100, ZkBackend::Cluster);
    set_request_session_id(&mut cluster, explicit_id.to_string());
    repo.create_for_worker_queue(cluster, TEST_MAX_PROOF_RETRIES, true).await.unwrap();

    let mut network = compressed_request_at_with_backend(100, ZkBackend::Network);
    set_request_session_id(&mut network, explicit_id.to_string());
    assert!(matches!(
        repo.create_for_worker_queue(network, TEST_MAX_PROOF_RETRIES, true).await.unwrap_err(),
        CreateProofRequestError::IdCollision { id, field: "zk_backend" } if id == explicit_id
    ));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_for_worker_queue_requeues_failed_row() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    let first =
        repo.create_for_worker_queue(req.clone(), TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(first, CreateProofRequestOutcome::Created(id) if id == explicit_id));
    drive_to_failed(&pool, explicit_id, "transient backend error").await;

    sqlx::query(
        "UPDATE proof_requests SET job_status = 'FAILED', worker_id = 'stale-worker', \
         lock_id = gen_random_uuid(), lock_expires_at = NOW(), claimed_at = NOW(), \
         last_heartbeat_at = NOW(), attempt = 4 WHERE id = $1",
    )
    .bind(explicit_id)
    .execute(&pool)
    .await
    .unwrap();

    let second = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(second, CreateProofRequestOutcome::Requeued(id) if id == explicit_id));

    let after = repo.get_by_session_id(&explicit_id.to_string()).await.unwrap().unwrap();
    assert_eq!(after.status, ProofStatus::Created);
    assert_eq!(after.retry_count, 1);
    assert!(after.error_message.is_none());
    assert!(after.completed_at.is_none());

    let (job_status, attempt, worker_id): (String, i32, Option<String>) =
        sqlx::query_as("SELECT job_status, attempt, worker_id FROM proof_requests WHERE id = $1")
            .bind(explicit_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(job_status, "PENDING");
    assert_eq!(attempt, 0);
    assert!(worker_id.is_none());
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_for_worker_queue_does_not_requeue_failed_row_without_approval() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    let first =
        repo.create_for_worker_queue(req.clone(), TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(first, CreateProofRequestOutcome::Created(id) if id == explicit_id));
    drive_to_failed(&pool, explicit_id, "transient backend error").await;

    let second = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, false).await.unwrap();
    assert!(matches!(
        second,
        CreateProofRequestOutcome::RetryNotAllowed(id) if id == explicit_id
    ));

    let after = repo.get_by_session_id(&explicit_id.to_string()).await.unwrap().unwrap();
    assert_eq!(after.status, ProofStatus::Failed);
    assert_eq!(after.retry_count, 0);
    assert_eq!(after.error_message.as_deref(), Some("transient backend error"));
    assert!(after.completed_at.is_some());
}

/// Read the stored worker claim priority of a request.
async fn stored_claim_priority(pool: &PgPool, id: Uuid) -> ClaimPriority {
    let rank: i16 = sqlx::query_scalar("SELECT claim_priority FROM proof_requests WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    ClaimPriority::from_rank(rank).expect("stored rank should be a known priority")
}

/// Create a worker-queue request at `stored`, then replay it at `replayed` and
/// return the priority left in the database.
async fn replay_with_priority(stored: ClaimPriority, replayed: ClaimPriority) -> ClaimPriority {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    let first = repo
        .create_for_worker_queue(
            req.clone().with_claim_priority(stored),
            TEST_MAX_PROOF_RETRIES,
            true,
        )
        .await
        .unwrap();
    assert!(matches!(first, CreateProofRequestOutcome::Created(id) if id == explicit_id));

    let second = repo
        .create_for_worker_queue(req.with_claim_priority(replayed), TEST_MAX_PROOF_RETRIES, true)
        .await
        .expect("a different priority should not collide");
    assert!(matches!(second, CreateProofRequestOutcome::Replayed(id) if id == explicit_id));

    stored_claim_priority(&pool, explicit_id).await
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn worker_queue_replay_promotes_backfill_to_normal() {
    assert_eq!(
        replay_with_priority(ClaimPriority::Backfill, ClaimPriority::Normal).await,
        ClaimPriority::Normal,
    );
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn worker_queue_replay_never_demotes_normal_to_backfill() {
    assert_eq!(
        replay_with_priority(ClaimPriority::Normal, ClaimPriority::Backfill).await,
        ClaimPriority::Normal,
    );
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn worker_queue_requeue_adopts_the_new_claim_priority() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    repo.create_for_worker_queue(req.clone(), TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    drive_to_failed(&pool, explicit_id, "transient backend error").await;

    let requeued = repo
        .create_for_worker_queue(
            req.with_claim_priority(ClaimPriority::Backfill),
            TEST_MAX_PROOF_RETRIES,
            true,
        )
        .await
        .unwrap();
    assert!(matches!(requeued, CreateProofRequestOutcome::Requeued(id) if id == explicit_id));
    assert_eq!(stored_claim_priority(&pool, explicit_id).await, ClaimPriority::Backfill);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_for_worker_queue_replays_succeeded_row() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    let first =
        repo.create_for_worker_queue(req.clone(), TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(first, CreateProofRequestOutcome::Created(id) if id == explicit_id));

    sqlx::query(
        "UPDATE proof_requests SET status = 'SUCCEEDED', job_status = 'SUCCEEDED', \
         result_payload = '{}'::jsonb, completed_at = NOW(), attempt = 4 WHERE id = $1",
    )
    .bind(explicit_id)
    .execute(&pool)
    .await
    .unwrap();

    let second = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(second, CreateProofRequestOutcome::Replayed(id) if id == explicit_id));

    let after = repo.get_by_session_id(&explicit_id.to_string()).await.unwrap().unwrap();
    assert_eq!(after.status, ProofStatus::Succeeded);
    assert_eq!(after.retry_count, 0);
    assert!(after.result_payload.is_some());
    assert!(after.completed_at.is_some());
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_create_for_worker_queue_rejects_succeeded_row_with_new_l1_head() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request_with_l1_head(
        "0x0101010101010101010101010101010101010101010101010101010101010101",
    );
    set_request_session_id(&mut req, explicit_id.to_string());

    let first = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(first, CreateProofRequestOutcome::Created(id) if id == explicit_id));

    sqlx::query(
        "UPDATE proof_requests SET status = 'SUCCEEDED', job_status = 'SUCCEEDED', \
         result_payload = '{}'::jsonb, completed_at = NOW() WHERE id = $1",
    )
    .bind(explicit_id)
    .execute(&pool)
    .await
    .unwrap();

    let mut req = compressed_request_with_l1_head(
        "0x0202020202020202020202020202020202020202020202020202020202020202",
    );
    set_request_session_id(&mut req, explicit_id.to_string());

    let err = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap_err();
    assert!(matches!(
        err,
        CreateProofRequestError::IdCollision { id, field: "l1_head" } if id == explicit_id
    ));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_cancel_proof_request_by_session_id_rejects_tee_and_dry_run() {
    let repo = test_repo(test_pool().await);

    let cluster_session = Uuid::new_v4().to_string();
    let mut cluster = compressed_request_at_with_backend(100, ZkBackend::Cluster);
    set_request_session_id(&mut cluster, cluster_session.clone());
    repo.create_for_worker_queue(cluster, TEST_MAX_PROOF_RETRIES, true).await.unwrap();

    let CancelProofRequestOutcome::Cancelled(job) =
        repo.cancel_proof_request_by_session_id(&cluster_session).await.unwrap()
    else {
        panic!("cluster cancel should succeed");
    };
    assert_eq!(job.job_status, ProofJobStatus::Failed);
    assert_eq!(job.error_message.as_deref(), Some(PROOF_REQUEST_CANCELLED_MESSAGE));
    assert!(matches!(
        repo.cancel_proof_request_by_session_id(&cluster_session).await.unwrap(),
        CancelProofRequestOutcome::AlreadyCancelled
    ));

    for mut request in [tee_request(), compressed_request_at_with_backend(100, ZkBackend::DryRun)] {
        let session_id = Uuid::new_v4().to_string();
        set_request_session_id(&mut request, session_id.clone());
        repo.create_for_worker_queue(request, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
        assert!(matches!(
            repo.cancel_proof_request_by_session_id(&session_id).await.unwrap(),
            CancelProofRequestOutcome::UnsupportedBackend
        ));
    }
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_cancel_proof_request_blocks_replay_and_worker_session_writes() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());
    drain_claimable_compressed_jobs(&repo).await;

    let session_id = Uuid::new_v4().to_string();
    let mut request = compressed_request();
    set_request_session_id(&mut request, session_id.clone());
    repo.create_for_worker_queue(request.clone(), TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    let claim = repo
        .claim_next_proof_job(compressed_claim("cancel-worker", 1))
        .await
        .unwrap()
        .expect("compressed job should be claimed");
    assert_eq!(claim.session_id, session_id);

    assert!(matches!(
        repo.cancel_proof_request_by_session_id(&session_id).await.unwrap(),
        CancelProofRequestOutcome::Cancelled(_)
    ));

    // A replay with the default retry_failed = true must not requeue a cancelled request.
    assert!(matches!(
        repo.create_for_worker_queue(request, TEST_MAX_PROOF_RETRIES, true).await.unwrap(),
        CreateProofRequestOutcome::Cancelled(_)
    ));
    let row = repo.get_by_session_id(&session_id).await.unwrap().unwrap();
    assert_eq!(job_status(&pool, row.id).await, ProofJobStatus::Failed);
    assert_eq!(row.error_message.as_deref(), Some(PROOF_REQUEST_CANCELLED_MESSAGE));

    // The previous owner recording a backend session it submitted just before the cancel
    // is told the job was cancelled, so it can stop that backend proof.
    let recorded = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id,
            lock_id: claim.lock_id.expect("claimed job has lock"),
            worker_id: "cancel-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: "backend-after-cancel".to_owned(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(recorded, RecordSessionOutcome::Cancelled));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_delete_proof_request_by_session_id_deletes_terminal_rows() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    for status in ["SUCCEEDED", "FAILED"] {
        let explicit_id = Uuid::new_v4();
        let mut req = compressed_request();
        set_request_session_id(&mut req, explicit_id.to_string());

        let first = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
        assert!(matches!(first, CreateProofRequestOutcome::Created(id) if id == explicit_id));

        sqlx::query(
            "INSERT INTO proof_request_outbox (proof_request_id, request_params) VALUES ($1, '{}'::jsonb)",
        )
        .bind(explicit_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE proof_requests SET status = $1, job_status = $1, \
             result_payload = CASE WHEN $1 = 'SUCCEEDED' THEN '{}'::jsonb ELSE NULL END, \
             error_message = CASE WHEN $1 = 'FAILED' THEN 'simulated failure' ELSE NULL END, \
             completed_at = NOW() WHERE id = $2",
        )
        .bind(status)
        .bind(explicit_id)
        .execute(&pool)
        .await
        .unwrap();

        let outcome = repo
            .delete_proof_request_by_session_id(&explicit_id.to_string(), None, None)
            .await
            .unwrap();
        assert_eq!(outcome, DeleteProofRequestOutcome::Deleted);
        assert!(repo.get_by_session_id(&explicit_id.to_string()).await.unwrap().is_none());

        let outbox_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM proof_request_outbox WHERE proof_request_id = $1",
        )
        .bind(explicit_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(outbox_count, 0);
    }

    let missing = repo
        .delete_proof_request_by_session_id(&Uuid::new_v4().to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(missing, DeleteProofRequestOutcome::NotFound);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_delete_proof_request_by_session_id_rejects_non_terminal_row() {
    let repo = test_repo(test_pool().await);

    let explicit_id = Uuid::new_v4();
    let mut req = compressed_request();
    set_request_session_id(&mut req, explicit_id.to_string());

    let first = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(first, CreateProofRequestOutcome::Created(id) if id == explicit_id));

    let outcome = repo
        .delete_proof_request_by_session_id(&explicit_id.to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(outcome, DeleteProofRequestOutcome::NotCompleted(ProofStatus::Created));
    assert!(repo.get_by_session_id(&explicit_id.to_string()).await.unwrap().is_some());
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_delete_proof_request_by_session_id_rejects_stale_status_and_generation() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let explicit_id = Uuid::new_v4();
    let session_id = explicit_id.to_string();
    let mut req = compressed_request();
    set_request_session_id(&mut req, session_id.clone());

    let first =
        repo.create_for_worker_queue(req.clone(), TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(first, CreateProofRequestOutcome::Created(id) if id == explicit_id));
    let gen_a =
        u64::try_from(repo.get_by_session_id(&session_id).await.unwrap().unwrap().generation)
            .unwrap();

    // Fail generation A, then requeue in place via `create_for_worker_queue` and verify generation advances.
    sqlx::query(
        "UPDATE proof_requests SET status = 'FAILED', job_status = 'FAILED', \
         error_message = 'lease expired', completed_at = NOW() WHERE id = $1",
    )
    .bind(explicit_id)
    .execute(&pool)
    .await
    .unwrap();
    let requeued =
        repo.create_for_worker_queue(req.clone(), TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(requeued, CreateProofRequestOutcome::Requeued(id) if id == explicit_id));
    let gen_requeued =
        u64::try_from(repo.get_by_session_id(&session_id).await.unwrap().unwrap().generation)
            .unwrap();
    assert!(gen_requeued > gen_a, "in-place requeue must advance generation");

    // Simulate a stuck PENDING request retried via `retry_or_fail_stuck_request` and verify generation advances again.
    sqlx::query("UPDATE proof_requests SET status = 'PENDING' WHERE id = $1")
        .bind(explicit_id)
        .execute(&pool)
        .await
        .unwrap();
    let stuck_retry = repo
        .retry_or_fail_stuck_request(explicit_id, TEST_MAX_PROOF_RETRIES, "stuck in PENDING")
        .await
        .unwrap();
    assert!(matches!(stuck_retry, RetryOutcome::Retried));
    let gen_stuck_retried =
        u64::try_from(repo.get_by_session_id(&session_id).await.unwrap().unwrap().generation)
            .unwrap();
    assert!(gen_stuck_retried > gen_requeued, "stuck-request retry must advance generation");

    sqlx::query(
        "UPDATE proof_requests SET status = 'SUCCEEDED', job_status = 'SUCCEEDED', \
         result_payload = '{}'::jsonb, completed_at = NOW() WHERE id = $1",
    )
    .bind(explicit_id)
    .execute(&pool)
    .await
    .unwrap();

    // Stale Failed cleanup must not delete the newly Succeeded row.
    let stale_status = repo
        .delete_proof_request_by_session_id(&session_id, Some(ProofStatus::Failed), Some(gen_a))
        .await
        .unwrap();
    assert_eq!(stale_status, DeleteProofRequestOutcome::Stale(ProofStatus::Succeeded));
    assert!(repo.get_by_session_id(&session_id).await.unwrap().is_some());

    // Stale generation must not delete even if expected_status matches.
    let stale_requeue = repo
        .delete_proof_request_by_session_id(
            &session_id,
            Some(ProofStatus::Succeeded),
            Some(gen_requeued),
        )
        .await
        .unwrap();
    assert_eq!(stale_requeue, DeleteProofRequestOutcome::Stale(ProofStatus::Succeeded));
    assert!(repo.get_by_session_id(&session_id).await.unwrap().is_some());

    // Status-only rolling-upgrade guard must reject a Succeeded row and preserve it.
    let stale_status_only = repo
        .delete_proof_request_by_session_id(&session_id, Some(ProofStatus::Failed), None)
        .await
        .unwrap();
    assert_eq!(stale_status_only, DeleteProofRequestOutcome::Stale(ProofStatus::Succeeded));
    assert!(repo.get_by_session_id(&session_id).await.unwrap().is_some());

    // Generation-only guard must reject a newer-generation terminal row and preserve it.
    let stale_generation_only = repo
        .delete_proof_request_by_session_id(&session_id, None, Some(gen_requeued))
        .await
        .unwrap();
    assert_eq!(stale_generation_only, DeleteProofRequestOutcome::Stale(ProofStatus::Succeeded));
    assert!(repo.get_by_session_id(&session_id).await.unwrap().is_some());

    // Delete with the matching status and generation, then recreate the same UUID session_id.
    let deleted = repo
        .delete_proof_request_by_session_id(
            &session_id,
            Some(ProofStatus::Succeeded),
            Some(gen_stuck_retried),
        )
        .await
        .unwrap();
    assert_eq!(deleted, DeleteProofRequestOutcome::Deleted);

    let recreated = repo.create_for_worker_queue(req, TEST_MAX_PROOF_RETRIES, true).await.unwrap();
    assert!(matches!(recreated, CreateProofRequestOutcome::Created(id) if id == explicit_id));
    let gen_b =
        u64::try_from(repo.get_by_session_id(&session_id).await.unwrap().unwrap().generation)
            .unwrap();
    assert!(gen_b > gen_stuck_retried, "recreated row must receive a strictly greater generation");
    sqlx::query(
        "UPDATE proof_requests SET status = 'SUCCEEDED', job_status = 'SUCCEEDED', \
         result_payload = '{}'::jsonb, completed_at = NOW() WHERE id = $1",
    )
    .bind(explicit_id)
    .execute(&pool)
    .await
    .unwrap();

    // Retried delete from gen A must not delete recreated gen B even though UUID id matches.
    let stale_retry = repo
        .delete_proof_request_by_session_id(
            &session_id,
            Some(ProofStatus::Succeeded),
            Some(gen_stuck_retried),
        )
        .await
        .unwrap();
    assert_eq!(stale_retry, DeleteProofRequestOutcome::Stale(ProofStatus::Succeeded));
    assert!(repo.get_by_session_id(&session_id).await.unwrap().is_some());
}

// ============================================================
// Query tests
// ============================================================

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_list_with_filter() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    let id1 = enqueue(&repo, compressed_request()).await;
    let (id2, _backend_id) = setup_running_request(&pool, &repo).await;

    // List only CREATED
    let page = ProofRequestPage::try_new(100, 0).unwrap();
    let (created_list, _) = repo.list_with_offset(&[ProofStatus::Created], page).await.unwrap();
    let has_id1 = created_list.iter().any(|r| r.id == id1);
    let has_id2 = created_list.iter().any(|r| r.id == id2);
    assert!(has_id1, "CREATED request should be in list");
    assert!(!has_id2, "RUNNING request should not be in CREATED list");

    // List all
    let (all_list, _) = repo.list_with_offset(&[], page).await.unwrap();
    assert!(all_list.iter().any(|r| r.id == id1));
    assert!(all_list.iter().any(|r| r.id == id2));
}

// ============================================================
// Worker job claim tests (`claim_next_proof_job`)
// ============================================================

/// Build a claim with a long lease so claimed jobs stay out of the pool.
fn claim_job(
    worker_id: &str,
    api_proof_type: ApiProofType,
    tee_kinds: Vec<TeeKind>,
    zk_vms: Vec<ZkVmKind>,
    max_attempts: u32,
) -> ClaimProofJob {
    ClaimProofJob {
        worker_id: worker_id.to_owned(),
        api_proof_type,
        tee_kinds,
        zk_vms,
        zk_backends: if api_proof_type == ApiProofType::Tee {
            Vec::new()
        } else {
            vec![ZkBackend::Cluster]
        },
        lock_duration_seconds: 3600,
        max_attempts,
        abandon_cooldown_base_seconds: TEST_ABANDON_COOLDOWN_BASE_SECONDS,
    }
}

/// A TEE worker claim advertising AWS Nitro capability.
fn tee_claim(worker_id: &str, max_attempts: u32) -> ClaimProofJob {
    claim_job(worker_id, ApiProofType::Tee, vec![TeeKind::AwsNitro], vec![], max_attempts)
}

/// A compressed ZK worker claim advertising SP1 capability.
fn compressed_claim(worker_id: &str, max_attempts: u32) -> ClaimProofJob {
    claim_job(worker_id, ApiProofType::Compressed, vec![], vec![ZkVmKind::Sp1], max_attempts)
}

/// Drain every currently claimable TEE job by claiming it under a long lease, so
/// each test starts from a known-empty TEE queue. Holding the jobs `CLAIMED` with
/// an unexpired lock (rather than completing them) keeps this independent of the
/// worker submit API.
async fn drain_claimable_tee_jobs(repo: &ProofRequestRepo) {
    while repo
        .claim_next_proof_job(tee_claim("drain-worker", u32::MAX))
        .await
        .expect("drain claim should not error")
        .is_some()
    {}
}

/// Drain every currently claimable compressed job for tests that need to claim a
/// freshly inserted ZK request deterministically.
async fn drain_claimable_compressed_jobs(repo: &ProofRequestRepo) {
    while repo
        .claim_next_proof_job(compressed_claim("drain-zk-worker", u32::MAX))
        .await
        .expect("drain claim should not error")
        .is_some()
    {}
}

/// Force a job's lock to appear expired so it becomes reclaimable.
async fn expire_lock(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "UPDATE proof_requests SET lock_expires_at = NOW() - INTERVAL '1 hour' WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("expire lock should succeed");
}

/// Move a claim's start into the past so it appears `age_seconds` old.
async fn backdate_claim(pool: &PgPool, id: Uuid, age_seconds: i64) {
    sqlx::query(
        "UPDATE proof_requests \
         SET claimed_at = NOW() - ($2)::double precision * INTERVAL '1 second' WHERE id = $1",
    )
    .bind(id)
    .bind(age_seconds)
    .execute(pool)
    .await
    .expect("backdate claim should succeed");
}

/// Heartbeat a claimed job under [`SHORT_MAX_CLAIM_AGE_SECONDS`] for every proof type.
async fn heartbeat_short_claim_age(
    repo: &ProofRequestRepo,
    job: &ProofJob,
    worker_id: &str,
) -> HeartbeatOutcome {
    heartbeat_with_claim_ages(
        repo,
        job,
        worker_id,
        SHORT_MAX_CLAIM_AGE_SECONDS,
        SHORT_MAX_CLAIM_AGE_SECONDS,
    )
    .await
}

/// Heartbeat a claimed job with separate TEE and ZK claim-age caps.
async fn heartbeat_with_claim_ages(
    repo: &ProofRequestRepo,
    job: &ProofJob,
    worker_id: &str,
    max_tee_claim_age_seconds: u32,
    max_zk_claim_age_seconds: u32,
) -> HeartbeatOutcome {
    repo.heartbeat_proof_job(HeartbeatProofJob {
        session_id: job.session_id.clone(),
        lock_id: job.lock_id.expect("claimed job has lock"),
        worker_id: worker_id.to_owned(),
        lock_duration_seconds: CLAIM_AGE_TEST_LOCK_SECONDS,
        max_tee_claim_age_seconds,
        max_zk_claim_age_seconds,
    })
    .await
    .expect("heartbeat should not error")
}

fn compressed_result(bytes: Vec<u8>) -> ProtocolProofResult {
    ProtocolProofResult::Compressed(ZkProofResult {
        zk_vm: ZkVm::Sp1,
        proof: bytes.into(),
        execution_stats: None,
    })
}

fn uppercase_uuid_session_id() -> (Uuid, String) {
    let mut bytes = *Uuid::new_v4().as_bytes();
    bytes[0] = 0xaa;
    let id = Uuid::from_bytes(bytes);
    (id, id.to_string().to_uppercase())
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_claim_next_proof_job_claim_and_capabilities() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;

    // A worker advertising no matching capability claims nothing.
    let no_caps = claim_job("no-caps", ApiProofType::Tee, vec![], vec![], 3);
    assert!(repo.claim_next_proof_job(no_caps).await.unwrap().is_none());

    // A capable TEE worker claims the pending job and flips it to CLAIMED/RUNNING.
    let job = repo
        .claim_next_proof_job(tee_claim("worker-1", 3))
        .await
        .unwrap()
        .expect("the pending TEE job should be claimed");
    assert_eq!(job.id, id);
    assert_eq!(job.api_proof_type, ApiProofType::Tee);
    assert_eq!(job.job_status, ProofJobStatus::Claimed);
    assert_eq!(job.attempt, 1);
    assert_eq!(job.worker_id.as_deref(), Some("worker-1"));
    assert!(job.lock_id.is_some());
    assert!(job.lock_expires_at.is_some());
    assert!(job.claimed_at.is_some());
    assert!(job.last_heartbeat_at.is_some());
    assert_eq!(
        repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap().status,
        ProofStatus::Running
    );

    // The TEE queue is now drained, and a TEE worker never claims a ZK job.
    enqueue(&repo, compressed_request()).await;
    assert!(repo.claim_next_proof_job(tee_claim("worker-2", 3)).await.unwrap().is_none());

    // An empty backend list defaults to cluster. Block-number ordering may surface a lower-block
    // pending ZK job from another test, so we only assert the proof type.
    let mut zk = claim_job("zk-worker", ApiProofType::Compressed, vec![], vec![ZkVmKind::Sp1], 3);
    zk.zk_backends.clear();
    let job = repo
        .claim_next_proof_job(zk)
        .await
        .unwrap()
        .expect("a compressed job should be claimable by a ZK worker");
    assert_eq!(job.api_proof_type, ApiProofType::Compressed);
    assert_eq!(job.job_status, ProofJobStatus::Claimed);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_claim_next_proof_job_concurrent_workers_never_double_claim() {
    let pool = test_pool().await;
    let repo_a = test_repo(pool.clone());
    let repo_b = test_repo(pool.clone());

    drain_claimable_tee_jobs(&repo_a).await;
    let id = enqueue(&repo_a, tee_request()).await;

    let (a, b) = tokio::join!(
        repo_a.claim_next_proof_job(tee_claim("worker-a", 3)),
        repo_b.claim_next_proof_job(tee_claim("worker-b", 3)),
    );

    // Exactly one worker wins the single available job.
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!([&a, &b].into_iter().filter(|j| j.is_some()).count(), 1);
    let winner = a.or(b).unwrap();
    assert_eq!(winner.id, id);
    assert_eq!(winner.attempt, 1);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_claim_next_proof_job_orders_by_start_block_number() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    drain_claimable_compressed_jobs(&repo).await;
    let high_block_id = enqueue(&repo, compressed_request_at(200)).await;
    let low_block_id = enqueue(&repo, compressed_request_at(100)).await;

    let job = repo
        .claim_next_proof_job(compressed_claim("block-order-worker", 3))
        .await
        .unwrap()
        .expect("a compressed job should be claimable");

    assert_eq!(job.id, low_block_id);
    assert_ne!(job.id, high_block_id);
    assert_eq!(job.api_proof_type, ApiProofType::Compressed);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn nitro_claims_new_proposals_before_older_backfills() {
    let repo = test_repo(test_pool().await);
    drain_claimable_tee_jobs(&repo).await;

    let backfill = tee_request_at(300).with_claim_priority(ClaimPriority::Backfill);
    let CreateProofRequestOutcome::Created(backfill) =
        repo.create_for_worker_queue(backfill, TEST_MAX_PROOF_RETRIES, true).await.unwrap()
    else {
        panic!("backfill request should be created");
    };
    let CreateProofRequestOutcome::Created(proposal) = repo
        .create_for_worker_queue(tee_request_at(900), TEST_MAX_PROOF_RETRIES, true)
        .await
        .unwrap()
    else {
        panic!("proposal request should be created");
    };

    let first = repo.claim_next_proof_job(tee_claim("foreground", 3)).await.unwrap().unwrap();
    assert_eq!(first.id, proposal);
    let next = repo.claim_next_proof_job(tee_claim("backfill", 3)).await.unwrap().unwrap();
    assert_eq!(next.id, backfill);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn backfill_claims_stay_in_start_block_order() {
    let repo = test_repo(test_pool().await);
    drain_claimable_tee_jobs(&repo).await;

    let later =
        enqueue(&repo, tee_request_at(900).with_claim_priority(ClaimPriority::Backfill)).await;
    let earlier =
        enqueue(&repo, tee_request_at(300).with_claim_priority(ClaimPriority::Backfill)).await;

    let first = repo.claim_next_proof_job(tee_claim("backfill-a", 3)).await.unwrap().unwrap();
    assert_eq!(first.id, earlier);
    let next = repo.claim_next_proof_job(tee_claim("backfill-b", 3)).await.unwrap().unwrap();
    assert_eq!(next.id, later);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn zk_claims_normal_jobs_before_older_backfills() {
    let repo = test_repo(test_pool().await);
    drain_claimable_compressed_jobs(&repo).await;

    let backfill =
        enqueue(&repo, compressed_request_at(100).with_claim_priority(ClaimPriority::Backfill))
            .await;
    let normal = enqueue(&repo, compressed_request_at(900)).await;

    let first = repo.claim_next_proof_job(compressed_claim("zk-normal", 3)).await.unwrap().unwrap();
    assert_eq!((first.id, first.claim_priority), (normal, ClaimPriority::Normal));
    let next =
        repo.claim_next_proof_job(compressed_claim("zk-backfill", 3)).await.unwrap().unwrap();
    assert_eq!((next.id, next.claim_priority), (backfill, ClaimPriority::Backfill));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_claim_next_proof_job_expired_lock_lifecycle() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;

    // First claim, then expire the lock so it becomes reclaimable.
    let first = repo
        .claim_next_proof_job(tee_claim("worker-a", 2))
        .await
        .unwrap()
        .expect("first claim should succeed");
    assert_eq!(first.attempt, 1);
    expire_lock(&pool, id).await;

    // Reclaim issues a fresh lock and increments the attempt (1 < max_attempts 2).
    let second = repo
        .claim_next_proof_job(tee_claim("worker-b", 2))
        .await
        .unwrap()
        .expect("expired lock should be reclaimable");
    assert_eq!(second.id, id);
    assert_eq!(second.attempt, 2);
    assert_eq!(second.worker_id.as_deref(), Some("worker-b"));
    assert_ne!(second.lock_id, first.lock_id, "a fresh fencing token is issued");
    assert_eq!(second.retry_count, first.retry_count, "a reclaim is not a requeue");
    assert_eq!(second.created_at, first.created_at);

    // Once attempts are exhausted (2 == max_attempts), an expired lock is not reclaimed.
    expire_lock(&pool, id).await;
    assert!(
        repo.claim_next_proof_job(tee_claim("worker-c", 2)).await.unwrap().is_none(),
        "exhausted job must not be reclaimed"
    );
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_heartbeat_proof_job_guards_current_expired_and_reclaimed_locks() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_tee_jobs(&repo).await;
    let (explicit_id, uppercase_session_id) = uppercase_uuid_session_id();
    let mut request = tee_request();
    set_request_session_id(&mut request, uppercase_session_id.clone());
    let id = enqueue(&repo, request).await;
    assert_eq!(id, explicit_id);
    let first = repo
        .claim_next_proof_job(tee_claim("first-worker", 3))
        .await
        .unwrap()
        .expect("first claim should succeed");
    assert_eq!(first.id, id);
    let first_lock = first.lock_id.expect("first claim has lock");

    let updated = repo
        .heartbeat_proof_job(HeartbeatProofJob {
            session_id: uppercase_session_id.clone(),
            lock_id: first_lock,
            worker_id: "first-worker".to_owned(),
            lock_duration_seconds: 7200,
            max_tee_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
            max_zk_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
        })
        .await
        .unwrap();
    let HeartbeatOutcome::Updated(updated) = updated else {
        panic!("heartbeat should update the current lock");
    };
    assert_eq!(updated.id, id);
    assert_eq!(updated.lock_id, Some(first_lock));
    assert_eq!(updated.worker_id.as_deref(), Some("first-worker"));
    assert!(updated.lock_expires_at >= first.lock_expires_at);

    let stale = repo
        .heartbeat_proof_job(HeartbeatProofJob {
            session_id: uppercase_session_id.clone(),
            lock_id: Uuid::new_v4(),
            worker_id: "first-worker".to_owned(),
            lock_duration_seconds: 7200,
            max_tee_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
            max_zk_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
        })
        .await
        .unwrap();
    assert!(matches!(stale, HeartbeatOutcome::StaleLock(_)));

    expire_lock(&pool, id).await;

    let expired = repo
        .heartbeat_proof_job(HeartbeatProofJob {
            session_id: uppercase_session_id.clone(),
            lock_id: first_lock,
            worker_id: "first-worker".to_owned(),
            lock_duration_seconds: 3600,
            max_tee_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
            max_zk_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
        })
        .await
        .unwrap();
    assert!(matches!(expired, HeartbeatOutcome::Expired(_)));

    let second = repo
        .claim_next_proof_job(tee_claim("second-worker", 3))
        .await
        .unwrap()
        .expect("expired lock should be reclaimed");
    assert_ne!(second.lock_id, Some(first_lock));

    let stale = repo
        .heartbeat_proof_job(HeartbeatProofJob {
            session_id: uppercase_session_id,
            lock_id: first_lock,
            worker_id: "first-worker".to_owned(),
            lock_duration_seconds: 3600,
            max_tee_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
            max_zk_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
        })
        .await
        .unwrap();
    assert!(matches!(stale, HeartbeatOutcome::StaleLock(_)));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_heartbeat_proof_job_renews_fully_before_claim_age() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;
    let job = repo
        .claim_next_proof_job(tee_claim("age-renew-worker", 2))
        .await
        .unwrap()
        .expect("claim should succeed");

    // Ten seconds short of the maximum age, the lease still renews in full even though
    // the new expiry lands past the cap.
    backdate_claim(&pool, id, i64::from(SHORT_MAX_CLAIM_AGE_SECONDS) - 10).await;
    let outcome = heartbeat_short_claim_age(&repo, &job, "age-renew-worker").await;
    let HeartbeatOutcome::Updated(renewed) = outcome else {
        panic!("heartbeat before the maximum age should renew, got {outcome:?}");
    };
    let claimed_at = renewed.claimed_at.expect("claim sets claimed_at");
    let heartbeat_at = renewed.last_heartbeat_at.expect("renewal records the heartbeat");
    let expires_at = renewed.lock_expires_at.expect("renewal sets the lease");
    assert_eq!(expires_at, heartbeat_at + TimeDelta::seconds(CLAIM_AGE_TEST_LOCK_SECONDS.into()));
    assert!(expires_at > claimed_at + TimeDelta::seconds(SHORT_MAX_CLAIM_AGE_SECONDS.into()));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_heartbeat_proof_job_ends_claim_at_max_age() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;
    let first = repo
        .claim_next_proof_job(tee_claim("age-worker-a", 2))
        .await
        .unwrap()
        .expect("first claim should succeed");
    let outcome = heartbeat_short_claim_age(&repo, &first, "age-worker-a").await;
    let HeartbeatOutcome::Updated(renewed) = outcome else {
        panic!("heartbeat on a young claim should renew, got {outcome:?}");
    };

    // The first heartbeat past the maximum age ends the lease at exactly the cap, which is
    // already in the past, and does not record the heartbeat.
    backdate_claim(&pool, id, 2 * i64::from(SHORT_MAX_CLAIM_AGE_SECONDS)).await;
    let outcome = heartbeat_short_claim_age(&repo, &first, "age-worker-a").await;
    let HeartbeatOutcome::ClaimAgeExceeded(ended) = outcome else {
        panic!("heartbeat past the maximum age should end the claim, got {outcome:?}");
    };
    let claimed_at = ended.claimed_at.expect("claim sets claimed_at");
    assert_eq!(
        ended.lock_expires_at,
        Some(claimed_at + TimeDelta::seconds(SHORT_MAX_CLAIM_AGE_SECONDS.into()))
    );
    assert_eq!(ended.last_heartbeat_at, renewed.last_heartbeat_at);

    // A repeat heartbeat still reports the age bound, as a claim that was already ended.
    let outcome = heartbeat_short_claim_age(&repo, &first, "age-worker-a").await;
    assert!(matches!(outcome, HeartbeatOutcome::ClaimAgeAlreadyExceeded(_)), "got {outcome:?}");

    // The job is reclaimable at once, and the new claim starts a fresh age.
    let second = repo
        .claim_next_proof_job(tee_claim("age-worker-b", 2))
        .await
        .unwrap()
        .expect("a claim ended for age should be reclaimable");
    assert_eq!(second.id, id);
    assert_eq!(second.attempt, 2);
    assert_eq!(second.worker_id.as_deref(), Some("age-worker-b"));
    let outcome = heartbeat_short_claim_age(&repo, &second, "age-worker-b").await;
    assert!(matches!(outcome, HeartbeatOutcome::Updated(_)), "got {outcome:?}");

    // With attempts exhausted, the reaper fails a claim ended for age.
    backdate_claim(&pool, id, 2 * i64::from(SHORT_MAX_CLAIM_AGE_SECONDS)).await;
    let outcome = heartbeat_short_claim_age(&repo, &second, "age-worker-b").await;
    assert!(matches!(outcome, HeartbeatOutcome::ClaimAgeExceeded(_)), "got {outcome:?}");
    let failed = repo
        .fail_expired_proof_jobs(FailExpiredProofJobs {
            max_attempts: 2,
            batch_size: 100,
            error_message: "worker lock expired after retry budget",
        })
        .await
        .unwrap();
    assert!(failed.iter().any(|job| job.id == id), "exhausted over-age job should fail");
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_heartbeat_proof_job_applies_claim_age_cap_by_proof_type() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    // Run once with only the TEE cap short and once with only the ZK cap short, so each
    // job type is shown to follow its own cap and ignore the other.
    for tee_cap_is_short in [true, false] {
        let (tee_cap, zk_cap) = if tee_cap_is_short {
            (SHORT_MAX_CLAIM_AGE_SECONDS, TEST_MAX_CLAIM_AGE_SECONDS)
        } else {
            (TEST_MAX_CLAIM_AGE_SECONDS, SHORT_MAX_CLAIM_AGE_SECONDS)
        };

        drain_claimable_tee_jobs(&repo).await;
        drain_claimable_compressed_jobs(&repo).await;
        let tee_id = enqueue(&repo, tee_request()).await;
        let zk_id = enqueue(&repo, compressed_request()).await;
        let tee_job = repo
            .claim_next_proof_job(tee_claim("cap-tee-worker", 2))
            .await
            .unwrap()
            .expect("TEE claim should succeed");
        let zk_job = repo
            .claim_next_proof_job(compressed_claim("cap-zk-worker", 2))
            .await
            .unwrap()
            .expect("ZK claim should succeed");
        assert_eq!(tee_job.id, tee_id);
        assert_eq!(zk_job.id, zk_id);

        // Both claims are past the short cap and well within the long one.
        backdate_claim(&pool, tee_id, 2 * i64::from(SHORT_MAX_CLAIM_AGE_SECONDS)).await;
        backdate_claim(&pool, zk_id, 2 * i64::from(SHORT_MAX_CLAIM_AGE_SECONDS)).await;
        let (over_age, over_age_worker, within_age, within_age_worker) = if tee_cap_is_short {
            (&tee_job, "cap-tee-worker", &zk_job, "cap-zk-worker")
        } else {
            (&zk_job, "cap-zk-worker", &tee_job, "cap-tee-worker")
        };

        let outcome =
            heartbeat_with_claim_ages(&repo, within_age, within_age_worker, tee_cap, zk_cap).await;
        assert!(
            matches!(outcome, HeartbeatOutcome::Updated(_)),
            "job under its own cap should renew (tee_cap_is_short = {tee_cap_is_short}), got {outcome:?}"
        );

        let outcome =
            heartbeat_with_claim_ages(&repo, over_age, over_age_worker, tee_cap, zk_cap).await;
        let HeartbeatOutcome::ClaimAgeExceeded(ended) = outcome else {
            panic!(
                "job over its own cap should end (tee_cap_is_short = {tee_cap_is_short}), got {outcome:?}"
            );
        };
        let claimed_at = ended.claimed_at.expect("claim sets claimed_at");
        assert_eq!(
            ended.lock_expires_at,
            Some(claimed_at + TimeDelta::seconds(SHORT_MAX_CLAIM_AGE_SECONDS.into()))
        );

        // The repeat is classified after the update matches nothing, using the same cap.
        let outcome =
            heartbeat_with_claim_ages(&repo, over_age, over_age_worker, tee_cap, zk_cap).await;
        assert!(
            matches!(outcome, HeartbeatOutcome::ClaimAgeAlreadyExceeded(_)),
            "repeat heartbeat should report the age bound (tee_cap_is_short = {tee_cap_is_short}), got {outcome:?}"
        );
    }
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_heartbeat_proof_job_reports_lapsed_lease_as_expired() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;
    let job = repo
        .claim_next_proof_job(tee_claim("age-lapsed-worker", 2))
        .await
        .unwrap()
        .expect("claim should succeed");

    // A lease that lapsed on a claim younger than the maximum age was missed, not aged out.
    expire_lock(&pool, id).await;
    let outcome = heartbeat_short_claim_age(&repo, &job, "age-lapsed-worker").await;
    assert!(matches!(outcome, HeartbeatOutcome::Expired(_)), "got {outcome:?}");

    // The claim is now over the maximum age, but its lease did not end at the cap value,
    // so a missed heartbeat ended it, not the age bound.
    backdate_claim(&pool, id, 3 * i64::from(SHORT_MAX_CLAIM_AGE_SECONDS)).await;
    let outcome = heartbeat_short_claim_age(&repo, &job, "age-lapsed-worker").await;
    assert!(matches!(outcome, HeartbeatOutcome::Expired(_)), "got {outcome:?}");
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_abandon_proof_job_requeues_then_terminally_fails_with_fencing() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    drain_claimable_compressed_jobs(&repo).await;
    let session_id = Uuid::new_v4().to_string();
    let mut request = compressed_request();
    set_request_session_id(&mut request, session_id.clone());
    let id = enqueue(&repo, request).await;
    let initial_generation =
        repo.get_by_session_id(&id.to_string()).await.unwrap().expect("created row").generation;
    let first = repo
        .claim_next_proof_job(compressed_claim("abandon-worker-a", 2))
        .await
        .unwrap()
        .expect("first claim should succeed");
    let first_lock = first.lock_id.expect("first claim has lock");

    repo.record_worker_proof_session(WorkerSessionUpsert {
        session_id: session_id.clone(),
        lock_id: first_lock,
        worker_id: "abandon-worker-a".to_owned(),
        session_type: SessionType::Stark,
        backend_session_id: "abandon-backend-session".to_owned(),
        status: SessionStatus::Running,
        error_message: None,
        expected_journal_digest: None,
    })
    .await
    .unwrap();

    let stale = repo
        .abandon_proof_job(AbandonProofJob {
            session_id: session_id.clone(),
            lock_id: Uuid::new_v4(),
            worker_id: "abandon-worker-a".to_owned(),
            error_message: "stale failure".to_owned(),
            max_attempts: 2,
        })
        .await
        .unwrap();
    assert!(matches!(stale, AbandonProofOutcome::StaleLock(_)));

    let requeued = repo
        .abandon_proof_job(AbandonProofJob {
            session_id: session_id.clone(),
            lock_id: first_lock,
            worker_id: "abandon-worker-a".to_owned(),
            error_message: "first generation failure".to_owned(),
            max_attempts: 2,
        })
        .await
        .unwrap();
    let AbandonProofOutcome::Requeued(requeued) = requeued else {
        panic!("first abandon should requeue the job");
    };
    assert_eq!(requeued.attempt, 1);
    assert_eq!(requeued.job_status, ProofJobStatus::Pending);
    assert!(requeued.lock_id.is_none());
    assert!(requeued.error_message.is_none());
    let requeued_generation =
        repo.get_by_session_id(&id.to_string()).await.unwrap().expect("requeued row").generation;
    assert!(
        requeued_generation > initial_generation,
        "non-exhausted abandon must advance generation"
    );
    assert_eq!(
        repo.get_active_session(&session_id, SessionType::Stark)
            .await
            .unwrap()
            .expect("active session should survive requeue")
            .backend_session_id,
        "abandon-backend-session"
    );

    let second = repo
        .claim_next_proof_job(compressed_claim("abandon-worker-b", 2))
        .await
        .unwrap()
        .expect("abandoned job should be immediately reclaimable");
    assert_eq!(second.id, id);
    assert_eq!(second.attempt, 2);
    let second_lock = second.lock_id.expect("second claim has lock");

    let old_fence = repo
        .abandon_proof_job(AbandonProofJob {
            session_id: session_id.clone(),
            lock_id: first_lock,
            worker_id: "abandon-worker-a".to_owned(),
            error_message: "old worker failure".to_owned(),
            max_attempts: 2,
        })
        .await
        .unwrap();
    assert!(matches!(old_fence, AbandonProofOutcome::StaleLock(_)));

    let failed = repo
        .abandon_proof_job(AbandonProofJob {
            session_id: session_id.clone(),
            lock_id: second_lock,
            worker_id: "abandon-worker-b".to_owned(),
            error_message: "final generation failure".to_owned(),
            max_attempts: 2,
        })
        .await
        .unwrap();
    let AbandonProofOutcome::Failed(failed) = failed else {
        panic!("second abandon should exhaust the reclaim budget");
    };
    assert_eq!(failed.job_status, ProofJobStatus::Failed);
    assert_eq!(failed.attempt, 2);
    assert_eq!(failed.error_message.as_deref(), Some("final generation failure"));
    let failed_generation =
        repo.get_by_session_id(&id.to_string()).await.unwrap().expect("failed row").generation;
    assert_eq!(
        failed_generation, requeued_generation,
        "exhausted abandon must preserve generation"
    );
    assert!(repo.get_active_session(&session_id, SessionType::Stark).await.unwrap().is_none());
    let sessions = repo.get_sessions_for_request(id).await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].status, SessionStatus::Failed);
    assert_eq!(sessions[0].error_message.as_deref(), Some("final generation failure"));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_complete_claimed_proof_job_guards_and_stores_result() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    drain_claimable_compressed_jobs(&repo).await;
    let (explicit_id, uppercase_session_id) = uppercase_uuid_session_id();
    let mut request = compressed_request();
    set_request_session_id(&mut request, uppercase_session_id.clone());
    let id = enqueue(&repo, request).await;
    assert_eq!(id, explicit_id);
    let claimed = repo
        .claim_next_proof_job(compressed_claim("submit-worker", 3))
        .await
        .unwrap()
        .expect("compressed job should be claimed");
    assert_eq!(claimed.id, id);
    let lock_id = claimed.lock_id.expect("claimed job has lock");

    let stale = repo
        .complete_claimed_proof_job(CompleteClaimedProofJob {
            session_id: uppercase_session_id.clone(),
            lock_id: Uuid::new_v4(),
            worker_id: "submit-worker".to_owned(),
            result: compressed_result(vec![0xde, 0xad]),
        })
        .await
        .unwrap();
    assert!(matches!(stale, SubmitProofOutcome::StaleLock(_)));
    assert!(
        repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap().result_payload.is_none()
    );

    let result = compressed_result(vec![0xca, 0xfe]);
    let submitted = repo
        .complete_claimed_proof_job(CompleteClaimedProofJob {
            session_id: uppercase_session_id.clone(),
            lock_id,
            worker_id: "submit-worker".to_owned(),
            result: result.clone(),
        })
        .await
        .unwrap();
    let SubmitProofOutcome::Completed(completed) = submitted else {
        panic!("submit should complete the current claim");
    };
    assert_eq!(completed.job_status, ProofJobStatus::Succeeded);
    assert!(completed.completed_at.is_some());

    let req = repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap();
    assert_eq!(req.status, ProofStatus::Succeeded);
    assert_eq!(req.stark_receipt.as_deref(), Some(&[0xca, 0xfe][..]));
    assert!(req.snark_receipt.is_none());
    assert_eq!(req.submitted_by_worker_id.as_deref(), Some("submit-worker"));
    assert_eq!(req.submitted_lock_id, Some(lock_id.to_string()));
    let stored: ProtocolProofResult =
        serde_json::from_value(req.result_payload.expect("result payload should be stored"))
            .expect("stored result should deserialize");
    assert_eq!(stored, result);

    // An identical retry from the same worker/lock is idempotent.
    let replay = repo
        .complete_claimed_proof_job(CompleteClaimedProofJob {
            session_id: uppercase_session_id.clone(),
            lock_id,
            worker_id: "submit-worker".to_owned(),
            result: result.clone(),
        })
        .await
        .unwrap();
    let SubmitProofOutcome::AlreadyCompleted(replayed) = replay else {
        panic!("identical retry should be idempotent");
    };
    assert_eq!(replayed.job_status, ProofJobStatus::Succeeded);
    assert_eq!(
        repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap().stark_receipt.as_deref(),
        Some(&[0xca, 0xfe][..])
    );

    // Same worker/lock, different payload: conflict, stored result kept.
    let conflict = repo
        .complete_claimed_proof_job(CompleteClaimedProofJob {
            session_id: uppercase_session_id.clone(),
            lock_id,
            worker_id: "submit-worker".to_owned(),
            result: compressed_result(vec![0xba, 0xad]),
        })
        .await
        .unwrap();
    assert!(matches!(conflict, SubmitProofOutcome::ResultConflict { .. }));
    assert_eq!(
        repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap().stark_receipt.as_deref(),
        Some(&[0xca, 0xfe][..])
    );

    // A retry that no longer owns the lock still sees a terminal job.
    let foreign = repo
        .complete_claimed_proof_job(CompleteClaimedProofJob {
            session_id: uppercase_session_id,
            lock_id: Uuid::new_v4(),
            worker_id: "submit-worker".to_owned(),
            result: result.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(foreign, SubmitProofOutcome::Terminal(_)));
    assert_eq!(
        repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap().stark_receipt.as_deref(),
        Some(&[0xca, 0xfe][..])
    );
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_delete_proof_requests_by_tee_signer() {
    let pool = test_pool().await;
    let repo = test_repo(pool);
    let signer = "0x1111111111111111111111111111111111111111";
    let other_signer = "0x2222222222222222222222222222222222222222";

    drain_claimable_tee_jobs(&repo).await;
    let mut ids = Vec::new();
    for submitted_signer in [signer, signer, other_signer] {
        let id = enqueue(&repo, tee_request()).await;
        let claimed = repo
            .claim_next_proof_job(tee_claim("batch-delete-worker", 3))
            .await
            .unwrap()
            .expect("TEE job should be claimed");
        assert_eq!(claimed.id, id);
        let outcome = repo
            .complete_claimed_proof_job(CompleteClaimedProofJob {
                session_id: claimed.session_id,
                lock_id: claimed.lock_id.expect("claimed job has lock"),
                worker_id: "batch-delete-worker".to_owned(),
                result: ProtocolProofResult::Tee(TeeProofResult {
                    aggregate_proposal: Proposal {
                        output_root: Default::default(),
                        signature: Default::default(),
                        l1_origin_hash: Default::default(),
                        l1_origin_number: 0,
                        l2_block_number: 0,
                        prev_output_root: Default::default(),
                        config_hash: Default::default(),
                        schedule_id: Default::default(),
                    },
                    intermediate_roots: vec![],
                    tee_kind: ProtocolTeeKind::AwsNitro,
                    tee_signer: submitted_signer.parse().unwrap(),
                }),
            })
            .await
            .unwrap();
        assert!(matches!(outcome, SubmitProofOutcome::Completed(_)));
        ids.push(id);
    }

    assert_eq!(repo.delete_proof_requests_by_tee_signer(signer).await.unwrap(), 2);
    assert!(repo.get_by_session_id(&ids[0].to_string()).await.unwrap().is_none());
    assert!(repo.get_by_session_id(&ids[1].to_string()).await.unwrap().is_none());
    let result: ProtocolProofResult = serde_json::from_value(
        repo.get_by_session_id(&ids[2].to_string()).await.unwrap().unwrap().result_payload.unwrap(),
    )
    .unwrap();
    let ProtocolProofResult::Tee(result) = result else { panic!("expected TEE proof") };
    assert_eq!(result.tee_signer, other_signer.parse::<Address>().unwrap());

    assert_eq!(repo.delete_proof_requests_by_tee_signer(other_signer).await.unwrap(), 1);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_delete_stale_tee_proof_requests() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());
    let proposer: Address = "0xAbCdEf0123456789aBcDeF0123456789AbCdEf01".parse().unwrap();
    let other_proposer: Address = "0x2222222222222222222222222222222222222222".parse().unwrap();
    let tee_signer: Address = "0x3333333333333333333333333333333333333333".parse().unwrap();

    drain_claimable_tee_jobs(&repo).await;
    let make_tee = |target_block: u64, l1_head_number: u64, req_proposer: Address| {
        let mut proof = PrimitiveProofRequest::for_tests(target_block, 30);
        proof.l1_head_number = l1_head_number;
        proof.proposer = req_proposer;
        CreateProofRequest::new(ProtocolProofRequest {
            session_id: Uuid::new_v4().to_string(),
            request: ProtocolProofRequestKind::Tee(TeeProofRequest {
                proof,
                tee_kind: ProtocolTeeKind::AwsNitro,
            }),
        })
        .expect("TEE request should validate")
    };
    let complete_tee = |repo: ProofRequestRepo, target_block: u64, l1_origin_number: u64| async move {
        let claimed = repo
            .claim_next_proof_job(tee_claim("stale-delete-worker", 3))
            .await
            .unwrap()
            .expect("TEE job should be claimed");
        let outcome = repo
            .complete_claimed_proof_job(CompleteClaimedProofJob {
                session_id: claimed.session_id,
                lock_id: claimed.lock_id.expect("claimed job has lock"),
                worker_id: "stale-delete-worker".to_owned(),
                result: ProtocolProofResult::Tee(TeeProofResult {
                    aggregate_proposal: Proposal {
                        output_root: Default::default(),
                        signature: Default::default(),
                        l1_origin_hash: Default::default(),
                        l1_origin_number,
                        l2_block_number: target_block,
                        prev_output_root: Default::default(),
                        config_hash: Default::default(),
                        schedule_id: Default::default(),
                    },
                    intermediate_roots: vec![],
                    tee_kind: ProtocolTeeKind::AwsNitro,
                    tee_signer,
                }),
            })
            .await
            .unwrap();
        assert!(matches!(outcome, SubmitProofOutcome::Completed(_)));
    };

    // 1. Historical succeeded proof below min_l2_block_number -> must stay.
    let historical_id = enqueue(&repo, make_tee(500, 19_000, proposer)).await;
    complete_tee(repo.clone(), 500, 19_000).await;
    // 2. Stale succeeded proof at min_l2_block_number -> must be deleted.
    let stale_succeeded_id = enqueue(&repo, make_tee(600, 19_900, proposer)).await;
    complete_tee(repo.clone(), 600, 19_900).await;
    // 3. Fresh succeeded proof above max_l1_origin_number -> must stay.
    let fresh_succeeded_id = enqueue(&repo, make_tee(700, 21_000, proposer)).await;
    complete_tee(repo.clone(), 700, 21_000).await;
    // 4. Another proposer's stale succeeded proof -> must stay.
    let other_proposer_id = enqueue(&repo, make_tee(800, 19_900, other_proposer)).await;
    complete_tee(repo.clone(), 800, 19_900).await;
    // 4b. Succeeded proof whose signed proposal origin is stale even though the request had a
    //     fresher l1_head_number -> result_payload takes precedence, so it must be deleted.
    let stale_result_override_id = enqueue(&repo, make_tee(850, 25_000, proposer)).await;
    complete_tee(repo.clone(), 850, 19_950).await;
    // 4c. Succeeded proof whose signed proposal origin is fresh even though the request had a
    //     stale l1_head_number -> result_payload takes precedence, so it must stay.
    let fresh_result_override_id = enqueue(&repo, make_tee(875, 19_900, proposer)).await;
    complete_tee(repo.clone(), 875, 21_500).await;
    // 5. Claimed (in-flight) stale TEE job -> must stay.
    let claimed_id = enqueue(&repo, make_tee(900, 19_900, proposer)).await;
    let claimed = repo
        .claim_next_proof_job(tee_claim("stale-delete-worker", 3))
        .await
        .unwrap()
        .expect("in-flight job should be claimed");
    assert_eq!(claimed.id, claimed_id);
    // 5b. Expired-lock claimed stale TEE job -> reclaimable, so must be deleted.
    let expired_claimed_id = enqueue(&repo, make_tee(950, 19_900, proposer)).await;
    let expired_claimed = repo
        .claim_next_proof_job(tee_claim("stale-delete-worker", 3))
        .await
        .unwrap()
        .expect("expired-lock job should be claimed");
    assert_eq!(expired_claimed.id, expired_claimed_id);
    expire_lock(&pool, expired_claimed_id).await;
    // 6. Unclaimed queued stale TEE job -> must be deleted.
    let stale_queued_id = enqueue(&repo, make_tee(1_000, 20_000, proposer)).await;
    // 7. Unrelated compressed ZK job -> must stay.
    let zk_id = enqueue(&repo, compressed_request_at(1_100)).await;

    let deleted =
        repo.delete_stale_tee_proof_requests(&format!("{proposer}"), 600, 20_000).await.unwrap();
    assert_eq!(deleted, 4);
    assert!(repo.get_by_session_id(&stale_succeeded_id.to_string()).await.unwrap().is_none());
    assert!(repo.get_by_session_id(&stale_queued_id.to_string()).await.unwrap().is_none());
    assert!(repo.get_by_session_id(&stale_result_override_id.to_string()).await.unwrap().is_none());
    assert!(repo.get_by_session_id(&expired_claimed_id.to_string()).await.unwrap().is_none());
    assert!(repo.get_by_session_id(&historical_id.to_string()).await.unwrap().is_some());
    assert!(repo.get_by_session_id(&fresh_succeeded_id.to_string()).await.unwrap().is_some());
    assert!(repo.get_by_session_id(&fresh_result_override_id.to_string()).await.unwrap().is_some());
    assert!(repo.get_by_session_id(&other_proposer_id.to_string()).await.unwrap().is_some());
    assert!(repo.get_by_session_id(&claimed_id.to_string()).await.unwrap().is_some());
    assert!(repo.get_by_session_id(&zk_id.to_string()).await.unwrap().is_some());
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_complete_claimed_proof_job_rejects_mismatched_result() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_compressed_jobs(&repo).await;
    let id = enqueue(&repo, compressed_request()).await;
    let claimed = repo
        .claim_next_proof_job(compressed_claim("mismatch-worker", 3))
        .await
        .unwrap()
        .expect("compressed job should be claimed");
    let lock_id = claimed.lock_id.expect("claimed job has lock");

    // Non-owners are rejected before result-type validation, so mismatched
    // submissions do not expose the job's expected proof result shape.
    let stale_mismatch = repo
        .complete_claimed_proof_job(CompleteClaimedProofJob {
            session_id: claimed.session_id.clone(),
            lock_id: Uuid::new_v4(),
            worker_id: "non-owner".to_owned(),
            result: ProtocolProofResult::SnarkPlonk(SnarkPlonkProofResult {
                proof: ZkProofResult {
                    zk_vm: ZkVm::Sp1,
                    proof: vec![0x01].into(),
                    execution_stats: None,
                },
            }),
        })
        .await
        .unwrap();
    assert!(matches!(stale_mismatch, SubmitProofOutcome::StaleLock(_)));

    // A valid lock for a compressed job must not store a SNARK result.
    let mismatch = repo
        .complete_claimed_proof_job(CompleteClaimedProofJob {
            session_id: claimed.session_id.clone(),
            lock_id,
            worker_id: "mismatch-worker".to_owned(),
            result: ProtocolProofResult::SnarkPlonk(SnarkPlonkProofResult {
                proof: ZkProofResult {
                    zk_vm: ZkVm::Sp1,
                    proof: vec![0x01].into(),
                    execution_stats: None,
                },
            }),
        })
        .await
        .unwrap();
    assert!(matches!(mismatch, SubmitProofOutcome::ResultMismatch { .. }));

    // The job is left untouched.
    assert_eq!(job_status(&pool, id).await, ProofJobStatus::Claimed);
    assert!(
        repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap().result_payload.is_none()
    );
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_fail_expired_proof_jobs_enforces_retry_exhaustion() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;
    let first = repo
        .claim_next_proof_job(tee_claim("retry-worker-a", 2))
        .await
        .unwrap()
        .expect("first claim should succeed");
    expire_lock(&pool, id).await;

    let failed = repo
        .fail_expired_proof_jobs(FailExpiredProofJobs {
            max_attempts: 2,
            batch_size: 100,
            error_message: "worker lock expired after retry budget",
        })
        .await
        .unwrap();
    assert!(failed.iter().all(|job| job.id != id), "attempt 1 is still under the retry budget");

    let second = repo
        .claim_next_proof_job(tee_claim("retry-worker-b", 2))
        .await
        .unwrap()
        .expect("second claim should succeed before exhaustion");
    assert_eq!(second.id, id);
    assert_eq!(second.attempt, 2);
    assert_ne!(second.lock_id, first.lock_id);
    expire_lock(&pool, id).await;

    let failed = repo
        .fail_expired_proof_jobs(FailExpiredProofJobs {
            max_attempts: 2,
            batch_size: 100,
            error_message: "worker lock expired after retry budget",
        })
        .await
        .unwrap();
    let job = failed.iter().find(|job| job.id == id).expect("exhausted job should fail");
    assert_eq!(job.job_status, ProofJobStatus::Failed);
    assert!(job.completed_at.is_some());
    assert_eq!(job.error_message.as_deref(), Some("worker lock expired after retry budget"));

    let req = repo.get_by_session_id(&id.to_string()).await.unwrap().unwrap();
    assert_eq!(req.status, ProofStatus::Failed);
    assert_eq!(req.error_message.as_deref(), Some("worker lock expired after retry budget"));
    assert!(req.completed_at.is_some());

    let terminal = repo
        .heartbeat_proof_job(HeartbeatProofJob {
            session_id: second.session_id,
            lock_id: second.lock_id.expect("second claim has lock"),
            worker_id: "retry-worker-b".to_owned(),
            lock_duration_seconds: 3600,
            max_tee_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
            max_zk_claim_age_seconds: TEST_MAX_CLAIM_AGE_SECONDS,
        })
        .await
        .unwrap();
    assert!(matches!(terminal, HeartbeatOutcome::Terminal(_)));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_fail_expired_proof_jobs_honors_batch_size() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_tee_jobs(&repo).await;
    let ids = [
        enqueue(&repo, tee_request()).await,
        enqueue(&repo, tee_request()).await,
        enqueue(&repo, tee_request()).await,
    ];

    for _ in ids {
        let claimed = repo
            .claim_next_proof_job(tee_claim("batch-reaper-worker", 1))
            .await
            .unwrap()
            .expect("pending job should be claimed");
        assert!(ids.contains(&claimed.id));
        expire_lock(&pool, claimed.id).await;
    }

    let first_batch = repo
        .fail_expired_proof_jobs(FailExpiredProofJobs {
            max_attempts: 1,
            batch_size: 2,
            error_message: "worker lock expired after retry budget",
        })
        .await
        .unwrap();
    assert_eq!(first_batch.len(), 2);
    assert!(first_batch.iter().all(|job| ids.contains(&job.id)));

    let second_batch = repo
        .fail_expired_proof_jobs(FailExpiredProofJobs {
            max_attempts: 1,
            batch_size: 2,
            error_message: "worker lock expired after retry budget",
        })
        .await
        .unwrap();
    assert_eq!(second_batch.len(), 1);
    assert!(ids.contains(&second_batch[0].id));

    let final_batch = repo
        .fail_expired_proof_jobs(FailExpiredProofJobs {
            max_attempts: 1,
            batch_size: 2,
            error_message: "worker lock expired after retry budget",
        })
        .await
        .unwrap();
    assert!(final_batch.is_empty());
}

// ============================================================
// Worker backend session tracking (`record_worker_proof_session` / `get_active_session`)
// ============================================================

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_record_worker_proof_session_records_resumes_and_updates() {
    let pool = test_pool().await;
    let repo = test_repo(pool);

    drain_claimable_compressed_jobs(&repo).await;
    let id = enqueue(&repo, compressed_request()).await;
    let claimed = repo
        .claim_next_proof_job(compressed_claim("session-record-worker", 3))
        .await
        .unwrap()
        .expect("compressed job should be claimed");
    assert_eq!(claimed.id, id);
    let session_id = claimed.session_id.clone();
    let lock_id = claimed.lock_id.expect("claimed job has lock");
    let backend_id = format!("cluster-proof-{}", Uuid::new_v4());
    let updated_backend_id = format!("cluster-proof-{}", Uuid::new_v4());

    assert!(repo.get_active_session(&session_id, SessionType::Stark).await.unwrap().is_none());

    let recorded = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-record-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: backend_id.clone(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    let RecordSessionOutcome::Recorded(session) = recorded else {
        panic!("record should succeed for the current lock holder");
    };
    assert_eq!(session.backend_session_id, backend_id);
    assert_eq!(session.status, SessionStatus::Running);

    let active = repo
        .get_active_session(&session_id, SessionType::Stark)
        .await
        .unwrap()
        .expect("running session should be active");
    assert_eq!(active.backend_session_id, backend_id);

    // Re-recording updates the single active row in place rather than inserting a new one.
    let updated = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-record-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: updated_backend_id.clone(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(updated, RecordSessionOutcome::Recorded(_)));

    for status in [SessionStatus::Completed, SessionStatus::Failed] {
        let terminal_status = repo
            .record_worker_proof_session(WorkerSessionUpsert {
                session_id: session_id.clone(),
                lock_id,
                worker_id: "session-record-worker".to_owned(),
                session_type: SessionType::Stark,
                backend_session_id: format!("cluster-proof-{}", Uuid::new_v4()),
                status,
                error_message: Some("terminal status should not be written".to_owned()),
                expected_journal_digest: None,
            })
            .await
            .unwrap();
        assert!(matches!(terminal_status, RecordSessionOutcome::TerminalSessionStatus));
    }

    let active = repo
        .get_active_session(&session_id, SessionType::Stark)
        .await
        .unwrap()
        .expect("running session should stay active after terminal status rejection");
    assert_eq!(active.backend_session_id, updated_backend_id);

    let stored = repo
        .get_sessions_for_request(id)
        .await
        .unwrap()
        .into_iter()
        .find(|session| session.backend_session_id == updated_backend_id)
        .expect("session row should persist");
    assert_eq!(stored.status, SessionStatus::Running);
    assert!(stored.error_message.is_none());
    assert_eq!(stored.proof_request_id, id);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_record_worker_proof_session_updates_expected_journal_digest_without_clobbering_metadata()
 {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_compressed_jobs(&repo).await;
    let id = enqueue(&repo, compressed_request()).await;
    let claimed = repo
        .claim_next_proof_job(compressed_claim("session-metadata-worker", 3))
        .await
        .unwrap()
        .expect("compressed job should be claimed");
    assert_eq!(claimed.id, id);
    let session_id = claimed.session_id.clone();
    let lock_id = claimed.lock_id.expect("claimed job has lock");
    let digest = alloy_primitives::B256::repeat_byte(0x42);
    let updated_digest = alloy_primitives::B256::repeat_byte(0x99);
    let backend_id = format!("cluster-proof-{}", Uuid::new_v4());

    let recorded = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-metadata-worker".to_owned(),
            session_type: SessionType::Snark,
            backend_session_id: backend_id.clone(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: Some(digest),
        })
        .await
        .unwrap();
    let RecordSessionOutcome::Recorded(session) = recorded else {
        panic!("record should succeed");
    };
    assert_eq!(session.expected_journal_digest().unwrap(), Some(digest));

    let active = repo
        .get_active_session(&session_id, SessionType::Snark)
        .await
        .unwrap()
        .expect("active session should be readable");
    assert_eq!(active.expected_journal_digest().unwrap(), Some(digest));

    // Clearing the only metadata key collapses `{}` back to SQL NULL.
    let collapsed = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-metadata-worker".to_owned(),
            session_type: SessionType::Snark,
            backend_session_id: backend_id.clone(),
            status: SessionStatus::Submitting,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    let RecordSessionOutcome::Recorded(collapsed) = collapsed else {
        panic!("clear to NULL should succeed");
    };
    assert_eq!(collapsed.expected_journal_digest().unwrap(), None);
    assert_eq!(collapsed.metadata, None);

    // Seed an unrelated metadata key and verify setting, updating, and clearing preserve it.
    sqlx::query("UPDATE proof_sessions SET metadata = '{\"other\": 7}'::jsonb WHERE id = $1")
        .bind(session.id)
        .execute(&pool)
        .await
        .unwrap();

    let updated = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-metadata-worker".to_owned(),
            session_type: SessionType::Snark,
            backend_session_id: backend_id.clone(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: Some(updated_digest),
        })
        .await
        .unwrap();
    let RecordSessionOutcome::Recorded(updated) = updated else {
        panic!("update with digest should succeed");
    };
    assert_eq!(updated.expected_journal_digest().unwrap(), Some(updated_digest));
    assert_eq!(
        updated.metadata,
        Some(serde_json::json!({
            "other": 7,
            "expected_journal_digest": updated_digest,
        }))
    );

    let cleared = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-metadata-worker".to_owned(),
            session_type: SessionType::Snark,
            backend_session_id: backend_id.clone(),
            status: SessionStatus::Submitting,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    let RecordSessionOutcome::Recorded(cleared) = cleared else {
        panic!("clear record should succeed");
    };
    assert_eq!(cleared.expected_journal_digest().unwrap(), None);
    assert_eq!(cleared.metadata, Some(serde_json::json!({ "other": 7 })));

    // Non-object JSONB metadata (e.g. JSON null) must neither error on clear nor turn into an array.
    sqlx::query("UPDATE proof_sessions SET metadata = 'null'::jsonb WHERE id = $1")
        .bind(session.id)
        .execute(&pool)
        .await
        .unwrap();

    let non_obj_clear = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-metadata-worker".to_owned(),
            session_type: SessionType::Snark,
            backend_session_id: backend_id.clone(),
            status: SessionStatus::Submitting,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    let RecordSessionOutcome::Recorded(non_obj_clear) = non_obj_clear else {
        panic!("clear over non-object metadata should succeed");
    };
    assert_eq!(non_obj_clear.expected_journal_digest().unwrap(), None);
    assert_eq!(non_obj_clear.metadata, Some(serde_json::Value::Null));

    let non_obj_set = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-metadata-worker".to_owned(),
            session_type: SessionType::Snark,
            backend_session_id: backend_id,
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: Some(digest),
        })
        .await
        .unwrap();
    let RecordSessionOutcome::Recorded(non_obj_set) = non_obj_set else {
        panic!("set over non-object metadata should succeed");
    };
    assert_eq!(non_obj_set.expected_journal_digest().unwrap(), Some(digest));
    assert_eq!(
        non_obj_set.metadata,
        Some(serde_json::json!({ "expected_journal_digest": digest }))
    );
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_record_worker_proof_session_preserves_terminal_backend_sessions() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_compressed_jobs(&repo).await;
    let id = enqueue(&repo, compressed_request()).await;
    let claimed = repo
        .claim_next_proof_job(compressed_claim("session-terminal-backend-worker", 3))
        .await
        .unwrap()
        .expect("compressed job should be claimed");
    assert_eq!(claimed.id, id);
    let session_id = claimed.session_id.clone();
    let lock_id = claimed.lock_id.expect("claimed job has lock");
    let terminal_backend_id = format!("cluster-proof-{}", Uuid::new_v4());
    let active_backend_id = format!("cluster-proof-{}", Uuid::new_v4());

    let recorded = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-terminal-backend-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: terminal_backend_id.clone(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(recorded, RecordSessionOutcome::Recorded(_)));

    sqlx::query(
        "UPDATE proof_sessions SET status = $1, completed_at = NOW() \
         WHERE backend_session_id = $2",
    )
    .bind(SessionStatus::Completed)
    .bind(&terminal_backend_id)
    .execute(&pool)
    .await
    .unwrap();

    let retry = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-terminal-backend-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: terminal_backend_id.clone(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    let RecordSessionOutcome::TerminalBackendSession(terminal) = retry else {
        panic!("terminal backend session retry should be idempotent");
    };
    assert_eq!(terminal.backend_session_id, terminal_backend_id);
    assert_eq!(terminal.status, SessionStatus::Completed);
    assert!(repo.get_active_session(&session_id, SessionType::Stark).await.unwrap().is_none());

    let recorded = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-terminal-backend-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: active_backend_id.clone(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(recorded, RecordSessionOutcome::Recorded(_)));

    let retry = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "session-terminal-backend-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: terminal_backend_id.clone(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(retry, RecordSessionOutcome::TerminalBackendSession(_)));

    let active = repo
        .get_active_session(&session_id, SessionType::Stark)
        .await
        .unwrap()
        .expect("active backend session should not be overwritten");
    assert_eq!(active.backend_session_id, active_backend_id);

    let sessions = repo.get_sessions_for_request(id).await.unwrap();
    let terminal_rows =
        sessions.iter().filter(|session| session.backend_session_id == terminal_backend_id).count();
    assert_eq!(terminal_rows, 1);
    assert!(sessions.iter().any(|session| session.backend_session_id == terminal_backend_id
        && session.status == SessionStatus::Completed));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_record_worker_proof_session_guards_ownership() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_compressed_jobs(&repo).await;
    let id = enqueue(&repo, compressed_request()).await;
    let claimed = repo
        .claim_next_proof_job(compressed_claim("session-guard-worker", 3))
        .await
        .unwrap()
        .expect("compressed job should be claimed");
    let session_id = claimed.session_id.clone();
    let lock_id = claimed.lock_id.expect("claimed job has lock");

    let not_found = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: Uuid::new_v4().to_string(),
            lock_id,
            worker_id: "session-guard-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: "x".to_owned(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(not_found, RecordSessionOutcome::NotFound));

    let stale = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: session_id.clone(),
            lock_id: Uuid::new_v4(),
            worker_id: "session-guard-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: "x".to_owned(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(stale, RecordSessionOutcome::StaleLock));

    expire_lock(&pool, id).await;
    let expired = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id,
            lock_id,
            worker_id: "session-guard-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: "x".to_owned(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(expired, RecordSessionOutcome::Expired));
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_record_worker_proof_session_rejects_not_claimed_and_terminal() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());

    drain_claimable_compressed_jobs(&repo).await;

    // Terminal: a job that exhausts its retry budget fails terminally and can no
    // longer accept a worker session write.
    let terminal_id = enqueue(&repo, compressed_request()).await;
    let terminal_claim = repo
        .claim_next_proof_job(compressed_claim("session-terminal-worker", 1))
        .await
        .unwrap()
        .expect("compressed job should be claimed");
    assert_eq!(terminal_claim.id, terminal_id);
    let terminal_session_id = terminal_claim.session_id.clone();
    let terminal_lock = terminal_claim.lock_id.expect("claimed job has lock");
    expire_lock(&pool, terminal_id).await;
    let failed = repo
        .fail_expired_proof_jobs(FailExpiredProofJobs {
            max_attempts: 1,
            batch_size: 100,
            error_message: "retry budget exhausted",
        })
        .await
        .unwrap();
    assert!(failed.iter().any(|job| job.id == terminal_id), "job should fail terminally");

    let terminal = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: terminal_session_id,
            lock_id: terminal_lock,
            worker_id: "session-terminal-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: "x".to_owned(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(terminal, RecordSessionOutcome::Terminal));

    // NotClaimed: a job that has been released back to the pending pool (e.g.
    // after a reclaim) is no longer claimed, so the original holder's token is
    // rejected before the lock columns are even consulted.
    let pending_id = enqueue(&repo, compressed_request()).await;
    let pending_claim = repo
        .claim_next_proof_job(compressed_claim("session-pending-worker", 2))
        .await
        .unwrap()
        .expect("compressed job should be claimed");
    assert_eq!(pending_claim.id, pending_id);
    let pending_session_id = pending_claim.session_id.clone();
    let pending_lock = pending_claim.lock_id.expect("claimed job has lock");
    // Release the job back to PENDING and clear its lock, as a requeue would.
    sqlx::query(
        "UPDATE proof_requests
         SET job_status = 'PENDING', lock_id = NULL, worker_id = NULL, lock_expires_at = NULL
         WHERE id = $1",
    )
    .bind(pending_id)
    .execute(&pool)
    .await
    .expect("release to pending should succeed");

    let not_claimed = repo
        .record_worker_proof_session(WorkerSessionUpsert {
            session_id: pending_session_id,
            lock_id: pending_lock,
            worker_id: "session-pending-worker".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: "x".to_owned(),
            status: SessionStatus::Running,
            error_message: None,
            expected_journal_digest: None,
        })
        .await
        .unwrap();
    assert!(matches!(not_claimed, RecordSessionOutcome::NotClaimed));
}

// ============================================================
// Abandon cooldown tests (`abandon_proof_job` + `claim_next_proof_job`)
// ============================================================

/// A worker id unique to one test run, so leftover rows never collide.
fn unique_worker(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4())
}

/// Claim the next job with `claim`, then abandon it as the same worker and
/// return the requeued job.
async fn claim_and_abandon(repo: &ProofRequestRepo, claim: ClaimProofJob) -> ProofJob {
    let worker_id = claim.worker_id.clone();
    let job =
        repo.claim_next_proof_job(claim).await.unwrap().expect("a pending job should be claimed");
    let outcome = repo
        .abandon_proof_job(AbandonProofJob {
            session_id: job.session_id.clone(),
            lock_id: job.lock_id.expect("claimed job has a lock"),
            worker_id,
            error_message: "generation failed".to_owned(),
            max_attempts: COOLDOWN_TEST_MAX_ATTEMPTS,
        })
        .await
        .unwrap();
    let AbandonProofOutcome::Requeued(job) = outcome else {
        panic!("abandon with attempts left should requeue the job");
    };
    job
}

/// Put a job back in `PENDING` with `attempt`, last abandoned by `worker_id`
/// `seconds_ago` seconds before now.
async fn set_abandoned_state(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    attempt: i32,
    seconds_ago: i64,
) {
    sqlx::query(
        r#"
        UPDATE proof_requests
        SET job_status = 'PENDING',
            status = 'CREATED',
            worker_id = NULL,
            lock_id = NULL,
            lock_expires_at = NULL,
            claimed_at = NULL,
            last_heartbeat_at = NULL,
            attempt = $2,
            last_failed_worker_id = $3,
            last_failed_at = NOW() - ($4)::double precision * INTERVAL '1 second'
        WHERE id = $1
        "#,
    )
    .bind(id)
    .bind(attempt)
    .bind(worker_id)
    .bind(seconds_ago)
    .execute(pool)
    .await
    .expect("setting abandoned state should succeed");
}

/// Move a job's `last_failed_at` back by `seconds`, as if that time had passed.
async fn age_last_failure(pool: &PgPool, id: Uuid, seconds: i64) {
    sqlx::query(
        "UPDATE proof_requests \
         SET last_failed_at = last_failed_at - ($2)::double precision * INTERVAL '1 second' \
         WHERE id = $1",
    )
    .bind(id)
    .bind(seconds)
    .execute(pool)
    .await
    .expect("aging last failure should succeed");
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_abandon_cooldown_skips_abandoning_worker_for_tee_job() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());
    let worker_a = unique_worker("tee-cooldown-a");
    let worker_b = unique_worker("tee-cooldown-b");

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;
    let requeued = claim_and_abandon(&repo, tee_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS)).await;
    assert_eq!(requeued.id, id);
    assert_eq!(requeued.job_status, ProofJobStatus::Pending);

    let (last_failed_worker_id, has_last_failed_at): (Option<String>, bool) = sqlx::query_as(
        "SELECT last_failed_worker_id, last_failed_at IS NOT NULL FROM proof_requests WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(last_failed_worker_id.as_deref(), Some(worker_a.as_str()));
    assert!(has_last_failed_at);

    assert!(
        repo.claim_next_proof_job(tee_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS))
            .await
            .unwrap()
            .is_none(),
        "the abandoning worker must not re-claim the job during its cooldown"
    );
    let reclaimed = repo
        .claim_next_proof_job(tee_claim(&worker_b, COOLDOWN_TEST_MAX_ATTEMPTS))
        .await
        .unwrap()
        .expect("another worker should claim the abandoned job immediately");
    assert_eq!(reclaimed.id, id);
    assert_eq!(reclaimed.attempt, 2);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_abandon_cooldown_skips_abandoning_worker_for_zk_job() {
    let pool = test_pool().await;
    let repo = test_repo(pool);
    let worker_a = unique_worker("zk-cooldown-a");
    let worker_b = unique_worker("zk-cooldown-b");

    drain_claimable_compressed_jobs(&repo).await;
    let id = enqueue(&repo, compressed_request()).await;
    let requeued =
        claim_and_abandon(&repo, compressed_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS)).await;
    assert_eq!(requeued.id, id);

    assert!(
        repo.claim_next_proof_job(compressed_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS))
            .await
            .unwrap()
            .is_none(),
        "the abandoning worker must not re-claim the job during its cooldown"
    );
    let reclaimed = repo
        .claim_next_proof_job(compressed_claim(&worker_b, COOLDOWN_TEST_MAX_ATTEMPTS))
        .await
        .unwrap()
        .expect("another worker should claim the abandoned job immediately");
    assert_eq!(reclaimed.id, id);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_abandon_cooldown_lets_same_worker_reclaim_after_it_elapses() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());
    let worker_a = unique_worker("tee-cooldown-elapsed");

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;
    claim_and_abandon(&repo, tee_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS)).await;
    assert!(
        repo.claim_next_proof_job(tee_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS))
            .await
            .unwrap()
            .is_none()
    );

    // attempt = 1, so the cooldown is exactly the base.
    age_last_failure(&pool, id, i64::from(TEST_ABANDON_COOLDOWN_BASE_SECONDS) + 1).await;
    let reclaimed = repo
        .claim_next_proof_job(tee_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS))
        .await
        .unwrap()
        .expect("the abandoning worker should re-claim the job once the cooldown elapsed");
    assert_eq!(reclaimed.id, id);
    assert_eq!(reclaimed.attempt, 2);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_abandon_cooldown_doubles_with_attempt_and_is_capped() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());
    let worker_a = unique_worker("zk-cooldown-growth");
    let base = i64::from(TEST_ABANDON_COOLDOWN_BASE_SECONDS);
    let cap = i64::from(ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS);
    // Margin either side of each cooldown boundary, in seconds.
    let margin = 5;

    drain_claimable_compressed_jobs(&repo).await;
    let id = enqueue(&repo, compressed_request()).await;

    // (attempt, expected cooldown in seconds). The last two exceed the cap. The
    // largest attempt checks the cooldown does not overflow; it stays one below
    // `i32::MAX` because a successful claim increments `attempt`.
    let cases = [(1, base), (2, base * 2), (3, base * 4), (6, cap), (i32::MAX - 1, cap)];
    for (attempt, cooldown) in cases {
        set_abandoned_state(&pool, id, &worker_a, attempt, cooldown - margin).await;
        assert!(
            repo.claim_next_proof_job(compressed_claim(&worker_a, u32::MAX))
                .await
                .unwrap()
                .is_none(),
            "attempt {attempt}: job must stay hidden before {cooldown}s"
        );

        set_abandoned_state(&pool, id, &worker_a, attempt, cooldown + margin).await;
        let reclaimed = repo
            .claim_next_proof_job(compressed_claim(&worker_a, u32::MAX))
            .await
            .unwrap()
            .unwrap_or_else(|| {
                panic!("attempt {attempt}: job must be claimable after {cooldown}s")
            });
        assert_eq!(reclaimed.id, id);
    }
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_abandon_cooldown_zero_base_disables_cooldown() {
    let pool = test_pool().await;
    let repo = test_repo(pool);
    let worker_a = unique_worker("tee-cooldown-disabled");

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;
    let disabled = |worker_id: &str| ClaimProofJob {
        abandon_cooldown_base_seconds: 0,
        ..tee_claim(worker_id, COOLDOWN_TEST_MAX_ATTEMPTS)
    };
    claim_and_abandon(&repo, disabled(&worker_a)).await;

    let reclaimed = repo
        .claim_next_proof_job(disabled(&worker_a))
        .await
        .unwrap()
        .expect("with a zero base the abandoning worker re-claims immediately");
    assert_eq!(reclaimed.id, id);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_abandon_cooldown_hands_abandoning_worker_the_next_job() {
    let pool = test_pool().await;
    let repo = test_repo(pool);
    let worker_a = unique_worker("zk-cooldown-next");

    drain_claimable_compressed_jobs(&repo).await;
    let abandoned_id = enqueue(&repo, compressed_request_at(100)).await;
    claim_and_abandon(&repo, compressed_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS)).await;
    let fresh_id = enqueue(&repo, compressed_request_at(200)).await;

    // The never-abandoned job is claimable by the same worker even though the
    // lower-block abandoned job is ahead of it in claim order.
    let next = repo
        .claim_next_proof_job(compressed_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS))
        .await
        .unwrap()
        .expect("the worker should get the next eligible job");
    assert_eq!(next.id, fresh_id);
    assert_ne!(next.id, abandoned_id);
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL); run with `cargo nextest run --run-ignored all -p base-prover-service-db --test postgres_integration --test-threads=1`"]
async fn test_abandon_cooldown_applies_to_expired_lease_reclaim() {
    let pool = test_pool().await;
    let repo = test_repo(pool.clone());
    let worker_a = unique_worker("tee-cooldown-lease-a");
    let worker_b = unique_worker("tee-cooldown-lease-b");
    let worker_c = unique_worker("tee-cooldown-lease-c");

    drain_claimable_tee_jobs(&repo).await;
    let id = enqueue(&repo, tee_request()).await;
    claim_and_abandon(&repo, tee_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS)).await;
    repo.claim_next_proof_job(tee_claim(&worker_b, COOLDOWN_TEST_MAX_ATTEMPTS))
        .await
        .unwrap()
        .expect("another worker should claim the abandoned job");
    expire_lock(&pool, id).await;

    assert!(
        repo.claim_next_proof_job(tee_claim(&worker_a, COOLDOWN_TEST_MAX_ATTEMPTS))
            .await
            .unwrap()
            .is_none(),
        "the abandoning worker must not take over an expired lease during its cooldown"
    );
    let reclaimed = repo
        .claim_next_proof_job(tee_claim(&worker_c, COOLDOWN_TEST_MAX_ATTEMPTS))
        .await
        .unwrap()
        .expect("another worker should reclaim the expired lease");
    assert_eq!(reclaimed.id, id);
    assert_eq!(reclaimed.attempt, 3);
}
