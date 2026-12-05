# Engine and Sync Invariants

Core security, forkchoice, finality, sequencing, and recovery invariants for Base's consensus engine and sync controller, covering head-state discipline, payload validation and consolidation, L1-driven finalization, reset recovery, and sequencer authority.

## Forkchoice and head-state discipline

1. **Finalized never ahead of proposed unsafe head.** No forkchoice update ever places the finalized head ahead of the proposed unsafe head.
2. **Execution confirmation gates unsafe-head advancement and sync completion.** A syncing forkchoice response neither advances the unsafe head nor completes initial sync; only after initial sync may it update safe or finalized labels, below the unsafe height or at the exact unsafe block.

## Payload validation, consolidation, and sealing

3. **Subsecond schedule validation on import.** When the subsecond schedule applies at a payload's height, import requires both its whole-second timestamp and its encoded millisecond offset to match that schedule.
4. **Execution validation before forkchoice selection.** A payload reported invalid by execution cannot move forkchoice; a syncing payload may proceed to forkchoice but is not thereby confirmed valid.
5. **No direct replacement at or below the unsafe tip.** An ordinary unsafe import cannot replace the current unsafe tip or change safe or finalized labels; an import at the next height must extend that exact tip.
6. **Exact L1 equivalence for safe-head promotion.** An existing canonical block is promoted to safe through L1 consolidation only if its checked header fields, ordered transaction bytes, withdrawals, and effective fee parameters agree with the derived attributes under the active rules; otherwise derivation builds and reorgs to the derived chain.
7. **Deposits-only fallback preserves L1 deposits.** When deposits-only recovery is active and execution returns an unacceptable status for a mixed derived payload, the retry retains the original parent and deposits; an unacceptable status for the deposits-only payload or a failed rebuild is fatal.
8. **Parent-bound sequencer build retrieval.** Retrieving a pending sequencer build through the head-checked path requires its requested parent to still match the local unsafe head by hash and height.

## Finality and reset recovery

9. **L1-anchored L2 finalization eligibility.** An L1-derived L2 block is eligible for finalization only once finalized L1 has reached the height from which the block was derived.
10. **Monotonic safe-bounded L2 finalization.** Ordinary L2 finalization selects a canonical execution block never below the current finalized height and never above the current safe height.
11. **Finality-preserving, bounded unsafe recovery.** L1-backed reset recovery selects the newest ancestor of the loaded unsafe tip (including the tip itself) whose L1 origin is canonical or above the visible L1 tip, failing rather than exceeding the rewind bound or crossing a conflicting finalized checkpoint.
12. **Safe-head ancestry on reset.** After L1-backed recovery, the safe head is the recovered unsafe head or one of its ancestors.

## Sequencer authority and follower safety

13. **Split-brain-safe sequencer activation.** A sequencer activates only from the expected unsafe head, with confirmed high-availability leadership when configured, and outside shadow mode after initial sync with no conflict or unresolved gap against observed canonical blocks.
14. **High-availability commit before publication.** A publicly sequenced block is never published before its high-availability conductor commit succeeds.
15. **Continuous sequencer L1 origins.** In L1-backed sequencing, each built block retains its parent's L1 origin or adopts its verified direct child at the configured confirmation depth whose timestamp does not exceed the L2 block's timestamp, keeping the parent's origin across subsecond blocks in the same whole second.
16. **Follow-mode hash-verified label promotion.** A follower adopts a remote safe or finalized label only if the local block at that height has the exact matching hash, moving labels monotonically within locally executed bounds with finalized never exceeding safe.
