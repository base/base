//! Challenge submission logic for disputing invalid dispute games.
//!
//! Three dispute paths are supported:
//!
//! 1. **Wrong TEE proof** — `nullify()` with a TEE proof, or `challenge()`
//!    with a ZK proof.
//! 2. **Correct TEE proof challenged with a wrong ZK proof** — `nullify()`
//!    with a ZK proof to refute the fraudulent challenge.
//! 3. **Wrong ZK proposal** — `nullify()` with a ZK proof.

use std::time::Instant;

use alloy_primitives::{Address, B256, Bytes};
use base_proof_contracts::{encode_challenge_calldata, encode_nullify_calldata};
use base_tx_manager::{TxCandidate, TxManager, TxManagerError};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::{ChallengeSubmitError, ChallengerMetrics, DisputeIntent, DisputeTarget};

/// Submits dispute transactions (nullify or challenge) to game contracts on L1.
#[derive(Debug)]
pub struct ChallengeSubmitter<T> {
    tx_manager: T,
}

impl<T: TxManager> ChallengeSubmitter<T> {
    /// Creates a new [`ChallengeSubmitter`] backed by the given transaction manager.
    pub const fn new(tx_manager: T) -> Self {
        Self { tx_manager }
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
    pub async fn submit_dispute(
        &self,
        game_address: Address,
        proof_bytes: Bytes,
        intermediate_root_index: u64,
        intermediate_root_to_prove: B256,
        intent: DisputeIntent,
    ) -> Result<B256, ChallengeSubmitError> {
        let target = DisputeTarget {
            invalid_index: intermediate_root_index,
            expected_root: intermediate_root_to_prove,
        };
        self.submit_dispute_inner(game_address, proof_bytes, target, intent, None).await
    }

    /// Submits a dispute transaction, short-circuiting with [`TxManagerError::ChannelClosed`]
    /// if `cancel` is already cancelled and suppressing error/latency metrics if the transaction
    /// manager closes due to `cancel` firing mid-send.
    pub(crate) async fn submit_dispute_with_cancel(
        &self,
        game_address: Address,
        proof_bytes: Bytes,
        target: DisputeTarget,
        intent: DisputeIntent,
        cancel: &CancellationToken,
    ) -> Result<B256, ChallengeSubmitError> {
        self.submit_dispute_inner(game_address, proof_bytes, target, intent, Some(cancel)).await
    }

    #[tracing::instrument(
        name = "challenger.submit_dispute",
        skip_all,
        fields(game = %game_address, intent = ?intent)
    )]
    async fn submit_dispute_inner(
        &self,
        game_address: Address,
        proof_bytes: Bytes,
        target: DisputeTarget,
        intent: DisputeIntent,
        cancel: Option<&CancellationToken>,
    ) -> Result<B256, ChallengeSubmitError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(ChallengeSubmitError::TxManager(TxManagerError::ChannelClosed));
        }
        let intermediate_root_index = target.invalid_index;
        let intermediate_root_to_prove = target.expected_root;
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

        match intent {
            DisputeIntent::Nullify => ChallengerMetrics::nullify_tx_submitted_total().increment(1),
            DisputeIntent::Challenge => {
                ChallengerMetrics::challenge_tx_submitted_total().increment(1)
            }
        }
        let start = Instant::now();
        let result = self.tx_manager.send(candidate).await;
        if matches!(result, Err(TxManagerError::ChannelClosed))
            && cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(ChallengeSubmitError::TxManager(TxManagerError::ChannelClosed));
        }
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
    use base_tx_manager::{TxManagerError, test_utils::MockTxManager};
    #[cfg(feature = "metrics")]
    use metrics_util::debugging::{DebuggingRecorder, Snapshotter};

    use super::*;
    #[cfg(feature = "metrics")]
    use crate::test_utils::CancellingTxManager;

    #[tokio::test]
    async fn submit_dispute_success_returns_tx_hash() {
        for intent in [DisputeIntent::Nullify, DisputeIntent::Challenge] {
            let tx_hash = B256::repeat_byte(0xAA);
            let mock = MockTxManager::new(Ok(MockTxManager::receipt_with_status(true, tx_hash)));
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
        let mock = MockTxManager::new(Ok(MockTxManager::receipt_with_status(false, tx_hash)));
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

    #[cfg(feature = "metrics")]
    #[test]
    fn submit_dispute_channel_closed_skips_error_metrics_only_when_cancelled() {
        let run_case = |pre_cancelled: bool, cancel_mid_send: bool| -> (Vec<String>, usize) {
            let recorder = DebuggingRecorder::new();
            let snapshotter: Snapshotter = recorder.snapshotter();
            let mut send_calls = 0usize;
            metrics::with_local_recorder(&recorder, || {
                let runtime =
                    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    for intent in [DisputeIntent::Nullify, DisputeIntent::Challenge] {
                        let cancel = CancellationToken::new();
                        if pre_cancelled {
                            cancel.cancel();
                        }
                        let err = if cancel_mid_send {
                            let tx = CancellingTxManager::new(cancel.clone());
                            let submitter = ChallengeSubmitter::new(tx.clone());
                            let err = submitter
                                .submit_dispute_with_cancel(
                                    Address::repeat_byte(0x01),
                                    Bytes::from(vec![0x01]),
                                    DisputeTarget { invalid_index: 0, expected_root: B256::ZERO },
                                    intent,
                                    &cancel,
                                )
                                .await
                                .unwrap_err();
                            send_calls += tx.call_count();
                            err
                        } else {
                            let mock = MockTxManager::new(Err(TxManagerError::ChannelClosed));
                            let submitter = ChallengeSubmitter::new(mock.clone());
                            let err = submitter
                                .submit_dispute_with_cancel(
                                    Address::repeat_byte(0x01),
                                    Bytes::from(vec![0x01]),
                                    DisputeTarget { invalid_index: 0, expected_root: B256::ZERO },
                                    intent,
                                    &cancel,
                                )
                                .await
                                .unwrap_err();
                            send_calls += mock.recorded_calls().len();
                            err
                        };
                        assert!(matches!(
                            err,
                            ChallengeSubmitError::TxManager(TxManagerError::ChannelClosed)
                        ));
                    }
                });
            });
            let names = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .map(|(key, _, _, _)| key.key().name().to_owned())
                .collect();
            (names, send_calls)
        };

        let (pre_cancelled_metrics, pre_cancelled_calls) = run_case(true, false);
        assert_eq!(pre_cancelled_calls, 0, "pre-cancelled submit must not invoke tx_manager.send");
        assert!(
            pre_cancelled_metrics.is_empty(),
            "pre-cancelled submit must not record any metrics: {pre_cancelled_metrics:?}"
        );

        let (cancelled_metrics, cancelled_calls) = run_case(false, true);
        assert_eq!(cancelled_calls, 2, "mid-send cancellation must have invoked tx_manager.send");
        assert!(
            !cancelled_metrics
                .iter()
                .any(|name| name.contains("outcome") || name.contains("latency")),
            "cancelled ChannelClosed must not record outcome or latency metrics: {cancelled_metrics:?}"
        );

        let (uncancelled_metrics, uncancelled_calls) = run_case(false, false);
        assert_eq!(uncancelled_calls, 2);
        assert!(
            uncancelled_metrics.iter().any(|name| name.contains("outcome")),
            "uncancelled ChannelClosed must record outcome metrics: {uncancelled_metrics:?}"
        );
        assert!(
            uncancelled_metrics.iter().any(|name| name.contains("latency")),
            "uncancelled ChannelClosed must record latency metrics: {uncancelled_metrics:?}"
        );
    }
}
