# `base-exoware-archive-reader`

Standalone HTTP/2 archive reader binary colocatable on an Exoware host, serving archived Base blocks, transactions, receipts, logs, fee history, and historical state changes to remote pruned `base-reth-node` instances with zero reth node dependencies.

## Building

This binary is gated behind the off-by-default `exoware-archive` feature so default workspace builds incur zero overhead:

```bash
cargo build --release -p base-exoware-archive-reader --features exoware-archive
```

## Configuration

All reader flags are defined on `base_exoware_archive::ArchiveServerArgs`, paired with `base-cli-utils` logging flags (`BASE_ARCHIVE_READER_*`). Secrets (`EXOWARE_API_KEY` for upstream Exoware and `BASE_ARCHIVE_READER_TOKEN` for incoming Bearer authentication) are read strictly from environment variables.
