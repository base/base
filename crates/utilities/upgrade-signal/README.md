# `base-upgrade-signal`

Shared utilities for reading network upgrade activation signals from L1.

The crate reads the L1 `ProtocolVersions` contract and decodes the announced activation timestamps
and the global minimum node protocol version. Metrics are recorded for both startup reads and live
signal changes.

Three graduated rollout modes are supported:

- **metrics-only** — observe signals and record metrics without applying them
- **startup-apply** — pin activation timestamps into the chain spec at node startup
- **runtime-admin** — apply the startup schedule, automatically re-apply changed live L1 schedules
  into `RuntimeUpgradeRegistry`, and expose a manual admin refresh RPC

## Configuration

The shared CLI flags are:

| Flag | Env var | Default | Description |
| ---- | ------- | ------- | ----------- |
| `--upgrade-signal.contract <ADDRESS>` | `BASE_NODE_UPGRADE_SIGNAL_CONTRACT` | chain-dependent (see below) | Enables L1 schedule reads from the `ProtocolVersions` contract or proxy. The full contract-backed upgrade schedule is always read; application depends on the selected mode. |
| `--upgrade-signal.mode <metrics-only\|startup-apply\|runtime-admin>` | `BASE_NODE_UPGRADE_SIGNAL_MODE` | `metrics-only` | Selects whether reads are observation-only, startup-applied, or runtime-applied. |
| `--upgrade-signal.l1-block-tag <finalized\|safe\|latest>` | `BASE_NODE_UPGRADE_SIGNAL_L1_BLOCK_TAG` | `finalized` | Selects the L1 block tag used for contract calls. Also selects the interval between live contract reads: `finalized` 15m, `safe` 6m24s, `latest` 12s. |

`base-consensus`, `base rpc`, and `base sequencer` use the following network defaults:

| Network | L2 chain ID | Contract address |
| ------- | ----------- | ---------------- |
| Base mainnet | `8453` | `0x7480Afc8D99a5c645c247dB5A1e4a4f440e6e095` |
| Base Sepolia | `84532` | `0x15B721B12CF3b0C4400c8a2935A0Ae391c2eF65b` |
| Base zeronet | `763360` | `0x30e172aaC675c9fe5A64792F92C9fD4d3E7cA9Da` |

Explicit CLI or environment contract addresses take precedence. Other chains and standalone
execution nodes have no default contract. These defaults are specific to the dynamic upgrade
reader, not the legacy protocol-versions address in the rollup
config. The mode remains `metrics-only`; select `startup-apply` or `runtime-admin` to apply upgrades.

Execution-side readers also need `--upgrade-signal.l1-rpc` or
`BASE_NODE_UPGRADE_SIGNAL_L1_RPC`. Integrated `base rpc` and `base sequencer` commands derive this
from their consensus `--l1-eth-rpc` by default so execution and consensus read the same L1 source
unless an explicit override is supplied.

## Mode Metric

Execution nodes and consensus rollup nodes expose `base_upgrade_signal_mode_info` with value `1`
for their configured mode, labeled by `layer` (`el` or `cl`) and `mode` (`metrics-only`,
`startup-apply`, `runtime-admin`, or `disabled` when no contract is configured). The execution
recorder prefixes the Prometheus name with `reth_`, including CL metrics in unified nodes.

The gauge is recorded at node startup after recorder installation and remains available on every
scrape, independently of L1 polling or apply outcomes. It describes configuration, not upgrade
readiness. Count recent reporters separately by layer to avoid double-counting unified nodes;
missing telemetry from older or unreachable nodes must not be interpreted as `disabled`.

## Runtime Behavior

All modes with a configured contract start a live observer. The observer polls L1 on an interval
selected by the configured block tag (see the flag table above), matching how often that tag
typically advances. It records the latest schedule metrics and update counters when a
contract-backed signal changes. Read failures are metrics-only failures: they are logged and
counted, but they do not clear the last observed schedule or stop the node.

