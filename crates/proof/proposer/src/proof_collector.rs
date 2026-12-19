//! Polls and submits prover-service proofs for proposer TEE checkpoints.

use std::sync::Arc;

use alloy_primitives::Address;
use base_proof_rpc::RollupProvider;
use base_proof_submission::ProofSubmissionError;
use base_prover_service_client::ProofRequesterProvider;
use base_prover_service_protocol::{
    DeleteProofRequest, DeleteProofsByTeeSignerRequest, GetProofRequest, ProofStatus,
    TeeProofResult,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    IntervalResolver, Metrics, ProofSubmitter, ProposalOutcome, ProposerError,
    ProposerProofAdapter, RecoveredState, SubmitAction, SubmitSuccess, TeeSessionKey,
};

/// Outcome of a single proof submission attempt inside [`ProofCollector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// Proof was submitted (or attached) and the collector cursor can advance
    /// immediately to the returned state.
    Advanced(RecoveredState, ProposalOutcome),
    /// Chain or prover state diverged; restart the pipeline session from a
    /// fresh recovery walk.
    Restart,
    /// Proof submission or cleanup failed with a retryable error; back off
    /// before retrying.
    Failed,
    /// No cursor advance occurred (e.g. cancelled before send or post-send lookup); wait for the next poll.
    Idle,
}

/// Result of one [`ProofCollector::tick`] execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorOutcome {
    /// No further proofs are ready yet; wait for the next poll snapshot.
    Idle,
    /// A retryable submission or cleanup error occurred; wait a full poll
    /// interval before retrying.
    Backoff,
    /// Onchain or prover state diverged; restart the pipeline session from a
    /// fresh recovery walk.
    Restart,
}

/// Result of one [`ProofCollector::tick`] execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectorTick {
    /// How the pipeline should proceed after this tick.
    pub outcome: CollectorOutcome,
    /// Outcome of the last proposal that advanced the cursor during this tick, if any.
    pub last_proposal: Option<ProposalOutcome>,
}

/// Polls the next expected proof and submits it when ready.
pub struct ProofCollector<R>
where
    R: RollupProvider,
{
    proof_requester: Arc<dyn ProofRequesterProvider>,
    rollup_client: Arc<R>,
    submitter: ProofSubmitter,
    intervals: Arc<IntervalResolver>,
    proposer_address: Address,
}

impl<R> std::fmt::Debug for ProofCollector<R>
where
    R: RollupProvider,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProofCollector")
            .field("proposer_address", &self.proposer_address)
            .finish_non_exhaustive()
    }
}

