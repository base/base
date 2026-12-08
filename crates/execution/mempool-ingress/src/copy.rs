//! One copy of the mempool: its outbox, bounded in bytes, and the task that delivers it.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

use alloy_primitives::TxHash;
use base_execution_txpool::{InsertResponse, MAX_VALIDATED_INSERT_BATCH, WireVerdict};
use jsonrpsee::{
    core::{BoxError, ClientError, client::ClientT, http_helpers::HttpError},
    http_client::{HttpClient, HttpClientBuilder, transport},
};
use serde_json::value::RawValue;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{IngressEvents, IngressMetrics, Limits};

/// Most bytes of encoded transactions one batch carries.
pub const BATCH_BYTES: usize = 8 * 1024 * 1024;

/// Largest request the ingress sends a copy, under the 15 MB a node's server accepts.
pub const MAX_REQUEST_BYTES: u32 = 10 * 1024 * 1024;

// A full batch, the commas between its transactions and the call around them fit in a request,
// with room to spare.
const _: () = assert!(BATCH_BYTES + MAX_VALIDATED_INSERT_BATCH + 4096 < MAX_REQUEST_BYTES as usize);

/// The copy's method: a batch of transactions, and whether the copy missed some since its last
/// batch.
const INSERT: &str = "base_insertValidatedTransactionsV2";

/// A transaction waiting for one copy.
#[derive(Debug)]
pub struct Item {
    /// Its hash.
    pub hash: TxHash,
    /// The transaction as the copies get it, encoded once for all of them. Its length is what
    /// it counts for in an outbox and a batch.
    pub tx: Arc<RawValue>,
    /// Its bytes in the copy's outbox, given back when the item is delivered or dropped.
    _permit: OwnedSemaphorePermit,
    /// Where the copy's verdict goes, when the copy may lead.
    reply: Option<mpsc::Sender<WireVerdict>>,
}

/// The ingress's side of one copy.
#[derive(Debug)]
pub struct Copy {
    /// Its name in metrics and events: its host and port.
    pub label: String,
    /// Its place in the ingress's list.
    pub index: usize,
    /// Whether its verdicts may answer users: a sequencer, not an observer.
    pub may_lead: bool,
    /// Its builder RPC, for the batches.
    pub client: HttpClient,
    /// Its builder RPC for forwarded reads. A client of its own, so reads never take the
    /// connections the batches use.
    pub reads: HttpClient,
    outbox: mpsc::UnboundedSender<Item>,
    bytes: Arc<Semaphore>,
    gap: AtomicBool,
}

impl Copy {
    /// The copy at `url`, number `index` in the ingress's list, and the receiving end of its
    /// outbox, for its [`CopyTask`].
    pub fn new(
        url: &Url,
        index: usize,
        may_lead: bool,
        limits: &Limits,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Item>), ClientError> {
        let client = || {
            HttpClientBuilder::default()
                .request_timeout(limits.request)
                .max_request_size(MAX_REQUEST_BYTES)
                .build(url)
        };
        let label = match (url.host_str(), url.port_or_known_default()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            _ => url.to_string(),
        };
        let (outbox, rx) = mpsc::unbounded_channel();
        let copy = Self {
            label,
            index,
            may_lead,
            client: client()?,
            reads: client()?,
            outbox,
            bytes: Arc::new(Semaphore::new(limits.outbox_bytes)),
            gap: AtomicBool::new(false),
        };
        Ok((Arc::new(copy), rx))
    }

    /// Queues `tx` for this copy, with `reply` for its verdict when it may lead. When its outbox
    /// is full the copy misses `tx`, and its next batch tells it so.
    pub fn send(&self, hash: TxHash, tx: &Arc<RawValue>, reply: &mpsc::Sender<WireVerdict>) {
        let size = u32::try_from(tx.get().len()).unwrap_or(u32::MAX);
        let Ok(permit) = Arc::clone(&self.bytes).try_acquire_many_owned(size) else {
            self.gap.store(true, Ordering::Relaxed);
            IngressMetrics::dropped_total(self.label.clone(), "bytes").increment(1);
            IngressEvents::dropped(hash, &self.label, "bytes");
            return;
        };
        let reply = self.may_lead.then(|| reply.clone());
        // Fails only once the task stopped, after the server did: nothing sends then.
        let _ = self.outbox.send(Item { hash, tx: Arc::clone(tx), _permit: permit, reply });
    }
}

