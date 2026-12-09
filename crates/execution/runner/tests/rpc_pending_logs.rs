//! End-to-end wire checks for `eth_getLogs` and log filters over pending block ranges.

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

    let topic_one = B256::with_last_byte(1);
    let topic_two = B256::with_last_byte(2);

    // Block 1 becomes the canonical head and emits `topic_one`.
    let base_time_one = BaseTimeUpdateTx::new(BLOCK_ONE_MILLIS)?.into_deposit_tx(1);
    let (tx_one, _, tx_one_hash) =
        Account::Deployer.create_deployment_tx(emit_topic_initcode(1), 0)?;
    harness
        .build_block_from_transactions(vec![
            L1_BLOCK_INFO_DEPOSIT_TX,
            base_time_one.encoded_2718().into(),
            tx_one,
        ])
        .await?;
    let block_one = harness.latest_block();
    let tx_one_hash = format!("{tx_one_hash:#x}");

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

    // Every pending-rooted range covering block 2 returns the executed pending block's logs.
    for filter in [
        json!({ "fromBlock": "pending", "toBlock": "pending" }),
        json!({ "fromBlock": "pending" }),
        json!({ "fromBlock": "pending", "toBlock": "0x2" }),
        json!({ "fromBlock": "pending", "toBlock": "pending", "topics": [topic_two] }),
    ] {
        let logs = request(&client, "eth_getLogs", json!([filter])).await?;
        assert_eq!(
            logs,
            Value::Array(expected_pending_logs.clone()),
            "eth_getLogs({filter}) must match eth_getBlockReceipts(\"pending\")"
        );
    }

    // `eth_getFilterLogs` for a pending filter returns the same pending logs.
    let filter_id = request(
        &client,
        "eth_newFilter",
        json!([{ "fromBlock": "pending", "toBlock": "pending" }]),
    )
    .await?;
    let filter_logs = request(&client, "eth_getFilterLogs", json!([filter_id])).await?;
    assert_eq!(filter_logs, Value::Array(expected_pending_logs.clone()));

    // Non-matching topic and empty ranges ending before the pending block return empty lists.
    for filter in [
        json!({ "fromBlock": "pending", "toBlock": "pending", "topics": [topic_one] }),
        json!({ "fromBlock": "pending", "toBlock": "0x1" }),
        json!({ "fromBlock": "pending", "toBlock": "latest" }),
    ] {
        let logs = request(&client, "eth_getLogs", json!([filter])).await?;
        assert_eq!(logs, json!([]), "eth_getLogs({filter}) must be empty");
    }

    // Latest queries remain anchored to canonical block 1.
    let latest_logs =
        request(&client, "eth_getLogs", json!([{ "fromBlock": "latest", "toBlock": "latest" }]))
            .await?;
    let latest_logs_arr = latest_logs.as_array().expect("latest logs should be an array");
    assert_eq!(latest_logs_arr.len(), 1);
    assert_eq!(latest_logs_arr[0]["blockNumber"], "0x1");
    assert_eq!(latest_logs_arr[0]["transactionHash"], tx_one_hash);
    assert_eq!(latest_logs_arr[0]["topics"], json!([topic_one]));

    // A canonical-to-pending range resolves its upper bound to head without exceeding head.
    let head_bounded_logs =
        request(&client, "eth_getLogs", json!([{ "fromBlock": "0x1", "toBlock": "pending" }]))
            .await?;
    assert_eq!(head_bounded_logs, latest_logs);

    // Promote block 2 to canonical; with no executed pending block ahead of head, pending falls
    // back to latest (block 2) consistently across block, receipt, and log queries.
    harness.engine().update_forkchoice(prepared.parent_hash, prepared.new_block_hash, None).await?;
    harness.wait_for_header(prepared.new_block_hash, prepared.new_block_number).await?;

    let promoted_pending_block =
        request(&client, "eth_getBlockByNumber", json!(["pending", false])).await?;
    assert_eq!(promoted_pending_block["hash"], json!(prepared.new_block_hash));

    let promoted_pending_logs =
        request(&client, "eth_getLogs", json!([{ "fromBlock": "pending", "toBlock": "pending" }]))
            .await?;
    let promoted_latest_logs =
        request(&client, "eth_getLogs", json!([{ "fromBlock": "latest", "toBlock": "latest" }]))
            .await?;
    assert_eq!(promoted_pending_logs, Value::Array(expected_pending_logs));
    assert_eq!(promoted_pending_logs, promoted_latest_logs);

    Ok(())
}
