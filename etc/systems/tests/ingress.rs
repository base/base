//! System tests for the ingress.
//!
//! The builder runs the new mempool `on`, with an in-process ingress in front of it. The client
//! proxies the transactions it is sent to the ingress, which sends them to the builder's mempool
//! and answers with its verdict: a returned hash means the mempool holds the transaction.
//!
//! One test runs without the ingress: the builder's mempool is `off`, and the client proxies a
//! validity transaction to the builder's own `base_sendRawTransactionValidity`, which checks it
//! and puts it in the node's pool.

use std::time::Duration;

use alloy_consensus::{SignableTransaction, TxReceipt};
use alloy_eips::eip2718::Encodable2718;
use alloy_json_rpc::RpcError;
use alloy_network::TransactionBuilder;
use alloy_primitives::{Address, B256, Bytes, U256, address};
use alloy_provider::Provider;
use alloy_rpc_client::RpcClient;
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_consensus::{Call, TxBase, TxBaseSigned};
use base_common_rpc_types::BaseTransactionRequest;
use base_mempool_check::ValiditySignatureMode;
use base_mempool_rpc::{
    DEFAULT_MAX_VALIDITY_PREDICATES, ValidityAuthorization, ValidityOperator, ValidityPredicate,
};
use base_system_tests::{
    ANVIL_ACCOUNT_1, ANVIL_ACCOUNT_2, ANVIL_ACCOUNT_3, ANVIL_ACCOUNT_4, Account,
    SystemTestProviderExt, SystemTestStack, SystemTestStackBuilder,
};
use base_txpool_rpc::SendRawTransactionValidityOptions;
use eyre::{Result, WrapErr};

const L1_CHAIN_ID: u64 = 1337;
const L2_CHAIN_ID: u64 = 84538453;
const TX_RECEIPT_TIMEOUT: Duration = Duration::from_secs(60);
const SYNC_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum predicate expiry in blocks at 200 ms per block (60 seconds).
const PREDICATE_EXPIRY_BLOCKS: u64 = 300;

/// The value each test transaction sends.
const TRANSFER_VALUE: u64 = 1_000_000_000;

/// The recipient of the plain transfers.
const RECIPIENT: Address = address!("0x000000000000000000000000000000000000dEaD");

/// A stack with Denim and Everest active from genesis, so validity transactions and Base
/// transactions are built by the native payload builder. Without the ingress, the builder's
/// mempool is `off`.
fn native_stack() -> SystemTestStackBuilder {
    SystemTestStackBuilder::new()
        .with_l1_chain_id(L1_CHAIN_ID)
        .with_l2_chain_id(L2_CHAIN_ID)
        .with_base_cobalt_activation_block(0)
        .with_base_denim_activation_block(0)
        .with_base_everest_activation_block(0)
}

/// [`native_stack`] with the ingress.
fn validity_stack() -> SystemTestStackBuilder {
    native_stack().with_ingress()
}

/// Starts `builder` and waits until both nodes are past block 3.
async fn start(builder: SystemTestStackBuilder) -> Result<SystemTestStack> {
    let system = builder.build().await?;
    system.l2_builder_provider()?.wait_for_block(3, SYNC_TIMEOUT).await?;
    system.l2_client_provider()?.wait_for_block(3, SYNC_TIMEOUT).await?;
    Ok(system)
}

/// The signer of `account`.
fn signer(account: &Account) -> Result<PrivateKeySigner> {
    Ok(PrivateKeySigner::from_bytes(&account.private_key)?)
}

/// Builds the bounded block-number expiry every validity transaction needs.
///
/// `current_block` is the client's latest block, which can lag the builder's by a few blocks; the
/// builder's mempool measures the window from its own head.
fn block_expiry_bound(current_block: u64) -> ValidityPredicate {
    ValidityPredicate::BlockNumber {
        op: ValidityOperator::LessThanOrEqual,
        value: U256::from(current_block.saturating_add(PREDICATE_EXPIRY_BLOCKS)),
    }
}

