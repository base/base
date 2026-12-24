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
    ProofJobAttempt, ProofSessionHandle, ProofSubmitterRequest, SubmittedBackendSession,
    ZkDownloadRequest, ZkProofRequestKind, ZkProver, ZkProverError, ZkSessionState,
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
    /// Prover-service job attempt the claim belongs to.
    pub job_attempt: ProofJobAttempt,
    /// Server-issued claim lease expiry from the claim / latest heartbeat.
    pub lock_expires_at: Option<DateTime<Utc>>,
    /// Concrete ZK proof request.
    pub request: ZkProofRequestKind,
}

impl TryFrom<ProofJob> for ProofGeneratorRequest {
    type Error = ProofGeneratorError;

    fn try_from(job: ProofJob) -> Result<Self, Self::Error> {
        let claim = ClaimedProofJobMetadata::from_job(&job)?;
        let job_attempt = ProofJobAttempt::from(&job);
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

        Ok(Self { claim, job_attempt, lock_expires_at, request })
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
                            | ZkProverError::BackendSessionNotFound { .. }
                            | ZkProverError::BackendDownloadFailed { .. }
                            | ZkProverError::Verification { .. },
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
        let range_session = self
            .drive_stage(
                request,
                &handle,
                SessionType::Stark,
                prover,
                |resubmit_after| async move {
                    prover
                        .submit(
                            range_request,
                            &request.claim.session_id,
                            &request.job_attempt,
                            resubmit_after,
                        )
                        .await
                        .map(SubmittedBackendSession::new)
                },
            )
            .await?;
        let range_session_id = range_session.backend_session_id;

        // PLONK requests aggregate the completed range proof into a SNARK; every other request
        // downloads the range proof directly.
        match &request.request {
            ZkProofRequestKind::SnarkPlonk(proof_request) => {
                let snark_session = match self
                    .drive_stage(request, &handle, SessionType::Snark, prover, {
                        let range_id = range_session_id.as_str();
                        move |resubmit_after| async move {
                            prover
                                .submit_next(
                                    proof_request,
                                    &request.claim.session_id,
                                    &request.job_attempt,
                                    range_id,
                                    resubmit_after,
                                )
                                .await
                        }
                    })
                    .await
                {
                    Ok(session) => session,
                    Err(error) => {
                        self.mark_session_for_resubmission(
                            request,
                            &handle,
                            &error,
                            &[(SessionType::Stark, range_session_id.as_str())],
                        )
                        .await?;
                        return Err(error);
                    }
                };
                let snark_session_id = snark_session.backend_session_id;
                let result = prover
                    .download(&ZkDownloadRequest::SnarkPlonk {
                        request: proof_request.clone(),
                        backend_session_id: snark_session_id.clone(),
                        range_backend_session_id: range_session_id.clone(),
                        expected_journal_digest: snark_session.expected_journal_digest,
                    })
                    .await;
                if let Err(error) = &result {
                    self.mark_session_for_resubmission(
                        request,
                        &handle,
                        error,
                        &[
                            (SessionType::Snark, snark_session_id.as_str()),
                            (SessionType::Stark, range_session_id.as_str()),
                        ],
                    )
                    .await?;
                }
                result
            }
            ZkProofRequestKind::Compressed(proof_request) => {
                let result = prover
                    .download(&ZkDownloadRequest::Compressed {
                        request: proof_request.clone(),
                        backend_session_id: range_session_id.clone(),
                    })
                    .await;
                if let Err(error) = &result {
                    self.mark_session_for_resubmission(
                        request,
                        &handle,
                        error,
                        &[(SessionType::Stark, range_session_id.as_str())],
                    )
                    .await?;
                }
                result
            }
        }
    }

