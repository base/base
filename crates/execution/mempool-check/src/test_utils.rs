//! A state held in memory, for tests of the check and of what consumes it.

use alloy_primitives::{Address, B256, Bytes, U256, keccak256, map::HashMap};
use base_common_consensus::Predeploys;
use base_common_evm::L1BlockInfo;
use base_common_l1_fees::L1FeeParams;
use base_mempool::{AccountState, StorageSlot};

use crate::{State, StateError};

/// Accounts, code and storage held in maps; anything unset reads as empty.
#[derive(Debug, Clone, Default)]
pub struct MemoryState {
    /// Accounts.
    pub accounts: HashMap<Address, AccountState>,
    /// Code, by account.
    pub code: HashMap<Address, Bytes>,
    /// Storage.
    pub storage: HashMap<StorageSlot, U256>,
}

impl MemoryState {
    /// Sets the balance of `address`.
    pub fn fund(&mut self, address: Address, balance: U256) {
        self.accounts.entry(address).or_default().balance = balance;
    }

    /// Sets the nonce of `address`.
    pub fn set_nonce(&mut self, address: Address, nonce: u64) {
        self.accounts.entry(address).or_default().nonce = nonce;
    }

    /// Sets the code of `address`, and its code hash.
    pub fn set_code(&mut self, address: Address, code: Bytes) {
        self.accounts.entry(address).or_default().code_hash =
            if code.is_empty() { B256::ZERO } else { keccak256(&code) };
        self.code.insert(address, code);
    }

    /// Sets a storage value.
    pub fn set_storage(&mut self, address: Address, slot: U256, value: U256) {
        self.storage.insert(StorageSlot { address, slot }, value);
    }

    /// Writes `fees` into the L1 block predeploy, in its storage layout.
    pub fn set_l1_fees(&mut self, fees: &L1FeeParams) {
        let at = |slot| StorageSlot { address: Predeploys::L1_BLOCK_INFO, slot };
        let put = |word: &mut [u8; 32], offset: usize, value: U256, len: usize| {
            word[offset..offset + len].copy_from_slice(&value.to_be_bytes::<32>()[32 - len..]);
        };
        self.storage.insert(at(L1BlockInfo::L1_BASE_FEE_SLOT), fees.l1_base_fee);
        self.storage.insert(
            at(L1BlockInfo::ECOTONE_L1_BLOB_BASE_FEE_SLOT),
            fees.l1_blob_base_fee.unwrap_or_default(),
        );
        let mut scalars = [0u8; 32];
        put(&mut scalars, L1BlockInfo::BASE_FEE_SCALAR_OFFSET, fees.l1_base_fee_scalar, 4);
        put(
            &mut scalars,
            L1BlockInfo::BLOB_BASE_FEE_SCALAR_OFFSET,
            fees.l1_blob_base_fee_scalar.unwrap_or_default(),
            4,
        );
        self.storage
            .insert(at(L1BlockInfo::ECOTONE_L1_FEE_SCALARS_SLOT), U256::from_be_bytes(scalars));
        let mut operator = [0u8; 32];
        put(
            &mut operator,
            L1BlockInfo::DA_FOOTPRINT_GAS_SCALAR_OFFSET,
            fees.da_footprint_gas_scalar.unwrap_or_default(),
            2,
        );
        put(
            &mut operator,
            L1BlockInfo::OPERATOR_FEE_SCALAR_OFFSET,
            fees.operator_fee_scalar.unwrap_or_default(),
            4,
        );
        put(
            &mut operator,
            L1BlockInfo::OPERATOR_FEE_CONSTANT_OFFSET,
            fees.operator_fee_constant.unwrap_or_default(),
            8,
        );
        self.storage
            .insert(at(L1BlockInfo::OPERATOR_FEE_SCALARS_SLOT), U256::from_be_bytes(operator));
    }
}

impl State for MemoryState {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        Ok(self.accounts.get(&address).copied().unwrap_or_default())
    }

    fn code(&self, address: Address) -> Result<Bytes, StateError> {
        Ok(self.code.get(&address).cloned().unwrap_or_default())
    }

    fn storage(&self, slot: StorageSlot) -> Result<U256, StateError> {
        Ok(self.storage.get(&slot).copied().unwrap_or_default())
    }
}