/// Creates a signed EIP-1559 transfer and returns its raw bytes and hash.
fn create_signed_eip1559_tx(
    signer: &PrivateKeySigner,
    nonce: u64,
    recipient: Address,
) -> Result<(Bytes, B256)> {
    let tx = BaseTransactionRequest::default()
        .from(signer.address())
        .to(recipient)
        .value(U256::from(TRANSFER_VALUE))
        .transaction_type(2)
        .with_gas_limit(21000)
        .with_max_fee_per_gas(1_000_000_000)
        .with_max_priority_fee_per_gas(1_000_000)
        .with_chain_id(L2_CHAIN_ID)
        .with_nonce(nonce)
        .build_typed_tx()
        .map_err(|e| eyre::eyre!("invalid transaction request: {e:?}"))?;
    let signature = signer.sign_hash_sync(&tx.signature_hash())?;
    let signed = tx.into_signed(signature);
    Ok((signed.encoded_2718().into(), *signed.hash()))
}

/// Creates a signed, self-paying Base transaction and returns its raw bytes and hash.
fn create_signed_base_tx(signer: &PrivateKeySigner, nonce_sequence: u64) -> Result<(Bytes, B256)> {
    let tx = TxBase {
        chain_id: L2_CHAIN_ID,
        sender: None,
        nonce_key: U256::ZERO,
        nonce_sequence,
        valid_after: 0,
        valid_before: 0,
        max_priority_fee_per_gas: 0,
        max_fee_per_gas: 1_000_000_000,
        gas_limit: 200_000,
        account_changes: Vec::new(),
        calls: vec![vec![Call {
            to: Address::repeat_byte(0xde),
            value: U256::ZERO,
            data: Bytes::new(),
        }]],
        metadata: Bytes::new(),
        payer: None,
    };
    let signature = signer.sign_hash_sync(&tx.sender_signature_hash())?;
    let signed = TxBaseSigned::new(tx, signature.as_bytes().to_vec().into(), Bytes::new());
    Ok((signed.encoded_2718().into(), *signed.hash()))
}

/// Sends `raw` with unsigned `validity` to the client and returns the hash it answers.
async fn send_validity(
    system: &SystemTestStack,
    raw: Bytes,
    validity: Vec<ValidityPredicate>,
) -> Result<B256> {
    let client = RpcClient::builder().http(system.l2_client_rpc_url()?);
    Ok(client
        .request(
            "base_sendRawTransactionValidity",
            (raw, SendRawTransactionValidityOptions { validity, validity_signature: None }),
        )
        .await?)
}

/// A transaction sent to the client reaches the builder through the ingress and is included.
#[tokio::test]
async fn a_transaction_sent_to_the_client_is_included() -> Result<()> {
    let system = start(
        SystemTestStackBuilder::new()
            .with_l1_chain_id(L1_CHAIN_ID)
            .with_l2_chain_id(L2_CHAIN_ID)
            .with_ingress(),
    )
    .await?;
    let builder = system.l2_builder_provider()?;
    let client = system.l2_client_provider()?;
    let signer = signer(&ANVIL_ACCOUNT_1)?;
    client.wait_for_balance(signer.address(), SYNC_TIMEOUT).await?;

    let nonce = client.get_transaction_count(signer.address()).await?;
    let (raw, tx_hash) = create_signed_eip1559_tx(&signer, nonce, RECIPIENT)?;
    let pending = client.send_raw_transaction(&raw).await?;
    assert_eq!(*pending.tx_hash(), tx_hash);

    let receipt = builder.wait_for_receipt(tx_hash, TX_RECEIPT_TIMEOUT).await?;
    assert_eq!(receipt.inner.transaction_hash, tx_hash);
    assert!(receipt.inner.block_number.is_some());
    assert_eq!(receipt.inner.from, signer.address());
    assert_eq!(receipt.inner.to, Some(RECIPIENT));

    system.shutdown().await?;
    Ok(())
}

