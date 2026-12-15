//! Exoware store-specific metrics (put latency, retries, highest marker, and read cache/calls).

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
    #[describe("State lookups whose first change after the block was answered by cached postings, with no store call")]
    posting_cache_hits: counter,
    #[describe("Exoware store calls of one archive read request, recorded when it concludes")]
    request_store_reads: histogram,
}
