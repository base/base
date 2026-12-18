# `base-execution-payload-builder`

Payload builder for Base.

## Overview

Implements Base payload building and validation for the Base execution node. The
`BasePayloadBuilder` assembles new execution payloads from transaction pool contents and
`BasePayloadBuilderAttributes` received from the consensus layer. `BaseExecutionPayloadValidator`
verifies
built payloads against consensus rules. Also provides data availability configuration via
`BaseDAConfig` for fee calculation.

`BasePayloadBuilder::with_mempool` takes the node's mempool mode (`MempoolMode` from
`base-mempool-actor`), which says where builds take their pool transactions from: the node's
own pool (`Off`) or the new mempool (`On`). From the mempool,
`BasePayloadBuilderCtx::execute_mempool_transactions` asks it for the Ready transactions at
the parent and executes them through a `MempoolSelection`. Each write a transaction (or a
system call or deposit before it) makes wakes the Parked transactions filed under the
condition it makes true, each transaction under its first unmet condition on state. They join
the selection at their standing. A block wakes each transaction from the pool's index at most
once. Local retries share the evaluation budget. The builder checks each candidate's state conditions
before it executes. A candidate, Ready or woken, whose conditions do not hold is reparked for
the rest of the block on its first failing condition: a later write that makes it true brings
it back at its standing. The pool keeps no record of this wait.

An account's nonce lane moves on the block's committed writes to that account's nonce, by the
lane's own transaction or by another one's EIP-7702 authorization, Ethereum and Base
transactions alike: each write passes over every candidate below the new nonce, reparked, held
or still to come up, so none executes, and releases the one at the new nonce, held or Parked at
the parent behind a wakeable transaction (`BuildView::successors`). A nonce channel or a one-time
id moves on inclusion instead (`MempoolSelection::advance`). Each released candidate competes
at its own standing and must pass its own checks.

Each write that scans the transactions waiting on its key, whether or not it wakes
one, and each evaluation of state predicates count against the predicate evaluation budget
(`predicate_eval_hard_cutoff`); once it is spent, the transactions with state predicates left
are deferred to a later block, while one whose only predicates are on the block number is not.
A transaction the EVM fails is skipped when a write of the block before it explains the failure
(a lack of funds after a write to its sender's or payer's balance or to the L1 fee parameters, a
nonce failure after a write to its sender's nonce), and rejected otherwise, so it leaves the mempool. One that
resource metering excludes for good, or that the rejection cache holds, leaves it too, instead
of staying Ready. The rejections reach the pool only once the build completes: a cancelled or
aborted build reports nothing. The old loop builds
the block from the node's own pool.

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
