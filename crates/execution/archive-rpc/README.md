# `base-archive-rpc`

Backend-agnostic node integration for external historical archives: reth `ProviderSource`, `RetentionCache`, `ArchiveExEx` prune hold, local-first/archive-on-prune `eth_*` RPC handlers, and pluggable `ArchiveBackend` adapters.

## Feature Gating

The execution CLI (`base-execution-cli`) and node binaries (`base`, `base-reth-node`) gate archive integration behind off-by-default Cargo features:

- `archive`: compiles `base-archive-rpc` without any storage backend SDK.
- `exoware-archive`: enables `archive` plus the `exoware` backend (`base-exoware-archive`, with direct `--archive.exoware.*` store flags and `--archive.remote.*` standalone HTTP/2 reader flags):

```bash
cargo build --release -p base --features exoware-archive
```

Default builds omit `base-archive-rpc` and `base-exoware-archive` completely. Adding another external backend (such as an S3/R2 object store with `SlateDB` indexes) requires only a backend crate implementing `base-archive` traits and a small feature-gated `ArchiveBackend` adapter module in this crate.

## Components

- **`ArchiveBackend` & `RetentionRequirements`:** Storage-agnostic backend contract and shared node-pruning safety validation.
- **`ExowareArchiveArgs` & `RemoteArchiveArgs`:** Feature-gated `ArchiveBackend` adapters for direct Exoware store access (`--archive.exoware.*`) and remote HTTP/2 reads from a colocated standalone `ArchiveServer` (`--archive.remote.*`, with optional Bearer auth via `BASE_ARCHIVE_READER_TOKEN`).
- **`ExportServerArgs` & `ExportSource`:** Feature-gated (`exoware`) read-only HTTP/2 export endpoint (`--archive.export-server.listen`, Bearer auth via `BASE_ARCHIVE_EXPORT_TOKEN`) serving finalized blocks, receipts, senders, and exact changesets to `base-exoware-archive-writer` without enabling in-process export or installing `ArchiveExEx`, composable alongside `--archive.remote.*` or reader-only `--archive.exoware.*`.
- **`ArchiveArgs` & `ArchiveExtension`:** Umbrella CLI arguments and `BaseNodeExtension` wiring `ArchiveEth`, `ArchiveExEx`, and the optional read-only `ExportServer` over `Arc<dyn HistoryReader>` and `Box<dyn HistoryExporter>`.
- **`ArchiveEth` & `ArchiveConverter`:** Local-first, archive-on-prune overrides for blocks, transactions, receipts, logs, filters (`eth_getFilterLogs`), `eth_feeHistory`, and point state reads.
- **`ProviderSource` & `RetentionCache`:** Reth provider adapter implementing `BlockSource` and `NodeState`, exact `LastFinalizedBlock` checking, and TTL-cached retention boundaries.
- **`ArchiveExEx`:** Prune-hold `ExEx` releasing pruning up to the highest anchored archive head.
- **`ArchiveExecutor`, `ArchiveStateProvider` & `ArchiveHistory`:** Dedicated `archive-exec` runtime and `PrunedHistory` hook bridging reth's `eth_call`, `eth_callMany`, `eth_simulateV1`, `trace_*`, and `debug_trace*` onto any backend's `ArchiveStateSession`.
- **`ArchiveBackfill` & `ArchiveBackfillArgs`:** Backend-agnostic offline read-only datadir backfill driver verifying finalized height and unpruned source coverage before delegating to any backend's `HistoryBackfiller`.
