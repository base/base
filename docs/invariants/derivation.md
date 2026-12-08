# Derivation Invariants

Core security and soundness invariants for Base's L1-to-L2 derivation pipeline, batch authentication, channel assembly, and deposit derivation.

## L1 traversal and batch source authentication

1. **Canonical L1 chain progression.** Derivation consumes consecutive, parent-linked canonical L1 blocks. If a consumed L1 block ceases to be canonical, none of its derivation effects may survive on the replacement branch.
2. **Authorized batcher transactions.** Batch data is eligible only from a supported transaction to the configured batch inbox whose authenticated sender is the batcher address in effect after applying the valid system-configuration updates in that L1 block. A transaction whose sender cannot be recovered is ineligible.
3. **Canonical system configuration updates.** L1 system-configuration updates apply in receipt and log order strictly from valid update events emitted by the configured L1 system-config contract in successful receipts. An invalid event has no effect and does not suppress later valid events.
4. **Deterministic version-matched blob decoding.** An authenticated blob contributes only the payload defined by its active versioned batch encoding. Unsupported versions, invalid lengths or padding, and field encodings rejected by that version contribute no batch data.
5. **Ordered, authenticated blob consumption.** Eligible blob contents are processed in L1 reference order. Missing or unauthenticated blob data must never be treated as an empty or invalid batch encoding.

## Channel assembly and resource bounds

6. **Complete, ordered frame assembly.** A channel contributes only the ordered contents of one accepted frame at every position from zero through its closing frame. Under strict ordering, frames must arrive contiguously in order for a single active channel, and an unclosed channel is discarded when superseded by a new opening frame.
7. **Bounded channel lifetime.** A channel cannot accept further frames or contribute batch data after its opening L1 height plus the active channel timeout.
8. **Deterministic channel eviction.** When buffered channels exceed their combined size limit, the oldest-opened channels are discarded first until the limit holds. Under single-channel assembly, a channel exceeding its own limit is discarded. Discarded data never contributes to a derived block.
9. **Bounded decompression.** Only complete batches decoded from the decompressed prefix within the active channel output-size ceiling may contribute. A channel using an unsupported or inactive compression format contributes none.

## Batch validity and sequencing rules

10. **Exact next-block timestamp.** A batch may supply only the block at the next scheduled L2 timestamp. Wholly past batches do not contribute, while future batches wait or are discarded under the active ordering rules.
11. **Parent-hash binding.** A batch can extend the safe chain only when its declared parent commitment matches the canonical L2 block immediately preceding the batch's first block.
12. **Span-batch overlap consistency.** A span batch cannot replace an already-derived block. Under whole-span validation, its overlapping sequencer transactions and L1 origin numbers must match the safe chain. Under prefix-and-suffix validation, only the unconsumed suffix may contribute after prefix checks pass.
13. **Monotonic, parent-linked L1 origins.** A derived block retains its parent's exact L1 origin or adopts that origin's canonical direct child. Subsecond blocks within the same whole second must retain their parent's L1 origin.
14. **L1 origin time floor.** A derived L2 block's timestamp must be at least its L1 origin's timestamp.
15. **Sequencer drift enforcement.** Beyond the active maximum sequencer drift, a block contains no sequencer transactions. An empty block cannot retain an overdue origin when the next canonical L1 origin is already adoptable, unless it must retain its parent's origin to stay within the same whole second.
16. **Sequencing window enforcement.** A batch is inadmissible if its L1 inclusion height exceeds its starting epoch height plus the configured sequencing-window size. Inclusion at that final height remains permitted.
17. **Deterministic competing-batch selection.** For a given canonical L1 history, the active frame, channel, and batch ordering rules deterministically select the first eligible contribution to the next safe block. Local arrival order cannot break ties.
18. **Sequencer-free liveness fallback.** Once the sequencing window and available canonical L1 data determine that no valid batch supplies the next block, derivation must advance with sequencer-empty blocks as needed to cover each epoch.
19. **Schedule-bound batch formats.** A batch format may contribute only during its protocol-defined lifetime. Buffering batch data does not exempt it from the format's activation or retirement boundary.
20. **Batch transaction admissibility.** A sequencer batch contribution must not inject a deposit, contain an empty transaction entry, include a transaction type before its admission, or supply sequencer transactions for a block required to be sequencer-empty.

## Deposit derivation and payload construction

21. **Complete, ordered user deposit derivation.** Each matching user-deposit event in a successful receipt from the configured L1 deposit contract must be derived exactly once, in log order, in the first L2 block of its epoch. Derivation cannot advance by omitting an undecodable matching event.
22. **Domain-separated deposit identity.** A deposit's source identity must distinguish its originating event or protocol action from every other deposit source, including those of another kind.
23. **Mandatory derived transaction order.** Every derived non-genesis block begins with the prescribed deposit prefix in exact order. The prefix consists of the L1 attributes deposit, any required subsecond time deposit, the epoch user deposits due in that block, and any scheduled upgrade deposits, followed by the selected sequencer transactions.
24. **Deterministic payload attributes.** Given the L2 parent, the validly selected L1 origin, canonical L1 inputs, and active chain rules, all non-transaction payload attributes are deterministic and cannot be overridden by the batcher or local execution defaults.
25. **Narrow deposit-only replacement.** Where deposit-only recovery is active, a derived block that is invalid under execution may be replaced only by a valid block on the same parent retaining exactly its ordered deposits and no sequencer transactions. Missing inputs or incomplete validation never permit replacement.
