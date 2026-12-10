# Exoware Archive Threat Model and Failure Modes

This document defines the security boundaries, trust assumptions, threats, and operational failure modes for Base's external historical archive architecture (`base-archive`, `base-archive-rpc`, and the `base-exoware-archive` backend), which offloads pruned Ethereum/Base block, receipt, log, and historical state data to an external store.

## Architecture and Backend Boundary

The archive stack separates backend-agnostic node integration from storage-specific format and I/O across three crates:

| Crate | Responsibility | Security boundary |
| --- | --- | --- |
| `base-archive` | Backend-agnostic port traits (`HistoryReader`, `ArchiveStateSession`, `HistoryExporter`, `HistoryBackfiller`), `BlockSource`/`NodeState`, canonical chain-history domain types, `BlockVerifier`, and shared `base_archive_*` metrics. | Zero storage SDK dependencies. Centralizes canonical header/body/receipt/sender/Regolith-nonce verification so every backend enforces the same cryptographic checks. |
| `base-archive-rpc` | Backend-agnostic node integration: `ArchiveBackend` registry, `RetentionCache`/`RetentionRequirements`, `ProviderSource`, `ArchiveExEx`, `ArchiveEth`, `ArchiveExecutor`, `ArchiveHistory`, `ArchiveBackfill`, and `ArchiveSpeculator`. | Compiles and runs without any specific storage backend enabled. Isolates each backend behind a small Cargo feature adapter (for example `exoware`, or a future R2 + SlateDB backend). |
| `base-exoware-archive` | Exoware-specific KV/range wire format (`0x00`–`0x1f`), continuation splitting/reassembly, `ExowareStore`, `SegmentPublisher`, `SegmentAuditor`, `ArchiveReader`, `ReadCache`, `base_exoware_archive_*` store metrics, and optional standalone HTTP/2 remote reader (`remote-server` / `remote-client`). | Implements `base-archive` traits for Exoware KV/range storage (`--features exoware-archive`), either directly against Exoware or via a colocated standalone reader (`ArchiveServer` / `RemoteHistoryReader`) over HTTP/2. Other external backends (such as S3/R2 object blobs + SlateDB indexes) own their own storage format, fencing, and caching while reusing `base-archive` and `base-archive-rpc` unchanged. |

## System Scope and Trust Boundaries

The archive spans five actors across four trust boundaries:

| Actor | Privilege | Trust assumption |
| --- | --- | --- |
| Local execution node (`base-reth-node` / `base`) | Holds canonical headers (never pruned), recent state/bodies/receipts, and `LastFinalizedBlock`. | **Trusted.** Anchors header verification and serves unpruned history locally. |
| Standalone remote reader (`ArchiveServer` / `base-exoware-archive-reader`, optional) | Colocated on the Exoware host with read-only store access (in-process `ArchiveStore` or loopback `ExowareStore`) and optional `BASE_ARCHIVE_READER_TOKEN`. Zero reth node dependencies. | **Partially trusted (same as store).** Serves raw canonical block/log/changeset rows and `StateChangeLookup` results over versioned binary HTTP/2. Remote nodes verify all block/receipt/sender/log/head-hash responses locally against their own `NodeState` and `BlockVerifier`. |
| Exoware store and query replicas | External KV service holding immutable segment rows (`0x01`–`0x15`), config (`0x00`), and markers (`0x1f`). Unconditional `Put` (no compare-and-swap). | **Partially trusted.** Block data is cryptographically verified per read against canonical headers; state changesets and index posting completeness rely on store integrity plus periodic `SegmentAuditor` checks. |
| Exporters (live `SegmentPublisher` and offline `archive-backfill`) | Hold `EXOWARE_API_KEY` write credentials. Multiple live exporters may share a namespace. | **Trusted for honest encoding, unfenced against each other.** Deterministic rows and quarantine checks detect divergence; credentials do not cryptographically fence a rogue writer. |
| Public JSON-RPC callers | Issue arbitrary `eth_*`, `debug_*`, and `trace_*` requests over HTTP/WS. | **Untrusted.** Can target pruned ranges, non-canonical hashes, wide filters, and expensive EVM calls. |

