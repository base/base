//! Behavioural regression tests for the standalone Base transaction
//! `eth_getTransactionCount` and `eth_estimateGas` overrides.
//!
//! These tests pin the dispatch branches of `ChannelNonceReader::read`
//! (protocol-nonce delegation for `nonce_key == 0`, `INVALID_PARAMS` for the
//! `NONCE_KEY_MAX` sentinel, and a real 2D-channel read) and the Base transaction
//! `eth_estimateGas` path, by exercising the full RPC stack against a test
//! harness. Both the channel read and the estimate are gated on the Everest fork.

use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use alloy_eips::Encodable2718;
use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{Address, B256, U256, address, bytes, hex, keccak256};
use alloy_rpc_client::RpcClient;
use base_common_consensus::{Predeploys, TxBaseConstants};
use base_common_evm2::BaseTime;
use base_common_precompiles::{NonceManagerStorage, TxContextStorage};
use base_execution_base_tx_rpc_node::TxBaseRpcExtension;
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::{
    BaseNodeExtension, NodeHooks,
    test_utils::{L1_BLOCK_INFO_DEPOSIT_TX, TestHarness},
};
use base_protocol::BaseTimeUpdateTx;
use base_test_utils::{Account, build_test_genesis_cobalt, build_test_genesis_everest};
use reth_rpc_eth_api::helpers::SpawnBlocking;
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Launches a harness with the standalone Base transaction override registered over the
/// supplied genesis.
async fn setup_with(genesis: Genesis) -> eyre::Result<(TestHarness, RpcClient)> {
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis));
    let harness = TestHarness::builder()
        .with_chain_spec(chain_spec)
        .with_ext::<TxBaseRpcExtension>(())
        .build()
        .await?;
    let client = harness.rpc_client()?;
    Ok((harness, client))
}

/// Everest-activated harness (the common case for Base transaction RPC reads).
async fn setup() -> eyre::Result<(TestHarness, RpcClient)> {
    setup_with(build_test_genesis_everest()).await
}

/// A hex (`0x`) authentication blob for an `eth_estimateGas` request: a 20-byte
/// authenticator selector followed by `data_len` filler bytes.
fn auth_blob(authenticator: Address, data_len: usize) -> String {
    let mut v = authenticator.as_slice().to_vec();
    v.resize(v.len() + data_len, 0xff);
    alloy_primitives::hex::encode_prefixed(v)
}

/// `nonce_key == 0` must delegate to the standard protocol-nonce path
/// (`EthState::transaction_count`) rather than reading the precompile.
#[tokio::test]
async fn nonce_key_zero_returns_protocol_nonce() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();

    let legacy: U256 = client.request("eth_getTransactionCount", (alice, "latest")).await?;
    let with_key: U256 =
        client.request("eth_getTransactionCount", (alice, "latest", U256::ZERO)).await?;

    assert_eq!(with_key, legacy, "nonce_key=0 must return the same value as the legacy 2-arg call");
    Ok(())
}

/// `nonce_key == NONCE_KEY_MAX` must return `INVALID_PARAMS` because the
/// expiring-nonce sentinel has no per-channel counter; replay protection
/// there relies on the `valid_before` validity-window bound, not a sequence
/// number.
#[tokio::test]
async fn nonce_key_max_returns_invalid_params() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();

    let result: Result<U256, _> = client
        .request("eth_getTransactionCount", (alice, "latest", TxBaseConstants::NONCE_KEY_MAX))
        .await;

    let err = result.expect_err("NONCE_KEY_MAX must error");
    let err_str = err.to_string();
    assert!(err_str.contains("-32602"), "expected INVALID_PARAMS (-32602), got: {err_str}");
    Ok(())
}

/// A non-zero `nonce_key` must read the real 2D channel nonce from the Nonce
/// Manager precompile's storage. The channel value is seeded directly into
/// genesis at the derived slot so the read returns it without first executing a
/// nonce-incrementing transaction.
#[tokio::test]
async fn nonce_key_reads_seeded_channel_value() -> eyre::Result<()> {
    let alice: Address = Account::Alice.address();
    let nonce_key = U256::from(7u64);
    let channel_value: u64 = 42;

    // Seed `nonces[alice][7] = 42` into the Nonce Manager precompile's storage.
    let slot = NonceManagerStorage::nonce_slot(alice, nonce_key).expect("non-protocol nonce key");
    let mut genesis = build_test_genesis_everest();
    genesis.alloc.insert(
        NonceManagerStorage::ADDRESS,
        GenesisAccount {
            // Non-empty so the seeded storage survives EIP-161 state clearing.
            nonce: Some(1),
            storage: Some(BTreeMap::from([(
                B256::from(slot),
                B256::from(U256::from(channel_value)),
            )])),
            ..Default::default()
        },
    );

    let (_harness, client) = setup_with(genesis).await?;

    let read: U256 =
        client.request("eth_getTransactionCount", (alice, "latest", nonce_key)).await?;
    assert_eq!(read, U256::from(channel_value), "must decode the seeded channel nonce");
    Ok(())
}

