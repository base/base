//! Validates a completed proof against fresh canonical roots and submits it to L1.

use std::{sync::Arc, time::Duration};

use alloy_primitives::{Address, B256, Bytes, U256};
use base_proof_contracts::{
    AggregateVerifierClient, DisputeGameFactoryClient, GameLookupKey, game_lookup_key,
};
use base_proof_primitives::Proposal;
use base_proof_rpc::RollupProvider;
use base_proof_submission::ProofSubmissionError;
use futures::{StreamExt, stream};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    Metrics, RecoveredState, driver::DriverConfig, error::ProposerError,
    output_proposer::OutputProposer, proposal_intervals::IntervalResolver,
};

const RECENT_GAME_LOOKUP_MAX_ATTEMPTS: usize = 3;
const RECENT_GAME_LOOKUP_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Internal action returned to the pipeline after a single submission attempt.
///
/// The pipeline uses this to decide whether to retry, drop the cached
/// recovery, re-prove the target, or chain into the next submission.
#[derive(Debug)]
pub enum SubmitAction {
    /// Output root mismatch — the proved root no longer matches the canonical
    /// chain. The pipeline drops the cached recovery and re-proves on the
    /// next tick.
    RootMismatch,
    /// The dispute game already exists onchain by a previous attempt whose
    /// result was lost to an RPC propagation delay. The pipeline must
    /// invalidate its recovery cache so the next forward walk discovers the
    /// existing game.
    GameAlreadyExists,
    /// Transient failure — retry later with the same proof.
    Failed(ProposerError),
    /// Proof is permanently invalid (e.g. signer not registered) — discard
    /// and re-prove on the next attempt.
    Discard(ProposerError),
    /// Read-only pre-send validation exceeded the configured validation timeout
    /// before L1 transaction submission started.
    ValidationTimedOut,
    /// Submission was cancelled before L1 transaction submission started.
    Cancelled,
}

/// Outcome of read-only pre-send validation for a completed proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidatedSubmission {
    /// A matching dispute game already exists onchain with a compatible L1 head;
    /// attach the proof to this game.
    AttachExisting {
        /// Address of the existing dispute game contract.
        game_address: Address,
    },
    /// No matching dispute game exists onchain yet; create a new game with the
    /// fetched initialization bond and lookup key.
    CreateNew {
        /// Required ETH bond for creating the dispute game.
        init_bond: U256,
        /// Factory UUID lookup key used to resolve the created game address.
        key: GameLookupKey,
    },
}

/// Validates a TEE proof against the canonical chain and submits it to L1.
#[derive(Clone)]
pub struct ProofSubmitter {
    output_proposer: Arc<dyn OutputProposer>,
    rollup_client: Arc<dyn RollupProvider>,
    factory_client: Arc<dyn DisputeGameFactoryClient>,
    verifier_client: Arc<dyn AggregateVerifierClient>,
    intervals: Arc<IntervalResolver>,
    game_type: u32,
    output_fetch_concurrency: usize,
    validation_timeout: Option<Duration>,
}

impl std::fmt::Debug for ProofSubmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProofSubmitter")
            .field("game_type", &self.game_type)
            .field("output_fetch_concurrency", &self.output_fetch_concurrency)
            .field("validation_timeout", &self.validation_timeout)
            .finish_non_exhaustive()
    }
}

impl ProofSubmitter {
    /// Creates a new proof submitter.
    pub fn new(
        output_proposer: Arc<dyn OutputProposer>,
        rollup_client: Arc<dyn RollupProvider>,
        factory_client: Arc<dyn DisputeGameFactoryClient>,
        verifier_client: Arc<dyn AggregateVerifierClient>,
        intervals: Arc<IntervalResolver>,
        config: &DriverConfig,
    ) -> Self {
        Self {
            output_proposer,
            rollup_client,
            factory_client,
            verifier_client,
            intervals,
            game_type: config.game_type,
            output_fetch_concurrency: config.recovery_scan_concurrency,
            validation_timeout: config.submit_timeout,
        }
    }

    /// Returns the configured timeout for read-only pre-send validation.
    pub const fn validation_timeout(&self) -> Option<Duration> {
        self.validation_timeout
    }

