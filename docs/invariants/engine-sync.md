# Engine and Sync Invariants

Core security and soundness invariants for Base's consensus-execution boundary, forkchoice ordering, L1 consolidation, unsafe block authentication, and finality.

## Forkchoice and payload validation

1. **Head ancestry ordering.** The finalized, safe, and unsafe heads that are known must lie on one chain in that order. Two or more heads may name the same block.
2. **Execution confirmation and head selection.** A node may track an unvalidated sync target internally, but must never report it as an execution-confirmed head. Validating a block does not make it the head, and the node must also select its branch.
3. **No invalid canonical branches.** A block known to fail execution, and any branch built on top of it, can never become canonical.

## Consolidation and unsafe block authentication

4. **Exact consolidation against L1 derivation.** An executed block may become safe only if its parent, transactions in order, and consensus fields match the block required by L1 derivation. If the original inputs are invalid, only a replacement allowed by the rules for that block may become safe, and the replacement must also pass execution validation.
5. **Safety comes from L1.** After genesis, a block is canonically safe only if it is the block derived from canonical L1 under the chain rules. Submitted batches count only when the authorized sender sends them to the chain's batch inbox. Gossip, local execution, and local configuration overrides do not establish safety. A node relying on a trusted source may copy its safe label only for a locally validated block with the same hash, and must never report that as its own L1 derivation.
6. **Authenticated unsafe gossip.** A block received over gossip may be accepted as unsafe only when signed for this chain by the chain's authorized unsafe-block signer. A valid signature proves neither execution validity nor L1 safety or finality.

## Finality and L1 reorganization recovery

7. **Finality comes from L1.** After genesis, a safe L2 block is final only when every L1 block needed to derive it is on the finalized L1 chain. Finalizing its L1 origin alone is not enough. A node relying on a trusted source may copy its finalized label only for a locally validated block with the same hash. Local execution and gossip never establish finality.
8. **Irreversible L2 finality.** Once an L2 block is finalized, every later finalized head must be that block or one of its descendants.
9. **Finality-preserving L1 reorg recovery.** Recovering from an L1 reorg must preserve finalized L2 history and must not keep any safe block whose derivation depended on the displaced L1 branch.
