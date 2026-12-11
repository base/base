//! Wire checks for `eth_simulateV1` `traceTransfers` transfer logs.

use alloy_primitives::{Address, B256, U256, address};
use base_node_runner::test_utils::TestHarness;
use base_test_utils::Account;
use serde_json::{Value, json};

/// Traced transfers report only value moves that commit: a value call into a frame that reverts,
/// and every transfer that frame made, leave no transfer log even when the caller continues.
#[tokio::test]
async fn simulation_traces_only_committed_transfers() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, probe, recipient) =
        (Account::Alice.address(), Account::Bob.address(), Account::Charlie.address());
    let reverter = address!("0x00000000000000000000000000000000000c0de1");
    // `CALL(gas, to, value, 0, 0, 0, 0)` followed by `POP`, ignoring the call result.
    let call_with_value =
        |to: Address, value: u8| format!("600060006000600060{value:02x}73{to:x}5af150");
    // Sends 1 wei to the recipient, then reverts its own frame.
    let reverter_code = format!("0x{}60006000fd", call_with_value(recipient, 1));
    // Sends 1 wei to the reverter, whose frame fails, then 2 wei to the recipient.
    let probe_code =
        format!("0x{}{}00", call_with_value(reverter, 1), call_with_value(recipient, 2));

    let simulate = |trace_transfers: bool| {
        client.request::<_, Value>(
            "eth_simulateV1",
            json!([{
        "traceTransfers": trace_transfers,
        "blockStateCalls": [{
            "stateOverrides": {
                (probe.to_string()): { "code": probe_code },
                (reverter.to_string()): { "code": reverter_code }
            },
            "calls": [{ "from": caller, "to": probe, "value": "0x3", "gas": "0x186a0" }]
        }]
    }, "latest"]),
        )
    };

    let traced = simulate(true).await?;
    let untraced = simulate(false).await?;

    let result = &traced[0]["calls"][0];
    assert_eq!(result["status"], "0x1");
    let transfer = |from: Address, to: Address, value: u64| {
        (
            json!([
                "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef",
                from.into_word(),
                to.into_word()
            ]),
            json!(B256::from(U256::from(value))),
        )
    };
    let logs: Vec<_> = result["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|log| {
            assert_eq!(log["address"], "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
            (log["topics"].clone(), log["data"].clone())
        })
        .collect();
    // The top-level transfer and the probe's committed transfer to the recipient are traced;
    // the reverter's frame and the transfer it made leave no log.
    assert_eq!(logs, vec![transfer(caller, probe, 3), transfer(probe, recipient, 2)]);

    // The synthetic logs stay out of the block header: bloom, receipts root and hash are the
    // same with and without the flag.
    assert_eq!(traced[0]["logsBloom"], untraced[0]["logsBloom"]);
    assert_eq!(traced[0]["receiptsRoot"], untraced[0]["receiptsRoot"]);
    assert_eq!(traced[0]["hash"], untraced[0]["hash"]);
    Ok(())
}

/// A selfdestruct that moves ETH to another account is traced like any other transfer.
#[tokio::test]
async fn simulation_traces_selfdestruct_transfers() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let caller = Account::Alice.address();
    let probe = Account::Bob.address();
    let recipient = Account::Charlie.address();
    // `PUSH20 recipient; SELFDESTRUCT`.
    let selfdestruct_code = format!("0x73{recipient:x}ff");

    let response: Value = client
        .request(
            "eth_simulateV1",
            json!([{
        "traceTransfers": true,
        "blockStateCalls": [{
            "stateOverrides": {
                (probe.to_string()): { "code": selfdestruct_code, "balance": "0x2" }
            },
            "calls": [{ "from": caller, "to": probe, "gas": "0x186a0" }]
        }]
    }, "latest"]),
        )
        .await?;

    let untraced: Value = client
        .request(
            "eth_simulateV1",
            json!([{
        "traceTransfers": false,
        "blockStateCalls": [{
            "stateOverrides": {
                (probe.to_string()): { "code": selfdestruct_code, "balance": "0x2" }
            },
            "calls": [{ "from": caller, "to": probe, "gas": "0x186a0" }]
        }]
    }, "latest"]),
        )
        .await?;

    let result = &response[0]["calls"][0];
    assert_eq!(result["status"], "0x1");
    let logs: Vec<_> = result["logs"].as_array().unwrap().clone();
    assert_eq!(logs.len(), 1, "only the selfdestruct transfer is traced");
    assert_eq!(logs[0]["address"], "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
    assert_eq!(
        logs[0]["topics"],
        json!([
            "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef",
            probe.into_word(),
            recipient.into_word()
        ])
    );
    assert_eq!(logs[0]["data"], json!(B256::from(U256::from(2))));

    // The selfdestruct log stays out of the block header: bloom, receipts root and hash are
    // the same with and without the flag.
    assert_eq!(response[0]["logsBloom"], untraced[0]["logsBloom"]);
    assert_eq!(response[0]["receiptsRoot"], untraced[0]["receiptsRoot"]);
    assert_eq!(response[0]["hash"], untraced[0]["hash"]);
    Ok(())
}

/// A Transfer-shaped log that contract code emits from the transfer-log emitter address is a
/// normal log: it is reported, and it stays in the block header, with and without the flag.
#[tokio::test]
async fn simulation_keeps_contract_logs_at_the_emitter_address() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, recipient) = (Account::Alice.address(), Account::Charlie.address());
    let emitter = address!("0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
    let topic = "ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
    // `LOG3(0, 0, topic, caller, recipient)`, pushing the topics last-first, then `STOP`.
    let emitter_code =
        format!("0x7f{:x}7f{:x}7f{topic}60006000a300", recipient.into_word(), caller.into_word());

    let simulate = |trace_transfers: bool| {
        client.request::<_, Value>(
            "eth_simulateV1",
            json!([{
        "traceTransfers": trace_transfers,
        "blockStateCalls": [{
            "stateOverrides": { (emitter.to_string()): { "code": emitter_code } },
            "calls": [{ "from": caller, "to": emitter, "gas": "0x186a0" }]
        }]
    }, "latest"]),
        )
    };

    let traced = simulate(true).await?;
    let untraced = simulate(false).await?;

    let logs = &traced[0]["calls"][0]["logs"];
    assert_eq!(traced[0]["calls"][0]["status"], "0x1");
    assert_eq!(logs.as_array().unwrap().len(), 1, "the call moves no ETH, so only its own log");
    assert_eq!(
        logs[0]["topics"],
        json!([format!("0x{topic}"), caller.into_word(), recipient.into_word()])
    );
    assert_eq!(logs, &untraced[0]["calls"][0]["logs"]);

    // The contract's log is part of the receipts, so the bloom is not empty, and the header is
    // the same with and without the flag.
    assert_ne!(traced[0]["logsBloom"], json!(format!("0x{}", "0".repeat(512))));
    assert_eq!(traced[0]["logsBloom"], untraced[0]["logsBloom"]);
    assert_eq!(traced[0]["receiptsRoot"], untraced[0]["receiptsRoot"]);
    assert_eq!(traced[0]["hash"], untraced[0]["hash"]);
    Ok(())
}
