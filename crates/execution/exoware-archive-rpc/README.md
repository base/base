# base-exoware-archive-rpc

Node wiring for `base-exoware-archive`:

- `ProviderSource`, the reth provider as the exporter's `BlockSource` and the reader's
  `NodeState`.
- The exporter: a supervised task that publishes finalized segments.
- The archive-backed `eth_` reads behind `ArchiveRpcBoundary`.
- The `--archive.exoware.*` arguments (`ExowareArchiveArgs`).
- `ArchiveBackfill`, the `base-reth-node archive-backfill` job (`ArchiveBackfillArgs`).

`ExowareArchiveExtension` is installed by `base-execution-cli` after `TxBaseRpcExtension`.
Without `--archive.exoware.url` it is a no-op and the node is unchanged.

## Arguments

| Flag | Default | Meaning |
| --- | --- | --- |
| `--archive.exoware.url` | unset | Store URL; unset disables the archive |
| `--archive.exoware.namespace` | `base-archive/` | Key namespace (`[a-z0-9-]+/`), refused at argument parsing otherwise |
| `--archive.exoware.export` | off | Run the exporter on this node |
| `--archive.exoware.provision` | off | Write the config row at exporter start if absent; an existing row must match |
| `--archive.exoware.segment-blocks` | 8192 | Blocks per segment, 1..=65536 |
| `--archive.exoware.start-block` | 0 | First archived block, segment-aligned |
| `--archive.exoware.retain-segments` | unset | Keep only the most recent segments |
| `--archive.exoware.timeout` | 5s | Timeout of one store call (reader and exporter), and the store budget of one archive read request that is not an execution (blocks, receipts, logs, `eth_getBalance` and friends) |
| `--archive.exoware.call-budget` | 5s | Whole budget of one `eth_call` or `eth_simulateV1` over archived state (see "Historical execution") |
| `--archive.exoware.trace-budget` | 10s | Whole budget of one `trace_*`, `debug_trace*` or `eth_callMany` execution over archived state |
| `--archive.exoware.prune-grace-segments` | 2 | Segments kept below the earliest served one before rows are deleted, ≥ 1 |
| `--archive.exoware.export-batch-blocks` | 256 | Blocks the exporter loads, encodes and writes at a time, 1..=65536; bounds its block memory |
| `--archive.exoware.min-retention-margin` | 4096 | Blocks of history a reader-only node must keep beyond one segment (see below) |
| `--archive.exoware.prefetch-blocks` | 8 | Blocks after an execution's base block whose changesets it prefetches, within the prefetch byte budget |
| `--archive.exoware.speculative-reads` | 32 | Most speculative store reads in flight across the node; further ones wait, and the execution's own reads never do; 0 starts none |
| `--archive.exoware.speculative-passes` | 4 | Most speculative passes of one execution over archived state (see "Execution reads" below); 0 runs none |
| `--archive.exoware.prefetch-bytes` | 4194304 | Bytes of changesets one execution over archived state prefetches; 0 reads every key of an execution by the point path, without the reader cache or speculative passes (see "Execution reads" below) |
| `--archive.exoware.cache-bytes` | 268435456 | Bytes of the reader's cache shared by all requests: decoded changeset rows, state postings, verified header hashes, verified blocks and hash locators; 0 turns it off (see "Execution reads" below) |
| `--archive.exoware.connections` | 8 | Independent HTTP/2 connections to the store, each request sent on the one with the fewest responses in progress, so small reads do not queue behind large responses on one connection; 0 keeps the store client's default transport (one pooled client). Above 0 the store must speak HTTP/2 (h2c or ALPN `h2`) |

The node refuses to start when the archive cannot cover its retention. The archive's head `H`
trails the node's head by the finality lag plus up to one segment, blocks above `H` are not
archived yet, and keys unchanged since `H` are read from the node's own history at `H`.

On an exporting node the pruner never passes `H` (see "Prune hold" below), so each of account
history, storage history, bodies, receipts and the transaction lookup only needs to be
unpruned, pruned before a fixed block, or kept for at least reth's own minimum distance for
that segment (`--prune.minimum-distance` when set) and at least one block. `full` pruning and
a contract-log receipt filter are refused.

