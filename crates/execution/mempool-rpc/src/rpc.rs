use core::time::Duration;
use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use alloy_primitives::{TxHash, keccak256};
use base_mempool::NotNow;
use base_mempool_actor::{Mempool, MempoolMode, NotNowReason, Verdict};
use base_mempool_check::ValiditySignatureMode;
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};
use jsonrpsee::{
    core::RpcResult,
    proc_macros::rpc,
    types::{ErrorCode, ErrorObjectOwned},
};
use serde_json::{Map, json};
use tracing::debug;

use crate::{
    DEFAULT_MAX_VALIDITY_PREDICATES, InadmissibleValidity, InsertResponse, MempoolPage,
    ReplicaApiMetrics, ReplicaTx, TransactionValidity, ValiditySignatureMetrics, WireVerdict,
};

/// Host name of this builder, part of the validated-insert event ID.
///
/// The ingress sends each transaction to every replica, so without it the events from different
/// builders share an ID and the archive keeps only one of them. Empty if the host name cannot be
/// read.
static BUILDER_HOST: LazyLock<String> = LazyLock::new(|| {
    hostname::get().ok().and_then(|name| name.into_string().ok()).unwrap_or_default()
});

/// Most bytes of one message the replicas and the ingress send each other: jsonrpsee's default
/// bound on a request or response body, under the caps a reth node puts on a request (15 MB)
/// and a response (160 MB).
pub const MAX_MESSAGE_BYTES: usize = 10 * 1024 * 1024;

/// Most transactions in one call of `base_insertValidatedTransactionsV2`: the ingress batches
/// no more, and a replica refuses more before any check. Bytes do not bound how long the replica
/// takes to answer, while the call timeout ([`REQUEST_TIMEOUT`], 5 s) holds for the whole call. A
/// check with 64 predicates on keys no other transaction reads takes about 0.2 ms, so even at
/// 1 ms a check, which leaves room for reads from a cold state, a full batch checked on one
/// worker takes about 1 s and a healthy replica answers in time.
pub const MAX_BATCH_TXS: usize = 1_024;

/// Longest one call between the replicas and the ingress may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a replica learns whether its sequencer leads, and so how often the ingress needs to
/// hear from each replica. Leadership moves rarely, and the consensus node answers the question
/// locally, so this bounds the events leaked or lost around a transfer to a few blocks.
pub const LEADER_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// EIP-1474's "resource unavailable": what this node's mempool cannot serve in its state.
const RESOURCE_UNAVAILABLE: i32 = -32002;

/// RPC interface through which the ingress and the other replicas reach this replica's mempool.
#[rpc(server, namespace = "base")]
pub trait ReplicaApi {
    /// Answers pre-validated transactions from the mempool: one verdict per transaction, in
    /// order, and whether this replica's sequencer leads. An empty batch answers only whether it
    /// leads.
    ///
    /// `gap` says the caller lost transactions for this replica since its last delivered batch.
    /// The replica then reloads the other replicas' pools.
    ///
    /// Only in `--mempool.mode on`. Fails as a whole otherwise, when the batch holds more than
    /// [`MAX_BATCH_TXS`] transactions, or when any entry does not deserialize as a `ReplicaTx`.
    #[method(name = "insertValidatedTransactionsV2")]
    async fn insert_validated_transactions_v2(
        &self,
        txs: Vec<ReplicaTx>,
        gap: bool,
    ) -> RpcResult<InsertResponse>;

    /// A page of the mempool, for a starting replica that reloads it: the transactions whose hash
    /// is above `after`, by hash, until their JSON reaches [`MAX_MESSAGE_BYTES`], and where the
    /// next page starts. A page holds at least one transaction, so its JSON stays under the
    /// 160 MB a reth node answers. Refused while the mempool is off or not reloaded yet.
    ///
    /// It hands out the whole pool, like the inserts it trusts: serve this API to the other
    /// replicas and the ingress only, never to the public.
    #[method(name = "mempoolPage")]
    async fn mempool_page(&self, after: Option<TxHash>) -> RpcResult<MempoolPage>;
}

/// Server implementation of [`ReplicaApi`] backed by the new mempool.
///
/// It trusts the sender each transaction carries, which the ingress recovered, and holds the
/// validity predicates to this replica's count limit and signature rollout policy before the
/// mempool checks the transaction. In [`MempoolMode::Off`] it refuses every call.
#[derive(Debug)]
pub struct ReplicaApiImpl {
    mempool: MempoolMode,
    max_validity_predicates: usize,
    validity_signature_mode: ValiditySignatureMode,
    leader: Arc<AtomicBool>,
}

