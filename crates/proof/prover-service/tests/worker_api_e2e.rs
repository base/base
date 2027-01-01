//! Postgres-backed round-trip tests for the prover worker JSON-RPC API.
//!
//! These boot an in-process JSON-RPC server backed by a real [`ProofRequestRepo`]
//! and exercise the typed worker client against it.
//!
//! Run with:
//! ```sh
//! DATABASE_URL=postgres://prover:prover@localhost:5433/prover \
//!   cargo nextest run --run-ignored all -p base-prover-service --test worker_api_e2e --test-threads=1
//! ```
//!
//! Tests are marked `#[ignore]` so they're skipped by default.

use std::{net::SocketAddr, num::NonZeroU64, time::Duration};

use alloy_primitives::B256;
use base_prover_service::{
    ProverServiceServer, ServerConfig, WORKER_CLAIMS_AGE_EXCEEDED, WorkerApiConfig,
    WorkerQueueConfig,
};
use base_prover_service_db::{
    ApiProofType, ClaimProofJob, CreateProofRequest, ProofRequestRepo,
    ProofStatus as DbProofStatus, ZkVmKind,
};
use base_prover_service_protocol::{
    AbandonProofRequest, BackendSessionState, ClaimPriority, GetNextProofRequest,
    GetProofSessionRequest, HeartbeatRequest, ProofJobStatus, ProofRequest as ProtocolProofRequest,
    ProofRequestKind, ProofResult, ProofType, ProveBlockRangeRequest, ProverRequesterApiClient,
    ProverRequesterApiServer, ProverWorkerApiClient, ProverWorkerApiServer,
    RecordProofSessionRequest, SessionType, WorkerSubmitProofRequest, ZkBackend, ZkProofRequest,
    ZkProofResult, ZkVm,
};
use jsonrpsee::{
    core::client::Error as ClientError,
    http_client::{HttpClient, HttpClientBuilder},
    server::{Server, ServerHandle},
    types::ErrorCode,
};
use metrics_util::{
    MetricKind,
    debugging::{DebugValue, DebuggingRecorder},
};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

/// Proof request retry cap; must match prover `MAX_PROOF_RETRIES` default (`3`).
const TEST_MAX_PROOF_RETRIES: i32 = 3;

/// Mirror of the server-side `FAILED_PRECONDITION` JSON-RPC error code.
const ERROR_FAILED_PRECONDITION: i32 = -32017;
/// Mirror of the server-side `NOT_FOUND` JSON-RPC error code.
const ERROR_NOT_FOUND: i32 = -32004;

/// ZK claim-age cap for the claim-age test (1 hour), equal to the server's default
/// max lock duration so the config stays valid.
const SHORT_MAX_ZK_CLAIM_AGE_SECONDS: u32 = 3600;

/// Assert that a worker RPC error carries the expected JSON-RPC error code.
#[track_caller]
fn assert_rpc_error_code(err: &ClientError, expected_code: i32) {
    match err {
        ClientError::Call(call) => assert_eq!(call.code(), expected_code, "unexpected error code"),
        other => panic!("expected a JSON-RPC call error, got: {other:?}"),
    }
}

async fn test_pool() -> PgPool {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://prover:prover@localhost:5433/prover".to_string());
    PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&url)
        .await
        .expect("failed to connect to test database; is Postgres running?")
}

async fn test_repo() -> ProofRequestRepo {
    ProofRequestRepo::new(test_pool().await)
}

/// In-process JSON-RPC server serving both requester and worker APIs.
struct RunningServer {
    client: HttpClient,
    handle: ServerHandle,
}

impl RunningServer {
    async fn spawn(repo: ProofRequestRepo) -> Self {
        Self::spawn_with_worker_config(repo, WorkerApiConfig::default()).await
    }

    async fn spawn_with_worker_config(repo: ProofRequestRepo, worker: WorkerApiConfig) -> Self {
        let config = ServerConfig {
            max_proof_retries: TEST_MAX_PROOF_RETRIES,
            worker,
            worker_queue: WorkerQueueConfig::default(),
        };
        let server = ProverServiceServer::new(repo, config);

        let mut module = ProverWorkerApiServer::into_rpc(server.clone());
        module
            .merge(ProverRequesterApiServer::into_rpc(server))
            .expect("requester and worker namespaces should not collide");

        let addr: SocketAddr = "127.0.0.1:0".parse().expect("test address should parse");
        let rpc_server = Server::builder().build(addr).await.expect("server should bind");
        let local_addr = rpc_server.local_addr().expect("server should have a local address");
        let handle = rpc_server.start(module);

        let client = HttpClientBuilder::default()
            .build(format!("http://{local_addr}"))
            .expect("client should build");

        Self { client, handle }
    }

