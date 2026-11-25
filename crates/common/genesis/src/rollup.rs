//! Rollup Config Types

use core::num::NonZeroU64;

use alloy_chains::Chain;
use alloy_hardforks::{EthereumHardfork, EthereumHardforks, ForkCondition};
use alloy_primitives::Address;

use crate::{
    BaseFeature, BaseUpgrade, ChainGenesis, DenimTimestampSchedule, FeeConfig,
    RuntimeUpgradeRegistry, UpgradeActivation, UpgradeActivationSink, UpgradeConfig,
};

/// The Rollup configuration.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct RollupConfig {
    /// The genesis state of the rollup.
    pub genesis: ChainGenesis,
    /// The block time of the L2, in seconds.
    pub block_time: u64,
    /// Sequencer batches may not be more than `MaxSequencerDrift` seconds after
    /// the L1 timestamp of the sequencing window end.
    ///
    /// Note: When L1 has many 1 second consecutive blocks, and L2 grows at fixed 2 seconds,
    /// the L2 time may still grow beyond this difference.
    ///
    /// Note: After the Fjord hardfork, this value becomes a constant of `1800`, and after the
    /// Denim hardfork a constant of `21600`.
    pub max_sequencer_drift: u64,
    /// The sequencer window size.
    pub seq_window_size: u64,
    /// Number of L1 blocks between when a channel can be opened and when it can be closed.
    pub channel_timeout: u64,
    /// The channel timeout after the Granite hardfork.
    #[cfg_attr(
        feature = "serde",
        serde(default = "RollupConfig::default_granite_channel_timeout")
    )]
    pub granite_channel_timeout: u64,
    /// The L1 chain ID
    pub l1_chain_id: u64,
    /// The L2 chain ID
    #[cfg_attr(
        feature = "serde",
        serde(serialize_with = "chain_id_as_u64", deserialize_with = "chain_id_from_u64")
    )]
    pub l2_chain_id: Chain,
    /// Upgrade timestamps.
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub upgrades: UpgradeConfig,
    /// `batch_inbox_address` is the L1 address that batches are sent to.
    pub batch_inbox_address: Address,
    /// `deposit_contract_address` is the L1 address that deposits are sent to.
    pub deposit_contract_address: Address,
    /// `l1_system_config_address` is the L1 address that the system config is stored at.
    pub l1_system_config_address: Address,
    /// `protocol_versions_address` is the L1 address that the protocol versions are stored at.
    pub protocol_versions_address: Address,
    /// `blobs_enabled_l1_timestamp` is the timestamp to start reading blobs as a batch data
    /// source. Optional.
    #[cfg_attr(
        feature = "serde",
        serde(rename = "blobs_data", skip_serializing_if = "Option::is_none")
    )]
    pub blobs_enabled_l1_timestamp: Option<u64>,
    /// `chain_op_config` is the chain-specific EIP1559 config for the rollup.
    #[cfg_attr(feature = "serde", serde(default = "FeeConfig::base_mainnet"))]
    pub chain_op_config: FeeConfig,
}

#[cfg(feature = "arbitrary")]
impl<'a> arbitrary::Arbitrary<'a> for RollupConfig {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self {
            genesis: ChainGenesis::arbitrary(u)?,
            block_time: u.arbitrary()?,
            max_sequencer_drift: u.arbitrary()?,
            seq_window_size: u.arbitrary()?,
            channel_timeout: u.arbitrary()?,
            granite_channel_timeout: u.arbitrary()?,
            l1_chain_id: u.arbitrary()?,
            l2_chain_id: u.arbitrary()?,
            upgrades: UpgradeConfig::arbitrary(u)?,
            batch_inbox_address: Address::arbitrary(u)?,
            deposit_contract_address: Address::arbitrary(u)?,
            l1_system_config_address: Address::arbitrary(u)?,
            protocol_versions_address: Address::arbitrary(u)?,
            blobs_enabled_l1_timestamp: Option::<u64>::arbitrary(u)?,
            chain_op_config: FeeConfig::base_mainnet(),
        })
    }
}

// Need to manually implement Default because [`BaseFeeParams`] has no Default impl.
impl Default for RollupConfig {
    fn default() -> Self {
        Self {
            genesis: ChainGenesis::default(),
            block_time: 0,
            max_sequencer_drift: 0,
            seq_window_size: 0,
            channel_timeout: 0,
            granite_channel_timeout: Self::GRANITE_CHANNEL_TIMEOUT,
            l1_chain_id: 0,
            l2_chain_id: Chain::from_id(0),
            upgrades: UpgradeConfig::default(),
            batch_inbox_address: Address::ZERO,
            deposit_contract_address: Address::ZERO,
            l1_system_config_address: Address::ZERO,
            protocol_versions_address: Address::ZERO,
            blobs_enabled_l1_timestamp: None,
            chain_op_config: FeeConfig::base_mainnet(),
        }
    }
}

impl EthereumHardforks for RollupConfig {
    fn ethereum_fork_activation(&self, fork: EthereumHardfork) -> ForkCondition {
        // Helper: cascade through the Base upgrade chain, returning the first set timestamp.
        let cascade = |starting: &[Option<u64>]| -> ForkCondition {
            if let Some(ts) = starting.iter().flatten().next() {
                return ForkCondition::Timestamp(*ts);
            }
            ForkCondition::Never
        };

        if fork <= EthereumHardfork::Berlin {
            // Pre-Bedrock Ethereum forks all activate at block 0 on Base chains.
            ForkCondition::Block(0)
        } else if fork <= EthereumHardfork::Paris {
            // Bedrock activates everything from London through Paris at block 0.
            ForkCondition::Block(0)
        } else if fork <= EthereumHardfork::Shanghai {
            // Canyon activates Shanghai; cascade through later Base upgrades if unset.
            cascade(&[
                self.upgrade_activation_timestamp(BaseUpgrade::Canyon),
                self.upgrade_activation_timestamp(BaseUpgrade::Ecotone),
                self.upgrade_activation_timestamp(BaseUpgrade::Fjord),
                self.upgrade_activation_timestamp(BaseUpgrade::Granite),
                self.upgrade_activation_timestamp(BaseUpgrade::Holocene),
                self.upgrade_activation_timestamp(BaseUpgrade::Isthmus),
                self.upgrade_activation_timestamp(BaseUpgrade::Jovian),
            ])
        } else if fork <= EthereumHardfork::Cancun {
            // Ecotone activates Cancun; cascade through later Base upgrades if unset.
            cascade(&[
                self.upgrade_activation_timestamp(BaseUpgrade::Ecotone),
                self.upgrade_activation_timestamp(BaseUpgrade::Fjord),
                self.upgrade_activation_timestamp(BaseUpgrade::Granite),
                self.upgrade_activation_timestamp(BaseUpgrade::Holocene),
                self.upgrade_activation_timestamp(BaseUpgrade::Isthmus),
                self.upgrade_activation_timestamp(BaseUpgrade::Jovian),
            ])
        } else if fork <= EthereumHardfork::Prague {
            // Isthmus activates Prague; cascade through later Base upgrades if unset.
            cascade(&[
                self.upgrade_activation_timestamp(BaseUpgrade::Isthmus),
                self.upgrade_activation_timestamp(BaseUpgrade::Jovian),
            ])
        } else if fork <= EthereumHardfork::Osaka {
            self.upgrade_activation_timestamp(BaseUpgrade::Azul)
                .map(ForkCondition::Timestamp)
                .unwrap_or(ForkCondition::Never)
        } else {
            ForkCondition::Never
        }
    }
}