/// A non-zero `nonce_key` read before the Everest fork must be rejected: Base transaction
/// RPC features are gated on Everest, mirroring the txpool's pre-activation
/// rejection of Base transactions.
#[tokio::test]
async fn nonce_key_pre_everest_is_rejected() -> eyre::Result<()> {
    let (_harness, client) = setup_with(build_test_genesis_cobalt()).await?;
    let alice: Address = Account::Alice.address();

    let result: Result<U256, _> =
        client.request("eth_getTransactionCount", (alice, "latest", U256::from(7u64))).await;

    let err = result.expect_err("pre-Everest nonce_key read must error");
    let err_str = err.to_string();
    assert!(err_str.contains("-32602"), "expected INVALID_PARAMS (-32602), got: {err_str}");
    Ok(())
}

/// An `eth_estimateGas` request carrying Base transaction fields must estimate via the
/// read-only simulation path and return a positive gas amount. A minimal
/// EOA-path request (`from` + empty `calls`) prices intrinsic + authentication
/// gas without a signature.
#[tokio::test]
async fn estimate_gas_for_base_tx_request_returns_positive_gas() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();

    let request = json!({ "from": alice, "calls": [] });
    let gas: U256 = client.request("eth_estimateGas", (request, "latest")).await?;

    assert!(gas > U256::ZERO, "Base transaction gas estimate must be positive, got {gas}");
    Ok(())
}

/// The account may be named by the Base transaction `sender` field instead of `from`;
/// a named-sender request estimates to a positive gas amount.
#[tokio::test]
async fn estimate_gas_accepts_explicit_sender() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();

    let request = json!({ "sender": alice, "calls": [] });
    let gas: U256 = client.request("eth_estimateGas", (request, "latest")).await?;

    assert!(gas > U256::ZERO, "Base transaction gas estimate must be positive, got {gas}");
    Ok(())
}

/// A request naming the account by both `from` and `sender` with disagreeing
/// values is rejected rather than guessing which to trust.
#[tokio::test]
async fn estimate_gas_rejects_mismatched_from_and_sender() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();
    let bob: Address = Account::Bob.address();

    let request = json!({ "from": alice, "sender": bob, "calls": [] });
    let result: Result<U256, _> = client.request("eth_estimateGas", (request, "latest")).await;

    let err = result.expect_err("a `from`/`sender` mismatch must error");
    let err_str = err.to_string();
    assert!(err_str.contains("-32602"), "expected INVALID_PARAMS (-32602), got: {err_str}");
    Ok(())
}

/// A supplied secp256k1 authentication blob is priced only if it is well
/// formed: k1 carries exactly 65 signature bytes, so a longer blob is rejected
/// as pool admission rejects it, rather than priced. Any other authenticator is
/// rejected, matching txpool admission.
#[tokio::test]
async fn estimate_gas_prices_the_supplied_authentication_blob() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();
    let estimate = |sender_auth: String| {
        let client = client.clone();
        async move {
            client
                .request::<_, U256>(
                    "eth_estimateGas",
                    (json!({ "from": alice, "calls": [], "senderAuth": sender_auth }), "latest"),
                )
                .await
        }
    };

    let gas = estimate(auth_blob(TxBaseConstants::K1_AUTHENTICATOR, 65)).await?;
    assert!(gas > U256::ZERO);
    let err = estimate(auth_blob(TxBaseConstants::K1_AUTHENTICATOR, 200))
        .await
        .expect_err("a malformed k1 blob must be rejected");
    assert!(err.to_string().contains("-32602"), "expected INVALID_PARAMS, got: {err}");

    let other_authenticator = Address::repeat_byte(0x05);
    assert!(
        estimate(auth_blob(other_authenticator, 128)).await.is_err(),
        "a non-k1 sender authenticator must be rejected"
    );
    Ok(())
}

/// A declared sponsoring `payer` must add payer authentication gas on top of the
/// self-pay estimate for the same calls.
#[tokio::test]
async fn estimate_gas_includes_sponsored_payer_authentication() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();
    let bob: Address = Account::Bob.address();

    let self_pay: U256 = client
        .request("eth_estimateGas", (json!({ "from": alice, "calls": [] }), "latest"))
        .await?;
    let sponsored: U256 = client
        .request("eth_estimateGas", (json!({ "from": alice, "calls": [], "payer": bob }), "latest"))
        .await?;

    assert!(
        sponsored > self_pay,
        "sponsored estimate ({sponsored}) must exceed self-pay ({self_pay})"
    );
    Ok(())
}

