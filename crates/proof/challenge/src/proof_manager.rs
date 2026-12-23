//! Dispute-proof lifecycle management.
//!
//! [`DisputeProofManager`] owns dispute attempts from initiation
//! through proof polling, retries, TEE-to-ZK fallback, and coordination of
//! onchain dispute submission. The [`Driver`](crate::Driver) remains
//! responsible for scanning candidate games.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256};
use base_proof_contracts::AggregateVerifierClient;
use base_proof_primitives::ProofRequest as TeeProofRequest;
use base_proof_rpc::{L1Provider, L2Provider};
use base_prover_service_client::{ProofRequesterProvider, ProverServiceClientError};
use base_prover_service_protocol::{
    DeleteProofRequest, GetProofRequest, PROOF_REQUEST_CANCELLED_MESSAGE, ProofStatus,
    ProveBlockRangeRequest, ProveBlockRangeResponse, SnarkPlonkProofRequest, ZkBackend,
    ZkProofRequest, ZkVm,
};
use base_tx_manager::TxManager;
use tracing::{info, warn};

use crate::{
    Action, AttemptLimits, AttemptReporter, CandidateGame, ChallengeSubmitter, ChallengerMetrics,
    ChallengerProofAdapter, CorruptSessionDelete, DisputeAttempt, DisputeIntent, DisputeTarget,
    DropReason, Event, Need, OutputValidator, SessionReset, ZkFallback,
};

/// Backoff schedule governing a game's retry cooldown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryBackoffKind {
    /// Standard proof-retry exhaustion schedule (`30s..15m`).
    RetryExhausted,
    /// Repeated corrupt `Succeeded` ZK proof schedule (`15m..6h`).
    CorruptZk,
}

impl RetryBackoffKind {
    /// Initial and maximum backoff durations for this schedule.
    pub const fn bounds(self) -> (Duration, Duration) {
        match self {
            Self::RetryExhausted => (Duration::from_secs(30), Duration::from_secs(15 * 60)),
            Self::CorruptZk => (Duration::from_secs(15 * 60), Duration::from_secs(6 * 60 * 60)),
        }
    }

    /// Computes the capped exponential backoff duration for `backoff_count` (1-indexed).
    pub fn duration(self, backoff_count: u32) -> Duration {
        let (initial, max) = self.bounds();
        RetryBackoff::next_duration(backoff_count, initial, max)
    }
}

/// Per-game retry cooldown after exhausting proof retries or corrupt-session resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryBackoff {
    /// Schedule governing this cooldown.
    pub kind: RetryBackoffKind,
    /// Monotonic instant when the game may be probed again.
    pub retry_at: Instant,
    /// Number of consecutive backoffs recorded under `kind` for this game.
    pub backoff_count: u32,
    /// Consecutive scans that omitted this game while no probe was active.
    pub missed_scans: u32,
}

impl RetryBackoff {
    /// Computes the capped exponential backoff duration for `backoff_count` (1-indexed).
    pub fn next_duration(backoff_count: u32, initial: Duration, max: Duration) -> Duration {
        let shift = backoff_count.saturating_sub(1).min(31);
        let multiplier = 1u32 << shift;
        initial.saturating_mul(multiplier).min(max)
    }
}

/// Manages dispute attempts for invalid games.
pub struct DisputeProofManager<L2: L2Provider, P: ProofRequesterProvider> {
    /// Validates output roots and constructs TEE proof commitments.
    validator: OutputValidator<L2>,
    /// Prover-service requester used to generate and poll fault proofs.
    proof_requester: Arc<P>,
    /// L1 provider used to construct TEE proof requests.
    l1_provider: Arc<dyn L1Provider>,
    verifier_client: Arc<dyn AggregateVerifierClient>,
    /// Dispute attempts keyed by game address.
    attempts: HashMap<Address, DisputeAttempt>,
    ignored_games: HashSet<Address>,
    ignored_game_order: VecDeque<Address>,
    max_proof_duration: Duration,
    tee_submit_retry_limit: u32,
    backed_off_games: HashMap<Address, RetryBackoff>,
}

impl<L2: L2Provider, P: ProofRequesterProvider> std::fmt::Debug for DisputeProofManager<L2, P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisputeProofManager")
            .field("pending_proofs", &self.attempts.len())
            .field("tee_submit_retry_limit", &self.tee_submit_retry_limit)
            .finish_non_exhaustive()
    }
}

impl<L2: L2Provider, P: ProofRequesterProvider> DisputeProofManager<L2, P> {
    /// Maximum number of times a failed proof job will be retried before being dropped.
    pub const MAX_PROOF_RETRIES: u32 = 3;

    /// Initial cooldown after exhausting proof retries before probing a game again.
    pub const INITIAL_RETRY_BACKOFF: Duration = RetryBackoffKind::RetryExhausted.bounds().0;

    /// Maximum cooldown between retry probes after repeated exhaustion.
    pub const MAX_RETRY_BACKOFF: Duration = RetryBackoffKind::RetryExhausted.bounds().1;

    /// Initial cooldown after a ZK session still returns a corrupt `Succeeded` payload after reset.
    pub const INITIAL_CORRUPT_ZK_BACKOFF: Duration = RetryBackoffKind::CorruptZk.bounds().0;

    /// Maximum cooldown between corrupt-ZK probes after repeated corrupt `Succeeded` responses.
    pub const MAX_CORRUPT_ZK_BACKOFF: Duration = RetryBackoffKind::CorruptZk.bounds().1;

    /// Maximum number of per-game retry backoff entries retained in memory.
    pub const MAX_BACKED_OFF_GAMES: usize = 10_000;

