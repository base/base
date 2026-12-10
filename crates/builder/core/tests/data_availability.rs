//! Integration tests for the builder's data-availability limits.

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::Address;
use alloy_provider::Provider;
use base_builder_core::test_utils::{
    BlockTransactionsExt, ChainDriverExt, ONE_ETH, TransactionBuilderExt, setup_test_instance,
};

/// This test ensures that the transaction size limit is respected and that a transaction
/// rejected by it is kept for later blocks. We will set limit to 1 byte and see that the builder
/// will not include any transactions, then lift the limit and see the same transaction included.
#[tokio::test]
async fn tx_size_limit() -> eyre::Result<()> {
    let rbuilder = setup_test_instance().await?;
    let driver = rbuilder.driver().await?;

    // Set (max_tx_da_size, max_block_da_size), with this case block won't fit any transaction
    let call = driver
        .provider()
        .raw_request::<(i32, i32), bool>("miner_setMaxDASize".into(), (1, 0))
        .await?;
    assert!(call, "miner_setMaxDASize should be executed successfully");

    let unfit_tx = driver.create_transaction().with_max_priority_fee_per_gas(50).send().await?;
    let block = driver.build_new_block().await?;

    // tx should not be included because we set the tx_size_limit to 1
    assert!(!block.includes(unfit_tx.tx_hash()), "transaction should not be included in the block");

    // The tx DA limit is a runtime throttle: once it is lifted, the transaction must still be
    // in the pool and get included.
    let call = driver
        .provider()
        .raw_request::<(i32, i32), bool>("miner_setMaxDASize".into(), (0, 0))
        .await?;
    assert!(call, "miner_setMaxDASize should be executed successfully");

    let block = driver.build_new_block().await?;
    assert!(
        block.includes(unfit_tx.tx_hash()),
        "transaction should be included once the tx DA limit is lifted"
    );

    Ok(())
}

/// This test ensures that the block size limit is respected.
/// We will set limit to 1 byte and see that the builder will not include any transactions.
#[tokio::test]
async fn block_size_limit() -> eyre::Result<()> {
    let rbuilder = setup_test_instance().await?;
    let driver = rbuilder.driver().await?;

    // Set block da size to be small, so it won't include tx
    let call = driver
        .provider()
        .raw_request::<(i32, i32), bool>("miner_setMaxDASize".into(), (0, 1))
        .await?;
    assert!(call, "miner_setMaxDASize should be executed successfully");

    let (unfit_tx, block) = driver.build_new_block_with_valid_transaction().await?;

    // tx should not be included because we set the tx_size_limit to 1
    assert!(!block.includes(&unfit_tx), "transaction should not be included in the block");

    Ok(())
}

/// This test ensures that block will fill up to the limit.
/// Size of each transaction is 100
/// We will set limit to 3 txs and see that the builder will include 3 transactions.
#[tokio::test]
async fn block_fill() -> eyre::Result<()> {
    let rbuilder = setup_test_instance().await?;
    let driver = rbuilder.driver().await?;

    // Set DA limit so only 3 user transactions can fit (each tx is ~100 bytes)
    // Limit = 100 * 3 = 300 bytes, so 3 txs fit and the 4th won't
    let call = driver
        .provider()
        .raw_request::<(i32, i32), bool>("miner_setMaxDASize".into(), (0, 100 * 3))
        .await?;
    assert!(call, "miner_setMaxDASize should be executed successfully");

    // Send transactions - some should fit within the DA limit and one should not
    let fit_tx_1 = driver.create_transaction().with_max_priority_fee_per_gas(50).send().await?;
    let fit_tx_2 = driver.create_transaction().with_max_priority_fee_per_gas(50).send().await?;
    let fit_tx_3 = driver.create_transaction().with_max_priority_fee_per_gas(50).send().await?;
    let unfit_tx_4 = driver.create_transaction().send().await?;

    let block = driver.build_new_block_with_current_timestamp(None).await?;

    // Only the transactions that fit within the block DA quota are included.
    assert!(block.includes(fit_tx_1.tx_hash()), "tx 1 should be in block");
    assert!(block.includes(fit_tx_2.tx_hash()), "tx 2 should be in block");
    assert!(block.includes(fit_tx_3.tx_hash()), "tx 3 should be in block");

    assert!(!block.includes(unfit_tx_4.tx_hash()), "tx 4 should not fit in block due to DA limit");
    assert!(
        driver.latest_full().await?.transactions.len() == 4,
        "deposit + 3 valid txs should be in the block"
    );

    Ok(())
}