/// `eth_estimateGas` and `eth_call` reject a `payerAuth` without a `payer`, as
/// pool admission rejects a self-paid transaction carrying one, rather than
/// simulating the request without it.
#[tokio::test]
async fn simulation_rejects_payer_auth_without_payer() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();
    let request =
        json!({ "from": alice, "calls": [], "payerAuth": hex::encode_prefixed([0xff; 65]) });

    for method in ["eth_estimateGas", "eth_call"] {
        let result: Result<serde_json::Value, _> =
            client.request(method, (&request, "latest")).await;
        let err_str = result.expect_err("a payerAuth without a payer must error").to_string();
        assert!(
            err_str.contains("-32602") && err_str.contains("malformed payer authorization"),
            "{method}: expected INVALID_PARAMS for the payer authorization, got: {err_str}"
        );
    }
    Ok(())
}

/// A Base transaction `eth_estimateGas` whose phased call reverts must fail like the
/// standard estimator: the simulation surfaces an execution error rather than a
/// gas number for a call that would not succeed. The transaction would still be
/// included on-chain, but estimation mirrors `eth_estimateGas`/`eth_call`.
#[tokio::test]
async fn estimate_gas_for_base_tx_request_with_reverting_call_fails() -> eyre::Result<()> {
    let alice: Address = Account::Alice.address();
    // `PUSH1 0x00, PUSH1 0x00, REVERT` — always reverts with empty data.
    let revert_addr = address!("0x00000000000000000000000000000000000000fd");
    let mut genesis = build_test_genesis_everest();
    genesis.alloc.insert(
        revert_addr,
        GenesisAccount { code: Some(bytes!("60006000fd")), ..Default::default() },
    );
    let (_harness, client) = setup_with(genesis).await?;

    let request = json!({ "from": alice, "calls": [[{ "to": revert_addr, "data": "0x" }]] });
    let result: Result<U256, _> = client.request("eth_estimateGas", (request, "latest")).await;

    let err = result.expect_err("a reverting phase must surface an execution error");
    let err_str = err.to_string();
    assert!(err_str.contains("revert"), "expected an execution-revert error, got: {err_str}");
    Ok(())
}

/// A Base transaction `eth_estimateGas` request that names no account (neither `from`
/// nor `sender`) must be rejected rather than silently simulated from the zero
/// address: the sender identity drives authentication and nonce lookup.
#[tokio::test]
async fn estimate_gas_for_base_tx_request_without_account_is_rejected() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;

    let request = json!({ "calls": [] });
    let result: Result<U256, _> = client.request("eth_estimateGas", (request, "latest")).await;

    let err = result.expect_err("Base transaction estimate without an account must error");
    let err_str = err.to_string();
    assert!(err_str.contains("-32602"), "expected INVALID_PARAMS (-32602), got: {err_str}");
    Ok(())
}

/// A plain (non-Base) `eth_estimateGas` request must still work through the
/// override, which delegates to the standard reth estimator. A bare value
/// transfer estimates to the 21000-gas floor.
#[tokio::test]
async fn estimate_gas_for_plain_request_delegates() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();
    let bob: Address = Account::Bob.address();

    let request = json!({ "from": alice, "to": bob, "value": "0x1" });
    let gas: U256 = client.request("eth_estimateGas", (request, "latest")).await?;

    assert_eq!(gas, U256::from(21_000u64), "plain transfer estimates to the base gas floor");
    Ok(())
}

/// A plain EIP-1559 `eth_estimateGas` request is bounded by the gas the sender can reserve at
/// its fee cap, as the transaction pool requires, not at the lower effective gas price.
#[tokio::test]
async fn estimate_gas_for_plain_request_is_bounded_by_the_fee_cap() -> eyre::Result<()> {
    const GWEI: u128 = 1_000_000_000;
    let sender = address!("0x00000000000000000000000000000000000000b1");
    // A contract recipient, so the estimate runs the gas search rather than the transfer
    // shortcut. Its code is a single `STOP`, so the call needs exactly 21000 gas.
    let recipient = address!("0x00000000000000000000000000000000000000b2");
    let mut genesis = genesis_with_code(recipient, bytes!("00"));
    let base_fee = genesis.base_fee_per_gas.expect("genesis base fee");
    let tip = GWEI;
    // Covers the call's 21000 gas at the effective price several times over, but exactly at
    // a 10x higher fee cap.
    let fee_cap = 10 * (base_fee + tip);
    let balance = U256::from(21_000 * fee_cap);
    genesis.alloc.insert(sender, GenesisAccount { balance, ..Default::default() });
    let (_harness, client) = setup_with(genesis).await?;

    let estimate = async |max_fee_per_gas: u128| {
        let request = json!({
            "from": sender,
            "to": recipient,
            "maxFeePerGas": U256::from(max_fee_per_gas),
            "maxPriorityFeePerGas": U256::from(tip),
        });
        client.request::<_, U256>("eth_estimateGas", (request, "latest")).await
    };

    // The sender can reserve exactly 21000 gas at this cap.
    assert_eq!(estimate(fee_cap).await?, U256::from(21_000u64));
    // At a higher cap it can reserve less than the call needs.
    let err = estimate(2 * fee_cap).await.expect_err("unaffordable fee cap must not estimate");
    assert!(
        err.to_string().contains("gas required exceeds allowance (10500)"),
        "expected the allowance at the fee cap, got: {err}"
    );
    Ok(())
}

