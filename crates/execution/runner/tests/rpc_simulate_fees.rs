//! Wire checks that `eth_simulateV1` charges the fees a real block charges.

use std::sync::Arc;

use alloy_primitives::{Address, B256, U256};
use base_common_consensus::Predeploys;
use base_common_evm::L1BlockInfo;
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::test_utils::TestHarness;
use base_test_utils::{Account, build_test_genesis};
use serde_json::{Value, json};

/// A validated simulation charges the L1 data fee, so it rejects a sender the transaction pool
/// would reject, and with the fee funded it succeeds; an unvalidated one charges nothing either way.
#[tokio::test]
async fn validated_simulation_charges_the_l1_data_fee() -> eyre::Result<()> {
    const GAS: u64 = 21_000;
    const MAX_FEE_PER_GAS: u64 = 10_000_000_000;
    const L1_BASE_FEE: u64 = 1_000_000_000_000;
    const BASE_FEE_SCALAR: u32 = 1_000_000;

    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(build_test_genesis())))
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let sender = Address::with_last_byte(0x5a);
    let execution_cost = U256::from(GAS * MAX_FEE_PER_GAS);
    let mut scalars = [0u8; 32];
    scalars[L1BlockInfo::BASE_FEE_SCALAR_OFFSET..][..4]
        .copy_from_slice(&BASE_FEE_SCALAR.to_be_bytes());

    // Funds the sender with `balance` and sets a non-zero L1 data fee.
    let simulate = |balance: U256, validation: bool| {
        json!([{
            "blockStateCalls": [{
                "stateOverrides": {
                    (Predeploys::L1_BLOCK_INFO.to_string()): { "stateDiff": {
                        (B256::from(L1BlockInfo::L1_BASE_FEE_SLOT).to_string()):
                            B256::from(U256::from(L1_BASE_FEE)),
                        (B256::from(L1BlockInfo::ECOTONE_L1_FEE_SCALARS_SLOT).to_string()):
                            B256::from(scalars),
                    } },
                    (sender.to_string()): { "balance": balance },
                },
                "calls": [{
                    "from": sender,
                    "to": Account::Bob.address(),
                    "gas": U256::from(GAS),
                    "maxFeePerGas": U256::from(MAX_FEE_PER_GAS),
                    "maxPriorityFeePerGas": U256::ZERO,
                }],
            }],
            "validation": validation,
        }, "latest"])
    };
    let status = |response: &Value| response[0]["calls"][0]["status"].clone();

    // Enough for execution but not the L1 data fee: the pool would refuse this sender, and so
    // must a validated simulation.
    let short: Result<Value, _> =
        client.request("eth_simulateV1", simulate(execution_cost, true)).await;
    let err = short.expect_err("validated simulation must charge the L1 data fee");
    assert!(err.to_string().contains("insufficient funds"), "unexpected error: {err}");

    // Funded for the L1 data fee too, the validated simulation succeeds.
    let funded: Value = client
        .request(
            "eth_simulateV1",
            simulate(execution_cost + U256::from(10).pow(U256::from(18)), true),
        )
        .await?;
    assert_eq!(status(&funded), json!("0x1"));

    // Without validation fees are not charged, so the same balance suffices.
    let unvalidated: Value =
        client.request("eth_simulateV1", simulate(execution_cost, false)).await?;
    assert_eq!(status(&unvalidated), json!("0x1"));

    Ok(())
}