    /// Drive one proving stage to completion, resuming any session recorded on a previous run.
    ///
    /// `submit` is awaited only when there is no reusable session. A session reported as already
    /// completed is returned as-is: the backend may have purged the finished proof, so re-polling
    /// could trigger a spurious resubmission of an already-finished stage.
    async fn drive_stage<Submit, SubmitFut>(
        &self,
        request: &ProofGeneratorRequest,
        handle: &ProofSessionHandle<Client>,
        session_type: SessionType,
        prover: &Arc<dyn ZkProver>,
        submit: Submit,
    ) -> Result<SubmittedBackendSession, ZkProverError>
    where
        Submit: FnOnce(Option<String>) -> SubmitFut,
        SubmitFut: Future<Output = Result<SubmittedBackendSession, ZkProverError>>,
    {
        let submitted = match handle
            .get(session_type)
            .await
            .map_err(|error| ZkProverError::Session(Box::new(error)))?
        {
            Some(BackendSession {
                backend_session_id,
                state: BackendSessionState::Completed,
                expected_journal_digest,
            }) => {
                return Ok(SubmittedBackendSession { backend_session_id, expected_journal_digest });
            }
            Some(BackendSession {
                backend_session_id,
                state: BackendSessionState::Running,
                expected_journal_digest,
            }) => {
                info!(
                    session_id = %request.claim.session_id,
                    backend_session_id = %backend_session_id,
                    ?session_type,
                    "resuming in-flight backend session"
                );
                SubmittedBackendSession { backend_session_id, expected_journal_digest }
            }
            existing @ (None
            | Some(BackendSession {
                state: BackendSessionState::Submitting | BackendSessionState::Failed,
                ..
            })) => {
                let resubmit_after = existing.map(|session| session.backend_session_id);
                let submitted = submit(resubmit_after).await?;
                if let Err(error) = handle
                    .record(
                        session_type,
                        submitted.backend_session_id.clone(),
                        BackendSessionState::Running,
                        submitted.expected_journal_digest,
                    )
                    .await
                {
                    // A cancel that lands between submit and record leaves this backend
                    // session untracked, so the heartbeat cleanup cannot find it.
                    if error.is_proof_cancelled() {
                        self.cancel_backend_session(
                            request,
                            prover,
                            session_type,
                            &submitted.backend_session_id,
                        )
                        .await;
                    }
                    return Err(ZkProverError::Session(Box::new(error)));
                }
                info!(
                    session_id = %request.claim.session_id,
                    backend_session_id = %submitted.backend_session_id,
                    ?session_type,
                    "submitted backend session and recorded it"
                );
                submitted
            }
        };

        let span = info_span!(
            "zk.prove_stage",
            session_id = %request.claim.session_id,
            session_type = ?session_type,
            zk_backend = %request.request.zk_backend(),
            backend_session_id = %submitted.backend_session_id,
        );
        let backend_session_id = self
            .poll_to_completion(request, handle, session_type, prover, submitted.backend_session_id)
            .instrument(span)
            .await?;
        Ok(SubmittedBackendSession {
            backend_session_id,
            expected_journal_digest: submitted.expected_journal_digest,
        })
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
                    // The worker API rejects terminal session states, so completion is not
                    // recorded; the stage resolves by returning its backend session id.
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
                    .await?;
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
                    .await?;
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
    ) -> Result<(), ZkProverError> {
        // Worker upsert rejects terminal states; poll branches log the failure
        // detail, then Submitting makes the next claim replace this session. If recording fails
        // propagate a session error so the caller does not abandon the job while the rejected
        // session is still marked Running.
        if let Err(error) = handle
            .record(
                session_type,
                backend_session_id.to_owned(),
                BackendSessionState::Submitting,
                None,
            )
            .await
        {
            warn!(
                session_id = %request.claim.session_id,
                backend_session_id = %backend_session_id,
                ?session_type,
                error = %error,
                "failed to mark backend session for resubmission"
            );
            return Err(ZkProverError::Session(Box::new(error)));
        }
        Ok(())
    }

