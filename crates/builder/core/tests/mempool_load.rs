//! A starting copy loads its peers' pools. It admits the pool of every peer that serves it,
//! page by page, skipping one that does not, and only then serves its own, so a starting copy
//! never loads another starting one. A loaded copy loads again when a gap is reported to it, at
//! most once per cooldown.

use core::{net::Ipv4Addr, time::Duration};
use std::sync::Arc;

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, TxHash, U256, keccak256};
use alloy_provider::Provider;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionArgs, BuilderApiExtensionConfig, BuilderConfig,
    MempoolFlag, MempoolLoader,
    test_utils::{
        ChainDriver, Ipc, LocalInstance, LocalInstanceBuilder, builder_signer, default_node_config,
        funded_signer, get_available_port, validity_expiry,
    },
};
use base_mempool::Status;
use base_mempool_actor::{Mempool, MempoolMode};
use base_mempool_rpc::{
    InsertResponse, MempoolSnapshot, TransactionValidity, ValidatedTransaction, ValidityOperator,
    ValidityPredicate, WireVerdict,
};
use url::Url;

/// A node whose new mempool is on and loads from `peers`, with its builder RPC also on HTTP at
/// `http_port` when given.
async fn copy(peers: Vec<Url>, http_port: Option<u16>) -> eyre::Result<(LocalInstance, Mempool)> {
    let mut node = default_node_config();
    if let Some(port) = http_port {
        node.rpc.http = true;
        node.rpc.http_addr = Ipv4Addr::LOCALHOST.into();
        node.rpc.http_port = port;
    }
    let config =
        BuilderConfig::for_tests().with_mempool_flag(MempoolFlag::On).with_mempool_peers(peers);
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

/// The builder RPC of the copy listening on `port`.
fn peer(port: u16) -> eyre::Result<Url> {
    Ok(format!("http://127.0.0.1:{port}").parse()?)
}

/// The status in `pool` of each of `txs`, `None` where the pool does not hold it.
fn statuses(pool: &Mempool, txs: &[ValidatedTransaction]) -> Vec<Option<Status>> {
    txs.iter().map(|tx| pool.get(&keccak256(&tx.raw)).map(|record| record.status)).collect()
}

async fn snapshot(driver: &ChainDriver<Ipc>) -> eyre::Result<MempoolSnapshot> {
    Ok(driver.provider().raw_request("base_mempoolSnapshot".into(), (None::<TxHash>,)).await?)
}

/// Inserts `txs` as one batch, and returns whether the mempool holds each.
async fn holds(driver: &ChainDriver<Ipc>, txs: &[ValidatedTransaction]) -> eyre::Result<bool> {
    let response: InsertResponse = driver
        .provider()
        .raw_request("base_insertValidatedTransactionsV2".into(), (txs, false))
        .await?;
    Ok(response.verdicts.iter().all(|verdict| *verdict == WireVerdict::Held))
}

/// Waits up to 10 seconds for `pool` to be loaded.
async fn wait_loaded(pool: &Mempool) {
    for _ in 0..100 {
        if pool.is_loaded() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the pool did not load");
}

#[tokio::test]
async fn a_starting_copy_loads_its_peers() -> eyre::Result<()> {
    let port = get_available_port();
    let (a, a_pool) = copy(Vec::new(), Some(port)).await?;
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
    assert!(a_pool.is_loaded(), "a copy without peers has nothing to load");

    let (b, b_pool) = copy(vec![peer(get_available_port())?, peer(port)?], None).await?;
    let b_driver = b.driver().await?;
    // B loads at its genesis and skips the peer that does not answer.
    wait_loaded(&b_pool).await;
    assert_eq!(statuses(&b_pool, &txs), held, "B holds what A holds, as A holds it");
    assert_eq!(b_pool.len(), txs.len());
    assert_eq!(snapshot(&b_driver).await?.txs.len(), txs.len(), "B now serves its pool");
    assert!(holds(&b_driver, &txs[..1]).await?, "live traffic: a duplicate is held");

    let block = b_driver.build_new_block().await?;
    let included: Vec<TxHash> = block.transactions.hashes().collect();
    assert!(hashes[..2].iter().all(|hash| included.contains(hash)), "B builds what it loaded");
    Ok(())
}

/// A loader asks every peer, page by page, and skips one that does not serve: the pool ends
/// with the union of what the serving peers hold.
#[tokio::test]
async fn a_loader_pages_every_peer_that_serves() -> eyre::Result<()> {
    let (a_port, d_port) = (get_available_port(), get_available_port());
    let (a, _) = copy(Vec::new(), Some(a_port)).await?;
    let a_driver = a.driver().await?;
    a_driver.build_new_block().await?;
    let (d, _) = copy(Vec::new(), Some(d_port)).await?;
    let d_driver = d.driver().await?;
    let (target, pool) = copy(Vec::new(), None).await?;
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
    let load = |peers: Vec<Url>| {
        let checks = BuilderApiExtensionConfig::default();
        let loader = MempoolLoader {
            mempool: pool.clone(),
            peers,
            checks,
            cooldown: MempoolLoader::RELOAD_COOLDOWN,
        };
        async move { tokio::time::timeout(Duration::from_secs(30), loader.load()).await }
    };

    let silent = peer(get_available_port())?;
    assert!(!load(vec![silent, peer(a_port)?]).await?, "the silent peer did not serve");
    let ready = Some(Status::Ready);
    assert_eq!(statuses(&pool, &on_a), vec![ready, ready, Some(Status::Parked), ready]);
    assert_eq!(statuses(&pool, &on_d), vec![None]);

    assert!(load(vec![peer(a_port)?, peer(d_port)?]).await?);
    assert_eq!(statuses(&pool, &on_d), vec![ready], "a peer after one that served is asked too");
    assert_eq!(statuses(&pool, &on_a), vec![ready; 4], "the union fills alice's gap");
    Ok(())
}

/// A load that a peer did not serve is done again after the cooldown, unasked, until every peer
/// serves: here one stays silent, and what A takes in after the first load still arrives.
#[tokio::test]
async fn a_load_a_peer_did_not_serve_is_done_again() -> eyre::Result<()> {
    let a_port = get_available_port();
    let (a, _) = copy(Vec::new(), Some(a_port)).await?;
    let a_driver = a.driver().await?;
    a_driver.build_new_block().await?;
    let (target, pool) = copy(Vec::new(), None).await?;
    target.driver().await?.build_new_block().await?;
    let loader = MempoolLoader {
        mempool: pool.clone(),
        peers: vec![peer(a_port)?, peer(get_available_port())?],
        checks: BuilderApiExtensionConfig::default(),
        cooldown: Duration::from_secs(1),
    };
    let reloads = tokio::spawn(loader.run());
    tokio::time::sleep(Duration::from_millis(500)).await;

    let missed = vec![wire(&a_driver, &funded_signer(), 0, Vec::new()).await];
    assert!(holds(&a_driver, &missed).await?, "A holds it");
    for _ in 0..100 {
        if pool.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    reloads.abort();
    assert_eq!(statuses(&pool, &missed), vec![Some(Status::Ready)], "loaded from A again");
    Ok(())
}

/// A v2 call that reports a gap makes the copy load its peers' pools again, so it ends up
/// holding what it missed; another gap during the reload's cooldown waits for it to end.
#[tokio::test]
async fn a_reported_gap_reloads_the_peers_pools_once_per_cooldown() -> eyre::Result<()> {
    let port = get_available_port();
    let (a, _) = copy(Vec::new(), Some(port)).await?;
    let a_driver = a.driver().await?;
    a_driver.build_new_block().await?;
    let (b, b_pool) = copy(vec![peer(port)?], None).await?;
    let b_driver = b.driver().await?;
    b_driver.build_new_block().await?;
    wait_loaded(&b_pool).await;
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