A reader-only node has no hold: it relies on an exporter elsewhere keeping the archive close
to the head. Each segment must be unpruned, pruned before a fixed block, or kept for more than
`segment-blocks` + `min-retention-margin` blocks; `full` pruning is refused. The default margin
of 4096 blocks covers L1 finality (~13 minutes) at 200 ms blocks; at 2 s blocks about 512
suffices. A finality stall longer than the margin can still leave a gap on a reader-only node.

The store API key is read by the Exoware SDK from `EXOWARE_API_KEY` only. There is no flag
and it is never logged. There is no audit-interval flag; audits are on demand
(`SegmentAuditor`).

## Exporter

With `--archive.exoware.export` a node-started hook spawns the exporter on the node's task
executor with a graceful-shutdown signal; node shutdown waits for the round in flight. It
provisions the config row when asked, retries an unreachable store with backoff, opens
`SegmentPublisher` (which requires a byte-equal config row) and runs
`SegmentPublisher::run_until`. A config mismatch, missing config, quarantined segment or
oversized value stops the exporter with an error log; the node keeps serving.

Each segment is streamed `--archive.exoware.export-batch-blocks` blocks at a time, so the
exporter holds at most one batch of blocks plus the segment's index rows and postings (see
`base-exoware-archive`, "Exporter memory"). The marker digest is computed per family as the
rows stream ("Marker digest").

### Prune hold

An exporting node installs an execution extension, `exoware-archive`, whose finished height
caps reth's pruner. It reports the last block the exporter has published and checked against
the node (canonical hash and openable state), so reth never prunes a block before it is in the
archive. Until something is published it reports genesis, which prunes nothing. During a
finality stall the head keeps moving and the node keeps every block above `H`, so disk grows
by the stall's blocks. `prune_held_blocks` is the node's head minus the released block; the
extension logs one error when it passes `segment-blocks` + `min-retention-margin`. Alert on it
and on `lag_blocks` (finalized block minus the last published block).

If the exporter stops (config mismatch, quarantine, store down) the hold stays at the last
published block and pruning stops there until the exporter runs again.

The same finished height also holds reth's `ExEx` write-ahead log (`<datadir>/exex/wal`). reth
finalizes the WAL at the lowest finished height of all extensions or the finalized block,
whichever is lower, so the WAL keeps the full notification (blocks plus execution outcome:
bundle state and receipts) of every block above `H`:

- In steady state that is about one segment plus the finality lag of blocks.
- While the hold is frozen (store down, exporter stopped or quarantined, export gap) the WAL
  grows with every block, alongside the unpruned history.
- reth warns `WAL contains too many blocks and is not getting cleared` on each finalized block
  once the WAL holds more than 128 blocks. On an exporting node this warning is expected.

Watch reth's `exex_wal_size_bytes` and `exex_wal_committed_blocks_count` with
`prune_held_blocks`, and size the disk for both. A smaller `--archive.exoware.segment-blocks`
shrinks the steady-state WAL. Holding the pruner without pinning the WAL needs a reth change
(a prune cap separate from the `ExEx` finished height).

On a pinned reth, a restart after a safe-only forkchoice update loads the safe block as
finalized. The exporter does not trust that value: it waits for a forkchoice update to set a
finalized block, or for a database whose `LastFinalizedBlock` row was written exactly.

### Export gap

Before its first round the exporter checks that the node still holds its next block for
bodies, receipts and account and storage changesets. If one is pruned it stops with an
`archive gap` error naming the block, the family and the node's earliest block of it. The
remedy is `base archive-backfill` from a datadir that still holds those blocks, or, for a new
archive only, `--archive.exoware.start-block` at or above that block.

## Backfill

`base-reth-node archive-backfill` publishes the history of an archival reth datadir that the
archive does not hold yet, then exits. It is the way to fill an archive whose live exporter
started after the node had pruned, or to seed a new namespace.

```sh
base-reth-node archive-backfill --chain base --datadir /data/base \
  --archive.exoware.url https://store --archive.exoware.namespace base-archive/ \
  --archive.exoware.provision
```

It takes `--chain`, `--datadir` (with `--datadir.static-files` and `--datadir.rocksdb`) and
the archive flags above. `--archive.exoware.url` is required. The live exporter's `export`,
`prune-grace-segments` and `min-retention-margin` are hidden and refused. Leave
`--archive.exoware.retain-segments` unset for a full-history archive: readers honor it as
soon as the config row exists. Its own flags:

