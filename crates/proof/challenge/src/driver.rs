//! Main driver loop for the challenger service.
//!
//! The [`Driver`] schedules game scanning, output validation, proof lifecycle
//! work, bond discovery, and anchor maintenance.

use std::{collections::HashSet, sync::Arc, time::Duration};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::Address;
use base_proof_contracts::AggregateVerifierClient;
use base_proof_rpc::{L1Provider, L2Provider};
use base_prover_service_client::ProofRequesterProvider;
use base_runtime::TokioRuntime;
use base_tx_manager::TxManager;
use tokio::select;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::{
    AnchorUpdater, BondManager, CandidateGame, ChallengeSubmitter, ChallengerMetrics,
    DisputeIntent, DisputeProofManager, DisputeTarget, GameCategory, GameScanner,
    IntermediateValidationParams, OutputValidator, ValidatorError,
};

/// Dependencies and runtime settings injected into the [`Driver`].
pub struct DriverComponents<L2: L2Provider, P: ProofRequesterProvider, T: TxManager> {
    /// Scans for new dispute games on L1.
    pub scanner: GameScanner,
    /// Validates L2 output roots against the local node.
    pub validator: OutputValidator<L2>,
    /// Prover-service requester used to generate and poll ZK fault proofs.
    pub proof_requester: Arc<P>,
    /// Submits challenge transactions to L1.
    pub submitter: ChallengeSubmitter<T>,
    /// L1 provider used to construct TEE proof requests.
    pub l1_provider: Arc<dyn L1Provider>,
    /// Client for the aggregate verifier contract.
    pub verifier_client: Arc<dyn AggregateVerifierClient>,
    /// Bond lifecycle manager (optional; enabled when claim addresses are configured).
    pub bond_manager: Option<BondManager<TokioRuntime>>,
    /// Best-effort anchor state updater.
    pub anchor_updater: AnchorUpdater,
    /// How often the driver polls for new games.
    pub poll_interval: Duration,
    /// Maximum wall-clock time to wait for a ZK prover session before treating it as failed.
    pub max_proof_duration: Duration,
    /// Retryable TEE submission failures to tolerate before falling back to ZK.
    pub tee_submit_retry_limit: u32,
    /// Cancellation token for graceful shutdown.
    pub cancel: CancellationToken,
}

impl<L2: L2Provider, P: ProofRequesterProvider, T: TxManager> std::fmt::Debug
    for DriverComponents<L2, P, T>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriverComponents").finish_non_exhaustive()
    }
}

/// Orchestrates challenger scan, validation, proof, bond, and anchor work.
pub struct Driver<L2, P, T>
where
    L2: L2Provider,
    P: ProofRequesterProvider,
    T: TxManager,
{
    /// Scans for new dispute games on L1.
    pub scanner: GameScanner,
    /// Submits challenge transactions to L1 and bond/anchor maintenance transactions.
    pub submitter: ChallengeSubmitter<T>,
    /// Client for the aggregate verifier contract.
    pub verifier_client: Arc<dyn AggregateVerifierClient>,
    /// Validates L2 output roots against the local node.
    pub validator: OutputValidator<L2>,
    /// Manages dispute attempts, submissions, and ZK fallback.
    pub proof_manager: DisputeProofManager<L2, P>,
    /// Games whose intermediate roots all matched at L2 blocks that were finalized before
    /// validation started.
    ///
    /// Onchain roots are immutable and finalized L2 blocks cannot reorg, so these games are
    /// skipped instead of revalidated every poll. Pruned to the games returned by each scan.
    pub valid_games: HashSet<Address>,
    /// Bond lifecycle manager (optional; enabled when claim addresses are configured).
    pub bond_manager: Option<BondManager<TokioRuntime>>,
    /// Best-effort anchor state updater.
    pub anchor_updater: AnchorUpdater,
    /// Interval between polling cycles.
    pub poll_interval: Duration,
    /// Token used to signal graceful shutdown.
    pub cancel: CancellationToken,
}

impl<L2: L2Provider, P: ProofRequesterProvider, T: TxManager> std::fmt::Debug for Driver<L2, P, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Driver").finish_non_exhaustive()
    }
}