/// A Base transaction `eth_estimateGas` request before the Everest fork must be
/// rejected, matching the `nonce_key` read gate.
#[tokio::test]
async fn estimate_gas_for_base_tx_request_pre_everest_is_rejected() -> eyre::Result<()> {
    let (_harness, client) = setup_with(build_test_genesis_cobalt()).await?;
    let alice: Address = Account::Alice.address();

    let request = json!({ "from": alice, "calls": [] });
    let result: Result<U256, _> = client.request("eth_estimateGas", (request, "latest")).await;

    let err = result.expect_err("pre-Everest Base transaction estimate must error");
    let err_str = err.to_string();
    assert!(err_str.contains("-32602"), "expected INVALID_PARAMS (-32602), got: {err_str}");
    Ok(())
}

/// Pending Base transaction estimates must observe the scheduled Denim successor's `BaseTime`
/// milliseconds, and an executed pending block's own time once one exists.
#[tokio::test]
async fn estimate_gas_for_base_tx_request_observes_pending_denim_time() -> eyre::Result<()> {
    // Genesis is block 0 at 1s with Denim active, so block n is scheduled at 1s + 200ms * n.
    let (harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();
    let guard = address!("0x00000000000000000000000000000000000000ad");
    // Reverts unless `BaseTime.timestampMs()` equals the first calldata word.
    let guard_code = format!(
        "0x63{}60e01b600052602060006004600073{}5afa5060005160003514603a5760006000fd5b00",
        hex::encode(BaseTime::TIMESTAMP_MS_SELECTOR),
        hex::encode(Predeploys::BASE_TIME),
    );
    let estimate = async |timestamp_ms: u64, base_time_diff: Option<u64>| {
        let mut overrides = json!({ (guard.to_string()): { "code": guard_code } });
        if let Some(millis) = base_time_diff {
            overrides[Predeploys::BASE_TIME.to_string()] = json!({
                "stateDiff": { (B256::ZERO.to_string()): B256::from(U256::from(millis)) }
            });
        }
        let request = json!({
            "from": alice,
            "calls": [[{ "to": guard, "data": format!("0x{timestamp_ms:064x}") }]]
        });
        client.request::<_, U256>("eth_estimateGas", (request, "pending", overrides)).await
    };
    let build_block = async |number: u64, millis_part: u16| {
        let base_time = BaseTimeUpdateTx::new(millis_part)?.into_deposit_tx(number);
        harness
            .prepare_unsafe_block(vec![L1_BLOCK_INFO_DEPOSIT_TX, base_time.encoded_2718().into()])
            .await
    };

    // Same-second successor of genesis, then second rollover after block 4.
    for (latest, timestamp_ms) in [(0, 1_200), (4, 2_000)] {
        while harness.latest_block().number < latest {
            let number = harness.latest_block().number + 1;
            let prepared = build_block(number, u16::try_from(number * 200)?).await?;
            harness
                .engine()
                .update_forkchoice(prepared.parent_hash, prepared.new_block_hash, None)
                .await?;
            harness.wait_for_header(prepared.new_block_hash, prepared.new_block_number).await?;
        }
        assert!(estimate(timestamp_ms, None).await? > U256::ZERO);
        let stale = estimate(timestamp_ms - 200, None).await;
        assert!(stale.unwrap_err().to_string().contains("revert"), "must observe {timestamp_ms}");
    }

    // User state overrides take precedence over the forecast.
    assert!(estimate(2_300, Some(300)).await? > U256::ZERO);

    // An executed pending block is used as-is rather than advanced again.
    build_block(5, 0).await?;
    assert!(estimate(2_000, None).await? > U256::ZERO);
    assert!(estimate(2_200, None).await.is_err());
    Ok(())
}

/// Genesis with a contract at `addr` running `code`.
fn genesis_with_code(addr: Address, code: alloy_primitives::Bytes) -> Genesis {
    let mut genesis = build_test_genesis_everest();
    genesis.alloc.insert(addr, GenesisAccount { code: Some(code), ..Default::default() });
    genesis
}

/// A Base transaction `eth_call` runs the Base transaction simulation and returns the final
/// call's output, rather than dropping the Base transaction fields and simulating an
/// empty transaction.
#[tokio::test]
async fn eth_call_for_base_tx_request_returns_the_call_output() -> eyre::Result<()> {
    let alice: Address = Account::Alice.address();
    // `PUSH1 0x2a PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN`: returns the word 42.
    let returner = address!("0x00000000000000000000000000000000000000fe");
    let (_harness, client) =
        setup_with(genesis_with_code(returner, bytes!("602a60005260206000f3"))).await?;

    let request = json!({ "from": alice, "calls": [[{ "to": returner, "data": "0x" }]] });
    let output: alloy_primitives::Bytes = client.request("eth_call", (request, "latest")).await?;
    assert_eq!(
        output,
        alloy_primitives::Bytes::from(U256::from(42u64).to_be_bytes::<32>().to_vec())
    );
    Ok(())
}

/// Before any payer has signed, an open payer is priced as an account with no
/// prior state: funding the fixed address the simulation once published as the
/// payer does not lower the estimate for a call that pays the payer.
#[tokio::test]
async fn unsigned_open_payer_estimate_ignores_state_at_a_fixed_address() -> eyre::Result<()> {
    let alice: Address = Account::Alice.address();
    let payer_pay = address!("0x00000000000000000000000000000000000000fc");
    // PUSH4 getTransactionPayer() PUSH1 0xe0 SHL PUSH1 0 MSTORE, then
    // CALL(gas, TxContext, 0, 0, 4, 0, 32) POP to load the payer at memory[0],
    // then CALL(gas, payer, CALLVALUE, 0, 0, 0, 0) STOP. A value call to an
    // empty account costs more than one to an existing account.
    let mut code = vec![0x63];
    code.extend_from_slice(&keccak256("getTransactionPayer()")[..4]);
    code.extend_from_slice(&[0x60, 0xe0, 0x1b, 0x60, 0x00, 0x52]);
    code.extend_from_slice(&[0x60, 0x20, 0x60, 0x00, 0x60, 0x04, 0x60, 0x00, 0x60, 0x00, 0x73]);
    code.extend_from_slice(TxContextStorage::ADDRESS.as_slice());
    code.extend_from_slice(&[0x5a, 0xf1, 0x50]);
    code.extend_from_slice(&[0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x34, 0x60, 0x00]);
    code.extend_from_slice(&[0x51, 0x5a, 0xf1, 0x00]);
    let (_harness, client) = setup_with(genesis_with_code(payer_pay, code.into())).await?;
    let request = json!({
        "from": alice,
        // The open payer, written as one zero byte.
        "payer": "0x00",
        "calls": [[{ "to": payer_pay, "value": "0x1", "data": "0x" }]],
    });
    let fixed = address!("0x0000000000000000000000000000000000008130");
    let funded = json!({ (fixed.to_string()): { "balance": "0x1" } });

    let gas: U256 = client.request("eth_estimateGas", (&request, "latest")).await?;
    let with_fixed_funded: U256 =
        client.request("eth_estimateGas", (&request, "latest", funded)).await?;
    assert_eq!(with_fixed_funded, gas, "state at a fixed address must not lower the estimate");
    Ok(())
}

/// A Base transaction `eth_call` whose call reverts surfaces the revert, like
/// `eth_estimateGas`, instead of reporting success.
#[tokio::test]
async fn eth_call_for_base_tx_request_with_reverting_call_fails() -> eyre::Result<()> {
    let alice: Address = Account::Alice.address();
    let revert_addr = address!("0x00000000000000000000000000000000000000fd");
    let (_harness, client) =
        setup_with(genesis_with_code(revert_addr, bytes!("60006000fd"))).await?;

    let request = json!({ "from": alice, "calls": [[{ "to": revert_addr, "data": "0x" }]] });
    let result: Result<alloy_primitives::Bytes, _> =
        client.request("eth_call", (request, "latest")).await;
    let err_str = result.expect_err("a reverting call must error").to_string();
    assert!(err_str.contains("revert"), "expected an execution-revert error, got: {err_str}");
    Ok(())
}

/// The standard call paths cannot represent a Base transaction, so they
/// reject one rather than silently simulating an empty transaction.
#[tokio::test]
async fn create_access_list_rejects_base_tx_request() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();

    let request = json!({ "from": alice, "calls": [] });
    let result: Result<serde_json::Value, _> =
        client.request("eth_createAccessList", (request, "latest")).await;
    let err_str =
        result.expect_err("a Base transaction access-list request must error").to_string();
    assert!(err_str.contains("-32602"), "expected INVALID_PARAMS (-32602), got: {err_str}");
    Ok(())
}

