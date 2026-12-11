//! A head read from any state, for tests that compare it with the head a block's L1 info gives.

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, KECCAK256_EMPTY, U256};
use base_common_evm::{BaseSpecId, L1BlockInfo};
use base_common_genesis::BaseUpgrade;
use base_mempool::StorageSlot;
use revm::{
    Database,
    state::{AccountInfo, Bytecode},
};

use crate::{Head, HeadError, State, StateError};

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
    /// execution reads them, and builds the head. `upgrade` is the one active at the
    /// head's time.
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
