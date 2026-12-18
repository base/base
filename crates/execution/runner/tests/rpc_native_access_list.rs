//! Wire checks for native storage in `eth_createAccessList` and the gas it reports.

use std::{sync::Arc, time::Duration};

use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, bytes, keccak256, uint};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types::{AccessList, AccessListItem, AccessListResult};
use alloy_sol_types::{SolCall, SolError, SolValue};
use base_common_evm2::BaseSpecId;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    ActivationFeature, ActivationRegistryStorage, B20Variant, IActivationRegistry, IB20,
    IPolicyRegistry, PolicyRegistryStorage,
};
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::test_utils::TestHarness;
use base_test_utils::{
    Account, build_test_genesis_azul, build_test_genesis_cobalt, build_test_genesis_everest,
};
use evm2::{SpecId, Version};
use eyre::{OptionExt, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const ALICE: Address = Account::Alice.address();
const BOB: Address = Account::Bob.address();
const SPENDER: Address = Account::Charlie.address();
const PARENT: Address = Account::Deployer.address();
const REGISTRY: Address = ActivationRegistryStorage::ADDRESS;
const GENESIS: &str = "0x0";
const CALL_GAS: u64 = 500_000;
const BALANCE: u64 = 42;
// Frozen ERC-7201 namespaces: base.b20 and base.activation_registry, respectively.
const B20: U256 = uint!(0xc78b71fee795ddd74aff64ea9b2474194c938c3196430e10bb5f01ed48434000_U256);
const FEATURES: U256 =
    uint!(0x43ee1bbe25e988521cccd8b2c8fbd38c8287ebff8e074e825a70dfd3885cce00_U256);

fn token() -> Address {
    B20Variant::Stablecoin.compute_address(ALICE, B256::ZERO).0
}

fn balance_key(owner: Address) -> B256 {
    keccak256((owner, B20 + U256::from(4)).abi_encode())
}

fn allowance_key() -> B256 {
    let owner_slot = keccak256((ALICE, B20 + U256::from(5)).abi_encode());
    keccak256((SPENDER, owner_slot).abi_encode())
}

fn feature_key(feature: B256) -> B256 {
    keccak256((feature, FEATURES).abi_encode())
}

fn transfer_keys() -> Vec<B256> {
    vec![
        balance_key(ALICE),
        balance_key(BOB),
        (B20 + U256::from(9)).into(),
        (B20 + U256::from(11)).into(),
    ]
}

fn balance_read() -> Vec<u8> {
    IB20::balanceOfCall { account: ALICE }.abi_encode()
}

async fn harness(mut genesis: Genesis) -> Result<TestHarness> {
    genesis.alloc.insert(
        token(),
        GenesisAccount {
            // Nonempty code marks an initialized token; before Beryl this executes STOP.
            code: Some(bytes!("00")),
            storage: Some(
                [
                    (balance_key(ALICE), B256::from(U256::from(BALANCE))),
                    (allowance_key(), B256::with_last_byte(2)),
                ]
                .into(),
            ),
            ..Default::default()
        },
    );
    TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
        .build()
        .await
}

fn call(to: Address, data: Vec<u8>) -> Value {
    json!({"from": ALICE, "to": to, "data": Bytes::from(data), "gas": U256::from(CALL_GAS)})
}

fn item(address: Address, keys: impl Into<Vec<B256>>) -> AccessListItem {
    AccessListItem { address, storage_keys: keys.into() }
}

fn sorted(items: Vec<AccessListItem>) -> AccessList {
    let mut list = AccessList(items);
    list.sort();
    list
}

async fn output(client: &RpcClient, call: &Value, overrides: &Value) -> Result<Bytes> {
    Ok(client.request("eth_call", json!([call, GENESIS, overrides])).await?)
}

async fn access_list(
    client: &RpcClient,
    call: &Value,
    overrides: &Value,
) -> Result<AccessListResult> {
    let raw: Value =
        client.request("eth_createAccessList", json!([call, GENESIS, overrides])).await?;
    assert!(raw.get("error") != Some(&Value::Null), "success must omit error: {raw}");
    Ok(serde_json::from_value(raw)?)
}

async fn success(client: &RpcClient, call: &Value, overrides: &Value) -> Result<AccessList> {
    let result = access_list(client, call, overrides).await?;
    assert_eq!(result.error, None);
    Ok(result.access_list)
}

async fn simulate(
    client: &RpcClient,
    call: &Value,
    overrides: &Value,
    status: &str,
) -> Result<U256> {
    let payload = json!({
        "validation": false,
        "blockStateCalls": [{ "stateOverrides": overrides, "calls": [call] }],
    });
    let blocks: Value = client.request("eth_simulateV1", json!([payload, GENESIS])).await?;
    let simulated = &blocks[0]["calls"][0];
    assert_eq!(simulated["status"], status, "{simulated}");
    Ok(serde_json::from_value(simulated["gasUsed"].clone())?)
}

async fn assert_validation_error(
    harness: &TestHarness,
    call: &Value,
    overrides: &Value,
) -> Result<()> {
    // Check the envelope: a validation error must have no result, even a partial one.
    let response = tokio::time::timeout(Duration::from_secs(5), async {
        let (mut ws, _) = connect_async(harness.ws_url()).await?;
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_createAccessList",
            "params": [call, GENESIS, overrides],
        });
        ws.send(Message::Text(request.to_string().into())).await?;
        let reply = ws.next().await.ok_or_eyre("missing RPC response")??;
        serde_json::from_str::<Value>(reply.to_text()?).map_err(eyre::Report::from)
    })
    .await??;
    assert_eq!(response["id"], 1);
    assert!(response.get("result").is_none(), "{response}");
    assert_eq!(response["error"]["message"], "intrinsic gas too low");
    Ok(())
}

