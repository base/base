//! The ingress against fake copies.
//!
//! A fake copy is a JSON-RPC server that answers `base_insertValidatedTransactionsV2` from a
//! script the test changes while calls are in flight: whether it leads, a verdict per hash
//! (held by default), whether it refuses calls, holds them or never answers them, and a delay.
//! It logs each call it answers, and answers the forwarded reads with its name.
//! A hand-rolled fake, because the ingress reaches copies over HTTP only.

use core::time::Duration;
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use alloy_primitives::{Address, Bytes, Signature, TxHash, U128, U256, keccak256};
use alloy_signer::SignerSync;
use base_mempool_actor::test_utils::{
    CHAIN_ID, GWEI, signer, transfer, transfer_with_gas, transfer_with_input,
};
use base_mempool_check::{CheckConfig, ValiditySignatureMode};
use base_mempool_ingress::{
    FORWARDED_READS, Ingress, IngressConfig, IngressHandle, Limits, MAX_REQUEST_BYTES, Refusal,
};
use base_mempool_rpc::{
    InsertResponse, SendRawTransactionValidityOptions, ValidatedTransaction, ValidityAuthorization,
    ValidityOperator, ValidityPredicate, WireVerdict,
};
use jsonrpsee::{
    RpcModule,
    core::{
        ClientError,
        client::{BatchResponse, ClientT},
        params::BatchRequestBuilder,
    },
    http_client::{HttpClient, HttpClientBuilder},
    rpc_params,
    server::{ServerBuilder, ServerHandle},
    types::ErrorObjectOwned,
};
use metrics_util::{
    CompositeKey, MetricKind,
    debugging::{DebugValue, DebuggingRecorder, Snapshotter},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::Instant,
};
use url::Url;

/// Limits short enough for tests: a call takes at most 400 ms.
const LIMITS: Limits = Limits {
    request: Duration::from_millis(400),
    ping: Duration::from_millis(50),
    outbox_bytes: 64 * 1024 * 1024,
};

/// What a fake copy does, changed by the test while calls are in flight.
#[derive(Debug, Default)]
struct Script {
    name: String,
    leader: AtomicBool,
    /// Refuse every call with `-32002`.
    fail: AtomicBool,
    /// Never answer.
    hang: AtomicBool,
    /// Hold each call until cleared.
    hold: AtomicBool,
    /// Milliseconds to wait before answering.
    delay_ms: AtomicU64,
    verdicts: Mutex<HashMap<TxHash, WireVerdict>>,
    /// Each call answered: its transactions and its gap bit.
    calls: Mutex<Vec<(Vec<TxHash>, bool)>>,
}

impl Script {
    fn set_leader(&self, leader: bool) {
        self.leader.store(leader, Ordering::Relaxed);
    }

    fn calls(&self) -> Vec<(Vec<TxHash>, bool)> {
        self.calls.lock().unwrap().clone()
    }

    /// Every transaction it received, in order.
    fn received(&self) -> Vec<TxHash> {
        self.calls().into_iter().flat_map(|(txs, _)| txs).collect()
    }

    /// The calls that carried transactions.
    fn batches(&self) -> Vec<(Vec<TxHash>, bool)> {
        self.calls().into_iter().filter(|(txs, _)| !txs.is_empty()).collect()
    }

    async fn insert(
        &self,
        txs: Vec<ValidatedTransaction>,
        gap: bool,
    ) -> Result<InsertResponse, ErrorObjectOwned> {
        let delay = self.delay_ms.load(Ordering::Relaxed);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if self.hang.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        while self.hold.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if self.fail.load(Ordering::Relaxed) {
            return Err(ErrorObjectOwned::owned(-32002, "busy", None::<()>));
        }
        let hashes: Vec<TxHash> = txs.iter().map(|tx| keccak256(&tx.raw)).collect();
        let verdicts = {
            let script = self.verdicts.lock().unwrap();
            hashes
                .iter()
                .map(|hash| script.get(hash).cloned().unwrap_or(WireVerdict::Held))
                .collect()
        };
        self.calls.lock().unwrap().push((hashes, gap));
        Ok(InsertResponse { leader: self.leader.load(Ordering::Relaxed), verdicts })
    }
}

/// A fake copy, serving until dropped.
#[derive(Debug)]
struct Fake {
    script: Arc<Script>,
    addr: SocketAddr,
    _server: ServerHandle,
}