The entire feature is gated behind the compile-time Cargo features `archive` / `exoware-archive` (both off by default) and runtime backend flags (`--archive.exoware.url` or `--archive.remote.url`, both unset by default), so default builds carry zero archive dependencies, RPC overrides, or network egress.

## Cryptographic Verification Matrix

| Family | Keyed by | Verified per read? | How verified | Residual risk |
| --- | --- | --- | --- | --- |
| `0x10` Header | Block | Yes | Hash equals local canonical header hash, or links to segment marker `last_hash`. | None on canonical nodes (headers are never pruned). |
| `0x11` Body | Block | Yes | `validate_body_against_header_base` (ommers hash, tx root, fork-aware withdrawals). | None. |
| `0x12` Receipts | Block | Yes | OP/Base receipt root matches `header.receipts_root`; Regolith-window deposit nonces cross-checked against `0x14` account changesets. | Regolith deposit nonces inherit `0x14` trust. |
| `0x13` Senders | Block | Yes | Parallel secp256k1 signature recovery against every transaction in the body. | None. |
| `0x01` BlockHash / `0x02` TxHash locators | Hash + segment | Yes (positive hits) | Target header hash or transaction hash at the claimed index is checked before returning. | Deleted locator turns a mined hash into `null` (false negative); caught by `SegmentAuditor`. |
| `0x04` LogAddress / `0x05` LogTopic postings | Field + segment | False positives only | Candidate blocks have headers, bodies, and receipts verified and logs re-filtered. Wildcard scans verify each header hash before trusting `logs_bloom == 0`. | Deleted posting omits matching blocks (false negative); caught by `SegmentAuditor`. |
| `0x03` StateHistory postings | Hashed key + segment | False positives only | Indexed change block must contain the key in `0x14`/`0x15`; otherwise rejected as `Unavailable` (4444). | Deleted posting causes state lookup to skip a change and read a later before-value or node state at archive head `H`. |
| `0x14` AccountChanges / `0x15` StorageChanges | Block | Format only | Canonical sort order, fixed width, and sentinel checks. No state-root recomputation. | Altered before-value returns wrong historical state or `eth_call`/trace output; caught by `SegmentAuditor` against a trusted source or marker digest. |

## Threats and Mitigations

### T1: Store Tampering, Row Corruption, and Forged Indexes

A corrupt or compromised store can return malformed values, swapped blocks, forged locators, forged zero blooms, or truncated continuation rows.

- **Fail-closed verification:** Every header, body, receipt list, sender list, and positive locator is verified before use. Any decode or integrity failure increments `base_archive_faults{domain}` and surfaces as JSON-RPC `4444` (`pruned history unavailable`), never silent wrong data.
- **Wildcard log bloom verification:** Wildcard `eth_getLogs` verifies each scanned header against its canonical hash before treating `logs_bloom == 0` as an empty block, preventing forged zero blooms from silencing logs.
- **Continuation reassembly integrity:** Missing, out-of-order, or over-length continuation parts fail with `Unavailable` (4444).
- **Unknown block hashes stay local:** A node keeps every canonical header, so a block hash the node does not know never consults the store; a forged `0x01` locator cannot inject a fake block.
- **On-demand audit:** `SegmentAuditor` rebuilds segment rows batch-by-batch from stored block rows, checks unexpected keys in enumerable block families, checks every rebuilt index row, and compares the stored-row digest against the marker.

### T2: Unverifiable State and Posting Omissions

Because the v1 format does not include MPT proofs for historical state and reads cannot prove absence in an untrusted KV store:

