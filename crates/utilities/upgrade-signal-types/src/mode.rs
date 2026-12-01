//! Upgrade signal rollout modes.

/// Controls which local schedule mutation paths are enabled for the L1 upgrade signal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum UpgradeSignalMode {
    /// Do not mutate local upgrade schedules; live L1 metrics are still observed.
    #[default]
    MetricsOnly,
    /// Apply the L1 signal once before startup; live polling remains metrics-only.
    StartupApply,
    /// Apply the L1 signal before startup, automatically re-apply observed live L1 changes,
    /// and expose manual runtime admin refresh.
    RuntimeAdmin,
}

impl UpgradeSignalMode {
    /// Returns true if this mode applies the schedule before node startup.
    pub const fn applies_at_startup(self) -> bool {
        matches!(self, Self::StartupApply | Self::RuntimeAdmin)
    }

    /// Returns true if this mode allows manual runtime schedule refresh.
    ///
    /// This is also the predicate for whether the mode applies live L1 schedule changes after
    /// startup (and fails closed on an unsupportable one): only [`Self::RuntimeAdmin`] tracks the
    /// schedule live, so the other modes observe it for metrics but never apply or halt on a change
    /// seen after startup. Upgrade-readiness reporting relies on this to avoid claiming a node will
    /// follow the current L1 schedule when its mode never will.
    pub const fn allows_runtime_admin(self) -> bool {
        matches!(self, Self::RuntimeAdmin)
    }
}
