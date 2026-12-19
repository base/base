//! Public-boundary integration test for forwarding pool transactions to independent builders.

use std::{sync::Arc, time::Duration};

use alloy_consensus::SignableTransaction;
use alloy_eips::eip2718::Encodable2718;
use alloy_network::TransactionBuilder;
use alloy_primitives::{Bytes, TxHash, U64, U256, keccak256};
use alloy_provider::Provider;
use alloy_signer::SignerSync;
use base_common_rpc_types::BaseTransactionRequest;
use base_execution_chainspec::BaseChainSpec;
use base_execution_txpool::{
    TransactionValidity, ValidatedTransaction, ValidityAuthorization, ValidityOperator,
    ValidityPredicate, ValiditySignatureMode,
};
use base_node_runner::test_utils::TestHarness;
use base_test_utils::{Account, DEVNET_CHAIN_ID, build_test_genesis};
use base_tx_forwarding::{TxForwardingConfig, TxForwardingExtension};
use base_txpool_rpc::{
    SendRawTransactionValidityConfig, SendRawTransactionValidityExtension,
    SendRawTransactionValidityOptions,
};
use eyre::{Result, WrapErr};
use jsonrpsee::{
    RpcModule,
    core::TEN_MB_SIZE_BYTES,
    server::{ServerBuilder, ServerHandle},
};
use reth_rpc_layer::DecompressionLayer;
use tokio::{
    sync::{Barrier, Notify, Semaphore, mpsc},
    time::timeout,
};
use url::Url;

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const ISOLATION_TIMEOUT: Duration = Duration::from_millis(500);
const SNAPSHOT_AGE_OUT: Duration = Duration::from_millis(50);

/// Receiver for forwarded transactions, and optional hooks that hold each insert call.
type MockContext = (
    mpsc::UnboundedSender<ValidatedTransaction<TransactionValidity>>,
    Option<Arc<Barrier>>,
    Option<Arc<Notify>>,
    Option<Arc<Semaphore>>,
);

/// A builder serving both insert methods, as production builders do.
struct MockBuilder {
    url: Url,
    handle: ServerHandle,
}

impl MockBuilder {
    async fn spawn(
        received: mpsc::UnboundedSender<ValidatedTransaction<TransactionValidity>>,
        entered: Option<Arc<Barrier>>,
        release: Option<Arc<Notify>>,
        gate: Option<Arc<Semaphore>>,
    ) -> Result<Self> {
        // Request decompression as a Base node serves it, so forwarded zstd bodies decode.
        let server = ServerBuilder::default()
            .set_http_middleware(
                tower::ServiceBuilder::new()
                    .layer(DecompressionLayer::new(&["zstd"], TEN_MB_SIZE_BYTES as usize)),
            )
            .build("127.0.0.1:0")
            .await?;
        let address = server.local_addr()?;
        let mut module = RpcModule::new((received, entered, release, gate));
        module.register_async_method(
            "base_insertValidatedTransaction",
            |params, context, _| async move {
                let transaction: ValidatedTransaction<TransactionValidity> = params.one()?;
                Self::accept(&context, vec![transaction]).await;
                Ok::<(), jsonrpsee::types::ErrorObjectOwned>(())
            },
        )?;
        module.register_async_method(
            "base_insertValidatedTransactions",
            |params, context, _| async move {
                let transactions: Vec<ValidatedTransaction<TransactionValidity>> = params.one()?;
                let accepted = vec![None::<()>; transactions.len()];
                Self::accept(&context, transactions).await;
                Ok::<_, jsonrpsee::types::ErrorObjectOwned>(accepted)
            },
        )?;
        let handle = server.start(module);
        let url = Url::parse(&format!("http://{address}"))?;

        Ok(Self { url, handle })
    }

