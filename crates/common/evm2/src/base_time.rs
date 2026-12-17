//! Denim `BaseTime` predeploy install transition.

use alloy_primitives::{Address, B256, Bytes, U256};
use base_common_consensus::{BaseTimePredeploy, Predeploys};
use base_common_genesis::BaseFeature;
use evm2::{
    AccountInfo, Evm,
    bytecode::Bytecode,
    evm::{BlockStateAccumulator, Database},
    registry::{HandlerError, HandlerResult},
};

use crate::{BaseEvmTypes, BaseForkActivations, IrregularStateChange};

/// Errors produced while applying the `BaseTime` predeploy transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseTimeTransitionError {
    /// The reserved proxy account is missing.
    MissingProxy,
    /// The reserved proxy account does not contain code.
    CodelessProxy,
    /// The reserved proxy does not have the canonical admin.
    UnexpectedProxyAdmin {
        /// The admin slot value found in state.
        actual: U256,
    },
}

impl core::fmt::Display for BaseTimeTransitionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingProxy => {
                f.write_str("BaseTime activation requires the reserved proxy account")
            }
            Self::CodelessProxy => f.write_str("BaseTime activation requires existing proxy code"),
            Self::UnexpectedProxyAdmin { actual } => {
                write!(
                    f,
                    "BaseTime activation requires the canonical proxy admin, found {actual:#x}"
                )
            }
        }
    }
}

impl core::error::Error for BaseTimeTransitionError {}

/// The Denim `BaseTime` predeploy transition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BaseTime {
    /// Millisecond component written by the block-scoped metadata deposit.
    pub timestamp_millis_part: u16,
}

impl BaseTime {
    /// The code-namespace address used by the canonical `BaseTime` proxy.
    pub const IMPLEMENTATION_ADDRESS: Address = BaseTimePredeploy::IMPLEMENTATION_ADDRESS;

    /// The expected hash of the canonical `BaseTime` runtime bytecode.
    pub const IMPLEMENTATION_CODE_HASH: B256 = BaseTimePredeploy::IMPLEMENTATION_CODE_HASH;

    /// The expected hash of the canonical predeploy proxy runtime bytecode.
    pub const PROXY_CODE_HASH: B256 = BaseTimePredeploy::PROXY_CODE_HASH;

    /// The EIP-1967 proxy implementation slot.
    pub const IMPLEMENTATION_SLOT: U256 = BaseTimePredeploy::IMPLEMENTATION_SLOT;

    /// The EIP-1967 proxy admin slot.
    pub const ADMIN_SLOT: U256 = BaseTimePredeploy::ADMIN_SLOT;

    /// The selector of `setTimestampMillisPart(uint16)`.
    pub const SET_TIMESTAMP_MILLIS_PART_SELECTOR: [u8; 4] =
        BaseTimePredeploy::SET_TIMESTAMP_MILLIS_PART_SELECTOR;

    /// The selector of `timestampMillisPart()`.
    pub const TIMESTAMP_MILLIS_PART_SELECTOR: [u8; 4] =
        BaseTimePredeploy::TIMESTAMP_MILLIS_PART_SELECTOR;

    /// The selector of `timestampMs()`.
    pub const TIMESTAMP_MS_SELECTOR: [u8; 4] = BaseTimePredeploy::TIMESTAMP_MS_SELECTOR;

    /// The slot that stores the `timestamp_millis_part` value.
    pub const TIMESTAMP_MILLIS_PART_SLOT: U256 = BaseTimePredeploy::TIMESTAMP_MILLIS_PART_SLOT;

    /// Byte offset within the 32-byte storage slot of the packed `uint16` value.
    pub const TIMESTAMP_MILLIS_PART_OFFSET: usize = BaseTimePredeploy::TIMESTAMP_MILLIS_PART_OFFSET;

    /// Returns the canonical `BaseTime` runtime bytecode from `base/contracts` commit `4848ec70`.
    pub fn implementation_bytecode() -> Bytes {
        BaseTimePredeploy::implementation_bytecode()
    }

    /// Returns the canonical predeploy proxy runtime from `base/contracts` commit `4848ec70`.
    pub fn proxy_bytecode() -> Bytes {
        BaseTimePredeploy::proxy_bytecode()
    }