macro_rules! rollup_fork_methods {
    ($(
        $active:ident,
        $first:ident,
        [$($timestamp:tt)+],
        $name:literal
        $(, implies $next:ident)?;
    )*) => {
        $(
            #[doc = concat!("Returns true if ", $name, " is active at the given timestamp.")]
            pub fn $active(&self, timestamp: u64) -> bool {
                self.$($timestamp)+.is_some_and(|t| timestamp >= t) $(|| self.$next(timestamp))?
            }

            #[doc = concat!(
                "Returns true if the block at `timestamp` is the first ",
                $name,
                " block when compared against the parent timestamp.",
            )]
            pub fn $first(&self, timestamp: u64, parent_timestamp: u64) -> bool {
                self.$active(timestamp) && !self.$active(parent_timestamp)
            }
        )*
    };
}

impl RollupConfig {
    /// Whether a behavior is active under this rollup's historical schedule semantics.
    ///
    /// Earlier upgrades through Isthmus are implied by later configured upgrades even when
    /// their own explicit timestamp lies in the future. Base-specific upgrades do not cascade.
    pub fn is_feature_active_cascading(&self, feature: BaseFeature, timestamp: u64) -> bool {
        match feature.activation_upgrade() {
            BaseUpgrade::Bedrock => true,
            BaseUpgrade::Regolith => self.is_regolith_active(timestamp),
            BaseUpgrade::Canyon => self.is_canyon_active(timestamp),
            BaseUpgrade::Delta => self.is_delta_active(timestamp),
            BaseUpgrade::Ecotone => self.is_ecotone_active(timestamp),
            BaseUpgrade::Fjord => self.is_fjord_active(timestamp),
            BaseUpgrade::Granite => self.is_granite_active(timestamp),
            BaseUpgrade::Holocene => self.is_holocene_active(timestamp),
            BaseUpgrade::PectraBlobSchedule => self.is_pectra_blob_schedule_active(timestamp),
            BaseUpgrade::Isthmus => self.is_isthmus_active(timestamp),
            BaseUpgrade::Jovian => self.is_jovian_active(timestamp),
            BaseUpgrade::Azul => self.is_base_azul_active(timestamp),
            BaseUpgrade::Beryl => self.is_beryl_active(timestamp),
            BaseUpgrade::Cobalt => self.is_cobalt_active(timestamp),
            BaseUpgrade::Denim => self.is_denim_active(timestamp),
            BaseUpgrade::Everest => self.is_everest_active(timestamp),
            BaseUpgrade::Zenith => self.is_zenith_active(timestamp),
            BaseUpgrade::DeferredStateRoot => {
                self.upgrades.base.deferred_state_root.is_some_and(|at| timestamp >= at)
            }
        }
    }

    /// Whether this block crosses the behavior's activation boundary relative to its parent.
    /// Callers retain protocol-specific exceptions for activation at genesis or delayed formats.
    pub fn is_feature_activation_block_cascading(
        &self,
        feature: BaseFeature,
        timestamp: u64,
        parent_timestamp: u64,
    ) -> bool {
        self.is_feature_active_cascading(feature, timestamp)
            && !self.is_feature_active_cascading(feature, parent_timestamp)
    }

    /// The runtime-aware configured timestamp, without the historical active-state cascade.
    /// `None` means no configured timestamp: the upgrade is unscheduled (including an explicit
    /// runtime `Never` override) or block-activated (Bedrock). Use
    /// [`Self::is_feature_active_cascading`] to determine whether the feature is active.
    pub fn configured_feature_activation_timestamp(&self, feature: BaseFeature) -> Option<u64> {
        self.upgrade_activation_timestamp(feature.activation_upgrade())
    }

    /// Returns this rollup config's runtime-aware activation for a contract upgrade ID.
    pub fn upgrade_activation(&self, upgrade_id: BaseUpgrade) -> UpgradeActivation {
        RuntimeUpgradeRegistry::activation(self.l2_chain_id.id(), upgrade_id)
            .unwrap_or_else(|| self.upgrades.activation(upgrade_id))
    }

    /// Returns this rollup config's runtime-aware activation timestamp for a contract upgrade ID.
    pub fn upgrade_activation_timestamp(&self, upgrade_id: BaseUpgrade) -> Option<u64> {
        self.upgrade_activation(upgrade_id).timestamp()
    }

    /// Applies runtime upgrade overrides to this rollup config's local upgrade view.
    pub fn apply_runtime_upgrade_overrides(&mut self) {
        if let Some(overrides) = RuntimeUpgradeRegistry::overrides(self.l2_chain_id.id()) {
            self.upgrades.apply_activation_overrides(&overrides);
        }
    }

    /// Returns a clone with runtime upgrade overrides materialized into `upgrades`.
    pub fn with_runtime_upgrade_overrides(&self) -> Self {
        let mut config = self.clone();
        config.apply_runtime_upgrade_overrides();
        config
    }

    /// Clears a timestamp-based upgrade activation time by contract upgrade ID.
    pub const fn clear_upgrade_activation_timestamp(&mut self, upgrade_id: BaseUpgrade) {
        self.upgrades.clear_activation_timestamp(upgrade_id)
    }

    /// Sets a timestamp-based upgrade activation time by contract upgrade ID.
    pub const fn set_upgrade_activation_timestamp(
        &mut self,
        upgrade_id: BaseUpgrade,
        timestamp: u64,
    ) {
        self.upgrades.set_activation_timestamp(upgrade_id, timestamp)
    }

    /// Applies an upgrade activation by contract upgrade ID.
    pub const fn apply_upgrade_activation(
        &mut self,
        upgrade_id: BaseUpgrade,
        activation: UpgradeActivation,
    ) {
        match activation {
            UpgradeActivation::Timestamp(timestamp) => {
                self.set_upgrade_activation_timestamp(upgrade_id, timestamp)
            }
            UpgradeActivation::Never => self.clear_upgrade_activation_timestamp(upgrade_id),
        }
    }

    rollup_fork_methods! {
        is_regolith_active,
        is_first_regolith_block,
        [upgrade_activation_timestamp(BaseUpgrade::Regolith)],
        "Regolith",
        implies is_canyon_active;

        is_canyon_active,
        is_first_canyon_block,
        [upgrade_activation_timestamp(BaseUpgrade::Canyon)],
        "Canyon",
        implies is_delta_active;

        is_delta_active,
        is_first_delta_block,
        [upgrade_activation_timestamp(BaseUpgrade::Delta)],
        "Delta",
        implies is_ecotone_active;

        is_ecotone_active,
        is_first_ecotone_block,
        [upgrade_activation_timestamp(BaseUpgrade::Ecotone)],
        "Ecotone",
        implies is_fjord_active;

        is_fjord_active,
        is_first_fjord_block,
        [upgrade_activation_timestamp(BaseUpgrade::Fjord)],
        "Fjord",
        implies is_granite_active;

        is_granite_active,
        is_first_granite_block,
        [upgrade_activation_timestamp(BaseUpgrade::Granite)],
        "Granite",
        implies is_holocene_active;

        is_holocene_active,
        is_first_holocene_block,
        [upgrade_activation_timestamp(BaseUpgrade::Holocene)],
        "Holocene",
        implies is_isthmus_active;

        is_pectra_blob_schedule_active,
        is_first_pectra_blob_schedule_block,
        [upgrade_activation_timestamp(BaseUpgrade::PectraBlobSchedule)],
        "pectra blob schedule";

        is_isthmus_active,
        is_first_isthmus_block,
        [upgrade_activation_timestamp(BaseUpgrade::Isthmus)],
        "Isthmus",
        implies is_jovian_active;

        is_jovian_active,
        is_first_jovian_block,
        [upgrade_activation_timestamp(BaseUpgrade::Jovian)],
        "Jovian";

        is_base_azul_active,
        is_first_base_azul_block,
        [upgrade_activation_timestamp(BaseUpgrade::Azul)],
        "Base Azul";

        is_beryl_active,
        is_first_beryl_block,
        [upgrade_activation_timestamp(BaseUpgrade::Beryl)],
        "Beryl";

        is_cobalt_active,
        is_first_cobalt_block,
        [upgrade_activation_timestamp(BaseUpgrade::Cobalt)],
        "Cobalt";

        is_denim_active,
        is_first_denim_block,
        [upgrade_activation_timestamp(BaseUpgrade::Denim)],
        "Denim";

        is_everest_active,
        is_first_everest_block,
        [upgrade_activation_timestamp(BaseUpgrade::Everest)],
        "Everest";

        is_zenith_active,
        is_first_zenith_block,
        [upgrade_activation_timestamp(BaseUpgrade::Zenith)],
        "Zenith";
    }

