//! The read table: what the node's synchronous reads see of the pool.

use std::sync::Arc;

use alloy_primitives::{
    Address, TxHash,
    map::{HashMap, HashSet},
};
use base_mempool::{Effects, Key, Status, Wakeable};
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

/// The records, by hash and by sender, and the wake index: the Parked transactions a block's
/// own writes can make Ready, by the state keys they read.
#[derive(Debug, Default)]
pub struct Records {
    by_hash: HashMap<TxHash, TxRecord>,
    by_sender: HashMap<Address, Vec<TxHash>>,
    wake: HashMap<TxHash, Arc<Wakeable<PooledTx>>>,
    by_key: HashMap<Key, HashSet<TxHash>>,
}

impl Records {
    /// Records a transaction the pool just added, Parked until an effect says otherwise. It
    /// may already be recorded: the pool adds a transaction again after checking it again.
    fn insert(&mut self, tx: &Arc<PooledTx>) {
        let hash = tx.hash();
        let record = TxRecord { tx: Arc::clone(tx), status: Status::Parked };
        if self.by_hash.insert(hash, record).is_none() {
            self.by_sender.entry(tx.sender()).or_default().push(hash);
        }
    }

    /// Sets or drops a transaction's wake record, and its entries under the keys it reads.
    fn set_wake(&mut self, hash: TxHash, record: Option<&Arc<Wakeable<PooledTx>>>) {
        if let Some(old) = self.wake.remove(&hash) {
            for pred in &old.preds {
                if let Some(hashes) = self.by_key.get_mut(&pred.key) {
                    hashes.remove(&hash);
                    if hashes.is_empty() {
                        self.by_key.remove(&pred.key);
                    }
                }
            }
        }
        if let Some(record) = record {
            for pred in &record.preds {
                self.by_key.entry(pred.key).or_default().insert(hash);
            }
            self.wake.insert(hash, Arc::clone(record));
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

    /// The Parked transactions a write to `key` may make Ready; each still needs
    /// [`Wakeable::holds`] at the block's values.
    pub fn waiting_on(&self, key: Key) -> Vec<Arc<Wakeable<PooledTx>>> {
        let records = self.records.read();
        records
            .by_key
            .get(&key)
            .into_iter()
            .flatten()
            .map(|hash| Arc::clone(&records.wake[hash]))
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

    /// Records what a run of pool inputs did, in order, under one write lock.
    pub fn apply(&self, fxs: &[Effects<PooledTx>]) {
        let mut records = self.records.write();
        for fx in fxs {
            if let Some(tx) = &fx.added {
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
            for (hash, record) in &fx.wake {
                records.set_wake(*hash, record.as_ref());
            }
        }
    }

    /// Drops the wake index, when the actor replaces the pool with an empty one.
    pub fn clear_wake(&self) {
        let mut records = self.records.write();
        records.wake.clear();
        records.by_key.clear();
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
