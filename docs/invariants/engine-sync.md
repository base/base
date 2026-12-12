# Engine and Sync Invariants

Core security and soundness invariants for Base's consensus-execution boundary, forkchoice ordering, L1 consolidation, unsafe block authentication, finality, and L1 reorganization recovery.

## Forkchoice and payload validation

1. **Head ancestry ordering**: In any forkchoice state, the finalized, safe, and unsafe heads that are known must lie on one chain from ancestor to descendant in that order. Two or more heads may name the same block.
2. **Execution confirmation and head selection**: A node may track an unvalidated sync target, but must not treat or report it as execution-confirmed. A block becomes the node's canonical tip only when the node applies an authorized consensus forkchoice selecting it. Validation, import, or a pending forkchoice request is not enough.
3. **No invalid canonical branches**: A block that violates the L2 block-validity rules for its parent and active fork, and any descendant of that block, can never be canonical.

## Consolidation and unsafe block authentication

4. **Exact consolidation against L1 derivation**: To establish safety by L1 derivation, an execution-valid block must match the derived parent hash, transaction bytes in order, and all derived payload fields required by the active chain rules. If the derived inputs are invalid and the active rules permit a replacement, only a replacement that preserves all required deposits in order and satisfies the active derivation and execution rules may become safe.
5. **Authenticated unsafe gossip**: A block received over gossip may be accepted as unsafe only when signed for this chain by the chain's authorized unsafe-block signer. A valid signature proves neither execution validity nor L1 safety or finality.

## Safety, finality, and L1 reorganization recovery

6. **Safety comes from L1**: After genesis, canonical L2 safety is established only by derivation from canonical L1 under the chain rules. Gossip, local execution, and local overrides of chain rules do not establish canonical safety, and an unsafe payload must never replace or roll back a safe block.
7. **Finality comes from L1**: After genesis, a safe L2 block is canonically final only when every L1 block needed to derive it belongs to the finalized L1 chain. Finalizing the L1 origin is not enough when derivation depended on a later L1 block. Gossip, local execution, and local overrides of chain rules do not establish canonical finality.
8. **Trusted-source label adoption**: A node following a trusted source may adopt a safe or finalized label only for an execution-validated block on its own canonical chain with the same hash. Adopting a remote label is not local L1 derivation and must not be reported as local L1 derivation progress.
9. **Irreversible L2 finality**: Once an L2 block is finalized, every later finalized head must be that block or one of its descendants.
10. **L1 reorg recovery**: Recovery from an L1 reorg must preserve finalized L2 history and may lower, but never raise, the safe head. A block whose safety depended on displaced L1 data may be treated as safe only if its derivation is supported by the new canonical L1 chain. A recovered unsafe chain must not depend on an L1 origin known to have been displaced.