| Flag | Default | Meaning |
| --- | --- | --- |
| `--from-segment` | next segment | First segment to consider; below the next segment skips published ones, above it is a gap and is refused |
| `--to-block` | unset | Cap on the highest block; never raises the target past persisted finality |
| `--concurrency` | 1 | Segments written at once, 1..=64 |
| `--verify-existing` | off | Rebuild published segments from `--from-segment` and compare them with their markers |

The datadir is opened read-only (MDBX, static files and a `RocksDB` secondary) and may belong
to a running node. The `RocksDB` directory must already exist; the secondary creates scratch
files next to it. The target is frozen once per run: the lowest of the datadir's exact
persisted finalized block (`ChainState` `LastFinalizedBlock`; a datadir with only a safe
block has none and is refused), its persisted head and `--to-block`, rounded down to the last
whole segment. A partial segment is never published.

Before any write, provisioning included, it checks that the datadir's genesis is the chain's,
that the plan starts at the archive's highest marker + 1 (or below it with
`--verify-existing`), that the first segment's parent hash is the highest marker's last hash,
and that the source can serve every block of the plan. Only a trusted archival source is
supported: a contract-log receipt filter, any bodies, receipts or history pruning that has
reached the range, a prune mode that would reach it at the source tip, or missing changeset
static files with storage v2 each fail with the segment and family named. Pruned senders pass;
they are recovered from signatures.

With `--concurrency 1` segments are published one at a time as the exporter does, and the
next batch is loaded and verified while the current one is written. With N > 1 up to N
segments are in flight. Rows of later segments may be written before earlier markers; they are
invisible until their marker exists, and each speculative segment's first parent hash is
checked against the source's hash of the previous segment's last block before its first put.
Markers are committed strictly in order, each only after marker k-1 exists with a matching
last hash. Memory grows with N (one segment's batch, index rows and postings each) and
throughput does not scale linearly.

Any error stops the job: nothing is retried and no row is deleted. A marker is never written
past a failed or missing predecessor. Ctrl-C stops launching segments and waits for the
commit in flight; the command then exits with an error naming the committed count. A rerun
resumes from the highest marker + 1. Rows left by an interrupted or failed run are rewritten
byte-equal by the rerun. Run one publishing job per namespace at a time, live exporter
included; a second writer is caught by the marker checks and stops.

Handoff to the live exporter, in order:

1. Provision with the archive's start block and layout (`--archive.exoware.provision` on the
   first backfill run, or an existing row; the row must match byte for byte). Provisioning is
   exclusive: one writer of the config row.
2. Run `archive-backfill` until it exits 0 with no pending whole segment.
3. Stop it, then start the serving or exporting nodes with the same archive flags. The
   exporter continues from the highest marker + 1. The live node must hold readable state at
   the archive head `H` and the source data of the next segment. Going back to backfill means
   stopping the exporter first.

A marker that differs from the rebuilt one is terminal: the job stops and the segment needs
manual cleanup, or the archive a fresh namespace.

The run logs blocks, bytes, puts, blocks per second and, on Linux, peak RSS. Metrics are the
archive's (`backfill_segments`, `backfill_target_segment`, `backfill_in_flight`) when the
`metrics` feature is on.

## Reads

Every method asks the node first. The archive is used only when the node's own data for the
request is pruned:

