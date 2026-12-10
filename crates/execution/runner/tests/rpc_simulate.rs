//! Wire checks for timestamp-dependent simulation environments.

use std::sync::Arc;

use alloy_primitives::{B256, Bytes, bytes, keccak256};
use base_common_consensus::Predeploys;
use base_common_evm::L1BlockInfo;
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::test_utils::TestHarness;
use base_test_utils::{Account, build_test_genesis};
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

/// Calls run on the state of the block the response names as its parent, whether the caller
/// names that block by a tag or by hash.
#[tokio::test]
async fn simulation_runs_on_the_state_of_the_reported_parent() -> eyre::Result<()> {
    let harness = TestHarness::new().await?;
    let client = harness.rpc_client()?;
    let genesis: Value = client.request("eth_getBlockByNumber", json!(["latest", false])).await?;
    // Initcode deploying runtime `PUSH1 0x2a, PUSH1 0, MSTORE, PUSH1 0x20, PUSH1 0, RETURN`.
    let initcode = bytes!("600a600c600039600a6000f3602a60005260206000f3");
    let (deployment_tx, contract, _) = Account::Deployer.create_deployment_tx(initcode, 0)?;
    harness.build_block_from_transactions(vec![deployment_tx]).await?;
    let deployed: Value = client.request("eth_getBlockByNumber", json!(["latest", false])).await?;

    let call = json!({ "from": Account::Alice.address(), "to": contract, "gas": "0x186a0" });
    for (block, parent_hash, return_data) in [
        (genesis["hash"].clone(), &genesis["hash"], "0x".to_owned()),
        (json!("latest"), &deployed["hash"], format!("0x{:064x}", 0x2a)),
    ] {
        let response: Value = client
            .request("eth_simulateV1", json!([{ "blockStateCalls": [{ "calls": [call] }] }, block]))
            .await?;
        let simulated = &response[0];
        assert_eq!(&simulated["parentHash"], parent_hash);
        assert_eq!(simulated["calls"][0]["status"], "0x1");
        assert_eq!(simulated["calls"][0]["returnData"], json!(return_data));
    }
    Ok(())
}

#[tokio::test]
async fn simulation_da_footprint_scales_with_calldata() -> eyre::Result<()> {
    const DA_FOOTPRINT_GAS_SCALAR: u16 = 400;
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(build_test_genesis())))
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let mut scalars = [0u8; 32];
    scalars[L1BlockInfo::DA_FOOTPRINT_GAS_SCALAR_OFFSET..][..2]
        .copy_from_slice(&DA_FOOTPRINT_GAS_SCALAR.to_be_bytes());
    let large_input: Bytes = (0..64u8).flat_map(|i| keccak256([i]).0).collect();
    let call = |input: Bytes| {
        json!({
            "from": Account::Alice.address(),
            "to": Account::Bob.address(),
            "gas": "0x30d40",
            "input": input,
        })
    };
    let response: Value = client
        .request(
            "eth_simulateV1",
            json!([{
        "blockStateCalls": [
            {
                "stateOverrides": { (Predeploys::L1_BLOCK_INFO.to_string()): { "stateDiff": {
                    (B256::from(L1BlockInfo::DA_FOOTPRINT_GAS_SCALAR_SLOT).to_string()): B256::from(scalars)
                } } },
                "calls": [call(Bytes::new())]
            },
            { "calls": [call(large_input)] }
        ]
    }, "latest"]),
        )
        .await?;
    let blocks = response.as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    let blob_gas_used = |block: &Value| {
        u64::from_str_radix(block["blobGasUsed"].as_str().unwrap().trim_start_matches("0x"), 16)
            .unwrap()
    };
    let small = blob_gas_used(&blocks[0]);
    let large = blob_gas_used(&blocks[1]);
    assert!(small > 0);
    assert!(large > small, "large calldata blobGasUsed {large} must exceed {small}");
    Ok(())
}

#[tokio::test]
async fn simulation_precompile_move_keeps_fork_warm_set() -> eyre::Result<()> {
    let harness = TestHarness::builder().build().await?;
    let client = harness.rpc_client()?;
    let probe = "0x00000000000000000000000000000000000000aa";
    let ecrecover = "0x0000000000000000000000000000000000000001";
    let destination = "0x000000000000000000000000000000000000dd01";
    // Returns the gas of one empty-input STATICCALL to the calldata address plus 19 gas of
    // surrounding opcodes.
    let code = "0x5a5f5f5f5f5f355afa505a90035f5260205ff3";
    let call = |target: &str| {
        json!({
            "from": Account::Alice.address(),
            "to": probe,
            "gas": "0x30d40",
            "input": format!("0x{:0>64}", target.trim_start_matches("0x")),
        })
    };

    for trace_transfers in [false, true] {
        let response: Value = client
            .request(
                "eth_simulateV1",
                json!([{
                    "traceTransfers": trace_transfers,
                    "blockStateCalls": [{
                        "stateOverrides": {
                            (probe): { "code": code },
                            (ecrecover): { "movePrecompileToAddress": destination },
                        },
                        "calls": [call(destination), call(ecrecover), call(destination)],
                    }],
                }, "latest"]),
            )
            .await?;

        let measured: Vec<u64> = response[0]["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| {
                assert_eq!(result["status"], "0x1", "probe call must succeed: {result}");
                let data = result["returnData"].as_str().unwrap().trim_start_matches("0x");
                u64::from_str_radix(&data[data.len() - 16..], 16).unwrap()
            })
            .collect();
        // Destination: cold access (2,600) plus ecrecover's 3,000. Source: warm access (100).
        assert_eq!(measured, [19 + 2_600 + 3_000, 19 + 100, 19 + 2_600 + 3_000]);
    }
    Ok(())
}