impl<R> ProofCollector<R>
where
    R: RollupProvider + 'static,
{
    /// Creates a proof collector.
    pub const fn new(
        proof_requester: Arc<dyn ProofRequesterProvider>,
        rollup_client: Arc<R>,
        submitter: ProofSubmitter,
        intervals: Arc<IntervalResolver>,
        proposer_address: Address,
    ) -> Self {
        Self { proof_requester, rollup_client, submitter, intervals, proposer_address }
    }

    /// Runs one collector tick.
    ///
    /// Returns a [`CollectorTick`] whose `outcome` is
    /// [`CollectorOutcome::Restart`] when the pipeline should drop stale
    /// recovery caches and reload state from chain,
    /// [`CollectorOutcome::Backoff`] when a retryable submission or cleanup
    /// error requires waiting a full poll interval, or
    /// [`CollectorOutcome::Idle`] when no further proof is ready yet, and
    /// whose `last_proposal` records the [`ProposalOutcome`] of the last
    /// proposal that advanced `current` during this tick.
    ///
    /// `dispatched_through` is the highest target block accepted by the
    /// dispatcher in the current pipeline session.
    pub async fn tick(
        &self,
        current: &mut RecoveredState,
        finalized_head: u64,
        dispatched_through: u64,
        cancel: &CancellationToken,
    ) -> CollectorTick {
        if cancel.is_cancelled() {
            return CollectorTick { outcome: CollectorOutcome::Idle, last_proposal: None };
        }

        let mut last_proposal = None;
        let outcome = loop {
            if cancel.is_cancelled() {
                break CollectorOutcome::Idle;
            }

            // Resolved per target: the interval changes at the Denim activation
            // block, so the cursor's own starting block picks the cadence.
            let starting_block = current.l2_block_number;
            let Some(next_target) = cancel
                .run_until_cancelled(self.intervals.next_target(starting_block, finalized_head))
                .await
            else {
                break CollectorOutcome::Idle;
            };
            let target = match next_target {
                Ok(Some(target)) => target,
                Ok(None) => {
                    debug!(
                        current_block = starting_block,
                        finalized_head,
                        "Finalized head below collection target, waiting for L2 head to advance"
                    );
                    break CollectorOutcome::Idle;
                }
                Err(error) => {
                    Metrics::errors_total(error.metric_label()).increment(1);
                    warn!(
                        starting_block,
                        error = %error,
                        "Failed to resolve proposal intervals, retrying next tick"
                    );
                    break CollectorOutcome::Idle;
                }
            };
            let target_block = target.block;

            let Some(Some(claimed_l2_output_root)) = cancel
                .run_until_cancelled(target.canonical_output_root(self.rollup_client.as_ref()))
                .await
            else {
                break CollectorOutcome::Idle;
            };

            let session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey {
                agreed_l2_output_root: current.output_root,
                claimed_l2_output_root,
                proposer: self.proposer_address,
                intermediate_block_interval: target.intervals.intermediate_block_interval,
            });
            let Some(polled) = cancel
                .run_until_cancelled(Self::poll_proof(
                    self.proof_requester.as_ref(),
                    target_block,
                    &session_id,
                    target_block <= dispatched_through,
                ))
                .await
            else {
                break CollectorOutcome::Idle;
            };
            let proof = match polled {
                Ok(Some(proof)) => proof,
                Ok(None) => break CollectorOutcome::Idle,
                Err(error) => {
                    warn!(
                        target_block,
                        session_id = %session_id,
                        error = %error,
                        "Deleting proof request after proof collection failure"
                    );
                    break match cancel
                        .run_until_cancelled(self.delete_proof_request(&session_id, target_block))
                        .await
                    {
                        Some(true) => CollectorOutcome::Restart,
                        Some(false) => CollectorOutcome::Backoff,
                        None => CollectorOutcome::Idle,
                    };
                }
            };

            match self
                .submit_proof(
                    starting_block,
                    target_block,
                    &session_id,
                    proof,
                    current.parent_address,
                    cancel,
                )
                .await
            {
                SubmitOutcome::Advanced(next, outcome) => {
                    *current = next;
                    last_proposal = Some(outcome);
                }
                SubmitOutcome::Restart => break CollectorOutcome::Restart,
                SubmitOutcome::Failed => break CollectorOutcome::Backoff,
                SubmitOutcome::Idle => break CollectorOutcome::Idle,
            }
        };

        CollectorTick { outcome, last_proposal }
    }

    async fn poll_proof(
        proof_requester: &dyn ProofRequesterProvider,
        target_block: u64,
        session_id: &str,
        request_dispatched: bool,
    ) -> Result<Option<TeeProofResult>, ProposerError> {
        let response = match proof_requester
            .get_proof(GetProofRequest { session_id: session_id.to_owned() })
            .await
        {
            Ok(response) => response,
            Err(e) if e.is_not_found() => {
                if !request_dispatched {
                    debug!(
                        target_block,
                        session_id = %session_id,
                        "Proof request not dispatched yet"
                    );
                    return Ok(None);
                }

                let error = ProposerError::Prover(format!("proof session {session_id} not found"));
                Metrics::proof_collection_total(Metrics::COLLECTION_OUTCOME_FAILED).increment(1);
                Metrics::errors_total(error.metric_label()).increment(1);
                warn!(
                    target_block,
                    session_id = %session_id,
                    error = %error,
                    "Proof request missing"
                );
                return Err(error);
            }
            Err(e) => {
                Metrics::errors_total("prover").increment(1);
                warn!(
                    target_block,
                    session_id = %session_id,
                    error = %e,
                    "Failed to poll prover service"
                );
                return Ok(None);
            }
        };

        Metrics::proof_status_received_total(match response.status {
            ProofStatus::Queued => Metrics::PROOF_STATUS_QUEUED,
            ProofStatus::Running => Metrics::PROOF_STATUS_RUNNING,
            ProofStatus::Succeeded => Metrics::PROOF_STATUS_SUCCEEDED,
            ProofStatus::Failed => Metrics::PROOF_STATUS_FAILED,
        })
        .increment(1);

        match response.status {
            ProofStatus::Queued | ProofStatus::Running => {
                debug!(
                    target_block,
                    session_id = %session_id,
                    status = ?response.status,
                    "Proof request still pending"
                );
                Ok(None)
            }
            ProofStatus::Failed => {
                let message = response.error_message.unwrap_or_else(|| {
                    format!("proof session {session_id} failed without an error message")
                });
                let error = ProposerError::Prover(message);
                Metrics::proof_collection_total(Metrics::COLLECTION_OUTCOME_FAILED).increment(1);
                Metrics::errors_total(error.metric_label()).increment(1);
                warn!(
                    target_block,
                    session_id = %session_id,
                    error = %error,
                    "Proof session failed"
                );
                Err(error)
            }
            ProofStatus::Succeeded => {
                let Some(result) = response.result else {
                    let error = ProposerError::Prover(format!(
                        "proof session {session_id} succeeded without a result"
                    ));
                    Metrics::proof_collection_total(Metrics::COLLECTION_OUTCOME_FAILED)
                        .increment(1);
                    Metrics::errors_total(error.metric_label()).increment(1);
                    warn!(
                        target_block,
                        session_id = %session_id,
                        error = %error,
                        "Proof session returned no result"
                    );
                    return Err(error);
                };

                match ProposerProofAdapter::tee_proof_result(result) {
                    Ok(proof) => {
                        info!(target_block, session_id = %session_id, "Proof request succeeded");
                        Metrics::proof_collection_total(Metrics::COLLECTION_OUTCOME_READY)
                            .increment(1);
                        Metrics::last_collected_block().set(target_block as f64);
                        Ok(Some(proof))
                    }
                    Err(error) => {
                        Metrics::proof_collection_total(Metrics::COLLECTION_OUTCOME_FAILED)
                            .increment(1);
                        Metrics::errors_total(error.metric_label()).increment(1);
                        warn!(
                            target_block,
                            session_id = %session_id,
                            error = %error,
                            "Proof result rejected"
                        );
                        Err(error)
                    }
                }
            }
        }
    }

    #[tracing::instrument(
        name = "proposer.submit_proof",
        skip_all,
        fields(
            starting_block_number = starting_block,
            target_block = target_block,
            parent_address = %parent_address,
            session_id = %session_id,
        )
    )]
    async fn submit_proof(
        &self,
        starting_block: u64,
        target_block: u64,
        session_id: &str,
        proof: TeeProofResult,
        parent_address: Address,
        cancel: &CancellationToken,
    ) -> SubmitOutcome {
        info!(target_block, parent_address = %parent_address, "Processing completed proof");

        // Bind up front (the field is `Copy`) so the later discard-path match does
        // not read `proof` after it has been borrowed for submission below.
        let tee_signer = proof.tee_signer;

        let mut submit_timer = base_metrics::timed!(Metrics::proposal_total_duration_seconds());
        let result = self
            .submitter
            .submit(
                &proof.aggregate_proposal,
                &proof.intermediate_roots,
                starting_block,
                target_block,
                parent_address,
                cancel,
            )
            .await;

        if result.is_err() {
            submit_timer.disarm();
        }

        match result {
            Ok(SubmitSuccess::Advanced(next, ProposalOutcome::DryRun)) => {
                submit_timer.disarm();
                info!(target_block, "Dry-run proof validated; skipping submission");
                SubmitOutcome::Advanced(next, ProposalOutcome::DryRun)
            }
            Ok(SubmitSuccess::Advanced(next, ProposalOutcome::Submitted)) => {
                drop(submit_timer);
                info!(target_block, "Submission successful");
                Metrics::last_proposed_block().set(target_block as f64);
                SubmitOutcome::Advanced(next, ProposalOutcome::Submitted)
            }
            Ok(SubmitSuccess::Submitted) => {
                drop(submit_timer);
                info!(target_block, "Submission successful");
                Metrics::last_proposed_block().set(target_block as f64);
                SubmitOutcome::Idle
            }
            Err(SubmitAction::RootMismatch) => {
                Metrics::root_mismatch_total().increment(1);
                warn!(target_block, "Output root mismatch at submit time");
                if cancel.is_cancelled() {
                    return SubmitOutcome::Idle;
                }
                if cancel
                    .run_until_cancelled(self.delete_proof_request(session_id, target_block))
                    .await
                    .is_none()
                {
                    return SubmitOutcome::Idle;
                }
                SubmitOutcome::Restart
            }
            Err(SubmitAction::Cancelled) => {
                info!(target_block, "Submit cancelled");
                SubmitOutcome::Idle
            }
            Err(SubmitAction::GameAlreadyExists) => {
                info!(target_block, "Game already exists onchain");
                Metrics::last_proposed_block().set(target_block as f64);
                SubmitOutcome::Restart
            }
            Err(SubmitAction::Failed(error)) => {
                // Persistent submit failures intentionally keep the proof request
                // so transient RPC/L1 issues can retry the same completed proof.
                // Operators should alert on base_proposer_errors_total if this
                // repeats.
                Metrics::errors_total(error.metric_label()).increment(1);
                warn!(target_block, error = %error, "Submission failed");
                SubmitOutcome::Failed
            }
            Err(SubmitAction::Discard(error)) => {
                Metrics::errors_total(error.metric_label()).increment(1);
                if cancel.is_cancelled() {
                    warn!(
                        target_block,
                        error = %error,
                        "Submission discarded during cancellation, skipping proof request deletion"
                    );
                    return SubmitOutcome::Idle;
                }
                warn!(
                    target_block,
                    error = %error,
                    "Submission discarded, deleting proof request for re-prove"
                );
                let deleted = cancel
                    .run_until_cancelled(async {
                        if matches!(
                            error,
                            ProposerError::Submission(ProofSubmissionError::InvalidSigner)
                        ) {
                            self.delete_proofs_by_tee_signer(tee_signer, target_block).await
                        } else {
                            self.delete_proof_request(session_id, target_block).await
                        }
                    })
                    .await;
                match deleted {
                    Some(true) => SubmitOutcome::Restart,
                    Some(false) => SubmitOutcome::Failed,
                    None => SubmitOutcome::Idle,
                }
            }
        }
    }

    async fn delete_proof_request(&self, session_id: &str, target_block: u64) -> bool {
        match self
            .proof_requester
            .delete_proof_request(DeleteProofRequest { session_id: session_id.to_owned() })
            .await
        {
            Ok(()) => {
                info!(
                    target_block,
                    session_id = %session_id,
                    "Deleted proof request for re-prove"
                );
                true
            }
            Err(error) => {
                warn!(
                    target_block,
                    session_id = %session_id,
                    error = %error,
                    "Failed to delete proof request"
                );
                false
            }
        }
    }

    async fn delete_proofs_by_tee_signer(&self, tee_signer: Address, target_block: u64) -> bool {
        match self
            .proof_requester
            .delete_proofs_by_tee_signer(DeleteProofsByTeeSignerRequest { tee_signer })
            .await
        {
            Ok(deleted_count) => {
                info!(
                    target_block,
                    tee_signer = %tee_signer,
                    deleted_count,
                    "Deleted invalid TEE signer proof requests"
                );
                // A zero-row delete means the just-submitted proof was not matched
                // (e.g. its recorded signer diverged from the reported one). Treat it
                // as "not deleted" so the caller idles and backs off instead of
                // immediately re-polling the same still-present proof in a tight loop.
                deleted_count > 0
            }
            Err(error) => {
                warn!(
                    target_block,
                    tee_signer = %tee_signer,
                    error = %error,
                    "Failed to delete proof requests by TEE signer"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::{NonZeroU64, NonZeroUsize},
        sync::{Arc, atomic::Ordering},
    };

    use alloy_primitives::{Address, B256};
    use base_proof_contracts::{
        AggregateVerifierClient, DisputeGameFactoryClient, game_lookup_key,
    };
    use base_proof_primitives::ProofRequest;
    use base_proof_submission::ProofSubmissionError;
    use base_prover_service_protocol::TeeKind;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        DriverConfig, DryRunProposer, OutputProposer,
        test_utils::{
            BlockingOutputProposer, MockAggregateVerifier, MockDisputeGameFactory,
            MockOutputProposer, MockProofRequester, MockRollupClient, test_fixed_interval_resolver,
            test_proof_request, test_proposal, test_sync_status,
        },
    };

    const BLOCK_INTERVAL: u64 = 100;
    fn recovered(block: u64) -> RecoveredState {
        RecoveredState {
            parent_address: Address::ZERO,
            output_root: B256::ZERO,
            l2_block_number: block,
        }
    }

    fn rollup_client(block: u64, root: Option<B256>) -> Arc<MockRollupClient> {
        Arc::new(MockRollupClient {
            sync_status: test_sync_status(block, B256::ZERO),
            output_roots: root.into_iter().map(|root| (block, root)).collect(),
            max_safe_block: None,
        })
    }

    fn make_collector(
        proof_requester: Arc<dyn ProofRequesterProvider>,
        rollup_client: Arc<MockRollupClient>,
        output_proposer: Arc<dyn OutputProposer>,
    ) -> ProofCollector<MockRollupClient> {
        make_collector_with_contracts(
            proof_requester,
            rollup_client,
            output_proposer,
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockAggregateVerifier::default().client()),
        )
    }

    fn make_collector_with_contracts(
        proof_requester: Arc<dyn ProofRequesterProvider>,
        rollup_client: Arc<MockRollupClient>,
        output_proposer: Arc<dyn OutputProposer>,
        factory_client: Arc<dyn DisputeGameFactoryClient>,
        verifier_client: Arc<dyn AggregateVerifierClient>,
    ) -> ProofCollector<MockRollupClient> {
        let intervals = test_fixed_interval_resolver(BLOCK_INTERVAL, BLOCK_INTERVAL);
        let submitter = ProofSubmitter::new(
            output_proposer,
            Arc::<MockRollupClient>::clone(&rollup_client),
            factory_client,
            verifier_client,
            Arc::clone(&intervals),
            &DriverConfig { recovery_scan_concurrency: NonZeroUsize::MIN, ..Default::default() },
        );

        ProofCollector::new(proof_requester, rollup_client, submitter, intervals, Address::ZERO)
    }

    #[tokio::test]
    async fn tick_waits_when_proof_session_was_not_dispatched() {
        let target_block = 200;
        let collector = make_collector(
            Arc::new(MockProofRequester::default()),
            rollup_client(target_block, Some(B256::repeat_byte(0xaa))),
            Arc::new(MockOutputProposer::default()),
        );

        let mut current = recovered(100);
        let dispatched_through = current.l2_block_number;
        let tick = collector
            .tick(&mut current, target_block, dispatched_through, &CancellationToken::new())
            .await;

        assert_eq!(tick.outcome, CollectorOutcome::Idle);
        assert_eq!(tick.last_proposal, None);
    }

    #[tokio::test]
    async fn tick_restarts_when_proof_session_is_missing() {
        let target_block = 200;
        let collector = make_collector(
            Arc::new(MockProofRequester::default()),
            rollup_client(target_block, Some(B256::repeat_byte(0xaa))),
            Arc::new(MockOutputProposer::default()),
        );

        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;

        assert_eq!(tick.outcome, CollectorOutcome::Restart);
    }

    #[tokio::test]
    async fn tick_submits_ready_proof_and_restarts_when_game_address_unknown() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("test setup should dispatch root session");
        let collector = make_collector(
            requester,
            rollup_client(target_block, Some(claimed_root)),
            Arc::new(MockOutputProposer::default()),
        );

        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;

        assert_eq!(tick.outcome, CollectorOutcome::Restart);
    }

    #[tokio::test]
    async fn tick_collects_ready_proofs_and_restarts_when_next_session_is_missing() {
        let requester = Arc::new(MockProofRequester::default());
        let first_target = 200;
        let second_target = 300;
        let first_root = B256::repeat_byte(first_target as u8);
        let second_root = B256::repeat_byte(second_target as u8);
        let first_game = Address::repeat_byte(0x20);
        let second_game = Address::repeat_byte(0x30);

        for (agreed_root, target_block, claimed_root) in
            [(B256::ZERO, first_target, first_root), (first_root, second_target, second_root)]
        {
            let proof_request = ProofRequest {
                agreed_l2_output_root: agreed_root,
                claimed_l2_output_root: claimed_root,
                claimed_l2_block_number: target_block,
                l1_head_number: 1000,
                ..test_proof_request()
            };
            requester
                .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(
                    proof_request,
                ))
                .await
                .expect("test setup should dispatch root session");
        }

        let mut factory = MockDisputeGameFactory::default();
        let first_key = game_lookup_key(
            first_target - BLOCK_INTERVAL,
            Address::ZERO,
            BLOCK_INTERVAL,
            BLOCK_INTERVAL,
            &[first_root],
        )
        .unwrap();
        let second_key = game_lookup_key(
            second_target - BLOCK_INTERVAL,
            first_game,
            BLOCK_INTERVAL,
            BLOCK_INTERVAL,
            &[second_root],
        )
        .unwrap();
        factory.uuid_games.insert((0, first_key.root_claim, first_key.extra_data), first_game);
        factory.uuid_games.insert((0, second_key.root_claim, second_key.extra_data), second_game);

        let rollup_client = Arc::new(MockRollupClient {
            sync_status: test_sync_status(second_target, B256::ZERO),
            output_roots: [(first_target, first_root), (second_target, second_root)]
                .into_iter()
                .collect(),
            max_safe_block: None,
        });
        let collector = make_collector_with_contracts(
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup_client,
            Arc::new(MockOutputProposer::default()),
            Arc::new(factory),
            Arc::new(MockAggregateVerifier::default().client()),
        );
        let mut current = recovered(100);

        let tick = collector.tick(&mut current, 400, 400, &CancellationToken::new()).await;

        assert_eq!(tick.outcome, CollectorOutcome::Restart);
        assert_eq!(tick.last_proposal, Some(ProposalOutcome::Submitted));
        assert_eq!(current.l2_block_number, second_target);
        assert_eq!(current.parent_address, second_game);
    }

    #[tokio::test]
    async fn tick_batch_deletes_proofs_from_invalid_signer() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        let session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey::from_proof_request(
            &proof_request,
        ));
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("test setup should dispatch root session");
        let later_root = B256::repeat_byte(0xcc);
        let later_request = ProofRequest {
            claimed_l2_output_root: later_root,
            claimed_l2_block_number: target_block + BLOCK_INTERVAL,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        let later_session_id = ProposerProofAdapter::tee_session_id(
            &TeeSessionKey::from_proof_request(&later_request),
        );
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(later_request))
            .await
            .expect("test setup should dispatch later root session");
        let collector = make_collector(
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup_client(target_block, Some(claimed_root)),
            Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
                ProofSubmissionError::InvalidSigner,
            ))),
        );

        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;

        assert_eq!(tick.outcome, CollectorOutcome::Restart);
        assert!(!requester.requests.lock().unwrap().contains_key(&session_id));
        assert!(!requester.requests.lock().unwrap().contains_key(&later_session_id));
        assert_eq!(
            *requester.deleted_tee_signers.lock().unwrap(),
            vec![Address::repeat_byte(0x11)]
        );
    }

    #[tokio::test]
    async fn tick_deletes_single_session_on_invalid_proof() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        let session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey::from_proof_request(
            &proof_request,
        ));
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("test setup should dispatch root session");
        let later_root = B256::repeat_byte(0xcc);
        let later_request = ProofRequest {
            claimed_l2_output_root: later_root,
            claimed_l2_block_number: target_block + BLOCK_INTERVAL,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        let later_session_id = ProposerProofAdapter::tee_session_id(
            &TeeSessionKey::from_proof_request(&later_request),
        );
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(later_request))
            .await
            .expect("test setup should dispatch later root session");
        let collector = make_collector(
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup_client(target_block, Some(claimed_root)),
            Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
                ProofSubmissionError::InvalidProof,
            ))),
        );

        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;

        assert_eq!(tick.outcome, CollectorOutcome::Restart);
        assert_eq!(tick.last_proposal, None);
        assert!(!requester.requests.lock().unwrap().contains_key(&session_id));
        assert!(requester.requests.lock().unwrap().contains_key(&later_session_id));
        assert!(requester.deleted_tee_signers.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tick_waits_when_delete_after_discard_fails() {
        let requester = Arc::new(MockProofRequester { reject_delete: true, ..Default::default() });
        let target_block = 200;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        let session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey::from_proof_request(
            &proof_request,
        ));
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("test setup should dispatch root session");
        let collector = make_collector(
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup_client(target_block, Some(claimed_root)),
            Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
                ProofSubmissionError::InvalidSigner,
            ))),
        );

        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;

        assert_eq!(tick.outcome, CollectorOutcome::Backoff);
        assert!(requester.requests.lock().unwrap().contains_key(&session_id));
    }

    #[tokio::test]
    async fn root_mismatch_restarts_even_when_delete_fails() {
        let requester = Arc::new(MockProofRequester { reject_delete: true, ..Default::default() });
        let target_block = 200;
        let stale_root = B256::repeat_byte(0xaa);
        let fresh_root = B256::repeat_byte(0xbb);
        let proof_request = ProofRequest {
            claimed_l2_output_root: stale_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        let session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey::from_proof_request(
            &proof_request,
        ));
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("test setup should dispatch stale root session");
        let collector = make_collector(
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup_client(target_block, Some(fresh_root)),
            Arc::new(MockOutputProposer::default()),
        );

        let mut aggregate_proposal = test_proposal(target_block);
        aggregate_proposal.output_root = stale_root;
        let outcome = collector
            .submit_proof(
                target_block - BLOCK_INTERVAL,
                target_block,
                &session_id,
                TeeProofResult {
                    aggregate_proposal,
                    intermediate_roots: vec![],
                    tee_kind: TeeKind::AwsNitro,
                    tee_signer: Address::repeat_byte(0x11),
                },
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert_eq!(outcome, SubmitOutcome::Restart);
        assert!(requester.requests.lock().unwrap().contains_key(&session_id));
    }

    #[tokio::test]
    async fn tick_deletes_failed_proof_and_restarts() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        let claimed_root = B256::repeat_byte(0xaa);
        let session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey {
            agreed_l2_output_root: B256::ZERO,
            claimed_l2_output_root: claimed_root,
            proposer: Address::ZERO,
            intermediate_block_interval: NonZeroU64::new(BLOCK_INTERVAL).unwrap(),
        });
        requester
            .failed_sessions
            .lock()
            .unwrap()
            .insert(session_id.clone(), "simulated proof failure".to_owned());
        let collector = make_collector(
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup_client(target_block, Some(claimed_root)),
            Arc::new(MockOutputProposer::default()),
        );

        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;

        assert_eq!(tick.outcome, CollectorOutcome::Restart);
        assert!(!requester.failed_sessions.lock().unwrap().contains_key(&session_id));
    }

    #[tokio::test]
    async fn tick_backs_off_on_retryable_submit_failure() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("test setup should dispatch root session");
        let collector = make_collector(
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup_client(target_block, Some(claimed_root)),
            Arc::new(MockOutputProposer::with_create_error(ProposerError::Contract(
                "simulated out of eth".into(),
            ))),
        );

        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;

        assert_eq!(tick.outcome, CollectorOutcome::Backoff);
        assert_eq!(current.l2_block_number, 100);
    }

    #[tokio::test]
    async fn tick_dry_run_advances_cursor() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("test setup should dispatch dry-run session");
        let rollup = rollup_client(target_block, Some(claimed_root));
        let intervals = test_fixed_interval_resolver(BLOCK_INTERVAL, BLOCK_INTERVAL);
        let submitter = ProofSubmitter::new(
            Arc::new(DryRunProposer),
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockAggregateVerifier::default().client()),
            Arc::clone(&intervals),
            &DriverConfig { recovery_scan_concurrency: NonZeroUsize::MIN, ..Default::default() },
        );
        let collector = ProofCollector::new(
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup,
            submitter,
            intervals,
            Address::ZERO,
        );

        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;

        assert_eq!(tick.outcome, CollectorOutcome::Idle);
        assert_eq!(tick.last_proposal, Some(ProposalOutcome::DryRun));
        assert_eq!(current.l2_block_number, target_block);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn tick_dry_run_does_not_record_proposal_metrics() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        ::metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let requester = Arc::new(MockProofRequester::default());
                let target_block = 200;
                let claimed_root = B256::repeat_byte(target_block as u8);
                let proof_request = ProofRequest {
                    claimed_l2_output_root: claimed_root,
                    claimed_l2_block_number: target_block,
                    l1_head_number: 1000,
                    ..test_proof_request()
                };
                requester
                    .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(
                        proof_request,
                    ))
                    .await
                    .expect("test setup should dispatch dry-run session");
                let rollup = rollup_client(target_block, Some(claimed_root));
                let intervals = test_fixed_interval_resolver(BLOCK_INTERVAL, BLOCK_INTERVAL);
                let submitter = ProofSubmitter::new(
                    Arc::new(DryRunProposer),
                    Arc::<MockRollupClient>::clone(&rollup),
                    Arc::new(MockDisputeGameFactory::default()),
                    Arc::new(MockAggregateVerifier::default().client()),
                    Arc::clone(&intervals),
                    &DriverConfig {
                        recovery_scan_concurrency: NonZeroUsize::MIN,
                        ..Default::default()
                    },
                );
                let collector = ProofCollector::new(
                    Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
                    rollup,
                    submitter,
                    intervals,
                    Address::ZERO,
                );

                let mut current = recovered(100);
                let tick = collector
                    .tick(&mut current, target_block, target_block, &CancellationToken::new())
                    .await;
                assert_eq!(tick.outcome, CollectorOutcome::Idle);
                assert_eq!(tick.last_proposal, Some(ProposalOutcome::DryRun));
                assert_eq!(current.l2_block_number, target_block);
            });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().all(|(ck, _, _, value)| {
            match (ck.kind(), ck.key().name(), value) {
                (MetricKind::Gauge, "base_proposer.last_proposed_block", _) => false,
                (
                    MetricKind::Counter,
                    "base_proposer.l2_output_proposals_total",
                    DebugValue::Counter(v),
                ) => *v == 0,
                (
                    MetricKind::Histogram,
                    "base_proposer.proposal_total_duration_seconds"
                    | "base_proposer.proposal_l1_tx_duration_seconds",
                    DebugValue::Histogram(samples),
                ) => samples.is_empty(),
                _ => true,
            }
        }));
    }

    #[tokio::test]
    async fn tick_lets_in_flight_submit_finish_on_cancel() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("test setup should dispatch root session");

        let proposer = Arc::new(BlockingOutputProposer::default());
        let collector = make_collector(
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup_client(target_block, Some(claimed_root)),
            Arc::clone(&proposer) as Arc<dyn OutputProposer>,
        );
        let cancel = CancellationToken::new();
        let entered = proposer.entered.notified();
        let mut current = recovered(100);

        let tick_task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                let tick = collector.tick(&mut current, target_block, target_block, &cancel).await;
                (tick, current)
            }
        });

        entered.await;
        cancel.cancel();
        tokio::task::yield_now().await;
        assert!(!tick_task.is_finished(), "collector must wait for in-flight L1 tx to settle");

        proposer.release.notify_one();
        let (tick, _) = tick_task.await.expect("collector task should not panic");
        assert_eq!(proposer.started.load(Ordering::SeqCst), 1);
        assert_eq!(proposer.completed.load(Ordering::SeqCst), 1);
        assert_eq!(tick.outcome, CollectorOutcome::Idle);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn tick_records_metrics_when_in_flight_create_lands_after_cancel() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let target_block = 200;

        ::metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let requester = Arc::new(MockProofRequester::default());
                let claimed_root = B256::repeat_byte(target_block as u8);
                let proof_request = ProofRequest {
                    claimed_l2_output_root: claimed_root,
                    claimed_l2_block_number: target_block,
                    l1_head_number: 1000,
                    ..test_proof_request()
                };
                requester
                    .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(
                        proof_request,
                    ))
                    .await
                    .expect("test setup should dispatch root session");

                let proposer = Arc::new(BlockingOutputProposer::default());
                let collector = make_collector(
                    Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
                    rollup_client(target_block, Some(claimed_root)),
                    Arc::clone(&proposer) as Arc<dyn OutputProposer>,
                );
                let cancel = CancellationToken::new();
                let entered = proposer.entered.notified();
                let mut current = recovered(100);

                let tick_task = tokio::spawn({
                    let cancel = cancel.clone();
                    async move {
                        collector.tick(&mut current, target_block, target_block, &cancel).await
                    }
                });

                entered.await;
                cancel.cancel();
                proposer.release.notify_one();
                let tick = tick_task.await.expect("collector task should not panic");
                assert_eq!(tick.outcome, CollectorOutcome::Idle);
            });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().any(|(ck, _, _, value)| {
            ck.kind() == MetricKind::Gauge
                && ck.key().name() == "base_proposer.last_proposed_block"
                && matches!(value, DebugValue::Gauge(v) if (v.into_inner() - target_block as f64).abs() < f64::EPSILON)
        }));
        assert!(snapshot.iter().any(|(ck, _, _, value)| {
            ck.kind() == MetricKind::Histogram
                && ck.key().name() == "base_proposer.proposal_total_duration_seconds"
                && matches!(value, DebugValue::Histogram(samples) if samples.len() == 1)
        }));
    }
}