| Method | Goes to the archive when | Archive path |
| --- | --- | --- |
| `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getBlockReceipts`, `eth_getTransactionByBlock{Hash,Number}AndIndex` | The node answered 4444, or returned `null` for a pruned number, or its answer is visibly incomplete over pruned data: a deposit lacks a field its fork requires (`depositNonce` from Regolith, `depositReceiptVersion` from Canyon; Base defaults both when the receipt is gone) and a fresh retention read shows its receipts or lookup pruned. A complete answer is served as is, with no retention read. A block hash the node does not know keeps the node's answer with no store call: the node never prunes headers and the archive holds only finalized canonical blocks, so an unknown hash is a block the node has not seen yet or a forked-out one, never pruned history. | The verified block at the node's number for it |
| `eth_getBlockTransactionCountBy{Number,Hash}` | 4444 or `null` for a pruned number, against the earliest body only | Same |
| `eth_getTransactionByHash`, `eth_getTransactionReceipt` | As for blocks. A `null` stays local without a store call when the hash is in the local pool or the node's `TransactionLookup` is unpruned and has no entry for it, so pending-transaction polling never reaches the store; a transaction the node still places is read at that block. | Tx locator, then the verified block |
| `eth_getLogs` | The node answered 4444 (for `blockHash`, only for a block the node knows) | Blocks below the node's first complete block from the archive, the rest from the node's filter, no gap. The archive part reads candidate blocks 32 to a request, 4 requests at a time, and takes their logs in block order. reth's `--rpc.max-blocks-per-filter` and `--rpc.max-logs-per-response` apply to the combined result with reth's errors; the archive reader stops once the 32-block chunk that crosses the log cap is reached (chunks already in flight are dropped). |
| `eth_getFilterLogs` | The node answered 4444 for a log filter installed through `eth_newFilter` on this node | As `eth_getLogs` with the filter's criteria. The node's filter handler still owns the filter, its id and its expiry; the criteria are remembered here (4096 filters, least recently used first out) and forgotten on `eth_uninstallFilter` |
| `eth_feeHistory` with reward percentiles | The node answered 4444 | The node answers the header part (headers are never pruned) with reth's own block-count rules; each block's rewards are computed with reth's function from the node's block and receipts while it holds them, and below that from the archive (header, body and receipts of 32 blocks per request, one range read per family, 4 requests at a time, each verified against its header) |
| `eth_getBalance`, `eth_getTransactionCount`, `eth_getCode` | The block (number, hash, `earliest`; EIP-1898 objects included) is at or below the `AccountHistory` checkpoint, or the node refused the read as pruned | State history seek through the reader cache (see "Execution reads"), else the node's state at the archive head `H` |
| `eth_getStorageAt` | Same, against `StorageHistory` | Same |

`latest`, `pending`, `safe` and `finalized` never reach the archive, and neither does a number
above what the node holds. `eth_getTransactionCount` with a non-zero `nonce_key` is always
answered by the Base transaction override; every local protocol-nonce read also goes through
it, so the override's behavior is unchanged.

Errors map once, in `ArchiveRpcBoundary`:

- A number-addressed request in the pruned range, or a hash that resolved in the archive,
  gets 4444 `pruned history unavailable: <reason>` when the archive cannot answer (outage,
  timeout, integrity fault, retention moved). Never `null` or empty data.
- A block hash the node does not know gets the node's own answer without a store call.
- A transaction hash the node cannot place returns `null` for a genuine archive miss, and also
  when the store failed before the hash resolved (`hash_fallbacks` metric, warning log), so
  polling for a pending transaction does not turn into errors during an outage.
- Log query limits are `-32602` with reth's messages.

A local read that fails with a server error (reth's static-file pruner can delete a file
under an in-flight read) rereads retention fresh: if the block is now below the node's
boundary the archive answers under the same rules, otherwise the node's error is returned
unchanged.
A node that lacks the canonical hash of an archived block cannot verify it and answers 4444.
Deposit nonces of the Regolith window (`depositNonce` in transactions and receipts) are
trusted-store fields, like state and log completeness: the receipt root does not cover them and
the reader only checks them for consistency with the archived account changes (see
`base-exoware-archive`).
Responses are built by `ArchiveConverter` with the node's own Base response constructors, so
they equal what the node served before it pruned.

Each RPC request reaches the archive at most once: `ArchiveEth`'s local calls use
`BaseEthApi::without_pruned_history()`, so the execution hook below never reads the archive for
a request `ArchiveEth` already routes. The `requests` counter counts archive read requests begun.

## Historical execution

`eth_call`, `eth_callMany`, `trace_block`, `debug_traceTransaction` and
`debug_traceBlockByNumber` run reth's own EVM for pruned blocks. The extension installs
`ExowareHistory` as `BaseEthApi`'s `PrunedHistory` hook, which takes over only at the execution
seam (`Call::spawn_with_state_at_block`), the recovered-block loader and the transaction+block
resolver:

