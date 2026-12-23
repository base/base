//! Structured metrics for the ZK prover host worker.
//!
//! All metric labels use strictly bounded, low-cardinality enum values (stage, backend, outcome)
//! and never include session IDs, block numbers, or raw error strings.

use std::time::Duration;

use base_prover_service_protocol::{SessionType, ZkBackend};

base_metrics::define_metrics! {
    base_zk_host,
    struct = ZkHostMetrics,

    #[describe("Duration of a ZK proving stage in seconds")]
    #[label(name = "stage", default = ["stark", "snark"])]
    #[label(name = "backend", default = ["dry_run", "cluster", "network"])]
    stage_duration_seconds: histogram,

    #[describe("Total backend session polls by stage, backend, and outcome")]
    #[label(name = "stage", default = ["stark", "snark"])]
    #[label(name = "backend", default = ["dry_run", "cluster", "network"])]
    #[label(name = "outcome", default = ["running", "completed", "failed", "not_found", "error"])]
    stage_polls_total: counter,

    #[describe("Total transient backend poll errors encountered")]
    #[label(name = "stage", default = ["stark", "snark"])]
    #[label(name = "backend", default = ["dry_run", "cluster", "network"])]
    poll_errors_total: counter,

    #[describe("Total transient backend RPC poll retries inside a backend client")]
    #[label(name = "backend", default = ["cluster", "network"])]
    backend_poll_retries_total: counter,

    #[describe("Total backend proof submit attempts by stage, backend, and outcome")]
    #[label(name = "stage", default = ["stark", "snark"])]
    #[label(name = "backend", default = ["dry_run", "cluster", "network"])]
    #[label(name = "outcome", default = ["succeeded", "failed"])]
    backend_submit_total: counter,

    #[describe("Total backend proof download attempts by stage, backend, and outcome")]
    #[label(name = "stage", default = ["stark", "snark"])]
    #[label(name = "backend", default = ["dry_run", "cluster", "network"])]
    #[label(name = "outcome", default = ["succeeded", "failed"])]
    backend_download_total: counter,

    #[describe("Total backend session cancellation attempts by stage, backend, and outcome")]
    #[label(name = "stage", default = ["stark", "snark"])]
    #[label(name = "backend", default = ["dry_run", "cluster", "network"])]
    #[label(name = "outcome", default = ["succeeded", "failed"])]
    backend_cancellations_total: counter,

    #[describe("Total backend session cancellation sweeps that timed out")]
    #[label(name = "backend", default = ["dry_run", "cluster", "network"])]
    backend_cancellation_timeouts_total: counter,

    #[describe("Total claimed ZK jobs abandoned after terminal backend failure by backend and outcome")]
    #[label(name = "backend", default = ["dry_run", "cluster", "network"])]
    #[label(name = "outcome", default = ["succeeded", "failed"])]
    abandoned_claims_total: counter,
}

impl ZkHostMetrics {
    /// Stage label for STARK range proof generation.
    pub const STAGE_STARK: &'static str = "stark";
    /// Stage label for SNARK aggregation proof generation.
    pub const STAGE_SNARK: &'static str = "snark";

    /// Outcome label for a successful operation.
    pub const OUTCOME_SUCCEEDED: &'static str = "succeeded";
    /// Outcome label for a failed operation.
    pub const OUTCOME_FAILED: &'static str = "failed";

    /// Poll outcome label when the backend session is still running.
    pub const POLL_OUTCOME_RUNNING: &'static str = "running";
    /// Poll outcome label when the backend session completed.
    pub const POLL_OUTCOME_COMPLETED: &'static str = "completed";
    /// Poll outcome label when the backend session failed.
    pub const POLL_OUTCOME_FAILED: &'static str = "failed";
    /// Poll outcome label when the backend session was not found.
    pub const POLL_OUTCOME_NOT_FOUND: &'static str = "not_found";
    /// Poll outcome label when polling returned a transient error.
    pub const POLL_OUTCOME_ERROR: &'static str = "error";

