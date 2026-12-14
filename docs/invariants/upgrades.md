# Upgrade Invariants

These rules govern how Base nodes interpret upgrade schedules, enforce protocol version requirements, and process blocks across an activation.

## Schedule identity and history

1. **Stable registration positions**: An upgrade has the same registration position in the on-chain schedule and in proof schedule commitments across releases. New registrations append to the schedule. Existing positions are never renumbered or reused.
2. **Execution revision precedence**: An execution revision must not activate before or without its prerequisite execution revisions. When block time selects the execution revision, the highest active revision governs the block and includes its prerequisite execution rules. Selecting an execution revision does not activate optional or derivation-only upgrades that are scheduled independently.
3. **Finalized history**: A schedule update must not retroactively activate, move, or cancel an upgrade in finalized L2 history. Replaying a finalized block must apply the same rules as before the update.
4. **Explicit dates and cancellations**: An adopted on-chain entry overrides the local activation date. A zero timestamp cancels the explicit date without activating the upgrade at genesis or restoring a local default. An entry absent from the adopted schedule supplies no override.

## Signal authority and schedule adoption

5. **Authoritative L1 snapshot**: On-chain activation times and protocol version requirements must come from the chain's configured signal contract at a single L1 block hash selected by the node's L1 read policy. The contract can override only contract-backed upgrades, never non-contract-backed or genesis-only upgrades, and its overrides apply only to that chain. Observing a signal without enforcing it authorizes neither a rule change nor a halt.
6. **Atomic replacement per chain**: A node validates the full schedule before replacing that chain's overrides as a set. Failed, empty, oversized, or malformed reads leave the previous set intact. Unknown trailing positions do not become local overrides. A stale or superseded read must not overwrite a newer adopted snapshot. Adopting a newer valid schedule that is shorter, such as after an L1 reorganization under a non-finalized read policy, must replace the whole override set so dropped entries do not linger.
7. **One schedule per block**: A node must use one effective schedule throughout the production or validation of a block. When on-chain signals are authoritative, a node may run without adopting the authoritative schedule and rely on local defaults instead only if it can establish that those local rules match the authoritative rules for that block.

## Protocol version requirements

8. **Protocol version ordering**: Compatibility follows the protocol's version ordering, not the numeric order of encoded values. A node cannot satisfy a requirement whose version format it does not recognize.
9. **Compatibility at activation**: Whenever a node's configured enforcement mode enforces an authoritative version requirement, at startup or on live updates when live enforcement is enabled, the node must not accept or produce a block at or after that activation while the requirement exceeds its support. This holds even if the activation is at an unknown trailing position. When live enforcement is enabled, the node must recheck compatibility whenever the requirement changes, even if the date does not, and a failed or empty read does not withdraw or postpone an established requirement.
10. **Valid grounds for an incompatibility halt**: A positive activation timestamp without a nonzero minimum protocol version is malformed. Malformed data does not change adopted rules and is not grounds to halt an already running node for incompatibility. A cancelled activation imposes no version requirement of its own.

## Block rules and activation transitions

11. **Agreement on block validity and effects**: For the same chain, block, and effective schedule, derivation and execution must agree on the shared rules that determine the block's validity and effects. Execution applies the EVM rules prescribed by the selected revision. A derivation-only upgrade does not select an execution revision.
12. **Valid activation parameters**: At startup and on later schedule updates, a node may adopt an activation only if the chain parameters required by that upgrade are present and valid.
13. **Block-time activation**: A timestamp gate is active at or after its activation time according to the protocol-designated block timestamp, not the wall clock. An action prescribed for the activation boundary runs only on the non-genesis block where the gate is active and was inactive on its actual parent.
14. **Transition block execution**: A transition block must contain the prescribed upgrade deposits with their exact bytes and positions and exclude transactions forbidden on that block. Pre-transaction state changes run in their prescribed order. Each system call must use a format the target contract supports when the call executes.
15. **Durable state migrations**: A migration governed by a state marker applies only while the upgrade is active and its required state conditions hold. If those required state conditions do not hold before completion, block execution must fail rather than silently skipping the migration. Once the marker records completion, later blocks must not repeat the migration or overwrite subsequent governance changes.
16. **Continuous block intervals**: When the L2 block interval changes, the first slot on the old schedule at or after activation anchors the new interval. Earlier blocks keep their timestamps, and later blocks advance from that slot at the new interval. Validation selects the applicable interval by block number, not by the timestamp the block claims.
