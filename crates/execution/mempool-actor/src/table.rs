//! The read table: what the node's synchronous reads see of the pool.

use core::num::NonZeroUsize;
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

/// The wakeable transactions waiting on one state key, by the threshold where the condition
/// they wait on becomes true.
///
/// A build takes a copy of each key's waiters the first time it writes the key, and
/// [`Self::wake`] removes what it returns, so a build wakes each transaction at most once
/// however often its writes move the key.
#[derive(Debug, Clone, Default)]
pub struct Waiters {
    conds: Thresholds<TxHash>,
    records: HashMap<TxHash, Arc<Wakeable<PooledTx>>>,
}

impl Waiters {
    fn insert(&mut self, record: &Arc<Wakeable<PooledTx>>) {
        self.conds.insert(record.waits_on, record.hash);
        self.records.insert(record.hash, Arc::clone(record));
    }

    fn remove(&mut self, hash: &TxHash) -> Option<Arc<Wakeable<PooledTx>>> {
        let record = self.records.remove(hash)?;
        self.conds.remove(record.waits_on, *hash);
        Some(record)
    }

    /// Removes and returns the transactions whose condition a write from `old` to `new` makes
    /// true. The cost follows how many it returns.
    pub fn wake(&mut self, old: U256, new: U256) -> Vec<Arc<Wakeable<PooledTx>>> {
        let mut flipped = Vec::new();
        self.conds.flips(old, new, &mut flipped);
        flipped.retain(|hash| self.records[hash].waits_on.holds(new));
        flipped.iter().filter_map(|hash| self.remove(hash)).collect()
    }

    /// Number of waiting transactions.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no transaction waits.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

/// The records, by hash and by sender, and the wake index: the Parked transactions a block's
/// own writes can make Ready, each under the state key of its first unmet condition.
#[derive(Debug, Default)]
pub struct Records {
    by_hash: HashMap<TxHash, TxRecord>,
    by_sender: HashMap<Address, Vec<TxHash>>,
    wake: HashMap<TxHash, Key>,
    by_key: HashMap<Key, Waiters>,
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

    /// Sets or drops a transaction's wake record, filed under the key it waits on.
    fn set_wake(&mut self, hash: TxHash, record: Option<&Arc<Wakeable<PooledTx>>>) {
        if let Some(key) = self.wake.remove(&hash)
            && let Some(waiters) = self.by_key.get_mut(&key)
        {
            waiters.remove(&hash);
            if waiters.is_empty() {
                self.by_key.remove(&key);
            }
        }
        if let Some(record) = record {
            self.by_key.entry(record.waits_on.key).or_default().insert(record);
            self.wake.insert(hash, record.waits_on.key);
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

    /// A page of the pool for a peer that loads it: the transactions of the senders above
    /// `after`, by sender, each sender's in admission order, so the peer admits each lane as
    /// this pool did. Whole senders, until the page holds at least `limit` transactions or
    /// `max_bytes` of encodings, so a sender alone over either goes out alone. Also returns the
    /// page's last sender while senders above it remain, the `after` of the next page. A sender
    /// held from the first page to the last is in exactly one page.
    pub fn page(
        &self,
        after: Option<Address>,
        limit: NonZeroUsize,
        max_bytes: usize,
    ) -> (Vec<TxRecord>, Option<Address>) {
        let limit = limit.get();
        let records = self.records.read();
        let mut senders: Vec<Address> = records
            .by_sender
            .keys()
            .filter(|sender| after.is_none_or(|after| **sender > after))
            .copied()
            .collect();
        let remaining = senders.len();
        // Each sender holds a transaction at least, so the `limit` lowest fill the page.
        if remaining > limit {
            senders.select_nth_unstable(limit);
            senders.truncate(limit);
        }
        senders.sort_unstable();
        let (mut txs, mut bytes, mut taken) = (Vec::new(), 0, 0);
        for sender in &senders {
            if txs.len() >= limit || bytes >= max_bytes {
                break;
            }
            let hashes = &records.by_sender[sender];
            for record in hashes.iter().filter_map(|hash| records.by_hash.get(hash)) {
                bytes += record.tx.raw().len();
                txs.push(record.clone());
            }
            taken += 1;
        }
        let next = (taken < remaining).then(|| senders[taken - 1]);
        (txs, next)
    }

    /// A copy of the transactions waiting on `key`.
    pub fn waiters(&self, key: Key) -> Waiters {
        self.records.read().by_key.get(&key).cloned().unwrap_or_default()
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
    /// statuses, and the same wake index, each record filed under the condition it waits on and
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
            let record = records
                .wake
                .get(&expected.hash)
                .and_then(|key| records.by_key.get(key))
                .and_then(|waiters| waiters.records.get(&expected.hash));
            let Some(record) = record else {
                return fail(format!("{}: no wake record", expected.hash));
            };
            if (record.terms, record.nonce, record.lane, record.waits_on, &record.preds)
                != (
                    expected.terms,
                    expected.nonce,
                    expected.lane,
                    expected.waits_on,
                    &expected.preds,
                )
            {
                return fail(format!("{}: stale wake record", expected.hash));
            }
            if !records.by_key[&record.waits_on.key].conds.contains(record.waits_on, record.hash) {
                return fail(format!("{}: its condition is not filed", expected.hash));
            }
        }
        if records.wake.len() != wakeable {
            return fail(format!("{} wake records, pool {wakeable}", records.wake.len()));
        }
        for (key, waiters) in &records.by_key {
            if waiters.is_empty() || waiters.conds.len() != waiters.len() {
                return fail(format!(
                    "{key:?}: {} filed, {} records",
                    waiters.conds.len(),
                    waiters.len()
                ));
            }
        }
        let filed = records.by_key.values().map(Waiters::len).sum::<usize>();
        if filed != wakeable {
            return fail(format!("{filed} filed wake records, pool {wakeable}"));
        }
        Ok(())
    }
}
