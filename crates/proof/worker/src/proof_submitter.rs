//! Proof submission types for prover-service worker delivery.
//!
//! [`ProofSubmitter`] is backend-neutral: hosts build a
//! `WorkerSubmitProofRequest` from their own proof result type, then hand the
//! request to this shared worker component for delivery.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use backon::Retryable;
use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
use base_prover_service_protocol::{
    HeartbeatRequest, HeartbeatResponse, WorkerSubmitProofRequest, WorkerSubmitProofResponse,
};
use base_retry::{DEFAULT_UNBOUNDED_INITIAL_DELAY, DEFAULT_UNBOUNDED_MAX_DELAY, RetryConfig};
use thiserror::Error;
use tokio::{task::JoinHandle, time::sleep};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Errors raised while preparing or submitting a generated proof.
#[derive(Debug, Error)]
pub enum ProofSubmitterError {
    /// The generated proof result is not one this worker can submit.
    #[error("proof submitter received an unsupported proof result")]
    UnsupportedProofResult,
    /// Proof submission was cancelled before delivery.
    #[error("proof submission cancelled before delivery")]
    Cancelled,
    /// Prover service worker API submission failed.
    #[error(transparent)]
    Submit(#[from] ProverServiceClientError),
}

impl ProofSubmitterError {
    /// Returns `true` when retrying the submission may succeed.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::UnsupportedProofResult | Self::Cancelled => false,
            Self::Submit(error) => error.is_retryable(),
        }
    }
}

/// Submitter for delivering generated proofs to the prover-service worker API.
#[derive(Clone, Debug)]
pub struct ProofSubmitter<Client> {
    client: Client,
    backoff: RetryConfig,
}

impl<Client> ProofSubmitter<Client> {
    /// Creates a proof submitter using the default backoff config.
    pub const fn new(client: Client) -> Self {
        Self {
            client,
            backoff: RetryConfig::unbounded(
                DEFAULT_UNBOUNDED_INITIAL_DELAY,
                DEFAULT_UNBOUNDED_MAX_DELAY,
            ),
        }
    }

    /// Sets the retry backoff config.
    pub const fn with_backoff_config(mut self, backoff: RetryConfig) -> Self {
        self.backoff = backoff;
        self
    }

    /// Returns the configured retry backoff.
    pub const fn backoff_config(&self) -> RetryConfig {
        self.backoff
    }

    /// Returns the underlying worker client.
    pub const fn client(&self) -> &Client {
        &self.client
    }
}

