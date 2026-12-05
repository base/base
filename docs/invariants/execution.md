# Execution Invariants

Core security, fee conservation, and consensus invariants for the Base execution layer, covering block and state commitments, resource limits and ETH conservation, deposit semantics, and native Base transactions.

## Block, state, and schedule commitments

1. **Parent linkage.** Every child block names its parent by hash and has the next block number.
2. **Post-state commitment.** The header state root commits to the state resulting from block execution.
3. **Canonical payload hash.** An engine payload's declared block hash must equal the reconstructed block hash.
4. **Canonical transaction encoding.** Consensus accepts only canonical transaction wire encodings that re-encode identically.
5. **Header body and receipt commitments.** The header transaction root commits to the ordered body transactions, and the receipts root and logs bloom commit to the executed receipts.
6. **L2-to-L1 message root commitment.** Before the L2-to-L1 message root activates, any required withdrawals root equals the empty root. Once active, the withdrawals root commits to the post-execution storage root of the L2-to-L1 message passer.
7. **Deterministic subsecond schedule.** Once subsecond blocks are active for a block number, every non-genesis block must match its scheduled whole-second timestamp and millisecond offset, and timestamps never decrease.
8. **Canonical subsecond time deposit.** Under subsecond blocks, the second transaction of every non-genesis block must be the canonical block-time deposit from the system depositor to the block-time predeploy encoding the scheduled millisecond offset with zero mint and zero value.

## Resource limits, fee conservation, and ETH supply

9. **Block gas reservation.** Each gas-accounted transaction must fit its full gas reservation (including any payer-authentication gas) within the remaining block gas.
10. **Per-transaction gas cap.** Once active, no non-deposit transaction's total chargeable gas (including payer-authentication gas) may exceed the per-transaction gas cap.
11. **Data-availability footprint budget.** When DA accounting is active, the sum of the protocol-estimated DA charges for non-deposit transactions cannot exceed the block gas limit, while deposits consume none.
12. **Parent-derived base fee.** Every child block's base fee is deterministically derived from its parent header and active fee rules; when DA-aware pricing was active for the parent, it uses the greater of the parent's execution gas and DA footprint and enforces the parent's minimum fee.
13. **Only deposit mints increase ETH supply.** In consensus execution, only deposit mints may increase ETH supply.
14. **Upfront fee reservation.** In consensus execution, every non-deposit transaction prefunds its maximum execution, L1 data, and operator fees before any call runs.
15. **Exact fee routing and refund.** Settlement routes the priority fee to the block beneficiary and the base, L1 data, and billed operator fees strictly to their protocol vaults, refunding only unused prepayment to the payer.
16. **Gas-limit billing on non-deposits.** Once gas-limit billing is active, every non-deposit transaction in consensus execution pays for its full reserved gas budget with no refund, even on revert; deposits are exempt.

## Deposit transaction guarantees

17. **Fee-free deposit mint.** A deposit credits its mint to the sender before execution and pays no execution, priority, L1 data, or operator fee.
18. **Failed deposits preserve mint and nonce.** A failed deposit reverts all its effects except the mint and one sender nonce increment, and consumes its full gas limit.
19. **Domain-separated deposit sources.** Deposit source hashes use mutually disjoint domains for user, L1-attributes, protocol-upgrade, and block-time deposits.

## Native Base transaction security and atomicity

20. **Activation-gated, verified consensus execution.** A native Base transaction can change consensus state only after activation, on its specified chain, and with verified authorization.
21. **Disjoint signing domains.** Sender authorization, payer authorization, transaction identity, and nonce-free replay identity use mutually disjoint hash domains, with payer authorization committing to the resolved sender.
22. **Canonical, bound signatures.** Sender and payer signatures must be canonical and non-malleable, and each explicitly named sender or payer must match its recovered signer.
23. **Sponsorship covers fees only.** A gas sponsor pays transaction fees only; call value is always drawn from the authenticated sender, never from the sponsor in its capacity as payer.
24. **Millisecond validity windows.** After time-unit normalization, a native Base transaction requires the block time to be at or after any start bound and at or before any expiry for a sequenced transaction; a nonce-free transaction must expire strictly later.
25. **Exact channel nonces.** A sequenced native Base transaction must match its nonce channel's live value exactly without saturation, and inclusion advances only that channel by one even if calls revert.
26. **Bounded replay protection for nonce-free transactions.** A nonce-free transaction must have sequence zero, an expiry within the permitted future window, and no live record for its intent ID; inclusion records that ID until expiry, independently of fees, gas limit, nonces, or signatures.
27. **Narrow sender-bound code delegation.** A native Base transaction carries at most one code delegation on the protocol nonce channel for the authenticated sender alone, replacing only empty code or an existing delegation prefix and never ordinary contract bytecode.
28. **Atomic pre-call rejection.** In consensus execution, a block containing a native Base transaction that fails any pre-call check is invalid and commits no writes from that transaction.
29. **Phased call rollback.** In an included native Base transaction, the first reverting or halting phase rolls back only itself and skips later phases while earlier committed phases, delegation, nonce consumption, and applicable fees stand.
30. **Execution and builder parity.** Block building and block validation apply identical active execution rules.
