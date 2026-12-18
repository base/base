//! The head a check reads at: its block, the rules of the next block, and the rollup fee
//! parameters the head's state carries.

use core::num::NonZeroU64;

use alloy_eips::BlockNumHash;
use alloy_primitives::U256;
use base_common_evm::L1BlockInfo;
use base_common_flz::NON_ZERO_BYTE_COST;
use base_common_genesis::{BaseFeature, BaseUpgrade, RollupConfig};
use base_common_l1_fees::{
    L1FeeParams, OPERATOR_FEE_JOVIAN_MULTIPLIER, OPERATOR_FEE_SCALAR_DECIMAL,
};
use base_mempool::{Prices, Ratio};

/// Why a head cannot be checked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HeadError {
    /// The L1 data fee at this head follows the Bedrock formula, whose overhead is not linear in
    /// the transaction size. Every Base chain prices with a later formula.
    #[error("L1 data fee priced with the Bedrock formula")]
    BedrockFees,
}

/// A block a check reads state at, with what the rules need from it.
///
/// The fork rules are those of the upgrade active at the head's time, the earliest the next block
/// can be: at a fork, the first block's transactions are checked by the rules before it. Rollup
/// fees are priced on the L1 info in the head's state: the next block's
/// is not known before it is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    id: BlockNumHash,
    timestamp_ms: u64,
    gas_limit: u64,
    upgrade: BaseUpgrade,
    fees: L1FeeParams,
}

impl Head {
    /// Divisor of the Fjord L1 data fee: the estimated size is scaled by `1e6` and the fee
    /// scalars by another `1e6`.
    const FJORD_DIVISOR: NonZeroU64 = NonZeroU64::new(1_000_000_000_000).unwrap();

    /// Divisor of the Ecotone L1 data fee: `16` gas per byte and scalars scaled by `1e6`.
    const ECOTONE_DIVISOR: NonZeroU64 = NonZeroU64::new(NON_ZERO_BYTE_COST * 1_000_000).unwrap();

    /// Divisor of the operator fee scalar before Jovian.
    const OPERATOR_DIVISOR: NonZeroU64 = NonZeroU64::new(OPERATOR_FEE_SCALAR_DECIMAL).unwrap();

    /// The full-block interval before subsecond blocks, in milliseconds.
    pub const LEGACY_BLOCK_INTERVAL_MS: u64 = 2_000;

    /// Builds a head from the rollup fee parameters `fees` of its state, refusing one whose
    /// rollup fees cannot be priced.
    pub const fn new(
        id: BlockNumHash,
        timestamp_ms: u64,
        gas_limit: u64,
        upgrade: BaseUpgrade,
        fees: L1FeeParams,
    ) -> Result<Self, HeadError> {
        if !upgrade.is_feature_enabled(BaseFeature::BlobAwareL1Fees) || fees.empty_ecotone_scalars {
            return Err(HeadError::BedrockFees);
        }
        Ok(Self { id, timestamp_ms, gas_limit, upgrade, fees })
    }

    /// Builds the head from the L1 info its block carries, which is what its state holds once
    /// the block executed: a node reads it from the block's first transaction without reading
    /// state. `upgrade` is the one active at the head's time.
    pub fn from_l1_info(
        id: BlockNumHash,
        timestamp_ms: u64,
        gas_limit: u64,
        upgrade: BaseUpgrade,
        info: &L1BlockInfo,
    ) -> Result<Self, HeadError> {
        let fees = L1FeeParams {
            l1_base_fee: info.l1_base_fee,
            l1_fee_overhead: info.l1_fee_overhead,
            l1_base_fee_scalar: info.l1_base_fee_scalar,
            l1_blob_base_fee: info.l1_blob_base_fee,
            l1_blob_base_fee_scalar: info.l1_blob_base_fee_scalar,
            operator_fee_scalar: info.operator_fee_scalar,
            operator_fee_constant: info.operator_fee_constant,
            empty_ecotone_scalars: info.empty_ecotone_scalars,
            da_footprint_gas_scalar: info.da_footprint_gas_scalar.map(U256::from),
        };
        Self::new(id, timestamp_ms, gas_limit, upgrade, fees)
    }

