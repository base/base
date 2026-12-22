//! Challenger metrics constants.

base_metrics::define_metrics! {
    base_challenger,
    struct = ChallengerMetrics,

    #[describe("Challenger is running")]
    up: gauge,

    #[describe("Total number of factory game indices evaluated during scanning")]
    games_scanned_total: counter,

    #[describe(
        "Total newly observed post-anchor non-resolved factory games skipped by the scanner because their game type is not in the configured allowlist"
    )]
    #[label(name = "game_type")]
    unconfigured_games_skipped_total: counter,

    #[describe(
        "Latest factory index scanned by the game scanner; absent until the first scan completes"
    )]
    #[no_zero]
    scan_head: gauge,

    #[describe("Total number of games found to be invalid during validation")]
    games_invalid_total: counter,

    #[describe("Total number of validation errors")]
    validation_errors_total: counter,

    #[describe("Total number of structural game validation errors by reason")]
    #[label(
        name = "reason",
        default = [
            "invalid_block_range",
            "unaligned_block_span",
            "checkpoint_count_mismatch",
            "claimed_root_mismatch",
        ]
    )]
    structural_validation_errors_total: counter,

    #[describe("Latency in seconds for output root validation")]
    validation_latency_seconds: histogram,

    #[describe("Total number of nullify transactions submitted")]
    nullify_tx_submitted_total: counter,

    #[describe("Total number of nullify transaction outcomes")]
    #[label(name = "status", default = ["success", "reverted", "error"])]
    nullify_tx_outcome_total: counter,

    #[describe("Latency in seconds for nullify transaction confirmation")]
    nullify_tx_latency_seconds: histogram,

    #[describe("Total number of challenge transactions submitted")]
    challenge_tx_submitted_total: counter,

    #[describe("Total number of challenge transaction outcomes")]
    #[label(name = "status", default = ["success", "reverted", "error"])]
    challenge_tx_outcome_total: counter,

    #[describe("Latency in seconds for challenge transaction confirmation")]
    challenge_tx_latency_seconds: histogram,

    #[describe("Total number of proof retries after failure")]
    proof_retries_total: counter,

    #[describe(
        "Total number of dispute attempts that exhausted their proof retries"
    )]
    proof_retries_exhausted_total: counter,

    #[describe("Total number of retryable prover session failures by reason")]
    #[label(
        name = "reason",
        default = ["timeout", "malformed", "failed", "tee_validation_failed", "zk_decode_failed"]
    )]
    proof_session_failures_total: counter,

    #[describe("Number of active dispute attempts")]
    pending_proofs: gauge,

    #[describe("Number of invalid dispute games waiting in retry backoff")]
    backed_off_games: gauge,

    #[describe(
        "Total number of ZK dispute proofs the onchain verifier rejected with InvalidProof; \
         the game is ignored, so any increase needs an operator"
    )]
    zk_invalid_proof_total: counter,

    #[describe("Number of games ignored after terminal proof-submission reverts")]
    ignored_games: gauge,

    #[describe("Total number of dispute games ignored by terminal reason")]
    #[label(
        name = "reason",
        default = ["invalid_proof", "invalid_parent_game", "l1_origin_too_old", "zk_decode_failed"]
    )]
    dispute_game_ignored_total: counter,

    #[describe("Total number of TEE proof attempts")]
    tee_proof_attempts_total: counter,

    #[describe("Total number of TEE proofs successfully obtained")]
    tee_proof_obtained_total: counter,

    #[describe("Total number of TEE proof failures that fell back to ZK")]
    tee_proof_fallback_total: counter,

    #[describe("Total number of invalid TEE proposals detected (Path 1)")]
    invalid_tee_proposal_detected_total: counter,

    #[describe("Total number of fraudulent ZK challenges detected (Path 2)")]
    fraudulent_zk_challenge_detected_total: counter,

    #[describe("Total number of invalid ZK proposals detected (Path 3)")]
    invalid_zk_proposal_detected_total: counter,

    #[describe("Total number of invalid dual proposals detected (Path 4)")]
    invalid_dual_proposal_detected_total: counter,

    #[describe("Total number of resolve transaction outcomes")]
    #[label(name = "status", default = ["success", "reverted", "error", "already_resolved", "fallback_rejected", "deferred"])]
    resolve_tx_outcome_total: counter,

    #[describe("Total number of claimCredit transactions submitted")]
    claim_credit_tx_submitted_total: counter,

    #[describe("Total number of claimCredit transaction outcomes")]
    #[label(name = "status", default = ["success", "reverted", "error"])]
    claim_credit_tx_outcome_total: counter,

    #[describe("Latency in seconds for bond transaction confirmation")]
    bond_tx_latency_seconds: histogram,

    #[describe("Total number of bonds successfully claimed")]
    bonds_completed_total: counter,

    #[describe("Total bond discovery scans performed")]
    #[label(name = "scan_type", default = ["full"])]
    bond_discovery_scans_total: counter,

    #[describe("Total claimable games found by bond discovery")]
    bond_discovery_games_found_total: counter,

    #[describe("Total bond evaluation failures by error type")]
    #[label(name = "error_type", default = ["game_fetch", "bond_read", "phase_read", "ancestor_read"])]
    bond_evaluation_errors_total: counter,

    #[describe("Total anchor state update transaction outcomes")]
    #[label(name = "status", default = ["success", "error", "skipped"])]
    anchor_update_tx_outcome_total: counter,

    #[describe(
        "L2 block number of the most recent anchor state successfully advanced by this challenger. \
         Monotonically increases as the challenger drives the anchor forward; absent until the \
         first successful setAnchorState() observation."
    )]
    #[no_zero]
    anchor_l2_block_number: gauge,

    #[describe(
        "Elapsed time in seconds from a resolved game's L2 block timestamp to resolve transaction confirmation"
    )]
    game_finality_time_seconds: histogram,

    #[describe("Challenger account balance in wei")]
    #[no_zero]
    account_balance_wei: gauge,
}

