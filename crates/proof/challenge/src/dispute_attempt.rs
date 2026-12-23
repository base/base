//! A dispute attempt's policy, without prover, chain, or transaction I/O.
//!
//! Drive each tick by calling `need(now)` in a loop with the same `now`. A
//! different `now` starts a new tick. For `PollProver` or `CheckChain`, perform
//! that I/O and apply its response. Transport failures end the tick without an
//! event. Execute each returned `Submit`, `DeleteCorruptSession`, or `Reprove` and apply its result
//! before calling `need` again, including any action returned by that result.
//! `Wait` continues the loop; its update is only for reporting. `Idle` ends
//! the tick. Terminal actions remove the attempt and request no further I/O.
//! Events that don't match the current phase are inert.
//! Pass the response time to `apply` for `ReproveStarted`; it starts the new
//! session's timeout without changing the tick. Other events ignore `apply`'s clock.
//! A `Reprove` says whether the ZK session's reset is still available. If
//! executing it spends the reset, apply `ZkSessionReset` before `ReproveStarted`.
//!
//! If a `Submit`, `DeleteCorruptSession`, or `Reprove` result is never applied, the next tick rechecks
//! the chain before retrying the action. An unapplied reprove spends no retry
//! and preserves any switch to ZK fallback, including its reset retry count.
//!
//! The attempt requests at most one poll and one chain check per tick. A poll
//! that obtains a proof or fails proceeds to the chain check in the same tick.
//! A queued or running prover or a completed chain check leaves the tick idle. Only a proof
//! obtained in the current tick sets `Submit.just_obtained`.

use std::time::{Duration, Instant};

use alloy_primitives::{Address, B256, Bytes};
use base_proof_contracts::GameStatus;
use base_proof_submission::KnownRevert;
use base_prover_service_protocol::{
    GetProofResponse, ProofResult, ProofStatus, SnarkPlonkProofRequest,
};
use base_tx_manager::TxManagerError;

use crate::{ChallengeSubmitError, ChallengerProofAdapter};

/// The intended onchain action for a completed proof.
///
/// A TEE proof always targets `nullify()`. A ZK proof may target either
/// `challenge()` (Path 1: challenging a wrong TEE proposal) or `nullify()`
/// (Path 2: nullifying a fraudulent ZK challenge, Path 3: nullifying a
/// wrong ZK proposal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisputeIntent {
    /// Submit via `challenge()` — challenges a TEE proof with a competing ZK proof.
    Challenge,
    /// Submit via `nullify()` — nullifies an existing proof.
    Nullify,
}

/// Retry and prover-duration limits for one dispute attempt.
#[derive(Debug, Clone, Copy)]
pub struct AttemptLimits {
    /// Maximum duration of one prover session (inclusive).
    pub max_proof_duration: Duration,
    /// Generic TEE transaction failures retried before ZK fallback.
    pub tee_submit_retry_limit: u32,
    /// Maximum proof failure count allowed when starting a reprove.
    pub max_proof_retries: u32,
}

/// The invalid intermediate root being disputed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisputeTarget {
    /// Index of the invalid intermediate root.
    pub invalid_index: u64,
    /// Correct root at that index.
    pub expected_root: B256,
}

/// A pre-built ZK fallback and its onchain action.
#[derive(Debug, Clone)]
pub struct ZkFallback {
    /// Request to start after TEE failure.
    pub request: SnarkPlonkProofRequest,
    /// Action for the ZK proof, independent of the TEE's fixed nullification.
    pub intent: DisputeIntent,
}

/// Current proof source, without mutable policy state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptProofSource {
    /// TEE attestation, always used to nullify.
    Tee,
    /// ZK proof, used to challenge or nullify.
    Zk,
}

/// A proof failure that triggers retry handling.
#[derive(Debug)]
pub enum RetryReason {
    /// The prover session exceeded its inclusive duration limit.
    Timeout {
        /// Time spent awaiting the prover.
        elapsed: Duration,
        /// Configured inclusive limit.
        limit: Duration,
    },
    /// The prover reported success without a result.
    Malformed,
    /// TEE proof validation failed.
    TeeValidation(eyre::Report),
    /// ZK proof receipt decoding failed on a `Succeeded` session.
    ZkDecode(eyre::Report),
    /// The prover reported failure.
    ProverFailed(Option<String>),
}

/// Next I/O within a tick, or an indication that the tick is idle.
#[derive(Debug)]
pub enum Need {
    /// Nothing more to do this tick.
    Idle,
    /// Poll this prover session.
    PollProver(String),
    /// Read game status and both provers; report a newly applied timeout first.
    CheckChain {
        /// Timeout applied by this call, if any.
        timeout: Option<RetryReason>,
    },
}

/// External result to apply to a dispute attempt.
#[derive(Debug)]
pub enum Event {
    /// Result of polling the current prover session.
    ProverStatus(Box<GetProofResponse>),
    /// Current onchain game state.
    ChainState {
        /// Current game status.
        status: GameStatus,
        /// Current TEE prover address.
        tee_prover: Address,
        /// Current ZK prover address.
        zk_prover: Address,
    },
    /// Result of submitting the ready proof.
    Submitted(Result<(), ChallengeSubmitError>),
    /// Result of starting the requested reprove.
    ReproveStarted(Result<String, eyre::Report>),
    /// Result of deleting a corrupt `Succeeded` ZK session before reproving.
    CorruptSessionDeleted(Result<(), eyre::Report>),
    /// The ZK session's one reset was used, either while starting the attempt
    /// or while executing a reprove. Apply it before that reprove's
    /// `ReproveStarted`. Accepted in every phase; it returns `Wait(Pending)`.
    ZkSessionReset,
}

/// Reporting data accompanying a wait; use `need` to determine the next step.
#[derive(Debug)]
pub enum AttemptUpdate {
    /// The prover is queued or running, or an event doesn't match the current phase.
    Pending,
    /// A proof was obtained.
    Ready(AttemptProofSource),
    /// A proof failed.
    NeedsRetry(RetryReason),
    /// A generic TEE submission failed and remains ready.
    TeeSubmitRetry {
        /// TEE submission retry count.
        count: u32,
        /// Configured inclusive limit.
        limit: u32,
        /// Whether a ZK fallback request exists.
        has_zk_fallback: bool,
        /// Failure returned by the external operation.
        error: ChallengeSubmitError,
    },
    /// A generic ZK submission failed and remains ready without a retry bound.
    ZkSubmitRetry(ChallengeSubmitError),
    /// A reprove started; count is the value before any fallback reset.
    ReproveStarted {
        /// Prover session identifier.
        session_id: String,
        /// Proof failure count before retry handling or its transport failure.
        retry_count: u32,
    },
    /// A reprove transport failure spent a retry; count precedes the increment.
    ReproveFailed {
        /// Failure returned by the external operation.
        error: eyre::Report,
        /// Proof failure count before retry handling or its transport failure.
        retry_count: u32,
    },
    /// A corrupt-session delete transport failure spent a retry; count precedes the increment.
    CorruptSessionDeleteFailed {
        /// Failure returned by the delete call.
        error: eyre::Report,
        /// Proof failure count before the delete failure.
        retry_count: u32,
    },
}

/// Why a dispute attempt ended without ignoring its game.
#[derive(Debug)]
pub enum DropReason {
    /// A dispute transaction succeeded.
    Disputed,
    /// The game is no longer in progress.
    GameNotInProgress(GameStatus),
    /// The chain state no longer needs this dispute.
    AlreadyResolved {
        /// Intended onchain dispute action.
        intent: DisputeIntent,
        /// Current TEE prover address.
        tee_prover: Address,
        /// Current ZK prover address.
        zk_prover: Address,
    },
    /// Submission reported that the dispute already exists.
    AlreadyResolvedRevert(KnownRevert),
    /// Proof failures exceeded the configured budget.
    RetriesExhausted {
        /// Proof failure count before retry handling or its transport failure.
        retry_count: u32,
    },
    /// TEE failure cannot fall back to ZK.
    NoZkFallback {
        /// TEE submission failure that triggered retry handling, if any.
        submission_failure: Option<TeeSubmissionFailure>,
    },
    /// A ZK proof's signer is invalid onchain.
    ZkInvalidSigner,
    /// The prover returned an undecodable or absent `Succeeded` ZK proof even after resetting the
    /// deterministic session once.
    ZkCorruptProof {
        /// Prover session id that returned the repeated corrupt response.
        session_id: String,
        /// Index of the disputed intermediate root.
        invalid_index: u64,
        /// Decode error detail, or `None` when the response omitted `result`.
        decode_error: Option<String>,
    },
}

impl DropReason {
    /// Returns whether dropping with this reason should place the game into retry backoff.
    pub const fn enters_retry_backoff(&self) -> bool {
        matches!(self, Self::RetriesExhausted { .. } | Self::ZkCorruptProof { .. })
    }
}

/// Why the game must be ignored until restart.
#[derive(Debug)]
pub enum IgnoreReason {
    /// The game's parent is invalid.
    InvalidParentGame,
    /// The L1 origin is outside the history window.
    L1OriginTooOld,
    /// The onchain verifier rejected the ZK proof.
    ZkInvalidProof {
        /// Index rejected by the verifier.
        invalid_index: u64,
    },
}

/// Why a TEE submission triggered retry handling.
#[derive(Debug)]
pub enum TeeSubmissionFailure {
    /// The TEE transaction was rejected.
    Rejected(ChallengeSubmitError),
    /// Generic transaction failures reached the limit.
    RetryLimit {
        /// TEE submission retry count.
        count: u32,
        /// Configured inclusive limit.
        limit: u32,
        /// Whether a ZK fallback request exists.
        has_zk_fallback: bool,
        /// Failure returned by the external operation.
        error: ChallengeSubmitError,
    },
}

