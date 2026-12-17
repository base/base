//! Differential test: the ingress against the Lean model of it in `lean/mempool`
//! (`Mempool/Ingress.lean`), on random runs.
//!
//! The model is the one its proofs are about. It runs as a process that reads one JSON step per
//! line and answers each with what it derived. This test starts an [`Ingress`] on mock replicas,
//! each a JSON-RPC server whose `base_insertValidatedTransactionsV2` hands every call to the test
//! and answers what the test scripts, and drives the ingress and the model through the same
//! steps: signed submissions, submissions the check refuses, answers to calls (as the leader or
//! not, with a verdict per item, too many verdicts, or an error) and forwarded reads. After each
//! step it compares every call's transactions and gap flag, every submission's verdict (or that
//! it still waits), the read target, and where a read is forwarded.
//!
//! The steps are ordered, so the test is deterministic on one thread. A submission's first poll
//! runs the check and every replica's `send` without yielding. A call shows the batch its replica
//! took and the gap flag it swapped, and the replica took them before it called. The end of a
//! call is signalled by `ingress.batch_seconds`, recorded with no `.await` before the batch is
//! dropped, so after it and one yield the verdicts are sent, the read target is set, the reply
//! senders and the bytes are released, and the replica's next batch is taken when its outbox has
//! one: the model then starts it too. Batches stay far below `MAX_MESSAGE_BYTES` here.
//!
//! The differential runs never ping, so a pinned run, checked against the model too, covers a
//! ping that fails while it carries the gap flag. Another pinned run covers a submission whose
//! wait times out.
//!
//! These tests are ignored by default because they need the model built: run
//! `lean/mempool/check.sh`.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io::{BufRead, BufReader, Write},
    pin::Pin,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_mempool_check::{Check, CheckConfig};
use base_mempool_ingress::{Ingress, Limits, Method, RawParams, Replica, ReplicaTask};
use base_mempool_rpc::{InsertResponse, ReplicaTx, SubmitError, TransactionValidity, WireVerdict};
use jsonrpsee::{
    RpcModule,
    server::{Server, ServerHandle},
    types::ErrorObjectOwned,
};
use metrics::{
    Counter, Gauge, Histogram, HistogramFn, Key, KeyName, Metadata, Recorder, SharedString, Unit,
};
use proptest::prelude::*;
use serde_json::{Value, json, value::to_raw_value};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use url::Url;

const CHAIN_ID: u64 = 8453;
const SIGNERS: usize = 4;
const NONCES: u64 = 4;
/// How long the test waits for something the model says happens before it calls it lost.
const WAIT: Duration = Duration::from_secs(10);

/// One signed transaction of the corpus.
#[derive(Debug)]
struct Signed {
    raw: Bytes,
    hash: TxHash,
    /// Its bytes in an outbox: its JSON as the ingress sends it.
    size: usize,
}

/// Every transaction a run may submit, signed once per test binary, with inputs of different
/// lengths so that outboxes fill at different points.
fn corpus() -> &'static [Signed] {
    static CORPUS: OnceLock<Vec<Signed>> = OnceLock::new();
    CORPUS.get_or_init(|| {
        let mut corpus = Vec::new();
        for signer in 0..SIGNERS {
            let key = PrivateKeySigner::from_bytes(&B256::repeat_byte(signer as u8 + 1)).unwrap();
            for nonce in 0..NONCES {
                let input = vec![0xab; (signer * 53 + nonce as usize * 31) % 120];
                let tx = TxEip1559 {
                    chain_id: CHAIN_ID,
                    nonce,
                    gas_limit: 100_000,
                    max_fee_per_gas: 1_000_000_000,
                    max_priority_fee_per_gas: 1_000,
                    to: TxKind::Call(Address::repeat_byte(0x99)),
                    input: input.into(),
                    ..Default::default()
                };
                let signature = key.sign_hash_sync(&tx.signature_hash()).unwrap();
                let signed = tx.into_signed(signature);
                let hash = *signed.hash();
                let raw: Bytes = TxEnvelope::Eip1559(signed).encoded_2718().into();
                let wire = ReplicaTx {
                    sender: key.address(),
                    raw: raw.clone(),
                    validity: TransactionValidity::default(),
                };
                let size = to_raw_value(&wire).unwrap().get().len();
                corpus.push(Signed { raw, hash, size });
            }
        }
        corpus
    })
}

