//! Polls and submits prover-service proofs for proposer TEE checkpoints.

use std::sync::Arc;

use alloy_primitives::Address;
use base_proof_rpc::RollupProvider;
use base_proof_submission::ProofSubmissionError;
use base_prover_service_client::ProofRequesterProvider;
use base_prover_service_protocol::{
    DeleteProofRequest, DeleteProofsByTeeSignerRequest, DeleteStaleTeeProofsRequest,
    GetProofRequest, ProofStatus, TeeProofResult,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    IntervalResolver, Metrics, ProofSubmitter, ProposalOutcome, ProposerError,
    ProposerProofAdapter, RecoveredState, SubmitAction, SubmitSuccess, TeeSessionKey,
};

/// EIP-2935 blockhash history window enforced onchain by `AggregateVerifier` (in L1 blocks).
const EIP2935_L1_ORIGIN_WINDOW_BLOCKS: u64 = 8_191;

/// Safety margin subtracted from [`EIP2935_L1_ORIGIN_WINDOW_BLOCKS`] when purging stale run-ahead
/// TEE proofs after an `L1OriginTooOld` revert. Covers proving time for the replacement wave plus
/// submission drain so proofs nearing expiry are refreshed together instead of reverting serially.
const L1_ORIGIN_REFRESH_MARGIN_BLOCKS: u64 = 512;

/// Maximum L1 origin age (in L1 blocks) kept when purging stale run-ahead TEE proofs.
const MAX_REUSABLE_L1_ORIGIN_AGE_BLOCKS: u64 =
    EIP2935_L1_ORIGIN_WINDOW_BLOCKS - L1_ORIGIN_REFRESH_MARGIN_BLOCKS;

/// Computes the inclusive L1 origin cutoff for batch-deleting stale TEE proofs.
///
/// Returns `None` when `finalized_l1` has not advanced past `l1_origin_number` or is itself
/// outside the EIP-2935 history window relative to `head_l1`, since re-proving with that
/// finalized L1 head would produce proofs that immediately revert with `L1OriginTooOld`.
fn stale_l1_origin_cutoff(head_l1: u64, finalized_l1: u64, l1_origin_number: u64) -> Option<u64> {
    let l1_head = head_l1.max(finalized_l1);
    if finalized_l1 <= l1_origin_number
        || l1_head.saturating_sub(finalized_l1) >= EIP2935_L1_ORIGIN_WINDOW_BLOCKS
    {
        return None;
    }

    // AggregateVerifier checks EIP-2935 against the current L1 block number, not finalized_l1.
    // Because `finalized_l1 > l1_origin_number`, clamping below `finalized_l1` guarantees
    // `l1_origin_number <= max_l1_origin_number < finalized_l1`, so we always cover the
    // failing proof without purging proofs already stamped with the current finalized L1 head.
    Some(
        l1_head
            .saturating_sub(MAX_REUSABLE_L1_ORIGIN_AGE_BLOCKS)
            .min(finalized_l1 - 1)
            .max(l1_origin_number),
    )
}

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

/// Result of polling the prover service for the next expected proof.
#[derive(Debug)]
pub enum PollOutcome {
    /// Proof succeeded and is ready for submission.
    Ready {
        /// Completed TEE proof result.
        proof: Box<TeeProofResult>,
        /// Opaque generation token observed on the completed proof request.
        generation: Option<u64>,
    },
    /// Proof is not yet ready; wait for the next collector tick.
    Pending,
    /// Proof was previously dispatched in this session but is missing from the prover service.
    Missing,
    /// Proof reached an unusable terminal state and should be deleted for re-proving.
    Delete {
        /// Terminal status observed when deciding to delete the proof request.
        expected_status: ProofStatus,
        /// Opaque generation token observed when deciding to delete the proof request.
        generation: Option<u64>,
    },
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
            let Some(poll_outcome) = cancel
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
            let (proof, generation) = match poll_outcome {
                PollOutcome::Ready { proof, generation } => (*proof, generation),
                PollOutcome::Pending => break CollectorOutcome::Idle,
                PollOutcome::Missing => break CollectorOutcome::Restart,
                PollOutcome::Delete { expected_status, generation } => {
                    warn!(
                        target_block,
                        session_id = %session_id,
                        expected_status = ?expected_status,
                        "Deleting proof request after proof collection failure"
                    );
                    break match cancel
                        .run_until_cancelled(self.delete_proof_request(
                            &session_id,
                            target_block,
                            expected_status,
                            generation,
                        ))
                        .await
                    {
                        Some(true) => CollectorOutcome::Restart,
                        Some(false) => CollectorOutcome::Backoff,
                        None => CollectorOutcome::Idle,
                    };
                }
            };

