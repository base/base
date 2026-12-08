# Sequencing Invariants

Core safety, split-brain resistance, and isolation invariants for Base rollup nodes sequencing L2 blocks against L1 in canonical, high-availability, shadow, and isolated modes. Standalone snapshot sequencing is out of scope.

## Chain extension and L1 origins

1. **Schedule-fixed block time.** A sequenced block gets the timestamp fixed for its height by the active chain schedule, regardless of builder latency or local clock drift.
2. **Build only on the live unsafe head.** A sequencer extends a block canonically only after execution has adopted that exact block as its unsafe head. If the head moves away, work built on the old parent cannot be newly committed or published, and any in-flight commit must settle before the sequencer proposes a different block at that height.
3. **Verified L1 origin continuity.** A sequencer either keeps its parent's verified L1 origin or advances to its immediate canonical child in the confirmed L1 view, including all deposits and config updates from that origin. If the required origin is missing or contradicts verified L1 ancestry, production resumes only from a revalidated parent or a parent on the recovered canonical branch.
4. **Drift-bounded origin choice.** Under subsecond blocks, a child in the same whole second as its parent keeps its parent's L1 origin, even past the drift limit. Otherwise, the L1 origin cannot move ahead of the child's time. Within the drift limit, a usable current origin lets production continue without waiting for the next L1 block. Past the drift limit, keeping the current origin requires confirming that the next L1 block's timestamp is strictly later than the child, and if that next block is unknown, the sequencer waits.
5. **Mandatory pool-free blocks.** Recovery blocks, blocks past their origin's drift limit, and upgrade activation blocks that forbid user transactions must exclude the transaction pool while keeping all required deposits and system transactions.

## Canonical production authority

6. **Authorized activation and takeover.** With high-availability coordination enabled, canonical sequencing may start only with confirmed leadership, including at startup, and a failed leadership check counts as a refusal. Explicit takeover from standby also requires finished execution sync, no unresolved catch-up gap or conflict, and an atomic match between the caller's expected head and execution's initialized unsafe head. Startup recovery waits for required sync and never overwrites a head already authorized for takeover.
7. **Coordinator commit before publish or adopt.** Under cluster coordination, a sealed block may be gossiped or adopted locally as unsafe only after the coordinator accepts that exact block. Retrying an unresolved commit must submit the identical sealed block and never substitute a competing block for the same parent and height.
8. **Clean sequencer handoff.** Stopping a sequencer immediately halts new block production and drops any unsealed build. Stop may return a handoff head only once no in-flight block from that sequencer can still be committed or advance the head, so the next leader cannot build a conflicting block at the same height. If stop cannot confirm that, it fails instead of returning a head.
9. **Unambiguous standby catch-up.** A standby applying unsafe gossip incrementally extends only a contiguous parent-linked chain without building, committing, or publishing. Conflicting unsafe blocks at a tracked height block takeover until resolved, while independently derived safe progress may supersede stale unsafe observations.

## Private sequencing isolation

10. **Private blocks carry no canonical authority.** A shadow or isolated sequencer never submits private blocks to a cluster coordinator, signs them for canonical gossip, or publishes them to the canonical network.
11. **Shadow funding stays private.** Synthetic shadow funding is reproducible for a given cycle and applies only in the opening block of that cycle. It never enters a canonical payload or changes canonical balances.
12. **Anchor-bounded canonical progress.** During an active shadow cycle, canonical inputs cannot advance or replace the private branch. Verified common ancestors up to and including the anchor can still consolidate and finalize normally.
13. **Bounded, verified shadow cycles.** A shadow cycle counts only successive private blocks confirmed by execution at the expected height and hash, pausing private production at its configured limit until reconciliation. Any mismatch, displaced anchor, or private-branch reset outside reconciliation invalidates the cycle before more blocks are built.
14. **Witnessed shadow reconciliation.** Shadow reconciliation succeeds only when the private head still matches its target, a contiguous chain from the anchor to that height is backed by authenticated evidence of the advertised unsafe branch (directly or through a later authenticated descendant), and that reconciled head survives deferred safe-head consolidation. Missing or conflicting evidence or failed execution never counts as success.
15. **One-way isolated takeover.** An isolated sequencer starts private production only after execution sync finishes and its head matches the latest unambiguous canonical unsafe block. For the rest of that run, no pending or new canonical L2 input may change its private forkchoice.