    /// The block whose state is read.
    pub const fn id(&self) -> BlockNumHash {
        self.id
    }

    /// Its timestamp, in milliseconds.
    pub const fn timestamp_ms(&self) -> u64 {
        self.timestamp_ms
    }

    /// Its gas limit.
    pub const fn gas_limit(&self) -> u64 {
        self.gas_limit
    }

    /// The upgrade active at the head's time.
    pub const fn upgrade(&self) -> BaseUpgrade {
        self.upgrade
    }

    /// Whether `feature` is active in the next block.
    pub const fn has(&self, feature: BaseFeature) -> bool {
        self.upgrade.is_feature_enabled(feature)
    }

    /// The full-block interval of the next block, in milliseconds.
    pub const fn block_interval_ms(&self) -> u64 {
        if self.has(BaseFeature::SubsecondBlocks) {
            RollupConfig::NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS
        } else {
            Self::LEGACY_BLOCK_INTERVAL_MS
        }
    }

    /// The rollup fee prices at the head, in the form the pool applies to every transaction.
    ///
    /// Each formula is `units * num / den`: Fjord prices the `FastLZ` size estimate, Ecotone the
    /// calldata gas. The operator fee is linear in gas from Isthmus, multiplied by 100 instead
    /// of divided by `1e6` from Jovian.
    pub fn prices(&self) -> Prices {
        let fees = &self.fees;
        let scaled = fees
            .l1_base_fee
            .saturating_mul(U256::from(NON_ZERO_BYTE_COST))
            .saturating_mul(fees.l1_base_fee_scalar)
            .saturating_add(
                fees.l1_blob_base_fee
                    .unwrap_or_default()
                    .saturating_mul(fees.l1_blob_base_fee_scalar.unwrap_or_default()),
            );
        let den = if self.has(BaseFeature::FastLzL1Fees) {
            Self::FJORD_DIVISOR
        } else {
            Self::ECOTONE_DIVISOR
        };
        let l1 = Ratio { num: scaled, den };
        if !self.has(BaseFeature::OperatorFee) {
            return Prices { l1, ..Prices::ZERO };
        }
        let scalar = fees.operator_fee_scalar.unwrap_or_default();
        let operator = if self.has(BaseFeature::ScaledOperatorFees) {
            Ratio {
                num: scalar.saturating_mul(U256::from(OPERATOR_FEE_JOVIAN_MULTIPLIER)),
                den: NonZeroU64::MIN,
            }
        } else {
            Ratio { num: scalar, den: Self::OPERATOR_DIVISOR }
        };
        Prices { l1, operator, operator_constant: fees.operator_fee_constant.unwrap_or_default() }
    }

    /// The size the L1 data fee of the encoded transaction `encoded` is priced on, in the unit
    /// of [`Prices::l1`]: from Fjord its `FastLZ` size estimate `estimated_size`, scaled by `1e6`
    /// as [`tx_estimated_size_fjord`](base_common_flz::tx_estimated_size_fjord) returns it, and
    /// the calldata gas of `encoded` before.
    pub fn l1_units(&self, encoded: &[u8], estimated_size: u64) -> u64 {
        if self.has(BaseFeature::FastLzL1Fees) {
            estimated_size
        } else {
            L1FeeParams::data_gas(encoded, self.upgrade).saturating_to()
        }
    }

    /// The DA footprint of a transaction whose `FastLZ` size estimate is `estimated_size`,
    /// scaled as for [`Self::l1_units`], which must fit in a block's gas limit; zero before
    /// Jovian.
    pub fn da_footprint(&self, estimated_size: u64) -> u64 {
        if !self.has(BaseFeature::DaFootprint) {
            return 0;
        }
        self.fees.jovian_da_footprint_of_estimate(estimated_size)
    }
}
