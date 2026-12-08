# Derivation Invariants

Core security and soundness invariants for Base's L1-to-L2 derivation pipeline, batch authentication, channel assembly, and deposit derivation.

## L1 traversal and batch source authentication

1. **Canonical L1 chain progression.** Derivation reads consecutive, parent-linked canonical L1 blocks. If a consumed L1 block stops being canonical, none of its derivation effects may survive on the replacement branch.
2. **Authorized batcher transactions.** Batch data comes only from a supported transaction sent to the configured batch inbox whose recovered sender matches the active batcher address after applying valid system-config updates in that L1 block. Any transaction with an unrecoverable sender is ignored.
3. **Canonical system configuration updates.** L1 system-config updates apply in receipt and log order strictly from valid events emitted by the configured L1 system-config contract in successful receipts. An invalid event does nothing and does not block later valid events.
4. **Deterministic versioned blob decoding.** An authenticated blob contributes only the payload defined by its active versioned batch encoding. Unsupported versions, invalid lengths or padding, and field encodings rejected by that version contribute no batch data.
5. **Ordered, authenticated blob reads.** Eligible blob contents are processed in L1 reference order. Missing or unauthenticated blob data must never be treated as an empty or invalid batch encoding.

## Channel assembly and resource bounds

6. **Complete, ordered frame assembly.** A channel contributes only the ordered contents of one accepted frame at every index from zero through its closing frame. Under strict ordering, frames must arrive contiguously in order for one active channel, and an unclosed channel is dropped if a new opening frame supersedes it.
7. **Bounded channel lifetime.** A channel cannot accept more frames or contribute batch data past its opening L1 height plus the active channel timeout.
8. **Deterministic channel eviction.** When buffered channels exceed their combined size limit, the oldest-opened channels are dropped first until within the limit. Under single-channel assembly, a channel exceeding its own limit is dropped. Dropped data never contributes to a derived block.
9. **Bounded decompression.** Only complete batches decoded from the decompressed prefix within the active channel output-size cap may contribute. A channel using an unsupported or inactive compression format contributes nothing.

## Batch validity and sequencing rules

10. **Exact next-block timestamp.** A batch may supply only the block at the next scheduled L2 timestamp. Wholly past batches are dropped, while future batches wait or are dropped under the active ordering rules.
11. **Parent-hash binding.** A batch can extend the safe chain only when its declared parent commitment matches the canonical L2 block right before the batch's first block.
12. **Span-batch overlap consistency.** A span batch can never replace an already-derived block. Under whole-span validation, its overlapping sequencer transactions and L1 origin numbers must match the safe chain. Under prefix-and-suffix validation, only the unconsumed suffix may contribute after prefix checks pass.
13. **Monotonic, parent-linked L1 origins.** A derived block either keeps its parent's exact L1 origin or moves to that origin's canonical direct child. Subsecond blocks within the same whole second must keep their parent's L1 origin.
14. **L1 origin time floor.** A derived L2 block's timestamp can never be earlier than its L1 origin's timestamp.
15. **Sequencer drift enforcement.** Past the active maximum sequencer drift, a block carries no sequencer transactions. An empty block cannot keep an overdue origin once the next canonical L1 origin is adoptable, unless it must keep its parent's origin to stay within the same whole second.
16. **Sequencing window enforcement.** A batch is invalid if its L1 inclusion height is greater than its starting epoch height plus the configured sequencing-window size. Inclusion at that final height is still allowed.
17. **Deterministic competing-batch selection.** For a given canonical L1 history, active frame, channel, and batch ordering rules deterministically choose the first eligible contribution for the next safe block. Local arrival order never breaks ties.
18. **Sequencer-free liveness fallback.** Once the sequencing window and available canonical L1 data show that no valid batch supplies the next block, derivation advances with sequencer-empty blocks as needed to cover each epoch.
19. **Schedule-bound batch formats.** A batch format may contribute only while active under the fork schedule. Buffering batch data never exempts it from the format's activation or retirement boundary.
20. **Batch transaction admissibility.** A sequencer batch must not inject a deposit, include an empty transaction entry, use a transaction type before its activation, or add sequencer transactions to a block that must be sequencer-empty.

## Deposit derivation and payload construction

21. **Complete, ordered user deposit derivation.** Every matching user-deposit event in a successful receipt from the configured L1 deposit contract must be derived exactly once, in log order, in the first L2 block of its epoch. Derivation cannot skip an undecodable matching event.
22. **Domain-separated deposit identity.** Each deposit's source hash must uniquely identify its originating event or protocol action so different deposit sources and kinds can never collide.
23. **Mandatory derived transaction order.** Every derived non-genesis block starts with the required deposit prefix in exact order. That prefix consists of the L1 attributes deposit, any required subsecond time deposit, the epoch user deposits due in that block, and any scheduled upgrade deposits, followed by the selected sequencer transactions.
24. **Deterministic payload attributes.** Given the L2 parent, the validly selected L1 origin, canonical L1 inputs, and active chain rules, all non-transaction payload attributes are fully deterministic and cannot be overridden by the batcher or local execution defaults.
25. **Narrow deposit-only replacement.** Where deposit-only recovery is active, a derived block that fails execution may be replaced only by a valid block on the same parent keeping exactly its ordered deposits and no sequencer transactions. Missing inputs or incomplete validation never allow replacement.
