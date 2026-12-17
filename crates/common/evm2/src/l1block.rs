//! Contains the `[L1BlockInfo]` type and its implementation.
use alloy_primitives::{U256, uint};
use base_common_consensus::Predeploys;
use base_common_genesis::BaseFeature;
use base_common_l1_fees::L1FeeParams;
use evm2::{DatabaseError, Evm, evm::Database};

use crate::{BaseEvmTypes, BaseSpecId, BaseTxEnvelope};

/// L1 block info
///
/// We can extract L1 epoch data from each L2 block, by looking at the `setL1BlockValues`
/// transaction data. This data is then used to calculate the L1 cost of a transaction.
///
/// Here is the format of the `setL1BlockValues` transaction data:
///
/// setL1BlockValues(uint64 _number, uint64 _timestamp, uint256 _basefee, bytes32 _hash,
/// uint64 _sequenceNumber, bytes32 _batcherHash, uint256 _l1FeeOverhead, uint256 _l1FeeScalar)
///
/// For now, we only care about the fields necessary for L1 cost calculation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct L1BlockInfo {
    /// The L2 block number. If not same as the one in the context,
    /// `L1BlockInfo` is not valid and will be reloaded from the database.
    pub l2_block: Option<U256>,
    /// The base fee of the L1 origin block.
    pub l1_base_fee: U256,
    /// The current L1 fee overhead. None if Ecotone is activated.
    pub l1_fee_overhead: Option<U256>,
    /// The current L1 fee scalar.
    pub l1_base_fee_scalar: U256,
    /// The current L1 blob base fee. None if Ecotone is not activated, except if `empty_ecotone_scalars` is `true`.
    pub l1_blob_base_fee: Option<U256>,
    /// The current L1 blob base fee scalar. None if Ecotone is not activated.
    pub l1_blob_base_fee_scalar: Option<U256>,
    /// The operator fee scalar. None if Isthmus is not activated.
    pub operator_fee_scalar: Option<U256>,
    /// The operator fee constant. None if Isthmus is not activated.
    pub operator_fee_constant: Option<U256>,
    /// Da footprint gas scalar. Used to set the DA footprint block limit on the L2. Always null prior to the Jovian upgrade.
    pub da_footprint_gas_scalar: Option<u16>,
    /// True if Ecotone is activated, but the L1 fee scalars have not yet been set.
    pub empty_ecotone_scalars: bool,
    /// Last calculated l1 fee cost. Uses as a cache between validation and pre execution stages.
    pub tx_l1_cost: Option<U256>,
}

impl L1BlockInfo {
    /// The two 4-byte Ecotone fee scalar values are packed into the same storage slot as the
    /// 8-byte sequence number. Byte offset within the storage slot of the 4-byte baseFeeScalar
    /// attribute.
    pub const BASE_FEE_SCALAR_OFFSET: usize = 16;
    /// The two 4-byte Ecotone fee scalar values are packed into the same storage slot as the
    /// 8-byte sequence number. Byte offset within the storage slot of the 4-byte blobBaseFeeScalar
    /// attribute.
    pub const BLOB_BASE_FEE_SCALAR_OFFSET: usize = 20;
    /// The Isthmus operator fee scalar values are similarly packed. Byte offset within the storage
    /// slot of the 4-byte operatorFeeScalar attribute.
    pub const OPERATOR_FEE_SCALAR_OFFSET: usize = 20;
    /// The Isthmus operator fee scalar values are similarly packed. Byte offset within the storage
    /// slot of the 8-byte operatorFeeConstant attribute.
    pub const OPERATOR_FEE_CONSTANT_OFFSET: usize = 24;
    /// The Jovian daFootprintGasScalar value is packed into a single storage slot. Byte offset
    /// within the storage slot of the 16-byte daFootprintGasScalar attribute.
    pub const DA_FOOTPRINT_GAS_SCALAR_OFFSET: usize = 18;
    /// Fixed point decimal scaling factor for the operator fee scalar (6 decimal points of
    /// precision).
    pub const OPERATOR_FEE_SCALAR_DECIMAL: u64 = base_common_l1_fees::OPERATOR_FEE_SCALAR_DECIMAL;
    /// Jovian multiplier applied to the operator fee scalar component.
    pub const OPERATOR_FEE_JOVIAN_MULTIPLIER: u64 =
        base_common_l1_fees::OPERATOR_FEE_JOVIAN_MULTIPLIER;
    /// The L1 base fee storage slot.
    pub const L1_BASE_FEE_SLOT: U256 = uint!(1_U256);
    /// The L1 overhead storage slot.
    pub const L1_OVERHEAD_SLOT: U256 = uint!(5_U256);
    /// The L1 scalar storage slot.
    pub const L1_SCALAR_SLOT: U256 = uint!(6_U256);
    /// Added in Ecotone; stores the L1 blobBaseFee attribute.
    pub const ECOTONE_L1_BLOB_BASE_FEE_SLOT: U256 = uint!(7_U256);
    /// As of Ecotone, stores the 32-bit basefeeScalar and blobBaseFeeScalar attributes at offsets
    /// [`Self::BASE_FEE_SCALAR_OFFSET`] and [`Self::BLOB_BASE_FEE_SCALAR_OFFSET`] respectively.
    pub const ECOTONE_L1_FEE_SCALARS_SLOT: U256 = uint!(3_U256);
    /// Stores the 32-bit operatorFeeScalar and operatorFeeConstant attributes at offsets
    /// [`Self::OPERATOR_FEE_SCALAR_OFFSET`] and [`Self::OPERATOR_FEE_CONSTANT_OFFSET`]
    /// respectively.
    pub const OPERATOR_FEE_SCALARS_SLOT: U256 = uint!(8_U256);
    /// As of Jovian, stores the 16-bit daFootprintGasScalar attribute at offset
    /// [`Self::DA_FOOTPRINT_GAS_SCALAR_OFFSET`].
    pub const DA_FOOTPRINT_GAS_SCALAR_SLOT: U256 = uint!(8_U256);
    /// An empty 64-bit set of scalar values.
    pub const EMPTY_SCALARS: [u8; 8] = [0u8; 8];

