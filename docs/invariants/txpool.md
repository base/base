# Transaction Pool Invariants

Core security, soundness, denial-of-service resistance, and liveness invariants for Base's transaction pool, covering admission, replay safety, capacity and sponsor bounds, state-driven invalidation, expiry, and builder forwarding.

## Admission authority

1. **Authenticated attribution.** Admission and accounting use the transaction's verified sender and authorized fee payer. Only a trusted handoff inaccessible to untrusted callers may attest that authorization, and it cannot waive the receiving pool's limits or expiry policy.
2. **Sender-bound conditions.** When sender authorization of off-chain conditions is required, unsigned conditions are rejected. Whenever a condition signature is verified, it must bind the chain, the signed transaction, and the complete predicate set.
3. **Protocol-aligned admission.** Only supported transaction formats, never deposits or blob-carrying transactions, may enter the pool. Each admitted transaction must satisfy the active chain, feature-gate, delegation, replay, and validity-window rules, along with all protocol and enabled operator limits applicable to its format and origin, including reserved gas and any data-footprint ceiling. Future sequence positions may wait, whereas consumed sequences, consumed replay identities, and time horizons beyond consensus limits are never admitted. Conditions, secondary nonce channels, and pool partitions grant no exemption.
4. **Fee-payer solvency.** At admission-time fee parameters, the authorized fee payer must cover the transaction's maximum protocol fee liability, including separately metered payer authentication and applicable rollup data and operator fees. An explicit sender-funded producer transfer is not a sponsor liability.

## Replay safety and selection

5. **Exclusive replay slots.** At most one resident transaction occupies a sender's sequence in a given nonce channel or a given nonce-free replay identity. Adding, modifying, or removing off-chain conditions creates no new slot. Resubmitting an identical transaction never duplicates occupancy or charges, and a different transaction displaces the incumbent only by meeting the required fee bump.
6. **Lane-local dependencies.** Selection never offers a transaction ahead of an unsatisfied prerequisite in its sender and nonce-channel lane. Removing or deferring a prerequisite blocks only its dependent successors, never independent lanes, and consuming a prerequisite removes only that sequence dependency. Forwarding to a builder submits available prerequisites before their dependants at that destination.
7. **Realizable bid priority.** When ranking by bid, the pool compares eligible bids consistently without arithmetic overflow or inversion. A transaction below the base fee has no executable priority, an unfunded producer transfer cannot increase priority beyond the sender's backing, and a dependent bid is not independently realizable.

## Bounded residency and financial exposure

8. **Bounded, isolated capacity.** Resident transactions and attached data must stay within the applicable pool, per-sender, and in-flight authorization bounds across partitions and nonce channels. Conditional occupancy cannot force capacity eviction of ordinary transactions. Capacity charges must match surviving entries after every completed pool change, including rollback.
9. **Bounded public conditions.** Public conditional admission requires a bounded, non-empty predicate set with a finite block-height upper bound. Whenever a canonical head is available, that upper bound must also lie within the active admission window.
10. **Conserved fee-payer exposure.** For transactions subject to fee-payer limits, each payer's count and aggregate fee obligations must reflect exactly the surviving entries and stay within the applicable count and configured balance limits. Replacement or rollback cannot charge a slot twice, leave a departed obligation reserved, or omit a new sponsor.

## Canonical state and expiry

11. **Canonical-state revalidation.** When canonical state changes invalidate an admission premise such as fee-payer affordability, sender code, or sequence or replay consumption, affected entries must be rechecked or evicted, including admissions racing the change. Mining a predecessor alone does not invalidate a still-valid successor. Whenever canonical state continuity cannot be verified, state-dependent admissions must be revalidated or discarded rather than trusted across the gap.
12. **Protocol-time and height expiry.** Once a canonical head commits, the pool evicts and never selects transactions whose signed time window has elapsed at that head or whose inclusive conditional upper height is at or below that head's height. Selection for a target block must respect both its protocol time and its height, and continued residence is never proof of eligibility.

## Forwarding boundaries

13. **Private transaction confinement.** A transaction accepted for private forwarding may leave the pool only through a trusted private forwarding path, and a conditional transaction must never be forwarded without its attached conditions.
14. **Destination-isolated forwarding.** Outstanding forwarding work to block builders is bounded independently per destination, so a slow or unreachable builder blocks neither pool admission nor forwarding to healthy destinations.
