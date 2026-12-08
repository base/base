# Transaction Pool Invariants

Core security, soundness, denial-of-service resistance, and liveness invariants for Base's transaction pool: ingress validation, replay and sequence safety, capacity isolation, fee-payer limits, state-driven invalidation, expiry, eviction, priority ordering, privacy, and forwarding to block builders.

## Admission soundness and authorization

1. **Authorization-derived identity.** Every account identity used for pool admission and accounting derives from verified transaction authorization—never from an unverified submitter claim—unless received over an authenticated trusted handoff interface that is never reachable by untrusted callers and waives only re-authentication, not validation, limits, or lifetime checks.
2. **Protocol-aligned admission.** Only supported transaction formats—never deposit or blob-carrying transactions—may enter the pool, and each admitted transaction must satisfy the active chain, feature-gate, delegation, replay, and validity-window rules; future sequence positions may wait in the pool, whereas consumed sequences, consumed replay identities, and time horizons exceeding consensus limits are never admitted.
3. **Authorized fee-payer solvency.** At admission, the authorized fee payer must be able to cover the transaction's worst-case charge—including protocol gas metered outside the declared gas limit and any applicable rollup data-availability and operator fees—without shifting a sender-funded producer tip onto a sponsor.
4. **Uniform admission limits.** Protocol limits and applicable operator limits on transaction size, gas, fees, and data footprint apply uniformly across all supported transaction formats, and no transaction exceeding block gas or data-footprint capacity is admitted.
5. **Delegation and conditional inclusion separation.** A transaction carrying off-chain inclusion conditions must neither install or modify an account delegation nor originate from an already-delegated sender; if a sender's account code changes on chain so that it can become delegated, its pooled conditional transactions are evicted.

## Replay safety, replacement, and sequencing

6. **Single occupant per replay slot.** At most one pooled transaction may occupy a given `(sender, nonce sequence, position)` slot or nonce-free replay identity at a time; attaching, modifying, or removing off-chain conditions never creates an additional slot, re-submitting an identical transaction never duplicates occupancy or accounting, and a different transaction displaces the incumbent only by meeting the required replacement fee bump.
7. **Sequence-ordered selection and lane isolation.** Candidate selection never offers a sequenced transaction ahead of an unsatisfied prerequisite in the same `(sender, nonce sequence)` lane, and invalidating or deferring a candidate holds all of its lane descendants without stalling unrelated sequences or nonce-free transactions; once a prerequisite is satisfied—whether by commitment or canonical consumption—its immediate successor becomes eligible.

## Capacity bounds, eviction, and priority ordering

8. **Conditional capacity isolation and bounded untrusted input.** Conditional transactions are subject to an isolated capacity budget so bursts of unexecuted or deferred conditional traffic cannot evict standard transactions under capacity pressure; pool residency is bounded by configured transaction-count, memory (including attached metadata), and per-sender limits, and untrusted ingress bounds request, batch, and metadata size to prevent attacker-controlled memory exhaustion.
9. **Bounded fee-payer exposure.** A fee payer's aggregate in-flight exposure across all senders and nonce sequences is bounded in transaction count and worst-case reserved fees against its known balance; on replacement, limits apply to the resulting obligations so an unchanged slot is not double-counted, while switching sponsorship to a different payer counts against the new payer's limits.
10. **Dependency-safe, unexecutable-first eviction.** Under capacity pressure, unexecutable transactions (behind a sequence gap or unable to meet the pending base fee) are evicted before executable ones; eviction never leaves a transaction executable after a required predecessor is evicted, and an expensive descendant never shields a cheaper or stalled prerequisite from eviction.
11. **Exact, realizable priority ordering.** Fee-based priority ordering is an exact, overflow-free total order over realizable effective bid per unit of gas at the candidate base fee; transactions below the base fee have no executable priority, and a declared producer tip never increases selection or eviction priority unless backed by the sender's known balance over cumulative obligations without arithmetic wraparound.

## State-driven invalidation, accounting, and expiry

12. **State-driven invalidation without premature descendant loss.** When canonical state changes falsify a premise an admitted transaction relied on—such as fee-payer affordability, sequence or replay consumption, or sender code—affected transactions are re-checked or evicted without discarding still-valid successors merely because their predecessor was mined; an admission validated against stale state must not survive canonical invalidation.
13. **Fail-closed handling of lost state continuity.** Whenever canonical state continuity cannot be verified—such as after a chain reorganization or a missed canonical state update—the pool must not continue trusting state-dependent admissions without revalidating or discarding them.
14. **Conserved capacity and fee accounting.** Accounted slots, memory, and fee reservations match resident pool entries: every allocation is acquired once on admission and released once on any removal, eviction, rejection, or rollback.
15. **Exact time and block-height expiry.** A transaction bounded by a signed validity window is evicted no later than the first canonical block past its effective bound, and a conditional transaction bounded by an inclusive block height is evicted once that block commits—never earlier on expiry grounds—under the same boundary semantics as execution and block building.

## Privacy, forwarding, and administrative boundaries

16. **Public gossip non-leakage.** Private transactions and transactions carrying off-chain inclusion conditions are never announced or served to peers over public transaction gossip, so their raw signed bytes cannot leak without their conditions.
17. **Isolated, sequence-ordered builder forwarding.** Forwarding from mempool nodes to block builders preserves each sender's sequence order per destination and bounds per-destination work so a slow or unreachable builder blocks neither pool admission nor forwarding to other builders.
18. **Privileged pool administration.** Destructive pool operations that remove other users' transactions are exposed only through an operator-only administrative interface and must never be reachable by untrusted callers.
