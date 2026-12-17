//! End-to-end wire check that `eth_getLogs` over a pending range serves the executed pending block.

use std::sync::Arc;

use alloy_eips::Encodable2718;
use alloy_primitives::{B256, Bytes};
use alloy_rpc_client::RpcClient;
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::test_utils::{L1_BLOCK_INFO_DEPOSIT_TX, TestHarness};
use base_protocol::BaseTimeUpdateTx;
use base_test_utils::{Account, build_test_genesis};
use serde_json::{Value, json};

const BLOCK_ONE_MILLIS: u16 = 200;
const BLOCK_TWO_MILLIS: u16 = 400;

/// Returns initcode that emits a single `LOG1` with `B256::with_last_byte(tag)` and stops.
fn emit_topic_initcode(tag: u8) -> Bytes {
    // PUSH1 tag, PUSH1 0, PUSH1 0, LOG1, STOP
    Bytes::from(vec![0x60, tag, 0x60, 0x00, 0x60, 0x00, 0xa1, 0x00])
}

async fn request(client: &RpcClient, method: &'static str, params: Value) -> eyre::Result<Value> {
    Ok(client.request(method, params).await?)
}

fn receipt_logs_for_tx(receipts: &Value, tx_hash: &str) -> Vec<Value> {
    receipts
        .as_array()
        .expect("receipts response should be an array")
        .iter()
        .find(|receipt| receipt["transactionHash"] == tx_hash)
        .expect("transaction receipt should be present")["logs"]
        .as_array()
        .expect("receipt logs should be an array")
        .clone()
}

#[tokio::test]
async fn pending_logs_match_pending_block_and_receipts() -> eyre::Result<()> {
    let mut genesis = build_test_genesis();
    genesis.config.extra_fields.insert("base".into(), json!({ "denim": 0 }));
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
        .build()
        .await?;
    let client = harness.rpc_client()?;

    let topic_two = B256::with_last_byte(2);

    // Block 1 becomes the canonical head and emits `topic_one`.
    let base_time_one = BaseTimeUpdateTx::new(BLOCK_ONE_MILLIS)?.into_deposit_tx(1);
    let (tx_one, _, _) = Account::Deployer.create_deployment_tx(emit_topic_initcode(1), 0)?;
    harness
        .build_block_from_transactions(vec![
            L1_BLOCK_INFO_DEPOSIT_TX,
            base_time_one.encoded_2718().into(),
            tx_one,
        ])
        .await?;
    let block_one = harness.latest_block();

    // Block 2 is executed via `engine_newPayload` and held as the pending block without advancing
    // canonical forkchoice. It emits `topic_two`.
    let base_time_two = BaseTimeUpdateTx::new(BLOCK_TWO_MILLIS)?.into_deposit_tx(2);
    let (tx_two, _, tx_two_hash) =
        Account::Deployer.create_deployment_tx(emit_topic_initcode(2), 1)?;
    let prepared = harness
        .prepare_unsafe_block(vec![
            L1_BLOCK_INFO_DEPOSIT_TX,
            base_time_two.encoded_2718().into(),
            tx_two,
        ])
        .await?;
    let tx_two_hash = format!("{tx_two_hash:#x}");

    // Query pending logs before touching pending block or receipt endpoints so timestamp caching
    // is verified cold.
    let cold_pending_logs =
        request(&client, "eth_getLogs", json!([{ "fromBlock": "pending", "toBlock": "pending" }]))
            .await?;

    let latest_block = request(&client, "eth_getBlockByNumber", json!(["latest", false])).await?;
    assert_eq!(latest_block["hash"], json!(block_one.hash()));
    assert_eq!(latest_block["number"], "0x1");

    let pending_block = request(&client, "eth_getBlockByNumber", json!(["pending", false])).await?;
    assert_eq!(pending_block["hash"], json!(prepared.new_block_hash));
    assert_eq!(pending_block["number"], "0x2");

    let pending_receipts = request(&client, "eth_getBlockReceipts", json!(["pending"])).await?;
    let expected_pending_logs = receipt_logs_for_tx(&pending_receipts, &tx_two_hash);
    assert_eq!(expected_pending_logs.len(), 1);
    assert_eq!(expected_pending_logs[0]["blockHash"], json!(prepared.new_block_hash));
    assert_eq!(expected_pending_logs[0]["blockNumber"], "0x2");
    assert_eq!(expected_pending_logs[0]["topics"], json!([topic_two]));
    assert!(
        expected_pending_logs[0]["blockTimestampMs"].is_string(),
        "pending receipt log should carry blockTimestampMs"
    );
    assert_eq!(
        cold_pending_logs,
        Value::Array(expected_pending_logs.clone()),
        "cold eth_getLogs(pending..pending) must match eth_getBlockReceipts(\"pending\")"
    );

    // `eth_getFilterLogs` for a pending filter returns the same pending logs.
    let filter_id = request(
        &client,
        "eth_newFilter",
        json!([{ "fromBlock": "pending", "toBlock": "pending" }]),
    )
    .await?;
    let filter_logs = request(&client, "eth_getFilterLogs", json!([filter_id])).await?;
    assert_eq!(filter_logs, Value::Array(expected_pending_logs.clone()));

    Ok(())
}