#[tokio::test]
async fn balance_of_by_fork() -> Result<()> {
    let mut beryl = build_test_genesis_cobalt();
    beryl.config.extra_fields.insert("base".into(), json!({"azul":0,"beryl":0}));
    let mut denim = build_test_genesis_cobalt();
    denim
        .config
        .extra_fields
        .insert("base".into(), json!({"azul":0,"beryl":0,"cobalt":0,"denim":0}));
    let read = call(token(), balance_read());
    for (genesis, installed) in [
        (build_test_genesis_azul(), false),
        (beryl, true),
        (build_test_genesis_cobalt(), true),
        (denim, true),
        (build_test_genesis_everest(), true),
    ] {
        let harness = harness(genesis).await?;
        let client = harness.rpc_client()?;
        let value = output(&client, &read, &Value::Null).await?;
        let list = success(&client, &read, &Value::Null).await?;
        if installed {
            assert_eq!(IB20::balanceOfCall::abi_decode_returns(&value)?, U256::from(BALANCE));
            assert_eq!(list, sorted(vec![item(token(), [balance_key(ALICE)])]));
        } else {
            assert!(value.is_empty());
            assert_eq!(list, AccessList::default());
        }
    }
    Ok(())
}

#[tokio::test]
async fn direct_b20_transfer() -> Result<()> {
    let harness = harness(build_test_genesis_everest()).await?;
    let transfer = call(token(), IB20::transferCall { to: BOB, amount: U256::ONE }.abi_encode());
    assert_eq!(
        success(&harness.rpc_client()?, &transfer, &Value::Null).await?,
        sorted(vec![item(token(), transfer_keys())])
    );
    Ok(())
}

#[tokio::test]
async fn static_registry() -> Result<()> {
    let harness = harness(build_test_genesis_everest()).await?;
    let feature = ActivationFeature::B20Stablecoin.id();
    let read = call(REGISTRY, IActivationRegistry::isActivatedCall { feature }.abi_encode());
    assert_eq!(
        success(&harness.rpc_client()?, &read, &Value::Null).await?,
        sorted(vec![item(REGISTRY, [feature_key(feature)])])
    );
    Ok(())
}

#[tokio::test]
async fn disabled_policy_cross_owner_and_first_pass_error() -> Result<()> {
    let harness = harness(build_test_genesis_cobalt()).await?;
    let client = harness.rpc_client()?;
    let feature = ActivationFeature::PolicyRegistry.id();
    let mut request = call(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::createPolicyCall {
            admin: ALICE,
            policyType: IPolicyRegistry::PolicyType::BLOCKLIST,
        }
        .abi_encode(),
    );
    let err = client.request::<_, Bytes>("eth_call", json!([request, GENESIS])).await.unwrap_err();
    assert_eq!(
        err.as_error_resp().and_then(|e| e.as_revert_data()),
        Some(IActivationRegistry::FeatureNotActivated { feature }.abi_encode().into())
    );
    let first = simulate(&client, &request, &Value::Null, "0x0").await?;
    let result = access_list(&client, &request, &Value::Null).await?;
    assert!(result.error.as_deref().is_some_and(|e| e.starts_with("execution reverted")));
    assert_eq!(result.access_list, sorted(vec![item(REGISTRY, [feature_key(feature)])]));
    // The reported gas is that of the reverting run with the returned list attached.
    request["accessList"] = json!(result.access_list);
    let replay = simulate(&client, &request, &Value::Null, "0x0").await?;
    assert_ne!(first, replay);
    assert_eq!(result.gas_used, replay);
    request["gas"] = json!("0x1");
    assert_validation_error(&harness, &request, &Value::Null).await
}

