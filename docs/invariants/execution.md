# Execution Invariants

Core security and soundness invariants for Base's L2 block validation, fee accounting, deposit execution, and transaction processing.

## Block, header, and receipt validity

1. **Canonical parent linkage.** Every non-genesis block must point to its immediate parent by hash and have a height equal to its parent's height plus one.
2. **Monotonic block time.** When monotonic timestamp rules apply, a child's whole-second timestamp must be strictly greater than its parent's, unless both blocks use subsecond scheduling, in which case it may equal but never be less than its parent's.
3. **Deterministic state commitment.** A non-genesis block header's state root must equal the state root produced from its parent by running all required block-level transitions and executing its ordered transactions.
4. **Canonical block identity.** A block is identified by the hash of its canonical header. A caller-supplied block hash can never override that identity.
5. **Canonical transaction encoding.** The raw bytes of an included transaction must match the exact canonical encoding of the decoded transaction under its type's active rules.
6. **Committed transaction, receipt, and log structures.** The block header must commit to the ordered transactions and ordered receipts in their consensus encoding for that block, and its logs bloom must match the aggregate bloom of those receipts.
7. **Message-passer storage commitment.** Once active, the header withdrawals root must equal the post-execution storage root of the L2-to-L1 message passer.
8. **Subsecond block timestamps.** Under subsecond scheduling, each scheduled non-genesis block header holds the whole-second part of its assigned time, and the protocol time update sets the millisecond part before any user transactions run.

## Gas, data availability, and fee accounting

9. **Block gas ceiling.** Total block gas used cannot exceed the block gas limit, and each transaction subject to reservation must fit its full chargeable gas reservation, including separately charged payer authentication, within the remaining block gas.
10. **Block data-availability footprint ceiling.** When data-availability footprint accounting is active, the sum of non-deposit transaction footprints cannot exceed the block gas limit. Deposits consume zero footprint.
11. **Accurate block resource accounting.** Header gas used must equal the cumulative gas recorded in the block's receipts. When data-availability footprint accounting is active, the header must record the sum of included transaction footprints.
12. **Deterministic base fee.** A child block's base fee is fixed by the active fee rules and its validated parent header, including any minimum fee and taking the greater of execution gas and data footprint where active.
13. **Effective gas price and fee caps.** In consensus execution, a non-deposit transaction's effective gas price must be at least the block base fee. For a fee-capped transaction, its max fee per gas must be at least the base fee and at least its priority fee cap.
14. **Upfront fee reservation.** Before user calls run, the fee payer must pass affordability checks, and funds prepaid for execution, L1 data, and any operator fee must stay locked out of those calls.
15. **ETH supply conservation.** Across any transaction executed on Base, total ETH supply across L2 accounts changes only through deposit mints and protocol-allowed EVM self-destruct burns.
16. **Fee accounting conservation.** Net non-deposit fees taken from the payer must equal the fees credited to the designated fee recipients.
17. **Gas-limit billing.** When gas-limit billing is active, a non-deposit transaction is billed and counted in block and receipt gas for its full chargeable gas reservation with no unused-gas or execution refunds, whether execution succeeds, reverts, or halts.

## Deposits

18. **Isolated deposit failures.** A failed deposit still keeps its ETH mint and sender nonce increment while rolling back all effects of the failed call. A normal call revert does not by itself burn the entire gas limit.

## Transaction authorization and replay protection

19. **Ordinary transaction authorization and replay.** An ordinary signed transaction runs from its recovered sender at that account's exact current nonce, charges top-level value and fees to that sender, and runs only on the chain ID bound by its signature when one is present.
20. **Message-call-only native transactions.** Every call in a native Base transaction targets an address and runs as a message call rather than top-level contract creation. A native transaction may contain zero calls.
21. **Domain-separated native signatures.** Native transaction sender, payer, and nonce-free replay hashes use distinct cryptographic domains so signatures cannot cross roles, chains, or transaction types.
22. **Authenticated native sender and payer.** Native sender and payer signatures must follow the canonical signature rules of their active scheme and authorize the exact accounts charged or used.
23. **Native payer and sender accounting separation.** In a native transaction, execution, L1 data, and operator fees come from the authenticated fee payer (or the sender in self-pay mode), while top-level call value comes from the authenticated sender. Both roles may resolve to the same account.
24. **Millisecond validity windows.** Native transaction validity bounds are checked against block time in milliseconds. A set lower bound is inclusive, a sequenced transaction's set upper bound is inclusive, and a nonce-free transaction needs a strictly future expiry within the allowed horizon.
25. **Sequenced native replay protection.** A sequenced native transaction can be included only at the exact current sequence of its chosen channel and increments that sequence exactly once, even if its calls revert. An exhausted channel cannot be used.
26. **Expiry-bounded nonce-free replay protection.** An expiry-bounded nonce-free intent can execute at most once before its deadline, even if re-signed or given different gas or fee settings, and accepting another intent must never erase that replay record.
27. **Narrow sender-bound native code delegation.** A native transaction's account-change delegation may set or clear only its sender's delegation, requires consuming the sender's protocol nonce, makes at most one change per transaction, and never overwrites normal contract code.
28. **Consensus inclusion validity.** Failing any consensus inclusion check invalidates the entire block so none of its effects become canonical. Local mempool rejections are not consensus failures, and a call-phase revert on an included transaction is a normal execution outcome rather than an invalid block.
29. **Per-phase native atomicity.** Native calls run in ordered phases. On a deterministic call failure, including out-of-gas, only the failing phase rolls back while earlier successful phases, delegation updates, replay consumption, and fees stay committed, and later phases do not run. Unavailable execution state is not a call failure and produces no valid transaction result.