    async fn shutdown(self) {
        self.handle.stop().expect("server should stop");
        self.handle.stopped().await;
    }
}

/// Claim every currently-claimable compressed job under a long lease so the test
/// starts from a known-empty compressed queue, independent of leftover rows.
async fn drain_claimable_compressed_jobs(repo: &ProofRequestRepo) {
    let drain = ClaimProofJob {
        worker_id: "worker-api-e2e-drain".to_owned(),
        api_proof_type: ApiProofType::Compressed,
        tee_kinds: Vec::new(),
        zk_vms: vec![ZkVmKind::Sp1],
        zk_backends: vec![ZkBackend::Cluster],
        lock_duration_seconds: 3600,
        max_attempts: u32::MAX,
        abandon_cooldown_base_seconds: WorkerQueueConfig::DEFAULT_ABANDON_COOLDOWN_BASE_SECONDS,
    };

    while repo
        .claim_next_proof_job(drain.clone())
        .await
        .expect("drain claim should not error")
        .is_some()
    {}
}

fn compressed_request(session_id: &str, start_block_number: u64) -> CreateProofRequest {
    CreateProofRequest::new(ProtocolProofRequest {
        session_id: session_id.to_owned(),
        request: ProofRequestKind::Compressed(ZkProofRequest {
            start_block_number,
            number_of_blocks_to_prove: 1,
            sequence_window: None,
            l1_head: None,
            schedule_l2_block_number: None,
            intermediate_block_interval: NonZeroU64::new(1).unwrap(),
            zk_vm: ZkVm::Sp1,
            zk_backend: ZkBackend::Cluster,
        }),
    })
    .expect("compressed request should validate")
}

