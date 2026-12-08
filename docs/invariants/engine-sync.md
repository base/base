# Engine and Sync Invariants

Core security and soundness invariants for Base's consensus-execution boundary, forkchoice ordering, L1 consolidation, unsafe block authentication, and finality.

## Forkchoice and payload validation

1. **Head ancestry ordering.** Whenever finalized, safe, and unsafe heads are set, finalized must be an ancestor of or equal to safe, and safe must be an ancestor of or equal to unsafe.
2. **Execution confirmation before head reporting.** A node may track an unvalidated sync target internally, but must never report it as an execution-confirmed head.
3. **No invalid canonical branches.** A block known to fail execution, and any branch built on top of it, can never become canonical.

## Consolidation and unsafe block authentication

4. **Exact consolidation against L1 derivation.** During L1 consolidation, an already-executed block becomes safe only if its parent, ordered transactions, and consensus payload attributes match what L1 derivation produced. A mismatched block cannot be promoted, and any replacement block must pass active derivation and execution rules.
5. **L1-exclusive canonical safety.** Canonical L2 safety comes only from canonical L1 derivation using the chain's canonical batch inbox and L1-authorized batch sender, never from gossip, unverified remote claims, or local batch-source overrides. A node configured to follow a trusted source may copy safety only from that source for a locally executed matching block, and must never promote local execution or gossip to safe or report independent L1 derivation progress.
6. **Authenticated unsafe gossip.** A block received over gossip may be accepted as unsafe only when signed for this chain by the chain's authorized unsafe-block signer. A valid signature proves neither execution validity nor L1 safety or finality.

## Finality and L1 reorganization recovery

7. **L1-finalized canonical finality.** An L2 block is canonically final only when its entire derivation comes from finalized canonical L1 blocks. A node following a trusted source may copy finality only from that source, never promote local execution or gossip to finalized.
8. **Irreversible L2 finality.** Once an L2 block is finalized, every later finalized head must be that block or one of its descendants.
9. **Finality-preserving L1 reorg recovery.** Recovering from an L1 reorg must preserve finalized L2 history and must not keep any safe block whose derivation depended on the displaced L1 branch.
