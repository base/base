//! Enclave memory and prove-job statistics.

use std::{
    collections::BTreeMap,
    fs,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use serde::{Deserialize, Serialize};

/// Snapshot of enclave memory usage and prove-job counters.
///
/// Linux `/proc` fields are `None` when unavailable (for example on non-Linux hosts).
/// `prove_jobs_started` and `prove_jobs_finished` track post-decode [`crate::Server::prove`]
/// execution; `active_connections` tracks all connections currently inside
/// [`crate::EnclaveHandler::serve`], including in-flight frame receive/decode allocations.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnclaveStats {
    /// Total usable RAM from `/proc/meminfo` (`MemTotal`), in kibibytes.
    pub mem_total_kb: Option<u64>,
    /// Unused RAM from `/proc/meminfo` (`MemFree`), in kibibytes.
    pub mem_free_kb: Option<u64>,
    /// Available RAM estimate from `/proc/meminfo` (`MemAvailable`), in kibibytes.
    pub mem_available_kb: Option<u64>,
    /// Kernel slab allocator memory from `/proc/meminfo` (`Slab`), in kibibytes.
    pub slab_kb: Option<u64>,
    /// Unreclaimable kernel slab memory from `/proc/meminfo` (`SUnreclaim`), in kibibytes.
    pub sunreclaim_kb: Option<u64>,
    /// Current resident set size from `/proc/self/status` (`VmRSS`), in kibibytes.
    pub vm_rss_kb: Option<u64>,
    /// Peak resident set size over the process lifetime from `/proc/self/status` (`VmHWM`), in kibibytes.
    pub vm_hwm_kb: Option<u64>,
    /// Anonymous resident memory from `/proc/self/status` (`RssAnon`), in kibibytes.
    pub rss_anon_kb: Option<u64>,
    /// Process thread count from `/proc/self/status` (`Threads`).
    pub threads: Option<u64>,
    /// Connections currently inside [`crate::EnclaveHandler::serve`] (includes this stats request
    /// and any prove request still in `Frame::read`).
    pub active_connections: u64,
    /// Total post-decode prove jobs started since enclave startup.
    pub prove_jobs_started: u64,
    /// Total post-decode prove jobs finished since enclave startup.
    pub prove_jobs_finished: u64,
    /// Seconds elapsed since the enclave server started.
    pub uptime_secs: u64,
    /// Extension map for future numeric counters without breaking wire compatibility.
    pub extra: BTreeMap<String, u64>,
}

impl EnclaveStats {
    /// Number of post-decode prove jobs currently in flight.
    #[must_use]
    pub const fn in_flight_proves(&self) -> u64 {
        self.prove_jobs_started.saturating_sub(self.prove_jobs_finished)
    }
}

/// Collects enclave memory metrics from `/proc` and tracks in-flight connections and prove jobs.
#[derive(Debug)]
pub struct StatsCollector {
    started_at: Instant,
    active_connections: AtomicU64,
    prove_jobs_started: AtomicU64,
    prove_jobs_finished: AtomicU64,
}