    async fn mark_session_for_resubmission(
        &self,
        request: &ProofGeneratorRequest,
        handle: &ProofSessionHandle<Client>,
        error: &ZkProverError,
        candidates: &[(SessionType, &str)],
    ) -> Result<(), ZkProverError> {
        let (ZkProverError::BackendSessionFailed { backend_session_id, .. }
        | ZkProverError::BackendSessionNotFound { backend_session_id }
        | ZkProverError::BackendDownloadFailed { backend_session_id, .. }
        | ZkProverError::Verification { backend_session_id, .. }) = error
        else {
            return Ok(());
        };
        for (index, &(_, candidate_id)) in candidates.iter().enumerate() {
            if candidate_id == backend_session_id {
                // Candidates are ordered downstream-first (for example `[Snark, Stark]`), so
                // invalidating an upstream stage also marks any downstream stage built on it.
                for &(reset_type, reset_id) in &candidates[..=index] {
                    self.record_backend_resubmission(request, handle, reset_type, reset_id).await?;
                }
                break;
            }
        }
        Ok(())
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
    type ClaimReservation = ();

    async fn reserve_claim(&self) -> Option<Self::ClaimReservation> {
        Some(())
    }

    async fn handle_claimed_job(
        &self,
        job: ProofJob,
        (): Self::ClaimReservation,
    ) -> Result<(), Self::Error> {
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
    use std::num::NonZeroU64;

    use alloy_primitives::{Address, B256};
    use base_prover_service_protocol::{
        AbandonProofResponse, GetNextProofRequest, GetNextProofResponse, GetProofSessionRequest,
        GetProofSessionResponse, HeartbeatRequest, HeartbeatResponse, ProofJobStatus, ProofRequest,
        ProofRequestKind, RecordProofSessionRequest, RecordProofSessionResponse,
        SnarkPlonkProofRequest, WorkerSubmitProofResponse, ZkProofRequest, ZkVm,
    };

    use super::*;
    use crate::prover::MockZkProver;

    const RANGE_BACKEND_SESSION_ID: &str = "range-session";

    mockall::mock! {
        #[derive(Debug)]
        Worker {}

        impl Clone for Worker {
            fn clone(&self) -> Self;
        }

        #[async_trait]
        impl ProverWorkerProvider for Worker {
            async fn get_next_proof(
                &self,
                request: GetNextProofRequest,
            ) -> Result<GetNextProofResponse, ProverServiceClientError>;
            async fn heartbeat(
                &self,
                request: HeartbeatRequest,
            ) -> Result<HeartbeatResponse, ProverServiceClientError>;
            async fn abandon_proof(
                &self,
                request: AbandonProofRequest,
            ) -> Result<AbandonProofResponse, ProverServiceClientError>;
            async fn submit_proof(
                &self,
                request: WorkerSubmitProofRequest,
            ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError>;
            async fn get_proof_session(
                &self,
                request: GetProofSessionRequest,
            ) -> Result<GetProofSessionResponse, ProverServiceClientError>;
            async fn record_proof_session(
                &self,
                request: RecordProofSessionRequest,
            ) -> Result<RecordProofSessionResponse, ProverServiceClientError>;
        }
    }

    fn claimed_job(created_at: DateTime<Utc>, retry_count: u32) -> ProofJob {
        claimed_job_with_kind(
            created_at,
            retry_count,
            ProofRequestKind::Compressed(zk_proof_request()),
        )
    }

    fn claimed_plonk_job(created_at: DateTime<Utc>, retry_count: u32) -> ProofJob {
        claimed_job_with_kind(
            created_at,
            retry_count,
            ProofRequestKind::SnarkPlonk(SnarkPlonkProofRequest {
                proof: zk_proof_request(),
                prover_address: Address::ZERO,
            }),
        )
    }

    fn zk_proof_request() -> ZkProofRequest {
        ZkProofRequest {
            start_block_number: 10,
            number_of_blocks_to_prove: 2,
            sequence_window: None,
            l1_head: None,
            schedule_l2_block_number: None,
            intermediate_block_interval: NonZeroU64::MIN,
            zk_vm: ZkVm::Sp1,
            zk_backend: ZkBackend::Cluster,
        }
    }

    fn claimed_job_with_kind(
        created_at: DateTime<Utc>,
        retry_count: u32,
        request: ProofRequestKind,
    ) -> ProofJob {
        ProofJob {
            session_id: "session-1".to_owned(),
            status: ProofJobStatus::Claimed,
            request: ProofRequest { session_id: "session-1".to_owned(), request },
            attempt: 3,
            retry_count,
            lock_id: Some("lock-1".to_owned()),
            worker_id: Some("worker-1".to_owned()),
            lock_expires_at: None,
            created_at,
            updated_at: created_at,
            completed_at: None,
            error_message: None,
        }
    }

    fn worker_with_running_range_session() -> MockWorker {
        let mut worker = MockWorker::new();
        worker.expect_clone().returning(|| {
            let mut handle_client = MockWorker::new();
            handle_client.expect_get_proof_session().returning(|request| {
                let session = match request.session_type {
                    SessionType::Stark => Some(BackendSession {
                        backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                        state: BackendSessionState::Running,
                        expected_journal_digest: None,
                    }),
                    SessionType::Snark => None,
                };
                Ok(GetProofSessionResponse { session })
            });
            handle_client.expect_record_proof_session().returning(|request| {
                Ok(RecordProofSessionResponse {
                    session: BackendSession {
                        backend_session_id: request.backend_session_id,
                        state: request.state,
                        expected_journal_digest: request.expected_journal_digest,
                    },
                })
            });
            handle_client
        });
        worker
    }

    #[test]
    fn request_carries_the_claimed_job_attempt() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);

        let request = ProofGeneratorRequest::try_from(claimed_job(created_at, 2))
            .expect("claimed zk job should convert");

        assert_eq!(request.job_attempt, ProofJobAttempt { created_at, retry_count: 2 });
    }

    #[tokio::test]
    async fn completed_session_download_failure_abandons_the_job() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);