/// `eth_simulateV1` cannot represent Base transaction fields, so it rejects a
/// Base transaction call instead of silently simulating a plain transfer.
#[tokio::test]
async fn simulate_v1_rejects_base_tx_request() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();

    let payload = json!({ "blockStateCalls": [{ "calls": [{ "from": alice, "type": "0x79" }] }] });
    let result: Result<serde_json::Value, _> =
        client.request("eth_simulateV1", (payload, "latest")).await;
    let err_str = result.expect_err("a Base transaction simulateV1 call must error").to_string();
    assert!(
        err_str.contains("Base transaction"),
        "expected the Base transaction rejection, got: {err_str}"
    );
    Ok(())
}

/// A plain `eth_call` still goes through the standard path.
#[tokio::test]
async fn eth_call_for_plain_request_delegates() -> eyre::Result<()> {
    let alice: Address = Account::Alice.address();
    let returner = address!("0x00000000000000000000000000000000000000fe");
    let (_harness, client) =
        setup_with(genesis_with_code(returner, bytes!("602a60005260206000f3"))).await?;

    let output: alloy_primitives::Bytes =
        client.request("eth_call", (json!({ "from": alice, "to": returner }), "latest")).await?;
    assert_eq!(
        output,
        alloy_primitives::Bytes::from(U256::from(42u64).to_be_bytes::<32>().to_vec())
    );
    Ok(())
}

