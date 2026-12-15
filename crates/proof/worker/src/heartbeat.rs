//! Worker heartbeat configuration and delivery loop.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
use base_prover_service_protocol::HeartbeatRequest;
use chrono::{DateTime, Utc};
use tokio::time::{Instant, sleep, timeout};
use tracing::warn;

use crate::{ClaimedProofJobMetadata, ProofSubmitter};

/// Minimum proof-generation heartbeat interval.
pub const MIN_WORKER_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1);

/// Shortest delay after a failed delivery heartbeat before the next attempt.
///
/// Delivery heartbeats normally pace at half the remaining lease. After a failure that halving
/// would otherwise shrink the delay toward [`MIN_WORKER_HEARTBEAT_INTERVAL`], so an outage near the
/// end of a lease would turn into a burst of attempts. The floor is capped at the configured
/// interval.
pub const DELIVERY_HEARTBEAT_RETRY_FLOOR: Duration = Duration::from_secs(1);

/// Default interval between worker API heartbeats while a proof is being generated.
pub const DEFAULT_WORKER_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Default lock duration requested by proof-generation heartbeats.
///
/// A value of zero asks the prover service to use its server-side default.
pub const DEFAULT_WORKER_HEARTBEAT_LOCK_DURATION_SECONDS: u32 = 0;

/// Assumed server default lock when hosts request `0` and no `lock_expires_at` is available.
pub const ASSUMED_DEFAULT_WORKER_LOCK_DURATION_SECONDS: u32 = 300;

/// Default maximum consecutive retryable heartbeat failures before aborting generation.
pub const DEFAULT_WORKER_MAX_CONSECUTIVE_HEARTBEAT_FAILURES: u32 = 5;

/// Heartbeat settings used while a worker is generating a proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerHeartbeatConfig {
    /// Delay between heartbeat attempts.
    pub interval: Duration,
    /// Requested lock duration in seconds. Zero uses the server default.
    pub lock_duration_seconds: u32,
    /// Maximum consecutive retryable heartbeat failures before aborting proof generation.
    pub max_consecutive_failures: u32,
}

impl WorkerHeartbeatConfig {
    /// Creates a heartbeat config.
    pub const fn new(interval: Duration, lock_duration_seconds: u32) -> Self {
        Self::with_max_consecutive_failures(
            interval,
            lock_duration_seconds,
            DEFAULT_WORKER_MAX_CONSECUTIVE_HEARTBEAT_FAILURES,
        )
    }

    /// Creates a heartbeat config with an explicit retryable failure limit.
    pub const fn with_max_consecutive_failures(
        interval: Duration,
        lock_duration_seconds: u32,
        max_consecutive_failures: u32,
    ) -> Self {
        Self { interval, lock_duration_seconds, max_consecutive_failures }
    }

    /// Returns the configured interval clamped to the minimum allowed delay.
    pub fn normalized_interval(&self) -> Duration {
        self.interval.max(MIN_WORKER_HEARTBEAT_INTERVAL)
    }

    /// Returns the configured retryable failure limit clamped to at least one.
    pub const fn normalized_max_consecutive_failures(&self) -> u32 {
        if self.max_consecutive_failures == 0 { 1 } else { self.max_consecutive_failures }
    }

    /// Fallback lock duration when the server did not provide `lock_expires_at`.
    pub const fn effective_lock_duration(&self) -> Duration {
        let seconds = if self.lock_duration_seconds == 0 {
            ASSUMED_DEFAULT_WORKER_LOCK_DURATION_SECONDS
        } else {
            self.lock_duration_seconds
        };
        Duration::from_secs(seconds as u64)
    }
}

impl Default for WorkerHeartbeatConfig {
    fn default() -> Self {
        Self::new(DEFAULT_WORKER_HEARTBEAT_INTERVAL, DEFAULT_WORKER_HEARTBEAT_LOCK_DURATION_SECONDS)
    }
}

