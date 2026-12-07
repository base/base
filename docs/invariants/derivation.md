# Derivation Invariants

Core security and soundness invariants for Base's L1-to-L2 derivation pipeline, batch authentication, channel assembly, and deposit derivation.

## L1 traversal and batch source authentication

1. **Canonical L1 chain progression.** Derivation advances through L1 blocks only in strict parent-hash and consecutive-height order; any L1 reorg or parent mismatch resets derivation rather than bridging non-canonical blocks.
2. **Authorized batcher transactions.** Batch data is eligible only from a supported transaction to the configured batch inbox whose authenticated sender is the batcher address in effect after applying the valid system-configuration updates in that L1 block; transactions with an unrecoverable sender are rejected.
3. **Canonical system configuration updates.** System configuration changes derive strictly from valid update logs emitted by the configured L1 system-config contract in successful receipts, in log order, rejecting unknown versions or malformed parameters.
4. **Deterministic version-matched blob decoding.** Blob data is decoded strictly by versioned encoding rules; malformed framing or out-of-range field elements cause that blob to be rejected rather than partially interpreted.
5. **Strict blob order and failure handling.** Each eligible blob reference must resolve in order to its authenticated blob; derivation cannot advance past missing or unauthenticated blob data as though that reference carried no batch.

## Channel assembly and resource bounds

6. **Complete, ordered frame assembly.** Only a complete, unambiguous frame sequence for one channel may contribute batch data; duplicate, mismatched, or malformed frames are rejected, and under strict ordering a channel cannot be completed by resuming a superseded sequence.
7. **Bounded channel lifetime.** Frames for a channel are accepted only within the active channel timeout window from the channel's opening L1 block; expired or invalid channels are dropped and never contribute batches.
8. **Deterministic channel-bank eviction.** Channel data discarded by the active protocol size and ordering rules cannot later contribute to a derived block.
9. **Bounded decompression.** Compressed batch payloads are decompressed only up to the active protocol output-size ceiling; output past the ceiling is truncated rather than allocated, and unrecognized or inactive compression formats are rejected.

## Batch validity and sequencing rules

10. **Exact next-block timestamp.** A batch may supply the next safe L2 block only if its timestamp equals the exact next scheduled block timestamp after the current safe head; past batches are dropped, and future batches are dropped under strict derivation ordering or otherwise wait until their turn.
11. **Parent-hash binding.** A batch can extend the safe chain only when its declared parent commitment matches the canonical L2 block immediately preceding the batch's first block.
12. **Span-batch overlap consistency.** A batch that overlaps already-derived blocks may extend the safe chain only if its overlapping sequencer transactions and L1 origins agree with those blocks.
13. **Monotonic, parent-linked L1 origins.** A derived block retains its parent's exact L1 origin or adopts that origin's canonical direct child; subsecond blocks within the same whole second must retain their parent's L1 origin.
14. **Non-decreasing L1 origin timestamp.** A derived L2 block's timestamp can never precede its L1 origin's timestamp.
15. **Sequencer drift enforcement.** Beyond the active maximum sequencer drift, a block contains no sequencer transactions, and an empty block cannot retain an overdue origin when the next canonical L1 origin can already be adopted under the timing rules.
16. **Sequencing window enforcement.** Every batch must be included on L1 within the active sequencing window of its epoch; batches arriving past the window are dropped.
17. **Deterministic competing-batch selection.** When competing batches can supply the same next block, their protocol-defined L1 inclusion order determines which one contributes; local arrival order cannot choose the safe chain.
18. **Sequencer-free liveness fallback.** Once the sequencing window and available canonical L1 data determine that no valid batch supplies the next block, derivation must advance with sequencer-empty blocks as needed to cover each epoch.
19. **Batch transaction admissibility.** A batch is ineligible if its batch type is inactive for the target block, or if it injects a deposit, contains an empty transaction entry, uses a transaction type before its admission, or supplies sequencer transactions where its active batch rules require none.

## Deposit derivation and payload construction

20. **Complete, ordered user deposit derivation.** Each matching user-deposit event in a successful receipt from the configured L1 deposit contract must be derived exactly once, in log order, in the first L2 block of its epoch; derivation cannot advance by omitting an undecodable matching event.
21. **Strict derived transaction ordering.** The derived transaction list consists strictly of the L1 attributes deposit, the scheduled time deposit when required, epoch user deposits, scheduled upgrade deposits, and the selected batch transactions, in that order.
22. **Deterministic payload attributes.** All non-transaction payload attributes are determined strictly by the parent block, canonical L1 inputs, and active chain rules, never by batcher choice or local execution defaults.
23. **Narrow deposit-only replacement.** Where deposit-only recovery is active, a derived block that is invalid under execution may be replaced only by a valid block on the same parent retaining exactly its ordered deposits; missing inputs or incomplete validation never permit replacement.