#[tokio::test]
async fn unused_override() -> Result<()> {
    let harness = harness(build_test_genesis_cobalt()).await?;
    let client = harness.rpc_client()?;
    let read = balance_key(ALICE);
    let unused = balance_key(BOB);
    let mut request = call(token(), balance_read());
    request["accessList"] = json!([item(token(), [unused, read, read])]);
    let overrides = json!({token().to_string(): { "stateDiff": {
        read.to_string(): B256::with_last_byte(17),
        unused.to_string(): B256::with_last_byte(18),
    }}});
    assert_eq!(
        IB20::balanceOfCall::abi_decode_returns(&output(&client, &request, &overrides).await?)?,
        U256::from(17)
    );
    // Listed slots are kept even when the run does not read them, and the natively read slot is
    // unioned with them once.
    assert_eq!(
        success(&client, &request, &overrides).await?,
        sorted(vec![item(token(), [read, unused])])
    );
    Ok(())
}

#[tokio::test]
async fn skipped_cold() -> Result<()> {
    let harness = harness(build_test_genesis_everest()).await?;
    let client = harness.rpc_client()?;
    let feature = B256::ZERO;
    let data = IActivationRegistry::isActivatedCall { feature }.abi_encode();
    let mut request = call(REGISTRY, data.clone());
    let expected = sorted(vec![item(REGISTRY, [feature_key(feature)])]);
    assert_eq!(success(&client, &request, &Value::Null).await?, expected);
    let version = Version::base(SpecId::from(BaseSpecId::new(BaseUpgrade::Everest)));
    let input = Bytes::from(data.clone());
    // Enough for dispatch and a warm SLOAD, but less than the cold surcharge.
    let limit = |entries: u64| {
        let (intrinsic, floor) = evm2::ethereum::intrinsic_and_floor_gas(
            &version,
            ALICE,
            TxKind::Call(REGISTRY),
            &input,
            entries,
            entries,
            U256::ZERO,
        );
        U256::from(1_000 + intrinsic.max(floor))
    };
    request["gas"] = json!(limit(0));
    let cold = access_list(&client, &request, &Value::Null).await?;
    assert!(cold.error.as_deref().is_some_and(|e| e.starts_with("out of gas:")), "{cold:?}");
    assert_eq!(cold.gas_used, limit(0));
    assert_eq!(cold.access_list, AccessList::default());
    request["gas"] = json!(limit(1));
    request["accessList"] = json!(expected);
    assert!(!IActivationRegistry::isActivatedCall::abi_decode_returns(
        &output(&client, &request, &Value::Null).await?
    )?);
    assert_eq!(success(&client, &request, &Value::Null).await?, expected);
    Ok(())
}

/// The spender reads slot zero, forwards transferFrom calldata, and returns (CALL status,
/// token return word). In the rollback case the same two words become the revert data.
fn spender_code(revert: bool) -> String {
    let exit = if revert { "fd" } else { "f3" };
    format!("0x5f5450365f5f3760206020365f5f73{:x}5af15f5260405f{exit}", token())
}

fn transfer_from() -> Vec<u8> {
    IB20::transferFromCall { from: ALICE, to: BOB, amount: U256::ONE }.abi_encode()
}

fn routed_slots() -> AccessList {
    let mut keys = transfer_keys();
    keys.push(allowance_key());
    sorted(vec![item(token(), keys), item(SPENDER, [B256::ZERO])])
}

#[tokio::test]
async fn routed_b20() -> Result<()> {
    let harness = harness(build_test_genesis_everest()).await?;
    let client = harness.rpc_client()?;
    let overrides = json!({ SPENDER.to_string(): { "code": spender_code(false) } });
    let mut request = call(SPENDER, transfer_from());
    // The inspector already has this dynamic token slot. Union it once with the native keys.
    request["accessList"] = json!([item(token(), [allowance_key(), allowance_key()])]);
    assert_eq!(output(&client, &request, &overrides).await?.as_ref(), (true, true).abi_encode());
    assert_eq!(success(&client, &request, &overrides).await?, routed_slots());
    Ok(())
}

#[tokio::test]
async fn reverted_frame() -> Result<()> {
    let harness = harness(build_test_genesis_everest()).await?;
    let client = harness.rpc_client()?;
    // CALL the child with the first 100 bytes. Save its status at 0 and revert data at 32.
    // STATICCALL balanceOf with the trailing 36 bytes, returning its result at offset 96.
    let parent = format!(
        "0x60645f5f376040602060645f5f73{SPENDER:x}5af15f5260246064608037602060606024608073{:x}5afa5060805ff3",
        token()
    );
    let overrides = json!({
        SPENDER.to_string(): { "code": spender_code(true) },
        PARENT.to_string(): { "code": parent },
    });
    let mut data = transfer_from();
    data.extend(balance_read());
    let request = call(PARENT, data);
    // The child reverted *after* a successful transfer; the parent sees Alice's original balance.
    assert_eq!(
        output(&client, &request, &overrides).await?.as_ref(),
        (false, true, true, U256::from(BALANCE)).abi_encode()
    );
    assert_eq!(success(&client, &request, &overrides).await?, routed_slots());
    Ok(())
}