impl<L2: L2Provider, P: ProofRequesterProvider, T: TxManager> Driver<L2, P, T> {
    /// Creates a new driver with the given components.
    pub fn new(components: DriverComponents<L2, P, T>) -> Self {
        let validator = components.validator;
        Self {
            scanner: components.scanner,
            submitter: components.submitter,
            proof_manager: DisputeProofManager::new(
                validator.clone(),
                components.proof_requester,
                components.l1_provider,
                Arc::clone(&components.verifier_client),
                components.max_proof_duration,
                components.tee_submit_retry_limit,
            ),
            verifier_client: components.verifier_client,
            validator,
            valid_games: HashSet::new(),
            bond_manager: components.bond_manager,
            anchor_updater: components.anchor_updater,
            poll_interval: components.poll_interval,
            cancel: components.cancel,
        }
    }

    /// Runs the main driver loop until the cancellation token is fired.
    pub async fn run(mut self) {
        info!("challenger driver starting");
        while !self.cancel.is_cancelled() {
            if let Err(e) = self.step().await {
                warn!(error = %e, "driver step failed");
            }

            ChallengerMetrics::pending_proofs().set(self.proof_manager.pending_proofs_len() as f64);
            ChallengerMetrics::backed_off_games()
                .set(self.proof_manager.backed_off_games_len() as f64);
            ChallengerMetrics::ignored_games().set(self.proof_manager.ignored_games_len() as f64);

            select! {
                () = self.cancel.cancelled() => break,
                () = tokio::time::sleep(self.poll_interval) => {}
            }
        }
        info!("challenger driver shutting down");
    }

    /// Executes a single scan-validate-prove-submit cycle.
    #[tracing::instrument(name = "challenger.step", skip_all)]
    pub async fn step(&mut self) -> eyre::Result<()> {
        self.proof_manager.poll_pending_proofs(&self.submitter, &self.cancel).await;
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        self.anchor_updater.poll(&*self.verifier_client, &self.submitter, &self.cancel).await;
        if self.cancel.is_cancelled() {
            return Ok(());
        }

        let Some(candidates) = self.cancel.run_until_cancelled(self.scanner.scan()).await else {
            return Ok(());
        };
        let candidates = candidates?;
        let scanned_games: HashSet<Address> =
            candidates.iter().map(|candidate| candidate.factory.proxy).collect();
        self.valid_games.retain(|game| scanned_games.contains(game));
        self.proof_manager.prune_backed_off_games(&scanned_games);
        if self.cancel.is_cancelled() {
            return Ok(());
        }

        // Read before any validation so a cached verdict only covers blocks that were already
        // finalized when their roots were checked, never ones finalized on a fork mid-validation.
        let Some(finalized_header) = self
            .cancel
            .run_until_cancelled(
                self.validator.l2_provider.header_by_number(BlockNumberOrTag::Finalized),
            )
            .await
        else {
            return Ok(());
        };
        let finalized_l2_block = match finalized_header {
            Ok(header) => Some(header.number),
            Err(e) => {
                debug!(error = %e, "failed to fetch L2 finalized head; valid games will be revalidated");
                None
            }
        };

        for candidate in candidates {
            if self.cancel.is_cancelled() {
                return Ok(());
            }
            let index = candidate.index;
            let game = candidate.factory.proxy;
            if let Err(e) = self.process_candidate(candidate, finalized_l2_block).await {
                warn!(game = %game, game_index = index, error = %e, "failed to process candidate");
            }
        }

        if !self.cancel.is_cancelled()
            && let Some(bond_manager) = &mut self.bond_manager
            && self.proof_manager.pending_proofs_len() == 0
            && let Err(e) = bond_manager
                .discover_claimable_games(&*self.verifier_client, &self.submitter, &self.cancel)
                .await
        {
            warn!(error = %e, "bond discovery scan failed");
        }

        Ok(())
    }

