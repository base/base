# Block-Building Invariants

Core security, soundness, and liveness invariants for Base's payload construction, transaction selection, conditional gating, and local resource metering.

## Payload fidelity

1. **Parent-bound replayability.** Construction starts from the exact state of the resolved parent, with the child environment determined by that parent, the payload attributes, and the active chain rules. Independent replay with those inputs and the sealed transaction order must reproduce the header and all consensus commitments.
2. **Protocol-prescribed prefix.** Block-start system transitions and accepted attribute transactions, in supplied order, establish the state before pool selection. Local builder policy cannot exclude a protocol-required transaction. When pool inclusion is disabled, the supplied list is the entire transaction list, and failure to decode or include any entry fails the build.
3. **Canonical deposit provenance.** Only deposits prescribed by the rollup rules may enter a canonical payload. Neither user batch data nor pool selection can introduce a deposit.
4. **Blob-free L2 payloads.** A blob-carrying transaction in the payload attributes fails the build. A blob-carrying pool candidate is never selected.
5. **Build-specific delivery.** A successful payload request returns a sealed result from the identified build. Cancelled work cannot authorize a new delivery.

## Pool inclusion

6. **Execution-authorized inclusion.** A pool transaction enters the payload only if consensus execution accepts it against the state left by preceding transactions. Admission, simulation, and cached checks cannot substitute for execution.
7. **Atomic omission.** An omitted candidate leaves no state changes, gas or data consumption, fee revenue, or metered usage in the block, including when omission follows execution.
8. **Enforced selection budgets.** Adding a pool candidate must fit every applicable protocol and enabled local limit on gas, data footprint, encoded size, or metered resources. Selection counts all prior chargeable usage and required gas reservations beyond the declared gas limit. Available execution measurements supersede estimates of the same quantity before commit, and local limits can tighten but never relax protocol limits.
9. **Funded producer bids.** When selecting by declared tip, the builder cannot credit a statically identifiable tip known to be unfunded in the candidate's pre-state. Fee prepayments draw on the fee payer and the tip draws on the sender, combining on one balance only when those accounts coincide.
10. **Conditions true at inclusion.** Every attached predicate must hold for the target block and the state immediately before the transaction. Unsupported predicates, failed state reads, and expired conditions cannot authorize inclusion. A temporary failure defers rather than permanently disqualifies the transaction, and a negative result cannot be reused across a relevant state or height change without revalidation.
11. **Bounded predicate work.** Exhausting the build's predicate-evaluation budget defers remaining conditional candidates without declaring their conditions false. It must neither permit unchecked inclusion nor stop ordinary transaction selection from continuing.

## Local metering

12. **Consensus-independent metering.** For identical block inputs, local resource metering cannot alter protocol gas, fees, execution semantics, or block validity. Unavailable measurements must not prevent producing a valid block.
13. **Transaction-specific measurement.** A bundle estimate used for selection must come from a complete simulation of the ordered bundle against one parent snapshot, with each result bound to its transaction hash. Neither another member's result nor the bundle total is a measurement of the candidate.
