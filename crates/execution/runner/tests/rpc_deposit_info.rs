//! Wire checks for deposit nonce and receipt version metadata on pending transactions.

use alloy_rpc_client::RpcClient;
use base_node_runner::test_utils::{L1_BLOCK_INFO_DEPOSIT_TX, TestHarness};
use rstest::rstest;
use serde_json::{Value, json};

async fn deposit(client: &RpcClient, full_block: bool, tag: &str) -> eyre::Result<Value> {
    Ok(if full_block {
        let block: Value = client.request("eth_getBlockByNumber", json!([tag, true])).await?;
        block["transactions"][0].clone()
    } else {
        client.request("eth_getTransactionByBlockNumberAndIndex", json!([tag, "0x0"])).await?
    })
}

#[rstest]
#[case::full_block(true)]
#[case::by_index(false)]
#[tokio::test]
async fn pending_deposit_matches_its_canonical_form(#[case] full_block: bool) -> eyre::Result<()> {
    let harness = TestHarness::builder().build().await?;
    let client = harness.rpc_client()?;
    let prepared = harness.prepare_unsafe_block(vec![L1_BLOCK_INFO_DEPOSIT_TX]).await?;

    let pending = deposit(&client, full_block, "pending").await?;
    assert_eq!(pending["blockHash"], json!(prepared.new_block_hash));

    harness.engine().update_forkchoice(prepared.parent_hash, prepared.new_block_hash, None).await?;
    harness.wait_for_header(prepared.new_block_hash, prepared.new_block_number).await?;
    let canonical = deposit(&client, full_block, "latest").await?;

    assert_eq!(canonical["depositReceiptVersion"], "0x1");
    assert!(canonical["nonce"].is_string());
    assert_eq!(pending, canonical);
    Ok(())
}