    /// Records one insert call's transactions, then holds the call as the test configured.
    async fn accept(
        context: &MockContext,
        transactions: Vec<ValidatedTransaction<TransactionValidity>>,
    ) {
        for transaction in transactions {
            context.0.send(transaction).expect("test receiver should remain open");
        }

        if let (Some(entered), Some(release)) = (&context.1, &context.2) {
            entered.wait().await;
            release.notified().await;
        }

        // Each call holds the gate until it returns, so the destination stays blocked
        // until the test opens it and then accepts every later call.
        if let Some(gate) = &context.3 {
            let _open = gate.acquire().await.expect("gate is never closed");
        }
    }

    async fn shutdown(self) -> Result<()> {
        self.handle.stop().map_err(|error| eyre::eyre!("failed to stop mock server: {error:?}"))?;
        self.handle.stopped().await;
        Ok(())
    }
}

fn signed_eip1559_transaction() -> Bytes {
    signed_transfer(Account::Alice, 0, 1_000_000_000, 0)
}

fn signed_transfer(
    account: Account,
    nonce: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
) -> Bytes {
    let request = BaseTransactionRequest::default()
        .from(account.address())
        .transaction_type(2u8)
        .with_gas_limit(21_000)
        .with_max_fee_per_gas(max_fee_per_gas)
        .with_max_priority_fee_per_gas(max_priority_fee_per_gas)
        .with_chain_id(DEVNET_CHAIN_ID)
        .to(Account::Bob.address())
        .with_nonce(nonce);
    let transaction = request.build_typed_tx().expect("valid transaction request");
    let signature = account
        .signer()
        .sign_hash_sync(&transaction.signature_hash())
        .expect("test account should sign transaction");

    transaction.into_signed(signature).encoded_2718().into()
}

#[tokio::test]
async fn forwards_to_healthy_destination_while_another_destination_is_blocked() -> Result<()> {
    let (healthy_tx, mut healthy_rx) = mpsc::unbounded_channel();
    let healthy = MockBuilder::spawn(healthy_tx, None, None, None).await?;

    let slow_entered = Arc::new(Barrier::new(2));
    let slow_release = Arc::new(Notify::new());
    let (slow_tx, mut slow_rx) = mpsc::unbounded_channel();
    let slow = MockBuilder::spawn(
        slow_tx,
        Some(Arc::clone(&slow_entered)),
        Some(Arc::clone(&slow_release)),
        None,
    )
    .await?;

    // Put the blocked destination first so serialized forwarding cannot satisfy the assertion
    // below before its one-second RPC timeout expires.
    let config = TxForwardingConfig::new(vec![slow.url.clone(), healthy.url.clone()]);
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    let harness = TestHarness::builder()
        .with_ext::<TxForwardingExtension>(config)
        .with_chain_spec(chain_spec)
        .build()
        .await?;
    let raw = signed_eip1559_transaction();
    let _pending = harness.provider().send_raw_transaction(&raw).await?;

    timeout(WAIT_TIMEOUT, slow_entered.wait()).await.wrap_err("slow destination was not called")?;
    let healthy_forwarded = timeout(ISOLATION_TIMEOUT, healthy_rx.recv())
        .await
        .wrap_err("healthy destination was blocked by the slow destination")?
        .ok_or_else(|| eyre::eyre!("healthy destination channel closed"))?;
    assert_eq!(healthy_forwarded.sender, Account::Alice.address());
    assert_eq!(healthy_forwarded.raw, raw);
    assert!(healthy_forwarded.extensions.validity.is_empty());

    slow_release.notify_one();
    let slow_forwarded = timeout(WAIT_TIMEOUT, slow_rx.recv())
        .await
        .wrap_err("slow destination did not receive the transaction after release")?
        .ok_or_else(|| eyre::eyre!("slow destination channel closed"))?;
    assert_eq!(slow_forwarded.sender, Account::Alice.address());
    assert_eq!(slow_forwarded.raw, raw);
    assert!(slow_forwarded.extensions.validity.is_empty());

    assert!(timeout(Duration::from_millis(100), healthy_rx.recv()).await.is_err());
    assert!(timeout(Duration::from_millis(100), slow_rx.recv()).await.is_err());

    drop(harness);
    healthy.shutdown().await?;
    slow.shutdown().await?;
    Ok(())
}

