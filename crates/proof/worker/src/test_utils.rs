//! Worker tests need timed call logs and RPCs that stay pending while other tasks run.

use std::{
    collections::VecDeque,
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
use base_prover_service_protocol::{
    AbandonProofRequest, AbandonProofResponse, GetNextProofRequest, GetNextProofResponse,
    GetProofSessionRequest, GetProofSessionResponse, HeartbeatRequest, HeartbeatResponse, ProofJob,
    ProofJobStatus, ProofRequest, ProofRequestKind, ProofType, RecordProofSessionRequest,
    RecordProofSessionResponse, WorkerSubmitProofRequest, WorkerSubmitProofResponse, ZkBackend,
    ZkProofRequest, ZkVm,
};
use chrono::{DateTime, Utc};
use tokio::{sync::Notify, time::Instant};

/// One heartbeat response, or the default response after the script runs out.
#[derive(Clone, Copy, Debug, Default)]
pub enum Reply {
    /// No claim renewal.
    #[default]
    Unexpected,
    /// Transient outage.
    FailRetryably,
    /// Lost ownership.
    Rejected,
    /// Never complete the RPC.
    Hang,
    /// Renew until a fixed deadline.
    Renew(Option<DateTime<Utc>>),
    /// Renew relative to the time of the call.
    Lease(Duration),
}

/// Scripted responses and calls shared across worker clones.
#[derive(Default, Debug)]
pub struct WorkerState {
    next_job: Option<ProofJob>,
    failed_claims: Vec<ProofType>,
    claims: Vec<GetNextProofRequest>,
    heartbeats: Vec<(Instant, HeartbeatRequest)>,
    replies: VecDeque<Reply>,
    then: Reply,
    submission_errors: VecDeque<ProverServiceClientError>,
    submissions: Vec<WorkerSubmitProofRequest>,
    hang_submissions: bool,
    abandons: Vec<AbandonProofRequest>,
    fail_abandon: bool,
}

/// In-memory worker endpoint with a backend-specific response fixture.
#[derive(Clone, Debug, Default)]
pub struct MockWorkerClient {
    state: Arc<Mutex<WorkerState>>,
    changed: Arc<Notify>,
    job: Option<Arc<ProofJob>>,
}

impl MockWorkerClient {
    /// Provide the next claimable job and any proof types that should fail to claim.
    pub fn discovery(next_job: Option<ProofJob>, failed_claims: Vec<ProofType>) -> Self {
        Self {
            state: Arc::new(Mutex::new(WorkerState {
                next_job,
                failed_claims,
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    /// Create a compressed-job worker that fails the first submissions in order.
    pub fn new(errors: Vec<ProverServiceClientError>) -> Self {
        Self::for_job(Self::compressed_job()).with_submission_errors(errors)
    }

    /// Configure the job returned by heartbeat and submission calls.
    pub fn for_job(job: ProofJob) -> Self {
        Self { job: Some(Arc::new(job)), ..Self::default() }.with_heartbeats([], Reply::Renew(None))
    }

    /// Queue heartbeat replies followed by a repeating reply.
    pub fn with_heartbeats(self, script: impl IntoIterator<Item = Reply>, then: Reply) -> Self {
        {
            let mut state = self.state.lock().unwrap();
            state.replies.extend(script);
            state.then = then;
        }
        self
    }

    /// Fail delivery in order, then succeed.
    pub fn with_submission_errors(self, errors: Vec<ProverServiceClientError>) -> Self {
        self.state.lock().unwrap().submission_errors = errors.into();
        self
    }

    /// Leave delivery in flight.
    pub fn with_hanging_submissions(self) -> Self {
        self.state.lock().unwrap().hang_submissions = true;
        self
    }

    /// Reject attempts to abandon the job.
    pub fn with_abandon_failure(self) -> Self {
        self.state.lock().unwrap().fail_abandon = true;
        self
    }

    /// Claim attempts in order.
    pub fn get_next_requests(&self) -> Vec<GetNextProofRequest> {
        self.state.lock().unwrap().claims.clone()
    }

    /// Recorded heartbeat metadata.
    pub fn heartbeats(&self) -> Vec<HeartbeatRequest> {
        self.state.lock().unwrap().heartbeats.iter().map(|(_, request)| request.clone()).collect()
    }

    /// Instants at which heartbeats were sent.
    pub fn heartbeat_times(&self) -> Vec<Instant> {
        self.state.lock().unwrap().heartbeats.iter().map(|(at, _)| *at).collect()
    }

    /// Recorded abandon requests.
    pub fn abandons(&self) -> Vec<AbandonProofRequest> {
        self.state.lock().unwrap().abandons.clone()
    }

    /// Number of delivery attempts.
    pub fn submission_count(&self) -> usize {
        self.state.lock().unwrap().submissions.len()
    }

    /// Wait for heartbeat attempts, including in-flight calls.
    pub async fn wait_for_heartbeats(&self, count: usize) {
        self.wait_until(|state| state.heartbeats.len() >= count).await;
    }

    /// Wait for submission attempts, including in-flight calls.
    pub async fn wait_for_submissions(&self, count: usize) {
        self.wait_until(|state| state.submissions.len() >= count).await;
    }

    async fn wait_until(&self, ready: impl Fn(&WorkerState) -> bool) {
        loop {
            let notified = self.changed.notified();
            if ready(&self.state.lock().unwrap()) {
                return;
            }
            notified.await;
        }
    }

    fn response(&self, status: ProofJobStatus) -> ProofJob {
        let mut job = self.job.as_deref().expect("unexpected worker call during discovery").clone();
        job.status = status;
        job.completed_at = (status == ProofJobStatus::Succeeded).then(Utc::now);
        job
    }
}

#[async_trait]
impl ProverWorkerProvider for MockWorkerClient {
    async fn get_next_proof(
        &self,
        request: GetNextProofRequest,
    ) -> Result<GetNextProofResponse, ProverServiceClientError> {
        let mut state = self.state.lock().unwrap();
        let proof_type = request.proof_type;
        state.claims.push(request);
        if state.failed_claims.contains(&proof_type) {
            return Err(ProverServiceClientError::Timeout(format!(
                "simulated {proof_type:?} claim failure"
            )));
        }
        let job = state.next_job.take_if(|job| {
            matches!(
                (&job.request.request, proof_type),
                (ProofRequestKind::Compressed(_), ProofType::Compressed)
                    | (ProofRequestKind::SnarkPlonk(_), ProofType::SnarkPlonk)
                    | (ProofRequestKind::Tee(_), ProofType::Tee)
            )
        });
        Ok(GetNextProofResponse { job })
    }

    async fn heartbeat(
        &self,
        request: HeartbeatRequest,
    ) -> Result<HeartbeatResponse, ProverServiceClientError> {
        let reply = {
            let mut state = self.state.lock().unwrap();
            state.heartbeats.push((Instant::now(), request));
            self.changed.notify_waiters();
            state.replies.pop_front().unwrap_or(state.then)
        };
        let expiry = match reply {
            Reply::Unexpected => panic!("unexpected heartbeat"),
            Reply::FailRetryably => {
                return Err(ProverServiceClientError::Timeout("service unavailable".into()));
            }
            Reply::Rejected => {
                return Err(ProverServiceClientError::WorkerLeaseRejected {
                    message: "mock lease rejected".into(),
                });
            }
            Reply::Hang => return std::future::pending().await,
            Reply::Renew(expiry) => expiry,
            Reply::Lease(duration) => Some(Utc::now() + duration),
        };
        let mut job = self.response(ProofJobStatus::Claimed);
        job.lock_expires_at = expiry;
        Ok(HeartbeatResponse { job })
    }

    async fn abandon_proof(
        &self,
        request: AbandonProofRequest,
    ) -> Result<AbandonProofResponse, ProverServiceClientError> {
        let mut state = self.state.lock().unwrap();
        state.abandons.push(request);
        if state.fail_abandon {
            return Err(ProverServiceClientError::MissingResult("mock abandon failed".into()));
        }
        let mut job = self.response(ProofJobStatus::Pending);
        job.worker_id = None;
        job.lock_id = None;
        Ok(AbandonProofResponse { job })
    }

    async fn submit_proof(
        &self,
        request: WorkerSubmitProofRequest,
    ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
        {
            let mut state = self.state.lock().unwrap();
            state.submissions.push(request);
            self.changed.notify_waiters();
            if !state.hang_submissions {
                if let Some(error) = state.submission_errors.pop_front() {
                    return Err(error);
                }
                return Ok(WorkerSubmitProofResponse {
                    job: self.response(ProofJobStatus::Succeeded),
                });
            }
        }
        std::future::pending().await
    }

    async fn get_proof_session(
        &self,
        _: GetProofSessionRequest,
    ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
        unreachable!()
    }

    async fn record_proof_session(
        &self,
        _: RecordProofSessionRequest,
    ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
        unreachable!()
    }
}

impl MockWorkerClient {
    /// Compressed job for worker tests that need no backend-specific fields.
    pub fn compressed_job() -> ProofJob {
        let now = Utc::now();
        ProofJob {
            session_id: "session-1".into(),
            status: ProofJobStatus::Claimed,
            request: ProofRequest {
                session_id: "session-1".into(),
                request: ProofRequestKind::Compressed(ZkProofRequest {
                    start_block_number: 1,
                    number_of_blocks_to_prove: 1,
                    sequence_window: None,
                    l1_head: None,
                    schedule_l2_block_number: None,
                    intermediate_block_interval: NonZeroU64::MIN,
                    zk_vm: ZkVm::Sp1,
                    zk_backend: ZkBackend::Cluster,
                }),
            },
            attempt: 1,
            lock_id: Some("lock-1".into()),
            worker_id: Some("worker-1".into()),
            lock_expires_at: None,
            created_at: now,
            updated_at: now,
            completed_at: None,
            error_message: None,
        }
    }
}
