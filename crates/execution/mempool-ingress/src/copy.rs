//! One copy of the mempool: its outbox, bounded in bytes, and the task that delivers it.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

use alloy_primitives::TxHash;
use base_execution_txpool::{
    InsertResponse, MAX_VALIDATED_INSERT_BATCH, TransactionValidity, ValidatedTransaction,
    WireVerdict,
};
use jsonrpsee::{
    core::{ClientError, client::ClientT},
    http_client::{HttpClient, HttpClientBuilder},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{IngressEvents, IngressMetrics, Limits};

/// What one transaction is counted for, on top of its encoding: its sender, the JSON around it
/// and what holding it costs.
pub const ITEM_OVERHEAD: usize = 512;

/// What one validity predicate is counted for, encoded.
pub const PREDICATE_BYTES: usize = 256;

/// Most bytes one batch carries, as counted by [`Item::size`]: under the 10 mebibytes a JSON-RPC
/// client sends by default and the 15 MB a node's server accepts.
pub const BATCH_BYTES: usize = 8 * 1024 * 1024;

/// The copy's method: a batch of transactions, and whether the copy missed some since its last
/// batch.
const INSERT: &str = "base_insertValidatedTransactionsV2";

/// A transaction as the copies get it.
pub type Wire = ValidatedTransaction<TransactionValidity>;

/// A transaction waiting for one copy.
#[derive(Debug)]
pub struct Item {
    /// Its hash.
    pub hash: TxHash,
    /// The transaction, shared by every copy.
    pub tx: Arc<Wire>,
    /// Its bytes in the copy's outbox, given back when the item is delivered or dropped.
    _permit: OwnedSemaphorePermit,
    /// Where the copy's verdict goes, when the copy may lead.
    reply: Option<mpsc::Sender<WireVerdict>>,
}

impl Item {
    /// What `tx` is counted for, in bytes: about its JSON encoding, as the outbox and a batch
    /// hold it.
    pub fn size(tx: &Wire) -> usize {
        2 * tx.raw.len() + PREDICATE_BYTES * tx.extensions.validity.len() + ITEM_OVERHEAD
    }
}

/// The ingress's side of one copy.
#[derive(Debug)]
pub struct Copy {
    /// Its name in metrics and events: its host and port.
    pub label: String,
    /// Whether its verdicts may answer users: a sequencer, not an observer.
    pub may_lead: bool,
    /// Its builder RPC.
    pub client: HttpClient,
    outbox: mpsc::UnboundedSender<Item>,
    bytes: Arc<Semaphore>,
    gap: Arc<AtomicBool>,
}

impl Copy {
    /// The copy at `url`, number `index` in the ingress's list, and the task that delivers its
    /// outbox. A copy that may lead and answers as the leader sets `leader` to `index + 1`.
    pub fn new(
        url: &Url,
        index: usize,
        may_lead: bool,
        leader: Arc<AtomicUsize>,
        limits: Limits,
        stop: CancellationToken,
    ) -> Result<(Self, CopyTask), ClientError> {
        let client = HttpClientBuilder::default().request_timeout(limits.request).build(url)?;
        let label = match (url.host_str(), url.port_or_known_default()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            _ => url.to_string(),
        };
        let (outbox, rx) = mpsc::unbounded_channel();
        let bytes = Arc::new(Semaphore::new(limits.outbox_bytes));
        let gap = Arc::new(AtomicBool::new(false));
        let task = CopyTask {
            label: label.clone(),
            index,
            may_lead,
            client: client.clone(),
            rx,
            carry: None,
            bytes: Arc::clone(&bytes),
            gap: Arc::clone(&gap),
            leader,
            limits,
            stop,
        };
        Ok((Self { label, may_lead, client, outbox, bytes, gap }, task))
    }

    /// Queues `tx` for this copy, with `reply` for its verdict when it may lead. When its outbox
    /// is full the copy misses `tx`, and its next batch tells it so.
    pub fn send(&self, hash: TxHash, tx: &Arc<Wire>, reply: &mpsc::Sender<WireVerdict>) {
        let size = u32::try_from(Item::size(tx)).unwrap_or(u32::MAX);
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
    label: String,
    index: usize,
    may_lead: bool,
    client: HttpClient,
    rx: mpsc::UnboundedReceiver<Item>,
    /// The item that did not fit in the last batch.
    carry: Option<Item>,
    bytes: Arc<Semaphore>,
    gap: Arc<AtomicBool>,
    leader: Arc<AtomicUsize>,
    limits: Limits,
    stop: CancellationToken,
}

impl CopyTask {
    /// Runs until `stop` is cancelled and the outbox is delivered.
    pub async fn run(mut self) {
        let mut stopping = false;
        loop {
            let first = match self.carry.take() {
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
            let batch = self.batch(first);
            self.deliver(batch).await;
        }
    }

    /// `first` and what follows it in the outbox, up to the batch bounds.
    fn batch(&mut self, first: Item) -> Vec<Item> {
        let mut bytes = Item::size(&first.tx);
        let mut batch = vec![first];
        while batch.len() < MAX_VALIDATED_INSERT_BATCH {
            let Ok(item) = self.rx.try_recv() else { break };
            bytes += Item::size(&item.tx);
            if bytes > BATCH_BYTES {
                self.carry = Some(item);
                break;
            }
            batch.push(item);
        }
        batch
    }

    /// Delivers `batch` (empty for a ping): retries while the connection fails, drops it when
    /// the call times out or the copy refuses it, and then marks a gap.
    async fn deliver(&self, batch: Vec<Item>) {
        let in_outbox = self.limits.outbox_bytes - self.bytes.available_permits();
        IngressMetrics::outbox_bytes(self.label.clone()).set(in_outbox as f64);
        let txs: Vec<&Wire> = batch.iter().map(|item| item.tx.as_ref()).collect();
        let kind = loop {
            let gap = self.gap.swap(false, Ordering::Relaxed);
            let started = Instant::now();
            let answer = self.client.request::<InsertResponse, _>(INSERT, (&txs, gap)).await;
            IngressMetrics::batches_total(self.label.clone()).increment(1);
            IngressMetrics::batch_seconds(self.label.clone())
                .record(started.elapsed().as_secs_f64());
            let kind = match answer {
                Ok(answer) if answer.verdicts.len() == batch.len() => {
                    self.answered(&batch, answer, gap);
                    return;
                }
                Err(ClientError::Transport(_)) => {
                    // The call never ran: the copy missed nothing new.
                    if gap {
                        self.gap.store(true, Ordering::Relaxed);
                    }
                    IngressMetrics::failed_total(self.label.clone(), "transport").increment(1);
                    if batch.is_empty() {
                        return;
                    }
                    for item in &batch {
                        IngressEvents::retried(item.hash, &self.label);
                    }
                    tokio::time::sleep(self.limits.retry).await;
                    continue;
                }
                Err(ClientError::RequestTimeout) => "timeout",
                Ok(_) | Err(_) => "refused",
            };
            if gap || !batch.is_empty() {
                self.gap.store(true, Ordering::Relaxed);
            }
            break kind;
        };
        IngressMetrics::failed_total(self.label.clone(), kind).increment(1);
        IngressMetrics::dropped_total(self.label.clone(), kind).increment(batch.len() as u64);
        for item in &batch {
            IngressEvents::dropped(item.hash, &self.label, kind);
        }
    }

    /// Acts on the copy's answer to `batch`: the leader's verdicts go to the users waiting.
    fn answered(&self, batch: &[Item], answer: InsertResponse, gap: bool) {
        if gap {
            IngressMetrics::gaps_total(self.label.clone()).increment(1);
        }
        IngressMetrics::leader(self.label.clone()).set(if answer.leader { 1.0 } else { 0.0 });
        if !(self.may_lead && answer.leader) {
            return;
        }
        self.leader.store(self.index + 1, Ordering::Relaxed);
        for (item, verdict) in batch.iter().zip(answer.verdicts) {
            if let Some(reply) = &item.reply {
                // Full or closed: another leader answered first, or the user is gone.
                let _ = reply.try_send(verdict);
            }
        }
    }
}
