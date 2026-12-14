//! Challenge submission logic for disputing invalid dispute games.
//!
//! Three dispute paths are supported:
//!
//! 1. **Wrong TEE proof** — `nullify()` with a TEE proof, or `challenge()`
//!    with a ZK proof.
//! 2. **Correct TEE proof challenged with a wrong ZK proof** — `nullify()`
//!    with a ZK proof to refute the fraudulent challenge.
//! 3. **Wrong ZK proposal** — `nullify()` with a ZK proof.

#[cfg(any(test, feature = "test-utils"))]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{sync::Arc, time::Instant};

use alloy_primitives::{Address, B256, Bytes};
use base_proof_contracts::{encode_challenge_calldata, encode_nullify_calldata};
use base_tx_manager::{TxCandidate, TxManager};
#[cfg(any(test, feature = "test-utils"))]
use tokio::sync::Notify;
use tokio::sync::{Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::{ChallengeSubmitError, ChallengerMetrics, DisputeIntent};

/// Submits dispute, bond, and anchor transactions to L1.
///
/// Clones share an async send mutex so [`TxManager::send`] remains single-flight
/// across concurrent `Driver` and `BondManager` loops sharing one EOA. Keeping
/// sends single-flight runs gas estimation before nonce allocation and avoids
/// both concurrent `SendTimeout` nonce-reset collisions and pre-publish nonce-gap
/// deadlocks.
#[derive(Debug, Clone)]
pub struct ChallengeSubmitter<T> {
    tx_manager: T,
    send_lock: Arc<Mutex<()>>,
    #[cfg(any(test, feature = "test-utils"))]
    send_lock_waiters: Arc<AtomicUsize>,
    #[cfg(any(test, feature = "test-utils"))]
    send_lock_waiter_entered: Arc<Notify>,
}

impl<T: TxManager> ChallengeSubmitter<T> {
    /// Creates a new [`ChallengeSubmitter`] backed by the given transaction manager.
    pub fn new(tx_manager: T) -> Self {
        Self {
            tx_manager,
            send_lock: Arc::new(Mutex::new(())),
            #[cfg(any(test, feature = "test-utils"))]
            send_lock_waiters: Arc::new(AtomicUsize::new(0)),
            #[cfg(any(test, feature = "test-utils"))]
            send_lock_waiter_entered: Arc::new(Notify::new()),
        }
    }

    /// Returns the address that will submit transactions on-chain.
    pub fn sender_address(&self) -> Address {
        self.tx_manager.sender_address()
    }

    /// Waits until at least one caller is actively blocked waiting to acquire
    /// the submitter's shared send lock.
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn wait_for_send_lock_waiter(&self) {
        loop {
            let notified = self.send_lock_waiter_entered.notified();
            if self.send_lock_waiters.load(Ordering::SeqCst) > 0 {
                return;
            }
            notified.await;
        }
    }

    /// Submits a dispute transaction (`nullify()` or `challenge()`) to the
    /// given dispute game contract, based on the [`DisputeIntent`].
    ///
    /// - [`DisputeIntent::Nullify`] — used across all three dispute paths:
    ///   TEE nullification of a wrong TEE proof (Path 1), ZK nullification
    ///   of a fraudulent challenge (Path 2), and ZK nullification of a wrong
    ///   ZK proposal (Path 3).
    /// - [`DisputeIntent::Challenge`] — challenges a TEE proof with a
    ///   competing ZK proof (Path 1). The game resolves as `CHALLENGER_WINS`
    ///   if the challenge is not nullified.
    ///
    /// Returns the transaction hash on success, or an error if the transaction
    /// manager fails or the transaction reverts on-chain.
    #[tracing::instrument(
        name = "challenger.submit_dispute",
        skip_all,
        fields(game = %game_address, intent = ?intent)
    )]
    pub async fn submit_dispute(
        &self,
        game_address: Address,
        proof_bytes: Bytes,
        intermediate_root_index: u64,
        intermediate_root_to_prove: B256,
        intent: DisputeIntent,
    ) -> Result<B256, ChallengeSubmitError> {
        let calldata = match intent {
            DisputeIntent::Nullify => encode_nullify_calldata(
                proof_bytes,
                intermediate_root_index,
                intermediate_root_to_prove,
            ),
            DisputeIntent::Challenge => encode_challenge_calldata(
                proof_bytes,
                intermediate_root_index,
                intermediate_root_to_prove,
            ),
        };

        info!(
            game = %game_address,
            action = intent.label(),
            intermediate_root_index,
            intermediate_root_to_prove = %intermediate_root_to_prove,
            calldata_len = calldata.len(),
            "submitting dispute transaction"
        );

        let candidate =
            TxCandidate { tx_data: calldata, to: Some(game_address), ..Default::default() };

        debug!(
            tx = ?candidate,
            "sending tx candidate",
        );

        let _send_guard = self.acquire_send_lock(None).await.expect("uncancellable send lock");
        match intent {
            DisputeIntent::Nullify => ChallengerMetrics::nullify_tx_submitted_total().increment(1),
            DisputeIntent::Challenge => {
                ChallengerMetrics::challenge_tx_submitted_total().increment(1)
            }
        }
        let start = Instant::now();
        let result = self.tx_manager.send(candidate).await;
        let latency = start.elapsed();

        let (status_label, succeeded) = match &result {
            Ok(receipt) if receipt.inner.status() => (ChallengerMetrics::STATUS_SUCCESS, true),
            Ok(_) => (ChallengerMetrics::STATUS_REVERTED, false),
            Err(_) => (ChallengerMetrics::STATUS_ERROR, false),
        };
        match intent {
            DisputeIntent::Nullify => {
                ChallengerMetrics::nullify_tx_outcome_total(status_label).increment(1);
                ChallengerMetrics::nullify_tx_latency_seconds().record(latency.as_secs_f64());
            }
            DisputeIntent::Challenge => {
                ChallengerMetrics::challenge_tx_outcome_total(status_label).increment(1);
                ChallengerMetrics::challenge_tx_latency_seconds().record(latency.as_secs_f64());
            }
        }

        let receipt = result?;
        let tx_hash = receipt.transaction_hash;

        if !succeeded {
            return Err(ChallengeSubmitError::TxReverted { tx_hash });
        }

        info!(tx_hash = %tx_hash, game = %game_address, action = intent.label(), "dispute transaction confirmed");

        Ok(tx_hash)
    }
    /// Sends a bond or anchor maintenance transaction.
    pub async fn send_bond_tx(
        &self,
        game_address: Address,
        to: Address,
        calldata: Bytes,
    ) -> Result<B256, ChallengeSubmitError> {
        let send_guard = self.acquire_send_lock(None).await.expect("uncancellable send lock");
        self.send_bond_tx_with_guard(game_address, to, calldata, send_guard).await
    }

    /// Sends a bond or anchor maintenance transaction, returning `Ok(None)` if
    /// `cancel` fires before the submitter send lock is acquired.
    ///
    /// `before_send` runs only after the send lock is acquired and cancellation
    /// has not fired, right before calling [`TxManager::send`], so callers can
    /// emit submission logs and counters accurately.
    ///
    /// Once the send lock is acquired, [`TxManager::send`] runs to completion (or
    /// until the shared [`TxManager`] is closed on shutdown) rather than being
    /// dropped mid-flight, preventing orphaned or unbumped nonces from stranding
    /// subsequent sends on the shared sender account.
    pub async fn send_bond_tx_unless_cancelled(
        &self,
        game_address: Address,
        to: Address,
        calldata: Bytes,
        cancel: &CancellationToken,
        before_send: impl FnOnce(),
    ) -> Result<Option<B256>, ChallengeSubmitError> {
        let Some(send_guard) = self.acquire_send_lock(Some(cancel)).await else {
            return Ok(None);
        };
        before_send();
        self.send_bond_tx_with_guard(game_address, to, calldata, send_guard).await.map(Some)
    }

    async fn acquire_send_lock(
        &self,
        cancel: Option<&CancellationToken>,
    ) -> Option<MutexGuard<'_, ()>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        if let Ok(guard) = self.send_lock.try_lock() {
            return Some(guard);
        }

        #[cfg(any(test, feature = "test-utils"))]
        struct WaiterGuard<'a>(&'a AtomicUsize);
        #[cfg(any(test, feature = "test-utils"))]
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        #[cfg(any(test, feature = "test-utils"))]
        let _waiter_guard = {
            self.send_lock_waiters.fetch_add(1, Ordering::SeqCst);
            self.send_lock_waiter_entered.notify_waiters();
            WaiterGuard(&self.send_lock_waiters)
        };

        match cancel {
            Some(cancel) => {
                let guard = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return None,
                    guard = self.send_lock.lock() => guard,
                };
                (!cancel.is_cancelled()).then_some(guard)
            }
            None => Some(self.send_lock.lock().await),
        }
    }

    async fn send_bond_tx_with_guard(
        &self,
        game_address: Address,
        to: Address,
        calldata: Bytes,
        _send_guard: MutexGuard<'_, ()>,
    ) -> Result<B256, ChallengeSubmitError> {
        let candidate = TxCandidate { tx_data: calldata, to: Some(to), ..Default::default() };

        info!(
            game = %game_address,
            to = %to,
            calldata_len = candidate.tx_data.len(),
            "sending bond transaction"
        );

        let start = Instant::now();
        let receipt = self.tx_manager.send(candidate).await?;
        let latency = start.elapsed();
        ChallengerMetrics::bond_tx_latency_seconds().record(latency.as_secs_f64());
        let tx_hash = receipt.transaction_hash;

        if !receipt.inner.status() {
            return Err(ChallengeSubmitError::TxReverted { tx_hash });
        }

        Ok(tx_hash)
    }
}