/// The model process.
struct Lean {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Lean {
    fn spawn(init: &Value) -> (Self, Value) {
        let path = std::env::var("MEMPOOL_LEAN_MODEL")
            .expect("MEMPOOL_LEAN_MODEL must name the built model (lean/mempool/check.sh sets it)");
        let mut child =
            Command::new(path).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut lean = Self { child, stdin, stdout };
        let first = lean.ask(init);
        (lean, first)
    }

    fn ask(&mut self, message: &Value) -> Value {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("the model answered {line:?}"))
    }
}

impl Drop for Lean {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What a mock replica answers a call.
type Answer = Result<InsertResponse, ErrorObjectOwned>;

/// A call a replica got, waiting for the test's answer.
#[derive(Debug)]
struct Call {
    replica: usize,
    hashes: Vec<TxHash>,
    gap: bool,
    answer: oneshot::Sender<Answer>,
}

/// Wakes the test when a replica's call ends: `ingress.batch_seconds` for its label.
#[derive(Debug, Default)]
struct Barrier {
    ended: Mutex<HashMap<String, Arc<Notify>>>,
}

#[derive(Debug)]
struct Ended(Arc<Notify>);

impl HistogramFn for Ended {
    fn record(&self, _: f64) {
        self.0.notify_one();
    }
}

impl Recorder for Barrier {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn register_counter(&self, _: &Key, _: &Metadata<'_>) -> Counter {
        Counter::noop()
    }

    fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::noop()
    }

    fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
        if key.name() == "ingress.batch_seconds"
            && let Some(label) = key.labels().find(|label| label.key() == "copy")
            && let Some(notify) = self.ended.lock().unwrap().get(label.value())
        {
            return Histogram::from_arc(Arc::new(Ended(Arc::clone(notify))));
        }
        Histogram::noop()
    }
}

/// A submission still waiting for its answer.
type Pending = Pin<Box<dyn Future<Output = Result<TxHash, ErrorObjectOwned>>>>;

/// A running ingress on mock replicas, with the model beside it.
struct Run {
    lean: Lean,
    model: Value,
    ingress: Arc<Ingress>,
    calls: mpsc::UnboundedReceiver<Call>,
    /// Calls the mock replicas got that the test has not compared yet, by replica.
    arrived: Vec<VecDeque<Call>>,
    /// Each replica's call in flight, compared, waiting for its answer.
    inflight: Vec<Option<Call>>,
    ended: Vec<Arc<Notify>>,
    /// Each submission's hash, `None` for one the check refuses.
    subs: Vec<Option<TxHash>>,
    pending: Vec<(usize, Pending)>,
    answers: HashMap<usize, Result<TxHash, ErrorObjectOwned>>,
    _servers: Vec<ServerHandle>,
    _stop: CancellationToken,
}

impl Run {
    async fn start(barrier: &Barrier, may_lead: &[bool], limits: Limits) -> Self {
        let (calls_tx, calls) = mpsc::unbounded_channel();
        let mut servers = Vec::new();
        let mut replicas = Vec::new();
        let mut ended = Vec::new();
        let leader = Arc::new(AtomicUsize::new(0));
        let stop = CancellationToken::new();
        for (index, &may_lead) in may_lead.iter().enumerate() {
            let server = Server::builder().build("127.0.0.1:0").await.unwrap();
            let url: Url = format!("http://{}", server.local_addr().unwrap()).parse().unwrap();
            let mut module = RpcModule::new(calls_tx.clone());
            module
                .register_async_method(
                    "base_insertValidatedTransactionsV2",
                    move |params, calls, _| async move {
                        let (txs, gap): (Vec<ReplicaTx>, bool) = params.parse()?;
                        let hashes = txs.iter().map(|tx| keccak256(&tx.raw)).collect();
                        let (answer, wait) = oneshot::channel();
                        let _ = calls.send(Call { replica: index, hashes, gap, answer });
                        wait.await.unwrap_or_else(|_| Err(refusal()))
                    },
                )
                .unwrap();
            module.register_method("eth_getTransactionCount", move |_, _, _| index as u64).unwrap();
            servers.push(server.start(module));
            let (replica, rx) = Replica::new(&url, index, may_lead, &limits).unwrap();
            let notify = Arc::new(Notify::new());
            barrier.ended.lock().unwrap().insert(replica.label.clone(), Arc::clone(&notify));
            ended.push(notify);
            let task = ReplicaTask {
                replica: Arc::clone(&replica),
                rx,
                leader: Arc::clone(&leader),
                limits,
                stop: stop.clone(),
            };
            tokio::spawn(task.run());
            replicas.push(replica);
        }
        let ingress =
            Ingress { check: Check::new(CheckConfig::new(CHAIN_ID)), replicas, leader, limits };
        let init = json!({ "op": "ingress", "cap": limits.outbox_bytes, "may_lead": may_lead });
        let (lean, model) = Lean::spawn(&init);
        let n = may_lead.len();
        Self {
            lean,
            model,
            ingress: Arc::new(ingress),
            calls,
            arrived: (0..n).map(|_| VecDeque::new()).collect(),
            inflight: (0..n).map(|_| None).collect(),
            ended,
            subs: Vec::new(),
            pending: Vec::new(),
            answers: HashMap::new(),
            _servers: servers,
            _stop: stop,
        }
    }

