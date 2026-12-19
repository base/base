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

    use base_common_evm::{BaseSpecId, L1BlockInfo};
    use revm::database::InMemoryDB;

    use super::*;

    /// Decoding must match the revm reference's `L1BlockInfo::try_fetch` at every fork, both with
    /// populated slots and with the empty Ecotone scalars that fall back to the Bedrock formula.
    #[test]
    fn read_fee_params_matches_revm() {
        // A distinct byte at every position of every slot, so a field read from the wrong slot or
        // byte offset shows up.
        let populated = |slot: u8| {
            U256::from_be_bytes::<32>(core::array::from_fn(|i| {
                slot.wrapping_mul(32).wrapping_add(i as u8 + 1)
            }))
        };
        let empty_scalars = |slot: u8| match slot {
            3 | 7 => U256::ZERO,
            _ => populated(slot),
        };
        for slots in [&populated as &dyn Fn(u8) -> U256, &empty_scalars] {
            let mut db = InMemoryDB::default();
            for slot in 0..=8 {
                db.insert_account_storage(Predeploys::L1_BLOCK_INFO, U256::from(slot), slots(slot))
                    .unwrap();
            }
            for upgrade in BaseUpgrade::EXECUTION_VARIANTS {
                let evm2 = L1Block::read_fee_params(upgrade, |slot| {
                    Ok::<_, Infallible>(slots(slot.to::<u8>()))
                })
                .unwrap();
                let revm =
                    L1BlockInfo::try_fetch(&mut db, U256::ZERO, BaseSpecId::new(upgrade)).unwrap();
                let revm = L1FeeParams {
                    l1_base_fee: revm.l1_base_fee,
                    l1_fee_overhead: revm.l1_fee_overhead,
                    l1_base_fee_scalar: revm.l1_base_fee_scalar,
                    l1_blob_base_fee: revm.l1_blob_base_fee,
                    l1_blob_base_fee_scalar: revm.l1_blob_base_fee_scalar,
                    operator_fee_scalar: revm.operator_fee_scalar,
                    operator_fee_constant: revm.operator_fee_constant,
                    empty_ecotone_scalars: revm.empty_ecotone_scalars,
                    da_footprint_gas_scalar: revm.da_footprint_gas_scalar.map(U256::from),
                };
                assert_eq!(evm2, revm, "fee params diverged at {upgrade:?}");
            }
        }
    }
}
