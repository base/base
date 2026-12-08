//! Integration tests for the transaction send lifecycle with Anvil.
//!
//! Covers [`SimpleTxManager::send`], [`SimpleTxManager::publish_tx`], and
//! [`SimpleTxManager::<RootProvider>::query_receipt`] — the methods that drive a transaction
//! from publication through confirmation.

mod common;

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use alloy_consensus::Transaction;
use alloy_network::TransactionBuilder;
use alloy_primitives::B256;
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::TransactionRequest;
use base_tx_manager::{SendState, SimpleTxManager, TxManager, TxManagerConfig, TxManagerError};
use common::{
    LostAnswer, PublishIntercept, SAFE_ABORT_DEPTH, TEST_RECIPIENT, mine_block,
    pending_transaction, publish_simple_tx, setup_losing_first_publish_answer, setup_with_config,
    setup_with_failing_signer, setup_with_intercepted_publish,
    setup_with_intercepted_publish_and_sleep_notify, setup_without_automine, simple_tx_candidate,
    wait_for_publication,
};
use rstest::rstest;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Returns a config with fast polling suitable for tests.
fn fast_polling_config() -> TxManagerConfig {
    TxManagerConfig {
        num_confirmations: 1,
        receipt_query_interval: Duration::from_millis(50),
        ..TxManagerConfig::default()
    }
}

/// Config optimized for fast test execution: builds on
/// [`fast_polling_config`] with a slower polling interval and a long
/// resubmission timeout to prevent fee bumps during the test.
fn fast_send_config() -> TxManagerConfig {
    TxManagerConfig {
        receipt_query_interval: Duration::from_millis(100),
        resubmission_timeout: Duration::from_secs(60),
        ..fast_polling_config()
    }
}

/// Fee bump interval of [`bump_before_next_poll_config`].
const BUMP_INTERVAL: Duration = Duration::from_secs(1);

/// Fees per gas of the foreign transaction, high enough to replace the manager's.
const FOREIGN_FEES_PER_GAS: u128 = 100_000_000_000;

/// Config where fees are bumped more often than receipts are polled, so a mined transaction
/// can be bumped before its receipt is seen.
fn bump_before_next_poll_config() -> TxManagerConfig {
    TxManagerConfig {
        num_confirmations: 1,
        resubmission_timeout: BUMP_INTERVAL,
        receipt_query_interval: BUMP_INTERVAL + BUMP_INTERVAL / 2,
        safe_abort_nonce_too_low_count: SAFE_ABORT_DEPTH,
        ..TxManagerConfig::default()
    }
}

/// Config that requires many confirmations so mining never satisfies it,
/// useful for testing shutdown and timeout exit paths.
fn unconfirmable_config() -> TxManagerConfig {
    TxManagerConfig {
        num_confirmations: 100,
        receipt_query_interval: Duration::from_millis(50),
        ..TxManagerConfig::default()
    }
}

async fn assert_send_error_resets_nonce(config: TxManagerConfig) {
    let (manager, _anvil) = setup_with_failing_signer(config).await;
    let candidate = simple_tx_candidate();

    let err = manager.send(candidate).await.expect_err("send should fail before publish");
    assert!(matches!(err, TxManagerError::Sign(_)), "expected sign error, got {err:?}");

    let guard = manager.nonce_manager().next_nonce().await.expect("should reserve nonce");
    assert_eq!(guard.nonce(), 0, "nonce manager should be reset after a pre-publish send failure",);
}

// ── send() ────────────────────────────────────────────────────────────

/// Happy-path test: send a simple value transfer through the full
/// `send_tx` event loop and verify the returned receipt.
#[tokio::test]
async fn send_confirms_simple_value_transfer() {
    let (manager, _anvil) = setup_with_config(fast_send_config()).await;

    let receipt =
        tokio::time::timeout(Duration::from_secs(10), manager.send(simple_tx_candidate()))
            .await
            .expect("send should complete within 10 s")
            .expect("send should succeed");

    assert!(receipt.block_number.is_some(), "receipt should have a block number");
    assert_ne!(receipt.transaction_hash, B256::ZERO, "tx hash should be non-zero");
}

