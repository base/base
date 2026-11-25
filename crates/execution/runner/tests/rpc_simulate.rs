//! Wire checks for simulation environments and state overrides.

use std::sync::Arc;

use alloy_eips::eip4788::{BEACON_ROOTS_ADDRESS, BEACON_ROOTS_CODE};
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::test_utils::TestHarness;
use base_test_utils::{Account, build_test_genesis, build_test_genesis_cobalt};
use serde_json::{Value, json};

#[tokio::test]
async fn simulation_selects_forks_at_the_simulated_timestamp() -> eyre::Result<()> {
    // Azul activates before or after the old genesis + 12 fallback, respectively.
    for activation in [10, 20] {
        let mut genesis = build_test_genesis();
        genesis.config.osaka_time = Some(activation);
        genesis.config.extra_fields.insert("base".into(), json!({ "azul": activation }));
        let harness = TestHarness::builder()
            .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
            .build()
            .await?;
        let client = harness.rpc_client()?;
        let probe = Account::Bob.address();
        // CLZ(1) returns 255 under Osaka and halts before Osaka. Also return TIMESTAMP.
        let code = "0x60011e6000524260205260406000f3";
        let call = json!({ "from": Account::Alice.address(), "to": probe, "gas": "0x186a0" });
        let timestamps = if activation == 10 { [3, 9, 10, 12] } else { [20, 21, 22, 24] };
        let first_override = if activation == 10 { Value::Null } else { json!({ "time": "0x14" }) };

        for trace_transfers in [false, true] {
            let response: Value = client.request("eth_simulateV1", json!([{
                "traceTransfers": trace_transfers,
                "blockStateCalls": [
                    { "blockOverrides": first_override, "stateOverrides": { (probe.to_string()): { "code": code } }, "calls": [call] },
                    { "blockOverrides": { "time": format!("0x{:x}", timestamps[1]) }, "calls": [call] },
                    { "blockOverrides": { "time": format!("0x{:x}", timestamps[2]) }, "calls": [call] },
                    { "calls": [call] }
                ]
            }, "latest"])).await?;

            let blocks = response.as_array().unwrap();
            assert_eq!(blocks.len(), 4);
            for (block, timestamp) in blocks.iter().zip(timestamps) {
                assert_eq!(block["timestamp"], json!(format!("0x{timestamp:x}")));
                let result = &block["calls"][0];
                if timestamp < activation {
                    assert_eq!(result["status"], "0x0", "CLZ must be disabled at {timestamp}");
                    assert!(!result["error"].is_null());
                } else {
                    assert_eq!(result["status"], "0x1", "CLZ must be enabled at {timestamp}");
                    assert_eq!(
                        result["returnData"],
                        json!(format!("0x{:064x}{timestamp:064x}", 255))
                    );
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn simulation_preserves_same_second_denim_timestamps_and_overrides() -> eyre::Result<()> {
    let mut genesis = build_test_genesis();
    genesis.config.extra_fields.insert("base".into(), json!({ "denim": 3 }));
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let probe = Account::Bob.address();
    // Return TIMESTAMP and BASEFEE. Explicit nonzero gas price keeps BASEFEE observable.
    let code = "0x426000524860205260406000f3";
    let call = json!({ "from": Account::Alice.address(), "to": probe, "gas": "0x186a0", "gasPrice": "0x3b9aca00" });
    let response: Value = client
        .request(
            "eth_simulateV1",
            json!([{
        "blockStateCalls": [
            { "stateOverrides": { (probe.to_string()): { "code": code } }, "calls": [call] },
            { "blockOverrides": { "baseFeePerGas": "0x2a" }, "calls": [call] },
            { "blockOverrides": { "time": "0x4" }, "calls": [call] },
            { "calls": [call] }
        ]
    }, "latest"]),
        )
        .await?;
    let blocks = response.as_array().unwrap();
    assert_eq!(blocks.len(), 4);
    for (index, (timestamp, base_fee)) in [(3, 0), (3, 42), (4, 0), (4, 0)].into_iter().enumerate()
    {
        assert_eq!(blocks[index]["number"], json!(format!("0x{:x}", index + 1)));
        assert_eq!(blocks[index]["timestamp"], json!(format!("0x{timestamp:x}")));
        assert_eq!(blocks[index]["calls"][0]["status"], "0x1");
        assert_eq!(
            blocks[index]["calls"][0]["returnData"],
            json!(format!("0x{timestamp:064x}{base_fee:064x}"))
        );
    }
    Ok(())
}

#[tokio::test]
async fn simulation_rejects_moving_dynamic_b20_precompile() -> eyre::Result<()> {
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(build_test_genesis_cobalt())))
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let dynamic = "0xb200000000000000000000000000000000000001";
    let identity = "0x0000000000000000000000000000000000000004";
    let destination = "0x0000000000000000000000000000000000000123";
    for trace_transfers in [false, true] {
        let simulate_move = |source: &str, dest: &str, to: &str, input: &str| {
            client.request::<_, Value>("eth_simulateV1", json!([{
                "traceTransfers": trace_transfers,
                "blockStateCalls": [{
                    "stateOverrides": { (source): { "movePrecompileToAddress": dest } },
                    "calls": [{ "from": Account::Alice.address(), "to": to, "gas": "0x186a0", "input": input }]
                }]
            }, "latest"]))
        };
        let err = simulate_move(
            dynamic,
            "0x000000000000000000000000000000000000dead",
            &Account::Bob.address().to_string(),
            "0x",
        )
        .await
        .unwrap_err();
        let error = err.as_error_resp().expect("JSON-RPC error response");
        assert_eq!(error.code, -32602);
        assert!(error.message.to_ascii_lowercase().contains(dynamic));

        let response = simulate_move(identity, destination, destination, "0xdeadbeef").await?;
        let result = &response[0]["calls"][0];
        assert_eq!(result["status"], "0x1");
        assert_eq!(result["returnData"], "0xdeadbeef");
    }
    Ok(())
}

/// Each chained block must expose its literal override in the header and EIP-4788 state.
#[tokio::test]
async fn simulation_honors_chained_beacon_root_overrides() -> eyre::Result<()> {
    let mut genesis = build_test_genesis();
    genesis.alloc.insert(
        BEACON_ROOTS_ADDRESS,
        alloy_genesis::GenesisAccount::default().with_code(Some(BEACON_ROOTS_CODE.clone())),
    );
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let response: Value = client.request("eth_simulateV1", json!([{
        "blockStateCalls": [
            { "blockOverrides": { "time": "0x3", "beaconRoot": "0x1111111111111111111111111111111111111111111111111111111111111111" },
              "calls": [{ "to": BEACON_ROOTS_ADDRESS, "data": "0x0000000000000000000000000000000000000000000000000000000000000003", "gas": "0x186a0" }] },
            { "blockOverrides": { "time": "0x5", "beaconRoot": "0x2222222222222222222222222222222222222222222222222222222222222222" },
              "calls": [{ "to": BEACON_ROOTS_ADDRESS, "data": "0x0000000000000000000000000000000000000000000000000000000000000005", "gas": "0x186a0" }] }
        ]
    }, "latest"])).await?;
    let blocks = response.as_array().expect("simulation returns blocks");
    assert_eq!(blocks.len(), 2, "exactly two chained blocks must execute");
    for (index, expected) in [
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "0x2222222222222222222222222222222222222222222222222222222222222222",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            blocks[index]["parentBeaconBlockRoot"], expected,
            "block {index} header must contain its override"
        );
        assert_eq!(
            blocks[index]["calls"].as_array().unwrap().len(),
            1,
            "block {index} must execute one read"
        );
        assert_eq!(
            blocks[index]["calls"][0]["status"], "0x1",
            "block {index} beacon roots read must succeed"
        );
        assert_eq!(
            blocks[index]["calls"][0]["returnData"], expected,
            "block {index} EIP-4788 read must return its override"
        );
    }
    Ok(())
}