/// With the mempool `off`, a validity transaction sent to the client reaches the builder's own
/// validity endpoint, waits in the node's pool and is included.
#[tokio::test]
async fn without_the_ingress_a_validity_transaction_is_included() -> Result<()> {
    let system = start(native_stack()).await?;
    let builder = system.l2_builder_provider()?;
    let signer = signer(&ANVIL_ACCOUNT_3)?;
    let sender = signer.address();
    builder.wait_for_balance(sender, SYNC_TIMEOUT).await?;

    let nonce = builder.get_transaction_count(sender).await?;
    let balance_before = builder.get_balance(RECIPIENT).await?;
    let (raw, tx_hash) = create_signed_eip1559_tx(&signer, nonce, RECIPIENT)?;
    let current_block = builder.get_block_number().await?;
    let validity = vec![
        ValidityPredicate::Balance {
            address: sender,
            op: ValidityOperator::GreaterThan,
            value: U256::ZERO,
        },
        block_expiry_bound(current_block),
    ];
    assert_eq!(send_validity(&system, raw, validity).await?, tx_hash);

    let receipt = builder.wait_for_receipt(tx_hash, TX_RECEIPT_TIMEOUT).await?;
    assert_eq!(receipt.inner.from, sender);
    assert_eq!(receipt.inner.to, Some(RECIPIENT));
    assert_eq!(builder.get_balance(RECIPIENT).await?, balance_before + U256::from(TRANSFER_VALUE));

    system.shutdown().await?;
    Ok(())
}

/// Forty transactions from four senders, interleaved, are all held and included.
#[tokio::test]
async fn transactions_from_several_senders_are_all_included() -> Result<()> {
    const TXS_PER_ACCOUNT: u64 = 10;

    let system = start(
        SystemTestStackBuilder::new()
            .with_l1_chain_id(L1_CHAIN_ID)
            .with_l2_chain_id(L2_CHAIN_ID)
            .with_ingress(),
    )
    .await?;
    let builder = system.l2_builder_provider()?;
    let client = system.l2_client_provider()?;
    let signers = [&*ANVIL_ACCOUNT_1, &*ANVIL_ACCOUNT_2, &*ANVIL_ACCOUNT_3, &*ANVIL_ACCOUNT_4]
        .into_iter()
        .map(signer)
        .collect::<Result<Vec<_>>>()?;
    let mut nonces = Vec::with_capacity(signers.len());
    for signer in &signers {
        client.wait_for_balance(signer.address(), SYNC_TIMEOUT).await?;
        nonces.push(client.get_transaction_count(signer.address()).await?);
    }

    let mut expected = Vec::new();
    for offset in 0..TXS_PER_ACCOUNT {
        for (signer, nonce) in signers.iter().zip(&nonces) {
            let (raw, tx_hash) = create_signed_eip1559_tx(signer, nonce + offset, RECIPIENT)?;
            let pending = client
                .send_raw_transaction(&raw)
                .await
                .wrap_err_with(|| format!("{} at nonce {}", signer.address(), nonce + offset))?;
            assert_eq!(*pending.tx_hash(), tx_hash);
            expected.push((signer.address(), tx_hash));
        }
    }

    for (sender, tx_hash) in expected {
        let receipt = builder.wait_for_receipt(tx_hash, TX_RECEIPT_TIMEOUT).await?;
        assert_eq!(receipt.inner.from, sender);
        assert_eq!(receipt.inner.to, Some(RECIPIENT));
    }

    system.shutdown().await?;
    Ok(())
}