/// Happy-path test for `send_async`: the returned `SendHandle` resolves
/// to a valid receipt.
#[tokio::test]
async fn send_async_confirms_simple_value_transfer() {
    let (manager, _anvil) = setup_with_config(fast_send_config()).await;

    let handle = manager.send_async(simple_tx_candidate()).await;

    let receipt = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("send_async should complete within 10 s")
        .expect("send_async should succeed");

    assert!(receipt.block_number.is_some(), "receipt should have a block number");
}

/// A send whose publish reaches the node but gets no answer follows the transaction to its
/// receipt without a fee bump, and does not hand its nonce out again.
#[rstest]
#[case::transport_error(LostAnswer::TransportError)]
#[case::timeout(LostAnswer::Never)]
#[tokio::test]
async fn send_confirms_when_the_publish_answer_is_lost(#[case] lost_answer: LostAnswer) {
    let config = TxManagerConfig { network_timeout: Duration::from_secs(1), ..fast_send_config() };
    let (manager, _anvil, publishes) = setup_losing_first_publish_answer(config, lost_answer).await;

    let receipt =
        tokio::time::timeout(Duration::from_secs(10), manager.send(simple_tx_candidate()))
            .await
            .expect("send should complete within 10 s")
            .expect("a lost publish answer must not fail the send");

    assert!(receipt.block_number.is_some(), "receipt should have a block number");
    assert_eq!(publishes.load(Ordering::SeqCst), 1, "a lost answer must not trigger a fee bump");
    assert_eq!(
        manager.nonce_manager().next_nonce().await.unwrap().nonce(),
        1,
        "the nonce of the lost publish must not be reissued"
    );
}

#[rstest]
#[case::timeout_disabled(Duration::ZERO)]
#[case::timeout_enabled(Duration::from_secs(5))]
#[tokio::test]
async fn send_resets_nonce_manager_on_pre_publish_failure(#[case] tx_send_timeout: Duration) {
    let config = TxManagerConfig { tx_send_timeout, ..fast_send_config() };
    assert_send_error_resets_nonce(config).await;
}

// ── publish_tx() ──────────────────────────────────────────────────────

/// `publish_tx` broadcasts a valid raw transaction, returns a non-zero
/// hash, and records a successful publish on the `SendState`.
#[tokio::test]
async fn publish_tx_success_returns_hash_and_records_publish() {
    let (manager, _anvil) = setup_with_config(TxManagerConfig::default()).await;
    let (tx_hash, send_state, _) = publish_simple_tx(&manager).await;

    assert_ne!(tx_hash, B256::ZERO, "published tx hash should be non-zero");
    assert!(send_state.has_published(), "should record a successful publish");
}

// ── query_receipt() ───────────────────────────────────────────────────

/// `query_receipt` returns `None` for a transaction hash that does not
/// exist on chain, and records `tx_not_mined` on the `SendState`.
#[tokio::test]
async fn query_receipt_returns_none_for_unknown_tx() {
    let (manager, _anvil) = setup_with_config(TxManagerConfig::default()).await;

    let send_state = SendState::new(SAFE_ABORT_DEPTH).expect("should create send state");
    let fake_hash = B256::with_last_byte(0xFF);

    let result = SimpleTxManager::<RootProvider>::query_receipt(
        &send_state,
        manager.provider(),
        fake_hash,
        1,
        Duration::from_secs(10),
    )
    .await
    .expect("query should not error");

    assert!(result.is_none(), "should return None for unknown tx hash");
    // The unknown hash was never mined, so is_waiting_for_confirmation
    // should remain false (tx_not_mined only resets the counter for
    // hashes that were previously tracked).
    assert!(!send_state.is_waiting_for_confirmation(), "no tx should be tracked as mined",);
}

