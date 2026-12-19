//! L1 fee parameters read from the `L1Block` predeploy.

use alloy_primitives::{U256, uint};
use base_common_consensus::Predeploys;
use base_common_genesis::{BaseFeature, BaseUpgrade};
use base_common_l1_fees::L1FeeParams;
use evm2::{Evm, registry::HandlerResult};

use crate::BaseEvmTypes;

/// The `L1Block` predeploy, which stores the L1 attributes posted by each block's L1-info deposit.
///
/// Non-deposit transactions price their L1 data fee, operator fee, and Jovian DA footprint from
/// these attributes. Like the revm reference (`L1BlockInfo::try_fetch`), they are read once per
/// block, at the block's first non-deposit transaction, so they reflect the L1-info deposit that
/// opened the block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct L1Block;

impl L1Block {
    /// The L1 base fee storage slot.
    pub const L1_BASE_FEE_SLOT: U256 = uint!(1_U256);
    /// Stores the Ecotone 32-bit base fee and blob base fee scalars.
    pub const ECOTONE_L1_FEE_SCALARS_SLOT: U256 = uint!(3_U256);
    /// The pre-Ecotone L1 fee overhead storage slot.
    pub const L1_OVERHEAD_SLOT: U256 = uint!(5_U256);
    /// The pre-Ecotone L1 fee scalar storage slot.
    pub const L1_SCALAR_SLOT: U256 = uint!(6_U256);
    /// Stores the Ecotone L1 blob base fee.
    pub const ECOTONE_L1_BLOB_BASE_FEE_SLOT: U256 = uint!(7_U256);
    /// Stores the Isthmus operator fee scalar and constant, and the Jovian DA-footprint gas
    /// scalar.
    pub const OPERATOR_FEE_SCALARS_SLOT: U256 = uint!(8_U256);
    /// Byte offset of the 4-byte base fee scalar in [`Self::ECOTONE_L1_FEE_SCALARS_SLOT`].
    pub const BASE_FEE_SCALAR_OFFSET: usize = 16;
    /// Byte offset of the 4-byte blob base fee scalar in [`Self::ECOTONE_L1_FEE_SCALARS_SLOT`].
    pub const BLOB_BASE_FEE_SCALAR_OFFSET: usize = 20;
    /// Byte offset of the 2-byte DA-footprint gas scalar in [`Self::OPERATOR_FEE_SCALARS_SLOT`].
    pub const DA_FOOTPRINT_GAS_SCALAR_OFFSET: usize = 18;
    /// Byte offset of the 4-byte operator fee scalar in [`Self::OPERATOR_FEE_SCALARS_SLOT`].
    pub const OPERATOR_FEE_SCALAR_OFFSET: usize = 20;
    /// Byte offset of the 8-byte operator fee constant in [`Self::OPERATOR_FEE_SCALARS_SLOT`].
    pub const OPERATOR_FEE_CONSTANT_OFFSET: usize = 24;

    /// Returns the L1 data fee for the EIP-2718 bytes `enveloped` at the active upgrade, reusing
    /// the `FastLZ` size the block executor cached in [`BaseEvmExt::tx_fastlz_size`] (and
    /// clearing it) instead of compressing the transaction a second time.
    ///
    /// [`BaseEvmExt::tx_fastlz_size`]: crate::BaseEvmExt::tx_fastlz_size
    pub fn tx_l1_fee(evm: &mut Evm<'_, BaseEvmTypes>, enveloped: &[u8]) -> U256 {
        let upgrade = evm.config_spec_id().upgrade();
        let fastlz_size = evm.ext_mut().tx_fastlz_size.take();
        let params = &evm.block().ext;
        match fastlz_size {
            Some(size) if upgrade.is_feature_enabled(BaseFeature::FastLzL1Fees) => {
                params.calculate_tx_l1_cost_fjord_with_fastlz_size(enveloped, size)
            }
            _ => params.calculate_tx_l1_cost(enveloped, upgrade),
        }
    }