#[rstest::rstest]
#[case::legacy_unsigned(ValiditySignatureMode::Off, false)]
#[case::off_signed(ValiditySignatureMode::Off, true)]
#[case::optional_unsigned(ValiditySignatureMode::VerifyIfPresent, false)]
#[case::optional_signed(ValiditySignatureMode::VerifyIfPresent, true)]
#[case::required_signed(ValiditySignatureMode::Required, true)]
#[tokio::test]
async fn forwards_validity_to_every_builder(
    #[case] validity_signature_mode: ValiditySignatureMode,
    #[case] signed: bool,
) -> Result<()> {
    let (first_tx, mut first_rx) = mpsc::unbounded_channel();
    let first = MockBuilder::spawn(first_tx, None, None, None).await?;
    let (second_tx, mut second_rx) = mpsc::unbounded_channel();
    let second = MockBuilder::spawn(second_tx, None, None, None).await?;
    let config = TxForwardingConfig::new(vec![first.url.clone(), second.url.clone()]);
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    let harness = TestHarness::builder()
        .with_ext::<SendRawTransactionValidityExtension>(SendRawTransactionValidityConfig {
            validity_signature_mode,
            ..Default::default()
        })
        .with_ext::<TxForwardingExtension>(config)
        .with_chain_spec(chain_spec)
        .build()
        .await?;
    let raw = signed_eip1559_transaction();
    let validity = serde_json::from_value(serde_json::json!({
        "type": "storage",
        "params": {
            "address": Account::Bob.address(),
            "slot": "0x1",
            "op": "=",
            "value": "0x2"
        }
    }))?;
    let expected = vec![
        ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(31),
        },
        validity,
    ];
    let validity_signature = if signed {
        Some(Account::Alice.signer().sign_hash_sync(&ValidityAuthorization::signing_hash(
            DEVNET_CHAIN_ID,
            keccak256(&raw),
            &expected,
        ))?)
    } else {
        None
    };
    let client = harness.rpc_client()?;
    let _: alloy_primitives::TxHash = client
        .request(
            "base_sendRawTransactionValidity",
            (
                raw.clone(),
                SendRawTransactionValidityOptions {
                    validity: expected.clone(),
                    validity_signature,
                },
            ),
        )
        .await?;

    let first_forwarded = timeout(WAIT_TIMEOUT, first_rx.recv())
        .await
        .wrap_err("first builder was not called")?
        .ok_or_else(|| eyre::eyre!("first builder channel closed"))?;
    let second_forwarded = timeout(WAIT_TIMEOUT, second_rx.recv())
        .await
        .wrap_err("second builder was not called")?
        .ok_or_else(|| eyre::eyre!("second builder channel closed"))?;
    for forwarded in [&first_forwarded, &second_forwarded] {
        assert_eq!(forwarded.sender, Account::Alice.address());
        assert_eq!(forwarded.raw, raw);
        assert_eq!(forwarded.extensions.validity, expected);
        assert_eq!(forwarded.extensions.validity_signature, validity_signature);
    }
    assert_eq!(first_forwarded.sender, second_forwarded.sender);
    assert_eq!(first_forwarded.raw, second_forwarded.raw);
    assert!(timeout(Duration::from_millis(100), first_rx.recv()).await.is_err());
    assert!(timeout(Duration::from_millis(100), second_rx.recv()).await.is_err());

    drop(harness);
    first.shutdown().await?;
    second.shutdown().await?;
    Ok(())
}

