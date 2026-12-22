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
use tokio::{sync::watch, time::Instant};

/// One scripted heartbeat response.
#[derive(Clone, Copy, Debug)]
pub enum HeartbeatReply {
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
#[derive(Debug)]
pub struct WorkerState {
    heartbeats: Vec<(Instant, HeartbeatRequest)>,
    heartbeat_script: VecDeque<HeartbeatReply>,
    repeated_heartbeat: HeartbeatReply,
    submission_errors: VecDeque<ProverServiceClientError>,
    submission_count: usize,
    hang_submissions: bool,
    abandons: Vec<AbandonProofRequest>,
    fail_abandon: bool,
    hang_abandons: bool,
}

/// In-memory worker endpoint for a claimed job.
///
/// Heartbeats renew and submissions succeed unless scripted otherwise. Responses carry the
/// session, lock, and worker IDs of the request over the configured job fixture. The state
/// lives in a [`watch`] channel so waiters on another thread never miss an update.
#[derive(Clone, Debug)]
pub struct MockWorkerClient {
    state: Arc<watch::Sender<WorkerState>>,
    job: Arc<ProofJob>,
}

impl MockWorkerClient {
    /// Create a worker for `job` whose heartbeats renew and submissions succeed.
    pub fn new(job: ProofJob) -> Self {
        let state = WorkerState {
            heartbeats: Vec::new(),
            heartbeat_script: VecDeque::new(),
            repeated_heartbeat: HeartbeatReply::Renew(None),
            submission_errors: VecDeque::new(),
            submission_count: 0,
            hang_submissions: false,
            abandons: Vec::new(),
            fail_abandon: false,
            hang_abandons: false,
        };
        Self { state: Arc::new(watch::Sender::new(state)), job: Arc::new(job) }
    }

    /// Create a worker for [`Self::compressed_job`].
    pub fn compressed() -> Self {
        Self::new(Self::compressed_job())
    }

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
            retry_count: 0,
            lock_id: Some("lock-1".into()),
            worker_id: Some("worker-1".into()),
            lock_expires_at: None,
            created_at: now,
            updated_at: now,
            completed_at: None,
            error_message: None,
        }
    }

    /// Queue heartbeat replies, answered in order before the repeated reply.
    pub fn with_heartbeats(self, replies: impl IntoIterator<Item = HeartbeatReply>) -> Self {
        self.state.send_modify(|state| state.heartbeat_script.extend(replies));
        self
    }

    /// Answer every heartbeat after the queued ones with `reply`.
    pub fn with_repeated_heartbeat(self, reply: HeartbeatReply) -> Self {
        self.state.send_modify(|state| state.repeated_heartbeat = reply);
        self
    }

    /// Queue delivery failures, returned in order before submissions succeed.
    pub fn with_submission_errors(
        self,
        errors: impl IntoIterator<Item = ProverServiceClientError>,
    ) -> Self {
        self.state.send_modify(|state| state.submission_errors.extend(errors));
        self
    }

    /// Leave delivery in flight.
    pub fn with_hanging_submissions(self) -> Self {
        self.state.send_modify(|state| state.hang_submissions = true);
        self
    }

    /// Reject attempts to abandon the job.
    pub fn with_abandon_failure(self) -> Self {
        self.state.send_modify(|state| state.fail_abandon = true);
        self
    }

    /// Leave attempts to abandon the job in flight.
    pub fn with_hanging_abandons(self) -> Self {
        self.state.send_modify(|state| state.hang_abandons = true);
        self
    }

    /// Recorded heartbeat metadata.
    pub fn heartbeats(&self) -> Vec<HeartbeatRequest> {
        self.state.borrow().heartbeats.iter().map(|(_, request)| request.clone()).collect()
    }

    /// Instants at which heartbeats were sent.
    pub fn heartbeat_times(&self) -> Vec<Instant> {
        self.state.borrow().heartbeats.iter().map(|(at, _)| *at).collect()
    }

    /// Recorded abandon requests.
    pub fn abandons(&self) -> Vec<AbandonProofRequest> {
        self.state.borrow().abandons.clone()
    }

    /// Number of delivery attempts.
    pub fn submission_count(&self) -> usize {
        self.state.borrow().submission_count
    }

    /// Wait for heartbeat attempts, including in-flight calls.
    pub async fn wait_for_heartbeats(&self, count: usize) {
        self.wait_until(|state| state.heartbeats.len() >= count).await;
    }

    /// Wait for submission attempts, including in-flight calls.
    pub async fn wait_for_submissions(&self, count: usize) {
        self.wait_until(|state| state.submission_count >= count).await;
    }

    async fn wait_until(&self, ready: impl FnMut(&WorkerState) -> bool) {
        self.state.subscribe().wait_for(ready).await.expect("worker state sender is held by self");
    }

    fn response(
        &self,
        status: ProofJobStatus,
        session_id: &str,
        lock_id: &str,
        worker_id: &str,
    ) -> ProofJob {
        let mut job = ProofJob::clone(&self.job);
        job.session_id = session_id.to_owned();
        job.request.session_id = session_id.to_owned();
        job.lock_id = Some(lock_id.to_owned());
        job.worker_id = Some(worker_id.to_owned());
        job.status = status;
        job.completed_at = (status == ProofJobStatus::Succeeded).then(Utc::now);
        job
    }
}

