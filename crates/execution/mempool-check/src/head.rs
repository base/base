//! The head a check reads at: its block, the rules of the next block, and the rollup fee
//! parameters the head's state carries.

use core::num::NonZeroU64;

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, KECCAK256_EMPTY, U256};
use base_common_evm::{BaseSpecId, L1BlockInfo};
use base_common_flz::{NON_ZERO_BYTE_COST, tx_estimated_size_fjord};
use base_common_genesis::{BaseFeature, BaseUpgrade, RollupConfig};
use base_common_l1_fees::{
    L1FeeParams, OPERATOR_FEE_JOVIAN_MULTIPLIER, OPERATOR_FEE_SCALAR_DECIMAL,
};
use base_mempool::{Prices, Ratio, StorageSlot};
use revm::{
    Database,
    state::{AccountInfo, Bytecode},
};

use crate::{State, StateError};

/// Why a head cannot be checked at.
#[derive(Debug, thiserror::Error)]
pub enum HeadError {
    /// The L1 data fee at this head follows the Bedrock formula, whose overhead is not linear in
    /// the transaction size. Every Base chain prices with a later formula.
    #[error("L1 data fee priced with the Bedrock formula")]
    BedrockFees,
    /// Reading the rollup fee parameters failed.
    #[error(transparent)]
    State(#[from] StateError),
}

/// A view of [`State`] as the revm database the L1 fee parameters are read through. It serves
/// accounts and storage, all that reading them touches, and refuses the other reads.
#[derive(Debug)]
pub struct StateDatabase<'a, S: ?Sized>(pub &'a S);

impl<S: State + ?Sized> Database for StateDatabase<'_, S> {
    type Error = StateError;

    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, StateError> {
        let account = self.0.account(address)?;
        let code_hash =
            if account.code_hash.has_code() { account.code_hash.get() } else { KECCAK256_EMPTY };
        Ok(Some(AccountInfo {
            balance: account.balance,
            nonce: account.nonce,
            code_hash,
            code: None,
            ..AccountInfo::default()
        }))
    }

    fn code_by_hash(&mut self, _code_hash: B256) -> Result<Bytecode, StateError> {
        Err(StateError("code by hash is not served".into()))
    }

    fn storage(&mut self, address: Address, slot: U256) -> Result<U256, StateError> {
        self.0.storage(StorageSlot { address, slot })
    }

    fn block_hash(&mut self, _number: u64) -> Result<B256, StateError> {
        Err(StateError("block hashes are not served".into()))
    }
}

