//! Proof generation orchestration for claimed ZK worker jobs.

use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

use async_trait::async_trait;
use base_proof_worker::{
    ClaimLease, ClaimedProofJobHandler, ClaimedProofJobMetadata, ClaimedProofJobMetadataError,
    ProofSubmitter, ProofSubmitterError, ProofTaskController, WorkerHeartbeat,
};
pub use base_proof_worker::{
    DEFAULT_WORKER_HEARTBEAT_INTERVAL as DEFAULT_PROOF_GENERATOR_HEARTBEAT_INTERVAL,
    DEFAULT_WORKER_HEARTBEAT_LOCK_DURATION_SECONDS as DEFAULT_PROOF_GENERATOR_HEARTBEAT_LOCK_DURATION_SECONDS,
    DEFAULT_WORKER_MAX_CONSECUTIVE_HEARTBEAT_FAILURES as DEFAULT_PROOF_GENERATOR_MAX_CONSECUTIVE_HEARTBEAT_FAILURES,
    MIN_WORKER_HEARTBEAT_INTERVAL as MIN_PROOF_GENERATOR_HEARTBEAT_INTERVAL,
    WorkerHeartbeatConfig as ProofGeneratorHeartbeatConfig,
};
use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
use base_prover_service_protocol::{
    AbandonProofRequest, BackendSession, BackendSessionState, ProofJob, ProofRequestKind,
    ProofResult, SessionType, WorkerSubmitProofRequest, ZkBackend,
};
use chrono::{DateTime, Utc};
use thiserror::Error;
use tokio::time::{sleep, timeout};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    ProofSessionHandle, ProofSubmitterRequest, ZkProofRequestKind, ZkProver, ZkProverError,
    ZkSessionState,
};

/// Minimum delay between backend session polls.
pub const MIN_PROOF_GENERATOR_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Default delay between backend session polls while waiting for a proof.
pub const DEFAULT_PROOF_GENERATOR_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Maximum time to wait for generation cleanup after heartbeat failure.
pub const DEFAULT_PROOF_GENERATOR_HEARTBEAT_FAILURE_DRAIN_TIMEOUT: Duration =
    Duration::from_secs(60);

/// Claimed prover-service job data needed to generate and submit a ZK proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofGeneratorRequest {
    /// Common worker claim metadata.
    pub claim: ClaimedProofJobMetadata,
    /// Server-issued claim lease expiry from the claim / latest heartbeat.
    pub lock_expires_at: Option<DateTime<Utc>>,
    /// Concrete ZK proof request.
    pub request: ZkProofRequestKind,
}

impl TryFrom<ProofJob> for ProofGeneratorRequest {
    type Error = ProofGeneratorError;

    fn try_from(job: ProofJob) -> Result<Self, Self::Error> {
        let claim = ClaimedProofJobMetadata::from_job(&job)?;
        let lock_expires_at = job.lock_expires_at;

        let request = match job.request.request {
            ProofRequestKind::Compressed(request) => ZkProofRequestKind::Compressed(request),
            ProofRequestKind::SnarkPlonk(request) => ZkProofRequestKind::SnarkPlonk(request),
            ProofRequestKind::Tee(_) => {
                return Err(ProofGeneratorError::UnsupportedProofRequest {
                    session_id: claim.session_id,
                });
            }
        };

        Ok(Self { claim, lock_expires_at, request })
    }
}

/// Orchestrates ZK proof generation, claim heartbeats, and async proof submission.
#[derive(Debug)]
pub struct ProofGenerator<Client> {
    provers: HashMap<ZkBackend, Arc<dyn ZkProver>>,
    submitter: ProofSubmitter<Client>,
    tasks: ProofTaskController,
    heartbeat: ProofGeneratorHeartbeatConfig,
    poll_interval: Duration,
}

impl<Client> ProofGenerator<Client> {
    /// Create a proof generator with its own submission cancellation token.
    pub fn new(
        provers: HashMap<ZkBackend, Arc<dyn ZkProver>>,
        submitter: ProofSubmitter<Client>,
        heartbeat: ProofGeneratorHeartbeatConfig,
    ) -> Self {
        Self {
            provers,
            submitter,
            // Keeps the default delivery renewal budget: a ZK proof is expensive to generate again.
            tasks: ProofTaskController::new(),
            heartbeat,
            poll_interval: DEFAULT_PROOF_GENERATOR_POLL_INTERVAL,
        }
    }

