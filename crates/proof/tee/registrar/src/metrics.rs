//! Registrar metrics constants.

use crate::CertKind;

base_metrics::define_metrics! {
    base_registrar,
    struct = RegistrarMetrics,

    #[describe("Registrar is running")]
    up: gauge,

    #[describe("Total number of signer registrations submitted")]
    registrations_total: counter,

    #[describe("Total number of signer deregistrations submitted")]
    deregistrations_total: counter,

    #[describe("Total number of successful discovery cycles")]
    discovery_success_total: counter,

    #[describe("Total number of processing errors encountered")]
    processing_errors_total: counter,

    #[describe("Total number of CRL checks performed")]
    crl_checks_total: counter,

    #[describe("CRL chain checks by outcome; partial failures with revocation record both revoked and indeterminate")]
    #[label(name = "outcome", default = ["clean", "revoked", "indeterminate"])]
    crl_check_outcomes_total: counter,

    #[describe("Total number of certificate revocations detected via CRL")]
    crl_revocations_detected: counter,

    #[describe("Per-check CRL errors by bounded failure reason")]
    #[label(name = "reason", default = ["certificate", "host_not_allowed", "fetch", "http_status", "response_too_large", "parse", "signature", "issuer_mismatch", "validity", "extension", "rollback", "internal"])]
    crl_errors_total: counter,

    #[describe("In-memory CRL cache lookups by outcome")]
    #[label(name = "outcome", default = ["hit", "miss"])]
    crl_cache_lookups_total: counter,

    #[describe("Earliest nextUpdate Unix timestamp in seconds across cached verified CRLs")]
    #[no_zero]
    crl_min_next_update_timestamp_secs: gauge,

    #[describe("Total number of onchain durable revocation pre-checks performed")]
    onchain_revocation_checks_total: counter,

    #[describe("Total number of intermediates rejected by the onchain durable revocation sentinel")]
    onchain_revocations_detected: counter,

    #[describe("Total number of revokeCert transaction submission failures")]
    revoke_cert_tx_failures: counter,

    #[describe("Total number of revokeCert transactions that landed onchain but reverted")]
    revoke_cert_reverted_total: counter,

    #[describe("Total number of successful revokeCert transactions")]
    revoke_cert_success_total: counter,

    #[describe("Registrar L1 account balance in wei")]
    #[no_zero]
    account_balance_wei: gauge,

    #[describe("Total number of signer-registration tasks spawned by the run() loop")]
    proof_tasks_spawned: counter,

    #[describe("Total number of signer-registration tasks the run() loop intentionally cancelled (vanished/ineligible instances or shutdown). Records the cancel intent; the task still terminates as a `completed` outcome.")]
    proof_tasks_cancelled: counter,

    #[describe("Total number of signer-registration tasks that ran to terminal state (success, error, panic, or cooperative cancellation)")]
    proof_tasks_completed: counter,

    #[describe("Total number of signer-registration tasks that ran to terminal state by outcome")]
    #[label(name = "outcome", default = ["succeeded", "failed", "cancelled", "join_error"])]
    proof_tasks_completed_total: counter,

    #[describe("Number of signer-registration tasks currently in-flight in the run() loop")]
    proof_tasks_pending: gauge,

    #[describe("Number of prover instances discovered in the latest successful discovery cycle")]
    discovered_instances_count: gauge,

    #[describe("Number of active signer addresses in the latest successful discovery cycle")]
    active_signers_count: gauge,

    #[describe("Number of signer addresses eligible for registration in the latest successful discovery cycle")]
    registerable_signers_count: gauge,

    #[describe("Number of unresolved prover instances in the latest successful discovery cycle")]
    unresolved_instances_count: gauge,

    #[describe("Total number of Registrar registration lifecycle stage observations")]
    #[label(name = "stage", default = ["already_registered", "proof_started", "proof_succeeded", "proof_failed", "proof_cancelled", "proof_invalid", "proof_stale", "tx_submitted", "tx_retry", "tx_succeeded", "tx_failed", "tx_reverted", "tx_observed_registered"])]
    registration_stage_total: counter,

    #[describe("P-384 inverse-hint stream size in bytes, sampled once per registration attempt")]
    #[label(name = "kind", default = ["ca", "leaf", "attestation"])]
    hint_size_bytes: histogram,

    #[describe("Certificate cache lookups by kind and outcome")]
    #[label(name = "kind", default = ["ca", "leaf"])]
    #[label(name = "outcome", default = ["hit", "miss"])]
    cert_cache_lookup_total: counter,

    #[describe("Certificate cache transactions by kind and outcome")]
    #[label(name = "kind", default = ["ca", "leaf"])]
    #[label(name = "outcome", default = ["submitted", "succeeded", "reverted", "retry", "failed", "observed_cached", "cancelled"])]
    cert_cache_tx_total: counter,
}

