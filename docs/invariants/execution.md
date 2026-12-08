# Execution Invariants

Core security and soundness invariants for Base's L2 block validation, fee accounting, deposit execution, and transaction processing.

## Block, header, and receipt validity

1. **Canonical parent linkage.** Every non-genesis block must link to its immediate parent by hash and consecutive height; under monotonic timestamp rules, whole-second timestamps must never decrease and must strictly increase unless both blocks use subsecond scheduling.
2. **Deterministic state commitment.** A non-genesis block header's state root must equal the state root obtained from its parent by applying all prescribed block-level transitions and executing its ordered transactions.
3. **Canonical block identity.** A block is identified by the hash of its canonical header; a supplied block hash cannot override that identity.
4. **Canonical transaction encoding.** A transaction encoded non-canonically under its transaction type's active rules is invalid.
5. **Committed transaction, receipt, and log structures.** The block header must commit to the ordered transactions and to the ordered receipts in their consensus encoding for that block, and its logs bloom must equal the aggregate bloom of those receipts.
6. **Message-passer storage commitment.** Once active, the header withdrawals root commits to the post-execution storage root of the L2-to-L1 message passer.
7. **Subsecond block timestamps.** For each scheduled non-genesis block under subsecond scheduling, the header contains the whole-second part of its assigned time, and the protocol time update supplies the corresponding millisecond component before user transactions execute.

## Gas, data availability, and fee accounting

8. **Block gas ceiling.** Cumulative block gas used cannot exceed the block gas limit, and each transaction subject to reservation must fit its full chargeable gas reservation—including separately charged payer authentication—within the remaining block gas.
9. **Block data-availability footprint ceiling.** When data-availability footprint accounting is active, the sum of non-deposit transaction footprints cannot exceed the block gas limit; deposits consume no data-availability footprint.
10. **Accurate block resource accounting.** Header gas used must equal the cumulative gas accounted for in the block's receipts, and when data-availability footprint accounting is active, the header must record the sum of included transaction footprints.
11. **Deterministic base fee.** A child block's base fee is determined by the active fee rules and its validated parent header, including any minimum fee and the greater of execution gas and data footprint where applicable.
12. **Effective gas price and fee caps.** In consensus execution, a non-deposit transaction's effective gas price must be at least the block base fee, and for a fee-capped transaction its maximum fee per gas must be at least the base fee and at least its priority fee cap.
13. **Upfront fee reservation.** Before user calls execute, the fee payer must satisfy the applicable affordability checks, and funds prepaid for execution, L1 data, and any operator fee must remain unavailable to those calls.
14. **ETH supply conservation.** Across any transaction executed on Base, total ETH supply across L2 accounts changes only by deposit mints and protocol-permitted EVM self-destruct burns.
15. **Fee accounting conservation.** Net non-deposit fees debited from the payer must equal the fees credited to the designated fee recipients.
16. **Gas-limit billing.** When gas-limit billing is active, a non-deposit transaction is billed—and accounted in block and receipt gas—for its full chargeable gas reservation without unused-gas or execution refunds, whether execution succeeds, reverts, or halts.

## Deposits

17. **Mandatory deposit ordering.** Every derived non-genesis block begins with its L1 attributes deposit and includes exactly the prescribed deposit prefix in derived order before any sequenced transaction.
18. **Isolated deposit failures.** A failed deposit preserves its mint and sender nonce consumption while discarding all effects of the failed call; an ordinary call revert does not by itself consume the full gas limit.
19. **Domain-separated deposit identity.** A deposit's source identity must distinguish its originating event or protocol action from every other deposit source, including those of another kind.

## Transaction authorization and replay protection

20. **Ordinary transaction authorization and replay.** An ordinary signed transaction originates from its recovered sender at that account's exact current nonce, charges its top-level value and fees to that sender, and where its signature binds a chain ID, executes only on that chain.
21. **Message-call-only native transactions.** Every call in a native Base transaction targets an address and executes as a message call rather than transaction-level contract creation; a native transaction need not contain any call.
22. **Domain-separated native signatures.** Native transaction sender, payer, and nonce-free replay hashes are cryptographically domain-separated so signatures cannot cross roles, chains, or transaction types.
23. **Authenticated native sender and payer.** Native sender and payer authorizations must satisfy the canonical signature rules of their active authorization scheme and authorize the exact accounts charged or exercised.
24. **Native payer and sender accounting separation.** In a native transaction, execution, L1 data, and operator fees are charged to the authenticated fee payer (or the sender in self-pay mode) while top-level call value is debited from the authenticated sender; the two roles may resolve to the same account.
25. **Millisecond validity windows.** Native transaction validity bounds are evaluated against block time in milliseconds: a set lower bound is inclusive, a sequenced transaction's set upper bound is inclusive, and a nonce-free transaction requires a strictly future expiry within the permitted horizon.
26. **Sequenced native replay protection.** A sequenced native transaction is includable only at the exact current sequence of its selected channel and consumes the next sequence exactly once, including when its calls revert; an exhausted channel cannot be used.
27. **Expiry-bounded nonce-free replay protection.** An expiry-bounded nonce-free intent may be included only once before its deadline, even if re-signed or given different gas or fee parameters, and accepting another intent must never erase that protection.
28. **Narrow sender-bound native code delegation.** A native transaction's account-change delegation may set or clear only its sender's delegation, requires consuming the sender's protocol nonce, performs at most one such change per transaction, and never overwrites ordinary contract code.
29. **Consensus inclusion validity.** Failure of a consensus inclusion check invalidates the entire block so none of its effects become canonical; a local mempool rejection is not a consensus failure, and an included transaction's call-phase revert is an execution outcome rather than an invalid block.
30. **Per-phase native atomicity.** Native calls execute in ordered phases: on a deterministic call failure (including out-of-gas), only the failing phase rolls back while earlier successful phases, delegation updates, replay consumption, and applicable fees remain effective, and later phases do not run. Unavailable execution state is not a call failure and yields no valid transaction result.
