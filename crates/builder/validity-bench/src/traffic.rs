//! Ordinary traffic and eligibility-gate flips submitted alongside the validity pool.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::{B256, Bytes};
use alloy_signer_local::PrivateKeySigner;
use base_execution_txpool::BasePooledTransaction;
use eyre::Result;
use parking_lot::Mutex;
use reth_transaction_pool::{PoolTransaction, TransactionOrigin, TransactionPool};
use serde::Serialize;
use tokio::{sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;

use crate::{
    GateFlip, GateKind, InjectPath, Percentiles, RejectionTally, RpcSubmitter, TrafficArgs,
    Workload,
};

/// Interval at which the ordinary stream tops up to its target rate.
pub const ORDINARY_TICK: Duration = Duration::from_millis(10);

/// Most ordinary submissions in flight.
pub const ORDINARY_MAX_IN_FLIGHT: usize = 512;

/// Outcome of the ordinary traffic stream.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TrafficReport {
    /// Configured rate.
    pub target_tps: f64,
    /// Submission path.
    pub via: Option<InjectPath>,
    /// Transactions submitted.
    pub submitted: u64,
    /// Transactions accepted.
    pub accepted: u64,
    /// Achieved submission rate.
    pub achieved_tps: f64,
    /// Admission latency in milliseconds: pool insert, or the full RPC round trip.
    pub admission_latency_ms: Percentiles,
    /// Rejections by label.
    pub rejections: RejectionTally,
}

/// Running totals of the ordinary stream, shared by its submission tasks.
#[derive(Debug, Default)]
pub struct TrafficTally {
    /// Transactions accepted.
    pub accepted: u64,
    /// Admission latency of every submission, in milliseconds.
    pub latencies_ms: Vec<f64>,
    /// Rejections by label.
    pub rejections: RejectionTally,
}

/// A constant-rate stream of signed transfers and scratch-storage writes from dedicated
/// senders, each sender's nonces assigned in submission order.
#[derive(Debug, Clone)]
pub struct OrdinaryTraffic {
    /// Transaction generator.
    pub workload: Arc<Workload>,
    /// Ordinary senders.
    pub senders: Arc<Vec<PrivateKeySigner>>,
    /// Stream knobs.
    pub args: TrafficArgs,
}

impl OrdinaryTraffic {
    /// Runs the stream until `cancel` fires.
    pub async fn run<P>(
        self,
        pool: P,
        rpc: Option<RpcSubmitter>,
        cancel: CancellationToken,
    ) -> TrafficReport
    where
        P: TransactionPool<Transaction = BasePooledTransaction> + Clone + 'static,
    {
        let tally = Arc::new(Mutex::new(TrafficTally::default()));
        let permits = Arc::new(Semaphore::new(ORDINARY_MAX_IN_FLIGHT));
        let mut tasks = JoinSet::new();
        let mut ticker = tokio::time::interval(ORDINARY_TICK);
        let started = Instant::now();
        let mut sent = 0u64;
        let senders = self.senders.len() as u64;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {}
            }
            let due = (started.elapsed().as_secs_f64() * self.args.ordinary_tps) as u64;
            while sent < due {
                let sender = &self.senders[(sent % senders) as usize];
                let raw = match self.workload.ordinary_tx(
                    sender,
                    sent / senders,
                    sent,
                    self.args.ordinary_storage_fraction,
                ) {
                    Ok(raw) => raw,
                    Err(error) => {
                        tally.lock().rejections.record("sign", || error.to_string());
                        sent += 1;
                        continue;
                    }
                };
                sent += 1;
                let Ok(permit) = Arc::clone(&permits).acquire_owned().await else { break };
                let (pool, rpc, tally) = (pool.clone(), rpc.clone(), Arc::clone(&tally));
                tasks.spawn(async move {
                    let started = Instant::now();
                    let result = Self::submit(&pool, rpc.as_ref(), raw).await;
                    let latency = started.elapsed().as_secs_f64() * 1e3;
                    let mut tally = tally.lock();
                    tally.latencies_ms.push(latency);
                    match result {
                        Ok(()) => tally.accepted += 1,
                        Err((label, message)) => tally.rejections.record(label, || message),
                    }
                    drop(permit);
                });
            }
            while tasks.try_join_next().is_some() {}
        }
        while tasks.join_next().await.is_some() {}
        let elapsed = started.elapsed().as_secs_f64();
        let tally = std::mem::take(&mut *tally.lock());
        TrafficReport {
            target_tps: self.args.ordinary_tps,
            via: Some(self.args.ordinary_via),
            submitted: sent,
            accepted: tally.accepted,
            achieved_tps: if elapsed > 0.0 { sent as f64 / elapsed } else { 0.0 },
            admission_latency_ms: Percentiles::of(tally.latencies_ms),
            rejections: tally.rejections,
        }
    }

    async fn submit<P>(
        pool: &P,
        rpc: Option<&RpcSubmitter>,
        raw: Bytes,
    ) -> Result<(), (&'static str, String)>
    where
        P: TransactionPool<Transaction = BasePooledTransaction>,
    {
        if let Some(rpc) = rpc {
            return rpc.send_raw(raw).await.map(drop).map_err(|error| ("rpc_error", error));
        }
        let tx = BasePooledTransaction::recover_raw_transaction(&raw)
            .map_err(|error| ("decode", error.to_string()))?;
        pool.add_transaction(TransactionOrigin::External, tx).await.map(drop).map_err(|error| {
            (base_execution_txpool::PoolRejectionLabel::from_error(&error), error.to_string())
        })
    }
}

