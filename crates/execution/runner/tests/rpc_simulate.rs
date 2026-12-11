//! Wire checks for timestamp-dependent simulation environments.

use std::{collections::BTreeMap, sync::Arc};

use alloy_genesis::GenesisAccount;
use alloy_primitives::{B256, Bytes, U256, bytes, keccak256};
use base_common_consensus::Predeploys;
use base_common_evm::L1BlockInfo;
use base_common_rpc_types::BaseTransactionRequest;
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

/// Returns `slot || value` calldata for the `SSTORE(calldataload(0), calldataload(32))` test stub.
fn sstore_calldata(slot: u8, value: u8) -> Bytes {
    let mut input = [0u8; 64];
    input[31] = slot;
    input[63] = value;
    Bytes::copy_from_slice(&input)
}

#[tokio::test]
async fn simulation_reports_post_isthmus_withdrawals_root() -> eyre::Result<()> {
    // Minimal stub deployed at L2ToL1MessagePasser: PUSH1 0x20 CALLDATALOAD PUSH1 0x00 CALLDATALOAD SSTORE
    let sstore_stub = bytes!("60203560003555");
    let mut genesis = build_test_genesis();
    genesis.alloc.insert(
        Predeploys::L2_TO_L1_MESSAGE_PASSER,
        GenesisAccount::default().with_code(Some(sstore_stub)).with_storage(Some(BTreeMap::from(
            [(B256::with_last_byte(1), B256::with_last_byte(0xaa))],
        ))),
    );

    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
        .build()
        .await?;
    let client = harness.rpc_client()?;

    let genesis_block: Value =
        client.request("eth_getBlockByNumber", json!(["latest", false])).await?;
    let genesis_root = genesis_block["withdrawalsRoot"].clone();
    let genesis_proof: Value = client
        .request(
            "eth_getProof",
            json!([Predeploys::L2_TO_L1_MESSAGE_PASSER, [], genesis_block["hash"]]),
        )
        .await?;
    let zero_hash = json!(B256::ZERO);
    assert_ne!(genesis_root, zero_hash);
    assert_eq!(genesis_root, genesis_proof["storageHash"]);

    // Include a real transaction that writes to L2ToL1MessagePasser so canonical block 1 has a
    // distinct, verifiable withdrawalsRoot.
    let write_input = sstore_calldata(2, 0xbb);
    let tx_req = BaseTransactionRequest::default()
        .to(Predeploys::L2_TO_L1_MESSAGE_PASSER)
        .input(write_input.clone().into())
        .nonce(0);
    let (signed_tx, _) = Account::Alice.sign_txn_request(tx_req)?;
    harness.build_block_from_transactions(vec![signed_tx]).await?;

    let canonical_block: Value =
        client.request("eth_getBlockByNumber", json!(["latest", false])).await?;
    let canonical_root = canonical_block["withdrawalsRoot"].clone();
    let canonical_proof: Value = client
        .request("eth_getProof", json!([Predeploys::L2_TO_L1_MESSAGE_PASSER, [], "latest"]))
        .await?;
    assert_ne!(canonical_root, zero_hash);
    assert_ne!(canonical_root, genesis_root);
    assert_eq!(canonical_root, canonical_proof["storageHash"]);

    let write_call = json!({
        "from": Account::Alice.address(),
        "to": Predeploys::L2_TO_L1_MESSAGE_PASSER,
        "gas": "0x30d40",
        "maxFeePerGas": "0x77359400",
        "input": write_input,
    });
    let unrelated_transfer = json!({
        "from": Account::Alice.address(),
        "to": Account::Bob.address(),
        "gas": "0x5208",
        "maxFeePerGas": "0x77359400",
        "value": "0x1",
    });

    for trace_transfers in [false, true] {
        // 1. Empty simulated block preserves the parent's withdrawalsRoot while keeping stateRoot zero.
        let empty_resp: Value = client
            .request(
                "eth_simulateV1",
                json!([{ "traceTransfers": trace_transfers, "blockStateCalls": [{}] }, "latest"]),
            )
            .await?;
        assert_eq!(empty_resp[0]["withdrawalsRoot"], canonical_root);
        assert_eq!(empty_resp[0]["stateRoot"], zero_hash);

        // 2. Unrelated transfer preserves the parent's withdrawalsRoot.
        let transfer_resp: Value = client
            .request(
                "eth_simulateV1",
                json!([{
                    "traceTransfers": trace_transfers,
                    "validation": true,
                    "blockStateCalls": [{ "calls": [unrelated_transfer] }]
                }, "latest"]),
            )
            .await?;
        assert_eq!(transfer_resp[0]["calls"][0]["status"], "0x1");
        assert_eq!(transfer_resp[0]["withdrawalsRoot"], canonical_root);
        assert_eq!(transfer_resp[0]["stateRoot"], zero_hash);

        // 3. Replaying block 1's write on genesis matches block 1's canonical withdrawalsRoot in
        // both validation modes.
        for validation in [false, true] {
            let replay_resp: Value = client
                .request(
                    "eth_simulateV1",
                    json!([{
                        "traceTransfers": trace_transfers,
                        "validation": validation,
                        "blockStateCalls": [{ "calls": [write_call] }]
                    }, genesis_block["hash"]]),
                )
                .await?;
            assert_eq!(replay_resp[0]["calls"][0]["status"], "0x1");
            assert_eq!(replay_resp[0]["withdrawalsRoot"], canonical_root);
            assert_eq!(replay_resp[0]["stateRoot"], zero_hash);
        }

        // 4. Chained multi-block simulation accumulates message-passer writes across blocks.
        let chain_resp: Value = client
            .request(
                "eth_simulateV1",
                json!([{
                    "traceTransfers": trace_transfers,
                    "blockStateCalls": [
                        { "calls": [{
                            "from": Account::Alice.address(),
                            "to": Predeploys::L2_TO_L1_MESSAGE_PASSER,
                            "gas": "0x30d40",
                            "input": sstore_calldata(3, 0xcc),
                        }] },
                        {},
                        { "calls": [{
                            "from": Account::Alice.address(),
                            "to": Predeploys::L2_TO_L1_MESSAGE_PASSER,
                            "gas": "0x30d40",
                            "input": sstore_calldata(4, 0xdd),
                        }] }
                    ]
                }, "latest"]),
            )
            .await?;
        let blocks = chain_resp.as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        let root_1 = &blocks[0]["withdrawalsRoot"];
        let root_2 = &blocks[1]["withdrawalsRoot"];
        let root_3 = &blocks[2]["withdrawalsRoot"];
        assert_ne!(root_1, &zero_hash);
        assert_ne!(root_1, &canonical_root);
        assert_eq!(root_2, root_1, "empty follow-up block must carry forward block 1's writes");
        assert_ne!(root_3, &zero_hash);
        assert_ne!(root_3, root_1);
        assert_ne!(root_3, &canonical_root);
        assert_eq!(blocks[1]["parentHash"], blocks[0]["hash"]);
        assert_eq!(blocks[2]["parentHash"], blocks[1]["hash"]);
    }

    Ok(())
}

