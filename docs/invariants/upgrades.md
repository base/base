# Upgrade Invariants

Core security, soundness, and consensus-consistency invariants for Base's protocol upgrade schedule, dynamic on-chain upgrade signaling, version compatibility gating, and activation transitions.

## Schedule identity, ordering, and history

1. **Append-only positional upgrade identity.** In on-chain schedules and schedule commitments, contract-backed upgrades are mapped strictly by fixed, append-only registration position across releases; positions are never renumbered or reused, and unknown trailing entries must never shift or overwrite known positions.
2. **Ordered upgrade ladder activation.** Along the execution upgrade ladder, the effective revision at a block time is the highest active revision in ladder order, and a scheduled execution upgrade must not activate before or without its prerequisites; where a later upgrade implies an earlier rule, that rule activates with it, whereas independent gates do not inherit activation by registration position and optional non-execution or trailing upgrades may remain unscheduled.
3. **Immutable finalized history.** No schedule update may retroactively activate, reschedule, or clear an upgrade across already-finalized L2 history; replaying any finalized block after an update must select the exact same protocol rules.
4. **Distinct unscheduled, cancelled, and genesis states.** An explicit on-chain clear overrides the locally configured timestamp with no explicit activation rather than activating the upgrade at genesis or falling back to compiled defaults; an upgrade absent from the adopted schedule contributes no override.
5. **Isolation of non-contract-backed upgrades.** Upgrades outside the contract-backed schedule—such as block-number-activated upgrades or genesis-only experimental gates—can never be scheduled, moved, or cleared through on-chain upgrade signals.

## On-chain signal authority and atomic adoption

6. **Single-snapshot L1 authority.** A node's authoritative dynamic schedule—its activation entries and global minimum protocol version—comes from the chain's configured signal contract read together at one L1 block hash selected under the node's configured L1 block policy.
7. **Non-authoritative empty or malformed schedules.** Empty, oversized, or malformed schedule responses from L1 never alter or clear local overrides; nodes adopting the on-chain schedule at startup must obtain an authoritative non-empty schedule before starting.
8. **Atomic, monotonic schedule replacement.** Adopting a live schedule validates the full schedule before mutating state and replaces that chain's dynamic overrides atomically without affecting other chains; any validation failure leaves prior overrides intact, and an observation from a lower L1 block height never displaces a newer adopted schedule.

## Version compatibility and fail-closed safety

9. **Semantic version ordering and fail-closed layouts.** A node cannot satisfy a minimum protocol version in a layout it does not understand; for a recognized layout, compatibility follows major, minor, patch, and prerelease precedence (with a final release strictly above its prereleases, ignoring build metadata and reserved fields).
10. **Fail-closed halt before unsupported activations.** A node adopting on-chain upgrade schedules must refuse to start on an unsupported activation, and a node adopting live schedule updates must stop before processing any block governed by an observed activation it cannot support—re-evaluating compatibility whenever the required protocol version changes even if timestamps do not; once an impending unsupported activation is observed, a subsequent failed or empty L1 reread never withdraws it.
11. **Malformed governance signals do not halt healthy nodes.** A schedule announcing a scheduled activation without a non-zero global minimum protocol version is malformed and rejected without halting an otherwise healthy live node, whereas explicit cancellations carry no version requirement so older nodes can still adopt them.

## Cross-layer consistency and activation transitions

12. **Cross-layer schedule and revision agreement.** For the same chain, block, and adopted schedule, consensus and execution must agree on every shared protocol rule (with adopted explicit activations or clears superseding local defaults); any underlying EVM execution revision carried by a Base upgrade binds to that exact upgrade boundary, and derivation-only upgrades never shift execution revisions.
13. **Prerequisites gate adoption.** A node must not adopt—at startup or at runtime—an upgrade activation whose rules depend on chain parameters that are missing or invalid.
14. **Protocol-time, single-shot activation boundaries.** Timestamp-gated upgrades activate inclusively at the protocol-designated block timestamp rather than wall-clock time, and one-time L2 boundary transitions fire solely on the single block where the upgrade is active and was inactive for its actual parent—never on genesis or any block whose parent already has the upgrade active.
15. **Fixed upgrade payloads and transition compatibility.** When one or more upgrades prescribe deposit transactions or pre-execution state transitions for a transition block, the protocol fixes their contents and relative order regardless of when the upgrade activates, and any L1 attributes deposit executing before those upgrade deposits must use a format already supported by the system contract at that point in the block.
16. **Continuous block-cadence transitions.** When an upgrade changes the L2 block interval, the old interval determines the first eligible transition block at or after the activation timestamp without retiming earlier blocks, and subsequent blocks advance deterministically from that boundary at the new interval.