impl Default for StatsCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl StatsCollector {
    /// Create a new collector anchored to the current instant.
    #[must_use]
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            active_connections: AtomicU64::new(0),
            prove_jobs_started: AtomicU64::new(0),
            prove_jobs_finished: AtomicU64::new(0),
        }
    }

    /// Record an active connection in [`crate::EnclaveHandler::serve`] and return a guard
    /// that decrements the counter on drop.
    #[must_use]
    pub fn start_connection(&self) -> ConnectionGuard<'_> {
        self.active_connections.fetch_add(1, Ordering::Relaxed);
        ConnectionGuard { collector: self }
    }

    /// Record the start of a post-decode prove job and return a guard that increments
    /// `prove_jobs_finished` when dropped (including on error, cancellation, or panic).
    #[must_use]
    pub fn start_prove(&self) -> ProveJobGuard<'_> {
        self.prove_jobs_started.fetch_add(1, Ordering::Release);
        ProveJobGuard { collector: self }
    }

    /// Collect a point-in-time [`EnclaveStats`] snapshot.
    ///
    /// Loads `prove_jobs_finished` before `prove_jobs_started` with `Acquire` ordering, pairing
    /// with the `Release` increments in [`Self::start_prove`] and [`ProveJobGuard::drop`] so a
    /// snapshot never observes `prove_jobs_finished > prove_jobs_started`.
    #[must_use]
    pub fn collect(&self) -> EnclaveStats {
        let meminfo = fs::read_to_string("/proc/meminfo").ok();
        let status = fs::read_to_string("/proc/self/status").ok();
        self.collect_with_proc(meminfo.as_deref(), status.as_deref())
    }

    fn collect_with_proc(&self, meminfo: Option<&str>, status: Option<&str>) -> EnclaveStats {
        let prove_jobs_finished = self.prove_jobs_finished.load(Ordering::Acquire);
        let prove_jobs_started = self.prove_jobs_started.load(Ordering::Acquire);
        let active_connections = self.active_connections.load(Ordering::Relaxed);

        EnclaveStats {
            mem_total_kb: meminfo.and_then(|s| parse_proc_u64(s, "MemTotal:")),
            mem_free_kb: meminfo.and_then(|s| parse_proc_u64(s, "MemFree:")),
            mem_available_kb: meminfo.and_then(|s| parse_proc_u64(s, "MemAvailable:")),
            slab_kb: meminfo.and_then(|s| parse_proc_u64(s, "Slab:")),
            sunreclaim_kb: meminfo.and_then(|s| parse_proc_u64(s, "SUnreclaim:")),
            vm_rss_kb: status.and_then(|s| parse_proc_u64(s, "VmRSS:")),
            vm_hwm_kb: status.and_then(|s| parse_proc_u64(s, "VmHWM:")),
            rss_anon_kb: status.and_then(|s| parse_proc_u64(s, "RssAnon:")),
            threads: status.and_then(|s| parse_proc_u64(s, "Threads:")),
            active_connections,
            prove_jobs_started,
            prove_jobs_finished,
            uptime_secs: self.started_at.elapsed().as_secs(),
            extra: BTreeMap::new(),
        }
    }
}

/// RAII guard that decrements `active_connections` when a connection handler exits.
#[derive(Debug)]
pub struct ConnectionGuard<'a> {
    collector: &'a StatsCollector,
}

impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        self.collector.active_connections.fetch_sub(1, Ordering::Relaxed);
    }
}

/// RAII guard that records completion of a prove job when dropped.
#[derive(Debug)]
pub struct ProveJobGuard<'a> {
    collector: &'a StatsCollector,
}

impl Drop for ProveJobGuard<'_> {
    fn drop(&mut self) {
        self.collector.prove_jobs_finished.fetch_add(1, Ordering::Release);
    }
}