/// Estimation applies the validity-window and nonce-free rules pool admission
/// does: a nonce-free request without `validBefore` is rejected.
#[tokio::test]
async fn estimate_gas_rejects_a_nonce_free_request_without_valid_before() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();

    let request = json!({
        "from": alice,
        "calls": [],
        "nonceKey": format!("{:#x}", TxBaseConstants::NONCE_KEY_MAX),
    });
    let result: Result<U256, _> = client.request("eth_estimateGas", (request, "latest")).await;
    let err_str = result.expect_err("a malformed nonce-free request must error").to_string();
    assert!(err_str.contains("-32602"), "expected INVALID_PARAMS (-32602), got: {err_str}");
    Ok(())
}

/// A delegation must use the protocol nonce, as pool admission and inclusion
/// require: `eth_estimateGas` and `eth_call` reject a delegation on a 2D or
/// nonce-free `nonce_key`, and still simulate one on the protocol nonce.
#[tokio::test]
async fn simulation_rejects_a_delegation_off_the_protocol_nonce() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();
    let target = address!("0x00000000000000000000000000000000000000dd");
    // Pin the simulated time so the nonce-free request's `validBefore` sits
    // inside its expiry window and only the delegation rule can reject it.
    let now_secs = 1_000_u64;
    let block_overrides = json!({ "time": format!("{now_secs:#x}") });
    let request = |nonce_key: U256| {
        json!({
            "from": alice,
            "calls": [],
            "nonceKey": format!("{nonce_key:#x}"),
            "validBefore": format!("{:#x}", now_secs + 10),
            "accountChanges": [{ "type": "0x1", "target": target }],
        })
    };

    let gas: U256 = client
        .request("eth_estimateGas", (request(U256::ZERO), "latest", json!({}), &block_overrides))
        .await?;
    assert!(gas > U256::ZERO, "a delegation on the protocol nonce must estimate, got {gas}");

    for nonce_key in [U256::from(7u64), TxBaseConstants::NONCE_KEY_MAX] {
        for method in ["eth_estimateGas", "eth_call"] {
            let result: Result<serde_json::Value, _> = client
                .request(method, (request(nonce_key), "latest", json!({}), &block_overrides))
                .await;
            let err_str = result.expect_err("a delegation off the protocol nonce must error");
            let err_str = err_str.to_string();
            assert!(
                err_str.contains("-32602") && err_str.contains("must use the protocol nonce"),
                "{method} with nonce key {nonce_key:#x}: expected INVALID_PARAMS for the \
                 delegation rule, got: {err_str}"
            );
        }
    }
    Ok(())
}