    /// Consecutive scans a backed-off game must be absent from before its entry is pruned.
    ///
    /// Absorbs transient single-tick RPC omissions in [`GameScanner::scan`](crate::GameScanner::scan)
    /// without keeping already-resolved games in the backoff map and gauge for the full cooldown.
    pub const BACKOFF_PRUNE_MISSED_SCANS: u32 = 3;

    /// Maximum number of terminally ignored games retained to avoid rediscovery churn.
    ///
    /// Evicted games may be rediscovered by a later scan, then re-ignored after
    /// one check.
    pub const MAX_IGNORED_GAMES: usize = 10_000;

    /// Creates a proof manager from its validator, proof client, and contract clients.
    pub fn new(
        validator: OutputValidator<L2>,
        proof_requester: Arc<P>,
        l1_provider: Arc<dyn L1Provider>,
        verifier_client: Arc<dyn AggregateVerifierClient>,
        max_proof_duration: Duration,
        tee_submit_retry_limit: u32,
    ) -> Self {
        Self {
            validator,
            proof_requester,
            l1_provider,
            verifier_client,
            attempts: HashMap::new(),
            ignored_games: HashSet::new(),
            ignored_game_order: VecDeque::new(),
            max_proof_duration,
            tee_submit_retry_limit,
            backed_off_games: HashMap::new(),
        }
    }

    /// Returns whether a game is terminally ignored.
    pub fn is_ignored(&self, game_address: Address) -> bool {
        self.ignored_games.contains(&game_address)
    }

    /// Returns whether a game has an active dispute attempt.
    pub fn has_pending_proof(&self, game_address: Address) -> bool {
        self.attempts.contains_key(&game_address)
    }

    /// Returns the number of active dispute attempts.
    pub fn pending_proofs_len(&self) -> usize {
        self.attempts.len()
    }

    /// Returns the number of terminally ignored games retained in memory.
    pub fn ignored_games_len(&self) -> usize {
        self.ignored_games.len()
    }

    /// Returns whether a game is currently waiting in a retry backoff window.
    pub fn is_backed_off(&self, game_address: Address) -> bool {
        self.backed_off_games
            .get(&game_address)
            .is_some_and(|backoff| Instant::now() < backoff.retry_at)
    }

    /// Returns the number of games currently waiting in an active retry backoff window.
    pub fn backed_off_games_len(&self) -> usize {
        let now = Instant::now();
        self.backed_off_games.values().filter(|backoff| now < backoff.retry_at).count()
    }

    /// Removes backoff entries for games absent from the active scan for at least
    /// [`Self::BACKOFF_PRUNE_MISSED_SCANS`] consecutive scans while no probe is in flight.
    pub fn prune_backed_off_games(&mut self, active_games: &HashSet<Address>) {
        self.backed_off_games.retain(|game, backoff| {
            if active_games.contains(game) || self.attempts.contains_key(game) {
                backoff.missed_scans = 0;
                return true;
            }
            backoff.missed_scans = backoff.missed_scans.saturating_add(1);
            backoff.missed_scans < Self::BACKOFF_PRUNE_MISSED_SCANS
        });
    }

