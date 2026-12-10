//! The open-loop HTTP generator the load tests share: it sends signed raw transactions at a fixed
//! rate, whatever the answers, and records each answer. Not part of `common`, which every mempool
//! test includes, as only the load tests send over HTTP.

use core::time::Duration;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use alloy_json_rpc::RpcError;
use alloy_primitives::{Bytes, TxHash, keccak256};
use alloy_rpc_client::RpcClient;
use alloy_transport::TransportErrorKind;
use base_builder_core::test_utils::validity_expiry;
use base_mempool_rpc::{ValidityOperator, ValidityPredicate};
use base_txpool_rpc::SendRawTransactionValidityOptions;
use dashmap::DashMap;
use tokio::{runtime::Runtime, sync::Semaphore};

/// Longest the generator waits for an answer.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// When each transaction in flight or pooled was sent, and in which step.
pub(crate) type Sent = DashMap<TxHash, (usize, Instant)>;

/// A signed transaction to send, of a kind `K` the test names.
#[derive(Debug, Clone)]
pub(crate) struct Tx<K> {
    pub(crate) raw: Bytes,
    /// Sent through `base_sendRawTransactionValidity` when set.
    pub(crate) validity: Option<Vec<ValidityPredicate>>,
    pub(crate) kind: K,
}

impl<K> Tx<K> {
    /// Moves its block-number upper bound as far after `head` as the check allows, less one
    /// block for a copy whose pool has not followed `head` yet: what a user sending it now does.
    fn renew_expiry(&mut self, head: u64) {
        for predicate in self.validity.iter_mut().flatten() {
            if is_expiry(predicate) {
                *predicate = validity_expiry(head.saturating_sub(1));
            }
        }
    }

    /// The last block number its predicates allow, when they bound it.
    fn expiry(&self) -> Option<u64> {
        self.validity.iter().flatten().find_map(|predicate| match predicate {
            ValidityPredicate::BlockNumber { op: ValidityOperator::LessThanOrEqual, value } => {
                Some(value.saturating_to())
            }
            _ => None,
        })
    }
}

/// Whether `predicate` is a block-number upper bound, as [`validity_expiry`] makes.
const fn is_expiry(predicate: &ValidityPredicate) -> bool {
    matches!(
        predicate,
        ValidityPredicate::BlockNumber { op: ValidityOperator::LessThanOrEqual, .. }
    )
}

/// An answer to one transaction.
#[derive(Debug)]
pub(crate) struct Outcome<K> {
    pub(crate) hash: TxHash,
    pub(crate) kind: K,
    /// From when it was due to be sent to when its request went out: the generator's lag,
    /// waiting for a connection included.
    pub(crate) lag: Duration,
    /// From when it was due to be sent to its answer.
    pub(crate) latency: Duration,
    /// Why it was refused, or `None` if it was held.
    pub(crate) refusal: Option<String>,
    /// The last block number its predicates allow, as sent, when they bound it.
    #[allow(dead_code, reason = "the benchmark reads it, the load test does not")]
    pub(crate) expiry: Option<u64>,
}

impl<K> Outcome<K> {
    /// Whether no verdict came: a timeout or a transport error.
    pub(crate) fn lost(&self) -> bool {
        self.refusal.as_deref().is_some_and(|why| why == "timeout" || why.starts_with("transport"))
    }
}

/// Sends `txs` at `rate`, each when it is due whatever the answers to the earlier ones, with at
/// most `connections` in flight: their answers, and how long the sending took. Each transaction
/// is in `sent` from its send until it is refused or a block includes it. With `head`, the chain's
/// head number, each transaction's expiry is renewed from it as it is sent.
pub(crate) async fn send_all<K: Copy + Send + Sync + 'static>(
    client: RpcClient,
    txs: Vec<Tx<K>>,
    rate: u64,
    connections: usize,
    sent: Arc<Sent>,
    step: usize,
    head: Option<Arc<AtomicU64>>,
) -> (Vec<Outcome<K>>, Duration) {
    let start = Instant::now();
    let slots = Arc::new(Semaphore::new(connections));
    let mut answers = Vec::with_capacity(txs.len());
    for (index, mut tx) in txs.into_iter().enumerate() {
        let due = start + Duration::from_secs_f64(index as f64 / rate as f64);
        tokio::time::sleep_until(due.into()).await;
        let slot = Arc::clone(&slots).acquire_owned().await.expect("never closed");
        if let Some(head) = &head {
            tx.renew_expiry(head.load(Ordering::Relaxed));
        }
        let (client, sent) = (client.clone(), Arc::clone(&sent));
        answers.push(tokio::spawn(async move {
            let hash = keccak256(&tx.raw);
            let lag = due.elapsed();
            sent.insert(hash, (step, due));
            let refusal = submit(&client, &tx).await.err();
            drop(slot);
            if refusal.is_some() {
                sent.remove(&hash);
            }
            let expiry = tx.expiry();
            Outcome { hash, kind: tx.kind, lag, latency: due.elapsed(), refusal, expiry }
        }));
    }
    let sending = start.elapsed();
    let mut outcomes = Vec::with_capacity(answers.len());
    for answer in answers {
        outcomes.push(answer.await.expect("the request task ends"));
    }
    (outcomes, sending)
}

/// Sends `tx` through the method a user would, and answers why it was refused, if it was.
pub(crate) async fn submit<K>(client: &RpcClient, tx: &Tx<K>) -> Result<(), String> {
    let call = async {
        match &tx.validity {
            None => client.request::<_, TxHash>("eth_sendRawTransaction", (&tx.raw,)).await,
            Some(validity) => {
                let options = SendRawTransactionValidityOptions {
                    validity: validity.clone(),
                    validity_signature: None,
                };
                client.request("base_sendRawTransactionValidity", (&tx.raw, options)).await
            }
        }
    };
    match tokio::time::timeout(REQUEST_TIMEOUT, call).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(reason(&error)),
        Err(_) => Err("timeout".into()),
    }
}

/// A refusal's code and message, numbers masked, so refusals group by reason.
pub(crate) fn reason(error: &RpcError<TransportErrorKind>) -> String {
    let (code, message) = match error {
        RpcError::ErrorResp(payload) => (payload.code.to_string(), payload.message.to_string()),
        other => ("transport:".into(), other.to_string()),
    };
    let message: String = message
        .chars()
        .take(120)
        .map(|char| match char {
            '0'..='9' => '#',
            ',' => ';',
            char => char,
        })
        .collect();
    format!("{code} {message}")
}

/// The generator's runtime, shut down without blocking when dropped, as the test's own runtime
/// does not allow blocking.
#[derive(Debug)]
pub(crate) struct Generator(pub(crate) Option<Runtime>);

impl Generator {
    /// A runtime of `threads` worker threads.
    pub(crate) fn start(threads: usize) -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .thread_name("load-generator")
            .enable_all()
            .build()?;
        Ok(Self(Some(runtime)))
    }

    pub(crate) const fn runtime(&self) -> &Runtime {
        self.0.as_ref().expect("running")
    }
}

impl Drop for Generator {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// `duration` in milliseconds.
pub(crate) fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}
