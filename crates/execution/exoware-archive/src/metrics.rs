//! Exoware store-specific metrics (put latency, retries, and highest marker).

base_metrics::define_metrics! {
    base_exoware_archive,
    struct = ExowareMetrics,
    #[describe("Latency of one acknowledged Exoware store put in seconds")]
    put_latency: histogram,
    #[describe("Exoware store puts retried after an ambiguous failure")]
    put_retries: counter,
    #[describe("Highest published Exoware segment observed by this node")]
    #[no_zero]
    highest_marker: gauge,
}