    /// Fetch the DA footprint gas scalar from the database.
    pub fn fetch_da_footprint_gas_scalar<DB: Database>(db: &mut DB) -> Result<u16, DB::Error> {
        Ok(Self::decode_da_scalar(
            db.get_storage(&Predeploys::L1_BLOCK_INFO, &Self::DA_FOOTPRINT_GAS_SCALAR_SLOT)?,
        ))
    }

    const fn decode_da_scalar(value: U256) -> u16 {
        let da_footprint_gas_scalar_slot = value.to_be_bytes::<32>();

        // Extract the first 2 bytes directly as a u16 in big-endian format
        let bytes = [
            da_footprint_gas_scalar_slot[Self::DA_FOOTPRINT_GAS_SCALAR_OFFSET],
            da_footprint_gas_scalar_slot[Self::DA_FOOTPRINT_GAS_SCALAR_OFFSET + 1],
        ];
        u16::from_be_bytes(bytes)
    }

    /// Try to fetch the L1 block info from the database, post-Isthmus.
    fn try_fetch_isthmus<E>(
        &mut self,
        read: &mut impl FnMut(U256) -> Result<U256, E>,
    ) -> Result<(), E> {
        // Post-isthmus L1 block info
        let operator_fee_scalars = read(Self::OPERATOR_FEE_SCALARS_SLOT)?.to_be_bytes::<32>();

        // The `operator_fee_scalar` is stored as a big endian u32 at
        // OPERATOR_FEE_SCALAR_OFFSET.
        self.operator_fee_scalar = Some(U256::from_be_slice(
            operator_fee_scalars
                [Self::OPERATOR_FEE_SCALAR_OFFSET..Self::OPERATOR_FEE_SCALAR_OFFSET + 4]
                .as_ref(),
        ));
        // The `operator_fee_constant` is stored as a big endian u64 at
        // OPERATOR_FEE_CONSTANT_OFFSET.
        self.operator_fee_constant = Some(U256::from_be_slice(
            operator_fee_scalars
                [Self::OPERATOR_FEE_CONSTANT_OFFSET..Self::OPERATOR_FEE_CONSTANT_OFFSET + 8]
                .as_ref(),
        ));

        Ok(())
    }

    /// Try to fetch the L1 block info from the database, post-Ecotone.
    fn try_fetch_ecotone<E>(
        &mut self,
        read: &mut impl FnMut(U256) -> Result<U256, E>,
    ) -> Result<(), E> {
        self.l1_blob_base_fee = Some(read(Self::ECOTONE_L1_BLOB_BASE_FEE_SLOT)?);

        let l1_fee_scalars = read(Self::ECOTONE_L1_FEE_SCALARS_SLOT)?.to_be_bytes::<32>();

        self.l1_base_fee_scalar = U256::from_be_slice(
            l1_fee_scalars[Self::BASE_FEE_SCALAR_OFFSET..Self::BASE_FEE_SCALAR_OFFSET + 4].as_ref(),
        );

        let l1_blob_base_fee = U256::from_be_slice(
            l1_fee_scalars
                [Self::BLOB_BASE_FEE_SCALAR_OFFSET..Self::BLOB_BASE_FEE_SCALAR_OFFSET + 4]
                .as_ref(),
        );
        self.l1_blob_base_fee_scalar = Some(l1_blob_base_fee);

        // Check if the L1 fee scalars are empty. If so, we use the Bedrock cost function.
        // The L1 fee overhead is only necessary if `empty_ecotone_scalars` is true, as it was deprecated in Ecotone.
        self.empty_ecotone_scalars = l1_blob_base_fee.is_zero()
            && l1_fee_scalars[Self::BASE_FEE_SCALAR_OFFSET..Self::BLOB_BASE_FEE_SCALAR_OFFSET + 4]
                == Self::EMPTY_SCALARS;
        self.l1_fee_overhead =
            self.empty_ecotone_scalars.then(|| read(Self::L1_OVERHEAD_SLOT)).transpose()?;

        Ok(())
    }