    fn ask(&mut self, message: Value) {
        self.model = self.lean.ask(&message);
    }

    fn model_call(&self, replica: usize) -> &Value {
        &self.model["reps"][replica]["call"]
    }

    /// The next call of `replica`, waiting for it if it has not arrived.
    async fn next_call(&mut self, replica: usize) -> Call {
        loop {
            if let Some(call) = self.arrived[replica].pop_front() {
                return call;
            }
            let call = tokio::time::timeout(WAIT, self.calls.recv())
                .await
                .unwrap_or_else(|_| panic!("replica {replica} made no call"))
                .unwrap();
            self.arrived[call.replica].push_back(call);
        }
    }

    /// Starts `replica`'s next call in the model, and compares it with the replica's.
    async fn take_call(&mut self, replica: usize) {
        self.ask(json!({ "msg": "start", "replica": replica }));
        let call = self.next_call(replica).await;
        let expected = self.model_call(replica).clone();
        let hashes: Vec<TxHash> = expected[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|sub| self.subs[sub.as_u64().unwrap() as usize].unwrap())
            .collect();
        assert_eq!(call.hashes, hashes, "the batch of replica {replica}");
        assert_eq!(call.gap, expected[1].as_bool().unwrap(), "the gap flag of replica {replica}");
        self.inflight[replica] = Some(call);
    }

    /// Starts the calls the replicas start on their own: each idle replica with a non-empty
    /// outbox.
    async fn take_calls(&mut self) {
        for replica in 0..self.inflight.len() {
            let rep = &self.model["reps"][replica];
            if rep["call"].is_null() && rep["outbox"].as_u64().unwrap() > 0 {
                self.take_call(replica).await;
            }
        }
    }

    /// Polls every waiting submission once, then compares each verdict and the read target with
    /// the model's.
    async fn compare(&mut self) {
        let mut waiting = Vec::new();
        for (sub, mut answer) in std::mem::take(&mut self.pending) {
            match futures::poll!(answer.as_mut()) {
                std::task::Poll::Ready(result) => {
                    self.answers.insert(sub, result);
                }
                std::task::Poll::Pending => waiting.push((sub, answer)),
            }
        }
        self.pending = waiting;
        for entry in self.model["verdicts"].as_array().unwrap() {
            let sub = entry[0].as_u64().unwrap() as usize;
            let got = self.answers.get(&sub);
            if entry[1].is_null() {
                assert!(got.is_none(), "submission {sub} resolved early: {got:?}");
                continue;
            }
            let got = got.unwrap_or_else(|| panic!("submission {sub} still waits"));
            check_answer(got, &entry[1], self.subs[sub]);
        }
        let leader = self.ingress.leader.load(Ordering::Relaxed);
        let expected = self.model["leader"].as_u64().map_or(0, |i| i as usize + 1);
        assert_eq!(leader, expected, "the read target");
    }

    async fn submit(&mut self, index: usize) {
        let tx = &corpus()[index];
        let sub = self.subs.len();
        self.subs.push(Some(tx.hash));
        self.ask(json!({ "msg": "submit", "sub": sub, "size": tx.size }));
        self.send(sub, tx.raw.clone()).await;
    }

