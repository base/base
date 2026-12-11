//! One replica of the mempool: its outbox, bounded in bytes, and the task that delivers it.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

use alloy_primitives::TxHash;
use base_mempool_rpc::{InsertResponse, MAX_MESSAGE_BYTES, WireVerdict};
use jsonrpsee::{
    core::{ClientError, client::ClientT},
    http_client::{HttpClient, HttpClientBuilder},
};
use serde_json::value::RawValue;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{IngressJournal, IngressMetrics, Limits, MAX_READS};

/// The replica's method: a batch of transactions, and whether the replica missed some since its
/// last batch.
const INSERT: &str = "base_insertValidatedTransactionsV2";

/// The longest a call of [`INSERT`] is around its transactions.
const CALL_BYTES: usize = concat!(
    r#"{"jsonrpc":"2.0","id":18446744073709551615,"#,
    r#""method":"base_insertValidatedTransactionsV2","params":[[],false]}"#,
)
.len();

/// Most transactions in one call of [`INSERT`]. Bytes do not bound how long the replica takes to
/// answer, while the call timeout ([`base_mempool_rpc::REQUEST_TIMEOUT`], 5 s) holds for the
/// whole call. A check with 64 predicates on keys no other transaction reads takes about 0.2 ms,
/// so even at 1 ms a check, which leaves room for reads from a cold state, a full batch checked on
/// one worker takes about 1 s and a healthy replica answers in time.
const MAX_BATCH_TXS: usize = 1_024;

/// A transaction waiting for one replica.
#[derive(Debug)]
pub struct Item {
    /// Its hash.
    pub hash: TxHash,
    /// The transaction as the replicas get it, encoded once for all of them. Its length is what
    /// it counts for in an outbox and a batch.
    pub tx: Arc<RawValue>,
    /// Its bytes in the replica's outbox, given back when the item is delivered or dropped.
    _permit: OwnedSemaphorePermit,
    /// Where the replica's verdict goes, when the replica may lead.
    reply: Option<mpsc::Sender<WireVerdict>>,
}

/// The ingress's side of one replica.
#[derive(Debug)]
pub struct Replica {
    /// Its name in metrics and events: its host and port.
    pub label: String,
    /// Its place in the ingress's list.
    pub index: usize,
    /// Whether its verdicts may answer users: a sequencer, not a shadow builder.
    pub may_lead: bool,
    /// Its builder RPC, for the batches.
    pub client: HttpClient,
    /// Its builder RPC for forwarded reads, at most [`MAX_READS`] at once. A client of its own,
    /// so reads never take the connections the batches use.
    pub reads: HttpClient,
    outbox: mpsc::UnboundedSender<Item>,
    bytes: Arc<Semaphore>,
    gap: AtomicBool,
}

impl Replica {
    /// The replica at `url`, number `index` in the ingress's list, and the receiving end of its
    /// outbox, for its [`ReplicaTask`].
    pub fn new(
        url: &Url,
        index: usize,
        may_lead: bool,
        limits: &Limits,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Item>), ClientError> {
        let label = match (url.host_str(), url.port_or_known_default()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            _ => url.to_string(),
        };
        let (outbox, rx) = mpsc::unbounded_channel();
        let replica = Self {
            label,
            index,
            may_lead,
            client: HttpClientBuilder::default().request_timeout(limits.request).build(url)?,
            reads: HttpClientBuilder::default()
                .request_timeout(limits.request)
                .max_concurrent_requests(MAX_READS)
                .build(url)?,
            outbox,
            bytes: Arc::new(Semaphore::new(limits.outbox_bytes)),
            gap: AtomicBool::new(false),
        };
        Ok((Arc::new(replica), rx))
    }

    /// Queues `tx` for this replica, with `reply` for its verdict when it may lead. When its outbox
    /// is full the replica misses `tx`, and its next batch tells it so.
    pub fn send(&self, hash: TxHash, tx: &Arc<RawValue>, reply: &mpsc::Sender<WireVerdict>) {
        let size = u32::try_from(tx.get().len()).unwrap_or(u32::MAX);
        let Ok(permit) = Arc::clone(&self.bytes).try_acquire_many_owned(size) else {
            self.gap.store(true, Ordering::Relaxed);
            IngressMetrics::dropped_total(self.label.clone(), "bytes").increment(1);
            IngressJournal::dropped(hash, &self.label, "bytes");
            return;
        };
        let reply = self.may_lead.then(|| reply.clone());
        // Fails only once the task stopped, after the server did: nothing sends then.
        let _ = self.outbox.send(Item { hash, tx: Arc::clone(tx), _permit: permit, reply });
    }
}

/// Delivers one replica's outbox: in order, a batch at a time, one call in flight.
#[derive(Debug)]
pub struct ReplicaTask {
    /// The replica.
    pub replica: Arc<Replica>,
    /// Its outbox.
    pub rx: mpsc::UnboundedReceiver<Item>,
    /// One plus the index of the replica the ingress forwards reads to; 0 for none. A replica sets
    /// it when it answers as the leader, and clears it when its call fails.
    pub leader: Arc<AtomicUsize>,
    /// Timeouts and the outbox bound.
    pub limits: Limits,
    /// Cancelled when the ingress stops.
    pub stop: CancellationToken,
}