/// Under `required` the ingress refuses unsigned predicates for good, and user-signed ones reach
/// the builder's chain whatever their order.
#[tokio::test]
async fn signed_validity_is_included_under_required_signatures() -> Result<()> {
    let system =
        start(validity_stack().with_validity_signature_mode(ValiditySignatureMode::Required))
            .await?;
    let builder = system.l2_builder_provider()?;
    let client = system.l2_client_provider()?;
    let signer = signer(&ANVIL_ACCOUNT_1)?;
    let recipient = ANVIL_ACCOUNT_2.address;
    let previous_balance = builder.get_balance(recipient).await?;
    let nonce = client.get_transaction_count(signer.address()).await?;
    let (raw, tx_hash) = create_signed_eip1559_tx(&signer, nonce, recipient)?;
    let mut validity = vec![
        ValidityPredicate::Balance {
            address: signer.address(),
            op: ValidityOperator::GreaterThan,
            value: U256::ZERO,
        },
        block_expiry_bound(client.get_block_number().await?),
    ];

    let client_rpc = RpcClient::builder().http(system.l2_client_rpc_url()?);
    let unsigned =
        SendRawTransactionValidityOptions { validity: validity.clone(), validity_signature: None };
    let error = client_rpc
        .request::<_, B256>("base_sendRawTransactionValidity", (raw.clone(), unsigned))
        .await
        .expect_err("required signatures refuse unsigned predicates");
    let RpcError::ErrorResp(error) = error else {
        panic!("expected a JSON-RPC refusal, got {error}");
    };
    // As a node with the mempool off answers: invalid params, its message, and the label as data.
    assert_eq!(error.code, -32602, "an unsigned submission is refused: {error}");
    assert_eq!(error.message, "validity predicates require a sender signature");
    let data: serde_json::Value =
        serde_json::from_str(error.data.as_ref().expect("the signature label").get())?;
    assert_eq!(data, "missing");

    let signature = signer.sign_hash_sync(&ValidityAuthorization::signing_hash(
        L2_CHAIN_ID,
        tx_hash,
        &validity,
    ))?;
    // The signature does not depend on the order the predicates are evaluated in.
    validity.reverse();
    let submitted: B256 = client_rpc
        .request(
            "base_sendRawTransactionValidity",
            (
                raw,
                SendRawTransactionValidityOptions { validity, validity_signature: Some(signature) },
            ),
        )
        .await?;
    assert_eq!(submitted, tx_hash);

    let receipt = builder.wait_for_receipt(tx_hash, TX_RECEIPT_TIMEOUT).await?;
    assert!(receipt.inner.inner.status());
    assert_eq!(receipt.inner.from, signer.address());
    assert_eq!(
        builder.get_balance(recipient).await?,
        previous_balance + U256::from(TRANSFER_VALUE)
    );

    system.shutdown().await?;
    Ok(())
}

/// A transaction whose predicates of every kind hold is included, with its state transition
/// unchanged by them.
#[tokio::test]
async fn matching_validity_predicates_are_included() -> Result<()> {
    let system = start(validity_stack()).await?;
    let builder = system.l2_builder_provider()?;
    let client = system.l2_client_provider()?;
    let signer = signer(&ANVIL_ACCOUNT_1)?;
    let sender = signer.address();
    client.wait_for_balance(sender, SYNC_TIMEOUT).await?;

    let nonce = client.get_transaction_count(sender).await?;
    let recipient_balance_before = builder.get_balance(RECIPIENT).await?;
    let (raw, tx_hash) = create_signed_eip1559_tx(&signer, nonce, RECIPIENT)?;
    let current_block = client.get_block_number().await?;
    let validity = vec![
        ValidityPredicate::Balance {
            address: sender,
            op: ValidityOperator::GreaterThan,
            value: U256::ZERO,
        },
        ValidityPredicate::Nonce {
            address: sender,
            op: ValidityOperator::Equal,
            value: U256::from(nonce),
        },
        ValidityPredicate::Storage {
            address: RECIPIENT,
            slot: U256::from(1),
            mask: U256::MAX,
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        },
        ValidityPredicate::BlockNumber {
            op: ValidityOperator::GreaterThan,
            value: U256::from(current_block),
        },
        block_expiry_bound(current_block),
    ];
    assert_eq!(send_validity(&system, raw, validity).await?, tx_hash);

    let receipt = builder.wait_for_receipt(tx_hash, TX_RECEIPT_TIMEOUT).await?;
    assert_eq!(receipt.inner.from, sender);
    assert_eq!(receipt.inner.to, Some(RECIPIENT));
    assert_eq!(
        builder.get_balance(RECIPIENT).await?,
        recipient_balance_before + U256::from(TRANSFER_VALUE),
        "the predicates must not alter the signed transaction's state transition"
    );

    system.shutdown().await?;
    Ok(())
}