impl ChallengerMetrics {
    /// Label value for a successfully confirmed transaction.
    pub const STATUS_SUCCESS: &str = "success";

    /// Label value for a reverted transaction.
    pub const STATUS_REVERTED: &str = "reverted";

    /// Label value for a transaction that failed to send.
    pub const STATUS_ERROR: &str = "error";

    /// Label value when a resolve was skipped because the game was already
    /// resolved onchain (e.g. by another actor).
    pub const STATUS_ALREADY_RESOLVED: &str = "already_resolved";

    /// Label value when the simulation of a speculative fallback resolve reverted with
    /// `ParentGameNotResolved()`, so no transaction was sent. It is expected while the stalled
    /// ancestor of the game is neither blacklisted nor retired.
    pub const STATUS_FALLBACK_REJECTED: &str = "fallback_rejected";

    /// Label value when a queued resolve was not sent because the resolve queued for its parent
    /// in the same scan failed or left the parent unresolved. A later scan retries it.
    pub const STATUS_DEFERRED: &str = "deferred";

    /// Label value when an anchor update was skipped (game not eligible).
    pub const STATUS_SKIPPED: &str = "skipped";

    /// Label value for a game fetch failure during bond evaluation.
    pub const EVAL_ERROR_GAME_FETCH: &str = "game_fetch";

    /// Label value for a bond recipient/zk prover read failure.
    pub const EVAL_ERROR_BOND_READ: &str = "bond_read";

    /// Label value for a bond phase determination failure.
    pub const EVAL_ERROR_PHASE_READ: &str = "phase_read";

    /// Label value for a `parentAddress`, `resolvedAt` or `gameOver` read that failed while
    /// walking the ancestors of an owned game. The owned game gets no resolve in that scan.
    /// Running out of the scan's read budget is counted as [`Self::EVAL_ERROR_ANCESTOR_BUDGET`].
    pub const EVAL_ERROR_ANCESTOR_READ: &str = "ancestor_read";

    /// Label value for a discovery scan whose ancestor walks ran out of the scan's read budget,
    /// counted once per scan. The chains left unread wait for a later scan.
    pub const EVAL_ERROR_ANCESTOR_BUDGET: &str = "ancestor_budget";

    /// Label value for a prover session that exceeded its time budget.
    pub const PROOF_FAILURE_TIMEOUT: &str = "timeout";

    /// Label value for a prover session that returned `Succeeded` without a
    /// usable result payload.
    pub const PROOF_FAILURE_MALFORMED: &str = "malformed";

