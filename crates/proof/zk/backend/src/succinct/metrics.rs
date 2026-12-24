//! Metrics for the ZK proving backend.

base_metrics::define_metrics! {
    base_proof_zk_backend,
    struct = ZkBackendMetrics,

    #[describe("Duration of local pre-submission SP1 proof verification in seconds")]
    #[label(name = "stage", default = ["artifact", "compressed", "plonk", "range_journal"])]
    proof_verification_duration_seconds: histogram,

    #[describe("Total local pre-submission SP1 proof verifications by stage and outcome")]
    #[label(name = "stage", default = ["artifact", "compressed", "plonk", "range_journal"])]
    #[label(
        name = "outcome",
        default = [
            "ok",
            "artifact_decode",
            "wrong_stage",
            "tee_unsupported",
            "invalid_request",
            "invalid_schedule",
            "decode_error",
            "invalid_journal",
            "invalid_plonk",
            "sp1_error",
            "panic"
        ]
    )]
    proof_verification_total: counter,
}

impl ZkBackendMetrics {
    /// Stage label for raw proof artifact decompression, size-limit, and bincode decoding.
    pub const STAGE_ARTIFACT: &str = "artifact";
    /// Stage label for compressed (STARK) range proof verification.
    pub const STAGE_COMPRESSED: &str = "compressed";
    /// Stage label for PLONK (SNARK) aggregation proof verification.
    pub const STAGE_PLONK: &str = "plonk";
    /// Stage label for range journal-only verification on the SNARK fallback path.
    pub const STAGE_RANGE_JOURNAL: &str = "range_journal";

    /// Verification succeeded.
    pub const OUTCOME_OK: &str = "ok";
    /// Raw proof artifact failed decompression, exceeded the size limit, or failed bincode decode.
    pub const OUTCOME_ARTIFACT_DECODE: &str = "artifact_decode";
    /// Downloaded proof had the wrong SP1 stage variant.
    pub const OUTCOME_WRONG_STAGE: &str = "wrong_stage";
    /// Downloaded proof unexpectedly carried a TEE-2FA seal.
    pub const OUTCOME_TEE_UNSUPPORTED: &str = "tee_unsupported";
    /// Request range validation failed.
    pub const OUTCOME_INVALID_REQUEST: &str = "invalid_request";
    /// Rollup schedule timing validation failed.
    pub const OUTCOME_INVALID_SCHEDULE: &str = "invalid_schedule";
    /// Bincode public values decoding failed.
    pub const OUTCOME_DECODE_ERROR: &str = "decode_error";
    /// Committed journal violated a structural or request-binding check.
    pub const OUTCOME_INVALID_JOURNAL: &str = "invalid_journal";
    /// PLONK receipt violated a structural, vkey-selector, or SHA-256 digest check.
    pub const OUTCOME_INVALID_PLONK: &str = "invalid_plonk";
    /// Local SP1 cryptographic verification failed.
    pub const OUTCOME_SP1_ERROR: &str = "sp1_error";
    /// Blocking verification task panicked.
    pub const OUTCOME_PANIC: &str = "panic";
}