/// `query_receipt` returns `Some(receipt)` when the transaction is mined
/// and has reached the required confirmation depth.
#[tokio::test]
async fn query_receipt_returns_confirmed_receipt() {
    let (manager, _anvil) = setup_with_config(TxManagerConfig::default()).await;
    let (tx_hash, send_state, _) = publish_simple_tx(&manager).await;

    // Mine an extra block so tip_height is strictly ahead of the tx block.
    // Under CI load, query_receipt may see a stale tip on a single-block test.
    mine_block(manager.provider()).await;

    let result = SimpleTxManager::<RootProvider>::query_receipt(
        &send_state,
        manager.provider(),
        tx_hash,
        1,
        Duration::from_secs(10),
    )
    .await
    .expect("query should not error");

    let receipt = result.expect("should return a receipt for a mined tx");
    assert_eq!(receipt.transaction_hash, tx_hash, "receipt hash should match");
    assert!(receipt.block_number.is_some(), "receipt should have a block number");
    assert!(send_state.is_waiting_for_confirmation(), "tx should be tracked as mined",);
}

/// `query_receipt` returns `None` when the receipt exists but the
/// transaction has not reached the required confirmation depth. The
/// `SendState` should still record the transaction as mined.
#[tokio::test]
async fn query_receipt_returns_none_when_not_enough_confirmations() {
    let (manager, _anvil) = setup_with_config(TxManagerConfig::default()).await;
    let (tx_hash, send_state, _) = publish_simple_tx(&manager).await;

    // Under CI load Anvil's auto-mine may not have committed yet.
    mine_block(manager.provider()).await;

    // Require 100 confirmations — far more than the single block Anvil
    // has mined. The receipt exists but is not sufficiently confirmed.
    let result = SimpleTxManager::<RootProvider>::query_receipt(
        &send_state,
        manager.provider(),
        tx_hash,
        100,
        Duration::from_secs(10),
    )
    .await
    .expect("query should not error");

    assert!(result.is_none(), "should return None when not enough confirmations");
    assert!(
        send_state.is_waiting_for_confirmation(),
        "tx should be tracked as mined despite insufficient confirmations",
    );
}

// ── wait_mined() ──────────────────────────────────────────────────────

/// `wait_mined` returns a confirmed receipt for a mined transaction.
#[tokio::test]
async fn wait_mined_returns_confirmed_receipt() {
    let (manager, _anvil) = setup_with_config(fast_polling_config()).await;
    let (tx_hash, send_state, _) = publish_simple_tx(&manager).await;
    let closed = CancellationToken::new();

    let receipt = SimpleTxManager::<RootProvider>::wait_mined(
        &send_state,
        manager.provider(),
        tx_hash,
        manager.config(),
        &closed,
    )
    .await;

    let receipt = receipt.expect("should return a receipt");
    assert_eq!(receipt.transaction_hash, tx_hash, "receipt hash should match");
}

/// `wait_mined` returns `None` when the manager is shut down.
#[tokio::test]
async fn wait_mined_returns_none_on_shutdown() {
    let (manager, _anvil) = setup_with_config(unconfirmable_config()).await;
    let (tx_hash, send_state, _) = publish_simple_tx(&manager).await;
    let closed = CancellationToken::new();
    closed.cancel();

    let receipt = SimpleTxManager::<RootProvider>::wait_mined(
        &send_state,
        manager.provider(),
        tx_hash,
        manager.config(),
        &closed,
    )
    .await;

    assert!(receipt.is_none(), "should return None when closed");
}

// ── wait_for_tx() ─────────────────────────────────────────────────────

/// `wait_for_tx` delivers a receipt through the mpsc channel.
#[tokio::test]
async fn wait_for_tx_delivers_receipt() {
    let (manager, _anvil) = setup_with_config(fast_polling_config()).await;
    let (tx_hash, send_state, _) = publish_simple_tx(&manager).await;
    let closed = CancellationToken::new();
    let (receipt_tx, mut receipt_rx) = mpsc::channel(1);

    let _handle = SimpleTxManager::<RootProvider>::wait_for_tx(
        Arc::new(send_state),
        manager.provider().clone(),
        tx_hash,
        manager.config().clone(),
        receipt_tx,
        closed,
    );

    let receipt = tokio::time::timeout(Duration::from_secs(5), receipt_rx.recv())
        .await
        .expect("should not time out")
        .expect("channel should deliver a receipt");
    assert_eq!(receipt.transaction_hash, tx_hash, "receipt hash should match");
}