    /// Returns whether the block environment extension holds the parameters
    /// [`ensure_fee_params`](Self::ensure_fee_params) loaded for the current block.
    pub fn fee_params_loaded(evm: &Evm<'_, BaseEvmTypes>) -> bool {
        evm.ext().l1_fee_params == Some((evm.block().number, evm.block().ext))
    }

    /// Loads the current block's L1 fee parameters into the block environment extension, unless
    /// they are already loaded for this block.
    pub fn ensure_fee_params(evm: &mut Evm<'_, BaseEvmTypes>) -> HandlerResult<()> {
        if Self::fee_params_loaded(evm) {
            return Ok(());
        }
        let mut block = *evm.block();
        block.ext = Self::fetch_fee_params(evm)?;
        evm.set_block(block);
        evm.ext_mut().l1_fee_params = Some((block.number, block.ext));
        Ok(())
    }

    /// Reads the L1 fee parameters from the predeploy's accepted state, without marking any
    /// account or slot as accessed by the current transaction.
    pub fn fetch_fee_params(evm: &mut Evm<'_, BaseEvmTypes>) -> HandlerResult<L1FeeParams> {
        let upgrade = evm.config_spec_id().upgrade();
        Ok(Self::read_fee_params(upgrade, |slot| {
            evm.state_mut().storage_slot_untracked(&Predeploys::L1_BLOCK_INFO, &slot)
        })?)
    }

    /// Decodes the L1 fee parameters active under `upgrade` from `L1Block` storage slots fetched
    /// with `read`, so callers outside execution (for example a payload builder reading its
    /// block's accepted state) price fees exactly as execution does.
    pub fn read_fee_params<E>(
        upgrade: BaseUpgrade,
        mut read: impl FnMut(U256) -> Result<U256, E>,
    ) -> Result<L1FeeParams, E> {
        let mut params =
            L1FeeParams { l1_base_fee: read(Self::L1_BASE_FEE_SLOT)?, ..Default::default() };
        if !upgrade.is_feature_enabled(BaseFeature::BlobAwareL1Fees) {
            params.l1_base_fee_scalar = read(Self::L1_SCALAR_SLOT)?;
            params.l1_fee_overhead = Some(read(Self::L1_OVERHEAD_SLOT)?);
            return Ok(params);
        }

        params.l1_blob_base_fee = Some(read(Self::ECOTONE_L1_BLOB_BASE_FEE_SLOT)?);
        let scalars = read(Self::ECOTONE_L1_FEE_SCALARS_SLOT)?.to_be_bytes::<32>();
        let base_fee_scalar = &scalars[Self::BASE_FEE_SCALAR_OFFSET..][..4];
        let blob_base_fee_scalar = &scalars[Self::BLOB_BASE_FEE_SCALAR_OFFSET..][..4];
        params.l1_base_fee_scalar = U256::from_be_slice(base_fee_scalar);
        params.l1_blob_base_fee_scalar = Some(U256::from_be_slice(blob_base_fee_scalar));
        // Ecotone blocks posted before the scalars were set keep the Bedrock cost function.
        params.empty_ecotone_scalars = base_fee_scalar == [0; 4] && blob_base_fee_scalar == [0; 4];
        if params.empty_ecotone_scalars {
            params.l1_fee_overhead = Some(read(Self::L1_OVERHEAD_SLOT)?);
        }

        let operator_fee = upgrade.is_feature_enabled(BaseFeature::OperatorFee);
        let da_footprint = upgrade.is_feature_enabled(BaseFeature::DaFootprint);
        if operator_fee || da_footprint {
            let packed = read(Self::OPERATOR_FEE_SCALARS_SLOT)?.to_be_bytes::<32>();
            if operator_fee {
                params.operator_fee_scalar =
                    Some(U256::from_be_slice(&packed[Self::OPERATOR_FEE_SCALAR_OFFSET..][..4]));
                params.operator_fee_constant =
                    Some(U256::from_be_slice(&packed[Self::OPERATOR_FEE_CONSTANT_OFFSET..][..8]));
            }
            if da_footprint {
                params.da_footprint_gas_scalar =
                    Some(U256::from_be_slice(&packed[Self::DA_FOOTPRINT_GAS_SCALAR_OFFSET..][..2]));
            }
        }
        Ok(params)
    }
}

