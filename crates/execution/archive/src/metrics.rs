//! Shared archive observability metrics across all storage backends.

base_metrics::define_metrics! {
    base_archive,
    struct = ArchiveMetrics,
    #[describe("Segments published by this node")]
    segments_published: counter,
    #[describe("Blocks between the node's finalized block and the highest archived block")]
    #[no_zero]
    lag_blocks: gauge,
    #[describe("Blocks between the node's head and the archive's head: history the exporter holds from the node's pruner")]
    #[no_zero]
    prune_held_blocks: gauge,
    #[describe("Archive answers rejected by verification")]
    #[label(name = "domain", default = ["block_hash", "tx_hash", "state_history", "log_index", "header", "body", "receipts", "senders", "account_changes", "storage_changes", "marker", "config"])]
    faults: counter,
    #[describe("Set to 1 when export halted because a stored marker differs from local rows")]
    quarantined: gauge,
    #[describe("Set to 1 when the reader disabled the archive link due to chain identity mismatch")]
    link_disabled: gauge,
    #[describe("Hash lookups answered with the node's own null because the backend failed before resolving the hash")]
    hash_fallbacks: counter,
    #[describe("Set to 1 while the live exporter runs; 0 once it exits")]
    exporter_running: gauge,
    #[describe("Archive retention prune passes completed")]
    prune_runs: counter,
    #[describe("Archive read requests begun")]
    requests: counter,
    #[describe("Account and storage reads the reader delegated to the node's state at the archive head")]
    node_state_reads: counter,
    #[describe("Checks of the node's hash at the archive head before a delegated state read")]
    node_head_checks: counter,
    #[describe("Segments committed by archive-backfill")]
    backfill_segments: counter,
    #[describe("Target last segment of the active archive-backfill run")]
    #[no_zero]
    backfill_target_segment: gauge,
    #[describe("Segments currently in flight in archive-backfill")]
    backfill_in_flight: gauge,
    #[describe("Backend reads started by speculative execution passes over archived state")]
    speculative_reads: counter,
    #[describe("Speculative reads skipped because the execution resolved the key before a permit opened")]
    speculative_reads_unneeded: counter,
}
