# `base-exoware-archive-writer`

Standalone single-writer archive exporter sidecar binary that pulls verified finalized blocks, receipts, senders, and exact account/storage changesets over HTTP/2 from one or more upstream `base-reth-node` instances and publishes canonical segments into an external Exoware archive store with zero reth node dependencies.

## Building

This binary is gated behind the off-by-default `exoware-archive` feature so default workspace builds incur zero overhead:

```bash
cargo build --release -p base-exoware-archive-writer --features exoware-archive
```

## Configuration

All writer flags are defined on `base_exoware_archive::ArchiveWriterArgs`, paired with `base-cli-utils` logging flags (`BASE_ARCHIVE_WRITER_*`). Secrets (`EXOWARE_API_KEY` for Exoware store writes and optional `BASE_ARCHIVE_EXPORT_TOKEN` for authenticating against upstream full nodes' `--archive.export-server.listen` endpoints) are read strictly from environment variables.

The writer can run colocated on the same machine as a single full node (`--source-url http://127.0.0.1:8561`) or on a dedicated host polling multiple remote full nodes over TLS (`--source-url https://node-1.internal:8561 --source-url https://node-2.internal:8561`, with optional `--quorum 2` for multi-node canonical hash agreement).