            match self
                .submit_proof(current, target_block, &session_id, proof, generation, cancel)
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
    ) -> PollOutcome {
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
                    return PollOutcome::Pending;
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
                return PollOutcome::Missing;
            }
            Err(e) => {
                Metrics::errors_total("prover").increment(1);
                warn!(
                    target_block,
                    session_id = %session_id,
                    error = %e,
                    "Failed to poll prover service"
                );
                return PollOutcome::Pending;
            }
        };

        Metrics::proof_status_received_total(match response.status {
            ProofStatus::Queued => Metrics::PROOF_STATUS_QUEUED,
            ProofStatus::Running => Metrics::PROOF_STATUS_RUNNING,
            ProofStatus::Succeeded => Metrics::PROOF_STATUS_SUCCEEDED,
            ProofStatus::Failed => Metrics::PROOF_STATUS_FAILED,
        })
        .increment(1);

        let generation = response.generation;
        match response.status {
            ProofStatus::Queued | ProofStatus::Running => {
                debug!(
                    target_block,
                    session_id = %session_id,
                    status = ?response.status,
                    "Proof request still pending"
                );
                PollOutcome::Pending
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
                PollOutcome::Delete { expected_status: ProofStatus::Failed, generation }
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
                    return PollOutcome::Delete {
                        expected_status: ProofStatus::Succeeded,
                        generation,
                    };
                };

                match ProposerProofAdapter::tee_proof_result(result) {
                    Ok(proof) => {
                        info!(target_block, session_id = %session_id, "Proof request succeeded");
                        Metrics::proof_collection_total(Metrics::COLLECTION_OUTCOME_READY)
                            .increment(1);
                        Metrics::last_collected_block().set(target_block as f64);
                        PollOutcome::Ready { proof: Box::new(proof), generation }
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
                        PollOutcome::Delete { expected_status: ProofStatus::Succeeded, generation }
                    }
                }
            }
        }
    }

    #[tracing::instrument(
        name = "proposer.submit_proof",
        skip_all,
        fields(
            starting_block_number = current.l2_block_number,
            target_block = target_block,
            parent_address = %current.parent_address,
            session_id = %session_id,
        )
    )]
    async fn submit_proof(
        &self,
        current: &RecoveredState,
        target_block: u64,
        session_id: &str,
        proof: TeeProofResult,
        generation: Option<u64>,
        cancel: &CancellationToken,
    ) -> SubmitOutcome {
        info!(target_block, parent_address = %current.parent_address, "Processing completed proof");

        // Bind up front (`Copy` fields) so the later discard-path match does
        // not read `proof` after it has been borrowed for submission below.
        let tee_signer = proof.tee_signer;
        let l1_origin_number = proof.aggregate_proposal.l1_origin_number;

        let mut submit_timer = base_metrics::timed!(Metrics::proposal_total_duration_seconds());
        let result = self
            .submitter
            .submit(
                &proof.aggregate_proposal,
                &proof.intermediate_roots,
                current.l2_block_number,
                target_block,
                current.parent_address,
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
                    .run_until_cancelled(self.delete_proof_request(
                        session_id,
                        target_block,
                        ProofStatus::Succeeded,
                        generation,
                    ))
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
                        match error {
                            ProposerError::Submission(ProofSubmissionError::InvalidSigner) => {
                                self.delete_proofs_by_tee_signer(tee_signer, target_block).await
                            }
                            ProposerError::Submission(ProofSubmissionError::L1OriginTooOld) => {
                                self.delete_stale_tee_proofs(
                                    session_id,
                                    target_block,
                                    l1_origin_number,
                                    generation,
                                )
                                .await
                            }
                            _ => {
                                self.delete_proof_request(
                                    session_id,
                                    target_block,
                                    ProofStatus::Succeeded,
                                    generation,
                                )
                                .await
                            }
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

    async fn delete_proof_request(
        &self,
        session_id: &str,
        target_block: u64,
        expected_status: ProofStatus,
        expected_generation: Option<u64>,
    ) -> bool {
        match self
            .proof_requester
            .delete_proof_request(DeleteProofRequest {
                session_id: session_id.to_owned(),
                expected_status: Some(expected_status),
                expected_generation,
            })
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
            Err(error) if error.is_failed_precondition() => {
                info!(
                    target_block,
                    session_id = %session_id,
                    expected_status = ?expected_status,
                    expected_generation = ?expected_generation,
                    error = %error,
                    "Skipped stale proof request deletion because state or generation changed"
                );
                false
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

    async fn delete_stale_tee_proofs(
        &self,
        session_id: &str,
        target_block: u64,
        l1_origin_number: u64,
        expected_generation: Option<u64>,
    ) -> bool {
        let sync_status = match self.rollup_client.sync_status().await {
            Ok(sync_status) => sync_status,
            Err(error) => {
                warn!(
                    target_block,
                    session_id = %session_id,
                    l1_origin_number,
                    error = %error,
                    "Failed to fetch sync status for stale proof cutoff, retrying next tick"
                );
                return false;
            }
        };

        let finalized_l1 = sync_status.finalized_l1.number;
        let Some(max_l1_origin_number) =
            stale_l1_origin_cutoff(sync_status.head_l1.number, finalized_l1, l1_origin_number)
        else {
            warn!(
                target_block,
                session_id = %session_id,
                l1_origin_number,
                finalized_l1,
                head_l1 = sync_status.head_l1.number,
                "Finalized L1 head is not fresh enough to re-prove, waiting before deleting stale proofs"
            );
            return false;
        };

        match self
            .proof_requester
            .delete_stale_tee_proofs(DeleteStaleTeeProofsRequest {
                proposer: self.proposer_address,
                min_l2_block_number: target_block,
                max_l1_origin_number,
            })
            .await
        {
            Ok(deleted_count) if deleted_count > 0 => {
                Metrics::stale_tee_proofs_deleted_total().increment(deleted_count);
                info!(
                    target_block,
                    l1_origin_number,
                    max_l1_origin_number,
                    deleted_count,
                    "Deleted stale TEE proof requests"
                );
                true
            }
            Ok(_) => {
                warn!(
                    target_block,
                    session_id = %session_id,
                    l1_origin_number,
                    max_l1_origin_number,
                    "Batch stale TEE proof delete matched zero rows, falling back to single-session delete"
                );
                self.delete_stale_proof_fallback(session_id, target_block, expected_generation)
                    .await
            }
            Err(error) if error.is_method_not_found() => {
                warn!(
                    target_block,
                    session_id = %session_id,
                    l1_origin_number,
                    max_l1_origin_number,
                    "prover_deleteStaleTeeProofs is unavailable, falling back to single-session delete"
                );
                self.delete_stale_proof_fallback(session_id, target_block, expected_generation)
                    .await
            }
            Err(error) => {
                warn!(
                    target_block,
                    l1_origin_number,
                    max_l1_origin_number,
                    error = %error,
                    "Failed to delete stale TEE proof requests"
                );
                false
            }
        }
    }

    async fn delete_stale_proof_fallback(
        &self,
        session_id: &str,
        target_block: u64,
        expected_generation: Option<u64>,
    ) -> bool {
        let deleted = self
            .delete_proof_request(
                session_id,
                target_block,
                ProofStatus::Succeeded,
                expected_generation,
            )
            .await;
        if deleted {
            Metrics::stale_tee_proofs_deleted_total().increment(1);
        }
        deleted
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::{NonZeroU64, NonZeroUsize},
        sync::{Arc, atomic::Ordering},
    };

    use alloy_primitives::{Address, B256};
    use async_trait::async_trait;
    use base_optimism_rpc::{OutputAtBlock, SyncStatus};
    use base_proof_contracts::{
        AggregateVerifierClient, DisputeGameFactoryClient, game_lookup_key,
    };
    use base_proof_primitives::ProofRequest;
    use base_proof_rpc::{RpcError, RpcResult};
    use base_proof_submission::ProofSubmissionError;
    use base_prover_service_client::ProverServiceClientError;
    use base_prover_service_protocol::{
        GetProofResponse, ListProofsRequest, ListProofsResponse, PROOF_REQUEST_NOT_FOUND_MESSAGE,
        ProofResult, ProveBlockRangeRequest, ProveBlockRangeResponse, TeeKind, ZkProofResult, ZkVm,
    };
    use jsonrpsee::{core::client::Error as JsonRpcClientError, types::ErrorObjectOwned};
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use mockall::Sequence;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        DriverConfig, DryRunProposer, OutputProposer,
        test_utils::{
            BlockingOutputProposer, MockAggregateVerifier, MockDisputeGameFactory,
            MockOutputProposer, MockProofRequester, MockRollupClient, test_fixed_interval_resolver,
            test_l1_block_ref, test_proof_request, test_proposal, test_sync_status,
        },
    };

    const BLOCK_INTERVAL: u64 = 100;
    const PROPOSER: Address = Address::repeat_byte(0x17);
    fn recovered(block: u64) -> RecoveredState {
        RecoveredState {
            parent_address: Address::ZERO,
            output_root: B256::ZERO,
            l2_block_number: block,
        }
    }

    /// Session id a [`make_collector`] collector derives for `claimed_root` from a
    /// [`recovered`] cursor.
    fn session_id_for(claimed_root: B256) -> String {
        ProposerProofAdapter::tee_session_id(&TeeSessionKey {
            agreed_l2_output_root: B256::ZERO,
            claimed_l2_output_root: claimed_root,
            proposer: Address::ZERO,
            intermediate_block_interval: NonZeroU64::new(BLOCK_INTERVAL).unwrap(),
        })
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
                &recovered(target_block - BLOCK_INTERVAL),
                target_block,
                &session_id,
                TeeProofResult {
                    aggregate_proposal,
                    intermediate_roots: vec![],
                    tee_kind: TeeKind::AwsNitro,
                    tee_signer: Address::repeat_byte(0x11),
                },
                None,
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

    #[tokio::test]
    async fn tick_does_not_delete_requeued_succeeded_proof_on_stale_failure_cleanup() {
        let target_block = 200;
        let claimed_root = B256::repeat_byte(0xaa);
        let session_id = session_id_for(claimed_root);
        let failed_generation = 10;
        let succeeded_generation = 11;
        let mut requester = MockCollectorRequester::new();
        let mut sequence = Sequence::new();

        let first_session_id = session_id.clone();
        requester
            .expect_get_proof()
            .withf(move |req| req.session_id == first_session_id)
            .times(1)
            .in_sequence(&mut sequence)
            .returning(move |_| {
                Ok(GetProofResponse {
                    status: ProofStatus::Failed,
                    error_message: Some("worker lease expired".to_owned()),
                    result: None,
                    generation: Some(failed_generation),
                })
            });
        let expected_delete = DeleteProofRequest {
            session_id: session_id.clone(),
            expected_status: Some(ProofStatus::Failed),
            expected_generation: Some(failed_generation),
        };
        requester
            .expect_delete_proof_request()
            .withf(move |req| *req == expected_delete)
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Err(failed_precondition_error()));
        let second_session_id = session_id;
        requester
            .expect_get_proof()
            .withf(move |req| req.session_id == second_session_id)
            .times(1)
            .in_sequence(&mut sequence)
            .returning(move |_| {
                Ok(GetProofResponse {
                    status: ProofStatus::Succeeded,
                    error_message: None,
                    result: Some(ProofResult::Tee(tee_proof_result(target_block, claimed_root))),
                    generation: Some(succeeded_generation),
                })
            });

        let created_game = Address::repeat_byte(0x20);
        let factory =
            MockDisputeGameFactory::with_uuid_game_responses([Address::ZERO, created_game]);
        let output_proposer = Arc::new(MockOutputProposer::default());
        let collector = make_collector_with_contracts(
            Arc::new(requester),
            rollup_client(target_block, Some(claimed_root)),
            Arc::clone(&output_proposer) as Arc<dyn OutputProposer>,
            Arc::new(factory),
            Arc::new(MockAggregateVerifier::default().client()),
        );

        let mut current = recovered(100);
        // Tick 1: observes Failed (gen 10), attempts guarded delete, server rejects with FAILED_PRECONDITION.
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Backoff);
        assert_eq!(*output_proposer.created.lock().unwrap(), 0);
        assert_eq!(current.l2_block_number, 100);

        // Tick 2: polls the preserved Succeeded proof (gen 11) and submits it without deleting.
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Idle);
        assert_eq!(tick.last_proposal, Some(ProposalOutcome::Submitted));
        assert_eq!(*output_proposer.created.lock().unwrap(), 1);
        assert_eq!(current.l2_block_number, target_block);
        assert_eq!(current.output_root, claimed_root);
        assert_eq!(current.parent_address, created_game);
    }

    mockall::mock! {
        CollectorRequester {}

        #[async_trait]
        impl ProofRequesterProvider for CollectorRequester {
            async fn prove_block_range(
                &self,
                request: ProveBlockRangeRequest,
            ) -> Result<ProveBlockRangeResponse, ProverServiceClientError>;
            async fn get_proof(
                &self,
                request: GetProofRequest,
            ) -> Result<GetProofResponse, ProverServiceClientError>;
            async fn delete_proof_request(
                &self,
                request: DeleteProofRequest,
            ) -> Result<(), ProverServiceClientError>;
            async fn delete_proofs_by_tee_signer(
                &self,
                request: DeleteProofsByTeeSignerRequest,
            ) -> Result<u64, ProverServiceClientError>;
            async fn delete_stale_tee_proofs(
                &self,
                request: DeleteStaleTeeProofsRequest,
            ) -> Result<u64, ProverServiceClientError>;
            async fn list_proofs(
                &self,
                request: ListProofsRequest,
            ) -> Result<ListProofsResponse, ProverServiceClientError>;
        }
    }

    fn failed_precondition_error() -> ProverServiceClientError {
        ProverServiceClientError::from(JsonRpcClientError::Call(ErrorObjectOwned::owned(
            ProverServiceClientError::ERROR_FAILED_PRECONDITION,
            "proof request no longer matches expected state",
            None::<()>,
        )))
    }

    fn not_found_error() -> ProverServiceClientError {
        ProverServiceClientError::from(JsonRpcClientError::Call(ErrorObjectOwned::owned(
            ProverServiceClientError::ERROR_NOT_FOUND,
            PROOF_REQUEST_NOT_FOUND_MESSAGE,
            None::<()>,
        )))
    }

    fn tee_proof_result(target_block: u64, output_root: B256) -> TeeProofResult {
        let mut aggregate_proposal = test_proposal(target_block);
        aggregate_proposal.output_root = output_root;
        TeeProofResult {
            aggregate_proposal,
            intermediate_roots: vec![output_root],
            tee_kind: TeeKind::AwsNitro,
            tee_signer: Address::repeat_byte(0x11),
        }
    }

    #[tokio::test]
    async fn tick_guards_delete_for_succeeded_without_result_and_unexpected_result_type() {
        let target_block = 200;
        let claimed_root = B256::repeat_byte(0xaa);
        let session_id = session_id_for(claimed_root);
        let unexpected_result = ProofResult::Compressed(ZkProofResult {
            zk_vm: ZkVm::Sp1,
            proof: vec![0xab].into(),
            execution_stats: None,
        });

        for (generation, result) in [(71_u64, None), (72_u64, Some(unexpected_result))] {
            let mut requester = MockCollectorRequester::new();
            let expected_session_id = session_id.clone();
            requester.expect_get_proof().times(1).returning(move |req| {
                assert_eq!(req.session_id, expected_session_id);
                Ok(GetProofResponse {
                    status: ProofStatus::Succeeded,
                    error_message: None,
                    result: result.clone(),
                    generation: Some(generation),
                })
            });
            let expected_delete = DeleteProofRequest {
                session_id: session_id.clone(),
                expected_status: Some(ProofStatus::Succeeded),
                expected_generation: Some(generation),
            };
            requester
                .expect_delete_proof_request()
                .withf(move |req| *req == expected_delete)
                .times(1)
                .returning(|_| Ok(()));

            let collector = make_collector(
                Arc::new(requester),
                rollup_client(target_block, Some(claimed_root)),
                Arc::new(MockOutputProposer::default()),
            );
            let mut current = recovered(100);
            let tick = collector
                .tick(&mut current, target_block, target_block, &CancellationToken::new())
                .await;
            assert_eq!(tick.outcome, CollectorOutcome::Restart);
        }
    }

    #[tokio::test]
    async fn tick_missing_proof_session_restarts_without_calling_delete() {
        let target_block = 200;
        let claimed_root = B256::repeat_byte(0xaa);
        let session_id = session_id_for(claimed_root);

        let mut requester = MockCollectorRequester::new();
        requester
            .expect_get_proof()
            .withf(move |req| req.session_id == session_id)
            .times(1)
            .returning(|_| Err(not_found_error()));
        requester.expect_delete_proof_request().never();

        let collector = make_collector(
            Arc::new(requester),
            rollup_client(target_block, Some(claimed_root)),
            Arc::new(MockOutputProposer::default()),
        );
        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Restart);
    }

    /// Hand-rolled fake because `RollupProvider` lives in another crate and this test must fail
    /// `sync_status()` while still serving canonical `output_at_block()` roots.
    #[derive(Debug)]
    struct FailingSyncStatusRollup {
        inner: MockRollupClient,
    }

    #[async_trait]
    impl RollupProvider for FailingSyncStatusRollup {
        async fn sync_status(&self) -> RpcResult<SyncStatus> {
            Err(RpcError::Transport("simulated sync_status failure".into()))
        }
        async fn output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
            self.inner.output_at_block(block_number).await
        }
        async fn fresh_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
            self.inner.fresh_output_at_block(block_number).await
        }
    }

    fn seed_tee(
        requester: &MockProofRequester,
        block: u64,
        root: B256,
        l1_head_number: u64,
        proposer: Address,
    ) -> String {
        let req = ProposerProofAdapter::tee_prove_block_range_request(ProofRequest {
            claimed_l2_output_root: root,
            claimed_l2_block_number: block,
            l1_head_number,
            proposer,
            ..test_proof_request()
        });
        let session_id = req.proof.session_id.clone();
        requester.requests.lock().unwrap().insert(session_id.clone(), req);
        session_id
    }

    fn rollup_client_at_l1(
        block: u64,
        root: Option<B256>,
        head_l1: u64,
        finalized_l1: u64,
    ) -> Arc<MockRollupClient> {
        let mut sync_status = test_sync_status(block, B256::ZERO);
        sync_status.head_l1 = test_l1_block_ref(head_l1);
        sync_status.finalized_l1 = test_l1_block_ref(finalized_l1);
        Arc::new(MockRollupClient {
            sync_status,
            output_roots: root.into_iter().map(|root| (block, root)).collect(),
            max_safe_block: None,
        })
    }

    fn make_l1_origin_too_old_collector<R: RollupProvider + 'static>(
        requester: Arc<MockProofRequester>,
        rollup: Arc<R>,
    ) -> ProofCollector<R> {
        let intervals = test_fixed_interval_resolver(BLOCK_INTERVAL, BLOCK_INTERVAL);
        let submitter = ProofSubmitter::new(
            Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
                ProofSubmissionError::L1OriginTooOld,
            ))),
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockAggregateVerifier::default().client()),
            Arc::clone(&intervals),
            &DriverConfig { recovery_scan_concurrency: NonZeroUsize::MIN, ..Default::default() },
        );
        ProofCollector::new(
            requester as Arc<dyn ProofRequesterProvider>,
            rollup,
            submitter,
            intervals,
            PROPOSER,
        )
    }

    #[test]
    fn stale_l1_origin_cutoff_guards_finality_stall_and_window_lag() {
        // Finalized L1 has not advanced past the failing proof origin.
        assert_eq!(stale_l1_origin_cutoff(28_500, 20_000, 20_000), None);
        assert_eq!(stale_l1_origin_cutoff(28_500, 19_999, 20_000), None);
        // Finalized L1 advanced slightly, but is still outside or at the edge of EIP-2935.
        assert_eq!(stale_l1_origin_cutoff(28_800, 20_500, 20_000), None);
        assert_eq!(
            stale_l1_origin_cutoff(20_500 + EIP2935_L1_ORIGIN_WINDOW_BLOCKS, 20_500, 20_000),
            None,
        );
        // Just inside EIP-2935: proactive cutoff is clamped below finalized_l1.
        assert_eq!(
            stale_l1_origin_cutoff(20_500 + EIP2935_L1_ORIGIN_WINDOW_BLOCKS - 1, 20_500, 20_000),
            Some(20_499),
        );
        // Healthy finality: proactive margin applies.
        assert_eq!(
            stale_l1_origin_cutoff(28_500, 28_436, 19_936),
            Some(28_500 - MAX_REUSABLE_L1_ORIGIN_AGE_BLOCKS),
        );
        // Lagging head_l1 view still covers at least the failing origin.
        assert_eq!(stale_l1_origin_cutoff(20_500, 20_436, 20_000), Some(20_000));
    }

    #[tokio::test]
    async fn tick_batch_deletes_stale_proofs_on_l1_origin_too_old() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        let (head_l1, finalized_l1) = (28_500, 28_436);
        let expected_cutoff = head_l1 - MAX_REUSABLE_L1_ORIGIN_AGE_BLOCKS;
        let other_proposer = Address::repeat_byte(0x28);
        let head_root = B256::repeat_byte(200);

        let sessions: Vec<_> = [
            // Historical submitted proof below target_block must stay.
            (100, B256::repeat_byte(0x01), expected_cutoff - 500, PROPOSER, true),
            // Failing head proof (already past EIP-2935 window) must be deleted.
            (200, head_root, 19_936, PROPOSER, false),
            // Near-expiry run-ahead proof within safety margin must be deleted.
            (300, B256::repeat_byte(0x03), expected_cutoff, PROPOSER, false),
            // Fresh run-ahead proof beyond safety margin must stay.
            (400, B256::repeat_byte(0x04), expected_cutoff + 1, PROPOSER, true),
            // Another proposer's stale proof must stay.
            (300, B256::repeat_byte(0x05), 19_936, other_proposer, true),
        ]
        .into_iter()
        .map(|(block, root, l1_head, proposer, keep)| {
            (seed_tee(&requester, block, root, l1_head, proposer), keep)
        })
        .collect();

        let collector = make_l1_origin_too_old_collector(
            Arc::clone(&requester),
            rollup_client_at_l1(target_block, Some(head_root), head_l1, finalized_l1),
        );
        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Restart);
        assert_eq!(
            *requester.deleted_stale_tee_proofs.lock().unwrap(),
            vec![DeleteStaleTeeProofsRequest {
                proposer: PROPOSER,
                min_l2_block_number: target_block,
                max_l1_origin_number: expected_cutoff,
            }],
        );
        let stored = requester.requests.lock().unwrap();
        for (session_id, should_keep) in sessions {
            assert_eq!(stored.contains_key(&session_id), should_keep, "session {session_id}");
        }
    }

    #[tokio::test]
    async fn tick_guards_delete_with_succeeded_status_and_generation_on_root_mismatch() {
        let target_block = 200;
        let canonical_root = B256::repeat_byte(0xbb);
        let mismatched_root = B256::repeat_byte(0xaa);
        let session_id = session_id_for(canonical_root);
        let generation = 73_u64;

        let mut requester = MockCollectorRequester::new();
        requester.expect_get_proof().times(1).returning(move |_| {
            Ok(GetProofResponse {
                status: ProofStatus::Succeeded,
                error_message: None,
                result: Some(ProofResult::Tee(tee_proof_result(target_block, mismatched_root))),
                generation: Some(generation),
            })
        });
        let expected_delete = DeleteProofRequest {
            session_id,
            expected_status: Some(ProofStatus::Succeeded),
            expected_generation: Some(generation),
        };
        requester
            .expect_delete_proof_request()
            .withf(move |req| *req == expected_delete)
            .times(1)
            .returning(|_| Ok(()));

        let collector = make_collector(
            Arc::new(requester),
            rollup_client(target_block, Some(canonical_root)),
            Arc::new(MockOutputProposer::default()),
        );
        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Restart);
    }

    #[tokio::test]
    async fn tick_guards_delete_and_handles_stale_precondition_on_non_invalid_signer_discard() {
        let target_block = 200;
        let claimed_root = B256::repeat_byte(0xcc);
        let session_id = session_id_for(claimed_root);

        for (generation, stale_delete, expected_outcome) in
            [(74_u64, false, CollectorOutcome::Restart), (75_u64, true, CollectorOutcome::Backoff)]
        {
            let mut requester = MockCollectorRequester::new();
            requester.expect_get_proof().times(1).returning(move |_| {
                Ok(GetProofResponse {
                    status: ProofStatus::Succeeded,
                    error_message: None,
                    result: Some(ProofResult::Tee(tee_proof_result(target_block, claimed_root))),
                    generation: Some(generation),
                })
            });
            let expected_delete = DeleteProofRequest {
                session_id: session_id.clone(),
                expected_status: Some(ProofStatus::Succeeded),
                expected_generation: Some(generation),
            };
            requester
                .expect_delete_proof_request()
                .withf(move |req| *req == expected_delete)
                .times(1)
                .returning(
                    move |_| {
                        if stale_delete { Err(failed_precondition_error()) } else { Ok(()) }
                    },
                );

            let collector = make_collector(
                Arc::new(requester),
                rollup_client(target_block, Some(claimed_root)),
                Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
                    ProofSubmissionError::InvalidParentGame,
                ))),
            );
            let mut current = recovered(100);
            let tick = collector
                .tick(&mut current, target_block, target_block, &CancellationToken::new())
                .await;
            assert_eq!(tick.outcome, expected_outcome);
        }
    }

    #[tokio::test]
    async fn tick_guards_single_delete_fallback_on_l1_origin_too_old() {
        let target_block = 200;
        let claimed_root = B256::repeat_byte(0xdd);
        let session_id = session_id_for(claimed_root);
        let generation = 76_u64;

        let mut requester = MockCollectorRequester::new();
        let mut proof = tee_proof_result(target_block, claimed_root);
        proof.aggregate_proposal.l1_origin_number = 19_936;
        requester.expect_get_proof().times(1).returning(move |_| {
            Ok(GetProofResponse {
                status: ProofStatus::Succeeded,
                error_message: None,
                result: Some(ProofResult::Tee(proof.clone())),
                generation: Some(generation),
            })
        });
        requester.expect_delete_stale_tee_proofs().times(1).returning(|_| Ok(0));
        let expected_delete = DeleteProofRequest {
            session_id,
            expected_status: Some(ProofStatus::Succeeded),
            expected_generation: Some(generation),
        };
        requester
            .expect_delete_proof_request()
            .withf(move |req| *req == expected_delete)
            .times(1)
            .returning(|_| Ok(()));

        let collector = make_collector(
            Arc::new(requester),
            rollup_client_at_l1(target_block, Some(claimed_root), 28_500, 28_436),
            Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
                ProofSubmissionError::L1OriginTooOld,
            ))),
        );
        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Restart);
    }

    #[tokio::test]
    async fn tick_caps_proactive_stale_cutoff_below_finalized_l1() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        // Extreme finality lag still inside EIP-2935: head_l1 - MAX_REUSABLE > finalized_l1.
        let (head_l1, finalized_l1, failing_origin) = (28_500, 20_500, 20_000);
        let head_root = B256::repeat_byte(200);
        seed_tee(&requester, target_block, head_root, failing_origin, PROPOSER);
        let at_finalized_session = seed_tee(
            &requester,
            target_block + BLOCK_INTERVAL,
            B256::repeat_byte(0xcc),
            finalized_l1,
            PROPOSER,
        );

        let collector = make_l1_origin_too_old_collector(
            Arc::clone(&requester),
            rollup_client_at_l1(target_block, Some(head_root), head_l1, finalized_l1),
        );
        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Restart);
        assert_eq!(
            *requester.deleted_stale_tee_proofs.lock().unwrap(),
            vec![DeleteStaleTeeProofsRequest {
                proposer: PROPOSER,
                min_l2_block_number: target_block,
                max_l1_origin_number: finalized_l1 - 1,
            }],
        );
        assert!(requester.requests.lock().unwrap().contains_key(&at_finalized_session));
    }

    #[tokio::test]
    async fn tick_backs_off_without_deleting_when_finalized_l1_cannot_refresh() {
        let target_block = 200;
        let head_root = B256::repeat_byte(200);
        let ahead_root = B256::repeat_byte(0xaa);
        // Case 1: finality stalled at the failing origin.
        // Case 2: finality advanced slightly, but remains outside EIP-2935 relative to head_l1.
        for (head_l1, finalized_l1, failing_origin) in
            [(28_500, 20_000, 20_000), (28_800, 20_500, 20_000)]
        {
            let requester = Arc::new(MockProofRequester::default());
            let head_session =
                seed_tee(&requester, target_block, head_root, failing_origin, PROPOSER);
            let ahead_session = seed_tee(
                &requester,
                target_block + BLOCK_INTERVAL,
                ahead_root,
                finalized_l1,
                PROPOSER,
            );
            let collector = make_l1_origin_too_old_collector(
                Arc::clone(&requester),
                rollup_client_at_l1(target_block, Some(head_root), head_l1, finalized_l1),
            );
            let mut current = recovered(100);
            let tick = collector
                .tick(&mut current, target_block, target_block, &CancellationToken::new())
                .await;
            assert_eq!(tick.outcome, CollectorOutcome::Backoff);
            assert!(requester.deleted_stale_tee_proofs.lock().unwrap().is_empty());
            let stored = requester.requests.lock().unwrap();
            assert!(stored.contains_key(&head_session));
            assert!(stored.contains_key(&ahead_session));
        }
    }

    #[tokio::test]
    async fn tick_backs_off_without_deleting_when_sync_status_fails() {
        let requester = Arc::new(MockProofRequester::default());
        let target_block = 200;
        let head_root = B256::repeat_byte(200);
        let head_session = seed_tee(&requester, target_block, head_root, 19_936, PROPOSER);
        let ahead_session = seed_tee(
            &requester,
            target_block + BLOCK_INTERVAL,
            B256::repeat_byte(0xbb),
            19_936,
            PROPOSER,
        );
        let rollup = Arc::new(FailingSyncStatusRollup {
            inner: MockRollupClient {
                sync_status: test_sync_status(target_block, B256::ZERO),
                output_roots: [(target_block, head_root)].into_iter().collect(),
                max_safe_block: None,
            },
        });
        let collector = make_l1_origin_too_old_collector(Arc::clone(&requester), rollup);
        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Backoff);
        assert!(requester.deleted_stale_tee_proofs.lock().unwrap().is_empty());
        let stored = requester.requests.lock().unwrap();
        assert!(stored.contains_key(&head_session));
        assert!(stored.contains_key(&ahead_session));
    }

    #[tokio::test]
    async fn tick_falls_back_to_single_delete_on_method_not_found_or_zero_rows() {
        let target_block = 200;
        let head_root = B256::repeat_byte(target_block as u8);

        // MethodNotFound case: older prover-service without prover_deleteStaleTeeProofs.
        let older_server = Arc::new(MockProofRequester {
            reject_stale_delete_method_not_found: true,
            ..Default::default()
        });
        let session_id = seed_tee(&older_server, target_block, head_root, 19_936, PROPOSER);
        let collector = make_l1_origin_too_old_collector(
            Arc::clone(&older_server),
            rollup_client_at_l1(target_block, Some(head_root), 28_500, 28_436),
        );
        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Restart);
        assert!(!older_server.requests.lock().unwrap().contains_key(&session_id));

        // Zero-row case: batch delete did not match the failing session, so single-session
        // fallback removes it instead of stalling forever.
        let mismatched_requester = Arc::new(MockProofRequester::default());
        seed_tee(&mismatched_requester, target_block, head_root, 28_000, PROPOSER);
        let collector = make_l1_origin_too_old_collector(
            Arc::clone(&mismatched_requester),
            rollup_client_at_l1(target_block, Some(head_root), 28_500, 28_436),
        );
        let mut aggregate_proposal = test_proposal(target_block);
        aggregate_proposal.output_root = head_root;
        aggregate_proposal.l1_origin_number = 19_936;
        let outcome = collector
            .submit_proof(
                &recovered(target_block - BLOCK_INTERVAL),
                target_block,
                &session_id,
                TeeProofResult {
                    aggregate_proposal,
                    intermediate_roots: vec![head_root],
                    tee_kind: TeeKind::AwsNitro,
                    tee_signer: Address::repeat_byte(0x11),
                },
                None,
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(outcome, SubmitOutcome::Restart);
        assert!(!mismatched_requester.requests.lock().unwrap().contains_key(&session_id));
    }

    #[tokio::test]
    async fn tick_waits_when_stale_proof_delete_fails() {
        let target_block = 200;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let failing_requester =
            Arc::new(MockProofRequester { reject_delete: true, ..Default::default() });
        let session_id = seed_tee(&failing_requester, target_block, claimed_root, 19_936, PROPOSER);
        let collector = make_l1_origin_too_old_collector(
            Arc::clone(&failing_requester),
            rollup_client_at_l1(target_block, Some(claimed_root), 28_500, 28_436),
        );
        let mut current = recovered(100);
        let tick = collector
            .tick(&mut current, target_block, target_block, &CancellationToken::new())
            .await;
        assert_eq!(tick.outcome, CollectorOutcome::Backoff);
        assert!(failing_requester.requests.lock().unwrap().contains_key(&session_id));
    }
}
