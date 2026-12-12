# Transaction Pool Invariants

These rules cover which transactions the Base pool admits, how it accounts for and selects them, and how it enforces submission restrictions and isolation when distributing them downstream.

## Admission authority

1. **Verified sender and fee payer**: Use the verified sender and authorized fee payer for admission and accounting. Rely on another service's verification only if untrusted callers cannot impersonate that service. The receiving pool still enforces the protocol rules, state checks, and limits that apply to the submission.
2. **Sender authorization for off-chain conditions**: When signature verification is enabled, verify each supplied signature locally or rely on a trusted service that verified it. The sender's signature must bind the chain, the signed transaction, and every field of every submitted condition. When signatures are required, reject unsigned conditions.
3. **Protocol and admission limits**: Admit only supported user transactions, never deposits or blob transactions. Enforce the active chain, format, delegation, replay, and signed validity-window rules regardless of conditions or nonce channel. A future sequence may wait, but a consumed replay slot cannot be reused. Apply gas limits to all gas reserved against the block, enforce any active data-availability limit, and apply the fee limits for the submission source.
4. **Fee-payer solvency**: At admission, the authorized payer must cover the maximum charge for gas, including separately metered payer authentication, plus any rollup data and operator fees checked at admission-time prices. Where pending transactions draw cumulatively on a sender's balance, include those checked fees for predecessors as well.

## Replay safety and selection

5. **One transaction per replay slot**: At most one pooled transaction may occupy a sender's sequence in a nonce channel or a given nonce-free replay ID. Changing or removing off-chain conditions creates no extra slot. Resubmitting the same signed transaction does not duplicate occupancy or charges. A different transaction may replace the incumbent only if it meets the required replacement fee bump. Replacements involving a native Base transaction must meet the configured bump on both the max fee and priority fee even when both carry off-chain conditions, whereas replacing one non-Base conditional transaction with another requires only a strictly higher max fee.
6. **Sequence order within a nonce channel**: Offer a sender's sequenced transactions in order within each channel. A missing or deferred predecessor blocks its successors but creates no sequence dependency in another channel. Consuming the predecessor clears only that sequence dependency. Nonce-free transactions have no sequence predecessors. Executable lane state must stay consistent with the transactions retained in the pool across replacements, failed replacements, and evictions.
7. **Realizable bid priority**: When ranking by bid, compare eligible bids without arithmetic overflow or order inversion. A fee cap below the target base fee gives the transaction no executable bid. Give no bid credit for a producer transfer the sender cannot fund in full. A separate fee payer cannot back that transfer, and the same sender funds cannot back multiple transfers counted together. Do not value a successor's bid as independently available while it still needs a predecessor.

## Capacity and fee exposure

8. **Bounded pool capacity**: Charge each retained transaction and its attached data against the applicable capacity limits. An account's capacity must not grow with the number of nonce channels it opens. Conditional transactions under capacity pressure must not displace unrelated ordinary transactions. After insertion, removal, or rollback, capacity charges must match what the pool retains.
9. **Bounded off-chain conditions**: Bound the work needed to evaluate any one conditional submission, including one received from a trusted service. A public conditional submission must specify a finite last eligible block. Once a canonical head exists, that height must fall within the admission window starting at the next buildable block.
10. **Fee-payer limits**: Count each transaction subject to a payer limit once against its authorized payer. A fresh admission or a replacement that changes payer must fit the new payer's count limit and, where an aggregate fee budget applies, reserve its maximum fees from the remaining balance. A same-payer fee bump reuses the existing count slot and must still be individually covered by the payer. Removal, replacement, and rollback must leave counts and reservations consistent with the transactions retained.

## Canonical state and expiry

11. **Canonical state governs eligibility**: Recheck or evict a transaction when a canonical change invalidates a balance, fee, sender-code, sequence, or replay assumption on which its admission depends. A validation racing that change must not overwrite newer accounting or leave a consumed replay slot eligible. Mining a predecessor alone does not invalidate a still-valid successor. After a gap in canonical state updates, revalidate or drop affected transactions before relying on their earlier validation.
12. **Protocol expiry follows the chain**: Use protocol block time and height, not the node's clock, to determine expiry. A sequenced transaction with a signed end time remains within its time window at that instant. A nonce-free transaction must execute before its end time. Check eligibility against the block being built. Evict time-expired transactions as canonical time advances, and evict a conditional transaction once its last eligible block has committed.

## Propagation and downstream isolation

13. **Propagation preserves submission restrictions**: Do not announce a private submission or serve it to a public peer, even by hash, and expose or propagate it only to trusted destinations that preserve its privacy. Propagate or serve a conditional submission only with all its conditions and any attached sender signature, to destinations that preserve them.
14. **Downstream consumer isolation**: Bound queued or in-flight outbound work separately for each downstream consumer. A slow or unreachable consumer must not block pool admission or delivery to healthy consumers.
