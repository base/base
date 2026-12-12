# `base-archive`

Backend-agnostic external archive contracts, canonical chain-history domain types, block verification, and shared metrics for Base execution nodes.

## Overview

`base-archive` defines the boundary between Base's node integration (`base-archive-rpc`) and concrete external storage backends (such as Exoware KV/range storage or an S3/R2 object store with `SlateDB` indexes). It carries zero storage SDK dependencies.

- **`HistoryReader`:** Read-side port implemented by each archive backend for verified blocks, receipts, transaction locators, logs, and historical account/storage/code state.
- **`HistoryExporter`:** Live write-side port driven by the node's prune-hold `ExEx` (`ArchiveExEx`) so an in-process exporter can publish finalized segments and release local pruning.
- **`BlockSource` & `NodeState`:** Node-side interfaces through which any backend reads finalized local blocks/changesets for export and delegates unchanged state at archive head `H` (plus bytecode and canonical hashes) during reads.
- **`BlockVerifier`:** Canonical Base header, body, transaction-root, receipt-root, sender-recovery, withdrawals-presence, and Regolith deposit-nonce verification shared across all backends.
- **`ArchiveError`, `ArchiveDomain`, `HashLookup`, `ArchiveMetrics`:** Shared error semantics (transient vs terminal vs EIP-4444 unavailability) and `base_archive_*` observability counters and gauges.
