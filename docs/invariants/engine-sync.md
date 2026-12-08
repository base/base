# Engine and Sync Invariants

Core security and soundness invariants for Base's consensus-execution boundary, forkchoice ordering, L1 consolidation, unsafe block authentication, and finality.

## Forkchoice and payload validation

1. **Head ancestry ordering.** Whenever finalized, safe, and unsafe heads are established, finalized must be an ancestor of or equal to safe, and safe must be an ancestor of or equal to unsafe.
2. **Execution confirmation before head reporting.** A node may track an unvalidated synchronization target, but must never report it as an execution-confirmed head.
3. **No invalid canonical branches.** A block known to be execution-invalid, and any branch descending from it, cannot be selected as canonical.

## Consolidation and unsafe block authentication

4. **Exact consolidation against L1 derivation.** During L1 consolidation, an existing executed block becomes safe only if its parent, ordered transaction bytes, and consensus-relevant payload attributes match the effective derivation result; a mismatch cannot be promoted, and any replacement must itself satisfy the active derivation and execution rules.
5. **L1-exclusive canonical safety.** Canonical L2 safety is established strictly by canonical L1 derivation from the chain's canonical batch inbox and L1-authorized batch sender, never by gossip, unverified remote claims, or local batch-source overrides. A node configured to follow a trusted source may import safety only from that source for a locally executed matching block, never elevating local execution or gossip to safe or reporting independent L1 derivation progress.
6. **Authenticated unsafe gossip.** A block received over gossip may be accepted as unsafe only when authenticated for this chain by the chain's authorized unsafe-block signer; a valid signature is neither execution confirmation nor evidence of L1 safety or finality.

## Finality and L1 reorganization recovery

7. **L1-finalized canonical finality.** Canonical L2 finality requires the block's derivation to be determined entirely by the finalized canonical L1 chain; a node following a trusted source may only import finality from that configured source, never elevate local execution or gossip to finalized.
8. **Irreversible L2 finality.** Once an L2 block is finalized, every later finalized head must be that block or its descendant.
9. **Finality-preserving L1 reorg recovery.** Recovery after an L1 reorganization must preserve finalized L2 history and must not retain as safe any block whose derivation depends on the displaced L1 branch.