impl<Client> ProofSubmitter<Client>
where
    Client: ProverWorkerProvider,
{
    /// Extend a claimed proof job lock through the worker API.
    ///
    /// Returns the raw client error so heartbeat policy can distinguish
    /// retryable and permanent worker API failures without wrapping.
    pub async fn heartbeat(
        &self,
        request: HeartbeatRequest,
    ) -> Result<HeartbeatResponse, ProverServiceClientError> {
        let session_id = request.session_id.clone();
        let lock_id = request.lock_id.clone();
        let worker_id = request.worker_id.clone();
        let lock_duration_seconds = request.lock_duration_seconds;

        match self.client.heartbeat(request).await {
            Ok(response) => {
                debug!(
                    session_id = %session_id,
                    lock_id = %lock_id,
                    worker_id = %worker_id,
                    lock_duration_seconds = lock_duration_seconds,
                    status = ?response.job.status,
                    lock_expires_at = ?response.job.lock_expires_at,
                    "proof job heartbeat delivered"
                );
                Ok(response)
            }
            Err(error) => {
                warn!(
                    session_id = %session_id,
                    lock_id = %lock_id,
                    worker_id = %worker_id,
                    lock_duration_seconds = lock_duration_seconds,
                    error = %error,
                    "proof job heartbeat failed"
                );
                Err(error)
            }
        }
    }

    /// Submits a generated proof through the worker API once.
    pub async fn submit_once(
        &self,
        request: WorkerSubmitProofRequest,
    ) -> Result<WorkerSubmitProofResponse, ProofSubmitterError> {
        let session_id = request.session_id.clone();
        let lock_id = request.lock_id.clone();
        let worker_id = request.worker_id.clone();

        match self.client.submit_proof(request).await {
            Ok(response) => {
                info!(
                    session_id = %session_id,
                    lock_id = %lock_id,
                    worker_id = %worker_id,
                    "proof submission delivered"
                );
                Ok(response)
            }
            Err(error) => {
                warn!(
                    session_id = %session_id,
                    lock_id = %lock_id,
                    worker_id = %worker_id,
                    error = %error,
                    "proof submission failed"
                );
                Err(ProofSubmitterError::Submit(error))
            }
        }
    }

    /// Submits a generated proof through the worker API until delivered or permanently rejected.
    ///
    /// This adds a long-lived delivery loop around the worker client's per-call retry budget. Each
    /// delivery attempt delegates to the client once; concrete clients may perform bounded RPC
    /// retries internally before returning a retryable error to this loop.
    pub async fn submit_until_delivered(
        &self,
        request: WorkerSubmitProofRequest,
    ) -> Result<WorkerSubmitProofResponse, ProofSubmitterError> {
        let cancel = CancellationToken::new();
        self.submit_until_delivered_or_cancelled(request, &cancel).await
    }

    /// Submits a generated proof until success or cooperative cancellation.
    ///
    /// Cancellation is checked between submission attempts so an in-flight RPC can complete.
    pub async fn submit_until_delivered_or_cancelled(
        &self,
        request: WorkerSubmitProofRequest,
        cancel: &CancellationToken,
    ) -> Result<WorkerSubmitProofResponse, ProofSubmitterError> {
        let delivery_attempts = Arc::new(AtomicU64::new(0));
        let attempts_for_submit = Arc::clone(&delivery_attempts);
        let cancel = cancel.clone();

        let response = (|| {
            let request = request.clone();
            let attempts = Arc::clone(&attempts_for_submit);
            let cancel = cancel.clone();

            async move {
                if cancel.is_cancelled() {
                    return Err(ProofSubmitterError::Cancelled);
                }

                attempts.fetch_add(1, Ordering::Relaxed);
                match self.client.submit_proof(request).await {
                    Ok(response) => Ok(response),
                    Err(error) if cancel.is_cancelled() && error.is_retryable() => {
                        Err(ProofSubmitterError::Cancelled)
                    }
                    Err(error) => Err(ProofSubmitterError::Submit(error)),
                }
            }
        })
        .retry(self.backoff.to_backoff_builder())
        .sleep({
            let cancel = cancel.clone();
            move |delay| {
                let cancel = cancel.clone();

                async move {
                    tokio::select! {
                        () = cancel.cancelled() => {}
                        () = sleep(delay) => {}
                    }
                }
            }
        })
        .when({
            let cancel = cancel.clone();
            move |error: &ProofSubmitterError| !cancel.is_cancelled() && error.is_retryable()
        })
        .notify(|error, delay| {
            if let ProofSubmitterError::Submit(error) = error {
                warn!(
                    session_id = %request.session_id,
                    lock_id = %request.lock_id,
                    worker_id = %request.worker_id,
                    delivery_attempts = delivery_attempts.load(Ordering::Relaxed),
                    backoff_ms = delay.as_millis(),
                    error = %error,
                    "proof submission retry window exhausted; retrying"
                );
            }
        })
        .await;

        match response {
            Ok(response) => {
                info!(
                    session_id = %request.session_id,
                    lock_id = %request.lock_id,
                    worker_id = %request.worker_id,
                    delivery_attempts = delivery_attempts.load(Ordering::Relaxed),
                    "proof submission delivered"
                );
                Ok(response)
            }
            Err(ProofSubmitterError::Cancelled) => {
                info!(
                    session_id = %request.session_id,
                    lock_id = %request.lock_id,
                    worker_id = %request.worker_id,
                    delivery_attempts = delivery_attempts.load(Ordering::Relaxed),
                    "proof submission cancelled"
                );
                Err(ProofSubmitterError::Cancelled)
            }
            Err(ProofSubmitterError::Submit(error))
                if cancel.is_cancelled() && error.is_retryable() =>
            {
                info!(
                    session_id = %request.session_id,
                    lock_id = %request.lock_id,
                    worker_id = %request.worker_id,
                    delivery_attempts = delivery_attempts.load(Ordering::Relaxed),
                    "proof submission cancelled"
                );
                Err(ProofSubmitterError::Cancelled)
            }
            Err(ProofSubmitterError::Submit(error)) => {
                warn!(
                    session_id = %request.session_id,
                    lock_id = %request.lock_id,
                    worker_id = %request.worker_id,
                    delivery_attempts = delivery_attempts.load(Ordering::Relaxed),
                    error = %error,
                    "proof submission failed permanently"
                );
                Err(ProofSubmitterError::Submit(error))
            }
            Err(ProofSubmitterError::UnsupportedProofResult) => {
                warn!(
                    session_id = %request.session_id,
                    lock_id = %request.lock_id,
                    worker_id = %request.worker_id,
                    delivery_attempts = delivery_attempts.load(Ordering::Relaxed),
                    "proof submission failed: unsupported proof result"
                );
                Err(ProofSubmitterError::UnsupportedProofResult)
            }
        }
    }
}