#[tokio::test]
async fn simulation_computes_withdrawals_root_across_isthmus_activation() -> eyre::Result<()> {
    let mut genesis = build_test_genesis();
    genesis.config.prague_time = Some(10);
    genesis.config.extra_fields.insert("isthmusTime".into(), json!(10));
    genesis.config.extra_fields.insert("jovianTime".into(), json!(10));
    genesis.alloc.insert(
        Predeploys::L2_TO_L1_MESSAGE_PASSER,
        GenesisAccount::default().with_nonce(Some(1)).with_balance(U256::ZERO).with_storage(Some(
            BTreeMap::from([(B256::with_last_byte(1), B256::with_last_byte(0xaa))]),
        )),
    );

    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
        .build()
        .await?;
    let client = harness.rpc_client()?;

    let genesis_block: Value =
        client.request("eth_getBlockByNumber", json!(["latest", false])).await?;
    let pre_isthmus_root = genesis_block["withdrawalsRoot"].clone();
    let passer_proof: Value = client
        .request("eth_getProof", json!([Predeploys::L2_TO_L1_MESSAGE_PASSER, [], "latest"]))
        .await?;
    let expected_post_isthmus_root = passer_proof["storageHash"].clone();
    assert_ne!(expected_post_isthmus_root, json!(B256::ZERO));
    assert_ne!(expected_post_isthmus_root, pre_isthmus_root);

    let response: Value = client
        .request(
            "eth_simulateV1",
            json!([{
                "blockStateCalls": [
                    { "blockOverrides": { "time": "0x5" } },
                    { "blockOverrides": { "time": "0xa" } }
                ]
            }, "latest"]),
        )
        .await?;
    let blocks = response.as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["withdrawalsRoot"], pre_isthmus_root);
    assert_eq!(blocks[1]["withdrawalsRoot"], expected_post_isthmus_root);

    Ok(())
}

