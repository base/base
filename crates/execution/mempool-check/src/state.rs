//! The state a check reads at one block.

use alloy_primitives::{Address, Bytes, U256};
use base_mempool::{AccountState, StorageSlot};

/// Why a state read failed. It says nothing about the transaction: the caller checks it again
/// or drops it, but never refuses it for good on this error.
#[derive(Debug, thiserror::Error)]
#[error("state read failed: {0}")]
pub struct StateError(pub Box<dyn core::error::Error + Send + Sync>);

impl revm::database_interface::DBErrorMarker for StateError {}

/// Read access to the state at one block: the only thing a check needs from a node.
///
/// A missing account reads as [`AccountState::default`], a missing slot as zero and missing
/// code as empty. The code hash is zero for an account without code, so creating an account
/// never looks like a code change.
pub trait State {
    /// The account at `address`.
    fn account(&self, address: Address) -> Result<AccountState, StateError>;

    /// The code of the account at `address`.
    fn code(&self, address: Address) -> Result<Bytes, StateError>;

    /// The value of a storage slot.
    fn storage(&self, slot: StorageSlot) -> Result<U256, StateError>;
}
