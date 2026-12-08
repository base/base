# Sequencing Invariants

Core safety, soundness, split-brain resistance, and liveness invariants for Base rollup nodes sequencing against L1 across canonical, high-availability, shadow, and isolated operation; standalone snapshot sequencing is out of scope.

## Block production, chain continuity, and pacing

1. **Schedule-fixed timestamps and pacing.** A sequenced block's timestamp is fixed solely by its height and the active chain schedule—never shifted by builder latency or wall-clock drift—and in steady state a child build does not start before its parent's scheduled time.
2. **Execution-confirmed parentage.** The sequencer may extend a block as canonical only after execution has adopted that exact block as the unsafe head.
3. **Protection against stale proposals.** A candidate or sealed proposal superseded by a head change or reset must not be newly authorized for canonical publication, and work belonging to the displaced branch must be discarded.
4. **Build-bound early sealing.** Under subsecond cadence, an execution readiness signal may advance sealing only for the exact active build and parent it identifies; missing readiness information must never delay scheduled sealing.
5. **Bounded external unsafe lookahead.** During ordinary canonical sequencing, only authenticated external unsafe blocks strictly ahead of the local unsafe head and within a bounded height distance are eligible for insertion.

## L1 origin selection, drift bounds, and pool gating

6. **Confirmed, receipt-complete origin adoption.** A sequencer adopts a successor L1 origin only when it is the immediate parent-linked child of the current origin on the currently observed canonical L1 chain, meets the configured L1 confirmation depth, and has its receipt data available.
7. **One origin per whole second.** Under subsecond cadence, a child sharing its parent's whole-second timestamp retains its parent's L1 origin even if a successor is ready or sequencer drift has been reached.
8. **Drift-bounded origin selection.** In a slot that permits an origin change, a ready, time-eligible successor origin is adopted immediately, and while the current origin remains usable within the drift bound, waiting for its successor alone must not stall production. Past the drift bound, the current origin may be retained only after verifying that its immediate successor's timestamp is strictly ahead of the next block; if that successor is unknown, sequencing must wait rather than extend an expired origin.
9. **Recovery from displaced origins.** If the accepted parent's L1 origin cannot be found by hash or verified L1 ancestry contradicts it, the sequencer must stop extending that branch and re-establish a canonical parent before resuming.
10. **Mandatory pool-free blocks.** The sequencer must exclude discretionary transaction-pool transactions while retaining all protocol-mandated deposits and system transactions whenever recovery mode is active, the block exceeds its selected origin's maximum sequencer drift, or the block activates a protocol upgrade that forbids user transactions.
11. **Canonical batch-source configuration.** A rollup node operating as a sequencer must reject local overrides of the authorized L1 batch sender or batch inbox so its safe-head derivation cannot diverge from canonical protocol rules.

## High-availability leadership and control transitions

12. **Leader-authorized production.** When high-availability cluster coordination is configured, a node may activate canonical production—at process startup or on explicit start—only with confirmed leadership; an unverifiable leadership check counts as a refusal.
13. **Commit before publication and local adoption.** Under high-availability coordination, a sealed canonical block must be accepted by the coordinator before the sequencer releases it to unsafe gossip or adopts it locally as the unsafe head; a failed or rejected commit must neither publish nor adopt the block.
14. **Stable commit identity.** Retrying an unresolved cluster commit must submit the identical sealed block; an unknown commit outcome never authorizes a competing proposal for the same parent and height.
15. **Exact-head takeover.** Activating canonical production requires execution synchronization to be complete, no known gap or conflict among observed canonical blocks, and an explicit non-zero expected head hash matching the node's initialized unsafe head atomically with engine state.
16. **Quiescent handoff.** Stopping a sequencer immediately halts new block production and discards any unsealed candidate; a successful stop reports the settled unsafe head only once no proposal from the stopped tenure can obtain a new commit or change that head, failing rather than returning a handoff head if settlement cannot be established.
17. **Unambiguous standby catch-up.** During startup catch-up, an inactive sequencer extends its head from authenticated canonical unsafe blocks only in contiguous parent-hash order without building, committing, or publishing; conflicting observations at a tracked height fault catch-up and block takeover until resynchronized.
18. **Takeover-head preservation.** Startup recovery must defer resets while required synchronization or catch-up is in progress rather than aborting them, and must never let a deferred startup reset replace a head already authorized for takeover.

## Private sequencing isolation and reconciliation

19. **Private production carries no canonical authority.** Neither a shadow nor an isolated sequencer may propose a privately produced block for cluster commit, sign it for canonical gossip, or publish it to the canonical network.
20. **Shadow-cycle funding containment.** Shadow funding may appear only in the opening private block of its shadow cycle, never in canonical production, with a deterministic deposit identity binding the cycle parent, recipient, and configured amount within protocol mint limits.
21. **Anchor-bounded canonical progress.** While a shadow cycle is active, canonical inputs above the cycle anchor must never advance or replace the private branch, and administrative payload injections are ignored; canonical ancestors through the anchor remain eligible for consolidation and, once safe, finalization, while any uncoordinated reset during an active cycle halts shadow sequencing.
22. **Bounded private progression.** A shadow cycle counts only execution-confirmed private blocks at the expected hash and successive height; any mismatch invalidates the cycle, and reaching its bounded, non-zero configured block limit suspends private production pending reconciliation.
23. **Witnessed shadow reconciliation.** Successful reconciliation replaces the unchanged private head, at the same height, with an unbroken parent-linked canonical branch rooted at the cycle anchor, and deferred safe-head consolidation must not alter that reconciled head. Each replacement block must be authenticated canonical evidence or hash-bound by a later authenticated canonical descendant; missing evidence waits, while conflicting canonical observations, exhausted evidence capacity, or execution failure prevent reconciliation.
24. **One-way isolated takeover.** An isolated rollup sequencer begins private production only after execution synchronization completes and its head matches the latest unambiguous canonical unsafe observation; for the remainder of that run, neither pending nor newly received canonical L2 inputs may alter its private forkchoice.