    /// Limits how many proof submission tasks may run at once.
    #[must_use]
    pub fn with_max_pending_submissions(mut self, max_pending: usize) -> Self {
        let tasks = self.tasks;
        self.tasks = tasks.with_max_pending_submissions(max_pending);
        self
    }

    /// Sets the delay between backend session polls while waiting for a proof.
    #[must_use]
    pub const fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    /// Returns the backend session poll interval, clamped to the minimum allowed delay.
    pub fn normalized_poll_interval(&self) -> Duration {
        self.poll_interval.max(MIN_PROOF_GENERATOR_POLL_INTERVAL)
    }

    fn prover_for(
        &self,
        request: &ZkProofRequestKind,
    ) -> Result<&Arc<dyn ZkProver>, ZkProverError> {
        let backend = request.zk_backend();
        self.provers.get(&backend).ok_or(ZkProverError::UnsupportedBackend { backend })
    }
}

impl<Client> ProofGenerator<Client>
where
    Client: Clone + ProverWorkerProvider + 'static,
{
    /// Generate a proof for a claimed worker job and spawn proof submission.
    #[tracing::instrument(
        name = "zk.generate_and_submit",
        skip_all,
        fields(session_id, worker_id, start_block, block_count, zk_backend)
    )]
    pub async fn generate_and_submit(&self, job: ProofJob) -> Result<(), ProofGeneratorError> {
        let request = ProofGeneratorRequest::try_from(job)?;
        tracing::Span::current()
            .record("session_id", tracing::field::display(&request.claim.session_id))
            .record("worker_id", tracing::field::display(&request.claim.worker_id))
            .record("start_block", request.request.start_block_number())
            .record("block_count", request.request.number_of_blocks_to_prove())
            .record("zk_backend", tracing::field::display(request.request.zk_backend()));

        info!(
            session_id = %request.claim.session_id,
            lock_id = %request.claim.lock_id,
            worker_id = %request.claim.worker_id,
            start_block = request.request.start_block_number(),
            block_count = request.request.number_of_blocks_to_prove(),
            zk_backend = %request.request.zk_backend(),
            "starting zk proof generation"
        );

        let lease = ClaimLease::new(request.lock_expires_at);
        let generated = self
            .with_heartbeat_while_generating(&request, &lease, async {
                let result = self.prove_to_completion(&request).await?;
                let permit = self.tasks.acquire_submission_permit().await;
                Ok((result, permit))
            })
            .await
            .inspect_err(|error| match error {
                ProofGeneratorError::Generate { source, .. } => {
                    warn!(
                        session_id = %request.claim.session_id,
                        lock_id = %request.claim.lock_id,
                        worker_id = %request.claim.worker_id,
                        zk_backend = %request.request.zk_backend(),
                        error = %source,
                        "zk proof generation failed"
                    );
                }
                ProofGeneratorError::Heartbeat { source, .. } => {
                    warn!(
                        session_id = %request.claim.session_id,
                        lock_id = %request.claim.lock_id,
                        worker_id = %request.claim.worker_id,
                        zk_backend = %request.request.zk_backend(),
                        error = %source,
                        "aborting zk proof generation due to heartbeat failure"
                    );
                }
                _ => {}
            });
        let (result, permit) = match generated {
            Ok(generated) => generated,
            Err(error) => {
                if matches!(
                    error,
                    ProofGeneratorError::Generate {
                        source: ZkProverError::BackendSessionFailed { .. }
                            | ZkProverError::BackendSessionNotFound { .. },
                        ..
                    }
                ) {
                    self.abandon_generation_failure(&request, &error).await;
                }
                return Err(error);
            }
        };

        let submit_request = WorkerSubmitProofRequest::try_from(ProofSubmitterRequest {
            session_id: request.claim.session_id.clone(),
            lock_id: request.claim.lock_id.clone(),
            worker_id: request.claim.worker_id.clone(),
            result,
        })
        .map_err(|source| ProofGeneratorError::BuildSubmission {
            session_id: request.claim.session_id.clone(),
            source,
        })?;

        self.tasks
            .spawn_submission_with_permit(
                &self.submitter,
                submit_request,
                self.heartbeat,
                lease,
                permit,
            )
            .await;

        info!(
            session_id = %request.claim.session_id,
            lock_id = %request.claim.lock_id,
            worker_id = %request.claim.worker_id,
            "zk proof generated; proof submitter task spawned"
        );

        Ok(())
    }

    async fn abandon_generation_failure(
        &self,
        request: &ProofGeneratorRequest,
        error: &ProofGeneratorError,
    ) {
        if let Err(abandon_error) = self
            .submitter
            .client()
            .abandon_proof(AbandonProofRequest {
                session_id: request.claim.session_id.clone(),
                lock_id: request.claim.lock_id.clone(),
                worker_id: request.claim.worker_id.clone(),
                error_message: error.to_string(),
            })
            .await
        {
            warn!(
                session_id = %request.claim.session_id,
                lock_id = %request.claim.lock_id,
                worker_id = %request.claim.worker_id,
                error = %abandon_error,
                "failed to abandon zk proof job after generation failure"
            );
        }
    }

    async fn prove_to_completion(
        &self,
        request: &ProofGeneratorRequest,
    ) -> Result<ProofResult, ZkProverError> {
        let prover = self.prover_for(&request.request)?;

        let handle = ProofSessionHandle::new(
            self.submitter.client().clone(),
            request.claim.session_id.clone(),
            request.claim.lock_id.clone(),
            request.claim.worker_id.clone(),
        );

        // Every request begins with a range (STARK) proof. For a PLONK job that is the compressed
        // request nested in its SNARK request.
        let range_request = match &request.request {
            ZkProofRequestKind::Compressed(proof) => proof,
            ZkProofRequestKind::SnarkPlonk(snark) => &snark.proof,
        };
        let range_session_id = self
            .drive_stage(
                request,
                &handle,
                SessionType::Stark,
                prover,
                prover.submit(range_request, &request.claim.session_id),
            )
            .await?;

        // PLONK requests aggregate the completed range proof into a SNARK; every other request
        // downloads the range proof directly.
        match &request.request {
            ZkProofRequestKind::SnarkPlonk(proof_request) => {
                let snark_session_id = self
                    .drive_stage(
                        request,
                        &handle,
                        SessionType::Snark,
                        prover,
                        prover.submit_next(
                            proof_request,
                            &request.claim.session_id,
                            &range_session_id,
                        ),
                    )
                    .await?;
                prover.download(SessionType::Snark, &snark_session_id).await
            }
            ZkProofRequestKind::Compressed(_) => {
                prover.download(SessionType::Stark, &range_session_id).await
            }
        }
    }

    /// Drive one proving stage to completion, resuming any session recorded on a previous run.
    ///
    /// `submit` is awaited only when there is no reusable session. A session reported as already
    /// completed is returned as-is: the backend may have purged the finished proof, so re-polling
    /// could trigger a spurious resubmission of an already-finished stage.
    async fn drive_stage(
        &self,
        request: &ProofGeneratorRequest,
        handle: &ProofSessionHandle<Client>,
        session_type: SessionType,
        prover: &Arc<dyn ZkProver>,
        submit: impl Future<Output = Result<String, ZkProverError>>,
    ) -> Result<String, ZkProverError> {
        let backend_session_id = match handle
            .get(session_type)
            .await
            .map_err(|error| ZkProverError::Session(Box::new(error)))?
        {
            Some(BackendSession { backend_session_id, state: BackendSessionState::Completed }) => {
                return Ok(backend_session_id);
            }
            Some(BackendSession { backend_session_id, state: BackendSessionState::Running }) => {
                info!(
                    session_id = %request.claim.session_id,
                    backend_session_id = %backend_session_id,
                    ?session_type,
                    "resuming in-flight backend session"
                );
                backend_session_id
            }
            None
            | Some(BackendSession {
                state: BackendSessionState::Submitting | BackendSessionState::Failed,
                ..
            }) => {
                let backend_session_id = submit.await?;
                if let Err(error) = handle
                    .record(session_type, backend_session_id.clone(), BackendSessionState::Running)
                    .await
                {
                    // A cancel that lands between submit and record leaves this backend
                    // session untracked, so the heartbeat cleanup cannot find it.
                    if error.is_proof_cancelled() {
                        self.cancel_backend_session(
                            request,
                            prover,
                            session_type,
                            &backend_session_id,
                        )
                        .await;
                    }
                    return Err(ZkProverError::Session(Box::new(error)));
                }
                info!(
                    session_id = %request.claim.session_id,
                    backend_session_id = %backend_session_id,
                    ?session_type,
                    "submitted backend session and recorded it"
                );
                backend_session_id
            }
        };

        let span = info_span!(
            "zk.prove_stage",
            session_id = %request.claim.session_id,
            session_type = ?session_type,
            zk_backend = %request.request.zk_backend(),
            backend_session_id = %backend_session_id,
        );
        self.poll_to_completion(request, handle, session_type, prover, backend_session_id)
            .instrument(span)
            .await
    }

    /// Poll a running backend session until it reaches a terminal state.
    async fn poll_to_completion(
        &self,
        request: &ProofGeneratorRequest,
        handle: &ProofSessionHandle<Client>,
        session_type: SessionType,
        prover: &Arc<dyn ZkProver>,
        backend_session_id: String,
    ) -> Result<String, ZkProverError> {
        loop {
            match prover.poll(&backend_session_id).await? {
                ZkSessionState::Running => {
                    debug!(
                        session_id = %request.claim.session_id,
                        backend_session_id = %backend_session_id,
                        ?session_type,
                        "backend session still running"
                    );
                    sleep(self.normalized_poll_interval()).await;
                }
                ZkSessionState::Completed => {
                    if session_type == SessionType::Stark {
                        handle
                            .record(
                                session_type,
                                backend_session_id.clone(),
                                BackendSessionState::Completed,
                            )
                            .await
                            .map_err(|error| ZkProverError::Session(Box::new(error)))?;
                    }
                    debug!(
                        session_id = %request.claim.session_id,
                        backend_session_id = %backend_session_id,
                        ?session_type,
                        "backend session completed"
                    );
                    return Ok(backend_session_id);
                }
                ZkSessionState::Failed(reason) => {
                    warn!(
                        session_id = %request.claim.session_id,
                        backend_session_id = %backend_session_id,
                        ?session_type,
                        error = %reason,
                        "backend session failed; marking for resubmission"
                    );
                    self.record_backend_resubmission(
                        request,
                        handle,
                        session_type,
                        &backend_session_id,
                    )
                    .await;
                    return Err(ZkProverError::BackendSessionFailed { backend_session_id, reason });
                }
                ZkSessionState::NotFound => {
                    warn!(
                        session_id = %request.claim.session_id,
                        backend_session_id = %backend_session_id,
                        ?session_type,
                        "backend session not found; marking for resubmission"
                    );
                    self.record_backend_resubmission(
                        request,
                        handle,
                        session_type,
                        &backend_session_id,
                    )
                    .await;
                    return Err(ZkProverError::BackendSessionNotFound { backend_session_id });
                }
            }
        }
    }

    async fn record_backend_resubmission(
        &self,
        request: &ProofGeneratorRequest,
        handle: &ProofSessionHandle<Client>,
        session_type: SessionType,
        backend_session_id: &str,
    ) {
        // Worker upsert rejects Failed; poll branches log the failure detail,
        // then Submitting makes the next claim replace this session.
        if let Err(error) = handle
            .record(session_type, backend_session_id.to_owned(), BackendSessionState::Submitting)
            .await
        {
            warn!(
                session_id = %request.claim.session_id,
                backend_session_id = %backend_session_id,
                ?session_type,
                error = %error,
                "failed to mark backend session for resubmission"
            );
        }
    }

    /// Best-effort stop of any running backend session after the requester cancelled the job.
    async fn cancel_active_backend_sessions(&self, request: &ProofGeneratorRequest) {
        let Ok(prover) = self.prover_for(&request.request) else {
            return;
        };
        let handle = ProofSessionHandle::new(
            self.submitter.client().clone(),
            request.claim.session_id.clone(),
            request.claim.lock_id.clone(),
            request.claim.worker_id.clone(),
        );

        for session_type in [SessionType::Stark, SessionType::Snark] {
            let session = match handle.get(session_type).await {
                Ok(Some(session)) if session.state == BackendSessionState::Running => session,
                Ok(_) => continue,
                Err(error) => {
                    warn!(
                        session_id = %request.claim.session_id,
                        ?session_type,
                        error = %error,
                        "failed to load backend session for cancellation"
                    );
                    continue;
                }
            };

            self.cancel_backend_session(request, prover, session_type, &session.backend_session_id)
                .await;
        }
    }

    /// Best-effort stop of one backend session after the requester cancelled the job.
    async fn cancel_backend_session(
        &self,
        request: &ProofGeneratorRequest,
        prover: &Arc<dyn ZkProver>,
        session_type: SessionType,
        backend_session_id: &str,
    ) {
        match prover.cancel(backend_session_id).await {
            Ok(()) => info!(
                session_id = %request.claim.session_id,
                backend_session_id = %backend_session_id,
                ?session_type,
                "requested backend proof cancellation"
            ),
            Err(error) => warn!(
                session_id = %request.claim.session_id,
                backend_session_id = %backend_session_id,
                ?session_type,
                error = %error,
                "failed to cancel backend proof session"
            ),
        }
    }

    async fn with_heartbeat_while_generating<Output, Generate>(
        &self,
        request: &ProofGeneratorRequest,
        lease: &ClaimLease,
        generate: Generate,
    ) -> Result<Output, ProofGeneratorError>
    where
        Generate: Future<Output = Result<Output, ZkProverError>>,
    {
        let heartbeat =
            WorkerHeartbeat::until_failure(&self.submitter, &request.claim, self.heartbeat, lease);
        tokio::pin!(generate);
        tokio::pin!(heartbeat);

        tokio::select! {
            biased;
            result = &mut generate => result.map_err(|source| ProofGeneratorError::Generate {
                session_id: request.claim.session_id.clone(),
                source,
            }),
            source = &mut heartbeat => {
                if source.is_proof_cancelled() {
                    // Skip the drain below: the requester no longer wants this proof, so stop
                    // generating now and only spend a bounded budget stopping the backend.
                    if timeout(
                        DEFAULT_PROOF_GENERATOR_HEARTBEAT_FAILURE_DRAIN_TIMEOUT,
                        self.cancel_active_backend_sessions(request),
                    )
                    .await
                    .is_err()
                    {
                        warn!(
                            session_id = %request.claim.session_id,
                            timeout = ?DEFAULT_PROOF_GENERATOR_HEARTBEAT_FAILURE_DRAIN_TIMEOUT,
                            "timed out cancelling backend proof sessions"
                        );
                    }
                    return Err(ProofGeneratorError::Heartbeat {
                        session_id: request.claim.session_id.clone(),
                        source,
                    });
                }

                match timeout(
                    DEFAULT_PROOF_GENERATOR_HEARTBEAT_FAILURE_DRAIN_TIMEOUT,
                    &mut generate,
                )
                .await
                {
                    Ok(Ok(_)) => {
                        info!(
                            session_id = %request.claim.session_id,
                            lock_id = %request.claim.lock_id,
                            worker_id = %request.claim.worker_id,
                            "discarding zk proof generated after heartbeat failure"
                        );
                    }
                    Ok(Err(error)) => {
                        warn!(
                            session_id = %request.claim.session_id,
                            lock_id = %request.claim.lock_id,
                            worker_id = %request.claim.worker_id,
                            error = %error,
                            "zk proof generation finished with error after heartbeat failure"
                        );
                    }
                    Err(_) => {
                        warn!(
                            session_id = %request.claim.session_id,
                            lock_id = %request.claim.lock_id,
                            worker_id = %request.claim.worker_id,
                            timeout = ?DEFAULT_PROOF_GENERATOR_HEARTBEAT_FAILURE_DRAIN_TIMEOUT,
                            "timed out waiting for zk proof generation after heartbeat failure"
                        );
                        // Keep the recorded Running backend session. A heartbeat failure means
                        // this worker lost its claim, not that the backend job has stopped.
                    }
                }

                Err(ProofGeneratorError::Heartbeat {
                    session_id: request.claim.session_id.clone(),
                    source,
                })
            },
        }
    }
}

