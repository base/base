# Block-Building Invariants

Core security, soundness, and liveness invariants for Base's payload construction, transaction selection, conditional transaction gating, resource metering, bundle simulation, and block sealing.

## Consensus input and replay fidelity

1. **Parent-bound construction.** A payload build starts from the exact state of its resolved parent block and derives the child block environment solely from that parent, the payload attributes, and the active chain rules.
2. **Exact consensus replay.** When pool inclusion is disabled, the sealed payload must contain exclusively the attribute-supplied transactions in exact order after block-start system transitions; if any supplied transaction cannot be decoded or included under the active rules, the build fails.
3. **Consensus prefix before pool selection.** The block-start system transitions and accepted attribute-supplied transactions, in their supplied order, establish the state against which pool transactions are included; local builder policies, limits, and metering never exclude a protocol-required transaction.
4. **Canonical deposit provenance.** In canonical production, deposits must be prescribed by the rollup rules; neither user batch data nor the transaction pool may introduce a deposit.
5. **No blob transactions.** A blob-carrying transaction can never enter an L2 block; one supplied in payload attributes fails the build, and one in the pool is never selected.

## Transaction selection and budget soundness

6. **Execution as sole inclusion authority.** A pool transaction enters a block only if consensus execution accepts it against the exact state left by preceding transactions; pre-checks, caches, and metering may only exclude candidates and never admit one that execution would reject.
7. **Atomic candidate omission.** A candidate omitted from a payload—whether skipped before execution, rejected by validation, or rolled back before commit—contributes no state changes, gas, data usage, fee revenue, or metered usage to the block.
8. **Pool selection within effective limits.** Adding a pool transaction must not exceed any protocol limit or enabled local selection limit on gas, data availability, or transaction payload size, counting all preceding usage chargeable to that limit—including any gas the protocol requires reserving beyond a transaction's declared gas limit; operator limits may only tighten protocol limits, never loosen them.
9. **Independent nonce lanes.** A missing nonce blocks only transactions that depend on it, not nonce-independent transactions from the same sender, and encountering an already-consumed nonce creates no gap for that sender's next eligible transaction.
10. **Funded priority bids.** When selecting on declared tip, the builder must not credit a statically identifiable tip known to be unfunded in the candidate pre-state, charging applicable fee prepayments to the fee payer and the declared tip to the sender—combining obligations only when they resolve to the same account.

## Conditional transaction gating

11. **Sender-authorized conditional predicates.** Whenever sender authorization of inclusion conditions is required, unsigned predicate sets are rejected, and verification must bind the chain, the signed transaction, and the complete predicate set.
12. **Intact conditional forwarding.** A forwarded conditional transaction must preserve its predicates and any authorization rather than degrading into an unconditional pool transaction.
13. **Finite conditional lifetime.** Public conditional admission requires a bounded, non-empty predicate set with a finite block-height upper bound; whenever a canonical head is available, that bound must also lie within the active admission window.
14. **Point-of-inclusion predicate evaluation.** A builder may include a conditional pool transaction only after establishing that every attached predicate holds against the block context and state immediately before that transaction; unsupported predicates never hold, and state-read failures fail closed.
15. **Retryable conditional deferral.** A temporary predicate failure must not permanently disqualify an otherwise eligible transaction; before reusing a negative evaluation, the builder must account for relevant state and height changes, and must never include a transaction past its expiry.
16. **Bounded conditional work.** When a build reaches its predicate-evaluation work budget, remaining conditional candidates are deferred without being admitted unchecked or recorded as unsatisfiable, while ordinary transaction selection can continue.

## Resource metering and bundle simulation

17. **Metering as non-interfering local policy.** Resource metering is local selection policy: for identical block inputs it must never alter protocol gas, fees, execution semantics, or block validity, and unavailable metering data must never prevent production of a valid block.
18. **Transaction-bound estimates.** A simulated resource estimate attributed to a pool candidate must identify that exact transaction rather than another bundle member or a bundle total.
19. **Execution-superseding metering.** Before committing a pool candidate, observed execution measurements supersede simulated estimates of the same quantities, and a candidate exceeding an enforced per-transaction or remaining block budget must not be committed.
20. **Scope-accurate metering eviction.** Under metering-based eviction policy, only breaching an enforced per-transaction limit may justify pool removal; exhausted remaining block budgets, observe-only overruns, and unavailable measurements never justify eviction, and removal is not a verdict of consensus invalidity.
21. **Isolated, complete bundle simulation.** Bundle simulation executes its ordered members in isolation from one selected parent without mutating canonical state, the pool, or active builds, returning results for every member bound to their ordered hashes or failing the request; a validly executed call revert is a measurable outcome rather than a simulation error, and simulation success does not establish inclusion eligibility.

## Block sealing and delivery

22. **Exact sealed-payload replayability.** A sealed payload's header and consensus commitments must match independent replay from its parent with the prescribed block inputs and ordered transactions.
23. **Request-bound sealed delivery.** A successful payload request returns a sealed result for that identified build, and cancelled work cannot authorize a new payload delivery.
