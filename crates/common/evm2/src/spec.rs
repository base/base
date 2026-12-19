//! Base fork schedule for the EVM2 execution type family.

use base_common_chains::BaseUpgradeExt;
use base_common_genesis::{BaseFeature, BaseUpgrade};
use evm2::SpecId;

use crate::BaseForkActivations;

/// A Base fork identifier for EVM2 execution.
///
/// Wraps a Base network [`BaseUpgrade`] and maps it — via [`From<BaseSpecId>`] for [`SpecId`] —
/// to the EVM2 spec whose feature set and gas schedule govern execution at that upgrade. Used
/// as [`BaseEvmTypes::SpecId`](crate::BaseEvmTypes), it keeps the active upgrade recoverable at
/// runtime (`Evm::config_spec_id`) for fork-dependent fee logic, even when several upgrades
/// share one EVM2 spec (e.g. Ecotone and Fjord both map to [`SpecId::CANCUN`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BaseSpecId(BaseUpgrade);

impl BaseSpecId {
    /// Wraps a Base network upgrade.
    pub const fn new(upgrade: BaseUpgrade) -> Self {
        Self(upgrade)
    }

    /// Returns the wrapped Base network upgrade.
    pub const fn upgrade(self) -> BaseUpgrade {
        self.0
    }

    /// Whether this spec includes a behavior, using the execution upgrade ordering.
    pub const fn is_feature_enabled(self, feature: BaseFeature) -> bool {
        self.0.is_feature_enabled(feature)
    }

    /// Resolves the active [`BaseSpecId`] at `timestamp` from a fork schedule.
    pub fn from_timestamp(activations: &impl BaseForkActivations, timestamp: u64) -> Self {
        if activations.is_active_at_timestamp(BaseUpgrade::Zenith, timestamp) {
            return Self(BaseUpgrade::Zenith);
        }
        let upgrade = BaseUpgrade::EXECUTION_VARIANTS
            .into_iter()
            .rev()
            .find(|&upgrade| {
                upgrade == BaseUpgrade::Bedrock
                    || activations.is_active_at_timestamp(upgrade, timestamp)
            })
            .unwrap_or(BaseUpgrade::Bedrock);
        Self(upgrade)
    }
}

impl From<BaseUpgrade> for BaseSpecId {
    fn from(upgrade: BaseUpgrade) -> Self {
        Self(upgrade)
    }
}

impl From<BaseSpecId> for SpecId {
    /// Maps a Base upgrade to the EVM2 spec that governs execution at that upgrade, delegating
    /// to [`BaseUpgradeExt::into_eth_spec`] so there is a single source of truth.
    fn from(spec: BaseSpecId) -> Self {
        spec.0.into_eth_spec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_the_wrapped_upgrade() {
        let spec = BaseSpecId::new(BaseUpgrade::Fjord);
        assert_eq!(spec.upgrade(), BaseUpgrade::Fjord);
        assert_eq!(BaseSpecId::from(BaseUpgrade::Fjord), spec);
    }
}
