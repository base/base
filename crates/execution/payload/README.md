# `base-execution-payload-builder`

Payload builder for Base.

## Overview

Implements Base payload building and validation for the Base execution node. The
`BasePayloadBuilder` assembles new execution payloads from transaction pool contents and
`BasePayloadBuilderAttributes` received from the consensus layer. `BaseExecutionPayloadValidator`
verifies
built payloads against consensus rules. Also provides data availability configuration via
`BaseDAConfig` for fee calculation.

`BasePayloadBuilder::with_source` sets where builds take their pool transactions from, as a
`PoolSource` made from the node's mempool mode: the node's own pool (`Node`) or the new mempool
(`base-mempool-actor`, `Mempool`). From the mempool,
`BasePayloadBuilderCtx::execute_mempool_transactions` asks it for the Ready transactions at
the parent and executes them through a `MempoolSelection`. Each write a transaction (or a
system call or deposit before it) makes wakes the Parked transactions filed under the
condition it makes true, each transaction under its first unmet condition on state. They join
the selection at their standing, so a backrun lands right after the write it waits for, also
when that transaction writes every key it waits on. A block wakes each transaction at most
once, so its waking work is bounded by the number of wakeable transactions however often its
writes move a key; one whose other conditions do not hold yet when it comes up waits for the
next block. Every candidate's conditions on state are checked against the block's state
before it executes: one an earlier write falsified is left out, with the rest of its lane. A
transaction that fails execution is reported to the mempool, and one that resource metering
excludes for good, or that the rejection cache holds, is refused, so it leaves the mempool
instead of staying Ready. The old loop builds the block from the node's own pool.

## Benchmarks

`cargo bench -p base-execution-payload-builder --bench native_build_loop` builds ten blocks of
120 transfers next to 20k and 40k validity transactions waiting on a balance that never comes,
through the old loop and from the mempool.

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

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