/// `eth_estimateGas` and `eth_call` reject the fee caps inclusion rejects, checked
/// against the simulated block's base fee, and a request for another chain. A
/// request without fee fields is still simulated, and one with only a tip is priced
/// at the base fee plus the tip, as for a standard `eth_call`.
#[tokio::test]
async fn simulation_rejects_invalid_fee_caps_and_another_chain_id() -> eyre::Result<()> {
    let alice: Address = Account::Alice.address();
    // `GASPRICE PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN`: returns the gas price.
    let gas_price = address!("0x00000000000000000000000000000000000000b3");
    let genesis = genesis_with_code(gas_price, bytes!("3a60005260206000f3"));
    // Above the genesis base fee, which the head's does not exceed, so a cap
    // between the two is rejected only if the override is applied.
    let base_fee = U256::from(10 * genesis.base_fee_per_gas.expect("genesis base fee"));
    let (_harness, client) = setup_with(genesis).await?;
    let chain_id: U256 = client.request("eth_chainId", ()).await?;
    let block_overrides = json!({ "baseFee": base_fee });
    let one = U256::from(1u64);
    let request = |fields: serde_json::Value| {
        let mut request = json!({ "from": alice, "calls": [[{ "to": gas_price, "data": "0x" }]] });
        request.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        request
    };

    let valid = [
        json!({}),
        json!({ "maxPriorityFeePerGas": one }),
        json!({ "maxFeePerGas": base_fee, "maxPriorityFeePerGas": base_fee }),
        json!({ "chainId": chain_id }),
    ];
    let invalid = [
        (
            json!({ "maxFeePerGas": base_fee, "maxPriorityFeePerGas": base_fee + one }),
            "exceeds max_fee_per_gas",
        ),
        (json!({ "maxFeePerGas": base_fee - one }), "below the base fee"),
        (json!({ "chainId": chain_id + one }), "chain ID"),
    ];
    for method in ["eth_estimateGas", "eth_call"] {
        for fields in &valid {
            let request = request(fields.clone());
            let result: Result<serde_json::Value, _> =
                client.request(method, (&request, "latest", json!({}), &block_overrides)).await;
            assert!(result.is_ok(), "{method} {request}: {result:?}");
        }
        for (fields, reason) in &invalid {
            let request = request(fields.clone());
            let result: Result<serde_json::Value, _> =
                client.request(method, (&request, "latest", json!({}), &block_overrides)).await;
            let err_str = result.expect_err("an invalid request must error").to_string();
            assert!(err_str.contains(reason), "{method} {request}: got {err_str}");
        }
        // The same cap is valid at the head's base fee.
        let request = request(json!({ "maxFeePerGas": base_fee - one }));
        let result: Result<serde_json::Value, _> =
            client.request(method, (&request, "latest")).await;
        assert!(result.is_ok(), "{method} {request} without override: {result:?}");
    }

    // A tip without a cap is priced at the overridden base fee plus the tip.
    let tip = U256::from(7u64);
    let output: alloy_primitives::Bytes = client
        .request(
            "eth_call",
            (
                request(json!({ "maxPriorityFeePerGas": tip })),
                "latest",
                json!({}),
                &block_overrides,
            ),
        )
        .await?;
    assert_eq!(
        output,
        alloy_primitives::Bytes::from((base_fee + tip).to_be_bytes::<32>().to_vec())
    );
    Ok(())
}

/// The validity window is checked at the simulated block's time: a request not
/// yet valid at the head is rejected, but accepted under a `time` block override
/// that opens its window.
#[tokio::test]
async fn eth_call_checks_the_validity_window_at_the_overridden_time() -> eyre::Result<()> {
    let alice: Address = Account::Alice.address();
    let returner = address!("0x00000000000000000000000000000000000000fe");
    let (_harness, client) =
        setup_with(genesis_with_code(returner, bytes!("602a60005260206000f3"))).await?;
    let valid_after_secs = 1_000_u64;
    let request = json!({
        "from": alice,
        "calls": [[{ "to": returner, "data": "0x" }]],
        "validAfter": format!("{valid_after_secs:#x}"),
    });

    let at_head: Result<alloy_primitives::Bytes, _> =
        client.request("eth_call", (&request, "latest")).await;
    let err_str = at_head.expect_err("not yet valid at the head").to_string();
    assert!(err_str.contains("not yet valid"), "expected a validity-window error, got: {err_str}");

    let block_overrides = json!({ "time": format!("{valid_after_secs:#x}") });
    let output: alloy_primitives::Bytes =
        client.request("eth_call", (&request, "latest", json!({}), block_overrides)).await?;
    assert_eq!(
        output,
        alloy_primitives::Bytes::from(U256::from(42u64).to_be_bytes::<32>().to_vec())
    );
    Ok(())
}

/// `eth_estimateGas` honors block overrides: a request not yet valid at the head
/// is rejected, but estimated under a `time` block override that opens its window.
#[tokio::test]
async fn estimate_gas_checks_the_validity_window_at_the_overridden_time() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();
    let valid_after_secs = 1_000_u64;
    let request = json!({
        "from": alice,
        "calls": [],
        "validAfter": format!("{valid_after_secs:#x}"),
    });

    let at_head: Result<U256, _> = client.request("eth_estimateGas", (&request, "latest")).await;
    let err_str = at_head.expect_err("not yet valid at the head").to_string();
    assert!(err_str.contains("not yet valid"), "expected a validity-window error, got: {err_str}");

    let block_overrides = json!({ "time": format!("{valid_after_secs:#x}") });
    let gas: U256 =
        client.request("eth_estimateGas", (&request, "latest", json!({}), block_overrides)).await?;
    assert!(gas > U256::ZERO);
    Ok(())
}

/// `type: 0x79` alone marks a Base transaction request, so a top-level call is
/// estimated through the Base transaction path rather than as a plain transfer.
#[tokio::test]
async fn estimate_gas_treats_type_0x79_as_base_tx() -> eyre::Result<()> {
    let (_harness, client) = setup().await?;
    let alice: Address = Account::Alice.address();
    let bob: Address = Account::Bob.address();

    let request = json!({ "type": "0x79", "from": alice, "to": bob, "value": "0x1" });
    let gas: U256 = client.request("eth_estimateGas", (request, "latest")).await?;
    assert_ne!(
        gas,
        U256::from(21_000u64),
        "priced under the Base transaction schedule, not as a transfer"
    );
    Ok(())
}

