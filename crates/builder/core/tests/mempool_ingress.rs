//! The ingress end to end: two replicas on local nodes with the new mempool on, both sequencers of
//! one ingress the test starts. The test sets each replica's leadership bit, as the
//! leadership probe would from its consensus node. Replica B reloads from A, and the test can reach
//! it through a TCP relay it cuts, as a network partition would.

use core::{
    net::Ipv4Addr,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use std::sync::Arc;

use alloy_eips::eip2718::Encodable2718;
use alloy_json_rpc::RpcError;
use alloy_primitives::{Address, Bytes, TxHash, U256};
use alloy_provider::Provider;
use alloy_rpc_client::RpcClient;
use alloy_signer_local::PrivateKeySigner;
use alloy_transport::{TransportErrorKind, TransportResult};
use base_builder_core::{
    BuilderConfig, MempoolFlag, ReplicaApiExtension, ReplicaApiExtensionArgs,
    ReplicaApiExtensionConfig,
    test_utils::{
        ChainDriver, Ipc, LocalInstance, LocalInstanceBuilder, builder_signer, default_node_config,
        funded_signer, get_available_port, validity_expiry,
    },
};
use base_mempool::Status;
use base_mempool_actor::{Mempool, MempoolMode};
use base_mempool_check::ValiditySignatureMode;
use base_mempool_ingress::{Ingress, IngressConfig, IngressHandle, Limits};
use base_mempool_rpc::{
    ReplicaTx, SubmitError, TransactionValidity, ValidityOperator, ValidityPredicate,
};
use base_txpool_rpc::{SendRawTransactionValidityOptions, TxPoolRpcConfig, TxPoolRpcExtension};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::watch,
};
use url::Url;

/// One replica: a local node whose new mempool is on, with its replica RPC and the pending reads
/// on HTTP.
struct Node {
    // Keeps the node running.
    _instance: LocalInstance,
    driver: ChainDriver<Ipc>,
    pool: Mempool,
    leader: Arc<AtomicBool>,
    port: u16,
}

impl Node {
    /// Starts a replica that reloads from `replicas`, has built a block, and so has reloaded.
    async fn start(replicas: Vec<Url>, leader: bool) -> eyre::Result<Self> {
        let port = get_available_port();
        let mut node = default_node_config();
        node.rpc.http = true;
        node.rpc.http_addr = Ipv4Addr::LOCALHOST.into();
        node.rpc.http_port = port;
        let config = BuilderConfig::for_tests()
            .with_mempool_flag(MempoolFlag::On)
            .with_mempool_replicas(replicas);
        let leader = Arc::new(AtomicBool::new(leader));
        let api = ReplicaApiExtensionArgs::from(ReplicaApiExtensionConfig::default())
            .with_mempool(Arc::clone(&config.mempool))
            .with_leader(Arc::clone(&leader));
        let reads = TxPoolRpcConfig { mempool: Arc::clone(&config.mempool), ..Default::default() };
        let instance = LocalInstanceBuilder::new(config)
            .with_node_config(node)
            .install_ext::<ReplicaApiExtension>(api)
            .install_ext::<TxPoolRpcExtension>(reads)
            .build()
            .await?;
        let Some(MempoolMode::On(pool)) = instance.builder_config().mempool.get() else {
            panic!("the payload service starts the mempool");
        };
        let pool = pool.clone();
        let driver = instance.driver().await?;
        driver.build_new_block().await?;
        eventually("the pool reloads", || pool.is_reloaded()).await;
        Ok(Self { _instance: instance, driver, pool, leader, port })
    }

    fn url(&self) -> Url {
        url(self.port)
    }

    /// The status `self` holds the transaction `hash` in, if it holds it.
    fn status(&self, hash: &TxHash) -> Option<Status> {
        self.pool.get(hash).map(|record| record.status)
    }
}

/// A TCP relay to a local port that the test can cut: while cut, it closes every connection and
/// refuses new ones, as a network partition would.
struct Relay {
    url: Url,
    cut: watch::Sender<bool>,
}