- Deleting a `0x03` state-history posting or tampering with `0x14`/`0x15` changesets can silently corrupt historical `eth_getBalance`, `eth_getStorageAt`, `eth_getTransactionCount`, `eth_getCode`, `eth_call`, and trace results.
- Deleting a `0x04`/`0x05` log posting or `0x02` tx-hash locator can cause silent omissions.
- The execution changeset prefetch window (`--archive.exoware.prefetch-bytes`) answers hits directly from `0x14`/`0x15` without cross-checking `0x03` postings.
- **Mitigations:** Restrict write API keys to trusted exporters, run periodic `SegmentAuditor` sweeps, isolate environments by validated namespace (`^[a-z0-9-]+/$`), and treat archive-backed historical execution as trusting store integrity for `0x03`/`0x04`/`0x05`/`0x14`/`0x15`.

### T3: Unfenced Concurrent or Incompatible Writers (CAS-Free Publication)

Exoware `Put` is unconditional overwrite without compare-and-swap.

- **Deterministic convergence:** Segment rows and the per-family `SegmentDigest` are pure functions of canonical finalized blocks. Honest concurrent exporters writing the same segment produce byte-identical rows and markers.
- **Marker-last visibility and contiguity:** Block rows and index rows are acknowledged before writing marker `k`. Publishing `k` requires marker `k - 1` to exist and match block `k·N`'s `parent_hash`; a mismatch halts export and sets `quarantined = 1` (`LinkageQuarantined`). An existing marker `k` with different contents halts export (`Quarantined`) without overwriting.
- **Read-after-write replica lag:** `ExowareStore` tracks the highest acknowledged write sequence (`written: AtomicU64`) and initializes sessions at that floor, preventing a writer from observing lagging replicas as missing config or missing predecessor markers.
- **Lost-ack recovery:** Ambiguous `Put` errors back off and re-read marker `k` (retrying the read a bounded number of times) before replaying identical bytes; a persistently failing recheck aborts without replaying.
- **Namespace isolation:** Namespaces must match `^[a-z0-9-]+/$`, so no valid namespace is a byte prefix of another; range scans and prune policies cannot cross namespaces.
- **Residual risks:** A rogue holder of write credentials can overwrite keys directly (detected later by `Quarantined` or `SegmentAuditor`, not prevented). A stalled exporter that resumes after retention pruned an old segment can re-insert pruned rows until the next periodic `reconcile_prune`; those rows remain invisible because readers enforce `earliest_segment`. Offline `archive-backfill --concurrency > 1` writes speculative rows ahead of ordered marker commits; if interrupted, orphan rows remain invisible until a rerun commits their markers.

### T4: Retention Races, Replica Lag, and Partial Answers

Pruning moves forward asynchronously on both the local node and the Exoware store.

- **Archive-side prune safety:** Every archive request pins a snapshot `(earliest_segment, highest_segment, marker)` under a fixed session sequence floor. When retention is enabled (`retain_segments` is set), `conclude` re-reads the highest marker in the same session and rejects the request with `Pruned` (4444) if retention moved past the lowest block the request touched (including cached entries and locator misses). Physical deletion lags logical retention by at least `prune_grace_segments >= 1` (default `2`).
- **Cached head staleness:** The 1-second `ArchiveHead` cache only trails a monotonically advancing archive head. Requests hitting `NotArchived` or a node-state `Local` failure at a cached head retry once from a fresh head (`begin_fresh`), and hash misses below a cached head scan newly published segments (`locate_past`).
- **Node-side prune safety:** `RetentionCache` (2 s TTL) refreshes immediately on any visibly incomplete Base deposit answer (`depositNonce` from Regolith, `depositReceiptVersion` from Canyon) or non-4444 local I/O error that may have raced static-file deletion, routing to the archive instead of serving defaulted fields.
- **Finality trust:** Both the live exporter (`ProviderSource::for_export`) and `archive-backfill` (`PersistedHead`) require an exact `ChainState::LastFinalizedBlock` row rather than trusting reth's seek fallback onto `LastSafeBlock` after restart, preventing publication of unfinalized blocks.
- **Startup retention validation:** Reader-only nodes refuse to start if account history, storage history, bodies, receipts, or tx-lookup is `Full` or has distance `<= segment_blocks + min_retention_margin`. Exporting nodes refuse `Full`, sub-minimum distance, or contract-log receipt filters.

