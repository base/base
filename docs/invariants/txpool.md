# Transaction Pool Invariants

Core security, soundness, denial-of-service resistance, and liveness invariants for Base's transaction pool: ingress validation, replay and sequence safety, capacity isolation, fee-payer limits, state-driven invalidation, expiry, eviction, priority ordering, privacy, and forwarding to block builders.

## Admission soundness and authorization

1. **Authorization-derived identity.** Pool admission and accounting must attribute authorization strictly to the transaction's verified sender and fee payer; a trusted handoff interface never reachable by untrusted callers may attest that authorization, but must never bypass the receiving pool's applicable limits or expiry policy.
2. **Protocol-aligned admission.** Only supported transaction formats—never deposit or blob-carrying transactions—may enter the pool, and each admitted transaction must satisfy the active chain, feature-gate, delegation, replay, and validity-window rules; future sequence positions may wait in the pool, whereas consumed sequences, consumed replay identities, and time horizons exceeding consensus limits are never admitted.
3. **Authorized fee-payer solvency.** At admission-time fee parameters, the authorized fee payer must cover the transaction's maximum protocol fee liability—including separately metered payer authentication and applicable rollup data and operator fees—without charging an explicit sender-funded producer transfer to a sponsor.
4. **Enforced admission limits.** Admission must enforce every protocol and enabled operator limit applicable to the transaction's format and origin, including all gas charged against block capacity and any active data-availability footprint ceiling.
5. **Delegation and authorization-limit parity.** Off-chain conditions, secondary nonce channels, or internal pool partitions must not bypass delegation rules or in-flight authorization limits; whenever on-chain sender code changes invalidate a delegation premise, affected pooled transactions must be re-checked or evicted.

## Replay safety, replacement, and sequencing

6. **Single occupant per replay slot.** At most one pooled transaction may occupy a given `(sender, nonce channel, sequence)` slot or nonce-free replay identity at a time; attaching, modifying, or removing off-chain conditions never creates an additional slot, re-submitting an identical transaction never duplicates occupancy or accounting, and a different transaction displaces the incumbent only by meeting the required replacement fee bump.
7. **Sequence-ordered selection and lane isolation.** Candidate selection never offers a sequenced transaction ahead of an unsatisfied prerequisite in its `(sender, nonce channel)` lane, and invalidating or deferring a candidate blocks only its lane descendants rather than independent lanes; consuming a prerequisite removes only that sequence dependency.

## Capacity bounds, eviction, and priority ordering

8. **Conditional capacity isolation and bounded residency.** Conditional occupancy must not force capacity eviction of ordinary transactions, and resident transactions together with their attached data must remain within the applicable pool and per-sender bounds.
9. **Bounded fee-payer exposure.** For transactions subject to fee-payer limits, the pool must enforce the payer's count limit and any configured aggregate balance limit against the obligations remaining after replacement, without double-counting an unchanged slot or omitting a new sponsor.
10. **Dependency-safe, unexecutable-first eviction.** Within a capacity budget under pressure, eviction prefers transactions that cannot currently execute, never leaves a descendant selectable after removing a required prerequisite, and never treats a descendant's bid as independently realizable.
11. **Consistent, realizable priority ordering.** When ranking by bid, eligible bids are compared consistently without arithmetic overflow or inversion, transactions below the base fee have no executable priority, and a declared producer transfer never raises priority above the sender's available backing.

## State-driven invalidation, accounting, and expiry

12. **State-driven invalidation without premature descendant loss.** When canonical state changes falsify a premise an admitted transaction relied on—such as fee-payer affordability, sequence or replay consumption, or sender code—affected transactions are re-checked or evicted without discarding still-valid successors merely because their predecessor was mined; an admission validated against stale state must not survive canonical invalidation.
13. **Fail-closed handling of lost state continuity.** Whenever canonical state continuity cannot be verified—such as after a chain reorganization or a missed canonical state update—the pool must not continue trusting state-dependent admissions without revalidating or discarding them.
14. **Conserved capacity and fee accounting.** After any admission, replacement, removal, eviction, or rollback completes, the pool must neither lose nor double-charge the capacity and fee obligations attributable to surviving entries.
15. **Exact time and block-height expiry.** Once canonical head `(H, T)` commits, the pool must evict and never select any transaction whose signed protocol-time window has elapsed at `T` or whose conditional inclusive block-height upper bound is at or below `H` (an upper bound `H` cannot admit a successor block); when selecting for a specific target block height and protocol time, transactions outside their validity window or block-height bounds must not be treated as executable.

## Privacy, forwarding, and administrative boundaries

16. **Public gossip non-leakage and conditional privacy.** Pending transactions are never broadcast over public execution-layer gossip; private transactions remain restricted to trusted private forwarding paths, and conditional transactions must never be forwarded without their attached conditions.
17. **Isolated, sequence-ordered builder forwarding.** When forwarding from mempool nodes to block builders, available sequence prerequisites are submitted before their dependants per destination, and outstanding forwarding work is bounded independently per destination so a slow or unreachable builder blocks neither pool admission nor healthy destinations.
18. **Privileged pool administration.** Destructive pool operations that remove other users' transactions are exposed only through an operator-only administrative interface and must never be reachable by untrusted callers.
