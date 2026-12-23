use std::time::Duration;

use base_prover_service_db::{
    ClaimProofJob, FailExpiredProofJobs, ProofJob, ProofRequestRepo, RetryOutcome,
};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, error, info, info_span, warn};

use crate::metrics;

/// Server-side worker queue tuning shared by worker claims and the expired-claim reaper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerQueueConfig {
    /// Reclaim budget: an expired claim is failed once `attempt >= reclaim_attempts`.
    pub reclaim_attempts: u32,
    /// Maximum expired claims to fail per poll tick.
    pub reaper_batch_size: u32,
    /// Base cooldown in seconds before the worker that abandoned a job may claim
    /// it again; doubles with each attempt up to
    /// [`base_prover_service_db::ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS`]. `0` disables the cooldown.
    pub abandon_cooldown_base_seconds: u32,
}

impl WorkerQueueConfig {
    /// Default for [`Self::abandon_cooldown_base_seconds`].
    pub const DEFAULT_ABANDON_COOLDOWN_BASE_SECONDS: u32 = 30;

    /// Validates worker-queue tuning invariants without panicking.
    ///
    /// # Errors
    ///
    /// Returns a static message describing the violated bound.
    pub const fn validate(&self) -> Result<(), &'static str> {
        if self.reclaim_attempts == 0 {
            return Err("worker_queue.reclaim_attempts must be greater than 0");
        }
        if self.reaper_batch_size == 0 {
            return Err("worker_queue.reaper_batch_size must be greater than 0");
        }
        if self.abandon_cooldown_base_seconds > ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS {
            return Err("worker_queue.abandon_cooldown_base_seconds exceeds maximum");
        }
        Ok(())
    }
}

impl Default for WorkerQueueConfig {
    fn default() -> Self {
        Self {
            reclaim_attempts: 5,
            reaper_batch_size: 100,
            abandon_cooldown_base_seconds: Self::DEFAULT_ABANDON_COOLDOWN_BASE_SECONDS,
        }
    }
}

/// Background worker that maintains the worker queue.
///
/// The poller detects stale queued requests and expired worker claims, then
/// retries or fails them according to the configured retry/reclaim budgets.
#[derive(Debug, Clone)]
pub struct StatusPoller {
    repo: ProofRequestRepo,
    poll_interval_secs: u64,
    stuck_timeout_mins: i32,
    max_proof_retries: i32,
    worker_queue: WorkerQueueConfig,
    expired_claim_error_message: String,
}

impl StatusPoller {
    /// Creates a status poller (`poll_interval_secs=<secs>`, `stuck_timeout_mins=<mins>`,
    /// `max_proof_retries=<n>`) with the given worker queue tuning.
    pub fn new(
        repo: ProofRequestRepo,
        poll_interval_secs: u64,
        stuck_timeout_mins: i32,
        max_proof_retries: i32,
        worker_queue: WorkerQueueConfig,
    ) -> Self {
        let expired_claim_error_message = format!(
            "Worker claim expired after exhausting {} attempts",
            worker_queue.reclaim_attempts
        );

        Self {
            repo,
            poll_interval_secs,
            stuck_timeout_mins,
            max_proof_retries,
            worker_queue,
            expired_claim_error_message,
        }
    }

    /// Run the status poller until `cancel` is triggered.
    pub async fn run(&self, cancel: CancellationToken) {
        info!(poll_interval_secs = self.poll_interval_secs, "Starting status poller");

        loop {
            if cancel.run_until_cancelled(self.poll_once()).await.is_none() {
                break;
            }
            if cancel
                .run_until_cancelled(sleep(Duration::from_secs(self.poll_interval_secs)))
                .await
                .is_none()
            {
                break;
            }
        }

        info!("Status poller stopped");
    }

