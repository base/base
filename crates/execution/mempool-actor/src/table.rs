//! The read table: what the node's synchronous reads see of the pool.

use std::sync::Arc;

use alloy_primitives::{Address, TxHash, U256, map::HashMap};
use base_mempool::{AuditError, Effects, Key, Pool, Status, Thresholds, Wakeable};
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
/// own writes can make Ready, by the state keys they read and the thresholds where their
/// conditions change.
#[derive(Debug, Default)]
pub struct Records {
    by_hash: HashMap<TxHash, TxRecord>,
    by_sender: HashMap<Address, Vec<TxHash>>,
    wake: HashMap<TxHash, Arc<Wakeable<PooledTx>>>,
    by_key: HashMap<Key, Thresholds<TxHash>>,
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
                if let Some(conds) = self.by_key.get_mut(&pred.key) {
                    conds.remove(*pred, hash);
                    if conds.is_empty() {
                        self.by_key.remove(&pred.key);
                    }
                }
            }
        }
        if let Some(record) = record {
            for pred in &record.preds {
                self.by_key.entry(pred.key).or_default().insert(*pred, hash);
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

    /// The Parked transactions with a condition on `key` whose truth changes when a write
    /// moves it from `old` to `new`, each once; each still needs [`Wakeable::holds`] at the
    /// block's values.
    pub fn waiting_on(&self, key: Key, old: U256, new: U256) -> Vec<Arc<Wakeable<PooledTx>>> {
        let records = self.records.read();
        let Some(conds) = records.by_key.get(&key) else { return Vec::new() };
        let mut hashes = Vec::new();
        conds.flips(old, new, &mut hashes);
        hashes.sort_unstable();
        hashes.dedup();
        hashes.iter().map(|hash| Arc::clone(&records.wake[hash])).collect()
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

    /// Compares the table with the pool it records: the same transactions with the same
    /// statuses, and the same wake index, each record filed under every condition it has and
    /// nothing else.
    pub fn audit(&self, pool: &Pool<PooledTx>) -> Result<(), AuditError> {
        let records = self.records.read();
        let fail = |what: String| Err(AuditError(what));
        if records.by_hash.len() != pool.len() {
            return fail(format!("table holds {}, pool {}", records.by_hash.len(), pool.len()));
        }
        for (hash, record) in &records.by_hash {
            let status = pool.get(hash).map(|info| info.status);
            if status != Some(record.status) {
                return fail(format!("{hash}: table {:?}, pool {status:?}", record.status));
            }
        }
        let mut wakeable = 0;
        for expected in pool.wakeable() {
            wakeable += 1;
            let Some(record) = records.wake.get(&expected.hash) else {
                return fail(format!("{}: no wake record", expected.hash));
            };
            if (record.terms, record.nonce, record.lane, &record.preds)
                != (expected.terms, expected.nonce, expected.lane, &expected.preds)
            {
                return fail(format!("{}: stale wake record", expected.hash));
            }
        }
        if records.wake.len() != wakeable {
            return fail(format!("{} wake records, pool {wakeable}", records.wake.len()));
        }
        let mut expected = HashMap::<Key, Thresholds<TxHash>>::default();
        for (hash, record) in &records.wake {
            for pred in &record.preds {
                if !records.by_key.get(&pred.key).is_some_and(|conds| conds.contains(*pred, *hash))
                {
                    return fail(format!("{hash}: a condition is not filed"));
                }
                expected.entry(pred.key).or_default().insert(*pred, *hash);
            }
        }
        let filed = |index: &HashMap<Key, Thresholds<TxHash>>| {
            index.values().map(Thresholds::len).sum::<usize>()
        };
        if records.by_key.len() != expected.len() || filed(&records.by_key) != filed(&expected) {
            return fail("the wake index files a condition no record has".into());
        }
        Ok(())
    }
}