/// Guard parameters for deleting a corrupt or malformed `Succeeded` ZK session before reproving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorruptSessionDelete {
    /// Deterministic session id that returned the corrupt `Succeeded` response.
    pub session_id: String,
    /// Observed generation on the `Succeeded` response for compare-and-delete fencing.
    pub generation: Option<u64>,
}

/// Request and reporting data for one reprove, including ZK fallback.
#[derive(Debug)]
pub struct AttemptReprove {
    /// Prover request to execute.
    pub request: SnarkPlonkProofRequest,
    /// Index of the invalid intermediate root.
    pub invalid_index: u64,
    /// Failure count before the fallback reset, matching retry-start reporting.
    pub retry_count: u32,
    /// Whether this reprove switched from TEE to ZK.
    pub fallback: bool,
    /// TEE submission failure, when retry handling began at submission.
    pub submission_failure: Option<TeeSubmissionFailure>,
    /// Whether the ZK session may still be reset while starting this reprove.
    pub session_reset: SessionReset,
}

/// Policy result; the caller performs all effects.
#[derive(Debug)]
pub enum Action {
    /// Report the update and call `need` again with this tick's `now`.
    Wait(AttemptUpdate),
    /// Submit the ready proof.
    Submit {
        /// Encoded dispute proof.
        proof_bytes: Bytes,
        /// Root and index to dispute.
        target: DisputeTarget,
        /// Onchain action.
        intent: DisputeIntent,
        /// Current proof source.
        source: AttemptProofSource,
        /// Proof was obtained in this tick, after its initial `need`.
        just_obtained: bool,
    },
    /// Delete a corrupt `Succeeded` ZK session before starting a replacement reprove.
    DeleteCorruptSession(CorruptSessionDelete),
    /// Start a new ZK prover session.
    Reprove(AttemptReprove),
    /// Remove the attempt.
    Drop(DropReason),
    /// Remove the attempt and ignore the game.
    Ignore(IgnoreReason),
}

/// TEE-specific policy state; its intent is always nullification.
#[derive(Debug)]
pub struct TeeAttempt {
    zk_fallback: Option<ZkFallback>,
    retry_count: u32,
    submit_retry_count: u32,
}

/// ZK-specific policy state, with no TEE counters.
#[derive(Debug)]
pub struct ZkAttempt {
    request: SnarkPlonkProofRequest,
    intent: DisputeIntent,
    retry_count: u32,
}

/// Proof-source states with source-specific data.
#[derive(Debug)]
pub enum AttemptSource {
    /// TEE policy state.
    Tee(TeeAttempt),
    /// ZK policy state.
    Zk(ZkAttempt),
}

/// Lifecycle state of a dispute attempt.
#[derive(Debug)]
pub enum AttemptPhase {
    /// Waiting for the prover.
    Awaiting {
        /// Prover session identifier.
        session_id: String,
        /// Start time supplied by the caller.
        started_at: Instant,
    },
    /// Proof ready for chain validation and submission.
    Ready {
        /// Encoded dispute proof.
        proof_bytes: Bytes,
        /// Whether this proof was obtained after this tick started.
        just_obtained: bool,
    },
    /// Proof failed; chain validation precedes retry handling.
    NeedsRetry,
    /// Corrupt `Succeeded` ZK proof; chain validation precedes deleting the session and reproving.
    ResettingCorruptZk(CorruptSessionDelete),
    /// Repeated corrupt `Succeeded` ZK proof; chain validation precedes dropping into retry backoff.
    NeedsCorruptZkDrop {
        /// Prover session id that returned the repeated corrupt response.
        session_id: String,
        /// Decode error detail, or `None` when the response omitted `result`.
        decode_error: Option<String>,
    },
    /// Reprove requested; count preserves pre-fallback reporting.
    Reproving {
        /// Proof failure count before retry handling or its transport failure.
        retry_count: u32,
    },
    /// No further events have an effect.
    Done,
}

/// Whether a prover session reset budget is still available.
///
/// Used independently for retry-exhausted failed prover sessions (`RESOURCE_EXHAUSTED`, never
/// deleting a cancelled session) and for corrupt `Succeeded` ZK sessions whose payload fails local
/// decoding or is absent (`result: None`, deleted with `expected_status: Succeeded` and
/// `expected_generation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionReset {
    /// The session has not been reset in this attempt.
    Available,
    /// The session was reset, or its reset was tried, in this attempt.
    Spent,
}

/// One game's dispute attempt across prover sessions and proof sources.
#[derive(Debug)]
pub struct DisputeAttempt {
    target: DisputeTarget,
    limits: AttemptLimits,
    source: AttemptSource,
    phase: AttemptPhase,
    zk_session_reset: SessionReset,
    corrupt_zk_reset: SessionReset,
    tick: Option<Instant>,
    polled: bool,
    checked_chain: bool,
}

impl DisputeAttempt {
    /// Starts a TEE attempt, always targeting nullification.
    pub const fn awaiting_tee(
        session_id: String,
        target: DisputeTarget,
        zk_fallback: Option<ZkFallback>,
        limits: AttemptLimits,
        now: Instant,
    ) -> Self {
        Self {
            target,
            limits,
            source: AttemptSource::Tee(TeeAttempt {
                zk_fallback,
                retry_count: 0,
                submit_retry_count: 0,
            }),
            tick: None,
            polled: false,
            checked_chain: false,
            phase: AttemptPhase::Awaiting { session_id, started_at: now },
            zk_session_reset: SessionReset::Available,
            corrupt_zk_reset: SessionReset::Available,
        }
    }

    /// Starts a ZK attempt with the given request and intent.
    pub const fn awaiting_zk(
        session_id: String,
        target: DisputeTarget,
        request: SnarkPlonkProofRequest,
        intent: DisputeIntent,
        limits: AttemptLimits,
        now: Instant,
    ) -> Self {
        Self {
            target,
            limits,
            source: AttemptSource::Zk(ZkAttempt { request, intent, retry_count: 0 }),
            tick: None,
            polled: false,
            checked_chain: false,
            phase: AttemptPhase::Awaiting { session_id, started_at: now },
            zk_session_reset: SessionReset::Available,
            corrupt_zk_reset: SessionReset::Available,
        }
    }

    /// Requests the next step, applying timeout at tick start before any prover I/O.
    ///
    /// Reuse `now` within a tick; a different value starts a new tick. Apply each
    /// requested I/O response and any resulting action's result before calling again.
    pub fn need(&mut self, now: Instant) -> Need {
        if self.tick != Some(now) {
            if self.tick.is_some() && matches!(self.phase, AttemptPhase::Reproving { .. }) {
                self.phase = AttemptPhase::NeedsRetry;
            }
            self.tick = Some(now);
            self.polled = false;
            self.checked_chain = false;
            if let AttemptPhase::Ready { just_obtained, .. } = &mut self.phase {
                *just_obtained = false;
            }
        }
        if self.checked_chain {
            return Need::Idle;
        }
        if let AttemptPhase::Awaiting { started_at, .. } = &self.phase {
            if self.polled {
                return Need::Idle;
            }
            let elapsed = now.saturating_duration_since(*started_at);
            if elapsed > self.limits.max_proof_duration {
                self.increment_retry();
                self.phase = AttemptPhase::NeedsRetry;
                self.checked_chain = true;
                return Need::CheckChain {
                    timeout: Some(RetryReason::Timeout {
                        elapsed,
                        limit: self.limits.max_proof_duration,
                    }),
                };
            }
        }
        match &self.phase {
            AttemptPhase::Awaiting { session_id, .. } => {
                self.polled = true;
                Need::PollProver(session_id.clone())
            }
            AttemptPhase::Ready { .. }
            | AttemptPhase::NeedsRetry
            | AttemptPhase::ResettingCorruptZk(_)
            | AttemptPhase::NeedsCorruptZkDrop { .. } => {
                self.checked_chain = true;
                Need::CheckChain { timeout: None }
            }
            AttemptPhase::Reproving { .. } | AttemptPhase::Done => Need::Idle,
        }
    }

