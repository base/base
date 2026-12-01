//! Runtime upgrade signal application.

mod refresher;
pub use refresher::UpgradeSignalRefresher;

mod sink;
pub use base_upgrade_signal_types::{
    UpgradeSignalApplyAction, UpgradeSignalApplyChange, UpgradeSignalApplySummary,
};
pub use sink::{RuntimeRegistrySink, UpgradeSignalRuntimeApplier};
