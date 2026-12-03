//! The new mempool on a running node. In shadow mode its head follows the node, each block it
//! converts agrees with the node's state, the node keeps building once it stopped, and it gets
//! the builder's inserts next to the node's own pool. Once on, it answers the inserts and the
//! node's own pool refuses every transaction.

use core::time::Duration;
use std::sync::{Arc, OnceLock};

use alloy_eips::{BlockNumHash, eip2718::Encodable2718};
use alloy_primitives::{Address, TxHash};
use alloy_provider::Provider;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionConfig, BuilderConfig, MempoolFlag,
    test_utils::{ChainDriver, ChainDriverExt, Ipc, LocalInstance, LocalInstanceBuilder, ONE_ETH},
};
use base_execution_txpool::{
    MAX_VALIDATED_INSERT_BATCH, TransactionValidity, ValidatedTransaction,
};
use base_mempool_actor::{ChainSource, Mempool, MempoolMode};
use base_mempool_check::Head;
use base_mempool_reth::RethChain;
use base_node_runner::{BaseNodeExtension, NodeHooks};
use serde_json::Value;

/// Hands the test the node's chain as the mempool reads it, once the node started.
#[derive(derive_more::Debug, Default, Clone)]
struct ChainProbe(#[debug(skip)] Arc<OnceLock<Arc<dyn ChainSource>>>);

impl BaseNodeExtension for ChainProbe {
    fn apply(self: Box<Self>, hooks: NodeHooks) -> NodeHooks {
        hooks.add_node_started_hook(move |node| {
            let chain: Arc<dyn ChainSource> = Arc::new(RethChain::new(node.provider)?);
            assert!(self.0.set(chain).is_ok(), "the node starts once");
            Ok(())
        })
    }
}

/// A node running the mempool as `flag` says, with the builder RPC, the mempool, and the
/// chain the mempool reads.
async fn instance(
    flag: MempoolFlag,
) -> eyre::Result<(LocalInstance, Mempool, Arc<dyn ChainSource>)> {
    let probe = ChainProbe::default();
    let config = BuilderConfig::for_tests().with_mempool_flag(flag);
    let rpc = BuilderApiExtensionConfig::default()
        .with_noop_metering()
        .with_mempool(Arc::clone(&config.mempool));
    let instance = LocalInstanceBuilder::new(config)
        .with_extension(Box::new(probe.clone()))
        .install_ext::<BuilderApiExtension>(rpc)
        .build()
        .await?;
    let mempool = match instance.builder_config().mempool.get() {
        Some(MempoolMode::Shadow(mempool) | MempoolMode::On(mempool)) => mempool.clone(),
        mode => panic!("the payload service starts the mempool, not {mode:?}"),
    };
    let chain = Arc::clone(probe.0.get().expect("the node started"));
    Ok((instance, mempool, chain))
}

async fn shadow_instance() -> eyre::Result<(LocalInstance, Mempool, Arc<dyn ChainSource>)> {
    instance(MempoolFlag::Shadow).await
}

/// A transfer from `signer` on chain `chain_id`, as the forwarding node sends it to builders.
async fn validated(
    driver: &ChainDriver<Ipc>,
    signer: &PrivateKeySigner,
    chain_id: u64,
) -> (TxHash, ValidatedTransaction<TransactionValidity>) {
    let tx = driver.create_transaction().with_signer(signer).with_chain_id(chain_id).build().await;
    let validated = ValidatedTransaction {
        sender: tx.signer(),
        raw: tx.encoded_2718().into(),
        metering: None,
        extensions: TransactionValidity::default(),
    };
    (tx.tx_hash(), validated)
}

/// Inserts `txs` as one batch, and returns each answer: `null`, or the error.
async fn insert(
    driver: &ChainDriver<Ipc>,
    txs: Vec<ValidatedTransaction<TransactionValidity>>,
) -> eyre::Result<Vec<Value>> {
    Ok(driver.provider().raw_request("base_insertValidatedTransactions".into(), (txs,)).await?)
}

/// The message of the error answering an insert.
fn message(answer: &Value) -> &str {
    answer["message"].as_str().unwrap_or_else(|| panic!("an error, not {answer}"))
}

/// Waits for the pool to apply the node's block `id`.
async fn reaches(mempool: &Mempool, id: BlockNumHash) -> bool {
    for _ in 0..500 {
        if mempool.head().id() == id {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn the_shadow_head_follows_the_node() -> eyre::Result<()> {
    let (instance, mempool, _) = shadow_instance().await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;

    for signer in &accounts {
        let tx = driver.create_transaction().with_signer(signer).send().await?;
        let block = driver.build_new_block().await?;
        assert!(block.transactions.hashes().any(|hash| hash == *tx.tx_hash()));
        let id = BlockNumHash::new(block.header.number, block.header.hash);
        assert!(reaches(&mempool, id).await, "the pool stays at {:?}", mempool.head().id());
    }
    Ok(())
}

/// Every block the pool converts gives the changes the node's state shows between the block's
/// parent and the block, and the head it reads from the block's L1 info is the head read from
/// the block's state.
#[tokio::test]
async fn converted_blocks_agree_with_the_node_state() -> eyre::Result<()> {
    let (instance, mempool, chain) = shadow_instance().await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(4, ONE_ETH).await?;
    for signer in &accounts {
        let mut sent = Vec::new();
        let next = driver.provider().get_transaction_count(signer.address()).await?;
        for nonce in next..next + 3 {
            let tx = driver.create_transaction().with_signer(signer).with_nonce(nonce);
            sent.push(*tx.with_to(Address::random()).send().await?.tx_hash());
        }
        let block = driver.build_new_block().await?;
        assert!(sent.iter().all(|sent| block.transactions.hashes().any(|hash| hash == *sent)));
    }

    let tip = driver.latest().await?.header.number;
    let mut checked = 0;
    for number in 1..=tip {
        let hash = driver.provider().get_block_by_number(number.into()).await?.unwrap().header.hash;
        let Some(block) = chain.block(hash) else { continue };
        let parent = chain.state(block.block().parent)?;
        let state = chain.state(hash)?;
        let changes = &block.block().changes;
        assert!(!changes.accounts.is_empty() && !changes.storage.is_empty(), "block {number}");
        for (address, change) in &changes.accounts {
            assert_eq!(parent.account(*address)?, change.before, "{address} before {number}");
            assert_eq!(state.account(*address)?, change.after, "{address} at {number}");
        }
        for (slot, change) in &changes.storage {
            assert_eq!(parent.storage(*slot)?, change.before, "{slot:?} before {number}");
            assert_eq!(state.storage(*slot)?, change.after, "{slot:?} at {number}");
        }
        let head = block.head();
        let read =
            Head::read(&*state, head.id(), head.timestamp_ms(), head.gas_limit(), head.upgrade())?;
        assert_eq!(read, *head, "head of block {number}");
        checked += 1;
    }
    assert!(chain.block(driver.latest().await?.header.hash).is_some(), "the tip is in memory");
    assert!(checked >= 2, "only {checked} blocks in memory");
    assert!(mempool.audit().expect("the pool runs").is_ok());
    Ok(())
}

#[tokio::test]
async fn the_node_keeps_building_once_the_shadow_pool_stopped() -> eyre::Result<()> {
    let (instance, mempool, _) = shadow_instance().await?;
    mempool.stop();
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;

    for signer in &accounts {
        let tx = driver.create_transaction().with_signer(signer).send().await?;
        let block = driver.build_new_block().await?;
        assert!(block.transactions.hashes().any(|hash| hash == *tx.tx_hash()));
    }
    assert!(mempool.audit().is_none(), "the pool stays stopped");
    Ok(())
}

#[tokio::test]
async fn the_mempool_is_off_by_default() -> eyre::Result<()> {
    let instance = LocalInstanceBuilder::new(BuilderConfig::for_tests()).build().await?;
    assert!(matches!(instance.builder_config().mempool.get(), Some(MempoolMode::Off)));
    Ok(())
}

#[tokio::test]
async fn once_on_the_mempool_answers_inserts() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(1, ONE_ETH).await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let (hash, tx) = validated(&driver, &accounts[0], chain_id).await;
    let (_, foreign) = validated(&driver, &accounts[0], chain_id + 1).await;

    driver
        .provider()
        .raw_request::<_, ()>("base_insertValidatedTransaction".into(), (tx.clone(),))
        .await?;
    assert!(mempool.get(&hash).is_some(), "the mempool holds what it accepted");

    let answers = insert(&driver, vec![tx.clone(), foreign]).await?;
    assert_eq!(answers[0], Value::Null, "a transaction the mempool holds is answered null");
    assert!(message(&answers[1]).contains("chain"), "a refusal gives its reason: {}", answers[1]);

    let oversized = insert(&driver, vec![tx.clone(); MAX_VALIDATED_INSERT_BATCH + 1]).await;
    assert!(oversized.is_err(), "a batch over the limit fails as a whole");

    let local = driver.provider().send_raw_transaction(&tx.raw).await;
    let error = local.expect_err("the node's own pool is closed").to_string();
    assert!(error.contains("this sequencer builds from the new mempool"), "{error}");
    Ok(())
}

#[tokio::test]
async fn in_shadow_both_pools_get_each_insert() -> eyre::Result<()> {
    let (instance, mempool, _) = shadow_instance().await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(1, ONE_ETH).await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let (hash, tx) = validated(&driver, &accounts[0], chain_id).await;
    let (foreign_hash, foreign) = validated(&driver, &accounts[0], chain_id + 1).await;

    let answers = insert(&driver, vec![tx, foreign]).await?;
    assert_eq!(answers[0], Value::Null, "the node's pool answers");
    message(&answers[1]);
    assert!(driver.provider().get_transaction_by_hash(hash).await?.is_some());

    let mut held = false;
    for _ in 0..500 {
        held = mempool.get(&hash).is_some();
        if held {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(held, "the mempool gets the insert too");
    assert!(mempool.get(&foreign_hash).is_none(), "and refuses what the node's pool refused");
    Ok(())
}