    /// Applies external results without performing I/O or returning an error.
    /// `now` starts a successful reprove's timeout; it does not identify the tick.
    pub fn apply(&mut self, event: Event, now: Instant) -> Action {
        match event {
            Event::ProverStatus(response) => {
                let AttemptPhase::Awaiting { session_id, .. } = &self.phase else {
                    return Action::Wait(AttemptUpdate::Pending);
                };
                let session_id = session_id.clone();
                match response.status {
                    ProofStatus::Queued | ProofStatus::Running => {
                        Action::Wait(AttemptUpdate::Pending)
                    }
                    ProofStatus::Failed => {
                        self.fail_for_retry(RetryReason::ProverFailed(response.error_message))
                    }
                    ProofStatus::Succeeded => {
                        self.handle_succeeded(session_id, response.result, response.generation)
                    }
                }
            }
            Event::ChainState { status, tee_prover, zk_prover }
                if matches!(
                    self.phase,
                    AttemptPhase::NeedsRetry
                        | AttemptPhase::ResettingCorruptZk(_)
                        | AttemptPhase::Ready { .. }
                        | AttemptPhase::NeedsCorruptZkDrop { .. }
                ) =>
            {
                let (source, intent) = self.proof_source();
                if status != GameStatus::InProgress {
                    self.phase = AttemptPhase::Done;
                    return Action::Drop(DropReason::GameNotInProgress(status));
                }
                let already_resolved = match intent {
                    DisputeIntent::Challenge => {
                        zk_prover != Address::ZERO || tee_prover == Address::ZERO
                    }
                    DisputeIntent::Nullify if source == AttemptProofSource::Tee => {
                        tee_prover == Address::ZERO
                    }
                    DisputeIntent::Nullify => zk_prover == Address::ZERO,
                };
                if already_resolved {
                    self.phase = AttemptPhase::Done;
                    return Action::Drop(DropReason::AlreadyResolved {
                        intent,
                        tee_prover,
                        zk_prover,
                    });
                }
                match &self.phase {
                    AttemptPhase::Ready { proof_bytes, just_obtained } => Action::Submit {
                        proof_bytes: proof_bytes.clone(),
                        target: self.target,
                        intent,
                        source,
                        just_obtained: *just_obtained,
                    },
                    AttemptPhase::ResettingCorruptZk(corrupt) => {
                        let corrupt = corrupt.clone();
                        let retry_count = *self.retry_count_mut();
                        if retry_count > self.limits.max_proof_retries {
                            self.phase = AttemptPhase::Done;
                            return Action::Drop(DropReason::RetriesExhausted { retry_count });
                        }
                        Action::DeleteCorruptSession(corrupt)
                    }
                    AttemptPhase::NeedsCorruptZkDrop { session_id, decode_error } => {
                        let reason = DropReason::ZkCorruptProof {
                            session_id: session_id.clone(),
                            invalid_index: self.target.invalid_index,
                            decode_error: decode_error.clone(),
                        };
                        self.phase = AttemptPhase::Done;
                        Action::Drop(reason)
                    }
                    _ => self.reprove(None),
                }
            }
            Event::Submitted(result) if matches!(self.phase, AttemptPhase::Ready { .. }) => {
                let error = match result {
                    Ok(()) => {
                        self.phase = AttemptPhase::Done;
                        return Action::Drop(DropReason::Disputed);
                    }
                    Err(error) => error,
                };
                let is_tee = matches!(self.source, AttemptSource::Tee(_));
                let terminal = match &error {
                    ChallengeSubmitError::KnownRevert(
                        revert @ (KnownRevert::GameAlreadyExists
                        | KnownRevert::ProofAlreadyVerified),
                    ) => Some(Action::Drop(DropReason::AlreadyResolvedRevert(*revert))),
                    ChallengeSubmitError::KnownRevert(KnownRevert::InvalidParentGame) => {
                        Some(Action::Ignore(IgnoreReason::InvalidParentGame))
                    }
                    ChallengeSubmitError::KnownRevert(KnownRevert::L1OriginTooOld) => {
                        Some(Action::Ignore(IgnoreReason::L1OriginTooOld))
                    }
                    ChallengeSubmitError::KnownRevert(KnownRevert::InvalidProof) if !is_tee => {
                        Some(Action::Ignore(IgnoreReason::ZkInvalidProof {
                            invalid_index: self.target.invalid_index,
                        }))
                    }
                    ChallengeSubmitError::KnownRevert(KnownRevert::InvalidSigner) if !is_tee => {
                        Some(Action::Drop(DropReason::ZkInvalidSigner))
                    }
                    _ => None,
                };
                if let Some(action) = terminal {
                    self.phase = AttemptPhase::Done;
                    return action;
                }
                if !is_tee {
                    return Action::Wait(AttemptUpdate::ZkSubmitRetry(error));
                }
                if matches!(
                    &error,
                    ChallengeSubmitError::KnownRevert(
                        KnownRevert::InvalidSigner | KnownRevert::InvalidProof
                    ) | ChallengeSubmitError::TxReverted { .. }
                        | ChallengeSubmitError::TxManager(TxManagerError::ExecutionReverted { .. })
                ) {
                    return self.reprove(Some(TeeSubmissionFailure::Rejected(error)));
                }
                let AttemptSource::Tee(state) = &mut self.source else { unreachable!() };
                let count = state.submit_retry_count;
                let limit = self.limits.tee_submit_retry_limit;
                let has_zk_fallback = state.zk_fallback.is_some();
                if count >= limit {
                    return self.reprove(Some(TeeSubmissionFailure::RetryLimit {
                        count,
                        limit,
                        has_zk_fallback,
                        error,
                    }));
                }
                state.submit_retry_count = count.saturating_add(1);
                Action::Wait(AttemptUpdate::TeeSubmitRetry {
                    count: state.submit_retry_count,
                    limit,
                    has_zk_fallback,
                    error,
                })
            }
            Event::CorruptSessionDeleted(result)
                if matches!(self.phase, AttemptPhase::ResettingCorruptZk(_)) =>
            {
                match result {
                    Ok(()) => {
                        self.corrupt_zk_reset = SessionReset::Spent;
                        self.reprove(None)
                    }
                    Err(error) => {
                        let retry_count = *self.retry_count_mut();
                        self.increment_retry();
                        Action::Wait(AttemptUpdate::CorruptSessionDeleteFailed {
                            error,
                            retry_count,
                        })
                    }
                }
            }
            Event::ReproveStarted(result) => {
                let AttemptPhase::Reproving { retry_count } = self.phase else {
                    return Action::Wait(AttemptUpdate::Pending);
                };
                match result {
                    Ok(session_id) => {
                        self.phase = AttemptPhase::Awaiting {
                            session_id: session_id.clone(),
                            started_at: now,
                        };
                        Action::Wait(AttemptUpdate::ReproveStarted { session_id, retry_count })
                    }
                    Err(error) => {
                        self.increment_retry();
                        self.phase = AttemptPhase::NeedsRetry;
                        Action::Wait(AttemptUpdate::ReproveFailed { error, retry_count })
                    }
                }
            }
            Event::ZkSessionReset => {
                self.zk_session_reset = SessionReset::Spent;
                Action::Wait(AttemptUpdate::Pending)
            }
            _ => Action::Wait(AttemptUpdate::Pending),
        }
    }

    const fn retry_count_mut(&mut self) -> &mut u32 {
        match &mut self.source {
            AttemptSource::Tee(state) => &mut state.retry_count,
            AttemptSource::Zk(state) => &mut state.retry_count,
        }
    }

    const fn increment_retry(&mut self) {
        let retry_count = self.retry_count_mut();
        *retry_count = retry_count.saturating_add(1);
    }

    const fn proof_source(&self) -> (AttemptProofSource, DisputeIntent) {
        match &self.source {
            AttemptSource::Tee(_) => (AttemptProofSource::Tee, DisputeIntent::Nullify),
            AttemptSource::Zk(state) => (AttemptProofSource::Zk, state.intent),
        }
    }

    fn mark_ready(&mut self, source: AttemptProofSource, proof_bytes: Bytes) -> Action {
        self.phase = AttemptPhase::Ready { proof_bytes, just_obtained: true };
        Action::Wait(AttemptUpdate::Ready(source))
    }

    fn fail_for_retry(&mut self, reason: RetryReason) -> Action {
        self.increment_retry();
        self.phase = AttemptPhase::NeedsRetry;
        Action::Wait(AttemptUpdate::NeedsRetry(reason))
    }

    fn handle_succeeded(
        &mut self,
        session_id: String,
        result: Option<ProofResult>,
        generation: Option<u64>,
    ) -> Action {
        let (source, _) = self.proof_source();
        match (source, result) {
            (AttemptProofSource::Tee, Some(result)) => {
                match ChallengerProofAdapter::tee_dispute_proof_bytes(
                    result,
                    self.target.expected_root,
                ) {
                    Ok(proof_bytes) => self.mark_ready(source, proof_bytes),
                    Err(error) => self.fail_for_retry(RetryReason::TeeValidation(error)),
                }
            }
            (AttemptProofSource::Tee, None) => self.fail_for_retry(RetryReason::Malformed),
            (AttemptProofSource::Zk, Some(result)) => {
                match ChallengerProofAdapter::snark_plonk_dispute_proof_bytes(result) {
                    Ok(proof_bytes) => self.mark_ready(source, proof_bytes),
                    Err(error) => self.handle_corrupt_zk_proof(session_id, Some(error), generation),
                }
            }
            (AttemptProofSource::Zk, None) => {
                self.handle_corrupt_zk_proof(session_id, None, generation)
            }
        }
    }

    fn handle_corrupt_zk_proof(
        &mut self,
        session_id: String,
        decode_error: Option<eyre::Report>,
        generation: Option<u64>,
    ) -> Action {
        self.phase = match self.corrupt_zk_reset {
            SessionReset::Available => {
                AttemptPhase::ResettingCorruptZk(CorruptSessionDelete { session_id, generation })
            }
            SessionReset::Spent => AttemptPhase::NeedsCorruptZkDrop {
                session_id,
                decode_error: decode_error.as_ref().map(ToString::to_string),
            },
        };
        let reason = decode_error.map_or(RetryReason::Malformed, RetryReason::ZkDecode);
        Action::Wait(AttemptUpdate::NeedsRetry(reason))
    }