/// `wait_for_tx` closes the channel when the manager shuts down.
#[tokio::test]
async fn wait_for_tx_closes_channel_on_shutdown() {
    let (manager, _anvil) = setup_with_config(unconfirmable_config()).await;
    let (tx_hash, send_state, _) = publish_simple_tx(&manager).await;
    let closed = CancellationToken::new();
    closed.cancel();
    let (receipt_tx, mut receipt_rx) = mpsc::channel(1);

    let _handle = SimpleTxManager::<RootProvider>::wait_for_tx(
        Arc::new(send_state),
        manager.provider().clone(),
        tx_hash,
        manager.config().clone(),
        receipt_tx,
        closed,
    );

    let result = tokio::time::timeout(Duration::from_secs(5), receipt_rx.recv())
        .await
        .expect("should not time out");
    assert!(result.is_none(), "channel should close without delivering a receipt");
}

/// `wait_for_tx` exits cleanly without panicking when the receiver is
/// dropped before the task delivers a receipt.
#[tokio::test]
async fn wait_for_tx_does_not_panic_on_dropped_receiver() {
    let (manager, _anvil) = setup_with_config(fast_polling_config()).await;
    let (tx_hash, send_state, _) = publish_simple_tx(&manager).await;
    let closed = CancellationToken::new();
    let (receipt_tx, receipt_rx) = mpsc::channel(1);

    let handle = SimpleTxManager::<RootProvider>::wait_for_tx(
        Arc::new(send_state),
        manager.provider().clone(),
        tx_hash,
        manager.config().clone(),
        receipt_tx,
        closed,
    );

    drop(receipt_rx);

    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("task should not time out")
        .expect("task should not panic");
}

// ── query_receipt() error paths ───────────────────────────────────────

/// `query_receipt` returns `Err` when the provider is unreachable.
#[tokio::test]
async fn query_receipt_returns_error_on_unreachable_provider() {
    // Port 1 is never listening — connection refused is immediate and deterministic.
    let provider = RootProvider::new_http("http://127.0.0.1:1".parse().expect("valid url"));

    let send_state = SendState::new(SAFE_ABORT_DEPTH).expect("should create send state");
    let fake_hash = B256::with_last_byte(0xFF);

    let result = SimpleTxManager::<RootProvider>::query_receipt(
        &send_state,
        &provider,
        fake_hash,
        1,
        Duration::from_secs(2),
    )
    .await;

    assert!(result.is_err(), "query_receipt should fail when provider is unreachable");
}

// ── refused fee bumps ─────────────────────────────────────────────────

/// A fee bump refused because the transaction is already mined does not fail the send.
#[tokio::test]
async fn bump_refused_for_a_mined_transaction_still_delivers_its_receipt() {
    let (manager, _anvil) = setup_without_automine(bump_before_next_poll_config()).await;

    // Mine after the first receipt poll, which runs on publication, and before the first bump.
    let handle = manager.send_async(simple_tx_candidate()).await;
    wait_for_publication(manager.provider(), manager.sender_address()).await;
    let published = pending_transaction(manager.provider()).await;
    tokio::time::sleep(BUMP_INTERVAL / 2).await;
    mine_block(manager.provider()).await;

    let receipt = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("send_async should complete within 10 s")
        .expect("a refused bump must not fail a mined transaction");
    assert_eq!(receipt.transaction_hash, *published.inner.tx_hash());
    assert_eq!(receipt.block_number, Some(1));
}

/// A fee bump refused because a replacement is already mined does not fail the send, which
/// delivers the replacement's receipt.
#[tokio::test]
async fn bump_refused_for_a_mined_replacement_still_delivers_its_receipt() {
    let (manager, _anvil) = setup_without_automine(bump_before_next_poll_config()).await;

    // Mine after the first bump and before the second.
    let handle = manager.send_async(simple_tx_candidate()).await;
    wait_for_publication(manager.provider(), manager.sender_address()).await;
    let original = pending_transaction(manager.provider()).await;
    tokio::time::sleep(BUMP_INTERVAL + BUMP_INTERVAL / 2).await;
    let replacement = pending_transaction(manager.provider()).await;
    assert_ne!(replacement.inner.tx_hash(), original.inner.tx_hash(), "a bump happened");
    mine_block(manager.provider()).await;

    let receipt = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("send_async should complete within 10 s")
        .expect("a refused bump must not fail a mined replacement");
    assert_eq!(receipt.transaction_hash, *replacement.inner.tx_hash());
}

