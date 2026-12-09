//! Integration tests for the builder's RPC extensions: the builder RPC with the mempool off,
//! and the public validity ingress.

use alloy_consensus::SignableTransaction;
use alloy_eips::eip2718::Encodable2718;
use alloy_json_rpc::RpcError;
use alloy_network::TransactionBuilder;
use alloy_primitives::{Address, Bytes, TxHash, U256};
use alloy_rpc_client::RpcClient;
use alloy_signer::SignerSync;
use base_builder_core::{BuilderApiExtension, BuilderApiExtensionArgs, BuilderApiExtensionConfig};
use base_common_rpc_types::BaseTransactionRequest;
use base_execution_txpool::BasePooledTransaction;
use base_mempool_check::ValiditySignatureMode;
use base_mempool_rpc::{
    DEFAULT_MAX_VALIDITY_PREDICATES, InsertResponse, MempoolSnapshot, TransactionValidity,
    ValidatedTransaction, ValidityAuthorization, ValidityOperator, ValidityPredicate,
};
use base_node_runner::test_utils::TestHarness;
use base_test_utils::Account;
use base_txpool_rpc::{
    SendRawTransactionValidityConfig, SendRawTransactionValidityExtension,
    SendRawTransactionValidityOptions,
};
use reth_transaction_pool::PoolTransaction;

/// Sets up a test harness with the `BuilderApiExtension` installed and the mempool off.
async fn setup() -> eyre::Result<(TestHarness, RpcClient)> {
    let config = BuilderApiExtensionArgs::from(BuilderApiExtensionConfig::default());
    let harness = TestHarness::builder().with_ext::<BuilderApiExtension>(config).build().await?;
    let client = harness.rpc_client()?;
    Ok((harness, client))
}

/// Sets up a test harness with the builder's public validity ingress.
async fn setup_with_validity_ingress(
    max_validity_predicates: usize,
    validity_signature_mode: ValiditySignatureMode,
) -> eyre::Result<(TestHarness, RpcClient)> {
    let harness = TestHarness::builder()
        .with_ext::<SendRawTransactionValidityExtension>(SendRawTransactionValidityConfig {
            max_validity_predicates,
            validity_signature_mode,
            ..Default::default()
        })
        .build()
        .await?;
    let client = harness.rpc_client()?;
    Ok((harness, client))
}

/// Creates a recoverably signed EIP-1559 transaction for public validity ingress.
fn signed_eip1559_tx(chain_id: u64) -> Bytes {
    let account = Account::Alice;
    let request = BaseTransactionRequest::default()
        .from(account.address())
        .transaction_type(2u8)
        .with_gas_limit(21_000)
        .with_max_fee_per_gas(1_000_000_000)
        .with_max_priority_fee_per_gas(1_000_000)
        .with_chain_id(chain_id)
        .to(Address::ZERO)
        .with_nonce(0);
    let transaction = request.build_typed_tx().expect("valid transaction request");
    let signature = account
        .signer()
        .sign_hash_sync(&transaction.signature_hash())
        .expect("test account should sign transaction");

    transaction.into_signed(signature).encoded_2718().into()
}

/// With the mempool off, the builder RPC refuses inserts and the snapshot: there is no pool to
/// answer them.
#[tokio::test]
async fn with_the_mempool_off_the_builder_rpc_refuses() -> eyre::Result<()> {
    let (harness, client) = setup().await?;
    let tx = ValidatedTransaction {
        sender: Account::Alice.address(),
        raw: signed_eip1559_tx(harness.chain_id()),
        validity: TransactionValidity::default(),
    };
    let insert = client
        .request::<_, InsertResponse>("base_insertValidatedTransactionsV2", (vec![tx], false))
        .await;
    let snapshot =
        client.request::<_, MempoolSnapshot>("base_mempoolSnapshot", (None::<Address>, 10)).await;
    for error in [insert.unwrap_err(), snapshot.unwrap_err()] {
        let RpcError::ErrorResp(error) = error else { panic!("a JSON-RPC error, not {error}") };
        assert_eq!(error.code, -32002, "{error}");
    }
    Ok(())
}

