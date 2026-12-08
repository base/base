# Upgrade Invariants

Core security, soundness, and consensus invariants for Base's upgrade schedule, on-chain upgrade signaling, version gating, and activation transitions.

## Schedule identity, ordering, and history

1. **Append-only upgrade positions**: In on-chain schedules and proof schedule commitments, contract-backed upgrades are identified by fixed, append-only registration position across releases. Positions are never renumbered or reused, and unknown trailing entries must never shift or overwrite known positions.
2. **Ordered execution ladder**: Once execution revisions are selected by time, the highest active revision takes precedence, and all rules it requires must be active by then. An independent rule does not activate just because an upgrade registered after it is active. Optional upgrades may remain unscheduled.
3. **Immutable finalized history**: A schedule update must never retroactively activate, move, or clear an upgrade across finalized L2 history. Replaying any finalized block after an update must apply the exact same protocol rules.
4. **Clear distinction between cancelled, absent, and genesis states**: A zero timestamp in the on-chain schedule cancels the upgrade's explicit activation date. It does not mean active at genesis and does not restore a local default date. If the adopted schedule has no entry for an upgrade, it supplies no override for that upgrade.
5. **Non-contract upgrades stay isolated**: Upgrades outside the contract-backed schedule, such as block-number-activated upgrades or genesis-configurable experimental gates, can never be scheduled, moved, or cleared through on-chain upgrade signals.

## On-chain signal authority and atomic adoption

6. **Single-block L1 snapshot**: A node's dynamic schedule, including its activation timestamps and global minimum protocol version, must be read from the chain's configured signal contract at one L1 block hash chosen under the node's L1 block policy.
7. **Empty or malformed reads change nothing**: Empty, oversized, or malformed L1 schedule responses must never alter or clear local overrides. A node that adopts the on-chain schedule at startup must read a valid, non-empty schedule before starting.
8. **Atomic, monotonic replacement**: A node checks the response before adopting any change and replaces the overrides for that chain together or keeps the previous set, without affecting other chains. Unknown trailing entries do not become local overrides. A schedule from a lower L1 block height cannot replace one the node has already adopted, including at startup. Observing a signal alone never authorizes a schedule change or a halt.

## Version compatibility and fail-closed safety

9. **Semantic version ordering and unknown layouts**: A node never treats an unknown protocol-version layout as supported. For recognized layouts, compatibility follows major, minor, patch, and prerelease order, with a final release ranking above its prereleases and build metadata or reserved bits ignored.
10. **Stop before unsupported activations**: A node that adopts schedules only at startup must not start with a scheduled activation it cannot support. A node that follows live updates may start without adopting an unsupported schedule only when it still enforces every already-active upgrade and the unsupported activation is still far enough away to stop safely, and must refuse to start once that activation is imminent or overdue. It must recheck support whenever the required version changes and stop before processing a block that needs an unsupported version. A failed or empty read never withdraws an earlier warning or postpones the stop.
11. **Malformed governance signals do not halt healthy nodes**: A schedule that sets an activation without a non-zero global minimum protocol version is malformed and rejected without halting an otherwise healthy live node. Explicit cancellations impose no protocol-version requirement of their own.

## Cross-layer consistency and activation transitions

12. **Consensus and execution agree on rules**: For the same chain, block, and adopted schedule, consensus and execution must agree on every shared protocol rule, with adopted explicit activations or clears overriding local defaults. Any underlying EVM revision tied to a Base upgrade activates at that exact upgrade boundary, and derivation-only upgrades never change the execution revision.
13. **Missing prerequisites block adoption**: A node must never adopt an upgrade, at startup or at runtime, when required chain parameters for that upgrade are missing or invalid.
14. **Block-time, single-shot transitions**: Timestamp-gated upgrades activate inclusively at the protocol-designated block timestamp, never by wall-clock time. One-time L2 boundary transitions run only on the single block where the upgrade is active and was inactive on its actual parent, never on genesis or any block whose parent already had it active.
15. **Fixed upgrade payloads and transition rules**: Every node must include the prescribed upgrade deposits with the same contents and in the same order. Before executing transactions, every node must apply the prescribed state transitions in order and respect any conditions on existing state. Any L1 attributes deposit running before those upgrade deposits must use a format the system contract already supports at that point in the block.
16. **Continuous block-interval transitions**: When an upgrade changes the L2 block interval, the old interval sets the first transition block at or after the activation timestamp without retiming earlier blocks. Later blocks advance deterministically from that boundary at the new interval.