    /// Validates the completed proof and submits it to L1 as a dispute game,
    /// honouring `cancel` and the configured validation timeout during
    /// read-only pre-send validation (including `initBonds` lookup) and during
    /// read-only `GameAlreadyExists` race recovery before attaching a proof.
    ///
    /// Post-submit `lookup_recent_game` also honours `cancel` so shutdown is
    /// not delayed waiting on read retries for a game that was already created.
    /// Once an L1 transaction (`propose_output` or `verify_proposal_proof`) is
    /// initiated, it runs to completion without being preempted by the
    /// validation timeout or `cancel`; L1 transactions are bounded by the
    /// transaction manager's `tx_send_timeout` and contract reads by the L1 RPC
    /// client's `rpc_timeout`.
    ///
    /// Returns the next recovered state when the proof was submitted or
    /// attached and the game address is known. Any other outcome — including
    /// RPC failures, root mismatches, invalid signers, or contract-level
    /// rejections — is mapped to a [`SubmitAction`] variant that tells the
    /// pipeline how to react.
    pub async fn submit(
        &self,
        aggregate_proposal: &Proposal,
        intermediate_roots: &[B256],
        starting_block_number: u64,
        target_block: u64,
        parent_address: Address,
        cancel: &CancellationToken,
    ) -> Result<RecoveredState, SubmitAction> {
        let validated = self
            .run_bounded_read(
                cancel,
                self.validate(
                    aggregate_proposal,
                    intermediate_roots,
                    starting_block_number,
                    target_block,
                    parent_address,
                ),
            )
            .await?;

        self.execute(
            validated,
            aggregate_proposal,
            intermediate_roots,
            target_block,
            parent_address,
            cancel,
        )
        .await
    }

    async fn run_bounded_read<T>(
        &self,
        cancel: &CancellationToken,
        fut: impl std::future::Future<Output = Result<T, SubmitAction>>,
    ) -> Result<T, SubmitAction> {
        if cancel.is_cancelled() {
            return Err(SubmitAction::Cancelled);
        }
        cancel
            .run_until_cancelled(async {
                match self.validation_timeout {
                    Some(timeout) => tokio::time::timeout(timeout, fut)
                        .await
                        .unwrap_or(Err(SubmitAction::ValidationTimedOut)),
                    None => fut.await,
                }
            })
            .await
            .unwrap_or(Err(SubmitAction::Cancelled))
    }

    async fn validate(
        &self,
        aggregate_proposal: &Proposal,
        intermediate_roots: &[B256],
        starting_block_number: u64,
        target_block: u64,
        parent_address: Address,
    ) -> Result<ValidatedSubmission, SubmitAction> {
        // JIT validation: check that the proved output root still matches canonical.
        let canonical_output = self
            .rollup_client
            .fresh_output_at_block(target_block)
            .await
            .map_err(|e| SubmitAction::Failed(ProposerError::Rpc(e)))?;

        if aggregate_proposal.output_root != canonical_output.output_root {
            warn!(
                proposal_root = ?aggregate_proposal.output_root,
                canonical_root = ?canonical_output.output_root,
                target_block,
                "Proposal output root does not match canonical chain at submit time"
            );
            return Err(SubmitAction::RootMismatch);
        }

        // The intervals are a function of the starting block, not of process
        // config: the verifier switches cadence at the Denim activation block.
        let intervals = self
            .intervals
            .for_starting_block(starting_block_number)
            .await
            .map_err(SubmitAction::Failed)?;
        if starting_block_number.checked_add(intervals.block_interval.get()) != Some(target_block) {
            return Err(SubmitAction::Failed(ProposerError::Internal(format!(
                "target_block {target_block} is not {} blocks after starting block \
                 {starting_block_number}",
                intervals.block_interval
            ))));
        }

        // The game commits the signed roots as is, one per intermediate checkpoint.
        let intermediate_blocks = intervals
            .intermediate_block_numbers(starting_block_number)
            .map_err(SubmitAction::Failed)?;
        if intermediate_roots.len() != intermediate_blocks.len() {
            return Err(SubmitAction::Discard(ProposerError::Internal(format!(
                "proof signed {} intermediate root(s), the game needs {}",
                intermediate_roots.len(),
                intermediate_blocks.len()
            ))));
        }

        let rollup_client = Arc::clone(&self.rollup_client);
        let target_root = canonical_output.output_root;
        let canonical_roots = stream::iter(intermediate_blocks.iter().copied())
            .map(|block| {
                let rollup_client = Arc::clone(&rollup_client);
                async move {
                    if block == target_block {
                        Ok(target_root)
                    } else {
                        rollup_client
                            .fresh_output_at_block(block)
                            .await
                            .map(|out| out.output_root)
                            .map_err(|error| SubmitAction::Failed(ProposerError::Rpc(error)))
                    }
                }
            })
            .buffered(self.output_fetch_concurrency.max(1))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;

        for ((block, proposal_root), canonical_root) in intermediate_blocks
            .iter()
            .copied()
            .zip(intermediate_roots.iter().copied())
            .zip(canonical_roots)
        {
            if proposal_root != canonical_root {
                warn!(
                    intermediate_block = block,
                    proposal_root = ?proposal_root,
                    canonical_root = ?canonical_root,
                    target_block,
                    "Intermediate output root does not match canonical chain at submit time"
                );
                return Err(SubmitAction::RootMismatch);
            }
        }

        let key = game_lookup_key(
            starting_block_number,
            parent_address,
            intervals.block_interval.get(),
            intervals.intermediate_block_interval.get(),
            intermediate_roots,
        )
        .map_err(|e| SubmitAction::Failed(ProposerError::Config(e.to_string())))?;
        let existing_game = self
            .factory_client
            .games(self.game_type, key.root_claim, key.extra_data.clone())
            .await
            .map_err(|e| {
                SubmitAction::Failed(ProposerError::Contract(format!(
                    "matching game lookup failed: {e}"
                )))
            })?;

        if existing_game != Address::ZERO {
            self.verify_existing_game_l1_head(existing_game, aggregate_proposal, target_block)
                .await?;
            return Ok(ValidatedSubmission::AttachExisting { game_address: existing_game });
        }

        // Read init_bonds here so every pre-send read RPC shares the same
        // cancellation and validation_timeout boundary.
        let init_bond = self.factory_client.init_bonds(self.game_type).await.map_err(|e| {
            SubmitAction::Failed(ProposerError::Contract(format!("init_bonds failed: {e}")))
        })?;

        Ok(ValidatedSubmission::CreateNew { init_bond, key })
    }

