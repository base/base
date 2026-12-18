//! Concurrent validity-pool churn: inserts, fee-bump replacements, and removals.

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use alloy_signer_local::PrivateKeySigner;
use base_execution_txpool::BasePooledTransaction;
use parking_lot::{Mutex, RwLock};
use reth_transaction_pool::{PoolTransaction, TransactionOrigin, TransactionPool};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::{ChurnArgs, DrawTag, Percentiles, RejectionTally, ValidityIngress, Workload};

/// Hashes of every validity transaction the run has admitted, for classifying payloads.
pub type ValidityHashes = Arc<RwLock<HashSet<B256>>>;

/// Current pooled hash and fee-bump count of each initially loaded validity transaction.
pub type LiveValidity = Arc<Mutex<Vec<Option<(B256, u32)>>>>;

/// Outcome of the churn task.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ChurnReport {
    /// Slots the task ran.
    pub ticks: u64,
    /// New transactions accepted.
    pub inserted: u64,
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
            let mut batch = Vec::new();
            for _ in 0..self.args.insert_per_slot + topup {
                let Some(signer) = self.churn_signers.get(next_churn_sender) else { break };
                let index = initial + next_churn_sender as u64;
                next_churn_sender += 1;
                match self.admit(signer, index, 0, current_block) {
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
                self.replace(&pool, tick, draw, current_block, &mut report).await;
            }
            let removals =
                if self.validity_signers.is_empty() { 0 } else { self.args.remove_per_slot };
            for draw in 0..removals as u64 {
                let index = self.pick(tick, draw, u64::MAX);
                let target = self.live.lock()[index].take();
                match target {
                    Some((hash, _)) if !pool.remove_transactions(vec![hash]).is_empty() => {
                        report.removed += 1;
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

    fn admit(
        &self,
        signer: &PrivateKeySigner,
        index: u64,
        bump: u32,
        current_block: u64,
    ) -> Result<BasePooledTransaction, (&'static str, String)> {
        let tx = self
            .workload
            .validity_tx(signer, index, 0, bump, current_block)
            .map_err(|error| ("sign", error.to_string()))?;
        self.ingress.admit(&tx, current_block)
    }

    async fn replace<P>(
        &self,
        pool: &P,
        tick: u64,
        draw: u64,
        current_block: u64,
        report: &mut ChurnReport,
    ) where
        P: TransactionPool<Transaction = BasePooledTransaction>,
    {
        if self.validity_signers.is_empty() {
            return;
        }
        let index = self.pick(tick, draw, 0);
        let Some((hash, bump)) = self.live.lock()[index] else {
            report.replace_skipped += 1;
            return;
        };
        if !pool.contains(&hash) {
            self.live.lock()[index] = None;
            report.replace_skipped += 1;
            return;
        }
        let tx = match self.admit(
            &self.validity_signers[index],
            index as u64,
            bump + 1,
            current_block,
        ) {
            Ok(tx) => tx,
            Err((label, message)) => {
                report.rejections.record(label, || message);
                return;
            }
        };
        let replacement = *tx.hash();
        let result = pool.add_transaction(self.origin, tx).await;
        if report.rejections.record_pool_result(&result) {
            report.replaced += 1;
            self.hashes.write().insert(replacement);
            self.live.lock()[index] = Some((replacement, bump + 1));
        }
    }
}
