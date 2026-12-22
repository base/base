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

    #[describe("Total failed enclave stats polls")]
    #[label(enclave)]
    enclave_stats_errors_total: counter,
}

/// Record an [`EnclaveStats`] snapshot into Prometheus gauges for `enclave`.
pub fn record_enclave_stats(enclave: &str, stats: &EnclaveStats) {
    if let Some(kb) = stats.mem_total_kb {
        NitroHostMetrics::enclave_mem_total_kb(enclave.to_owned()).set(kb as f64);
    }
    if let Some(kb) = stats.mem_free_kb {
        NitroHostMetrics::enclave_mem_free_kb(enclave.to_owned()).set(kb as f64);
    }
    if let Some(kb) = stats.mem_available_kb {
        NitroHostMetrics::enclave_mem_available_kb(enclave.to_owned()).set(kb as f64);
    }
    if let Some(kb) = stats.slab_kb {
        NitroHostMetrics::enclave_slab_kb(enclave.to_owned()).set(kb as f64);
    }
    if let Some(kb) = stats.sunreclaim_kb {
        NitroHostMetrics::enclave_sunreclaim_kb(enclave.to_owned()).set(kb as f64);
    }
    if let Some(kb) = stats.vm_rss_kb {
        NitroHostMetrics::enclave_vm_rss_kb(enclave.to_owned()).set(kb as f64);
    }
    if let Some(kb) = stats.vm_hwm_kb {
        NitroHostMetrics::enclave_vm_hwm_kb(enclave.to_owned()).set(kb as f64);
    }
    if let Some(kb) = stats.rss_anon_kb {
        NitroHostMetrics::enclave_rss_anon_kb(enclave.to_owned()).set(kb as f64);
    }
    if let Some(threads) = stats.threads {
        NitroHostMetrics::enclave_threads(enclave.to_owned()).set(threads as f64);
    }
    NitroHostMetrics::enclave_active_connections(enclave.to_owned())
        .set(stats.active_connections as f64);
    NitroHostMetrics::enclave_in_flight_proves(enclave.to_owned())
        .set(stats.in_flight_proves() as f64);
    NitroHostMetrics::enclave_uptime_secs(enclave.to_owned()).set(stats.uptime_secs as f64);
}