impl ReplicaApiImpl {
    /// Creates a handler answering from `mempool`, with the default predicate limit, no
    /// signature policy and a sequencer that never leads.
    pub fn new(mempool: MempoolMode) -> Self {
        Self {
            mempool,
            max_validity_predicates: DEFAULT_MAX_VALIDITY_PREDICATES,
            validity_signature_mode: ValiditySignatureMode::Off,
            leader: Arc::default(),
        }
    }

    /// Sets the most validity predicates one transaction may carry.
    #[must_use]
    pub const fn with_max_validity_predicates(mut self, max: usize) -> Self {
        self.max_validity_predicates = max;
        self
    }

    /// Sets the shared staged validity-signature rollout policy (default: off).
    #[must_use]
    pub const fn with_validity_signature_mode(mut self, mode: ValiditySignatureMode) -> Self {
        self.validity_signature_mode = mode;
        self
    }

    /// Reads whether this replica's sequencer leads from `leader`, the leadership probe's bit
    /// (default: never leads).
    #[must_use]
    pub fn with_leader(mut self, leader: Arc<AtomicBool>) -> Self {
        self.leader = leader;
        self
    }
}

#[async_trait::async_trait]
impl ReplicaApiServer for ReplicaApiImpl {
    async fn insert_validated_transactions_v2(
        &self,
        txs: Vec<ReplicaTx>,
        gap: bool,
    ) -> RpcResult<InsertResponse> {
        debug!(txs = txs.len(), gap, "rpc::insert_validated_transactions_v2");
        if txs.len() > MAX_BATCH_TXS {
            return Err(ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                format!("at most {MAX_BATCH_TXS} transactions per call"),
                None::<()>,
            ));
        }
        let MempoolMode::On(mempool) = &self.mempool else {
            return Err(ErrorObjectOwned::owned(
                RESOURCE_UNAVAILABLE,
                "the mempool does not answer on this node",
                None::<()>,
            ));
        };
        if gap {
            mempool.ask_reload();
        }
        // The ingress gives up at the same timeout and marks a gap. Dropping the pending verdicts
        // here lets the check queue drop the jobs nobody waits for.
        let answers =
            tokio::time::timeout(REQUEST_TIMEOUT, self.submit(mempool, txs)).await.map_err(
                |_| ErrorObjectOwned::owned(RESOURCE_UNAVAILABLE, "request timed out", None::<()>),
            )?;
        let leader = self.leader.load(Ordering::Relaxed);
        let verdicts = answers
            .into_iter()
            .map(|answer| match answer {
                Ok(verdict) => verdict.into(),
                Err(error) => WireVerdict::Final { reason: error.message().to_owned() },
            })
            .collect();
        Ok(InsertResponse { leader, verdicts })
    }

    async fn mempool_page(&self, after: Option<TxHash>) -> RpcResult<MempoolPage> {
        let mempool = match &self.mempool {
            MempoolMode::On(mempool) if mempool.is_reloaded() => mempool,
            _ => {
                return Err(ErrorObjectOwned::owned(
                    RESOURCE_UNAVAILABLE,
                    "the mempool is off or not reloaded yet",
                    None::<()>,
                ));
            }
        };
        // A transaction's JSON is its raw bytes in hex, more than twice as long, so a page of half
        // the bound in raw bytes is about what the JSON bound below takes, without cloning twice
        // as many records. The JSON length depends on the predicates too, so only the encoding
        // measures it. The page holds at least one transaction, however large.
        let (records, mut next) = mempool.page(after, MAX_MESSAGE_BYTES / 2);
        // Read after the page: the pool admits at a head only once it is there, so every
        // transaction in the page was admitted at this head or before.
        let head = mempool.head().id().number;
        let (mut txs, mut bytes) = (Vec::with_capacity(records.len()), 0);
        for (taken, record) in records.iter().enumerate() {
            let tx = ReplicaTx::from(&*record.tx);
            // Plus one for the comma that separates it from the next.
            bytes += serde_json::to_vec(&tx).map_or(0, |json| json.len()) + 1;
            if bytes > MAX_MESSAGE_BYTES && taken > 0 {
                next = Some(records[taken - 1].tx.hash());
                break;
            }
            txs.push(tx);
        }
        Ok(MempoolPage { txs, next, head })
    }
}