/// Hashes of the transactions in an RPC response, at any depth.
fn hashes(value: &serde_json::Value) -> Vec<TxHash> {
    match value {
        serde_json::Value::Array(items) => items.iter().flat_map(hashes).collect(),
        serde_json::Value::Object(fields) => fields.get("hash").map_or_else(
            || fields.values().flat_map(hashes).collect(),
            |hash| vec![serde_json::from_value(hash.clone()).expect("hash field")],
        ),
        _ => Vec::new(),
    }
}

/// A forwarding node still forwards a private validity transaction with its predicates, but
/// leaves it out of the RPC methods that enumerate its pool, which would return it without them.
#[tokio::test]
async fn private_validity_transaction_is_left_out_of_pool_enumeration() -> Result<()> {
    let (forwarded_tx, mut forwarded_rx) = mpsc::unbounded_channel();
    let builder = MockBuilder::spawn(forwarded_tx, None, None, None).await?;
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    let harness =
        TestHarness::builder()
            .with_ext::<SendRawTransactionValidityExtension>(
                SendRawTransactionValidityConfig::default(),
            )
            .with_ext::<TxForwardingExtension>(TxForwardingConfig::new(vec![builder.url.clone()]))
            .with_chain_spec(chain_spec)
            .build()
            .await?;
    let client = harness.rpc_client()?;
    let (alice, bob) = (Account::Alice.address(), Account::Bob.address());

    let private_raw = signed_eip1559_transaction();
    let validity = vec![ValidityPredicate::BlockNumber {
        op: ValidityOperator::LessThanOrEqual,
        value: U256::from(31),
    }];
    let private: TxHash = client
        .request(
            "base_sendRawTransactionValidity",
            (
                private_raw.clone(),
                SendRawTransactionValidityOptions {
                    validity: validity.clone(),
                    validity_signature: None,
                },
            ),
        )
        .await?;
    let public = *harness
        .provider()
        .send_raw_transaction(&signed_transfer(Account::Bob, 0, 1_000_000_000, 0))
        .await?
        .tx_hash();

    let mut forwarded = Vec::new();
    while forwarded.len() < 2 {
        forwarded.push(
            timeout(WAIT_TIMEOUT, forwarded_rx.recv())
                .await
                .wrap_err("transaction was not forwarded")?
                .ok_or_else(|| eyre::eyre!("builder channel closed"))?,
        );
    }
    let private_forwarded = forwarded
        .iter()
        .find(|transaction| transaction.raw == private_raw)
        .ok_or_else(|| eyre::eyre!("private validity transaction was not forwarded"))?;
    assert_eq!(private_forwarded.extensions.validity, validity);

    // The node holds the transaction: reads by hash still find it.
    let by_hash: serde_json::Value = client.request("eth_getTransactionByHash", (private,)).await?;
    assert_eq!(hashes(&by_hash), vec![private]);

    let pending: serde_json::Value = client.request("eth_pendingTransactions", ()).await?;
    assert_eq!(hashes(&pending), vec![public]);
    let content: serde_json::Value = client.request("txpool_content", ()).await?;
    assert_eq!(hashes(&content), vec![public]);
    let content_from: serde_json::Value = client.request("txpool_contentFrom", (alice,)).await?;
    assert!(hashes(&content_from).is_empty());
    let content_from: serde_json::Value = client.request("txpool_contentFrom", (bob,)).await?;
    assert_eq!(hashes(&content_from), vec![public]);
    let inspect: serde_json::Value = client.request("txpool_inspect", ()).await?;
    let senders = inspect["pending"]
        .as_object()
        .into_iter()
        .chain(inspect["queued"].as_object())
        .flat_map(|by_sender| by_sender.keys())
        .map(|sender| sender.parse())
        .collect::<Result<Vec<alloy_primitives::Address>, _>>()?;
    assert_eq!(senders, vec![bob]);
    let by_nonce: serde_json::Value =
        client.request("eth_getTransactionBySenderAndNonce", (alice, U64::ZERO)).await?;
    assert!(by_nonce.is_null());
    let by_nonce: serde_json::Value =
        client.request("eth_getTransactionBySenderAndNonce", (bob, U64::ZERO)).await?;
    assert_eq!(hashes(&by_nonce), vec![public]);

    drop(harness);
    builder.shutdown().await?;
    Ok(())
}

