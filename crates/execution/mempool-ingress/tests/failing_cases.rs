//! Failing cases: each test asserts the intended behavior of the ingress where the current code
//! differs, so it fails until the bug it names is fixed. The replicas are fake replica RPCs that
//! record each batch and answer as the test scripts them.

use core::time::Duration;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_mempool_check::{Check, CheckConfig};
use base_mempool_ingress::{Ingress, Limits, Method, Replica, ReplicaTask};
use base_mempool_rpc::{InsertResponse, TransactionValidity, WireVerdict};
use jsonrpsee::{
    RpcModule,
    server::{ServerBuilder, ServerHandle},
    types::ErrorObjectOwned,
};
use serde_json::{Value, json, value::to_raw_value};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use url::Url;

const CHAIN_ID: u64 = 8453;

/// Short pings so a test sees several rounds; the production call timeout.
const LIMITS: Limits = Limits { ping: Duration::from_millis(100), ..Limits::DEFAULT };

/// One batch a fake replica received: how many transactions, and its gap flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Call {
    txs: usize,
    gap: bool,
}

/// A fake replica RPC: it records every batch and answers it with `answer(previous calls,
/// this call)`.
struct FakeReplica {
    url: Url,
    calls: Arc<Mutex<Vec<Call>>>,
    _server: ServerHandle,
}

impl FakeReplica {
    async fn start(
        answer: impl Fn(&[Call], Call) -> InsertResponse + Send + Sync + 'static,
    ) -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut module = RpcModule::new(Arc::clone(&calls));
        module
            .register_method("base_insertValidatedTransactionsV2", move |params, calls, _| {
                let (txs, gap): (Vec<Value>, bool) = params.parse()?;
                let call = Call { txs: txs.len(), gap };
                let mut calls = calls.lock().unwrap();
                let response = answer(&calls, call);
                calls.push(call);
                Ok::<_, ErrorObjectOwned>(response)
            })
            .unwrap();
        let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap()).parse().unwrap();
        Self { url, calls, _server: server.start(module) }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// Waits until the replica has received `count` batches, at most `within`.
    async fn wait_calls(&self, count: usize, within: Duration) -> Vec<Call> {
        let deadline = tokio::time::Instant::now() + within;
        while self.calls().len() < count && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.calls()
    }
}

/// A follower's answer to `call`.
const fn follower(call: Call) -> InsertResponse {
    InsertResponse::Follower(call.txs)
}

/// A leader's answer to `call`: it holds every transaction.
fn leader(call: Call) -> InsertResponse {
    InsertResponse::Leader(vec![WireVerdict::Held; call.txs])
}

/// Starts the delivery task of a replica at `url`, and returns the replica and the task.
fn spawn_replica(
    url: &Url,
    index: usize,
    may_lead: bool,
    leader: &Arc<AtomicUsize>,
    stop: &CancellationToken,
) -> (Arc<Replica>, JoinHandle<()>) {
    let (replica, rx) = Replica::new(url, index, may_lead, &LIMITS).unwrap();
    let task = ReplicaTask {
        replica: Arc::clone(&replica),
        rx,
        leader: Arc::clone(leader),
        limits: LIMITS,
        stop: stop.clone(),
    };
    (replica, tokio::spawn(task.run()))
}

/// The EIP-2718 bytes of an EIP-1559 transfer a test key signed for [`CHAIN_ID`].
fn signed_transfer() -> Bytes {
    let signer = PrivateKeySigner::from_bytes(&B256::repeat_byte(0x11)).unwrap();
    let tx = TxEip1559 {
        chain_id: CHAIN_ID,
        gas_limit: 21_000,
        max_fee_per_gas: 1_000_000_000,
        max_priority_fee_per_gas: 1_000_000,
        to: TxKind::Call(Address::repeat_byte(0x22)),
        value: U256::from(1),
        ..TxEip1559::default()
    };
    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
    tx.into_signed(signature).encoded_2718().into()
}

/// A freshly started ingress delivers its first batch to a replica. Today the outbox
/// starts with `gap: false`, so a replica never hears that the ingress restarted, and what the
/// dead process still queued for it is lost without a reload. Intended: the first batch after
/// start carries `gap: true`.
#[tokio::test]
async fn the_first_batch_after_start_carries_a_gap() {
    let fake = FakeReplica::start(|_, call| follower(call)).await;
    let (leader, stop) = (Arc::new(AtomicUsize::new(0)), CancellationToken::new());
    let (replica, rx) = Replica::new(&fake.url, 0, true, &LIMITS).unwrap();
    // Queued before the task runs, so the first call is this batch, not a ping.
    let tx = Arc::from(to_raw_value(&json!({"raw": "0x00"})).unwrap());
    let (reply, _verdicts) = mpsc::channel(1);
    replica.send(B256::repeat_byte(1), &tx, &reply);
    let task = ReplicaTask { replica, rx, leader, limits: LIMITS, stop: stop.clone() };
    let task = tokio::spawn(task.run());

    let calls = fake.wait_calls(1, Duration::from_secs(5)).await;
    stop.cancel();
    task.await.unwrap();
    assert_eq!(
        calls.first().map(|call| call.txs),
        Some(1),
        "precondition: the first call is the batch"
    );
    assert!(calls[0].gap, "the first batch after start carried gap=false: {calls:?}");
}

/// A handover: the old sequencer answers as a follower, and the new one answers as
/// a follower for the batch carrying the transaction, then as the leader from its next ping.
/// Today the user gets `noLeader` as soon as both answered, though most of the 5 s budget is
/// left. Intended: the ingress waits for the next round within the budget and answers Held.
#[tokio::test]
async fn a_handover_within_the_budget_answers_the_new_leaders_verdict() {
    let old = FakeReplica::start(|_, call| follower(call)).await;
    // Leads from the call after the first one carrying a transaction.
    let new = FakeReplica::start(|calls, call| {
        if calls.iter().any(|call| call.txs > 0) { leader(call) } else { follower(call) }
    })
    .await;
    let (leader_index, stop) = (Arc::new(AtomicUsize::new(0)), CancellationToken::new());
    let (old_replica, old_task) = spawn_replica(&old.url, 0, true, &leader_index, &stop);
    let (new_replica, new_task) = spawn_replica(&new.url, 1, true, &leader_index, &stop);
    let ingress = Ingress {
        check: Check::new(CheckConfig::new(CHAIN_ID)),
        replicas: vec![old_replica, new_replica],
        leader: Arc::clone(&leader_index),
        limits: LIMITS,
    };

    let raw = signed_transfer();
    let hash = keccak256(&raw);
    let started = tokio::time::Instant::now();
    let answer = ingress.submit(raw, TransactionValidity::default(), Method::Raw).await;
    let answered_after = started.elapsed();
    // The new sequencer's next ping makes it the leader.
    while leader_index.load(Ordering::Relaxed) != 2 && started.elapsed() < LIMITS.request {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let led_after = started.elapsed();
    let calls = new.calls();
    stop.cancel();
    old_task.await.unwrap();
    new_task.await.unwrap();

    assert_eq!(leader_index.load(Ordering::Relaxed), 2, "precondition: the new sequencer leads");
    assert!(
        led_after < LIMITS.request,
        "precondition: it leads within the budget, after {led_after:?}"
    );
    assert!(calls.iter().any(|call| call.txs == 1), "precondition: it received the transaction");
    let reason =
        answer.as_ref().err().and_then(|error| error.data()).map(|data| data.get().to_owned());
    assert_eq!(
        answer.map_err(|error| error.code()),
        Ok(hash),
        "answered after {answered_after:?} with data {reason:?}"
    );
}