impl ReplicaApiImpl {
    /// Answers `txs` from the mempool, in order, and records each answer: the mempool's verdict,
    /// or the error of a transaction this RPC refuses before the mempool sees it.
    async fn submit(
        &self,
        mempool: &Mempool,
        txs: Vec<ReplicaTx>,
    ) -> Vec<Result<Verdict, ErrorObjectOwned>> {
        let mut results = vec![Ok(Verdict::Held); txs.len()];
        let mut admitted = Vec::with_capacity(txs.len());
        let mut submissions = Vec::with_capacity(txs.len());
        for (index, tx) in txs.into_iter().enumerate() {
            match self.check_validity(&tx.validity) {
                Ok(()) => {
                    admitted.push((index, keccak256(&tx.raw), tx.raw.len()));
                    submissions.push(tx.submission());
                }
                Err(error) => results[index] = Err(error),
            }
        }
        // An empty call is the ingress's ping: timing it would skew the insert time.
        if submissions.is_empty() {
            return results;
        }
        let start = Instant::now();
        let verdicts = mempool.submit(submissions).await;
        ReplicaApiMetrics::insert_duration().record(start.elapsed().as_secs_f64());
        for ((index, tx_hash, encoded_len), verdict) in admitted.into_iter().zip(verdicts) {
            match &verdict {
                Verdict::Held => Self::accepted(tx_hash, encoded_len),
                // A full pool refuses most inserts, and the count alone tells it is full: the
                // journal skips these.
                Verdict::NotNow(NotNowReason::Pool(
                    NotNow::PoolFull { .. } | NotNow::AccountFull,
                )) => {
                    ReplicaApiMetrics::txs_rejected(verdict.label()).increment(1);
                }
                Verdict::NotNow(why) => {
                    Self::rejected(tx_hash, encoded_len, "mempool_not_now", why);
                }
                Verdict::Final(why) => Self::rejected(tx_hash, encoded_len, "mempool_final", why),
            }
            results[index] = Ok(verdict);
        }
        results
    }

    /// Holds a transaction's validity sidecar to this replica's limits
    /// ([`TransactionValidity::admit`]), and counts the sidecars it accepts.
    fn check_validity(&self, validity: &TransactionValidity) -> RpcResult<()> {
        validity.admit(self.max_validity_predicates, self.validity_signature_mode).map_err(
            |error| {
                let label = match &error {
                    InadmissibleValidity::Predicates(_) => {
                        ReplicaApiMetrics::txs_rejected("too_many_predicates").increment(1);
                        None
                    }
                    InadmissibleValidity::Signature(error) => {
                        ValiditySignatureMetrics::rejected("builder", error.as_label())
                            .increment(1);
                        Some(error.as_label())
                    }
                };
                ErrorObjectOwned::owned(ErrorCode::InvalidParams.code(), error.to_string(), label)
            },
        )?;
        if !validity.validity.is_empty() {
            let signed = if validity.validity_signature.is_some() { "signed" } else { "unsigned" };
            ValiditySignatureMetrics::accepted("builder", signed).increment(1);
        }
        Ok(())
    }

    /// Records a transaction the mempool holds: its event and its count.
    fn accepted(tx_hash: TxHash, encoded_len: usize) {
        Self::emit_validated_insert_event(
            TransactionEventType::TxpoolValidatedInsertAccepted,
            tx_hash,
            || Map::from_iter([("encoded_len".to_string(), json!(encoded_len))]),
        );
        debug!(tx_hash = %tx_hash, "inserted validated transaction");
        ReplicaApiMetrics::txs_inserted().increment(1);
    }

    /// Records a transaction the mempool refused: its count under `label` and its event.
    fn rejected(
        tx_hash: TxHash,
        encoded_len: usize,
        label: &'static str,
        error: &dyn core::fmt::Display,
    ) {
        Self::emit_validated_insert_event(
            TransactionEventType::TxpoolValidatedInsertRejected,
            tx_hash,
            || {
                Map::from_iter([
                    ("rejection_stage".to_string(), json!("pool_insert")),
                    ("encoded_len".to_string(), json!(encoded_len)),
                    ("error".to_string(), json!(error.to_string())),
                ])
            },
        );
        debug!(tx_hash = %tx_hash, error = %error, "mempool refused transaction");
        ReplicaApiMetrics::txs_rejected(label).increment(1);
    }

    /// Emits a validated-insert event, calling `data` for its fields only when an event writer is
    /// configured: every transaction the ingress sends reaches here, and builders with
    /// transaction events disabled have no writer.
    fn emit_validated_insert_event(
        event_type: TransactionEventType,
        tx_hash: TxHash,
        data: impl FnOnce() -> Map<String, serde_json::Value>,
    ) {
        let _ = transaction_event!(
            producer: TransactionEventProducer::BaseBuilder,
            event_type: event_type,
            tx_hash: tx_hash,
            id: {
                "builder_host" => BUILDER_HOST.as_str(),
                "tx_hash" => format!("{tx_hash:#x}"),
            },
            data: {
                let mut data = data();
                data.insert("rpc_method".to_string(), json!("base_insertValidatedTransactionsV2"));
                data
            },
        );
    }
}