    /// Processes a candidate game according to its [`GameCategory`].
    ///
    /// `finalized_l2_block` is the L2 finalized head read before this poll validated anything.
    async fn process_candidate(
        &mut self,
        candidate: CandidateGame,
        finalized_l2_block: Option<u64>,
    ) -> eyre::Result<()> {
        let game_address = candidate.factory.proxy;

        if self.proof_manager.is_ignored(game_address) {
            debug!(game = %game_address, "skipping ignored game");
            return Ok(());
        }

        if self.proof_manager.has_pending_proof(game_address) {
            debug!(game = %game_address, "skipping game with pending proof session");
            return Ok(());
        }

        if self.proof_manager.is_backed_off(game_address) {
            debug!(game = %game_address, "skipping game in retry backoff");
            return Ok(());
        }

        // A fraudulent ZK challenge still has to be nullified even when every root is valid.
        if !matches!(candidate.category, GameCategory::FraudulentZkChallenge { .. })
            && self.valid_games.contains(&game_address)
        {
            debug!(game = %game_address, "skipping game with finalized valid output roots");
            return Ok(());
        }

        let (intent, try_tee_first) = match candidate.category {
            GameCategory::InvalidTeeProposal => (DisputeIntent::Challenge, true),
            GameCategory::FraudulentZkChallenge { challenged_index } => {
                return self.process_fraudulent_zk_challenge(candidate, challenged_index).await;
            }
            GameCategory::InvalidZkProposal => (DisputeIntent::Nullify, false),
            GameCategory::InvalidDualProposal => (DisputeIntent::Nullify, true),
        };
        self.process_invalid_proposal(candidate, intent, try_tee_first, finalized_l2_block).await
    }

    /// Fetches intermediate roots and validates them against the local L2 node.
    ///
    /// Returns `Ok(Some(result))` when validation completes, `Ok(None)` when a block is not yet
    /// available or a transient error means the game should be skipped until the next tick, or
    /// `Err` on contract or structural validation errors (logged and retried next tick by `step`).
    async fn validate_game(
        &self,
        candidate: &CandidateGame,
    ) -> eyre::Result<Option<crate::ValidationResult>> {
        let game_address = candidate.factory.proxy;

        let intermediate_roots =
            self.verifier_client.intermediate_output_roots(game_address).await?;

        let params = IntermediateValidationParams {
            game_address,
            starting_block_number: candidate.starting_block_number,
            l2_block_number: candidate.info.l2_block_number,
            intermediate_block_interval: candidate.intermediate_block_interval,
            claimed_root: candidate.info.root_claim,
            intermediate_roots: &intermediate_roots,
        };

        match self.validator.validate_intermediate_roots(params).await {
            Ok(result) => Ok(Some(result)),
            Err(e) => match &e {
                ValidatorError::BlockNotAvailable { .. } => {
                    debug!(
                        game = %game_address,
                        error = %e,
                        "block not yet available, skipping game"
                    );
                    Ok(None)
                }
                ValidatorError::InvalidBlockRange { .. }
                | ValidatorError::UnalignedBlockSpan { .. }
                | ValidatorError::ClaimedRootMismatch { .. }
                | ValidatorError::CheckpointCountMismatch { .. }
                | ValidatorError::ArithmeticOverflow { .. } => Err(e.into()),
                ValidatorError::HeaderHashMismatch { .. }
                | ValidatorError::AccountProofFailed { .. }
                | ValidatorError::Rpc(_) => {
                    warn!(
                        game = %game_address,
                        error = %e,
                        "transient validation error, skipping game"
                    );
                    Ok(None)
                }
            },
        }
    }

