//! Wire checks for the gas bound on `debug_executePayload`: the gas a payload can use is capped by
//! `--rpc.gascap`, or by the parent block's gas limit when that is higher.

use std::sync::Arc;

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, TxKind};
use alloy_provider::Provider;
use base_common_consensus::{BaseTxEnvelope, TxDeposit};
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::test_utils::TestHarness;
use base_test_utils::build_test_genesis;
use serde_json::{Value, json};

/// A node with `--rpc.gascap` set, and its genesis block, the parent of each executed payload.
struct Node {
    harness: TestHarness,
    parent_hash: B256,
    parent_timestamp: u64,
}

impl Node {
    async fn start(rpc_gas_cap: u64) -> eyre::Result<Self> {
        let harness = TestHarness::builder()
            .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(build_test_genesis())))
            .with_rpc_gas_cap(rpc_gas_cap)
            .build()
            .await?;
        let parent = harness.provider().get_block_by_number(0.into()).await?.expect("genesis");
        Ok(Self {
            harness,
            parent_hash: parent.header.hash,
            parent_timestamp: parent.header.timestamp,
        })
    }

    /// Calls `debug_executePayload` on the genesis block for a block with `gas_limit`, holding a
    /// deposit with `deposit_gas_limit` if given.
    async fn execute_payload(
        &self,
        gas_limit: u64,
        deposit_gas_limit: Option<u64>,
    ) -> Result<Value, String> {
        let transactions: Vec<Bytes> = deposit_gas_limit
            .map(|gas_limit| {
                BaseTxEnvelope::from(TxDeposit {
                    from: Address::repeat_byte(1),
                    to: TxKind::Call(Address::repeat_byte(2)),
                    gas_limit,
                    ..Default::default()
                })
                .encoded_2718()
                .into()
            })
            .into_iter()
            .collect();
        let attributes = json!({
            "timestamp": format!("0x{:x}", self.parent_timestamp + 2),
            "prevRandao": B256::ZERO,
            "suggestedFeeRecipient": "0x0000000000000000000000000000000000000000",
            "withdrawals": [],
            "parentBeaconBlockRoot": B256::ZERO,
            "transactions": transactions,
            "noTxPool": true,
            "gasLimit": format!("0x{gas_limit:x}"),
            "eip1559Params": "0x0000000000000000",
            "minBaseFee": 0,
        });
        let client = self.harness.rpc_client().map_err(|err| err.to_string())?;
        client
            .request("debug_executePayload", (self.parent_hash, attributes))
            .await
            .map_err(|err| err.to_string())
    }
}

#[tokio::test]
async fn execute_payload_bounds_gas_by_rpc_gas_cap() -> eyre::Result<()> {
    let gas_cap = build_test_genesis().gas_limit + 1_000;
    let node = Node::start(gas_cap).await?;

    let witness = node.execute_payload(gas_cap, Some(gas_cap)).await.map_err(eyre::Error::msg)?;
    assert!(!witness["state"].as_array().expect("witness state").is_empty(), "{witness}");

    let err = node.execute_payload(gas_cap + 1, Some(gas_cap + 1)).await.unwrap_err();
    let expected = format!("payload gas {} exceeds the gas cap {gas_cap}", gas_cap + 1);
    assert!(err.contains(&expected), "{err}");
    Ok(())
}

#[tokio::test]
async fn execute_payload_allows_the_parent_gas_limit_above_rpc_gas_cap() -> eyre::Result<()> {
    let parent_gas_limit = build_test_genesis().gas_limit;
    let node = Node::start(parent_gas_limit / 2).await?;

    node.execute_payload(parent_gas_limit, Some(parent_gas_limit))
        .await
        .map_err(eyre::Error::msg)?;
    // A higher block gas limit, as after a gas limit increase, is fine without the gas to use it.
    node.execute_payload(parent_gas_limit + 1, None).await.map_err(eyre::Error::msg)?;

    let err =
        node.execute_payload(parent_gas_limit + 1, Some(parent_gas_limit + 1)).await.unwrap_err();
    let expected =
        format!("payload gas {} exceeds the gas cap {parent_gas_limit}", parent_gas_limit + 1);
    assert!(err.contains(&expected), "{err}");
    Ok(())
}
