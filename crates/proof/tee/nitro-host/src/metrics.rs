//! Prometheus metrics for the Nitro TEE host.

use base_proof_tee_nitro_enclave::EnclaveStats;

base_metrics::define_metrics! {
    base_proof_tee_nitro_host,
    struct = NitroHostMetrics,

    #[describe("Total enclave memory reported by /proc/meminfo in KiB")]
    #[no_zero]
    #[label(enclave)]
    enclave_mem_total_kb: gauge,

    #[describe("Free enclave memory reported by /proc/meminfo in KiB")]
    #[no_zero]
    #[label(enclave)]
    enclave_mem_free_kb: gauge,

    #[describe("Available enclave memory reported by /proc/meminfo in KiB")]
    #[no_zero]
    #[label(enclave)]
    enclave_mem_available_kb: gauge,

    #[describe("Kernel slab memory reported by /proc/meminfo in KiB")]
    #[no_zero]
    #[label(enclave)]
    enclave_slab_kb: gauge,

    #[describe("Unreclaimable kernel slab memory reported by /proc/meminfo in KiB")]
    #[no_zero]
    #[label(enclave)]
    enclave_sunreclaim_kb: gauge,

    #[describe("Current resident memory (VmRSS) of the enclave process in KiB")]
    #[no_zero]
    #[label(enclave)]
    enclave_vm_rss_kb: gauge,

    #[describe("Peak resident memory (VmHWM) of the enclave process in KiB")]
    #[no_zero]
    #[label(enclave)]
    enclave_vm_hwm_kb: gauge,

    #[describe("Anonymous resident memory (RssAnon) of the enclave process in KiB")]
    #[no_zero]
    #[label(enclave)]
    enclave_rss_anon_kb: gauge,

    #[describe("Enclave process thread count")]
    #[no_zero]
    #[label(enclave)]
    enclave_threads: gauge,

    #[describe("Active Enclave link connections inside the enclave")]
    #[no_zero]
    #[label(enclave)]
    enclave_active_connections: gauge,

    #[describe("In-flight post-decode prove jobs inside the enclave")]
    #[no_zero]
    #[label(enclave)]
    enclave_in_flight_proves: gauge,

    #[describe("Enclave process uptime in seconds")]
    #[no_zero]
    #[label(enclave)]
    enclave_uptime_secs: gauge,

    #[describe("Whether the latest enclave stats poll succeeded (1 = up, 0 = failed)")]
    #[no_zero]
    #[label(enclave)]
    enclave_stats_up: gauge,

    #[describe("Total failed enclave stats polls")]
    #[label(enclave)]
    enclave_stats_errors_total: counter,
}

impl NitroHostMetrics {
    /// Pre-initialize per-enclave error counters to zero so `rate()` and `increase()` observe the
    /// first stats poll failure.
    pub fn init_enclave(enclave: &str) {
        Self::enclave_stats_errors_total(enclave.to_owned()).absolute(0);
    }

    /// Record an [`EnclaveStats`] snapshot into Prometheus gauges for `enclave`.
    pub fn record(enclave: &str, stats: &EnclaveStats) {
        if let Some(kb) = stats.mem_total_kb {
            Self::enclave_mem_total_kb(enclave.to_owned()).set(kb as f64);
        }
        if let Some(kb) = stats.mem_free_kb {
            Self::enclave_mem_free_kb(enclave.to_owned()).set(kb as f64);
        }
        if let Some(kb) = stats.mem_available_kb {
            Self::enclave_mem_available_kb(enclave.to_owned()).set(kb as f64);
        }
        if let Some(kb) = stats.slab_kb {
            Self::enclave_slab_kb(enclave.to_owned()).set(kb as f64);
        }
        if let Some(kb) = stats.sunreclaim_kb {
            Self::enclave_sunreclaim_kb(enclave.to_owned()).set(kb as f64);
        }
        if let Some(kb) = stats.vm_rss_kb {
            Self::enclave_vm_rss_kb(enclave.to_owned()).set(kb as f64);
        }
        if let Some(kb) = stats.vm_hwm_kb {
            Self::enclave_vm_hwm_kb(enclave.to_owned()).set(kb as f64);
        }
        if let Some(kb) = stats.rss_anon_kb {
            Self::enclave_rss_anon_kb(enclave.to_owned()).set(kb as f64);
        }
        if let Some(threads) = stats.threads {
            Self::enclave_threads(enclave.to_owned()).set(threads as f64);
        }
        Self::enclave_active_connections(enclave.to_owned()).set(stats.active_connections as f64);
        Self::enclave_in_flight_proves(enclave.to_owned()).set(stats.in_flight_proves() as f64);
        Self::enclave_uptime_secs(enclave.to_owned()).set(stats.uptime_secs as f64);
        Self::enclave_stats_up(enclave.to_owned()).set(1.0);
    }

    /// Record a failed stats poll for `enclave` without clearing previously observed gauges.
    pub fn record_error(enclave: &str) {
        Self::enclave_stats_errors_total(enclave.to_owned()).increment(1);
        Self::enclave_stats_up(enclave.to_owned()).set(0.0);
    }
}
