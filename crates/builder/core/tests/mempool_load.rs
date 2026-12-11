//! A starting replica reloads the other replicas' pools. It admits the pool of every replica that
//! serves it, page by page, skipping one that does not, and only then serves its own, so a starting
//! replica never reloads another starting one. It admits a page once its head reaches the block the
//! replica served it at. A reloaded replica reloads when a gap is reported to it, at most once per
//! cooldown, and reloads a replica that did not serve again after the cooldown.

use core::{net::Ipv4Addr, time::Duration};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, TxHash, U256, keccak256};
use alloy_provider::Provider;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionArgs, BuilderApiExtensionConfig, BuilderConfig,
    MempoolFlag, MempoolReloader,
    test_utils::{
        ChainDriver, Ipc, LocalInstance, LocalInstanceBuilder, builder_signer, default_node_config,
        funded_signer, get_available_port, validity_expiry,
    },
};
use base_mempool::Status;
use base_mempool_actor::{Mempool, MempoolMode};
use base_mempool_rpc::{
    InsertResponse, MempoolPage, TransactionValidity, ValidatedTransaction, ValidityOperator,
    ValidityPredicate, WireVerdict,
};
use jsonrpsee::{
    RpcModule,
    server::{Server, ServerHandle},
    types::ErrorObjectOwned,
};
use url::Url;

/// A node whose new mempool is on and reloads from `replicas`, with its builder RPC also on HTTP at
/// `http_port` when given.
async fn replica(
    replicas: Vec<Url>,
    http_port: Option<u16>,
) -> eyre::Result<(LocalInstance, Mempool)> {
    let mut node = default_node_config();
    if let Some(port) = http_port {
        node.rpc.http = true;
        node.rpc.http_addr = Ipv4Addr::LOCALHOST.into();
        node.rpc.http_port = port;
    }
    let config = BuilderConfig::for_tests()
        .with_mempool_flag(MempoolFlag::On)
        .with_mempool_replicas(replicas);
    let rpc = BuilderApiExtensionArgs::from(BuilderApiExtensionConfig::default())
        .with_mempool(Arc::clone(&config.mempool));
    let instance = LocalInstanceBuilder::new(config)
        .with_node_config(node)
        .install_ext::<BuilderApiExtension>(rpc)
        .build()
        .await?;
    let Some(MempoolMode::On(mempool)) = instance.builder_config().mempool.get() else {
        panic!("the payload service starts the mempool");
    };
    let mempool = mempool.clone();
    Ok((instance, mempool))
}

/// A transfer from `signer` with `nonce` and `validity`, as the ingress sends it.
async fn wire(
    driver: &ChainDriver<Ipc>,
    signer: &PrivateKeySigner,
    nonce: u64,
    validity: Vec<ValidityPredicate>,
) -> ValidatedTransaction {
    let tx = driver.create_transaction().with_signer(signer).with_nonce(nonce).build().await;
    ValidatedTransaction {
        sender: tx.signer(),
        raw: tx.encoded_2718().into(),
        validity: TransactionValidity { validity, validity_signature: None },
    }
}

/// The builder RPC of the replica listening on `port`.
fn replica_url(port: u16) -> eyre::Result<Url> {
    Ok(format!("http://127.0.0.1:{port}").parse()?)
}

/// The status in `pool` of each of `txs`, `None` where the pool does not hold it.
fn statuses(pool: &Mempool, txs: &[ValidatedTransaction]) -> Vec<Option<Status>> {
    txs.iter().map(|tx| pool.get(&keccak256(&tx.raw)).map(|record| record.status)).collect()
}

async fn page(driver: &ChainDriver<Ipc>) -> eyre::Result<MempoolPage> {
    Ok(driver.provider().raw_request("base_mempoolPage".into(), (None::<TxHash>,)).await?)
}

/// Inserts `txs` as one batch, and returns whether the mempool holds each.
async fn holds(driver: &ChainDriver<Ipc>, txs: &[ValidatedTransaction]) -> eyre::Result<bool> {
    let response: InsertResponse = driver
        .provider()
        .raw_request("base_insertValidatedTransactionsV2".into(), (txs, false))
        .await?;
    Ok(response.verdicts.iter().all(|verdict| *verdict == WireVerdict::Held))
}

