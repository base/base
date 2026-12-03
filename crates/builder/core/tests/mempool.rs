//! The new mempool in shadow mode on a running node: its head follows the node, each block it
//! converts agrees with the node's state, and the node keeps building once it stopped.

use core::time::Duration;
use std::sync::{Arc, OnceLock};

use alloy_eips::BlockNumHash;
use alloy_primitives::Address;
use alloy_provider::Provider;
use base_builder_core::{
    BuilderConfig, MempoolFlag,
    test_utils::{ChainDriverExt, LocalInstance, LocalInstanceBuilder, ONE_ETH},
};
use base_mempool_actor::{ChainSource, Mempool, MempoolMode};
use base_mempool_check::Head;
use base_mempool_reth::RethChain;
use base_node_runner::{BaseNodeExtension, NodeHooks};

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

async fn shadow_instance() -> eyre::Result<(LocalInstance, Mempool, Arc<dyn ChainSource>)> {
    let probe = ChainProbe::default();
    let config = BuilderConfig::for_tests().with_mempool_flag(MempoolFlag::Shadow);
    let instance =
        LocalInstanceBuilder::new(config).with_extension(Box::new(probe.clone())).build().await?;
    let Some(MempoolMode::Shadow(mempool)) = instance.builder_config().mempool.get().cloned()
    else {
        panic!("the payload service starts the shadow mempool before the node runs");
    };
    let chain = Arc::clone(probe.0.get().expect("the node started"));
    Ok((instance, mempool, chain))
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