    async fn execute(
        &self,
        validated: ValidatedSubmission,
        aggregate_proposal: &Proposal,
        intermediate_roots: &[B256],
        target_block: u64,
        parent_address: Address,
        cancel: &CancellationToken,
    ) -> Result<RecoveredState, SubmitAction> {
        if cancel.is_cancelled() {
            return Err(SubmitAction::Cancelled);
        }
        let (init_bond, key) = match validated {
            ValidatedSubmission::AttachExisting { game_address } => {
                return self
                    .submit_existing_game_proof(game_address, aggregate_proposal, target_block)
                    .await;
            }
            ValidatedSubmission::CreateNew { init_bond, key } => (init_bond, key),
        };

        info!(
            target_block,
            output_root = ?aggregate_proposal.output_root,
            parent_address = %parent_address,
            intermediate_roots_count = intermediate_roots.len(),
            init_bond = %init_bond,
            "Proposing output (creating dispute game)"
        );

        let mut propose_timer = base_metrics::timed!(Metrics::proposal_l1_tx_duration_seconds());
        let propose_result = self
            .output_proposer
            .propose_output(aggregate_proposal, parent_address, intermediate_roots, init_bond)
            .await;

        match propose_result {
            Ok(()) => {
                drop(propose_timer);
                info!(target_block, "Dispute game created successfully");
                Metrics::l2_output_proposals_total().increment(1);
                if cancel.is_cancelled() {
                    return Err(SubmitAction::Cancelled);
                }
                let game_address = cancel
                    .run_until_cancelled(self.lookup_recent_game(
                        key.root_claim,
                        &key.extra_data,
                        key.target_block,
                    ))
                    .await
                    .unwrap_or(Err(SubmitAction::Cancelled))?;
                Ok(RecoveredState {
                    parent_address: game_address,
                    output_root: aggregate_proposal.output_root,
                    l2_block_number: target_block,
                })
            }
            Err(ProposerError::Submission(ProofSubmissionError::GameAlreadyExists)) => {
                drop(propose_timer);
                info!(target_block, "Game already exists, checking fresh state from chain");
                let raced_game = self
                    .run_bounded_read(cancel, async {
                        let raced_game = self
                            .lookup_recent_game(key.root_claim, &key.extra_data, key.target_block)
                            .await?;
                        self.verify_existing_game_l1_head(
                            raced_game,
                            aggregate_proposal,
                            target_block,
                        )
                        .await?;
                        Ok(raced_game)
                    })
                    .await?;
                if cancel.is_cancelled() {
                    return Err(SubmitAction::Cancelled);
                }
                self.submit_existing_game_proof(raced_game, aggregate_proposal, target_block).await
            }
            Err(e) => {
                propose_timer.disarm();
                Err(Self::submission_error_action(e, target_block, None))
            }
        }
    }

