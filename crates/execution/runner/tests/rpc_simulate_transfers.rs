//! Wire checks for `eth_simulateV1` `traceTransfers` transfer logs.

use alloy_primitives::{Address, B256, U256, address};
use alloy_rpc_client::RpcClient;
use base_node_runner::test_utils::TestHarness;
use base_test_utils::Account;
use serde_json::{Value, json};

async fn simulate(client: &RpcClient, blocks: Value) -> eyre::Result<(Value, Value)> {
    let request = |trace_transfers: bool| {
        client.request::<_, Value>(
            "eth_simulateV1",
            json!([{ "traceTransfers": trace_transfers, "blockStateCalls": blocks }, "latest"]),
        )
    };
    let traced = request(true).await?;
    let untraced = request(false).await?;
    for (index, block) in traced.as_array().unwrap().iter().enumerate() {
        for field in ["logsBloom", "receiptsRoot", "hash"] {
            assert_eq!(block[field], untraced[index][field], "block {index} {field}");
        }
    }
    Ok((traced, untraced))
}

/// `CALL(gas, to, value, 0, 0, 0, 0)` followed by `POP`, ignoring the call result.
fn call_with_value(to: Address, value: u8) -> String {
    format!("600060006000600060{value:02x}73{to:x}5af150")
}

fn assert_transfer(log: &Value, from: Address, to: Address, value: u64) {
    assert_eq!(log["address"], "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
    assert_eq!(
        log["topics"],
        json!([
            "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef",
            from.into_word(),
            to.into_word()
        ])
    );
    assert_eq!(log["data"], json!(B256::from(U256::from(value))));
}

#[tokio::test]
async fn simulation_traces_funded_payment_to_caller() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, probe) = (Account::Alice.address(), Account::Bob.address());
    // Pay 3 wei, then return SELFBALANCE.
    let code = format!("0x{}4760005260206000f3", call_with_value(caller, 3));
    let (traced, _) = simulate(
        &client,
        json!([{
            "stateOverrides": { (probe.to_string()): { "code": code, "balance": "0x7" } },
            "calls": [{ "from": caller, "to": probe, "gas": "0x186a0" }]
        }]),
    )
    .await?;
    let result = &traced[0]["calls"][0];
    assert_eq!(result["status"], "0x1");
    assert_eq!(result["returnData"], json!(B256::from(U256::from(4))));
    let logs = result["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 1);
    assert_transfer(&logs[0], probe, caller, 3);
    Ok(())
}

#[tokio::test]
async fn simulation_skips_unfunded_payments_to_caller() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, probe) = (Account::Alice.address(), Account::Bob.address());
    let payment = call_with_value(caller, 3);
    // Try the payment alone and between two LOG0 instructions. Return SELFBALANCE.
    let between_logs = format!("60006000a0{payment}60006000a0");
    for (body, count) in [(payment, 0), (between_logs, 2)] {
        let code = format!("0x{body}4760005260206000f3");
        let (traced, untraced) = simulate(
            &client,
            json!([{
                "stateOverrides": { (probe.to_string()): { "code": code, "balance": "0x0" } },
                "calls": [{ "from": caller, "to": probe, "gas": "0x186a0" }]
            }]),
        )
        .await?;
        let result = &traced[0]["calls"][0];
        assert_eq!(result["status"], "0x1");
        assert_eq!(result["returnData"], json!(B256::ZERO));
        let logs = result["logs"].as_array().unwrap();
        assert_eq!(logs.len(), count);
        for (index, log) in logs.iter().enumerate() {
            assert_eq!(log["address"], json!(probe));
            assert_eq!(log["logIndex"], format!("0x{index:x}"));
        }
        assert_eq!(result["logs"], untraced[0]["calls"][0]["logs"]);
    }
    Ok(())
}

/// Traced transfers report only value moves that commit: a value call into a frame that reverts,
/// and every transfer that frame made, leave no transfer log even when the caller continues.
#[tokio::test]
async fn simulation_traces_only_committed_transfers() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, probe, recipient) =
        (Account::Alice.address(), Account::Bob.address(), Account::Charlie.address());
    let reverter = address!("0x00000000000000000000000000000000000c0de1");
    // Sends 1 wei to the recipient, then reverts its own frame.
    let reverter_code = format!("0x{}60006000fd", call_with_value(recipient, 1));
    // Sends 1 wei to the reverter, whose frame fails, then 2 wei to the recipient.
    let probe_code =
        format!("0x{}{}00", call_with_value(reverter, 1), call_with_value(recipient, 2));

    let (traced, _) = simulate(
        &client,
        json!([{
            "stateOverrides": {
                (probe.to_string()): { "code": probe_code },
                (reverter.to_string()): { "code": reverter_code }
            },
            "calls": [{ "from": caller, "to": probe, "value": "0x3", "gas": "0x186a0" }]
        }]),
    )
    .await?;
    let result = &traced[0]["calls"][0];
    assert_eq!(result["status"], "0x1");
    let logs = result["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 2);
    assert_transfer(&logs[0], caller, probe, 3);
    assert_transfer(&logs[1], probe, recipient, 2);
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

    let (traced, _) = simulate(
        &client,
        json!([{
            "stateOverrides": {
                (probe.to_string()): { "code": selfdestruct_code, "balance": "0x2" }
            },
            "calls": [{ "from": caller, "to": probe, "gas": "0x186a0" }]
        }]),
    )
    .await?;
    let result = &traced[0]["calls"][0];
    assert_eq!(result["status"], "0x1");
    let logs = result["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 1, "only the selfdestruct transfer is traced");
    assert_transfer(&logs[0], probe, recipient, 2);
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

    let (traced, untraced) = simulate(
        &client,
        json!([{
            "stateOverrides": { (emitter.to_string()): { "code": emitter_code } },
            "calls": [{ "from": caller, "to": emitter, "gas": "0x186a0" }]
        }]),
    )
    .await?;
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
    Ok(())
}

#[tokio::test]
async fn simulation_drops_reverted_create_transfer() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, probe) = (Account::Alice.address(), Account::Bob.address());
    // Store `REVERT(0, 0)` in the last five bytes of a word, CREATE(1, 27, 5), then
    // return CREATE's result. The parent succeeds but receives the zero address.
    let code = "0x6460006000fd6000526005601b6001f060005260206000f3";
    let (traced, _) = simulate(
        &client,
        json!([{
            "stateOverrides": { (probe.to_string()): { "code": code, "balance": "0x1" } },
            "calls": [{ "from": caller, "to": probe, "gas": "0x186a0" }]
        }]),
    )
    .await?;
    let result = &traced[0]["calls"][0];
    assert_eq!(result["status"], "0x1");
    assert_eq!(result["returnData"], json!(B256::ZERO));
    assert_eq!(result["logs"], json!([]));
    Ok(())
}