impl Fake {
    async fn start(name: &str, leader: bool) -> Self {
        Self::start_on(name, leader, "127.0.0.1:0".parse().unwrap()).await
    }

    async fn start_on(name: &str, leader: bool, addr: SocketAddr) -> Self {
        let script = Arc::new(Script { name: name.to_owned(), ..Script::default() });
        script.set_leader(leader);
        let mut module = RpcModule::from_arc(Arc::clone(&script));
        module
            .register_async_method(
                "base_insertValidatedTransactionsV2",
                |params, script, _| async move {
                    let (txs, gap): (Vec<ValidatedTransaction>, bool) = params.parse()?;
                    script.insert(txs, gap).await
                },
            )
            .unwrap();
        for read in FORWARDED_READS {
            module
                .register_async_method(read, |params, script, _| async move {
                    Value::from(format!("{} {}", script.name, params.as_str().unwrap_or_default()))
                })
                .unwrap();
        }
        let server = ServerBuilder::default().build(addr).await.unwrap();
        let addr = server.local_addr().unwrap();
        Self { script, addr, _server: server.start(module) }
    }

    fn url(&self) -> Url {
        format!("http://{}", self.addr).parse().unwrap()
    }
}

/// An ingress on a free port with `sequencers` and `observers`.
async fn ingress(sequencers: &[&Fake], observers: &[&Fake], limits: Limits) -> IngressHandle {
    let sequencers = sequencers.iter().map(|fake| fake.url()).collect();
    let observers = observers.iter().map(|fake| fake.url()).collect();
    ingress_with(CHAIN_ID, sequencers, observers, limits, ValiditySignatureMode::VerifyIfPresent)
        .await
}

async fn ingress_with(
    chain_id: u64,
    sequencers: Vec<Url>,
    observers: Vec<Url>,
    limits: Limits,
    signature_mode: ValiditySignatureMode,
) -> IngressHandle {
    let config = IngressConfig {
        chain_id,
        listen: "127.0.0.1:0".parse().unwrap(),
        sequencers,
        observers,
        signature_mode,
        limits,
    };
    Ingress::start(config).await.unwrap()
}

fn connect(ingress: &IngressHandle) -> HttpClient {
    HttpClientBuilder::default().build(format!("http://{}", ingress.local_addr())).unwrap()
}

/// The transfer number `nonce` of signer 0.
fn tx(nonce: u64) -> Bytes {
    transfer(&signer(0), nonce, 2 * GWEI, GWEI).raw
}

/// What `raw` from signer 0 counts for in an outbox: its length as the copies get it.
fn encoded_len(raw: Bytes) -> usize {
    let wire =
        ValidatedTransaction { sender: signer(0).address(), raw, validity: Default::default() };
    serde_json::to_string(&wire).unwrap().len()
}

/// The `reason` of a refusal's data.
fn reason(error: &ErrorObjectOwned) -> String {
    let data: Value = serde_json::from_str(error.data().expect("data").get()).unwrap();
    data["reason"].as_str().unwrap().to_owned()
}

async fn send(client: &HttpClient, raw: &Bytes) -> Result<TxHash, ErrorObjectOwned> {
    client.request("eth_sendRawTransaction", rpc_params![raw]).await.map_err(call_error)
}

fn call_error(error: ClientError) -> ErrorObjectOwned {
    match error {
        ClientError::Call(error) => error,
        error => panic!("a JSON-RPC error, not {error}"),
    }
}

/// The `status` of a refusal's data.
fn status(error: &ErrorObjectOwned) -> String {
    let data: Value = serde_json::from_str(error.data().expect("data").get()).unwrap();
    data["status"].as_str().unwrap().to_owned()
}

/// Polls `done` every 10 ms for up to 5 s.
async fn until(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..500 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// The process's counters, recorded from the first call on, each the sum of every snapshot
/// taken: a snapshot resets every counter it reads, and the tests run in parallel, so each
/// test reads the counters of its own copies from these sums.
fn metrics() -> &'static Mutex<(Snapshotter, HashMap<CompositeKey, u64>)> {
    static COUNTERS: OnceLock<Mutex<(Snapshotter, HashMap<CompositeKey, u64>)>> = OnceLock::new();
    COUNTERS.get_or_init(|| {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        recorder.install().unwrap();
        Mutex::new((snapshotter, HashMap::new()))
    })
}