/// Captures the node's blocking-IO semaphore, the bound reth's `eth_call` uses
/// for concurrent EVM execution, so a test can hold every permit.
#[derive(Debug, Clone, Default)]
struct BlockingIoProbe(Arc<OnceLock<Arc<Semaphore>>>);

impl BaseNodeExtension for BlockingIoProbe {
    fn apply(self: Box<Self>, hooks: NodeHooks) -> NodeHooks {
        hooks.add_rpc_module(move |ctx| {
            let _ = self.0.set(Arc::clone(ctx.registry.eth_api().blocking_io_task_guard()));
            Ok(())
        })
    }
}

/// How long a request must stay pending while every blocking-IO permit is held.
const PERMIT_WAIT: Duration = Duration::from_millis(500);

/// Launches an Everest harness with the standalone Base transaction override and returns
/// it with every blocking-IO permit held.
async fn setup_holding_every_blocking_io_permit()
-> eyre::Result<(TestHarness, RpcClient, OwnedSemaphorePermit)> {
    let probe = BlockingIoProbe::default();
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(build_test_genesis_everest())))
        .with_ext::<TxBaseRpcExtension>(())
        .with_extension(probe.clone())
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let semaphore = Arc::clone(probe.0.get().expect("the RPC hook captured the semaphore"));
    let all_permits = u32::try_from(semaphore.available_permits())?;
    let held = semaphore.acquire_many_owned(all_permits).await?;
    Ok((harness, client, held))
}

/// Base transaction `eth_call` and `eth_estimateGas` wait for a blocking-IO permit like
/// the standard `eth_call`, so they cannot run beyond the node's concurrency
/// bound, and they complete once a permit is released.
#[tokio::test]
async fn base_tx_call_and_estimate_wait_for_a_blocking_io_permit() -> eyre::Result<()> {
    let (_harness, client, held) = setup_holding_every_blocking_io_permit().await?;

    let request = json!({ "from": Account::Alice.address(), "calls": [] });
    let call = tokio::spawn(
        client.request::<_, alloy_primitives::Bytes>("eth_call", (request.clone(), "latest")),
    );
    let estimate = tokio::spawn(client.request::<_, U256>("eth_estimateGas", (request, "latest")));
    tokio::time::sleep(PERMIT_WAIT).await;
    assert!(!call.is_finished(), "Base transaction eth_call must wait for a blocking-IO permit");
    assert!(
        !estimate.is_finished(),
        "Base transaction eth_estimateGas must wait for a blocking-IO permit"
    );

    drop(held);
    call.await??;
    assert!(estimate.await?? > U256::ZERO);
    Ok(())
}

/// A standard `eth_call` waits for a blocking-IO permit, so Base's call
/// override keeps the concurrency bound of reth's default.
#[tokio::test]
async fn standard_call_waits_for_a_blocking_io_permit() -> eyre::Result<()> {
    let (_harness, client, held) = setup_holding_every_blocking_io_permit().await?;

    let request = json!({ "from": Account::Alice.address(), "to": Account::Bob.address() });
    let call =
        tokio::spawn(client.request::<_, alloy_primitives::Bytes>("eth_call", (request, "latest")));
    tokio::time::sleep(PERMIT_WAIT).await;
    assert!(!call.is_finished(), "standard eth_call must wait for a blocking-IO permit");

    drop(held);
    call.await??;
    Ok(())
}

/// The gas cap that admits a plain transfer and nothing more.
const TRANSFER_GAS: u64 = 21_000;

/// Base transaction `eth_call` and `eth_estimateGas` run within the operator's
/// `--rpc.gascap`, like the standard ones: under a cap that only fits a plain
/// transfer, the transfer still estimates but a Base transaction request cannot run.
#[tokio::test]
async fn base_tx_call_and_estimate_respect_the_rpc_gas_cap() -> eyre::Result<()> {
    let harness = TestHarness::builder()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(build_test_genesis_everest())))
        .with_ext::<TxBaseRpcExtension>(())
        .with_rpc_gas_cap(TRANSFER_GAS)
        .build()
        .await?;
    let client = harness.rpc_client()?;
    let alice = Account::Alice.address();
    let bob = Account::Bob.address();

    let transfer = json!({ "from": alice, "to": bob, "value": "0x1" });
    let gas: U256 = client.request("eth_estimateGas", (transfer, "latest")).await?;
    assert_eq!(gas, U256::from(TRANSFER_GAS));

    let request = json!({ "type": "0x79", "from": alice, "to": bob, "value": "0x1" });
    let estimate = client.request::<_, U256>("eth_estimateGas", (&request, "latest")).await;
    assert!(estimate.is_err(), "Base transaction eth_estimateGas must not exceed --rpc.gascap");
    let call = client.request::<_, alloy_primitives::Bytes>("eth_call", (&request, "latest")).await;
    assert!(call.is_err(), "Base transaction eth_call must not exceed --rpc.gascap");
    Ok(())
}
