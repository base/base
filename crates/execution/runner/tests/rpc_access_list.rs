//! Wire checks for `eth_createAccessList`: the returned access list must cover every slot the
//! call reads once that list is attached, even when attaching it changes the gas left and with
//! it the path the call takes.

use std::sync::Arc;

use alloy_primitives::{Address, B256, U256};
use alloy_rpc_types::AccessListResult;
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::test_utils::TestHarness;
use base_test_utils::{Account, build_test_genesis_everest};
use serde_json::{Value, json};

/// Gas limit of every probe call.
const CALL_GAS_LIMIT: u64 = 100_000;

/// Amsterdam prices a zero-value call at 15k and adds 64 gas per access-list byte.
const CALL_BASE: u64 = 15_000;
const LIST_ADDRESS: u64 = 2_900 + 20 * 64;
const LIST_SLOT: u64 = 2_000 + 32 * 64;

/// Read slot 1 only below 80,000 gas: listing slot 0 drops the gas remaining
/// after its read from 82,893 to 76,665 despite the warm read discount.
const GAS_GATED_SECOND_READ: &str = "0x600054505a6201388011600e57005b6001545000";

/// Both slots listed, two warm reads and 32 gas of other opcodes.
const GAS_GATED_SECOND_READ_LISTED_GAS: u64 =
    CALL_BASE + LIST_ADDRESS + 2 * LIST_SLOT + 2 * 100 + 32;

/// Read slot 0 only above 77,000 gas: attaching the list drops gas from 84,998 to 76,770.
const GAS_GATED_READ: &str = "0x5a62012cc810600a57005b6000545000";

/// The listed path skips the read and spends 21 gas on other opcodes.
const GAS_GATED_READ_LISTED_GAS: u64 = CALL_BASE + LIST_ADDRESS + LIST_SLOT + 21;

async fn everest_harness() -> eyre::Result<TestHarness> {
    TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(build_test_genesis_everest())))
        .build()
        .await
}

/// A call from Alice to the probe deployed at Bob's address, with `access_list` attached.
fn probe_call(access_list: Value) -> Value {
    json!({
        "from": Account::Alice.address(),
        "to": Account::Bob.address(),
        "gas": format!("0x{CALL_GAS_LIMIT:x}"),
        "accessList": access_list,
    })
}

/// The access list naming `slots` of the probe at Bob's address.
fn probe_slots(slots: &[u64]) -> Value {
    let keys: Vec<B256> = slots.iter().map(|slot| B256::from(U256::from(*slot))).collect();
    json!([{ "address": Account::Bob.address(), "storageKeys": keys }])
}

fn listed_slots(result: &AccessListResult, address: Address) -> Vec<B256> {
    result
        .access_list
        .iter()
        .find(|item| item.address == address)
        .map(|item| item.storage_keys.clone())
        .unwrap_or_default()
}

/// A call that reads a second slot only once the first one is listed gets both slots, and the
/// gas it meters with both listed. Attaching the returned list returns it unchanged.
#[tokio::test]
async fn create_access_list_includes_slots_read_with_the_list_attached() -> eyre::Result<()> {
    let harness = everest_harness().await?;
    let client = harness.rpc_client()?;
    let bob = Account::Bob.address();
    let overrides = json!({ bob.to_string(): { "code": GAS_GATED_SECOND_READ } });
    let both_slots = vec![B256::from(U256::ZERO), B256::from(U256::from(1))];

    let result: AccessListResult = client
        .request("eth_createAccessList", json!([probe_call(json!([])), "latest", overrides]))
        .await?;
    assert_eq!(result.error, None);
    assert_eq!(listed_slots(&result, bob), both_slots);
    assert_eq!(result.gas_used, U256::from(GAS_GATED_SECOND_READ_LISTED_GAS));

    let again: AccessListResult = client
        .request(
            "eth_createAccessList",
            json!([probe_call(probe_slots(&[0, 1])), "latest", overrides]),
        )
        .await?;
    assert_eq!(again.access_list, result.access_list);
    assert_eq!(again.gas_used, result.gas_used);
    Ok(())
}

/// A listed slot of the call's recipient stays listed when attaching it makes the call skip the
/// read, so the list settles instead of alternating between runs.
#[tokio::test]
async fn create_access_list_keeps_listed_recipient_slots() -> eyre::Result<()> {
    let harness = everest_harness().await?;
    let client = harness.rpc_client()?;
    let bob = Account::Bob.address();
    let overrides = json!({ bob.to_string(): { "code": GAS_GATED_READ } });

    let result: AccessListResult = client
        .request("eth_createAccessList", json!([probe_call(json!([])), "latest", overrides]))
        .await?;
    assert_eq!(result.error, None);
    assert_eq!(listed_slots(&result, bob), vec![B256::ZERO]);
    assert_eq!(result.gas_used, U256::from(GAS_GATED_READ_LISTED_GAS));
    Ok(())
}
