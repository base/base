# Block-Building Invariants

Core security, soundness, and liveness invariants for Base's payload building, transaction selection, conditional gating, and local resource metering.

## Payload fidelity

1. **Parent-bound replayability**: Building starts from the exact state of the resolved parent block, using a child block environment derived solely from that parent, the payload attributes, and the active chain rules. Independently replaying those inputs and the sealed transaction order must produce the exact same header and consensus commitments.
2. **Required transactions come first**: Apply the block's opening system changes, then process the supplied transactions in order before selecting from the pool. Local policy must not drop a transaction the protocol requires. Reject the request if any supplied transaction has a noncanonical encoding. With the pool disabled, include exactly the supplied transactions or fail the build, and a reverted call does not by itself make its transaction invalid.
3. **Canonical deposit provenance**: Only deposits prescribed by the rollup rules may enter a canonical block. Neither user batch data nor pool selection can introduce a deposit.
4. **No blob transactions on L2**: A blob transaction in the payload attributes fails the build, and a blob transaction in the pool is never selected.
5. **Build-specific delivery**: A successful payload request returns a sealed block from that exact requested build. A cancelled build can never authorize a new delivery.

## Pool inclusion

6. **Execution is required for inclusion**: A pool transaction must pass consensus execution in its position in the block. Admission checks, simulations, and cached estimates may rule it out but cannot establish that it belongs in the block.
7. **Skipped transactions leave no trace**: Any candidate left out of the block leaves no state changes, gas or data usage, fee revenue, or metered usage in the block, even if it was rolled back after execution.
8. **Pool transactions must fit the remaining budget**: Count prior usage that the limit covers, and reserve the candidate's declared gas plus any additional gas required by the protocol. Never exceed a protocol limit. For local limits on transaction size, data footprint, or resource use, reject a candidate when its measured or estimated usage exceeds an enforced limit, using execution measurements in place of estimates for the same quantity when available. Observation alone does not exclude a transaction.
9. **Funded producer bids**: When a pool candidate declares a statically identifiable coinbase tip, skip it if readable block state shows its worst-case fee prepayment and that tip cannot be covered. Fee prepayments draw from the fee payer and the tip draws from the sender, drawing from the same balance only when they are the same account. Count a declared tip as revenue only if its transfer commits.
10. **Conditions must hold at inclusion**: Every attached predicate must hold for the target block and the state right before that transaction runs. Unsupported predicates, failed state reads, and expired conditions can never allow inclusion. A temporary failure defers the transaction instead of permanently disqualifying it, and a failed check cannot be reused after a relevant state or height change without rechecking.
11. **Bound the work spent checking conditions**: Once the budget is exhausted, defer candidates that still need a condition checked without treating an unchecked condition as false or admitting the transaction unchecked. Continue considering other eligible transactions.

## Local metering

12. **Metering changes selection, not consensus**: Local metering may change which pool transactions the builder selects. For a fixed parent, block environment, and ordered transaction list, it must not change execution results, protocol gas, fees, or validity. Missing estimates must not prevent the builder from producing a valid block.
13. **Keep bundle measurements with their transactions**: A bundle simulation starts from one parent snapshot and executes the transactions in order, returning measurements only if the entire bundle was simulated. When selecting a candidate, use only the measurement for its transaction hash and never charge it another transaction's usage or the bundle total.
