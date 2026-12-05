//! A starting copy loads its peers' pools. Once its node has caught up with the chain, it
//! admits the pool of every peer that serves it, page by page, skipping one that does not, and
//! only then serves its own, so a starting copy never loads another starting one.

use core::{net::Ipv4Addr, num::NonZeroUsize, time::Duration};
use std::sync::Arc;

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, TxHash, U256, keccak256};
use alloy_provider::Provider;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionConfig, BuilderConfig, MempoolFlag, MempoolLoader,
    test_utils::{
        ChainDriver, Ipc, LocalInstance, LocalInstanceBuilder, builder_signer, default_node_config,
        funded_signer, get_available_port,
    },
};
use base_execution_txpool::{
    MempoolSnapshot, TransactionValidity, ValidatedTransaction, ValidityOperator, ValidityPredicate,
};
use base_mempool::Status;
use base_mempool_actor::{Mempool, MempoolMode};
use serde_json::Value;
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
    let rpc = BuilderApiExtensionConfig::default()
        .with_noop_metering()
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

/// A transfer from `signer` with `nonce` and `validity`, as a forwarding node sends it.
async fn wire(
    driver: &ChainDriver<Ipc>,
    signer: &PrivateKeySigner,
    nonce: u64,
    validity: Vec<ValidityPredicate>,
) -> ValidatedTransaction<TransactionValidity> {
    let tx = driver.create_transaction().with_signer(signer).with_nonce(nonce).build().await;
    ValidatedTransaction {
        sender: tx.signer(),
        raw: tx.encoded_2718().into(),
        metering: None,
        extensions: TransactionValidity { validity, validity_signature: None },
    }
}

/// The builder RPC of the copy listening on `port`.
fn peer(port: u16) -> eyre::Result<Url> {
    Ok(format!("http://127.0.0.1:{port}").parse()?)
}

/// The status in `pool` of each of `txs`, `None` where the pool does not hold it.
fn statuses(
    pool: &Mempool,
    txs: &[ValidatedTransaction<TransactionValidity>],
) -> Vec<Option<Status>> {
    txs.iter().map(|tx| pool.get(&keccak256(&tx.raw)).map(|record| record.status)).collect()
}

async fn snapshot(driver: &ChainDriver<Ipc>) -> eyre::Result<MempoolSnapshot> {
    Ok(driver.provider().raw_request("base_mempoolSnapshot".into(), (None::<Address>, 10)).await?)
}

async fn insert(
    driver: &ChainDriver<Ipc>,
    txs: &[ValidatedTransaction<TransactionValidity>],
) -> eyre::Result<Vec<Value>> {
    Ok(driver.provider().raw_request("base_insertValidatedTransactions".into(), (txs,)).await?)
}

#[tokio::test]
async fn a_starting_copy_loads_its_peers_once_caught_up() -> eyre::Result<()> {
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
    let txs = vec![
        wire(&a_driver, &alice, 0, Vec::new()).await,
        wire(&a_driver, &alice, 1, Vec::new()).await,
        wire(&a_driver, &alice, 3, Vec::new()).await,
        wire(&a_driver, &bob, 0, vec![unmet]).await,
    ];
    assert!(insert(&a_driver, &txs).await?.iter().all(Value::is_null), "A holds each");
    let hashes: Vec<TxHash> = txs.iter().map(|tx| keccak256(&tx.raw)).collect();
    let held =
        vec![Some(Status::Ready), Some(Status::Ready), Some(Status::Parked), Some(Status::Parked)];
    assert_eq!(statuses(&a_pool, &txs), held);
    assert!(a_pool.is_loaded(), "a copy without peers has nothing to load");

    let (b, b_pool) = copy(vec![peer(get_available_port())?, peer(port)?], None).await?;
    let b_driver = b.driver().await?;
    // B's head is its genesis, long past: it waits for the chain, and serves nothing meanwhile.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!b_pool.is_loaded());
    assert!(snapshot(&b_driver).await.is_err(), "a copy that is not loaded serves nothing");

    b_driver.build_new_block().await?;
    for _ in 0..100 {
        if b_pool.is_loaded() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(b_pool.is_loaded(), "B loads once its head is current");
    assert_eq!(statuses(&b_pool, &txs), held, "B holds what A holds, as A holds it");
    assert_eq!(b_pool.len(), txs.len());
    assert_eq!(snapshot(&b_driver).await?.txs.len(), txs.len(), "B now serves its pool");
    assert!(insert(&b_driver, &txs[..1]).await?[0].is_null(), "live traffic: a duplicate is held");

    let block = b_driver.build_new_block().await?;
    let included: Vec<TxHash> = block.transactions.hashes().collect();
    assert!(hashes[..2].iter().all(|hash| included.contains(hash)), "B builds what it loaded");
    Ok(())
}

/// A loader asks every peer, page by page, and skips one that is not loaded yet: the pool ends
/// with the union of what the serving peers hold.
#[tokio::test]
async fn a_loader_pages_every_peer_that_serves() -> eyre::Result<()> {
    let (a_port, d_port) = (get_available_port(), get_available_port());
    let (a, _) = copy(Vec::new(), Some(a_port)).await?;
    let a_driver = a.driver().await?;
    a_driver.build_new_block().await?;
    // D waits for the chain before it loads, so it serves nothing until it builds a block.
    let (d, d_pool) = copy(vec![peer(get_available_port())?], Some(d_port)).await?;
    let d_driver = d.driver().await?;
    let (target, pool) = copy(Vec::new(), None).await?;
    target.driver().await?.build_new_block().await?;

    // A holds two senders, so pages of one transaction take two; D holds the nonce A misses.
    let (alice, bob) = (funded_signer(), builder_signer());
    let on_a = vec![
        wire(&a_driver, &alice, 0, Vec::new()).await,
        wire(&a_driver, &alice, 1, Vec::new()).await,
        wire(&a_driver, &alice, 3, Vec::new()).await,
        wire(&a_driver, &bob, 0, Vec::new()).await,
    ];
    let on_d = vec![wire(&d_driver, &alice, 2, Vec::new()).await];
    assert!(insert(&a_driver, &on_a).await?.iter().all(Value::is_null), "A holds each");
    assert!(insert(&d_driver, &on_d).await?.iter().all(Value::is_null), "D holds it");
    assert!(!d_pool.is_loaded());
    let load = |peers: Vec<Url>| {
        let checks = BuilderApiExtensionConfig::default();
        let loader =
            MempoolLoader { mempool: pool.clone(), peers, page: NonZeroUsize::MIN, checks };
        tokio::time::timeout(Duration::from_secs(30), loader.run())
    };

    load(vec![peer(d_port)?, peer(a_port)?]).await?;
    let ready = Some(Status::Ready);
    assert_eq!(statuses(&pool, &on_a), vec![ready, ready, Some(Status::Parked), ready]);
    assert_eq!(statuses(&pool, &on_d), vec![None], "D is not loaded, so it serves nothing");

    d_driver.build_new_block().await?;
    for _ in 0..100 {
        if d_pool.is_loaded() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(d_pool.is_loaded());
    load(vec![peer(a_port)?, peer(d_port)?]).await?;
    assert_eq!(statuses(&pool, &on_d), vec![ready], "a peer after one that served is asked too");
    assert_eq!(statuses(&pool, &on_a), vec![ready; 4], "the union fills alice's gap");
    Ok(())
}