fn worker_claim(worker_id: &str) -> GetNextProofRequest {
    GetNextProofRequest {
        worker_id: worker_id.to_owned(),
        proof_type: ProofType::Compressed,
        tee_kinds: Vec::new(),
        zk_vms: vec![ZkVm::Sp1],
        // Omitted by legacy workers; the server defaults this capability to cluster.
        zk_backends: Vec::new(),
        lock_duration_seconds: 60,
    }
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL)"]
async fn worker_claim_heartbeat_submit_round_trip() {
    let repo = test_repo().await;
    drain_claimable_compressed_jobs(&repo).await;

    let session_id = Uuid::new_v4().to_string();
    repo.create_for_worker_queue(compressed_request(&session_id, 10), TEST_MAX_PROOF_RETRIES, true)
        .await
        .expect("seeding the worker queue should succeed");

    let server = RunningServer::spawn(repo.clone()).await;

    let claimed = server
        .client
        .get_next_proof(worker_claim("worker-e2e"))
        .await
        .expect("get_next_proof should succeed")
        .job
        .expect("a claimable compressed job should be returned");
    assert_eq!(claimed.session_id, session_id);
    assert_eq!(claimed.status, ProofJobStatus::Claimed);
    assert_eq!(claimed.worker_id.as_deref(), Some("worker-e2e"));
    let lock_id = claimed.lock_id.clone().expect("a claimed job carries a lock id");

    let beat = server
        .client
        .heartbeat(HeartbeatRequest {
            session_id: session_id.clone(),
            lock_id: lock_id.clone(),
            worker_id: "worker-e2e".to_owned(),
            lock_duration_seconds: 60,
        })
        .await
        .expect("heartbeat with the owning lock should succeed");
    assert_eq!(beat.job.status, ProofJobStatus::Claimed);

    let stale = server
        .client
        .heartbeat(HeartbeatRequest {
            session_id: session_id.clone(),
            lock_id: Uuid::new_v4().to_string(),
            worker_id: "worker-e2e".to_owned(),
            lock_duration_seconds: 60,
        })
        .await
        .expect_err("a non-owning lock must be rejected");
    assert_rpc_error_code(&stale, ERROR_FAILED_PRECONDITION);

    server
        .client
        .record_proof_session(RecordProofSessionRequest {
            session_id: session_id.clone(),
            lock_id: lock_id.clone(),
            worker_id: "worker-e2e".to_owned(),
            session_type: SessionType::Stark,
            backend_session_id: "backend-e2e".to_owned(),
            state: BackendSessionState::Running,
            expected_journal_digest: None,
        })
        .await
        .expect("recording an active backend session should succeed");

    let stale_abandon = server
        .client
        .abandon_proof(AbandonProofRequest {
            session_id: session_id.clone(),
            lock_id: Uuid::new_v4().to_string(),
            worker_id: "worker-e2e".to_owned(),
            error_message: "stale worker failure".to_owned(),
        })
        .await
        .expect_err("a stale fencing token must not abandon the job");
    assert_rpc_error_code(&stale_abandon, ERROR_FAILED_PRECONDITION);

    let abandoned = server
        .client
        .abandon_proof(AbandonProofRequest {
            session_id: session_id.clone(),
            lock_id: lock_id.clone(),
            worker_id: "worker-e2e".to_owned(),
            error_message: "generation failed".to_owned(),
        })
        .await
        .expect("the owning worker should abandon the job");
    assert_eq!(abandoned.job.status, ProofJobStatus::Pending);
    assert_eq!(abandoned.job.attempt, 1);

    let active_session = server
        .client
        .get_proof_session(GetProofSessionRequest {
            session_id: session_id.clone(),
            session_type: SessionType::Stark,
        })
        .await
        .expect("backend session lookup should succeed")
        .session
        .expect("active backend session should survive requeue");
    assert_eq!(active_session.backend_session_id, "backend-e2e");
    assert_eq!(active_session.state, BackendSessionState::Running);

    let reclaimed = server
        .client
        .get_next_proof(worker_claim("worker-e2e-reclaim"))
        .await
        .expect("abandoned job should be immediately reclaimable")
        .job
        .expect("abandoned job should be returned without waiting for lease expiry");
    assert_eq!(reclaimed.session_id, session_id);
    assert_eq!(reclaimed.attempt, 2);
    let reclaimed_lock_id = reclaimed.lock_id.expect("reclaimed job carries a new lock id");
    assert_ne!(reclaimed_lock_id, lock_id);

    let submitted = server
        .client
        .submit_proof(WorkerSubmitProofRequest {
            session_id: session_id.clone(),
            lock_id: reclaimed_lock_id,
            worker_id: "worker-e2e-reclaim".to_owned(),
            result: ProofResult::Compressed(ZkProofResult {
                zk_vm: ZkVm::Sp1,
                proof: vec![1, 2, 3].into(),
                execution_stats: None,
            }),
        })
        .await
        .expect("submit_proof with the owning lock should succeed");
    assert_eq!(submitted.job.status, ProofJobStatus::Succeeded);

    let stored = repo
        .get_by_session_id(&session_id)
        .await
        .expect("get_by_session_id should succeed")
        .expect("the submitted proof request should exist");
    assert_eq!(stored.status, DbProofStatus::Succeeded);
    assert!(stored.result_payload.is_some(), "submitted result payload should be persisted");
    assert_eq!(stored.submitted_by_worker_id.as_deref(), Some("worker-e2e-reclaim"));

    server.shutdown().await;
}

/// Sum of the claim-age-exceeded counter across all label sets in `recorder`.
fn claim_age_exceeded_count(recorder: &DebuggingRecorder) -> u64 {
    recorder
        .snapshotter()
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _, _, value)| {
            if key.kind() != MetricKind::Counter || key.key().name() != WORKER_CLAIMS_AGE_EXCEEDED {
                return None;
            }
            match value {
                DebugValue::Counter(value) => Some(value),
                _ => None,
            }
        })
        .sum()
}