    /// Try to fetch the L1 block info from the database.
    pub fn try_fetch<DB: Database>(
        db: &mut DB,
        l2_block: U256,
        spec_id: BaseSpecId,
    ) -> Result<Self, DB::Error> {
        // Ensure the L1 Block account is loaded into the cache.
        let _ = db.get_account(&Predeploys::L1_BLOCK_INFO)?;
        Self::read(l2_block, spec_id, |slot| db.get_storage(&Predeploys::L1_BLOCK_INFO, &slot))
    }

    /// Loads the committed L1 attributes deposit's fee parameters into this block environment.
    pub fn refresh(evm: &mut Evm<'_, BaseEvmTypes>) -> Result<(), DatabaseError> {
        let mut block = *evm.block();
        block.ext = Self::read(block.number, evm.config_spec_id(), |slot| {
            evm.state_mut().storage_slot_untracked(&Predeploys::L1_BLOCK_INFO, &slot)
        })?
        .params();
        evm.set_block(block);
        Ok(())
    }

    fn read<E>(
        l2_block: U256,
        spec_id: BaseSpecId,
        mut read: impl FnMut(U256) -> Result<U256, E>,
    ) -> Result<Self, E> {
        let mut out = Self {
            l2_block: Some(l2_block),
            l1_base_fee: read(Self::L1_BASE_FEE_SLOT)?,
            ..Default::default()
        };

        // Post-Ecotone
        if !spec_id.is_feature_enabled(BaseFeature::BlobAwareL1Fees) {
            out.l1_base_fee_scalar = read(Self::L1_SCALAR_SLOT)?;
            out.l1_fee_overhead = Some(read(Self::L1_OVERHEAD_SLOT)?);

            return Ok(out);
        }

        out.try_fetch_ecotone(&mut read)?;

        // Post-Isthmus L1 block info
        if spec_id.is_feature_enabled(BaseFeature::OperatorFee) {
            out.try_fetch_isthmus(&mut read)?;
        }

        // Jovian and later
        if spec_id.is_feature_enabled(BaseFeature::DaFootprint) {
            out.da_footprint_gas_scalar =
                Some(Self::decode_da_scalar(read(Self::DA_FOOTPRINT_GAS_SCALAR_SLOT)?));
        }

        Ok(out)
    }

    /// Calculate the operator fee for executing this transaction.
    ///
    /// Introduced in isthmus. Prior to isthmus, the operator fee is always zero.
    pub fn operator_fee_charge(&self, input: &[u8], gas_limit: U256, spec_id: BaseSpecId) -> U256 {
        // If the input is a deposit transaction or empty, the default value is zero.
        if input.is_empty() || input.first() == Some(&0x7E) {
            return U256::ZERO;
        }

        self.operator_fee_charge_inner(gas_limit, spec_id)
    }

    /// Calculate the operator fee for the given `gas`.
    ///
    /// Missing scalars fall back to zero so the txpool bootstrap window (post-Isthmus tx
    /// evaluated before the first L1 attributes deposit seeds these fields) does not panic;
    /// this matches the execution path, where uninitialized `L1_BLOCK_INFO` slots read as zero.
    fn operator_fee_charge_inner(&self, gas: U256, spec_id: BaseSpecId) -> U256 {
        self.params().operator_fee_charge_inner(gas, spec_id.upgrade())
    }

    /// Calculate the operator fee for executing this transaction.
    ///
    /// Introduced in isthmus. Prior to isthmus, the operator fee is always zero.
    pub fn operator_fee_refund(&self, gas_limit: u64, gas_used: u64, spec_id: BaseSpecId) -> U256 {
        if !spec_id.is_feature_enabled(BaseFeature::OperatorFee) {
            return U256::ZERO;
        }

        let operator_cost_gas_limit =
            self.operator_fee_charge_inner(U256::from(gas_limit), spec_id);
        let operator_cost_gas_used = self.operator_fee_charge_inner(U256::from(gas_used), spec_id);

        operator_cost_gas_limit.saturating_sub(operator_cost_gas_used)
    }