impl RegistrarMetrics {
    /// All applicable CRL checks succeeded without revocation.
    pub const CRL_OUTCOME_CLEAN: &'static str = "clean";
    /// At least one certificate was confirmed revoked.
    pub const CRL_OUTCOME_REVOKED: &'static str = "revoked";
    /// At least one CRL check failed to determine revocation status.
    pub const CRL_OUTCOME_INDETERMINATE: &'static str = "indeterminate";

    /// Signer-registration task completed successfully.
    pub const PROOF_TASK_OUTCOME_SUCCEEDED: &'static str = "succeeded";
    /// Signer-registration task completed with an error.
    pub const PROOF_TASK_OUTCOME_FAILED: &'static str = "failed";
    /// Signer-registration task completed after cooperative cancellation.
    pub const PROOF_TASK_OUTCOME_CANCELLED: &'static str = "cancelled";
    /// Signer-registration task failed to join because it panicked or was aborted.
    pub const PROOF_TASK_OUTCOME_JOIN_ERROR: &'static str = "join_error";

    /// Signer was already registered before this task started hint generation.
    pub const REGISTRATION_STAGE_ALREADY_REGISTERED: &'static str = "already_registered";
    /// Registrar started hint generation for a signer.
    pub const REGISTRATION_STAGE_PROOF_STARTED: &'static str = "proof_started";
    /// Hint generation completed successfully.
    pub const REGISTRATION_STAGE_PROOF_SUCCEEDED: &'static str = "proof_succeeded";
    /// Hint generation failed.
    pub const REGISTRATION_STAGE_PROOF_FAILED: &'static str = "proof_failed";
    /// Hint generation was cancelled.
    pub const REGISTRATION_STAGE_PROOF_CANCELLED: &'static str = "proof_cancelled";
    /// Registration material failed local validation before transaction submission.
    pub const REGISTRATION_STAGE_PROOF_INVALID: &'static str = "proof_invalid";
    /// Registration material became stale before transaction submission.
    pub const REGISTRATION_STAGE_PROOF_STALE: &'static str = "proof_stale";
    /// Registrar submitted a registration transaction candidate.
    pub const REGISTRATION_STAGE_TX_SUBMITTED: &'static str = "tx_submitted";
    /// Registrar scheduled a retry after a retryable transaction submission failure.
    pub const REGISTRATION_STAGE_TX_RETRY: &'static str = "tx_retry";
    /// Registration transaction succeeded.
    pub const REGISTRATION_STAGE_TX_SUCCEEDED: &'static str = "tx_succeeded";
    /// Registration transaction submission failed permanently.
    pub const REGISTRATION_STAGE_TX_FAILED: &'static str = "tx_failed";
    /// Registration transaction was included but reverted.
    pub const REGISTRATION_STAGE_TX_REVERTED: &'static str = "tx_reverted";
    /// Signer was observed registered after a transaction submission error.
    pub const REGISTRATION_STAGE_TX_OBSERVED_REGISTERED: &'static str = "tx_observed_registered";

    /// Records a signer-registration task's terminal outcome.
    pub fn record_proof_task_completed(outcome: &'static str) {
        Self::proof_tasks_completed_total(outcome).increment(1);
    }

    /// Records a registration lifecycle stage.
    pub fn record_registration_stage(stage: &'static str) {
        Self::registration_stage_total(stage).increment(1);
    }

    /// Bounded label for a certificate-cache kind.
    pub const CERT_KIND_CA: &'static str = "ca";
    /// Bounded label for a leaf certificate.
    pub const CERT_KIND_LEAF: &'static str = "leaf";
    /// Bounded label for the attestation signature hint stream.
    pub const HINT_KIND_ATTESTATION: &'static str = "attestation";

    /// Cache lookup found a usable cached certificate.
    pub const CACHE_LOOKUP_HIT: &'static str = "hit";
    /// Cache lookup found no usable cached certificate.
    pub const CACHE_LOOKUP_MISS: &'static str = "miss";

