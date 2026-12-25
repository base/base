# `base-execution-payload-builder`

Payload builder for Base.

## Overview

Implements Base payload building and validation for the Base execution node. The
`BasePayloadBuilder` assembles new execution payloads from transaction pool contents and
`BasePayloadBuilderAttributes` received from the consensus layer. `BaseExecutionPayloadValidator`
verifies
built payloads against consensus rules. Also provides data availability configuration via
`BaseDAConfig` for fee calculation.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-execution-payload-builder = { workspace = true }
```

```rust,ignore
use base_execution_payload_builder::BasePayloadBuilder;

let builder = BasePayloadBuilder::new(evm_config, payload_validator);
let payload = builder.build_payload(attrs, best_payload)?;
```

## Lookahead Execution

When `--builder.lookahead` is set, `BasePayloadBuilder` splits pool candidate selection onto a dedicated scout thread while the build thread follows accepted transactions in order and drives the parallel state-root task. Sequencer transactions and deposits are not bounded by lookahead deadlines. Without it (the default), builds take the direct single-threaded path unchanged.

- Scout and follower use separate `CancelOnDrop` handles and separate `ValidityClock` instances so the scout never mutates build-job state or shares a single-writer clock across threads.
- `BuildRole` gates per-candidate and inclusion telemetry so each metric is emitted once per transaction.
- On a strict prefix (seal before exhausting accepted transactions, divergence, or cancellation), the scout's dormancy handle is discarded (`base_builder_lookahead_dormancy_discards_total`) and scout-side evictions are skipped for that build. Outside a dry run (`--builder.lookahead-dry-run`), policy-dropped and stuck transactions are handled separately from those lists. One is evicted from the pool and marked in `rejection_cache` only if the follower did not diverge and had confirmed every transaction the scout accepted before it.
- With lookahead on, including in a dry run, transactions the build finds permanently rejected or already used (nonce too low) are removed from the pool on a background thread. Direct builds remove them on the build thread. A scout from an earlier build can still hold a pool lock, and waiting for it would delay the build.
- See `crates/execution/lookahead/README.md` for modes, CLI flags, metrics, failure handling, and rollback.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