    /// Calculate the data gas for posting the transaction on L1. Calldata costs 16 gas per byte
    /// after compression.
    ///
    /// Prior to fjord, calldata costs 16 gas per non-zero byte and 4 gas per zero byte.
    ///
    /// Prior to regolith, an extra 68 non-zero bytes were included in the rollup data costs to
    /// account for the empty signature.
    pub fn data_gas(&self, input: &[u8], spec_id: BaseSpecId) -> U256 {
        L1FeeParams::data_gas(input, spec_id.upgrade())
    }

    /// Clears the cached L1 cost of the transaction.
    pub const fn clear_tx_l1_cost(&mut self) {
        self.tx_l1_cost = None;
    }

    /// Calculate additional transaction cost with `BaseTxEnvelope`.
    ///
    /// Internally calls [`L1BlockInfo::tx_cost`].
    pub fn tx_cost_with_tx(&mut self, tx: &BaseTxEnvelope, spec: BaseSpecId) -> Option<U256> {
        // account for additional cost of l1 fee and operator fee
        let enveloped_tx = tx.enveloped()?;
        let gas_limit = U256::from(tx.gas_limit());
        // Fill the per-transaction L1 cost cache first so a FastLZ size the transaction already
        // carries is used instead of being recomputed by `tx_cost`.
        self.calculate_tx_l1_cost_with_fastlz_size(enveloped_tx, tx.fastlz_size(), spec);
        Some(self.tx_cost(enveloped_tx, gas_limit, spec))
    }

    /// Calculate additional transaction cost.
    #[inline]
    pub fn tx_cost(&mut self, enveloped_tx: &[u8], gas_limit: U256, spec: BaseSpecId) -> U256 {
        // compute L1 cost
        let mut additional_cost = self.calculate_tx_l1_cost(enveloped_tx, spec);

        // compute operator fee
        if spec.is_feature_enabled(BaseFeature::OperatorFee) {
            let operator_fee_charge = self.operator_fee_charge(enveloped_tx, gas_limit, spec);
            additional_cost = additional_cost.saturating_add(operator_fee_charge);
        }

        additional_cost
    }

    /// Calculate the gas cost of a transaction based on L1 block data posted on L2, depending on the [`BaseSpecId`] passed.
    pub fn calculate_tx_l1_cost(&mut self, input: &[u8], spec_id: BaseSpecId) -> U256 {
        self.calculate_tx_l1_cost_with_fastlz_size(input, None, spec_id)
    }

    /// [`Self::calculate_tx_l1_cost`], using `fastlz_size` as the `FastLZ` compressed size of
    /// `input` post-Fjord instead of recomputing it. `fastlz_size` must equal
    /// `flz_compress_len(input)`.
    pub fn calculate_tx_l1_cost_with_fastlz_size(
        &mut self,
        input: &[u8],
        fastlz_size: Option<u32>,
        spec_id: BaseSpecId,
    ) -> U256 {
        if let Some(tx_l1_cost) = self.tx_l1_cost {
            return tx_l1_cost;
        }
        // If the input is a deposit transaction or empty, the default value is zero.
        let tx_l1_cost = if input.is_empty() || input.first() == Some(&0x7E) {
            return U256::ZERO;
        } else if spec_id.is_feature_enabled(BaseFeature::FastLzL1Fees) {
            fastlz_size.map_or_else(
                || self.calculate_tx_l1_cost_fjord(input),
                |size| self.params().calculate_tx_l1_cost_fjord_with_fastlz_size(input, size),
            )
        } else if spec_id.is_feature_enabled(BaseFeature::BlobAwareL1Fees) {
            self.calculate_tx_l1_cost_ecotone(input, spec_id)
        } else {
            self.calculate_tx_l1_cost_bedrock(input, spec_id)
        };

        self.tx_l1_cost = Some(tx_l1_cost);
        tx_l1_cost
    }

    /// Constructs the engine-neutral fee parameters from this block info.
    pub fn params(&self) -> L1FeeParams {
        L1FeeParams {
            l1_base_fee: self.l1_base_fee,
            l1_fee_overhead: self.l1_fee_overhead,
            l1_base_fee_scalar: self.l1_base_fee_scalar,
            l1_blob_base_fee: self.l1_blob_base_fee,
            l1_blob_base_fee_scalar: self.l1_blob_base_fee_scalar,
            operator_fee_scalar: self.operator_fee_scalar,
            operator_fee_constant: self.operator_fee_constant,
            empty_ecotone_scalars: self.empty_ecotone_scalars,
            da_footprint_gas_scalar: self.da_footprint_gas_scalar.map(U256::from),
        }
    }