impl DisputeIntent {
    /// Returns a human-readable label for logging and metrics.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Nullify => "nullify",
            Self::Challenge => "challenge",
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::Address;
    use base_proof_contracts::l1_origin_too_old_selector;
    use base_proof_submission::KnownRevert;
    use base_tx_manager::TxManagerError;

    use super::*;
    use crate::test_utils::{MockTxManager, receipt_with_status};

    #[tokio::test]
    async fn submit_dispute_success_returns_tx_hash() {
        for intent in [DisputeIntent::Nullify, DisputeIntent::Challenge] {
            let tx_hash = B256::repeat_byte(0xAA);
            let mock = MockTxManager::new(Ok(receipt_with_status(true, tx_hash)));
            let submitter = ChallengeSubmitter::new(mock);

            let result = submitter
                .submit_dispute(
                    Address::repeat_byte(0x01),
                    Bytes::from(vec![0x00, 0x01]),
                    42,
                    B256::repeat_byte(0xFF),
                    intent,
                )
                .await;

            assert_eq!(result.unwrap(), tx_hash);
        }
    }

    #[tokio::test]
    async fn submit_dispute_reverted_returns_error() {
        let tx_hash = B256::repeat_byte(0xBB);
        let mock = MockTxManager::new(Ok(receipt_with_status(false, tx_hash)));
        let submitter = ChallengeSubmitter::new(mock);

        let result = submitter
            .submit_dispute(
                Address::repeat_byte(0x01),
                Bytes::from(vec![0x00]),
                1,
                B256::ZERO,
                DisputeIntent::Nullify,
            )
            .await;

        let err = result.unwrap_err();
        assert!(
            matches!(err, ChallengeSubmitError::TxReverted { tx_hash: h } if h == tx_hash),
            "expected TxReverted, got {err:?}",
        );
    }

