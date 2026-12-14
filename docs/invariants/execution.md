# Execution Invariants

These rules define which L2 blocks Base accepts, how it accounts for gas and ETH, and how it executes deposits, ordinary signed transactions, and native Base transactions.

## Block validity

1. **Parent linkage**: Every non-genesis block names its immediate parent by hash and has a height exactly one greater than its parent's.
2. **Scheduled block time**: Protocol time strictly increases from parent to child. Whole-second header timestamps may be equal only when both blocks use subsecond scheduling. In every non-genesis subsecond block, the height fixes both the header timestamp and the millisecond component applied before any user deposit or sequenced transaction runs.
3. **State commitment**: A non-genesis block's state root must match the state obtained from its parent by applying all required block transitions and executing the transactions in block order.
4. **Block identity**: A block's hash is the hash of its canonical header. A caller-supplied hash cannot override it.
5. **Transaction encoding**: Each included transaction must use a type active for that block. Its raw bytes must exactly match the canonical encoding of the decoded transaction.
6. **Transaction and receipt commitments**: The header must commit to the transactions in block order and to their corresponding receipts in the consensus encoding for that block. Its logs bloom must match the aggregate bloom of those receipts.
7. **Message-passer storage commitment**: When the message-passer commitment is active, the header's withdrawals root must equal the storage root of the L2-to-L1 message passer in the state committed by that block.
8. **Consensus inclusion validity**: A consensus violation invalidates the submitted block as a whole. An included transaction can report an execution failure without invalidating the block. Local pool policy cannot invalidate a block, and missing local state is not evidence that a block is invalid or that a call failed.
9. **Execution parity**: Given the same chain history, block, and active rules, all consensus execution paths must agree on block validity and, for a valid block, on the resulting state and receipts. A path that cannot execute the active rules must not substitute a different result.

## Gas, data availability, and fees

10. **Gas limits**: Block gas used must not exceed the block gas limit. Each transaction subject to reservation must fit its gas limit and any separately charged payer-authentication gas within the remaining block gas. An included non-deposit transaction must cover its intrinsic gas from its gas limit, and its full reservation must fit any active per-transaction cap. Deposits are exempt from that cap.
11. **Data-availability footprint**: When footprint accounting is active, the sum of transaction footprints must not exceed the block gas limit. This budget is separate from execution gas, and deposits consume no footprint.
12. **Block resource totals**: Header gas used must equal the final receipt's cumulative gas used, or zero if there are no receipts. When footprint accounting is active, the header must record the total footprint of the included transactions.
13. **Base fee**: The child's base fee must be the fee prescribed for that block by the active fee rules and the validated parent header. Neither the producer nor the child's transactions can set it.
14. **Execution gas price**: An included non-deposit transaction pays the effective gas price prescribed for its type, at least the block base fee. The effective price must not exceed the signed price cap. Where a priority fee cap applies, it must not exceed the price cap, and the tip per gas must not exceed the priority fee cap.
15. **Upfront fee reservation**: Before an included non-deposit transaction executes user code, the payer must be able to cover its full gas reservation at the signed price cap. The required prepayments for execution, L1 data, and applicable operator fees must be unavailable for spending during execution. Deposits pay no transaction fees on L2.
16. **ETH supply conservation**: Starting from the genesis allocation, executing any block or transaction changes the sum of ETH balances across L2 accounts only through deposit mints and burns permitted by the EVM's self-destruct rules.
17. **Fee settlement**: For each included non-deposit transaction, each designated recipient must receive its prescribed share of the execution, L1 data, and applicable operator fees. Those credits must sum to the payer's fee debit after refunds.
18. **Gas-limit billing**: When gas-limit billing is active, an included non-deposit transaction pays for its full gas reservation and contributes that amount to receipt and block gas. Neither unused gas nor execution refunds reduce it, whether execution succeeds, reverts, or halts.

## Deposits

19. **Protocol-only deposit origin**: Deposits enter a block only through consensus payload attributes prescribed by the protocol. User transaction submission, P2P transaction gossip, and the transaction pool cannot supply deposits.
20. **Deposit failure isolation**: A transaction-level failure while processing an included deposit settles as a failed deposit rather than invalidating the block. Its call or contract creation leaves no state changes or logs, but the sender retains the deposit mint and the nonce update.

## Ordinary signed transactions

21. **Sender authorization and replay**: An ordinary signed transaction must use its recovered sender's current nonce and, if chain-bound, the executing chain's ID. The sender funds its fees and top-level value. Inclusion consumes the nonce and charges fees even if the top-level call or contract creation fails. On failure, that execution's state changes and value transfer roll back.

## Native Base transactions

22. **Authorization domains**: Sender signatures, payer signatures, and nonce-free replay identifiers use distinct domains. Each required signature binds the transaction body and its chain ID. That ID must match the executing chain.
23. **Sender and payer authentication**: A native transaction must authenticate its sender under the canonical signature rules. Self-pay mode forbids a payer signature. Sponsored mode requires a canonical payer signature bound to the resolved sender, even if both accounts are the same. The signer must match the named payer or, in open sponsorship, is the payer to charge.
24. **Call authority and payment**: Every top-level call uses the authenticated sender as caller and transaction origin and takes its value from that sender. The authenticated payer funds execution, L1 data, and applicable operator fees. Sponsorship grants no authority to act as the payer.
25. **Validity windows**: Inclusion uses consensus block time, with signed time bounds normalized to milliseconds. A set lower bound is inclusive. A sequenced transaction remains eligible at its upper bound. A nonce-free transaction requires an expiry strictly after block time and no farther away than the permitted horizon.
26. **Sequenced replay protection**: A sequenced transaction must use the next unused sequence on the sender's chosen channel. Inclusion consumes that sequence before calls run, even if a call later fails. An exhausted channel cannot accept another transaction.
27. **Nonce-free replay protection**: Along one chain history, a nonce-free intent may be included at most once before expiry. Its identity binds the chain, resolved sender, signed time bounds, account changes, calls, metadata, and payer selection. Changing signatures, gas limit, or fee caps alone does not create a new intent. Accepting another intent must not shorten existing replay protection.
28. **Sender-bound code delegation**: A delegation change may set or clear only the authenticated sender's delegation. It must consume that sender's protocol nonce and must not overwrite ordinary contract code.
29. **Call phases and receipts**: Phases and their listed calls execute in signed order. If a listed call fails or lacks gas to start, its whole phase rolls back and later phases do not run. Earlier committed phases, delegation changes, replay protection, and fee settlement survive. The receipt reports success exactly when every phase commits. It records the committed phase count and preserves the logs of those phases in order, with none from discarded phases.
