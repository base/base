//! Validity-transaction admission: the raw-ingress checks, direct pool inserts, and the
//! JSON-RPC submission path, with rejection accounting.

use std::{collections::BTreeMap, time::Instant};

use alloy_primitives::{B256, Bytes};
use alloy_rpc_client::RpcClient;
use base_execution_txpool::{
    BasePooledTransaction, PoolRejectionLabel, TransactionValidity, ValidityAuthorization,
    ValidityPredicate, ValiditySignatureMetrics, ValiditySignatureMode,
};
use base_txpool_rpc::SendRawTransactionValidityOptions;
use futures::{StreamExt, stream};
use reth_transaction_pool::{
    AddedTransactionOutcome, PoolResult, PoolTransaction, TransactionOrigin, TransactionPool,
};
use serde::Serialize;

use crate::{InsertOrigin, ValidityTx};

/// Count and first message of one rejection label.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RejectionCount {
    /// Rejections with this label.
    pub count: u64,
    /// First rejection message seen.
    pub sample: String,
}

/// Rejections by label.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RejectionTally {
    /// Rejections keyed by label.
    pub by_label: BTreeMap<String, RejectionCount>,
}

impl RejectionTally {
    /// Records one rejection.
    pub fn record(&mut self, label: &str, message: impl FnOnce() -> String) {
        let entry = self.by_label.entry(label.to_owned()).or_default();
        if entry.count == 0 {
            entry.sample = message();
        }
        entry.count += 1;
    }

    /// Total rejections.
    pub fn total(&self) -> u64 {
        self.by_label.values().map(|entry| entry.count).sum()
    }

    /// Records a pool insert result, returning whether the pool accepted the transaction.
    pub fn record_pool_result(&mut self, result: &PoolResult<AddedTransactionOutcome>) -> bool {
        match result {
            Ok(_) => true,
            Err(error) => {
                self.record(PoolRejectionLabel::from_error(error), || error.to_string());
                false
            }
        }
    }
}

/// Raw validity ingress checks, mirroring `base_sendRawTransactionValidity` on a node that
/// accepts submissions itself rather than forwarding them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidityIngress {
    /// Most predicates per transaction.
    pub max_predicates: usize,
    /// Validity window in seconds.
    pub max_expiry_secs: u64,
    /// Block interval used to convert the window into blocks.
    pub block_interval_millis: u64,
    /// Validity-signature rollout policy.
    pub signature_mode: ValiditySignatureMode,
}

impl ValidityIngress {
    /// Validates predicates, recovers the sender, and attaches the authorized sidecar, in the
    /// same order as the RPC handler. `current_block` is the block being built.
    pub fn admit(
        &self,
        tx: &ValidityTx,
        current_block: u64,
    ) -> Result<BasePooledTransaction, (&'static str, String)> {
        ValidityPredicate::validate_batch(&tx.predicates, self.max_predicates)
            .map_err(|error| ("invalid_predicates", error.to_string()))?;
        ValidityPredicate::validate_block_expiry_bounds(
            &tx.predicates,
            current_block,
            self.max_expiry_secs,
            self.block_interval_millis,
        )
        .map_err(|error| ("invalid_block_expiry", error.to_string()))?;
        let transaction = BasePooledTransaction::recover_raw_transaction(tx.raw.as_ref())
            .map_err(|error| ("decode", error.to_string()))?;
        let validity = ValidityAuthorization::validate_recovered(
            &transaction,
            TransactionValidity { validity: tx.predicates.clone(), validity_signature: None },
            self.signature_mode,
        )
        .map_err(|error| ("authorization", error.to_string()))?;
        ValiditySignatureMetrics::accepted("ingress", "unsigned").increment(1);
        Ok(transaction.with_validity(validity))
    }
}

/// Timing of one bulk insert.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct InsertOutcome {
    /// Transactions submitted to the pool or RPC.
    pub submitted: u64,
    /// Transactions accepted.
    pub accepted: u64,
    /// Hashes accepted, in submission order.
    #[serde(skip)]
    pub accepted_hashes: Vec<B256>,
    /// Rejections by label.
    pub rejections: RejectionTally,
    /// Per-batch (pool) or per-request (RPC) latency, in milliseconds.
    #[serde(skip)]
    pub latencies_ms: Vec<f64>,
    /// Wall time of the insert phase, in milliseconds.
    pub wall_ms: f64,
}