- State: the node opens its own state first and reads it once. If it refuses with
  `StateAtBlockPruned` or `InsufficientChangesets`, the execution runs once on
  `ArchiveStateProvider` (account, storage and code at the end of block N, from the archived
  before-values and the node's bytecodes and canonical hashes). Other errors are unchanged.
- Async store reads run on a dedicated `archive-exec` runtime. One absolute deadline from the
  start of the request covers the state open, the blocking-task wait, every read and the
  marker recheck; finishing late is 4444. It is `--archive.exoware.call-budget` for
  `eth_call` and `eth_simulateV1`, and `--archive.exoware.trace-budget` for everything else
  that executes (`trace_*`, `debug_trace*`, `eth_callMany`), which replays block
  transactions. Each store call inside it is still bounded by `--archive.exoware.timeout`.
- Any archive failure during execution, including one a tracer swallows (`prestateTracer`
  code reads), and a failed marker recheck return 4444, never a result.
- Pruned bodies (missing or `BlockExpired`) load as verified archived blocks with no BAL.
  Transactions keep the node's location when it has one; the archive locator is used only
  when the node cannot place the hash.

### Execution reads

On its first account or storage read, an execution over the state at the end of block B reads
the account and storage changesets of blocks B + 1 to B + 8 (`--archive.exoware.prefetch-blocks`,
capped at the archive head H), with
one range read per family sent together and alongside that first read, so the prefetch adds no
round trip. A key changed in those blocks takes its value from the earliest of them that
changes it, with no further store call. Any other key takes the lookup: its first change after
the prefetched blocks from its state postings, then that block's changeset row, or the node's
state at H when it never changed after them. The node's hash at H is checked once for those
reads (and once more if the first read needs the node). `--archive.exoware.prefetch-bytes`
(4 mebibytes by default) caps the prefetched changesets; a missing, corrupt, oversized or
over-budget prefetched row only ends the prefetch, and the keys it might hold take the lookup.
With the flag at 0 every read takes the point path with no cache.

The reader keeps a cache shared by every request, `--archive.exoware.cache-bytes` (256 mebibytes
by default), evicting the least recently used entries past it. Published segments never change,
so nothing in it goes stale:

- Decoded changeset rows by family and block, from lookups and prefetches. A prefetch whose
  rows are all cached makes no store call.
- What each lookup learned about a key's postings: the segments it scanned and the postings it
  found in them. A later lookup of the key reads only the segments published since, or nothing
  while the archive head has not moved, so a key that never changes after B (a config slot, a
  proxy implementation slot, token metadata) costs no store call after its first lookup.
- Verified header hashes, so a repeated execution at the same block skips the header read.
- Decoded and verified blocks (header, body, receipts and senders), so a repeated block,
  receipt or transaction answer skips the store reads and the verification, including sender
  recovery.
- Block- and transaction-hash locator rows, so a repeated hash lookup skips its range scan;
  what a locator points at is still read and checked against the hash.

A repeated execution therefore costs no marker read within the reader's head TTL (1 s; see
`base-exoware-archive`, "Archive head"), and one after it (plus the marker reread with
retention), whatever its keys.

The EVM reads one key at a time, so a cold execution makes its lookups one after another. To
put them in flight together, an execution also runs as speculative passes alongside itself:

- A pass runs the same execution over a speculative state that never waits on the store. A
  key the execution already holds (prefetched or resolved) is answered exactly. Any other key
  starts its lookup in the background, once per execution, and is answered at once from the
  node's latest state, which most keys still match. The pass therefore walks close to the real
  execution's path at local speed and starts its reads together.
- The real execution, running at the same time, finds those reads in flight or done: account
  and slot lookups of one execution share one lookup per key.
- Passes repeat after the reads of the previous one settle, each walking further along the real
  path, until one starts no new read, the execution concludes, or 4 passes ran
  (`--archive.exoware.speculative-passes`). When the execution concludes, the passes' reads
  still running are stopped.
- `eth_call` runs the call again. A trace (`trace_block`, `debug_traceBlockByNumber`,
  `debug_traceTransaction`) replays the block B + 1 it traces with the node's EVM, with nonce,
  balance and fee checks off, since the senders' latest state would refuse most of its
  transactions before they read anything. The block is the copy the trace just loaded from the
  archive, else the node's, else one read from the archive before the trace starts.