/// The counter `name` with `labels`, or 0.
fn counter(name: &str, labels: &[(&str, &str)]) -> u64 {
    let mut counters = metrics().lock().unwrap();
    for (key, _, _, value) in counters.0.snapshot().into_vec() {
        if let DebugValue::Counter(value) = value {
            *counters.1.entry(key).or_default() += value;
        }
    }
    counters
        .1
        .iter()
        .find_map(|(key, value)| {
            let key_labels: Vec<_> = key.key().labels().map(|l| (l.key(), l.value())).collect();
            let matches = key.kind() == MetricKind::Counter
                && key.key().name() == name
                && labels.iter().all(|label| key_labels.contains(label));
            matches.then_some(*value)
        })
        .unwrap_or(0)
}

#[tokio::test]
async fn the_leaders_verdict_answers_the_user() {
    let leader = Fake::start("a", true).await;
    let ingress = ingress(&[&leader], &[], LIMITS).await;
    let client = connect(&ingress);
    let (held, refused, later) = (tx(0), tx(1), tx(2));
    leader.script.verdicts.lock().unwrap().extend([
        (keccak256(&refused), WireVerdict::Final { reason: "nonce too low".into() }),
        (
            keccak256(&later),
            WireVerdict::NotNow {
                reason: "insufficient funds".into(),
                min_priority_fee_per_gas: None,
            },
        ),
    ]);

    assert_eq!(send(&client, &held).await, Ok(keccak256(&held)));
    let error = send(&client, &refused).await.unwrap_err();
    assert_eq!((error.code(), status(&error).as_str()), (-32003, "final"));
    assert!(error.message().contains("nonce too low"));
    let error = send(&client, &later).await.unwrap_err();
    assert_eq!((error.code(), status(&error).as_str()), (-32005, "notNow"));
    assert!(error.message().contains("insufficient funds"));
}

/// A refusal for a full pool tells the user the least priority fee that would have made room,
/// as a hex quantity in `error.data`.
#[tokio::test]
async fn a_full_pool_names_the_priority_fee_that_makes_room() {
    let leader = Fake::start("a", true).await;
    let ingress = ingress(&[&leader], &[], LIMITS).await;
    let raw = tx(0);
    let reason = "the pool is full of transactions that rank at or above it";
    leader.script.verdicts.lock().unwrap().insert(
        keccak256(&raw),
        WireVerdict::NotNow {
            reason: reason.into(),
            min_priority_fee_per_gas: Some(U128::from(1_000_000_001_u64)),
        },
    );

    let error = send(&connect(&ingress), &raw).await.unwrap_err();
    assert_eq!(error.code(), -32005);
    assert_eq!(
        error.message(),
        format!("{reason}; retry later with a priority fee per gas of at least 1000000001 wei")
    );
    let data: Value = serde_json::from_str(error.data().expect("data").get()).unwrap();
    assert_eq!(
        data,
        json!({ "status": "notNow", "reason": reason, "minPriorityFeePerGas": "0x3b9aca01" })
    );
}

#[tokio::test]
async fn without_a_leader_the_user_hears_unknown_at_once() {
    let follower = Fake::start("a", false).await;
    let ingress = ingress(&[&follower], &[], LIMITS).await;
    let started = Instant::now();
    let error = send(&connect(&ingress), &tx(0)).await.unwrap_err();
    assert_eq!((error.code(), status(&error).as_str()), (-32002, "unknown"));
    assert_eq!(reason(&error), "no_leader");
    assert!(started.elapsed() < LIMITS.request, "the follower's answer says it does not lead");
    assert!(until(|| follower.script.received().len() == 1).await, "the follower holds it");
}

