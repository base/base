//! Upgrade readiness report wire types.

use serde::{Deserialize, Serialize};

use crate::UpgradeSignalMode;

/// A node's readiness for the currently scheduled contract-backed upgrades.
///
/// `ready` is the single go/no-go answer an operator (or a fleet-wide rollout script) checks before
/// the upgrade is scheduled on L1. The remaining fields carry the raw inputs so the result is
/// self-explanatory without a second query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeReadiness {
    /// Whether this node is ready.
    ///
    /// When a caller-supplied target version was supplied, this is a pure binary-support check: does
    /// this node's version satisfy the target, independent of mode.
    ///
    /// Otherwise it reflects whether the node will actually follow the upgrades currently scheduled
    /// on L1, which requires both that the node's [`mode`](Self::mode) applies the live schedule
    /// *and* that the schedule passes the same validation the apply path runs (every activation has
    /// a supported, well-formed minimum version). A `false` here is therefore always actionable —
    /// see [`reason`](Self::reason). An empty read is *not* treated as vacuously ready: an
    /// append-only contract always carries at least the oldest upgrade, so an empty schedule signals
    /// a misconfigured, uninitialized, or unreachable contract and is reported unready.
    pub ready: bool,
    /// This node's advertised protocol version, rendered as `major.minor.patch` semver.
    pub node_protocol_version: String,
    /// This node's upgrade-signal mode, which determines whether it applies the live L1 schedule.
    ///
    /// Only [`UpgradeSignalMode::RuntimeAdmin`] tracks and applies the schedule after startup, so
    /// for the other modes the on-chain schedule below is reported for visibility but the node will
    /// not follow a live change to it (reflected in `ready`).
    pub mode: UpgradeSignalMode,
    /// When `ready` is `false`, a human-readable explanation: an unsupported node version, a
    /// malformed on-chain schedule, or a mode that does not apply the live schedule. `None` when
    /// ready.
    pub reason: Option<String>,
    /// L1 block number the schedule was read at, or `None` when the contract has no schedule yet.
    pub l1_block_number: Option<u64>,
    /// Per-upgrade readiness for every activation currently scheduled on L1 (cleared/unscheduled
    /// entries are omitted).
    pub upgrades: Vec<UpgradeReadinessEntry>,
}

/// A node's readiness for one scheduled contract-backed upgrade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeReadinessEntry {
    /// Contract upgrade identifier (e.g. `azul`).
    pub upgrade_id: String,
    /// Minimum node protocol version this upgrade requires on L1, rendered as `major.minor.patch`.
    pub required_protocol_version: String,
    /// L2 activation timestamp announced on L1.
    pub activation_timestamp: u64,
    /// Whether this node's advertised version satisfies the required minimum.
    ///
    /// This is the pure version comparison, independent of the activation timing, so it stays
    /// meaningful the instant a minimum is published — even before an activation timestamp is set.
    pub supported: bool,
    /// Whether this scheduled signal is malformed: it has an activation timestamp but no minimum
    /// protocol version (see `UpgradeSignalConfig::validate_signal_has_protocol_version`).
    ///
    /// The node would refuse to apply such a schedule, so a malformed entry makes the overall report
    /// unready even though its zero minimum version compares as trivially `supported`.
    pub malformed: bool,
    /// Whether the node would fail closed (halt) for this upgrade right now: its mode applies the
    /// live schedule, it is unsupported, *and* the activation is within the halt lead window (or
    /// already past). This tracks the node's real halt decision exactly — so it stays `false` in a
    /// mode that never halts live, and otherwise only becomes `true` as an unsupported upgrade nears
    /// activation.
    pub would_halt: bool,
}
