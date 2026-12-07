# Engine and Sync Invariants

Core security and soundness invariants for Base's consensus-execution boundary, forkchoice ordering, L1 consolidation, unsafe block authentication, and finality.

## Forkchoice and payload validation

1. **Head ancestry ordering.** Whenever finalized, safe, and unsafe heads are established, finalized must be an ancestor of or equal to safe, and safe must be an ancestor of or equal to unsafe.
2. **Execution confirmation before head reporting.** A node may track an unvalidated synchronization target, but must never report it as an execution-confirmed head.
3. **No invalid canonical branches.** A block known to be execution-invalid, and any branch descending from it, cannot be selected as canonical.

## Consolidation and unsafe block authentication

4. **Exact consolidation against L1 derivation.** An existing executed block becomes safe only if it matches the block prescribed by the L1-derived parent, ordered transactions, and all consensus-relevant payload attributes; otherwise the L1-derived chain replaces it.
5. **L1-exclusive safe progression.** The safe head advances only through L1 derivation, never through gossip or unverified remote claims.
6. **Authenticated unsafe gossip.** A block received over gossip may be accepted as unsafe only when authenticated for this chain by the authorized unsafe-block signer from L1 system configuration, and that authentication alone never makes it safe or final.

## Finality and L1 reorganization recovery

7. **L1-finalized derivation prerequisite.** An L2 block can be finalized only when its derivation is determined entirely by the finalized canonical L1 chain.
8. **Irreversible L2 finality.** Once an L2 block is finalized, every later finalized head must be that block or its descendant.
9. **Finality-preserving L1 reorg recovery.** Recovery after an L1 reorganization must preserve finalized L2 history and must not retain as safe any block whose derivation depends on the displaced L1 branch.