    async fn lookup_recent_game(
        &self,
        output_root: B256,
        extra_data: &Bytes,
        target_block: u64,
    ) -> Result<Address, SubmitAction> {
        for attempt in 1..=RECENT_GAME_LOOKUP_MAX_ATTEMPTS {
            match self.factory_client.games(self.game_type, output_root, extra_data.clone()).await {
                Ok(game_address) if game_address != Address::ZERO => {
                    if attempt > 1 {
                        info!(
                            target_block,
                            output_root = ?output_root,
                            game_address = %game_address,
                            attempt,
                            "Dispute game found by UUID lookup after retry"
                        );
                    }
                    return Ok(game_address);
                }
                Ok(_) => {
                    if attempt == RECENT_GAME_LOOKUP_MAX_ATTEMPTS {
                        info!(
                            target_block,
                            output_root = ?output_root,
                            "Dispute game not found by UUID lookup after retries"
                        );
                        return Err(SubmitAction::GameAlreadyExists);
                    }
                    debug!(
                        target_block,
                        output_root = ?output_root,
                        attempt,
                        max_attempts = RECENT_GAME_LOOKUP_MAX_ATTEMPTS,
                        "Dispute game not found by UUID lookup, retrying"
                    );
                }
                Err(error) => {
                    if attempt == RECENT_GAME_LOOKUP_MAX_ATTEMPTS {
                        return Err(SubmitAction::Failed(ProposerError::Contract(format!(
                            "matching game lookup failed: {error}"
                        ))));
                    }
                    warn!(
                        target_block,
                        output_root = ?output_root,
                        attempt,
                        max_attempts = RECENT_GAME_LOOKUP_MAX_ATTEMPTS,
                        error = %error,
                        "Dispute game UUID lookup failed, retrying"
                    );
                }
            }

            tokio::time::sleep(RECENT_GAME_LOOKUP_RETRY_DELAY).await;
        }

        Err(SubmitAction::GameAlreadyExists)
    }

    async fn verify_existing_game_l1_head(
        &self,
        game_address: Address,
        aggregate_proposal: &Proposal,
        target_block: u64,
    ) -> Result<(), SubmitAction> {
        let game_l1_head = self.verifier_client.l1_head(game_address).await.map_err(|e| {
            SubmitAction::Failed(ProposerError::Contract(format!(
                "l1Head lookup failed for game {game_address}: {e}"
            )))
        })?;
        if game_l1_head != aggregate_proposal.l1_origin_hash {
            info!(
                target_block,
                game_address = %game_address,
                game_l1_head = ?game_l1_head,
                proof_l1_origin = ?aggregate_proposal.l1_origin_hash,
                "Existing dispute game uses a different L1 head, recovering chain state"
            );
            return Err(SubmitAction::GameAlreadyExists);
        }
        Ok(())
    }

    async fn submit_existing_game_proof(
        &self,
        game_address: Address,
        aggregate_proposal: &Proposal,
        target_block: u64,
    ) -> Result<RecoveredState, SubmitAction> {
        info!(
            target_block,
            game_address = %game_address,
            output_root = ?aggregate_proposal.output_root,
            "Attaching TEE proof to existing dispute game"
        );

        let mut attach_timer = base_metrics::timed!(Metrics::proposal_l1_tx_duration_seconds());
        match self.output_proposer.verify_proposal_proof(game_address, aggregate_proposal).await {
            Ok(()) => {
                drop(attach_timer);
                info!(target_block, game_address = %game_address, "TEE proof attached successfully");
                Metrics::l2_output_proposals_total().increment(1);
            }
            Err(ProposerError::Submission(ProofSubmissionError::ProofAlreadyVerified)) => {
                drop(attach_timer);
                info!(
                    target_block,
                    game_address = %game_address,
                    "TEE proof was attached by another submitter"
                );
            }
            Err(e) => {
                attach_timer.disarm();
                return Err(Self::submission_error_action(e, target_block, Some(game_address)));
            }
        };

        Ok(RecoveredState {
            parent_address: game_address,
            output_root: aggregate_proposal.output_root,
            l2_block_number: target_block,
        })
    }

    fn submission_error_action(
        error: ProposerError,
        target_block: u64,
        game_address: Option<Address>,
    ) -> SubmitAction {
        let discard = matches!(
            error,
            ProposerError::Submission(
                ProofSubmissionError::InvalidSigner
                    | ProofSubmissionError::L1OriginTooOld
                    | ProofSubmissionError::InvalidParentGame
            )
        );

        if discard {
            if matches!(error, ProposerError::Submission(ProofSubmissionError::InvalidSigner)) {
                Metrics::tee_signer_invalid_total().increment(1);
            }
            warn!(
                error = %error,
                target_block,
                game_address = game_address.map(tracing::field::display),
                "Proof cannot be submitted with current chain state, discarding proof to re-prove"
            );
            return SubmitAction::Discard(error);
        }

        SubmitAction::Failed(error)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, atomic::Ordering};

    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::*;
    use crate::test_utils::{
        MockAggregateVerifier, MockDisputeGameFactory, MockOutputProposer, MockRollupClient,
        test_fixed_interval_resolver, test_proposal, test_sync_status,
    };

    const TEST_GAME_TYPE: u32 = 42;
    const TEST_BLOCK_INTERVAL: u64 = 100;

    /// A proof for a game whose only intermediate checkpoint is its target block.
    fn proof_result(target_block: u64) -> (Proposal, Vec<B256>) {
        let mut aggregate_proposal = test_proposal(target_block);
        aggregate_proposal.l1_origin_hash = B256::ZERO;
        let intermediate_roots = vec![aggregate_proposal.output_root];
        (aggregate_proposal, intermediate_roots)
    }