// A current-thread runtime runs the server's request tasks on the test thread, so the
// thread-local recorder below sees the handler's metrics without a process-global one.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL)"]
async fn worker_heartbeat_past_max_claim_age_ends_claim() {
    let recorder = DebuggingRecorder::new();
    let _recorder_guard = metrics::set_default_local_recorder(&recorder);

    let pool = test_pool().await;
    let repo = ProofRequestRepo::new(pool.clone());
    drain_claimable_compressed_jobs(&repo).await;

    let session_id = Uuid::new_v4().to_string();
    repo.create_for_worker_queue(compressed_request(&session_id, 20), TEST_MAX_PROOF_RETRIES, true)
        .await
        .expect("seeding the worker queue should succeed");

    let defaults = WorkerApiConfig::default();
    let worker = WorkerApiConfig::new(
        defaults.default_lock_duration_seconds,
        defaults.max_lock_duration_seconds,
        defaults.max_tee_claim_age_seconds,
        SHORT_MAX_ZK_CLAIM_AGE_SECONDS,
    );
    let server = RunningServer::spawn_with_worker_config(repo, worker).await;

    let claimed = server
        .client
        .get_next_proof(worker_claim("worker-e2e-aged"))
        .await
        .expect("get_next_proof should succeed")
        .job
        .expect("a claimable compressed job should be returned");
    assert_eq!(claimed.session_id, session_id);
    let lock_id = claimed.lock_id.expect("a claimed job carries a lock id");

    // Age the claim past the ZK cap while its lease is still live.
    sqlx::query(
        "UPDATE proof_requests \
         SET claimed_at = NOW() - ($2)::double precision * INTERVAL '1 second' \
         WHERE COALESCE(session_id, id::text) = $1",
    )
    .bind(&session_id)
    .bind(2 * i64::from(SHORT_MAX_ZK_CLAIM_AGE_SECONDS))
    .execute(&pool)
    .await
    .expect("backdating the claim should succeed");

    // The first heartbeat ends the claim; the repeat reports the same non-retryable error.
    for attempt in ["first", "repeat"] {
        let err = server
            .client
            .heartbeat(HeartbeatRequest {
                session_id: session_id.clone(),
                lock_id: lock_id.clone(),
                worker_id: "worker-e2e-aged".to_owned(),
                lock_duration_seconds: 60,
            })
            .await
            .expect_err("a heartbeat past the maximum claim age must be rejected");
        assert_rpc_error_code(&err, ERROR_FAILED_PRECONDITION);
        let ClientError::Call(call) = &err else {
            unreachable!("assert_rpc_error_code accepts only call errors");
        };
        assert!(
            call.message().contains("claim has exceeded its maximum age"),
            "{attempt} heartbeat returned an unexpected message: {}",
            call.message()
        );
    }
    assert_eq!(claim_age_exceeded_count(&recorder), 1, "only the ending heartbeat counts");

    let reclaimed = server
        .client
        .get_next_proof(worker_claim("worker-e2e-aged-reclaim"))
        .await
        .expect("get_next_proof should succeed")
        .job
        .expect("a claim ended for age should be reclaimable at once");
    assert_eq!(reclaimed.session_id, session_id);
    assert_eq!(reclaimed.worker_id.as_deref(), Some("worker-e2e-aged-reclaim"));
    assert_ne!(reclaimed.lock_id.as_deref(), Some(lock_id.as_str()));

    server.shutdown().await;
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL)"]
async fn worker_submit_unknown_session_is_not_found() {
    let repo = test_repo().await;
    let server = RunningServer::spawn(repo).await;

    let err = server
        .client
        .submit_proof(WorkerSubmitProofRequest {
            session_id: Uuid::new_v4().to_string(),
            lock_id: Uuid::new_v4().to_string(),
            worker_id: "worker-missing".to_owned(),
            result: ProofResult::Compressed(ZkProofResult {
                zk_vm: ZkVm::Sp1,
                proof: vec![9].into(),
                execution_stats: None,
            }),
        })
        .await
        .expect_err("submitting against an unknown session should fail");
    assert_rpc_error_code(&err, ERROR_NOT_FOUND);

    server.shutdown().await;
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL)"]
async fn prove_block_range_backfill_is_claimed_after_newer_normal_request() {
    let repo = test_repo().await;
    drain_claimable_compressed_jobs(&repo).await;
    let server = RunningServer::spawn(repo).await;

    let submit = |start_block_number: u64, priority: ClaimPriority| {
        let session_id = Uuid::new_v4().to_string();
        let request = ProveBlockRangeRequest {
            proof: compressed_request(&session_id, start_block_number).request_payload,
            retry_failed: false,
            priority,
        };
        let client = server.client.clone();
        async move {
            client.prove_block_range(request).await.expect("prove_block_range should succeed");
            session_id
        }
    };
    let backfill = submit(10, ClaimPriority::Backfill).await;
    let normal = submit(20, ClaimPriority::Normal).await;

    for expected in [normal, backfill] {
        let claimed = server
            .client
            .get_next_proof(worker_claim("worker-e2e-priority"))
            .await
            .expect("get_next_proof should succeed")
            .job
            .expect("a claimable compressed job should be returned");
        assert_eq!(claimed.session_id, expected);
    }

    server.shutdown().await;
}

