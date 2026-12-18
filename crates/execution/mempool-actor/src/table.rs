//! The read table: what the node's synchronous reads see of the pool.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, TxHash, U256, map::HashMap};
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
/// A build takes a copy of each key's wakeables the first time it writes the key, and
/// [`Self::wake`] removes what it returns, so a build wakes each transaction at most once
/// however often its writes move the key. Each record keeps the table's sequence when it was
/// set, and [`Self::wake`] never returns a record set after `max_seq`.
#[derive(Debug, Clone)]
pub struct KeyWakeables {
    conditions: Thresholds<TxHash>,
    records: HashMap<TxHash, (u64, Arc<Wakeable<PooledTx>>)>,
    /// The last sequence whose records a build may wake: its view's sequence on a build's
    /// copy, `u64::MAX` in the table.
    max_seq: u64,
    /// How long taking a build's copy took, zero in the table. Timed only for a key something
    /// waits on, so a build reads no clock for the keys it writes that nothing waits on.
    copy_cost: Duration,
}

impl Default for KeyWakeables {
    fn default() -> Self {
        Self {
            conditions: Thresholds::default(),
            records: HashMap::default(),
            max_seq: u64::MAX,
            copy_cost: Duration::ZERO,
        }
    }
}

impl KeyWakeables {
    fn insert(&mut self, record: &Arc<Wakeable<PooledTx>>, seq: u64) {
        self.conditions.insert(record.waits_on, record.hash);
        self.records.insert(record.hash, (seq, Arc::clone(record)));
    }

    fn remove(&mut self, hash: &TxHash) -> Option<Arc<Wakeable<PooledTx>>> {
        let (_, record) = self.records.remove(hash)?;
        self.conditions.remove(record.waits_on, *hash);
        Some(record)
    }

    /// Removes and returns the transactions whose condition a write from `old` to `new` makes
    /// true and that were set by `max_seq`. It visits each field filed under the key (at most
    /// 528, see [`base_mempool::Field`]) and the conditions the write flips.
    ///
    /// A flipped record set after `max_seq` is removed without being returned: the build never
    /// wakes it, so later writes need not visit it again.
    pub fn wake(&mut self, old: U256, new: U256) -> Vec<Arc<Wakeable<PooledTx>>> {
        let mut flipped = Vec::new();
        self.conditions.flips(old, new, &mut flipped);
        let mut woken = Vec::new();
        for hash in flipped {
            let (set_at, record) = &self.records[&hash];
            if *set_at > self.max_seq {
                self.remove(&hash);
            } else if record.waits_on.holds(new)
                && let Some(record) = self.remove(&hash)
            {
                woken.push(record);
            }
        }
        woken
    }

    /// Number of waiting transactions, those set after `max_seq` included.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no transaction waits.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// How long taking this copy for a build took: zero if nothing waited on the key.
    pub const fn copy_cost(&self) -> Duration {
        self.copy_cost
    }
}

/// The records, by hash and by sender, and the wake index: the Parked transactions a block's
/// own writes can make Ready, each under the state key of its first unmet condition.
#[derive(Debug, Default)]
pub struct Records {
    /// The pool's head when it sent the effects recorded last. A wake record holds the truth of
    /// its conditions at that head, so it is served to a build on that head only.
    head: B256,
    /// Bumped on each [`ReadTable::apply`]: a build serves only the wake records set at or before
    /// the sequence of its view.
    seq: u64,
    by_hash: HashMap<TxHash, TxRecord>,
    by_sender: HashMap<Address, Vec<TxHash>>,
    wake: HashMap<TxHash, Key>,
    by_key: HashMap<Key, KeyWakeables>,
}

impl Records {
    /// Records a transaction the pool just added, Parked until an effect says otherwise.
    fn insert(&mut self, tx: &Arc<PooledTx>) {
        let hash = tx.hash();
        self.by_hash.insert(hash, TxRecord { tx: Arc::clone(tx), status: Status::Parked });
        self.by_sender.entry(tx.sender()).or_default().push(hash);
    }