/// Submits each scheduled gate flip just before the build of the block that should include it.
#[derive(Debug)]
pub struct GateFlipper {
    workload: Arc<Workload>,
    flipper: PrivateKeySigner,
    flipper_nonce: u64,
    gate_signers: Vec<PrivateKeySigner>,
    gate_nonces: Vec<u64>,
    pending: VecDeque<GateFlip>,
    /// Hashes of every submitted flip.
    pub submitted: Vec<B256>,
    /// Flip rejections by label.
    pub rejections: RejectionTally,
}

impl GateFlipper {
    /// Creates a flipper for every flip of `workload`.
    pub fn new(
        workload: Arc<Workload>,
        flipper: PrivateKeySigner,
        gate_signers: Vec<PrivateKeySigner>,
    ) -> Self {
        let pending = workload.flips().into();
        let gate_nonces = vec![0; gate_signers.len()];
        Self {
            workload,
            flipper,
            flipper_nonce: 0,
            gate_signers,
            gate_nonces,
            pending,
            submitted: Vec::new(),
            rejections: RejectionTally::default(),
        }
    }

    /// Submits every flip scheduled at or before `block`, returning how many were accepted.
    pub async fn submit_due<P>(&mut self, pool: &P, block: u64) -> Result<usize>
    where
        P: TransactionPool<Transaction = BasePooledTransaction>,
    {
        let mut accepted = 0;
        while self.pending.front().is_some_and(|flip| flip.block <= block) {
            let flip = self.pending.pop_front().expect("front checked");
            let flipper = self.flipper.address();
            let raw = if self.workload.layout.gate_kind == GateKind::Balance && !flip.open {
                let nonce = self.gate_nonces[flip.gate];
                self.gate_nonces[flip.gate] += 1;
                self.workload.flip_tx(flip, &self.gate_signers[flip.gate], nonce, flipper)?
            } else {
                let nonce = self.flipper_nonce;
                self.flipper_nonce += 1;
                self.workload.flip_tx(flip, &self.flipper, nonce, flipper)?
            };
            let tx = BasePooledTransaction::recover_raw_transaction(&raw)?;
            let hash = *tx.hash();
            let result = pool.add_transaction(TransactionOrigin::External, tx).await;
            if self.rejections.record_pool_result(&result) {
                self.submitted.push(hash);
                accepted += 1;
            }
        }
        Ok(accepted)
    }
}