        let mut worker = worker_with_running_range_session();
        worker.expect_abandon_proof().times(1).returning(move |request| {
            assert_eq!(request.session_id, "session-1");
            assert!(
                request.error_message.contains("proof artifact missing"),
                "abandon error should preserve download cause: {}",
                request.error_message
            );
            Ok(AbandonProofResponse { job: claimed_job(created_at, 0) })
        });

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_download().returning(|request| {
            assert!(matches!(
                request,
                ZkDownloadRequest::Compressed { backend_session_id, .. }
                    if backend_session_id == RANGE_BACKEND_SESSION_ID
            ));
            Err(ZkProverError::BackendDownloadFailed {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                source: "proof artifact missing".into(),
            })
        });

        let generator = ProofGenerator::new(
            HashMap::from([(ZkBackend::Cluster, Arc::new(prover) as Arc<dyn ZkProver>)]),
            ProofSubmitter::new(worker),
            ProofGeneratorHeartbeatConfig::new(Duration::from_secs(3600), 0),
        );

        let error = generator
            .generate_and_submit(claimed_job(created_at, 0))
            .await
            .expect_err("download failure should fail generation");

        assert!(matches!(
            error,
            ProofGeneratorError::Generate {
                source: ZkProverError::BackendDownloadFailed { ref backend_session_id, .. },
                ..
            } if backend_session_id == RANGE_BACKEND_SESSION_ID
        ));
    }

    #[tokio::test]
    async fn plonk_range_download_failure_abandons_the_job() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);

        let mut worker = worker_with_running_range_session();
        worker.expect_abandon_proof().times(1).returning(move |request| {
            assert_eq!(request.session_id, "session-1");
            assert!(
                request.error_message.contains("range artifact missing"),
                "abandon error should preserve download cause: {}",
                request.error_message
            );
            Ok(AbandonProofResponse { job: claimed_plonk_job(created_at, 0) })
        });

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_submit_next().returning(|_, _, _, _, _| {
            Err(ZkProverError::BackendDownloadFailed {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                source: "range artifact missing".into(),
            })
        });

        let generator = ProofGenerator::new(
            HashMap::from([(ZkBackend::Cluster, Arc::new(prover) as Arc<dyn ZkProver>)]),
            ProofSubmitter::new(worker),
            ProofGeneratorHeartbeatConfig::new(Duration::from_secs(3600), 0),
        );

        let error = generator
            .generate_and_submit(claimed_plonk_job(created_at, 0))
            .await
            .expect_err("range download failure during submit_next should fail generation");

        assert!(matches!(
            error,
            ProofGeneratorError::Generate {
                source: ZkProverError::BackendDownloadFailed { ref backend_session_id, .. },
                ..
            } if backend_session_id == RANGE_BACKEND_SESSION_ID
        ));
    }

    #[tokio::test]
    async fn generic_backend_error_on_download_does_not_abandon_the_job() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);

        let mut worker = worker_with_running_range_session();
        worker.expect_abandon_proof().times(0);

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover
            .expect_download()
            .returning(|_| Err(ZkProverError::Backend("transient cluster lookup error".into())));

        let generator = ProofGenerator::new(
            HashMap::from([(ZkBackend::Cluster, Arc::new(prover) as Arc<dyn ZkProver>)]),
            ProofSubmitter::new(worker),
            ProofGeneratorHeartbeatConfig::new(Duration::from_secs(3600), 0),
        );

        let error = generator
            .generate_and_submit(claimed_job(created_at, 0))
            .await
            .expect_err("generic backend download error should fail generation");

        assert!(matches!(
            error,
            ProofGeneratorError::Generate { source: ZkProverError::Backend(_), .. }
        ));
    }

    #[tokio::test]
    async fn generic_backend_error_on_plonk_submit_next_does_not_abandon_the_job() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);

        let mut worker = worker_with_running_range_session();
        worker.expect_abandon_proof().times(0);

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_submit_next().returning(|_, _, _, _, _| {
            Err(ZkProverError::Backend("transient cluster lookup error".into()))
        });

        let generator = ProofGenerator::new(
            HashMap::from([(ZkBackend::Cluster, Arc::new(prover) as Arc<dyn ZkProver>)]),
            ProofSubmitter::new(worker),
            ProofGeneratorHeartbeatConfig::new(Duration::from_secs(3600), 0),
        );

        let error = generator
            .generate_and_submit(claimed_plonk_job(created_at, 0))
            .await
            .expect_err("generic backend submit_next error should fail generation");

        assert!(matches!(
            error,
            ProofGeneratorError::Generate { source: ZkProverError::Backend(_), .. }
        ));
    }

    #[tokio::test]
    async fn completed_session_verification_failure_abandons_the_job() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);

        let mut worker = worker_with_running_range_session();
        worker.expect_abandon_proof().times(1).returning(move |request| {
            assert_eq!(request.session_id, "session-1");
            assert!(
                request.error_message.contains("invalid PLONK proof"),
                "abandon error should preserve verification cause: {}",
                request.error_message
            );
            Ok(AbandonProofResponse { job: claimed_job(created_at, 0) })
        });

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_download().returning(|_| {
            Err(ZkProverError::Verification {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                source: "invalid PLONK proof".into(),
            })
        });

        let generator = ProofGenerator::new(
            HashMap::from([(ZkBackend::Cluster, Arc::new(prover) as Arc<dyn ZkProver>)]),
            ProofSubmitter::new(worker),
            ProofGeneratorHeartbeatConfig::new(Duration::from_secs(3600), 0),
        );

        let error = generator
            .generate_and_submit(claimed_job(created_at, 0))
            .await
            .expect_err("verification failure should fail generation");

        assert!(matches!(
            error,
            ProofGeneratorError::Generate {
                source: ZkProverError::Verification { ref backend_session_id, .. },
                ..
            } if backend_session_id == RANGE_BACKEND_SESSION_ID
        ));
    }

    #[tokio::test]
    async fn plonk_range_verification_failure_abandons_the_job() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);

        let mut worker = worker_with_running_range_session();
        worker.expect_abandon_proof().times(1).returning(move |request| {
            assert_eq!(request.session_id, "session-1");
            assert!(
                request.error_message.contains("committed l2BlockNumber"),
                "abandon error should preserve range verification cause: {}",
                request.error_message
            );
            Ok(AbandonProofResponse { job: claimed_plonk_job(created_at, 0) })
        });

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_submit_next().returning(|_, _, _, _, _| {
            Err(ZkProverError::Verification {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                source: "committed l2BlockNumber mismatch".into(),
            })
        });

        let generator = ProofGenerator::new(
            HashMap::from([(ZkBackend::Cluster, Arc::new(prover) as Arc<dyn ZkProver>)]),
            ProofSubmitter::new(worker),
            ProofGeneratorHeartbeatConfig::new(Duration::from_secs(3600), 0),
        );

        let error = generator
            .generate_and_submit(claimed_plonk_job(created_at, 0))
            .await
            .expect_err("range verification failure during submit_next should fail generation");

        assert!(matches!(
            error,
            ProofGeneratorError::Generate {
                source: ZkProverError::Verification { ref backend_session_id, .. },
                ..
            } if backend_session_id == RANGE_BACKEND_SESSION_ID
        ));
    }

    fn ok_record_response(request: RecordProofSessionRequest) -> RecordProofSessionResponse {
        RecordProofSessionResponse {
            session: BackendSession {
                backend_session_id: request.backend_session_id,
                state: request.state,
                expected_journal_digest: request.expected_journal_digest,
            },
        }
    }

    fn build_generator(prover: MockZkProver, worker: MockWorker) -> ProofGenerator<MockWorker> {
        ProofGenerator::new(
            HashMap::from([(ZkBackend::Cluster, Arc::new(prover) as Arc<dyn ZkProver>)]),
            ProofSubmitter::new(worker),
            ProofGeneratorHeartbeatConfig::new(Duration::from_secs(3600), 0),
        )
    }

    fn worker_with_sessions(
        stark: Option<BackendSession>,
        snark: Option<BackendSession>,
        expected_records: Vec<(SessionType, String, BackendSessionState, Option<B256>)>,
        abandon_job: ProofJob,
    ) -> MockWorker {
        let mut worker = MockWorker::new();
        worker.expect_clone().returning(move || {
            let stark = stark.clone();
            let snark = snark.clone();
            let mut handle_client = MockWorker::new();
            handle_client.expect_get_proof_session().returning(move |request| {
                let session = match request.session_type {
                    SessionType::Stark => stark.clone(),
                    SessionType::Snark => snark.clone(),
                };
                Ok(GetProofSessionResponse { session })
            });
            let mut seq = mockall::Sequence::new();
            for (session_type, backend_session_id, state, expected_digest) in
                expected_records.clone()
            {
                handle_client
                    .expect_record_proof_session()
                    .times(1)
                    .in_sequence(&mut seq)
                    .returning(move |request| {
                        assert_eq!(request.session_type, session_type);
                        assert_eq!(request.backend_session_id, backend_session_id);
                        assert_eq!(request.state, state);
                        assert_eq!(request.expected_journal_digest, expected_digest);
                        Ok(ok_record_response(request))
                    });
            }
            handle_client
        });
        worker
            .expect_abandon_proof()
            .times(1)
            .returning(move |_| Ok(AbandonProofResponse { job: abandon_job.clone() }));
        worker
    }

    #[tokio::test]
    async fn plonk_download_passes_range_session_id() {
        const SNARK_BACKEND_SESSION_ID: &str = "snark-session-1";
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);
        let worker = worker_with_sessions(
            Some(BackendSession {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                state: BackendSessionState::Completed,
                expected_journal_digest: None,
            }),
            Some(BackendSession {
                backend_session_id: SNARK_BACKEND_SESSION_ID.to_owned(),
                state: BackendSessionState::Running,
                expected_journal_digest: Some(B256::repeat_byte(0xcd)),
            }),
            vec![(
                SessionType::Snark,
                SNARK_BACKEND_SESSION_ID.to_owned(),
                BackendSessionState::Submitting,
                None,
            )],
            claimed_plonk_job(created_at, 0),
        );

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_download().returning(|request| {
            assert!(matches!(
                request,
                ZkDownloadRequest::SnarkPlonk {
                    backend_session_id,
                    range_backend_session_id,
                    expected_journal_digest,
                    ..
                } if backend_session_id == SNARK_BACKEND_SESSION_ID
                    && range_backend_session_id == RANGE_BACKEND_SESSION_ID
                    && *expected_journal_digest == Some(B256::repeat_byte(0xcd))
            ));
            Err(ZkProverError::Verification {
                backend_session_id: SNARK_BACKEND_SESSION_ID.to_owned(),
                source: "digest mismatch".into(),
            })
        });

        let error = build_generator(prover, worker)
            .generate_and_submit(claimed_plonk_job(created_at, 0))
            .await
            .expect_err("SNARK verification failure should fail generation");
        assert!(matches!(
            error,
            ProofGeneratorError::Generate {
                source: ZkProverError::Verification { ref backend_session_id, .. },
                ..
            } if backend_session_id == SNARK_BACKEND_SESSION_ID
        ));
    }

    #[tokio::test]
    async fn plonk_submit_next_records_and_forwards_expected_journal_digest() {
        const SNARK_BACKEND_SESSION_ID: &str = "snark-session-fresh";
        let expected_digest = B256::repeat_byte(0x42);
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);
        let worker = worker_with_sessions(
            Some(BackendSession {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                state: BackendSessionState::Completed,
                expected_journal_digest: None,
            }),
            None,
            vec![
                (
                    SessionType::Snark,
                    SNARK_BACKEND_SESSION_ID.to_owned(),
                    BackendSessionState::Running,
                    Some(expected_digest),
                ),
                (
                    SessionType::Snark,
                    SNARK_BACKEND_SESSION_ID.to_owned(),
                    BackendSessionState::Submitting,
                    None,
                ),
            ],
            claimed_plonk_job(created_at, 0),
        );

        let mut prover = MockZkProver::new();
        prover.expect_submit_next().times(1).returning(move |_, _, _, _, _| {
            Ok(SubmittedBackendSession {
                backend_session_id: SNARK_BACKEND_SESSION_ID.to_owned(),
                expected_journal_digest: Some(expected_digest),
            })
        });
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_download().times(1).returning(move |request| {
            assert!(matches!(
                request,
                ZkDownloadRequest::SnarkPlonk {
                    backend_session_id,
                    range_backend_session_id,
                    expected_journal_digest,
                    ..
                } if backend_session_id == SNARK_BACKEND_SESSION_ID
                    && range_backend_session_id == RANGE_BACKEND_SESSION_ID
                    && *expected_journal_digest == Some(expected_digest)
            ));
            Err(ZkProverError::Verification {
                backend_session_id: SNARK_BACKEND_SESSION_ID.to_owned(),
                source: "digest mismatch".into(),
            })
        });

        let error = build_generator(prover, worker)
            .generate_and_submit(claimed_plonk_job(created_at, 0))
            .await
            .expect_err("verification failure should fail generation");
        assert!(matches!(
            error,
            ProofGeneratorError::Generate { source: ZkProverError::Verification { .. }, .. }
        ));
    }

    #[tokio::test]
    async fn download_not_found_marks_session_for_resubmission_before_abandoning() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);
        let worker = worker_with_sessions(
            Some(BackendSession {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                state: BackendSessionState::Running,
                expected_journal_digest: None,
            }),
            None,
            vec![(
                SessionType::Stark,
                RANGE_BACKEND_SESSION_ID.to_owned(),
                BackendSessionState::Submitting,
                None,
            )],
            claimed_job(created_at, 0),
        );

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_download().times(1).returning(|_| {
            Err(ZkProverError::BackendSessionNotFound {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
            })
        });

        let error = build_generator(prover, worker)
            .generate_and_submit(claimed_job(created_at, 0))
            .await
            .expect_err("missing session on download should fail generation");
        assert!(matches!(
            error,
            ProofGeneratorError::Generate {
                source: ZkProverError::BackendSessionNotFound { .. },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn plonk_download_range_verification_failure_marks_snark_and_stark_for_resubmission() {
        const SNARK_BACKEND_SESSION_ID: &str = "snark-session-bad-range";
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);
        let worker = worker_with_sessions(
            Some(BackendSession {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                state: BackendSessionState::Completed,
                expected_journal_digest: None,
            }),
            Some(BackendSession {
                backend_session_id: SNARK_BACKEND_SESSION_ID.to_owned(),
                state: BackendSessionState::Running,
                expected_journal_digest: None,
            }),
            vec![
                (
                    SessionType::Snark,
                    SNARK_BACKEND_SESSION_ID.to_owned(),
                    BackendSessionState::Submitting,
                    None,
                ),
                (
                    SessionType::Stark,
                    RANGE_BACKEND_SESSION_ID.to_owned(),
                    BackendSessionState::Submitting,
                    None,
                ),
            ],
            claimed_plonk_job(created_at, 0),
        );

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_download().times(1).returning(|_| {
            Err(ZkProverError::Verification {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                source: "range journal mismatch".into(),
            })
        });

        let error = build_generator(prover, worker)
            .generate_and_submit(claimed_plonk_job(created_at, 0))
            .await
            .expect_err("range verification failure on PLONK download should fail generation");
        assert!(matches!(
            error,
            ProofGeneratorError::Generate {
                source: ZkProverError::Verification { ref backend_session_id, .. },
                ..
            } if backend_session_id == RANGE_BACKEND_SESSION_ID
        ));
    }

    #[tokio::test]
    async fn submitting_session_forwards_previous_backend_session_id_for_resubmission() {
        const REJECTED_ID: &str = "range-session-bad";
        const FRESH_ID: &str = "range-session-fresh";
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);
        let worker = worker_with_sessions(
            Some(BackendSession {
                backend_session_id: REJECTED_ID.to_owned(),
                state: BackendSessionState::Submitting,
                expected_journal_digest: None,
            }),
            None,
            vec![
                (SessionType::Stark, FRESH_ID.to_owned(), BackendSessionState::Running, None),
                (SessionType::Stark, FRESH_ID.to_owned(), BackendSessionState::Submitting, None),
            ],
            claimed_job(created_at, 0),
        );

        let mut prover = MockZkProver::new();
        prover.expect_submit().times(1).returning(|_, _, _, resubmit_after| {
            assert_eq!(resubmit_after.as_deref(), Some(REJECTED_ID));
            Ok(FRESH_ID.to_owned())
        });
        prover.expect_poll().returning(|id| {
            assert_eq!(id, FRESH_ID);
            Ok(ZkSessionState::Completed)
        });
        prover.expect_download().times(1).returning(|request| {
            assert_eq!(request.backend_session_id(), FRESH_ID);
            Err(ZkProverError::Verification {
                backend_session_id: FRESH_ID.to_owned(),
                source: "simulated verification failure".into(),
            })
        });

        let error = build_generator(prover, worker)
            .generate_and_submit(claimed_job(created_at, 0))
            .await
            .expect_err("verification failure should fail generation");
        assert!(matches!(
            error,
            ProofGeneratorError::Generate {
                source: ZkProverError::Verification { ref backend_session_id, .. },
                ..
            } if backend_session_id == FRESH_ID
        ));
    }

    #[tokio::test]
    async fn verification_failure_skips_abandon_when_resubmission_record_fails() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);
        let mut worker = MockWorker::new();
        worker.expect_clone().returning(|| {
            let mut handle_client = MockWorker::new();
            handle_client.expect_get_proof_session().returning(|request| {
                let session = match request.session_type {
                    SessionType::Stark => Some(BackendSession {
                        backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                        state: BackendSessionState::Running,
                        expected_journal_digest: None,
                    }),
                    SessionType::Snark => None,
                };
                Ok(GetProofSessionResponse { session })
            });
            handle_client.expect_record_proof_session().times(1).returning(|_| {
                Err(ProverServiceClientError::Timeout("service unavailable".to_owned()))
            });
            handle_client
        });
        worker.expect_abandon_proof().times(0);

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_download().times(1).returning(|_| {
            Err(ZkProverError::Verification {
                backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                source: "corrupt artifact".into(),
            })
        });

        let error = build_generator(prover, worker)
            .generate_and_submit(claimed_job(created_at, 0))
            .await
            .expect_err("failed resubmission recording should fail generation");
        assert!(matches!(
            error,
            ProofGeneratorError::Generate { source: ZkProverError::Session(_), .. }
        ));
    }

    #[tokio::test]
    async fn poll_failure_skips_abandon_when_resubmission_record_fails() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);
        let mut worker = MockWorker::new();
        worker.expect_clone().returning(|| {
            let mut handle_client = MockWorker::new();
            handle_client.expect_get_proof_session().returning(|request| {
                let session = match request.session_type {
                    SessionType::Stark => Some(BackendSession {
                        backend_session_id: RANGE_BACKEND_SESSION_ID.to_owned(),
                        state: BackendSessionState::Running,
                        expected_journal_digest: None,
                    }),
                    SessionType::Snark => None,
                };
                Ok(GetProofSessionResponse { session })
            });
            handle_client.expect_record_proof_session().times(1).returning(|_| {
                Err(ProverServiceClientError::Timeout("service unavailable".to_owned()))
            });
            handle_client
        });
        worker.expect_abandon_proof().times(0);

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Failed("cluster error".to_owned())));

        let error = build_generator(prover, worker)
            .generate_and_submit(claimed_job(created_at, 0))
            .await
            .expect_err("failed resubmission recording on poll failure should fail generation");
        assert!(matches!(
            error,
            ProofGeneratorError::Generate { source: ZkProverError::Session(_), .. }
        ));
    }
}
