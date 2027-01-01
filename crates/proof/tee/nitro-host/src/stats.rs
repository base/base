//! Periodic and post-prove enclave memory and prove-job telemetry reporting.

use std::{sync::Arc, time::Duration};

use base_proof_tee_nitro_enclave::{EnclaveClient, EnclaveLinkError, EnclaveStats, TransportError};
use tokio::{
    runtime::Handle,
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::{MissedTickBehavior, interval},
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, warn};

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

/// Per-enclave telemetry target shared between periodic [`EnclaveStatsReporter`] polls and
/// post-prove [`AfterProveReport`] guards.
///
/// Serializes stats RPCs and gauge updates per enclave so concurrent periodic and `after_prove`
/// polls cannot overwrite newer snapshots with stale ones, bounds post-prove tasks to one in
/// flight, and tracks whether this enclave has ever answered `Stats` so mixed-version EOF/codec
/// errors stay at `DEBUG` only until the enclave is known to support `Stats`.
#[derive(Debug)]
pub struct EnclaveStatsTarget {
    enclave_index: usize,
    enclave_client: Arc<EnclaveClient>,
    poll_state: Mutex<bool>,
    after_prove_inflight: Arc<Semaphore>,
}

impl EnclaveStatsTarget {
    /// Create a new telemetry target for the enclave at `enclave_index`.
    #[must_use]
    pub fn new(enclave_index: usize, enclave_client: Arc<EnclaveClient>) -> Self {
        Self {
            enclave_index,
            enclave_client,
            poll_state: Mutex::new(false),
            after_prove_inflight: Arc::new(Semaphore::new(1)),
        }
    }

    /// Returns the zero-based enclave index used in logs and Prometheus labels.
    #[must_use]
    pub const fn enclave_index(&self) -> usize {
        self.enclave_index
    }

    /// Poll this enclave while holding its per-enclave serialization lock and record the result.
    ///
    /// When `warn_on_error` is `true`, all errors log at `WARN`. Otherwise, mixed-version EOF and
    /// frame decode errors log at `DEBUG` only before this enclave's first successful `Stats`
    /// response; connection failures, timeouts, and any post-success error always log at `WARN`.
    pub async fn poll(&self, trigger: StatsTrigger, warn_on_error: bool) {
        let mut seen_success = self.poll_state.lock().await;
        let result = self.enclave_client.stats().await;
        let previously_succeeded = *seen_success;
        if result.is_ok() {
            *seen_success = true;
        }
        EnclaveStatsReporter::report_result(
            self.enclave_index,
            self.enclave_client.vsock_cid(),
            trigger,
            warn_on_error,
            previously_succeeded,
            result,
        );
    }

    fn try_acquire_after_prove_permit(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.after_prove_inflight).try_acquire_owned().ok()
    }

    #[cfg(test)]
    fn after_prove_available_permits(&self) -> usize {
        self.after_prove_inflight.available_permits()
    }

    #[cfg(test)]
    async fn seen_success(&self) -> bool {
        *self.poll_state.lock().await
    }

    #[cfg(test)]
    async fn lock_poll(&self) -> tokio::sync::MutexGuard<'_, bool> {
        self.poll_state.lock().await
    }
}

/// Polls configured enclaves for [`EnclaveStats`] and emits structured logs and Prometheus metrics.
#[derive(Debug)]
pub struct EnclaveStatsReporter;

