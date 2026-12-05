# Execution Invariants

Security, fee conservation, and consensus invariants for the Base execution layer, covering block and header validation, resource limits and fee settlement, deposits, native Base transactions, upgrade transitions, and payload building.

## Block, header, and schedule validity

1. **Parent linkage and post-state commitment.** Every child block names its parent by hash and advances the block number by one. The header state root commits to the state after executing the block.
2. **Canonical payload hash and transaction encoding.** An engine payload's declared block hash must match the reconstructed block, and each decoded transaction must re-encode byte-for-byte identically to its submitted wire bytes.
3. **Header body and receipt commitments.** The header transaction root commits to the ordered body transactions. Where receipt commitments are enforced, the receipts root and logs bloom must match the executed receipts.
4. **Exact header gas used.** Header gas used equals the final receipt's cumulative gas (or zero for an empty block) and never exceeds the block gas limit.
5. **Inert consensus fields and no blob transactions.** Headers carry a zero proof-of-work nonce and empty ommers, bodies contain no ommers and an empty withdrawals list once required, and the execution-requests hash is absent before activation and commits to empty requests afterward. No block may contain a blob-carrying transaction.
6. **L2-to-L1 message root commitment.** Before the L2-to-L1 message root activates, any required withdrawals root equals the empty root. Once active, the withdrawals root commits to the post-execution storage root of the L2-to-L1 message passer, and post-execution Engine validation verifies it against post-state.
7. **Monotonic block timestamps.** Once timestamp ordering is active, child timestamps never decrease. A child may share its parent's whole second only when subsecond blocks are active for both.
8. **Deterministic subsecond schedule.** Once subsecond blocks are active for a block number, every non-genesis block must match its scheduled whole-second timestamp and millisecond offset, starting at zero on activation and advancing by one protocol interval per block.
9. **Canonical subsecond time deposit.** Under subsecond blocks, the second transaction of every non-genesis block must be the canonical block-time deposit from the system depositor to the block-time predeploy, with zero mint, zero value, fixed system gas, clear system flag, block-bound source hash, and calldata encoding the scheduled millisecond offset.

## Resource limits, fee market, and ETH conservation

10. **Block gas reservation.** Before execution, every gas-accounted transaction must fit its full reserved gas within the remaining block gas. For native Base transactions, that reservation includes payer-authentication gas.
11. **Per-transaction gas cap.** Once active, no non-deposit transaction's total chargeable gas (including payer-authentication gas for native Base transactions) may exceed the per-transaction gas cap.
12. **Data-availability footprint budget.** Once DA footprint accounting is active, the compressed DA footprints of non-deposit transactions must fit within a separate block budget equal to the block gas limit, while deposits consume none.
13. **Blob header fields and DA commitment.** Before blob headers activate, both blob-gas header fields are absent. Afterward, excess blob gas stays zero, and blob gas used stays zero until DA footprint accounting starts, after which it equals the block's executed DA footprint.
14. **Parent-derived base fee.** Every child block's base fee is derived from its parent header and the active fee schedule, using the parent's encoded fee parameters once dynamic header parameters are active, pricing the greater of parent execution gas and DA footprint once DA-aware pricing is active, and respecting the parent's minimum base fee.
15. **Valid dynamic fee parameters in extra data.** Once dynamic fee parameters are encoded in headers, extra data must match the active layout with non-zero elasticity and denominator.
16. **Only deposit mints increase ETH supply.** With consensus balance checks and fee charging enabled, only a deposit mint may increase ETH supply.
17. **Fee caps.** A non-deposit transaction's priority fee cap never exceeds its total fee cap, and its total fee cap must cover the block base fee.
18. **Upfront fee reservation.** With fee charging enabled, every non-deposit transaction must carry its encoded wire bytes and prefund its execution, L1 data, and maximum applicable operator fees before any call runs.
19. **Exact fee routing and refund.** Settlement routes the priority fee to the block beneficiary and the base, L1 data, and billed operator fees strictly to their protocol vaults. Only unused prepayment is refunded to the payer.
20. **Per-block L1 fee pricing.** Every non-deposit transaction prices its L1 data fee from its own wire bytes and the parameters held in the L1 attributes predeploy for its block, computes applicable operator fees from billable gas, and never reuses another transaction's cached L1 cost.
21. **Gas-limit billing on non-deposits.** Once gas-limit billing is active with fee charging enabled, every non-deposit transaction is billed for and reports its full reserved gas budget with zero gas or operator-fee refund, even on revert. This billing rule does not apply to deposits or fee-free calls.

