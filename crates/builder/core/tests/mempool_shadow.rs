//! The shadow comparison on a running node, read from the node's metrics.

use core::time::Duration;
use std::sync::Arc;

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::TxHash;
use alloy_provider::Provider;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionConfig, BuilderConfig, MempoolFlag,
    test_utils::{ChainDriverExt, LocalInstanceBuilder, ONE_ETH},
};
use base_execution_txpool::{TransactionValidity, ValidatedTransaction};
use base_mempool::Status;
use base_mempool_actor::MempoolMode;
use reth_node_metrics::recorder::install_prometheus_recorder;
use serde_json::Value;

/// The value of `series` in the node's metrics, or zero if nothing was recorded in it.
fn metric(series: &str) -> f64 {
    let text = install_prometheus_recorder().handle().render();
    text.lines().find_map(|line| line.strip_prefix(series)?.trim().parse().ok()).unwrap_or_default()
}

/// Every pool transaction of a block the node's pool builds was Ready in the mempool's build
/// of the same block, and each build the mempool answered was timed.
#[tokio::test]
async fn in_shadow_the_block_includes_only_what_the_mempool_offered() -> eyre::Result<()> {
    let config = BuilderConfig::for_tests().with_mempool_flag(MempoolFlag::Shadow);
    let rpc = BuilderApiExtensionConfig::default()
        .with_noop_metering()
        .with_mempool(Arc::clone(&config.mempool));
    let instance =
        LocalInstanceBuilder::new(config).install_ext::<BuilderApiExtension>(rpc).build().await?;
    let Some(MempoolMode::Shadow(mempool)) = instance.builder_config().mempool.get().cloned()
    else {
        panic!("the payload service starts the shadow mempool");
    };
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;

    let mut hashes: Vec<TxHash> = Vec::new();
    let mut txs = Vec::new();
    for signer in &accounts {
        let tx = driver.create_transaction().with_signer(signer).build().await;
        hashes.push(tx.tx_hash());
        txs.push(ValidatedTransaction {
            sender: tx.signer(),
            raw: tx.encoded_2718().into(),
            metering: None,
            extensions: TransactionValidity::default(),
        });
    }
    let answers: Vec<Value> =
        driver.provider().raw_request("base_insertValidatedTransactions".into(), (txs,)).await?;
    assert!(answers.iter().all(Value::is_null), "the node's pool takes each: {answers:?}");
    for hash in &hashes {
        let mut ready = false;
        for _ in 0..500 {
            ready = mempool.get(hash).is_some_and(|record| record.status == Status::Ready);
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready, "the mempool holds {hash} Ready");
    }

    let block = driver.build_new_block().await?;
    assert!(hashes.iter().all(|hash| block.transactions.hashes().any(|tx| tx == *hash)));

    let offered = r#"reth_mempool_shadow_included{status="offered"}"#;
    for _ in 0..500 {
        if metric(offered) >= hashes.len() as f64 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(metric(offered) >= hashes.len() as f64);
    for missed in ["ready", "parked", "absent"] {
        let name = format!(r#"reth_mempool_shadow_included{{status="{missed}"}}"#);
        assert_eq!(metric(&name), 0.0, "{name}");
    }
    assert!(metric("reth_mempool_build_seconds_count") >= 1.0);
    Ok(())
}