    async fn refuse(&mut self) {
        let sub = self.subs.len();
        self.subs.push(None);
        self.ask(json!({ "msg": "refuse", "sub": sub }));
        self.send(sub, Bytes::from_static(&[0x02, 0xc0])).await;
    }

    /// Submits `raw` as submission `sub` and polls it once, which runs the check and every
    /// replica's `send`.
    async fn send(&mut self, sub: usize, raw: Bytes) {
        let ingress = Arc::clone(&self.ingress);
        let answer: Pending = Box::pin(async move {
            ingress.submit(raw, TransactionValidity::default(), Method::Raw).await
        });
        self.pending.push((sub, answer));
        self.compare().await;
        self.take_calls().await;
        self.compare().await;
    }

    /// Answers `replica`'s call in flight with `answer`, and tells the model `message`.
    async fn reply(&mut self, replica: usize, answer: Answer, message: Value) {
        let call = self.inflight[replica].take().expect("a call in flight");
        let _ = call.answer.send(answer);
        self.ask(message);
        self.call_ended(replica).await;
    }

    /// Waits until `replica`'s call ended, then compares.
    async fn call_ended(&mut self, replica: usize) {
        tokio::time::timeout(WAIT, self.ended[replica].notified())
            .await
            .unwrap_or_else(|_| panic!("the call of replica {replica} did not end"));
        tokio::task::yield_now().await;
        self.compare().await;
        self.take_calls().await;
        self.compare().await;
    }

    async fn forward(&self) {
        let read = self.ingress.forward("eth_getTransactionCount", RawParams(None)).await;
        match self.model["leader"].as_u64() {
            Some(i) => assert_eq!(read.map(|raw| raw.get().to_owned()), Ok(i.to_string())),
            None => assert_eq!(read.unwrap_err().code(), SubmitError::UNKNOWN),
        }
    }

    /// Checks that no replica made a call the model did not start.
    async fn finish(&mut self) {
        tokio::task::yield_now().await;
        while let Ok(call) = self.calls.try_recv() {
            self.arrived[call.replica].push_back(call);
        }
        for (replica, calls) in self.arrived.iter().enumerate() {
            assert!(calls.is_empty(), "replica {replica} made a call the model did not start");
        }
    }
}

fn refusal() -> ErrorObjectOwned {
    ErrorObjectOwned::owned(-32000, "refused", None::<()>)
}

/// A mock leader's error. The ingress must forward it intact, including opaque data.
fn leader_error(failed: bool, tag: u64) -> SubmitError {
    if failed {
        let reason = ["headMoving", "stateUnavailable", "stopping", "internal"][tag as usize % 4];
        SubmitError {
            code: SubmitError::UNKNOWN,
            message: format!("no decision {tag}"),
            data: Some(json!({ "status": "unknown", "reason": reason })),
        }
    } else {
        let (code, data) = match tag % 3 {
            0 => (SubmitError::INVALID_PARAMS, json!("invalid")),
            1 => (
                SubmitError::INVALID_INPUT,
                json!({ "reason": "nonceTooLow", "nonce": "0x0", "next": "0x1" }),
            ),
            _ => (
                SubmitError::REJECTED,
                json!({ "reason": "poolFull", "minEffectiveTipPerGas": format!("{tag:#x}") }),
            ),
        };
        SubmitError { code, message: format!("refusal {tag}"), data: Some(data) }
    }
}

/// Checks a submission's answer against the model's verdict.
fn check_answer(got: &Result<TxHash, ErrorObjectOwned>, expected: &Value, hash: Option<TxHash>) {
    let kind = expected[0].as_str().unwrap();
    if kind == "held" {
        assert_eq!(got.as_ref().unwrap(), &hash.expect("a checked submission"));
        return;
    }
    let error = got.as_ref().expect_err("a refused or unknown submission");
    let data: Value = serde_json::from_str(error.data().unwrap().get()).unwrap();
    match kind {
        "refused" | "failed" => {
            let sent = leader_error(kind == "failed", expected[1].as_u64().unwrap());
            assert_eq!(error.code(), sent.code);
            assert_eq!(error.message(), sent.message);
            assert_eq!(Some(data), sent.data);
        }
        "refused_at_ingress" => {
            assert_eq!(error.code(), SubmitError::INVALID_PARAMS);
            assert_eq!(data, json!({ "reason": "undecodable" }));
            assert!(hash.is_none(), "a refusal at the ingress of a valid transaction");
        }
        "noLeader" | "timeout" => {
            assert_eq!(error.code(), SubmitError::UNKNOWN);
            assert_eq!(data, json!({ "status": "unknown", "reason": kind }));
        }
        _ => panic!("unknown verdict {expected}"),
    }
}

