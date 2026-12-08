# Sequencing Invariants

Core safety, soundness, split-brain resistance, and liveness invariants for Base rollup nodes sequencing against L1 across canonical, high-availability, shadow, and isolated operation; standalone snapshot sequencing is out of scope.

## Block production and chain continuity

1. **Schedule-fixed block timestamps.** A sequenced block's timestamp is fixed solely by its height and the active chain schedule; builder latency and local wall-clock drift cannot alter it.
2. **Execution-confirmed parentage.** The sequencer may extend a block as canonical only after execution has adopted that exact block as the unsafe head.
3. **Protection against stale proposals.** Work belonging to a displaced branch must not newly authorize canonical publication; any earlier outstanding authorization must be resolved before authorizing a conflicting proposal.
4. **Build-bound early sealing.** An execution readiness signal may seal early only the exact active build and parent it identifies; missing readiness information must never delay scheduled sealing.
5. **Bounded gossip lookahead during sequencing.** During ordinary canonical sequencing, gossip alone may trigger consideration only of an authenticated unsafe block strictly ahead of the local unsafe head within the node's lookahead bound; this filter neither grants canonicality nor governs authorized recovery inputs.

## L1 origin selection, drift bounds, and pool gating

6. **Confirmed, canonical origin adoption.** When advancing the L1 origin, the sequencer adopts only the immediate canonical L1 child in its accepted confirmation view and includes all deposits and configuration updates prescribed by that origin.
7. **One origin per whole second.** Under subsecond cadence, a child sharing its parent's whole-second timestamp retains its parent's L1 origin even if a successor is ready or sequencer drift has been reached.
8. **Drift-bounded origin selection.** When an origin change is permitted, the sequencer may retain an eligible current origin within the drift bound—never stalling merely while waiting for its successor. Past the drift bound, a block retaining its origin must exclude discretionary transactions and its immediate successor must be verified as later than the block; if that successor is unknown, sequencing must wait.
9. **Recovery from unavailable or displaced origins.** A sequencer must not extend a parent while its required L1 origin is unavailable or inconsistent with verified ancestry; it may resume from that parent only if revalidated, otherwise from a parent on the recovered canonical branch.
10. **Mandatory pool-free blocks.** The sequencer must exclude discretionary transaction-pool transactions while retaining all protocol-mandated deposits and system transactions whenever recovery mode is active, the block exceeds its selected origin's maximum sequencer drift, or the block activates a protocol upgrade that forbids user transactions.
11. **Canonical batch-source authority.** A sequencer deriving canonical safety must use the canonical batch inbox and L1-authorized batch sender prescribed for its chain; local policy must never substitute another batch source.

## High-availability leadership and control transitions

12. **Leader-authorized production.** When high-availability cluster coordination is configured, a node may activate canonical production—at process startup or on explicit start—only with confirmed leadership; an unverifiable leadership check counts as a refusal.
13. **Commit before publication and local adoption.** Under high-availability coordination, a sealed canonical block must be accepted by the coordinator before the sequencer releases it to unsafe gossip or adopts it locally as the unsafe head; a failed or rejected commit must neither publish nor adopt the block.
14. **Stable commit identity.** Retrying an unresolved cluster commit must submit the identical sealed block; an unknown commit outcome never authorizes a competing proposal for the same parent and height.
15. **Exact-head takeover.** An explicit canonical takeover from standby requires execution synchronization to be complete, no unresolved catch-up gap or conflict, and the caller's expected initialized head to match the engine's current unsafe head atomically with engine state.
16. **Quiescent handoff.** Stopping a sequencer immediately halts new block production and discards any unsealed candidate; a successful stop reports the settled unsafe head only once no proposal from the stopped tenure can obtain a new commit or change that head, failing rather than returning a handoff head if settlement cannot be established.
17. **Unambiguous standby catch-up.** A standby applying unsafe gossip incrementally extends only a contiguous parent-linked chain without building, committing, or publishing; conflicting observations at a tracked height must be resolved before takeover, while independently established safe progress may supersede stale unsafe observations.
18. **Takeover-head preservation.** Startup recovery must wait for required synchronization rather than aborting it and must never replace a head already authorized for takeover.

## Private sequencing isolation and reconciliation

19. **Private production carries no canonical authority.** Neither a shadow nor an isolated sequencer may propose a privately produced block for cluster commit, sign it for canonical gossip, or publish it to the canonical network.
20. **Shadow-cycle funding containment.** Synthetic shadow funding must remain private, be reproducible for a given cycle, and apply only at cycle opening; it must never alter canonical balances or enter a canonical payload.
21. **Anchor-bounded canonical progress.** While a shadow cycle is active, external canonical inputs must never advance or replace the private branch, while verified common ancestors through the cycle anchor remain eligible for consolidation and finality under ordinary derivation and finality rules.
22. **Shadow-cycle invalidation on uncoordinated reset.** If a shadow cycle's anchor is displaced or its private branch is reset outside reconciliation, the cycle must be invalidated before private production continues.
23. **Bounded private progression.** A shadow cycle counts only execution-confirmed private blocks at the expected hash and successive height; any mismatch invalidates the cycle, and reaching its configured cycle limit suspends private production pending reconciliation.
24. **Witnessed shadow reconciliation.** Shadow reconciliation succeeds only if the private head still matches its target and a contiguous chain from the anchor to the same height is backed by authenticated evidence of the advertised unsafe branch—directly or via a later authenticated descendant—and survives subsequent safe-head consolidation. Missing or conflicting evidence, or failed execution, must never be reported as successful reconciliation.
25. **One-way isolated takeover.** An isolated rollup sequencer begins private production only after execution synchronization completes and its head matches the latest unambiguous canonical unsafe observation; for the remainder of that run, neither pending nor newly received canonical L2 inputs may alter its private forkchoice.
