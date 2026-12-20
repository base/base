use std::time::Duration;

use base_prover_service_db::{
    ApiProofType, FailExpiredProofJobs, ProofJob, ProofRequestRepo, ProofTypeQueueStats,
    PruneTerminalProofRequests,
};
use tokio::time::sleep;
use tracing::{error, info, warn};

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

/// Metric name for worker queue depth by proof type and state.
const WORKER_QUEUE_DEPTH: &str = "prover_service.worker_queue_depth";
/// Metric name for the age in seconds of the oldest pending job by proof type.
const WORKER_QUEUE_OLDEST_PENDING_AGE_SECONDS: &str =
    "prover_service.worker_queue_oldest_pending_age_seconds";

/// All protocol proof types emitted for queue health gauges so empty queues reset to zero.
const ALL_API_PROOF_TYPES: [ApiProofType; 3] =
    [ApiProofType::Compressed, ApiProofType::SnarkPlonk, ApiProofType::Tee];

/// Background worker that maintains the worker queue.
///
/// Each poll tick reaps expired worker claims past their reclaim budget, prunes
/// terminal proof requests older than the configured retention window, and emits
/// queue health gauges by proof type.
#[derive(Debug, Clone)]
pub struct StatusPoller {
    repo: ProofRequestRepo,
    poll_interval_secs: u64,
    worker_queue: WorkerQueueConfig,
    expired_claim_error_message: String,
    retention: Option<Duration>,
    prune_batch_size: u32,
}

impl StatusPoller {
    /// Default retention window for terminal proof requests (30 days).
    pub const DEFAULT_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

    /// Default maximum number of terminal proof requests pruned per poll tick.
    pub const DEFAULT_PRUNE_BATCH_SIZE: u32 = 100;

    /// Creates a status poller (`poll_interval_secs=<secs>`) with the given worker queue tuning.
    ///
    /// `_stuck_timeout_mins` and `_max_proof_retries` are retained for signature compatibility.
    pub fn new(
        repo: ProofRequestRepo,
        poll_interval_secs: u64,
        _stuck_timeout_mins: i32,
        _max_proof_retries: i32,
        worker_queue: WorkerQueueConfig,
    ) -> Self {
        let expired_claim_error_message = format!(
            "Worker claim expired after exhausting {} attempts",
            worker_queue.reclaim_attempts
        );

        Self {
            repo,
            poll_interval_secs,
            worker_queue,
            expired_claim_error_message,
            retention: Some(Self::DEFAULT_RETENTION),
            prune_batch_size: Self::DEFAULT_PRUNE_BATCH_SIZE,
        }
    }

    /// Override the retention window for pruning terminal proof requests (`None` disables pruning).
    pub const fn with_retention(mut self, retention: Option<Duration>) -> Self {
        self.retention = retention;
        self
    }

    /// Override the maximum number of terminal proof requests pruned per poll tick.
    pub const fn with_prune_batch_size(mut self, batch_size: u32) -> Self {
        self.prune_batch_size = batch_size;
        self
    }

    /// Run the status poller in a loop
    pub async fn run(&self) {
        info!(poll_interval_secs = self.poll_interval_secs, "Starting status poller");

        loop {
            if let Err(e) = self.poll_once().await {
                error!(error = %e, "Status poll failed");
            }

            sleep(Duration::from_secs(self.poll_interval_secs)).await;
        }
    }

