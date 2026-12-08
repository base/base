# Transaction Pool Invariants

Core security, soundness, DoS-resistance, and liveness invariants for Base's transaction pool, covering admission, replay safety, capacity and sponsor limits, state-driven invalidation, expiry, and builder forwarding.

## Admission authority

1. **Verified sender and fee payer.** Pool admission and accounting rely on the transaction's verified sender and authorized fee payer. Only a trusted handoff unreachable by untrusted callers may attest that authorization, and it can never bypass the receiving pool's limits or expiry rules.
2. **Sender-signed off-chain conditions.** Whenever sender authorization of off-chain conditions is required, unsigned conditions are rejected. Any verified condition signature must bind the chain, the signed transaction, and the complete predicate set.
3. **Protocol-aligned admission.** Only supported user transaction formats, never deposits or blob transactions, may enter the pool. Every admitted transaction must pass active chain, feature-gate, delegation, replay, and validity-window checks, plus all protocol and enabled operator limits for its format and origin (including reserved gas and any data-footprint cap). Future sequence positions may wait in the pool, but consumed sequences, used replay IDs, and validity windows beyond consensus limits are never admitted. Off-chain conditions, secondary nonce channels, and pool partitions grant no bypass.
4. **Fee-payer solvency.** At current admission fee parameters, the authorized fee payer must cover the transaction's maximum protocol fees, including separately charged payer authentication and applicable rollup data and operator fees. An explicit sender-funded transfer to the producer is not charged to a sponsor.

## Replay safety and selection

5. **One transaction per replay slot.** At most one pooled transaction can occupy a sender's sequence in a given nonce channel or a given nonce-free replay ID. Adding, editing, or removing off-chain conditions creates no extra slot. Resubmitting the same transaction never duplicates occupancy or accounting, and a different transaction replaces the incumbent only by meeting the required fee bump.
6. **Per-lane sequence ordering.** Selection never offers a sequenced transaction before an unsatisfied predecessor in its sender and nonce-channel lane. Removing or deferring a predecessor blocks only its own lane descendants, never other lanes, and consuming a predecessor clears only that dependency. Forwarding to a builder submits available predecessors before their dependants at that destination.
7. **Realizable bid priority.** When ranking by bid, eligible bids compare consistently without overflow or order inversion. Transactions below the base fee have no executable priority, an unfunded producer transfer cannot boost priority beyond what the sender can cover, and a dependent transaction's bid is never treated as independently realizable.

## Bounded residency and financial exposure

8. **Bounded, isolated capacity.** Pooled transactions and their attached data must stay within pool, per-sender, and in-flight authorization limits across all partitions and nonce channels. Conditional traffic cannot force capacity eviction of ordinary transactions. Capacity accounting must match surviving entries after every completed pool change, including rollbacks.
9. **Bounded public conditions.** Public conditional admission requires a bounded, non-empty predicate set with a finite block-height upper bound. Whenever a canonical head is known, that upper bound must also sit inside the active admission window.
10. **Conserved fee-payer exposure.** For transactions subject to fee-payer limits, each payer's tracked count and aggregate fee exposure must match its surviving entries and stay within its count and configured balance limits. Replacements and rollbacks cannot double-charge a slot, leak a dropped obligation, or miss a new sponsor.

## Canonical state and expiry

11. **Revalidate on canonical state changes.** When canonical state changes break an admission assumption such as fee-payer balance, sender code, or sequence or replay consumption, affected transactions must be rechecked or evicted, including admissions racing that change. Mining a predecessor alone does not drop a still-valid successor. If canonical state continuity is lost, state-dependent admissions must be revalidated or dropped rather than trusted across the gap.
12. **Protocol-time and block-height expiry.** Once a canonical head commits, the pool evicts and never selects transactions whose signed validity window has expired at that head or whose inclusive conditional upper block height is at or below that head's height. Selection for a target block must respect both its protocol time and its height, and staying in the pool never implies eligibility.

## Forwarding boundaries

13. **Keep private and conditional transactions confined.** A transaction accepted for private forwarding leaves the pool only through a trusted private forwarding path, and a conditional transaction is never forwarded without its attached conditions.
14. **Per-builder forwarding isolation.** Pending forwarding work to block builders is bounded per destination, so a slow or unreachable builder blocks neither pool admission nor forwarding to healthy builders.