    /// Calculate the gas cost of a transaction based on L1 block data posted on L2, pre-Ecotone.
    fn calculate_tx_l1_cost_bedrock(&self, input: &[u8], spec_id: BaseSpecId) -> U256 {
        self.params().calculate_tx_l1_cost_bedrock(input, spec_id.upgrade())
    }

    /// Calculate the gas cost of a transaction based on L1 block data posted on L2, post-Ecotone.
    fn calculate_tx_l1_cost_ecotone(&self, input: &[u8], spec_id: BaseSpecId) -> U256 {
        self.params().calculate_tx_l1_cost_ecotone(input, spec_id.upgrade())
    }

    /// Calculate the gas cost of a transaction based on L1 block data posted on L2, post-Fjord.
    fn calculate_tx_l1_cost_fjord(&self, input: &[u8]) -> U256 {
        self.params().calculate_tx_l1_cost_fjord(input)
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Bytes, bytes, hex};
    use evm2::{
        env::BlockEnv,
        evm::{InMemoryDB, PendingState},
    };

    use super::*;
    use crate::BaseUpgrade;
    #[test]
    fn refresh_reads_deposit_overlay_before_backing_database() {
        let spec = BaseSpecId::new(BaseUpgrade::Jovian);
        let mut db = InMemoryDB::default();
        let address = Predeploys::L1_BLOCK_INFO;
        let info = evm2::AccountInfo { nonce: 1, ..Default::default() };
        db.insert_account_info(&address, info.clone());
        db.insert_account_storage(&address, &L1BlockInfo::L1_BASE_FEE_SLOT, &U256::ONE);
        let mut evm = Evm::new(
            spec,
            BlockEnv::<BaseEvmTypes>::default(),
            BaseEvmTypes::tx_registry(spec),
            db,
            BaseEvmTypes::precompiles(spec),
        );
        let mut changes = PendingState::default();
        changes.insert_account(address, Some(info.clone()), Some(info));
        changes.insert_storage(address, L1BlockInfo::L1_BASE_FEE_SLOT, U256::ONE, U256::from(42));
        evm.state_mut().commit_source(&changes);
        L1BlockInfo::refresh(&mut evm).unwrap();
        assert_eq!(evm.block().ext.l1_base_fee, U256::from(42));
    }