#[tokio::test]
async fn every_leader_over_its_bytes_is_no_leader_at_once() {
    let leader = Fake::start("a", true).await;
    leader.script.hang.store(true, Ordering::Relaxed);
    let size = encoded_len(tx(0));
    let limits = Limits { outbox_bytes: size, ..LIMITS };
    let ingress = ingress(&[&leader], &[], limits).await;
    let client = connect(&ingress);

    let first = tokio::spawn({
        let client = client.clone();
        async move { send(&client, &tx(0)).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = Instant::now();
    let error = send(&client, &tx(1)).await.unwrap_err();
    assert_eq!(reason(&error), "no_leader");
    assert!(started.elapsed() < limits.request);
    drop(first);
}

#[tokio::test]
async fn the_first_leader_answers_and_an_observer_never_does() {
    let sequencer = Fake::start("a", true).await;
    let observer = Fake::start("o", true).await;
    let raw = tx(0);
    observer
        .script
        .verdicts
        .lock()
        .unwrap()
        .insert(keccak256(&raw), WireVerdict::Final { reason: "observer".into() });
    let ingress = ingress(&[&sequencer], &[&observer], LIMITS).await;
    let client = connect(&ingress);
    assert_eq!(send(&client, &raw).await, Ok(keccak256(&raw)));
    tokio::time::sleep(LIMITS.ping * 2).await;
    let read: String = client.request("eth_getTransactionCount", rpc_params![]).await.unwrap();
    assert!(read.starts_with("a "), "reads never go to an observer: {read}");

    sequencer.script.set_leader(false);
    let error = send(&client, &tx(1)).await.unwrap_err();
    assert_eq!(reason(&error), "no_leader", "an observer's leader bit is ignored");
    let error = call_error(
        client.request::<String, _>("eth_getTransactionCount", rpc_params![]).await.unwrap_err(),
    );
    assert_eq!(error.code(), Refusal::UNKNOWN, "nor do reads");
}

#[tokio::test]
async fn of_two_copies_claiming_to_lead_the_first_to_answer_does() {
    let slow = Fake::start("slow", true).await;
    let fast = Fake::start("fast", true).await;
    slow.script.delay_ms.store(150, Ordering::Relaxed);
    let raw = tx(0);
    slow.script
        .verdicts
        .lock()
        .unwrap()
        .insert(keccak256(&raw), WireVerdict::Final { reason: "slow".into() });
    let ingress = ingress(&[&slow, &fast], &[], LIMITS).await;
    let started = Instant::now();
    assert_eq!(send(&connect(&ingress), &raw).await, Ok(keccak256(&raw)));
    assert!(started.elapsed() < Duration::from_millis(150), "it did not wait for the slow one");
}

#[tokio::test]
async fn what_needs_no_state_to_refuse_reaches_no_copy() {
    let leader = Fake::start("a", true).await;
    let ingress = ingress(&[&leader], &[], LIMITS).await;
    let client = connect(&ingress);
    let oversize = transfer_with_gas(&signer(0), 0, 2 * GWEI, GWEI, 21_000).raw;
    let oversize = Bytes::from([oversize.to_vec(), vec![0; 128 * 1024]].concat());
    for raw in [Bytes::from_static(b"garbage"), oversize] {
        let error = send(&client, &raw).await.unwrap_err();
        assert_eq!((error.code(), status(&error).as_str()), (-32003, "final"), "{error:?}");
    }

    let predicate =
        ValidityPredicate::BlockNumber { op: ValidityOperator::GreaterThan, value: U256::ZERO };
    let none = SendRawTransactionValidityOptions { validity: vec![], validity_signature: None };
    let error = client
        .request::<TxHash, _>("base_sendRawTransactionValidity", rpc_params![tx(1), none])
        .await
        .map_err(call_error)
        .unwrap_err();
    assert_eq!(error.code(), -32003, "predicates are what the method is for: {error:?}");

    let bad_signature = SendRawTransactionValidityOptions {
        validity: vec![predicate.clone()],
        validity_signature: Some(Signature::test_signature()),
    };
    let error = client
        .request::<TxHash, _>("base_sendRawTransactionValidity", rpc_params![tx(1), bad_signature])
        .await
        .map_err(call_error)
        .unwrap_err();
    assert_eq!(error.code(), -32003, "a supplied signature is verified: {error:?}");

    let other_chain =
        ingress_with(CHAIN_ID + 1, vec![leader.url()], vec![], LIMITS, ValiditySignatureMode::Off)
            .await;
    let error = send(&connect(&other_chain), &tx(1)).await.unwrap_err();
    assert_eq!(error.code(), -32003, "signed for another chain: {error:?}");

    let required =
        ingress_with(CHAIN_ID, vec![leader.url()], vec![], LIMITS, ValiditySignatureMode::Required)
            .await;
    let unsigned =
        SendRawTransactionValidityOptions { validity: vec![predicate], validity_signature: None };
    let error = connect(&required)
        .request::<TxHash, _>("base_sendRawTransactionValidity", rpc_params![tx(1), unsigned])
        .await
        .map_err(call_error)
        .unwrap_err();
    assert_eq!(error.code(), -32003, "required wants a signature: {error:?}");
    assert!(leader.script.received().is_empty(), "no copy saw any of them");
}

/// A transaction whose fees could exceed 1 ETH reaches the copies: what its payer can afford is
/// theirs to check.
#[tokio::test]
async fn a_costly_transaction_reaches_the_copies() {
    let leader = Fake::start("a", true).await;
    let ingress = ingress(&[&leader], &[], LIMITS).await;
    let costly = transfer_with_gas(&signer(0), 0, 1_000_000 * GWEI, GWEI, 21_000).raw;
    send(&connect(&ingress), &costly).await.unwrap();
    assert_eq!(leader.script.received(), vec![keccak256(&costly)]);
}

#[tokio::test]
async fn submissions_reach_every_copy_once_in_the_same_order_in_bounded_batches() {
    const COUNT: u64 = 3_000;
    let leader = Fake::start("a", true).await;
    let observer = Fake::start("o", false).await;
    // The observer holds its first call until every submission is answered, so the rest waits
    // in its outbox. The call outlasts any submission.
    observer.script.hold.store(true, Ordering::Relaxed);
    let limits = Limits { request: Duration::from_secs(600), ..LIMITS };
    let ingress = ingress(&[&leader], &[&observer], limits).await;
    let client = connect(&ingress);
    let txs: Vec<Bytes> = (0..COUNT).map(tx).collect();

    let mut requests = Vec::new();
    for chunk in txs.chunks(100) {
        let mut batch = BatchRequestBuilder::new();
        for raw in chunk {
            batch.insert("eth_sendRawTransaction", rpc_params![raw]).unwrap();
        }
        let client = client.clone();
        requests.push(tokio::spawn(async move {
            let _: BatchResponse<'_, TxHash> = client.batch_request(batch).await.unwrap();
        }));
    }
    for request in requests {
        request.await.unwrap();
    }
    observer.script.hold.store(false, Ordering::Relaxed);

    for _ in 0..10 {
        if observer.script.received().len() == COUNT as usize {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let received = observer.script.received();
    assert_eq!(received, leader.script.received(), "both copies get the same order");
    let distinct: HashSet<_> = received.iter().collect();
    assert_eq!(distinct.len(), COUNT as usize, "each transaction once");
    // What waited fits in one call: it comes in one batch after the held one.
    assert!(observer.script.batches().len() <= 2, "a slow copy gets full batches");
}

/// A copy that cannot be reached loses its batch: with the only copy that may lead refusing
/// connections, the user hears that no copy leads at once, and the copy's next batch, once it
/// listens, carries the gap.
#[tokio::test]
async fn a_copy_that_cannot_be_reached_loses_its_batch_and_marks_a_gap() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let url: Url = format!("http://{port}").parse().unwrap();
    let limits = Limits { request: Duration::from_secs(60), ..LIMITS };
    let ingress =
        ingress_with(CHAIN_ID, vec![url], vec![], limits, ValiditySignatureMode::Off).await;
    let client = connect(&ingress);
    let lost = tx(0);
    let refusal = tokio::time::timeout(Duration::from_secs(5), send(&client, &lost))
        .await
        .expect("an answer before the call timeout")
        .unwrap_err();
    assert_eq!(status(&refusal), "unknown");
    assert_eq!(reason(&refusal), "no_leader");

    let late = Fake::start_on("late", true, port).await;
    let delivered = tx(1);
    send(&client, &delivered).await.unwrap();
    let calls = late.script.calls();
    assert!(calls[0].1, "its first call carries the gap");
    assert_eq!(late.script.received(), vec![keccak256(&delivered)], "not the lost one");
}

#[tokio::test]
async fn a_batch_a_copy_did_not_take_marks_a_gap_on_the_next() {
    let leader = Fake::start("a", true).await;
    let observer = Fake::start("o", false).await;
    let ingress = ingress(&[&leader], &[&observer], LIMITS).await;
    let client = connect(&ingress);

    for (round, script_flag) in
        [&observer.script.hang, &observer.script.fail].into_iter().enumerate()
    {
        let calls = observer.script.calls().len();
        script_flag.store(true, Ordering::Relaxed);
        let lost = tx(10 * round as u64);
        send(&client, &lost).await.unwrap();
        tokio::time::sleep(LIMITS.request + Duration::from_millis(100)).await;
        script_flag.store(false, Ordering::Relaxed);
        assert!(until(|| observer.script.calls().len() > calls + 1).await);
        let calls = &observer.script.calls()[calls..];
        assert!(calls[0].1, "the next call delivered carries the gap");
        assert!(!calls[1].1, "then the bit clears");
        assert!(!observer.script.received().contains(&keccak256(&lost)));
    }
}

#[tokio::test]
async fn a_full_outbox_drops_for_that_copy_only_and_frees_once_sent() {
    let leader = Fake::start("a", true).await;
    let observer = Fake::start("o", false).await;
    let size = encoded_len(tx(0));
    // No pings: the one call in flight is the first transaction's.
    let limits = Limits { outbox_bytes: 3 * size, ping: Duration::from_secs(60), ..LIMITS };
    let ingress = ingress(&[&leader], &[&observer], limits).await;
    let client = connect(&ingress);
    let label = format!("127.0.0.1:{}", observer.addr.port());
    metrics();

    observer.script.hang.store(true, Ordering::Relaxed);
    let txs: Vec<Bytes> = (0..7).map(tx).collect();
    for raw in &txs[..4] {
        send(&client, raw).await.unwrap();
    }
    assert_eq!(counter("ingress.dropped_total", &[("copy", &label), ("kind", "bytes")]), 1);
    observer.script.hang.store(false, Ordering::Relaxed);
    let hashes: Vec<TxHash> = txs.iter().map(keccak256).collect();
    assert!(until(|| observer.script.received().len() == 2).await);
    assert_eq!(observer.script.received(), hashes[1..3], "the one in flight timed out");

    for raw in &txs[4..] {
        send(&client, raw).await.unwrap();
    }
    assert!(until(|| observer.script.received().len() == 5).await, "the bytes are back");
    assert_eq!(leader.script.received(), hashes, "the leader missed nothing");
}

#[tokio::test]
async fn a_leader_slower_than_a_call_answers_unknown_and_the_same_bytes_are_safe_to_resend() {
    let leader = Fake::start("a", true).await;
    leader.script.delay_ms.store(2 * LIMITS.request.as_millis() as u64, Ordering::Relaxed);
    let ingress = ingress(&[&leader], &[], LIMITS).await;
    let client = connect(&ingress);
    let raw = tx(0);
    let error = send(&client, &raw).await.unwrap_err();
    assert_eq!((error.code(), status(&error).as_str()), (-32002, "unknown"));
    assert_eq!(reason(&error), "no_leader", "its call timed out");
    assert!(error.message().contains("resubmitting the same bytes is safe"));

    leader.script.delay_ms.store(0, Ordering::Relaxed);
    assert_eq!(send(&client, &raw).await, Ok(keccak256(&raw)));
}

#[tokio::test]
async fn reads_go_to_the_last_leader_and_nothing_else_is_served() {
    let a = Fake::start("a", false).await;
    let b = Fake::start("b", false).await;
    let ingress = ingress(&[&a, &b], &[], LIMITS).await;
    let client = connect(&ingress);
    let read = || async {
        client.request::<String, _>("eth_getTransactionCount", rpc_params!["0x01", "pending"]).await
    };
    let error = call_error(read().await.unwrap_err());
    assert_eq!(error.code(), Refusal::UNKNOWN);
    assert!(error.message().contains("no copy leads"), "{error:?}");

    a.script.set_leader(true);
    assert!(until(|| a.script.calls().len() > 2).await, "pings learn the leader");
    tokio::time::sleep(LIMITS.ping * 2).await;
    assert_eq!(read().await.unwrap(), r#"a ["0x01","pending"]"#, "params untouched");
    a.script.set_leader(false);
    tokio::time::sleep(LIMITS.ping * 3).await;
    let error = call_error(read().await.unwrap_err());
    assert!(error.message().contains("no copy leads"), "not the stale leader: {error:?}");
    b.script.set_leader(true);
    tokio::time::sleep(LIMITS.ping * 3).await;
    assert!(read().await.unwrap().starts_with("b "));

    for method in ["eth_sendRawTransactionSync", "eth_chainId"] {
        let error =
            call_error(client.request::<Value, _>(method, rpc_params![]).await.unwrap_err());
        assert_eq!(error.code(), -32601, "{method}");
    }
    let mut batch = BatchRequestBuilder::new();
    batch.insert("eth_getTransactionCount", rpc_params![]).unwrap();
    batch.insert("eth_chainId", rpc_params![]).unwrap();
    let answers: BatchResponse<'_, Value> = client.batch_request(batch).await.unwrap();
    assert_eq!((answers.num_successful_calls(), answers.num_failed_calls()), (1, 1));
}

#[tokio::test]
async fn an_idle_ingress_pings_every_copy() {
    let leader = Fake::start("a", true).await;
    let observer = Fake::start("o", false).await;
    let _ingress = ingress(&[&leader], &[&observer], LIMITS).await;
    assert!(
        until(|| !leader.script.calls().is_empty() && !observer.script.calls().is_empty()).await
    );
    assert!(leader.script.received().is_empty());
}

#[tokio::test]
async fn stopping_delivers_every_outbox_first() {
    let leader = Fake::start("a", true).await;
    let observer = Fake::start("o", false).await;
    observer.script.delay_ms.store(50, Ordering::Relaxed);
    let ingress = ingress(&[&leader], &[&observer], LIMITS).await;
    let client = connect(&ingress);
    let addr = ingress.local_addr();
    let txs: Vec<Bytes> = (0..50).map(tx).collect();
    for raw in &txs {
        send(&client, raw).await.unwrap();
    }

    let started = Instant::now();
    ingress.stop().await;
    assert!(started.elapsed() < 2 * LIMITS.request);
    let hashes: Vec<TxHash> = txs.iter().map(keccak256).collect();
    assert_eq!(observer.script.received(), hashes, "every item, in order");
    assert!(tokio::net::TcpStream::connect(addr).await.is_err(), "the server is gone");
}

/// Answers every request on `listener` with `404 Not Found`, as a copy URL with a wrong path
/// would.
async fn not_found(listener: TcpListener) {
    while let Ok((mut stream, _)) = listener.accept().await {
        tokio::spawn(async move {
            let mut request = vec![0; 64 * 1024];
            let _ = stream.read(&mut request).await;
            let answer =
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            let _ = stream.write_all(answer).await;
        });
    }
}

#[tokio::test]
async fn a_copy_answering_an_http_error_loses_the_batch_rather_than_retrying_it() {
    let leader = Fake::start("a", true).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let wrong = tokio::spawn(not_found(listener));
    let url: Url = format!("http://{addr}").parse().unwrap();
    let label = format!("127.0.0.1:{}", addr.port());
    metrics();
    // A call time long enough that a slow answer under load is not taken for a timeout.
    let limits = Limits { request: Duration::from_secs(5), ..LIMITS };
    let ingress =
        ingress_with(CHAIN_ID, vec![leader.url()], vec![url], limits, ValiditySignatureMode::Off)
            .await;

    send(&connect(&ingress), &tx(0)).await.unwrap();
    let dropped = || counter("ingress.dropped_total", &[("copy", &label), ("kind", "transport")]);
    assert!(until(|| dropped() == 1).await, "dropped once");
    tokio::time::sleep(LIMITS.ping * 5).await;
    assert_eq!(dropped(), 1, "not retried by the pings since");
    wrong.abort();
}

#[tokio::test]
async fn large_transactions_leave_in_batches_a_copy_accepts() {
    const COUNT: u64 = 600;
    let leader = Fake::start("a", true).await;
    let observer = Fake::start("o", false).await;
    // The copy holds its first call, a ping, until every submission is answered: everything
    // waits in its outbox meanwhile, about 12 megabytes, and then leaves in batches as large as
    // the copy's server accepts.
    observer.script.hold.store(true, Ordering::Relaxed);
    let limits = Limits { request: Duration::from_secs(600), ..LIMITS };
    let ingress = ingress(&[&leader], &[&observer], limits).await;
    let client = connect(&ingress);
    let predicates: Vec<ValidityPredicate> = (0..64)
        .map(|slot| ValidityPredicate::Storage {
            address: Address::repeat_byte(0x33),
            slot: U256::MAX - U256::from(slot),
            mask: U256::MAX,
            op: ValidityOperator::Equal,
            value: U256::MAX,
        })
        .collect();
    let txs: Vec<Bytes> = (0..COUNT).map(tx).collect();

    // One submission per request, as the proxy in front sends them, a few at a time.
    for chunk in txs.chunks(32) {
        let mut requests = Vec::new();
        for raw in chunk {
            let (client, raw) = (client.clone(), raw.clone());
            let options = SendRawTransactionValidityOptions {
                validity: predicates.clone(),
                validity_signature: None,
            };
            requests.push(tokio::spawn(async move {
                let _: TxHash = client
                    .request("base_sendRawTransactionValidity", rpc_params![raw, options])
                    .await
                    .unwrap();
            }));
        }
        for request in requests {
            request.await.unwrap();
        }
    }
    assert!(observer.script.calls().is_empty(), "all of it waited for the first call");
    observer.script.hold.store(false, Ordering::Relaxed);

    assert!(until(|| observer.script.received().len() == COUNT as usize).await);
    assert!(observer.script.calls().iter().all(|(_, gap)| !gap), "no batch was refused");
    assert!(observer.script.batches().len() > 1);
}

/// A request holds at most the largest submission: a transaction of the largest size with the
/// most predicates, storage ones at their longest and an expiry, signed by its sender, is
/// accepted and reaches the copy, and a body one byte over the bound is refused before it is
/// parsed.
#[tokio::test]
async fn a_request_holds_at_most_the_largest_submission() {
    let leader = Fake::start("a", true).await;
    let ingress = ingress(&[&leader], &[], LIMITS).await;
    let client = connect(&ingress);
    // Zero bytes of input: the intrinsic gas of nonzero ones would exceed the gas limit, and a
    // copy would refuse the transaction.
    let sized = |input: usize| {
        let input = Bytes::from(vec![0u8; input]);
        transfer_with_input(&signer(0), 0, 2 * GWEI, GWEI, 5_000_000, input).raw
    };
    // The input's length prefixes grow with it, so the first guess is corrected once.
    let max = CheckConfig::DEFAULT_MAX_TX_BYTES;
    let input = max - sized(0).len();
    let raw = sized(input - (sized(input).len() - max));
    assert_eq!(raw.len(), max);
    let mut predicates: Vec<ValidityPredicate> = (0..63)
        .map(|slot| ValidityPredicate::Storage {
            address: Address::repeat_byte(0x33),
            slot: U256::MAX - U256::from(slot),
            mask: U256::MAX,
            op: ValidityOperator::NotEqual,
            value: U256::MAX,
        })
        .collect();
    predicates.push(ValidityPredicate::BlockNumber {
        op: ValidityOperator::LessThanOrEqual,
        value: U256::from(30),
    });
    let hash = keccak256(&raw);
    let digest = ValidityAuthorization::signing_hash(CHAIN_ID, hash, &predicates);
    let options = SendRawTransactionValidityOptions {
        validity: predicates,
        validity_signature: Some(signer(0).sign_hash_sync(&digest).unwrap()),
    };
    let sent = client
        .request::<TxHash, _>("base_sendRawTransactionValidity", rpc_params![raw, options])
        .await;
    assert_eq!(sent.unwrap(), hash);
    assert!(until(|| leader.script.received() == [hash]).await, "the copy received it");

    // Asks for `100 Continue` first, so the server can refuse a body it will not read before
    // the body is sent.
    let addr = ingress.local_addr();
    let http_status = |size: usize| async move {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST / HTTP/1.1\r\nHost: ingress\r\nContent-Type: application/json\r\nContent-Length: {size}\r\nExpect: 100-continue\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut status = read_status(&mut stream).await;
        if status == "100" {
            let mut body =
                r#"{"jsonrpc":"2.0","id":1,"method":"eth_sendRawTransaction","params":["0x"]}"#
                    .to_owned();
            body.push_str(&" ".repeat(size - body.len()));
            stream.write_all(body.as_bytes()).await.unwrap();
            status = read_status(&mut stream).await;
        }
        status
    };
    let limit = MAX_REQUEST_BYTES as usize;
    assert_eq!(http_status(limit).await, "200");
    assert_eq!(http_status(limit + 1).await, "413");
}

/// The status code of the next response head on `stream`.
async fn read_status(stream: &mut tokio::net::TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    String::from_utf8(head).unwrap().split(' ').nth(1).unwrap().to_owned()
}