/// This test ensures that the DA footprint limit (Jovian) is respected and the block fills
/// to the DA footprint limit. The DA footprint is calculated as:
/// `total_da_bytes_used` * `da_footprint_gas_scalar` (stored in `blob_gas_used`).
/// This must not exceed the block gas limit.
#[tokio::test]
async fn da_footprint_fills_to_limit() -> eyre::Result<()> {
    let rbuilder = setup_test_instance().await?;
    let driver = rbuilder.driver().await?;

    // DA footprint scalar from JOVIAN_DATA is 400
    // Set a constrained gas limit so DA footprint becomes the limiting factor
    //
    // - Gas limit: 400,000
    // - DA footprint scalar: 400
    // - Each user tx DA size: ~100 bytes
    // - DA footprint per tx: 100 bytes × 400 = 40,000
    // - Max DA bytes: 400,000 / 400 = 1,000 bytes
    //
    // With deposit tx overhead, approximately 9 user transactions can fit
    let gas_limit = 400_000u64;
    let call = driver
        .provider()
        .raw_request::<(u64,), bool>("miner_setGasLimit".into(), (gas_limit,))
        .await?;
    assert!(call, "miner_setGasLimit should be executed successfully");

    // Set DA size limit to be permissive (not the constraint)
    let call = driver
        .provider()
        .raw_request::<(i32, i32), bool>("miner_setMaxDASize".into(), (0, 100_000))
        .await?;
    assert!(call, "miner_setMaxDASize should be executed successfully");

    let mut tx_hashes = Vec::new();
    for _ in 0..12 {
        // Send more transactions to ensure some don't fit
        let tx = driver
            .create_transaction()
            .random_valid_transfer()
            .with_gas_limit(21000)
            .send()
            .await?;
        tx_hashes.push(*tx.tx_hash());
    }

    let block = driver.build_new_block_with_current_timestamp(None).await?;

    // Verify that blob_gas_used (DA footprint) is set and respects limits
    assert!(block.header.blob_gas_used.is_some(), "blob_gas_used should be set in Jovian");

    let blob_gas = block.header.blob_gas_used.unwrap();

    // The DA footprint must not exceed the block gas limit
    assert!(
        blob_gas == gas_limit,
        "DA footprint (blob_gas_used={blob_gas}) must not exceed block gas limit ({gas_limit})"
    );

    // Verify the block fills up to the DA footprint limit
    // With more capacity now (no builder tx), more txs can fit
    for (i, tx_hash) in tx_hashes.iter().enumerate().take(9) {
        assert!(block.includes(tx_hash), "tx {i} should be included in the block");
    }

    // Verify some txs don't fit due to DA footprint limit
    assert!(
        !block.includes(&tx_hashes[11]),
        "tx 11 should not fit in the block due to DA footprint limit"
    );

    Ok(())
}

/// A signed non-deposit transaction in the payload attributes counts against the DA footprint,
/// as the executor counts it: the pool fills only the room it leaves, and the payload builds.
#[tokio::test]
async fn da_footprint_counts_sequencer_transactions() -> eyre::Result<()> {
    // Gas limit 400,000 and scalar 400 (JOVIAN_DATA): 1,000 DA bytes, ten transfers of the
    // 100-byte floor. The sequencer's transfer takes one, the pool's fill the other nine.
    let gas_limit = 400_000u64;
    let rbuilder = setup_test_instance().await?;
    let driver = rbuilder.driver().await?;
    let accounts = driver.fund_accounts(13, ONE_ETH).await?;
    let driver = driver.with_gas_limit(gas_limit);

    let sequencer_tx = driver
        .create_transaction()
        .with_signer(&accounts[0])
        .with_to(Address::random())
        .with_value(1)
        .with_gas_limit(21_000)
        .build()
        .await;
    let mut pool_txs = Vec::new();
    for signer in &accounts[1..] {
        let tx = driver
            .create_transaction()
            .with_signer(signer)
            .random_valid_transfer()
            .with_gas_limit(21_000)
            .send()
            .await?;
        pool_txs.push(*tx.tx_hash());
    }

    let block = driver.build_new_block_with_txs(vec![sequencer_tx.encoded_2718().into()]).await?;

    assert!(block.includes(&sequencer_tx.tx_hash()), "the sequencer transaction is included");
    assert_eq!(block.header.blob_gas_used, Some(gas_limit), "the DA footprint is full");
    let included = pool_txs.iter().filter(|hash| block.includes(*hash)).count();
    assert_eq!(included, 9, "the pool fills the room the sequencer transaction leaves");
    Ok(())
}