impl EnclaveStatsReporter {
    /// Poll all `targets` concurrently on startup and every `poll_interval` until `cancel` fires.
    /// A zero `poll_interval` falls back to [`DEFAULT_ENCLAVE_STATS_INTERVAL`].
    pub async fn run_until_cancelled(
        targets: Vec<Arc<EnclaveStatsTarget>>,
        poll_interval: Duration,
        cancel: CancellationToken,
    ) {
        if targets.is_empty() {
            cancel.cancelled().await;
            return;
        }

        #[cfg(feature = "metrics")]
        {
            static DESCRIBE: std::sync::Once = std::sync::Once::new();
            DESCRIBE.call_once(NitroHostMetrics::describe);
        }
        for target in &targets {
            NitroHostMetrics::init_enclave(&target.enclave_index().to_string());
        }

        Self::poll_all(&targets, StatsTrigger::Startup, &cancel).await;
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
                    Self::poll_all(&targets, StatsTrigger::Periodic, &cancel).await;
                }
            }
        }
    }

    async fn poll_all(
        targets: &[Arc<EnclaveStatsTarget>],
        trigger: StatsTrigger,
        cancel: &CancellationToken,
    ) {
        let mut tasks = JoinSet::new();
        for target in targets {
            let target = Arc::clone(target);
            tasks.spawn(async move {
                target.poll(trigger, false).await;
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

    fn is_mixed_version_error(error: &EnclaveLinkError) -> bool {
        match error {
            EnclaveLinkError::Frame(TransportError::Codec(_)) => true,
            EnclaveLinkError::Frame(TransportError::Io(io)) => {
                io.kind() == std::io::ErrorKind::UnexpectedEof
            }
            _ => false,
        }
    }

    /// Log and record Prometheus metrics for a completed stats RPC result.
    ///
    /// Errors log at `WARN` whenever `warn_on_error` is `true`, whenever `seen_success` is `true`
    /// (the enclave is already known to support `Stats`), or whenever the error is not a
    /// mixed-version EOF/codec decode failure.
    pub fn report_result(
        enclave_index: usize,
        cid: Option<u32>,
        trigger: StatsTrigger,
        warn_on_error: bool,
        seen_success: bool,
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
                NitroHostMetrics::record_error(&enclave_label);
                let should_warn =
                    warn_on_error || seen_success || !Self::is_mixed_version_error(&error);
                if should_warn {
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

/// RAII guard scoped to [`crate::EnclaveReservation::prove`] that dispatches a bounded,
/// shutdown-cancellable `after_prove` stats poll when dropped (including on cancellation).
#[derive(Debug)]
pub struct AfterProveReport {
    target: Arc<EnclaveStatsTarget>,
    cancel: CancellationToken,
    prove_succeeded: bool,
}

impl AfterProveReport {
    /// Create a new post-prove stats guard for `target`.
    #[must_use]
    pub const fn new(target: Arc<EnclaveStatsTarget>, cancel: CancellationToken) -> Self {
        Self { target, cancel, prove_succeeded: false }
    }

    /// Mark the prove call as successful so mixed-version EOF/codec stats errors before the first
    /// successful poll log at `DEBUG` rather than `WARN`.
    pub const fn mark_succeeded(&mut self) {
        self.prove_succeeded = true;
    }
}

impl Drop for AfterProveReport {
    fn drop(&mut self) {
        if self.cancel.is_cancelled() {
            return;
        }
        let Some(permit) = self.target.try_acquire_after_prove_permit() else {
            return;
        };
        let Ok(handle) = Handle::try_current() else {
            return;
        };

        let target = Arc::clone(&self.target);
        let cancel = self.cancel.clone();
        let warn_on_error = !self.prove_succeeded;

        handle.spawn(
            async move {
                let _permit = permit;
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = target.poll(StatsTrigger::AfterProve, warn_on_error) => {}
                }
            }
            .in_current_span(),
        );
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
    async fn report_result_logs_structured_fields_and_distinguishes_mixed_version_errors() {
        let _guard = STATS_LOG_LOCK.lock().await;
        let ok_log = capture_logs(|| {
            EnclaveStatsReporter::report_result(
                2,
                Some(16),
                StatsTrigger::AfterProve,
                true,
                false,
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

        // Connection and timeout failures warn even on Periodic polls before any prior success.
        let connect_timeout_log = capture_logs(|| {
            EnclaveStatsReporter::report_result(
                0,
                Some(16),
                StatsTrigger::Periodic,
                false,
                false,
                Err(EnclaveLinkError::ConnectTimeout),
            );
        });
        assert!(connect_timeout_log.contains("WARN"), "{connect_timeout_log}");
        assert!(connect_timeout_log.contains("cid=16"), "{connect_timeout_log}");
        assert!(connect_timeout_log.contains("enclave stats unavailable"), "{connect_timeout_log}");

        // Mixed-version EOF/codec errors stay at DEBUG before the enclave has ever answered Stats.
        let mixed_eof_log = capture_logs(|| {
            EnclaveStatsReporter::report_result(
                0,
                Some(16),
                StatsTrigger::Periodic,
                false,
                false,
                Err(EnclaveLinkError::Frame(TransportError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof",
                )))),
            );
        });
        assert!(mixed_eof_log.contains("DEBUG"), "{mixed_eof_log}");
        assert!(!mixed_eof_log.contains("WARN"), "{mixed_eof_log}");
        assert!(mixed_eof_log.contains("enclave stats unavailable"), "{mixed_eof_log}");

        let mixed_codec_log = capture_logs(|| {
            EnclaveStatsReporter::report_result(
                0,
                Some(16),
                StatsTrigger::AfterProve,
                false,
                false,
                Err(EnclaveLinkError::Frame(TransportError::Codec("unknown variant".into()))),
            );
        });
        assert!(mixed_codec_log.contains("DEBUG"), "{mixed_codec_log}");
        assert!(!mixed_codec_log.contains("WARN"), "{mixed_codec_log}");

        // Once the enclave has answered Stats before, even UnexpectedEof warns (e.g., OOM).
        let post_success_eof_log = capture_logs(|| {
            EnclaveStatsReporter::report_result(
                0,
                Some(16),
                StatsTrigger::Periodic,
                false,
                true,
                Err(EnclaveLinkError::Frame(TransportError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof",
                )))),
            );
        });
        assert!(post_success_eof_log.contains("WARN"), "{post_success_eof_log}");

        // Failed proves always warn on stats errors, even before any prior success.
        let failed_prove_eof_log = capture_logs(|| {
            EnclaveStatsReporter::report_result(
                0,
                Some(16),
                StatsTrigger::AfterProve,
                true,
                false,
                Err(EnclaveLinkError::Frame(TransportError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof",
                )))),
            );
        });
        assert!(failed_prove_eof_log.contains("WARN"), "{failed_prove_eof_log}");
    }

    #[tokio::test]
    async fn reporter_polls_multiple_enclaves_and_stops_on_cancel() {
        let _guard = STATS_LOG_LOCK.lock().await;
        let targets = vec![
            Arc::new(EnclaveStatsTarget::new(
                0,
                Arc::new(EnclaveClient::in_process(Arc::new(Server::new_local().unwrap()))),
            )),
            Arc::new(EnclaveStatsTarget::new(
                1,
                Arc::new(EnclaveClient::in_process(Arc::new(Server::new_local().unwrap()))),
            )),
        ];
        let cancel = CancellationToken::new();
        let task = tokio::spawn(EnclaveStatsReporter::run_until_cancelled(
            targets.clone(),
            Duration::from_millis(20),
            cancel.clone(),
        ));

        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
        assert!(targets[0].seen_success().await, "enclave 0 was not polled");
        assert!(targets[1].seen_success().await, "enclave 1 was not polled");
    }

    #[tokio::test]
    async fn after_prove_report_bounds_inflight_serializes_polls_and_skips_when_cancelled() {
        let _guard = STATS_LOG_LOCK.lock().await;
        let client = Arc::new(EnclaveClient::in_process(Arc::new(Server::new_local().unwrap())));
        let target = Arc::new(EnclaveStatsTarget::new(0, client));

        // Cancelled token: drop must not acquire permit or spawn.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        drop(AfterProveReport::new(Arc::clone(&target), cancelled));
        assert_eq!(target.after_prove_available_permits(), 1);

        // Held permit: second drop must skip instead of spawning an unbounded task.
        let held = target.try_acquire_after_prove_permit().unwrap();
        let active = CancellationToken::new();
        drop(AfterProveReport::new(Arc::clone(&target), active.clone()));
        assert_eq!(target.after_prove_available_permits(), 0);
        drop(held);

        // Normal drop: acquires permit synchronously and waits for an in-flight poll lock before
        // running so periodic and post-prove polls cannot record out of order.
        let poll_guard = target.lock_poll().await;
        let mut guard = AfterProveReport::new(Arc::clone(&target), active);
        guard.mark_succeeded();
        drop(guard);
        assert_eq!(target.after_prove_available_permits(), 0);
        tokio::task::yield_now().await;
        assert_eq!(target.after_prove_available_permits(), 0);
        drop(poll_guard);

        tokio::time::timeout(Duration::from_secs(1), async {
            while target.after_prove_available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(target.seen_success().await);
    }

    #[tokio::test]
    async fn after_prove_report_preserves_current_tracing_span() {
        let _guard = STATS_LOG_LOCK.lock().await;
        let client = Arc::new(EnclaveClient::in_process(Arc::new(Server::new_local().unwrap())));
        let target = Arc::new(EnclaveStatsTarget::new(0, client));
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = LogWriter(Arc::clone(&output));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        let _sub_guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();

        let span = tracing::info_span!("nitro.prove", session_id = "sess-42", l2_block = 123u64);
        {
            let _entered = span.enter();
            let mut guard = AfterProveReport::new(Arc::clone(&target), CancellationToken::new());
            guard.mark_succeeded();
            drop(guard);
        }
        drop(span);

        tokio::time::timeout(Duration::from_secs(1), async {
            while target.after_prove_available_permits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("enclave stats"), "{logs}");
        assert!(logs.contains("session_id=\"sess-42\""), "{logs}");
        assert!(logs.contains("l2_block=123"), "{logs}");
    }
}