#[cfg(test)]
mod tests {
    use core::convert::Infallible;

    use super::*;

    #[test]
    fn read_fee_params_decodes_slots_per_upgrade() {
        let populated = |slot: u8| {
            U256::from_be_bytes::<32>(core::array::from_fn(|i| {
                slot.wrapping_mul(32).wrapping_add(i as u8 + 1)
            }))
        };
        let read = |upgrade: BaseUpgrade, slots: &dyn Fn(u8) -> U256| {
            L1Block::read_fee_params(upgrade, |slot| Ok::<_, Infallible>(slots(slot.to::<u8>())))
                .unwrap()
        };

        // Bedrock reads base fee, overhead, and scalar directly from slots 1, 5, 6.
        let bedrock = read(BaseUpgrade::Bedrock, &populated);
        assert_eq!(bedrock.l1_base_fee, populated(1));
        assert_eq!(bedrock.l1_fee_overhead, Some(populated(5)));
        assert_eq!(bedrock.l1_base_fee_scalar, populated(6));
        assert!(!bedrock.empty_ecotone_scalars);
        assert_eq!(bedrock.da_footprint_gas_scalar, None);

        // Ecotone decodes packed scalars from slot 3 (base at 16..20, blob at 20..24) and blob
        // base fee from slot 7.
        let ecotone = read(BaseUpgrade::Ecotone, &populated);
        assert_eq!(ecotone.l1_base_fee, populated(1));
        assert_eq!(ecotone.l1_fee_overhead, None);
        assert_eq!(ecotone.l1_base_fee_scalar, U256::from(0x7172_7374_u32));
        assert_eq!(ecotone.l1_blob_base_fee, Some(populated(7)));
        assert_eq!(ecotone.l1_blob_base_fee_scalar, Some(U256::from(0x7576_7778_u32)));
        assert!(!ecotone.empty_ecotone_scalars);
        assert_eq!(ecotone.operator_fee_scalar, None);
        assert_eq!(ecotone.operator_fee_constant, None);
        assert_eq!(ecotone.da_footprint_gas_scalar, None);

        // Empty Ecotone scalars fall back to Bedrock overhead slot while keeping zero scalars.
        let empty_scalars = |slot: u8| match slot {
            3 | 7 => U256::ZERO,
            _ => populated(slot),
        };
        let fallback = read(BaseUpgrade::Ecotone, &empty_scalars);
        assert!(fallback.empty_ecotone_scalars);
        assert_eq!(fallback.l1_fee_overhead, Some(populated(5)));
        assert_eq!(fallback.l1_base_fee_scalar, U256::ZERO);
        assert_eq!(fallback.l1_blob_base_fee_scalar, Some(U256::ZERO));

        // Isthmus adds operator fee params from slot 8 (scalar at 20..24, constant at 24..32);
        // Jovian adds DA footprint scalar from slot 8 (at 18..20).
        let isthmus = read(BaseUpgrade::Isthmus, &populated);
        assert_eq!(isthmus.operator_fee_scalar, Some(U256::from(0x1516_1718_u32)));
        assert_eq!(isthmus.operator_fee_constant, Some(U256::from(0x191a_1b1c_1d1e_1f20_u64)));
        assert_eq!(isthmus.da_footprint_gas_scalar, None);

        let jovian = read(BaseUpgrade::Jovian, &populated);
        assert_eq!(jovian.operator_fee_scalar, Some(U256::from(0x1516_1718_u32)));
        assert_eq!(jovian.operator_fee_constant, Some(U256::from(0x191a_1b1c_1d1e_1f20_u64)));
        assert_eq!(jovian.da_footprint_gas_scalar, Some(U256::from(0x1314_u16)));
    }
}
