# Historical State Trie Invariants

Base keeps historical account and storage state so nodes can serve past reads and build Merkle proofs for retained blocks.

## Initialization and block ingestion

1. **Single-anchor initialization.** History starts from the complete state of one anchor block, identified by height and hash, matching that block's header state root. Once set, the anchor never changes. Resuming an interrupted import must use the same anchor and produce the same state as an uninterrupted run. An unfinished import cannot serve historical reads or act as the parent of an appended block.
2. **Hash-linked history.** Every appended block must extend the current stored tip by parent hash and advance the height by exactly one. Any block that fails either check leaves stored history unchanged.
3. **Root-committed, atomic blocks.** A block becomes the stored tip only with its complete post-state, and that state must match the block header's state root. All updates for a block become visible together or not at all, so a failed append leaves previous history intact. Destroying an account clears all of its storage, so a recreated account never inherits old storage slots.

## Historical reads and proofs

4. **Exact point-in-time reads.** Reading an account or storage slot at a retained block returns its value at the end of that block. Changes from later blocks are invisible. Deleted accounts and zero-valued storage slots read as absent. A storage read sees only the requested account's slots.
5. **One snapshot per answer.** Every state root, storage root, proof, and trie witness for a retained block must come from one consistent snapshot of that state, including any overlaid changes. An account proof proves presence or absence under that state root. A storage proof proves presence or absence under that account's storage root.

## Reorganizations, pruning, and serving

6. **Exact unwind and reorg equivalence.** Unwinding resets the tip to the common ancestor and leaves earlier retained blocks untouched. An unwind cannot remove the earliest retained block. After a reorg, the stored state must match applying the replacement branch directly from that common ancestor. A failed unwind never counts as done and never lets new blocks build over unremoved history.
7. **Canonical crash recovery.** A store whose tip is off the canonical chain neither serves nor extends abandoned history as canonical. Recovery may reuse a retained prefix only if that prefix is on the canonical chain. Otherwise the affected history stays unavailable until rebuilt or reconciled.
8. **Safe pruning.** Pruning may advance the earliest retained block, but never backward, never past the tip, and never into the configured retention window measured from the tip. Every block that remains must keep its exact state and proof commitments, even when pruning overlaps a reorg.
9. **Canonical, in-window serving.** Historical state and proofs are served only when the store is initialized, the requested block is inside the retained window (endpoints included), and the store's tip is canonical at or below the canonical head. A concurrent prune or reorg must never cause a request to return data from a pruned or displaced block.