fn parse_proc_u64(contents: &str, key: &str) -> Option<u64> {
    contents.lines().find_map(|line| {
        let rest = line.strip_prefix(key)?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::Arc,
        thread,
    };

    use super::*;

    const SAMPLE_MEMINFO: &str = "\
MemTotal:       32768000 kB
MemFree:        28000000 kB
MemAvailable:   29500000 kB
Buffers:           12345 kB
Slab:             512000 kB
SReclaimable:     100000 kB
SUnreclaim:       412000 kB
";

    const SAMPLE_STATUS: &str = "\
Name:\tbase-prover-nitro-enclave
VmPeak:\t 4000000 kB
VmHWM:\t 3500000 kB
VmRSS:\t 2100000 kB
RssAnon:\t 2050000 kB
Threads:\t8
";

    #[test]
    fn parses_proc_meminfo_and_status() {
        let collector = StatsCollector::new();
        let stats = collector.collect_with_proc(Some(SAMPLE_MEMINFO), Some(SAMPLE_STATUS));

        assert_eq!(stats.mem_total_kb, Some(32_768_000));
        assert_eq!(stats.mem_free_kb, Some(28_000_000));
        assert_eq!(stats.mem_available_kb, Some(29_500_000));
        assert_eq!(stats.slab_kb, Some(512_000));
        assert_eq!(stats.sunreclaim_kb, Some(412_000));
        assert_eq!(stats.vm_rss_kb, Some(2_100_000));
        assert_eq!(stats.vm_hwm_kb, Some(3_500_000));
        assert_eq!(stats.rss_anon_kb, Some(2_050_000));
        assert_eq!(stats.threads, Some(8));
        assert_eq!(stats.active_connections, 0);
        assert_eq!(stats.prove_jobs_started, 0);
        assert_eq!(stats.prove_jobs_finished, 0);
        assert_eq!(stats.in_flight_proves(), 0);
        assert!(stats.extra.is_empty());
    }

    #[test]
    fn missing_or_malformed_proc_fields_return_none() {
        let collector = StatsCollector::new();
        let stats = collector.collect_with_proc(Some("MemTotal: not-a-number kB\n"), None);

        assert_eq!(stats.mem_total_kb, None);
        assert_eq!(stats.mem_free_kb, None);
        assert_eq!(stats.mem_available_kb, None);
        assert_eq!(stats.slab_kb, None);
        assert_eq!(stats.sunreclaim_kb, None);
        assert_eq!(stats.vm_rss_kb, None);
        assert_eq!(stats.vm_hwm_kb, None);
        assert_eq!(stats.rss_anon_kb, None);
        assert_eq!(stats.threads, None);
    }

    #[test]
    fn prove_job_guard_tracks_completion_and_panics() {
        let collector = StatsCollector::new();

        {
            let _guard = collector.start_prove();
            let stats = collector.collect_with_proc(None, None);
            assert_eq!(stats.prove_jobs_started, 1);
            assert_eq!(stats.prove_jobs_finished, 0);
            assert_eq!(stats.in_flight_proves(), 1);
        }

        let after_ok = collector.collect_with_proc(None, None);
        assert_eq!(after_ok.prove_jobs_started, 1);
        assert_eq!(after_ok.prove_jobs_finished, 1);
        assert_eq!(after_ok.in_flight_proves(), 0);

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _guard = collector.start_prove();
            panic!("simulated prove panic");
        }));
        assert!(panicked.is_err());

        let after_panic = collector.collect_with_proc(None, None);
        assert_eq!(after_panic.prove_jobs_started, 2);
        assert_eq!(after_panic.prove_jobs_finished, 2);
        assert_eq!(after_panic.in_flight_proves(), 0);
    }

    #[test]
    fn connection_guard_tracks_active_connections_and_panics() {
        let collector = StatsCollector::new();

        {
            let _c1 = collector.start_connection();
            let _c2 = collector.start_connection();
            assert_eq!(collector.collect_with_proc(None, None).active_connections, 2);
        }
        assert_eq!(collector.collect_with_proc(None, None).active_connections, 0);

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _c = collector.start_connection();
            panic!("simulated handler panic");
        }));
        assert!(panicked.is_err());
        assert_eq!(collector.collect_with_proc(None, None).active_connections, 0);
    }

    #[test]
    fn collect_never_observes_finished_ahead_of_started() {
        let collector = Arc::new(StatsCollector::new());
        let writer = Arc::clone(&collector);
        let worker = thread::spawn(move || {
            for _ in 0..50_000 {
                let _guard = writer.start_prove();
            }
        });

        for _ in 0..50_000 {
            let stats = collector.collect_with_proc(None, None);
            assert!(
                stats.prove_jobs_started >= stats.prove_jobs_finished,
                "observed finished ({}) > started ({})",
                stats.prove_jobs_finished,
                stats.prove_jobs_started
            );
        }

        worker.join().unwrap();
        let final_stats = collector.collect_with_proc(None, None);
        assert_eq!(final_stats.prove_jobs_started, 50_000);
        assert_eq!(final_stats.prove_jobs_finished, 50_000);
    }

    #[test]
    fn bincode_round_trip_preserves_fields_and_extra() {
        let mut extra = BTreeMap::new();
        extra.insert("custom_kb".to_string(), 42);
        let stats = EnclaveStats {
            mem_total_kb: Some(1024),
            mem_free_kb: Some(512),
            mem_available_kb: Some(768),
            slab_kb: Some(64),
            sunreclaim_kb: Some(32),
            vm_rss_kb: Some(256),
            vm_hwm_kb: Some(300),
            rss_anon_kb: Some(240),
            threads: Some(4),
            active_connections: 2,
            prove_jobs_started: 10,
            prove_jobs_finished: 9,
            uptime_secs: 600,
            extra,
        };

        let bytes = bincode::serde::encode_to_vec(&stats, bincode::config::standard()).unwrap();
        let (decoded, _): (EnclaveStats, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert_eq!(decoded, stats);
    }
}
