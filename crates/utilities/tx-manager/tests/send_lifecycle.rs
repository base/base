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

use alloy_consensus::{SignableTransaction, Transaction};
use alloy_network::{EthereumWallet, TransactionBuilder, TxSigner};
use alloy_primitives::{Address, B256, Bytes, Signature};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::TransactionRequest;
use async_trait::async_trait;
use base_tx_manager::{
    NoopTxMetrics, SendState, SimpleTxManager, TxCandidate, TxManager, TxManagerConfig,
    TxManagerError,
};
use common::{
    FirstPublishAction, LostAnswer, SAFE_ABORT_DEPTH, TEST_RECIPIENT, mine_block,
    pending_transaction, publish_simple_tx, setup_anvil, setup_losing_first_publish_answer,
    setup_with_config, setup_with_failing_signer, setup_with_first_publish_action,
    setup_without_automine, simple_tx_candidate, tx_nonce, wait_for_publication,
};
use rstest::rstest;
use tokio::sync::{Notify, mpsc};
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

/// Runtime code that succeeds only once: `require(sload(0) == 0); sstore(0, 1)`.
const RUNS_ONCE: Bytes = Bytes::from_static(&[
    0x60, 0x00, 0x54, 0x60, 0x0c, 0x57, 0x60, 0x01, 0x60, 0x00, 0x55, 0x00, 0x5b, 0x60, 0x00, 0x60,
    0x00, 0xfd,
]);