    /// Returns the max sequencer drift for the given timestamp.
    pub fn max_sequencer_drift(&self, timestamp: u64) -> u64 {
        if self.is_feature_active_cascading(BaseFeature::ExtendedSequencerDrift, timestamp) {
            Self::DENIM_MAX_SEQUENCER_DRIFT
        } else if self.is_feature_active_cascading(BaseFeature::FixedSequencerDrift, timestamp) {
            Self::FJORD_MAX_SEQUENCER_DRIFT
        } else {
            self.max_sequencer_drift
        }
    }

    /// Returns the max rlp bytes per channel for the given timestamp.
    pub fn max_rlp_bytes_per_channel(&self, timestamp: u64) -> u64 {
        if self.is_feature_active_cascading(BaseFeature::LargeChannels, timestamp) {
            Self::MAX_RLP_BYTES_PER_CHANNEL_FJORD
        } else {
            Self::MAX_RLP_BYTES_PER_CHANNEL_BEDROCK
        }
    }

    /// Returns the channel timeout for the given timestamp.
    pub fn channel_timeout(&self, timestamp: u64) -> u64 {
        if self.is_feature_active_cascading(BaseFeature::ShortChannelTimeout, timestamp) {
            self.granite_channel_timeout
        } else {
            self.channel_timeout
        }
    }

    /// Returns the L2 block offset from genesis at which Denim activates.
    ///
    /// If Denim is not configured or the block time is zero, returns [`None`].
    pub fn denim_activation_block_number(&self) -> Option<u64> {
        self.denim_timestamp_schedule().map(|schedule| schedule.denim_activation_block_number())
    }

    /// Returns the legacy-to-Denim timestamp schedule.
    ///
    /// Returns `None` when Denim is unscheduled or the legacy block time is zero.
    /// [`Self::l2_block_timestamp_millis`] uses the legacy formula in that case.
    pub fn denim_timestamp_schedule(&self) -> Option<DenimTimestampSchedule> {
        Some(DenimTimestampSchedule {
            genesis_block_number: self.genesis.l2.number,
            genesis_timestamp: self.genesis.l2_time,
            legacy_block_interval: NonZeroU64::new(self.block_time)?,
            denim_activation_timestamp: self
                .configured_feature_activation_timestamp(BaseFeature::SubsecondBlocks)?,
        })
    }

    /// Returns the deterministic timestamp of an L2 block in milliseconds.
    ///
    /// Before Denim activation, this matches the legacy whole-second schedule exactly.
    /// After Denim activation, this advances by a fixed 200ms cadence from the activation block.
    ///
    /// `block_number` is an absolute L2 block number; it is measured relative to the L2 genesis
    /// block number (`self.genesis.l2.number`), which is non-zero for chains whose L2 genesis
    /// was anchored at a later block.
    pub fn l2_block_timestamp_millis(&self, block_number: u64) -> u64 {
        if let Some(schedule) = self.denim_timestamp_schedule() {
            return schedule.block_timestamp_millis(block_number);
        }
        self.genesis
            .l2_time
            .saturating_add(
                block_number.saturating_sub(self.genesis.l2.number).saturating_mul(self.block_time),
            )
            .saturating_mul(1_000)
    }

    /// Returns the deterministic whole-second timestamp of an L2 block.
    pub fn l2_block_timestamp(&self, block_number: u64) -> u64 {
        self.l2_block_timestamp_millis(block_number).saturating_div(1_000)
    }

    /// Returns the deterministic timestamp split into `(seconds, millis_part)`.
    pub fn l2_block_timestamp_parts(&self, block_number: u64) -> (u64, u16) {
        let full_millis = self.l2_block_timestamp_millis(block_number);
        (full_millis.saturating_div(1_000), (full_millis % 1_000) as u16)
    }

    /// Checks the scalar value in Ecotone.
    pub fn check_ecotone_l1_system_config_scalar(scalar: [u8; 32]) -> Result<(), &'static str> {
        let version_byte = scalar[0];
        match version_byte {
            0 => {
                if scalar[1..28] != [0; 27] {
                    return Err("Bedrock scalar padding not empty");
                }
                Ok(())
            }
            1 => {
                if scalar[1..24] != [0; 23] {
                    return Err("Invalid version 1 scalar padding");
                }
                Ok(())
            }
            _ => {
                // ignore the event if it's an unknown scalar format
                Err("Unrecognized scalar version")
            }
        }
    }
}

impl RollupConfig {
    /// The max rlp bytes per channel for the Bedrock hardfork.
    pub const MAX_RLP_BYTES_PER_CHANNEL_BEDROCK: u64 = 10_000_000;

    /// The max rlp bytes per channel for the Fjord hardfork.
    pub const MAX_RLP_BYTES_PER_CHANNEL_FJORD: u64 = 100_000_000;

    /// The max sequencer drift when the Fjord hardfork is active.
    pub const FJORD_MAX_SEQUENCER_DRIFT: u64 = 1800;

    /// The max sequencer drift when the Denim hardfork is active, in seconds (6 hours).
    pub const DENIM_MAX_SEQUENCER_DRIFT: u64 = 6 * 60 * 60;

    /// The channel timeout once the Granite hardfork is active.
    pub const GRANITE_CHANNEL_TIMEOUT: u64 = 50;

    /// The fixed cadence once subsecond blocks activates.
    pub const NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS: u64 =
        DenimTimestampSchedule::DENIM_BLOCK_INTERVAL_MILLIS;

    /// The number of Denim blocks produced in one legacy two-second block interval.
    pub const DENIM_GAS_PARAMETER_SCALING_FACTOR: u32 = 10;

    /// Helper method for deserializing a default granite channel timeout.
    #[cfg(feature = "serde")]
    pub const fn default_granite_channel_timeout() -> u64 {
        Self::GRANITE_CHANNEL_TIMEOUT
    }

    /// The activation banner for the Base Azul hardfork, printed when the first block of the fork is built or processed.
    const AZUL_ACTIVATION_BANNER: &str = include_str!("../static/azul_activation_banner.txt");

    /// Logs upgrade activation when the caller knows the actual parent timestamp.
    pub fn log_upgrade_activation(&self, block_number: u64, timestamp: u64, parent_timestamp: u64) {
        let upgrade = if self.is_first_ecotone_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Ecotone)
        } else if self.is_first_fjord_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Fjord)
        } else if self.is_first_granite_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Granite)
        } else if self.is_first_holocene_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Holocene)
        } else if self.is_first_isthmus_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Isthmus)
        } else if self.is_first_jovian_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Jovian)
        } else if self.is_first_base_azul_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Azul)
        } else if self.is_first_beryl_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Beryl)
        } else if self.is_first_cobalt_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Cobalt)
        } else if self.is_first_denim_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Denim)
        } else if self.is_first_everest_block(timestamp, parent_timestamp) {
            Some(BaseUpgrade::Everest)
        } else {
            None
        };

        let Some(upgrade) = upgrade else {
            return;
        };

        if let BaseUpgrade::Azul = upgrade {
            for line in Self::AZUL_ACTIVATION_BANNER.lines() {
                tracing::info!(target: "upgrades", "{line}");
            }
        }

        tracing::info!(target: "upgrades", block_number, upgrade = upgrade.contract_id(), "Activated upgrade");
    }
}

impl UpgradeActivationSink for RollupConfig {
    type Error = core::convert::Infallible;