## Deposit transaction guarantees

22. **Fee-free deposit mint.** A deposit credits its mint to the sender before execution and pays no execution, priority, L1 data, or operator fee.
23. **Failed deposits preserve mint and nonce.** On a deposit transaction-level validation error or exceptional halt (including legacy system-flagged deposits once deposit gas accounting is active), all other state changes revert, the sender nonce increments once, the mint stays, and the full gas limit is consumed. Database errors and applicable block-gas overflows remain fatal.
24. **Pre-execution deposit receipt nonces.** Once deposit receipt nonces are enabled, each deposit receipt records the sender's pre-execution nonce; the receipts-root encoding includes it only after deposit receipt versioning activates.
25. **Domain-separated deposit sources.** Deposit source hashes are constructed in distinct domains for user, L1-attributes, protocol-upgrade, and block-time deposits.

## Native Base transaction authentication, replay, and execution

26. **Activation-gated, verified consensus execution.** Consensus accepts a native Base transaction only after activation, for the local chain ID, and with verified authorization. Unverified simulations discard all state writes.
27. **Disjoint signing domains.** Sender authorization, payer authorization, transaction identity, and nonce-free replay identity use mutually disjoint hash domains, with payer authorization committing to the resolved sender.
28. **Canonical, bound signatures and payer auth shape.** Signatures must be canonical and non-malleable, named senders and payers must match their recovered signers, open sponsorship charges the recovered payer signer, and self-paid transactions with no payer must carry empty payer authorization.
29. **Sponsorship scope.** A gas sponsor pays fees only and never covers call value, which always transfers from the authenticated sender.
30. **Millisecond validity windows.** Native Base transactions are valid only when the block's millisecond timestamp falls within their active normalized bounds. Lower bounds are inclusive; upper bounds are inclusive for sequenced transactions and exclusive for nonce-free transactions.
31. **Exact channel nonces.** A sequenced native Base transaction must match the exact live nonce of its protocol or keyed nonce channel and rejects a saturated sequence. Inclusion advances only that channel by one, even if calls revert.
32. **Bounded replay protection for nonce-free transactions.** A nonce-free transaction requires sequence zero, a strictly future expiry within the replay window, and an unseen unexpired replay ID committing to transaction intent independent of fees, gas limit, nonces, and signatures. Inclusion records that replay ID until expiry.
33. **Narrow sender-bound code delegation.** A native Base transaction carries at most one code delegation, requires the protocol nonce channel, and applies it only to the authenticated sender. Delegation may replace only empty code or an existing delegation prefix, never ordinary contract bytecode, and a zero target clears the code.
34. **Atomic pre-call rejection and fatal database errors.** A block containing a native Base transaction that fails any pre-call authorization, nonce, delegation, fee-cap, gas-floor, or prepayment check is invalid and commits none of its writes. State-database errors always abort execution fatally rather than producing a call revert or validity verdict.
35. **Gas-floor check and phased call atomicity.** The signed gas limit must cover both intrinsic gas and the calldata floor, and call phases run in order as the authenticated sender from the remaining shared gas pool. The first reverting or halting phase rolls back only itself and skips later phases while preserving earlier committed phases, delegation, nonce consumption, and fees; the receipt counts the committed prefix and reports success if and only if every phase committed.
36. **Capped refunds in metered native execution.** In metered native Base execution, refunds come only from committed phases and are capped against gas spent. Refunds never reduce sender gas below the calldata floor or offset payer-authentication gas.

## Upgrades, system hooks, and payload building

37. **Consistent execution rules and consensus checks.** Block execution and payload building apply the same active execution rules and never disable consensus fee, balance, or nonce checks.
38. **Ordered runtime upgrade overrides.** Runtime upgrade schedule updates reject snapshots from earlier L1 blocks and never activate upgrades reserved for genesis configuration.
39. **Ordered, balance-neutral pre-execution transitions.** Required system calls and protocol upgrade transitions execute in fixed order before the first transaction without altering account balances.
40. **Guarded system code installation.** Installing the native nonce-manager stub preserves existing bytecode. Linking the block-time implementation runs once, preserving an existing proxy link and failing the block if an unlinked proxy lacks code or the canonical administrator.
41. **Forced-transaction fidelity.** Forced attribute transactions execute first and in order. When transaction-pool inclusion is disabled, any invalid or refused forced transaction aborts the build rather than being skipped.
42. **Pool candidate safety.** The payload builder never takes deposits or blob transactions from the pool and enforces applicable gas, DA, size, and state-validity limits on pool candidates.