/// Latest known expiry of a worker's claim lease, shared between proof generation and delivery.
///
/// Heartbeats record each `lock_expires_at` the prover service reports, so the delivery phase
/// starts from the lease the generation phase last saw rather than assuming a fresh one. Clones
/// share the same value and may be used from other threads and runtimes.
#[derive(Debug, Clone, Default)]
pub struct ClaimLease {
    expires_at: Arc<Mutex<Option<DateTime<Utc>>>>,
}

impl ClaimLease {
    /// Creates a lease handle starting from the expiry reported when the job was claimed.
    pub fn new(expires_at: Option<DateTime<Utc>>) -> Self {
        Self { expires_at: Arc::new(Mutex::new(expires_at)) }
    }

    /// Returns the latest known lease expiry, if the prover service reported one.
    pub fn expires_at(&self) -> Option<DateTime<Utc>> {
        *self.expires_at.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a lease expiry reported by the prover service.
    pub fn record(&self, expires_at: DateTime<Utc>) {
        *self.expires_at.lock().unwrap_or_else(PoisonError::into_inner) = Some(expires_at);
    }
}

/// Phase of a claimed job's life, which decides when heartbeats give up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerHeartbeatPhase {
    /// The proof is being generated.
    ///
    /// Heartbeats stop after [`WorkerHeartbeatConfig::max_consecutive_failures`] retryable
    /// failures, on any non-retryable failure, or once the known lease has run out, so the host
    /// can stop spending proving compute on a claim it may have lost.
    Generation,
    /// The finished proof is being delivered.
    ///
    /// Delivery keeps retrying regardless of heartbeats, so giving up early saves nothing.
    /// Heartbeats retry transient failures without limit, including after the known lease has
    /// run out, and stop only on a non-retryable response from the prover service.
    Delivery,
}

/// Worker heartbeat delivery.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkerHeartbeat;