    /// Returns the recorded retry backoff entry for `game_address`, if any.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn retry_backoff(&self, game_address: Address) -> Option<RetryBackoff> {
        self.backed_off_games.get(&game_address).copied()
    }

    /// Expires `game_address`'s active backoff window immediately for deterministic testing.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn expire_backoff(&mut self, game_address: Address) {
        if let Some(entry) = self.backed_off_games.get_mut(&game_address) {
            entry.retry_at = Instant::now();
        }
    }

    /// Clears any retry backoff state for a game.
    pub fn clear_backoff(&mut self, game_address: Address) {
        self.backed_off_games.remove(&game_address);
    }

    /// Polls all active dispute attempts for completion or retries submission.
    pub async fn poll_pending_proofs<T: TxManager>(&mut self, submitter: &ChallengeSubmitter<T>) {
        let addresses: Vec<_> = self.attempts.keys().copied().collect();

        for game_address in addresses {
            if let Err(e) = self.poll_or_submit(game_address, submitter).await {
                warn!(
                    error = %e,
                    game = %game_address,
                    "failed to poll/submit pending proof"
                );
            }
        }
    }

    /// Attempts TEE-first proof sourcing with ZK fallback.
    ///
    /// The `intent` determines the onchain action for the ZK fallback path.
    /// TEE proofs always use `nullify()` regardless of `intent`.
    ///
    /// When `try_tee_first` is `true` and the game has a non-zero TEE prover,
    /// a synchronous TEE proof is attempted before falling back to ZK.
    #[tracing::instrument(
        name = "challenger.initiate_proof",
        skip_all,
        fields(game = %candidate.factory.proxy, intent = ?intent)
    )]
    pub async fn initiate_proof(
        &mut self,
        prover_address: Address,
        candidate: CandidateGame,
        invalid_index: u64,
        expected_root: B256,
        intent: DisputeIntent,
        try_tee_first: bool,
    ) -> eyre::Result<()> {
        let game_address = candidate.factory.proxy;

        if candidate.tee_prover != Address::ZERO && try_tee_first {
            ChallengerMetrics::tee_proof_attempts_total().increment(1);
            match self
                .build_tee_request(
                    prover_address,
                    &candidate,
                    invalid_index,
                    expected_root,
                    self.l1_provider.as_ref(),
                )
                .await
            {
                Ok(tee_request) => {
                    let zk_fallback =
                        match self.build_zk_request(prover_address, &candidate, invalid_index) {
                            Ok(request) => Some((request, intent)),
                            Err(e) => {
                                warn!(
                                    error = %e,
                                    game = %game_address,
                                    "failed to build ZK fallback request; \
                                     TEE proof will have no ZK fallback"
                                );
                                None
                            }
                        };

                    let request = ChallengerProofAdapter::tee_prove_block_range_request(
                        game_address,
                        invalid_index,
                        tee_request,
                    );
                    let mut tee_reset = SessionReset::Available;
                    match Self::prove_block_range(
                        self.proof_requester.as_ref(),
                        request,
                        &mut tee_reset,
                    )
                    .await
                    {
                        Ok(response) => {
                            info!(
                                game = %game_address,
                                session_id = %response.session_id,
                                path = "tee",
                                "TEE proof job initiated"
                            );
                            self.attempts.insert(
                                game_address,
                                DisputeAttempt::awaiting_tee(
                                    response.session_id,
                                    DisputeTarget { invalid_index, expected_root },
                                    zk_fallback
                                        .map(|(request, intent)| ZkFallback { request, intent }),
                                    self.attempt_limits_for(game_address),
                                    Instant::now(),
                                ),
                            );
                            return Ok(());
                        }
                        Err(e) => {
                            warn!(
                                error = %e,
                                game = %game_address,
                                "TEE proof request failed, falling back to ZK"
                            );
                        }
                    }
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        game = %game_address,
                        "failed to build TEE proof request, falling back to ZK"
                    );
                }
            }
            ChallengerMetrics::tee_proof_fallback_total().increment(1);
        }

        self.initiate_zk_proof(prover_address, candidate, invalid_index, expected_root, intent)
            .await
    }

    /// Requests a ZK proof and stores its session for later polling.
    pub async fn initiate_zk_proof(
        &mut self,
        prover_address: Address,
        candidate: CandidateGame,
        invalid_index: u64,
        expected_root: B256,
        intent: DisputeIntent,
    ) -> eyre::Result<()> {
        let game_address = candidate.factory.proxy;

        let proof_request = self.build_zk_request(prover_address, &candidate, invalid_index)?;
        let request = ChallengerProofAdapter::snark_plonk_prove_block_range_request(
            game_address,
            invalid_index,
            proof_request.clone(),
        );

        let mut zk_reset = SessionReset::Available;
        let prove_response =
            match Self::prove_block_range(self.proof_requester.as_ref(), request, &mut zk_reset)
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    if let Some(entry) = self.backed_off_games.get(&game_address).copied() {
                        match entry.kind {
                            RetryBackoffKind::RetryExhausted => {
                                self.record_retry_backoff(
                                    game_address,
                                    RetryBackoffKind::RetryExhausted,
                                );
                            }
                            // A failed prove_block_range paid for no SNARK proof, so re-arm at the
                            // initial corrupt-ZK interval without advancing backoff_count.
                            RetryBackoffKind::CorruptZk => {
                                self.store_retry_backoff(
                                    game_address,
                                    RetryBackoffKind::CorruptZk,
                                    entry.backoff_count,
                                    Self::INITIAL_CORRUPT_ZK_BACKOFF,
                                );
                            }
                        }
                    }
                    return Err(error.into());
                }
            };

        info!(
            game = %game_address,
            session_id = %prove_response.session_id,
            "proof job initiated"
        );

        let now = Instant::now();
        let mut attempt = DisputeAttempt::awaiting_zk(
            prove_response.session_id,
            DisputeTarget { invalid_index, expected_root },
            proof_request,
            intent,
            self.attempt_limits_for(game_address),
            now,
        );
        if zk_reset == SessionReset::Spent {
            attempt.apply(Event::ZkSessionReset, now);
        }
        self.attempts.insert(game_address, attempt);

        Ok(())
    }

    /// Submits a prove request, resetting its session once if it is retry-exhausted.
    ///
    /// The prover service refuses to requeue a failed session whose retry budget
    /// is spent, and challenger session ids are deterministic, so every later
    /// request would be refused even after the provers recover. When `reset` is
    /// still available, this spends it, inspects the session with `get_proof`, and
    /// resubmits the request once:
    ///
    /// - A failed session is deleted first with `expected_status: Failed` and the observed
    ///   `expected_generation`. A delete refused with `FAILED_PRECONDITION` means another
    ///   replica already requeued, recreated, or completed the session, so the resubmission
    ///   replays that session.
    /// - A failed session whose error is the cancellation message was cancelled by
    ///   a requester. It is neither deleted nor resubmitted, which preserves the
    ///   cancellation and returns the original refusal.
    /// - A queued, running, or succeeded session was already recovered by another
    ///   replica; the resubmission replays it without deleting it.
    /// - A missing session was already deleted; the resubmission creates it again.
    ///
    /// An inspection or delete failure also returns the original refusal.
    async fn prove_block_range(
        proof_requester: &P,
        request: ProveBlockRangeRequest,
        reset: &mut SessionReset,
    ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
        let error = match proof_requester.prove_block_range(request.clone()).await {
            Err(error) if error.is_retry_exhausted() && *reset == SessionReset::Available => error,
            result => return result,
        };
        *reset = SessionReset::Spent;
        let session_id = request.proof.session_id.clone();
        match proof_requester.get_proof(GetProofRequest { session_id: session_id.clone() }).await {
            Ok(response) if response.status == ProofStatus::Failed => {
                if response.error_message.as_deref() == Some(PROOF_REQUEST_CANCELLED_MESSAGE) {
                    info!(
                        session_id = %session_id,
                        "Retry-exhausted proof request was cancelled, not resetting it"
                    );
                    return Err(error);
                }
                match proof_requester
                    .delete_proof_request(DeleteProofRequest {
                        session_id: session_id.clone(),
                        expected_status: Some(ProofStatus::Failed),
                        expected_generation: response.generation,
                    })
                    .await
                {
                    Ok(()) => info!(
                        session_id = %session_id,
                        "Deleted retry-exhausted proof request for resubmission"
                    ),
                    Err(delete_error) if delete_error.is_failed_precondition() => info!(
                        session_id = %session_id,
                        "Retry-exhausted proof request was requeued before deletion, replaying it"
                    ),
                    Err(delete_error) => {
                        warn!(
                            session_id = %session_id,
                            error = %delete_error,
                            "Failed to delete retry-exhausted proof request"
                        );
                        return Err(error);
                    }
                }
            }
            Ok(response) => info!(
                session_id = %session_id,
                status = ?response.status,
                "Retry-exhausted proof request was already recovered, replaying it"
            ),
            Err(get_error) if get_error.is_not_found() => info!(
                session_id = %session_id,
                "Retry-exhausted proof request was already deleted, resubmitting it"
            ),
            Err(get_error) => {
                warn!(
                    session_id = %session_id,
                    error = %get_error,
                    "Failed to inspect retry-exhausted proof request"
                );
                return Err(error);
            }
        }
        proof_requester.prove_block_range(request).await
    }

    /// Deletes a corrupt or malformed `Succeeded` ZK session before reproving.
    ///
    /// Guards the delete with `expected_status: Some(ProofStatus::Succeeded)` and the observed
    /// `expected_generation` so a replacement session already queued by another replica is never
    /// deleted. `FAILED_PRECONDITION` means the corrupt row was already replaced, so the caller
    /// treats the reset as done and replays `prove_block_range`.
    async fn delete_corrupt_succeeded_session(
        proof_requester: &P,
        corrupt: &CorruptSessionDelete,
    ) -> Result<(), ProverServiceClientError> {
        match proof_requester
            .delete_proof_request(DeleteProofRequest {
                session_id: corrupt.session_id.clone(),
                expected_status: Some(ProofStatus::Succeeded),
                expected_generation: corrupt.generation,
            })
            .await
        {
            Ok(()) => {
                info!(
                    session_id = %corrupt.session_id,
                    generation = ?corrupt.generation,
                    "Deleted corrupt Succeeded ZK proof session before reproving"
                );
                Ok(())
            }
            Err(error) if error.is_failed_precondition() => {
                info!(
                    session_id = %corrupt.session_id,
                    generation = ?corrupt.generation,
                    "Corrupt Succeeded ZK proof session already replaced by another replica; replaying request"
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn build_tee_request(
        &self,
        proposer: Address,
        candidate: &CandidateGame,
        invalid_index: u64,
        expected_root: B256,
        l1_provider: &dyn L1Provider,
    ) -> eyre::Result<TeeProofRequest> {
        let start_block_number = candidate.checkpoint_start_block(invalid_index)?;
        let intermediate_block_interval = candidate.intermediate_block_interval;

        let claimed_l2_block_number = start_block_number
            .checked_add(intermediate_block_interval.get())
            .ok_or_else(|| eyre::eyre!("claimed_l2_block_number overflow"))?;

        let l1_head = candidate.l1_head;
        let (l1_header_result, output_root_result) = tokio::join!(
            l1_provider.header_by_hash(l1_head),
            self.validator.compute_output_root_with_hash(start_block_number),
        );
        let l1_head_number = l1_header_result?.number;
        let (agreed_l2_head_hash, agreed_l2_output_root) = output_root_result?;

        Ok(TeeProofRequest {
            l1_head,
            agreed_l2_head_hash,
            agreed_l2_output_root,
            claimed_l2_output_root: expected_root,
            claimed_l2_block_number,
            proposer,
            l1_head_number,
            schedule_l2_block_number: Some(candidate.info.l2_block_number),
            intermediate_block_interval,
        })
    }

    fn build_zk_request(
        &self,
        prover_address: Address,
        candidate: &CandidateGame,
        invalid_index: u64,
    ) -> eyre::Result<SnarkPlonkProofRequest> {
        let start_block_number = candidate.checkpoint_start_block(invalid_index)?;
        let intermediate_block_interval = candidate.intermediate_block_interval;

        // A dispute proves the one segment ending at the disputed root.
        Ok(SnarkPlonkProofRequest {
            proof: ZkProofRequest {
                start_block_number,
                number_of_blocks_to_prove: intermediate_block_interval.get(),
                sequence_window: None,
                l1_head: Some(candidate.l1_head),
                schedule_l2_block_number: Some(candidate.info.l2_block_number),
                intermediate_block_interval,
                zk_vm: ZkVm::Sp1,
                zk_backend: ZkBackend::Cluster,
            },
            prover_address,
        })
    }

    fn attempt_limits_for(&self, game_address: Address) -> AttemptLimits {
        let max_proof_retries = if self.backed_off_games.contains_key(&game_address) {
            0
        } else {
            Self::MAX_PROOF_RETRIES
        };
        AttemptLimits {
            max_proof_duration: self.max_proof_duration,
            tee_submit_retry_limit: self.tee_submit_retry_limit,
            max_proof_retries,
        }
    }

    fn record_retry_backoff(&mut self, game_address: Address, kind: RetryBackoffKind) {
        let (kind, backoff_count) = match self.backed_off_games.get(&game_address) {
            Some(entry) if entry.kind == kind => (kind, entry.backoff_count.saturating_add(1)),
            // Transient probe failures while in corrupt-ZK backoff keep the longer schedule
            // without escalating its count; only another corrupt payload advances the exponent.
            Some(entry) if entry.kind == RetryBackoffKind::CorruptZk => {
                (RetryBackoffKind::CorruptZk, entry.backoff_count)
            }
            _ => (kind, 1),
        };
        self.store_retry_backoff(game_address, kind, backoff_count, kind.duration(backoff_count));
    }

    fn store_retry_backoff(
        &mut self,
        game_address: Address,
        kind: RetryBackoffKind,
        backoff_count: u32,
        backoff: Duration,
    ) {
        let retry_at = Instant::now() + backoff;
        if !self.backed_off_games.contains_key(&game_address)
            && self.backed_off_games.len() >= Self::MAX_BACKED_OFF_GAMES
            && let Some((&evict_game, _)) =
                self.backed_off_games.iter().min_by_key(|(_, entry)| entry.retry_at)
        {
            self.backed_off_games.remove(&evict_game);
        }
        self.backed_off_games
            .insert(game_address, RetryBackoff { kind, retry_at, backoff_count, missed_scans: 0 });
        warn!(
            game = %game_address,
            kind = ?kind,
            backoff_count,
            backoff_secs = backoff.as_secs(),
            "dispute attempt entering retry backoff"
        );
    }

    #[tracing::instrument(
        name = "challenger.poll_or_submit",
        skip_all,
        fields(game = %game_address)
    )]
    async fn poll_or_submit<T: TxManager>(
        &mut self,
        game_address: Address,
        submitter: &ChallengeSubmitter<T>,
    ) -> eyre::Result<()> {
        let now = Instant::now();
        loop {
            let Some(attempt) = self.attempts.get_mut(&game_address) else { return Ok(()) };
            let event = match attempt.need(now) {
                Need::Idle => return Ok(()),
                Need::PollProver(session_id) => Event::ProverStatus(Box::new(
                    self.proof_requester.get_proof(GetProofRequest { session_id }).await?,
                )),
                Need::CheckChain { timeout } => {
                    if let Some(reason) = timeout {
                        AttemptReporter::retry(game_address, &reason);
                    }
                    let (status, tee_prover, zk_prover) = tokio::try_join!(
                        self.verifier_client.status(game_address),
                        self.verifier_client.tee_prover(game_address),
                        self.verifier_client.zk_prover(game_address),
                    )?;
                    Event::ChainState { status, tee_prover, zk_prover }
                }
            };
            let mut action = attempt.apply(event, now);
            loop {
                AttemptReporter::action(game_address, &action);
                let event = match action {
                    Action::Wait(_) => break,
                    Action::Submit { proof_bytes, target, intent, .. } => Event::Submitted(
                        submitter
                            .submit_dispute(
                                game_address,
                                proof_bytes,
                                target.invalid_index,
                                target.expected_root,
                                intent,
                            )
                            .await
                            .map(|_| ()),
                    ),
                    Action::DeleteCorruptSession(corrupt) => Event::CorruptSessionDeleted(
                        Self::delete_corrupt_succeeded_session(
                            self.proof_requester.as_ref(),
                            &corrupt,
                        )
                        .await
                        .map_err(Into::into),
                    ),
                    Action::Reprove(reprove) => {
                        let request = ChallengerProofAdapter::snark_plonk_prove_block_range_request(
                            game_address,
                            reprove.invalid_index,
                            reprove.request,
                        );
                        let mut reset = reprove.session_reset;
                        let result = Self::prove_block_range(
                            self.proof_requester.as_ref(),
                            request,
                            &mut reset,
                        )
                        .await;
                        if reset != reprove.session_reset {
                            attempt.apply(Event::ZkSessionReset, now);
                        }
                        Event::ReproveStarted(
                            result.map(|response| response.session_id).map_err(Into::into),
                        )
                    }
                    Action::Drop(reason) => {
                        self.attempts.remove(&game_address);
                        match reason {
                            DropReason::RetriesExhausted { .. } => self.record_retry_backoff(
                                game_address,
                                RetryBackoffKind::RetryExhausted,
                            ),
                            DropReason::ZkCorruptProof { .. } => {
                                self.record_retry_backoff(game_address, RetryBackoffKind::CorruptZk)
                            }
                            _ => {
                                self.backed_off_games.remove(&game_address);
                            }
                        }
                        return Ok(());
                    }
                    Action::Ignore(_) => {
                        self.backed_off_games.remove(&game_address);
                        self.ignore_game(game_address);
                        return Ok(());
                    }
                };
                action = attempt.apply(event, Instant::now());
            }
        }
    }

    fn ignore_game(&mut self, game_address: Address) {
        self.attempts.remove(&game_address);
        if self.ignored_games.insert(game_address) {
            self.ignored_game_order.push_back(game_address);
        }
        while self.ignored_games.len() > Self::MAX_IGNORED_GAMES {
            if let Some(game_address) = self.ignored_game_order.pop_front() {
                self.ignored_games.remove(&game_address);
            }
        }
        ChallengerMetrics::ignored_games().set(self.ignored_games.len() as f64);
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc, time::Duration};

    use super::*;
    use crate::test_utils::{
        MockAggregateVerifier, MockL1, MockL2Provider, MockZkProofProvider, addr,
    };

    type TestManager = DisputeProofManager<MockL2Provider, MockZkProofProvider>;

    #[test]
    fn ignored_games_are_bounded() {
        let mut manager = TestManager::new(
            OutputValidator::new(Arc::new(MockL2Provider::default())),
            Arc::new(MockZkProofProvider::default()),
            Arc::new(MockL1::failure("unused")),
            Arc::new(MockAggregateVerifier::new(HashMap::new())),
            Duration::from_secs(60),
            3,
        );

        for i in 0..=TestManager::MAX_IGNORED_GAMES {
            manager.ignore_game(addr(i as u64));
        }

        assert_eq!(manager.ignored_games_len(), TestManager::MAX_IGNORED_GAMES);
        assert!(!manager.is_ignored(addr(0)));
        assert!(manager.is_ignored(addr(TestManager::MAX_IGNORED_GAMES as u64)));
    }

    #[test]
    fn retry_backoff_doubles_caps_and_saturates() {
        for (count, expected_secs) in
            [(1, 30), (2, 60), (3, 120), (4, 240), (5, 480), (6, 900), (7, 900), (u32::MAX, 900)]
        {
            assert_eq!(
                RetryBackoffKind::RetryExhausted.duration(count),
                Duration::from_secs(expected_secs),
                "retry count {count}"
            );
        }
        for (count, expected_secs) in [
            (1, 15 * 60),
            (2, 30 * 60),
            (3, 60 * 60),
            (4, 2 * 60 * 60),
            (5, 4 * 60 * 60),
            (6, 6 * 60 * 60),
            (7, 6 * 60 * 60),
            (u32::MAX, 6 * 60 * 60),
        ] {
            assert_eq!(
                RetryBackoffKind::CorruptZk.duration(count),
                Duration::from_secs(expected_secs),
                "corrupt zk count {count}"
            );
        }
    }

    #[test]
    fn backed_off_games_are_bounded() {
        let mut manager = TestManager::new(
            OutputValidator::new(Arc::new(MockL2Provider::default())),
            Arc::new(MockZkProofProvider::default()),
            Arc::new(MockL1::failure("unused")),
            Arc::new(MockAggregateVerifier::new(HashMap::new())),
            Duration::from_secs(60),
            3,
        );

        for i in 0..=TestManager::MAX_BACKED_OFF_GAMES {
            manager.record_retry_backoff(addr(i as u64), RetryBackoffKind::RetryExhausted);
        }

        assert_eq!(manager.backed_off_games_len(), TestManager::MAX_BACKED_OFF_GAMES);
        assert!(manager.is_backed_off(addr(TestManager::MAX_BACKED_OFF_GAMES as u64)));
    }

    #[test]
    fn prune_backed_off_games_tolerates_transient_omissions_and_prunes_resolved_games() {
        let mut manager = TestManager::new(
            OutputValidator::new(Arc::new(MockL2Provider::default())),
            Arc::new(MockZkProofProvider::default()),
            Arc::new(MockL1::failure("unused")),
            Arc::new(MockAggregateVerifier::new(HashMap::new())),
            Duration::from_secs(60),
            3,
        );
        let game = addr(1);
        manager.record_retry_backoff(game, RetryBackoffKind::RetryExhausted);
        let empty = HashSet::new();
        let present = HashSet::from([game]);

        // Transient absences below BACKOFF_PRUNE_MISSED_SCANS keep the entry and reset on reappearance.
        for expected_misses in 1..TestManager::BACKOFF_PRUNE_MISSED_SCANS {
            manager.prune_backed_off_games(&empty);
            assert_eq!(manager.retry_backoff(game).unwrap().missed_scans, expected_misses);
            assert_eq!(manager.backed_off_games_len(), 1);
        }
        manager.prune_backed_off_games(&present);
        assert_eq!(manager.retry_backoff(game).unwrap().missed_scans, 0);

        // Sustained absence (e.g. resolved onchain) prunes the entry and clears the gauge even before retry_at.
        for _ in 0..TestManager::BACKOFF_PRUNE_MISSED_SCANS {
            manager.prune_backed_off_games(&empty);
        }
        assert!(manager.retry_backoff(game).is_none());
        assert_eq!(manager.backed_off_games_len(), 0);
    }

    #[test]
    fn retry_backoff_schedule_transitions_isolate_corrupt_zk_from_retry_exhaustion() {
        let mut manager = TestManager::new(
            OutputValidator::new(Arc::new(MockL2Provider::default())),
            Arc::new(MockZkProofProvider::default()),
            Arc::new(MockL1::failure("unused")),
            Arc::new(MockAggregateVerifier::new(HashMap::new())),
            Duration::from_secs(60),
            3,
        );
        let game = addr(9);

        // Exhaust normal retry backoff to its cap (count 6 -> 15m).
        for _ in 0..6 {
            manager.record_retry_backoff(game, RetryBackoffKind::RetryExhausted);
        }
        assert_eq!(manager.retry_backoff(game).unwrap().backoff_count, 6);
        assert_eq!(manager.retry_backoff(game).unwrap().kind, RetryBackoffKind::RetryExhausted);

        // First corrupt-ZK drop must start at count 1 (15m), not jump to 6h via the old count.
        let before_corrupt = Instant::now();
        manager.record_retry_backoff(game, RetryBackoffKind::CorruptZk);
        let corrupt = manager.retry_backoff(game).unwrap();
        assert_eq!(corrupt.kind, RetryBackoffKind::CorruptZk);
        assert_eq!(corrupt.backoff_count, 1);
        assert!(corrupt.retry_at >= before_corrupt + TestManager::INITIAL_CORRUPT_ZK_BACKOFF);
        assert!(corrupt.retry_at < before_corrupt + TestManager::INITIAL_CORRUPT_ZK_BACKOFF * 2);

        // Advance corrupt-ZK backoff to count 2 (30m).
        manager.record_retry_backoff(game, RetryBackoffKind::CorruptZk);
        assert_eq!(manager.retry_backoff(game).unwrap().backoff_count, 2);

        // A transient probe failure (RetryExhausted) while in CorruptZk backoff keeps the
        // CorruptZk schedule and current interval (30m) without escalating backoff_count.
        let before_probe_failure = Instant::now();
        manager.record_retry_backoff(game, RetryBackoffKind::RetryExhausted);
        let after_probe_failure = manager.retry_backoff(game).unwrap();
        assert_eq!(after_probe_failure.kind, RetryBackoffKind::CorruptZk);
        assert_eq!(after_probe_failure.backoff_count, 2);
        assert!(
            after_probe_failure.retry_at
                >= before_probe_failure + TestManager::INITIAL_CORRUPT_ZK_BACKOFF * 2
        );
        assert!(
            after_probe_failure.retry_at
                < before_probe_failure + TestManager::INITIAL_CORRUPT_ZK_BACKOFF * 4
        );
    }

    #[cfg(feature = "metrics")]
    mod metrics_tests {
        use std::{num::NonZeroU64, sync::Mutex};

        use alloy_primitives::Bytes;
        use base_proof_contracts::invalid_proof_selector;
        use base_proof_primitives::Proposal;
        use base_proof_submission::test_utils::SnarkReceiptFixture;
        use base_prover_service_protocol::{ProofResult, ProofStatus, TeeKind, TeeProofResult};
        use base_tx_manager::{TxManagerError, test_utils::MockTxManager};
        use metrics_util::{
            MetricKind,
            debugging::{DebugValue, DebuggingRecorder},
        };
        use tracing::Level;

        use super::*;
        use crate::test_utils::{CaptureEvents, MockGameState, MockZkProofState};

        #[test]
        fn poll_zk_invalid_proof_logs_error_counts_and_ignores_game() {
            let game = addr(42);
            let (events, _subscriber) = CaptureEvents::install();
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            metrics::with_local_recorder(&recorder, || {
                let runtime =
                    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    let mut manager = TestManager::new(
                        OutputValidator::new(Arc::new(MockL2Provider::default())),
                        Arc::new(MockZkProofProvider {
                            state: Mutex::new(MockZkProofState {
                                proof_status: ProofStatus::Succeeded,
                                proof: SnarkReceiptFixture::plonk_receipt_bytes(
                                    [0x5a, 0x09, 0x3a, 0x2f],
                                    "dead",
                                ),
                                ..Default::default()
                            }),
                        }),
                        Arc::new(MockL1::failure("unused")),
                        Arc::new(MockAggregateVerifier::new(HashMap::from([(
                            game,
                            MockGameState { tee_prover: addr(1), ..Default::default() },
                        )]))),
                        Duration::from_secs(60),
                        3,
                    );
                    manager.attempts.insert(
                        game,
                        DisputeAttempt::awaiting_zk(
                            "session".to_owned(),
                            DisputeTarget {
                                invalid_index: 7,
                                expected_root: B256::repeat_byte(0xaa),
                            },
                            SnarkPlonkProofRequest {
                                proof: ZkProofRequest {
                                    start_block_number: 0,
                                    number_of_blocks_to_prove: 1,
                                    sequence_window: None,
                                    l1_head: None,
                                    schedule_l2_block_number: None,
                                    intermediate_block_interval: NonZeroU64::MIN,
                                    zk_vm: ZkVm::Sp1,
                                    zk_backend: ZkBackend::Cluster,
                                },
                                prover_address: Address::ZERO,
                            },
                            DisputeIntent::Challenge,
                            manager.attempt_limits_for(game),
                            Instant::now(),
                        ),
                    );
                    let submitter = ChallengeSubmitter::new(MockTxManager::new(Err(
                        TxManagerError::ExecutionReverted {
                            reason: None,
                            data: Some(Bytes::from(invalid_proof_selector().to_vec())),
                        },
                    )));

                    manager.poll_pending_proofs(&submitter).await;

                    assert!(manager.is_ignored(game));
                });
            });

            let events = events.lock().unwrap();
            let errors: Vec<_> =
                events.iter().filter(|event| event.level == Level::ERROR).collect();
            assert_eq!(errors.len(), 1, "expected one ERROR event, got {events:?}");
            assert_eq!(
                errors[0].fields["message"],
                "onchain verifier rejected the ZK proof (InvalidProof); the prover \
                 likely runs a program other than the game's ZK hashes. Ignoring the \
                 game until restart; it remains unchallenged"
            );
            assert_eq!(errors[0].fields["game"], game.to_string());
            assert_eq!(errors[0].fields["invalid_index"], "7");
            let count =
                snapshotter.snapshot().into_vec().into_iter().find_map(|(key, _, _, value)| {
                    if key.kind() == MetricKind::Counter
                        && key.key().name() == "base_challenger.zk_invalid_proof_total"
                        && let DebugValue::Counter(count) = value
                    {
                        return Some(count);
                    }
                    None
                });
            assert_eq!(count, Some(1), "ZK InvalidProof must increment its counter once");
        }

        #[test]
        fn poll_corrupt_zk_proof_logs_error_emits_metrics_and_backs_off() {
            let game = addr(43);
            let (events, _subscriber) = CaptureEvents::install();
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            metrics::with_local_recorder(&recorder, || {
                let runtime =
                    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    let mut manager = TestManager::new(
                        OutputValidator::new(Arc::new(MockL2Provider::default())),
                        Arc::new(MockZkProofProvider {
                            state: Mutex::new(MockZkProofState {
                                proof_status: ProofStatus::Succeeded,
                                proof: vec![0xDE, 0xAD],
                                generation: Some(5),
                                ..Default::default()
                            }),
                        }),
                        Arc::new(MockL1::failure("unused")),
                        Arc::new(MockAggregateVerifier::new(HashMap::from([(
                            game,
                            MockGameState { tee_prover: addr(1), ..Default::default() },
                        )]))),
                        Duration::from_secs(60),
                        3,
                    );
                    manager.attempts.insert(
                        game,
                        DisputeAttempt::awaiting_zk(
                            "corrupt-session".to_owned(),
                            DisputeTarget {
                                invalid_index: 9,
                                expected_root: B256::repeat_byte(0xbb),
                            },
                            SnarkPlonkProofRequest {
                                proof: ZkProofRequest {
                                    start_block_number: 0,
                                    number_of_blocks_to_prove: 1,
                                    sequence_window: None,
                                    l1_head: None,
                                    schedule_l2_block_number: None,
                                    intermediate_block_interval: NonZeroU64::MIN,
                                    zk_vm: ZkVm::Sp1,
                                    zk_backend: ZkBackend::Cluster,
                                },
                                prover_address: Address::ZERO,
                            },
                            DisputeIntent::Challenge,
                            manager.attempt_limits_for(game),
                            Instant::now(),
                        ),
                    );
                    let submitter = ChallengeSubmitter::new(MockTxManager::with_responses(vec![]));

                    // Tick 1 detects corrupt bytes, deletes the session, and reproves.
                    manager.poll_pending_proofs(&submitter).await;
                    assert_eq!(manager.pending_proofs_len(), 1);
                    assert!(manager.retry_backoff(game).is_none());

                    // Tick 2 polls corrupt bytes again and drops into CorruptZk backoff.
                    manager.poll_pending_proofs(&submitter).await;
                    assert_eq!(manager.pending_proofs_len(), 0);
                    assert!(!manager.is_ignored(game));
                    let backoff = manager.retry_backoff(game).expect("expected corrupt-ZK backoff");
                    assert_eq!(backoff.kind, RetryBackoffKind::CorruptZk);
                    assert_eq!(backoff.backoff_count, 1);
                });
            });

            let events = events.lock().unwrap();
            let errors: Vec<_> =
                events.iter().filter(|event| event.level == Level::ERROR).collect();
            assert_eq!(errors.len(), 1, "expected one ERROR event, got {events:?}");
            assert_eq!(
                errors[0].fields["message"],
                "ZK proof still corrupt after session reset; backing off for retry"
            );
            assert_eq!(errors[0].fields["game"], game.to_string());
            assert_eq!(errors[0].fields["invalid_index"], "9");
            assert!(errors[0].fields.contains_key("session_id"));
            assert!(errors[0].fields.contains_key("error"));

            let entries = snapshotter.snapshot().into_vec();
            let counter_for = |name: &str, reason: Option<&str>| {
                entries.iter().find_map(|(key, _, _, value)| {
                    let reason_matches = reason.is_none_or(|expected| {
                        key.key().labels().any(|l| l.key() == "reason" && l.value() == expected)
                    });
                    if key.kind() == MetricKind::Counter
                        && key.key().name() == name
                        && reason_matches
                        && let DebugValue::Counter(count) = value
                    {
                        return Some(*count);
                    }
                    None
                })
            };
            assert_eq!(
                counter_for(
                    "base_challenger.proof_session_failures_total",
                    Some(ChallengerMetrics::PROOF_FAILURE_ZK_DECODE),
                ),
                Some(2),
            );
            assert_eq!(counter_for("base_challenger.proof_retries_total", None), Some(1));
            assert_eq!(counter_for("base_challenger.zk_corrupt_proof_total", None), Some(1));
            assert_eq!(counter_for("base_challenger.proof_retries_exhausted_total", None), Some(1));
        }

        #[test]
        fn poll_emits_failure_metrics() {
            let expected_root = B256::repeat_byte(0xaa);
            let bad_proposal = Proposal {
                output_root: B256::repeat_byte(0xbb),
                signature: Bytes::from_static(&[0; 65]),
                l1_origin_hash: B256::ZERO,
                l1_origin_number: 0,
                l2_block_number: 0,
                prev_output_root: B256::ZERO,
                config_hash: B256::ZERO,
                schedule_id: B256::ZERO,
            };

            for (state, max_proof_duration, expected_reason) in [
                (
                    MockZkProofState::default(),
                    Duration::ZERO,
                    ChallengerMetrics::PROOF_FAILURE_TIMEOUT,
                ),
                (
                    MockZkProofState { proof_status: ProofStatus::Failed, ..Default::default() },
                    Duration::from_secs(3600),
                    ChallengerMetrics::PROOF_FAILURE_FAILED,
                ),
                (
                    MockZkProofState {
                        proof_status: ProofStatus::Succeeded,
                        omit_result_on_success: true,
                        ..Default::default()
                    },
                    Duration::from_secs(3600),
                    ChallengerMetrics::PROOF_FAILURE_MALFORMED,
                ),
                (
                    MockZkProofState {
                        proof_status: ProofStatus::Succeeded,
                        result: Some(ProofResult::Tee(TeeProofResult {
                            intermediate_roots: vec![bad_proposal.output_root],
                            aggregate_proposal: bad_proposal,
                            tee_kind: TeeKind::AwsNitro,
                            tee_signer: Address::repeat_byte(0x11),
                        })),
                        ..Default::default()
                    },
                    Duration::from_secs(3600),
                    ChallengerMetrics::PROOF_FAILURE_TEE_VALIDATION,
                ),
            ] {
                let recorder = DebuggingRecorder::new();
                let snapshotter = recorder.snapshotter();
                metrics::with_local_recorder(&recorder, || {
                    let runtime =
                        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                    runtime.block_on(async {
                        let mut manager = TestManager::new(
                            OutputValidator::new(Arc::new(MockL2Provider::default())),
                            Arc::new(MockZkProofProvider { state: Mutex::new(state) }),
                            Arc::new(MockL1::failure("unused")),
                            Arc::new(MockAggregateVerifier::new(HashMap::from([(
                                addr(0),
                                MockGameState::default(),
                            )]))),
                            max_proof_duration,
                            3,
                        );
                        manager.attempts.insert(
                            addr(0),
                            DisputeAttempt::awaiting_tee(
                                "session".to_owned(),
                                DisputeTarget { invalid_index: 0, expected_root },
                                None,
                                manager.attempt_limits_for(addr(0)),
                                Instant::now() - Duration::from_secs(1),
                            ),
                        );
                        let submitter =
                            ChallengeSubmitter::new(MockTxManager::with_responses(vec![]));
                        manager.poll_pending_proofs(&submitter).await;
                    });
                });
                let count =
                    snapshotter.snapshot().into_vec().into_iter().find_map(|(key, _, _, value)| {
                        if key.kind() == MetricKind::Counter
                            && key.key().name() == "base_challenger.proof_session_failures_total"
                            && key.key().labels().any(|label| {
                                label.key() == "reason" && label.value() == expected_reason
                            })
                            && let DebugValue::Counter(count) = value
                        {
                            return Some(count);
                        }
                        None
                    });
                assert_eq!(count, Some(1), "{expected_reason}");
            }
        }
    }
}