impl<Client> ProofSubmitter<Client>
where
    Client: Clone + ProverWorkerProvider + 'static,
{
    /// Spawns proof submission as an async Tokio task.
    #[must_use = "dropping the JoinHandle detaches the submission task"]
    pub fn spawn_until_delivered(
        &self,
        request: WorkerSubmitProofRequest,
        cancel: CancellationToken,
    ) -> JoinHandle<Result<WorkerSubmitProofResponse, ProofSubmitterError>> {
        let submitter = self.clone();
        tokio::spawn(async move {
            submitter.submit_until_delivered_or_cancelled(request, &cancel).await
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU64,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use async_trait::async_trait;
    use base_prover_service_protocol::{
        AbandonProofRequest, AbandonProofResponse, GetNextProofRequest, GetNextProofResponse,
        GetProofSessionRequest, GetProofSessionResponse, ProofJob, ProofJobStatus, ProofRequest,
        ProofRequestKind, ProofResult, RecordProofSessionRequest, RecordProofSessionResponse,
        ZkBackend, ZkProofRequest, ZkProofResult, ZkVm,
    };
    use chrono::Utc;
    use tokio::{
        sync::Notify,
        time::{Instant, timeout},
    };

    use super::*;
    use crate::{
        ClaimLease, ClaimedProofJobMetadata, DELIVERY_HEARTBEAT_RETRY_FLOOR,
        MAX_DELIVERY_LEASE_RENEWAL, ProofTaskController, WorkerHeartbeat, WorkerHeartbeatConfig,
        WorkerHeartbeatPhase,
    };

    #[derive(Clone, Debug)]
    struct MockWorkerClient {
        state: Arc<Mutex<MockWorkerState>>,
        submission_notify: Arc<Notify>,
        heartbeat_notify: Arc<Notify>,
    }

    #[derive(Debug)]
    struct MockWorkerState {
        failures: Vec<ProverServiceClientError>,
        submissions: Vec<WorkerSubmitProofRequest>,
        heartbeats: Vec<(Instant, HeartbeatRequest)>,
        /// Errors returned by the next heartbeats, in order, before heartbeats succeed again.
        heartbeat_failures: Vec<ProverServiceClientError>,
        /// Lease granted by each successful heartbeat, reported as `lock_expires_at`.
        heartbeat_lease: Option<Duration>,
        /// Number of next heartbeats that never return, before scripted failures apply.
        hanging_heartbeats: usize,
        /// Whether heartbeats fail retryably once the scripted failures run out.
        heartbeats_always_fail: bool,
        /// Whether submissions never return, holding a delivery attempt in flight.
        hang_submissions: bool,
    }

    impl MockWorkerClient {
        fn new(failures: Vec<ProverServiceClientError>) -> Self {
            Self {
                state: Arc::new(Mutex::new(MockWorkerState {
                    failures,
                    submissions: Vec::new(),
                    heartbeats: Vec::new(),
                    heartbeat_failures: Vec::new(),
                    heartbeat_lease: None,
                    hanging_heartbeats: 0,
                    heartbeats_always_fail: false,
                    hang_submissions: false,
                })),
                submission_notify: Arc::new(Notify::new()),
                heartbeat_notify: Arc::new(Notify::new()),
            }
        }

        fn with_hanging_heartbeats(self, count: usize) -> Self {
            self.state.lock().expect("mock state poisoned").hanging_heartbeats = count;
            self
        }

        fn with_failing_heartbeats(self) -> Self {
            self.state.lock().expect("mock state poisoned").heartbeats_always_fail = true;
            self
        }

        fn with_hanging_submissions(self) -> Self {
            self.state.lock().expect("mock state poisoned").hang_submissions = true;
            self
        }

        fn with_heartbeat_failures(self, failures: Vec<ProverServiceClientError>) -> Self {
            self.state.lock().expect("mock state poisoned").heartbeat_failures = failures;
            self
        }

        fn with_heartbeat_lease(self, lease: Duration) -> Self {
            self.state.lock().expect("mock state poisoned").heartbeat_lease = Some(lease);
            self
        }

        fn heartbeats(&self) -> Vec<HeartbeatRequest> {
            let state = self.state.lock().expect("mock state poisoned");
            state.heartbeats.iter().map(|(_, request)| request.clone()).collect()
        }

        fn heartbeat_times(&self) -> Vec<Instant> {
            let state = self.state.lock().expect("mock state poisoned");
            state.heartbeats.iter().map(|(sent_at, _)| *sent_at).collect()
        }

        fn submission_count(&self) -> usize {
            self.state.lock().expect("mock state poisoned").submissions.len()
        }

        async fn wait_for_heartbeat_count(&self, count: usize) {
            loop {
                let notified = self.heartbeat_notify.notified();
                if self.heartbeats().len() >= count {
                    return;
                }
                notified.await;
            }
        }

        async fn wait_for_submission_count(&self, count: usize) {
            loop {
                let notified = self.submission_notify.notified();
                if self.submission_count() >= count {
                    return;
                }
                notified.await;
            }
        }
    }

    #[async_trait]
    impl ProverWorkerProvider for MockWorkerClient {
        async fn get_next_proof(
            &self,
            _request: GetNextProofRequest,
        ) -> Result<GetNextProofResponse, ProverServiceClientError> {
            panic!("get_next_proof is not used by proof submitter tests")
        }

        async fn heartbeat(
            &self,
            request: HeartbeatRequest,
        ) -> Result<HeartbeatResponse, ProverServiceClientError> {
            // `None` holds the heartbeat in flight forever.
            let result = {
                let mut state = self.state.lock().expect("mock state poisoned");
                state.heartbeats.push((Instant::now(), request));
                self.heartbeat_notify.notify_waiters();
                if state.hanging_heartbeats > 0 {
                    state.hanging_heartbeats -= 1;
                    None
                } else if !state.heartbeat_failures.is_empty() {
                    Some(Err(state.heartbeat_failures.remove(0)))
                } else if state.heartbeats_always_fail {
                    Some(Err(retryable_error()))
                } else {
                    let mut job = proof_job_for_submission(&submit_request());
                    job.lock_expires_at = state.heartbeat_lease.map(|lease| {
                        Utc::now() + chrono::Duration::from_std(lease).expect("lease fits chrono")
                    });
                    Some(Ok(HeartbeatResponse { job }))
                }
            };

            match result {
                Some(result) => result,
                None => std::future::pending().await,
            }
        }

        async fn abandon_proof(
            &self,
            _request: AbandonProofRequest,
        ) -> Result<AbandonProofResponse, ProverServiceClientError> {
            panic!("abandon_proof is not used by proof submitter tests")
        }

        async fn submit_proof(
            &self,
            request: WorkerSubmitProofRequest,
        ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
            // `None` holds the submission in flight forever.
            let result = {
                let mut state = self.state.lock().expect("mock state poisoned");
                state.submissions.push(request.clone());
                self.submission_notify.notify_waiters();
                if state.hang_submissions {
                    None
                } else if !state.failures.is_empty() {
                    Some(Err(state.failures.remove(0)))
                } else {
                    Some(Ok(WorkerSubmitProofResponse { job: proof_job_for_submission(&request) }))
                }
            };

            match result {
                Some(result) => result,
                None => std::future::pending().await,
            }
        }

        async fn get_proof_session(
            &self,
            _request: GetProofSessionRequest,
        ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
            panic!("get_proof_session is not used by proof submitter tests")
        }

        async fn record_proof_session(
            &self,
            _request: RecordProofSessionRequest,
        ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
            panic!("record_proof_session is not used by proof submitter tests")
        }
    }

    fn retryable_error() -> ProverServiceClientError {
        ProverServiceClientError::Timeout("service unavailable".to_owned())
    }

    fn non_retryable_error() -> ProverServiceClientError {
        ProverServiceClientError::WorkerLeaseRejected {
            message: "proof job lock is not owned by worker".to_owned(),
        }
    }

    fn submit_request() -> WorkerSubmitProofRequest {
        WorkerSubmitProofRequest {
            session_id: "session-1".to_owned(),
            lock_id: "lock-1".to_owned(),
            worker_id: "worker-1".to_owned(),
            result: ProofResult::Compressed(ZkProofResult {
                zk_vm: ZkVm::Sp1,
                proof: vec![1, 2, 3].into(),
                execution_stats: None,
            }),
        }
    }

    fn proof_job_for_submission(request: &WorkerSubmitProofRequest) -> ProofJob {
        let now = Utc::now();
        ProofJob {
            session_id: request.session_id.clone(),
            status: ProofJobStatus::Succeeded,
            request: ProofRequest {
                session_id: request.session_id.clone(),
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
            lock_id: Some(request.lock_id.clone()),
            worker_id: Some(request.worker_id.clone()),
            lock_expires_at: None,
            created_at: now,
            updated_at: now,
            completed_at: Some(now),
            error_message: None,
        }
    }

    #[tokio::test]
    async fn submitter_delivers_successfully() {
        let client = MockWorkerClient::new(Vec::new());
        let submitter = ProofSubmitter::new(client.clone());

        let response =
            submitter.submit_once(submit_request()).await.expect("submission should succeed");

        assert_eq!(response.job.status, ProofJobStatus::Succeeded);
        assert_eq!(client.submission_count(), 1);
    }

    fn fast_backoff() -> RetryConfig {
        RetryConfig::unbounded(Duration::from_millis(1), Duration::from_millis(1))
    }

    #[tokio::test]
    async fn submitter_retries_retryable_failures_until_delivered() {
        let client = MockWorkerClient::new(vec![retryable_error(), retryable_error()]);
        let submitter = ProofSubmitter::new(client.clone()).with_backoff_config(fast_backoff());

        let response = submitter
            .submit_until_delivered(submit_request())
            .await
            .expect("retryable failures should eventually deliver");

        assert_eq!(response.job.status, ProofJobStatus::Succeeded);
        assert_eq!(client.submission_count(), 3);
    }

    #[tokio::test]
    async fn submitter_stops_on_non_retryable_error() {
        let client = MockWorkerClient::new(vec![non_retryable_error()]);
        let submitter = ProofSubmitter::new(client.clone()).with_backoff_config(fast_backoff());

        let result = submitter.submit_until_delivered(submit_request()).await;

        assert!(matches!(result, Err(ProofSubmitterError::Submit(_))));
        assert_eq!(client.submission_count(), 1);
    }

    #[tokio::test]
    async fn submitter_stops_when_cancelled_before_submission() {
        let client = MockWorkerClient::new(Vec::new());
        let submitter = ProofSubmitter::new(client.clone());
        let cancel = CancellationToken::new();
        cancel.cancel();

        let result = submitter.submit_until_delivered_or_cancelled(submit_request(), &cancel).await;

        assert!(matches!(result, Err(ProofSubmitterError::Cancelled)));
        assert_eq!(client.submission_count(), 0);
    }

    #[tokio::test]
    async fn submitter_stops_when_cancelled_during_retry_backoff() {
        let client = MockWorkerClient::new(vec![retryable_error()]);
        let submitter = ProofSubmitter::new(client.clone()).with_backoff_config(
            RetryConfig::unbounded(Duration::from_secs(60), Duration::from_secs(60)),
        );
        let cancel = CancellationToken::new();

        let handle = tokio::spawn({
            let submitter = submitter.clone();
            let cancel = cancel.clone();
            async move { submitter.submit_until_delivered_or_cancelled(submit_request(), &cancel).await }
        });

        timeout(Duration::from_secs(1), client.wait_for_submission_count(1))
            .await
            .expect("first submission attempt should happen");
        cancel.cancel();

        let result = timeout(Duration::from_secs(1), handle)
            .await
            .expect("submission task should finish after cancellation")
            .expect("submission task should not panic");

        assert!(matches!(result, Err(ProofSubmitterError::Cancelled)));
        assert_eq!(client.submission_count(), 1);
    }

    #[tokio::test]
    async fn spawned_submitter_delivers_successfully() {
        let client = MockWorkerClient::new(Vec::new());
        let submitter = ProofSubmitter::new(client.clone());

        let handle = submitter.spawn_until_delivered(submit_request(), CancellationToken::new());
        let response = handle
            .await
            .expect("submission task should not panic")
            .expect("submission should eventually succeed");

        assert_eq!(response.job.status, ProofJobStatus::Succeeded);
        assert_eq!(client.submission_count(), 1);
    }

    #[tokio::test]
    async fn spawned_submitter_stops_when_cancelled_before_submission() {
        let client = MockWorkerClient::new(Vec::new());
        let submitter = ProofSubmitter::new(client.clone());
        let cancel = CancellationToken::new();
        cancel.cancel();

        let handle = submitter.spawn_until_delivered(submit_request(), cancel);
        let result = timeout(Duration::from_secs(1), handle)
            .await
            .expect("cancelled submission task should finish")
            .expect("submission task should not panic");

        assert!(matches!(result, Err(ProofSubmitterError::Cancelled)));
        assert_eq!(client.submission_count(), 0);
    }

    #[tokio::test]
    async fn task_controller_cancels_and_drains_spawned_submission() {
        let client = MockWorkerClient::new(vec![retryable_error()]);
        let submitter = ProofSubmitter::new(client.clone()).with_backoff_config(
            RetryConfig::unbounded(Duration::from_secs(60), Duration::from_secs(60)),
        );
        let controller = ProofTaskController::new();
        controller
            .spawn_submission(
                &submitter,
                submit_request(),
                WorkerHeartbeatConfig::default(),
                ClaimLease::default(),
            )
            .await;

        timeout(Duration::from_secs(1), client.wait_for_submission_count(1))
            .await
            .expect("first submission attempt should happen");
        timeout(Duration::from_secs(1), controller.cancel_and_drain_submissions())
            .await
            .expect("cancelled submission task should finish");

        assert_eq!(controller.pending_submissions(), 0);
    }

    const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(100);

    fn assert_heartbeats_for_claim(heartbeats: &[HeartbeatRequest]) {
        let request = submit_request();
        for heartbeat in heartbeats {
            assert_eq!(
                (&heartbeat.session_id, &heartbeat.lock_id, &heartbeat.worker_id),
                (&request.session_id, &request.lock_id, &request.worker_id)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn task_controller_renews_claim_until_delivered() {
        // Two retryable failures with at least 1s backoff each keep delivery running for at least
        // 2s, which spans many heartbeat intervals.
        let client = MockWorkerClient::new(vec![retryable_error(), retryable_error()]);
        let submitter = ProofSubmitter::new(client.clone()).with_backoff_config(
            RetryConfig::unbounded(Duration::from_secs(1), Duration::from_secs(1)),
        );
        let controller = ProofTaskController::new();
        controller
            .spawn_submission(
                &submitter,
                submit_request(),
                WorkerHeartbeatConfig::new(HEARTBEAT_INTERVAL, 0),
                ClaimLease::default(),
            )
            .await;

        controller.drain_submissions().await;
        assert_eq!(client.submission_count(), 3);
        let heartbeats = client.heartbeats();
        assert!(
            heartbeats.len() >= 10,
            "expected heartbeats during delivery, got {}",
            heartbeats.len()
        );
        assert_heartbeats_for_claim(&heartbeats);

        sleep(HEARTBEAT_INTERVAL * 10).await;
        assert_eq!(client.heartbeats().len(), heartbeats.len());
    }

    #[tokio::test(start_paused = true)]
    async fn task_controller_stops_renewing_claim_after_renewal_budget() {
        // Delivery keeps failing for longer than the renewal budget while heartbeats succeed.
        const SUBMIT_BACKOFF: Duration = Duration::from_secs(60);
        let failing_attempts = MAX_DELIVERY_LEASE_RENEWAL.as_secs() / SUBMIT_BACKOFF.as_secs() * 2;
        let client =
            MockWorkerClient::new((0..failing_attempts).map(|_| retryable_error()).collect());
        let submitter = ProofSubmitter::new(client.clone())
            .with_backoff_config(RetryConfig::unbounded(SUBMIT_BACKOFF, SUBMIT_BACKOFF));
        let controller = ProofTaskController::new();
        controller
            .spawn_submission(
                &submitter,
                submit_request(),
                WorkerHeartbeatConfig::new(HEARTBEAT_INTERVAL, 0),
                ClaimLease::default(),
            )
            .await;

        client.wait_for_submission_count(1).await;
        sleep(MAX_DELIVERY_LEASE_RENEWAL + HEARTBEAT_INTERVAL).await;
        let renewals = client.heartbeats().len();
        assert!(renewals > 0, "expected heartbeats within the renewal budget");

        // Past the budget the claim is no longer renewed, but delivery is still retrying.
        sleep(HEARTBEAT_INTERVAL * 10).await;
        assert_eq!(client.heartbeats().len(), renewals, "heartbeats continued past the budget");
        assert_eq!(controller.pending_submissions(), 1);

        controller.cancel_and_drain_submissions().await;
        assert_eq!(controller.pending_submissions(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn task_controller_stops_renewing_claim_when_submission_cancelled() {
        let client = MockWorkerClient::new(vec![retryable_error()]);
        let submitter = ProofSubmitter::new(client.clone()).with_backoff_config(
            RetryConfig::unbounded(Duration::from_secs(60), Duration::from_secs(60)),
        );
        let controller = ProofTaskController::new();
        controller
            .spawn_submission(
                &submitter,
                submit_request(),
                WorkerHeartbeatConfig::new(HEARTBEAT_INTERVAL, 0),
                ClaimLease::default(),
            )
            .await;

        client.wait_for_submission_count(1).await;
        sleep(HEARTBEAT_INTERVAL * 5).await;
        assert!(!client.heartbeats().is_empty(), "expected heartbeats while delivery is retrying");

        controller.cancel_and_drain_submissions().await;
        assert_eq!(controller.pending_submissions(), 0);
        let heartbeats = client.heartbeats().len();

        sleep(HEARTBEAT_INTERVAL * 10).await;
        assert_eq!(client.heartbeats().len(), heartbeats);
        assert_eq!(client.submission_count(), 1);
    }

    /// Failure limit used by tests that send more retryable heartbeat failures than it allows.
    const TEST_MAX_CONSECUTIVE_HEARTBEAT_FAILURES: u32 = 2;

    /// Delivery backoff that keeps a delivery with retryable submission failures running for many
    /// heartbeat intervals.
    const LONG_DELIVERY_BACKOFF: Duration = Duration::from_secs(1);

    fn long_delivery_submitter(client: MockWorkerClient) -> ProofSubmitter<MockWorkerClient> {
        ProofSubmitter::new(client).with_backoff_config(RetryConfig::unbounded(
            LONG_DELIVERY_BACKOFF,
            LONG_DELIVERY_BACKOFF,
        ))
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeats_outlast_retryable_failures() {
        let heartbeat_failures = TEST_MAX_CONSECUTIVE_HEARTBEAT_FAILURES as usize + 3;
        let client = MockWorkerClient::new(vec![retryable_error(), retryable_error()])
            .with_heartbeat_failures((0..heartbeat_failures).map(|_| retryable_error()).collect());
        let controller = ProofTaskController::new();
        controller
            .spawn_submission(
                &long_delivery_submitter(client.clone()),
                submit_request(),
                WorkerHeartbeatConfig::with_max_consecutive_failures(
                    HEARTBEAT_INTERVAL,
                    0,
                    TEST_MAX_CONSECUTIVE_HEARTBEAT_FAILURES,
                ),
                ClaimLease::default(),
            )
            .await;

        controller.drain_submissions().await;
        assert_eq!(client.submission_count(), 3);
        let heartbeats = client.heartbeats();
        assert!(
            heartbeats.len() > heartbeat_failures + 1,
            "expected renewals after {heartbeat_failures} failed heartbeats, got {} heartbeats",
            heartbeats.len()
        );
        assert_heartbeats_for_claim(&heartbeats);
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeats_stop_on_rejection_and_delivery_completes() {
        let client = MockWorkerClient::new(vec![retryable_error(), retryable_error()])
            .with_heartbeat_failures(vec![non_retryable_error()]);
        let controller = ProofTaskController::new();
        controller
            .spawn_submission(
                &long_delivery_submitter(client.clone()),
                submit_request(),
                WorkerHeartbeatConfig::new(HEARTBEAT_INTERVAL, 0),
                ClaimLease::default(),
            )
            .await;

        controller.drain_submissions().await;
        assert_eq!(client.submission_count(), 3);
        assert_eq!(client.heartbeats().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeat_renews_before_carried_lease_expiry() {
        const CARRIED_LEASE: Duration = Duration::from_secs(1);
        const LONG_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

        let client = MockWorkerClient::new(vec![retryable_error()]);
        let submitter = ProofSubmitter::new(client.clone()).with_backoff_config(
            RetryConfig::unbounded(LONG_HEARTBEAT_INTERVAL, LONG_HEARTBEAT_INTERVAL),
        );
        let lease = ClaimLease::new(Some(
            Utc::now() + chrono::Duration::from_std(CARRIED_LEASE).expect("lease fits chrono"),
        ));
        let started = Instant::now();
        let controller = ProofTaskController::new();
        controller
            .spawn_submission(
                &submitter,
                submit_request(),
                WorkerHeartbeatConfig::new(LONG_HEARTBEAT_INTERVAL, 0),
                lease,
            )
            .await;

        sleep(CARRIED_LEASE).await;
        let heartbeat_times = client.heartbeat_times();
        assert!(
            heartbeat_times.first().is_some_and(|sent_at| *sent_at - started < CARRIED_LEASE),
            "expected a heartbeat before the carried lease expired, got {:?}",
            heartbeat_times.iter().map(|sent_at| *sent_at - started).collect::<Vec<_>>()
        );

        controller.cancel_and_drain_submissions().await;
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeat_pacing_follows_reported_lease() {
        const REPORTED_LEASE: Duration = Duration::from_millis(200);
        const LONG_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
        const LOCK_DURATION_SECONDS: u32 = 2;

        // Three retryable submission failures keep delivery running for three seconds, well past
        // the first heartbeat at half of the configured lock.
        let client = MockWorkerClient::new((0..3).map(|_| retryable_error()).collect())
            .with_heartbeat_lease(REPORTED_LEASE);
        let controller = ProofTaskController::new();
        controller
            .spawn_submission(
                &long_delivery_submitter(client.clone()),
                submit_request(),
                WorkerHeartbeatConfig::new(LONG_HEARTBEAT_INTERVAL, LOCK_DURATION_SECONDS),
                ClaimLease::default(),
            )
            .await;

        controller.drain_submissions().await;
        let heartbeat_times = client.heartbeat_times();
        assert!(heartbeat_times.len() >= 3, "got {} heartbeats", heartbeat_times.len());
        // Each renewal reports a lease of `REPORTED_LEASE`, so the next heartbeat follows at half
        // of it instead of at half of the configured two-second lock. The mock reports the expiry
        // and the loop reads it against the real wall clock, so real time passing between the two
        // reads can only shorten the gap; the lower bound leaves room for scheduling pauses.
        let expected_gap = REPORTED_LEASE / 2;
        for gap in heartbeat_times.windows(2).map(|pair| pair[1] - pair[0]) {
            assert!(
                gap <= expected_gap && gap >= expected_gap / 2,
                "expected heartbeats at most {expected_gap:?} apart, got {gap:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn task_controller_stops_renewing_claim_when_cancelled_during_submit_attempt() {
        let client = MockWorkerClient::new(Vec::new()).with_hanging_submissions();
        let controller = ProofTaskController::new();
        controller
            .spawn_submission(
                &ProofSubmitter::new(client.clone()),
                submit_request(),
                WorkerHeartbeatConfig::new(HEARTBEAT_INTERVAL, 0),
                ClaimLease::default(),
            )
            .await;

        client.wait_for_submission_count(1).await;
        client.wait_for_heartbeat_count(1).await;
        controller.cancel_submissions();
        let heartbeats = client.heartbeats().len();

        // The attempt stays in flight, so the task is still alive well inside the shutdown grace.
        sleep(HEARTBEAT_INTERVAL * 10).await;
        assert_eq!(client.heartbeats().len(), heartbeats, "heartbeats continued after cancel");
        assert_eq!(controller.pending_submissions(), 1);

        controller.drain_submissions().await;
        assert_eq!(controller.pending_submissions(), 0);
        assert_eq!(client.submission_count(), 1);
    }

    /// Production-scale heartbeat interval for tests of delivery pacing around the lease deadline.
    const REALISTIC_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

    /// Paused-time timers fire on whole milliseconds.
    const TIMER_GRANULARITY: Duration = Duration::from_millis(1);

    fn lease_expiring_in(remaining: Duration) -> ClaimLease {
        ClaimLease::new(Some(
            Utc::now() + chrono::Duration::from_std(remaining).expect("lease fits chrono"),
        ))
    }

    fn spawn_delivery_heartbeats(
        client: &MockWorkerClient,
        config: WorkerHeartbeatConfig,
        lease: ClaimLease,
    ) -> JoinHandle<ProverServiceClientError> {
        let submitter = ProofSubmitter::new(client.clone());
        let request = submit_request();
        let claim = ClaimedProofJobMetadata {
            session_id: request.session_id,
            lock_id: request.lock_id,
            worker_id: request.worker_id,
        };
        tokio::spawn(async move {
            WorkerHeartbeat::until_failure(
                &submitter,
                &claim,
                config,
                &lease,
                WorkerHeartbeatPhase::Delivery,
            )
            .await
        })
    }

    fn assert_gaps(times: &[Instant], expected: Duration) {
        for gap in times.windows(2).map(|pair| pair[1] - pair[0]) {
            assert!(
                gap.abs_diff(expected) <= TIMER_GRANULARITY,
                "expected heartbeats {expected:?} apart, got {gap:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeat_retries_are_floored_near_lease_expiry() {
        // With one interval left, failed attempts halve the remaining lease: 15 s, 22.5 s,
        // 26.25 s and 28.125 s. Half of the remaining 1.875 s is under the 1 s floor, so the next
        // attempt waits the floor (29.125 s) and the one after lands past the deadline (30.125 s).
        const MAX_HEARTBEATS_BEFORE_DEADLINE: usize = 5;
        const HEARTBEATS_AFTER_DEADLINE: usize = 3;

        let client = MockWorkerClient::new(Vec::new()).with_failing_heartbeats();
        let deadline = Instant::now() + REALISTIC_HEARTBEAT_INTERVAL;
        let heartbeats = spawn_delivery_heartbeats(
            &client,
            WorkerHeartbeatConfig::new(REALISTIC_HEARTBEAT_INTERVAL, 0),
            lease_expiring_in(REALISTIC_HEARTBEAT_INTERVAL),
        );

        timeout(
            REALISTIC_HEARTBEAT_INTERVAL * 10,
            client.wait_for_heartbeat_count(
                MAX_HEARTBEATS_BEFORE_DEADLINE + HEARTBEATS_AFTER_DEADLINE,
            ),
        )
        .await
        .expect("delivery heartbeats should keep retrying");
        heartbeats.abort();

        let times = client.heartbeat_times();
        let (before, after): (Vec<_>, Vec<_>) =
            times.iter().partition(|sent_at| **sent_at < deadline);
        assert!(
            before.len() <= MAX_HEARTBEATS_BEFORE_DEADLINE,
            "expected at most {MAX_HEARTBEATS_BEFORE_DEADLINE} heartbeats before the deadline, got {}",
            before.len()
        );
        for gap in before.windows(2).map(|pair| pair[1] - pair[0]) {
            assert!(gap + TIMER_GRANULARITY >= DELIVERY_HEARTBEAT_RETRY_FLOOR, "gap {gap:?}");
        }
        // The first attempt past the deadline still follows the floor; later ones pace at the
        // interval.
        assert_gaps(&after[1..], REALISTIC_HEARTBEAT_INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeats_continue_past_lease_deadline_and_record_renewal() {
        // Five failed attempts land before the deadline (see the floor test), so seven failures
        // leave two past it before the renewal succeeds.
        const HEARTBEAT_FAILURES: usize = 7;
        const RENEWED_LEASE: Duration = Duration::from_secs(120);

        let client = MockWorkerClient::new(Vec::new())
            .with_heartbeat_failures((0..HEARTBEAT_FAILURES).map(|_| retryable_error()).collect())
            .with_heartbeat_lease(RENEWED_LEASE);
        let lease = lease_expiring_in(REALISTIC_HEARTBEAT_INTERVAL);
        let carried_expiry = lease.expires_at();
        let deadline = Instant::now() + REALISTIC_HEARTBEAT_INTERVAL;
        let heartbeats = spawn_delivery_heartbeats(
            &client,
            WorkerHeartbeatConfig::new(REALISTIC_HEARTBEAT_INTERVAL, 0),
            lease.clone(),
        );

        timeout(
            REALISTIC_HEARTBEAT_INTERVAL * 10,
            client.wait_for_heartbeat_count(HEARTBEAT_FAILURES + 1),
        )
        .await
        .expect("delivery heartbeats should continue past the lease deadline");
        heartbeats.abort();

        let after: Vec<_> =
            client.heartbeat_times().into_iter().filter(|sent_at| *sent_at >= deadline).collect();
        assert!(after.len() >= 3, "expected heartbeats past the deadline, got {}", after.len());
        assert_gaps(&after[1..], REALISTIC_HEARTBEAT_INTERVAL);
        assert!(
            lease.expires_at() > carried_expiry,
            "expected the renewal to be recorded, got {:?}",
            lease.expires_at()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeat_attempt_that_never_returns_times_out_and_retries() {
        // No expiry is known, so the lease budget is this lock: the first attempt starts one
        // interval in and times out at the end of the budget.
        const LOCK_DURATION_SECONDS: u32 = 60;

        let client = MockWorkerClient::new(Vec::new()).with_hanging_heartbeats(1);
        let heartbeats = spawn_delivery_heartbeats(
            &client,
            WorkerHeartbeatConfig::new(REALISTIC_HEARTBEAT_INTERVAL, LOCK_DURATION_SECONDS),
            ClaimLease::default(),
        );

        timeout(REALISTIC_HEARTBEAT_INTERVAL * 10, client.wait_for_heartbeat_count(2))
            .await
            .expect("delivery heartbeats should retry after a timed-out attempt");
        assert!(!heartbeats.is_finished(), "delivery heartbeats stopped after a timeout");
        heartbeats.abort();

        // One interval for the timed-out attempt, then one interval before the retry.
        assert_gaps(&client.heartbeat_times(), REALISTIC_HEARTBEAT_INTERVAL * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeats_with_expired_lease_pace_at_interval() {
        const HEARTBEATS: usize = 3;

        let client = MockWorkerClient::new(Vec::new()).with_failing_heartbeats();
        let started = Instant::now();
        let heartbeats = spawn_delivery_heartbeats(
            &client,
            WorkerHeartbeatConfig::new(REALISTIC_HEARTBEAT_INTERVAL, 0),
            ClaimLease::new(Some(Utc::now() - chrono::Duration::seconds(1))),
        );

        // A zero-delay regression reaches the count without advancing paused time, so the wait
        // returns at once and the gap assertions fail instead of the test hanging.
        timeout(
            REALISTIC_HEARTBEAT_INTERVAL * (HEARTBEATS as u32 + 1),
            client.wait_for_heartbeat_count(HEARTBEATS),
        )
        .await
        .expect("delivery heartbeats should continue after the lease expired");
        heartbeats.abort();

        let mut times = vec![started];
        times.extend(client.heartbeat_times());
        assert_gaps(&times, REALISTIC_HEARTBEAT_INTERVAL);
    }
}