/// Sends a backlog of cheap transfers and then one high bid to a destination that is stalled, and
/// returns the order the destination received them in once it recovers, as hashes.
///
/// Batches of one and a queue of one keep the forwarding order visible: everything except the
/// in-flight blocker and the single queued transaction waits in the pool, where the reader's lanes
/// decide what goes next.
async fn forwarding_order_after_stall(fifo_percent: u8) -> Result<(Vec<TxHash>, TxHash)> {
    const MAX_FEE: u128 = 10_000_000_000;
    const CHEAP_TIP: u128 = 1_000;
    const HIGH_TIP: u128 = 1_000_000_000;

    let gate = Arc::new(Semaphore::new(0));
    let (received_tx, mut received_rx) = mpsc::unbounded_channel();
    let builder = MockBuilder::spawn(received_tx, None, None, Some(Arc::clone(&gate))).await?;
    let config = TxForwardingConfig::new(vec![builder.url.clone()])
        .with_max_batch_size(1)
        .with_queue_capacity(Some(1))
        .with_fifo_percent(fifo_percent);
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    let harness = TestHarness::builder()
        .with_ext::<TxForwardingExtension>(config)
        .with_chain_spec(chain_spec)
        .build()
        .await?;
    let provider = harness.provider();

    // Stall the destination on a first transaction before the backlog arrives.
    let _pending = provider
        .send_raw_transaction(&signed_transfer(Account::Alice, 0, MAX_FEE, CHEAP_TIP))
        .await?;
    timeout(WAIT_TIMEOUT, received_rx.recv()).await.wrap_err("blocker was not forwarded")?;

    let mut sent = 1;
    for nonce in 0..3 {
        let _pending = provider
            .send_raw_transaction(&signed_transfer(Account::Bob, nonce, MAX_FEE, CHEAP_TIP))
            .await?;
        let _pending = provider
            .send_raw_transaction(&signed_transfer(Account::Deployer, nonce, MAX_FEE, CHEAP_TIP))
            .await?;
        sent += 2;
    }
    let high = signed_transfer(Account::Charlie, 0, MAX_FEE, HIGH_TIP);
    let _pending = provider.send_raw_transaction(&high).await?;
    sent += 1;

    // The reader reuses a pool snapshot for up to 10ms; give it time to age out so the reader
    // sees the high bid when the destination recovers.
    tokio::time::sleep(SNAPSHOT_AGE_OUT).await;
    gate.add_permits(1);
    let mut order = Vec::with_capacity(sent - 1);
    while order.len() < sent - 1 {
        let forwarded = timeout(WAIT_TIMEOUT, received_rx.recv())
            .await
            .wrap_err("backlog was not fully forwarded")?
            .ok_or_else(|| eyre::eyre!("builder channel closed"))?;
        order.push(keccak256(&forwarded.raw));
    }

    drop(harness);
    builder.shutdown().await?;
    Ok((order, keccak256(&high)))
}

#[tokio::test]
async fn priority_lane_forwards_a_late_high_bid_ahead_of_the_backlog() -> Result<()> {
    let (order, high) = forwarding_order_after_stall(0).await?;

    // The one transaction already queued during the stall goes first; the high bid is next.
    let position = order.iter().position(|hash| *hash == high).expect("high bid forwarded");
    assert!(position <= 1, "high bid forwarded at position {position} of {}", order.len());
    Ok(())
}

#[tokio::test]
async fn pure_fifo_forwards_a_late_high_bid_last() -> Result<()> {
    let (order, high) = forwarding_order_after_stall(100).await?;

    assert_eq!(order.last(), Some(&high));
    Ok(())
}
