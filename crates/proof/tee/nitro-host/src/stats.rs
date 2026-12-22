//! Periodic and post-prove enclave memory and prove-job telemetry reporting.

use std::{sync::Arc, time::Duration};

use base_proof_tee_nitro_enclave::{EnclaveClient, EnclaveLinkError, EnclaveStats};
use tokio::{
    runtime::Handle,
    sync::Semaphore,
    task::JoinSet,
    time::{MissedTickBehavior, interval},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::NitroHostMetrics;

/// Default interval between periodic enclave stats polls.
pub const DEFAULT_ENCLAVE_STATS_INTERVAL: Duration = Duration::from_secs(30);

/// Why an enclave stats poll was triggered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatsTrigger {
    /// Initial poll when the host starts.
    Startup,
    /// Scheduled periodic poll.
    Periodic,
    /// Poll after an enclave prove attempt finished, failed, or was cancelled.
    AfterProve,
}

impl StatsTrigger {
    /// Stable lowercase label used in structured logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Periodic => "periodic",
            Self::AfterProve => "after_prove",
        }
    }
}

/// Polls configured enclaves for [`EnclaveStats`] and emits structured logs and Prometheus metrics.
#[derive(Debug)]
pub struct EnclaveStatsReporter;

impl EnclaveStatsReporter {
    /// Poll all `enclave_clients` concurrently on startup and every `poll_interval` until `cancel`
    /// fires. A zero `poll_interval` falls back to [`DEFAULT_ENCLAVE_STATS_INTERVAL`].
    pub async fn run_until_cancelled(
        enclave_clients: Vec<Arc<EnclaveClient>>,
        poll_interval: Duration,
        cancel: CancellationToken,
    ) {
        if enclave_clients.is_empty() {
            cancel.cancelled().await;
            return;
        }

        #[cfg(feature = "metrics")]
        {
            static DESCRIBE: std::sync::Once = std::sync::Once::new();
            DESCRIBE.call_once(NitroHostMetrics::describe);
        }

        Self::poll_all(&enclave_clients, StatsTrigger::Startup, &cancel).await;
        if cancel.is_cancelled() {
            return;
        }

        let poll_interval =
            if poll_interval.is_zero() { DEFAULT_ENCLAVE_STATS_INTERVAL } else { poll_interval };
        let mut ticker = interval(poll_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // Consume the immediate first tick because we just ran the Startup poll.
        ticker.tick().await;

        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = ticker.tick() => {
                    Self::poll_all(&enclave_clients, StatsTrigger::Periodic, &cancel).await;
                }
            }
        }
    }

    async fn poll_all(
        enclave_clients: &[Arc<EnclaveClient>],
        trigger: StatsTrigger,
        cancel: &CancellationToken,
    ) {
        let mut tasks = JoinSet::new();
        for (enclave_index, enclave_client) in enclave_clients.iter().enumerate() {
            let enclave_client = Arc::clone(enclave_client);
            tasks.spawn(async move {
                Self::report(enclave_index, &enclave_client, trigger, false).await;
            });
        }

        loop {
            tokio::select! {
                () = cancel.cancelled() => {
                    tasks.abort_all();
                    return;
                }
                joined = tasks.join_next() => {
                    if joined.is_none() {
                        return;
                    }
                }
            }
        }
    }

    /// Query one enclave and record its snapshot (or log the failure).
    ///
    /// When `warn_on_error` is `true`, failures log at `WARN`; otherwise they log at `DEBUG` so
    /// periodic polls and successful-proof snapshots against older enclave images during mixed
    /// rollouts do not spam warnings.
    pub async fn report(
        enclave_index: usize,
        enclave_client: &EnclaveClient,
        trigger: StatsTrigger,
        warn_on_error: bool,
    ) {
        let result = enclave_client.stats().await;
        Self::report_result(
            enclave_index,
            enclave_client.vsock_cid(),
            trigger,
            warn_on_error,
            result,
        );
    }

    /// Log and record Prometheus metrics for a completed stats RPC result.
    pub fn report_result(
        enclave_index: usize,
        cid: Option<u32>,
        trigger: StatsTrigger,
        warn_on_error: bool,
        result: Result<EnclaveStats, EnclaveLinkError>,
    ) {
        let enclave_label = enclave_index.to_string();
        match result {
            Ok(stats) => {
                NitroHostMetrics::record(&enclave_label, &stats);
                info!(
                    enclave_index,
                    cid,
                    trigger = trigger.as_str(),
                    mem_total_kb = stats.mem_total_kb,
                    mem_free_kb = stats.mem_free_kb,
                    mem_available_kb = stats.mem_available_kb,
                    slab_kb = stats.slab_kb,
                    sunreclaim_kb = stats.sunreclaim_kb,
                    vm_rss_kb = stats.vm_rss_kb,
                    vm_hwm_kb = stats.vm_hwm_kb,
                    rss_anon_kb = stats.rss_anon_kb,
                    threads = stats.threads,
                    active_connections = stats.active_connections,
                    prove_jobs_started = stats.prove_jobs_started,
                    prove_jobs_finished = stats.prove_jobs_finished,
                    in_flight_proves = stats.in_flight_proves(),
                    uptime_secs = stats.uptime_secs,
                    "enclave stats"
                );
            }
            Err(error) => {
                NitroHostMetrics::enclave_stats_errors_total(enclave_label).increment(1);
                if warn_on_error {
                    warn!(
                        enclave_index,
                        cid,
                        trigger = trigger.as_str(),
                        error = %error,
                        "enclave stats unavailable"
                    );
                } else {
                    debug!(
                        enclave_index,
                        cid,
                        trigger = trigger.as_str(),
                        error = %error,
                        "enclave stats unavailable"
                    );
                }
            }
        }
    }
}