    #[tokio::test]
    async fn submit_dispute_tx_manager_error_propagates() {
        let mock = MockTxManager::new(Err(TxManagerError::NonceTooLow));
        let submitter = ChallengeSubmitter::new(mock);

        let result = submitter
            .submit_dispute(
                Address::repeat_byte(0x01),
                Bytes::from(vec![0x01]),
                0,
                B256::ZERO,
                DisputeIntent::Challenge,
            )
            .await;

        let err = result.unwrap_err();
        assert!(
            matches!(err, ChallengeSubmitError::TxManager(TxManagerError::NonceTooLow)),
            "expected TxManager(NonceTooLow), got {err:?}",
        );
    }

    #[tokio::test]
    async fn submit_dispute_classifies_known_revert_error() {
        let mock = MockTxManager::new(Err(TxManagerError::ExecutionReverted {
            reason: None,
            data: Some(Bytes::from(l1_origin_too_old_selector().to_vec())),
        }));
        let submitter = ChallengeSubmitter::new(mock);

        let result = submitter
            .submit_dispute(
                Address::repeat_byte(0x01),
                Bytes::from(vec![0x01]),
                0,
                B256::ZERO,
                DisputeIntent::Challenge,
            )
            .await;

        let err = result.unwrap_err();
        assert!(
            matches!(err, ChallengeSubmitError::KnownRevert(KnownRevert::L1OriginTooOld)),
            "expected L1OriginTooOld, got {err:?}",
        );
    }