    /// Installs the `BaseTime` implementation and links its existing proxy before transactions.
    ///
    /// Existing chains must already contain the reserved proxy runtime with
    /// [`Predeploys::PROXY_ADMIN`] in its EIP-1967 admin slot. This transition validates that
    /// historical invariant; it does not install or repair proxy state.
    ///
    /// The transition is staged behind the `Denim` activation. The implementation slot is the
    /// durable migration marker: any existing linkage is preserved so later execution cannot
    /// rewrite the initial deployment or undo a governance upgrade.
    pub fn ensure_predeploy(
        chain_spec: &impl BaseForkActivations,
        timestamp: u64,
        evm: &mut Evm<'_, BaseEvmTypes>,
        block_state: &mut BlockStateAccumulator,
    ) -> HandlerResult<()> {
        if !chain_spec.is_feature_active_at_timestamp(BaseFeature::SubsecondBlocks, timestamp) {
            return Ok(());
        }

        let expected_implementation = U256::from_be_slice(Self::IMPLEMENTATION_ADDRESS.as_slice());
        let current_implementation = evm
            .state_mut()
            .storage_slot_untracked(&Predeploys::BASE_TIME, &Self::IMPLEMENTATION_SLOT)?;
        if current_implementation != U256::ZERO {
            return Ok(());
        }

        let proxy_info = evm
            .state_mut()
            .account_info_untracked(&Predeploys::BASE_TIME)?
            .ok_or_else(|| HandlerError::external(BaseTimeTransitionError::MissingProxy))?;
        if proxy_info.code_hash == alloy_primitives::KECCAK256_EMPTY {
            return Err(HandlerError::external(BaseTimeTransitionError::CodelessProxy));
        }

        let current_admin =
            evm.state_mut().storage_slot_untracked(&Predeploys::BASE_TIME, &Self::ADMIN_SLOT)?;
        if current_admin != U256::from_be_slice(Predeploys::PROXY_ADMIN.as_slice()) {
            return Err(HandlerError::external(BaseTimeTransitionError::UnexpectedProxyAdmin {
                actual: current_admin,
            }));
        }

        // Install the implementation runtime at its code-namespace address.
        let code = Bytecode::new_raw(Self::implementation_bytecode());
        let code_hash = code.hash_slow();
        let implementation_original =
            evm.state_mut().account_info_untracked(&Self::IMPLEMENTATION_ADDRESS)?;
        let base = implementation_original.clone().unwrap_or_default();
        let implementation_current =
            AccountInfo::new(base.balance, base.nonce, code_hash, Some(code));
        IrregularStateChange::new(
            Self::IMPLEMENTATION_ADDRESS,
            implementation_original,
            Some(implementation_current),
        )
        .apply(evm, block_state);

        // Link the existing proxy's EIP-1967 implementation slot to the implementation address.
        IrregularStateChange::new(
            Predeploys::BASE_TIME,
            Some(proxy_info.clone()),
            Some(proxy_info),
        )
        .with_storage(Self::IMPLEMENTATION_SLOT, current_implementation, expected_implementation)
        .apply(evm, block_state);

        Ok(())
    }
    /// Decodes the packed low `uint16` millisecond component from a storage word.
    pub const fn decode_timestamp_millis_part(value: U256) -> u16 {
        BaseTimePredeploy::decode_timestamp_millis_part(value)
    }

    /// Fetches the `timestamp_millis_part` directly from the `BaseTime` predeploy storage.
    pub fn fetch_timestamp_millis_part<DB: Database>(db: &mut DB) -> Result<u16, DB::Error> {
        let slot = db.get_storage(&Predeploys::BASE_TIME, &Self::TIMESTAMP_MILLIS_PART_SLOT)?;
        Ok(Self::decode_timestamp_millis_part(slot))
    }

    /// Loads the current `BaseTime` state from the database.
    pub fn try_fetch<DB: Database>(db: &mut DB) -> Result<Self, DB::Error> {
        let _ = db.get_account(&Predeploys::BASE_TIME)?;

        Ok(Self { timestamp_millis_part: Self::fetch_timestamp_millis_part(db)? })
    }

    /// Computes the full millisecond timestamp using the canonical block timestamp in seconds.
    pub fn timestamp_ms(&self, block_timestamp: u64) -> u64 {
        block_timestamp.wrapping_mul(1_000).wrapping_add(u64::from(self.timestamp_millis_part))
    }
}
