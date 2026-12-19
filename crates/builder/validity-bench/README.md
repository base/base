# `base-validity-bench`

End-to-end benchmark for payload build latency with a large validity transaction pool (the pool
of transactions carrying validity predicates). It launches a real Base sequencer node in
process and drives it over the Engine API at the Denim 200 ms block cadence, the way the
consensus layer does, while the pool holds up to millions of validity transactions.

The binary is [`validity-bench`](../../../bin/validity-bench/README.md).

## What runs

The node under test is the production stack with nothing stubbed: `BaseNodeRunner` with
`NativePayloadServiceBuilder`, MDBX, the real `BaseTransactionPool` (including the validity
pool), the real EVM and state root, and the production builder, pool, and engine flags with
their production defaults. The binary uses the production builder's global allocator
(jemalloc), keccak cache, and engine persistence defaults. Denim, Everest, and Osaka (Azul) are
active at genesis.

For every block the driver, standing in for the consensus layer:

1. sleeps until the next slot boundary (`--slot-ms`, default 200). A build that overruns its
   slot makes the driver skip to the next boundary; skipped slots are counted, never hidden;
2. submits any gate flips scheduled for this block (see the workload below);
3. sends `engine_forkchoiceUpdatedV3` with attributes carrying the L1-info deposit and the
   Denim `BaseTimeUpdateTx`;
4. waits for the builder's frozen-payload (`payload_ready`) hint;
5. calls `engine_getPayloadV5`. FCU sent to `getPayload` returned is the **gossip-ready
   latency**; builds above `--deadline-ms` (default 150) count as deadline misses;
6. imports the block with `engine_newPayloadV4` and an FCU to the new head, timed separately.

The first `--warmup` builds (default 5) are reported separately as cold-start samples.

## Commands

Build with `--release`; a debug build is flagged in the output and its latencies are not
representative.

```sh
# One run (all flags after the recipe name go to the binary).
just validity-bench --validity-txs 100000 --builds 200

# A realistic mixed run: 8 predicates per transaction, 10% eligible at genesis, a 10% class
# that becomes eligible in block 30 and ineligible in block 60, 500 ordinary tx/s, and churn.
just validity-bench --validity-txs 1000000 --builds 100 --predicates 8 \
  --eligible-fraction 0.1 --flip 30:60:0.1 --flip 70:never:0.05 --ordinary-tps 500 \
  --churn-insert-per-slot 10 --churn-replace-per-slot 10 --churn-remove-per-slot 5

# The scale sweep: one run per size, each into target/validity-bench/sweep-<time>/n<size>.
# Sizes come first, quoted; the remaining flags apply to every run.
just validity-bench-sweep "0 10000 100000 1000000" --builds 100 --predicates 8

# Without just.
cargo run -p base-validity-bench-bin --release -- --validity-txs 10000
```

`validity-bench --help` lists every flag, including all production `base-builder`,
`--txpool.*`, and `--engine.*` flags.

## Workload

Everything is derived from `--seed` (default 1) and recorded in `summary.json`, so a run is
reproducible. Key `i` of each account family is the first valid secp256k1 scalar of
`keccak256(seed || family || i || attempt)`.