/// A send whose nonce is taken by a transaction it did not publish fails, but only after
/// `safe_abort_nonce_too_low_count` refused bumps.
#[tokio::test]
async fn bumps_refused_for_a_foreign_transaction_fail_the_send() {
    let (manager, _anvil) = setup_without_automine(bump_before_next_poll_config()).await;
    let sender = manager.sender_address();
    let started = Instant::now();
    let handle = manager.send_async(simple_tx_candidate()).await;
    wait_for_publication(manager.provider(), sender).await;

    // Replace the transaction with a better-paid one that Anvil signs, then mine it.
    let foreign = TransactionRequest::default()
        .with_from(sender)
        .with_to(TEST_RECIPIENT)
        .with_nonce(0)
        .with_gas_limit(21_000)
        .with_max_fee_per_gas(FOREIGN_FEES_PER_GAS)
        .with_max_priority_fee_per_gas(FOREIGN_FEES_PER_GAS);
    let foreign_hash = *manager
        .provider()
        .send_transaction(foreign)
        .await
        .expect("anvil accepts the replacement")
        .tx_hash();
    mine_block(manager.provider()).await;

    let error = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("send_async should complete within 10 s")
        .expect_err("a nonce consumed by another transaction must fail the send");
    assert!(matches!(error, TxManagerError::NonceTooLow), "got {error:?}");
    assert!(
        started.elapsed() >= SAFE_ABORT_DEPTH as u32 * BUMP_INTERVAL,
        "the send must not fail before the counted refusals"
    );
    let mined = manager.provider().get_transaction_receipt(foreign_hash).await.unwrap();
    assert!(mined.is_some(), "the foreign transaction took the nonce");
}

// ── send_async() nonce ordering ───────────────────────────────────────

/// Sequential `send_async()` calls receive monotonically increasing nonces,
/// regardless of tokio task scheduling order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_async_preserves_call_order_nonces() {
    let (manager, _anvil) = setup_with_config(fast_send_config()).await;

    let count = 5;
    let mut handles = Vec::with_capacity(count);

    for _ in 0..count {
        handles.push(manager.send_async(simple_tx_candidate()).await);
    }

    let mut nonces: Vec<u64> = Vec::with_capacity(count);
    for handle in handles {
        let receipt = tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("send_async should complete within 30 s")
            .expect("send_async should succeed");

        let tx = manager
            .provider()
            .get_transaction_by_hash(receipt.transaction_hash)
            .await
            .expect("should fetch tx")
            .expect("tx should exist");
        nonces.push(tx.inner.nonce());
    }

    let expected: Vec<u64> = (0..count as u64).collect();
    assert_eq!(nonces, expected, "send_async nonces should match call order");
}

/// When `send_async` fails before publishing (e.g., signing failure), the
/// pre-reserved nonce is returned for reuse by subsequent calls.
#[tokio::test]
async fn send_async_failure_returns_nonce_for_reuse() {
    let (manager, _anvil) = setup_with_failing_signer(fast_send_config()).await;

    let handle = manager.send_async(simple_tx_candidate()).await;
    let err = tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("send_async should complete")
        .expect_err("send_async should fail with signing error");

    assert!(matches!(err, TxManagerError::Sign(_)), "expected sign error, got {err:?}");

    let guard = manager.nonce_manager().next_nonce().await.expect("should get nonce");
    assert_eq!(guard.nonce(), 0, "returned nonce should be reused after send_async failure");
}