#[tokio::test]
async fn simulation_reverted_call_does_not_shift_contract_log() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, probe, reverter) =
        (Account::Alice.address(), Account::Bob.address(), Account::Charlie.address());
    // Ignore the failed value call and emit LOG0(0, 0).
    let code = format!("0x{}60006000a0", call_with_value(reverter, 1));
    let (traced, untraced) = simulate(
        &client,
        json!([{
            "stateOverrides": {
                (probe.to_string()): { "code": code, "balance": "0x1" },
                (reverter.to_string()): { "code": "0x60006000fd" }
            },
            "calls": [{ "from": caller, "to": probe, "gas": "0x186a0" }]
        }]),
    )
    .await?;
    let logs = &traced[0]["calls"][0]["logs"];
    assert_eq!(logs.as_array().unwrap().len(), 1);
    assert_eq!(logs[0]["address"], json!(probe));
    assert_eq!(logs[0]["logIndex"], "0x0");
    assert_eq!(logs, &untraced[0]["calls"][0]["logs"]);
    Ok(())
}

#[tokio::test]
async fn simulation_drops_selfdestruct_when_parent_reverts() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, probe, parent) =
        (Account::Alice.address(), Account::Bob.address(), Account::Charlie.address());
    let child = address!("0x0000000000000000000000000000000000500c1d");
    // The child sends its balance to the caller. Its parent then reverts, but the probe
    // continues. Calling the child again directly must still move its full balance.
    let probe_code = format!("0x{}", call_with_value(parent, 1));
    let parent_code = format!("0x{}60006000fd", call_with_value(child, 0));
    let child_code = format!("0x73{caller:x}ff");
    let (traced, _) = simulate(
        &client,
        json!([{
            "stateOverrides": {
                (probe.to_string()): { "code": probe_code, "balance": "0x1" },
                (parent.to_string()): { "code": parent_code },
                (child.to_string()): { "code": child_code, "balance": "0x2" }
            },
            "calls": [
                { "from": caller, "to": probe, "gas": "0x186a0" },
                { "from": caller, "to": child, "gas": "0x186a0" }
            ]
        }]),
    )
    .await?;
    let calls = &traced[0]["calls"];
    assert_eq!(calls[0]["status"], "0x1");
    assert_eq!(calls[0]["logs"], json!([]));
    let logs = calls[1]["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 1);
    assert_transfer(&logs[0], child, caller, 2);
    Ok(())
}

#[tokio::test]
async fn simulation_traces_transfers_across_blocks() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, bob, charlie) =
        (Account::Alice.address(), Account::Bob.address(), Account::Charlie.address());
    let (traced, _) = simulate(
        &client,
        json!([
            { "calls": [{ "from": caller, "to": bob, "value": "0x1", "gas": "0x186a0" }] },
            { "calls": [{ "from": caller, "to": charlie, "value": "0x2", "gas": "0x186a0" }] }
        ]),
    )
    .await?;
    assert_eq!(traced.as_array().unwrap().len(), 2);
    for (index, recipient, amount) in [(0, bob, 1), (1, charlie, 2)] {
        let logs = traced[index]["calls"][0]["logs"].as_array().unwrap();
        assert_eq!(logs.len(), 1);
        assert_transfer(&logs[0], caller, recipient, amount);
        assert_eq!(logs[0]["logIndex"], "0x0");
    }
    Ok(())
}

#[tokio::test]
async fn simulation_keeps_contract_log_in_mixed_receipt() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let (caller, probe) = (Account::Alice.address(), Account::Bob.address());
    // The call transfers 1 wei before the probe executes LOG0(0, 0).
    let (traced, untraced) = simulate(
        &client,
        json!([{
            "stateOverrides": { (probe.to_string()): { "code": "0x60006000a0" } },
            "calls": [{ "from": caller, "to": probe, "value": "0x1", "gas": "0x186a0" }]
        }]),
    )
    .await?;
    let logs = traced[0]["calls"][0]["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 2);
    assert_transfer(&logs[0], caller, probe, 1);
    assert_eq!(logs[0]["logIndex"], "0x0");
    let mut real = untraced[0]["calls"][0]["logs"][0].clone();
    assert_eq!(real["address"], json!(probe));
    assert_eq!(real["logIndex"], "0x0");
    real["logIndex"] = json!("0x1");
    assert_eq!(logs[1], real);
    assert_ne!(traced[0]["logsBloom"], json!(format!("0x{}", "0".repeat(512))));
    Ok(())
}
