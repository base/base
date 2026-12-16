//! Integration tests for the builder's transaction pool handling.

use alloy_consensus::Transaction;
use alloy_primitives::Bytes;
use alloy_provider::Provider;
use base_builder_core::{
    BuilderConfig,
    test_utils::{
        BlockTransactionsExt, ChainDriverExt, ONE_ETH, default_node_config, setup_test_instance,
        setup_test_instance_with_node_config,
    },
};
use base_execution_chainspec::BaseChainSpec;
use reth_node_builder::NodeConfig;
use reth_node_core::args::TxPoolArgs;

#[tokio::test]
async fn pending_pool_limit() -> eyre::Result<()> {
    let node_config = NodeConfig::<BaseChainSpec> {
        txpool: TxPoolArgs { pending_max_count: 50, ..Default::default() },
        ..default_node_config()
    };
    let builder_config = BuilderConfig::for_tests();
    let rbuilder = setup_test_instance_with_node_config(builder_config, node_config).await?;
    let driver = rbuilder.driver().await?;
    let accounts = driver.fund_accounts(50, ONE_ETH).await?;

    // send 50 txs from different addrs
    let accs_no_priority = accounts.clone();
    let accs_with_priority = accounts.into_iter().take(10).collect::<Vec<_>>();

    for i in 0..50 {
        let acc_no_priority = accs_no_priority.get(i).unwrap();
        let _ = driver.create_transaction().with_signer(acc_no_priority).send().await?;
    }

    assert_eq!(
        rbuilder.pool().pending_count(),
        50,
        "Pending pool must contain at max 50 txs {:?}",
        rbuilder.pool().pending_count()
    );

    // Send 10 txs that should be included in the block
    let mut txs = Vec::new();
    for i in 0..10 {
        let acc_with_priority = accs_with_priority.get(i).unwrap();
        let tx = driver
            .create_transaction()
            .with_signer(acc_with_priority)
            .with_max_priority_fee_per_gas(10)
            .send()
            .await?;
        txs.push(*tx.tx_hash());
    }

    assert_eq!(
        rbuilder.pool().pending_count(),
        50,
        "Pending pool must contain at max 50 txs {:?}",
        rbuilder.pool().pending_count()
    );

    // After we try building block our reverting tx would be removed and other tx will move to queue pool
    let block = driver.build_new_block().await?;

    // Ensure that 10 extra txs got included
    assert!(block.includes(&txs));

    Ok(())
}

/// A full pending pool makes room for a transaction the next block can include by evicting one
/// the previous build could not fit.
#[tokio::test]
async fn full_pool_makes_room_from_a_transaction_the_builder_could_not_fit() -> eyre::Result<()> {
    let node_config = NodeConfig::<BaseChainSpec> {
        txpool: TxPoolArgs { pending_max_count: 2, ..Default::default() },
        ..default_node_config()
    };
    let rbuilder =
        setup_test_instance_with_node_config(BuilderConfig::for_tests(), node_config).await?;
    let driver = rbuilder.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    // A block DA budget with room for a plain transfer but not for incompressible calldata.
    let set_limit = driver
        .provider()
        .raw_request::<(i32, i32), bool>("miner_setMaxDASize".into(), (0, 150))
        .await?;
    assert!(set_limit, "miner_setMaxDASize should be executed successfully");
    let calldata: Bytes = (0..=u8::MAX).collect();
    let mut large = Vec::new();
    for account in &accounts[..2] {
        let tx = driver
            .create_transaction()
            .with_signer(account)
            .with_input(calldata.clone())
            .with_max_priority_fee_per_gas(50)
            .send()
            .await?;
        large.push(*tx.tx_hash());
    }
    let transfer = || driver.create_transaction().with_signer(&accounts[2]).send();
    let refused = transfer().await.expect_err("a full pool turns its lowest bidder away");
    assert!(refused.to_string().contains("txpool is full"), "{refused}");

    // The build skips both large transactions and reports them to the pool.
    let block = driver.build_new_block().await?;
    assert!(large.iter().all(|tx| !block.includes(tx)), "neither large transaction fits");
    let transfer = transfer().await?;
    let block = driver.build_new_block().await?;
    assert!(block.includes(transfer.tx_hash()), "the transfer is admitted and included");

    Ok(())
}

#[tokio::test]
async fn explicit_nonce_overrides_pending_nonce() -> eyre::Result<()> {
    let rbuilder = setup_test_instance().await?;
    let driver = rbuilder.driver().await?;

    let first = driver.create_transaction().with_nonce(0).build().await;
    let second = driver.create_transaction().with_nonce(1).build().await;

    assert_eq!((first.nonce(), second.nonce()), (0, 1));
    Ok(())
}
