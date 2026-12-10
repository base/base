//! A state held in memory, and a head read from any state, for tests of the check and of what
//! consumes it.

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, U256, keccak256, map::HashMap};
use base_common_consensus::Predeploys;
use base_common_evm::{BaseSpecId, L1BlockInfo};
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use base_mempool::{AccountState, CodeHash, StorageSlot};
use revm::{
    Database,
    state::{AccountInfo, Bytecode},
};

use crate::{Head, HeadError, State, StateError};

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
        self.accounts.entry(address).or_default().code_hash = CodeHash::new(keccak256(&code));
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

impl revm::database_interface::DBErrorMarker for StateError {}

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

/// Why reading a head from state failed.
#[derive(Debug, thiserror::Error)]
pub enum ReadHeadError {
    /// The head cannot be checked at.
    #[error(transparent)]
    Head(#[from] HeadError),
    /// Reading the rollup fee parameters failed.
    #[error(transparent)]
    State(#[from] StateError),
}

/// Reading a head from state, which a node does not need: it takes the head from the block's
/// L1 info transaction. Tests read it to check that both agree.
impl Head {
    /// Reads the head's rollup fee parameters from `state`, the state at block `id`, the way
    /// execution reads them, and builds the head. `upgrade` is the next block's.
    pub fn read(
        state: &(impl State + ?Sized),
        id: BlockNumHash,
        timestamp_ms: u64,
        gas_limit: u64,
        upgrade: BaseUpgrade,
    ) -> Result<Self, ReadHeadError> {
        let info = L1BlockInfo::try_fetch(
            &mut StateDatabase(state),
            U256::from(id.number),
            BaseSpecId::new(upgrade),
        )?;
        Ok(Self::from_l1_info(id, timestamp_ms, gas_limit, upgrade, &info)?)
    }
}