/// Dropping `send()` while `publish_tx_with_nonce_retry` is sleeping after an
/// explicit `NonceTooHigh` rejection synchronously queues the unpublished nonce
/// for reuse so the next send does not skip ahead and open a nonce gap.
#[tokio::test]
async fn send_returns_unpublished_nonce_when_dropped_during_nonce_too_high_retry() {
    let retry_delay = Duration::from_secs(60);
    let config = TxManagerConfig {
        publish_max_retries: 3,
        publish_retry_delay: retry_delay,
        ..fast_send_config()
    };
    let (manager, _anvil, retry_sleep_entered) = setup_with_intercepted_publish_and_sleep_notify(
        config,
        PublishIntercept::NonceTooHigh,
        retry_delay,
    )
    .await;

    let mut send_fut = Box::pin(manager.send(simple_tx_candidate()));

    tokio::select! {
        res = &mut send_fut => panic!("send should still be sleeping on retry, got {res:?}"),
        () = retry_sleep_entered.notified() => {}
    }

    // Drop `send()` while sleeping between `NonceTooHigh` retries.
    drop(send_fut);

    let guard = manager.nonce_manager().next_nonce().await.expect("should reserve nonce");
    assert_eq!(
        guard.nonce(),
        0,
        "nonce explicitly rejected with NonceTooHigh must be recycled when send() is dropped"
    );
}

/// Dropping `send()` while `eth_sendRawTransaction` is still in flight on the
/// wire must NOT blindly recycle the nonce, because the transaction may have
/// already reached the node's mempool.
#[tokio::test]
async fn send_does_not_reuse_nonce_when_dropped_while_publish_is_in_flight() {
    let (manager, _anvil, publish_started) =
        setup_with_intercepted_publish(fast_send_config(), PublishIntercept::HangInFlight).await;

    let mut send_fut = Box::pin(manager.send(simple_tx_candidate()));

    tokio::select! {
        res = &mut send_fut => panic!("send should be hanging in publish_tx, got {res:?}"),
        () = publish_started.notified() => {}
    }

    drop(send_fut);

    let guard = manager.nonce_manager().next_nonce().await.expect("should reserve nonce");
    assert_eq!(
        guard.nonce(),
        1,
        "nonce from an in-flight publish must not be recycled because it may be in the mempool"
    );
}

/// When `tx_send_timeout` expires while `send_async`'s `eth_sendRawTransaction`
/// is still in flight on the wire, the pre-reserved nonce must NOT be returned
/// to the reuse pool because the transaction may have reached the node.
#[tokio::test]
async fn send_async_timeout_during_in_flight_publish_does_not_recycle_nonce() {
    let config = TxManagerConfig {
        tx_send_timeout: Duration::from_millis(300),
        network_timeout: Duration::from_secs(10),
        ..fast_send_config()
    };
    let (manager, _anvil, _publish_started) =
        setup_with_intercepted_publish(config, PublishIntercept::HangInFlight).await;

    let handle = manager.send_async(simple_tx_candidate()).await;
    let err = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("send_async should time out")
        .expect_err("send_async should return SendTimeout");
    assert_eq!(err, TxManagerError::SendTimeout);

    let guard = manager.nonce_manager().next_nonce().await.expect("should reserve nonce");
    assert_eq!(
        guard.nonce(),
        1,
        "nonce from an in-flight publish interrupted by SendTimeout must not be recycled"
    );
}

/// When `eth_sendRawTransaction` returns `already known` on an initial non-blob
/// publish, the transaction is already in the mempool and its nonce must NOT be
/// recycled for reuse by the next send.
#[tokio::test]
async fn send_initial_non_blob_already_known_does_not_recycle_nonce() {
    let (manager, _anvil, publish_seen) =
        setup_with_intercepted_publish(fast_send_config(), PublishIntercept::AlreadyKnown).await;

    let send_manager = manager.clone();
    let send_handle = tokio::spawn(async move { send_manager.send(simple_tx_candidate()).await });

    tokio::time::timeout(Duration::from_secs(5), publish_seen.notified())
        .await
        .expect("send should reach eth_sendRawTransaction and observe AlreadyKnown");
    // Allow publish_raw_tx to process the AlreadyKnown reply and enter receipt polling.
    tokio::time::sleep(Duration::from_millis(50)).await;
    manager.close();

    let err = send_handle
        .await
        .expect("send task should not panic")
        .expect_err("closing manager should abort receipt polling for already-known tx");
    assert_eq!(err, TxManagerError::ChannelClosed);

    let guard = manager.nonce_manager().next_nonce().await.expect("should reserve nonce");
    assert_eq!(guard.nonce(), 1, "nonce confirmed AlreadyKnown in mempool must not be recycled");
}