/// The model carries an opaque tag for each distinct leader error.
fn verdict(seed: u64) -> (WireVerdict, Value) {
    let tag = seed / 3;
    match seed % 3 {
        0 => (WireVerdict::Held, json!(["held"])),
        1 => (WireVerdict::Refused { error: leader_error(false, tag) }, json!(["refused", tag])),
        _ => (WireVerdict::Failed { error: leader_error(true, tag) }, json!(["failed", tag])),
    }
}

/// How a replica answers a call.
#[derive(Debug, Clone, Copy)]
enum Reply {
    /// A verdict per item, from the seed, as the leader or not.
    Ok { leader: bool, seed: u64 },
    /// One verdict too many, which the ingress takes as a failure.
    TooMany,
    /// An error.
    Error,
}

#[derive(Debug, Clone, Copy)]
enum Step {
    Submit(usize),
    Refuse,
    /// The answer of the call in flight of a busy replica, picked by the index.
    Reply(usize, Reply),
    Forward,
}

fn reply_strategy() -> impl Strategy<Value = Reply> {
    prop_oneof![
        4 => (any::<bool>(), any::<u64>()).prop_map(|(leader, seed)| Reply::Ok { leader, seed }),
        1 => Just(Reply::TooMany),
        2 => Just(Reply::Error),
    ]
}

fn step_strategy() -> impl Strategy<Value = Step> {
    prop_oneof![
        5 => (0..corpus_len()).prop_map(Step::Submit),
        1 => Just(Step::Refuse),
        5 => (any::<usize>(), reply_strategy()).prop_map(|(pick, reply)| Step::Reply(pick, reply)),
        1 => Just(Step::Forward),
    ]
}

const fn corpus_len() -> usize {
    SIGNERS * NONCES as usize
}

/// Runs `f` on a fresh single-threaded runtime whose metrics go to `barrier`.
fn on_runtime<F: Future<Output = ()>>(f: impl FnOnce(Arc<Barrier>) -> F) {
    let barrier = Arc::new(Barrier::default());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let recorder = Arc::clone(&barrier);
    metrics::with_local_recorder(&*recorder, || runtime.block_on(f(barrier)));
}

async fn run_case(may_lead: Vec<bool>, cap_txs: usize, steps: Vec<Step>, barrier: &Barrier) {
    let largest = corpus().iter().map(|tx| tx.size).max().unwrap();
    let limits = Limits {
        request: Duration::from_secs(30),
        ping: Duration::from_secs(3_600),
        outbox_bytes: largest * cap_txs,
    };
    let mut run = Run::start(barrier, &may_lead, limits).await;
    for step in steps {
        match step {
            Step::Submit(index) => run.submit(index).await,
            Step::Refuse => run.refuse().await,
            Step::Forward => run.forward().await,
            Step::Reply(pick, reply) => {
                let busy: Vec<usize> =
                    (0..may_lead.len()).filter(|&i| run.inflight[i].is_some()).collect();
                if busy.is_empty() {
                    continue;
                }
                let replica = busy[pick % busy.len()];
                let items = run.inflight[replica].as_ref().unwrap().hashes.len();
                let (answer, message) = match reply {
                    Reply::Ok { leader, seed } => {
                        let (verdicts, model): (Vec<_>, Vec<_>) =
                            (0..items as u64).map(|k| verdict(seed.wrapping_add(k * 7))).unzip();
                        (
                            Ok(if leader {
                                InsertResponse::Leader(verdicts)
                            } else {
                                InsertResponse::Follower(items)
                            }),
                            json!({ "msg": "reply", "replica": replica, "leader": leader, "verdicts": model }),
                        )
                    }
                    Reply::TooMany => {
                        let (verdicts, model): (Vec<_>, Vec<_>) =
                            (0..=items as u64).map(verdict).unzip();
                        (
                            Ok(InsertResponse::Leader(verdicts)),
                            json!({ "msg": "reply", "replica": replica, "leader": true, "verdicts": model }),
                        )
                    }
                    Reply::Error => (Err(refusal()), json!({ "msg": "reply", "replica": replica })),
                };
                run.reply(replica, answer, message).await;
            }
        }
    }
    run.finish().await;
}