impl InsertOrigin {
    /// The pool origin for this choice.
    pub const fn pool_origin(self) -> TransactionOrigin {
        match self {
            Self::Private => TransactionOrigin::Private,
            Self::External => TransactionOrigin::External,
        }
    }
}

/// Submits transactions to a pool in concurrent batches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolInserter {
    /// Pool origin.
    pub origin: TransactionOrigin,
    /// Transactions per `add_transactions` call.
    pub batch: usize,
    /// Calls in flight.
    pub concurrency: usize,
}

impl PoolInserter {
    /// Inserts every transaction, returning the accepted hashes and per-batch latencies.
    pub async fn insert<P>(
        &self,
        pool: &P,
        transactions: Vec<BasePooledTransaction>,
    ) -> InsertOutcome
    where
        P: TransactionPool<Transaction = BasePooledTransaction>,
    {
        let started = Instant::now();
        let submitted = transactions.len() as u64;
        let mut remaining = transactions.into_iter();
        let batch = self.batch;
        let batches = std::iter::from_fn(move || {
            let chunk: Vec<_> = remaining.by_ref().take(batch).collect();
            (!chunk.is_empty()).then_some(chunk)
        });
        let origin = self.origin;
        let mut results = stream::iter(batches)
            .map(|chunk| async move {
                let hashes: Vec<B256> = chunk.iter().map(|tx| *tx.hash()).collect();
                let started = Instant::now();
                let results = pool.add_transactions(origin, chunk).await;
                (hashes, results, started.elapsed().as_secs_f64() * 1e3)
            })
            .buffer_unordered(self.concurrency);
        let mut outcome = InsertOutcome { submitted, ..Default::default() };
        while let Some((hashes, results, latency)) = results.next().await {
            outcome.latencies_ms.push(latency);
            for (hash, result) in hashes.into_iter().zip(&results) {
                if outcome.rejections.record_pool_result(result) {
                    outcome.accepted_hashes.push(hash);
                }
            }
        }
        outcome.accepted = outcome.accepted_hashes.len() as u64;
        outcome.wall_ms = started.elapsed().as_secs_f64() * 1e3;
        outcome
    }
}

/// Submits transactions over the node's HTTP JSON-RPC server.
#[derive(Debug, Clone)]
pub struct RpcSubmitter {
    client: RpcClient,
}

impl RpcSubmitter {
    /// Connects to `url`.
    pub fn new(url: &str) -> eyre::Result<Self> {
        Ok(Self { client: RpcClient::builder().http(url.parse()?) })
    }

    /// Calls `eth_sendRawTransaction`.
    pub async fn send_raw(&self, raw: Bytes) -> Result<B256, String> {
        self.client
            .request::<_, B256>("eth_sendRawTransaction", (raw,))
            .await
            .map_err(|error| error.to_string())
    }

    /// Calls `base_sendRawTransactionValidity` with unsigned predicates.
    pub async fn send_validity(&self, tx: &ValidityTx) -> Result<B256, String> {
        let options = SendRawTransactionValidityOptions {
            validity: tx.predicates.clone(),
            validity_signature: None,
        };
        self.client
            .request::<_, B256>("base_sendRawTransactionValidity", (tx.raw.clone(), options))
            .await
            .map_err(|error| error.to_string())
    }

    /// Submits every validity transaction with `concurrency` requests in flight.
    pub async fn insert_validity(&self, txs: &[ValidityTx], concurrency: usize) -> InsertOutcome {
        let started = Instant::now();
        let mut results = stream::iter(txs)
            .map(|tx| async move {
                let started = Instant::now();
                let result = self.send_validity(tx).await;
                (result, started.elapsed().as_secs_f64() * 1e3)
            })
            .buffer_unordered(concurrency);
        let mut outcome = InsertOutcome { submitted: txs.len() as u64, ..Default::default() };
        while let Some((result, latency)) = results.next().await {
            outcome.latencies_ms.push(latency);
            match result {
                Ok(hash) => outcome.accepted_hashes.push(hash),
                Err(error) => outcome.rejections.record("rpc_error", || error),
            }
        }
        outcome.accepted = outcome.accepted_hashes.len() as u64;
        outcome.wall_ms = started.elapsed().as_secs_f64() * 1e3;
        outcome
    }
}