/// An Everest Base transaction carrying predicates is included by the native payload builder.
#[tokio::test]
async fn base_tx_validity_transaction_is_included() -> Result<()> {
    let system = start(validity_stack()).await?;
    let builder = system.l2_builder_provider()?;
    let client = system.l2_client_provider()?;
    let signer = signer(&ANVIL_ACCOUNT_1)?;
    let sender = signer.address();
    client.wait_for_balance(sender, SYNC_TIMEOUT).await?;

    let nonce_sequence = client.get_transaction_count(sender).await?;
    let (raw, tx_hash) = create_signed_base_tx(&signer, nonce_sequence)?;
    let validity = vec![
        ValidityPredicate::Balance {
            address: sender,
            op: ValidityOperator::GreaterThan,
            value: U256::ZERO,
        },
        block_expiry_bound(client.get_block_number().await?),
    ];
    assert_eq!(send_validity(&system, raw, validity).await?, tx_hash);

    let receipt = builder.wait_for_receipt(tx_hash, TX_RECEIPT_TIMEOUT).await?;
    assert!(receipt.inner.inner.status());

    system.shutdown().await?;
    Ok(())
}

/// Submits from `ANVIL_ACCOUNT_1` a transfer whose `predicate` is false, checks it stays out of
/// two blocks, then has `ANVIL_ACCOUNT_2` send `trigger_to` the transfer that makes it true, and
/// checks the held transaction lands no earlier than the trigger.
async fn lands_after_its_predicate_becomes_true(
    system: &SystemTestStack,
    predicate: ValidityPredicate,
    trigger_to: Address,
) -> Result<()> {
    let builder = system.l2_builder_provider()?;
    let client = system.l2_client_provider()?;
    let validity_signer = signer(&ANVIL_ACCOUNT_1)?;
    let trigger_signer = signer(&ANVIL_ACCOUNT_2)?;
    client.wait_for_balance(validity_signer.address(), SYNC_TIMEOUT).await?;
    client.wait_for_balance(trigger_signer.address(), SYNC_TIMEOUT).await?;

    let trigger_nonce = client.get_transaction_count(trigger_signer.address()).await?;
    let validity_nonce = client.get_transaction_count(validity_signer.address()).await?;
    let (raw, tx_hash) = create_signed_eip1559_tx(&validity_signer, validity_nonce, RECIPIENT)?;
    let validity = vec![predicate, block_expiry_bound(client.get_block_number().await?)];
    // The hash is the mempool's verdict: it holds the transaction. Two blocks without a receipt
    // then show the false predicate, not delivery, keeps it out.
    assert_eq!(send_validity(system, raw, validity).await?, tx_hash);
    assert!(builder.get_transaction_by_hash(tx_hash).await?.is_some());
    let held_at = builder.get_block_number().await?;
    builder.wait_for_block(held_at + 2, SYNC_TIMEOUT).await?;
    assert!(
        builder.get_transaction_receipt(tx_hash).await?.is_none(),
        "the transaction landed while its predicate was false"
    );

    let (raw_trigger, trigger_hash) =
        create_signed_eip1559_tx(&trigger_signer, trigger_nonce, trigger_to)?;
    let pending = client.send_raw_transaction(&raw_trigger).await?;
    assert_eq!(*pending.tx_hash(), trigger_hash);
    let trigger_receipt = builder.wait_for_receipt(trigger_hash, TX_RECEIPT_TIMEOUT).await?;
    let receipt = builder.wait_for_receipt(tx_hash, TX_RECEIPT_TIMEOUT).await?;
    assert!(
        trigger_receipt.inner.block_number <= receipt.inner.block_number,
        "the transaction landed before the state change that satisfied it"
    );
    Ok(())
}