Every schedule path uses a size-bounded Alloy HTTP provider with a fifteen-second request deadline
by default and a 256 `KiB` maximum response. Consensus readers continue to honor the configured
`--l1.rpc-timeout-ms` as their request deadline. The reader rejects a `getSchedule()` ABI array
declaring more than 256 entries before allocating the decoded vector. Each bounded schedule read
makes up to three attempts on provider failures with capped, jittered exponential backoff. Empty
schedules and decode errors return immediately from that read. Startup retries empty schedules and
provider failures indefinitely at a fixed interval, failing closed, but aborts on decode errors.
Manual refresh returns the error after the bounded read. Live polls make a single attempt and are
dropped immediately when the node's shutdown signal wins its cancellation selection.

`startup-apply` reads and validates the L1 schedule before the node starts serving.
Execution-side callers apply the schedule to the chain spec, consensus-side callers apply it to the
rollup config, and integrated `base` commands apply one startup read to both. Live polling remains
observation-only after startup.

`runtime-admin` includes the startup application path and also auto-applies live changes. On the
first live observation and on each later signal change, the schedule is validated again and applied
to `RuntimeUpgradeRegistry` so fork checks can see contract-sourced activation updates without a
restart. The same mode exposes `admin_refreshUpgradeSignal` for a manual refresh against the
execution or consensus admin RPC when the admin namespace is enabled.

Applying a positive timestamp installs or replaces a runtime activation override. Applying `0`
clears the activation by installing an explicit never-active override for that upgrade.
Protocol-version failures fail the
refresh without mutation. Entries that a specific activation sink does not support are reported as
ignored. Contract schedule entries for upgrades newer than the binary knows do not produce local
activation overrides, while their protocol-version requirements still govern compatibility at activation.

## Protocol Versions

The contract exposes one global `minimumProtocolVersion()` as a packed-semver `uint256`, so this
crate reads it as `U256` and attaches it to every signal in a schedule. The highest byte is the
version-type; for the only defined layout, version-type `0`, the value is
`version-type || reserved || build || major || minor || patch || pre-release`, where `major`,
`minor`, `patch`, and `pre-release` are the low four 32-bit fields, `build` occupies the next 64
bits, and `reserved`/`version-type` occupy the high 64 bits.

Versions are compared by their semver fields rather than as raw integers, via
[`PackedProtocolVersion`](src/version.rs): an unrecognized version-type (`version-type != 0`) sorts
above every version-type-`0` value so an unreadable format is rejected (fail-closed); within
version-type `0` the order is `major`, then `minor`, then `patch`, with a pre-release
(`pre-release != 0`) sorting below its matching final release (`pre-release == 0`); `build` and the
reserved bits are ignored.

The node advertises its supported level with
[`UpgradeSignalDefaults::node_protocol_version()`](src/config/mod.rs), which packs the Cargo
package semver synced from the `GitHub` release tag on release branches. Development `0.0.0` builds
advertise the maximum version-type-`0` version (`pack(u32::MAX, u32::MAX, u32::MAX, 0)`) so contract
minimums do not reject untagged local builds; raw `U256::MAX` is unusable as the sentinel because it
decodes to a pre-release and would rank below its final release. A positive activation signal is
supported when:

- the contract provides a non-zero minimum protocol version
- the signaled minimum protocol version is less than or equal to the node's supported protocol
  version under the semver ordering above

## Upgrade Timestamps

The contract's `getSchedule()` returns one `uint64` activation timestamp per registered upgrade,
ordered by ascending numeric upgrade id. Upgrade names are kept offchain: the node maps schedule
entries onto its known hardfork ladder by registration id, aligning id `0` with the oldest
contract-backed hardfork. This is a positional mapping by id, not a sort by timestamp, so the
timestamps need not be monotonic. Contract entries beyond the ladder belong to upgrades newer than
this binary knows: they do not produce local activation overrides, while any positive activation with
an unsupported minimum protocol version still governs compatibility at activation. Hardforks without
a contract entry produce no signal.

The timestamp semantics are:

- `0` means "no activation is currently scheduled"
- any positive value is an L2 activation timestamp for that upgrade

The crate validates timestamps and protocol versions together. A positive timestamp without a
minimum protocol version is rejected.