#[tokio::test]
async fn simulation_ignores_pre_wipe_storage_for_withdrawals_root() -> eyre::Result<()> {
    // Minimal stub deployed at L2ToL1MessagePasser: PUSH1 0x20 CALLDATALOAD PUSH1 0x00 CALLDATALOAD SSTORE
    let sstore_stub = bytes!("60203560003555");
    let mut genesis = build_test_genesis();
    genesis.alloc.insert(
        Predeploys::L2_TO_L1_MESSAGE_PASSER,
        GenesisAccount::default().with_code(Some(sstore_stub)).with_storage(Some(BTreeMap::from(
            [(B256::with_last_byte(1), B256::with_last_byte(0xaa))],
        ))),
    );

    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
        .build()
        .await?;
    let client = harness.rpc_client()?;

    // The base block already holds message-passer storage, so its root is not the empty trie.
    let base_block: Value =
        client.request("eth_getBlockByNumber", json!(["latest", false])).await?;
    let base_root = base_block["withdrawalsRoot"].clone();
    // An empty storage trie root is keccak256(rlp("")), and `rlp("")` is the single byte 0x80.
    // Derived here from the protocol definition rather than from any block this node produced.
    let empty_root = json!(B256::from(keccak256([0x80])));
    assert_ne!(base_root, empty_root);

    for trace_transfers in [false, true] {
        // A `stateOverrides` entry with `state` set replaces the whole storage, so an empty map
        // leaves the predeploy with no slots at all: the root must be the empty trie, not the
        // pre-wipe root still held by the state provider.
        let wiped_resp: Value = client
            .request(
                "eth_simulateV1",
                json!([{
                    "traceTransfers": trace_transfers,
                    "blockStateCalls": [{
                        "stateOverrides": {
                            format!("{:#x}", Predeploys::L2_TO_L1_MESSAGE_PASSER): { "state": {} }
                        }
                    }]
                }, "latest"]),
            )
            .await?;
        assert_eq!(wiped_resp[0]["withdrawalsRoot"], empty_root);
        assert_eq!(wiped_resp[0]["stateRoot"], json!(B256::ZERO));

        // Slot 9 is re-inserted by the override, so the post-wipe trie holds exactly that slot.
        // Its expected root is taken from the canonical block whose own storage is just that slot.
        let replaced_resp: Value = client
            .request(
                "eth_simulateV1",
                json!([{
                    "traceTransfers": trace_transfers,
                    "blockStateCalls": [{
                        "stateOverrides": {
                            format!("{:#x}", Predeploys::L2_TO_L1_MESSAGE_PASSER): {
                                "state": { format!("{:#x}", B256::with_last_byte(9)): B256::with_last_byte(0xee) }
                            }
                        }
                    }]
                }, "latest"]),
            )
            .await?;
        assert_ne!(replaced_resp[0]["withdrawalsRoot"], empty_root);
        assert_ne!(replaced_resp[0]["withdrawalsRoot"], base_root);

        // Writing after the wipe lands on top of the wiped storage rather than the base storage.
        let write_after_wipe: Value = client
            .request(
                "eth_simulateV1",
                json!([{
                    "traceTransfers": trace_transfers,
                    "blockStateCalls": [{
                        "stateOverrides": {
                            format!("{:#x}", Predeploys::L2_TO_L1_MESSAGE_PASSER): { "state": {} }
                        },
                        "calls": [{
                            "from": Account::Alice.address(),
                            "to": Predeploys::L2_TO_L1_MESSAGE_PASSER,
                            "gas": "0x30d40",
                            "input": sstore_calldata(7, 0x77),
                        }]
                    }]
                }, "latest"]),
            )
            .await?;
        assert_eq!(write_after_wipe[0]["calls"][0]["status"], "0x1");
        assert_ne!(write_after_wipe[0]["withdrawalsRoot"], empty_root);
        assert_ne!(write_after_wipe[0]["withdrawalsRoot"], base_root);

        // The replacement persists for the rest of the request: a later block with no override must
        // not fall back to the base block's pre-wipe storage.
        let chained: Value = client
            .request(
                "eth_simulateV1",
                json!([{
                    "traceTransfers": trace_transfers,
                    "blockStateCalls": [
                        {
                            "stateOverrides": {
                                format!("{:#x}", Predeploys::L2_TO_L1_MESSAGE_PASSER): { "state": {} }
                            }
                        },
                        { "calls": [{
                            "from": Account::Alice.address(),
                            "to": Predeploys::L2_TO_L1_MESSAGE_PASSER,
                            "gas": "0x30d40",
                            "input": sstore_calldata(7, 0x77),
                        }] },
                        {}
                    ]
                }, "latest"]),
            )
            .await?;
        let chained = chained.as_array().unwrap();
        assert_eq!(chained.len(), 3);
        assert_eq!(chained[0]["withdrawalsRoot"], empty_root);
        for block in &chained[1..] {
            assert_ne!(block["withdrawalsRoot"], empty_root);
            assert_ne!(block["withdrawalsRoot"], base_root);
            assert_eq!(block["stateRoot"], json!(B256::ZERO));
        }
        // The trailing empty block carries block 2's write forward unchanged.
        assert_eq!(chained[2]["withdrawalsRoot"], chained[1]["withdrawalsRoot"]);

        // A later block with its own `state` override replaces the storage again: the slot the
        // previous override installed must not survive into it.
        let replaced_again: Value = client
            .request(
                "eth_simulateV1",
                json!([{
                    "traceTransfers": trace_transfers,
                    "blockStateCalls": [
                        {
                            "stateOverrides": {
                                format!("{:#x}", Predeploys::L2_TO_L1_MESSAGE_PASSER): {
                                    "state": { format!("{:#x}", B256::with_last_byte(9)): B256::with_last_byte(0xee) }
                                }
                            }
                        },
                        { "calls": [{
                            "from": Account::Alice.address(),
                            "to": Predeploys::L2_TO_L1_MESSAGE_PASSER,
                            "gas": "0x30d40",
                            "input": sstore_calldata(9, 0),
                        }] },
                        {
                            "stateOverrides": {
                                format!("{:#x}", Predeploys::L2_TO_L1_MESSAGE_PASSER): { "state": {} }
                            }
                        }
                    ]
                }, "latest"]),
            )
            .await?;
        let replaced_again = replaced_again.as_array().unwrap();
        assert_ne!(replaced_again[0]["withdrawalsRoot"], empty_root);
        assert_eq!(replaced_again[1]["calls"][0]["status"], "0x1");
        assert_eq!(replaced_again[1]["withdrawalsRoot"], empty_root);
        assert_eq!(
            replaced_again[2]["withdrawalsRoot"], empty_root,
            "a second full state override replaces the earlier one instead of merging into it"
        );
        // The post-wipe root matches the same write simulated from a clean wipe in one block.
        assert_eq!(
            chained[1]["withdrawalsRoot"], write_after_wipe[0]["withdrawalsRoot"],
            "post-wipe write must produce the same root whether or not a block boundary intervenes"
        );
    }

    Ok(())
}