    fn submitter(
        output_proposer: Arc<MockOutputProposer>,
        factory: impl DisputeGameFactoryClient + 'static,
        verifier: MockAggregateVerifier,
    ) -> ProofSubmitter {
        ProofSubmitter::new(
            output_proposer,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::new(factory),
            Arc::new(verifier),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig { game_type: TEST_GAME_TYPE, ..Default::default() },
        )
    }

    #[tokio::test]
    async fn submit_attaches_proof_to_existing_matching_game() {
        let game_address = Address::repeat_byte(0xAA);
        let output = Arc::new(MockOutputProposer::default());
        let submitter = submitter(
            Arc::clone(&output),
            MockDisputeGameFactory::with_uuid_game_responses([game_address]),
            MockAggregateVerifier::default(),
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(result.is_ok());
        assert_eq!(*output.created.lock().unwrap(), 0);
        assert_eq!(*output.verified.lock().unwrap(), vec![game_address]);
    }

    #[tokio::test(start_paused = true)]
    async fn submit_enforces_validation_timeout_internally() {
        let output = Arc::new(MockOutputProposer::default());
        let submitter = ProofSubmitter::new(
            Arc::clone(&output) as Arc<dyn OutputProposer>,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::new(MockDisputeGameFactory {
                games_delay: Some(Duration::from_secs(130)),
                ..Default::default()
            }),
            Arc::new(MockAggregateVerifier::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig {
                game_type: TEST_GAME_TYPE,
                submit_timeout: Some(Duration::from_secs(120)),
                ..Default::default()
            },
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(
            matches!(result, Err(SubmitAction::ValidationTimedOut)),
            "expected SubmitAction::ValidationTimedOut, got {result:?}"
        );
        assert_eq!(
            *output.created.lock().unwrap(),
            0,
            "OutputProposer must not be called when validation times out"
        );
        assert!(output.verified.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn submit_cancels_slow_validation_without_calling_output_proposer() {
        let output = Arc::new(MockOutputProposer::default());
        let submitter = ProofSubmitter::new(
            Arc::clone(&output) as Arc<dyn OutputProposer>,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::new(MockDisputeGameFactory {
                games_delay: Some(Duration::from_secs(130)),
                ..Default::default()
            }),
            Arc::new(MockAggregateVerifier::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig {
                game_type: TEST_GAME_TYPE,
                submit_timeout: Some(Duration::from_secs(120)),
                ..Default::default()
            },
        );

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            cancel_clone.cancel();
        });

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &cancel,
            )
            .await;

        assert!(
            matches!(result, Err(SubmitAction::Cancelled)),
            "expected SubmitAction::Cancelled, got {result:?}"
        );
        assert_eq!(
            *output.created.lock().unwrap(),
            0,
            "OutputProposer must not be called when validation is cancelled"
        );
        assert!(output.verified.lock().unwrap().is_empty());
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn submit_does_not_count_already_verified_attach_as_submitted() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        ::metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let game_address = Address::repeat_byte(0xAA);
                let output = Arc::new(MockOutputProposer::default());
                *output.verify_error.lock().unwrap() =
                    Some(ProposerError::Submission(ProofSubmissionError::ProofAlreadyVerified));
                let submitter = submitter(
                    Arc::clone(&output),
                    MockDisputeGameFactory::with_uuid_game_responses([game_address]),
                    MockAggregateVerifier::default(),
                );

                let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
                submitter
                    .submit(
                        &aggregate_proposal,
                        &intermediate_roots,
                        0,
                        TEST_BLOCK_INTERVAL,
                        Address::ZERO,
                        &CancellationToken::new(),
                    )
                    .await
                    .unwrap();
            });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().all(|(ck, _, _, value)| {
            ck.kind() != MetricKind::Counter
                || ck.key().name() != "base_proposer.l2_output_proposals_total"
                || !matches!(value, DebugValue::Counter(value) if *value > 0)
        }));
    }

