# Block-Building Invariants

Core security, soundness, and liveness invariants for Base's payload building, transaction selection, conditional gating, and local resource metering.

## Payload fidelity

1. **Parent-bound replayability.** Building starts from the exact state of the resolved parent block, using a child block environment derived solely from that parent, the payload attributes, and the active chain rules. Independently replaying those inputs and the sealed transaction order must produce the exact same header and consensus commitments.
2. **Protocol-prescribed prefix.** Block-start system transitions and accepted attribute transactions, in supplied order, set the state before any pool transaction is considered. Local builder policy can never drop a protocol-required transaction. When pool inclusion is disabled, the supplied list is the entire block, so any transaction that fails to decode or execute fails the build.
3. **Canonical deposit provenance.** Only deposits prescribed by the rollup rules may enter a canonical block. Neither user batch data nor pool selection can introduce a deposit.
4. **No blob transactions on L2.** A blob transaction in the payload attributes fails the build, and a blob transaction in the pool is never selected.
5. **Build-specific delivery.** A successful payload request returns a sealed block from that exact requested build. A cancelled build can never authorize a new delivery.

## Pool inclusion

6. **Execution is the sole inclusion check.** A pool transaction enters the block only if consensus execution accepts it against the state left by earlier transactions. Admission checks, simulations, and caches can never replace real execution.
7. **Skipped transactions leave no trace.** Any candidate left out of the block leaves no state changes, gas or data usage, fee revenue, or metered usage in the block, even if it was rolled back after execution.
8. **Enforced selection budgets.** Adding a pool transaction must stay within every applicable protocol and enabled local limit on gas, data footprint, encoded size, or metered resources. Selection counts all prior chargeable usage plus any extra gas the protocol reserves outside a transaction's declared gas limit. Real execution measurements override estimates of the same metric before commit, and local limits can only tighten protocol limits, never relax them.
9. **Funded producer bids.** When ordering candidates by declared coinbase tip, the builder ignores any statically identifiable tip that is clearly unfunded against the current block state. Fee prepayments draw from the fee payer and the tip draws from the sender, drawing from the same balance only when they are the same account.
10. **Conditions must hold at inclusion.** Every attached predicate must hold for the target block and the state right before that transaction runs. Unsupported predicates, failed state reads, and expired conditions can never allow inclusion. A temporary failure defers the transaction instead of permanently disqualifying it, and a failed check cannot be reused after a relevant state or height change without rechecking.
11. **Bounded predicate work.** When a build uses up its predicate-evaluation budget, remaining conditional candidates are deferred without being treated as false. Exhausting that budget must neither admit unchecked conditional transactions nor stop ordinary transactions from being selected.

## Local metering

12. **Metering never changes consensus.** For the same block inputs, local resource metering never changes protocol gas, fees, execution behavior, or block validity. Missing metering data must never block producing a valid block.
13. **Transaction-specific estimates.** Any bundle estimate used during selection must come from a complete simulation of the ordered bundle against one parent snapshot, with each measurement tied to its own transaction hash. Neither another member's measurement nor the bundle total may be charged to a single candidate.
