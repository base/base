//! Worker heartbeat configuration and delivery loop.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
use base_prover_service_protocol::HeartbeatRequest;
use chrono::{DateTime, Utc};
use tokio::time::{Instant, error::Elapsed, sleep, timeout};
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

/// Why delivery heartbeats stopped renewing the claim.
#[derive(Debug)]
pub enum DeliveryRenewalStop {
    /// The prover service answered a heartbeat with a non-retryable error, so the claim is gone.
    Rejected(ProverServiceClientError),
    /// The renewal budget ran out, so the lease is left to lapse.
    BudgetExhausted,
}

/// Worker heartbeat delivery.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkerHeartbeat;

impl WorkerHeartbeat {
    /// Sends heartbeats while a proof is generated, and returns the failure that stopped them.
    ///
    /// Heartbeats stop after [`WorkerHeartbeatConfig::max_consecutive_failures`] retryable
    /// failures, on any non-retryable failure, or once the known lease has run out, so the host
    /// can stop spending proving compute on a claim it may have lost.
    ///
    /// The lease budget starts from `lease` and falls back to
    /// [`WorkerHeartbeatConfig::effective_lock_duration`] when no expiry is known. Every
    /// `lock_expires_at` in a successful heartbeat response is recorded in `lease` and replaces
    /// the budget. Heartbeats are sent every interval, or at half the remaining lease when that is
    /// shorter. Each attempt is bounded by the remaining lease.
    pub async fn until_failure<Client>(
        submitter: &ProofSubmitter<Client>,
        claim: &ClaimedProofJobMetadata,
        config: WorkerHeartbeatConfig,
        lease: &ClaimLease,
    ) -> ProverServiceClientError
    where
        Client: ProverWorkerProvider,
    {
        let interval = config.normalized_interval();
        let max_consecutive_failures = config.normalized_max_consecutive_failures();
        let mut consecutive_failures = 0;
        let mut deadline = Self::initial_deadline(config, lease);

        loop {
            // Check before sleeping so an already-expired claim aborts generation immediately.
            let Some(remaining) = Self::remaining_lease(deadline) else {
                return Self::lease_budget_exceeded(claim);
            };
            sleep(Self::delay_within_lease(interval, remaining)).await;

            let Some(remaining) = Self::remaining_lease(deadline) else {
                return Self::lease_budget_exceeded(claim);
            };
            // The attempt already logged its timeout.
            let Ok(result) = Self::attempt(submitter, claim, config, lease, remaining).await else {
                return Self::lease_budget_exceeded_error();
            };

            match result {
                Ok(renewed) => {
                    consecutive_failures = 0;
                    deadline = renewed.unwrap_or(deadline);
                }
                Err(error) if error.is_retryable() => {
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
                Err(error) => return error,
            }
        }
    }

    /// Renews the claim while a finished proof is delivered, for at most `max_renewal`.
    ///
    /// Returns when the prover service rejects a heartbeat with a non-retryable error, or when
    /// `max_renewal` runs out.
    ///
    /// [`WorkerHeartbeatConfig::max_consecutive_failures`] does not apply here: delivery keeps
    /// retrying whatever the heartbeats do, so giving up on renewal early saves nothing and only
    /// risks losing a claim that a brief outage would not have cost. Transient failures are
    /// retried without limit, including after the known lease has run out, because only the
    /// prover service knows whether the claim survived; `max_renewal` is what stops renewal.
    ///
    /// Pacing follows [`Self::until_failure`]: every interval, or at half the remaining lease when
    /// that is shorter. After a failed attempt the delay is at least
    /// [`DELIVERY_HEARTBEAT_RETRY_FLOOR`] (capped at the interval), and once the known lease has
    /// run out heartbeats are sent every interval. Each attempt is abandoned after one interval.
    pub async fn renew_during_delivery<Client>(
        submitter: &ProofSubmitter<Client>,
        claim: &ClaimedProofJobMetadata,
        config: WorkerHeartbeatConfig,
        lease: &ClaimLease,
        max_renewal: Duration,
    ) -> DeliveryRenewalStop
    where
        Client: ProverWorkerProvider,
    {
        let interval = config.normalized_interval();
        let retry_floor = DELIVERY_HEARTBEAT_RETRY_FLOOR.min(interval);
        let mut last_attempt_failed = false;
        let mut deadline = Self::initial_deadline(config, lease);

        let renewal = async {
            loop {
                let delay = match Self::remaining_lease(deadline) {
                    // Halving the remaining lease after every failed attempt would end in a burst
                    // of retries just before expiry, so failures wait at least the floor.
                    Some(remaining) if last_attempt_failed => {
                        Self::delay_within_lease(interval, remaining).max(retry_floor)
                    }
                    Some(remaining) => Self::delay_within_lease(interval, remaining),
                    // A steady pace keeps an outage past the known expiry from turning into a
                    // tight retry loop.
                    None => interval,
                };
                sleep(delay).await;

                // One interval per attempt, so a hung request is abandoned at the same pace
                // whether the lease was just renewed or is about to run out.
                match Self::attempt(submitter, claim, config, lease, interval).await {
                    Ok(Ok(renewed)) => {
                        last_attempt_failed = false;
                        deadline = renewed.unwrap_or(deadline);
                    }
                    // `ProofSubmitter::heartbeat` already logged a failed response.
                    Ok(Err(error)) if error.is_retryable() => last_attempt_failed = true,
                    Ok(Err(error)) => return DeliveryRenewalStop::Rejected(error),
                    Err(_elapsed) => last_attempt_failed = true,
                }
            }
        };

        timeout(max_renewal, renewal).await.unwrap_or(DeliveryRenewalStop::BudgetExhausted)
    }

    /// Sends one heartbeat bounded by `attempt_timeout`.
    ///
    /// On success, records any reported `lock_expires_at` in `lease` and returns the matching
    /// deadline.
    async fn attempt<Client>(
        submitter: &ProofSubmitter<Client>,
        claim: &ClaimedProofJobMetadata,
        config: WorkerHeartbeatConfig,
        lease: &ClaimLease,
        attempt_timeout: Duration,
    ) -> Result<Result<Option<Instant>, ProverServiceClientError>, Elapsed>
    where
        Client: ProverWorkerProvider,
    {
        let heartbeat = HeartbeatRequest {
            session_id: claim.session_id.clone(),
            lock_id: claim.lock_id.clone(),
            worker_id: claim.worker_id.clone(),
            lock_duration_seconds: config.lock_duration_seconds,
        };

        let result = timeout(attempt_timeout, submitter.heartbeat(heartbeat)).await.inspect_err(
            |_elapsed| {
                warn!(
                    session_id = %claim.session_id,
                    lock_id = %claim.lock_id,
                    worker_id = %claim.worker_id,
                    timeout_ms = attempt_timeout.as_millis(),
                    "proof job heartbeat attempt timed out"
                );
            },
        )?;

        Ok(result.map(|response| {
            response.job.lock_expires_at.map(|expires_at| {
                lease.record(expires_at);
                Self::deadline_from_expiry(expires_at)
            })
        }))
    }

    fn initial_deadline(config: WorkerHeartbeatConfig, lease: &ClaimLease) -> Instant {
        lease
            .expires_at()
            .map(Self::deadline_from_expiry)
            .unwrap_or_else(|| Instant::now() + config.effective_lock_duration())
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

    fn lease_budget_exceeded(claim: &ClaimedProofJobMetadata) -> ProverServiceClientError {
        warn!(
            session_id = %claim.session_id,
            lock_id = %claim.lock_id,
            worker_id = %claim.worker_id,
            "proof job heartbeat budget exceeded claimed lock expiry"
        );
        Self::lease_budget_exceeded_error()
    }

    fn lease_budget_exceeded_error() -> ProverServiceClientError {
        ProverServiceClientError::LeaseBudgetExceeded(
            "heartbeat budget exceeded claimed lock expiry".to_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, num::NonZeroU64};

    use async_trait::async_trait;
    use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
    use base_prover_service_protocol::{
        AbandonProofRequest, AbandonProofResponse, GetNextProofRequest, GetNextProofResponse,
        GetProofSessionRequest, GetProofSessionResponse, HeartbeatRequest, HeartbeatResponse,
        ProofJob, ProofJobStatus, ProofRequest, ProofRequestKind, RecordProofSessionRequest,
        RecordProofSessionResponse, WorkerSubmitProofRequest, WorkerSubmitProofResponse, ZkBackend,
        ZkProofRequest, ZkVm,
    };
    use tokio::{sync::Notify, task::JoinHandle, time::advance};

    use super::*;
    use crate::ProofSubmitter;

    /// What the scripted client does with one heartbeat.
    #[derive(Clone, Copy, Debug)]
    enum Reply {
        /// Fail with a retryable error.
        FailRetryably,
        /// Never return.
        Hang,
        /// Succeed, reporting this `lock_expires_at`.
        Renew(Option<DateTime<Utc>>),
    }

    /// Worker client that answers heartbeats from a script and records when each one was sent.
    #[derive(Clone, Debug)]
    struct ScriptedClient {
        script: Arc<Mutex<VecDeque<Reply>>>,
        /// Reply once the script has run out.
        then: Reply,
        calls: Arc<Mutex<Vec<Instant>>>,
        call_notify: Arc<Notify>,
    }

    impl ScriptedClient {
        fn new(script: impl IntoIterator<Item = Reply>, then: Reply) -> Self {
            Self {
                script: Arc::new(Mutex::new(script.into_iter().collect())),
                then,
                calls: Arc::default(),
                call_notify: Arc::default(),
            }
        }

        fn call_times(&self) -> Vec<Instant> {
            self.calls.lock().expect("calls poisoned").clone()
        }

        async fn wait_for_calls(&self, count: usize) {
            loop {
                let notified = self.call_notify.notified();
                if self.call_times().len() >= count {
                    return;
                }
                notified.await;
            }
        }
    }

    #[async_trait]
    impl ProverWorkerProvider for ScriptedClient {
        async fn get_next_proof(
            &self,
            _request: GetNextProofRequest,
        ) -> Result<GetNextProofResponse, ProverServiceClientError> {
            unreachable!()
        }

        async fn heartbeat(
            &self,
            request: HeartbeatRequest,
        ) -> Result<HeartbeatResponse, ProverServiceClientError> {
            self.calls.lock().expect("calls poisoned").push(Instant::now());
            self.call_notify.notify_waiters();
            let reply =
                self.script.lock().expect("script poisoned").pop_front().unwrap_or(self.then);
            match reply {
                Reply::FailRetryably => {
                    Err(ProverServiceClientError::Timeout("service unavailable".to_owned()))
                }
                Reply::Hang => std::future::pending().await,
                Reply::Renew(lock_expires_at) => {
                    Ok(HeartbeatResponse { job: claimed_job(request, lock_expires_at) })
                }
            }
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

    fn claimed_job(request: HeartbeatRequest, lock_expires_at: Option<DateTime<Utc>>) -> ProofJob {
        let now = Utc::now();
        ProofJob {
            session_id: request.session_id.clone(),
            status: ProofJobStatus::Claimed,
            request: ProofRequest {
                session_id: request.session_id,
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
            lock_id: Some(request.lock_id),
            worker_id: Some(request.worker_id),
            lock_expires_at,
            created_at: now,
            updated_at: now,
            completed_at: None,
            error_message: None,
        }
    }

    /// Production-scale heartbeat interval for tests of pacing around the lease deadline.
    const INTERVAL: Duration = Duration::from_secs(30);

    /// Paused-time timers fire on whole milliseconds.
    const TIMER_GRANULARITY: Duration = Duration::from_millis(1);

    /// Renewal budget no test reaches.
    const UNLIMITED_RENEWAL: Duration = Duration::from_secs(365 * 24 * 60 * 60);

    /// Most gaps shorter than [`INTERVAL`] that failed delivery heartbeats can leave before a lease
    /// of at most one interval runs out.
    ///
    /// Inside the lease each failed attempt waits half the remaining lease, or the retry floor
    /// once half of it is below the floor. A 30 s lease therefore allows three halvings between
    /// heartbeats (15 s, 7.5 s, 3.75 s and 1.875 s left) and then two floor steps, the second
    /// landing past the expiry. A shorter lease allows no more of either, so the bound holds
    /// however much real time passes before the loop converts the wall-clock expiry.
    const MAX_GAPS_SHORTER_THAN_INTERVAL: usize = 5;

    fn claim() -> ClaimedProofJobMetadata {
        ClaimedProofJobMetadata {
            session_id: "session-1".to_owned(),
            lock_id: "lock-1".to_owned(),
            worker_id: "worker-1".to_owned(),
        }
    }

    fn lease_expiring_in(remaining: Duration) -> ClaimLease {
        ClaimLease::new(Some(
            Utc::now() + chrono::Duration::from_std(remaining).expect("lease fits chrono"),
        ))
    }

    fn spawn_delivery_heartbeats(
        client: &ScriptedClient,
        lease: ClaimLease,
    ) -> JoinHandle<DeliveryRenewalStop> {
        let submitter = ProofSubmitter::new(client.clone());
        tokio::spawn(async move {
            WorkerHeartbeat::renew_during_delivery(
                &submitter,
                &claim(),
                WorkerHeartbeatConfig::new(INTERVAL, 0),
                &lease,
                UNLIMITED_RENEWAL,
            )
            .await
        })
    }

    fn gaps(times: &[Instant]) -> Vec<Duration> {
        times.windows(2).map(|pair| pair[1] - pair[0]).collect()
    }

    fn assert_gaps(times: &[Instant], expected: Duration) {
        for gap in gaps(times) {
            assert!(
                gap.abs_diff(expected) <= TIMER_GRANULARITY,
                "expected heartbeats {expected:?} apart, got {gap:?}"
            );
        }
    }

    /// Asserts that failed heartbeats near a lease of at most one interval stay at least the retry
    /// floor apart, and pace at the interval once the lease has run out. Returns how many gaps
    /// came after the lease ran out.
    fn assert_floored_then_interval(times: &[Instant]) -> usize {
        let gaps = gaps(times);
        let short = gaps.iter().take_while(|gap| **gap + TIMER_GRANULARITY < INTERVAL).count();
        assert!(
            short <= MAX_GAPS_SHORTER_THAN_INTERVAL,
            "expected at most {MAX_GAPS_SHORTER_THAN_INTERVAL} gaps under the interval, got {gaps:?}"
        );
        for gap in &gaps[..short] {
            assert!(*gap + TIMER_GRANULARITY >= DELIVERY_HEARTBEAT_RETRY_FLOOR, "gaps {gaps:?}");
        }
        for gap in &gaps[short..] {
            assert!(gap.abs_diff(INTERVAL) <= TIMER_GRANULARITY, "gaps {gaps:?}");
        }
        gaps.len() - short
    }

    #[tokio::test(start_paused = true)]
    async fn generation_aborts_without_heartbeat_when_lease_already_expired() {
        let client = ScriptedClient::new([], Reply::Hang);
        let lease = ClaimLease::new(Some(Utc::now() - chrono::Duration::seconds(1)));

        let error = WorkerHeartbeat::until_failure(
            &ProofSubmitter::new(client.clone()),
            &claim(),
            WorkerHeartbeatConfig::new(Duration::from_secs(1), 100),
            &lease,
        )
        .await;

        assert!(matches!(error, ProverServiceClientError::LeaseBudgetExceeded(_)));
        assert!(client.call_times().is_empty(), "no heartbeat on an expired lease");
    }

    #[tokio::test(start_paused = true)]
    async fn aborts_when_heartbeat_exceeds_remaining_lease() {
        let client = ScriptedClient::new([], Reply::Hang);
        let config =
            WorkerHeartbeatConfig::with_max_consecutive_failures(Duration::from_secs(1), 2, 100);

        let failure = tokio::spawn({
            let submitter = ProofSubmitter::new(client.clone());
            async move {
                WorkerHeartbeat::until_failure(&submitter, &claim(), config, &ClaimLease::default())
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
        assert_eq!(client.call_times().len(), 1);

        advance(Duration::from_secs(1)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }

        let error = failure.await.expect("heartbeat task should finish");
        assert!(matches!(error, ProverServiceClientError::LeaseBudgetExceeded(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeat_retries_are_floored_near_lease_expiry() {
        // Enough heartbeats to see every gap under the interval and two at the interval.
        const HEARTBEATS: usize = MAX_GAPS_SHORTER_THAN_INTERVAL + 3;

        let client = ScriptedClient::new([], Reply::FailRetryably);
        let heartbeats = spawn_delivery_heartbeats(&client, lease_expiring_in(INTERVAL));

        timeout(INTERVAL * 10, client.wait_for_calls(HEARTBEATS))
            .await
            .expect("delivery heartbeats should keep retrying");
        heartbeats.abort();

        assert_floored_then_interval(&client.call_times());
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeats_continue_past_lease_deadline_and_record_renewal() {
        // More failures than gaps can fit inside the lease, so some land after it ran out.
        const HEARTBEAT_FAILURES: usize = MAX_GAPS_SHORTER_THAN_INTERVAL + 2;

        let renewed_expiry = Utc::now() + chrono::Duration::seconds(120);
        let client = ScriptedClient::new(
            std::iter::repeat_n(Reply::FailRetryably, HEARTBEAT_FAILURES),
            Reply::Renew(Some(renewed_expiry)),
        );
        let lease = lease_expiring_in(INTERVAL);
        let heartbeats = spawn_delivery_heartbeats(&client, lease.clone());

        // Waiting for the heartbeat after the renewal ensures the renewal has been recorded.
        timeout(INTERVAL * 10, client.wait_for_calls(HEARTBEAT_FAILURES + 2))
            .await
            .expect("delivery heartbeats should continue past the lease deadline");
        heartbeats.abort();

        let past_lease = assert_floored_then_interval(&client.call_times());
        assert!(past_lease >= 2, "expected heartbeats past the lease, got {past_lease}");
        assert_eq!(lease.expires_at(), Some(renewed_expiry));
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeat_attempt_is_abandoned_after_one_interval() {
        // A renewal leaves far more than one interval of lease when the next attempt hangs.
        let renewed_expiry = Utc::now() + chrono::Duration::seconds(300);
        let client = ScriptedClient::new(
            [Reply::Renew(Some(renewed_expiry)), Reply::Hang],
            Reply::FailRetryably,
        );
        let heartbeats = spawn_delivery_heartbeats(&client, ClaimLease::default());

        timeout(INTERVAL * 10, client.wait_for_calls(3))
            .await
            .expect("delivery heartbeats should retry after a hung attempt");
        assert!(!heartbeats.is_finished(), "delivery heartbeats stopped after a hung attempt");
        heartbeats.abort();

        // One interval until the hung attempt is abandoned, then one interval before the retry.
        assert_gaps(&client.call_times()[1..], INTERVAL * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_heartbeats_with_expired_lease_pace_at_interval() {
        const HEARTBEATS: usize = 3;

        let client = ScriptedClient::new([], Reply::FailRetryably);
        let started = Instant::now();
        let heartbeats = spawn_delivery_heartbeats(
            &client,
            ClaimLease::new(Some(Utc::now() - chrono::Duration::seconds(1))),
        );

        // A zero-delay regression reaches the count without advancing paused time, so the wait
        // returns at once and the gap assertions fail instead of the test hanging.
        timeout(INTERVAL * (HEARTBEATS as u32 + 1), client.wait_for_calls(HEARTBEATS))
            .await
            .expect("delivery heartbeats should continue after the lease expired");
        heartbeats.abort();

        let mut times = vec![started];
        times.extend(client.call_times());
        assert_gaps(&times, INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_renewal_stops_when_budget_runs_out() {
        const SHORT_INTERVAL: Duration = Duration::from_secs(1);
        const BUDGET: Duration = Duration::from_secs(5);

        let client = ScriptedClient::new([], Reply::Renew(None));

        let stop = timeout(
            BUDGET * 2,
            WorkerHeartbeat::renew_during_delivery(
                &ProofSubmitter::new(client.clone()),
                &claim(),
                WorkerHeartbeatConfig::new(SHORT_INTERVAL, 0),
                &ClaimLease::default(),
                BUDGET,
            ),
        )
        .await
        .expect("renewal should stop when its budget runs out");

        assert!(matches!(stop, DeliveryRenewalStop::BudgetExhausted), "got {stop:?}");
        assert!(!client.call_times().is_empty(), "expected renewals within the budget");
    }
}
