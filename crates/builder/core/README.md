# `base-builder-core`

<a href="https://github.com/base/base/actions/workflows/ci.yml"><img src="https://github.com/base/base/actions/workflows/ci.yml/badge.svg?label=ci" alt="CI"></a>
<a href="https://github.com/base/base/blob/main/LICENSE"><img src="https://img.shields.io/badge/License-MIT-d1d1f6.svg?label=license&labelColor=2a2f35" alt="MIT License"></a>

Block builder library for Base. Wires the native Base payload builder from `base-execution-payload-builder` into a Base node together with the builder RPC extensions and the shared metering store, and provides the in-process test harness used by builder integration tests.

## Overview

- **`NativePayloadServiceBuilder`**: Spawns the native payload builder behind reth's basic payload job generator, building one full block per payload job.
- **`BuilderConfig`**: Builder settings shared between the payload service and the RPC extensions, including DA and gas limits, validity-predicate tuning, resource metering, the rejection cache, and the new mempool's slot.
- **`MempoolFlag`**: How the node runs the new mempool (`base-mempool-actor`), set by `--mempool.mode`. `off` runs without it. `on` makes it the node's pool: it answers the builder RPC's inserts, the node's own pool refuses every transaction, the payload builder builds every block from it, and a panic in it stops the node. The payload service starts it on the node's chain with `--mempool.workers` check workers (4 by default) and sets the shared slot once, before the RPC modules are built. Its check applies the node's txpool policy (`--txpool.max-tx-input-bytes`, `--txpool.max-tx-gas`, `--txpool.minimum-priority-fee`), as the node's own pool does; the signature policy over validity predicates is the builder RPC's alone.
- **`MempoolReloader`**: Reloads a replica's pool into the new mempool when it starts, in `on`, so a replica that restarts holds what the others hold. `--mempool.replicas` lists the other replicas' builder RPC URLs. It asks every replica for `base_mempoolPage` pages, holds each transaction to the builder RPC's own checks on validity predicates, and admits them as live traffic. Admission is idempotent, so the pool ends with the union of the other replicas' pools. A reload at a head the node has not caught up on yet converges as the pool follows the chain. A replica that fails, is not reloaded itself, or answers a next page that does not start past the last, is skipped. Then it marks the pool reloaded, which lets the pool serve its own pages; with no replica, or none that serves, the pool starts empty. Afterwards it reloads each time the pool asks (`Mempool::ask_reload`): when a v2 caller reports a gap. The pool answers a transaction it holds at once, so a reload checks only what it lacks; reloads are at least a minute apart, and asks in between make one more. The replicas that did not serve a reload are reloaded after that minute, asked or not, and only they, until they serve. Only a failed request counts: a transaction the pool answered not now during a reload is not asked for again.
- **`BuilderApiExtension`**: Registers the builder RPC: `base_insertValidatedTransactionsV2` and `base_mempoolPage`, both answered by the new mempool. `BuilderApiExtensionArgs::with_mempool` shares the payload service's mempool slot with it; it reads the slot once, when the RPC modules are built.
- **`SequencerLeadershipProbe`**: Polls the consensus node's `admin_sequencerActive` and opens the transaction event gate only while this sequencer is the active leader, so inactive builders do not journal the transactions every builder receives. It also sets the mempool's leader bit to the last answer, and to `false` when a read fails or takes longer than the poll interval, so `--mempool.mode on` needs a consensus URL (the unified `base sequencer` defaults it to its own consensus node).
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
