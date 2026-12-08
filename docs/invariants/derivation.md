# Derivation Invariants

Core security and soundness invariants for Base's L1-to-L2 derivation pipeline, batch authentication, channel assembly, and deposit derivation.

## L1 traversal and batch source authentication

1. **Canonical L1 chain progression**: Derivation reads consecutive, parent-linked canonical L1 blocks. If a consumed L1 block stops being canonical, none of its derivation effects may survive on the replacement branch.
2. **Authorized batcher transactions**: Batch data comes only from a supported transaction sent to the configured batch inbox whose recovered sender matches the active batcher address after applying valid system-config updates in that L1 block, ignoring any transaction with an unrecoverable sender. Before blob sourcing activates on L1, read calldata from eligible transactions. Once it activates, read only the referenced blobs from blob transactions and only calldata from other eligible transactions.
3. **Canonical system configuration updates**: L1 system-config updates apply in receipt and log order strictly from valid events emitted by the configured L1 system-config contract in successful receipts. An invalid event does nothing and does not block later valid events.
4. **Deterministic versioned blob decoding**: An authenticated blob contributes only the payload defined by its active versioned batch encoding. Unsupported versions, invalid lengths or padding, and field encodings rejected by that version contribute no batch data.
5. **Ordered, authenticated blob reads**: Process each eligible blob reference in L1 order, and use a blob only if its contents match that reference. If the blob is missing or cannot be verified, do not skip the reference or substitute empty data.

## Channel assembly and resource bounds

6. **Complete, ordered frame assembly**: If a calldata payload or decoded blob uses an unsupported framing version or contains a malformed frame, none of its frames contribute. A channel contributes the frames from index zero through its closing index in order, with no gaps or duplicates. Under strict ordering, only one channel is open at a time, accepting only its next frame, and an accepted opening frame replaces any unfinished channel.
7. **Bounded channel lifetime**: At each L1 height, a channel can accept frames or release its contents only if that height is no greater than its opening height plus the channel timeout in force there. This deadline does not invalidate batches already read from the channel.
8. **Deterministic channel eviction**: When buffered channels exceed their combined size limit, the oldest-opened channels are dropped first until within the limit. Under single-channel assembly, a channel exceeding its own limit is dropped. Dropped data never contributes to a derived block.
9. **Bounded decompression**: Read batches in order up to the active limit on decompressed bytes. Reaching the limit does not invalidate complete batches already read, and reading stops at the first batch that cannot be decoded. An unsupported or inactive compression format yields no batches.

## Batch validity and sequencing rules

10. **Exact next-block timestamp**: Derive one block at a time at the time scheduled for its height, with the batch entry matching its scheduled whole second and blocks in the same second distinguished by their parent. Ignore batches entirely in the past, while future batches wait or are discarded under the active ordering rules. Under strict ordering, skip a stale batch without discarding the rest of its channel, while an invalid batch or deposit-only replacement discards the unread remainder of that channel.
11. **Parent-hash binding**: A batch can extend the safe chain only when its declared parent commitment matches the canonical L2 block right before the batch's first block.
12. **Span-batch overlap consistency**: A span never rewrites the safe chain, and its final origin commitment must match the canonical L1 block at its declared final epoch. When the whole span is checked, overlapping blocks must match the safe chain in sequencer transactions and L1 origin numbers. When new blocks are checked individually, skip the overlap after checking the span commitments and validate each new block before using it.
13. **Monotonic, parent-linked L1 origins**: A derived block either keeps its parent's exact L1 origin or moves to that origin's canonical direct child. Subsecond blocks within the same whole second must keep their parent's L1 origin.
14. **L1 origin time floor**: A derived L2 block's timestamp can never be earlier than its L1 origin's timestamp.
15. **Sequencer drift enforcement**: Past the active maximum sequencer drift, a block carries no sequencer transactions. An empty block cannot keep an overdue origin once the next canonical L1 origin is adoptable, unless it must keep its parent's origin to stay within the same whole second.
16. **Sequencing window enforcement**: A batch is invalid if its L1 inclusion height is greater than its starting epoch height plus the configured sequencing-window size. Inclusion at that final height is still allowed.
17. **Deterministic competing-batch selection**: For a given canonical L1 history, active frame, channel, and batch ordering rules deterministically choose the first eligible contribution for the next safe block. Local arrival order never breaks ties.
18. **Sequencer-free liveness fallback**: Once the sequencing window and available canonical L1 data show that no valid batch supplies the next block, derivation advances with sequencer-empty blocks as needed to cover each epoch.
19. **Schedule-bound batch formats**: A batch format may contribute only while active under the fork schedule. Buffering batch data never exempts it from the format's activation or retirement boundary.
20. **Batch transaction admissibility**: A sequencer batch must not inject a deposit, include an empty transaction entry, use a transaction type before its activation, or add sequencer transactions to a block that must be sequencer-empty.

## Deposit derivation and payload construction

21. **Complete, ordered user deposit derivation**: When a block adopts a new L1 origin, include every user deposit emitted by the configured deposit contract in successful receipts from that origin, exactly once and in log order. If a matching event cannot be decoded, do not derive the block. Later blocks with that origin do not repeat the deposits.
22. **Domain-separated deposit identity**: Hash each deposit source in the domain for its kind. Identify a user deposit by its L1 block hash and its log index within that block, and identify a protocol deposit by the action specified for its kind.
23. **Mandatory derived transaction order**: Every derived non-genesis block starts with the required deposit prefix in exact order, consisting of the L1 attributes deposit, any required subsecond time deposit, the epoch user deposits due in that block, and any scheduled upgrade deposits, followed by the selected sequencer transactions. The first deposit identifies the selected L1 origin and the block's sequence number within that epoch, starting at zero when the origin changes and increasing by one while the origin stays the same.
24. **Deterministic payload attributes**: Given the L2 parent, the validly selected L1 origin, canonical L1 inputs, and active chain rules, all non-transaction payload attributes are fully deterministic and cannot be overridden by the batcher or local execution defaults.
25. **Narrow deposit-only replacement**: Where deposit-only recovery is active, a derived block that fails execution may be replaced only by a valid block on the same parent keeping exactly its ordered deposits and no sequencer transactions. Missing inputs or incomplete validation never allow replacement.