### T5: Exporter Stall or Quarantine Exhausting Node Disk (`ArchiveExEx` Hold)

Exporting nodes install `ArchiveExEx`, which reports the last verified durable marker `H` as its finished height (genesis before marker 0). This holds reth's pruner so a finality stall or store outage never creates an unrecoverable archive gap.

- **Normal WAL footprint:** Reth's `ExExManager::finalize_wal` only clears the ExEx WAL (`<datadir>/exex/wal`) up to `min(finished, finalized)`. During normal operation an exporting node therefore keeps roughly one segment (`8,192` blocks) plus finality lag of full committed `Chain` bundles (blocks plus execution outcomes / `BundleState` with reverts) in the WAL.
- **Outage and halt failure modes:** While the exporter is halted, quarantined, or disconnected from Exoware, neither pruned history nor the ExEx WAL can advance past `H`. The WAL grows with every committed block (~1 block / 2 s on Base mainnet), which can fill disk and slow startup WAL replay if left unattended. Operator-recoverable startup errors (`ConfigMissing`, `ExportGap`) retry with backoff so provisioning config or running `archive-backfill` from another datadir recovers without restarting the node; integrity/quarantine halts (`Quarantined`, `LinkageQuarantined`, `ConfigMismatch`, `InvalidBlock`, `TooManyParts`, `ValueTooLarge`) stop the exporter loudly and require operator intervention and restart.
- **Pipeline-sync caveat:** Reth's offline `PruneStage` does not consult the ExEx hold. If a node is offline longer than its prune distance and catches up via pipeline sync, local history may be pruned before the exporter runs; startup `preflight` detects this and reports `ExportGap` naming the missing family and boundary.
- **Operational mitigations:** Size the datadir volume for at least two segments of ExEx WAL plus retention margin, and alert on `base_archive_exporter_running == 0`, `base_archive_quarantined == 1`, `base_archive_prune_held_blocks > segment_blocks + min_retention_margin`, `base_archive_lag_blocks`, and reth's `exex_wal_size_bytes`.

### T6: Public JSON-RPC Resource Exhaustion (DoS)

Untrusted RPC callers can attempt CPU, memory, store-call, or connection amplification against pruned history.

- **Time budgets and dedicated executor:** Store calls enforce `--archive.exoware.timeout` (default `5s`). Archived executions run on a dedicated `archive-exec` runtime with hard deadlines (`--archive.exoware.call-budget` default `5s`, `--archive.exoware.trace-budget` default `10s`); late tasks are aborted and return `4444`, even if an EVM inspector swallows DB errors. An RAII drop guard ensures fault counters and the `request_store_reads` histogram are still recorded on deadline timeout or client disconnect.
- **Bounded continuation assembly:** Continuation splitting, reassembly, and segment audits (`range_within`) enforce the same `MAX_ASSEMBLED_VALUE_BYTES` (256 MiB) cap so neither publishers nor corrupt stores can produce unreadable values or OOM readers/auditors with 65,535 parts.
- **Bounded log queries and caches:** `LogFilter` caps alternatives (`100`) and candidate blocks (`10,000`); `eth_getLogs` enforces reth's `--rpc.max-blocks-per-filter` and `--rpc.max-logs-per-response` with early chunk stopping (`32` blocks/chunk, `4` in flight). `ReadCache` (256 MiB default), `log_filters` (`4,096`), `RECENT_BLOCKS` (`64`), and the negative tx-hash cache (`4,096`, `5s` TTL) are bounded LRUs.
- **Connection multiplexing:** Default `--archive.exoware.connections 8` uses balanced HTTP/2 connections so large changeset responses do not head-of-line block small point reads under concurrent RPC load.
- **Speculative execution amplification (isolated in the final PR):** Speculative passes execute on the blocking pool without holding the real call's execution permit and can read keys the real call never reaches. Mitigations: node-wide semaphore `--archive.exoware.speculative-reads` (default `32`), `--archive.exoware.speculative-passes` (default `4`), drop-guard cancellation (`ExecutionCleanup`) that immediately aborts in-flight speculative passes and read tasks on completion, timeout, or client disconnect (serialized with task registration under the tasks lock so no handle leaks past stop), trace replay restricted to recently loaded archived blocks (avoiding critical-path archive fetches on `debug_traceCall`/`trace_call`/`eth_simulateV1`), and a runtime kill switch (`--archive.exoware.speculative-passes 0`).
- **Pending/unknown hash traffic:** Pooled hashes, unknown block hashes, and unindexed tx hashes on unpruned lookup nodes answer locally with zero store calls. Once local `TransactionLookup` is pruned, a bounded short-TTL negative tx-hash cache (`4,096` entries, `5s` TTL) collapses repeated polling for unmined or unknown hashes instead of amplifying remote locator reads.