    /// Validates an invalid proposal and starts its proof lifecycle.
    #[tracing::instrument(
        name = "challenger.process_invalid_proposal",
        skip_all,
        fields(game = %candidate.factory.proxy, intent = ?intent)
    )]
    async fn process_invalid_proposal(
        &mut self,
        candidate: CandidateGame,
        intent: DisputeIntent,
        try_tee_first: bool,
        finalized_l2_block: Option<u64>,
    ) -> eyre::Result<()> {
        let game_address = candidate.factory.proxy;

        let Some(validation) =
            self.cancel.run_until_cancelled(self.validate_game(&candidate)).await
        else {
            return Ok(());
        };
        let result = match validation? {
            Some(result) => result,
            None => return Ok(()),
        };

        if result.is_valid {
            debug!(game = %game_address, "game output roots are valid");
            self.proof_manager.clear_backoff(game_address);
            if finalized_l2_block
                .is_some_and(|finalized| finalized >= candidate.info.l2_block_number)
            {
                self.valid_games.insert(game_address);
            }
            return Ok(());
        }

        let invalid_index =
            u64::try_from(result.invalid_intermediate_index.ok_or_else(|| {
                eyre::eyre!("invalid result missing invalid_intermediate_index")
            })?)?;
        let expected_root = result.expected_root;

        if self.cancel.is_cancelled() {
            return Ok(());
        }

        info!(
            game = %game_address,
            invalid_index = invalid_index,
            expected_root = %expected_root,
            intent = ?intent,
            "invalid intermediate root detected, requesting proof"
        );

        let metric = match &candidate.category {
            GameCategory::InvalidTeeProposal => {
                ChallengerMetrics::invalid_tee_proposal_detected_total()
            }
            GameCategory::InvalidZkProposal => {
                ChallengerMetrics::invalid_zk_proposal_detected_total()
            }
            GameCategory::InvalidDualProposal => {
                ChallengerMetrics::invalid_dual_proposal_detected_total()
            }
            GameCategory::FraudulentZkChallenge { .. } => {
                error!(
                    category = ?candidate.category,
                    game = %game_address,
                    "unexpected category in process_invalid_proposal"
                );
                debug_assert!(
                    false,
                    "unexpected category in process_invalid_proposal: {:?}",
                    candidate.category
                );
                return Err(eyre::eyre!(
                    "unexpected category in process_invalid_proposal: {:?}",
                    candidate.category
                ));
            }
        };
        metric.increment(1);

        self.proof_manager
            .initiate_proof(
                self.submitter.sender_address(),
                candidate,
                DisputeTarget { invalid_index, expected_root },
                intent,
                try_tee_first,
                &self.cancel,
            )
            .await
    }

    /// Validates a challenged TEE root and nullifies a fraudulent ZK challenge.
    #[tracing::instrument(
        name = "challenger.process_fraudulent_zk_challenge",
        skip_all,
        fields(game = %candidate.factory.proxy, challenged_index = challenged_index)
    )]
    async fn process_fraudulent_zk_challenge(
        &mut self,
        candidate: CandidateGame,
        challenged_index: u64,
    ) -> eyre::Result<()> {
        let game_address = candidate.factory.proxy;
        let Some(validation_res) = self
            .cancel
            .run_until_cancelled(self.validate_fraudulent_challenge(&candidate, challenged_index))
            .await
        else {
            return Ok(());
        };
        let Some((on_chain_root, validation)) = validation_res? else {
            return Ok(());
        };

        if !validation.is_valid {
            debug!(
                game = %game_address,
                challenged_index = challenged_index,
                on_chain = %on_chain_root,
                expected = %validation.expected_root,
                "ZK challenge is legitimate (challenged root was wrong), skipping"
            );
            self.proof_manager.clear_backoff(game_address);
            return Ok(());
        }

        if self.cancel.is_cancelled() {
            return Ok(());
        }

        info!(
            game = %game_address,
            challenged_index = challenged_index,
            on_chain_root = %on_chain_root,
            "fraudulent ZK challenge detected, nullifying with ZK proof"
        );
        ChallengerMetrics::fraudulent_zk_challenge_detected_total().increment(1);

        self.proof_manager
            .initiate_zk_proof(
                self.submitter.sender_address(),
                candidate,
                DisputeTarget {
                    invalid_index: challenged_index,
                    expected_root: validation.expected_root,
                },
                DisputeIntent::Nullify,
                &self.cancel,
            )
            .await
    }

    /// Reads the challenged intermediate root and validates it against the local L2 node.
    async fn validate_fraudulent_challenge(
        &self,
        candidate: &CandidateGame,
        challenged_index: u64,
    ) -> eyre::Result<Option<(alloy_primitives::B256, crate::ValidationResult)>> {
        let game_address = candidate.factory.proxy;
        let on_chain_root =
            self.verifier_client.intermediate_output_root(game_address, challenged_index).await?;
        let checkpoint_block = candidate.checkpoint_start_block(challenged_index + 1)?;
        match self
            .validator
            .validate_claimed_root_at_block(game_address, checkpoint_block, on_chain_root)
            .await
        {
            Ok(result) => Ok(Some((on_chain_root, result))),
            Err(ValidatorError::BlockNotAvailable { .. }) => {
                debug!(
                    game = %game_address,
                    block = checkpoint_block,
                    "block not yet available, skipping game"
                );
                Ok(None)
            }
            Err(e) => {
                warn!(
                    game = %game_address,
                    block = checkpoint_block,
                    error = %e,
                    "output root computation failed, skipping game"
                );
                Ok(None)
            }
        }
    }
}