#[async_trait]
impl<Client> ClaimedProofJobHandler for ProofGenerator<Client>
where
    Client: Clone + ProverWorkerProvider + 'static,
{
    type Error = ProofGeneratorError;

    async fn handle_claimed_job(&self, job: ProofJob) -> Result<(), Self::Error> {
        Self::generate_and_submit(self, job).await
    }

    fn shutdown(&self) {
        self.tasks.cancel_submissions();
    }

    async fn join_shutdown(&self) {
        self.tasks.drain_submissions().await;
    }
}

/// Errors raised while generating and dispatching ZK proof submissions.
#[derive(Debug, Error)]
pub enum ProofGeneratorError {
    /// Claim metadata was missing from the proof job.
    #[error(transparent)]
    Metadata(#[from] ClaimedProofJobMetadataError),
    /// Claimed proof job is not a ZK proof request.
    #[error("proof job {session_id} is not a ZK proof request")]
    UnsupportedProofRequest {
        /// Proof session identifier.
        session_id: String,
    },
    /// ZK proof generation failed.
    #[error("proof generation failed for job {session_id}: {source}")]
    Generate {
        /// Proof session identifier.
        session_id: String,
        /// Underlying proof generation error.
        #[source]
        source: ZkProverError,
    },
    /// Worker API heartbeat failed while the proof was being generated.
    #[error("heartbeat failed while generating proof for job {session_id}: {source}")]
    Heartbeat {
        /// Proof session identifier.
        session_id: String,
        /// Underlying worker API error.
        #[source]
        source: ProverServiceClientError,
    },
    /// The generated proof could not be converted into a worker submission request.
    #[error("failed to build proof submission for job {session_id}: {source}")]
    BuildSubmission {
        /// Proof session identifier.
        session_id: String,
        /// Underlying proof submission request error.
        #[source]
        source: ProofSubmitterError,
    },
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        num::NonZeroU64,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use alloy_primitives::Address;
    use async_trait::async_trait;
    use base_proof_worker::ProofSubmitter;
    use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
    use base_prover_service_protocol::{
        AbandonProofRequest, AbandonProofResponse, BackendSession, BackendSessionState,
        GetNextProofRequest, GetNextProofResponse, GetProofSessionRequest, GetProofSessionResponse,
        HeartbeatRequest, HeartbeatResponse, ProofJob, ProofJobStatus, ProofRequest,
        ProofRequestKind, ProofResult, RecordProofSessionRequest, RecordProofSessionResponse,
        SessionType, SnarkPlonkProofRequest, SnarkPlonkProofResult, WorkerSubmitProofRequest,
        WorkerSubmitProofResponse, ZkBackend, ZkProofRequest, ZkProofResult, ZkVm,
    };
    use chrono::{TimeDelta, Utc};

    use super::{ProofGenerator, ProofGeneratorHeartbeatConfig};
    use crate::{ZkProver, ZkProverError, ZkSessionState};

    #[derive(Debug, Default)]
    struct MockWorkerState {
        stark_session: Option<BackendSession>,
        snark_session: Option<BackendSession>,
        recorded: Vec<(SessionType, String, BackendSessionState)>,
        submitted: Vec<WorkerSubmitProofRequest>,
    }

    #[derive(Clone, Debug, Default)]
    struct MockSessionWorkerClient {
        state: Arc<Mutex<MockWorkerState>>,
    }

    impl MockSessionWorkerClient {
        fn with_session(self, session_type: SessionType, session: BackendSession) -> Self {
            let mut state = self.state.lock().unwrap();
            match session_type {
                SessionType::Stark => state.stark_session = Some(session),
                SessionType::Snark => state.snark_session = Some(session),
            }
            drop(state);
            self
        }

        fn recorded(&self) -> Vec<(SessionType, String, BackendSessionState)> {
            self.state.lock().unwrap().recorded.clone()
        }

        fn submitted(&self) -> Vec<WorkerSubmitProofRequest> {
            self.state.lock().unwrap().submitted.clone()
        }
    }

    #[async_trait]
    impl ProverWorkerProvider for MockSessionWorkerClient {
        async fn get_next_proof(
            &self,
            _: GetNextProofRequest,
        ) -> Result<GetNextProofResponse, ProverServiceClientError> {
            unreachable!("proof generator tests do not poll get_next_proof")
        }

        async fn heartbeat(
            &self,
            request: HeartbeatRequest,
        ) -> Result<HeartbeatResponse, ProverServiceClientError> {
            Ok(HeartbeatResponse {
                job: sample_snark_job(&request.session_id, &request.lock_id, &request.worker_id),
            })
        }

        async fn abandon_proof(
            &self,
            request: AbandonProofRequest,
        ) -> Result<AbandonProofResponse, ProverServiceClientError> {
            Ok(AbandonProofResponse {
                job: sample_snark_job(&request.session_id, &request.lock_id, &request.worker_id),
            })
        }

        async fn submit_proof(
            &self,
            request: WorkerSubmitProofRequest,
        ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
            let job = sample_snark_job(&request.session_id, &request.lock_id, &request.worker_id);
            self.state.lock().unwrap().submitted.push(request);
            Ok(WorkerSubmitProofResponse { job })
        }

        async fn get_proof_session(
            &self,
            request: GetProofSessionRequest,
        ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
            let state = self.state.lock().unwrap();
            let session = match request.session_type {
                SessionType::Stark => state.stark_session.clone(),
                SessionType::Snark => state.snark_session.clone(),
            };
            Ok(GetProofSessionResponse { session })
        }

        async fn record_proof_session(
            &self,
            request: RecordProofSessionRequest,
        ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
            let session = BackendSession {
                backend_session_id: request.backend_session_id.clone(),
                state: request.state,
            };
            let mut state = self.state.lock().unwrap();
            state.recorded.push((request.session_type, request.backend_session_id, request.state));
            match request.session_type {
                SessionType::Stark => state.stark_session = Some(session.clone()),
                SessionType::Snark => state.snark_session = Some(session.clone()),
            }
            Ok(RecordProofSessionResponse { session })
        }
    }

    #[derive(Debug, Default)]
    struct MockProverCalls {
        submit_calls: usize,
        submit_next_inputs: Vec<String>,
        polled: Vec<String>,
        downloaded: Vec<(SessionType, String)>,
    }

    #[derive(Debug)]
    struct ScriptedProver {
        calls: Arc<Mutex<MockProverCalls>>,
        poll_results: HashMap<String, ZkSessionState>,
    }

    impl ScriptedProver {
        fn new(poll_results: HashMap<String, ZkSessionState>) -> Self {
            Self { calls: Arc::new(Mutex::new(MockProverCalls::default())), poll_results }
        }
    }

    #[async_trait]
    impl ZkProver for ScriptedProver {
        async fn submit(&self, _: &ZkProofRequest, _: &str) -> Result<String, ZkProverError> {
            self.calls.lock().unwrap().submit_calls += 1;
            Ok("stark-session-1".to_owned())
        }

        async fn submit_next(
            &self,
            _: &SnarkPlonkProofRequest,
            _: &str,
            completed_backend_session_id: &str,
        ) -> Result<String, ZkProverError> {
            self.calls
                .lock()
                .unwrap()
                .submit_next_inputs
                .push(completed_backend_session_id.to_owned());
            Ok("snark-session-1".to_owned())
        }

        async fn poll(&self, backend_session_id: &str) -> Result<ZkSessionState, ZkProverError> {
            self.calls.lock().unwrap().polled.push(backend_session_id.to_owned());
            Ok(self
                .poll_results
                .get(backend_session_id)
                .cloned()
                .unwrap_or(ZkSessionState::NotFound))
        }

        async fn download(
            &self,
            session_type: SessionType,
            backend_session_id: &str,
        ) -> Result<ProofResult, ZkProverError> {
            self.calls
                .lock()
                .unwrap()
                .downloaded
                .push((session_type, backend_session_id.to_owned()));
            Ok(ProofResult::SnarkPlonk(SnarkPlonkProofResult {
                proof: ZkProofResult {
                    zk_vm: ZkVm::Sp1,
                    proof: vec![0xde, 0xad, 0xbe, 0xef].into(),
                    execution_stats: None,
                },
            }))
        }
    }

    fn sample_snark_job(session_id: &str, lock_id: &str, worker_id: &str) -> ProofJob {
        ProofJob {
            session_id: session_id.to_owned(),
            status: ProofJobStatus::Claimed,
            attempt: 1,
            worker_id: Some(worker_id.to_owned()),
            lock_id: Some(lock_id.to_owned()),
            lock_expires_at: Some(Utc::now() + TimeDelta::seconds(300)),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            completed_at: None,
            error_message: None,
            request: ProofRequest {
                session_id: session_id.to_owned(),
                request: ProofRequestKind::SnarkPlonk(SnarkPlonkProofRequest {
                    proof: ZkProofRequest {
                        start_block_number: 100,
                        number_of_blocks_to_prove: 5,
                        sequence_window: Some(50),
                        l1_head: None,
                        schedule_l2_block_number: None,
                        intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                        zk_vm: ZkVm::Sp1,
                        zk_backend: ZkBackend::Cluster,
                    },
                    prover_address: Address::repeat_byte(0x11),
                }),
            },
        }
    }

    fn build_generator(
        client: MockSessionWorkerClient,
        prover: Arc<ScriptedProver>,
    ) -> ProofGenerator<MockSessionWorkerClient> {
        let provers: HashMap<ZkBackend, Arc<dyn ZkProver>> =
            HashMap::from([(ZkBackend::Cluster, prover as Arc<dyn ZkProver>)]);
        let submitter = ProofSubmitter::new(client);
        let heartbeat = ProofGeneratorHeartbeatConfig::new(Duration::from_secs(60), 300);
        ProofGenerator::new(provers, submitter, heartbeat)
            .with_poll_interval(Duration::from_millis(1))
    }

    #[tokio::test]
    async fn snark_plonk_records_stark_completed_and_leaves_snark_completion_to_submit_proof() {
        let client = MockSessionWorkerClient::default();
        let prover = Arc::new(ScriptedProver::new(HashMap::from([
            ("stark-session-1".to_owned(), ZkSessionState::Completed),
            ("snark-session-1".to_owned(), ZkSessionState::Completed),
        ])));
        let generator = build_generator(client.clone(), Arc::clone(&prover));
        let job = sample_snark_job("job-1", "lock-1", "worker-1");

        generator.generate_and_submit(job).await.expect("snark generation should succeed");
        generator.tasks.drain_submissions().await;

        assert_eq!(
            client.recorded(),
            vec![
                (SessionType::Stark, "stark-session-1".to_owned(), BackendSessionState::Running),
                (SessionType::Stark, "stark-session-1".to_owned(), BackendSessionState::Completed),
                (SessionType::Snark, "snark-session-1".to_owned(), BackendSessionState::Running),
            ]
        );
        assert_eq!(client.submitted().len(), 1);
        let calls = prover.calls.lock().unwrap();
        assert_eq!(calls.submit_calls, 1);
        assert_eq!(calls.submit_next_inputs, vec!["stark-session-1".to_owned()]);
        assert_eq!(calls.downloaded, vec![(SessionType::Snark, "snark-session-1".to_owned())]);
    }

    #[tokio::test]
    async fn snark_plonk_resumes_straight_into_snark_when_stark_is_completed() {
        let client = MockSessionWorkerClient::default().with_session(
            SessionType::Stark,
            BackendSession {
                backend_session_id: "stark-completed-prior".to_owned(),
                state: BackendSessionState::Completed,
            },
        );
        // Deliberately omit `stark-completed-prior` from `poll_results` so any accidental STARK
        // re-poll returns `NotFound` and fails the test.
        let prover = Arc::new(ScriptedProver::new(HashMap::from([(
            "snark-session-1".to_owned(),
            ZkSessionState::Completed,
        )])));
        let generator = build_generator(client.clone(), Arc::clone(&prover));
        let job = sample_snark_job("job-2", "lock-2", "worker-2");

        generator.generate_and_submit(job).await.expect("snark resume should succeed");
        generator.tasks.drain_submissions().await;

        assert_eq!(
            client.recorded(),
            vec![(SessionType::Snark, "snark-session-1".to_owned(), BackendSessionState::Running)]
        );
        assert_eq!(client.submitted().len(), 1);
        let calls = prover.calls.lock().unwrap();
        assert_eq!(calls.submit_calls, 0);
        assert_eq!(calls.submit_next_inputs, vec!["stark-completed-prior".to_owned()]);
        assert_eq!(calls.polled, vec!["snark-session-1".to_owned()]);
        assert_eq!(calls.downloaded, vec![(SessionType::Snark, "snark-session-1".to_owned())]);
    }
}