    /// Cache transaction was submitted.
    pub const TX_OUTCOME_SUBMITTED: &'static str = "submitted";
    /// Cache transaction succeeded and produced a usable cached certificate.
    pub const TX_OUTCOME_SUCCEEDED: &'static str = "succeeded";
    /// Cache transaction was included but reverted.
    pub const TX_OUTCOME_REVERTED: &'static str = "reverted";
    /// Registrar scheduled a retry after a retryable cache-transaction failure.
    pub const TX_OUTCOME_RETRY: &'static str = "retry";
    /// Cache transaction failed permanently, or its receipt succeeded without a usable certificate.
    pub const TX_OUTCOME_FAILED: &'static str = "failed";
    /// Certificate was observed cached after an ambiguous cache transaction.
    pub const TX_OUTCOME_OBSERVED_CACHED: &'static str = "observed_cached";
    /// Cache transaction was abandoned because the signer task was cancelled after send.
    pub const TX_OUTCOME_CANCELLED: &'static str = "cancelled";

    /// Returns the bounded cache-kind label for `kind`.
    pub const fn cert_kind_label(kind: CertKind) -> &'static str {
        match kind {
            CertKind::Ca => Self::CERT_KIND_CA,
            CertKind::Leaf => Self::CERT_KIND_LEAF,
        }
    }

    /// Records one hint-stream size sample.
    pub fn record_hint_size(kind: &'static str, size_bytes: usize) {
        Self::hint_size_bytes(kind).record(size_bytes as f64);
    }

    /// Records a certificate-cache lookup.
    pub fn record_cache_lookup(kind: CertKind, hit: bool) {
        Self::cert_cache_lookup_total(
            Self::cert_kind_label(kind),
            if hit { Self::CACHE_LOOKUP_HIT } else { Self::CACHE_LOOKUP_MISS },
        )
        .increment(1);
    }

    /// Records a certificate-cache transaction outcome.
    pub fn record_cache_tx(kind: CertKind, outcome: &'static str) {
        Self::cert_cache_tx_total(Self::cert_kind_label(kind), outcome).increment(1);
    }

    /// Records a per-check CRL error under its bounded failure reason.
    pub fn record_crl_error(reason: &'static str) {
        Self::crl_errors_total(reason).increment(1);
    }

    /// Records an in-memory CRL cache lookup.
    pub fn record_crl_cache_lookup(hit: bool) {
        Self::crl_cache_lookups_total(if hit {
            Self::CACHE_LOOKUP_HIT
        } else {
            Self::CACHE_LOOKUP_MISS
        })
        .increment(1);
    }
}

#[cfg(all(test, feature = "metrics"))]
mod tests {
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::RegistrarMetrics;

    #[test]
    fn balance_is_absent_until_observed_including_zero() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            RegistrarMetrics::init();
            assert!(
                !snapshotter.snapshot().into_vec().iter().any(|(key, _, _, _)| {
                    key.key().name() == "base_registrar.account_balance_wei"
                }),
                "balance must be absent before a successful read"
            );

            RegistrarMetrics::account_balance_wei().set(0.0);
            assert!(
                snapshotter.snapshot().into_vec().iter().any(|(key, _, _, value)| {
                    key.kind() == MetricKind::Gauge
                        && key.key().name() == "base_registrar.account_balance_wei"
                        && *value == DebugValue::Gauge(0.0.into())
                }),
                "an observed zero balance must be published"
            );
        });
    }

    #[test]
    fn crl_min_next_update_timestamp_is_absent_until_observed() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            RegistrarMetrics::init();
            assert!(
                !snapshotter.snapshot().into_vec().iter().any(|(key, _, _, _)| {
                    key.key().name() == "base_registrar.crl_min_next_update_timestamp_secs"
                }),
                "crl_min_next_update_timestamp_secs must be absent before the first verified CRL"
            );

            RegistrarMetrics::crl_min_next_update_timestamp_secs().set(1_750_003_600.0);
            assert!(
                snapshotter.snapshot().into_vec().iter().any(|(key, _, _, value)| {
                    key.kind() == MetricKind::Gauge
                        && key.key().name() == "base_registrar.crl_min_next_update_timestamp_secs"
                        && *value == DebugValue::Gauge(1_750_003_600.0.into())
                }),
                "an observed nextUpdate timestamp must be published"
            );
        });
    }
}
