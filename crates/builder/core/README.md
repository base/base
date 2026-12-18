# `base-builder-core`

<a href="https://github.com/base/base/actions/workflows/ci.yml"><img src="https://github.com/base/base/actions/workflows/ci.yml/badge.svg?label=ci" alt="CI"></a>
<a href="https://github.com/base/base/blob/main/LICENSE"><img src="https://img.shields.io/badge/License-MIT-d1d1f6.svg?label=license&labelColor=2a2f35" alt="MIT License"></a>

Block builder library for Base. Wires the native Base payload builder from `base-execution-payload-builder` into a Base node together with the replica RPC extension and the shared metering store, and provides the in-process test harness used by builder integration tests.

## Overview

- **`NativePayloadServiceBuilder`**: Spawns the native payload builder behind reth's basic payload job generator, building one full block per payload job.
- **`BuilderConfig`**: Builder settings shared between the payload service and the RPC extensions, including DA and gas limits, validity-predicate tuning, resource metering, the rejection cache, and the new mempool's slot.
- **`MempoolFlag`**: How the node runs the new mempool (`base-mempool-actor`), set by `--mempool.mode`. `off` runs without it. `on` makes it the node's pool: it answers the replica RPC's inserts, the node's own pool refuses every transaction, the payload builder builds every block from it, and a panic in it stops the node. The payload service starts it on the node's chain with `--mempool.workers` check workers (4 by default) and sets the shared slot once, before the RPC modules are built. Its check applies the node's txpool policy (`--txpool.max-tx-input-bytes`, `--txpool.max-tx-gas`, `--txpool.minimum-priority-fee`), as the node's own pool does. The signature policy over validity predicates is the replica RPC's alone.
- **`MempoolReloader`**: In `on`, reloads the other replicas' pools (`--mempool.replicas`) into the new mempool when it starts, and again each time the pool asks, so a replica that restarts or lost transactions holds what the others hold. Its rustdoc gives the rules.
- **`ReplicaApiExtension`**: Registers the replica RPC: `base_insertValidatedTransactionsV2` and `base_mempoolPage`, both answered by the new mempool. Every replica processes the full V2 batch, but only the leader returns ordered verdicts; other replicas return the number processed. `ReplicaApiExtensionArgs::with_mempool` shares the payload service's mempool slot with it, which it reads once, when the RPC modules are built. With `--mempool.mode off` it also registers the v1 builder insert of the old pool, `base_insertValidatedTransaction` and `base_insertValidatedTransactions`, which forwarding RPC nodes (`--enable-tx-forwarding`) call, and `InsertMeteringAdapter` writes the metering they carry into the shared metering store. Off mode stays the rollback path until the mainnet cutover, after which v1 goes with the old pool.
- **`SequencerLeadershipProbe`**: Polls the consensus node's `admin_sequencerActive` and opens the transaction event gate only while this sequencer is the active leader, so inactive builders do not journal the transactions every builder receives. It also sets the mempool's leader bit to the last answer, and to `false` once three reads in a row fail or take longer than the poll interval, so `--mempool.mode on` needs a consensus URL (the unified `base sequencer` defaults it to its own consensus node).
- **`test_utils`**: Local node instances, chain drivers, transaction builders, and pool observers for integration tests (behind the `test-utils` feature).

## Features

- `jemalloc`: Use jemalloc allocator (default).
- `jemalloc-prof`: Enable jemalloc profiling.
- `metrics`: Export builder metrics (default).
- `test-utils`: Enable the in-process test harness.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-builder-core = { git = "https://github.com/base/base" }
```

To run the builder, use the [`base-builder`](../../../bin/builder/) binary.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