#[tokio::test]
async fn compatibility() -> Result<()> {
    for genesis in [build_test_genesis_azul(), build_test_genesis_cobalt()] {
        let harness = harness(genesis).await?;
        let client = harness.rpc_client()?;
        // SLOAD zero twice, then BALANCE of an address not in the caller list.
        let code = format!("0x5f54505f545073{PARENT:x}3100");
        let overrides = json!({ SPENDER.to_string(): { "code": code } });
        let mut request = call(SPENDER, vec![]);
        let k1 = B256::with_last_byte(1);
        let k2 = B256::with_last_byte(2);
        request["accessList"] =
            json!([item(BOB, [k2, k2]), item(SPENDER, [k1]), item(ALICE, [k1]), item(BOB, [k1])]);
        // Listed slots are kept, including those of the sender and the recipient.
        assert_eq!(
            success(&client, &request, &overrides).await?,
            sorted(vec![
                item(SPENDER, [B256::ZERO, k1]),
                item(ALICE, [k1]),
                item(BOB, [k1, k2]),
                item(PARENT, []),
            ])
        );
    }
    Ok(())
}

#[tokio::test]
async fn gas_replay() -> Result<()> {
    let harness = harness(build_test_genesis_cobalt()).await?;
    let client = harness.rpc_client()?;
    let mut request = call(token(), balance_read());
    let first = simulate(&client, &request, &Value::Null, "0x1").await?;
    let result = access_list(&client, &request, &Value::Null).await?;
    assert_eq!(result.error, None);
    assert_eq!(result.access_list, sorted(vec![item(token(), [balance_key(ALICE)])]));
    request["accessList"] = json!(result.access_list);
    let replay = simulate(&client, &request, &Value::Null, "0x1").await?;
    assert_ne!(first, replay);
    assert_eq!(result.gas_used, replay);
    Ok(())
}

#[tokio::test]
async fn replay_execution_error() -> Result<()> {
    let harness = harness(build_test_genesis_cobalt()).await?;
    let client = harness.rpc_client()?;
    // SLOAD zero, then revert if GAS < 25,000. The list's address charge makes only the
    // replay take this branch. Both gas budgets exceed intrinsic gas.
    let overrides = json!({ BOB.to_string(): { "code": "0x5f54506161a85a10600c57005b5f5ffd" } });
    let mut request = call(BOB, vec![]);
    request["gas"] = json!(U256::from(50_000));
    let first = simulate(&client, &request, &overrides, "0x1").await?;
    let result = access_list(&client, &request, &overrides).await?;
    assert!(
        result.error.as_deref().is_some_and(|e| e.starts_with("execution reverted")),
        "{result:?}"
    );
    assert_eq!(result.access_list, sorted(vec![item(BOB, [B256::ZERO])]));
    request["accessList"] = json!(result.access_list);
    let replay = simulate(&client, &request, &overrides, "0x0").await?;
    assert_ne!(first, replay);
    assert_eq!(result.gas_used, replay);
    Ok(())
}

#[tokio::test]
async fn replay_validation_error() -> Result<()> {
    let harness = harness(build_test_genesis_cobalt()).await?;
    let client = harness.rpc_client()?;
    let overrides = json!({ BOB.to_string(): { "code": "0x5f5400" } }); // SLOAD zero, STOP
    let mut request = call(BOB, vec![]);
    assert_eq!(
        success(&client, &request, &overrides).await?,
        sorted(vec![item(BOB, [B256::ZERO])])
    );
    let metered = simulate(&client, &request, &overrides, "0x1").await?;
    let version = Version::base(SpecId::from(BaseSpecId::new(BaseUpgrade::Cobalt)));
    let (intrinsic, floor) = evm2::ethereum::intrinsic_and_floor_gas(
        &version,
        ALICE,
        TxKind::Call(BOB),
        &Bytes::new(),
        1,
        1,
        U256::ZERO,
    );
    let intrinsic = intrinsic.max(floor);
    assert!(metered < U256::from(intrinsic));
    request["gas"] = json!(metered);
    assert_eq!(simulate(&client, &request, &overrides, "0x1").await?, metered);
    assert_validation_error(&harness, &request, &overrides).await
}