#[tokio::test]
#[ignore = "requires a running Postgres with the prover schema (set DATABASE_URL)"]
async fn worker_session_expected_journal_digest_round_trip_and_malformed_metadata() {
    let pool = test_pool().await;
    let repo = ProofRequestRepo::new(pool.clone());
    drain_claimable_compressed_jobs(&repo).await;

    let session_id = Uuid::new_v4().to_string();
    repo.create_for_worker_queue(compressed_request(&session_id, 30), TEST_MAX_PROOF_RETRIES, true)
        .await
        .expect("seeding the worker queue should succeed");

    let server = RunningServer::spawn(repo).await;

    let claimed = server
        .client
        .get_next_proof(worker_claim("worker-e2e-digest"))
        .await
        .expect("get_next_proof should succeed")
        .job
        .expect("a claimable compressed job should be returned");
    let lock_id = claimed.lock_id.expect("a claimed job carries a lock id");
    let expected_digest = B256::repeat_byte(0xab);

    let recorded = server
        .client
        .record_proof_session(RecordProofSessionRequest {
            session_id: session_id.clone(),
            lock_id: lock_id.clone(),
            worker_id: "worker-e2e-digest".to_owned(),
            session_type: SessionType::Snark,
            backend_session_id: "backend-e2e-snark".to_owned(),
            state: BackendSessionState::Running,
            expected_journal_digest: Some(expected_digest),
        })
        .await
        .expect("recording a backend session with a digest should succeed");
    assert_eq!(recorded.session.expected_journal_digest, Some(expected_digest));

    let fetched = server
        .client
        .get_proof_session(GetProofSessionRequest {
            session_id: session_id.clone(),
            session_type: SessionType::Snark,
        })
        .await
        .expect("get_proof_session should succeed")
        .session
        .expect("active session should be present");
    assert_eq!(fetched.expected_journal_digest, Some(expected_digest));

    let cleared = server
        .client
        .record_proof_session(RecordProofSessionRequest {
            session_id: session_id.clone(),
            lock_id,
            worker_id: "worker-e2e-digest".to_owned(),
            session_type: SessionType::Snark,
            backend_session_id: "backend-e2e-snark".to_owned(),
            state: BackendSessionState::Submitting,
            expected_journal_digest: None,
        })
        .await
        .expect("clearing expected_journal_digest should succeed");
    assert_eq!(cleared.session.expected_journal_digest, None);

    let after_clear = server
        .client
        .get_proof_session(GetProofSessionRequest {
            session_id: session_id.clone(),
            session_type: SessionType::Snark,
        })
        .await
        .expect("get_proof_session after clear should succeed")
        .session
        .expect("active session should remain present");
    assert_eq!(after_clear.expected_journal_digest, None);

    sqlx::query(
        "UPDATE proof_sessions ps \
         SET metadata = '{\"expected_journal_digest\": \"0x1234\"}'::jsonb \
         FROM proof_requests pr \
         WHERE ps.proof_request_id = pr.id \
           AND COALESCE(pr.session_id, pr.id::text) = $1 \
           AND ps.session_type = 'SNARK'",
    )
    .bind(&session_id)
    .execute(&pool)
    .await
    .expect("corrupting stored session metadata should succeed");

    let err = server
        .client
        .get_proof_session(GetProofSessionRequest {
            session_id: session_id.clone(),
            session_type: SessionType::Snark,
        })
        .await
        .expect_err("malformed expected_journal_digest must return an internal RPC error");
    assert_rpc_error_code(&err, ErrorCode::InternalError.code());

    server.shutdown().await;
}