impl Relay {
    async fn start(upstream: u16) -> eyre::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let url = url(listener.local_addr()?.port());
        let (cut, watch) = watch::channel(false);
        tokio::spawn(async move {
            while let Ok((inbound, _)) = listener.accept().await {
                if *watch.borrow() {
                    continue;
                }
                let Ok(outbound) = TcpStream::connect((Ipv4Addr::LOCALHOST, upstream)).await else {
                    continue;
                };
                let (inbound_read, inbound_write) = inbound.into_split();
                let (outbound_read, outbound_write) = outbound.into_split();
                tokio::spawn(Self::pipe(inbound_read, outbound_write, watch.clone()));
                tokio::spawn(Self::pipe(outbound_read, inbound_write, watch.clone()));
            }
        });
        Ok(Self { url, cut })
    }

    /// Returns once the relay is cut.
    async fn cut_off(cut: &mut watch::Receiver<bool>) {
        let _ = cut.wait_for(|cut| *cut).await;
    }

    /// Copies `from` to `to` until either closes or the relay is cut.
    async fn pipe(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, mut cut: watch::Receiver<bool>) {
        let mut buf = vec![0; 64 * 1024];
        loop {
            tokio::select! {
                () = Self::cut_off(&mut cut) => return,
                read = from.read(&mut buf) => match read {
                    Ok(0) | Err(_) => return,
                    Ok(len) => if to.write_all(&buf[..len]).await.is_err() {
                        return;
                    },
                },
            }
        }
    }
}

fn url(port: u16) -> Url {
    format!("http://127.0.0.1:{port}").parse().expect("a valid URL")
}

/// Starts an ingress for the chain `driver` runs, with `sequencers`, and a client to it.
async fn ingress(
    driver: &ChainDriver<Ipc>,
    sequencers: Vec<Url>,
    outbox_bytes: usize,
) -> eyre::Result<(IngressHandle, RpcClient)> {
    let config = IngressConfig {
        chain_id: driver.provider().get_chain_id().await?,
        listen: (Ipv4Addr::LOCALHOST, 0).into(),
        sequencers,
        shadow_builders: Vec::new(),
        signature_mode: ValiditySignatureMode::VerifyIfPresent,
        limits: Limits {
            request: Duration::from_secs(1),
            ping: Duration::from_millis(100),
            outbox_bytes,
        },
    };
    let ingress = Ingress::start(config).await?;
    let client = RpcClient::builder().http(url(ingress.local_addr().port()));
    Ok((ingress, client))
}

/// A transfer from `signer` with `nonce`, signed and encoded.
async fn transfer(driver: &ChainDriver<Ipc>, signer: &PrivateKeySigner, nonce: u64) -> Bytes {
    driver
        .create_transaction()
        .with_signer(signer)
        .with_nonce(nonce)
        .build()
        .await
        .encoded_2718()
        .into()
}

async fn send(client: &RpcClient, raw: &Bytes) -> TransportResult<TxHash> {
    client.request("eth_sendRawTransaction", (raw,)).await
}

async fn send_validity(
    client: &RpcClient,
    raw: &Bytes,
    validity: Vec<ValidityPredicate>,
) -> TransportResult<TxHash> {
    let options = SendRawTransactionValidityOptions { validity, validity_signature: None };
    client.request("base_sendRawTransactionValidity", (raw, options)).await
}

/// The code and the `data` of an answer that is not the hash.
fn refusal(result: TransportResult<TxHash>) -> (i64, Value) {
    let error = result.expect_err("a refusal");
    let RpcError::<TransportErrorKind>::ErrorResp(error) = error else {
        panic!("expected a JSON-RPC error, got {error}");
    };
    let data = serde_json::from_str(error.data.expect("a refusal carries data").get());
    (error.code, data.expect("JSON data"))
}

fn hash(raw: &Bytes) -> TxHash {
    alloy_primitives::keccak256(raw)
}

/// Waits up to 15 seconds for `done`.
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..150 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting until {what}");
}

