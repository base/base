//! The read table: what the node's synchronous reads see of the pool.

use std::sync::Arc;

use alloy_primitives::{Address, TxHash, map::HashMap};
use base_mempool::{Effects, Status};
use base_mempool_check::PooledTx;
use parking_lot::RwLock;

/// A pooled transaction as reads see it.
#[derive(Debug, Clone)]
pub struct TxRecord {
    /// The transaction.
    pub tx: Arc<PooledTx>,
    /// Its status.
    pub status: Status,
}

/// The records, by hash and by sender.
#[derive(Debug, Default)]
pub struct Records {
    by_hash: HashMap<TxHash, TxRecord>,
    by_sender: HashMap<Address, Vec<TxHash>>,
}

impl Records {
    /// Records a transaction the pool just admitted, Parked until an effect says otherwise.
    /// It may already be recorded when the pool admits it again after checking it again.
    fn insert(&mut self, tx: &Arc<PooledTx>) {
        let hash = tx.hash();
        let record = TxRecord { tx: Arc::clone(tx), status: Status::Parked };
        if self.by_hash.insert(hash, record).is_none() {
            self.by_sender.entry(tx.sender()).or_default().push(hash);
        }
    }

    fn remove(&mut self, hash: &TxHash) {
        let Some(record) = self.by_hash.remove(hash) else { return };
        let sender = record.tx.sender();
        if let Some(hashes) = self.by_sender.get_mut(&sender) {
            hashes.retain(|held| held != hash);
            if hashes.is_empty() {
                self.by_sender.remove(&sender);
            }
        }
    }
}

/// The pool's transactions and statuses, for the node's synchronous reads (by hash, by
/// sender). Only the pool actor writes it, and it does so before it answers an admission, so a
/// transaction is readable as soon as its submission returns.
#[derive(Debug, Default)]
pub struct ReadTable {
    records: RwLock<Records>,
}

impl ReadTable {
    /// The pooled transaction with hash `hash`.
    pub fn get(&self, hash: &TxHash) -> Option<TxRecord> {
        self.records.read().by_hash.get(hash).cloned()
    }

    /// The pooled transactions sent by `sender`, in admission order.
    pub fn by_sender(&self, sender: Address) -> Vec<TxRecord> {
        let records = self.records.read();
        records
            .by_sender
            .get(&sender)
            .into_iter()
            .flatten()
            .filter_map(|hash| records.by_hash.get(hash).cloned())
            .collect()
    }

    /// Number of pooled transactions.
    pub fn len(&self) -> usize {
        self.records.read().by_hash.len()
    }

    /// Whether the pool holds nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Records what one pool input did: `held` is the transaction it newly admitted, if any.
    pub fn apply(&self, held: Option<&Arc<PooledTx>>, fx: &Effects<PooledTx>) {
        if held.is_none() && fx.moved.is_empty() && fx.removed.is_empty() {
            return;
        }
        let mut records = self.records.write();
        if let Some(tx) = held {
            records.insert(tx);
        }
        for (hash, status) in &fx.moved {
            if let Some(record) = records.by_hash.get_mut(hash) {
                record.status = *status;
            }
        }
        for removed in &fx.removed {
            records.remove(&removed.hash);
        }
    }

    /// Keeps only the transactions `pooled` holds, after the pool checked every transaction
    /// again.
    pub fn retain(&self, pooled: impl Fn(&TxHash) -> bool) {
        let mut records = self.records.write();
        let gone: Vec<TxHash> =
            records.by_hash.keys().filter(|hash| !pooled(hash)).copied().collect();
        for hash in gone {
            records.remove(&hash);
        }
    }
}
