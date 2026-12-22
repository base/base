//! Concurrent validity-pool churn: inserts, fee-bump replacements, and removals.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256};
use alloy_signer_local::PrivateKeySigner;
use base_execution_txpool::BasePooledTransaction;
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use reth_transaction_pool::{PoolTransaction, TransactionOrigin, TransactionPool};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::{
    ChurnArgs, DrawTag, LOAD_BLOCK, Percentiles, RejectionTally, ValidityIngress, Workload,
};

/// Hashes of every validity transaction the run has admitted, for classifying payloads.
pub type ValidityHashes = Arc<RwLock<HashSet<B256>>>;

/// Current pooled hash and fee-bump count of each initially loaded validity transaction.
pub type LiveValidity = Arc<Mutex<Vec<Option<(B256, u32)>>>>;

/// Validity transactions the driver saw included, for churn to send from their senders again.
pub type IncludedValidity = Arc<Mutex<Vec<B256>>>;

/// What the driver records of the validity transactions in each payload: which hashes the run
/// admitted, and the included ones churn has yet to see.
#[derive(Debug, Clone, Default)]
pub struct ValidityTracking {
    /// Every admitted validity hash.
    pub admitted: ValidityHashes,
    /// Included validity hashes not yet taken by churn.
    pub included: IncludedValidity,
}

/// Recycled top-ups per `add_transactions` call; a slot's calls run concurrently.
pub const TOPUP_BATCH: usize = 512;

/// Reads an account's nonce on the canonical head.
#[derive(Clone)]
pub struct NonceReader(pub Arc<dyn Fn(Address) -> u64 + Send + Sync>);

impl std::fmt::Debug for NonceReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NonceReader")
    }
}

/// Outcome of the churn task.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ChurnReport {
    /// Slots the task ran.
    pub ticks: u64,
    /// New transactions accepted.
    pub inserted: u64,
    /// Of `inserted`, top-ups from recycled senders of the initial load.
    pub recycled: u64,
    /// Fee-bump replacements accepted.
    pub replaced: u64,
    /// Replacement targets no longer pooled, so not replaced.
    pub replace_skipped: u64,
    /// Transactions removed.
    pub removed: u64,
    /// Removal targets no longer pooled.
    pub remove_skipped: u64,
    /// Wall time per churn slot in milliseconds.
    pub tick_ms: Percentiles,
    /// Rejected inserts and replacements by label.
    pub rejections: RejectionTally,
}

/// Periodically mutates the validity pool while blocks are being built.
#[derive(Debug, Clone)]
pub struct Churn {
    /// Transaction generator.
    pub workload: Arc<Workload>,
    /// Senders of the initial load, used for replacements.
    pub validity_signers: Arc<Vec<PrivateKeySigner>>,
    /// Fresh senders for inserts.
    pub churn_signers: Arc<Vec<PrivateKeySigner>>,
    /// Churn knobs.
    pub args: ChurnArgs,
    /// Raw ingress checks.
    pub ingress: ValidityIngress,
    /// Pool origin.
    pub origin: TransactionOrigin,
    /// Slot length.
    pub slot: Duration,
    /// Canonical head number, published by the driver.
    pub head: Arc<AtomicU64>,
    /// Admitted validity hashes.
    pub hashes: ValidityHashes,
    /// Pooled state of the initial load.
    pub live: LiveValidity,
    /// Nonces of recycled senders; required by `--churn-topup-recycle`.
    pub nonces: Option<NonceReader>,
    /// Included validity transactions, whose senders `--churn-topup-recycle` frees at once.
    pub included: IncludedValidity,
}

impl Churn {
    /// Whether any churn is configured.
    pub const fn enabled(args: &ChurnArgs) -> bool {
        args.insert_per_slot > 0
            || args.replace_per_slot > 0
            || args.remove_per_slot > 0
            || args.target_occupancy.is_some()
    }