    async fn poll_once(&self) -> anyhow::Result<()> {
        self.reap_expired_claims().await;
        self.prune_terminal_requests().await;
        self.record_queue_health().await;

        Ok(())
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

    /// Prune a bounded batch of terminal proof requests older than `self.retention`.
    async fn prune_terminal_requests(&self) {
        let Some(retention) = self.retention else {
            return;
        };

        let result = self
            .repo
            .prune_terminal_proof_requests(PruneTerminalProofRequests {
                retention_seconds: retention.as_secs(),
                batch_size: self.prune_batch_size,
            })
            .await;

        match result {
            Ok(deleted) if deleted > 0 => {
                info!(
                    deleted,
                    retention_secs = retention.as_secs(),
                    "Pruned expired terminal proof requests"
                );
            }
            Ok(_) => {}
            Err(e) => error!(error = %e, "Failed to prune expired terminal proof requests"),
        }
    }

    /// Query active queue counts and oldest queued age, then update Prometheus/Datadog gauges.
    async fn record_queue_health(&self) {
        match self.repo.get_worker_queue_stats().await {
            Ok(stats) => Self::emit_queue_health_gauges(&stats),
            Err(e) => error!(error = %e, "Failed to query worker queue health stats"),
        }
    }

    /// Emit queue-depth and oldest-pending-age gauges for every protocol proof type.
    fn emit_queue_health_gauges(stats: &[ProofTypeQueueStats]) {
        for api_proof_type in ALL_API_PROOF_TYPES {
            let proof_type = metrics::api_proof_type_label(api_proof_type);
            let entry = stats.iter().find(|entry| entry.api_proof_type == api_proof_type);

            let pending = entry.map_or(0, |s| s.pending_count);
            let claimed = entry.map_or(0, |s| s.active_claimed_count);
            let expired = entry.map_or(0, |s| s.expired_claimed_count);
            let oldest_age = entry.and_then(|s| s.oldest_pending_age_seconds).unwrap_or(0.0);

            ::metrics::gauge!(
                WORKER_QUEUE_DEPTH,
                "proof_type" => proof_type,
                "state" => "pending",
            )
            .set(pending as f64);
            ::metrics::gauge!(
                WORKER_QUEUE_DEPTH,
                "proof_type" => proof_type,
                "state" => "claimed",
            )
            .set(claimed as f64);
            ::metrics::gauge!(
                WORKER_QUEUE_DEPTH,
                "proof_type" => proof_type,
                "state" => "expired",
            )
            .set(expired as f64);
            ::metrics::gauge!(
                WORKER_QUEUE_OLDEST_PENDING_AGE_SECONDS,
                "proof_type" => proof_type,
            )
            .set(oldest_age);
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
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use sqlx::postgres::PgPoolOptions;

    use super::*;

    fn find_gauge(
        snapshot: &[(
            metrics_util::CompositeKey,
            Option<::metrics::Unit>,
            Option<::metrics::SharedString>,
            DebugValue,
        )],
        name: &str,
        expected_labels: &[(&str, &str)],
    ) -> Option<f64> {
        snapshot.iter().find_map(|(ck, _, _, value)| {
            if ck.kind() != MetricKind::Gauge || ck.key().name() != name {
                return None;
            }
            for &(k, v) in expected_labels {
                if !ck.key().labels().any(|label| label.key() == k && label.value() == v) {
                    return None;
                }
            }
            match value {
                DebugValue::Gauge(value) => Some(value.into_inner()),
                _ => None,
            }
        })
    }

    #[test]
    fn queue_health_gauges_emit_counts_and_zero_missing_proof_types() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let stats = [ProofTypeQueueStats {
            api_proof_type: ApiProofType::Tee,
            pending_count: 4,
            active_claimed_count: 2,
            expired_claimed_count: 1,
            oldest_pending_age_seconds: Some(125.5),
        }];

        ::metrics::with_local_recorder(&recorder, || {
            StatusPoller::emit_queue_health_gauges(&stats);
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(
            find_gauge(
                &snapshot,
                WORKER_QUEUE_DEPTH,
                &[("proof_type", "tee"), ("state", "pending")]
            ),
            Some(4.0)
        );
        assert_eq!(
            find_gauge(
                &snapshot,
                WORKER_QUEUE_DEPTH,
                &[("proof_type", "tee"), ("state", "claimed")]
            ),
            Some(2.0)
        );
        assert_eq!(
            find_gauge(
                &snapshot,
                WORKER_QUEUE_DEPTH,
                &[("proof_type", "tee"), ("state", "expired")]
            ),
            Some(1.0)
        );
        assert_eq!(
            find_gauge(
                &snapshot,
                WORKER_QUEUE_OLDEST_PENDING_AGE_SECONDS,
                &[("proof_type", "tee")]
            ),
            Some(125.5)
        );

        for proof_type in ["compressed", "snark_plonk"] {
            for state in ["pending", "claimed", "expired"] {
                assert_eq!(
                    find_gauge(
                        &snapshot,
                        WORKER_QUEUE_DEPTH,
                        &[("proof_type", proof_type), ("state", state)]
                    ),
                    Some(0.0)
                );
            }
            assert_eq!(
                find_gauge(
                    &snapshot,
                    WORKER_QUEUE_OLDEST_PENDING_AGE_SECONDS,
                    &[("proof_type", proof_type)]
                ),
                Some(0.0)
            );
        }
    }

    #[tokio::test]
    async fn retention_defaults_to_thirty_days_and_supports_override() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/prover")
            .expect("lazy pool should parse url");
        let repo = ProofRequestRepo::new(pool);

        let poller = StatusPoller::new(repo, 30, 10, 3, WorkerQueueConfig::default());
        assert_eq!(poller.retention, Some(StatusPoller::DEFAULT_RETENTION));
        assert_eq!(poller.prune_batch_size, StatusPoller::DEFAULT_PRUNE_BATCH_SIZE);

        let disabled = poller.clone().with_retention(None);
        assert_eq!(disabled.retention, None);

        let custom =
            poller.with_retention(Some(Duration::from_secs(86_400))).with_prune_batch_size(50);
        assert_eq!(custom.retention, Some(Duration::from_secs(86_400)));
        assert_eq!(custom.prune_batch_size, 50);
    }
}
