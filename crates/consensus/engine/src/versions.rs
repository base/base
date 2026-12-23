//! Engine API version selection based on Base upgrade activations.
//!
//! Automatically selects the appropriate Engine API method versions based on
//! the rollup configuration and block timestamps. Different Base upgrades
//! require different Engine API versions to support new features.
//!
//! # Version Mapping
//!
//! - **Bedrock, Canyon, Delta** → V2 methods
//! - **Ecotone (Cancun)** → V3 methods
//! - **Isthmus, Jovian** → V4 methods
//! - **Base Azul (Osaka)** → `getPayloadV5`, `newPayloadV4`
//!
//! Adapted from the [reference node version providers](https://github.com/ethereum-optimism/optimism/blob/develop/op-node/rollup/types.go#L546).

use base_common_genesis::{BaseFeature, RollupConfig};

/// Engine API version for `engine_forkchoiceUpdated` method calls.
///
/// Selects between V2 and V3 based on upgrade activation. V3 is required
/// for Ecotone/Cancun and later upgrades to support new consensus features.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineForkchoiceVersion {
    /// Version 2: Used for Bedrock, Canyon, and Delta upgrades.
    V2,
    /// Version 3: Required for Ecotone/Cancun and later upgrades.
    V3,
}

impl EngineForkchoiceVersion {
    /// Returns the appropriate [`EngineForkchoiceVersion`] for the chain at the given attributes.
    ///
    /// Uses the [`RollupConfig`] to check which upgrade is active at the given timestamp.
    pub fn from_cfg(cfg: &RollupConfig, timestamp: u64) -> Self {
        if cfg.is_feature_active_cascading(BaseFeature::EngineApiV3, timestamp) {
            // Cancun+
            Self::V3
        } else {
            // Bedrock, Canyon, Delta
            Self::V2
        }
    }
}

/// Engine API version for `engine_newPayload` method calls.
///
/// Progressive version selection based on upgrade activation:
/// - V2: Basic payload processing
/// - V3: Adds Cancun/Ecotone support
/// - V4: Adds Isthmus upgrade support (also used for Jovian and Base Azul)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineNewPayloadVersion {
    /// Version 2: Basic payload processing for early upgrades.
    V2,
    /// Version 3: Adds Cancun/Ecotone consensus features.
    V3,
    /// Version 4: Adds Isthmus upgrade support.
    V4,
}

impl EngineNewPayloadVersion {
    /// Returns the appropriate [`EngineNewPayloadVersion`] for the chain at the given timestamp.
    ///
    /// Uses the [`RollupConfig`] to check which upgrade is active at the given timestamp.
    pub fn from_cfg(cfg: &RollupConfig, timestamp: u64) -> Self {
        if cfg.is_feature_active_cascading(BaseFeature::EngineApiV4, timestamp) {
            Self::V4
        } else if cfg.is_feature_active_cascading(BaseFeature::EngineApiV3, timestamp) {
            // Cancun
            Self::V3
        } else {
            Self::V2
        }
    }
}

/// Engine API version for `engine_getPayload` method calls.
///
/// Matches the payload version used for retrieval with the version
/// used during payload construction, ensuring API compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineGetPayloadVersion {
    /// Version 2: Basic payload retrieval.
    V2,
    /// Version 3: Enhanced payload data for Cancun/Ecotone.
    V3,
    /// Version 4: Extended payload format for Isthmus.
    V4,
    /// Version 5: Osaka payload retrieval for Base Azul.
    V5,
}

impl EngineGetPayloadVersion {
    /// Returns the appropriate [`EngineGetPayloadVersion`] for the chain at the given timestamp.
    ///
    /// Uses the [`RollupConfig`] to check which upgrade is active at the given timestamp.
    pub fn from_cfg(cfg: &RollupConfig, timestamp: u64) -> Self {
        if cfg.is_feature_active_cascading(BaseFeature::EngineApiV5, timestamp) {
            Self::V5
        } else if cfg.is_feature_active_cascading(BaseFeature::EngineApiV4, timestamp) {
            Self::V4
        } else if cfg.is_feature_active_cascading(BaseFeature::EngineApiV3, timestamp) {
            // Cancun
            Self::V3
        } else {
            Self::V2
        }
    }
}

#[cfg(test)]
mod tests {
    use base_common_genesis::{BaseUpgradeConfig, UpgradeConfig};

    use super::*;

    fn test_rollup_config() -> RollupConfig {
        RollupConfig {
            upgrades: UpgradeConfig {
                ecotone_time: Some(20),
                jovian_time: Some(30),
                base: BaseUpgradeConfig {
                    azul: Some(40),
                    beryl: Some(50),
                    cobalt: Some(60),
                    denim: None,
                    everest: None,
                    zenith: None,
                    deferred_state_root: None,
                },
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn get_payload_version_uses_v2_before_ecotone() {
        assert_eq!(
            EngineGetPayloadVersion::from_cfg(&test_rollup_config(), 10),
            EngineGetPayloadVersion::V2
        );
    }

    #[test]
    fn get_payload_version_uses_v3_for_ecotone() {
        assert_eq!(
            EngineGetPayloadVersion::from_cfg(&test_rollup_config(), 25),
            EngineGetPayloadVersion::V3
        );
    }

    #[test]
    fn get_payload_version_uses_v4_for_jovian_before_azul() {
        assert_eq!(
            EngineGetPayloadVersion::from_cfg(&test_rollup_config(), 35),
            EngineGetPayloadVersion::V4
        );
    }

    #[test]
    fn get_payload_version_uses_v5_for_azul() {
        assert_eq!(
            EngineGetPayloadVersion::from_cfg(&test_rollup_config(), 45),
            EngineGetPayloadVersion::V5
        );
    }
}
