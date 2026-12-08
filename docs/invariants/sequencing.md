# Sequencing Invariants

Core safety, soundness, split-brain resistance, and isolation invariants for Base rollup nodes sequencing against L1 across canonical, high-availability, shadow, and isolated operation. Standalone snapshot sequencing is out of scope.

## Chain extension and L1 origins

1. **Schedule-fixed block time.** A sequenced block takes the timestamp prescribed for its height by the active chain schedule, regardless of builder latency or local clock drift.
2. **Current-parent authority.** The sequencer may extend a block canonically only after execution has adopted that exact block as its unsafe head. Once a parent is displaced, its outstanding work cannot obtain new publication authority, and any earlier authorization must settle before a conflicting proposal is authorized.
3. **Verified L1 ancestry.** The sequencer may retain its parent's verified L1 origin or advance to its immediate canonical child in the accepted confirmation view, including all deposits and configuration updates prescribed by that origin. If the required origin is unavailable or contradicts verified ancestry, production may resume only from a revalidated parent or a parent on the recovered canonical branch.
4. **Drift-bounded origin choice.** A subsecond child in the same whole second as its parent retains its parent's L1 origin, even past the drift bound. Otherwise, an origin cannot advance ahead of the child's time. Within the drift bound, an eligible current origin permits production without stalling for a successor. Past the drift bound, retaining that origin requires verifying that its immediate successor is later than the child, and an unknown successor requires waiting.
5. **Mandatory pool exclusion.** Recovery blocks, blocks beyond their selected origin's drift bound, and upgrade activation blocks that forbid user transactions exclude the transaction pool while retaining every protocol-required deposit and system transaction.

## Canonical production authority

6. **Authorized activation.** When high-availability cluster coordination is configured, canonical production may start only under confirmed leadership, including at startup, with an unverifiable check counting as a refusal. Explicit takeover from standby also requires completed execution synchronization, no unresolved catch-up gap or conflict, and an atomic match between the caller's expected head and execution's initialized unsafe head. Startup recovery must wait for required synchronization and never replace a head already authorized for takeover.
7. **Block-specific cluster commitment.** Under cluster coordination, only acceptance of the exact sealed block authorizes its canonical gossip or local unsafe adoption. An unresolved commit may be retried only with that identical sealed block and never authorizes a competing proposal for the same parent and height.
8. **Settled handoff.** Stopping a sequencer immediately halts new production and discards unsealed work. A successful stop returns the settled unsafe head only once no proposal from the stopped tenure can obtain a new commit or change that head. If settlement cannot be established, stop must fail rather than return a handoff head.
9. **Unambiguous standby catch-up.** A standby applying unsafe gossip incrementally extends only a contiguous parent-linked chain without building, committing, or publishing. Conflicting observations at a tracked height block takeover until resolved, while independently established safe progress may supersede stale unsafe observations.

## Private sequencing isolation

10. **Canonical authority stays outside private production.** A shadow or isolated sequencer must never submit a private block for cluster commitment, sign it for canonical gossip, or publish it to the canonical network.
11. **Private funding containment.** Synthetic shadow funding is reproducible for a given cycle and applies only at cycle opening. It must never enter a canonical payload or alter canonical balances.
12. **Anchor-bounded canonical progress.** During a shadow cycle, canonical inputs cannot advance or replace the private branch. Verified common ancestors up to and including the anchor remain eligible for ordinary consolidation and finality.
13. **Bounded, verified shadow progression.** A shadow cycle counts only successive private blocks confirmed by execution at the expected height and hash, suspending private production at its configured limit pending reconciliation. Any mismatch, displaced anchor, or private-branch reset outside reconciliation invalidates the cycle before further production.
14. **Witnessed shadow reconciliation.** Reconciliation succeeds only when the private head still matches its target and a contiguous chain from the anchor to that height is backed by authenticated evidence of the advertised unsafe branch, directly or through a later authenticated descendant, and survives subsequent safe-head consolidation. Missing or conflicting evidence or failed execution never counts as success.
15. **One-way isolated takeover.** An isolated sequencer starts private production only after execution synchronization completes and its head matches the latest unambiguous canonical unsafe observation. For the rest of that run, neither pending nor newly received canonical L2 inputs may alter its private forkchoice.