/// Verifies public validity ingress accepts a well-formed validity transaction.
#[tokio::test]
async fn test_send_raw_transaction_validity_accepted() -> eyre::Result<()> {
    let (enabled_harness, enabled_client) =
        setup_with_validity_ingress(DEFAULT_MAX_VALIDITY_PREDICATES, ValiditySignatureMode::Off)
            .await?;
    let enabled: Result<TxHash, _> = enabled_client
        .request(
            "base_sendRawTransactionValidity",
            (
                signed_eip1559_tx(enabled_harness.chain_id()),
                SendRawTransactionValidityOptions {
                    validity: vec![
                        ValidityPredicate::Balance {
                            address: Account::Alice.address(),
                            op: ValidityOperator::Equal,
                            value: U256::ZERO,
                        },
                        ValidityPredicate::Nonce {
                            address: Account::Alice.address(),
                            op: ValidityOperator::Equal,
                            value: U256::ZERO,
                        },
                        ValidityPredicate::BlockNumber {
                            op: ValidityOperator::LessThanOrEqual,
                            value: U256::from(31),
                        },
                    ],
                    validity_signature: None,
                },
            ),
        )
        .await;
    assert!(enabled.is_ok(), "enabled builder should accept validity ingress: {enabled:?}");

    Ok(())
}

/// Verifies public validity ingress enforces the builder's configured predicate limit.
#[tokio::test]
async fn test_send_raw_transaction_validity_enforces_configured_limit() -> eyre::Result<()> {
    let (harness, client) = setup_with_validity_ingress(1, ValiditySignatureMode::Off).await?;
    let predicate = ValidityPredicate::Balance {
        address: Account::Alice.address(),
        op: ValidityOperator::Equal,
        value: U256::ZERO,
    };
    let result: Result<TxHash, _> = client
        .request(
            "base_sendRawTransactionValidity",
            (
                signed_eip1559_tx(harness.chain_id()),
                SendRawTransactionValidityOptions {
                    validity: vec![predicate; 2],
                    validity_signature: None,
                },
            ),
        )
        .await;
    let error = result.expect_err("builder should reject validity above its configured limit");

    assert!(error.to_string().contains("too many validity predicates"));
    assert!(error.to_string().contains("maximum 1"));
    Ok(())
}

/// The builder's raw validity ingress enforces its local staged signature policy.
#[rstest::rstest]
#[case::unsigned_off(ValiditySignatureMode::Off, false, false, true)]
#[case::signed_off(ValiditySignatureMode::Off, true, false, true)]
#[case::bad_off(ValiditySignatureMode::Off, true, true, true)]
#[case::unsigned_optional(ValiditySignatureMode::VerifyIfPresent, false, false, true)]
#[case::signed_optional(ValiditySignatureMode::VerifyIfPresent, true, false, true)]
#[case::bad_optional(ValiditySignatureMode::VerifyIfPresent, true, true, false)]
#[case::unsigned_required(ValiditySignatureMode::Required, false, false, false)]
#[case::bad_required(ValiditySignatureMode::Required, true, true, false)]
#[case::signed_required(ValiditySignatureMode::Required, true, false, true)]
#[tokio::test]
async fn signed_predicates_at_the_raw_validity_ingress(
    #[case] mode: ValiditySignatureMode,
    #[case] sign: bool,
    #[case] tamper: bool,
    #[case] accepted: bool,
) -> eyre::Result<()> {
    let (harness, client) =
        setup_with_validity_ingress(DEFAULT_MAX_VALIDITY_PREDICATES, mode).await?;
    let raw = signed_eip1559_tx(harness.chain_id());
    let pooled: BasePooledTransaction = BasePooledTransaction::recover_raw_transaction(&raw)?;
    let mut validity = vec![
        ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(31),
        },
        ValidityPredicate::Nonce {
            address: Account::Alice.address(),
            op: ValidityOperator::Equal,
            value: U256::ZERO,
        },
    ];
    let signature = if sign {
        Some(Account::Alice.signer().sign_hash_sync(&ValidityAuthorization::signing_hash(
            harness.chain_id(),
            *pooled.hash(),
            &validity,
        ))?)
    } else {
        None
    };
    if tamper {
        validity.push(ValidityPredicate::Balance {
            address: Account::Alice.address(),
            op: ValidityOperator::GreaterThan,
            value: U256::ZERO,
        });
    }
    let options = SendRawTransactionValidityOptions { validity, validity_signature: signature };
    let result = client
        .request::<_, TxHash>("base_sendRawTransactionValidity", (raw, options))
        .await
        .map(|_| ());
    if accepted {
        result?;
    } else {
        let error = result.expect_err("unauthorized sidecar must not enter the pool");
        let RpcError::ErrorResp(error) = error else {
            panic!("expected a JSON-RPC signature policy error, got {error}");
        };
        let reason: String =
            serde_json::from_str(error.data.expect("signature rejection reason").get())?;
        assert_eq!(reason, if sign { "invalid" } else { "missing" });
    }
    Ok(())
}
