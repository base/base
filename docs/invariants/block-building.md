# Block-Building Invariants

Core security, soundness, and liveness invariants for Base's payload construction, transaction selection, conditional transaction gating, resource metering, bundle simulation, and block sealing.

## Consensus input and replay fidelity

1. **Parent-bound construction.** A payload build starts from the exact state of its resolved parent block and derives the child block environment solely from that parent, the payload attributes, and the active chain rules.
2. **Exact consensus replay.** When pool inclusion is disabled, the sealed payload must contain exclusively the attribute-supplied transactions in exact order after block-start system transitions; if any supplied transaction cannot be decoded or included under the active rules, the build fails.
3. **Consensus prefix before pool selection.** Every payload build applies block-start system transitions and processes attribute-supplied transactions in order before selecting any pool candidate; local builder policies, limits, and metering never withhold attribute-supplied transactions.
4. **Deposits only from consensus attributes.** A deposit transaction may enter a block only through consensus payload attributes, never from the transaction pool.
5. **No blob transactions.** A blob-carrying transaction can never enter an L2 block; one supplied in payload attributes fails the build, and one in the pool is never selected.

## Transaction selection and budget soundness

6. **Execution as sole inclusion authority.** A pool transaction enters a block only if consensus execution accepts it against the exact state left by preceding transactions; pre-checks, caches, and metering may only exclude candidates and never admit one that execution would reject.
7. **Atomic candidate omission.** A candidate omitted from a payload—whether skipped before execution, rejected by validation, or rolled back before commit—contributes no state changes, gas, data usage, fee revenue, or metered usage to the block.
8. **Pool selection within effective limits.** Pool selection must respect both protocol limits and any tighter operator limits on gas, data availability, and block size, reserving worst-case gas including any protocol gas metered outside a transaction's declared gas limit; operator limits may only tighten protocol limits, never loosen them.
9. **Independent nonce lanes.** A missing nonce blocks only transactions that depend on it, not nonce-independent transactions from the same sender, and encountering an already-consumed nonce creates no gap for that sender's next eligible transaction.
10. **Funded priority bids.** A declared coinbase tip must not grant priority when the builder can establish against the current block state that the fee payer cannot cover worst-case execution, data, and operator fees or that the sender cannot cover the declared tip after those fees.

## Conditional transaction gating

11. **Sender-authorized, intact conditional submissions.** When validity signatures are verified, the sender's authorization must bind the chain, the signed transaction, and the complete predicate set, and unsigned sets are rejected whenever authorization is required; forwarding a conditional submission must preserve its predicates and authorization rather than stripping them into an unconditional pool transaction.
12. **Finite conditional lifetime.** A conditional transaction is admissible only with a bounded predicate set and a finite block-height upper bound within the active admission window.
13. **Point-of-inclusion predicate evaluation.** A builder may include a conditional pool transaction only after establishing that every attached predicate holds against the block context and state immediately before that transaction; unsupported predicates never hold, and state-read failures fail closed.
14. **Retryable deferral without missed wakeups.** An unsatisfied predicate that can still become true defers rather than permanently rejects the transaction, whereas one whose block-height bound has passed is never included; any state write or height advance that can satisfy a deferred transaction's blocking predicate must make it eligible for re-evaluation rather than relying on stale failure state.
15. **Bounded conditional work.** When a build reaches its predicate-evaluation work budget, remaining conditional candidates are deferred without being admitted unchecked or recorded as unsatisfiable, while ordinary transaction selection can continue.

## Resource metering and bundle simulation

16. **Metering as local, non-interfering policy.** Builder resource metering may only exclude pool candidates; it never alters protocol gas, fees, execution results, or block validity, and missing or uncomputable metering data never stalls block production.
17. **Transaction-specific estimates and execution-based admission.** Simulated resource estimates used to screen a candidate must identify that exact transaction rather than another bundle member or bundle total; before commit, observed executed gas and net state effects supersede their simulated estimates, and breaching an enforced per-transaction or remaining block budget rolls back the candidate.
18. **Scope-accurate metering eviction.** Only breaching an enforced per-transaction limit may evict a transaction from the pool on metering grounds; remaining block-budget exhaustion, observe-only overruns, and unavailable or failed metering calculations never evict a transaction.
19. **Isolated, complete bundle simulation.** Bundle simulation executes its members in submission order on an isolated view derived from one canonical parent without mutating chain state, the pool, or active builds; a successful response binds the ordered transaction hashes and reports every member, whereas any member decode, authorization, validation, or execution error fails the entire request without a partial result.

## Block sealing and delivery

20. **Exact replayability and request-bound delivery.** Every sealed payload's header and commitments must match independent consensus execution of its parent, attributes, and ordered transactions; a cancelled build never publishes a payload, and a successful payload request returns only a sealed result for that identified build.
