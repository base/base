# Execution Invariants

Core security and soundness invariants for Base's L2 block validation, fee accounting, deposit execution, and transaction processing.

## Block, header, and receipt validity

1. **Canonical parent linkage.** Every non-genesis block must identify its immediate parent by hash and have a height exactly one greater than that parent's.
2. **Monotonic block time.** When monotonic timestamp rules apply, a child's whole-second timestamp must exceed its parent's unless both blocks use subsecond scheduling, in which case it may equal but never precede its parent's.
3. **Deterministic state commitment.** A non-genesis block header's state root must equal the state root obtained from its parent by applying all prescribed block-level transitions and executing its ordered transactions.
4. **Canonical block identity.** A block is identified by the hash of its canonical header. A supplied block hash cannot override that identity.
5. **Canonical transaction encoding.** The bytes accepted for an included transaction must equal the canonical encoding of the decoded transaction under its type's active rules.
6. **Committed transaction, receipt, and log structures.** The block header must commit to the ordered transactions and to the ordered receipts in their consensus encoding for that block, and its logs bloom must equal the aggregate bloom of those receipts.
7. **Message-passer storage commitment.** Once active, the header withdrawals root commits to the post-execution storage root of the L2-to-L1 message passer.
8. **Subsecond block timestamps.** For each scheduled non-genesis block under subsecond scheduling, the header contains the whole-second part of its assigned time, and the protocol time update supplies the corresponding millisecond component before user transactions execute.

## Gas, data availability, and fee accounting

9. **Block gas ceiling.** Cumulative block gas used cannot exceed the block gas limit, and each transaction subject to reservation must fit its full chargeable gas reservation, including separately charged payer authentication, within the remaining block gas.
10. **Block data-availability footprint ceiling.** When data-availability footprint accounting is active, the sum of non-deposit transaction footprints cannot exceed the block gas limit. Deposits consume no data-availability footprint.
11. **Accurate block resource accounting.** Header gas used must equal the cumulative gas accounted for in the block's receipts. When data-availability footprint accounting is active, the header must record the sum of included transaction footprints.
12. **Deterministic base fee.** A child block's base fee is determined by the active fee rules and its validated parent header, including any minimum fee and the greater of execution gas and data footprint where applicable.
13. **Effective gas price and fee caps.** In consensus execution, a non-deposit transaction's effective gas price must be at least the block base fee. For a fee-capped transaction, its maximum fee per gas must be at least the base fee and at least its priority fee cap.
14. **Upfront fee reservation.** Before user calls execute, the fee payer must satisfy the applicable affordability checks, and funds prepaid for execution, L1 data, and any operator fee must remain unavailable to those calls.
15. **ETH supply conservation.** Across any transaction executed on Base, total ETH supply across L2 accounts changes only by deposit mints and protocol-permitted EVM self-destruct burns.
16. **Fee accounting conservation.** Net non-deposit fees debited from the payer must equal the fees credited to the designated fee recipients.
17. **Gas-limit billing.** When gas-limit billing is active, a non-deposit transaction is billed and accounted in block and receipt gas for its full chargeable gas reservation without unused-gas or execution refunds, whether execution succeeds, reverts, or halts.

## Deposits

18. **Isolated deposit failures.** A failed deposit preserves its mint and sender nonce consumption while discarding all effects of the failed call. An ordinary call revert does not by itself consume the full gas limit.

## Transaction authorization and replay protection

19. **Ordinary transaction authorization and replay.** An ordinary signed transaction originates from its recovered sender at that account's exact current nonce, charges its top-level value and fees to that sender, and executes only on the chain bound by its signature when a chain ID is present.
20. **Message-call-only native transactions.** Every call in a native Base transaction targets an address and executes as a message call rather than transaction-level contract creation. A native transaction need not contain any call.
21. **Domain-separated native signatures.** Native transaction sender, payer, and nonce-free replay hashes are cryptographically domain-separated so signatures cannot cross roles, chains, or transaction types.
22. **Authenticated native sender and payer.** Native sender and payer authorizations must satisfy the canonical signature rules of their active authorization scheme and authorize the exact accounts charged or exercised.
23. **Native payer and sender accounting separation.** In a native transaction, execution, L1 data, and operator fees are charged to the authenticated fee payer, or to the sender in self-pay mode, while top-level call value is debited from the authenticated sender. The two roles may resolve to the same account.
24. **Millisecond validity windows.** Native transaction validity bounds are evaluated against block time in milliseconds. A set lower bound is inclusive, a sequenced transaction's set upper bound is inclusive, and a nonce-free transaction requires a strictly future expiry within the permitted horizon.
25. **Sequenced native replay protection.** A sequenced native transaction is includable only at the exact current sequence of its selected channel and advances that sequence exactly once, including when its calls revert. An exhausted channel cannot be used.
26. **Expiry-bounded nonce-free replay protection.** An expiry-bounded nonce-free intent may be included only once before its deadline, even if re-signed or given different gas or fee parameters, and accepting another intent must never erase that protection.
27. **Narrow sender-bound native code delegation.** A native transaction's account-change delegation may set or clear only its sender's delegation, requires consuming the sender's protocol nonce, performs at most one such change per transaction, and never overwrites ordinary contract code.
28. **Consensus inclusion validity.** Failure of a consensus inclusion check invalidates the entire block so none of its effects become canonical. A local mempool rejection is not a consensus failure, and an included transaction's call-phase revert is an execution outcome rather than an invalid block.
29. **Per-phase native atomicity.** Native calls execute in ordered phases. On a deterministic call failure, including out-of-gas, only the failing phase rolls back while earlier successful phases, delegation updates, replay consumption, and applicable fees remain effective, and later phases do not run. Unavailable execution state is not a call failure and yields no valid transaction result.