    /// Label value for a prover session that explicitly reported `Failed`.
    pub const PROOF_FAILURE_FAILED: &str = "failed";

    /// Label value for a TEE proof whose result failed local validation
    /// (e.g. signature or root mismatch) and is being retried via the ZK
    /// fallback path.
    pub const PROOF_FAILURE_TEE_VALIDATION: &str = "tee_validation_failed";

    /// Label value for a ZK proof whose `Succeeded` result failed local receipt decoding.
    pub const PROOF_FAILURE_ZK_DECODE: &str = "zk_decode_failed";

    /// Label value for a game ignored after an onchain `InvalidProof` revert.
    pub const IGNORE_REASON_INVALID_PROOF: &str = "invalid_proof";

    /// Label value for a game ignored after an onchain `InvalidParentGame` revert.
    pub const IGNORE_REASON_INVALID_PARENT_GAME: &str = "invalid_parent_game";

    /// Label value for a game ignored after an onchain `L1OriginTooOld` revert.
    pub const IGNORE_REASON_L1_ORIGIN_TOO_OLD: &str = "l1_origin_too_old";

    /// Label value for a game ignored after a repeated corrupt or missing `Succeeded` ZK proof.
    pub const IGNORE_REASON_ZK_DECODE_FAILED: &str = "zk_decode_failed";

    /// Label value when `starting_block_number >= l2_block_number`.
    pub const STRUCTURAL_ERROR_INVALID_BLOCK_RANGE: &str = "invalid_block_range";

    /// Label value when `(l2_block_number - starting_block_number)` is not a multiple of
    /// `intermediate_block_interval`.
    pub const STRUCTURAL_ERROR_UNALIGNED_BLOCK_SPAN: &str = "unaligned_block_span";

    /// Label value when `intermediate_roots.len()` disagrees with the expected checkpoint count.
    pub const STRUCTURAL_ERROR_CHECKPOINT_COUNT_MISMATCH: &str = "checkpoint_count_mismatch";

    /// Label value when the final intermediate root disagrees with the game's `claimed_root`.
    pub const STRUCTURAL_ERROR_CLAIMED_ROOT_MISMATCH: &str = "claimed_root_mismatch";
}

#[cfg(all(test, feature = "metrics"))]
mod tests {
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::ChallengerMetrics;

    #[test]
    fn balance_is_absent_until_observed_including_zero() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            ChallengerMetrics::init();
            assert!(
                !snapshotter.snapshot().into_vec().iter().any(|(key, _, _, _)| {
                    key.key().name() == "base_challenger.account_balance_wei"
                }),
                "balance must be absent before a successful read"
            );

            ChallengerMetrics::account_balance_wei().set(0.0);
            assert!(
                snapshotter.snapshot().into_vec().iter().any(|(key, _, _, value)| {
                    key.kind() == MetricKind::Gauge
                        && key.key().name() == "base_challenger.account_balance_wei"
                        && *value == DebugValue::Gauge(0.0.into())
                }),
                "an observed zero balance must be published"
            );
        });
    }

    #[test]
    fn scan_head_is_absent_until_observed_including_zero() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            ChallengerMetrics::init();
            assert!(
                !snapshotter
                    .snapshot()
                    .into_vec()
                    .iter()
                    .any(|(key, _, _, _)| key.key().name() == "base_challenger.scan_head"),
                "scan_head must be absent before the first scan completes"
            );

            ChallengerMetrics::scan_head().set(0.0);
            assert!(
                snapshotter.snapshot().into_vec().iter().any(|(key, _, _, value)| {
                    key.kind() == MetricKind::Gauge
                        && key.key().name() == "base_challenger.scan_head"
                        && *value == DebugValue::Gauge(0.0.into())
                }),
                "an observed zero scan_head must be published"
            );

            ChallengerMetrics::scan_head().set(42.0);
            assert!(
                snapshotter.snapshot().into_vec().iter().any(|(key, _, _, value)| {
                    key.kind() == MetricKind::Gauge
                        && key.key().name() == "base_challenger.scan_head"
                        && *value == DebugValue::Gauge(42.0.into())
                }),
                "an observed non-zero scan_head must be published"
            );
        });
    }
}
