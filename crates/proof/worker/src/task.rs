//! Worker proof submission task cancellation control.

use std::sync::Arc;

use base_prover_service_client::ProverWorkerProvider;
use base_prover_service_protocol::{
    AbandonProofRequest, WorkerSubmitProofRequest, WorkerSubmitProofResponse,
};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::{Duration, timeout},
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, info, warn};

use crate::{
    ClaimLease, ClaimedProofJobMetadata, DEFAULT_JOB_DISCOVERY_MAX_CONCURRENT_JOBS,
    DeliveryRenewalStop, ProofSubmitter, ProofSubmitterError, WorkerHeartbeat,
    WorkerHeartbeatConfig,
};

/// Default maximum number of in-flight proof submission tasks.
pub const DEFAULT_MAX_PENDING_SUBMISSIONS: usize = DEFAULT_JOB_DISCOVERY_MAX_CONCURRENT_JOBS;

/// Default grace period to wait for cancelled submissions before aborting them.
pub const DEFAULT_SUBMISSION_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// Default for how long a submission keeps renewing its claim while delivery retries.
///
/// Delivery retries transient failures without limit. If it kept renewing for as long, a proof
/// whose delivery keeps failing while heartbeats succeed would hold its claim forever. Past this
/// budget the lease is left to lapse, so another worker can take the job.
pub const DEFAULT_MAX_DELIVERY_LEASE_RENEWAL: Duration = Duration::from_secs(30 * 60);

/// A claimed job shares one lease across generation, backpressure and delivery.
#[derive(Debug)]
pub struct ProofGeneration<'a, Client> {
    /// Current owner and fencing token.
    pub claim: &'a ClaimedProofJobMetadata,
    /// Updated by generation heartbeats until the submission takes over.
    pub lease: ClaimLease,
    /// Delivery client used for this job.
    pub submitter: &'a ProofSubmitter<Client>,
    /// Delivery concurrency and shutdown control.
    pub tasks: &'a ProofTaskController,
    /// Renewal policy for delivery.
    pub heartbeat: WorkerHeartbeatConfig,
}

impl<Client: Clone + ProverWorkerProvider + 'static> ProofGeneration<'_, Client> {
    /// Run inside the backend's heartbeat loop so waiting for capacity cannot lose the lease.
    pub async fn generate<P, E>(
        &self,
        proof: impl Future<Output = Result<P, E>>,
    ) -> Result<(P, OwnedSemaphorePermit), E> {
        let proof = proof.await?;
        Ok((proof, self.tasks.acquire_submission_permit().await))
    }

    /// Only abandon failures the backend knows are safe to requeue. A failed abandon must
    /// never mask the original failure, and a submission conversion error is not requeued.
    pub async fn finish<P, E: std::fmt::Display>(
        self,
        generated: Result<(P, OwnedSemaphorePermit), E>,
        should_abandon: impl FnOnce(&E) -> bool,
        build: impl FnOnce(P) -> Result<WorkerSubmitProofRequest, E>,
    ) -> Result<(), E> {
        let claim = self.claim;
        let (proof, permit) = match generated {
            Ok(pair) => pair,
            Err(error) => {
                warn!(
                    session_id = %claim.session_id,
                    lock_id = %claim.lock_id,
                    worker_id = %claim.worker_id,
                    %error,
                    "proof generation stopped"
                );
                if should_abandon(&error) {
                    let request = AbandonProofRequest {
                        session_id: claim.session_id.clone(),
                        lock_id: claim.lock_id.clone(),
                        worker_id: claim.worker_id.clone(),
                        error_message: error.to_string(),
                    };
                    if let Err(error) = self.submitter.client().abandon_proof(request).await {
                        warn!(
                            session_id = %claim.session_id,
                            lock_id = %claim.lock_id,
                            worker_id = %claim.worker_id,
                            %error,
                            "failed to abandon proof job"
                        );
                    }
                }
                return Err(error);
            }
        };
        self.tasks
            .spawn_submission_with_permit(
                self.submitter,
                build(proof)?,
                self.heartbeat,
                self.lease,
                permit,
            )
            .await;
        info!(
            session_id = %claim.session_id,
            lock_id = %claim.lock_id,
            worker_id = %claim.worker_id,
            "proof generated; proof submitter task spawned"
        );
        Ok(())
    }
}

