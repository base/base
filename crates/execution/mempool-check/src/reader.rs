//! Reads state for a check and records what it read.

use alloy_primitives::{Address, B256, Bytes, U256};
use base_common_base_tx::NonceManagerSlots;
use base_mempool::{AccountState, Reads, StorageSlot};

use crate::{State, StateError};

/// Reads the state a transaction's facts depend on, each key once, and keeps the values as the
/// transaction's [`Reads`]. Every read goes through it, so nothing the facts depend on goes
/// unrecorded.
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

    /// The account at `address`, read once.
    pub fn account(&mut self, address: Address) -> Result<AccountState, StateError> {
        if let Some(state) = self.reads.account(address) {
            return Ok(*state);
        }
        let state = self.state.account(address)?;
        self.reads.accounts.push((address, state));
        Ok(state)
    }

    /// The code of the account at `address`. It is not recorded: the code hash, recorded with
    /// the account, identifies it, and the pool rechecks a transaction when it changes.
    pub fn code(&mut self, address: Address) -> Result<Bytes, StateError> {
        self.state.code(address)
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

    /// Records the next nonce of the transaction's lane, for an account nonce lane.
    pub const fn set_lane_nonce(&mut self, nonce: u64) {
        self.reads.lane_nonce = Some(nonce);
    }

    /// Reads and records the next nonce of `sender`'s 2D nonce channel `key`, which is not
    /// zero, as the transaction's lane nonce.
    pub fn read_channel_nonce(&mut self, sender: Address, key: U256) -> Result<u64, StateError> {
        let slot = NonceManagerSlots::nonce_slot(sender, key)
            .expect("a nonzero nonce key has a nonce manager slot");
        let nonce = self
            .state
            .storage(StorageSlot { address: NonceManagerSlots::ADDRESS, slot })?
            .as_limbs()[0];
        self.reads.lane_nonce = Some(nonce);
        Ok(nonce)
    }

    /// Until when, in milliseconds, the nonce manager holds the one-time id `id` as used; zero
    /// if it does not. It is not recorded: the pool learns used ids from the blocks it follows.
    pub fn once_expiry_ms(&mut self, id: B256) -> Result<u64, StateError> {
        let seen = StorageSlot {
            address: NonceManagerSlots::ADDRESS,
            slot: NonceManagerSlots::expiring_nonce_seen_slot(id),
        };
        Ok(self.state.storage(seen)?.as_limbs()[0])
    }

    /// Everything read.
    pub fn into_reads(self) -> Reads {
        self.reads
    }
}