/// A block a check reads state at, with what the rules need from it.
///
/// A checked transaction is meant for the next block, so the fork rules are those of the next
/// block's upgrade. Rollup fees are priced on the L1 info in the head's state: the next block's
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

    /// Reads the head's rollup fee parameters from `state`, the state at block `id`, the way
    /// execution reads them, and builds the head. `upgrade` is the next block's.
    pub fn read(
        state: &(impl State + ?Sized),
        id: BlockNumHash,
        timestamp_ms: u64,
        gas_limit: u64,
        upgrade: BaseUpgrade,
    ) -> Result<Self, HeadError> {
        let info = L1BlockInfo::try_fetch(
            &mut StateDatabase(state),
            U256::from(id.number),
            BaseSpecId::new(upgrade),
        )?;
        Self::from_l1_info(id, timestamp_ms, gas_limit, upgrade, &info)
    }

    /// Builds the head from the L1 info its block carries, which is what its state holds once
    /// the block executed: a node reads it from the block's first transaction without reading
    /// state. `upgrade` is the next block's.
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

    /// The upgrade of the next block.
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
    /// of [`Prices::l1`]: the `FastLZ` size estimate from Fjord, the calldata gas before.
    pub fn l1_units(&self, encoded: &[u8]) -> u64 {
        if self.has(BaseFeature::FastLzL1Fees) {
            tx_estimated_size_fjord(encoded)
        } else {
            L1FeeParams::data_gas(encoded, self.upgrade).saturating_to()
        }
    }

    /// The DA footprint of the encoded transaction `encoded`, which must fit in a block's gas
    /// limit; zero before Jovian.
    pub fn da_footprint(&self, encoded: &[u8]) -> u64 {
        if !self.has(BaseFeature::DaFootprint) {
            return 0;
        }
        self.fees.jovian_da_footprint(encoded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::MemoryState;

    const UPGRADES: [BaseUpgrade; 5] = [
        BaseUpgrade::Ecotone,
        BaseUpgrade::Fjord,
        BaseUpgrade::Isthmus,
        BaseUpgrade::Jovian,
        BaseUpgrade::Everest,
    ];

    fn head(upgrade: BaseUpgrade, fees: L1FeeParams) -> Head {
        Head::new(BlockNumHash::default(), 0, 30_000_000, upgrade, fees).unwrap()
    }

    fn fees(seed: u64) -> L1FeeParams {
        L1FeeParams {
            l1_base_fee: U256::from(seed.wrapping_mul(7_919) % 100_000_000_000),
            l1_base_fee_scalar: U256::from(seed % 5_000_000),
            l1_blob_base_fee: Some(U256::from(seed.wrapping_mul(104_729) % 10_000_000_000)),
            l1_blob_base_fee_scalar: Some(U256::from(seed.wrapping_mul(31) % 2_000_000)),
            operator_fee_scalar: Some(U256::from(seed % 4_000_000)),
            operator_fee_constant: Some(U256::from(seed.wrapping_mul(13) % 1_000_000_000)),
            da_footprint_gas_scalar: Some(U256::from(seed % 1_000)),
            ..L1FeeParams::default()
        }
    }

    fn input(seed: u64) -> Vec<u8> {
        (0..(seed % 3_000) as usize + 1)
            .map(
                |i| {
                    if (i as u64 + seed).is_multiple_of(5) {
                        0
                    } else {
                        (i as u64 ^ seed) as u8 | 1
                    }
                },
            )
            .collect()
    }

    /// The prices the pool applies give exactly the L1 data fee and the operator fee execution
    /// charges, for every fee formula, on many inputs and parameters.
    #[test]
    fn prices_reproduce_the_execution_fees() {
        for upgrade in UPGRADES {
            for seed in 1..200u64 {
                let fees = fees(seed);
                let head = head(upgrade, fees);
                let prices = head.prices();
                let encoded = input(seed);
                let gas = U256::from(21_000 + seed * 1_000);
                let l1 = prices.l1.apply(U256::from(head.l1_units(&encoded)));
                assert_eq!(l1, fees.calculate_tx_l1_cost(&encoded, upgrade), "{upgrade:?} {seed}");
                let operator = prices.operator.apply(gas).saturating_add(prices.operator_constant);
                let expected = if upgrade.is_feature_enabled(BaseFeature::OperatorFee) {
                    fees.operator_fee_charge(&encoded, gas, upgrade)
                } else {
                    U256::ZERO
                };
                assert_eq!(operator, expected, "{upgrade:?} {seed}");
            }
        }
    }

    /// Reading a head takes the fee parameters from the L1 block predeploy's storage, each
    /// from its packed position, as execution reads them.
    #[test]
    fn read_takes_the_fee_parameters_from_state() {
        for upgrade in UPGRADES {
            let written = fees(1_234_567);
            let mut state = MemoryState::default();
            state.set_l1_fees(&written);
            let id = BlockNumHash { number: 7, hash: B256::repeat_byte(7) };
            let read = Head::read(&state, id, 9, 30_000_000, upgrade).unwrap();
            let encoded = input(77);
            let gas = U256::from(100_000);
            assert_eq!(read.id(), id);
            assert_eq!(
                read.prices().l1.apply(U256::from(read.l1_units(&encoded))),
                written.calculate_tx_l1_cost(&encoded, upgrade),
                "{upgrade:?}"
            );
            if upgrade.is_feature_enabled(BaseFeature::OperatorFee) {
                let prices = read.prices();
                assert_eq!(
                    prices.operator.apply(gas).saturating_add(prices.operator_constant),
                    written.operator_fee_charge(&encoded, gas, upgrade),
                    "{upgrade:?}"
                );
            }
            let footprint = if upgrade.is_feature_enabled(BaseFeature::DaFootprint) {
                written.jovian_da_footprint(&encoded)
            } else {
                0
            };
            assert_eq!(read.da_footprint(&encoded), footprint, "{upgrade:?}");
        }
    }

    #[test]
    fn heads_priced_by_the_bedrock_formula_are_refused() {
        let at = |upgrade, fees| Head::new(BlockNumHash::default(), 0, 1, upgrade, fees);
        assert!(matches!(at(BaseUpgrade::Canyon, fees(1)), Err(HeadError::BedrockFees)));
        let empty = L1FeeParams { empty_ecotone_scalars: true, ..fees(1) };
        assert!(matches!(at(BaseUpgrade::Ecotone, empty), Err(HeadError::BedrockFees)));
        let state = MemoryState::default();
        let read = Head::read(&state, BlockNumHash::default(), 0, 1, BaseUpgrade::Ecotone);
        assert!(matches!(read, Err(HeadError::BedrockFees)), "unset scalars price by Bedrock");
    }

    #[test]
    fn da_footprint_applies_from_jovian() {
        let encoded = input(7);
        assert_eq!(head(BaseUpgrade::Isthmus, fees(1)).da_footprint(&encoded), 0);
        let scaled = L1FeeParams { da_footprint_gas_scalar: Some(U256::from(400)), ..fees(1) };
        let expected = tx_estimated_size_fjord(&encoded) / 1_000_000 * 400;
        assert_eq!(head(BaseUpgrade::Jovian, scaled).da_footprint(&encoded), expected);
    }
}