/// Cancellation and join control for spawned proof submission tasks.
#[derive(Debug, Clone)]
pub struct ProofTaskController {
    submission_cancel: CancellationToken,
    submissions: Arc<Mutex<JoinSet<Result<WorkerSubmitProofResponse, ProofSubmitterError>>>>,
    submission_permits: Arc<Semaphore>,
    shutdown_grace: Duration,
    max_delivery_lease_renewal: Duration,
}

impl ProofTaskController {
    /// Creates a task controller with a fresh submission cancellation token.
    pub fn new() -> Self {
        Self {
            submission_cancel: CancellationToken::new(),
            submissions: Arc::new(Mutex::new(JoinSet::new())),
            submission_permits: Arc::new(Semaphore::new(DEFAULT_MAX_PENDING_SUBMISSIONS)),
            shutdown_grace: DEFAULT_SUBMISSION_SHUTDOWN_GRACE,
            max_delivery_lease_renewal: DEFAULT_MAX_DELIVERY_LEASE_RENEWAL,
        }
    }

    /// Limits how many submission tasks may run at once.
    #[must_use]
    pub fn with_max_pending_submissions(mut self, max_pending: usize) -> Self {
        let max_pending = max_pending.max(1);
        self.submission_permits = Arc::new(Semaphore::new(max_pending));
        self
    }

    /// Limits how long a submission keeps renewing its claim while delivery retries.
    ///
    /// Once the budget runs out the lease is left to lapse, which frees the claim so another
    /// worker can take the job. It does not end the submission or release its permit: delivery
    /// keeps retrying until a `submit_proof` attempt gets a non-retryable answer from the prover
    /// service, or until submissions are cancelled. Defaults to
    /// [`DEFAULT_MAX_DELIVERY_LEASE_RENEWAL`].
    #[must_use]
    pub const fn with_max_delivery_lease_renewal(mut self, max_renewal: Duration) -> Self {
        self.max_delivery_lease_renewal = max_renewal;
        self
    }

    /// Returns the number of retained submission tasks that have not been drained.
    pub fn pending_submissions(&self) -> usize {
        self.submissions.try_lock().map(|submissions| submissions.len()).unwrap_or(0)
    }

    /// Cancels spawned submission tasks. Later spawns see an already-cancelled token.
    pub fn cancel_submissions(&self) {
        self.submission_cancel.cancel();
    }

    /// Joins retained submission tasks, aborting any still running after the grace period.
    ///
    /// Concurrent callers serialize on the submission lock: the first drain joins (or aborts)
    /// current tasks, and later callers wait then observe an empty set.
    pub async fn drain_submissions(&self) {
        let mut submissions = self.submissions.lock().await;

        if timeout(self.shutdown_grace, async {
            while let Some(result) = submissions.join_next().await {
                Self::log_submission_join_result(result);
            }
        })
        .await
        .is_err()
        {
            warn!(
                grace_ms = self.shutdown_grace.as_millis(),
                pending = submissions.len(),
                "submission drain exceeded grace period; aborting remaining tasks"
            );
            submissions.abort_all();
            while let Some(result) = submissions.join_next().await {
                Self::log_submission_join_result(result);
            }
        }
    }

    /// Cancels submission tasks and waits for them to finish (or abort after grace).
    pub async fn cancel_and_drain_submissions(&self) {
        self.cancel_submissions();
        self.drain_submissions().await;
    }

