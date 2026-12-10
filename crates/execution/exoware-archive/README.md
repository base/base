# `base-exoware-archive`

Exoware key-value historical archive store for Base execution nodes: canonical segment row encodings, CAS-free deterministic publication, server-side pruning, and on-demand segment auditing, with no reth node or RPC runtime dependency.

See [the Exoware archive threat model](../../../docs/guides/EXOWARE_ARCHIVE_THREAT_MODEL.md) for trust boundaries, cryptographic verification coverage, and operational failure modes.

## Key Layout and Encoding

Every logical key begins with `FORMAT_VERSION` (`1`) and a family tag byte under a validated namespace matching `^[a-z0-9-]+/$` (default `base-archive/`):

- `0x00`: Archive config row (`format ‖ chain_id ‖ genesis_hash ‖ blocks_per_segment ‖ start_segment ‖ retention`). Provisioned explicitly by operators.
- `0x01`–`0x05`: Index and posting families keyed by `(fields, segment:u64be)`: block-hash locators, transaction-hash locators, state-history postings, log-address postings, and log-topic postings. Offset sets use a compact encoding up to 16 offsets and canonical optimized roaring bitmaps above that.
- `0x10`–`0x15`: Block families keyed by `block:u64be`: header (RLP), body (raw EIP-2718 txs + optional withdrawals), receipts (full EIP-2718 receipts including Regolith deposit nonces), senders (concatenated 20-byte addresses), account changesets, and storage changesets.
- `0x1f`: Segment marker (`last_hash ‖ row_count:u64be ‖ digest`), written only after all segment rows are acknowledged and marker `k - 1` exists.

Block-family values of at least `VALUE_PART_LEN` (`32 MiB`) split across continuation keys `gen ‖ family ‖ n ‖ part:u16be` (`part >= 1`), ending with the first part shorter than `VALUE_PART_LEN`. Reassembly caps total value size at `MAX_ASSEMBLED_VALUE_BYTES` (`256 MiB`) to bound reader memory.

## Verified Reader and Cache

`ArchiveReader` serves cryptographically verified historical blocks, headers, transactions, receipts, logs, and state (accounts, storage slots, bytecode) from published segments:

- Every request runs at one archive snapshot (`ArchiveHead`, optionally reused within `head_ttl`) on a fixed-floor session, and concludes by rereading the highest marker when retention is enabled so concurrent prunes return `ArchiveError::Pruned` rather than partial answers.
- Headers, bodies, receipts, senders, Regolith deposit nonces, and wildcard log bloom scans are verified against canonical hashes supplied by the local node before returning; missing canonical hashes fail closed with `ArchiveError::Unavailable`.
- `ReadCache` bounds cross-request decoded changesets, state postings, verified header hashes, locators, and verified blocks by estimated resident bytes (default `256 MiB`). `prefetch_in` loads bounded changeset windows ahead of historical execution.
- Pure store-only state resolution (`StateChangeLookup`, `NoNodeState`, `account_change_in`, `storage_change_in`) resolves historical changes without requiring a local reth `NodeState`, returning `UnchangedAt { head_block, head_hash }` when a key is unchanged through the archive head.

## Standalone Remote Reader (`remote-server` / `remote-client`)

Two off-by-default Cargo features decouple the store-side reader from remote execution nodes over a versioned, bounds-checked binary HTTP/2 protocol:

- **`remote-server`** exposes `ArchiveServer<S: ArchiveStore>` (embeddable via `ArchiveServer::router()` against an in-process store handle, or runnable standalone as the `base-exoware-archive-reader` binary against loopback `ExowareStore`) with zero reth node dependencies, stateless pinned execution snapshots, batched concurrent state lookups, constant-time Bearer auth from `BASE_ARCHIVE_READER_TOKEN`, concurrency limiting, and per-request timeouts.
- **`remote-client`** exposes `RemoteHistoryReader` and `RemoteStateSession` (balanced HTTP/2 connections, streaming response caps, prefetched changeset windows, and coalesced batched `warm_key` resolution) so remote execution nodes verify every block, receipt, sender, log, and archive-head hash locally while keeping their own `NodeState` and EVM execution.

## Standalone Writer Sidecar (`export-server` / `writer`)

Two additional off-by-default Cargo features decouple live archive publishing from full nodes so one standalone writer publishes idempotently from a pool of upstream nodes:

- **`export-server`** exposes `ExportServer<B: BlockSource>` over `/v1/export/{status,header,blocks}` with constant-time Bearer auth (`BASE_ARCHIVE_EXPORT_TOKEN`), bounded HTTP/2 connections and response bytes, strict finality checks, and cancellation on client disconnect.
- **`writer`** exposes `RemoteBlockSource` (multi-node round-robin failover, cooldowns, `BlockVerifier` + parent-hash chaining verification, automatic batch bisection on `LimitExceeded`, and optional `--quorum` header hash agreement) and `ArchiveWriter` / `ArchiveWriterArgs` (used by `bin/exoware-archive-writer` with zero reth node dependencies), delegating publication directly to `ExowareExporter` / `SegmentPublisher`.

## CAS-Free Publication and Auditing

`SegmentPublisher` streams finalized segments in bounded batches (`export_batch_blocks`, default `256`) and computes the marker's per-family SHA-256 `SegmentDigest` incrementally:

- Predecessor marker `k - 1` must exist and match block `k·N`'s `parent_hash` (`LinkageQuarantined`).
- An existing marker `k` must be byte-equal to the locally rebuilt marker (`Quarantined` otherwise).
- Ambiguous `Put` failures back off and re-read marker `k` before replaying identical bytes.
- `ExowareStore` tracks the highest acknowledged write sequence (`written`) so exporter sessions observe their own writes across lagging query replicas.
- `SegmentAuditor` rebuilds stored segments batch-by-batch, checking block verification, unexpected keys, missing/mismatched index rows, and the marker digest.