### T7: Credential and Endpoint Exposure

- `EXOWARE_API_KEY` (direct store access) and `BASE_ARCHIVE_READER_TOKEN` (standalone reader Bearer auth) are read strictly from environment variables, never accepted as CLI arguments (preventing `/proc/<pid>/cmdline` and shell-history leaks) and never logged.
- Store and remote reader URLs are never logged verbatim; embedded userinfo is rejected by `RemoteHttpClient` and stripped from connection error messages.
- No live endpoints, buckets, or tokens are committed in code, tests, or docs.

### T8: Chain Identity and Format Mismatches

- Config row (`0x00`) encodes `(format, chain_id, genesis_hash, blocks_per_segment, start_segment, retain_segments)` and requires explicit `--archive.exoware.provision`.
- Exporters require byte-exact config equality; readers check `chain_id` and `genesis_hash` on open and disable the link (`link_disabled = 1`, `LinkDisabled`) on mismatch.
- Every key begins with `FORMAT_VERSION` (`1`), partitioning future format generations into disjoint key spaces.
- `archive-backfill` validates datadir genesis, exact `LastFinalizedBlock`, source prune eligibility, and storage-v2 static-file coverage before writing any row (including provisioning).

### T9: Known Scope Limits and Mainnet Compatibility

- **Format compatibility:** This implementation preserves byte-for-byte compatibility with the existing Base mainnet `base-archive/` format (`FORMAT_VERSION = 1`, `N = 8192`).
- **Unsupported RPCs over pruned history:** `eth_estimateGas` (Base's estimate override bypasses `PrunedHistory`), `eth_createAccessList`, `trace_filter`, `debug_storageRangeAt`, `eth_getProof`, `eth_simulateV1` with `--rpc.compute-state-root-for-eth-simulate` enabled (requires `state_root_with_updates`), and state/storage root or witness queries return errors or remain local-only.
- **Pre-Ecotone `SELFDESTRUCT`:** Pinned reth's static-file changeset writer ignores `wiped` flags; slots not explicitly touched during pre-Ecotone self-destruction may be absent from archived storage changesets.
- **Config mutation mid-run:** `ArchiveReader` reads `0x00` once at open; replacing a namespace with a different `blocks_per_segment` requires restarting readers.

### T10: Standalone Remote Reader Boundary (HTTP/2 over WAN)

Deploying `ArchiveServer` (embedded inside the Exoware process via `ArchiveServer::router()` over any `ArchiveStore`, or run as `base-exoware-archive-reader` over loopback `ExowareStore`) lets pruned `base-reth-node` instances anywhere read archived history over HTTP/2 (`--archive.remote.url`) without direct store access or WAN per-key round trips. This introduces an HTTP/2 network boundary between the execution node and the reader host.

- **Transport security and authentication:** Cross-network deployments must terminate TLS (`https://`, with optional private root CA via `--archive.remote.ca-cert`) or traverse an encrypted tunnel, and configure a shared secret via `BASE_ARCHIVE_READER_TOKEN`. The server checks `Authorization: Bearer <token>` in constant time (`constant_time_eq`) on every `/v1/*` endpoint except `/v1/health`. The client refuses embedded URL credentials, refuses plaintext `http://` to non-loopback hosts by default (requiring `--archive.remote.allow-insecure-http` explicitly for encrypted private tunnels), and disables HTTP redirects (`redirect::Policy::none()`) to block SSRF and Bearer-token exfiltration.
- **Untrusted server response bounds:** `RemoteHttpClient` enforces `--archive.remote.max-response-bytes` (default `64 MiB`) incrementally while streaming chunks so a malicious or misconfigured server cannot OOM a node before decoding, returning `ArchiveError::LimitExceeded` (mapped to JSON-RPC `INVALID_PARAMS`, not a `4444` integrity fault). The standalone server enforces the matching `--max-response-bytes` budget (default `64 MiB`) incrementally across chunked block-range and log queries so wide queries fail early with `LimitExceeded` before buffering unbounded rows. The versioned binary protocol (`WIRE_PROTOCOL_VERSION = 1`) bounds-checks every count, length prefix, and trailing byte before allocating, and caps batch keys (`128`), block ranges (`1,024`), wildcard log spans (`100,000`), and prefetch windows (`16 MiB` / `64` blocks).
- **Local cryptographic verification preserved:** The standalone reader has zero reth node dependencies and returns raw canonical rows plus `StateChangeLookup` (`Changed` vs `UnchangedAt { head_block, head_hash }`). Every remote node verifies headers against its own `NodeState::canonical_hash`, runs `BlockVerifier` locally on bodies, receipts, senders, Regolith deposit nonces, and positive tx locators, verifies zero-bloom headers and exact block-range coverage on wildcard `eth_getLogs`, verifies `UnchangedAt { head_block, head_hash }` against local `canonical_hash(head_block)` before falling back to local `NodeState`, and executes EVM/speculative passes locally. Forged or incomplete responses fail closed as JSON-RPC `4444`.
- **Residual state and omission trust:** Just as in T2, a compromised standalone reader (or store) can forge `0x14`/`0x15` before-values, omit `0x03`/`0x04`/`0x05`/`0x02` postings/locators, or claim `UnchangedAt` for a modified key. Restrict reader access to authorized nodes over TLS with Bearer authentication and protect the colocated reader host with the same trust level as the store.
- **Server-side DoS and stateless snapshot bounds:** `ArchiveServer` stores zero per-client session state (stateless `StateSnapshot` tokens are echoed back on `/v1/state/resolve` and `/v1/state/conclude`, preserving T4 retention-prune safety across requests). Before reading or caching postings on `/v1/state/resolve`, the server verifies every client-supplied `StateSnapshot` against its own published head (`earliest_segment <= highest_segment <= head.highest_segment`, matching `head_hash` at the live tip, and `base` above retention) and clamps the session floor to at least the server's observed head floor, preventing forged snapshots from poisoning the shared `ReadCache`. Bearer authentication, concurrency limiting (`--max-concurrent-requests`, default `256`), and per-request timeouts (`--request-timeout`, default `10s`) run in pre-body middleware before extracting any request body bytes (capped at `1 MiB`), so unauthenticated or trickling clients cannot hold permits or buffer request bodies. `ArchiveServer::serve` additionally bounds live TCP connections globally (`--max-connections`, default `1,024`) and per peer IP (`--max-connections-per-ip`, defaulting to `64` on non-loopback listeners and `0`/disabled on loopback listeners so a colocated TLS reverse proxy forwarding clients over `127.0.0.1` is not prematurely capped), enforces a first-authenticated-request deadline (`--request-timeout`) covering silent protocol detection and unauthenticated HTTP/2 prefaces, closes idle authenticated connections after `--idle-timeout` (default `60s`), and bounds HTTP/1 header read time (`--request-timeout`) and HTTP/2 concurrent streams per connection (`--max-concurrent-requests`). Responses are bounded by `--max-response-bytes` (default `64 MiB`), and cross-request memory is bounded in one shared `ReadCache` (`--cache-bytes`, default `256 MiB`).