    #[tokio::test]
    async fn send_bond_tx_unless_cancelled_returns_none_when_already_cancelled() {
        let mock = MockTxManager::new(Ok(receipt_with_status(true, B256::repeat_byte(0xAA))));
        let submitter = ChallengeSubmitter::new(mock.clone());
        let cancel = CancellationToken::new();
        cancel.cancel();

        let mut called = false;
        let result = submitter
            .send_bond_tx_unless_cancelled(
                Address::repeat_byte(0x01),
                Address::repeat_byte(0x01),
                Bytes::from_static(&[0x01]),
                &cancel,
                || called = true,
            )
            .await
            .unwrap();

        assert_eq!(result, None);
        assert!(!called);
        assert!(mock.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn send_bond_tx_unless_cancelled_returns_none_when_cancelled_waiting_on_lock() {
        let mock = MockTxManager::new(Ok(receipt_with_status(true, B256::repeat_byte(0xAA))));
        let submitter = ChallengeSubmitter::new(mock.clone());
        let cancel = CancellationToken::new();

        let held_guard = submitter.send_lock.lock().await;
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called_task = Arc::clone(&called);
        let submitter_task = submitter.clone();
        let cancel_task = cancel.clone();
        let handle = tokio::spawn(async move {
            submitter_task
                .send_bond_tx_unless_cancelled(
                    Address::repeat_byte(0x01),
                    Address::repeat_byte(0x01),
                    Bytes::from_static(&[0x01]),
                    &cancel_task,
                    || called_task.store(true, Ordering::SeqCst),
                )
                .await
        });

        submitter.wait_for_send_lock_waiter().await;
        cancel.cancel();

        let result = handle.await.unwrap().unwrap();
        drop(held_guard);

        assert_eq!(result, None);
        assert!(!called.load(Ordering::SeqCst));
        assert!(mock.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn send_bond_tx_unless_cancelled_runs_before_send_and_returns_hash() {
        let tx_hash = B256::repeat_byte(0xCC);
        let mock = MockTxManager::new(Ok(receipt_with_status(true, tx_hash)));
        let submitter = ChallengeSubmitter::new(mock.clone());
        let cancel = CancellationToken::new();

        let mut called = false;
        let result = submitter
            .send_bond_tx_unless_cancelled(
                Address::repeat_byte(0x01),
                Address::repeat_byte(0x01),
                Bytes::from_static(&[0x01]),
                &cancel,
                || called = true,
            )
            .await
            .unwrap();

        assert_eq!(result, Some(tx_hash));
        assert!(called);
        assert_eq!(mock.recorded_calls().len(), 1);
    }
}
