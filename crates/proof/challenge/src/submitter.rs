//! Challenge submission logic for disputing invalid dispute games.
//!
//! Three dispute paths are supported:
//!
//! 1. **Wrong TEE proof** — `nullify()` with a TEE proof, or `challenge()`
//!    with a ZK proof.
//! 2. **Correct TEE proof challenged with a wrong ZK proof** — `nullify()`
//!    with a ZK proof to refute the fraudulent challenge.
//! 3. **Wrong ZK proposal** — `nullify()` with a ZK proof.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use alloy_primitives::{Address, B256, Bytes};
use base_proof_contracts::{encode_challenge_calldata, encode_nullify_calldata};
use base_tx_manager::{TxCandidate, TxManager};
use tokio::{
    sync::{Mutex, MutexGuard, Notify},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::{ChallengeSubmitError, ChallengerMetrics, DisputeIntent};

/// Kind of bond or anchor maintenance transaction submitted through [`ChallengeSubmitter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BondTxKind {
    /// Dispute game `resolve()` transaction.
    Resolve,
    /// Dispute game `claimCredit()` transaction, tagged with its phase (`"unlock"` or `"withdraw"`).
    ClaimCredit(&'static str),
    /// Anchor state registry `setAnchorState()` transaction.
    AnchorUpdate,
}

/// Submits dispute, bond, and anchor transactions to L1.
///
/// Clones share an async send mutex so [`TxManager::send`] remains single-flight
/// across concurrent `Driver` and `BondManager` loops sharing one EOA. Keeping
/// sends single-flight runs gas estimation before nonce allocation and avoids
/// both concurrent `SendTimeout` nonce-reset collisions and pre-publish nonce-gap
/// deadlocks. Pending dispute transactions take priority over queued bond or
/// anchor sends when contending for the shared lock.
#[derive(Debug, Clone)]
pub struct ChallengeSubmitter<T> {
    tx_manager: T,
    send_lock: Arc<Mutex<()>>,
    pending_disputes: Arc<AtomicUsize>,
    disputes_drained: Arc<Notify>,
}

impl<T: TxManager> ChallengeSubmitter<T> {
    /// Creates a new [`ChallengeSubmitter`] backed by the given transaction manager.
    pub fn new(tx_manager: T) -> Self {
        Self {
            tx_manager,
            send_lock: Arc::new(Mutex::new(())),
            pending_disputes: Arc::new(AtomicUsize::new(0)),
            disputes_drained: Arc::new(Notify::new()),
        }
    }

    /// Returns the address that will submit transactions on-chain.
    pub fn sender_address(&self) -> Address {
        self.tx_manager.sender_address()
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

        let start = Instant::now();
        struct PendingDisputeGuard<'a>(&'a AtomicUsize, &'a Notify);
        impl Drop for PendingDisputeGuard<'_> {
            fn drop(&mut self) {
                if self.0.fetch_sub(1, Ordering::SeqCst) == 1 {
                    self.1.notify_waiters();
                }
            }
        }
        self.pending_disputes.fetch_add(1, Ordering::SeqCst);
        let _pending_dispute = PendingDisputeGuard(&self.pending_disputes, &self.disputes_drained);
        let _send_guard = self.send_lock.lock().await;
        match intent {
            DisputeIntent::Nullify => ChallengerMetrics::nullify_tx_submitted_total().increment(1),
            DisputeIntent::Challenge => {
                ChallengerMetrics::challenge_tx_submitted_total().increment(1)
            }
        }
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
    /// Sends a bond or anchor maintenance transaction, returning `Ok(None)` if
    /// `cancel` fires before the submitter send lock is acquired.
    ///
    /// Queued bond and anchor sends yield to any pending dispute transactions
    /// before acquiring the shared send lock. Once the lock is acquired,
    /// [`TxManager::send`] runs to completion (or until the shared [`TxManager`]
    /// is closed on shutdown) rather than being dropped mid-flight, preventing
    /// orphaned or unbumped nonces from stranding subsequent sends on the shared
    /// sender account.
    pub async fn send_bond_tx(
        &self,
        game_address: Address,
        to: Address,
        calldata: Bytes,
        kind: BondTxKind,
        cancel: &CancellationToken,
    ) -> Result<Option<B256>, ChallengeSubmitError> {
        let Some(_send_guard) = self.acquire_bond_send_lock(cancel).await else {
            return Ok(None);
        };

        let candidate = TxCandidate { tx_data: calldata, to: Some(to), ..Default::default() };

        match kind {
            BondTxKind::Resolve => {
                info!(
                    game = %game_address,
                    to = %to,
                    calldata_len = candidate.tx_data.len(),
                    "submitting resolve transaction"
                );
            }
            BondTxKind::ClaimCredit(step) => {
                ChallengerMetrics::claim_credit_tx_submitted_total().increment(1);
                info!(
                    game = %game_address,
                    to = %to,
                    step,
                    calldata_len = candidate.tx_data.len(),
                    "submitting claimCredit transaction"
                );
            }
            BondTxKind::AnchorUpdate => {
                info!(
                    game = %game_address,
                    to = %to,
                    calldata_len = candidate.tx_data.len(),
                    "submitting anchor update transaction"
                );
            }
        }

        let start = Instant::now();
        let receipt = self.tx_manager.send(candidate).await?;
        let latency = start.elapsed();
        ChallengerMetrics::bond_tx_latency_seconds().record(latency.as_secs_f64());
        let tx_hash = receipt.transaction_hash;

        if !receipt.inner.status() {
            return Err(ChallengeSubmitError::TxReverted { tx_hash });
        }

        Ok(Some(tx_hash))
    }

    async fn acquire_bond_send_lock(
        &self,
        cancel: &CancellationToken,
    ) -> Option<MutexGuard<'_, ()>> {
        loop {
            if cancel.is_cancelled() {
                return None;
            }

            // Register for wakeups before reading pending_disputes so a dispute
            // draining concurrently cannot miss our waiter registration.
            let drained = self.disputes_drained.notified();
            tokio::pin!(drained);
            drained.as_mut().enable();
            if self.pending_disputes.load(Ordering::SeqCst) > 0 {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return None,
                    () = drained => continue,
                }
            }

            let guard = tokio::select! {
                biased;
                () = cancel.cancelled() => return None,
                guard = self.send_lock.lock() => guard,
            };
            if cancel.is_cancelled() {
                return None;
            }
            if self.pending_disputes.load(Ordering::SeqCst) > 0 {
                drop(guard);
                continue;
            }
            return Some(guard);
        }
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
    use std::{
        future::Future,
        task::{Context, Waker},
    };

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
    async fn send_bond_tx_returns_none_when_cancelled_before_or_during_lock_wait() {
        let tx_hash = B256::repeat_byte(0xAA);
        let mock = MockTxManager::new(Ok(receipt_with_status(true, tx_hash)));
        let submitter = ChallengeSubmitter::new(mock.clone());

        let already_cancelled = CancellationToken::new();
        already_cancelled.cancel();
        let immediate = submitter
            .send_bond_tx(
                Address::repeat_byte(0x01),
                Address::repeat_byte(0x01),
                Bytes::from_static(&[0x01]),
                BondTxKind::Resolve,
                &already_cancelled,
            )
            .await
            .unwrap();
        assert_eq!(immediate, None);

        let cancel = CancellationToken::new();
        let held_guard = submitter.send_lock.lock().await;
        let mut fut = std::pin::pin!(submitter.send_bond_tx(
            Address::repeat_byte(0x01),
            Address::repeat_byte(0x01),
            Bytes::from_static(&[0x01]),
            BondTxKind::Resolve,
            &cancel,
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        cancel.cancel();

        assert_eq!(fut.await.unwrap(), None);
        drop(held_guard);
        assert!(mock.recorded_calls().is_empty());

        let sent = submitter
            .send_bond_tx(
                Address::repeat_byte(0x01),
                Address::repeat_byte(0x01),
                Bytes::from_static(&[0x01]),
                BondTxKind::Resolve,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(sent, Some(tx_hash));
        assert_eq!(mock.recorded_calls().len(), 1);
    }

    #[tokio::test]
    async fn submit_dispute_takes_priority_over_queued_bond_sends() {
        let bond_game = Address::repeat_byte(0x01);
        let dispute_game = Address::repeat_byte(0x02);
        let mock = MockTxManager::with_responses(vec![
            Ok(receipt_with_status(true, B256::repeat_byte(0xAA))),
            Ok(receipt_with_status(true, B256::repeat_byte(0xBB))),
        ]);
        let submitter = ChallengeSubmitter::new(mock.clone());
        let cancel = CancellationToken::new();

        // Hold send_lock, enqueue a bond send first, then enqueue a dispute.
        let held_guard = submitter.send_lock.lock().await;
        let mut bond_fut = std::pin::pin!(submitter.send_bond_tx(
            bond_game,
            bond_game,
            Bytes::from_static(&[0x01]),
            BondTxKind::Resolve,
            &cancel,
        ));
        let mut dispute_fut = std::pin::pin!(submitter.submit_dispute(
            dispute_game,
            Bytes::from_static(&[0x02]),
            0,
            B256::ZERO,
            DisputeIntent::Challenge,
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(bond_fut.as_mut().poll(&mut cx).is_pending());
        assert!(dispute_fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(submitter.pending_disputes.load(Ordering::SeqCst), 1);

        drop(held_guard);
        let (bond_res, dispute_res) = tokio::join!(bond_fut, dispute_fut);
        dispute_res.unwrap();
        bond_res.unwrap();

        let targets: Vec<Option<Address>> =
            mock.recorded_calls().into_iter().map(|c| c.to).collect();
        assert_eq!(targets, vec![Some(dispute_game), Some(bond_game)]);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn dispute_latency_metric_includes_send_lock_wait() {
        use std::time::Duration;

        use metrics_util::{
            MetricKind,
            debugging::{DebugValue, DebuggingRecorder},
        };

        let mock = MockTxManager::new(Ok(receipt_with_status(true, B256::repeat_byte(0xAA))));
        let submitter = ChallengeSubmitter::new(mock);
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let hold_duration = Duration::from_secs(5);

        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    let held_guard = submitter.send_lock.lock().await;
                    let mut dispute_fut = std::pin::pin!(submitter.submit_dispute(
                        Address::repeat_byte(0x02),
                        Bytes::from_static(&[0x02]),
                        0,
                        B256::ZERO,
                        DisputeIntent::Challenge,
                    ));
                    let mut cx = Context::from_waker(Waker::noop());
                    assert!(dispute_fut.as_mut().poll(&mut cx).is_pending());

                    tokio::time::advance(hold_duration).await;
                    drop(held_guard);
                    dispute_fut.await.unwrap();
                });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        let recorded = snapshot.iter().find_map(|(key, _, _, value)| {
            (key.kind() == MetricKind::Histogram
                && key.key().name() == "base_challenger.challenge_tx_latency_seconds")
                .then_some(value)
        });
        let Some(DebugValue::Histogram(samples)) = recorded else {
            panic!("expected challenge_tx_latency_seconds histogram sample");
        };
        assert_eq!(samples.len(), 1);
        assert!(
            samples[0].into_inner() >= hold_duration.as_secs_f64(),
            "latency sample {:?} should include send_lock wait of {:?}",
            samples[0],
            hold_duration,
        );
    }
}
