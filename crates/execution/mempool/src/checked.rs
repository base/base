//! A transaction checked at a head: its facts and the state values the check read.

use std::sync::Arc;

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, U256};

use crate::{Facts, Key, Slot, StorageSlot};

/// The part of an account the pool tracks. A deleted account reads as the default: balance 0,
/// nonce 0, no code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccountState {
    /// Balance.
    pub balance: U256,
    /// Nonce.
    pub nonce: u64,
    /// Code hash; zero for no code.
    pub code_hash: B256,
}

/// The state values a check read at its head, for every key the transaction depends on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reads {
    /// Every charged account, and every account a balance or nonce condition reads.
    pub accounts: Vec<(Address, AccountState)>,
    /// Every slot a storage condition reads.
    pub storage: Vec<(StorageSlot, U256)>,
    /// The next nonce of the transaction's lane, for a nonce slot.
    pub lane_nonce: Option<u64>,
}

impl Reads {
    /// The state of `address`, if read.
    pub fn account(&self, address: Address) -> Option<&AccountState> {
        self.accounts.iter().find(|(read, _)| *read == address).map(|(_, state)| state)
    }

    /// The value of a state key, if read.
    pub fn value(&self, key: Key) -> Option<U256> {
        match key {
            Key::Balance(address) => self.account(address).map(|state| state.balance),
            Key::Nonce(address) => self.account(address).map(|state| U256::from(state.nonce)),
            Key::Storage(slot) => {
                self.storage.iter().find(|(read, _)| *read == slot).map(|(_, value)| *value)
            }
            Key::Timestamp | Key::Number | Key::BaseFee | Key::TxGasLimit => None,
        }
    }
}

/// Why a checked transaction cannot be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CheckedError {
    /// A charged account was not read.
    #[error("charged account {0} not read")]
    MissingAccount(Address),
    /// A condition's key was not read.
    #[error("condition key not read")]
    MissingKey,
    /// The lane nonce was not read, or for key zero it differs from the account nonce.
    #[error("lane nonce missing or inconsistent")]
    LaneNonce,
}

/// A transaction the check accepted at head `at`. Only check builds it; the pool commits it
/// only if `at` is still its head, so the values in `reads` are the pool's own.
#[derive(Debug, Clone)]
pub struct Checked<T> {
    tx: Arc<T>,
    at: BlockNumHash,
    facts: Facts,
    reads: Reads,
}

impl<T> Checked<T> {
    /// Builds a checked transaction, verifying that `reads` covers every key the facts name.
    pub fn new(
        tx: Arc<T>,
        at: BlockNumHash,
        facts: Facts,
        reads: Reads,
    ) -> Result<Self, CheckedError> {
        for charge in facts.charges() {
            if reads.account(charge.account).is_none() {
                return Err(CheckedError::MissingAccount(charge.account));
            }
        }
        if facts
            .subjects()
            .any(|subject| subject.key().is_state() && reads.value(subject.key()).is_none())
        {
            return Err(CheckedError::MissingKey);
        }
        if let Slot::Nonce { lane, .. } = facts.slot() {
            let nonce = reads.lane_nonce.ok_or(CheckedError::LaneNonce)?;
            if lane.key.is_zero()
                && reads.account(lane.sender).map(|state| state.nonce) != Some(nonce)
            {
                return Err(CheckedError::LaneNonce);
            }
        }
        Ok(Self { tx, at, facts, reads })
    }

    /// The transaction.
    pub const fn tx(&self) -> &Arc<T> {
        &self.tx
    }

    /// The head it was checked at.
    pub const fn at(&self) -> BlockNumHash {
        self.at
    }

    /// Its facts.
    pub const fn facts(&self) -> &Facts {
        &self.facts
    }

    /// The values the check read.
    pub const fn reads(&self) -> &Reads {
        &self.reads
    }

    /// Splits it into its parts.
    pub fn into_parts(self) -> (Arc<T>, Facts, Reads) {
        (self.tx, self.facts, self.reads)
    }
}
