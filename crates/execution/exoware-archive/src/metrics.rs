//! Exporter and reader metrics.

base_metrics::define_metrics! {
    base_exoware_archive,
    struct = ArchiveMetrics,
    #[describe("Segments published by this node")]
    segments_published: counter,
    #[describe("Latency of one acknowledged store put in seconds")]
    put_latency: histogram,
    #[describe("Store puts retried after an ambiguous failure")]
    put_retries: counter,
    #[describe("Highest published segment observed by this node")]
    #[no_zero]
    highest_marker: gauge,
    #[describe("Blocks between the node's finalized block and the highest archived block")]
    #[no_zero]
    lag_blocks: gauge,
    #[describe("Blocks between the node's head and the archive's head: history the exporter holds from the node's pruner")]
    #[no_zero]
    prune_held_blocks: gauge,
    #[describe("Archive answers rejected by verification")]
    #[label(name = "family", default = ["block_hash", "tx_hash", "state_history", "log_address", "log_topic", "header", "body", "receipts", "senders", "account_changes", "storage_changes", "marker", "config"])]
    faults: counter,
    #[describe("Set to 1 when export halted because a stored marker differs from the local rows")]
    quarantined: gauge,
    #[describe("Set to 1 when the reader disabled the archive link (config identity mismatch)")]
    link_disabled: gauge,
    #[describe("Hash lookups answered with the node's own null because the store failed before the hash resolved")]
    hash_fallbacks: counter,
    #[describe("Set to 1 while the exporter runs; 0 once it exited (shutdown or a terminal error)")]
    exporter_running: gauge,
    #[describe("Prune passes completed")]
    prune_runs: counter,
    #[describe("Archive read requests begun (one per RPC read or execution that reached the archive)")]
    requests: counter,
    #[describe("Account and storage reads the reader delegated to the node's state at the archive head")]
    node_state_reads: counter,
    #[describe("Checks of the node's hash at the archive head before a delegated state read")]
    node_head_checks: counter,
    #[describe("State lookups whose first change after the block was answered by cached postings, with no store call")]
    posting_cache_hits: counter,
    #[describe("Speculative store reads started ahead of an execution")]
    speculative_reads: counter,
    #[describe("Speculative reads dropped because their execution resolved the key while they waited for a permit")]
    speculative_reads_unneeded: counter,
    #[describe("Store calls of one archive read request, recorded when it concludes")]
    request_store_reads: histogram,
    #[describe("Segments committed by archive backfill")]
    backfill_segments: counter,
    #[describe("Last segment of the running archive backfill")]
    #[no_zero]
    backfill_target_segment: gauge,
    #[describe("Backfill segments being written or waiting for their ordered commit")]
    backfill_in_flight: gauge,
}
