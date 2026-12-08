# Historical State Trie Invariants

Nodes with historical proofs enabled retain account and storage state for past blocks. These invariants govern reads, proofs, and execution witnesses that use that history.

## Initialization and block ingestion

1. **Single-anchor initialization.** History starts from the complete state of one anchor block, identified by height and hash, matching that block's header state root. Once set, the anchor never changes. Resuming an interrupted import must use the same anchor and produce the same state as an uninterrupted run. An unfinished import cannot serve historical reads or act as the parent of an appended block.
2. **Hash-linked history.** Every appended block must extend the current stored tip by parent hash and advance the height by exactly one. Any block that fails either check leaves stored history unchanged.
3. **Root-committed, atomic blocks.** A block becomes the stored tip only with its complete post-state, and that state must match the block header's state root. All updates for a block become visible together or not at all, so a failed append leaves previous history intact. Destroying an account clears all of its storage, so a recreated account never inherits old storage slots.

## Historical reads and proofs

4. **Exact point-in-time reads.** Reading an account or storage slot at a retained block returns its value at the end of that block. Changes from later blocks are invisible. Deleted accounts and zero-valued storage slots read as absent. A storage read sees only the requested account's slots.
5. **One state per answer.** Roots and proofs use one consistent view of the selected block's state with any requested changes applied. An account proof establishes the account's value or absence at the requested address under that state root. For a present account, each storage proof establishes the requested slot's value or absence under that account's storage root. An absent account has no storage slots. An execution witness must cover the trie data needed to replay the block from its parent's state.

## Reorganizations, pruning, and serving

6. **Remove only abandoned history.** An unwind removes a suffix of stored blocks and leaves every earlier retained block unchanged. It cannot remove the earliest retained block. If the store has not reached the first block to remove, its tip stays where it is. After a reorg, every retained block must have the same state as if the store had followed the replacement chain from the start. If a required unwind fails, it remains pending and no new block may build on the abandoned suffix.
7. **Canonical crash recovery.** A store whose tip is off the canonical chain neither serves nor extends abandoned history as canonical. Recovery may reuse a retained prefix only if that prefix is on the canonical chain. Otherwise the affected history stays unavailable until rebuilt or reconciled.
8. **Safe pruning.** Pruning may advance the earliest retained block, but never backward, never past the tip, and never into the configured retention window measured from the tip. Every block that remains must keep its exact state and proof commitments, even when pruning overlaps a reorg.
9. **Serve only retained canonical state.** Each answer must use a view in which initialization is complete, the store's tip is canonical and no higher than the canonical head, and the selected block lies between the earliest retained block and the tip, inclusive. A request by hash must match the canonical hash at that height. If pruning or a reorg prevents the request from obtaining one consistent view, it must fail rather than return data from another block.