    /// Runs one churn slot per slot length, offset half a slot from the build cadence, until
    /// `cancel` fires. `occupancy` reports the validity pool's transaction count.
    pub async fn run<P>(
        self,
        pool: P,
        occupancy: impl Fn() -> usize + Send,
        cancel: CancellationToken,
    ) -> ChurnReport
    where
        P: TransactionPool<Transaction = BasePooledTransaction>,
    {
        let mut report = ChurnReport::default();
        let mut tick_ms = Vec::new();
        let start = tokio::time::Instant::now() + self.slot / 2;
        let mut ticker = tokio::time::interval_at(start, self.slot);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next_churn_sender = 0usize;
        let initial = self.validity_signers.len() as u64;
        // Senders of the initial load, admitted while `LOAD_BLOCK` was being built, by the last
        // block their transaction is includable in; those past it, or removed, can send again.
        let mut recycle = Recycle::new(self.validity_signers.len());
        if self.args.topup_recycle {
            for index in 0..self.validity_signers.len() {
                recycle.schedule(self.workload.deadline(index as u64, LOAD_BLOCK), index);
            }
            recycle.senders = self
                .live
                .lock()
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| Some(((*entry)?.0, index)))
                .collect();
        }
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {}
            }
            let started = Instant::now();
            let tick = report.ticks;
            report.ticks += 1;
            let current_block = self.head.load(Ordering::Relaxed) + 1;

            let topup = self.args.target_occupancy.map_or(0, |target| {
                target.saturating_sub(occupancy()).min(self.args.max_topup_per_slot)
            });
            recycle.release(current_block);
            for hash in std::mem::take(&mut *self.included.lock()) {
                recycle.included(&hash);
            }
            let recycled = if self.args.topup_recycle && topup > 0 {
                self.recycle(&pool, topup, current_block, &mut recycle, &mut report).await
            } else {
                0
            };
            report.recycled += recycled;
            report.inserted += recycled;
            let fresh = self.args.insert_per_slot + if self.args.topup_recycle { 0 } else { topup };
            let mut batch = Vec::new();
            for _ in 0..fresh {
                let Some(signer) = self.churn_signers.get(next_churn_sender) else { break };
                let index = initial + next_churn_sender as u64;
                next_churn_sender += 1;
                match self.admit(signer, index, 0, 0, current_block) {
                    Ok(tx) => batch.push(tx),
                    Err((label, message)) => report.rejections.record(label, || message),
                }
            }
            let hashes: Vec<B256> = batch.iter().map(|tx| *tx.hash()).collect();
            let results = pool.add_transactions(self.origin, batch).await;
            for (hash, result) in hashes.into_iter().zip(&results) {
                if report.rejections.record_pool_result(result) {
                    report.inserted += 1;
                    self.hashes.write().insert(hash);
                }
            }

            for draw in 0..self.args.replace_per_slot as u64 {
                if let Some((index, replaced, replacement)) =
                    self.replace(&pool, tick, draw, current_block, &mut report).await
                {
                    recycle.forget(&replaced);
                    recycle.senders.insert(replacement, index);
                }
            }
            let removals =
                if self.validity_signers.is_empty() { 0 } else { self.args.remove_per_slot };
            for draw in 0..removals as u64 {
                let index = self.pick(tick, draw, u64::MAX);
                let target = self.live.lock()[index].take();
                match target {
                    Some((hash, _)) if !pool.remove_transactions(vec![hash]).is_empty() => {
                        report.removed += 1;
                        recycle.forget(&hash);
                        recycle.free(index);
                    }
                    _ => report.remove_skipped += 1,
                }
            }
            tick_ms.push(started.elapsed().as_secs_f64() * 1e3);
        }
        report.tick_ms = Percentiles::of(tick_ms);
        report
    }

    /// Chooses an initially loaded transaction for draw `draw` of slot `tick`.
    fn pick(&self, tick: u64, draw: u64, salt: u64) -> usize {
        let word = self.workload.stream.word(DrawTag::Churn, tick, draw ^ salt);
        (word % self.validity_signers.len().max(1) as u64) as usize
    }

    /// Tops up `count` transactions from senders of the initial load whose transaction left the
    /// pool, signed in parallel off the runtime, and returns how many the pool accepted. A sender
    /// whose expired transaction the pool still holds waits for a later slot.
    async fn recycle<P>(
        &self,
        pool: &P,
        count: usize,
        current_block: u64,
        recycle: &mut Recycle,
        report: &mut ChurnReport,
    ) -> u64
    where
        P: TransactionPool<Transaction = BasePooledTransaction>,
    {
        let Some(nonces) = self.nonces.clone() else { return 0 };
        let picked: Vec<usize> = {
            let live = self.live.lock();
            let mut picked = Vec::with_capacity(count);
            let mut waiting = Vec::new();
            while picked.len() < count {
                let Some(index) = recycle.take() else { break };
                if live[index].is_some_and(|(hash, _)| pool.contains(&hash)) {
                    waiting.push(index);
                } else {
                    picked.push(index);
                }
            }
            for index in waiting {
                recycle.free(index);
            }
            picked
        };
        let this = self.clone();
        let signed = tokio::task::spawn_blocking(move || {
            picked
                .into_par_iter()
                .map(|index| {
                    let signer = &this.validity_signers[index];
                    let nonce = (nonces.0)(signer.address());
                    (index, this.admit(signer, index as u64, nonce, 0, current_block))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        let mut indices = Vec::with_capacity(signed.len());
        let mut batch = Vec::with_capacity(signed.len());
        for (index, admitted) in signed {
            match admitted {
                Ok(tx) => {
                    indices.push(index);
                    batch.push(tx);
                }
                Err((label, message)) => report.rejections.record(label, || message),
            }
        }
        let hashes: Vec<B256> = batch.iter().map(|tx| *tx.hash()).collect();
        // Admitted in concurrent batches, as the initial load is, so validation runs in parallel.
        let mut chunks = Vec::new();
        let mut batch = batch.into_iter().peekable();
        while batch.peek().is_some() {
            chunks.push(batch.by_ref().take(TOPUP_BATCH).collect::<Vec<_>>());
        }
        let results: Vec<_> = futures::future::join_all(
            chunks.into_iter().map(|chunk| pool.add_transactions(self.origin, chunk)),
        )
        .await
        .into_iter()
        .flatten()
        .collect();
        let mut accepted = 0;
        let mut live = self.live.lock();
        for ((index, hash), result) in indices.into_iter().zip(hashes).zip(&results) {
            if report.rejections.record_pool_result(result) {
                accepted += 1;
                self.hashes.write().insert(hash);
                if let Some((previous, _)) = live[index].replace((hash, 0)) {
                    recycle.forget(&previous);
                }
                recycle.sent(index, hash, self.workload.deadline(index as u64, current_block));
            } else {
                recycle.free(index);
            }
        }
        accepted
    }

    fn admit(
        &self,
        signer: &PrivateKeySigner,
        index: u64,
        nonce: u64,
        bump: u32,
        current_block: u64,
    ) -> Result<BasePooledTransaction, (&'static str, String)> {
        let tx = self
            .workload
            .validity_tx(signer, index, nonce, bump, current_block)
            .map_err(|error| ("sign", error.to_string()))?;
        self.ingress.admit(&tx, current_block)
    }

    /// Replaces a drawn transaction of the initial load by a fee bump, returning the sender's index
    /// with the replaced and the replacing hash when the pool accepted it.
    async fn replace<P>(
        &self,
        pool: &P,
        tick: u64,
        draw: u64,
        current_block: u64,
        report: &mut ChurnReport,
    ) -> Option<(usize, B256, B256)>
    where
        P: TransactionPool<Transaction = BasePooledTransaction>,
    {
        if self.validity_signers.is_empty() {
            return None;
        }
        let index = self.pick(tick, draw, 0);
        let Some((hash, bump)) = self.live.lock()[index] else {
            report.replace_skipped += 1;
            return None;
        };
        let Some(pooled) = pool.get(&hash) else {
            self.live.lock()[index] = None;
            report.replace_skipped += 1;
            return None;
        };
        let tx = match self.admit(
            &self.validity_signers[index],
            index as u64,
            pooled.nonce(),
            bump + 1,
            current_block,
        ) {
            Ok(tx) => tx,
            Err((label, message)) => {
                report.rejections.record(label, || message);
                return None;
            }
        };
        let replacement = *tx.hash();
        let result = pool.add_transaction(self.origin, tx).await;
        if !report.rejections.record_pool_result(&result) {
            return None;
        }
        report.replaced += 1;
        self.hashes.write().insert(replacement);
        self.live.lock()[index] = Some((replacement, bump + 1));
        Some((index, hash, replacement))
    }
}

/// Which senders of the initial load can send again: those whose transaction expired, was
/// removed, or was included, and when the rest expire.
#[derive(Debug, Default)]
pub struct Recycle {
    /// Senders by the last block their transaction is includable in, with the send it was for.
    pub expiries: BTreeMap<u64, Vec<(usize, u32)>>,
    /// Senders free to send again, oldest first, each once.
    pub queue: VecDeque<usize>,
    /// Whether each sender is queued.
    pub queued: Vec<bool>,
    /// How many times each sender has sent, so an expiry of an earlier send is ignored.
    pub sends: Vec<u32>,
    /// The sender of each pooled transaction of the initial load and its recycles, by hash.
    pub senders: HashMap<B256, usize>,
}

impl Recycle {
    /// No sender free yet, for `senders` senders.
    pub fn new(senders: usize) -> Self {
        Self { queued: vec![false; senders], sends: vec![0; senders], ..Default::default() }
    }

    /// Records that sender `index`'s current transaction is includable through block `deadline`.
    pub fn schedule(&mut self, deadline: u64, index: usize) {
        self.expiries.entry(deadline).or_default().push((index, self.sends[index]));
    }

    /// Records that sender `index` sent `hash`, includable through block `deadline`.
    pub fn sent(&mut self, index: usize, hash: B256, deadline: u64) {
        self.sends[index] += 1;
        self.senders.insert(hash, index);
        self.schedule(deadline, index);
    }

    /// Frees the senders whose current transaction cannot be included in `current_block` or later.
    pub fn release(&mut self, current_block: u64) {
        let pending = self.expiries.split_off(&current_block);
        for (_, expired) in std::mem::replace(&mut self.expiries, pending) {
            for (index, send) in expired {
                if self.sends[index] == send {
                    self.free(index);
                }
            }
        }
    }

    /// Frees the sender of `hash`, which a block included.
    pub fn included(&mut self, hash: &B256) {
        if let Some(index) = self.senders.remove(hash) {
            self.free(index);
        }
    }

    /// Forgets `hash`, which left the pool other than by inclusion.
    pub fn forget(&mut self, hash: &B256) {
        self.senders.remove(hash);
    }

    /// Queues sender `index` to send again, unless it is queued already.
    pub fn free(&mut self, index: usize) {
        if !std::mem::replace(&mut self.queued[index], true) {
            self.queue.push_back(index);
        }
    }

    /// The longest-free sender.
    pub fn take(&mut self) -> Option<usize> {
        let index = self.queue.pop_front()?;
        self.queued[index] = false;
        Some(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn senders_free_once_their_transaction_expires_or_is_included() {
        let mut recycle = Recycle::new(4);
        recycle.schedule(10, 1);
        recycle.schedule(12, 2);
        recycle.schedule(10, 3);
        recycle.release(10);
        assert_eq!(recycle.take(), None, "still includable in block 10");
        recycle.release(11);
        assert_eq!((recycle.take(), recycle.take()), (Some(1), Some(3)));

        // Sender 1 sends again; its first deadline was already used, and a later expiry of the
        // new send frees it, as does its inclusion, but only once.
        let hash = B256::repeat_byte(7);
        recycle.sent(1, hash, 20);
        recycle.included(&hash);
        recycle.release(21);
        recycle.release(22);
        assert_eq!((recycle.take(), recycle.take(), recycle.take()), (Some(1), Some(2), None));

        // An expiry of a send the sender has since replaced is ignored.
        recycle.sent(3, B256::repeat_byte(8), 30);
        recycle.sent(3, B256::repeat_byte(9), 40);
        recycle.release(31);
        assert_eq!(recycle.take(), None);
        recycle.release(41);
        assert_eq!(recycle.take(), Some(3));
    }
}
