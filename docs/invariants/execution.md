# Execution Invariants

Core security and soundness invariants for Base's L2 block validation, fee accounting, deposit execution, and transaction processing.

## Block, header, and receipt validity

1. **Canonical parent linkage.** Every non-genesis block must link to its immediate parent by hash, consecutive height, and strictly increasing timestamp, except that consecutive subsecond blocks may share the same whole-second timestamp.
2. **Deterministic state commitment.** A block's header state root must equal the post-execution state root after applying all block transactions in order.
3. **Canonical block identity.** A block is identified by the hash of its canonical header; a supplied block hash cannot override that identity.
4. **Canonical transaction encoding.** A transaction encoded non-canonically under its transaction type's active rules is invalid.
5. **Committed transaction, receipt, and log roots.** The block header must contain the root of the ordered transactions, the root of their execution receipts, and the logs bloom computed from those receipts.
6. **Message-passer storage commitment.** Once active, the header withdrawals root commits to the post-execution storage root of the L2-to-L1 message passer.
7. **Subsecond block timestamps.** Under subsecond scheduling, the header timestamp and the timestamp exposed to execution must agree with the instant assigned to that non-genesis block number.

## Gas, data availability, and fee accounting

8. **Block gas ceiling.** Cumulative transaction gas used in a block cannot exceed the block gas limit, and each transaction's declared gas limit must fit within the remaining block gas.
9. **Block data-availability ceiling.** When block-level data-availability limits are active, cumulative transaction data-availability footprint in a block cannot exceed the configured maximum, and every transaction must fit within the remaining capacity.
10. **Per-transaction data-availability ceiling.** When per-transaction data-availability limits are active, no non-deposit transaction may exceed the configured per-transaction maximum.
11. **Accurate block resource accounting.** The execution gas and any data-availability footprint reported by a block header must equal the amounts computed from its included transactions under the active accounting rules.
12. **Deterministic base fee.** A child block's base fee is determined by the active fee rules and its validated parent header, including any minimum fee and the greater of execution gas and data footprint where applicable.
13. **Effective gas price and fee caps.** In consensus execution, a non-deposit transaction's maximum fee per gas must be at least the block base fee, its priority fee cap cannot exceed its maximum fee per gas, and its effective gas price cannot fall below the base fee.
14. **Upfront fee reservation.** Before calls execute, the fee payer must be able to cover the required execution and L1 data fees, and the funds reserved for those fees must remain unavailable to the calls.
15. **ETH supply conservation.** Total ETH supply across accounts, fee vaults, and execution outputs changes only by deposit mints and protocol-permitted EVM self-destruct burns; non-deposit fees are split strictly among the designated fee recipients without creating or destroying ETH.
16. **Gas-limit billing.** When gas-limit billing is active, a non-deposit transaction is billed at its effective gas price for its full chargeable gas reservation, whether its calls succeed or revert.

## Deposits

17. **Mandatory deposit ordering.** Every block begins with its L1 attributes deposit, followed by any remaining deposits in exact derived order; no deposit may appear after a non-deposit transaction.
18. **Isolated deposit failures.** A failed deposit preserves its mint and sender nonce consumption while discarding all effects of the failed call; an ordinary call revert does not by itself consume the full gas limit.
19. **Domain-separated deposit identity.** A deposit's source identity must distinguish its originating event or protocol action from every other deposit source, including those of another kind.

## Transaction authorization and replay protection

20. **Ordinary transaction authorization and replay.** An ordinary signed transaction may spend only from its authenticated sender, at that account's exact current nonce, and on the chain authorized by its signing format.
21. **Strict native call validation.** A native Base transaction must have at least one call, reject calls targeting an invalid address, and reject any call targeting a transaction-level contract creation.
22. **Domain-separated native signatures.** Native transaction sender, payer, and nonce-free replay hashes are cryptographically domain-separated so signatures cannot cross roles, chains, or transaction types.
23. **Authenticated native sender and payer.** Native sender and payer authorizations must satisfy the canonical signature rules of their active authorization scheme and authorize the exact accounts charged or exercised.
24. **Payer-sender isolation.** A native transaction cannot name the sender as an explicit separate fee payer, and when an explicit payer is present, execution and L1 data fees are charged strictly to the payer while call value is debited strictly from the sender.
25. **Millisecond validity windows.** A native Base transaction is valid only within its signed validity window, evaluated against the block's millisecond timestamp, including exact inclusive or exclusive boundary rules.
26. **Sequenced native replay protection.** A sequenced native transaction is includable only at the exact current sequence of its selected channel and consumes the next sequence exactly once, including when its calls revert; an exhausted channel cannot be used.
27. **Expiry-bounded nonce-free replay protection.** An expiry-bounded nonce-free intent may be included only once before its deadline, even if re-signed or given different gas or fee parameters, and accepting another intent must never erase that protection.
28. **Narrow sender-bound code delegation.** A native transaction may set or clear at most one delegation, for its authenticated sender on the protocol nonce channel, and may replace only code designated as replaceable by the delegation rules.
29. **Invalid native transaction invalidates the block.** In consensus execution, a block is invalid if it includes a native transaction that fails a protocol admission rule, and no effects of that invalid block become canonical.
30. **Per-phase native atomicity.** In a native Base transaction, a reverting call rolls back only the call phase while preserving fee charges, replay consumption, and delegation updates; an out-of-gas or invalid-state failure inside the call phase still commits fees and replay consumption.