#[async_trait]
impl ProverWorkerProvider for MockWorkerClient {
    async fn get_next_proof(
        &self,
        _: GetNextProofRequest,
    ) -> Result<GetNextProofResponse, ProverServiceClientError> {
        unreachable!("MockWorkerClient handles a claimed job; use MockDiscoveryClient to claim")
    }

    async fn heartbeat(
        &self,
        request: HeartbeatRequest,
    ) -> Result<HeartbeatResponse, ProverServiceClientError> {
        let mut job = self.response(
            ProofJobStatus::Claimed,
            &request.session_id,
            &request.lock_id,
            &request.worker_id,
        );
        let mut reply = None;
        self.state.send_modify(|state| {
            state.heartbeats.push((Instant::now(), request));
            reply = Some(state.heartbeat_script.pop_front().unwrap_or(state.repeated_heartbeat));
        });
        job.lock_expires_at = match reply.expect("send_modify runs the closure") {
            HeartbeatReply::FailRetryably => {
                return Err(ProverServiceClientError::Timeout("service unavailable".into()));
            }
            HeartbeatReply::Rejected => {
                return Err(ProverServiceClientError::WorkerLeaseRejected {
                    message: "mock lease rejected".into(),
                });
            }
            HeartbeatReply::Hang => return std::future::pending().await,
            HeartbeatReply::Renew(expiry) => expiry,
            HeartbeatReply::Lease(duration) => Some(Utc::now() + duration),
        };
        Ok(HeartbeatResponse { job })
    }

    async fn abandon_proof(
        &self,
        request: AbandonProofRequest,
    ) -> Result<AbandonProofResponse, ProverServiceClientError> {
        let mut job = self.response(
            ProofJobStatus::Pending,
            &request.session_id,
            &request.lock_id,
            &request.worker_id,
        );
        job.worker_id = None;
        job.lock_id = None;
        let (mut fail, mut hang) = (false, false);
        self.state.send_modify(|state| {
            state.abandons.push(request);
            (fail, hang) = (state.fail_abandon, state.hang_abandons);
        });
        if fail {
            return Err(ProverServiceClientError::MissingResult("mock abandon failed".into()));
        }
        if hang {
            return std::future::pending().await;
        }
        Ok(AbandonProofResponse { job })
    }

    async fn submit_proof(
        &self,
        request: WorkerSubmitProofRequest,
    ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
        let job = self.response(
            ProofJobStatus::Succeeded,
            &request.session_id,
            &request.lock_id,
            &request.worker_id,
        );
        let mut outcome = None;
        self.state.send_modify(|state| {
            state.submission_count += 1;
            if !state.hang_submissions {
                outcome = Some(state.submission_errors.pop_front().map_or(Ok(()), Err));
            }
        });
        match outcome {
            Some(Ok(())) => Ok(WorkerSubmitProofResponse { job }),
            Some(Err(error)) => Err(error),
            None => std::future::pending().await,
        }
    }

    async fn get_proof_session(
        &self,
        _: GetProofSessionRequest,
    ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
        unreachable!("worker tests do not read proof sessions")
    }

    async fn record_proof_session(
        &self,
        _: RecordProofSessionRequest,
    ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
        unreachable!("worker tests do not record proof sessions")
    }
}

/// Scripted claims and recorded claim attempts shared across discovery clones.
#[derive(Debug)]
pub struct DiscoveryState {
    next_job: Option<ProofJob>,
    failed_claims: Vec<ProofType>,
    claims: Vec<GetNextProofRequest>,
}

/// In-memory worker endpoint that only answers claim attempts.
#[derive(Clone, Debug)]
pub struct MockDiscoveryClient {
    state: Arc<Mutex<DiscoveryState>>,
}

impl MockDiscoveryClient {
    /// Offer `next_job` to the first matching claim and fail claims for `failed_claims`.
    pub fn new(next_job: Option<ProofJob>, failed_claims: Vec<ProofType>) -> Self {
        Self {
            state: Arc::new(Mutex::new(DiscoveryState {
                next_job,
                failed_claims,
                claims: Vec::new(),
            })),
        }
    }

    /// Claim attempts in order.
    pub fn get_next_requests(&self) -> Vec<GetNextProofRequest> {
        self.state.lock().unwrap().claims.clone()
    }
}

#[async_trait]
impl ProverWorkerProvider for MockDiscoveryClient {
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
        _: HeartbeatRequest,
    ) -> Result<HeartbeatResponse, ProverServiceClientError> {
        unreachable!("MockDiscoveryClient only claims jobs; use MockWorkerClient for heartbeats")
    }

    async fn abandon_proof(
        &self,
        _: AbandonProofRequest,
    ) -> Result<AbandonProofResponse, ProverServiceClientError> {
        unreachable!("MockDiscoveryClient only claims jobs; use MockWorkerClient to abandon")
    }

    async fn submit_proof(
        &self,
        _: WorkerSubmitProofRequest,
    ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
        unreachable!("MockDiscoveryClient only claims jobs; use MockWorkerClient to submit")
    }

    async fn get_proof_session(
        &self,
        _: GetProofSessionRequest,
    ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
        unreachable!("discovery tests do not read proof sessions")
    }

    async fn record_proof_session(
        &self,
        _: RecordProofSessionRequest,
    ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
        unreachable!("discovery tests do not record proof sessions")
    }
}