    fn reprove(&mut self, submission_failure: Option<TeeSubmissionFailure>) -> Action {
        let retry_count = *self.retry_count_mut();
        let fallback = matches!(self.source, AttemptSource::Tee(_));
        let request = match &self.source {
            AttemptSource::Tee(state) => {
                let Some(fallback) = state.zk_fallback.clone() else {
                    self.phase = AttemptPhase::Done;
                    return Action::Drop(DropReason::NoZkFallback { submission_failure });
                };
                self.source = AttemptSource::Zk(ZkAttempt {
                    request: fallback.request.clone(),
                    intent: fallback.intent,
                    retry_count: 0,
                });
                fallback.request
            }
            AttemptSource::Zk(state) => {
                if retry_count > self.limits.max_proof_retries {
                    self.phase = AttemptPhase::Done;
                    return Action::Drop(DropReason::RetriesExhausted { retry_count });
                }
                state.request.clone()
            }
        };
        self.phase = AttemptPhase::Reproving { retry_count };
        Action::Reprove(AttemptReprove {
            request,
            invalid_index: self.target.invalid_index,
            retry_count,
            fallback,
            submission_failure,
            session_reset: self.zk_session_reset,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU64,
        time::{Duration, Instant},
    };

    use alloy_primitives::{Address, B256};
    use base_proof_primitives::Proposal;
    use base_proof_submission::test_utils::SnarkReceiptFixture;
    use base_prover_service_protocol::{
        ProofResult, SnarkPlonkProofRequest, SnarkPlonkProofResult, TeeKind, TeeProofResult,
        ZkBackend, ZkProofRequest, ZkProofResult, ZkVm,
    };

    use super::*;

    fn request() -> SnarkPlonkProofRequest {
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
        }
    }
    fn limits() -> AttemptLimits {
        AttemptLimits {
            max_proof_duration: Duration::from_secs(10),
            tee_submit_retry_limit: 1,
            max_proof_retries: 2,
        }
    }
    fn target() -> DisputeTarget {
        DisputeTarget { invalid_index: 3, expected_root: B256::repeat_byte(0xaa) }
    }
    fn zk(now: Instant) -> DisputeAttempt {
        DisputeAttempt::awaiting_zk(
            "first".into(),
            target(),
            request(),
            DisputeIntent::Challenge,
            limits(),
            now,
        )
    }

    fn tee(now: Instant, fallback: bool) -> DisputeAttempt {
        DisputeAttempt::awaiting_tee(
            "tee".into(),
            target(),
            fallback.then(|| ZkFallback { request: request(), intent: DisputeIntent::Challenge }),
            limits(),
            now,
        )
    }
    fn success(tee: bool) -> Event {
        let result = if tee {
            ProofResult::Tee(TeeProofResult {
                aggregate_proposal: Proposal {
                    output_root: target().expected_root,
                    signature: Bytes::from(vec![0; 65]),
                    l1_origin_hash: B256::ZERO,
                    l1_origin_number: 0,
                    l2_block_number: 0,
                    prev_output_root: B256::ZERO,
                    config_hash: B256::ZERO,
                    schedule_id: B256::ZERO,
                },
                intermediate_roots: vec![],
                tee_kind: TeeKind::AwsNitro,
                tee_signer: Address::ZERO,
            })
        } else {
            ProofResult::SnarkPlonk(SnarkPlonkProofResult {
                proof: ZkProofResult {
                    zk_vm: ZkVm::Sp1,
                    proof: Bytes::from(SnarkReceiptFixture::plonk_receipt_bytes(
                        [0x5a, 0x09, 0x3a, 0x2f],
                        "abcd",
                    )),
                    execution_stats: None,
                },
            })
        };
        Event::ProverStatus(Box::new(GetProofResponse {
            status: ProofStatus::Succeeded,
            result: Some(result),
            error_message: None,
            generation: None,
        }))
    }

    fn drive_tick(
        attempt: &mut DisputeAttempt,
        now: Instant,
        events: Vec<Event>,
    ) -> Vec<&'static str> {
        let mut events = events.into_iter();
        let mut trace = Vec::new();
        for _ in 0..8 {
            let need = attempt.need(now);
            trace.push(match need {
                Need::Idle => "idle",
                Need::PollProver(_) => "poll",
                Need::CheckChain { timeout: None } => "chain",
                Need::CheckChain { timeout: Some(_) } => "timeout",
            });
            if matches!(need, Need::Idle) {
                assert!(events.next().is_none(), "unused scripted response");
                return trace;
            }
            let Some(event) = events.next() else {
                trace.push("transport error");
                return trace;
            };
            let mut action = attempt.apply(event, now);
            loop {
                match action {
                    Action::Wait(_) => break,
                    Action::Submit { .. } => trace.push("submit"),
                    Action::DeleteCorruptSession(_) => trace.push("delete"),
                    Action::Reprove(_) => trace.push("reprove"),
                    Action::Drop(_) | Action::Ignore(_) => {
                        trace.push("remove");
                        return trace;
                    }
                }
                action = attempt.apply(events.next().expect("action result"), now);
            }
        }
        trace
    }

    fn submit_failure() -> Event {
        Event::Submitted(Err(ChallengeSubmitError::TxManager(TxManagerError::NonceTooLow)))
    }