impl WorkerHeartbeat {
    /// Sends heartbeats until a failure that `phase` treats as final, and returns that failure.
    ///
    /// The lease budget starts from `lease` and falls back to
    /// [`WorkerHeartbeatConfig::effective_lock_duration`] when no expiry is known. Every
    /// `lock_expires_at` in a successful heartbeat response is recorded in `lease` and replaces
    /// the budget. Heartbeats are sent every interval, or at half the remaining lease when that is
    /// shorter. During delivery, the delay after a failed attempt is at least
    /// [`DELIVERY_HEARTBEAT_RETRY_FLOOR`] (capped at the interval). Each attempt is bounded by the
    /// remaining lease, and during delivery by at least one interval.
    pub async fn until_failure<Client>(
        submitter: &ProofSubmitter<Client>,
        claim: &ClaimedProofJobMetadata,
        config: WorkerHeartbeatConfig,
        lease: &ClaimLease,
        phase: WorkerHeartbeatPhase,
    ) -> ProverServiceClientError
    where
        Client: ProverWorkerProvider,
    {
        let interval = config.normalized_interval();
        let max_consecutive_failures = config.normalized_max_consecutive_failures();
        let retry_floor = DELIVERY_HEARTBEAT_RETRY_FLOOR.min(interval);
        let mut consecutive_failures = 0;
        let mut last_attempt_failed = false;
        let mut deadline = lease
            .expires_at()
            .map(Self::deadline_from_expiry)
            .unwrap_or_else(|| Instant::now() + config.effective_lock_duration());

        loop {
            // Check before sleeping so an already-expired claim aborts generation immediately.
            let delay = match (Self::remaining_lease(deadline), phase) {
                // Halving the remaining lease after every failed delivery attempt would end in a
                // burst of retries just before expiry, so failures wait at least the floor.
                (Some(remaining), WorkerHeartbeatPhase::Delivery) if last_attempt_failed => {
                    Self::delay_within_lease(interval, remaining).max(retry_floor)
                }
                (Some(remaining), _) => Self::delay_within_lease(interval, remaining),
                (None, WorkerHeartbeatPhase::Generation) => {
                    Self::warn_lease_budget_exceeded(claim);
                    return Self::lease_budget_exceeded_error();
                }
                // The prover service decides whether the claim survived; a steady pace keeps an
                // outage past the known expiry from turning into a tight retry loop.
                (None, WorkerHeartbeatPhase::Delivery) => interval,
            };
            sleep(delay).await;

            let attempt_timeout = match (Self::remaining_lease(deadline), phase) {
                (Some(remaining), WorkerHeartbeatPhase::Generation) => remaining,
                (None, WorkerHeartbeatPhase::Generation) => {
                    Self::warn_lease_budget_exceeded(claim);
                    return Self::lease_budget_exceeded_error();
                }
                (remaining, WorkerHeartbeatPhase::Delivery) => {
                    remaining.unwrap_or_default().max(interval)
                }
            };

            let heartbeat = HeartbeatRequest {
                session_id: claim.session_id.clone(),
                lock_id: claim.lock_id.clone(),
                worker_id: claim.worker_id.clone(),
                lock_duration_seconds: config.lock_duration_seconds,
            };

            let result = match timeout(attempt_timeout, submitter.heartbeat(heartbeat)).await {
                Ok(result) => result,
                Err(_elapsed) => {
                    warn!(
                        session_id = %claim.session_id,
                        lock_id = %claim.lock_id,
                        worker_id = %claim.worker_id,
                        phase = ?phase,
                        timeout_ms = attempt_timeout.as_millis(),
                        "proof job heartbeat attempt timed out"
                    );
                    match phase {
                        WorkerHeartbeatPhase::Generation => {
                            return Self::lease_budget_exceeded_error();
                        }
                        WorkerHeartbeatPhase::Delivery => {
                            last_attempt_failed = true;
                            continue;
                        }
                    }
                }
            };

            last_attempt_failed = result.is_err();
            match result {
                Ok(response) => {
                    consecutive_failures = 0;
                    if let Some(expires_at) = response.job.lock_expires_at {
                        lease.record(expires_at);
                        deadline = Self::deadline_from_expiry(expires_at);
                    }
                }
                Err(error) if error.is_retryable() => match phase {
                    WorkerHeartbeatPhase::Generation => {
                        consecutive_failures += 1;

                        if consecutive_failures >= max_consecutive_failures {
                            warn!(
                                session_id = %claim.session_id,
                                lock_id = %claim.lock_id,
                                worker_id = %claim.worker_id,
                                consecutive_failures,
                                max_consecutive_failures,
                                error = %error,
                                "proof job heartbeat retryable failures exceeded limit"
                            );
                            return error;
                        }
                    }
                    // `ProofSubmitter::heartbeat` already logged the failure.
                    WorkerHeartbeatPhase::Delivery => {}
                },
                Err(error) => return error,
            }
        }
    }

    /// Time left before `deadline`, or `None` once it has been reached.
    ///
    /// A lease with no time left counts as run out, so the loop never sleeps for a zero delay.
    fn remaining_lease(deadline: Instant) -> Option<Duration> {
        deadline.checked_duration_since(Instant::now()).filter(|remaining| !remaining.is_zero())
    }

    fn delay_within_lease(interval: Duration, remaining: Duration) -> Duration {
        if remaining > interval {
            interval
        } else {
            remaining
                .checked_div(2)
                .unwrap_or(MIN_WORKER_HEARTBEAT_INTERVAL)
                .max(MIN_WORKER_HEARTBEAT_INTERVAL)
                .min(remaining)
        }
    }

    fn deadline_from_expiry(expires_at: DateTime<Utc>) -> Instant {
        let remaining = (expires_at - Utc::now()).to_std().unwrap_or_default();
        Instant::now() + remaining
    }

    fn warn_lease_budget_exceeded(claim: &ClaimedProofJobMetadata) {
        warn!(
            session_id = %claim.session_id,
            lock_id = %claim.lock_id,
            worker_id = %claim.worker_id,
            "proof job heartbeat budget exceeded claimed lock expiry"
        );
    }