/// A call that can succeed only once is still replaced while it is pending. The pending block
/// already holds the version to replace, so estimating the replacement's gas there reverts.
#[tokio::test]
async fn fees_of_a_pending_call_that_succeeds_only_once_are_bumped() {
    let (manager, _anvil) = setup_without_automine(bump_before_next_poll_config()).await;
    manager
        .provider()
        .raw_request::<_, ()>("anvil_setCode".into(), (TEST_RECIPIENT, RUNS_ONCE))
        .await
        .expect("anvil_setCode should succeed");

    let handle =
        manager.send_async(TxCandidate { to: Some(TEST_RECIPIENT), ..Default::default() }).await;
    wait_for_publication(manager.provider(), manager.sender_address()).await;
    let original = pending_transaction(manager.provider()).await;
    tokio::time::sleep(BUMP_INTERVAL + BUMP_INTERVAL / 2).await;
    let replacement = pending_transaction(manager.provider()).await;
    assert!(
        replacement.inner.max_priority_fee_per_gas() > original.inner.max_priority_fee_per_gas(),
        "the pending transaction was not replaced"
    );
    mine_block(manager.provider()).await;

    let receipt = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("send_async should complete within 10 s")
        .expect("the replacement should be mined");
    assert_eq!(receipt.transaction_hash, *replacement.inner.tx_hash());
    assert!(receipt.status());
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

// ── Drop cancellation safety ───────────────────────────────────────────

/// Signer that notifies once signing starts and then hangs forever so a test
/// can drop `send()` deterministically mid-signing.
struct HangingSigner {
    address: Address,
    entered: Arc<Notify>,
}

#[async_trait]
impl TxSigner<Signature> for HangingSigner {
    fn address(&self) -> Address {
        self.address
    }

    async fn sign_transaction(
        &self,
        _tx: &mut dyn SignableTransaction<Signature>,
    ) -> alloy_signer::Result<Signature> {
        self.entered.notify_one();
        std::future::pending().await
    }
}

/// Dropping `send()` mid-signing rolls back its [`NonceLease`] synchronously so
/// the next call reuses nonce 0.
#[tokio::test]
async fn send_drop_during_signing_rolls_back_nonce() {
    let (provider, _, anvil) = setup_anvil();
    let entered = Arc::new(Notify::new());
    let wallet = EthereumWallet::from(HangingSigner {
        address: anvil.addresses()[0],
        entered: Arc::clone(&entered),
    });
    let manager = SimpleTxManager::from_wallet(
        provider,
        wallet,
        fast_send_config(),
        anvil.chain_id(),
        Arc::new(NoopTxMetrics),
    )
    .await
    .expect("should create manager");

    tokio::select! {
        biased;
        res = manager.send(simple_tx_candidate()) => {
            panic!("hanging signer should not resolve, got {res:?}");
        }
        () = entered.notified() => {}
    }

    let next = manager.nonce_manager().next_nonce().await.expect("should get nonce");
    assert_eq!(next.nonce(), 0, "mid-signing drop must roll back nonce 0");
}

/// Calling `reset()` while `send()` is awaiting signing must not hand its live
/// nonce to a concurrent caller; dropping the in-flight send afterward recovers
/// nonce 0 cleanly.
#[tokio::test]
async fn reset_during_signing_does_not_duplicate_live_nonce() {
    let (provider, _, anvil) = setup_anvil();
    let entered = Arc::new(Notify::new());
    let wallet = EthereumWallet::from(HangingSigner {
        address: anvil.addresses()[0],
        entered: Arc::clone(&entered),
    });
    let manager = SimpleTxManager::from_wallet(
        provider,
        wallet,
        fast_send_config(),
        anvil.chain_id(),
        Arc::new(NoopTxMetrics),
    )
    .await
    .expect("should create manager");

    let mut in_flight = Box::pin(manager.send(simple_tx_candidate()));
    tokio::select! {
        biased;
        res = &mut in_flight => {
            panic!("hanging signer should not resolve, got {res:?}");
        }
        () = entered.notified() => {}
    }

    manager.nonce_manager().reset();

    let concurrent = manager.nonce_manager().next_nonce().await.expect("should get nonce");
    assert_eq!(concurrent.nonce(), 1, "reset must not duplicate live signing nonce 0");
    concurrent.commit();

    drop(in_flight);
    let recovered = manager.nonce_manager().next_nonce().await.expect("should recover nonce 0");
    assert_eq!(recovered.nonce(), 0, "dropping in-flight send must recover nonce 0");
    recovered.commit();
}

/// Dropping `send()` during a `NonceTooHigh` retry sleep returns its nonce
/// without rewinding a concurrent `send()` that holds a higher nonce.
#[tokio::test]
async fn send_drop_during_nonce_too_high_retry_returns_nonce_without_rewinding_concurrent_send() {
    let config = TxManagerConfig {
        publish_max_retries: 2,
        publish_retry_delay: Duration::from_secs(60),
        ..fast_send_config()
    };
    let (manager, _anvil, entered) =
        setup_with_first_publish_action(config, FirstPublishAction::NonceTooHigh).await;

    let mut send_a = Box::pin(manager.send(simple_tx_candidate()));
    tokio::select! {
        biased;
        res = &mut send_a => panic!("send A should sleep on NonceTooHigh retry, got {res:?}"),
        // `InterceptFirstPublish::NonceTooHigh` notifies and resolves in one poll,
        // so `send_a` has already restored its lease and entered the retry sleep
        // before `entered.notified()` is polled.
        () = entered.notified() => {}
    }

    // Concurrent send B acquires nonce 1 while send A holds nonce 0.
    let lease_b = manager.nonce_manager().next_nonce().await.expect("should get nonce 1");
    assert_eq!(lease_b.nonce(), 1);

    // Dropping send A returns nonce 0 without rewinding past lease_b (1).
    drop(send_a);

    let receipt_c =
        tokio::time::timeout(Duration::from_secs(10), manager.send(simple_tx_candidate()))
            .await
            .expect("send C should finish")
            .expect("send C should confirm");
    assert_eq!(tx_nonce(manager.provider(), receipt_c.transaction_hash).await, 0);
    assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), 2);
    lease_b.commit();
}