    /// Returns the bounded stage label for `session_type`.
    pub const fn stage_label(session_type: SessionType) -> &'static str {
        match session_type {
            SessionType::Stark => Self::STAGE_STARK,
            SessionType::Snark => Self::STAGE_SNARK,
        }
    }

    /// Returns the bounded backend label for `backend`.
    pub const fn backend_label(backend: ZkBackend) -> &'static str {
        backend.as_str()
    }

    /// Returns the bounded binary outcome label for `succeeded`.
    pub const fn outcome_label(succeeded: bool) -> &'static str {
        if succeeded { Self::OUTCOME_SUCCEEDED } else { Self::OUTCOME_FAILED }
    }

    /// Records the wall-clock duration of one proving stage.
    pub fn record_stage_duration(
        session_type: SessionType,
        backend: ZkBackend,
        duration: Duration,
    ) {
        Self::stage_duration_seconds(Self::stage_label(session_type), Self::backend_label(backend))
            .record(duration.as_secs_f64());
    }

    /// Records one backend session poll observation.
    pub fn record_stage_poll(session_type: SessionType, backend: ZkBackend, outcome: &'static str) {
        Self::stage_polls_total(
            Self::stage_label(session_type),
            Self::backend_label(backend),
            outcome,
        )
        .increment(1);
    }

    /// Records a transient backend poll error.
    pub fn record_poll_error(session_type: SessionType, backend: ZkBackend) {
        Self::poll_errors_total(Self::stage_label(session_type), Self::backend_label(backend))
            .increment(1);
    }

    /// Records a transient backend RPC poll retry performed inside a backend client.
    pub fn record_backend_poll_retry(backend: ZkBackend) {
        Self::backend_poll_retries_total(Self::backend_label(backend)).increment(1);
    }

    /// Records the outcome of a backend proof submission.
    pub fn record_backend_submit(session_type: SessionType, backend: ZkBackend, succeeded: bool) {
        Self::backend_submit_total(
            Self::stage_label(session_type),
            Self::backend_label(backend),
            Self::outcome_label(succeeded),
        )
        .increment(1);
    }

    /// Records the outcome of a backend proof download.
    pub fn record_backend_download(session_type: SessionType, backend: ZkBackend, succeeded: bool) {
        Self::backend_download_total(
            Self::stage_label(session_type),
            Self::backend_label(backend),
            Self::outcome_label(succeeded),
        )
        .increment(1);
    }

    /// Records the outcome of a backend session cancellation attempt.
    pub fn record_backend_cancellation(
        session_type: SessionType,
        backend: ZkBackend,
        succeeded: bool,
    ) {
        Self::backend_cancellations_total(
            Self::stage_label(session_type),
            Self::backend_label(backend),
            Self::outcome_label(succeeded),
        )
        .increment(1);
    }

    /// Records a timed-out backend session cancellation sweep.
    pub fn record_backend_cancellation_timeout(backend: ZkBackend) {
        Self::backend_cancellation_timeouts_total(Self::backend_label(backend)).increment(1);
    }

    /// Records the outcome of abandoning a claimed ZK job after terminal backend failure.
    pub fn record_abandoned_claim(backend: ZkBackend, succeeded: bool) {
        Self::abandoned_claims_total(Self::backend_label(backend), Self::outcome_label(succeeded))
            .increment(1);
    }
}

#[cfg(all(test, feature = "metrics"))]
mod tests {
    use std::time::Duration;

    use base_prover_service_protocol::{SessionType, ZkBackend};
    use metrics_util::{
        CompositeKey, MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::ZkHostMetrics;

    type SnapshotEntry =
        (CompositeKey, Option<metrics::Unit>, Option<metrics::SharedString>, DebugValue);

    fn counter_value(
        snapshot: &[SnapshotEntry],
        name: &str,
        expected_labels: &[(&str, &str)],
    ) -> Option<u64> {
        snapshot.iter().find_map(|(ck, _, _, value)| {
            if ck.kind() != MetricKind::Counter || ck.key().name() != name {
                return None;
            }
            let matches_all = expected_labels.iter().all(|(k, v)| {
                ck.key().labels().any(|label| label.key() == *k && label.value() == *v)
            });
            if !matches_all {
                return None;
            }
            match value {
                DebugValue::Counter(v) => Some(*v),
                _ => None,
            }
        })
    }

    fn has_histogram(
        snapshot: &[SnapshotEntry],
        name: &str,
        expected_labels: &[(&str, &str)],
    ) -> bool {
        snapshot.iter().any(|(ck, _, _, value)| {
            ck.kind() == MetricKind::Histogram
                && ck.key().name() == name
                && expected_labels.iter().all(|(k, v)| {
                    ck.key().labels().any(|label| label.key() == *k && label.value() == *v)
                })
                && matches!(value, DebugValue::Histogram(samples) if !samples.is_empty())
        })
    }

    #[test]
    fn init_registers_default_zeroed_series() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            ZkHostMetrics::init();
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.stage_polls_total",
                &[("stage", "stark"), ("backend", "cluster"), ("outcome", "running")],
            ),
            Some(0),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.poll_errors_total",
                &[("stage", "snark"), ("backend", "network")],
            ),
            Some(0),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.abandoned_claims_total",
                &[("backend", "cluster"), ("outcome", "succeeded")],
            ),
            Some(0),
        );
    }

    #[test]
    fn recording_helpers_emit_expected_bounded_labels() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            ZkHostMetrics::record_stage_duration(
                SessionType::Stark,
                ZkBackend::Cluster,
                Duration::from_millis(250),
            );
            ZkHostMetrics::record_stage_poll(
                SessionType::Stark,
                ZkBackend::Cluster,
                ZkHostMetrics::POLL_OUTCOME_RUNNING,
            );
            ZkHostMetrics::record_poll_error(SessionType::Snark, ZkBackend::Network);
            ZkHostMetrics::record_backend_poll_retry(ZkBackend::Cluster);
            ZkHostMetrics::record_backend_submit(SessionType::Stark, ZkBackend::Cluster, true);
            ZkHostMetrics::record_backend_download(SessionType::Snark, ZkBackend::Network, false);
            ZkHostMetrics::record_backend_cancellation(
                SessionType::Stark,
                ZkBackend::Cluster,
                true,
            );
            ZkHostMetrics::record_backend_cancellation_timeout(ZkBackend::Network);
            ZkHostMetrics::record_abandoned_claim(ZkBackend::Cluster, true);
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
                "base_zk_host.stage_polls_total",
                &[("stage", "stark"), ("backend", "cluster"), ("outcome", "running")],
            ),
            Some(1),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.poll_errors_total",
                &[("stage", "snark"), ("backend", "network")],
            ),
            Some(1),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.backend_poll_retries_total",
                &[("backend", "cluster")],
            ),
            Some(1),
        );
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
                "base_zk_host.backend_download_total",
                &[("stage", "snark"), ("backend", "network"), ("outcome", "failed")],
            ),
            Some(1),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.backend_cancellations_total",
                &[("stage", "stark"), ("backend", "cluster"), ("outcome", "succeeded")],
            ),
            Some(1),
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_zk_host.backend_cancellation_timeouts_total",
                &[("backend", "network")],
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
}