    fn lease_budget_exceeded_error() -> ProverServiceClientError {
        ProverServiceClientError::LeaseBudgetExceeded(
            "heartbeat budget exceeded claimed lock expiry".to_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    use async_trait::async_trait;
    use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
    use base_prover_service_protocol::{
        AbandonProofRequest, AbandonProofResponse, GetNextProofRequest, GetNextProofResponse,
        GetProofSessionRequest, GetProofSessionResponse, HeartbeatRequest, HeartbeatResponse,
        RecordProofSessionRequest, RecordProofSessionResponse, WorkerSubmitProofRequest,
        WorkerSubmitProofResponse,
    };
    use tokio::time::advance;

    use super::*;
    use crate::ProofSubmitter;

    #[derive(Clone, Debug)]
    struct HangingClient {
        calls: Arc<AtomicU32>,
    }

    #[async_trait]
    impl ProverWorkerProvider for HangingClient {
        async fn get_next_proof(
            &self,
            _request: GetNextProofRequest,
        ) -> Result<GetNextProofResponse, ProverServiceClientError> {
            unreachable!()
        }

        async fn heartbeat(
            &self,
            _request: HeartbeatRequest,
        ) -> Result<HeartbeatResponse, ProverServiceClientError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::future::pending().await
        }

        async fn abandon_proof(
            &self,
            _request: AbandonProofRequest,
        ) -> Result<AbandonProofResponse, ProverServiceClientError> {
            unreachable!()
        }

        async fn submit_proof(
            &self,
            _request: WorkerSubmitProofRequest,
        ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
            unreachable!()
        }

        async fn get_proof_session(
            &self,
            _request: GetProofSessionRequest,
        ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
            unreachable!()
        }

        async fn record_proof_session(
            &self,
            _request: RecordProofSessionRequest,
        ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
            unreachable!()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn generation_aborts_without_heartbeat_when_lease_already_expired() {
        let calls = Arc::new(AtomicU32::new(0));
        let submitter = ProofSubmitter::new(HangingClient { calls: Arc::clone(&calls) });
        let claim = ClaimedProofJobMetadata {
            session_id: "session-1".to_owned(),
            lock_id: "lock-1".to_owned(),
            worker_id: "worker-1".to_owned(),
        };
        let lease = ClaimLease::new(Some(Utc::now() - chrono::Duration::seconds(1)));

        let error = WorkerHeartbeat::until_failure(
            &submitter,
            &claim,
            WorkerHeartbeatConfig::new(Duration::from_secs(1), 100),
            &lease,
            WorkerHeartbeatPhase::Generation,
        )
        .await;

        assert!(matches!(error, ProverServiceClientError::LeaseBudgetExceeded(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no heartbeat on an expired lease");
    }

    #[tokio::test(start_paused = true)]
    async fn aborts_when_heartbeat_exceeds_remaining_lease() {
        let calls = Arc::new(AtomicU32::new(0));
        let submitter = ProofSubmitter::new(HangingClient { calls: Arc::clone(&calls) });
        let config =
            WorkerHeartbeatConfig::with_max_consecutive_failures(Duration::from_secs(1), 2, 100);
        let claim = ClaimedProofJobMetadata {
            session_id: "session-1".to_owned(),
            lock_id: "lock-1".to_owned(),
            worker_id: "worker-1".to_owned(),
        };

        let failure = tokio::spawn({
            let submitter = submitter.clone();
            let claim = claim.clone();
            async move {
                WorkerHeartbeat::until_failure(
                    &submitter,
                    &claim,
                    config,
                    &ClaimLease::default(),
                    WorkerHeartbeatPhase::Generation,
                )
                .await
            }
        });

        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        advance(Duration::from_secs(1)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        advance(Duration::from_secs(1)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }

        let error = failure.await.expect("heartbeat task should finish");
        assert!(matches!(error, ProverServiceClientError::LeaseBudgetExceeded(_)));
    }
}
