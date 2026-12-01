//! Reads state for a check and records what it read.

use alloy_primitives::{Address, U256};
use base_mempool::{AccountState, Reads, StorageSlot};

use crate::{State, StateError};

/// Reads the state a transaction's facts depend on, each key once, and keeps the values as the
/// transaction's [`Reads`].
#[derive(Debug)]
pub struct Reader<'a, S: ?Sized> {
    state: &'a S,
    reads: Reads,
}

impl<'a, S: State + ?Sized> Reader<'a, S> {
    /// A reader that has read nothing yet.
    pub fn new(state: &'a S) -> Self {
        Self { state, reads: Reads::default() }
    }

    /// The state the reader reads.
    pub const fn state(&self) -> &'a S {
        self.state
    }

    /// The account at `address`, read once.
    pub fn account(&mut self, address: Address) -> Result<AccountState, StateError> {
        if let Some(state) = self.reads.account(address) {
            return Ok(*state);
        }
        let state = self.state.account(address)?;
        self.reads.accounts.push((address, state));
        Ok(state)
    }

    /// The value of `slot`, read once.
    pub fn storage(&mut self, slot: StorageSlot) -> Result<U256, StateError> {
        if let Some((_, value)) = self.reads.storage.iter().find(|(read, _)| *read == slot) {
            return Ok(*value);
        }
        let value = self.state.storage(slot)?;
        self.reads.storage.push((slot, value));
        Ok(value)
    }

    /// Records the next nonce of the transaction's lane.
    pub const fn set_lane_nonce(&mut self, nonce: u64) {
        self.reads.lane_nonce = Some(nonce);
    }

    /// Everything read.
    pub fn into_reads(self) -> Reads {
        self.reads
    }
}