/// The leader's verdict answers the user, and both replicas hold what it holds: the leader builds
/// it, the pending reads through the ingress count it, and what the leader refuses, or the
/// ingress refuses on its own, no replica holds.
#[tokio::test]
async fn the_leaders_verdict_answers_and_both_copies_hold_what_it_holds() -> eyre::Result<()> {
    let a = Node::start(Vec::new(), true).await?;
    let b = Node::start(vec![a.url()], false).await?;
    let (ingress, client) =
        ingress(&a.driver, vec![a.url(), b.url()], Limits::DEFAULT.outbox_bytes).await?;
    let alice = funded_signer();

    // Two Ready transfers and one behind a nonce gap.
    let txs = [
        transfer(&a.driver, &alice, 0).await,
        transfer(&a.driver, &alice, 1).await,
        transfer(&a.driver, &alice, 3).await,
    ];
    for raw in &txs {
        assert_eq!(send(&client, raw).await?, hash(raw), "held: the answer is the hash");
    }
    let held = [Some(Status::Ready), Some(Status::Ready), Some(Status::Parked)];
    assert_eq!(txs.each_ref().map(|raw| a.status(&hash(raw))), held, "A, the leader, holds them");
    eventually("B holds them", || txs.iter().all(|raw| b.status(&hash(raw)).is_some())).await;
    assert_eq!(txs.each_ref().map(|raw| b.status(&hash(raw))), held, "B holds them as A does");

    // The pending count stops at the gap; reads go to the leader.
    let count = |tag: &'static str| {
        client.request::<_, U256>("eth_getTransactionCount", (alice.address(), tag))
    };
    assert_eq!(count("pending").await?, U256::from(2));
    assert_eq!(count("latest").await?, U256::ZERO);

    // A flag high in the storage word is unset. Both replicas must keep the transaction.
    let bob = builder_signer();
    let unmet = ValidityPredicate::Storage {
        address: Address::repeat_byte(0xc0),
        slot: U256::ZERO,
        mask: U256::from(1) << 255,
        op: ValidityOperator::Equal,
        value: U256::from(1) << 255,
    };
    let expiry = validity_expiry(a.driver.provider().get_block_number().await?);
    let parked = transfer(&a.driver, &bob, 0).await;
    assert_eq!(send_validity(&client, &parked, vec![unmet, expiry.clone()]).await?, hash(&parked));
    assert_eq!(a.status(&hash(&parked)), Some(Status::Parked));
    eventually("B parks it", || b.status(&hash(&parked)) == Some(Status::Parked)).await;

    // The ingress refuses a predicate no block can meet before any replica sees it.
    let flashblock =
        ValidityPredicate::FlashblockIndex { op: ValidityOperator::Equal, value: U256::ZERO };
    let refused = transfer(&a.driver, &bob, 1).await;
    let (code, data) = refusal(send_validity(&client, &refused, vec![flashblock, expiry]).await);
    assert_eq!(code, i64::from(SubmitError::INVALID_PARAMS));
    assert_eq!(data, json!({ "reason": "flashblockIndexUnsupported", "index": 0 }));

    // The leader refuses a sender that cannot pay, with the account, its balance and the cost.
    let broke = PrivateKeySigner::random();
    let unfunded = transfer(&a.driver, &broke, 0).await;
    let (code, data) = refusal(send(&client, &unfunded).await);
    assert_eq!(code, i64::from(SubmitError::REJECTED));
    assert_eq!(data["reason"], "insufficientFunds");
    assert_eq!(data["account"], json!(broke.address()));
    assert_eq!(data["balance"], "0x0");

    let block = a.driver.build_new_block().await?;
    let included: Vec<TxHash> = block.transactions.hashes().collect();
    assert!(txs[..2].iter().all(|raw| included.contains(&hash(raw))), "A builds the Ready ones");
    // B has answered every batch sent before the block, so neither refusal reached a pool.
    for raw in [&refused, &unfunded] {
        assert_eq!((a.status(&hash(raw)), b.status(&hash(raw))), (None, None));
    }
    ingress.stop().await;
    Ok(())
}