Speculative reads never decide an answer: a pass's result is thrown away, and its failures
are not the execution's. They are reads of the same immutable rows the execution would read.
Passes can read keys the execution never reaches, where the latest state sends them down
another path. So that this extra load never saturates the store, at most
`--archive.exoware.speculative-reads` (32 by default) speculative reads are in flight across
the whole node. The reads executions wait on take no permit; a speculative read waits for one,
and is dropped if its execution resolved the key meanwhile. With
`--archive.exoware.speculative-passes 0`, `--archive.exoware.speculative-reads 0` or
`--archive.exoware.prefetch-bytes 0` no speculative read starts.

The `request_store_reads` metric is a histogram of the store calls of each archive request,
recorded when it concludes; `posting_cache_hits` counts lookups the cached postings answered
with no store call; `speculative_reads` and `speculative_reads_skipped` count speculative reads
started, and those dropped because the execution resolved the key while they waited.
`eth_estimateGas` is not covered: Base's estimate override opens state directly and does not
use this hook.

Limits: results are only as trustworthy as the archived state rows (there is no state root to
check them against). The first lookup of a key outside the prefetched blocks is at least 1
store round trip (2 when its change row is not cached yet). Speculative passes overlap them
where the guessed path matches the real one; a key the guesses miss is still read when the
execution reaches it. With the hook installed, every execution except `pending`
pays one extra local account read before it starts (the probe that makes reth decide whether
the state is pruned). reth resolves `latest`, `safe`, `finalized` and `earliest` to a block hash
before an execution starts, so `eth_call` at `latest` pays it too; only a caller that passes the
literal `latest` tag to the execution seam skips it. State roots, proofs and witnesses are unsupported (4444), and so is
`hashed_post_state` for a destroyed account.

## Gaps

- `eth_estimateGas`, `eth_createAccessList`, `eth_simulateV1`, `trace_filter`,
  `debug_storageRangeAt` and `eth_getProof` over pruned history are not tested and may refuse.
- Uncle methods, `eth_getFilterChanges` and subscriptions are not routed (filter changes and
  subscriptions only cover new blocks).
- Retention reads are cached for 2 s (`RETENTION_TTL`), and an answer whose deposit fields
  are present is never rechecked. A visibly incomplete answer always rereads retention, so
  defaulted deposit fields over pruned receipts are never served.

## Tests

```sh
cargo test -p base-exoware-archive-rpc
cargo test -p base-execution-cli --lib standard_node
```

- `pruned_node_serves_history_from_archive`: a dev node with 64-block retention exports to an
  in-process simulator; every block, transaction, receipt, log and state response captured
  before pruning is JSON-equal after pruning. With the simulator stopped, number-addressed
  reads are 4444 and unknown hashes stay `null`. A forged block-hash locator for a hash the
  node does not know is never read: the node's answer stands.
- `block_reads_over_pruned_bodies_make_one_archive_request` (its own binary, counting the
  process-wide `requests` metric): a block read over pruned bodies makes exactly one archive
  request, also with the store down, and an unknown block hash makes none across all five
  hash-addressed block methods.
- `unpruned_node_with_store_down_answers_locally`: misses and recent reads stay local.
- `transaction_count_override_is_preserved`: `nonce_key` answers equal the Base override's.
- `backfill_from_datadir_serves_a_pruned_reader`: the backfill job runs as a separate process
  (this test binary, `backfill_child_process`) on a live unpruned node's storage v2 datadir,
  once at three finalized segments and again near the tip with `--concurrency 3
  --verify-existing`; a pruned reader with no exporter that built the same chain answers
  every compared request exactly as the unpruned source.
- `finality_stall_holds_the_pruner`: finality is held while the head runs past the prune
  distance plus three segments; no prune checkpoint advances and no marker is published.
  Once finality resumes the markers are contiguous to the new boundary and the stalled
  segment, pruned afterwards, is served from the archive exactly as it was served locally.
- `empty_archive_with_store_down_holds_pruning`: an exporter that cannot reach the store holds
  pruning entirely.
- `unset_labels_match_a_node_without_the_archive`: with no safe or finalized block set, reads
  at `safe` and `finalized` answer as the node without the archive on both endpoints and make
  zero store requests.
- Unit tests cover the error boundary, hash fallback, routing per checkpoint, the retention
  cache, argument parsing, the exact finality read and source eligibility, the trusted
  finalized row after a restart, the export gap preflight, and the prune hold draining the
  extension manager.
