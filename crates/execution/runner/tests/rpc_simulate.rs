//! Wire checks for simulation environments and state overrides.

use std::{collections::BTreeMap, sync::Arc};

use alloy_eips::eip4788::{BEACON_ROOTS_ADDRESS, BEACON_ROOTS_CODE};
use alloy_genesis::GenesisAccount;
use alloy_primitives::{B256, Bytes, U256, bytes, keccak256};
use base_common_consensus::Predeploys;
use base_common_evm2::L1Block;
use base_common_rpc_types::BaseTransactionRequest;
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
    scalars[L1Block::DA_FOOTPRINT_GAS_SCALAR_OFFSET..][..2]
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
                    (B256::from(L1Block::OPERATOR_FEE_SCALARS_SLOT).to_string()): B256::from(scalars)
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

/// A storage write in one simulated block is read back, with no new override, by a later block
/// after filled-in empty blocks, with and without transfer tracing.
#[tokio::test]
async fn simulation_keeps_storage_writes_across_blocks() -> eyre::Result<()> {
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(build_test_genesis())))
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let passer = Predeploys::L2_TO_L1_MESSAGE_PASSER;
    // Empty calldata stores `0x2a` in slot 0; any other calldata returns slot 0.
    let code = "0x361560105760005460005260206000f35b602a60005500";
    let call =
        |input: &str| json!({ "from": Account::Alice.address(), "to": passer, "input": input });
    for trace_transfers in [false, true] {
        let response: Value = client
            .request(
                "eth_simulateV1",
                json!([{
                    "traceTransfers": trace_transfers,
                    "blockStateCalls": [
                        { "stateOverrides": { (passer.to_string()): { "code": code } },
                          "calls": [call("0x")] },
                        { "blockOverrides": { "number": "0x5" }, "calls": [call("0x01")] }
                    ]
                }, "latest"]),
            )
            .await?;
        let blocks = response.as_array().unwrap();
        assert_eq!(blocks.len(), 5, "blocks 2 to 4 must be filled in");
        assert_eq!(blocks[0]["calls"][0]["status"], "0x1", "the write must succeed");
        assert_eq!(blocks[4]["calls"][0]["returnData"], format!("0x{:064x}", 0x2a));
    }
    Ok(())
}

