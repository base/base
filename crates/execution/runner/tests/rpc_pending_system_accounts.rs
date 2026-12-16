//! Wire checks for pending-state simulations across the Everest system-account transition:
//! `eth_call` at `pending` must see the code stub the first Everest block plants at the 2D
//! nonce manager system account, matching the state of the block the node will produce.

use std::sync::Arc;

use alloy_primitives::address;
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::test_utils::TestHarness;
use base_test_utils::{Account, build_test_genesis_cobalt};
use serde_json::json;

/// The code-less 2D nonce manager system account (EIP-8430 `NONCE_MANAGER_ADDRESS`).
const NONCE_MANAGER: alloy_primitives::Address =
    address!("813000000000000000000000000000000000aa01");
/// Runtime of `PUSH20 nonceManager EXTCODESIZE`: returns the size of the nonce manager's
/// code — 1 once the Everest transition plants the `0xEF` stub, 0 while it is still
/// code-less.
fn extcodesize_code() -> String {
    format!("0x73{}3b60005260206000f3", NONCE_MANAGER.to_checksum(None).trim_start_matches("0x"))
}

/// Genesis at timestamp 1 with Denim and Everest active from the pending block's scheduled
/// timestamp (1): the genesis state carries no stub (the executor never ran), while the
/// pending forecast must plant it, matching the first block the node produces.
fn everest_at_pending_genesis() -> BaseChainSpec {
    let mut genesis = build_test_genesis_cobalt();
    genesis.config.extra_fields.insert(
        "base".to_string(),
        json!({ "azul": 0, "beryl": 0, "cobalt": 0, "denim": 1, "everest": 1 }),
    );
    BaseChainSpec::from_genesis(genesis)
}

#[tokio::test]
async fn pending_calls_see_the_everest_system_account_stub() -> eyre::Result<()> {
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(everest_at_pending_genesis()))
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let alice = Account::Alice.address();
    let bob = Account::Bob.address();

    // Run the EXTCODESIZE probe at Bob via a state override, at latest and at pending.
    let overrides = json!({ bob.to_string(): { "code": extcodesize_code() } });
    let call = json!({ "from": alice, "to": bob, "gas": "0x10000" });
    let latest: String =
        client.request("eth_call", json!([call, "latest", overrides.clone()])).await?;
    let pending: String = client.request("eth_call", json!([call, "pending", overrides])).await?;

    let latest = latest.trim_start_matches("0x").trim_start_matches('0');
    let pending = pending.trim_start_matches("0x").trim_start_matches('0');
    assert_eq!(latest, "", "before Everest the nonce manager is code-less");
    assert_eq!(pending, "1", "pending must see the 0xEF stub the first Everest block plants");
    Ok(())
}

#[tokio::test]
async fn latest_state_is_untouched_by_the_forecast() -> eyre::Result<()> {
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(everest_at_pending_genesis()))
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let alice = Account::Alice.address();
    let bob = Account::Bob.address();

    // Run a pending call first so the forecast actually runs, then check the persisted
    // state still has no stub: the forecast must only affect the simulated view.
    let overrides = json!({ bob.to_string(): { "code": extcodesize_code() } });
    let call = json!({ "from": alice, "to": bob, "gas": "0x10000" });
    let _pending: String = client.request("eth_call", json!([call, "pending", overrides])).await?;
    let code: String = client.request("eth_getCode", json!([NONCE_MANAGER, "latest"])).await?;
    assert_eq!(code, "0x", "the latest state has no stub planted");
    Ok(())
}

/// `INonceManager.getNonce(address,uint256)` selector.
const GET_NONCE_SELECTOR: &str = "89535803";

#[tokio::test]
async fn pending_calls_reach_the_nonce_manager_precompile_behind_the_stub() -> eyre::Result<()> {
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(everest_at_pending_genesis()))
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let alice = Account::Alice.address();

    // The forecast plants the `0xEF` stub at the nonce manager. Calls to it must still run the
    // precompile, as in the next block; running the stub would halt on the invalid opcode.
    let input = format!(
        "0x{GET_NONCE_SELECTOR}{:0>64}{:0>64}",
        alice.to_string().trim_start_matches("0x").to_lowercase(),
        "1"
    );
    let call = json!({ "from": alice, "to": NONCE_MANAGER, "input": input, "gas": "0x100000" });
    let nonce: String = client.request("eth_call", json!([call, "pending"])).await?;
    assert_eq!(nonce, format!("0x{}", "0".repeat(64)), "an unused nonce key reads as 0");
    Ok(())
}
