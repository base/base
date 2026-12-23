//! Proof generation orchestration for claimed ZK worker jobs.

use std::{
    collections::HashMap,
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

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
    ProofSessionHandle, ProofSubmitterRequest, ZkHostMetrics, ZkProofRequestKind, ZkProver,
    ZkProverError, ZkSessionState,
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
        let result = self
            .submitter
            .client()
            .abandon_proof(AbandonProofRequest {
                session_id: request.claim.session_id.clone(),
                lock_id: request.claim.lock_id.clone(),
                worker_id: request.claim.worker_id.clone(),
                error_message: error.to_string(),
            })
            .await;
        ZkHostMetrics::record_abandoned_claim(request.request.zk_backend(), result.is_ok());
        if let Err(abandon_error) = result {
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
                let result = prover.download(SessionType::Snark, &snark_session_id).await;
                ZkHostMetrics::record_backend_download(
                    SessionType::Snark,
                    request.request.zk_backend(),
                    result.is_ok(),
                );
                result
            }
            ZkProofRequestKind::Compressed(_) => {
                let result = prover.download(SessionType::Stark, &range_session_id).await;
                ZkHostMetrics::record_backend_download(
                    SessionType::Stark,
                    request.request.zk_backend(),
                    result.is_ok(),
                );
                result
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
        let backend = request.request.zk_backend();
        let stage_started = Instant::now();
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
                let submit_result = submit.await;
                ZkHostMetrics::record_backend_submit(session_type, backend, submit_result.is_ok());
                let backend_session_id = submit_result?;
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
        let result = self
            .poll_to_completion(request, handle, session_type, prover, backend_session_id)
            .instrument(span)
            .await;
        ZkHostMetrics::record_stage_duration(session_type, backend, stage_started.elapsed());
        result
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
        let backend = request.request.zk_backend();
        loop {
            match prover.poll(&backend_session_id).await {
                Ok(ZkSessionState::Running) => {
                    ZkHostMetrics::record_stage_poll(
                        session_type,
                        backend,
                        ZkHostMetrics::POLL_OUTCOME_RUNNING,
                    );
                    debug!(
                        session_id = %request.claim.session_id,
                        backend_session_id = %backend_session_id,
                        ?session_type,
                        "backend session still running"
                    );
                    sleep(self.normalized_poll_interval()).await;
                }
                Ok(ZkSessionState::Completed) => {
                    ZkHostMetrics::record_stage_poll(
                        session_type,
                        backend,
                        ZkHostMetrics::POLL_OUTCOME_COMPLETED,
                    );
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
                Ok(ZkSessionState::Failed(reason)) => {
                    ZkHostMetrics::record_stage_poll(
                        session_type,
                        backend,
                        ZkHostMetrics::POLL_OUTCOME_FAILED,
                    );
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
                Ok(ZkSessionState::NotFound) => {
                    ZkHostMetrics::record_stage_poll(
                        session_type,
                        backend,
                        ZkHostMetrics::POLL_OUTCOME_NOT_FOUND,
                    );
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
                Err(error) => {
                    ZkHostMetrics::record_stage_poll(
                        session_type,
                        backend,
                        ZkHostMetrics::POLL_OUTCOME_ERROR,
                    );
                    ZkHostMetrics::record_poll_error(session_type, backend);
                    return Err(error);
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
        // Worker upsert rejects terminal states; poll branches log the failure
        // detail, then Submitting makes the next claim replace this session.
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
            Ok(()) => {
                ZkHostMetrics::record_backend_cancellation(
                    session_type,
                    request.request.zk_backend(),
                    true,
                );
                info!(
                    session_id = %request.claim.session_id,
                    backend_session_id = %backend_session_id,
                    ?session_type,
                    "requested backend proof cancellation"
                );
            }
            Err(error) => {
                ZkHostMetrics::record_backend_cancellation(
                    session_type,
                    request.request.zk_backend(),
                    false,
                );
                warn!(
                    session_id = %request.claim.session_id,
                    backend_session_id = %backend_session_id,
                    ?session_type,
                    error = %error,
                    "failed to cancel backend proof session"
                );
            }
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
                        ZkHostMetrics::record_backend_cancellation_timeout(
                            request.request.zk_backend(),
                        );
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

#[cfg(all(test, feature = "metrics"))]
mod tests {
    use std::{
        collections::{HashMap, VecDeque},
        num::NonZeroU64,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use async_trait::async_trait;
    use base_proof_worker::ProofSubmitter;
    use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
    use base_prover_service_protocol::{
        AbandonProofRequest, AbandonProofResponse, BackendSession, GetNextProofRequest,
        GetNextProofResponse, GetProofSessionRequest, GetProofSessionResponse, HeartbeatRequest,
        HeartbeatResponse, ProofJob, ProofJobStatus, ProofRequest, ProofRequestKind, ProofResult,
        RecordProofSessionRequest, RecordProofSessionResponse, SessionType,
        WorkerSubmitProofRequest, WorkerSubmitProofResponse, ZkBackend, ZkProofRequest,
        ZkProofResult, ZkVm,
    };
    use chrono::Utc;
    use metrics_util::{
        CompositeKey, MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::{ProofGenerator, ProofGeneratorHeartbeatConfig};
    use crate::{ZkProver, ZkProverError, ZkSessionState};

    #[derive(Clone, Debug, Default)]
    struct MockWorkerClient {
        session: Arc<Mutex<Option<BackendSession>>>,
        fail_heartbeat_cancelled: bool,
    }

    #[async_trait]
    impl ProverWorkerProvider for MockWorkerClient {
        async fn get_next_proof(
            &self,
            _: GetNextProofRequest,
        ) -> Result<GetNextProofResponse, ProverServiceClientError> {
            Ok(GetNextProofResponse { job: None })
        }

        async fn submit_proof(
            &self,
            _: WorkerSubmitProofRequest,
        ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
            Ok(WorkerSubmitProofResponse { job: compressed_job(ZkBackend::Cluster) })
        }

        async fn heartbeat(
            &self,
            _: HeartbeatRequest,
        ) -> Result<HeartbeatResponse, ProverServiceClientError> {
            if self.fail_heartbeat_cancelled {
                return Err(ProverServiceClientError::ProofCancelled);
            }
            Ok(HeartbeatResponse { job: compressed_job(ZkBackend::Cluster) })
        }

        async fn abandon_proof(
            &self,
            _: AbandonProofRequest,
        ) -> Result<AbandonProofResponse, ProverServiceClientError> {
            Ok(AbandonProofResponse { job: compressed_job(ZkBackend::Cluster) })
        }

        async fn get_proof_session(
            &self,
            _: GetProofSessionRequest,
        ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
            Ok(GetProofSessionResponse { session: self.session.lock().unwrap().clone() })
        }

        async fn record_proof_session(
            &self,
            req: RecordProofSessionRequest,
        ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
            let session =
                BackendSession { backend_session_id: req.backend_session_id, state: req.state };
            *self.session.lock().unwrap() = Some(session.clone());
            Ok(RecordProofSessionResponse { session })
        }
    }

    #[derive(Debug)]
    struct ScriptedProver {
        polls: Mutex<VecDeque<Result<ZkSessionState, ZkProverError>>>,
        download_ok: bool,
    }

    #[async_trait]
    impl ZkProver for ScriptedProver {
        async fn submit(&self, _: &ZkProofRequest, _: &str) -> Result<String, ZkProverError> {
            Ok("backend-session-1".to_owned())
        }

        async fn poll(&self, _: &str) -> Result<ZkSessionState, ZkProverError> {
            self.polls.lock().unwrap().pop_front().unwrap_or(Ok(ZkSessionState::Completed))
        }

        async fn cancel(&self, _: &str) -> Result<(), ZkProverError> {
            Ok(())
        }

        async fn download(&self, _: SessionType, _: &str) -> Result<ProofResult, ZkProverError> {
            if self.download_ok {
                Ok(ProofResult::Compressed(ZkProofResult {
                    zk_vm: ZkVm::Sp1,
                    proof: alloy_primitives::Bytes::from_static(b"ok"),
                    execution_stats: None,
                }))
            } else {
                Err(ZkProverError::Backend(std::io::Error::other("download failed").into()))
            }
        }
    }

    fn compressed_job(backend: ZkBackend) -> ProofJob {
        let now = Utc::now();
        ProofJob {
            session_id: "session-1".to_owned(),
            status: ProofJobStatus::Claimed,
            request: ProofRequest {
                session_id: "session-1".to_owned(),
                request: ProofRequestKind::Compressed(ZkProofRequest {
                    start_block_number: 1,
                    number_of_blocks_to_prove: 1,
                    sequence_window: None,
                    l1_head: None,
                    schedule_l2_block_number: None,
                    intermediate_block_interval: NonZeroU64::new(1).unwrap(),
                    zk_vm: ZkVm::Sp1,
                    zk_backend: backend,
                }),
            },
            attempt: 1,
            lock_id: Some("lock-1".to_owned()),
            worker_id: Some("worker-1".to_owned()),
            lock_expires_at: Some(now + chrono::Duration::seconds(60)),
            created_at: now,
            updated_at: now,
            completed_at: None,
            error_message: None,
        }
    }

    type SnapshotEntry =
        (CompositeKey, Option<metrics::Unit>, Option<metrics::SharedString>, DebugValue);

    fn counter_value(
        snapshot: &[SnapshotEntry],
        name: &str,
        labels: &[(&str, &str)],
    ) -> Option<u64> {
        snapshot.iter().find_map(|(ck, _, _, value)| {
            if ck.kind() != MetricKind::Counter || ck.key().name() != name {
                return None;
            }
            if !labels.iter().all(|(k, v)| {
                ck.key().labels().any(|label| label.key() == *k && label.value() == *v)
            }) {
                return None;
            }
            match value {
                DebugValue::Counter(v) => Some(*v),
                _ => None,
            }
        })
    }

    fn has_histogram(snapshot: &[SnapshotEntry], name: &str, labels: &[(&str, &str)]) -> bool {
        snapshot.iter().any(|(ck, _, _, value)| {
            ck.kind() == MetricKind::Histogram
                && ck.key().name() == name
                && labels.iter().all(|(k, v)| {
                    ck.key().labels().any(|label| label.key() == *k && label.value() == *v)
                })
                && matches!(value, DebugValue::Histogram(samples) if !samples.is_empty())
        })
    }

    #[test]
    fn generate_and_submit_records_stage_submit_poll_and_download_metrics() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let client = MockWorkerClient::default();
                let prover = Arc::new(ScriptedProver {
                    polls: Mutex::new(VecDeque::from([
                        Ok(ZkSessionState::Running),
                        Ok(ZkSessionState::Completed),
                    ])),
                    download_ok: true,
                });
                let provers = HashMap::from([(ZkBackend::Cluster, prover as Arc<dyn ZkProver>)]);
                let generator = ProofGenerator::new(
                    provers,
                    ProofSubmitter::new(client),
                    ProofGeneratorHeartbeatConfig::default(),
                )
                .with_poll_interval(Duration::from_millis(1));

                generator.generate_and_submit(compressed_job(ZkBackend::Cluster)).await.unwrap();
            });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert!(has_histogram(
            &snapshot,
            "base_zk_host.stage_duration_seconds",
            &[("stage", "stark"), ("backend", "cluster")],
        ));
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.backend_submit_total",
                &[("stage", "stark"), ("backend", "cluster"), ("outcome", "succeeded")],
            ),
            Some(1),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.stage_polls_total",
                &[("stage", "stark"), ("backend", "cluster"), ("outcome", "running")],
            ),
            Some(1),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.stage_polls_total",
                &[("stage", "stark"), ("backend", "cluster"), ("outcome", "completed")],
            ),
            Some(1),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.backend_download_total",
                &[("stage", "stark"), ("backend", "cluster"), ("outcome", "succeeded")],
            ),
            Some(1),
        );
    }

    #[test]
    fn poll_error_and_abandoned_claim_metrics_are_recorded() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                // 1. Transient poll error increments poll_errors_total and stage_polls_total(error).
                let prover = Arc::new(ScriptedProver {
                    polls: Mutex::new(VecDeque::from([Err(ZkProverError::Backend(
                        std::io::Error::other("transient rpc blip").into(),
                    ))])),
                    download_ok: true,
                });
                let generator = ProofGenerator::new(
                    HashMap::from([(ZkBackend::Network, prover as Arc<dyn ZkProver>)]),
                    ProofSubmitter::new(MockWorkerClient::default()),
                    ProofGeneratorHeartbeatConfig::default(),
                )
                .with_poll_interval(Duration::from_millis(1));
                assert!(
                    generator
                        .generate_and_submit(compressed_job(ZkBackend::Network))
                        .await
                        .is_err()
                );

                // 2. Terminal backend failure increments abandoned_claims_total.
                let failing_prover = Arc::new(ScriptedProver {
                    polls: Mutex::new(VecDeque::from([Ok(ZkSessionState::Failed(
                        "proof failed".to_owned(),
                    ))])),
                    download_ok: false,
                });
                let generator = ProofGenerator::new(
                    HashMap::from([(ZkBackend::Cluster, failing_prover as Arc<dyn ZkProver>)]),
                    ProofSubmitter::new(MockWorkerClient::default()),
                    ProofGeneratorHeartbeatConfig::default(),
                )
                .with_poll_interval(Duration::from_millis(1));
                assert!(
                    generator
                        .generate_and_submit(compressed_job(ZkBackend::Cluster))
                        .await
                        .is_err()
                );
            });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.poll_errors_total",
                &[("stage", "stark"), ("backend", "network")],
            ),
            Some(1),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.stage_polls_total",
                &[("stage", "stark"), ("backend", "network"), ("outcome", "error")],
            ),
            Some(1),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.abandoned_claims_total",
                &[("backend", "cluster"), ("outcome", "succeeded")],
            ),
            Some(1),
        );
    }

    #[test]
    fn cancellation_records_backend_cancellation_metric() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let client = MockWorkerClient {
                    session: Arc::new(Mutex::new(None)),
                    fail_heartbeat_cancelled: true,
                };
                let prover = Arc::new(ScriptedProver {
                    polls: Mutex::new(VecDeque::from([
                        Ok(ZkSessionState::Running),
                        Ok(ZkSessionState::Running),
                        Ok(ZkSessionState::Running),
                    ])),
                    download_ok: true,
                });
                let generator = ProofGenerator::new(
                    HashMap::from([(ZkBackend::Cluster, prover as Arc<dyn ZkProver>)]),
                    ProofSubmitter::new(client),
                    ProofGeneratorHeartbeatConfig {
                        interval: Duration::from_millis(10),
                        ..Default::default()
                    },
                )
                .with_poll_interval(Duration::from_millis(50));

                assert!(
                    generator
                        .generate_and_submit(compressed_job(ZkBackend::Cluster))
                        .await
                        .is_err()
                );
            });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.backend_cancellations_total",
                &[("stage", "stark"), ("backend", "cluster"), ("outcome", "succeeded")],
            ),
            Some(1),
        );
    }
}
