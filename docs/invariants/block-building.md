# Block-Building Invariants

These rules cover how Base builds a payload from its parent and attributes, selects pool transactions, and delivers the sealed result.

## Payload fidelity

1. **Parent-bound replay**: Start from the state of the exact parent block and derive the child block environment from that parent, the payload attributes, and the active chain rules. Replaying those inputs and the sealed transaction list in order must reproduce the same header and consensus commitments.
2. **Required inputs precede pool selection**: Apply the opening system transitions and include protocol-required transactions in their prescribed order before selecting from the pool. Reject payload attributes containing a noncanonical transaction encoding. In pool-free replay, execute exactly the supplied transaction list in order or fail the build.
3. **Canonical deposit provenance**: Only deposits prescribed by the rollup rules may enter a canonical block. Neither user batch data nor pool selection can introduce a deposit.
4. **Blob transactions on L2**: Reject payload attributes containing a blob transaction. Never select a blob transaction from the pool.
5. **Delivery matches the request**: Return only a sealed payload built for the requested parent and payload attributes. Once an attempt is cancelled, it must not publish a new payload or announce one as ready. Cancellation does not invalidate a result already published for the same request.

## Pool inclusion

6. **Pool inclusion requires valid execution**: Include a pool transaction only after executing it under the active rules at its position in the block. A valid transaction may revert. Skip an invalid or locally ineligible candidate without failing the build on its account.
7. **Only included transactions affect the block**: A skipped transaction contributes no state changes, receipts, gas or data usage, fee revenue, or local resource usage to the block. This holds even if the builder executed the transaction before deciding to leave it out.
8. **Pool transactions must fit the remaining budgets**: Count all prior included usage covered by each block limit. Reserve the candidate's declared gas plus any extra gas required by the protocol. Skip a candidate that would exceed a protocol limit or an enforced local limit on gas, size, data availability, or resource usage. Lack of room in this block does not permanently disqualify the candidate.
9. **Funded producer bids**: A promised producer tip must not improve a candidate's inclusion priority when the current block state shows that the fee payer cannot cover the required prepayment or the sender cannot fund the tip. When the sender pays the fees, the same balance must cover both. Count the tip as revenue only if the transfer commits.
10. **Conditions hold at inclusion**: Include a transaction through a conditional submission only if every attached condition holds for the target block and the state immediately before execution. An unsupported or expired condition, or a failed read needed to check it, prevents inclusion through that submission. A temporary mismatch or read failure does not permanently disqualify it.
11. **Condition checks have a bounded cost**: Enforce one per-build budget for all work on conditional candidates: selecting, checking, rechecking, setting aside and re-offering them. Once it is exhausted, defer candidates that still need a check without treating their conditions as false, at a cost that does not grow with how many are waiting. Continue considering other eligible transactions.
12. **Bounded sealing and auxiliary build work**: Stop selecting new pool transactions promptly when the build deadline or cancellation fires, and bound any auxiliary condition-tracking or bookkeeping wait during a build so local builder work cannot stall payload sealing.

## Local metering

13. **Metering affects selection, not consensus**: Charge a candidate only for usage attributable to that transaction, never for another transaction's usage or an undivided total across transactions. A missing estimate or a failed metering calculation alone must not exclude the candidate or stop the build. For a fixed parent, block environment, and ordered transaction list, local metering must not change execution results, protocol gas, fees, or block validity.
