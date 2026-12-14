# Historical State Trie Invariants

The historical state trie retains account and storage state for past blocks. These invariants govern how that history is built, maintained, and used for state reads, proofs, and execution witnesses.

## Initialization and block ingestion

1. **Single-anchor initialization**: A history starts from the complete post-state committed by one anchor block's header. An interrupted import can resume only at the same anchor height and hash. Switching to a different anchor requires starting a fresh history. Until initialization finishes, the history cannot serve state requests or accept appended blocks.
2. **Hash-linked history**: Each appended block names the stored tip as its parent by hash and has a height exactly one greater than the tip. A block that fails either condition leaves history unchanged.
3. **Atomic block publication**: A block becomes the stored tip only when its complete post-state matches the state root in its header. The tip change and all state updates for that block become visible together or not at all.

## Historical reads, proofs, and witnesses

4. **Exact point-in-time reads**: An account or storage read returns the value for the requested address and key at the end of the selected block. Deleted accounts and zero-valued storage slots are absent from the trie. Recreating a destroyed account does not restore storage from its prior lifetime.
5. **Roots and proofs**: Roots and proofs use the selected block's post-state with any requested overlay applied. An account proof establishes the reported value or absence of the requested address under the resulting state root. A storage proof does the same for the requested slot under that account's storage root. An absent account has no storage.
6. **Replayable execution witnesses**: Execution and witness construction use the same view of the actual parent's post-state. The witness supplies all trie data needed to replay the block or payload from that state and calculate the resulting state root.

## Reorganizations, pruning, and serving

7. **Reconciliation from a common ancestor**: An unwind removes only a suffix and leaves the surviving prefix, including the earliest retained block, unchanged. Reconciliation may replay from a common ancestor before the fork point. Once it succeeds, every retained state matches replay on the replacement chain.
8. **Canonical recovery**: Recovery can reuse a retained prefix only when every block in it belongs to the canonical chain. An abandoned or unverified suffix stays unavailable for serving or extension until reconciled or rebuilt. A failed unwind does not make that suffix safe to extend.
9. **Safe pruning**: Pruning can move the earliest retained block forward, but never past the stored tip. It cannot discard a retained block within the configured retention distance of the tip at the time of pruning. Every surviving block keeps its state and proof commitments, even when pruning overlaps a reorganization.
10. **Serving retained canonical state**: Each served state read, proof, or execution witness uses one consistent view in which the required base block is canonical and retained by an initialized store. The base is the requested block for a read or proof and the actual parent for a block or payload witness. A base specified by hash must match the canonical hash at its height. If pruning or a reorganization prevents establishing that view, the request fails rather than using another block's state.
