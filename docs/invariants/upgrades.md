# Upgrade Invariants

Core security, soundness, and consensus invariants for Base's upgrade schedule, on-chain upgrade signaling, version gating, and activation transitions.

## Schedule identity, ordering, and history

1. **Append-only upgrade positions.** In on-chain schedules and proof schedule commitments, contract-backed upgrades are identified by fixed, append-only registration position across releases. Positions are never renumbered or reused, and unknown trailing entries must never shift or overwrite known positions.
2. **Ordered execution ladder.** Along the execution upgrade ladder, the active revision at a block time is the highest active revision in ladder order, and a scheduled execution upgrade must not activate before or without its prerequisites. Where a later upgrade implies an earlier rule, that rule activates with it. Independent gates do not inherit activation by registration order, and optional non-execution or trailing future upgrades may stay unscheduled.
3. **Immutable finalized history.** A schedule update must never retroactively activate, move, or clear an upgrade across finalized L2 history. Replaying any finalized block after an update must apply the exact same protocol rules.
4. **Clear distinction between cancelled, absent, and genesis states.** An explicit on-chain clear removes the upgrade's activation override rather than activating it at genesis or falling back to compiled chain defaults. An upgrade missing from the adopted schedule adds no override.
5. **Non-contract upgrades stay isolated.** Upgrades outside the contract-backed schedule, such as block-number-activated upgrades or genesis-only experimental gates, can never be scheduled, moved, or cleared through on-chain upgrade signals.

## On-chain signal authority and atomic adoption

6. **Single-block L1 snapshot.** A node's dynamic schedule, including its activation timestamps and global minimum protocol version, must be read from the chain's configured signal contract at one L1 block hash chosen under the node's L1 block policy.
7. **Empty or malformed reads change nothing.** Empty, oversized, or malformed L1 schedule responses must never alter or clear local overrides. A node that adopts the on-chain schedule at startup must read a valid, non-empty schedule before starting.
8. **Atomic, monotonic replacement.** Before changing local state, a node validates the entire fetched schedule and replaces that chain's dynamic overrides in one atomic step without affecting other chains. Any validation error leaves prior overrides intact, and a read from an older L1 block height never replaces a newer adopted schedule.

## Version compatibility and fail-closed safety

9. **Semantic version ordering and unknown layouts.** A node never treats an unknown protocol-version layout as supported. For recognized layouts, compatibility follows major, minor, patch, and prerelease order, with a final release ranking above its prereleases and build metadata or reserved bits ignored.
10. **Stop before unsupported activations.** A node adopting on-chain schedules must refuse to start on an unsupported activation. A node adopting live updates must stop before processing any block governed by an observed activation it does not support, re-checking compatibility whenever the required protocol version changes even if timestamps did not. Once an upcoming unsupported activation is observed, a later failed or empty L1 read never cancels the stop.
11. **Malformed governance signals do not halt healthy nodes.** A schedule that sets an activation without a non-zero global minimum protocol version is malformed and rejected without halting an otherwise healthy live node. Explicit cancellations impose no protocol-version requirement of their own.

## Cross-layer consistency and activation transitions

12. **Consensus and execution agree on rules.** For the same chain, block, and adopted schedule, consensus and execution must agree on every shared protocol rule, with adopted explicit activations or clears overriding local defaults. Any underlying EVM revision tied to a Base upgrade activates at that exact upgrade boundary, and derivation-only upgrades never change the execution revision.
13. **Missing prerequisites block adoption.** A node must never adopt an upgrade, at startup or at runtime, when required chain parameters for that upgrade are missing or invalid.
14. **Block-time, single-shot transitions.** Timestamp-gated upgrades activate inclusively at the protocol-designated block timestamp, never by wall-clock time. One-time L2 boundary transitions run only on the single block where the upgrade is active and was inactive on its actual parent, never on genesis or any block whose parent already had it active.
15. **Fixed upgrade payloads and transition compatibility.** When upgrades specify deposit transactions or pre-execution state transitions for a transition block, the protocol fixes their exact contents and relative order regardless of activation time. Any L1 attributes deposit running before those upgrade deposits must use a format the system contract already supports at that point in the block.
16. **Continuous block-interval transitions.** When an upgrade changes the L2 block interval, the old interval sets the first transition block at or after the activation timestamp without retiming earlier blocks. Later blocks advance deterministically from that boundary at the new interval.