    #[test]
    fn test_data_gas_non_zero_bytes() {
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000_000),
            l1_fee_overhead: Some(U256::from(1_000_000)),
            l1_base_fee_scalar: U256::from(1_000_000),
            ..Default::default()
        };

        // 0xFACADE = 6 nibbles = 3 bytes
        // 0xFACADE = 1111 1010 . 1100 1010 . 1101 1110

        // Pre-regolith (ie bedrock) has an extra 68 non-zero bytes
        // gas cost = 3 non-zero bytes * NON_ZERO_BYTE_COST + NON_ZERO_BYTE_COST * 68
        // gas cost = 3 * 16 + 68 * 16 = 1136
        let input = bytes!("FACADE");
        let bedrock_data_gas =
            l1_block_info.data_gas(&input, BaseSpecId::new(BaseUpgrade::Bedrock));
        assert_eq!(bedrock_data_gas, U256::from(1136));

        // Regolith has no added 68 non zero bytes
        // gas cost = 3 * 16 = 48
        let regolith_data_gas =
            l1_block_info.data_gas(&input, BaseSpecId::new(BaseUpgrade::Regolith));
        assert_eq!(regolith_data_gas, U256::from(48));

        // Fjord has a minimum compressed size of 100 bytes
        // gas cost = 100 * 16 = 1600
        let fjord_data_gas = l1_block_info.data_gas(&input, BaseSpecId::new(BaseUpgrade::Fjord));
        assert_eq!(fjord_data_gas, U256::from(1600));
    }

    #[test]
    fn test_data_gas_zero_bytes() {
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000_000),
            l1_fee_overhead: Some(U256::from(1_000_000)),
            l1_base_fee_scalar: U256::from(1_000_000),
            ..Default::default()
        };

        // 0xFA00CA00DE = 10 nibbles = 5 bytes
        // 0xFA00CA00DE = 1111 1010 . 0000 0000 . 1100 1010 . 0000 0000 . 1101 1110

        // Pre-regolith (ie bedrock) has an extra 68 non-zero bytes
        // gas cost = 3 non-zero * NON_ZERO_BYTE_COST + 2 * ZERO_BYTE_COST + NON_ZERO_BYTE_COST * 68
        // gas cost = 3 * 16 + 2 * 4 + 68 * 16 = 1144
        let input = bytes!("FA00CA00DE");
        let bedrock_data_gas =
            l1_block_info.data_gas(&input, BaseSpecId::new(BaseUpgrade::Bedrock));
        assert_eq!(bedrock_data_gas, U256::from(1144));

        // Regolith has no added 68 non zero bytes
        // gas cost = 3 * 16 + 2 * 4 = 56
        let regolith_data_gas =
            l1_block_info.data_gas(&input, BaseSpecId::new(BaseUpgrade::Regolith));
        assert_eq!(regolith_data_gas, U256::from(56));

        // Fjord has a minimum compressed size of 100 bytes
        // gas cost = 100 * 16 = 1600
        let fjord_data_gas = l1_block_info.data_gas(&input, BaseSpecId::new(BaseUpgrade::Fjord));
        assert_eq!(fjord_data_gas, U256::from(1600));
    }

    #[test]
    fn test_calculate_tx_l1_cost() {
        let mut l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_fee_overhead: Some(U256::from(1_000)),
            l1_base_fee_scalar: U256::from(1_000),
            ..Default::default()
        };

        let input = bytes!("FACADE");
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Regolith));
        assert_eq!(gas_cost, U256::from(1048));
        l1_block_info.clear_tx_l1_cost();

        // Zero rollup data gas cost should result in zero
        let input = bytes!("");
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Regolith));
        assert_eq!(gas_cost, U256::ZERO);
        l1_block_info.clear_tx_l1_cost();

        // Deposit transactions with the EIP-2718 type of 0x7E should result in zero
        let input = bytes!("7EFACADE");
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Regolith));
        assert_eq!(gas_cost, U256::ZERO);
    }

    #[test]
    fn test_calculate_tx_l1_cost_ecotone() {
        let mut l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_base_fee_scalar: U256::from(1_000),
            l1_blob_base_fee: Some(U256::from(1_000)),
            l1_blob_base_fee_scalar: Some(U256::from(1_000)),
            l1_fee_overhead: Some(U256::from(1_000)),
            ..Default::default()
        };

        // calldataGas * (l1BaseFee * 16 * l1BaseFeeScalar + l1BlobBaseFee * l1BlobBaseFeeScalar) / (16 * 1e6)
        // = (16 * 3) * (1000 * 16 * 1000 + 1000 * 1000) / (16 * 1e6)
        // = 51
        let input = bytes!("FACADE");
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Ecotone));
        assert_eq!(gas_cost, U256::from(51));
        l1_block_info.clear_tx_l1_cost();

        // Zero rollup data gas cost should result in zero
        let input = bytes!("");
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Ecotone));
        assert_eq!(gas_cost, U256::ZERO);
        l1_block_info.clear_tx_l1_cost();

        // Deposit transactions with the EIP-2718 type of 0x7E should result in zero
        let input = bytes!("7EFACADE");
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Ecotone));
        assert_eq!(gas_cost, U256::ZERO);
        l1_block_info.clear_tx_l1_cost();

        // If the scalars are empty, the bedrock cost function should be used.
        l1_block_info.empty_ecotone_scalars = true;
        let input = bytes!("FACADE");
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Ecotone));
        assert_eq!(gas_cost, U256::from(1048));
    }

    #[test]
    fn calculate_tx_l1_cost_ecotone() {
        // rig

        // L1 block info from a legacy Ecotone compatibility fixture, block 118024092.
        // 1710374401 (ecotone timestamp)
        // 1711603765 (block 118024092 timestamp)
        // 1720627201 (fjord timestamp)
        // <https://optimistic.etherscan.io/block/118024092>
        // decoded from
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from_be_bytes(hex!(
                "0000000000000000000000000000000000000000000000000000000af39ac327"
            )), // 47036678951
            l1_base_fee_scalar: U256::from(1368),
            l1_blob_base_fee: Some(U256::from_be_bytes(hex!(
                "0000000000000000000000000000000000000000000000000000000d5ea528d2"
            ))), // 57422457042
            l1_blob_base_fee_scalar: Some(U256::from(810949)),
            ..Default::default()
        };

        // Second transaction in the legacy Ecotone compatibility fixture, block 118024092.
        // <https://optimistic.etherscan.io/tx/0xa75ef696bf67439b4d5b61da85de9f3ceaa2e145abe982212101b244b63749c2>
        const TX: &[u8] = &hex!(
            "02f8b30a832253fc8402d11f39842c8a46398301388094dc6ff44d5d932cbd77b52e5612ba0529dc6226f180b844a9059cbb000000000000000000000000d43e02db81f4d46cdf8521f623d21ea0ec7562a50000000000000000000000000000000000000000000000008ac7230489e80000c001a02947e24750723b48f886931562c55d9e07f856d8e06468e719755e18bbc3a570a0784da9ce59fd7754ea5be6e17a86b348e441348cd48ace59d174772465eadbd1"
        );

        // L1 gas used for tx and L1 fee for tx, from the legacy block scanner.
        // <https://optimistic.etherscan.io/tx/0xa75ef696bf67439b4d5b61da85de9f3ceaa2e145abe982212101b244b63749c2>
        let expected_l1_gas_used = U256::from(2456);
        let expected_l1_fee = U256::from_be_bytes(hex!(
            "000000000000000000000000000000000000000000000000000006a510bd7431" // 7306020222001 wei
        ));

        // test

        let gas_used = l1_block_info.data_gas(TX, BaseSpecId::new(BaseUpgrade::Ecotone));

        assert_eq!(gas_used, expected_l1_gas_used);

        let l1_fee =
            l1_block_info.calculate_tx_l1_cost_ecotone(TX, BaseSpecId::new(BaseUpgrade::Ecotone));

        assert_eq!(l1_fee, expected_l1_fee)
    }

    #[test]
    fn test_calculate_tx_l1_cost_fjord() {
        // l1FeeScaled = baseFeeScalar*l1BaseFee*16 + blobFeeScalar*l1BlobBaseFee
        //             = 1000 * 1000 * 16 + 1000 * 1000
        //             = 17e6
        let mut l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_base_fee_scalar: U256::from(1_000),
            l1_blob_base_fee: Some(U256::from(1_000)),
            l1_blob_base_fee_scalar: Some(U256::from(1_000)),
            ..Default::default()
        };

        // fastLzSize = 4
        // estimatedSize = max(minTransactionSize, intercept + fastlzCoef*fastlzSize)
        //               = max(100e6, 836500*4 - 42585600)
        //               = 100e6
        let input = bytes!("FACADE");
        // l1Cost = estimatedSize * l1FeeScaled / 1e12
        //        = 100e6 * 17 / 1e6
        //        = 1700
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Fjord));
        assert_eq!(gas_cost, U256::from(1700));
        l1_block_info.clear_tx_l1_cost();

        // fastLzSize = 202
        // estimatedSize = max(minTransactionSize, intercept + fastlzCoef*fastlzSize)
        //               = max(100e6, 836500*202 - 42585600)
        //               = 126387400
        let input = bytes!(
            "02f901550a758302df1483be21b88304743f94f80e51afb613d764fa61751affd3313c190a86bb870151bd62fd12adb8e41ef24f3f000000000000000000000000000000000000000000000000000000000000006e000000000000000000000000af88d065e77c8cc2239327c5edb3a432268e5831000000000000000000000000000000000000000000000000000000000003c1e5000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000a000000000000000000000000000000000000000000000000000000000000000148c89ed219d02f1a5be012c689b4f5b731827bebe000000000000000000000000c001a033fd89cb37c31b2cba46b6466e040c61fc9b2a3675a7f5f493ebd5ad77c497f8a07cdf65680e238392693019b4092f610222e71b7cec06449cb922b93b6a12744e"
        );
        // l1Cost = estimatedSize * l1FeeScaled / 1e12
        //        = 126387400 * 17 / 1e6
        //        = 2148
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Fjord));
        assert_eq!(gas_cost, U256::from(2148));
        l1_block_info.clear_tx_l1_cost();

        // Zero rollup data gas cost should result in zero
        let input = bytes!("");
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Fjord));
        assert_eq!(gas_cost, U256::ZERO);
        l1_block_info.clear_tx_l1_cost();

        // Deposit transactions with the EIP-2718 type of 0x7E should result in zero
        let input = bytes!("7EFACADE");
        let gas_cost =
            l1_block_info.calculate_tx_l1_cost(&input, BaseSpecId::new(BaseUpgrade::Fjord));
        assert_eq!(gas_cost, U256::ZERO);
    }

    #[test]
    fn calculate_tx_l1_cost_fjord() {
        // rig

        // L1 block info from a legacy Fjord compatibility fixture, block 124665056.
        // <https://optimistic.etherscan.io/block/124665056>
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1055991687),
            l1_base_fee_scalar: U256::from(5227),
            l1_blob_base_fee_scalar: Some(U256::from(1014213)),
            l1_blob_base_fee: Some(U256::from(1)),
            ..Default::default() // L1 fee overhead (l1 gas used) deprecated since Fjord
        };

        // Second transaction in the legacy Fjord compatibility fixture, block 124665056.
        // <https://optimistic.etherscan.io/tx/0x1059e8004daff32caa1f1b1ef97fe3a07a8cf40508f5b835b66d9420d87c4a4a>
        const TX: &[u8] = &hex!(
            "02f904940a8303fba78401d6d2798401db2b6d830493e0943e6f4f7866654c18f536170780344aa8772950b680b904246a761202000000000000000000000000087000a300de7200382b55d40045000000e5d60e0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000014000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000003a0000000000000000000000000000000000000000000000000000000000000022482ad56cb0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000400000000000000000000000000000000000000000000000000000000000000120000000000000000000000000dc6ff44d5d932cbd77b52e5612ba0529dc6226f1000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000044095ea7b300000000000000000000000021c4928109acb0659a88ae5329b5374a3024694c0000000000000000000000000000000000000000000000049b9ca9a6943400000000000000000000000000000000000000000000000000000000000000000000000000000000000021c4928109acb0659a88ae5329b5374a3024694c000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000024b6b55f250000000000000000000000000000000000000000000000049b9ca9a694340000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000415ec214a3950bea839a7e6fbb0ba1540ac2076acd50820e2d5ef83d0902cdffb24a47aff7de5190290769c4f0a9c6fabf63012986a0d590b1b571547a8c7050ea1b00000000000000000000000000000000000000000000000000000000000000c080a06db770e6e25a617fe9652f0958bd9bd6e49281a53036906386ed39ec48eadf63a07f47cf51a4a40b4494cf26efc686709a9b03939e20ee27e59682f5faa536667e"
        );

        // L1 gas used for tx and L1 fee for tx, from the legacy block scanner.
        // https://optimistic.etherscan.io/tx/0x1059e8004daff32caa1f1b1ef97fe3a07a8cf40508f5b835b66d9420d87c4a4a
        let expected_data_gas = U256::from(4471);
        let expected_l1_fee = U256::from_be_bytes(hex!(
            "00000000000000000000000000000000000000000000000000000005bf1ab43d"
        ));

        // test

        let data_gas = l1_block_info.data_gas(TX, BaseSpecId::new(BaseUpgrade::Fjord));

        assert_eq!(data_gas, expected_data_gas);

        let l1_fee = l1_block_info.calculate_tx_l1_cost_fjord(TX);

        assert_eq!(l1_fee, expected_l1_fee);

        // A transaction carrying its precomputed FastLZ size is charged the same fee.
        let mut tx = BaseTxEnvelope::standard(
            evm2::ethereum::TxEnvelope::Legacy(Default::default()),
            Bytes::from_static(TX),
        );
        let fjord = BaseSpecId::new(BaseUpgrade::Fjord);
        assert_eq!(l1_block_info.clone().tx_cost_with_tx(&tx, fjord), Some(expected_l1_fee));
        tx.set_fastlz_size(base_common_flz::flz_compress_len(TX));
        let mut l1_block_info = l1_block_info;
        assert_eq!(l1_block_info.tx_cost_with_tx(&tx, fjord), Some(expected_l1_fee));
    }

    #[test]
    fn test_operator_fee_charge_formulas() {
        let l1_block_info = L1BlockInfo {
            operator_fee_scalar: Some(U256::from(1_000u64)),
            operator_fee_constant: Some(U256::from(10u64)),
            ..Default::default()
        };

        let input = [0x01u8];

        let isthmus_fee = l1_block_info.operator_fee_charge(
            &input,
            U256::from(1_000u64),
            BaseSpecId::new(BaseUpgrade::Isthmus),
        );
        assert_eq!(isthmus_fee, U256::from(11u64));

        let jovian_fee = l1_block_info.operator_fee_charge(
            &input,
            U256::from(1_000u64),
            BaseSpecId::new(BaseUpgrade::Jovian),
        );
        assert_eq!(jovian_fee, U256::from(100_000_010u64));
    }

    #[test]
    fn operator_fee_charge_returns_zero_when_isthmus_scalars_unset() {
        // Regression: pre-first-head txpool validation must not panic when the L1 attributes
        // deposit has not yet seeded the Isthmus scalars.
        let l1_block_info = L1BlockInfo::default();

        let isthmus_fee = l1_block_info.operator_fee_charge(
            &[0xab],
            U256::from(50_000u64),
            BaseSpecId::new(BaseUpgrade::Isthmus),
        );
        assert_eq!(isthmus_fee, U256::ZERO);

        let jovian_fee = l1_block_info.operator_fee_charge(
            &[0xab],
            U256::from(50_000u64),
            BaseSpecId::new(BaseUpgrade::Jovian),
        );
        assert_eq!(jovian_fee, U256::ZERO);
    }

    #[test]
    fn test_operator_fee_refund() {
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1055991687),
            l1_base_fee_scalar: U256::from(5227),
            operator_fee_scalar: Some(U256::from(2000)),
            operator_fee_constant: Some(U256::from(5)),
            ..Default::default()
        };

        let refunded =
            l1_block_info.operator_fee_refund(50000, 0, BaseSpecId::new(BaseUpgrade::Isthmus));

        assert_eq!(refunded, U256::from(100))
    }
}
