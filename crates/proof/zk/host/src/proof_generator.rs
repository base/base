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
use tokio::{
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    ProofJobAttempt, ProofSessionHandle, ProofSubmitterRequest, ZkProofRequestKind, ZkProver,
    ZkProverError, ZkSessionState,
};

/// Minimum delay between backend session polls.
pub const MIN_PROOF_GENERATOR_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Default delay between backend session polls while waiting for a proof.
pub const DEFAULT_PROOF_GENERATOR_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Maximum time to wait for generation cleanup after heartbeat failure.
pub const DEFAULT_PROOF_GENERATOR_HEARTBEAT_FAILURE_DRAIN_TIMEOUT: Duration =
    Duration::from_secs(60);

/// How long shutdown waits to return an unfinished ZK job's claim to the prover service.
///
/// Without this bound a stalled `abandon_proof` call holds shutdown open for the client's full
/// request timeout. If it expires, the claim is released when its lease runs out.
pub const ZK_SHUTDOWN_ABANDON_TIMEOUT: Duration = Duration::from_secs(5);

/// Initial backoff delay before retrying a transient `prover.poll()` error.
pub const DEFAULT_PROOF_GENERATOR_POLL_ERROR_INITIAL_BACKOFF: Duration = Duration::from_secs(2);

/// Maximum backoff delay between consecutive transient `prover.poll()` retries.
pub const DEFAULT_PROOF_GENERATOR_POLL_ERROR_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Maximum elapsed time spent retrying consecutive transient `prover.poll()` errors.
pub const DEFAULT_PROOF_GENERATOR_POLL_ERROR_TIMEOUT: Duration = Duration::from_secs(120);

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
    shutdown: CancellationToken,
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
            shutdown: CancellationToken::new(),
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
        // A proof finished after shutdown could not be submitted, so stop generating and give
        // the claim back instead of holding it until the process is killed. Remote backend
        // sessions are intentionally left running so another worker can resume polling them.
        let generated = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Err(ProofGeneratorError::Shutdown {
                session_id: request.claim.session_id.clone(),
            }),
            generated = self.with_heartbeat_while_generating(&request, &lease, async {
                let result = self.prove_to_completion(&request).await?;
                let permit = self.tasks.acquire_submission_permit().await;
                Ok((result, permit))
            }) => generated,
        };
        let generated = generated.inspect_err(|error| match error {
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
                match &error {
                    ProofGeneratorError::Generate { source, .. }
                        if !Self::is_proof_cancelled_error(source) =>
                    {
                        self.abandon(&request, &error).await;
                    }
                    ProofGeneratorError::Shutdown { .. } => {
                        timeout(ZK_SHUTDOWN_ABANDON_TIMEOUT, self.abandon(&request, &error))
                            .await
                            .unwrap_or_else(|_| {
                                warn!(
                                    session_id = %request.claim.session_id,
                                    lock_id = %request.claim.lock_id,
                                    worker_id = %request.claim.worker_id,
                                    timeout = ?ZK_SHUTDOWN_ABANDON_TIMEOUT,
                                    "timed out abandoning zk proof job during shutdown"
                                );
                            });
                    }
                    _ => {}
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

    fn is_proof_cancelled_error(error: &ZkProverError) -> bool {
        matches!(
            error,
            ZkProverError::Session(source)
                if source
                    .downcast_ref::<ProverServiceClientError>()
                    .is_some_and(ProverServiceClientError::is_proof_cancelled)
        )
    }

    async fn abandon(&self, request: &ProofGeneratorRequest, error: &ProofGeneratorError) {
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
                "failed to abandon zk proof job"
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
                prover.submit(range_request, &request.claim.session_id, &request.job_attempt),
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
                            &request.job_attempt,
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
            Some(BackendSession {
                backend_session_id,
                state: BackendSessionState::Completed,
                ..
            }) => {
                return Ok(backend_session_id);
            }
            Some(BackendSession {
                backend_session_id,
                state: BackendSessionState::Running,
                ..
            }) => {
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
        let mut consecutive_errors: u32 = 0;
        let mut first_error_at: Option<Instant> = None;
        let mut retry_backoff = DEFAULT_PROOF_GENERATOR_POLL_ERROR_INITIAL_BACKOFF;

        loop {
            let state = match prover.poll(&backend_session_id).await {
                Ok(state) => {
                    consecutive_errors = 0;
                    first_error_at = None;
                    retry_backoff = DEFAULT_PROOF_GENERATOR_POLL_ERROR_INITIAL_BACKOFF;
                    state
                }
                Err(error @ ZkProverError::Backend(_)) => {
                    let now = Instant::now();
                    let started_at = *first_error_at.get_or_insert(now);
                    let elapsed = now.saturating_duration_since(started_at);
                    let remaining =
                        DEFAULT_PROOF_GENERATOR_POLL_ERROR_TIMEOUT.saturating_sub(elapsed);
                    if remaining.is_zero() {
                        return Err(error);
                    }
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let delay = retry_backoff.min(remaining);
                    warn!(
                        session_id = %request.claim.session_id,
                        backend_session_id = %backend_session_id,
                        ?session_type,
                        consecutive_errors,
                        retry_delay_ms = delay.as_millis(),
                        error = %error,
                        "transient backend poll error; retrying"
                    );
                    sleep(delay).await;
                    retry_backoff = retry_backoff
                        .saturating_mul(2)
                        .min(DEFAULT_PROOF_GENERATOR_POLL_ERROR_MAX_BACKOFF);
                    continue;
                }
                Err(error) => return Err(error),
            };

            match state {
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
        let heartbeat_cancel = CancellationToken::new();
        let _heartbeat_cancel_guard = heartbeat_cancel.clone().drop_guard();
        let mut heartbeat_failure = self.spawn_heartbeat_until_failure(
            request.clone(),
            lease.clone(),
            heartbeat_cancel.clone(),
        );
        tokio::pin!(generate);

        tokio::select! {
            biased;
            result = &mut heartbeat_failure => {
                let source = result
                    .unwrap_or_else(|error| {
                        warn!(error = %error, "proof heartbeat task stopped unexpectedly");
                        Some(Self::stopped_heartbeat_error())
                    })
                    .unwrap_or_else(Self::stopped_heartbeat_error);
                Err(self.handle_heartbeat_failure(request, source).await)
            }
            result = &mut generate => {
                heartbeat_cancel.cancel();
                if let Some(source) = heartbeat_failure
                    .await
                    .unwrap_or_else(|error| {
                        warn!(error = %error, "proof heartbeat task stopped unexpectedly");
                        Some(Self::stopped_heartbeat_error())
                    })
                {
                    return Err(self.handle_heartbeat_failure(request, source).await);
                }

                result.map_err(|source| ProofGeneratorError::Generate {
                    session_id: request.claim.session_id.clone(),
                    source,
                })
            }
        }
    }

    async fn handle_heartbeat_failure(
        &self,
        request: &ProofGeneratorRequest,
        source: ProverServiceClientError,
    ) -> ProofGeneratorError {
        if source.is_proof_cancelled() {
            // The requester no longer wants this proof, so spend a bounded budget stopping any
            // running backend session.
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
        }

        ProofGeneratorError::Heartbeat { session_id: request.claim.session_id.clone(), source }
    }

    fn spawn_heartbeat_until_failure(
        &self,
        request: ProofGeneratorRequest,
        lease: ClaimLease,
        cancel: CancellationToken,
    ) -> JoinHandle<Option<ProverServiceClientError>> {
        let submitter = self.submitter.clone();
        let heartbeat_config = self.heartbeat;

        let span = tracing::Span::current();
        tokio::spawn(
            async move {
                tokio::select! {
                    biased;
                    source = WorkerHeartbeat::until_failure(
                        &submitter,
                        &request.claim,
                        heartbeat_config,
                        &lease,
                    ) => Some(source),
                    () = cancel.cancelled() => None,
                }
            }
            .instrument(span),
        )
    }

    fn stopped_heartbeat_error() -> ProverServiceClientError {
        ProverServiceClientError::MissingResult(
            "proof generator heartbeat task stopped unexpectedly".to_owned(),
        )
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
        self.shutdown.cancel();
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
    /// The worker shut down before the proof was generated.
    #[error("worker shut down while generating proof for job {session_id}")]
    Shutdown {
        /// Proof session identifier.
        session_id: String,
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
        collections::VecDeque,
        io,
        num::NonZeroU64,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Instant as StdInstant,
    };

    use alloy_primitives::{Address, Bytes};
    use base_prover_service_protocol::{
        AbandonProofResponse, GetNextProofRequest, GetNextProofResponse, GetProofSessionRequest,
        GetProofSessionResponse, HeartbeatRequest, HeartbeatResponse, ProofJobStatus, ProofRequest,
        ProofRequestKind, RecordProofSessionRequest, RecordProofSessionResponse,
        SnarkPlonkProofRequest, WorkerSubmitProofResponse, ZkProofRequest, ZkProofResult, ZkVm,
    };
    use tokio::sync::{Notify, watch};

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

    const TEST_SESSION_ID: &str = "session-1";
    const TEST_LOCK_ID: &str = "lock-1";
    const TEST_WORKER_ID: &str = "worker-1";
    const TEST_BACKEND_SESSION_ID: &str = "backend-session-1";

    #[derive(Clone, Copy, Debug)]
    enum HeartbeatReply {
        Renew,
        Rejected,
        ProofCancelled,
    }

    #[derive(Debug)]
    struct WorkerState {
        heartbeats: Vec<HeartbeatRequest>,
        heartbeat_reply: HeartbeatReply,
        abandons: Vec<AbandonProofRequest>,
        hang_abandons: bool,
        sessions: Vec<(SessionType, BackendSession)>,
        record_error: Option<ProverServiceClientError>,
        submission_count: usize,
    }

    /// Hand-rolled fake because tests coordinate in-flight heartbeats, abandons, and session
    /// reads/writes over shared state with async `watch` notifications.
    #[derive(Clone, Debug)]
    struct FakeWorkerClient {
        state: Arc<watch::Sender<WorkerState>>,
        job: Arc<ProofJob>,
    }

    impl FakeWorkerClient {
        fn new(job: ProofJob) -> Self {
            let state = WorkerState {
                heartbeats: Vec::new(),
                heartbeat_reply: HeartbeatReply::Renew,
                abandons: Vec::new(),
                hang_abandons: false,
                sessions: Vec::new(),
                record_error: None,
                submission_count: 0,
            };
            Self { state: Arc::new(watch::Sender::new(state)), job: Arc::new(job) }
        }

        fn with_heartbeat_reply(self, reply: HeartbeatReply) -> Self {
            self.state.send_modify(|state| state.heartbeat_reply = reply);
            self
        }

        fn with_hanging_abandons(self) -> Self {
            self.state.send_modify(|state| state.hang_abandons = true);
            self
        }

        fn with_record_error(self, error: ProverServiceClientError) -> Self {
            self.state.send_modify(|state| state.record_error = Some(error));
            self
        }

        fn heartbeats(&self) -> Vec<HeartbeatRequest> {
            self.state.borrow().heartbeats.clone()
        }

        fn abandons(&self) -> Vec<AbandonProofRequest> {
            self.state.borrow().abandons.clone()
        }

        fn submission_count(&self) -> usize {
            self.state.borrow().submission_count
        }

        async fn wait_for_heartbeats(&self, count: usize) {
            self.state
                .subscribe()
                .wait_for(|state| state.heartbeats.len() >= count)
                .await
                .expect("worker state sender held by self");
        }

        fn job_with_status(&self, status: ProofJobStatus) -> ProofJob {
            let mut job = ProofJob::clone(&self.job);
            job.status = status;
            job
        }
    }

    #[async_trait]
    impl ProverWorkerProvider for FakeWorkerClient {
        async fn get_next_proof(
            &self,
            _: GetNextProofRequest,
        ) -> Result<GetNextProofResponse, ProverServiceClientError> {
            unreachable!("proof generator tests do not claim jobs")
        }

        async fn heartbeat(
            &self,
            request: HeartbeatRequest,
        ) -> Result<HeartbeatResponse, ProverServiceClientError> {
            let mut reply = HeartbeatReply::Renew;
            self.state.send_modify(|state| {
                state.heartbeats.push(request);
                reply = state.heartbeat_reply;
            });
            match reply {
                HeartbeatReply::Renew => {
                    Ok(HeartbeatResponse { job: self.job_with_status(ProofJobStatus::Claimed) })
                }
                HeartbeatReply::Rejected => Err(ProverServiceClientError::WorkerLeaseRejected {
                    message: "mock lease rejected".into(),
                }),
                HeartbeatReply::ProofCancelled => Err(ProverServiceClientError::ProofCancelled),
            }
        }

        async fn abandon_proof(
            &self,
            request: AbandonProofRequest,
        ) -> Result<AbandonProofResponse, ProverServiceClientError> {
            let mut hang = false;
            self.state.send_modify(|state| {
                state.abandons.push(request);
                hang = state.hang_abandons;
            });
            if hang {
                return std::future::pending().await;
            }
            Ok(AbandonProofResponse { job: self.job_with_status(ProofJobStatus::Pending) })
        }

        async fn submit_proof(
            &self,
            _: WorkerSubmitProofRequest,
        ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
            self.state.send_modify(|state| state.submission_count += 1);
            Ok(WorkerSubmitProofResponse { job: self.job_with_status(ProofJobStatus::Succeeded) })
        }

        async fn get_proof_session(
            &self,
            request: GetProofSessionRequest,
        ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
            let session = self
                .state
                .borrow()
                .sessions
                .iter()
                .find(|(session_type, _)| *session_type == request.session_type)
                .map(|(_, session)| session.clone());
            Ok(GetProofSessionResponse { session })
        }

        async fn record_proof_session(
            &self,
            request: RecordProofSessionRequest,
        ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
            let mut error = None;
            let mut recorded = None;
            self.state.send_modify(|state| {
                if let Some(err) = state.record_error.take() {
                    error = Some(err);
                    return;
                }
                let session = BackendSession {
                    backend_session_id: request.backend_session_id.clone(),
                    state: request.state,
                };
                state.sessions.retain(|(session_type, _)| *session_type != request.session_type);
                state.sessions.push((request.session_type, session.clone()));
                recorded = Some(session);
            });
            if let Some(err) = error {
                return Err(err);
            }
            Ok(RecordProofSessionResponse { session: recorded.expect("session recorded") })
        }
    }

    enum SubmitBehavior {
        Return(Result<String, ZkProverError>),
        Hang,
    }

    enum PollBehavior {
        Return(Result<ZkSessionState, ZkProverError>),
        Hang,
    }

    struct FakeProverState {
        submit: SubmitBehavior,
        polls: VecDeque<PollBehavior>,
        default_poll: fn() -> PollBehavior,
        poll_times: Vec<Instant>,
        cancelled_sessions: Vec<String>,
    }

    /// Hand-rolled fake because tests coordinate in-flight `submit`/`poll` gates via `Notify` and
    /// record timestamps and cancellations across multiple `ZkProver` methods.
    struct FakeZkProver {
        state: Mutex<FakeProverState>,
        submit_started: Notify,
        poll_started: Notify,
    }

    impl std::fmt::Debug for FakeZkProver {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FakeZkProver").finish_non_exhaustive()
        }
    }

    impl FakeZkProver {
        fn new() -> Self {
            Self {
                state: Mutex::new(FakeProverState {
                    submit: SubmitBehavior::Return(Ok(TEST_BACKEND_SESSION_ID.to_owned())),
                    polls: VecDeque::new(),
                    default_poll: || PollBehavior::Return(Ok(ZkSessionState::Completed)),
                    poll_times: Vec::new(),
                    cancelled_sessions: Vec::new(),
                }),
                submit_started: Notify::new(),
                poll_started: Notify::new(),
            }
        }

        fn with_submit(self, submit: SubmitBehavior) -> Self {
            self.state.lock().unwrap().submit = submit;
            self
        }

        fn with_polls(self, polls: impl IntoIterator<Item = PollBehavior>) -> Self {
            self.state.lock().unwrap().polls.extend(polls);
            self
        }

        fn with_default_poll(self, default_poll: fn() -> PollBehavior) -> Self {
            self.state.lock().unwrap().default_poll = default_poll;
            self
        }

        fn poll_times(&self) -> Vec<Instant> {
            self.state.lock().unwrap().poll_times.clone()
        }

        fn cancelled_sessions(&self) -> Vec<String> {
            self.state.lock().unwrap().cancelled_sessions.clone()
        }
    }

    #[async_trait]
    impl ZkProver for FakeZkProver {
        async fn submit(
            &self,
            _: &ZkProofRequest,
            _: &str,
            _: &ProofJobAttempt,
        ) -> Result<String, ZkProverError> {
            self.submit_started.notify_one();
            let behavior = {
                let mut state = self.state.lock().unwrap();
                std::mem::replace(
                    &mut state.submit,
                    SubmitBehavior::Return(Ok(TEST_BACKEND_SESSION_ID.to_owned())),
                )
            };
            match behavior {
                SubmitBehavior::Return(result) => result,
                SubmitBehavior::Hang => std::future::pending().await,
            }
        }

        async fn poll(&self, _: &str) -> Result<ZkSessionState, ZkProverError> {
            self.poll_started.notify_one();
            let behavior = {
                let mut state = self.state.lock().unwrap();
                state.poll_times.push(Instant::now());
                state.polls.pop_front().unwrap_or_else(|| (state.default_poll)())
            };
            match behavior {
                PollBehavior::Return(result) => result,
                PollBehavior::Hang => std::future::pending().await,
            }
        }

        async fn cancel(&self, backend_session_id: &str) -> Result<(), ZkProverError> {
            self.state.lock().unwrap().cancelled_sessions.push(backend_session_id.to_owned());
            Ok(())
        }

        async fn download(&self, _: SessionType, _: &str) -> Result<ProofResult, ZkProverError> {
            Ok(ProofResult::Compressed(ZkProofResult {
                zk_vm: ZkVm::Sp1,
                proof: Bytes::from_static(&[1, 2, 3]),
                execution_stats: None,
            }))
        }
    }

    fn backend_err(message: &str) -> ZkProverError {
        ZkProverError::Backend(Box::new(io::Error::other(message)))
    }

    fn claimed_compressed_job() -> ProofJob {
        let now = Utc::now();
        ProofJob {
            session_id: TEST_SESSION_ID.to_owned(),
            status: ProofJobStatus::Claimed,
            request: ProofRequest {
                session_id: TEST_SESSION_ID.to_owned(),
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
            lock_id: Some(TEST_LOCK_ID.to_owned()),
            worker_id: Some(TEST_WORKER_ID.to_owned()),
            lock_expires_at: None,
            created_at: now,
            updated_at: now,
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
        prover.expect_download().returning(|_, _| {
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
        prover.expect_submit_next().returning(|_, _, _, _| {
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
    async fn generic_backend_error_on_download_abandons_the_job() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);

        let mut worker = worker_with_running_range_session();
        worker.expect_abandon_proof().times(1).returning(move |request| {
            assert_eq!(request.session_id, "session-1");
            Ok(AbandonProofResponse { job: claimed_job(created_at, 0) })
        });

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover
            .expect_download()
            .returning(|_, _| Err(ZkProverError::Backend("transient cluster lookup error".into())));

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
    async fn generic_backend_error_on_plonk_submit_next_abandons_the_job() {
        let created_at = DateTime::from_timestamp_nanos(1_700_000_000_123_456_000);

        let mut worker = worker_with_running_range_session();
        worker.expect_abandon_proof().times(1).returning(move |request| {
            assert_eq!(request.session_id, "session-1");
            Ok(AbandonProofResponse { job: claimed_plonk_job(created_at, 0) })
        });

        let mut prover = MockZkProver::new();
        prover.expect_poll().returning(|_| Ok(ZkSessionState::Completed));
        prover.expect_submit_next().returning(|_, _, _, _| {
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

    fn claimed_request() -> ProofGeneratorRequest {
        ProofGeneratorRequest::try_from(claimed_compressed_job())
            .expect("claimed compressed job should build generator request")
    }

    fn generator(
        client: FakeWorkerClient,
        prover: Arc<FakeZkProver>,
        heartbeat_interval: Duration,
    ) -> ProofGenerator<FakeWorkerClient> {
        let mut provers: HashMap<ZkBackend, Arc<dyn ZkProver>> = HashMap::new();
        provers.insert(ZkBackend::Cluster, prover);
        let heartbeat = ProofGeneratorHeartbeatConfig::new(heartbeat_interval, 0);
        ProofGenerator::new(provers, ProofSubmitter::new(client), heartbeat)
    }

    #[tokio::test]
    async fn shutdown_abandons_claim_during_submit_without_cancelling_backend() {
        let client = FakeWorkerClient::new(claimed_compressed_job());
        let prover = Arc::new(FakeZkProver::new().with_submit(SubmitBehavior::Hang));
        let proof_gen =
            Arc::new(generator(client.clone(), Arc::clone(&prover), Duration::from_secs(60)));

        let run = {
            let proof_gen = Arc::clone(&proof_gen);
            tokio::spawn(
                async move { proof_gen.generate_and_submit(claimed_compressed_job()).await },
            )
        };
        prover.submit_started.notified().await;
        proof_gen.shutdown();

        let err = run.await.unwrap().unwrap_err();
        assert!(matches!(err, ProofGeneratorError::Shutdown { .. }));
        let abandons = client.abandons();
        assert_eq!(abandons.len(), 1);
        assert_eq!(abandons[0].session_id, TEST_SESSION_ID);
        assert_eq!(abandons[0].lock_id, TEST_LOCK_ID);
        assert_eq!(abandons[0].worker_id, TEST_WORKER_ID);
        assert!(prover.cancelled_sessions().is_empty());
    }

    #[tokio::test]
    async fn shutdown_abandons_claim_during_poll_without_cancelling_backend() {
        let client = FakeWorkerClient::new(claimed_compressed_job());
        let prover = Arc::new(FakeZkProver::new().with_polls([PollBehavior::Hang]));
        let proof_gen =
            Arc::new(generator(client.clone(), Arc::clone(&prover), Duration::from_secs(60)));

        let run = {
            let proof_gen = Arc::clone(&proof_gen);
            tokio::spawn(
                async move { proof_gen.generate_and_submit(claimed_compressed_job()).await },
            )
        };
        prover.poll_started.notified().await;
        proof_gen.shutdown();

        let err = run.await.unwrap().unwrap_err();
        assert!(matches!(err, ProofGeneratorError::Shutdown { .. }));
        assert_eq!(client.abandons().len(), 1);
        assert!(
            prover.cancelled_sessions().is_empty(),
            "shutdown must leave remote backend sessions running for peer workers to resume"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_abandon_times_out_after_five_seconds() {
        let client = FakeWorkerClient::new(claimed_compressed_job()).with_hanging_abandons();
        let prover = Arc::new(FakeZkProver::new().with_polls([PollBehavior::Hang]));
        let proof_gen =
            Arc::new(generator(client.clone(), Arc::clone(&prover), Duration::from_secs(60)));

        let start = Instant::now();
        let run = {
            let proof_gen = Arc::clone(&proof_gen);
            tokio::spawn(
                async move { proof_gen.generate_and_submit(claimed_compressed_job()).await },
            )
        };
        prover.poll_started.notified().await;
        proof_gen.shutdown();

        let err = run.await.unwrap().unwrap_err();
        assert!(matches!(err, ProofGeneratorError::Shutdown { .. }));
        assert_eq!(start.elapsed(), ZK_SHUTDOWN_ABANDON_TIMEOUT);
        assert_eq!(client.abandons().len(), 1);
        assert!(prover.cancelled_sessions().is_empty());
    }

    #[tokio::test]
    async fn heartbeat_stays_alive_while_blocking_work_runs() {
        let client = FakeWorkerClient::new(claimed_compressed_job());
        let prover = Arc::new(FakeZkProver::new());
        let proof_gen = generator(client.clone(), prover, Duration::from_millis(5));
        let request = claimed_request();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let generate = async {
            let blocking = tokio::task::spawn_blocking(move || {
                done_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("heartbeat should fire while blocking witness work runs");
            });
            client.wait_for_heartbeats(1).await;
            done_tx.send(()).unwrap();
            blocking.await.unwrap();
            Ok::<(), ZkProverError>(())
        };

        proof_gen
            .with_heartbeat_while_generating(&request, &ClaimLease::default(), generate)
            .await
            .expect("generation should succeed while heartbeats run alongside blocking work");

        assert!(!client.heartbeats().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_failure_wins_after_generation_poll_blocks_runtime_thread() {
        let client = FakeWorkerClient::new(claimed_compressed_job())
            .with_heartbeat_reply(HeartbeatReply::Rejected);
        let prover = Arc::new(FakeZkProver::new());
        let proof_gen = generator(client.clone(), prover, Duration::from_millis(5));
        let request = claimed_request();

        let err = proof_gen
            .with_heartbeat_while_generating(&request, &ClaimLease::default(), async {
                let start = StdInstant::now();
                while client.heartbeats().is_empty() {
                    assert!(start.elapsed() < Duration::from_secs(2), "heartbeat starved");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok::<(), ZkProverError>(())
            })
            .await
            .unwrap_err();

        assert!(matches!(err, ProofGeneratorError::Heartbeat { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_failure_cancels_hung_generation_immediately() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let heartbeat_interval = Duration::from_secs(5);
        let client = FakeWorkerClient::new(claimed_compressed_job())
            .with_heartbeat_reply(HeartbeatReply::Rejected);
        let prover = Arc::new(FakeZkProver::new());
        let proof_gen = generator(client.clone(), prover, heartbeat_interval);
        let request = claimed_request();
        let dropped = Arc::new(AtomicBool::new(false));
        let drop_flag = DropFlag(Arc::clone(&dropped));

        let start = Instant::now();
        let err = proof_gen
            .with_heartbeat_while_generating(&request, &ClaimLease::default(), async move {
                let _guard = drop_flag;
                std::future::pending::<Result<(), ZkProverError>>().await
            })
            .await
            .unwrap_err();

        assert!(matches!(err, ProofGeneratorError::Heartbeat { .. }));
        assert_eq!(start.elapsed(), heartbeat_interval);
        assert!(
            dropped.load(Ordering::SeqCst),
            "hung generation future must be dropped immediately on heartbeat failure"
        );
        assert!(client.abandons().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_proof_cancelled_cancels_backend_session_without_abandoning() {
        let client = FakeWorkerClient::new(claimed_compressed_job())
            .with_heartbeat_reply(HeartbeatReply::ProofCancelled);
        let prover = Arc::new(FakeZkProver::new().with_polls([PollBehavior::Hang]));
        let proof_gen = generator(client.clone(), Arc::clone(&prover), Duration::from_secs(5));

        let err = proof_gen.generate_and_submit(claimed_compressed_job()).await.unwrap_err();
        assert!(matches!(
            err,
            ProofGeneratorError::Heartbeat { source: ProverServiceClientError::ProofCancelled, .. }
        ));
        assert_eq!(prover.cancelled_sessions(), vec![TEST_BACKEND_SESSION_ID.to_owned()]);
        assert!(client.abandons().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn poll_transient_errors_retry_with_backoff_and_recover() {
        let client = FakeWorkerClient::new(claimed_compressed_job());
        let prover = Arc::new(FakeZkProver::new().with_polls([
            PollBehavior::Return(Err(backend_err("transient 1"))),
            PollBehavior::Return(Err(backend_err("transient 2"))),
            PollBehavior::Return(Ok(ZkSessionState::Running)),
            PollBehavior::Return(Err(backend_err("transient after running"))),
            PollBehavior::Return(Ok(ZkSessionState::Completed)),
        ]));
        let poll_interval = Duration::from_secs(5);
        let proof_gen = generator(client.clone(), Arc::clone(&prover), Duration::from_secs(60))
            .with_poll_interval(poll_interval);

        proof_gen.generate_and_submit(claimed_compressed_job()).await.unwrap();
        proof_gen.join_shutdown().await;

        let times = prover.poll_times();
        assert_eq!(times.len(), 5);
        assert_eq!(times[1] - times[0], DEFAULT_PROOF_GENERATOR_POLL_ERROR_INITIAL_BACKOFF);
        assert_eq!(times[2] - times[1], DEFAULT_PROOF_GENERATOR_POLL_ERROR_INITIAL_BACKOFF * 2);
        assert_eq!(times[3] - times[2], poll_interval);
        // Backoff reset after the Running poll.
        assert_eq!(times[4] - times[3], DEFAULT_PROOF_GENERATOR_POLL_ERROR_INITIAL_BACKOFF);
        assert!(client.abandons().is_empty());
        assert_eq!(client.submission_count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn poll_transient_errors_exhaust_budget_and_abandon_claim() {
        let client = FakeWorkerClient::new(claimed_compressed_job());
        let prover = Arc::new(
            FakeZkProver::new()
                .with_default_poll(|| PollBehavior::Return(Err(backend_err("cluster down")))),
        );
        let proof_gen = generator(client.clone(), Arc::clone(&prover), Duration::from_secs(60));

        let start = Instant::now();
        let err = proof_gen.generate_and_submit(claimed_compressed_job()).await.unwrap_err();

        assert!(matches!(
            err,
            ProofGeneratorError::Generate { source: ZkProverError::Backend(_), .. }
        ));
        assert_eq!(start.elapsed(), DEFAULT_PROOF_GENERATOR_POLL_ERROR_TIMEOUT);
        assert!(prover.poll_times().len() > 1);
        assert_eq!(client.abandons().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn poll_non_transient_error_fails_immediately_and_abandons_claim() {
        let client = FakeWorkerClient::new(claimed_compressed_job());
        let prover = Arc::new(
            FakeZkProver::new()
                .with_polls([PollBehavior::Return(Err(ZkProverError::Unimplemented))]),
        );
        let proof_gen = generator(client.clone(), Arc::clone(&prover), Duration::from_secs(60));

        let start = Instant::now();
        let err = proof_gen.generate_and_submit(claimed_compressed_job()).await.unwrap_err();

        assert!(matches!(
            err,
            ProofGeneratorError::Generate { source: ZkProverError::Unimplemented, .. }
        ));
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(prover.poll_times().len(), 1);
        assert_eq!(client.abandons().len(), 1);
    }

    #[tokio::test]
    async fn backend_submit_error_abandons_claim() {
        let client = FakeWorkerClient::new(claimed_compressed_job());
        let prover = Arc::new(
            FakeZkProver::new()
                .with_submit(SubmitBehavior::Return(Err(backend_err("witness failed")))),
        );
        let proof_gen = generator(client.clone(), prover, Duration::from_secs(60));

        let err = proof_gen.generate_and_submit(claimed_compressed_job()).await.unwrap_err();
        assert!(matches!(
            err,
            ProofGeneratorError::Generate { source: ZkProverError::Backend(_), .. }
        ));
        assert_eq!(client.abandons().len(), 1);
    }

    #[tokio::test]
    async fn session_record_error_abandons_claim_unless_proof_cancelled() {
        let client = FakeWorkerClient::new(claimed_compressed_job())
            .with_record_error(ProverServiceClientError::Timeout("db timeout".into()));
        let prover = Arc::new(FakeZkProver::new());
        let proof_gen = generator(client.clone(), Arc::clone(&prover), Duration::from_secs(60));

        let err = proof_gen.generate_and_submit(claimed_compressed_job()).await.unwrap_err();
        assert!(matches!(
            err,
            ProofGeneratorError::Generate { source: ZkProverError::Session(_), .. }
        ));
        assert_eq!(client.abandons().len(), 1);
        assert!(prover.cancelled_sessions().is_empty());

        let cancelled_client = FakeWorkerClient::new(claimed_compressed_job())
            .with_record_error(ProverServiceClientError::ProofCancelled);
        let cancelled_prover = Arc::new(FakeZkProver::new());
        let cancelled_gen = generator(
            cancelled_client.clone(),
            Arc::clone(&cancelled_prover),
            Duration::from_secs(60),
        );

        let err = cancelled_gen.generate_and_submit(claimed_compressed_job()).await.unwrap_err();
        assert!(matches!(
            err,
            ProofGeneratorError::Generate { source: ZkProverError::Session(_), .. }
        ));
        assert!(cancelled_client.abandons().is_empty());
        assert_eq!(cancelled_prover.cancelled_sessions(), vec![TEST_BACKEND_SESSION_ID.to_owned()]);
    }

    #[tokio::test]
    async fn unsupported_backend_error_abandons_claim() {
        let client = FakeWorkerClient::new(claimed_compressed_job());
        let proof_gen = ProofGenerator::new(
            HashMap::new(),
            ProofSubmitter::new(client.clone()),
            ProofGeneratorHeartbeatConfig::default(),
        );

        let err = proof_gen.generate_and_submit(claimed_compressed_job()).await.unwrap_err();
        assert!(matches!(
            err,
            ProofGeneratorError::Generate { source: ZkProverError::UnsupportedBackend { .. }, .. }
        ));
        assert_eq!(client.abandons().len(), 1);
    }
}