/// Dropping `send()` while `eth_sendRawTransaction` is in flight commits the
/// nonce whether or not the bytes reached the node; an explicit `reset()`
/// recovers a gap when the request never reached the node.
#[rstest]
#[case::reached_node(FirstPublishAction::HangAfterNode, 1)]
#[case::before_node(FirstPublishAction::HangBeforeNode, 0)]
#[tokio::test]
async fn send_drop_during_in_flight_publish_keeps_nonce(
    #[case] action: FirstPublishAction,
    #[case] expected_after_reset: u64,
) {
    let (manager, _anvil, entered) =
        setup_with_first_publish_action(fast_send_config(), action).await;

    tokio::select! {
        biased;
        res = manager.send(simple_tx_candidate()) => {
            panic!("hanging publish should not resolve, got {res:?}");
        }
        () = entered.notified() => {}
    }

    // Immediately after drop, nonce 0 stays committed so no collision occurs.
    assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), 1);

    if matches!(action, FirstPublishAction::HangAfterNode) {
        // Anvil returns from `eth_sendRawTransaction` once the tx enters the
        // mempool; force a block so the `latest` count reflects the mined tx.
        mine_block(manager.provider()).await;
    }

    // Resetting re-syncs from chain (1 if Anvil mined it, 0 if bytes never arrived).
    manager.nonce_manager().reset();
    assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), expected_after_reset);
}

/// Dropping `send()` after publish while the transaction is still pending in
/// the mempool keeps the nonce committed.
#[tokio::test]
async fn send_drop_after_publish_while_pending_preserves_nonce() {
    let (manager, _anvil) = setup_without_automine(fast_send_config()).await;
    let sender = manager.sender_address();

    tokio::select! {
        biased;
        res = manager.send(simple_tx_candidate()) => {
            panic!("send should wait for mining before being dropped, got {res:?}");
        }
        () = wait_for_publication(manager.provider(), sender) => {}
    }

    assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), 1);
}

/// A pre-nonce `estimate_gas` revert must not reset the nonce cache past a
/// concurrent live send.
#[tokio::test]
async fn pre_nonce_estimate_gas_revert_does_not_rewind_concurrent_send() {
    let (manager, _anvil) = setup_with_config(fast_send_config()).await;

    // Deploy a tiny contract that always reverts (`PUSH1 0 PUSH1 0 REVERT`).
    let init_code = Bytes::from_static(&[
        0x60, 0x05, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x05, 0x60, 0x00, 0xf3, 0x60, 0x00, 0x60,
        0x00, 0xfd,
    ]);
    let deploy_receipt = manager
        .send(TxCandidate { tx_data: init_code, ..Default::default() })
        .await
        .expect("deploying reverting contract should succeed");
    let reverting_contract = deploy_receipt.contract_address.expect("contract address");

    // Hold nonce 1 as an in-flight concurrent send.
    let lease_1 = manager.nonce_manager().next_nonce().await.expect("should get nonce 1");
    assert_eq!(lease_1.nonce(), 1);

    // A send that reverts during estimate_gas must not reset the cache back to 1.
    let err = manager
        .send(TxCandidate { to: Some(reverting_contract), ..Default::default() })
        .await
        .expect_err("calling reverting contract should fail estimate_gas");
    assert!(matches!(err, TxManagerError::ExecutionReverted { .. }), "got {err:?}");

    assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), 2);
    lease_1.commit();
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
        setup_with_first_publish_action(config, FirstPublishAction::HangBeforeNode).await;

    let handle = manager.send_async(simple_tx_candidate()).await;
    let err = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("send_async should time out")
        .expect_err("send_async should return SendTimeout");
    assert_eq!(err, TxManagerError::SendTimeout);

    let lease = manager.nonce_manager().next_nonce().await.expect("should reserve nonce");
    assert_eq!(
        lease.nonce(),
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
        setup_with_first_publish_action(fast_send_config(), FirstPublishAction::AlreadyKnown).await;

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

    let lease = manager.nonce_manager().next_nonce().await.expect("should reserve nonce");
    assert_eq!(lease.nonce(), 1, "nonce confirmed AlreadyKnown in mempool must not be recycled");
}
