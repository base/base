# Historical State Trie Invariants

Base keeps historical account and storage state so it can serve past reads and build Merkle proofs for retained blocks.

## Initialization and block ingestion

1. **Single-anchor initialization.** History starts from the complete state of one anchor block, identified by height and hash, matching that block's header state root. Once established, the anchor is never replaced. Resuming an interrupted import must use the same anchor and end in the same state as an uninterrupted run. An incomplete import cannot serve historical state or serve as the parent of an appended block.
2. **Hash-linked history.** Each appended block must name the stored tip as its parent and follow it by exactly one height. Any block that fails either check leaves stored history unchanged.
3. **Root-committed, atomic blocks.** A block becomes the stored tip only with its complete post-state, and that state must match the state root in its header. All updates for a block become visible together or not at all, so a failed append leaves previous history intact. Destroying an account clears all of its storage, so a recreated account never inherits slots from its previous existence.

## Historical reads and proofs

4. **Exact point-in-time reads.** Reading an account or storage slot at a retained block returns its value at the end of that block. Later blocks are invisible. Deleted accounts and zero-valued storage slots read as absent. A storage read sees only the named account's slots.
5. **One consistent snapshot per answer.** Every state root, storage root, proof, and trie witness for a retained block must describe one consistent snapshot of the selected state, including any explicitly overlaid changes. An account proof establishes presence or absence under that state root. A storage proof establishes presence or absence under the corresponding storage root.

## Reorganizations, pruning, and serving

6. **Exact unwind and reorganization equivalence.** Unwinding restores the common ancestor as the tip and leaves earlier retained states unchanged. An unwind cannot remove the earliest retained block. After a reorganization, the retained state must match following the replacement branch from that common ancestor. A failed unwind never counts as complete and never allows replacement blocks to build over unremoved history.
7. **Canonical crash recovery.** A store whose tip is not canonical neither serves nor extends abandoned history as canonical. Recovery may reuse a retained prefix only if that prefix belongs to the canonical chain. Otherwise the affected history stays unavailable until rebuilt or reconciled.
8. **State-preserving, window-safe pruning.** Pruning may advance the earliest retained block, but never backward, never past the tip, and never into the configured retention window measured from the tip. Every surviving block must keep its exact state and proof commitments, even when pruning overlaps a reorganization.
9. **Canonical, in-window serving.** Serve historical state and proofs only when the store is initialized, the requested block lies inclusively within the retained window, and the store's tip is canonical at or below the canonical head. A concurrent prune or reorganization must never cause a request to return state from a pruned or displaced block.