    /// Sets or drops a transaction's wake record, filed under the key it waits on.
    fn set_wake(&mut self, hash: TxHash, record: Option<&Arc<Wakeable<PooledTx>>>) {
        if let Some(key) = self.wake.remove(&hash)
            && let Some(wakeables) = self.by_key.get_mut(&key)
        {
            wakeables.remove(&hash);
            if wakeables.is_empty() {
                self.by_key.remove(&key);
            }
        }
        if let Some(record) = record {
            self.by_key.entry(record.waits_on.key).or_default().insert(record, self.seq);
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

    /// A page of the pool for a replica that reloads it: the transactions whose hash is above
    /// `after`, by hash, until their encodings reach `max_bytes`. Also returns the page's last
    /// hash while transactions above it remain, the `after` of the next page. A transaction
    /// held from the first page to the last is in exactly one page.
    pub fn page(&self, after: Option<TxHash>, max_bytes: usize) -> (Vec<TxRecord>, Option<TxHash>) {
        // Sorted outside the lock, so the pool's writes do not wait for the sort.
        let mut hashes: Vec<TxHash> = self
            .records
            .read()
            .by_hash
            .keys()
            .filter(|hash| after.is_none_or(|after| **hash > after))
            .copied()
            .collect();
        hashes.sort_unstable();
        let records = self.records.read();
        let (mut txs, mut bytes): (Vec<TxRecord>, usize) = (Vec::new(), 0);
        for hash in &hashes {
            if bytes >= max_bytes
                && let Some(last) = txs.last()
            {
                let last = last.tx.hash();
                return (txs, Some(last));
            }
            if let Some(record) = records.by_hash.get(hash) {
                bytes += record.tx.raw().len();
                txs.push(record.clone());
            }
        }
        (txs, None)
    }

    /// A copy of the transactions waiting on `key`, for a build on `parent` whose view the pool
    /// took at sequence `seq`: none if the pool has left `parent`, since each record holds the
    /// truth of its conditions at the head. [`KeyWakeables::wake`] never returns a record set
    /// after the view: the transactions ahead of it in its lane may have been admitted after the
    /// view too, so the build would run it without them. It waits for the next block.
    pub fn wakeables(&self, key: Key, parent: B256, seq: u64) -> KeyWakeables {
        let records = self.records.read();
        if records.head != parent {
            return KeyWakeables::default();
        }
        let Some(wakeables) = records.by_key.get(&key) else { return KeyWakeables::default() };
        let start = Instant::now();
        let mut copy = wakeables.clone();
        copy.max_seq = seq;
        copy.copy_cost = start.elapsed();
        copy
    }

    /// The sequence of the last [`Self::apply`]. The pool actor, the only writer, reads it
    /// for a build view.
    pub fn seq(&self) -> u64 {
        self.records.read().seq
    }

    /// Number of pooled transactions.
    pub fn len(&self) -> usize {
        self.records.read().by_hash.len()
    }

    /// Whether the pool holds nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Records what a run of pool inputs did, in order, under one write lock, with `head` the
    /// pool's head once it applied them.
    pub fn apply(&self, head: B256, fxs: &[Effects<PooledTx>]) {
        let mut records = self.records.write();
        records.head = head;
        records.seq += 1;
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
                .and_then(|wakeables| wakeables.records.get(&expected.hash))
                .map(|(_, record)| record);
            let Some(record) = record else {
                return fail(format!("{}: no wake record", expected.hash));
            };
            if (record.terms, record.nonce, record.lane, record.waits_on, record.unmet)
                != (
                    expected.terms,
                    expected.nonce,
                    expected.lane,
                    expected.waits_on,
                    expected.unmet,
                )
            {
                return fail(format!("{}: stale wake record", expected.hash));
            }
            if !records.by_key[&record.waits_on.key]
                .conditions
                .contains(record.waits_on, record.hash)
            {
                return fail(format!("{}: its condition is not filed", expected.hash));
            }
        }
        if records.wake.len() != wakeable {
            return fail(format!("{} wake records, pool {wakeable}", records.wake.len()));
        }
        for (key, wakeables) in &records.by_key {
            if wakeables.is_empty() || wakeables.conditions.len() != wakeables.len() {
                return fail(format!(
                    "{key:?}: {} filed, {} records",
                    wakeables.conditions.len(),
                    wakeables.len()
                ));
            }
        }
        let filed = records.by_key.values().map(KeyWakeables::len).sum::<usize>();
        if filed != wakeable {
            return fail(format!("{filed} filed wake records, pool {wakeable}"));
        }
        Ok(())
    }
}