/// When the leader changes, the answer moves with it: with no replica leading the user hears
/// `unknown` while reads still go to the last leader, then the new leader answers, a resubmission
/// of the same bytes included.
#[tokio::test]
async fn the_answer_follows_the_leader() -> eyre::Result<()> {
    let a = Node::start(Vec::new(), true).await?;
    let b = Node::start(vec![a.url()], false).await?;
    let (ingress, client) =
        ingress(&a.driver, vec![a.url(), b.url()], Limits::DEFAULT.outbox_bytes).await?;
    let alice = funded_signer();
    let pending =
        || client.request::<_, U256>("eth_getTransactionCount", (alice.address(), "pending"));

    // A ping makes A the leader reads go to.
    for _ in 0..150 {
        if pending().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The handover: A no longer leads, B does not lead yet.
    a.leader.store(false, Ordering::Relaxed);
    let first = transfer(&a.driver, &alice, 0).await;
    assert_eq!(
        refusal(send(&client, &first).await),
        (i64::from(SubmitError::UNKNOWN), json!({ "status": "unknown", "reason": "noLeader" }))
    );
    assert_eq!(pending().await?, U256::from(1), "reads still go to A, which holds it");

    assert_eq!(b.status(&hash(&first)), Some(Status::Ready), "B held it before promotion");
    b.leader.store(true, Ordering::Relaxed);
    assert_eq!(send(&client, &first).await?, hash(&first), "B answers for what it holds");
    let second = transfer(&a.driver, &alice, 1).await;
    assert_eq!(send(&client, &second).await?, hash(&second));

    let block = b.driver.build_new_block().await?;
    let included: Vec<TxHash> = block.transactions.hashes().collect();
    assert!(included.contains(&hash(&first)) && included.contains(&hash(&second)), "B builds both");
    ingress.stop().await;
    Ok(())
}

/// A replica cut off from the ingress misses what its outbox cannot hold. Once it is reachable
/// again, the next call tells it of the gap, and it reloads what it missed from its replica.
#[tokio::test]
async fn a_cut_replica_reloads_what_it_missed() -> eyre::Result<()> {
    let a = Node::start(Vec::new(), true).await?;
    let b = Node::start(vec![a.url()], false).await?;
    let relay = Relay::start(b.port).await?;
    let alice = funded_signer();
    let txs: Vec<Bytes> = {
        let mut txs = Vec::new();
        // As many as one sender may have pooled, the node's default.
        for nonce in 0..16 {
            txs.push(transfer(&a.driver, &alice, nonce).await);
        }
        txs
    };
    // Room for 8 of them in each outbox, counted as the replicas get them.
    let wire = ReplicaTx {
        sender: alice.address(),
        raw: txs[0].clone(),
        validity: TransactionValidity::default(),
    };
    let outbox_bytes = 8 * serde_json::to_string(&wire)?.len();
    let (ingress, client) =
        ingress(&a.driver, vec![a.url(), relay.url.clone()], outbox_bytes).await?;

    relay.cut.send_replace(true);
    for raw in &txs {
        assert_eq!(send(&client, raw).await?, hash(raw), "A answers");
    }
    assert!(txs.iter().all(|raw| a.status(&hash(raw)) == Some(Status::Ready)));
    assert!(txs.iter().all(|raw| b.status(&hash(raw)).is_none()), "B is cut off");

    // At most 8 reach B from its outbox; the rest only through a reload from A.
    relay.cut.send_replace(false);
    eventually("B holds all 16", || {
        txs.iter().all(|raw| b.status(&hash(raw)) == Some(Status::Ready))
    })
    .await;
    ingress.stop().await;
    Ok(())
}

/// An ingress restarted after it lost transactions for a cut replica tells it of a gap in its first
/// call, as it cannot know what the stopped ingress lost. The replica then reloads what it missed
/// from its replica.
#[tokio::test]
async fn a_restarted_ingress_tells_each_replica_of_a_gap() -> eyre::Result<()> {
    let a = Node::start(Vec::new(), true).await?;
    let b = Node::start(vec![a.url()], false).await?;
    let relay = Relay::start(b.port).await?;
    let alice = funded_signer();
    let mut txs = Vec::new();
    for nonce in 0..4 {
        txs.push(transfer(&a.driver, &alice, nonce).await);
    }
    let sequencers = vec![a.url(), relay.url.clone()];

    relay.cut.send_replace(true);
    let (stopped, client) =
        ingress(&a.driver, sequencers.clone(), Limits::DEFAULT.outbox_bytes).await?;
    for raw in &txs {
        assert_eq!(send(&client, raw).await?, hash(raw), "A answers");
    }
    assert!(txs.iter().all(|raw| a.status(&hash(raw)) == Some(Status::Ready)));
    // Every call to B fails while it is cut off, and the gap they leave stops with the ingress.
    stopped.stop().await;
    assert!(txs.iter().all(|raw| b.status(&hash(raw)).is_none()), "B is cut off");

    let (restarted, _client) = ingress(&a.driver, sequencers, Limits::DEFAULT.outbox_bytes).await?;
    relay.cut.send_replace(false);
    eventually("B holds what the stopped ingress lost", || {
        txs.iter().all(|raw| b.status(&hash(raw)) == Some(Status::Ready))
    })
    .await;
    restarted.stop().await;
    Ok(())
}