    async fn poll_once(&self) {
        let stuck_requests = match self.repo.get_stuck_requests(self.stuck_timeout_mins).await {
            Ok(requests) => requests,
            Err(e) => {
                error!(error = %e, "Status poll failed");
                return;
            }
        };

        if !stuck_requests.is_empty() {
            info!(
                count = stuck_requests.len(),
                stuck_timeout_mins = self.stuck_timeout_mins,
                "Found stuck proof requests"
            );

            for request in stuck_requests {
                let span = info_span!(
                    "prover.stuck_request",
                    proof_request_id = %request.id,
                    status = %request.status,
                    retry_count = request.retry_count,
                );
                let proof_type_label = metrics::api_proof_type_label(request.api_proof_type);

                let error_msg = format!(
                    "Request stuck in {} state for {}+ minutes",
                    request.status, self.stuck_timeout_mins
                );

                match self
                    .repo
                    .retry_or_fail_stuck_request(request.id, self.max_proof_retries, &error_msg)
                    .instrument(span)
                    .await
                {
                    Ok(RetryOutcome::Retried) => {
                        info!(
                            proof_request_id = %request.id,
                            retry_count = request.retry_count + 1,
                            max_retries = self.max_proof_retries,
                            "Retrying stuck request"
                        );
                        metrics::inc_retried_requests(proof_type_label);
                    }
                    Ok(RetryOutcome::PermanentlyFailed(job)) => {
                        error!(
                            proof_request_id = %request.id,
                            retry_count = request.retry_count,
                            "Permanently failing stuck request — max retries exceeded"
                        );
                        metrics::inc_stuck_requests(proof_type_label);
                        metrics::record_terminal_proof_job(metrics::PROOF_STATUS_FAILED, &job);
                    }
                    Ok(RetryOutcome::Skipped) => {
                        warn!(
                            proof_request_id = %request.id,
                            "Stuck request no longer eligible for retry"
                        );
                    }
                    Err(e) => {
                        error!(
                            proof_request_id = %request.id,
                            error = %e,
                            "Failed to retry/fail stuck request"
                        );
                    }
                }
            }
        }

        self.reap_expired_claims().await;
    }

    /// Fail claimed jobs whose lock expired after exhausting the reclaim budget.
    async fn reap_expired_claims(&self) {
        let result = self
            .repo
            .fail_expired_proof_jobs(FailExpiredProofJobs {
                max_attempts: self.worker_queue.reclaim_attempts,
                batch_size: self.worker_queue.reaper_batch_size,
                error_message: &self.expired_claim_error_message,
            })
            .await;

        match result {
            Ok(failed) if !failed.is_empty() => {
                warn!(count = failed.len(), "Failed expired worker claims past reclaim budget");
                Self::record_reaped_jobs("expired_exhausted", &failed);
            }
            Ok(_) => {}
            Err(e) => error!(error = %e, "Failed to reap expired worker claims"),
        }
    }

    /// Emit terminal-failure metrics for a batch of reaped jobs.
    fn record_reaped_jobs(reason: &str, jobs: &[ProofJob]) {
        for job in jobs {
            let proof_type = metrics::api_proof_type_label(job.api_proof_type);
            metrics::inc_worker_jobs_failed(reason, proof_type);
            metrics::record_terminal_proof_job(metrics::PROOF_STATUS_FAILED, job);
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlx::{
        PgPool,
        postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
    };
    use tokio::{net::TcpListener, sync::oneshot};

    use super::*;

    #[tokio::test]
    async fn run_exits_immediately_when_cancelled() {
        let pool = PgPool::connect_lazy_with(PgConnectOptions::new());
        let repo = ProofRequestRepo::new(pool);
        let poller = StatusPoller::new(repo, 30, 10, 3, WorkerQueueConfig::default());

        let cancel = CancellationToken::new();
        cancel.cancel();

        tokio::time::timeout(Duration::from_secs(1), poller.run(cancel))
            .await
            .expect("pre-cancelled poller should return immediately");
    }

    #[tokio::test(start_paused = true)]
    async fn run_exits_promptly_when_cancelled_during_sleep() {
        let pool = PgPool::connect_lazy_with(PgConnectOptions::new());
        pool.close().await;
        let repo = ProofRequestRepo::new(pool);
        let poller = StatusPoller::new(repo, 3600, 10, 3, WorkerQueueConfig::default());

        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move { poller.run(task_cancel).await });

        // Advance past the first failing poll_once into the 3600s sleep and prove the task is
        // still sleeping before cancelling.
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert!(!handle.is_finished(), "poller should be waiting in its 3600s sleep interval");

        cancel.cancel();

        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("poller sleeping between ticks should wake promptly on cancel")
            .expect("poller task should not panic");
    }

    #[tokio::test]
    async fn run_exits_promptly_when_cancelled_during_stalled_db_query() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind blackhole listener");
        let addr = listener.local_addr().expect("read listener addr");
        let (connected_tx, connected_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept postgres connection");
            let _ = connected_tx.send(());
            std::future::pending::<()>().await;
        });

        let pool = PgPoolOptions::new().acquire_timeout(Duration::from_secs(30)).connect_lazy_with(
            PgConnectOptions::new_without_pgpass()
                .host("127.0.0.1")
                .port(addr.port())
                .ssl_mode(PgSslMode::Disable),
        );
        let repo = ProofRequestRepo::new(pool);
        let poller = StatusPoller::new(repo, 30, 10, 3, WorkerQueueConfig::default());

        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move { poller.run(task_cancel).await });

        tokio::time::timeout(Duration::from_secs(2), connected_rx)
            .await
            .expect("poller should start postgres handshake")
            .expect("accept task should notify");

        cancel.cancel();

        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("poller blocked on stalled postgres query should exit promptly on cancel")
            .expect("poller task should not panic");
        server.abort();
    }
}
