//! Routing of pooled transactions to the store that holds them.

use crate::BasePooledTx;

/// The store inside [`crate::BaseTransactionPool`] that owns a transaction.
///
/// Transactions with validity predicates live in the validity pool. The protocol
/// pool holds the rest. A sender and nonce pair belongs to at most one store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PoolStore {
    /// The reth `Pool` holding standard, protocol-nonce transactions.
    Protocol,
    /// The validity pool holding every transaction with validity predicates.
    Validity,
}

impl PoolStore {
    /// Every store, in the order the merged best-transaction iterator uses.
    pub const ALL: [Self; 2] = [Self::Protocol, Self::Validity];

    /// Returns the store `transaction` belongs in.
    pub fn of<T: BasePooledTx>(transaction: &T) -> Self {
        if !transaction.validity_conditions().is_empty() { Self::Validity } else { Self::Protocol }
    }

    /// Position of this store in [`Self::ALL`].
    pub const fn index(self) -> usize {
        match self {
            Self::Protocol => 0,
            Self::Validity => 1,
        }
    }

    /// Whether this store keeps its own, non-protocol-pool lanes.
    pub const fn is_lane_store(self) -> bool {
        !matches!(self, Self::Protocol)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_matches_all_order() {
        for (index, store) in PoolStore::ALL.into_iter().enumerate() {
            assert_eq!(store.index(), index);
        }
    }
}
