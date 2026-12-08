# Execution Invariants

Core security and soundness invariants for Base's L2 block validation, fee accounting, deposit execution, and transaction processing.

## Block, header, and receipt validity

1. **Canonical parent linkage**: Every non-genesis block must point to its immediate parent by hash and have a height equal to its parent's height plus one.
2. **Monotonic block time**: When monotonic timestamp rules apply, a child's whole-second timestamp must be strictly greater than its parent's, unless both blocks use subsecond scheduling, in which case it may equal but never be less than its parent's.
3. **Deterministic state commitment**: A non-genesis block header's state root must equal the state root produced from its parent by running all required block-level transitions and executing its ordered transactions.
4. **Canonical block identity**: A block is identified by the hash of its canonical header. A caller-supplied block hash can never override that identity.
5. **Canonical transaction encoding**: The raw bytes of an included transaction must match the exact canonical encoding of the decoded transaction under its type's active rules.
6. **Committed transaction, receipt, and log structures**: The block header must commit to the ordered transactions and ordered receipts in their consensus encoding for that block, and its logs bloom must match the aggregate bloom of those receipts.
7. **Message-passer storage commitment**: Once active, the header withdrawals root must equal the post-execution storage root of the L2-to-L1 message passer.
8. **Subsecond block timestamps**: Under subsecond scheduling, each scheduled non-genesis block header holds the whole-second part of its assigned time, and the protocol time update sets the millisecond part before any user transactions run.

## Gas, data availability, and fee accounting

9. **Block gas ceiling**: Total block gas used cannot exceed the block gas limit, and each transaction subject to reservation must fit its full chargeable gas reservation, including separately charged payer authentication, within the remaining block gas.
10. **Block data-availability footprint ceiling**: When data-availability footprint accounting is active, the sum of non-deposit transaction footprints cannot exceed the block gas limit. Deposits consume zero footprint.
11. **Accurate block resource accounting**: Header gas used must equal the cumulative gas recorded in the block's receipts. When data-availability footprint accounting is active, the header must record the sum of included transaction footprints.
12. **Deterministic base fee**: A child block's base fee is fixed by the active fee rules and its validated parent header, including any minimum fee and taking the greater of execution gas and data footprint where active.
13. **Effective gas price and fee caps**: In consensus execution, a non-deposit transaction's effective gas price must be at least the block base fee. For a fee-capped transaction, its max fee per gas must be at least the base fee and at least its priority fee cap, and its effective price is the lesser of its max fee and the base fee plus priority cap.
14. **Upfront fee reservation**: Before a non-deposit transaction executes user code, its payer must be able to cover the required fees, and the payer cannot spend prepaid fees during execution. Deposits pay no L2 transaction fees.
15. **ETH supply conservation**: Across any transaction executed on Base, total ETH supply across L2 accounts changes only through deposit mints and protocol-allowed EVM self-destruct burns.
16. **Fee accounting conservation**: Net non-deposit fees taken from the payer must equal the fees credited to the designated fee recipients.
17. **Gas-limit billing**: When gas-limit billing is active, a non-deposit transaction is billed and counted in block and receipt gas for its full chargeable gas reservation with no unused-gas or execution refunds, whether execution succeeds, reverts, or halts.

## Deposits

18. **Deposit failure isolation**: If an included deposit fails, its call or contract creation leaves no effects. The failure does not undo the deposit mint or the sender nonce update, and a normal revert does not by itself use the full gas limit.

## Transaction authorization and replay protection

19. **Ordinary transaction authorization and replay**: An ordinary signed transaction must use its recovered sender's current nonce. Inclusion consumes that nonce and charges fees to the sender even if execution reverts, while any top-level value transfer comes from the sender and is undone if execution fails. If the signature binds a chain ID, it must match the executing chain.
20. **Message-call-only native transactions**: Every call in a native Base transaction targets an address and runs as a message call rather than top-level contract creation. A native transaction may contain zero calls.
21. **Native signature domains and chain binding**: Sender signatures, payer signatures, and nonce-free replay identifiers use separate domains specific to native transactions. Both signatures bind the chain ID, and a block can include the transaction only if that ID matches the executing chain.
22. **Authenticated native sender and payer**: Native sender and payer signatures must follow the canonical signature rules of their active scheme and authorize the exact accounts charged or used.
23. **Native payer and sender accounting separation**: In a native transaction, execution, L1 data, and operator fees come from the authenticated fee payer (or the sender in self-pay mode), while top-level call value comes from the authenticated sender. Both roles may resolve to the same account.
24. **Millisecond validity windows**: Native transaction validity bounds are checked against block time in milliseconds. A set lower bound is inclusive, a sequenced transaction's set upper bound is inclusive, and a nonce-free transaction needs a strictly future expiry within the allowed horizon.
25. **Sequenced native replay protection**: A sequenced native transaction must use the next unused sequence on the sender's chosen channel. Inclusion consumes that sequence before calls run, even if a call later fails, and an exhausted channel cannot accept another transaction.
26. **Nonce-free replay protection**: Before its expiry, the same nonce-free intent can be included at most once on a chain, even if it is signed again or its gas limit or fee caps change. Accepting another intent must not shorten that protection.
27. **Narrow sender-bound native code delegation**: A native transaction's account-change delegation may set or clear only its sender's delegation, requires consuming the sender's protocol nonce, makes at most one change per transaction, and never overwrites normal contract code.
28. **Consensus inclusion validity**: A block that fails a consensus inclusion check is invalid as a whole so none of its effects become canonical. Local pool policy cannot invalidate a block, and an included transaction may report a call failure without invalidating the block.
29. **Native call phases and receipts**: Native calls run in ordered phases. If a listed call fails or there is not enough gas to start it, the whole phase rolls back and later phases do not run, while earlier phases, delegation changes, replay protection, and fees remain in effect. The receipt records how many leading phases committed, reports success only when every phase committed, and keeps logs from committed phases even if a later phase fails. If required execution state is unavailable, there is no valid transaction result.