    #[tokio::test]
    async fn submit_validates_multiple_intermediate_roots() {
        let game_address = Address::repeat_byte(0xAA);
        let output = Arc::new(MockOutputProposer::default());
        let submitter = ProofSubmitter::new(
            output,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::new(MockDisputeGameFactory::with_uuid_game_responses([game_address])),
            Arc::new(MockAggregateVerifier::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, 25),
            &DriverConfig {
                game_type: TEST_GAME_TYPE,
                recovery_scan_concurrency: 2,
                ..Default::default()
            },
        );

        let (aggregate_proposal, _) = proof_result(TEST_BLOCK_INTERVAL);
        let intermediate_roots: Vec<B256> =
            [25, 50, 75, 100].map(|block| test_proposal(block).output_root).to_vec();
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn submit_attaches_proof_after_game_already_exists_race() {
        let game_address = Address::repeat_byte(0xAA);
        let output = Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
            ProofSubmissionError::GameAlreadyExists,
        )));
        let submitter = submitter(
            Arc::clone(&output),
            MockDisputeGameFactory::with_uuid_game_responses([Address::ZERO, game_address]),
            MockAggregateVerifier::default(),
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(result.is_ok());
        assert_eq!(*output.created.lock().unwrap(), 1);
        assert_eq!(*output.verified.lock().unwrap(), vec![game_address]);
    }

    #[tokio::test(start_paused = true)]
    async fn submit_retries_created_game_lookup() {
        let game_address = Address::repeat_byte(0xAA);
        let output = Arc::new(MockOutputProposer::default());
        let submitter = submitter(
            Arc::clone(&output),
            MockDisputeGameFactory::with_uuid_game_responses([
                Address::ZERO,
                Address::ZERO,
                game_address,
            ]),
            MockAggregateVerifier::default(),
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        let recovered = result.unwrap();
        assert_eq!(recovered.parent_address, game_address);
        assert_eq!(recovered.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(*output.created.lock().unwrap(), 1);
        assert!(output.verified.lock().unwrap().is_empty());
    }

    /// The caller's target block must agree with the interval the verifier will
    /// apply to the game's starting block. Across the cadence boundary a cursor
    /// built from a stale interval would otherwise commit an under-sized range.
    #[tokio::test]
    async fn submit_rejects_target_block_that_contradicts_resolved_interval() {
        let output = Arc::new(MockOutputProposer::default());
        let submitter = submitter(
            Arc::clone(&output),
            MockDisputeGameFactory::default(),
            MockAggregateVerifier::default(),
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                25,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(matches!(
            result,
            Err(SubmitAction::Failed(ref error))
                if error.to_string().contains("is not 100 blocks after starting block 25")
        ));
        assert_eq!(*output.created.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn submit_discards_proof_with_wrong_intermediate_root_count() {
        let output = Arc::new(MockOutputProposer::default());
        let submitter = submitter(
            Arc::clone(&output),
            MockDisputeGameFactory::default(),
            MockAggregateVerifier::default(),
        );

        let (aggregate_proposal, _) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &[],
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(matches!(
            result,
            Err(SubmitAction::Discard(ref error))
                if error.to_string().contains("proof signed 0 intermediate root(s), the game needs 1")
        ));
        assert_eq!(*output.created.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn submit_discards_invalid_parent_game_create_error() {
        let output = Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
            ProofSubmissionError::InvalidParentGame,
        )));
        let submitter = submitter(
            Arc::clone(&output),
            MockDisputeGameFactory::default(),
            MockAggregateVerifier::default(),
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(matches!(
            result,
            Err(SubmitAction::Discard(ref error))
                if error.metric_label() == "invalid_parent_game"
        ));
        assert_eq!(*output.created.lock().unwrap(), 1);
        assert!(output.verified.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn submit_recovers_when_existing_game_l1_head_mismatches() {
        let game_address = Address::repeat_byte(0xAA);
        let verifier =
            MockAggregateVerifier { l1_head: B256::repeat_byte(0xCC), ..Default::default() };
        let output = Arc::new(MockOutputProposer::default());
        let submitter = submitter(
            Arc::clone(&output),
            MockDisputeGameFactory::with_uuid_game_responses([game_address]),
            verifier,
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(matches!(result, Err(SubmitAction::GameAlreadyExists)));
        assert_eq!(*output.created.lock().unwrap(), 0);
        assert!(output.verified.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn submit_handles_existing_game_attach_error() {
        for (error, expected_discard_label) in [
            (ProposerError::Submission(ProofSubmissionError::ProofAlreadyVerified), None),
            (
                ProposerError::Submission(ProofSubmissionError::L1OriginTooOld),
                Some("l1_origin_too_old"),
            ),
            (
                ProposerError::Submission(ProofSubmissionError::InvalidParentGame),
                Some("invalid_parent_game"),
            ),
            (
                ProposerError::Submission(ProofSubmissionError::InvalidSigner),
                Some("invalid_signer"),
            ),
        ] {
            let game_address = Address::repeat_byte(0xAA);
            let output = Arc::new(MockOutputProposer::default());
            *output.verify_error.lock().unwrap() = Some(error);
            let submitter = submitter(
                Arc::clone(&output),
                MockDisputeGameFactory::with_uuid_game_responses([game_address]),
                MockAggregateVerifier::default(),
            );

            let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
            let result = submitter
                .submit(
                    &aggregate_proposal,
                    &intermediate_roots,
                    0,
                    TEST_BLOCK_INTERVAL,
                    Address::ZERO,
                    &CancellationToken::new(),
                )
                .await;

            match expected_discard_label {
                None => assert!(result.is_ok()),
                Some(label) => assert!(
                    matches!(result, Err(SubmitAction::Discard(ref error)) if error.metric_label() == label)
                ),
            }
            assert_eq!(*output.created.lock().unwrap(), 0);
            assert_eq!(*output.verified.lock().unwrap(), vec![game_address]);
        }
    }

    #[tokio::test]
    async fn submit_recovers_when_created_game_lookup_misses() {
        let output = Arc::new(MockOutputProposer::default());
        let submitter = submitter(
            Arc::clone(&output),
            MockDisputeGameFactory::default(),
            MockAggregateVerifier::default(),
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(matches!(result, Err(SubmitAction::GameAlreadyExists)));
        assert_eq!(*output.created.lock().unwrap(), 1);
        assert!(output.verified.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn submit_cancels_game_already_exists_fallback_without_launching_second_l1_tx() {
        let game_address = Address::repeat_byte(0xAA);
        let output = Arc::new(MockOutputProposer {
            create_error: Mutex::new(Some(ProposerError::Submission(
                ProofSubmissionError::GameAlreadyExists,
            ))),
            propose_delay: Some(Duration::from_secs(5)),
            ..Default::default()
        });
        let factory = Arc::new(MockDisputeGameFactory::with_uuid_game_responses([
            Address::ZERO,
            game_address,
        ]));
        let submitter = ProofSubmitter::new(
            Arc::clone(&output) as Arc<dyn OutputProposer>,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            Arc::new(MockAggregateVerifier::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig {
                game_type: TEST_GAME_TYPE,
                submit_timeout: Some(Duration::from_secs(120)),
                ..Default::default()
            },
        );

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            cancel_clone.cancel();
        });

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &cancel,
            )
            .await;

        assert!(
            matches!(result, Err(SubmitAction::Cancelled)),
            "expected SubmitAction::Cancelled, got {result:?}"
        );
        assert_eq!(*output.created.lock().unwrap(), 1);
        assert!(
            output.verified.lock().unwrap().is_empty(),
            "cancelled proposer must not launch verify_proposal_proof after GameAlreadyExists"
        );
        assert_eq!(
            factory.games_calls.load(Ordering::SeqCst),
            1,
            "cancelled proposer must skip post-race lookup_recent_game"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn submit_bounds_game_already_exists_fallback_reads_with_validation_timeout() {
        let game_address = Address::repeat_byte(0xAA);
        let output = Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
            ProofSubmissionError::GameAlreadyExists,
        )));
        let factory = MockDisputeGameFactory {
            games_delays: Mutex::new([Duration::ZERO, Duration::from_secs(130)].into()),
            ..MockDisputeGameFactory::with_uuid_game_responses([Address::ZERO, game_address])
        };
        let submitter = ProofSubmitter::new(
            Arc::clone(&output) as Arc<dyn OutputProposer>,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::new(factory),
            Arc::new(MockAggregateVerifier::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig {
                game_type: TEST_GAME_TYPE,
                submit_timeout: Some(Duration::from_secs(120)),
                ..Default::default()
            },
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(
            matches!(result, Err(SubmitAction::ValidationTimedOut)),
            "expected SubmitAction::ValidationTimedOut on slow post-race lookup, got {result:?}"
        );
        assert!(output.verified.lock().unwrap().is_empty());

        // Also verify slow verify_existing_game_l1_head on the race path is bounded.
        let output = Arc::new(MockOutputProposer::with_create_error(ProposerError::Submission(
            ProofSubmissionError::GameAlreadyExists,
        )));
        let submitter = ProofSubmitter::new(
            Arc::clone(&output) as Arc<dyn OutputProposer>,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::new(MockDisputeGameFactory::with_uuid_game_responses([
                Address::ZERO,
                game_address,
            ])),
            Arc::new(MockAggregateVerifier {
                l1_head_delay: Some(Duration::from_secs(130)),
                ..Default::default()
            }),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig {
                game_type: TEST_GAME_TYPE,
                submit_timeout: Some(Duration::from_secs(120)),
                ..Default::default()
            },
        );
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(result, Err(SubmitAction::ValidationTimedOut)),
            "expected SubmitAction::ValidationTimedOut on slow post-race l1Head check, got {result:?}"
        );
        assert!(output.verified.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn submit_cancels_post_propose_game_lookup_when_cancelled() {
        let game_address = Address::repeat_byte(0xAA);
        let output = Arc::new(MockOutputProposer::default());
        let factory = MockDisputeGameFactory {
            games_delays: Mutex::new([Duration::ZERO, Duration::from_secs(130)].into()),
            ..MockDisputeGameFactory::with_uuid_game_responses([Address::ZERO, game_address])
        };
        let submitter = submitter(Arc::clone(&output), factory, MockAggregateVerifier::default());

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            cancel_clone.cancel();
        });

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &cancel,
            )
            .await;

        assert!(
            matches!(result, Err(SubmitAction::Cancelled)),
            "expected SubmitAction::Cancelled during slow post-propose lookup, got {result:?}"
        );
        assert_eq!(*output.created.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn submit_bounds_slow_init_bonds_with_validation_timeout() {
        let output = Arc::new(MockOutputProposer::default());
        let factory = MockDisputeGameFactory {
            init_bonds_delay: Some(Duration::from_secs(130)),
            ..MockDisputeGameFactory::with_uuid_game_responses([
                Address::ZERO,
                Address::repeat_byte(0xAA),
            ])
        };
        let submitter = ProofSubmitter::new(
            Arc::clone(&output) as Arc<dyn OutputProposer>,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::new(factory),
            Arc::new(MockAggregateVerifier::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig {
                game_type: TEST_GAME_TYPE,
                submit_timeout: Some(Duration::from_secs(120)),
                ..Default::default()
            },
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(
            matches!(result, Err(SubmitAction::ValidationTimedOut)),
            "expected SubmitAction::ValidationTimedOut on slow init_bonds, got {result:?}"
        );
        assert_eq!(*output.created.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn submit_cancels_slow_init_bonds_without_calling_output_proposer() {
        let output = Arc::new(MockOutputProposer::default());
        let factory = MockDisputeGameFactory {
            init_bonds_delay: Some(Duration::from_secs(130)),
            ..MockDisputeGameFactory::with_uuid_game_responses([
                Address::ZERO,
                Address::repeat_byte(0xAA),
            ])
        };
        let submitter = ProofSubmitter::new(
            Arc::clone(&output) as Arc<dyn OutputProposer>,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::new(factory),
            Arc::new(MockAggregateVerifier::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig {
                game_type: TEST_GAME_TYPE,
                submit_timeout: Some(Duration::from_secs(120)),
                ..Default::default()
            },
        );

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            cancel_clone.cancel();
        });

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &cancel,
            )
            .await;

        assert!(
            matches!(result, Err(SubmitAction::Cancelled)),
            "expected SubmitAction::Cancelled on slow init_bonds, got {result:?}"
        );
        assert_eq!(*output.created.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn submit_forwards_fresh_init_bond_and_skips_bond_read_for_existing_game() {
        let game_address = Address::repeat_byte(0xAA);
        let output = Arc::new(MockOutputProposer::default());
        let factory = Arc::new(MockDisputeGameFactory {
            init_bond: Mutex::new(U256::from(250_u64)),
            ..MockDisputeGameFactory::with_uuid_game_responses([Address::ZERO, game_address])
        });
        let submitter = ProofSubmitter::new(
            Arc::clone(&output) as Arc<dyn OutputProposer>,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            Arc::new(MockAggregateVerifier::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig { game_type: TEST_GAME_TYPE, ..Default::default() },
        );

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await
            .expect("submit should succeed");
        assert_eq!(*output.init_bonds.lock().unwrap(), vec![U256::from(250_u64)]);
        assert_eq!(factory.init_bonds_calls.load(Ordering::SeqCst), 1);

        // Attaching to an existing game does not read init_bonds.
        let attach_factory =
            Arc::new(MockDisputeGameFactory::with_uuid_game_responses([game_address]));
        let attach_output = Arc::new(MockOutputProposer::default());
        let attach_submitter = ProofSubmitter::new(
            Arc::clone(&attach_output) as Arc<dyn OutputProposer>,
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            Arc::clone(&attach_factory) as Arc<dyn DisputeGameFactoryClient>,
            Arc::new(MockAggregateVerifier::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            &DriverConfig { game_type: TEST_GAME_TYPE, ..Default::default() },
        );
        attach_submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await
            .expect("attach should succeed");
        assert_eq!(attach_factory.init_bonds_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn submit_init_bond_read_failure_sends_nothing() {
        let output = Arc::new(MockOutputProposer::default());
        let factory = MockDisputeGameFactory { init_bonds_should_fail: true, ..Default::default() };
        let submitter = submitter(Arc::clone(&output), factory, MockAggregateVerifier::default());

        let (aggregate_proposal, intermediate_roots) = proof_result(TEST_BLOCK_INTERVAL);
        let result = submitter
            .submit(
                &aggregate_proposal,
                &intermediate_roots,
                0,
                TEST_BLOCK_INTERVAL,
                Address::ZERO,
                &CancellationToken::new(),
            )
            .await;

        assert!(
            matches!(result, Err(SubmitAction::Failed(ProposerError::Contract(_)))),
            "expected Contract failure, got {result:?}"
        );
        assert_eq!(*output.created.lock().unwrap(), 0);
    }
}