proptest! {
    // 128 cases unless `PROPTEST_CASES` asks for another count.
    #![proptest_config(ProptestConfig {
        cases: if std::env::var_os("PROPTEST_CASES").is_some() {
            ProptestConfig::default().cases
        } else {
            128
        },
        ..ProptestConfig::default()
    })]

    /// Random runs on one to three replicas, each a sequencer or a shadow builder, with
    /// outboxes of one to four of the largest transactions, or with room to spare.
    #[test]
    #[ignore = "needs the Lean model: run lean/mempool/check.sh"]
    fn ingress_matches_lean_model(
        may_lead in prop::collection::vec(any::<bool>(), 1..=3),
        cap_txs in prop_oneof![4 => 1usize..=4, 1 => Just(1_000usize)],
        steps in prop::collection::vec(step_strategy(), 0..40),
    ) {
        on_runtime(|barrier| async move { run_case(may_lead, cap_txs, steps, &barrier).await });
    }
}

/// A ping that fails while it carries the gap flag sets the flag back, so the next ping carries it
/// again: a replica down for a while is still told to reload once it answers. Checked against the
/// model, which starts each ping when the replica makes it.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn ingress_matches_lean_model_ping() {
    on_runtime(|barrier| async move {
        let limits = Limits {
            request: Duration::from_secs(30),
            ping: Duration::from_millis(50),
            outbox_bytes: 1 << 20,
        };
        let mut run = Run::start(&barrier, &[true], limits).await;
        run.submit(0).await;
        // The call fails: the replica missed a transaction, so its next call carries the flag.
        run.reply(0, Err(refusal()), json!({ "msg": "reply", "replica": 0 })).await;
        // The first ping carries the flag, and fails.
        run.take_call(0).await;
        run.reply(0, Err(refusal()), json!({ "msg": "reply", "replica": 0 })).await;
        // The next ping carries it again, and succeeds.
        run.take_call(0).await;
        let answer = Ok(InsertResponse::Leader(Vec::new()));
        let message = json!({ "msg": "reply", "replica": 0, "leader": true, "verdicts": [] });
        run.reply(0, answer, message).await;
        // The flag was delivered: the next ping does not carry it.
        run.take_call(0).await;
        run.forward().await;
        run.finish().await;
    });
}

/// A submission queued behind a call that hangs gets no verdict within one call timeout and is
/// told so, and its verdict stays unknown once its own call fails too. Checked against the model.
#[test]
#[ignore = "needs the Lean model: run lean/mempool/check.sh"]
fn pinned_timeout() {
    on_runtime(|barrier| async move {
        let limits = Limits {
            request: Duration::from_secs(2),
            ping: Duration::from_secs(3_600),
            outbox_bytes: 1 << 20,
        };
        let mut run = Run::start(&barrier, &[true], limits).await;
        // The first call never gets an answer, and times out two seconds after it started.
        run.submit(0).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        // This one waits behind it, and its own wait ends at three seconds.
        run.submit(1).await;
        // The first call fails: the first submission is let go, and the second one's call
        // starts, carrying the gap flag.
        run.ask(json!({ "msg": "reply", "replica": 0 }));
        let first = run.inflight[0].take();
        run.call_ended(0).await;
        // The second submission's wait ends before its call does.
        let (_, answer) = run.pending.pop().expect("the second submission waits");
        let answer = tokio::time::timeout(WAIT, answer).await.expect("the wait ends");
        run.answers.insert(1, answer);
        run.ask(json!({ "msg": "tick", "sub": 1 }));
        run.compare().await;
        // Its call fails at four seconds, which changes no verdict.
        run.ask(json!({ "msg": "reply", "replica": 0 }));
        let second = run.inflight[0].take();
        run.call_ended(0).await;
        run.finish().await;
        // The mock replica answers neither call before the client gave up on it.
        drop((first, second));
    });
}
