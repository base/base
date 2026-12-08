# Transaction Pool Invariants

Core security, soundness, DoS-resistance, and liveness invariants for Base's transaction pool, covering admission, replay safety, capacity and sponsor limits, state-driven invalidation, expiry, and builder forwarding.

## Admission authority

1. **Verified sender and fee payer**: The pool uses the verified sender and authorized fee payer for admission and accounting. It may trust another service to verify them only if untrusted callers cannot submit attestations on that service's behalf. The receiving pool still enforces its own limits and expiry rules.
2. **Sender authorization for off-chain conditions**: When sender authorization is required, accept conditions only if the sender signed them or a trusted verifier confirmed that signature. The signature must bind the chain, the signed transaction, and every submitted condition.
3. **Admission follows the active rules**: Admit only supported user transactions, never deposits or blob transactions. Check the active rules for the transaction's chain, format, delegation, replay protection, and signed validity window, and apply the admission limits for its origin including reserved gas and any enabled data limit. A future sequence may wait, whereas a consumed sequence or replay ID may not. Attaching conditions or choosing another nonce channel does not waive these checks.
4. **Fee-payer solvency**: The authorized fee payer must cover the maximum gas charge, including any separately charged payer authentication. When admission checks rollup data and operator fees, include them at the current fee parameters. Charge an explicit transfer to the block producer to the sender, not to a separate sponsor.

## Replay safety and selection

5. **One transaction per replay slot**: At most one pooled transaction can occupy a sender's sequence in a given nonce channel or a given nonce-free replay ID. Adding, editing, or removing off-chain conditions creates no extra slot. Resubmitting the same transaction never duplicates occupancy or accounting, and a different transaction replaces the incumbent only by meeting the required fee bump.
6. **Sequence order within a nonce channel**: Offer each sender's transactions in sequence within each nonce channel. A missing or deferred predecessor blocks later transactions in that channel but creates no sequence dependency in another channel. Consuming the predecessor clears the sequence dependency, not any other condition. Submit available predecessors to each builder before their successors.
7. **Realizable bid priority**: When ranking by bid, eligible bids compare consistently without overflow or order inversion. Transactions below the base fee have no executable priority, an unfunded producer transfer cannot boost priority beyond what the sender can cover, and a dependent transaction's bid is never treated as independently realizable.

## Bounded residency and financial exposure

8. **Capacity and eviction**: Count each retained transaction and its attached data against the capacity that applies to it. Changing nonce channels must not evade a sender or authorization limit that applies across those channels. Making room for conditional transactions must not evict ordinary transactions. After an insertion, removal, or rollback, capacity accounting must match what remains.
9. **Bounded public conditions**: Public conditional admission requires a bounded, non-empty predicate set with a finite block-height upper bound. Whenever a canonical head is known, that upper bound must also sit inside the active admission window.
10. **Fee-payer limits**: Count each retained transaction once against its payer's transaction limit. If the payer has an aggregate balance limit, its balance must cover the sum of the maximum fees for those transactions. A replacement releases the old obligation and charges the new one only if the change succeeds, and after a rollback only the remaining transactions are charged.

## Canonical state and expiry

11. **Revalidate on canonical state changes**: When canonical state changes break an admission assumption such as fee-payer balance, sender code, or sequence or replay consumption, affected transactions must be rechecked or evicted, including admissions racing that change. Mining a predecessor alone does not drop a still-valid successor. If canonical state continuity is lost, state-dependent admissions must be revalidated or dropped rather than trusted across the gap.
12. **Expiry follows the canonical chain**: Use protocol time, not wall time. A sequenced transaction may execute at its signed end time, while a transaction without a sequence must execute before its signed end time. A conditional transaction may execute at its last permitted block height but not later. Evict transactions that have expired on the current chain, and check eligibility against the time and height of the block being built.

## Forwarding boundaries

13. **Private forwarding**: Before inclusion, do not announce or serve a privately submitted transaction to public peers, and forward it only to a trusted destination. Forward a conditional transaction only with all its conditions and any attached sender signature.
14. **Per-builder forwarding isolation**: Pending forwarding work to block builders is bounded per destination, so a slow or unreachable builder blocks neither pool admission nor forwarding to healthy builders.