/// Without state roots, each simulated block's `withdrawalsRoot` is the `L2ToL1MessagePasser`
/// storage root the node reports for the same storage in canonical blocks.
#[tokio::test]
async fn simulation_reports_post_isthmus_withdrawals_root() -> eyre::Result<()> {
    let passer = Predeploys::L2_TO_L1_MESSAGE_PASSER;
    let slot = |byte| B256::with_last_byte(byte);
    let mut genesis = build_test_genesis();
    // Empty calldata returns slot 1 (`SLOAD`); non-empty calldata executes
    // `SSTORE(calldataload(0), calldataload(32))`, over one genesis slot.
    genesis.alloc.insert(
        passer,
        GenesisAccount::default()
            .with_code(Some(bytes!("3615600d5760203560003555005b60015460005260206000f3")))
            .with_storage(Some(BTreeMap::from([(slot(1), slot(0xaa))]))),
    );
    // A one-block proof window lets the report's replay on the parent of a canonical write
    // compute its root, while two blocks back does not.
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
        .with_eth_proof_window(1)
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let canonical_root = async || -> eyre::Result<Value> {
        let header: Value =
            client.request("eth_getBlockByNumber", json!(["latest", false])).await?;
        let proof: Value = client.request("eth_getProof", json!([passer, [], "latest"])).await?;
        assert_eq!(header["withdrawalsRoot"], proof["storageHash"]);
        Ok(header["withdrawalsRoot"].clone())
    };
    // Every `(traceTransfers, validation)` mode must report the same roots.
    let modes = [(false, false), (true, false), (false, true)];
    let simulate =
        async |(trace_transfers, validation): (bool, bool), block: Value, blocks: Value| {
            let response: Value = client
                .request(
                    "eth_simulateV1",
                    json!([{
                    "traceTransfers": trace_transfers,
                    "validation": validation,
                    "blockStateCalls": blocks,
                }, block]),
                )
                .await?;
            let blocks = response.as_array().unwrap();
            for pair in blocks.windows(2) {
                assert_eq!(pair[1]["parentHash"], pair[0]["hash"], "patched headers chain by hash");
            }
            eyre::Ok(blocks.iter().map(|b| b["withdrawalsRoot"].clone()).collect::<Vec<_>>())
        };
    let mut input = [0u8; 64];
    (input[31], input[63]) = (2, 0xbb);
    let write = json!({
        "from": Account::Alice.address(),
        "to": passer,
        "input": Bytes::from(input),
        "maxFeePerGas": "0x3b9aca00",
        "maxPriorityFeePerGas": "0x0",
    });

    let genesis_root = canonical_root().await?;
    let mut simulated_write = Vec::new();
    for mode in modes {
        simulated_write
            .push(simulate(mode, json!("latest"), json!([{ "calls": [write] }, {}])).await?);
    }
    let tx = BaseTransactionRequest::default().to(passer).input(Bytes::from(input).into()).nonce(0);
    harness.build_block_from_transactions(vec![Account::Alice.sign_txn_request(tx)?.0]).await?;
    let written_root = canonical_root().await?;
    assert_ne!(written_root, genesis_root);
    for roots in simulated_write {
        assert_eq!(roots, vec![written_root.clone(); 2], "a write, then an empty block");
    }

    let slots = |entries: &[(u8, u8)]| -> Value {
        entries.iter().map(|&(key, value)| (slot(key).to_string(), json!(slot(value)))).collect()
    };
    for mode in modes {
        // The report's replay: the canonical write again, on the parent of its block.
        let roots = simulate(mode, json!("0x0"), json!([{ "calls": [write] }])).await?;
        assert_eq!(roots, vec![written_root.clone()]);
        let roots = simulate(
            mode,
            json!("latest"),
            json!([
                {},
                { "stateOverrides": { (passer.to_string()): { "stateDiff": slots(&[(2, 0)]) } } },
            ]),
        )
        .await?;
        assert_eq!(roots, vec![written_root.clone(), genesis_root.clone()]);
        // A replacement persists into later blocks, and a second one drops slot 2 and its
        // explicit zero slot.
        let replace = |entries| json!({ (passer.to_string()): { "state": slots(entries) } });
        let roots = simulate(
            mode,
            json!("latest"),
            json!([
                { "stateOverrides": replace(&[(1, 0xaa), (2, 0xbb)]) },
                {},
                { "stateOverrides": replace(&[(1, 0xaa), (3, 0)]) },
            ]),
        )
        .await?;
        assert_eq!(roots, vec![written_root.clone(), written_root.clone(), genesis_root.clone()]);
        // Clearing code, nonce, and balance removes the account under EIP-161 and wipes its
        // storage, producing the empty root. Adding a `stateDiff` keeps the account and its
        // untouched genesis slot 1 while zeroing slot 2.
        let cleared = json!({ (passer.to_string()): { "code": "0x" } });
        let roots = simulate(mode, json!("latest"), json!([{ "stateOverrides": cleared }])).await?;
        assert_eq!(roots, vec![json!(keccak256([0x80]))]);
        let diff_empty =
            json!({ (passer.to_string()): { "code": "0x", "stateDiff": slots(&[(2, 0)]) } });
        let roots =
            simulate(mode, json!("latest"), json!([{ "stateOverrides": diff_empty }])).await?;
        assert_eq!(roots, vec![genesis_root.clone()]);
    }

    // Each block after a passer override counts its slots against a 1,000,000-slot budget:
    // 3,000 slots over 256 blocks fit, 4,000 do not.
    let large = |count: u64| -> Value {
        let state: serde_json::Map<String, Value> = (1..=count)
            .map(|key| (B256::from(U256::from(key)).to_string(), json!(B256::with_last_byte(1))))
            .collect();
        json!([
            { "stateOverrides": { (passer.to_string()): { "state": state } } },
            { "blockOverrides": { "number": "0x101" } },
        ])
    };
    let roots = simulate(modes[0], json!("latest"), large(3_000)).await?;
    assert_eq!(roots.len(), 256);
    assert!(roots.iter().all(|root| *root == roots[0]), "filler blocks keep the override's root");
    let error = simulate(modes[0], json!("latest"), large(4_000)).await.unwrap_err();
    assert!(error.to_string().contains("Client adjustable limit reached"), "{error}");

    // Two blocks below the head, an untouched passer or a read-only SLOAD still reuses
    // genesis's root, but a write needs the historical trie beyond the proof window, so the
    // request fails.
    harness.build_block_from_transactions(vec![]).await?;
    assert_eq!(simulate(modes[0], json!("0x0"), json!([{}])).await?, vec![genesis_root.clone()]);
    let read = json!({ "from": Account::Alice.address(), "to": passer, "input": "0x" });
    assert_eq!(
        simulate(modes[0], json!("0x0"), json!([{ "calls": [read] }])).await?,
        vec![genesis_root],
    );
    let error = simulate(modes[0], json!("0x0"), json!([{ "calls": [write] }])).await.unwrap_err();
    assert!(error.to_string().contains("proof window"), "{error}");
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
        GenesisAccount::default().with_code(Some(BEACON_ROOTS_CODE.clone())),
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