    fn apply_activation(
        &mut self,
        upgrade_id: BaseUpgrade,
        activation: UpgradeActivation,
    ) -> Result<bool, Self::Error> {
        if matches!(upgrade_id, BaseUpgrade::Zenith | BaseUpgrade::DeferredStateRoot) {
            return Ok(false);
        }

        self.apply_upgrade_activation(upgrade_id, activation);
        Ok(true)
    }
}

/// Serializes a [`Chain`] as its numeric chain ID.
///
/// `alloy_chains::Chain` serializes named chains (e.g. Base Sepolia) as a string like
/// `"base-sepolia"`, but external Go consumers expect a plain integer.
/// This helper forces numeric serialization for all chains.
#[cfg(feature = "serde")]
fn chain_id_as_u64<S: serde::Serializer>(chain: &Chain, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u64(chain.id())
}

/// Deserializes a [`Chain`] from its numeric chain ID.
#[cfg(feature = "serde")]
fn chain_id_from_u64<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Chain, D::Error> {
    let id = <u64 as serde::Deserialize>::deserialize(deserializer)?;
    Ok(Chain::from_id(id))
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "serde")]
    use alloy_eips::BlockNumHash;
    #[cfg(feature = "serde")]
    use alloy_primitives::{U256, address, b256};
    #[cfg(feature = "arbitrary")]
    use arbitrary::Arbitrary;
    #[cfg(feature = "arbitrary")]
    use rand::Rng;

    use super::*;
    use crate::BaseUpgradeConfig;
    #[cfg(feature = "serde")]
    use crate::SystemConfig;

    #[test]
    fn feature_activation_boundaries_include_genesis_and_never() {
        for &feature in BaseFeature::ALL {
            // Historical ownership is an independent expectation, not derived from the registry
            // being tested. Keep this exhaustive so new features need an explicit expectation.
            let upgrade = match feature {
                BaseFeature::MonotonicBlockTimestamps => BaseUpgrade::Bedrock,
                BaseFeature::DepositGasAccounting
                | BaseFeature::DepositNonce
                | BaseFeature::ActualL1SignatureBytes => BaseUpgrade::Regolith,
                BaseFeature::DepositReceiptVersion
                | BaseFeature::Create2Deployer
                | BaseFeature::Withdrawals
                | BaseFeature::BaseFeeDenominator
                | BaseFeature::ReadyChannelSelection
                | BaseFeature::GossipPayloadV2 => BaseUpgrade::Canyon,
                BaseFeature::SpanBatches => BaseUpgrade::Delta,
                BaseFeature::BlobAwareL1Fees
                | BaseFeature::BlobHeader
                | BaseFeature::BeaconRoots
                | BaseFeature::ConstantBlobBaseFee
                | BaseFeature::BlobDataSource
                | BaseFeature::EngineApiV3
                | BaseFeature::EcotoneUpgradeTransactions
                | BaseFeature::GossipPayloadV3 => BaseUpgrade::Ecotone,
                BaseFeature::FastLzL1Fees
                | BaseFeature::Rip7212Precompile
                | BaseFeature::FixedSequencerDrift
                | BaseFeature::LargeChannels
                | BaseFeature::BrotliCompression
                | BaseFeature::ChannelBankSizeExpansion
                | BaseFeature::FjordUpgradeTransactions => BaseUpgrade::Fjord,
                BaseFeature::Bn254PairingInputLimit
                | BaseFeature::ShortChannelTimeout
                | BaseFeature::GraniteTransitionNoTxPool => BaseUpgrade::Granite,
                BaseFeature::DynamicBaseFeeParameters
                | BaseFeature::StrictDerivationOrdering
                | BaseFeature::DepositsOnlyOnInvalidPayload
                | BaseFeature::HoloceneTransitionNoTxPool => BaseUpgrade::Holocene,
                BaseFeature::BlobScheduleCorrection => BaseUpgrade::PectraBlobSchedule,
                BaseFeature::OperatorFee
                | BaseFeature::BlsInputLimits
                | BaseFeature::Eip7702
                | BaseFeature::HistoryStorage
                | BaseFeature::L2ToL1MessageRoot
                | BaseFeature::EmptyRequestsHash
                | BaseFeature::EngineApiV4
                | BaseFeature::IsthmusUpgradeTransactions
                | BaseFeature::GossipPayloadV4
                | BaseFeature::StrictProofSourceExhaustion => BaseUpgrade::Isthmus,
                BaseFeature::ScaledOperatorFees
                | BaseFeature::DaFootprint
                | BaseFeature::DaAwareBaseFee
                | BaseFeature::TightBn254PairingInputLimit
                | BaseFeature::TightBlsInputLimits
                | BaseFeature::MinBaseFee
                | BaseFeature::JovianUpgradeTransactions => BaseUpgrade::Jovian,
                BaseFeature::RepricedP256Precompile
                | BaseFeature::TransactionGasLimitCap
                | BaseFeature::CompactFlashblockMetadata
                | BaseFeature::EngineApiV5 => BaseUpgrade::Azul,
                BaseFeature::TokenPrecompiles
                | BaseFeature::ActivationRegistry
                | BaseFeature::AssetPrecompile
                | BaseFeature::StablecoinPrecompile
                | BaseFeature::PolicyPrecompile
                | BaseFeature::TokenFactoryPrecompile => BaseUpgrade::Beryl,
                BaseFeature::AssetPrecompileV2
                | BaseFeature::StablecoinPrecompileV2
                | BaseFeature::PolicyPrecompileV2
                | BaseFeature::DynamicStorageTailCleanup
                | BaseFeature::CompactAbiDecodeErrors
                | BaseFeature::ActivationRegistryRejectsValue
                | BaseFeature::StatefulActivationAdmin
                | BaseFeature::TransactionContextPrecompile
                | BaseFeature::NonceManagerPrecompile => BaseUpgrade::Cobalt,
                BaseFeature::AssetPrecompileV3
                | BaseFeature::StablecoinPrecompileV3
                | BaseFeature::PolicyPrecompileV3
                | BaseFeature::SubsecondBlocks
                | BaseFeature::ExtendedSequencerDrift
                | BaseFeature::OneShotPayloadBuilding
                | BaseFeature::SingularBatchesOnly => BaseUpgrade::Denim,
                BaseFeature::Eip8130
                | BaseFeature::Eip8430
                | BaseFeature::NativeNonceManager
                | BaseFeature::GasLimitBilling => BaseUpgrade::Everest,
                BaseFeature::Keystore => BaseUpgrade::Zenith,
                BaseFeature::ParentPostStateCommitment => BaseUpgrade::DeferredStateRoot,
            };
            assert_eq!(feature.activation_upgrade(), upgrade, "{feature:?}");
            let mut cfg = RollupConfig::default();
            if upgrade == BaseUpgrade::Bedrock {
                assert!(cfg.is_feature_active_cascading(feature, 0));
                assert_eq!(cfg.configured_feature_activation_timestamp(feature), None);
                assert!(!cfg.is_feature_activation_block_cascading(feature, 1, 0));
                continue;
            }
            assert!(!cfg.is_feature_active_cascading(feature, u64::MAX), "{feature:?}");
            assert_eq!(cfg.configured_feature_activation_timestamp(feature), None);

            cfg.set_upgrade_activation_timestamp(upgrade, 10);
            assert!(!cfg.is_feature_active_cascading(feature, 9), "{feature:?}");
            assert!(cfg.is_feature_active_cascading(feature, 10), "{feature:?}");
            assert!(cfg.is_feature_active_cascading(feature, 11), "{feature:?}");
            assert!(cfg.is_feature_activation_block_cascading(feature, 10, 9), "{feature:?}");
            assert!(!cfg.is_feature_activation_block_cascading(feature, 10, 10), "{feature:?}");
            assert_eq!(cfg.configured_feature_activation_timestamp(feature), Some(10));

            cfg.set_upgrade_activation_timestamp(upgrade, 0);
            assert!(cfg.is_feature_active_cascading(feature, 0), "{feature:?}");
            assert!(!cfg.is_feature_activation_block_cascading(feature, 0, 0), "{feature:?}");
        }
    }

    #[test]
    fn feature_gates_preserve_future_and_missing_older_timestamp_cascade() {
        let mut cfg = RollupConfig::default();
        cfg.upgrades.canyon_time = Some(100);
        cfg.upgrades.delta_time = Some(10);

        // Active-state implication is not timestamp fallback: Delta implies Canyon even though
        // Canyon has an explicit, later timestamp. The configured timestamp remains unchanged.
        assert!(!cfg.is_feature_active_cascading(BaseFeature::DepositReceiptVersion, 9));
        assert!(cfg.is_feature_active_cascading(BaseFeature::DepositReceiptVersion, 10));
        assert!(cfg.is_feature_activation_block_cascading(
            BaseFeature::DepositReceiptVersion,
            10,
            9
        ));
        assert_eq!(
            cfg.configured_feature_activation_timestamp(BaseFeature::DepositReceiptVersion),
            Some(100)
        );
        assert!(cfg.is_feature_active_cascading(BaseFeature::DepositNonce, 10));

        cfg.upgrades.canyon_time = None;
        assert!(cfg.is_feature_active_cascading(BaseFeature::DepositReceiptVersion, 10));
        assert_eq!(
            cfg.configured_feature_activation_timestamp(BaseFeature::DepositReceiptVersion),
            None
        );

        cfg.upgrades = UpgradeConfig::default();
        cfg.upgrades.base.denim = Some(0);
        assert!(cfg.is_feature_active_cascading(BaseFeature::SubsecondBlocks, 0));
        assert!(!cfg.is_feature_active_cascading(BaseFeature::DaFootprint, u64::MAX));
        assert!(!cfg.is_feature_active_cascading(BaseFeature::AssetPrecompileV2, u64::MAX));
        assert!(!cfg.is_feature_active_cascading(BaseFeature::Keystore, u64::MAX));
    }

    #[test]
    fn feature_gates_observe_runtime_never_and_genesis_only_keystore() {
        const CHAIN_ID: u64 = 9_847_501;
        let mut cfg = RollupConfig { l2_chain_id: Chain::from_id(CHAIN_ID), ..Default::default() };
        cfg.upgrades.base.denim = Some(10);
        cfg.upgrades.base.zenith = Some(20);
        RuntimeUpgradeRegistry::clear_chain(CHAIN_ID);
        RuntimeUpgradeRegistry::clear_activation_timestamp(CHAIN_ID, BaseUpgrade::Denim);
        assert_eq!(cfg.configured_feature_activation_timestamp(BaseFeature::SubsecondBlocks), None);
        assert!(!cfg.is_feature_active_cascading(BaseFeature::SubsecondBlocks, u64::MAX));

        RuntimeUpgradeRegistry::set_activation_timestamp(CHAIN_ID, BaseUpgrade::Denim, 30);
        assert!(!cfg.is_feature_active_cascading(BaseFeature::SubsecondBlocks, 29));
        assert!(cfg.is_feature_activation_block_cascading(BaseFeature::SubsecondBlocks, 30, 29));
        RuntimeUpgradeRegistry::set_activation_timestamp(CHAIN_ID, BaseUpgrade::Zenith, 0);
        assert_eq!(cfg.configured_feature_activation_timestamp(BaseFeature::Keystore), Some(20));
        assert!(!cfg.is_feature_active_cascading(BaseFeature::Keystore, 19));
        assert!(cfg.is_feature_activation_block_cascading(BaseFeature::Keystore, 20, 19));
        RuntimeUpgradeRegistry::clear_chain(CHAIN_ID);
    }

    #[test]
    #[cfg(feature = "arbitrary")]
    fn test_arbitrary_rollup_config() {
        let mut bytes = [0u8; 1024];
        rand::rng().fill(bytes.as_mut_slice());
        RollupConfig::arbitrary(&mut arbitrary::Unstructured::new(&bytes)).unwrap();
    }

    #[test]
    fn test_is_first_fork_block() {
        let cfg = RollupConfig {
            upgrades: UpgradeConfig {
                regolith_time: Some(10),
                canyon_time: Some(20),
                delta_time: Some(30),
                ecotone_time: Some(40),
                fjord_time: Some(50),
                granite_time: Some(60),
                holocene_time: Some(70),
                pectra_blob_schedule_time: Some(80),
                isthmus_time: Some(90),
                jovian_time: Some(100),
                base: BaseUpgradeConfig {
                    azul: Some(110),
                    beryl: Some(120),
                    cobalt: Some(130),
                    denim: None,
                    everest: None,
                    zenith: None,
                    deferred_state_root: None,
                },
            },
            block_time: 2,
            ..Default::default()
        };

        // Regolith
        assert!(!cfg.is_first_regolith_block(8, 6));
        assert!(cfg.is_first_regolith_block(10, 8));
        assert!(!cfg.is_first_regolith_block(12, 10));

        // Canyon
        assert!(!cfg.is_first_canyon_block(18, 16));
        assert!(cfg.is_first_canyon_block(20, 18));
        assert!(!cfg.is_first_canyon_block(22, 20));

        // Delta
        assert!(!cfg.is_first_delta_block(28, 26));
        assert!(cfg.is_first_delta_block(30, 28));
        assert!(!cfg.is_first_delta_block(32, 30));

        // Ecotone
        assert!(!cfg.is_first_ecotone_block(38, 36));
        assert!(cfg.is_first_ecotone_block(40, 38));
        assert!(!cfg.is_first_ecotone_block(42, 40));

        // Fjord
        assert!(!cfg.is_first_fjord_block(48, 46));
        assert!(cfg.is_first_fjord_block(50, 48));
        assert!(!cfg.is_first_fjord_block(52, 50));

        // Granite
        assert!(!cfg.is_first_granite_block(58, 56));
        assert!(cfg.is_first_granite_block(60, 58));
        assert!(!cfg.is_first_granite_block(62, 60));

        // Holocene
        assert!(!cfg.is_first_holocene_block(68, 66));
        assert!(cfg.is_first_holocene_block(70, 68));
        assert!(!cfg.is_first_holocene_block(72, 70));

        // Pectra blob schedule
        assert!(!cfg.is_first_pectra_blob_schedule_block(78, 76));
        assert!(cfg.is_first_pectra_blob_schedule_block(80, 78));
        assert!(!cfg.is_first_pectra_blob_schedule_block(82, 80));

        // Isthmus
        assert!(!cfg.is_first_isthmus_block(88, 86));
        assert!(cfg.is_first_isthmus_block(90, 88));
        assert!(!cfg.is_first_isthmus_block(92, 90));

        // Jovian
        assert!(!cfg.is_first_jovian_block(98, 96));
        assert!(cfg.is_first_jovian_block(100, 98));
        assert!(!cfg.is_first_jovian_block(102, 100));

        // Base Azul
        assert!(!cfg.is_first_base_azul_block(108, 106));
        assert!(cfg.is_first_base_azul_block(110, 108));
        assert!(!cfg.is_first_base_azul_block(112, 110));

        // Beryl
        assert!(!cfg.is_first_beryl_block(118, 116));
        assert!(cfg.is_first_beryl_block(120, 118));
        assert!(!cfg.is_first_beryl_block(122, 120));

        // Cobalt
        assert!(!cfg.is_first_cobalt_block(128, 126));
        assert!(cfg.is_first_cobalt_block(130, 128));
        assert!(!cfg.is_first_cobalt_block(132, 130));
    }

    #[test]
    fn test_first_beryl_block_handles_same_second_boundary() {
        let cfg = RollupConfig {
            upgrades: UpgradeConfig {
                base: BaseUpgradeConfig {
                    azul: Some(110),
                    beryl: Some(120),
                    cobalt: None,
                    denim: None,
                    everest: None,
                    zenith: None,
                    deferred_state_root: None,
                },
                ..Default::default()
            },
            block_time: 2,
            ..Default::default()
        };

        assert!(cfg.is_first_beryl_block(120, 118));
        assert!(!cfg.is_first_beryl_block(120, 120));
    }

    #[test]
    fn test_granite_channel_timeout() {
        let mut config = RollupConfig {
            channel_timeout: 100,
            upgrades: UpgradeConfig { granite_time: Some(10), ..Default::default() },
            ..Default::default()
        };
        assert_eq!(config.channel_timeout(0), 100);
        assert_eq!(config.channel_timeout(10), RollupConfig::GRANITE_CHANNEL_TIMEOUT);
        config.upgrades.granite_time = None;
        assert_eq!(config.channel_timeout(10), 100);
    }

    #[test]
    fn test_max_sequencer_drift() {
        let mut config = RollupConfig { max_sequencer_drift: 100, ..Default::default() };
        assert_eq!(config.max_sequencer_drift(0), 100);
        config.upgrades.fjord_time = Some(10);
        assert_eq!(config.max_sequencer_drift(0), 100);
        assert_eq!(config.max_sequencer_drift(10), RollupConfig::FJORD_MAX_SEQUENCER_DRIFT);
        config.upgrades.base.denim = Some(20);
        assert_eq!(config.max_sequencer_drift(19), RollupConfig::FJORD_MAX_SEQUENCER_DRIFT);
        assert_eq!(config.max_sequencer_drift(20), RollupConfig::DENIM_MAX_SEQUENCER_DRIFT);
    }

    #[test]
    #[cfg(feature = "serde")]
    fn test_deserialize_reference_rollup_config() {
        let raw: &str = r#"
        {
          "genesis": {
            "l1": {
              "hash": "0x481724ee99b1f4cb71d826e2ec5a37265f460e9b112315665c977f4050b0af54",
              "number": 10
            },
            "l2": {
              "hash": "0x88aedfbf7dea6bfa2c4ff315784ad1a7f145d8f650969359c003bbed68c87631",
              "number": 0
            },
            "l2_time": 1725557164,
            "system_config": {
              "batcherAddr": "0xc81f87a644b41e49b3221f41251f15c6cb00ce03",
              "overhead": "0x0000000000000000000000000000000000000000000000000000000000000000",
              "scalar": "0x00000000000000000000000000000000000000000000000000000000000f4240",
              "gasLimit": 30000000,
              "baseFeeScalar": 1234,
              "blobBaseFeeScalar": 5678,
              "eip1559Denominator": 10,
              "eip1559Elasticity": 20,
              "operatorFeeScalar": 30,
              "operatorFeeConstant": 40,
              "minBaseFee": 50,
              "daFootprintGasScalar": 10
            }
          },
          "block_time": 2,
          "max_sequencer_drift": 600,
          "seq_window_size": 3600,
          "channel_timeout": 300,
          "l1_chain_id": 3151908,
          "l2_chain_id": 1337,
          "regolith_time": 0,
          "canyon_time": 0,
          "delta_time": 0,
          "ecotone_time": 0,
          "fjord_time": 0,
          "batch_inbox_address": "0xff00000000000000000000000000000000042069",
          "deposit_contract_address": "0x08073dc48dde578137b8af042bcbc1c2491f1eb2",
          "l1_system_config_address": "0x94ee52a9d8edd72a85dea7fae3ba6d75e4bf1710",
          "protocol_versions_address": "0x0000000000000000000000000000000000000000",
          "chain_op_config": {
            "eip1559Elasticity": 6,
            "eip1559Denominator": 50,
            "eip1559DenominatorCanyon": 250
            }
        }
        "#;

        let expected = RollupConfig {
            genesis: ChainGenesis {
                l1: BlockNumHash {
                    hash: b256!("481724ee99b1f4cb71d826e2ec5a37265f460e9b112315665c977f4050b0af54"),
                    number: 10,
                },
                l2: BlockNumHash {
                    hash: b256!("88aedfbf7dea6bfa2c4ff315784ad1a7f145d8f650969359c003bbed68c87631"),
                    number: 0,
                },
                l2_time: 1725557164,
                system_config: Some(SystemConfig {
                    batcher_address: address!("c81f87a644b41e49b3221f41251f15c6cb00ce03"),
                    overhead: U256::ZERO,
                    scalar: U256::from(0xf4240),
                    gas_limit: 30_000_000,
                    base_fee_scalar: Some(1234),
                    blob_base_fee_scalar: Some(5678),
                    eip1559_denominator: Some(10),
                    eip1559_elasticity: Some(20),
                    operator_fee_scalar: Some(30),
                    operator_fee_constant: Some(40),
                    min_base_fee: Some(50),
                    da_footprint_gas_scalar: Some(10),
                }),
            },
            block_time: 2,
            max_sequencer_drift: 600,
            seq_window_size: 3600,
            channel_timeout: 300,
            granite_channel_timeout: RollupConfig::GRANITE_CHANNEL_TIMEOUT,
            l1_chain_id: 3151908,
            l2_chain_id: Chain::from_id(1337),
            upgrades: UpgradeConfig {
                regolith_time: Some(0),
                canyon_time: Some(0),
                delta_time: Some(0),
                ecotone_time: Some(0),
                fjord_time: Some(0),
                ..Default::default()
            },
            batch_inbox_address: address!("ff00000000000000000000000000000000042069"),
            deposit_contract_address: address!("08073dc48dde578137b8af042bcbc1c2491f1eb2"),
            l1_system_config_address: address!("94ee52a9d8edd72a85dea7fae3ba6d75e4bf1710"),
            protocol_versions_address: Address::ZERO,
            blobs_enabled_l1_timestamp: None,
            chain_op_config: FeeConfig::base_mainnet(),
        };

        let deserialized: RollupConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(deserialized, expected);
    }

    #[test]
    #[cfg(feature = "serde")]
    fn test_rollup_config_unknown_field() {
        let raw: &str = r#"
        {
          "genesis": {
            "l1": {
              "hash": "0x481724ee99b1f4cb71d826e2ec5a37265f460e9b112315665c977f4050b0af54",
              "number": 10
            },
            "l2": {
              "hash": "0x88aedfbf7dea6bfa2c4ff315784ad1a7f145d8f650969359c003bbed68c87631",
              "number": 0
            },
            "l2_time": 1725557164,
            "system_config": {
              "batcherAddr": "0xc81f87a644b41e49b3221f41251f15c6cb00ce03",
              "overhead": "0x0000000000000000000000000000000000000000000000000000000000000000",
              "scalar": "0x00000000000000000000000000000000000000000000000000000000000f4240",
              "gasLimit": 30000000
            }
          },
          "block_time": 2,
          "max_sequencer_drift": 600,
          "seq_window_size": 3600,
          "channel_timeout": 300,
          "l1_chain_id": 3151908,
          "l2_chain_id": 1337,
          "regolith_time": 0,
          "canyon_time": 0,
          "delta_time": 0,
          "ecotone_time": 0,
          "fjord_time": 0,
          "batch_inbox_address": "0xff00000000000000000000000000000000042069",
          "deposit_contract_address": "0x08073dc48dde578137b8af042bcbc1c2491f1eb2",
          "l1_system_config_address": "0x94ee52a9d8edd72a85dea7fae3ba6d75e4bf1710",
          "protocol_versions_address": "0x0000000000000000000000000000000000000000",
          "chain_op_config": {
            "eip1559_elasticity": 100,
            "eip1559_denominator": 100,
            "eip1559_denominator_canyon": 100
          },
          "unknown_field": "unknown"
        }
        "#;

        let err = serde_json::from_str::<RollupConfig>(raw).unwrap_err();
        assert_eq!(err.classify(), serde_json::error::Category::Data);
    }

    #[test]
    #[cfg(feature = "serde")]
    fn test_l2_chain_id_serializes_as_number() {
        // Named chains (e.g. Base Sepolia, ID 84532) must serialize as a numeric JSON value,
        // not as the string "base-sepolia". Go consumers expect *big.Int.
        let cfg = RollupConfig { l2_chain_id: Chain::from_id(84532), ..Default::default() };
        let json = serde_json::to_value(&cfg).unwrap();
        assert!(
            json["l2_chain_id"].is_number(),
            "l2_chain_id must serialize as a number, got: {}",
            json["l2_chain_id"]
        );
        assert_eq!(json["l2_chain_id"], 84532u64);

        // Round-trip: deserializing from a numeric l2_chain_id must also work.
        let round_tripped: RollupConfig = serde_json::from_value(json).unwrap();
        assert_eq!(round_tripped.l2_chain_id.id(), 84532);
    }

    #[test]
    fn test_ethereum_fork_activation() {
        // Pre-Bedrock Ethereum forks always activate at block 0 on Base chains.
        let cfg = RollupConfig::default();
        assert_eq!(cfg.ethereum_fork_activation(EthereumHardfork::Berlin), ForkCondition::Block(0));
        assert_eq!(cfg.ethereum_fork_activation(EthereumHardfork::Paris), ForkCondition::Block(0));

        // With no timestamps set everything from Shanghai onward is Never.
        assert_eq!(cfg.ethereum_fork_activation(EthereumHardfork::Shanghai), ForkCondition::Never);
        assert_eq!(cfg.ethereum_fork_activation(EthereumHardfork::Cancun), ForkCondition::Never);
        assert_eq!(cfg.ethereum_fork_activation(EthereumHardfork::Prague), ForkCondition::Never);
        assert_eq!(cfg.ethereum_fork_activation(EthereumHardfork::Osaka), ForkCondition::Never);

        // Shanghai↔Canyon: canyon_time drives Shanghai activation.
        let mut cfg = RollupConfig::default();
        cfg.upgrades.canyon_time = Some(100);
        assert_eq!(
            cfg.ethereum_fork_activation(EthereumHardfork::Shanghai),
            ForkCondition::Timestamp(100)
        );

        // Delta alone does NOT activate Shanghai (Delta only covers Span Batches, not L1 EIPs).
        let mut cfg = RollupConfig::default();
        cfg.upgrades.delta_time = Some(150);
        assert_eq!(cfg.ethereum_fork_activation(EthereumHardfork::Shanghai), ForkCondition::Never);

        // Canyon unset → Shanghai cascades to ecotone_time (skipping delta_time).
        let mut cfg = RollupConfig::default();
        cfg.upgrades.ecotone_time = Some(200);
        assert_eq!(
            cfg.ethereum_fork_activation(EthereumHardfork::Shanghai),
            ForkCondition::Timestamp(200)
        );

        // Cancun↔Ecotone: ecotone_time drives Cancun activation.
        let mut cfg = RollupConfig::default();
        cfg.upgrades.ecotone_time = Some(300);
        assert_eq!(
            cfg.ethereum_fork_activation(EthereumHardfork::Cancun),
            ForkCondition::Timestamp(300)
        );

        // Ecotone unset → Cancun cascades to jovian_time.
        let mut cfg = RollupConfig::default();
        cfg.upgrades.jovian_time = Some(400);
        assert_eq!(
            cfg.ethereum_fork_activation(EthereumHardfork::Cancun),
            ForkCondition::Timestamp(400)
        );

        // Prague↔Isthmus: isthmus_time drives Prague activation.
        let mut cfg = RollupConfig::default();
        cfg.upgrades.isthmus_time = Some(500);
        assert_eq!(
            cfg.ethereum_fork_activation(EthereumHardfork::Prague),
            ForkCondition::Timestamp(500)
        );

        // Isthmus unset → Prague cascades to jovian_time.
        let mut cfg = RollupConfig::default();
        cfg.upgrades.jovian_time = Some(600);
        assert_eq!(
            cfg.ethereum_fork_activation(EthereumHardfork::Prague),
            ForkCondition::Timestamp(600)
        );

        // Osaka↔Azul: azul drives Osaka activation; standalone (not cascaded from Jovian).
        let mut cfg = RollupConfig::default();
        cfg.upgrades.base = BaseUpgradeConfig {
            azul: Some(700),
            beryl: None,
            cobalt: None,
            denim: None,
            everest: None,
            zenith: None,
            deferred_state_root: None,
        };
        assert_eq!(
            cfg.ethereum_fork_activation(EthereumHardfork::Osaka),
            ForkCondition::Timestamp(700)
        );

        // Beryl follows Azul; Osaka still activates at Azul when both are configured.
        let mut cfg = RollupConfig::default();
        cfg.upgrades.base = BaseUpgradeConfig {
            azul: Some(700),
            beryl: Some(800),
            cobalt: None,
            denim: None,
            everest: None,
            zenith: None,
            deferred_state_root: None,
        };
        assert_eq!(
            cfg.ethereum_fork_activation(EthereumHardfork::Osaka),
            ForkCondition::Timestamp(700)
        );
        assert!(cfg.is_base_azul_active(800));
        assert!(cfg.is_beryl_active(800));

        // Beryl requires Azul, and does not independently activate Osaka.
        let mut cfg = RollupConfig::default();
        cfg.upgrades.base = BaseUpgradeConfig {
            azul: None,
            beryl: Some(800),
            cobalt: None,
            denim: None,
            everest: None,
            zenith: None,
            deferred_state_root: None,
        };
        assert_eq!(cfg.ethereum_fork_activation(EthereumHardfork::Osaka), ForkCondition::Never);

        // Jovian set but Azul unset → Osaka is Never.
        let mut cfg = RollupConfig::default();
        cfg.upgrades.jovian_time = Some(900);
        assert_eq!(cfg.ethereum_fork_activation(EthereumHardfork::Osaka), ForkCondition::Never);
    }

    #[test]
    fn set_upgrade_activation_timestamp_updates_osaka_activation() {
        let mut cfg = RollupConfig::default();

        cfg.set_upgrade_activation_timestamp(BaseUpgrade::Azul, 700);

        assert_eq!(cfg.upgrades.base.azul, Some(700));
        assert!(cfg.is_base_azul_active(700));
        assert_eq!(
            cfg.ethereum_fork_activation(EthereumHardfork::Osaka),
            ForkCondition::Timestamp(700)
        );

        cfg.upgrades.clear_activation_timestamps();

        assert_eq!(cfg.upgrades, UpgradeConfig::default());
    }

    #[test]
    fn runtime_overrides_update_fork_checks_and_materialized_view() {
        let chain_id = 9_100_002;
        crate::RuntimeUpgradeRegistry::clear_chain(chain_id);
        let cfg = RollupConfig {
            l2_chain_id: Chain::from_id(chain_id),
            upgrades: UpgradeConfig { canyon_time: Some(10), ..Default::default() },
            ..Default::default()
        };

        assert!(cfg.is_canyon_active(10));

        crate::RuntimeUpgradeRegistry::clear_activation_timestamp(chain_id, BaseUpgrade::Canyon);
        crate::RuntimeUpgradeRegistry::set_activation_timestamp(chain_id, BaseUpgrade::Azul, 42);
        crate::RuntimeUpgradeRegistry::set_activation_timestamp(chain_id, BaseUpgrade::Cobalt, 84);
        // The Zenith gate stays off even when a runtime override tries to activate it.
        crate::RuntimeUpgradeRegistry::set_activation_timestamp(
            chain_id,
            BaseUpgrade::Zenith,
            u64::MAX,
        );

        assert!(!cfg.is_canyon_active(10));
        assert!(cfg.is_base_azul_active(42));
        assert!(cfg.is_cobalt_active(84));
        assert!(!cfg.is_zenith_active(84));
        assert!(!cfg.is_zenith_active(u64::MAX));

        let materialized = cfg.with_runtime_upgrade_overrides();
        assert_eq!(materialized.upgrades.canyon_time, None);
        assert_eq!(materialized.upgrades.base.azul, Some(42));
        assert_eq!(materialized.upgrades.base.cobalt, Some(84));
        assert_eq!(materialized.upgrade_activation(BaseUpgrade::Zenith), UpgradeActivation::Never);

        crate::RuntimeUpgradeRegistry::clear_chain(chain_id);
    }

    #[test]
    fn zenith_activation_can_be_enabled_for_testing() {
        let chain_id = 9_100_003;
        crate::RuntimeUpgradeRegistry::set_activation_timestamp(chain_id, BaseUpgrade::Azul, 21);
        let cfg = RollupConfig { l2_chain_id: Chain::from_id(chain_id), ..Default::default() };
        {
            let _activation =
                crate::RuntimeUpgradeRegistry::activate_zenith_for_testing(chain_id, 42);

            assert!(!cfg.is_zenith_active(41));
            assert!(cfg.is_zenith_active(42));
            assert!(cfg.is_zenith_active(u64::MAX));
            crate::RuntimeUpgradeRegistry::set_activation_timestamp(
                chain_id,
                BaseUpgrade::Azul,
                22,
            );
            {
                let _nested =
                    crate::RuntimeUpgradeRegistry::activate_zenith_for_testing(chain_id, 84);
                assert!(!cfg.is_zenith_active(83));
                assert!(cfg.is_zenith_active(84));
            }
            assert!(cfg.is_zenith_active(42));
        }
        assert_eq!(
            crate::RuntimeUpgradeRegistry::activation(chain_id, BaseUpgrade::Azul),
            Some(UpgradeActivation::Timestamp(22))
        );
        assert_eq!(crate::RuntimeUpgradeRegistry::activation(chain_id, BaseUpgrade::Zenith), None);
        crate::RuntimeUpgradeRegistry::clear_chain(chain_id);
    }

    #[test]
    fn zenith_activates_via_genesis_config() {
        let cfg = RollupConfig {
            upgrades: UpgradeConfig {
                base: BaseUpgradeConfig { zenith: Some(100), ..Default::default() },
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(!cfg.is_zenith_active(99));
        assert!(cfg.is_zenith_active(100));
        assert!(cfg.is_zenith_active(u64::MAX));
    }

    fn rollup_config_with_denim(
        genesis_l2_time: u64,
        block_time: u64,
        denim_time: Option<u64>,
    ) -> RollupConfig {
        RollupConfig {
            genesis: ChainGenesis { l2_time: genesis_l2_time, ..Default::default() },
            block_time,
            upgrades: UpgradeConfig {
                base: BaseUpgradeConfig { denim: denim_time, ..Default::default() },
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn l2_block_full_millis_matches_legacy_before_denim_activation() {
        let cfg = rollup_config_with_denim(10, 2, Some(15));
        assert_eq!(cfg.denim_activation_block_number(), Some(3));

        for block_number in 0..3 {
            let expected = (10 + block_number * 2) * 1_000;
            assert_eq!(cfg.l2_block_timestamp_millis(block_number), expected);
            assert_eq!(cfg.l2_block_timestamp(block_number), expected / 1_000);
            assert_eq!(cfg.l2_block_timestamp_parts(block_number), (expected / 1_000, 0));
        }
    }

    #[test]
    fn l2_block_full_millis_respects_denim_activation_boundary() {
        let cfg = rollup_config_with_denim(10, 2, Some(15));

        assert_eq!(cfg.denim_activation_block_number(), Some(3));
        assert_eq!(cfg.l2_block_timestamp_millis(3), 16_000);
        assert_eq!(cfg.l2_block_timestamp_parts(3), (16, 0));
    }

    #[test]
    fn l2_block_full_millis_advances_by_200ms_after_activation() {
        let cfg = rollup_config_with_denim(10, 2, Some(15));

        let activation = cfg.l2_block_timestamp_millis(3);
        let next = cfg.l2_block_timestamp_millis(4);
        assert_eq!(
            next.saturating_sub(activation),
            RollupConfig::NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS
        );
        assert_eq!(next, 16_200);
        assert_eq!(cfg.l2_block_timestamp_parts(4), (16, 200));
    }

    #[test]
    fn l2_block_full_millis_keeps_fixed_200ms_cadence_in_denim_era() {
        let cfg = rollup_config_with_denim(10, 2, Some(15));

        let start_block = 3;
        let mut previous = cfg.l2_block_timestamp_millis(start_block);
        for block_number in (start_block + 1)..=14 {
            let current = cfg.l2_block_timestamp_millis(block_number);
            assert_eq!(
                current.saturating_sub(previous),
                RollupConfig::NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS
            );
            previous = current;
        }
    }

    #[test]
    fn l2_block_full_millis_without_denim_uses_legacy_formula() {
        let cfg = rollup_config_with_denim(11, 3, None);

        assert_eq!(cfg.denim_activation_block_number(), None);
        for block_number in [0_u64, 1, 2, 10, 100] {
            let expected =
                11u64.saturating_add(block_number.saturating_mul(3)).saturating_mul(1_000);
            assert_eq!(cfg.l2_block_timestamp_millis(block_number), expected);
            assert_eq!(cfg.l2_block_timestamp(block_number), expected / 1_000);
            assert_eq!(cfg.l2_block_timestamp_parts(block_number), (expected / 1_000, 0));
        }
    }

    #[test]
    fn denim_activation_block_number_returns_none_for_zero_block_time() {
        let cfg = rollup_config_with_denim(100, 0, Some(101));

        assert_eq!(cfg.denim_activation_block_number(), None);
        assert_eq!(cfg.l2_block_timestamp_millis(1), 100_000);
    }

    #[test]
    fn l2_block_full_millis_is_relative_to_nonzero_genesis_block() {
        let mut cfg = rollup_config_with_denim(10, 2, Some(15));
        cfg.genesis.l2.number = 50;

        assert_eq!(cfg.denim_activation_block_number(), Some(3));
        assert_eq!(cfg.l2_block_timestamp_millis(52), 14_000);
        assert_eq!(cfg.l2_block_timestamp_millis(53), 16_000);
        assert_eq!(cfg.l2_block_timestamp_millis(54), 16_200);
    }

    #[test]
    fn later_zenith_activation_does_not_change_denim_cadence() {
        let mut with_zenith = rollup_config_with_denim(10, 2, Some(15));
        with_zenith.upgrades.base.zenith = Some(20);
        let without_zenith = rollup_config_with_denim(10, 2, Some(15));

        for block_number in 0..30 {
            assert_eq!(
                with_zenith.l2_block_timestamp_millis(block_number),
                without_zenith.l2_block_timestamp_millis(block_number)
            );
        }
    }

    #[test]
    fn runtime_denim_reschedule_moves_native_cadence_boundary() {
        let chain_id = 9_100_099;
        let cfg = RollupConfig {
            l2_chain_id: Chain::from_id(chain_id),
            ..rollup_config_with_denim(10, 2, Some(20))
        };
        crate::RuntimeUpgradeRegistry::set_activation_timestamp(chain_id, BaseUpgrade::Denim, 15);

        assert_eq!(cfg.denim_activation_block_number(), Some(3));
        assert_eq!(cfg.l2_block_timestamp_millis(3), 16_000);
        assert_eq!(cfg.l2_block_timestamp_millis(4), 16_200);

        crate::RuntimeUpgradeRegistry::clear_chain(chain_id);
    }

    #[test]
    fn l2_block_full_millis_saturates() {
        let saturating = rollup_config_with_denim(u64::MAX, u64::MAX, None);
        assert_eq!(saturating.l2_block_timestamp_millis(1), u64::MAX);
    }
}
