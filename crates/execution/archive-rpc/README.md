# `base-archive-rpc`

Backend-agnostic node integration for external historical archives: reth `ProviderSource`, `RetentionCache`, local-first/archive-on-prune `eth_*` RPC handlers, historical EVM execution and speculative read-ahead, read-only export server wiring, offline `archive-backfill`, and pluggable `ArchiveBackend` adapters.

Live archive publishing runs exclusively in the standalone `base-exoware-archive-writer` sidecar rather than inside `base-reth-node`, so full nodes never require `EXOWARE_API_KEY` write credentials.

## Feature Gating

The execution CLI (`base-execution-cli`) and node binaries (`base`, `base-reth-node`) gate archive integration behind off-by-default Cargo features:

- `archive`: compiles `base-archive-rpc` without any storage backend SDK.
- `exoware-archive`: enables `archive` plus the `exoware` backend (`base-exoware-archive`, with direct `--archive.exoware.*` store flags and `--archive.export-server.*` read-only export flags):

```bash
cargo build --release -p base --features exoware-archive
```

Default builds omit `base-archive-rpc` and `base-exoware-archive` completely. Adding another external backend (such as an S3/R2 object store with `SlateDB` indexes) requires only a backend crate implementing `base-archive` traits and a small feature-gated `ArchiveBackend` adapter module in this crate.

## Components

- **`ArchiveBackend` & `RetentionRequirements`:** Storage-agnostic backend contract, speculative execution tuning, and shared node-pruning safety validation.
- **`ExowareArchiveArgs`:** Feature-gated `ArchiveBackend` adapter for direct Exoware store reads (`--archive.exoware.*`) and offline `archive-backfill`.
- **`ExportServerArgs` & `ExportSource`:** Feature-gated (`exoware`) read-only HTTP/2 export endpoint (`--archive.export-server.listen`, Bearer auth via `BASE_ARCHIVE_EXPORT_TOKEN`) serving finalized blocks, receipts, senders, and exact changesets to `base-exoware-archive-writer`, composable alongside reader-only `--archive.exoware.*`.
- **`ArchiveArgs` & `ArchiveExtension`:** Umbrella CLI arguments and `BaseNodeExtension` wiring `ArchiveEth`, `ArchiveHistory`, and the optional read-only `ExportServer` over `Arc<dyn HistoryReader>`.
- **`ArchiveEth` (`eth/{mod,boundary,routing,queries}.rs`) & `ArchiveConverter`:** Local-first, archive-on-prune overrides for blocks, transactions, receipts, logs, filters (`eth_getFilterLogs`), `eth_feeHistory`, and point state reads.
- **`ProviderSource` & `RetentionCache`:** Reth provider adapter implementing `BlockSource` and `NodeState`, exact `LastFinalizedBlock` checking, and TTL-cached retention boundaries.
- **`ArchiveExecutor`, `ArchiveStateProvider` (`state/{mod,speculation}.rs`) & `ArchiveHistory`:** Dedicated `archive-exec` runtime, bounded speculative read-ahead, and `PrunedHistory` hook bridging reth's `eth_call`, `eth_callMany`, `eth_simulateV1`, `trace_*`, and `debug_trace*` onto any backend's `ArchiveStateSession`.
- **`ArchiveBackfill` & `ArchiveBackfillArgs`:** Backend-agnostic offline read-only datadir backfill driver verifying finalized height and unpruned source coverage before delegating to any backend's `HistoryBackfiller`.