impl ReplicaTask {
    /// Runs until `stop` is cancelled and the outbox is delivered.
    pub async fn run(mut self) {
        let mut stopping = false;
        // The item that did not fit in the last batch.
        let mut carry = None;
        loop {
            let first = match carry.take() {
                Some(item) => item,
                None => tokio::select! {
                    biased;
                    () = self.stop.cancelled(), if !stopping => {
                        // Closing lets `recv` hand out what is left, then end.
                        self.rx.close();
                        stopping = true;
                        continue;
                    }
                    item = self.rx.recv() => match item {
                        Some(item) => item,
                        None => return,
                    },
                    () = tokio::time::sleep(self.limits.ping) => {
                        self.deliver(Vec::new()).await;
                        continue;
                    }
                },
            };
            let batch;
            (batch, carry) = self.batch(first);
            self.deliver(batch).await;
        }
    }

    /// `first` and what follows it in the outbox, up to [`MAX_BATCH_TXS`] and as long as the call
    /// fits in [`MAX_MESSAGE_BYTES`], and the item that would have gone over.
    fn batch(&mut self, first: Item) -> (Vec<Item>, Option<Item>) {
        let mut bytes = CALL_BYTES + first.tx.get().len();
        let mut batch = vec![first];
        while batch.len() < MAX_BATCH_TXS
            && let Ok(item) = self.rx.try_recv()
        {
            // The comma before it, and the transaction.
            bytes += 1 + item.tx.get().len();
            if bytes > MAX_MESSAGE_BYTES {
                return (batch, Some(item));
            }
            batch.push(item);
        }
        (batch, None)
    }

    /// Delivers `batch` (empty for a ping). Any failure drops it and, unless it was a ping, marks a
    /// gap: the replica reloads the other replicas' pools, so a replica down for a while costs no
    /// request a wait.
    async fn deliver(&self, batch: Vec<Item>) {
        let replica = &self.replica;
        let in_outbox = self.limits.outbox_bytes - replica.bytes.available_permits();
        IngressMetrics::outbox_bytes(replica.label.clone()).set(in_outbox as f64);
        let txs: Vec<&RawValue> = batch.iter().map(|item| &*item.tx).collect();
        let gap = replica.gap.swap(false, Ordering::Relaxed);
        let started = Instant::now();
        let answer = replica.client.request::<InsertResponse, _>(INSERT, (&txs, gap)).await;
        IngressMetrics::batch_seconds(replica.label.clone())
            .record(started.elapsed().as_secs_f64());
        let kind = match answer {
            Ok(answer) if answer.verdicts.len() == batch.len() => {
                self.answered(&batch, answer, gap);
                return;
            }
            Err(ClientError::Transport(_)) => "transport",
            Err(ClientError::RequestTimeout) => "timeout",
            // An error answer, or a request over the client's own limit.
            Ok(_) | Err(_) => "refused",
        };
        replica.gap.fetch_or(gap || !batch.is_empty(), Ordering::Relaxed);
        self.failed(kind);
        IngressMetrics::dropped_total(replica.label.clone(), kind).increment(batch.len() as u64);
        for item in &batch {
            IngressJournal::dropped(item.hash, &replica.label, kind);
        }
    }

    /// Acts on the replica's answer to `batch`: the leader's verdicts go to the users waiting.
    fn answered(&self, batch: &[Item], answer: InsertResponse, gap: bool) {
        let replica = &self.replica;
        if gap {
            IngressMetrics::gaps_total(replica.label.clone()).increment(1);
        }
        IngressMetrics::leader(replica.label.clone()).set(if answer.leader { 1.0 } else { 0.0 });
        // A replica that no longer leads keeps the reads until another answers as the leader: its
        // pool still holds what it answered Held, and the reads would otherwise fail meanwhile.
        if !(replica.may_lead && answer.leader) {
            return;
        }
        self.leader.store(replica.index + 1, Ordering::Relaxed);
        for (item, verdict) in batch.iter().zip(answer.verdicts) {
            if let Some(reply) = &item.reply {
                // Full or closed: another leader answered first, or the user is gone.
                let _ = reply.try_send(verdict);
            }
        }
    }

    /// Counts a call that did not deliver, for `kind`. A replica that fails is not known to lead,
    /// so reads stop going to it.
    fn failed(&self, kind: &'static str) {
        IngressMetrics::failed_total(self.replica.label.clone(), kind).increment(1);
        IngressMetrics::leader(self.replica.label.clone()).set(0.0);
        let lead = self.replica.index + 1;
        let _ = self.leader.compare_exchange(lead, 0, Ordering::Relaxed, Ordering::Relaxed);
    }
}
