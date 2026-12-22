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

When `--builder.lookahead-mode` is set to `observe` or `enforce`, `BasePayloadBuilder` splits pool candidate selection onto a dedicated scout thread while the build thread follows accepted transactions in order and drives the parallel state-root task. Sequencer transactions and deposits are not bounded by lookahead deadlines. When set to `off` (the default), builds take the direct single-threaded path unchanged.

- Scout and follower use separate `CancelOnDrop` handles and separate `ValidityClock` instances so the scout never mutates build-job state or shares a single-writer clock across threads.
- `BuildRole` gates per-candidate and inclusion telemetry so each metric is emitted once per transaction.
- On a strict prefix (seal before exhausting accepted transactions, divergence, or cancellation), the scout's dormancy handle is discarded (`base_builder_lookahead_dormancy_discards_total`) and scout-side evictions are skipped for that build. In `enforce` mode, policy-dropped and stuck transactions are evicted and marked in `rejection_cache` only separately from scout-side lists and only when the follower did not diverge.
- See `crates/execution/lookahead/README.md` for modes, CLI flags, metrics, failure handling, and rollback.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