/// RAII guard scoped to [`crate::NitroBackend::prove`] that dispatches a bounded,
/// shutdown-cancellable `after_prove` stats poll when dropped (including on cancellation).
#[derive(Debug)]
pub struct AfterProveReport {
    enclave_index: usize,
    enclave_client: Arc<EnclaveClient>,
    cancel: CancellationToken,
    inflight: Arc<Semaphore>,
    prove_succeeded: bool,
}

impl AfterProveReport {
    /// Create a new post-prove stats guard for `enclave_index`.
    #[must_use]
    pub const fn new(
        enclave_index: usize,
        enclave_client: Arc<EnclaveClient>,
        cancel: CancellationToken,
        inflight: Arc<Semaphore>,
    ) -> Self {
        Self { enclave_index, enclave_client, cancel, inflight, prove_succeeded: false }
    }

    /// Mark the prove call as successful so a stats error (for example against an older enclave
    /// image during a mixed rollout) logs at `DEBUG` rather than `WARN`.
    pub const fn mark_succeeded(&mut self) {
        self.prove_succeeded = true;
    }
}

impl Drop for AfterProveReport {
    fn drop(&mut self) {
        if self.cancel.is_cancelled() {
            return;
        }
        let Ok(permit) = Arc::clone(&self.inflight).try_acquire_owned() else {
            return;
        };
        let Ok(handle) = Handle::try_current() else {
            return;
        };

        let enclave_index = self.enclave_index;
        let enclave_client = Arc::clone(&self.enclave_client);
        let cancel = self.cancel.clone();
        let warn_on_error = !self.prove_succeeded;

        handle.spawn(async move {
            let _permit = permit;
            tokio::select! {
                () = cancel.cancelled() => {}
                () = EnclaveStatsReporter::report(
                    enclave_index,
                    &enclave_client,
                    StatsTrigger::AfterProve,
                    warn_on_error,
                ) => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        sync::Mutex,
    };

    use base_proof_tee_nitro_enclave::Server;

    use super::*;

    #[derive(Clone, Debug)]
    struct LogWriter(Arc<Mutex<Vec<u8>>>);
    static STATS_LOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    impl Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn capture_logs(f: impl FnOnce()) -> String {
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = LogWriter(Arc::clone(&output));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            f();
        });
        String::from_utf8(output.lock().unwrap().clone()).unwrap()
    }

    #[tokio::test]
    async fn report_result_logs_structured_fields_and_respects_warn_level() {
        let _guard = STATS_LOG_LOCK.lock().await;
        let ok_log = capture_logs(|| {
            EnclaveStatsReporter::report_result(
                2,
                Some(16),
                StatsTrigger::AfterProve,
                true,
                Ok(EnclaveStats {
                    mem_total_kb: Some(1024),
                    active_connections: 1,
                    prove_jobs_started: 3,
                    prove_jobs_finished: 3,
                    ..Default::default()
                }),
            );
        });
        assert!(ok_log.contains("INFO"), "{ok_log}");
        assert!(ok_log.contains("enclave_index=2"), "{ok_log}");
        assert!(ok_log.contains("cid=16"), "{ok_log}");
        assert!(ok_log.contains("trigger=\"after_prove\""), "{ok_log}");
        assert!(ok_log.contains("in_flight_proves=0"), "{ok_log}");

        let warn_log = capture_logs(|| {
            EnclaveStatsReporter::report_result(
                0,
                Some(16),
                StatsTrigger::AfterProve,
                true,
                Err(EnclaveLinkError::ConnectTimeout),
            );
        });
        assert!(warn_log.contains("WARN"), "{warn_log}");
        assert!(warn_log.contains("cid=16"), "{warn_log}");
        assert!(warn_log.contains("enclave stats unavailable"), "{warn_log}");

        let debug_log = capture_logs(|| {
            EnclaveStatsReporter::report_result(
                0,
                Some(16),
                StatsTrigger::AfterProve,
                false,
                Err(EnclaveLinkError::ConnectTimeout),
            );
        });
        assert!(debug_log.contains("DEBUG"), "{debug_log}");
        assert!(!debug_log.contains("WARN"), "{debug_log}");
        assert!(debug_log.contains("enclave stats unavailable"), "{debug_log}");
    }

    #[tokio::test]
    async fn reporter_polls_multiple_enclaves_and_stops_on_cancel() {
        let _guard = STATS_LOG_LOCK.lock().await;
        let clients = vec![
            Arc::new(EnclaveClient::in_process(Arc::new(Server::new_local().unwrap()))),
            Arc::new(EnclaveClient::in_process(Arc::new(Server::new_local().unwrap()))),
        ];
        let cancel = CancellationToken::new();
        let task = tokio::spawn(EnclaveStatsReporter::run_until_cancelled(
            clients,
            Duration::from_millis(20),
            cancel.clone(),
        ));

        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn after_prove_report_bounds_inflight_and_skips_when_cancelled() {
        let _guard = STATS_LOG_LOCK.lock().await;
        let client = Arc::new(EnclaveClient::in_process(Arc::new(Server::new_local().unwrap())));
        let inflight = Arc::new(Semaphore::new(1));

        // Cancelled token: drop must not acquire permit or spawn.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        drop(AfterProveReport::new(0, Arc::clone(&client), cancelled, Arc::clone(&inflight)));
        assert_eq!(inflight.available_permits(), 1);

        // Held permit: second drop must skip instead of spawning an unbounded task.
        let held = Arc::clone(&inflight).try_acquire_owned().unwrap();
        let active = CancellationToken::new();
        drop(AfterProveReport::new(0, Arc::clone(&client), active.clone(), Arc::clone(&inflight)));
        assert_eq!(inflight.available_permits(), 0);
        drop(held);

        // Normal drop: spawns a single task and releases the permit when stats finish.
        let mut guard =
            AfterProveReport::new(0, Arc::clone(&client), active, Arc::clone(&inflight));
        guard.mark_succeeded();
        drop(guard);
        assert_eq!(inflight.available_permits(), 0);

        tokio::time::timeout(Duration::from_secs(1), async {
            while inflight.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
}