Genesis funds one sender per validity transaction (1 ETH each), the ordinary and churn
senders, a gate flipper, and the watched accounts, and deploys a storage-writer contract at
`0x…0ba5e1` whose runtime code stores calldata word 1 into the slot named by calldata word 0.
The genesis allocation, chain-spec state root, and MDBX initialization are timed. The block gas
limit is `--gas-limit` (default 30,000,000, Base mainnet's genesis default).

Each validity transaction is an EIP-1559 transfer with a real secp256k1 signature (signed in
parallel) and optional calldata (`--calldata-bytes`). Its predicates are:

- a finite deadline, `block_number <= admission block + deadline`, as raw ingress requires
  (`--deadline-blocks`, default 300 = the 60 s ingress window at 200 ms; spread the deadlines
  with `--deadline-min-blocks`). Runs longer than the deadline watch the initial load expire;
- a gate for its eligibility class (from 2 predicates up): a storage slot equal to one
  (`--gate-kind storage`) or a balance of at least 2 ETH (`--gate-kind balance`);
- always-true fillers cycling storage, balance, and nonce predicates. With
  `--diversity shared` they watch `--shared-locations` genesis-populated locations; with
  `--diversity diverse` every transaction watches its own empty locations.

`--predicates` sets the total per transaction, 1 to 16 (the mainnet cap), or `mixed` for a
per-transaction draw from 1, 4, 8, and 16. A one-predicate transaction carries only its
deadline and is eligible whatever its class.

Eligibility classes:

| Knob | Class |
|---|---|
| `--eligible-fraction F` | gate open at genesis |
| `--flip ON:OFF:F` (repeatable) | gate opened by a transaction included in block `ON` and closed in block `OFF` (`never` keeps it open); the builder wakes the class within block `ON` |
| remainder | gate never opens (dormant) |

`--gates-per-phase` spreads each class over several gates. Gate flips are ordinary
transactions with a high priority fee, inserted just before the build of their block.

Injection mirrors `base_sendRawTransactionValidity` on a node that admits submissions itself:
predicate validation, the block-expiry window, sender recovery, and the validity-signature
policy, then `add_transactions` with `TransactionOrigin::Private` in batches
(`--insert-batch`, `--insert-concurrency`). `--validity-origin external` uses the origin of
extension-free forwarded builder inserts; `--validity-inject rpc` submits through the node's
real `base_sendRawTransactionValidity` over HTTP instead. Unset validity-pool limits are sized
to hold the whole workload; explicit `--rollup.validity-pool-max-count`,
`--rollup.validity-pool-max-size`, and `--rollup.validity-pool-max-account-slots` win. After the
load the run checks occupancy and fails, after writing its output, on any rejection or eviction
unless `--allow-rejections` is set.

Concurrent traffic during the driven phase:

- `--ordinary-tps R` submits signed transfers (or, with `--ordinary-storage-fraction`,
  scratch-slot writes) from `--ordinary-senders` senders, through the pool or
  `eth_sendRawTransaction` (`--ordinary-via rpc`), recording admission latency;
- churn, offset half a slot from the builds: `--churn-insert-per-slot` new validity
  transactions, `--churn-replace-per-slot` 25% fee bumps of pooled ones,
  `--churn-remove-per-slot` removals, and `--churn-target-occupancy` top-ups (at most
  `--churn-max-topup-per-slot` per slot).

The run stops after `--builds` measured builds or `--duration` (for example `5m`), whichever
comes first.

## Output

Results go to `--output-dir` (default `target/validity-bench/<unix-seconds>`). The node's data
directory is a temporary directory removed at exit unless `--datadir` or `--keep-datadir` is
given.

| File | Contents |
|---|---|
| `builds.jsonl` | One `BuildRecord` per build: `block`, `warmup`, `skipped_slots`, `slot_lag_ms`, `fcu_call_ms`, `ready_ms` (`null` if the hint never came), `gossip_ready_ms`, `missed_deadline`, `new_payload_ms`, `head_fcu_ms`, `total_ms`, `tx_count`, `validity_included`, `flips_submitted`, `flips_included`, `gas_used`, `gas_limit`, `occupancy_before` / `occupancy_after` (`validity`, `validity_bytes`, `pending`, `queued`, `basefee`, `total`), `cpu_user_ms`, `cpu_sys_ms`, `rss_bytes` |
| `summary.json` | `config` (every flag and the argv), `seed`, `machine` (CPU, memory, OS, git revision and dirty flag, debug build), `setup` (key, genesis, chain spec, node launch, and signing timings), `load` (ingress and pool rejections by label with a sample message, insert latency and throughput, occupancy, evictions, class sizes), `warmup` and `measured` (p50/p90/p95/p99/p99.9/max of gossip-ready, ready-hint, `newPayload`, and head-FCU latency; deadline misses; ready timeouts; skipped slots; transactions and validity transactions per block; gas; validity occupancy min/max; CPU per build), `traffic`, `churn`, `flips_accepted`, `memory`, `cpu_total_ms`, `metrics`, `aborted` |
| `summary.md` | Short human-readable summary and latency table |
| `metrics.prom` | Final Prometheus snapshot of every node metric, prefixed `reth_` |
| `rss.jsonl` | Resident memory sampled every second |

`summary.json`'s `metrics` copies the builder and pool series whose names contain `validity`,
`predicate`, `native_payload`, `dormant`, `payload_ready`, `txs_included`, `txpool_guard`, or
`rejection`, for example `reth_base_builder_validity_predicate_eval_duration_per_block`,
`reth_base_builder_native_payload_build_duration`,
`reth_base_builder_validity_predicate_evaluations_total`, and
`reth_txpool_validity_dormant_transactions`. Histograms are rendered as summaries with the
0, 0.5, 0.9, 0.95, 0.99, 0.999, and 1 quantiles.

Memory: `rss_bytes` is `phys_footprint` on macOS (which counts compressed memory) and `VmRSS`
on Linux; `peak_rss_bytes` is `getrusage`'s maximum resident set size. CPU times are the whole
process's user and system time.

## Limitations

- The consensus layer is simulated: no L1 derivation, conductor, or P2P gossip. Every block
  carries the same sample L1-info deposit.
- Block timestamps follow the Denim schedule by block number, so they fall behind wall time
  when builds overrun their slots.
- Machine details come from `sysctl` and `sw_vers` (macOS) or `/proc` (Linux) and are left
  empty where a sandbox blocks them.
- Only EIP-1559 validity transactions are generated; Base transactions (type `0x7b`) are not.