    #[test]
    fn tick_sequences_follow_needs_without_inspecting_updates() {
        let now = Instant::now();
        let mut ready = tee(now, true);
        ready.apply(success(true), now);
        let mut retry = zk(now);
        retry.apply(response(ProofStatus::Failed), now);
        let cases = [
            ("running", zk(now), now, vec![response(ProofStatus::Running)], vec!["poll", "idle"]),
            (
                "decode error",
                zk(now),
                now,
                vec![
                    success(true),
                    chain(),
                    Event::CorruptSessionDeleted(Ok(())),
                    Event::ReproveStarted(Ok("next".into())),
                ],
                vec!["poll", "chain", "delete", "reprove", "idle"],
            ),
            (
                "tee success",
                tee(now, true),
                now,
                vec![success(true), chain(), submit_failure()],
                vec!["poll", "chain", "submit", "idle"],
            ),
            (
                "zk success",
                zk(now),
                now,
                vec![success(false), chain(), submit_failure()],
                vec!["poll", "chain", "submit", "idle"],
            ),
            (
                "failed",
                zk(now),
                now,
                vec![
                    response(ProofStatus::Failed),
                    chain(),
                    Event::ReproveStarted(Ok("next".into())),
                ],
                vec!["poll", "chain", "reprove", "idle"],
            ),
            (
                "tee failed",
                tee(now, true),
                now,
                vec![
                    response(ProofStatus::Failed),
                    chain(),
                    Event::ReproveStarted(Ok("fallback".into())),
                ],
                vec!["poll", "chain", "reprove", "idle"],
            ),
            (
                "needs retry",
                retry,
                now,
                vec![chain(), Event::ReproveStarted(Ok("next".into()))],
                vec!["chain", "reprove", "idle"],
            ),
            (
                "reprove error",
                zk(now),
                now,
                vec![
                    response(ProofStatus::Failed),
                    chain(),
                    Event::ReproveStarted(Err(eyre::eyre!("transport"))),
                ],
                vec!["poll", "chain", "reprove", "idle"],
            ),
            ("ready", ready, now, vec![chain(), submit_failure()], vec!["chain", "submit", "idle"]),
            (
                "timeout",
                zk(now),
                now + Duration::from_secs(11),
                vec![chain(), Event::ReproveStarted(Ok("next".into()))],
                vec!["timeout", "reprove", "idle"],
            ),
            (
                "fallback",
                tee(now, true),
                now,
                vec![
                    success(true),
                    chain(),
                    Event::Submitted(Err(ChallengeSubmitError::KnownRevert(
                        KnownRevert::InvalidProof,
                    ))),
                    Event::ReproveStarted(Ok("fallback".into())),
                ],
                vec!["poll", "chain", "submit", "reprove", "idle"],
            ),
        ];
        let mut failures = Vec::new();
        for (name, mut attempt, tick, events, expected) in cases {
            let trace = drive_tick(&mut attempt, tick, events);
            if trace != expected {
                failures.push(format!("{name}: {trace:?} != {expected:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn reprove_timeout_starts_at_completion_without_starting_a_new_tick() {
        let tick = Instant::now();
        let mut attempt = zk(tick);
        assert!(matches!(attempt.need(tick), Need::PollProver(_)));
        attempt.apply(response(ProofStatus::Failed), tick);
        assert!(matches!(attempt.need(tick), Need::CheckChain { timeout: None }));
        assert!(matches!(attempt.apply(chain(), tick), Action::Reprove(_)));

        let completed_at = tick + Duration::from_secs(20);
        attempt.apply(Event::ReproveStarted(Ok("next".into())), completed_at);
        assert!(matches!(attempt.need(tick), Need::Idle));

        let deadline = completed_at + Duration::from_secs(10);
        assert!(matches!(attempt.need(deadline), Need::PollProver(id) if id == "next"));
        assert!(matches!(
            attempt.need(deadline + Duration::from_secs(1)),
            Need::CheckChain {
                timeout: Some(RetryReason::Timeout { elapsed, limit }),
            } if elapsed == Duration::from_secs(11) && limit == Duration::from_secs(10)
        ));
    }

    #[test]
    fn idle_ticks_resume_only_with_a_new_now() {
        let now = Instant::now();
        for (name, mut attempt, events, next) in [
            ("running", zk(now), vec![response(ProofStatus::Running)], "poll"),
            ("decode error", zk(now), vec![success(true)], "chain"),
            ("tee retry", tee(now, true), vec![success(true), chain(), submit_failure()], "chain"),
            ("zk retry", zk(now), vec![success(false), chain(), submit_failure()], "chain"),
            (
                "reprove",
                zk(now),
                vec![
                    response(ProofStatus::Failed),
                    chain(),
                    Event::ReproveStarted(Ok("next".into())),
                ],
                "poll",
            ),
            (
                "reprove error",
                zk(now),
                vec![
                    response(ProofStatus::Failed),
                    chain(),
                    Event::ReproveStarted(Err(eyre::eyre!("transport"))),
                ],
                "chain",
            ),
            ("done", zk(now), vec![success(false), chain(), Event::Submitted(Ok(()))], "idle"),
        ] {
            drive_tick(&mut attempt, now, events);
            for _ in 0..2 {
                assert_eq!(drive_tick(&mut attempt, now, vec![]), ["idle"], "{name}");
            }
            let expected =
                if next == "idle" { vec!["idle"] } else { vec![next, "transport error"] };
            assert_eq!(
                drive_tick(&mut attempt, now + Duration::from_secs(1), vec![]),
                expected,
                "{name}",
            );
        }
    }

    #[test]
    fn unapplied_zk_reprove_retries_next_tick_without_spending_budget() {
        let now = Instant::now();
        assert_unapplied_reprove_recovers(zk(now), now, false);
    }

    #[test]
    fn unapplied_tee_fallback_retries_as_zk_with_reset_budget() {
        let now = Instant::now();
        assert_unapplied_reprove_recovers(tee(now, true), now, true);
    }

    fn assert_unapplied_reprove_recovers(
        mut attempt: DisputeAttempt,
        now: Instant,
        fallback: bool,
    ) {
        assert!(matches!(attempt.need(now), Need::PollProver(_)));
        attempt.apply(response(ProofStatus::Failed), now);
        assert!(matches!(attempt.need(now), Need::CheckChain { timeout: None }));
        let Action::Reprove(first) = attempt.apply(chain(), now) else {
            panic!("failed proof must request a reprove");
        };
        assert_eq!(first.retry_count, 1);
        assert_eq!(first.fallback, fallback);
        assert!(matches!(attempt.need(now), Need::Idle));

        let next = now + Duration::from_secs(1);
        let need = attempt.need(next);
        assert!(
            matches!(need, Need::CheckChain { timeout: None }),
            "unapplied reprove must recheck the chain next tick, got {need:?}"
        );
        let Action::Reprove(retry) = attempt.apply(chain(), next) else {
            panic!("unapplied reprove must retry after the chain check");
        };
        assert_eq!(retry.request, first.request);
        assert_eq!(retry.retry_count, if fallback { 0 } else { 1 });
        assert!(!retry.fallback);
        assert!(matches!(attempt.need(next), Need::Idle));

        attempt.apply(Event::ReproveStarted(Ok("next".into())), next);
        let proof_tick = next + Duration::from_secs(1);
        assert!(matches!(attempt.need(proof_tick), Need::PollProver(id) if id == "next"));
        attempt.apply(success(false), proof_tick);
        assert!(matches!(attempt.need(proof_tick), Need::CheckChain { timeout: None }));
        assert!(matches!(
            attempt.apply(chain(), proof_tick),
            Action::Submit { source: AttemptProofSource::Zk, intent: DisputeIntent::Challenge, .. }
        ));
    }

    #[test]
    fn tee_proof_is_just_obtained_only_in_its_poll_tick() {
        let now = Instant::now();
        for chain_read_fails in [false, true] {
            let mut attempt = tee(now, true);
            assert!(matches!(attempt.need(now), Need::PollProver(_)));
            attempt.apply(success(true), now);
            assert!(matches!(attempt.need(now), Need::CheckChain { .. }));
            let tick = if chain_read_fails {
                let next = now + Duration::from_secs(1);
                assert!(matches!(attempt.need(next), Need::CheckChain { .. }));
                next
            } else {
                now
            };
            let Action::Submit { just_obtained, .. } = attempt.apply(chain(), tick) else {
                panic!("ready TEE proof must submit");
            };
            assert_eq!(just_obtained, !chain_read_fails);
            attempt.apply(submit_failure(), tick);
            assert!(matches!(attempt.need(tick), Need::Idle));
        }
    }

    #[test]
    fn proof_results_validate_each_field_and_report_without_io() {
        let now = Instant::now();
        for is_tee in [false, true] {
            let mut attempt = if is_tee { tee(now, true) } else { zk(now) };
            let mut tick = now;
            for status in [ProofStatus::Queued, ProofStatus::Running] {
                assert!(matches!(attempt.need(tick), Need::PollProver(_)));
                assert!(matches!(
                    attempt.apply(response(status), tick),
                    Action::Wait(AttemptUpdate::Pending)
                ));
                assert!(matches!(attempt.need(tick), Need::Idle));
                tick += Duration::from_secs(1);
            }
            assert!(matches!(attempt.need(tick), Need::PollProver(_)));
            assert!(matches!(
                attempt.apply(success(is_tee), tick),
                Action::Wait(AttemptUpdate::Ready(_))
            ));
            assert!(matches!(attempt.need(tick), Need::CheckChain { .. }));
            let Action::Submit { proof_bytes, .. } = attempt.apply(chain(), tick) else {
                panic!("ready proof must submit")
            };
            if is_tee {
                let mut expected = vec![0; 66];
                expected[65] = 27;
                assert_eq!(proof_bytes.as_ref(), expected);
            } else {
                assert_eq!(proof_bytes.as_ref(), &[1, 0x5a, 0x09, 0x3a, 0x2f, 0xab, 0xcd]);
            }
        }
        for bad_root in [true, false] {
            let Event::ProverStatus(mut response) = success(true) else { unreachable!() };
            let Some(ProofResult::Tee(result)) = &mut response.result else { unreachable!() };
            if bad_root {
                result.aggregate_proposal.output_root = B256::ZERO;
            } else {
                result.aggregate_proposal.signature = Bytes::new();
            }
            let mut attempt = tee(now, true);
            let Action::Wait(AttemptUpdate::NeedsRetry(RetryReason::TeeValidation(error))) =
                attempt.apply(Event::ProverStatus(response), now)
            else {
                panic!("invalid TEE proof must spend a retry")
            };
            assert!(error.to_string().contains(if bad_root {
                "unexpected output root"
            } else {
                "encoding failed"
            }));
        }
        let Event::ProverStatus(mut response) = success(false) else { unreachable!() };
        let Some(ProofResult::SnarkPlonk(result)) = &mut response.result else { unreachable!() };
        result.proof.proof = Bytes::new();
        response.generation = Some(7);
        let mut attempt = zk(now);
        assert!(matches!(
            attempt.apply(Event::ProverStatus(response), now),
            Action::Wait(AttemptUpdate::NeedsRetry(RetryReason::ZkDecode(_)))
        ));
        assert!(matches!(attempt.need(now), Need::CheckChain { timeout: None }));
        let Action::DeleteCorruptSession(corrupt) = attempt.apply(chain(), now) else {
            panic!("corrupt ZK proof must request session deletion")
        };
        assert_eq!(
            corrupt,
            CorruptSessionDelete { session_id: "first".into(), generation: Some(7) }
        );
    }

    #[test]
    fn proof_decode_outcomes_and_fallback_reset_budget() {
        let now = Instant::now();
        let mut attempt = zk(now);
        assert!(matches!(
            attempt.apply(success(true), now),
            Action::Wait(AttemptUpdate::NeedsRetry(RetryReason::ZkDecode(_)))
        ));
        assert!(matches!(attempt.need(now), Need::CheckChain { timeout: None }));
        let Action::DeleteCorruptSession(corrupt) = attempt.apply(chain(), now) else {
            panic!("corrupt ZK proof must request session deletion")
        };
        assert_eq!(corrupt, CorruptSessionDelete { session_id: "first".into(), generation: None });

        for fallback in [false, true] {
            let mut attempt = tee(now, fallback);
            assert!(matches!(
                attempt.apply(success(false), now),
                Action::Wait(AttemptUpdate::NeedsRetry(RetryReason::TeeValidation(_)))
            ));
            let action = attempt.apply(chain(), now);
            if !fallback {
                assert!(matches!(action, Action::Drop(DropReason::NoZkFallback { .. })));
                continue;
            }
            assert!(matches!(
                action,
                Action::Reprove(AttemptReprove { retry_count: 1, fallback: true, .. })
            ));
            attempt.apply(Event::ReproveStarted(Ok("zk".into())), now);
            for count in [1, 2] {
                attempt.apply(response(ProofStatus::Failed), now);
                assert!(matches!(
                    attempt.apply(chain(), now),
                    Action::Reprove(AttemptReprove { retry_count, fallback: false, .. })
                        if retry_count == count
                ));
                attempt.apply(Event::ReproveStarted(Ok("zk".into())), now);
            }
            attempt.apply(response(ProofStatus::Failed), now);
            assert!(matches!(
                attempt.apply(chain(), now),
                Action::Drop(DropReason::RetriesExhausted { retry_count: 3, .. })
            ));
        }
    }

    fn retry_reprove(attempt: &mut DisputeAttempt, now: Instant) -> SessionReset {
        attempt.apply(response(ProofStatus::Failed), now);
        let Action::Reprove(reprove) = attempt.apply(chain(), now) else {
            panic!("expected a reprove");
        };
        reprove.session_reset
    }

    #[test]
    fn zk_session_reset_is_spent_only_by_its_event() {
        let now = Instant::now();
        let mut attempt = zk(now);
        assert_eq!(retry_reprove(&mut attempt, now), SessionReset::Available);
        assert!(matches!(
            attempt.apply(Event::ZkSessionReset, now),
            Action::Wait(AttemptUpdate::Pending)
        ));
        assert!(matches!(
            attempt.apply(Event::ReproveStarted(Ok("reset".into())), now),
            Action::Wait(AttemptUpdate::ReproveStarted { .. })
        ));
        assert_eq!(retry_reprove(&mut attempt, now), SessionReset::Spent);
    }

    #[test]
    fn zk_session_reset_before_the_attempt_starts_stays_spent() {
        let now = Instant::now();
        let mut attempt = zk(now);
        attempt.apply(Event::ZkSessionReset, now);
        assert!(matches!(attempt.need(now), Need::PollProver(session) if session == "first"));
        assert_eq!(retry_reprove(&mut attempt, now), SessionReset::Spent);
        attempt.apply(Event::ReproveStarted(Ok("next".into())), now);
        assert_eq!(retry_reprove(&mut attempt, now), SessionReset::Spent);
    }

    #[test]
    fn tee_fallback_reprove_offers_the_zk_session_reset() {
        let now = Instant::now();
        let mut attempt = tee(now, true);
        assert_eq!(retry_reprove(&mut attempt, now), SessionReset::Available);
        attempt.apply(Event::ZkSessionReset, now);
        attempt.apply(Event::ReproveStarted(Ok("zk".into())), now);
        assert_eq!(retry_reprove(&mut attempt, now), SessionReset::Spent);
    }

    #[test]
    fn zero_retry_probe_allows_tee_fallback_and_drops_zk_failure() {
        let now = Instant::now();
        let mut zero_limits = limits();
        zero_limits.max_proof_retries = 0;

        // Normal ZK failure drops immediately on a zero-retry probe.
        let mut zk_attempt = DisputeAttempt::awaiting_zk(
            "first".into(),
            target(),
            request(),
            DisputeIntent::Challenge,
            zero_limits,
            now,
        );
        zk_attempt.apply(response(ProofStatus::Failed), now);
        assert!(matches!(
            zk_attempt.apply(chain(), now),
            Action::Drop(DropReason::RetriesExhausted { retry_count: 1 })
        ));

        // TEE still falls back to ZK once on a zero-retry probe, then drops on ZK failure.
        let mut tee_attempt = DisputeAttempt::awaiting_tee(
            "tee".into(),
            target(),
            Some(ZkFallback { request: request(), intent: DisputeIntent::Challenge }),
            zero_limits,
            now,
        );
        tee_attempt.apply(response(ProofStatus::Failed), now);
        assert!(matches!(
            tee_attempt.apply(chain(), now),
            Action::Reprove(AttemptReprove { fallback: true, .. })
        ));
        tee_attempt.apply(Event::ReproveStarted(Ok("zk".into())), now);
        tee_attempt.apply(response(ProofStatus::Failed), now);
        assert!(matches!(
            tee_attempt.apply(chain(), now),
            Action::Drop(DropReason::RetriesExhausted { retry_count: 1 })
        ));
    }

    #[test]
    fn corrupt_zk_session_drops_for_backoff_on_repeat_after_reset_and_chain_check() {
        let now = Instant::now();
        for missing_result in [false, true] {
            let mut attempt = zk(now);
            let first_corrupt =
                if missing_result { response(ProofStatus::Succeeded) } else { success(true) };
            assert!(matches!(attempt.need(now), Need::PollProver(id) if id == "first"));
            assert!(matches!(
                attempt.apply(first_corrupt, now),
                Action::Wait(AttemptUpdate::NeedsRetry(
                    RetryReason::ZkDecode(_) | RetryReason::Malformed
                ))
            ));
            assert!(matches!(attempt.need(now), Need::CheckChain { timeout: None }));
            let Action::DeleteCorruptSession(corrupt) = attempt.apply(chain(), now) else {
                panic!("first corrupt ZK response must request session deletion")
            };
            assert_eq!(
                corrupt,
                CorruptSessionDelete { session_id: "first".into(), generation: None }
            );
            assert!(matches!(
                attempt.apply(Event::CorruptSessionDeleted(Ok(())), now),
                Action::Reprove(AttemptReprove { retry_count: 0, fallback: false, .. })
            ));
            assert!(matches!(
                attempt.apply(Event::ReproveStarted(Ok("second".into())), now),
                Action::Wait(AttemptUpdate::ReproveStarted { .. })
            ));

            let next = now + Duration::from_secs(1);
            let second_corrupt =
                if missing_result { response(ProofStatus::Succeeded) } else { success(true) };
            assert!(matches!(attempt.need(next), Need::PollProver(id) if id == "second"));
            assert!(matches!(
                attempt.apply(second_corrupt, next),
                Action::Wait(AttemptUpdate::NeedsRetry(ref reason))
                    if matches!(reason, RetryReason::Malformed) == missing_result
            ));
            assert!(matches!(attempt.need(next), Need::CheckChain { timeout: None }));
            match attempt.apply(chain(), next) {
                Action::Drop(
                    ref reason @ DropReason::ZkCorruptProof {
                        ref session_id,
                        invalid_index,
                        ref decode_error,
                    },
                ) => {
                    assert!(reason.enters_retry_backoff());
                    assert_eq!(session_id, "second");
                    assert_eq!(invalid_index, target().invalid_index);
                    assert_eq!(decode_error.is_none(), missing_result);
                }
                other => {
                    panic!("expected ZkCorruptProof drop after chain check, got {other:?}")
                }
            }
            assert!(matches!(attempt.need(next), Need::Idle));
        }
    }

    #[test]
    fn corrupt_zk_session_repeat_drops_cleanly_when_game_already_resolved() {
        let now = Instant::now();
        for resolved_event in [
            Event::ChainState {
                status: GameStatus::ChallengerWins,
                tee_prover: Address::repeat_byte(1),
                zk_prover: Address::ZERO,
            },
            Event::ChainState {
                status: GameStatus::InProgress,
                tee_prover: Address::repeat_byte(1),
                zk_prover: Address::repeat_byte(2),
            },
        ] {
            let mut attempt = zk(now);
            attempt.apply(success(true), now);
            attempt.apply(chain(), now);
            attempt.apply(Event::CorruptSessionDeleted(Ok(())), now);
            attempt.apply(Event::ReproveStarted(Ok("second".into())), now);
            let next = now + Duration::from_secs(1);
            assert!(matches!(attempt.need(next), Need::PollProver(id) if id == "second"));
            assert!(matches!(
                attempt.apply(success(true), next),
                Action::Wait(AttemptUpdate::NeedsRetry(RetryReason::ZkDecode(_)))
            ));
            assert!(matches!(attempt.need(next), Need::CheckChain { timeout: None }));
            let Action::Drop(reason) = attempt.apply(resolved_event, next) else {
                panic!("resolved game must drop cleanly")
            };
            assert!(!reason.enters_retry_backoff());
            assert!(matches!(
                reason,
                DropReason::GameNotInProgress(_) | DropReason::AlreadyResolved { .. }
            ));
            assert!(matches!(attempt.need(next), Need::Idle));
        }
    }

    #[test]
    fn corrupt_zk_delete_ok_then_reprove_error_does_not_redelete() {
        let now = Instant::now();
        let mut attempt = zk(now);
        attempt.apply(success(true), now);
        assert!(matches!(attempt.apply(chain(), now), Action::DeleteCorruptSession(_)));

        // Delete succeeds (spending reset and transitioning to Reproving), then prove fails.
        assert!(matches!(
            attempt.apply(Event::CorruptSessionDeleted(Ok(())), now),
            Action::Reprove(AttemptReprove { retry_count: 0, .. })
        ));
        attempt.apply(Event::ReproveStarted(Err(eyre::eyre!("unavailable"))), now);

        // Retrying the failed prove_block_range goes straight to Reprove without deleting again.
        let next = now + Duration::from_secs(1);
        assert!(matches!(attempt.need(next), Need::CheckChain { timeout: None }));
        assert!(matches!(
            attempt.apply(chain(), next),
            Action::Reprove(AttemptReprove { retry_count: 1, .. })
        ));
    }

    #[test]
    fn corrupt_zk_delete_error_and_unapplied_tick_retry_delete() {
        let now = Instant::now();
        let mut attempt = zk(now);
        attempt.apply(success(true), now);
        let Action::DeleteCorruptSession(first) = attempt.apply(chain(), now) else {
            panic!("expected delete request")
        };

        // Delete transport error keeps the delete pending and spends a retry.
        assert!(matches!(
            attempt.apply(Event::CorruptSessionDeleted(Err(eyre::eyre!("unavailable"))), now),
            Action::Wait(AttemptUpdate::CorruptSessionDeleteFailed { retry_count: 0, .. })
        ));
        let next = now + Duration::from_secs(1);
        assert!(matches!(attempt.need(next), Need::CheckChain { timeout: None }));
        let Action::DeleteCorruptSession(retry) = attempt.apply(chain(), next) else {
            panic!("expected retry delete request")
        };
        assert_eq!(retry, first);

        // An unapplied delete also retries on the next tick after rechecking the chain.
        let third = now + Duration::from_secs(2);
        assert!(matches!(attempt.need(third), Need::CheckChain { timeout: None }));
        let Action::DeleteCorruptSession(unapplied) = attempt.apply(chain(), third) else {
            panic!("expected unapplied retry delete request")
        };
        assert_eq!(unapplied, first);

        // Succeeding the delete proceeds to Reprove with the accrued retry count.
        assert!(matches!(
            attempt.apply(Event::CorruptSessionDeleted(Ok(())), third),
            Action::Reprove(AttemptReprove { retry_count: 1, .. })
        ));
    }

    #[test]
    fn corrupt_zk_session_reset_works_on_zero_retry_probe_and_final_retry() {
        let now = Instant::now();

        // Zero-retry probe gets its one corrupt reset, and delete transport errors still terminate.
        let mut zero_limits = limits();
        zero_limits.max_proof_retries = 0;
        let mut probe = DisputeAttempt::awaiting_zk(
            "corrupt".into(),
            target(),
            request(),
            DisputeIntent::Challenge,
            zero_limits,
            now,
        );
        assert!(matches!(
            probe.apply(success(true), now),
            Action::Wait(AttemptUpdate::NeedsRetry(RetryReason::ZkDecode(_)))
        ));
        assert!(matches!(probe.apply(chain(), now), Action::DeleteCorruptSession(_)));
        probe.apply(Event::CorruptSessionDeleted(Err(eyre::eyre!("delete failed"))), now);
        assert!(matches!(
            probe.apply(chain(), now),
            Action::Drop(DropReason::RetriesExhausted { retry_count: 1 })
        ));

        // Final retry of a normal attempt (retry_count == max_proof_retries) also gets its reset.
        let mut final_retry = zk(now);
        for i in 0..limits().max_proof_retries {
            final_retry.apply(response(ProofStatus::Failed), now);
            assert!(matches!(final_retry.apply(chain(), now), Action::Reprove(_)));
            final_retry.apply(Event::ReproveStarted(Ok(format!("retry-{i}"))), now);
        }
        assert!(matches!(
            final_retry.apply(success(true), now),
            Action::Wait(AttemptUpdate::NeedsRetry(RetryReason::ZkDecode(_)))
        ));
        assert!(matches!(final_retry.apply(chain(), now), Action::DeleteCorruptSession(_)));
        assert!(matches!(
            final_retry.apply(Event::CorruptSessionDeleted(Ok(())), now),
            Action::Reprove(AttemptReprove { retry_count, .. }) if retry_count == limits().max_proof_retries
        ));
    }

    fn chain() -> Event {
        Event::ChainState {
            status: GameStatus::InProgress,
            tee_prover: Address::repeat_byte(1),
            zk_prover: Address::ZERO,
        }
    }
    fn response(status: ProofStatus) -> Event {
        Event::ProverStatus(Box::new(GetProofResponse {
            status,
            result: None,
            error_message: Some("prover failed".into()),
            generation: None,
        }))
    }

    #[test]
    fn chain_state_gates_ready_and_retry_for_each_source_and_intent() {
        let now = Instant::now();
        for (is_tee, intent, resolved) in [
            (true, DisputeIntent::Nullify, [true, false, true, false]),
            (false, DisputeIntent::Challenge, [true, false, true, true]),
            (false, DisputeIntent::Nullify, [true, true, false, false]),
        ] {
            for (index, (tee_prover, zk_prover)) in [
                (Address::ZERO, Address::ZERO),
                (Address::repeat_byte(1), Address::ZERO),
                (Address::ZERO, Address::repeat_byte(2)),
                (Address::repeat_byte(1), Address::repeat_byte(2)),
            ]
            .into_iter()
            .enumerate()
            {
                for ready in [false, true] {
                    for status in [
                        GameStatus::InProgress,
                        GameStatus::ChallengerWins,
                        GameStatus::DefenderWins,
                    ] {
                        let mut attempt = if is_tee {
                            tee(now, true)
                        } else {
                            DisputeAttempt::awaiting_zk(
                                "zk".into(),
                                target(),
                                request(),
                                intent,
                                limits(),
                                now,
                            )
                        };
                        attempt.need(now);
                        attempt.apply(
                            if ready { success(is_tee) } else { response(ProofStatus::Failed) },
                            now,
                        );
                        let action =
                            attempt.apply(Event::ChainState { status, tee_prover, zk_prover }, now);
                        if status != GameStatus::InProgress {
                            assert!(matches!(
                                action,
                                Action::Drop(DropReason::GameNotInProgress(actual))
                                    if actual == status
                            ));
                        } else if resolved[index] {
                            assert!(matches!(
                                action,
                                Action::Drop(DropReason::AlreadyResolved {
                                    intent: actual,
                                    tee_prover: t,
                                    zk_prover: z,
                                }) if actual == intent && t == tee_prover && z == zk_prover
                            ));
                        } else if ready {
                            assert!(matches!(
                                action,
                                Action::Submit {
                                    intent: actual,
                                    target: actual_target,
                                    just_obtained: true,
                                    ..
                                } if actual == intent && actual_target == target()
                            ));
                            attempt.apply(submit_failure(), now);
                            let next_tick = now + Duration::from_secs(1);
                            attempt.need(next_tick);
                            assert!(matches!(
                                attempt.apply(
                                    Event::ChainState { status, tee_prover, zk_prover },
                                    next_tick
                                ),
                                Action::Submit { just_obtained: false, .. }
                            ));
                        } else {
                            assert!(matches!(action, Action::Reprove(_)));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tee_nullification_completes_without_further_effects() {
        let now = Instant::now();
        let mut attempt = tee(now, false);
        attempt.need(now);
        attempt.apply(success(true), now);
        assert!(matches!(
            attempt.apply(chain(), now),
            Action::Submit { intent: DisputeIntent::Nullify, source: AttemptProofSource::Tee, .. }
        ));
        assert!(matches!(
            attempt.apply(Event::Submitted(Ok(())), now),
            Action::Drop(DropReason::Disputed)
        ));
        assert!(matches!(attempt.need(now + Duration::from_secs(1)), Need::Idle));
    }

    #[test]
    fn submit_errors_follow_source_specific_policy() {
        let now = Instant::now();
        for is_tee in [false, true] {
            for fallback in [false, true] {
                for (error, expected) in [
                    (ChallengeSubmitError::KnownRevert(KnownRevert::GameAlreadyExists), "resolved"),
                    (
                        ChallengeSubmitError::KnownRevert(KnownRevert::ProofAlreadyVerified),
                        "resolved",
                    ),
                    (ChallengeSubmitError::KnownRevert(KnownRevert::InvalidParentGame), "parent"),
                    (ChallengeSubmitError::KnownRevert(KnownRevert::L1OriginTooOld), "origin"),
                    (ChallengeSubmitError::KnownRevert(KnownRevert::InvalidProof), "proof"),
                    (ChallengeSubmitError::KnownRevert(KnownRevert::InvalidSigner), "signer"),
                    (ChallengeSubmitError::TxReverted { tx_hash: B256::ZERO }, "revert"),
                    (
                        ChallengeSubmitError::TxManager(TxManagerError::ExecutionReverted {
                            reason: None,
                            data: None,
                        }),
                        "revert",
                    ),
                    (ChallengeSubmitError::TxManager(TxManagerError::NonceTooLow), "generic"),
                ] {
                    let mut attempt = if is_tee { tee(now, fallback) } else { zk(now) };
                    assert!(matches!(
                        attempt.apply(success(is_tee), now),
                        Action::Wait(AttemptUpdate::Ready(_))
                    ));
                    let action = attempt.apply(Event::Submitted(Err(error)), now);
                    match expected {
                        "resolved" => assert!(matches!(
                            action,
                            Action::Drop(DropReason::AlreadyResolvedRevert(_))
                        )),
                        "parent" => assert!(matches!(
                            action,
                            Action::Ignore(IgnoreReason::InvalidParentGame)
                        )),
                        "origin" => {
                            assert!(matches!(action, Action::Ignore(IgnoreReason::L1OriginTooOld)))
                        }
                        "proof" if !is_tee => {
                            assert!(matches!(
                                action,
                                Action::Ignore(IgnoreReason::ZkInvalidProof { .. })
                            ))
                        }
                        "signer" if !is_tee => {
                            assert!(matches!(action, Action::Drop(DropReason::ZkInvalidSigner)))
                        }
                        "generic" if is_tee => assert!(matches!(
                            action,
                            Action::Wait(AttemptUpdate::TeeSubmitRetry {
                                count: 1,
                                limit: 1,
                                has_zk_fallback,
                                ..
                            }) if has_zk_fallback == fallback
                        )),
                        "generic" | "revert" if !is_tee => {
                            assert!(matches!(action, Action::Wait(AttemptUpdate::ZkSubmitRetry(_))))
                        }
                        _ if fallback => assert!(matches!(
                            action,
                            Action::Reprove(AttemptReprove {
                                fallback: true,
                                submission_failure: Some(TeeSubmissionFailure::Rejected(_)),
                                ..
                            })
                        )),
                        _ => assert!(matches!(
                            action,
                            Action::Drop(DropReason::NoZkFallback {
                                submission_failure: Some(TeeSubmissionFailure::Rejected(_))
                            })
                        )),
                    }
                }
            }
        }
    }

    #[test]
    fn tee_submit_limit_falls_back_but_zk_resubmits_without_bound() {
        let now = Instant::now();
        for fallback in [false, true] {
            for limit in [0, 1, 3] {
                let mut now = now;
                let mut limits = limits();
                limits.tee_submit_retry_limit = limit;
                let mut attempt = DisputeAttempt::awaiting_tee(
                    "tee".into(),
                    target(),
                    fallback.then(|| ZkFallback {
                        request: request(),
                        intent: DisputeIntent::Challenge,
                    }),
                    limits,
                    now,
                );
                attempt.apply(success(true), now);
                for count in 1..=limit {
                    assert!(matches!(
                        attempt.apply(
                            Event::Submitted(Err(ChallengeSubmitError::TxManager(
                                TxManagerError::NonceTooLow,
                            ))),
                            now,
                        ),
                        Action::Wait(AttemptUpdate::TeeSubmitRetry {
                            count: actual,
                            limit: actual_limit,
                            has_zk_fallback,
                            ..
                        }) if actual == count
                            && actual_limit == limit
                            && has_zk_fallback == fallback
                    ));
                    now += Duration::from_secs(1);
                    attempt.need(now);
                    assert!(matches!(
                        attempt.apply(chain(), now),
                        Action::Submit {
                            source: AttemptProofSource::Tee,
                            just_obtained: false,
                            ..
                        }
                    ));
                }
                let action = attempt.apply(
                    Event::Submitted(Err(ChallengeSubmitError::TxManager(
                        TxManagerError::NonceTooLow,
                    ))),
                    now,
                );
                if fallback {
                    assert!(matches!(
                        action,
                        Action::Reprove(AttemptReprove {
                            fallback: true,
                            retry_count: 0,
                            submission_failure: Some(TeeSubmissionFailure::RetryLimit {
                                count, ..
                            }),
                            ..
                        }) if count == limit
                    ));
                    attempt.apply(Event::ReproveStarted(Ok("zk".into())), now);
                    attempt.apply(success(false), now);
                    for _ in 0..100 {
                        assert!(matches!(
                            attempt.apply(
                                Event::Submitted(Err(ChallengeSubmitError::TxManager(
                                    TxManagerError::NonceTooLow
                                ))),
                                now
                            ),
                            Action::Wait(AttemptUpdate::ZkSubmitRetry(_))
                        ));
                        now += Duration::from_secs(1);
                        attempt.need(now);
                        assert!(matches!(
                            attempt.apply(chain(), now),
                            Action::Submit {
                                intent: DisputeIntent::Challenge,
                                source: AttemptProofSource::Zk,
                                ..
                            }
                        ));
                    }
                    assert!(matches!(
                        attempt.apply(Event::Submitted(Ok(())), now),
                        Action::Drop(DropReason::Disputed)
                    ));
                    assert!(matches!(
                        attempt.apply(chain(), now),
                        Action::Wait(AttemptUpdate::Pending)
                    ));
                } else {
                    assert!(matches!(
                        action,
                        Action::Drop(DropReason::NoZkFallback {
                            submission_failure: Some(TeeSubmissionFailure::RetryLimit { .. })
                        })
                    ));
                }
            }
        }
    }

    #[test]
    fn retry_budget_includes_reprove_transport_errors() {
        let now = Instant::now();
        let mut attempt = zk(now);
        assert!(matches!(
            attempt.apply(response(ProofStatus::Failed), now),
            Action::Wait(AttemptUpdate::NeedsRetry(_))
        ));
        for count in [1, 2] {
            assert!(matches!(
                attempt.apply(chain(), now),
                Action::Reprove(AttemptReprove { retry_count, fallback: false, .. })
                    if retry_count == count
            ));
            assert!(matches!(
                attempt.apply(Event::ReproveStarted(Err(eyre::eyre!("transport"))), now),
                Action::Wait(AttemptUpdate::ReproveFailed { retry_count, .. })
                    if retry_count == count
            ));
        }
        assert!(matches!(
            attempt.apply(chain(), now),
            Action::Drop(DropReason::RetriesExhausted { retry_count: 3 })
        ));

        // Corrupt-session delete transport errors also spend the retry budget.
        let mut corrupt = zk(now);
        assert!(matches!(
            corrupt.apply(response(ProofStatus::Succeeded), now),
            Action::Wait(AttemptUpdate::NeedsRetry(RetryReason::Malformed))
        ));
        for count in [0, 1, 2] {
            assert!(matches!(corrupt.apply(chain(), now), Action::DeleteCorruptSession(_)));
            assert!(matches!(
                corrupt.apply(Event::CorruptSessionDeleted(Err(eyre::eyre!("transport"))), now),
                Action::Wait(AttemptUpdate::CorruptSessionDeleteFailed { retry_count, .. })
                    if retry_count == count
            ));
        }
        assert!(matches!(
            corrupt.apply(chain(), now),
            Action::Drop(DropReason::RetriesExhausted { retry_count: 3 })
        ));
    }

    #[test]
    fn out_of_order_events_preserve_the_next_need_and_action() {
        let now = Instant::now();
        for phase in [
            "awaiting",
            "ready",
            "needs_retry",
            "resetting_corrupt_zk",
            "needs_corrupt_zk_drop",
            "reproving",
            "done",
        ] {
            for event_kind in ["prover", "chain", "submitted", "corrupt_deleted", "reprove_started"]
            {
                if matches!(
                    (phase, event_kind),
                    ("awaiting", "prover")
                        | (
                            "ready"
                                | "needs_retry"
                                | "resetting_corrupt_zk"
                                | "needs_corrupt_zk_drop",
                            "chain"
                        )
                        | ("ready", "submitted")
                        | ("resetting_corrupt_zk", "corrupt_deleted")
                        | ("reproving", "reprove_started")
                ) {
                    continue;
                }
                let mut attempt = zk(now);
                match phase {
                    "ready" | "done" => {
                        attempt.apply(success(false), now);
                        if phase == "done" {
                            attempt.apply(Event::Submitted(Ok(())), now);
                        }
                    }
                    "needs_retry" | "reproving" => {
                        attempt.apply(response(ProofStatus::Failed), now);
                        if phase == "reproving" {
                            attempt.apply(chain(), now);
                        }
                    }
                    "resetting_corrupt_zk" => {
                        attempt.apply(success(true), now);
                    }
                    "needs_corrupt_zk_drop" => {
                        attempt.apply(success(true), now);
                        attempt.apply(chain(), now);
                        attempt.apply(Event::CorruptSessionDeleted(Ok(())), now);
                        attempt.apply(Event::ReproveStarted(Ok("second".into())), now);
                        attempt.apply(success(true), now);
                    }
                    _ => {}
                }
                let event = match event_kind {
                    "prover" => response(ProofStatus::Failed),
                    "chain" => chain(),
                    "submitted" => Event::Submitted(Ok(())),
                    "corrupt_deleted" => Event::CorruptSessionDeleted(Ok(())),
                    _ => Event::ReproveStarted(Ok("out-of-order".into())),
                };
                let action = attempt.apply(event, now);
                assert!(
                    matches!(action, Action::Wait(AttemptUpdate::Pending)),
                    "{phase}/{event_kind}: {action:?}"
                );
                let need = attempt.need(now);
                if phase == "awaiting" {
                    assert!(matches!(need, Need::PollProver(id) if id == "first"));
                    assert!(matches!(
                        attempt.apply(success(false), now),
                        Action::Wait(AttemptUpdate::Ready(AttemptProofSource::Zk))
                    ));
                } else if matches!(phase, "reproving" | "done") {
                    assert!(matches!(need, Need::Idle));
                } else {
                    assert!(matches!(need, Need::CheckChain { timeout: None }));
                }
                match phase {
                    "awaiting" | "ready" => {
                        let Action::Submit { proof_bytes, .. } = attempt.apply(chain(), now) else {
                            panic!("out-of-order event must preserve the ready proof");
                        };
                        assert_eq!(proof_bytes.as_ref(), &[1, 0x5a, 0x09, 0x3a, 0x2f, 0xab, 0xcd]);
                    }
                    "needs_retry" => assert!(matches!(
                        attempt.apply(chain(), now),
                        Action::Reprove(AttemptReprove { retry_count: 1, .. })
                    )),
                    "resetting_corrupt_zk" => assert!(matches!(
                        attempt.apply(chain(), now),
                        Action::DeleteCorruptSession(_)
                    )),
                    "needs_corrupt_zk_drop" => assert!(matches!(
                        attempt.apply(chain(), now),
                        Action::Drop(DropReason::ZkCorruptProof { .. })
                    )),
                    "reproving" => {
                        assert!(matches!(
                            attempt.apply(Event::ReproveStarted(Ok("next".into())), now),
                            Action::Wait(AttemptUpdate::ReproveStarted { retry_count: 1, .. })
                        ));
                        let next_tick = now + Duration::from_secs(1);
                        let need = attempt.need(next_tick);
                        assert!(matches!(need, Need::PollProver(id) if id == "next"));
                    }
                    _ => assert!(matches!(
                        attempt.apply(chain(), now),
                        Action::Wait(AttemptUpdate::Pending)
                    )),
                }
            }
        }
    }

    #[test]
    fn retry_before_first_proof_preserves_dispute_index() {
        let now = Instant::now();
        for is_tee in [false, true] {
            for timed_out in [false, true] {
                let mut attempt = if is_tee { tee(now, true) } else { zk(now) };
                if timed_out {
                    assert!(matches!(
                        attempt.need(now + Duration::from_secs(11)),
                        Need::CheckChain { timeout: Some(_) }
                    ));
                } else {
                    attempt.apply(response(ProofStatus::Failed), now);
                }
                let Action::Reprove(reprove) = attempt.apply(chain(), now) else {
                    panic!("failed initial proof must request a reprove");
                };
                assert_eq!(reprove.invalid_index, 3);
            }
        }
    }

    #[test]
    fn timeout_precedes_poll_and_is_strict() {
        let now = Instant::now();
        for (elapsed, timed_out) in [
            (Duration::from_secs(10), false),
            (Duration::from_secs(10) + Duration::from_nanos(1), true),
        ] {
            let mut attempt = zk(now);
            let need = attempt.need(now + elapsed);
            if timed_out {
                assert!(matches!(
                    need,
                    Need::CheckChain {
                        timeout: Some(RetryReason::Timeout { elapsed: actual, limit })
                    } if actual == elapsed && limit == Duration::from_secs(10)
                ));
                assert!(matches!(attempt.need(now + elapsed), Need::Idle));
            } else {
                assert!(matches!(need, Need::PollProver(id) if id == "first"));
            }
        }
    }

    #[test]
    fn send_timeout_rechecks_chain_and_drops_already_resolved_game() {
        let now = Instant::now();
        let next_tick = now + Duration::from_secs(1);

        let mut zk_attempt = zk(now);
        assert!(matches!(
            zk_attempt.apply(success(false), now),
            Action::Wait(AttemptUpdate::Ready(AttemptProofSource::Zk))
        ));
        assert!(matches!(
            zk_attempt.apply(
                Event::Submitted(Err(ChallengeSubmitError::TxManager(TxManagerError::SendTimeout))),
                now,
            ),
            Action::Wait(AttemptUpdate::ZkSubmitRetry(_))
        ));
        assert!(matches!(zk_attempt.need(next_tick), Need::CheckChain { timeout: None }));
        assert!(matches!(
            zk_attempt.apply(
                Event::ChainState {
                    status: GameStatus::InProgress,
                    tee_prover: Address::repeat_byte(0x11),
                    zk_prover: Address::repeat_byte(0x22),
                },
                next_tick,
            ),
            Action::Drop(DropReason::AlreadyResolved { intent: DisputeIntent::Challenge, .. })
        ));

        let mut tee_attempt = tee(now, true);
        assert!(matches!(
            tee_attempt.apply(success(true), now),
            Action::Wait(AttemptUpdate::Ready(AttemptProofSource::Tee))
        ));
        assert!(matches!(
            tee_attempt.apply(
                Event::Submitted(Err(ChallengeSubmitError::TxManager(TxManagerError::SendTimeout))),
                now,
            ),
            Action::Wait(AttemptUpdate::TeeSubmitRetry { count: 1, .. })
        ));
        assert!(matches!(tee_attempt.need(next_tick), Need::CheckChain { timeout: None }));
        assert!(matches!(
            tee_attempt.apply(
                Event::ChainState {
                    status: GameStatus::InProgress,
                    tee_prover: Address::ZERO,
                    zk_prover: Address::ZERO,
                },
                next_tick,
            ),
            Action::Drop(DropReason::AlreadyResolved { intent: DisputeIntent::Nullify, .. })
        ));
    }
}
