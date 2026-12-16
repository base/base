//! Wire checks for `code` state overrides on precompile addresses: the override replaces the
//! precompile for `eth_call` and `eth_simulateV1`, as the execution-apis state override schema
//! specifies, while requests without the override keep the precompile's native output.

use alloy_primitives::{Address, address};
use base_node_runner::test_utils::TestHarness;
use serde_json::{Value, json};

/// The identity precompile, which returns its input unchanged.
const IDENTITY: Address = address!("0x0000000000000000000000000000000000000004");
/// `STOP`: empty runtime code, so a replaced precompile returns empty data and succeeds.
const REPLACEMENT_CODE: &str = "0x00";
/// Input whose native identity answer differs from the patched answer.
const INPUT: &str = "0x1234";

fn call(to: &Address, data: &str) -> Value {
    json!({ "to": to.to_string(), "input": data })
}

/// `eth_call` returns the patched code's output, not the precompile's.
#[tokio::test]
async fn eth_call_runs_code_overridden_at_a_precompile() -> eyre::Result<()> {
    let harness = TestHarness::builder().build().await?;
    let client = harness.rpc_client()?;
    let override_entry = json!({ "code": REPLACEMENT_CODE });

    let patched: Value = client
        .request(
            "eth_call",
            json!([call(&IDENTITY, INPUT), "latest", { IDENTITY.to_string(): override_entry }]),
        )
        .await?;
    assert_eq!(patched, json!("0x"), "the override code must replace the precompile");

    let native: Value =
        client.request("eth_call", json!([call(&IDENTITY, INPUT), "latest"])).await?;
    assert_eq!(native, json!(INPUT), "without the override the precompile must answer");

    // The override only rewrites the precompile at its own address: a code override at a
    // plain address keeps its old behavior, and other precompiles stay reachable.
    let sha256 = address!("0x0000000000000000000000000000000000000002");
    let sha_native: Value =
        client.request("eth_call", json!([call(&sha256, INPUT), "latest"])).await?;
    assert_eq!(
        sha_native,
        json!("0x3a103a4e5729ad68c02a678ae39accfbc0ae208096437401b7ceab63cca0622f"),
        "other precompiles must answer without the override"
    );
    Ok(())
}

/// `eth_simulateV1` returns the patched code's output, with and without `traceTransfers`.
#[tokio::test]
async fn eth_simulate_runs_code_overridden_at_a_precompile() -> eyre::Result<()> {
    let harness = TestHarness::builder().build().await?;
    let client = harness.rpc_client()?;
    let state_call = json!({
        "stateOverrides": { IDENTITY.to_string(): { "code": REPLACEMENT_CODE } },
        "calls": [call(&IDENTITY, INPUT)]
    });

    for trace_transfers in [false, true] {
        let blocks: Value = client
            .request(
                "eth_simulateV1",
                json!([{ "traceTransfers": trace_transfers, "blockStateCalls": [state_call] }, "latest"]),
            )
            .await?;
        let result = &blocks[0]["calls"][0];
        assert_eq!(result["status"], json!("0x1"), "the override code must succeed");
        assert_eq!(
            result["returnData"],
            json!("0x"),
            "the override code must replace the precompile (traceTransfers={trace_transfers})"
        );
    }

    let native: Value = client
        .request(
            "eth_simulateV1",
            json!([{ "blockStateCalls": [{
            "calls": [call(&IDENTITY, INPUT)]
        }] }, "latest"]),
        )
        .await?;
    assert_eq!(native[0]["calls"][0]["returnData"], json!(INPUT));
    Ok(())
}

/// Runtime that returns the 32-byte word `0x2a`, from the execution-apis fixture
/// `ethSimulate-override-precompile-code-without-move`.
const FIXTURE_CODE: &str = "0x602a60005260206000f3";
/// The fixture's expected return data.
const FIXTURE_RETURN: &str = "0x000000000000000000000000000000000000000000000000000000000000002a";

/// The execution-apis fixture, sent as written, returns the override code's output.
#[tokio::test]
async fn eth_simulate_matches_the_execution_apis_precompile_fixture() -> eyre::Result<()> {
    let harness = TestHarness::builder().build().await?;
    let client = harness.rpc_client()?;
    let blocks: Value = client
        .request(
            "eth_simulateV1",
            json!([{ "blockStateCalls": [{
                "stateOverrides": { IDENTITY.to_string(): { "code": FIXTURE_CODE } },
                "calls": [{
                    "from": "0xc000000000000000000000000000000000000000",
                    "to": IDENTITY.to_string(),
                    "input": INPUT
                }]
            }] }, "latest"]),
        )
        .await?;
    assert_eq!(blocks[0]["calls"][0]["returnData"], json!(FIXTURE_RETURN));
    Ok(())
}

/// Each precompile the report exercised (ecrecover, sha256, identity) runs the override code
/// under `eth_call`.
#[tokio::test]
async fn eth_call_replaces_each_reported_precompile() -> eyre::Result<()> {
    let harness = TestHarness::builder().build().await?;
    let client = harness.rpc_client()?;
    for precompile in [
        address!("0x0000000000000000000000000000000000000001"),
        address!("0x0000000000000000000000000000000000000002"),
        IDENTITY,
    ] {
        let patched: Value = client
            .request(
                "eth_call",
                json!([
                    call(&precompile, INPUT),
                    "latest",
                    { precompile.to_string(): { "code": FIXTURE_CODE } }
                ]),
            )
            .await?;
        assert_eq!(patched, json!(FIXTURE_RETURN), "override code must replace {precompile}");
    }
    Ok(())
}
