//! A block as the pool sees it: the values it changed, and what its transactions consumed.

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, TxHash, U256};

use crate::{AccountState, LaneId, StorageSlot};

/// A value before and after a block. Extending applies `after`; rewinding restores `before`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change<V> {
    /// Value before the block.
    pub before: V,
    /// Value after the block.
    pub after: V,
}

/// Which way the pool moves across a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// From the block's parent to the block.
    Extend,
    /// From the block back to its parent.
    Rewind,
}

impl<V: Copy> Change<V> {
    /// The value the pool should hold before the move, and the value after it.
    pub const fn toward(&self, direction: Direction) -> (V, V) {
        match direction {
            Direction::Extend => (self.before, self.after),
            Direction::Rewind => (self.after, self.before),
        }
    }
}

/// Every value a block changed. A deleted account is a change to the default state, and each
/// of its storage slots is a change to zero, like any other change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// Account changes. The nonce of an account is also the next nonce of its key-zero lane.
    pub accounts: Vec<(Address, Change<AccountState>)>,
    /// Storage changes.
    pub storage: Vec<(StorageSlot, Change<U256>)>,
    /// Next nonce of the lanes with a nonzero key whose sequence moved.
    pub sequences: Vec<(LaneId, Change<u64>)>,
}

/// One block, reduced to what the pool applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// The block.
    pub id: BlockNumHash,
    /// Its parent's hash.
    pub parent: B256,
    /// The values it changed.
    pub changes: Changes,
    /// Hashes of its transactions.
    pub txs: Vec<TxHash>,
    /// One-time ids its transactions consumed.
    pub onces: Vec<B256>,
}

impl Block {
    /// Its parent.
    pub const fn parent_id(&self) -> BlockNumHash {
        BlockNumHash { number: self.id.number.saturating_sub(1), hash: self.parent }
    }
}