    /// Acquires a pending-submission permit.
    pub async fn acquire_submission_permit(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.submission_permits)
            .acquire_owned()
            .await
            .expect("submission permit semaphore should not be closed")
    }

    /// Spawns proof submission after acquiring a pending-submission permit.
    pub async fn spawn_submission<Client>(
        &self,
        submitter: &ProofSubmitter<Client>,
        request: WorkerSubmitProofRequest,
        heartbeat: WorkerHeartbeatConfig,
        lease: ClaimLease,
    ) where
        Client: Clone + ProverWorkerProvider + 'static,
    {
        let permit = self.acquire_submission_permit().await;
        self.spawn_submission_with_permit(submitter, request, heartbeat, lease, permit).await;
    }

    /// Spawns proof submission with an already-acquired permit.
    ///
    /// The task renews the claim with `heartbeat` until delivery returns, so a slow delivery does
    /// not let the lease expire and turn a valid proof into a stale-claim rejection. `lease`
    /// carries the latest expiry seen while generating, so the first renewal lands before that
    /// lease runs out. Heartbeats follow [`WorkerHeartbeat::renew_during_delivery`]: transient
    /// failures are retried without limit, and only a non-retryable response from the prover
    /// service, or the renewal budget set by [`Self::with_max_delivery_lease_renewal`] running
    /// out, stops them. Delivery then continues without heartbeats, and the prover service decides
    /// whether the claim is still valid when the proof arrives.
    ///
    /// The task, and with it the permit, ends only when delivery succeeds, a `submit_proof`
    /// attempt gets a non-retryable answer from the prover service, or submissions are cancelled.
    /// If every attempt fails before reaching the prover service, the permit is held until
    /// shutdown even after the claim has lapsed.
    ///
    /// Renewal also stops as soon as submissions are cancelled, even while a delivery attempt is
    /// still in flight, so shutdown never extends a lease the worker is about to give up.
    pub async fn spawn_submission_with_permit<Client>(
        &self,
        submitter: &ProofSubmitter<Client>,
        request: WorkerSubmitProofRequest,
        heartbeat: WorkerHeartbeatConfig,
        lease: ClaimLease,
        permit: OwnedSemaphorePermit,
    ) where
        Client: Clone + ProverWorkerProvider + 'static,
    {
        let cancel = self.submission_cancel.clone();
        let max_renewal = self.max_delivery_lease_renewal;
        let submitter = submitter.clone();
        let span = tracing::Span::current();

        let mut submissions = self.submissions.lock().await;
        Self::drain_finished_submissions(&mut submissions);
        submissions.spawn(
            async move {
                let _permit = permit;
                let claim = ClaimedProofJobMetadata {
                    session_id: request.session_id.clone(),
                    lock_id: request.lock_id.clone(),
                    worker_id: request.worker_id.clone(),
                };
                let delivery = submitter.submit_until_delivered_or_cancelled(request, &cancel);
                tokio::pin!(delivery);
                let renewal = WorkerHeartbeat::renew_during_delivery(
                    &submitter,
                    &claim,
                    heartbeat,
                    &lease,
                    max_renewal,
                );
                tokio::select! {
                    biased;
                    result = &mut delivery => return result,
                    () = cancel.cancelled() => {}
                    stopped = renewal => match stopped {
                        DeliveryRenewalStop::Rejected(error) => warn!(
                            session_id = %claim.session_id,
                            lock_id = %claim.lock_id,
                            worker_id = %claim.worker_id,
                            error = %error,
                            "proof job heartbeat stopped during proof submission"
                        ),
                        DeliveryRenewalStop::BudgetExhausted => warn!(
                            session_id = %claim.session_id,
                            lock_id = %claim.lock_id,
                            worker_id = %claim.worker_id,
                            renewal_budget_secs = max_renewal.as_secs(),
                            "proof job lease renewal budget exhausted during proof submission"
                        ),
                    },
                }
                delivery.await
            }
            .instrument(span),
        );
    }

    fn drain_finished_submissions(
        submissions: &mut JoinSet<Result<WorkerSubmitProofResponse, ProofSubmitterError>>,
    ) {
        while let Some(result) = submissions.try_join_next() {
            Self::log_submission_join_result(result);
        }
    }

    fn log_submission_join_result(
        result: Result<
            Result<WorkerSubmitProofResponse, ProofSubmitterError>,
            tokio::task::JoinError,
        >,
    ) {
        tracing::Span::none().in_scope(|| match result {
            Ok(Ok(_)) | Ok(Err(ProofSubmitterError::Cancelled)) => {}
            Ok(Err(error)) => {
                warn!(error = %error, "proof submission task failed");
            }
            Err(error) if error.is_cancelled() => {}
            Err(error) => {
                warn!(error = %error, "proof submission task join failed");
            }
        });
    }
}

impl Default for ProofTaskController {
    fn default() -> Self {
        Self::new()
    }
}