/// Waits up to 10 seconds for `pool` to be reloaded.
async fn wait_reloaded(pool: &Mempool) {
    for _ in 0..100 {
        if pool.is_reloaded() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the pool did not reload");
}

#[tokio::test]
async fn a_starting_replica_reloads_the_others() -> eyre::Result<()> {
    let port = get_available_port();
    let (a, a_pool) = replica(Vec::new(), Some(port)).await?;
    let a_driver = a.driver().await?;
    a_driver.build_new_block().await?;
    // Two Ready transactions, one behind a nonce gap, one waiting on a storage condition.
    let (alice, bob) = (funded_signer(), builder_signer());
    let unmet = ValidityPredicate::Storage {
        address: Address::repeat_byte(0xc0),
        slot: U256::ZERO,
        mask: U256::MAX,
        op: ValidityOperator::Equal,
        value: U256::from(1),
    };
    let expiry = validity_expiry(a_driver.provider().get_block_number().await?);
    let txs = vec![
        wire(&a_driver, &alice, 0, Vec::new()).await,
        wire(&a_driver, &alice, 1, Vec::new()).await,
        wire(&a_driver, &alice, 3, Vec::new()).await,
        wire(&a_driver, &bob, 0, vec![unmet, expiry]).await,
    ];
    assert!(holds(&a_driver, &txs).await?, "A holds each");
    let hashes: Vec<TxHash> = txs.iter().map(|tx| keccak256(&tx.raw)).collect();
    let held =
        vec![Some(Status::Ready), Some(Status::Ready), Some(Status::Parked), Some(Status::Parked)];
    assert_eq!(statuses(&a_pool, &txs), held);
    assert!(a_pool.is_reloaded(), "a replica with no other replica has nothing to reload");

    let (b, b_pool) =
        replica(vec![replica_url(get_available_port())?, replica_url(port)?], None).await?;
    let b_driver = b.driver().await?;
    // B reloads once its head reaches A's, and skips the replica that does not answer.
    b_driver.build_new_block().await?;
    wait_reloaded(&b_pool).await;
    assert_eq!(statuses(&b_pool, &txs), held, "B holds what A holds, as A holds it");
    assert_eq!(b_pool.len(), txs.len());
    assert_eq!(page(&b_driver).await?.txs.len(), txs.len(), "B now serves its pool");
    assert!(holds(&b_driver, &txs[..1]).await?, "live traffic: a duplicate is held");

    let block = b_driver.build_new_block().await?;
    let included: Vec<TxHash> = block.transactions.hashes().collect();
    assert!(hashes[..2].iter().all(|hash| included.contains(hash)), "B builds what it reloaded");
    Ok(())
}

/// A reloader asks every replica, page by page, and skips one that does not serve: the pool ends
/// with the union of what the serving replicas hold.
#[tokio::test]
async fn a_reloader_pages_every_replica_that_serves() -> eyre::Result<()> {
    let (a_port, d_port) = (get_available_port(), get_available_port());
    let (a, _) = replica(Vec::new(), Some(a_port)).await?;
    let a_driver = a.driver().await?;
    a_driver.build_new_block().await?;
    let (d, _) = replica(Vec::new(), Some(d_port)).await?;
    let d_driver = d.driver().await?;
    let (target, pool) = replica(Vec::new(), None).await?;
    target.driver().await?.build_new_block().await?;

    // D holds the nonce A misses.
    let (alice, bob) = (funded_signer(), builder_signer());
    let on_a = vec![
        wire(&a_driver, &alice, 0, Vec::new()).await,
        wire(&a_driver, &alice, 1, Vec::new()).await,
        wire(&a_driver, &alice, 3, Vec::new()).await,
        wire(&a_driver, &bob, 0, Vec::new()).await,
    ];
    let on_d = vec![wire(&d_driver, &alice, 2, Vec::new()).await];
    assert!(holds(&a_driver, &on_a).await?, "A holds each");
    assert!(holds(&d_driver, &on_d).await?, "D holds it");
    let reload = |replicas: Vec<Url>| {
        let checks = BuilderApiExtensionConfig::default();
        let reloader = MempoolReloader {
            mempool: pool.clone(),
            replicas,
            checks,
            cooldown: MempoolReloader::RELOAD_COOLDOWN,
        };
        async move {
            tokio::time::timeout(Duration::from_secs(30), reloader.reload(&reloader.replicas)).await
        }
    };

    let silent = replica_url(get_available_port())?;
    let failed = reload(vec![silent.clone(), replica_url(a_port)?]).await?;
    assert_eq!(failed, vec![silent], "the silent replica did not serve");
    let ready = Some(Status::Ready);
    assert_eq!(statuses(&pool, &on_a), vec![ready, ready, Some(Status::Parked), ready]);
    assert_eq!(statuses(&pool, &on_d), vec![None]);

    assert!(reload(vec![replica_url(a_port)?, replica_url(d_port)?]).await?.is_empty());
    assert_eq!(statuses(&pool, &on_d), vec![ready], "a replica after one that served is asked too");
    assert_eq!(statuses(&pool, &on_a), vec![ready; 4], "the union fills alice's gap");
    Ok(())
}

/// A replica that serves `txs` as one page at head `head`, counting its requests, after failing
/// the first `fails` of them.
struct FakeReplica {
    url: Url,
    requests: Arc<AtomicUsize>,
    _server: ServerHandle,
}

impl FakeReplica {
    async fn start(txs: Vec<ValidatedTransaction>, head: u64, fails: usize) -> eyre::Result<Self> {
        let requests = Arc::new(AtomicUsize::new(0));
        let mut module = RpcModule::new((Arc::clone(&requests), txs));
        module.register_method("base_mempoolPage", move |_, replica, _| {
            if replica.0.fetch_add(1, Ordering::SeqCst) < fails {
                return Err(ErrorObjectOwned::owned(-32000, "unavailable", None::<()>));
            }
            Ok(MempoolPage { txs: replica.1.clone(), next: None, head })
        })?;
        let server = Server::builder().build("127.0.0.1:0").await?;
        let url = format!("http://{}", server.local_addr()?).parse()?;
        Ok(Self { url, requests, _server: server.start(module) })
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// The replicas that did not serve a reload are reloaded after the cooldown, unasked, and only
/// they: a replica that served is not paged again until a reload is asked for.
#[tokio::test]
async fn a_replica_that_did_not_serve_is_reloaded_alone() -> eyre::Result<()> {
    let (target, pool) = replica(Vec::new(), None).await?;
    let driver = target.driver().await?;
    driver.build_new_block().await?;
    let missed = vec![wire(&driver, &funded_signer(), 0, Vec::new()).await];
    let (serving, flaky) = (
        FakeReplica::start(Vec::new(), 0, 0).await?,
        FakeReplica::start(missed.clone(), 0, 1).await?,
    );
    let cooldown = Duration::from_millis(500);
    let reloader = MempoolReloader {
        mempool: pool.clone(),
        replicas: vec![serving.url.clone(), flaky.url.clone()],
        checks: BuilderApiExtensionConfig::default(),
        cooldown,
    };
    let started = Instant::now();
    let reloads = tokio::spawn(reloader.run());
    for _ in 0..100 {
        if pool.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        statuses(&pool, &missed),
        vec![Some(Status::Ready)],
        "reloaded from the flaky replica"
    );
    assert!(started.elapsed() >= cooldown, "the second request waited for the cooldown");
    tokio::time::sleep(2 * cooldown).await;
    reloads.abort();
    assert_eq!(
        (serving.requests(), flaky.requests()),
        (1, 2),
        "only the failed replica is asked again"
    );
    Ok(())
}

/// A replica behind the head another replica served its pool at, as a restarted one importing the
/// chain is, admits the page only once its own head reaches that block: checked against an older
/// state, a transaction the replica's state funds or allows would be refused.
#[tokio::test]
async fn a_reload_waits_for_the_head_the_replica_served_it_at() -> eyre::Result<()> {
    let (target, pool) = replica(Vec::new(), None).await?;
    let driver = target.driver().await?;
    let txs = vec![wire(&driver, &funded_signer(), 0, Vec::new()).await];
    let replica = FakeReplica::start(txs.clone(), 2, 0).await?;
    let reloader = MempoolReloader {
        mempool: pool.clone(),
        replicas: vec![replica.url.clone()],
        checks: BuilderApiExtensionConfig::default(),
        cooldown: MempoolReloader::RELOAD_COOLDOWN,
    };
    let reload = tokio::spawn(async move { reloader.reload(&reloader.replicas).await });

    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(replica.requests(), 1, "the page was served");
    assert_eq!(statuses(&pool, &txs), vec![None], "nothing admitted at head 0");
    driver.build_new_block().await?;
    driver.build_new_block().await?;
    let failed = tokio::time::timeout(Duration::from_secs(10), reload).await??;
    assert!(failed.is_empty());
    assert_eq!(statuses(&pool, &txs), vec![Some(Status::Ready)], "admitted at head 2");
    Ok(())
}

/// A v2 call that reports a gap makes the replica reload the other replicas' pools, so it ends up
/// holding what it missed; another gap during the reload's cooldown waits for it to end.
#[tokio::test]
async fn a_reported_gap_reloads_the_other_pools_once_per_cooldown() -> eyre::Result<()> {
    let port = get_available_port();
    let (a, _) = replica(Vec::new(), Some(port)).await?;
    let a_driver = a.driver().await?;
    a_driver.build_new_block().await?;
    let (b, b_pool) = replica(vec![replica_url(port)?], None).await?;
    let b_driver = b.driver().await?;
    b_driver.build_new_block().await?;
    wait_reloaded(&b_pool).await;
    let gap = || async {
        let txs: Vec<ValidatedTransaction> = Vec::new();
        b_driver
            .provider()
            .raw_request::<_, InsertResponse>(
                "base_insertValidatedTransactionsV2".into(),
                (txs, true),
            )
            .await
    };

    let missed = vec![wire(&a_driver, &funded_signer(), 0, Vec::new()).await];
    assert!(holds(&a_driver, &missed).await?, "A holds it");
    assert_eq!(statuses(&b_pool, &missed), vec![None]);
    gap().await?;
    for _ in 0..100 {
        if b_pool.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(statuses(&b_pool, &missed), vec![Some(Status::Ready)], "B reloaded from A");

    let later = vec![wire(&a_driver, &builder_signer(), 0, Vec::new()).await];
    assert!(holds(&a_driver, &later).await?);
    gap().await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(statuses(&b_pool, &later), vec![None], "the next reload waits for the cooldown");
    Ok(())
}