/// A held transaction waits for a balance predicate to become true.
#[tokio::test]
async fn validity_transaction_lands_after_balance_predicate_becomes_true() -> Result<()> {
    let system = start(validity_stack()).await?;
    let watched = Address::repeat_byte(0x42);
    assert_eq!(system.l2_builder_provider()?.get_balance(watched).await?, U256::ZERO);

    let predicate = ValidityPredicate::Balance {
        address: watched,
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::from(1),
    };
    lands_after_its_predicate_becomes_true(&system, predicate, watched).await?;
    assert!(system.l2_builder_provider()?.get_balance(watched).await? >= U256::from(1));

    system.shutdown().await?;
    Ok(())
}

/// A held transaction waits for another account's nonce to advance.
#[tokio::test]
async fn validity_transaction_lands_after_nonce_predicate_becomes_true() -> Result<()> {
    let system = start(validity_stack()).await?;
    let client = system.l2_client_provider()?;
    let watched = ANVIL_ACCOUNT_2.address;
    client.wait_for_balance(watched, SYNC_TIMEOUT).await?;
    let trigger_nonce = client.get_transaction_count(watched).await?;

    let predicate = ValidityPredicate::Nonce {
        address: watched,
        op: ValidityOperator::Equal,
        value: U256::from(trigger_nonce + 1),
    };
    lands_after_its_predicate_becomes_true(&system, predicate, RECIPIENT).await?;
    assert_eq!(
        system.l2_builder_provider()?.get_transaction_count(watched).await?,
        trigger_nonce + 1
    );

    system.shutdown().await?;
    Ok(())
}

/// Malformed predicate batches, and predicates that never expire, are refused for their reason,
/// and neither node keeps the transaction.
#[tokio::test]
async fn invalid_validity_batches_are_refused() -> Result<()> {
    let system = start(validity_stack()).await?;
    let builder = system.l2_builder_provider()?;
    let client = system.l2_client_provider()?;
    let signer = signer(&ANVIL_ACCOUNT_1)?;
    client.wait_for_balance(signer.address(), SYNC_TIMEOUT).await?;
    let nonce = client.get_transaction_count(signer.address()).await?;
    let (raw, tx_hash) = create_signed_eip1559_tx(&signer, nonce, RECIPIENT)?;
    let repeated = ValidityPredicate::Balance {
        address: signer.address(),
        op: ValidityOperator::GreaterThan,
        value: U256::ZERO,
    };
    let invalid_batches = [
        (Vec::new(), "must not be empty"),
        (
            vec![repeated.clone(); DEFAULT_MAX_VALIDITY_PREDICATES + 1],
            "too many validity predicates",
        ),
        (
            vec![ValidityPredicate::Storage {
                address: RECIPIENT,
                slot: U256::ZERO,
                mask: U256::from(0xff),
                op: ValidityOperator::Equal,
                value: U256::from(0x100),
            }],
            "outside its mask",
        ),
        (vec![repeated], "block-number predicate with an upper bound"),
    ];

    for (validity, reason) in invalid_batches {
        let refused = send_validity(&system, raw.clone(), validity.clone()).await;
        let error = refused.expect_err(&format!("{validity:?} was accepted"));
        assert!(error.to_string().contains(reason), "{validity:?}: {error}");
    }
    assert!(client.get_transaction_by_hash(tx_hash).await?.is_none());
    assert!(builder.get_transaction_by_hash(tx_hash).await?.is_none());

    system.shutdown().await?;
    Ok(())
}