/// Delivers one copy's outbox: in order, a batch at a time, one call in flight.
#[derive(Debug)]
pub struct CopyTask {
    /// The copy.
    pub copy: Arc<Copy>,
    /// Its outbox.
    pub rx: mpsc::UnboundedReceiver<Item>,
    /// One plus the index of the copy the ingress forwards reads to; 0 for none. A copy sets it
    /// when it answers as the leader, and clears it when it no longer does or fails.
    pub leader: Arc<AtomicUsize>,
    /// Timeouts and the outbox bound.
    pub limits: Limits,
    /// Cancelled when the ingress stops.
    pub stop: CancellationToken,
}

impl CopyTask {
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

    /// `first` and what follows it in the outbox, up to the batch bounds, and the item that
    /// would have gone over them.
    fn batch(&mut self, first: Item) -> (Vec<Item>, Option<Item>) {
        let mut bytes = first.tx.get().len();
        let mut batch = vec![first];
        while batch.len() < MAX_VALIDATED_INSERT_BATCH {
            let Ok(item) = self.rx.try_recv() else { break };
            bytes += item.tx.get().len();
            if bytes > BATCH_BYTES {
                return (batch, Some(item));
            }
            batch.push(item);
        }
        (batch, None)
    }

    /// Delivers `batch` (empty for a ping): retries while the copy cannot be reached, and drops
    /// the batch on any other failure, which marks a gap.
    async fn deliver(&self, batch: Vec<Item>) {
        let copy = &self.copy;
        let in_outbox = self.limits.outbox_bytes - copy.bytes.available_permits();
        IngressMetrics::outbox_bytes(copy.label.clone()).set(in_outbox as f64);
        let txs: Vec<&RawValue> = batch.iter().map(|item| &*item.tx).collect();
        let kind = loop {
            let gap = copy.gap.swap(false, Ordering::Relaxed);
            let started = Instant::now();
            let answer = copy.client.request::<InsertResponse, _>(INSERT, (&txs, gap)).await;
            IngressMetrics::batches_total(copy.label.clone()).increment(1);
            IngressMetrics::batch_seconds(copy.label.clone())
                .record(started.elapsed().as_secs_f64());
            let kind = match answer {
                Ok(answer) if answer.verdicts.len() == batch.len() => {
                    self.answered(&batch, answer, gap);
                    return;
                }
                Err(ClientError::Transport(error)) if Self::unreachable(&error) => {
                    // The call never ran: the copy missed nothing new.
                    copy.gap.fetch_or(gap, Ordering::Relaxed);
                    self.failed("transport");
                    if batch.is_empty() {
                        return;
                    }
                    tokio::time::sleep(self.limits.retry).await;
                    continue;
                }
                Err(ClientError::RequestTimeout) => "timeout",
                // A refusal is the same on every try: an error answer, a status other than
                // success, or a request over the client's own limit.
                Ok(_) | Err(_) => "refused",
            };
            copy.gap.fetch_or(gap || !batch.is_empty(), Ordering::Relaxed);
            break kind;
        };
        self.failed(kind);
        IngressMetrics::dropped_total(copy.label.clone(), kind).increment(batch.len() as u64);
        for item in &batch {
            IngressEvents::dropped(item.hash, &copy.label, kind);
        }
    }

    /// Whether a transport `error` is a failure to reach the copy: refused, reset or cut
    /// connections. Anything else the copy would answer the same way again.
    fn unreachable(error: &BoxError) -> bool {
        matches!(error.downcast_ref(), Some(transport::Error::Http(HttpError::Stream(_))))
    }

    /// Acts on the copy's answer to `batch`: the leader's verdicts go to the users waiting.
    fn answered(&self, batch: &[Item], answer: InsertResponse, gap: bool) {
        let copy = &self.copy;
        if gap {
            IngressMetrics::gaps_total(copy.label.clone()).increment(1);
        }
        IngressMetrics::leader(copy.label.clone()).set(if answer.leader { 1.0 } else { 0.0 });
        if !(copy.may_lead && answer.leader) {
            self.forget_lead();
            return;
        }
        self.leader.store(copy.index + 1, Ordering::Relaxed);
        for (item, verdict) in batch.iter().zip(answer.verdicts) {
            if let Some(reply) = &item.reply {
                // Full or closed: another leader answered first, or the user is gone.
                let _ = reply.try_send(verdict);
            }
        }
    }

    /// Counts a call that did not deliver, for `kind`. A copy that fails is not known to lead.
    fn failed(&self, kind: &'static str) {
        IngressMetrics::failed_total(self.copy.label.clone(), kind).increment(1);
        IngressMetrics::leader(self.copy.label.clone()).set(0.0);
        self.forget_lead();
    }

    /// Stops forwarding reads to this copy, if they went to it.
    fn forget_lead(&self) {
        let lead = self.copy.index + 1;
        let _ = self.leader.compare_exchange(lead, 0, Ordering::Relaxed, Ordering::Relaxed);
    }
}
