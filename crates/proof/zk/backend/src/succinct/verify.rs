//! Pre-submission verification for downloaded Succinct SP1 proofs.

use std::{
    borrow::Borrow,
    future::Future,
    sync::{Arc, OnceLock},
    time::Instant,
};

use alloy_primitives::{Address, B256, U256, hex, keccak256};
use alloy_sol_types::SolValue;
use base_common_genesis::RollupConfig;
use base_proof::{BootInfo, OracleProviderError};
use base_proof_zk_host::{ZkDownloadRequest, ZkProverError};
use base_proof_zk_utils::{
    boot::{BootInfoStruct, hash_rollup_config},
    types::AggregationOutputs,
};
use base_prover_service_protocol::{
    ProofResult, SnarkPlonkProofResult, ZkProofRequest, ZkProofResult, ZkRangeError, ZkVm,
};
use sha2::{Digest, Sha256};
use slop_algebra::PrimeField32;
use sp1_recursion_executor::{RECURSIVE_PROOF_NUM_PV_ELTS, RecursionPublicValues};
use sp1_sdk::{
    HashableKey, ProofFromNetwork, SP1Proof, SP1ProofWithPublicValues, SP1VerifyingKey,
    blocking::{LightProver, Prover as _},
};
use thiserror::Error;
use tracing::{debug, warn};

use crate::succinct::ZkBackendMetrics;

/// Errors raised when a downloaded SP1 proof fails pre-submission verification.
#[derive(Debug, Error)]
pub enum ProofVerificationError {
    /// The downloaded proof variant does not match the requested proving stage.
    #[error("wrong proof stage: expected {expected}, got {actual}")]
    WrongProofStage {
        /// Expected SP1 proof variant name.
        expected: &'static str,
        /// Actual SP1 proof variant name.
        actual: &'static str,
    },
    /// The downloaded receipt unexpectedly carries a TEE-2FA proof.
    #[error("receipt carries a TEE-2FA proof; TEE-prefixed seals are not supported")]
    TeeProofNotSupported,
    /// The proof request range itself is invalid.
    #[error("invalid proof request range: {0}")]
    InvalidRequestRange(#[source] ZkRangeError),
    /// The request or rollup config failed `BootInfo` schedule-timing validation.
    #[error("invalid proof schedule configuration: {0}")]
    InvalidSchedule(#[source] OracleProviderError),
    /// The compressed proof public values could not be decoded into [`BootInfoStruct`].
    #[error("failed to decode range proof public values: {0}")]
    DecodePublicValues(#[source] bincode::error::DecodeError),
    /// The committed proof journal violated a structural or request-binding check.
    #[error("{0}")]
    InvalidJournal(String),
    /// The PLONK proof payload violated a structural or verifier-selector check.
    #[error("{0}")]
    InvalidPlonkProof(String),
    /// Local SP1 cryptographic proof verification failed.
    #[error("SP1 local proof verification failed: {0}")]
    Sp1Verification(String),
}

impl ProofVerificationError {
    /// Returns the bounded Prometheus metric outcome label for this verification error.
    pub const fn metric_outcome(&self) -> &'static str {
        match self {
            Self::WrongProofStage { .. } => ZkBackendMetrics::OUTCOME_WRONG_STAGE,
            Self::TeeProofNotSupported => ZkBackendMetrics::OUTCOME_TEE_UNSUPPORTED,
            Self::InvalidRequestRange(_) => ZkBackendMetrics::OUTCOME_INVALID_REQUEST,
            Self::InvalidSchedule(_) => ZkBackendMetrics::OUTCOME_INVALID_SCHEDULE,
            Self::DecodePublicValues(_) => ZkBackendMetrics::OUTCOME_DECODE_ERROR,
            Self::InvalidJournal(_) => ZkBackendMetrics::OUTCOME_INVALID_JOURNAL,
            Self::InvalidPlonkProof(_) => ZkBackendMetrics::OUTCOME_INVALID_PLONK,
            Self::Sp1Verification(_) => ZkBackendMetrics::OUTCOME_SP1_ERROR,
        }
    }
}

/// Verifying keys and committed chain hash required to verify downloaded SP1 proofs.
#[derive(Clone)]
pub struct SuccinctVerificationKeys {
    /// Range program verification key.
    pub range_vk: Arc<SP1VerifyingKey>,
    /// Aggregation program verification key.
    pub aggregation_vk: Arc<SP1VerifyingKey>,
    /// Effective rollup config mirroring `BootInfo::load`, used to derive `scheduleId`.
    pub rollup_config: Arc<RollupConfig>,
    /// Committed `PerChainConfig` hash expected in range proof `rollupConfigHash` journals.
    pub committed_rollup_config_hash: B256,
}

impl SuccinctVerificationKeys {
    /// Builds verification keys from `range_vk`, `aggregation_vk`, and an effective [`RollupConfig`].
    pub fn new(
        range_vk: SP1VerifyingKey,
        aggregation_vk: SP1VerifyingKey,
        rollup_config: RollupConfig,
    ) -> Self {
        let committed_rollup_config_hash = hash_rollup_config(&rollup_config);
        Self {
            range_vk: Arc::new(range_vk),
            aggregation_vk: Arc::new(aggregation_vk),
            rollup_config: Arc::new(rollup_config),
            committed_rollup_config_hash,
        }
    }
}

impl std::fmt::Debug for SuccinctVerificationKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SuccinctVerificationKeys")
            .field("range_vk", &self.range_vk.bytes32())
            .field("aggregation_vk", &self.aggregation_vk.bytes32())
            .field("chain_id", &self.rollup_config.l2_chain_id.id())
            .field("committed_rollup_config_hash", &self.committed_rollup_config_hash)
            .finish()
    }
}

/// Validates downloaded SP1 proofs against their request before aggregation or submission.
#[derive(Debug, Clone, Copy)]
pub struct SuccinctProofVerifier;

impl SuccinctProofVerifier {
    /// Expected byte length of the aggregation (SNARK) journal digest (`keccak256`).
    pub const SNARK_JOURNAL_DIGEST_LEN: usize = 32;
    /// Maximum byte size allowed when bincode-decoding a compressed range proof's public values.
    ///
    /// Caps untrusted length prefixes (such as `BootInfoStruct::intermediateRoots`) before bincode
    /// allocates memory, preventing a corrupt or hostile receipt from aborting the worker process.
    pub const MAX_RANGE_PUBLIC_VALUES_BYTES: usize = 16 * 1024 * 1024;
    /// Maximum byte size allowed when downloading or bincode-decoding a proof artifact.
    ///
    /// Caps untrusted HTTP bodies and bincode length prefixes before allocation so a corrupt or
    /// hostile artifact fails with [`ZkProverError::Verification`] instead of aborting the worker
    /// process with OOM.
    pub const MAX_PROOF_ARTIFACT_BYTES: usize = 256 * 1024 * 1024;

    /// Returns a human-readable stage name for an [`SP1Proof`] variant.
    pub const fn proof_stage_name(proof: &SP1Proof) -> &'static str {
        match proof {
            SP1Proof::Core(_) => "Core",
            SP1Proof::Compressed(_) => "Compressed",
            SP1Proof::Plonk(_) => "Plonk",
            SP1Proof::Groth16(_) => "Groth16",
        }
    }

    /// Returns the `sha256` hash of the pinned SP1 PLONK verifying key (`PLONK_VK_BYTES`).
    pub fn expected_plonk_vkey_hash() -> B256 {
        static PLONK_VK_HASH: OnceLock<B256> = OnceLock::new();
        *PLONK_VK_HASH.get_or_init(|| {
            let digest: [u8; 32] = Sha256::digest(*sp1_verifier::PLONK_VK_BYTES).into();
            B256::from(digest)
        })
    }

    /// Computes the 32-byte journal digest that the aggregation program commits for a single
    /// verified range proof, matching `crates/proof/zk/programs/succinct/aggregation/src/main.rs`.
    pub fn expected_aggregation_digest(
        boot_info: &BootInfoStruct,
        range_vk: &SP1VerifyingKey,
        prover_address: Address,
    ) -> B256 {
        let outputs = AggregationOutputs {
            proverAddress: prover_address,
            l1Head: boot_info.l1Head,
            l2PreRoot: boot_info.l2PreRoot,
            startingL2SequenceNumber: boot_info.l2PreBlockNumber,
            l2PostRoot: boot_info.l2PostRoot,
            endingL2SequenceNumber: boot_info.l2BlockNumber,
            intermediateRoots: boot_info.intermediateRoots.clone(),
            rollupConfigHash: boot_info.rollupConfigHash,
            imageHash: B256::from(range_vk.hash_bytes()),
            scheduleId: boot_info.scheduleId,
        };
        keccak256(outputs.abi_encode_packed())
    }

    /// Returns the process-wide blocking [`LightProver`] used for local SP1 proof verification.
    pub fn light_verifier() -> &'static LightProver {
        static LIGHT_VERIFIER: OnceLock<LightProver> = OnceLock::new();
        LIGHT_VERIFIER.get_or_init(LightProver::new)
    }

    /// Classifies a Tokio blocking-pool [`tokio::task::JoinError`].
    ///
    /// A panic inside local SP1 verification (for example unguarded assertions in
    /// `sp1-hypercube`'s shard verifier on malformed compressed proofs) is classified as
    /// [`ZkProverError::Verification`] so the worker marks the session for resubmission and
    /// abandons the job instead of retrying the same corrupt artifact forever. Cancellation or
    /// runtime shutdown stays transient [`ZkProverError::Backend`].
    pub fn classify_join_error(
        backend_session_id: &str,
        stage: &'static str,
        error: tokio::task::JoinError,
    ) -> ZkProverError {
        if error.is_panic() {
            ZkBackendMetrics::proof_verification_total(stage, ZkBackendMetrics::OUTCOME_PANIC)
                .increment(1);
            warn!(
                backend_session_id = %backend_session_id,
                stage = %stage,
                error = %error,
                "local SP1 proof verification task panicked"
            );
            return ZkProverError::Verification {
                backend_session_id: backend_session_id.to_owned(),
                source: Box::new(ProofVerificationError::Sp1Verification(format!(
                    "{stage} verification task panicked: {error}"
                ))),
            };
        }

        ZkProverError::Backend(
            std::io::Error::other(format!("{stage} verification task cancelled: {error}")).into(),
        )
    }

    /// Runs a blocking verification task on Tokio's blocking pool.
    pub async fn run_blocking_task<T, F>(
        backend_session_id: &str,
        stage: &'static str,
        task: F,
    ) -> Result<T, ZkProverError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, ZkProverError> + Send + 'static,
    {
        tokio::task::spawn_blocking(task)
            .await
            .map_err(|error| Self::classify_join_error(backend_session_id, stage, error))?
    }

    /// Records a raw proof artifact decode, decompression, or size-limit rejection.
    pub fn record_artifact_decode_failure(backend_session_id: &str, detail: &str) {
        ZkBackendMetrics::proof_verification_total(
            ZkBackendMetrics::STAGE_ARTIFACT,
            ZkBackendMetrics::OUTCOME_ARTIFACT_DECODE,
        )
        .increment(1);
        warn!(
            backend_session_id = %backend_session_id,
            stage = %ZkBackendMetrics::STAGE_ARTIFACT,
            outcome = %ZkBackendMetrics::OUTCOME_ARTIFACT_DECODE,
            error = %detail,
            "downloaded SP1 proof artifact failed pre-verification decode"
        );
    }

    /// Bincode-decodes a downloaded [`ProofFromNetwork`] artifact on Tokio's blocking pool with a
    /// strict allocation cap, classifying size-limit, decode, and panic failures as
    /// [`ZkProverError::Verification`].
    pub async fn decode_proof_artifact_async(
        bytes: Vec<u8>,
        backend_session_id: &str,
        backend_label: &'static str,
    ) -> Result<SP1ProofWithPublicValues, ZkProverError> {
        let started_at = Instant::now();
        if bytes.len() > Self::MAX_PROOF_ARTIFACT_BYTES {
            let detail = format!(
                "{backend_label} proof artifact size {} bytes exceeds maximum {} bytes",
                bytes.len(),
                Self::MAX_PROOF_ARTIFACT_BYTES
            );
            ZkBackendMetrics::proof_verification_duration_seconds(ZkBackendMetrics::STAGE_ARTIFACT)
                .record(started_at.elapsed().as_secs_f64());
            Self::record_artifact_decode_failure(backend_session_id, &detail);
            return Err(ZkProverError::Verification {
                backend_session_id: backend_session_id.to_owned(),
                source: detail.into(),
            });
        }

        let decode_result = Self::run_blocking_task(
            backend_session_id,
            ZkBackendMetrics::STAGE_ARTIFACT,
            move || {
                Ok(bincode::serde::decode_from_slice::<ProofFromNetwork, _>(
                    &bytes,
                    bincode::config::legacy().with_limit::<{ Self::MAX_PROOF_ARTIFACT_BYTES }>(),
                )
                .map(|(proof, _)| proof)
                .map_err(|error| {
                    format!("failed to deserialize {backend_label} proof artifact: {error}")
                }))
            },
        )
        .await;

        let elapsed = started_at.elapsed();
        ZkBackendMetrics::proof_verification_duration_seconds(ZkBackendMetrics::STAGE_ARTIFACT)
            .record(elapsed.as_secs_f64());

        match decode_result? {
            Ok(proof) => {
                ZkBackendMetrics::proof_verification_total(
                    ZkBackendMetrics::STAGE_ARTIFACT,
                    ZkBackendMetrics::OUTCOME_OK,
                )
                .increment(1);
                debug!(
                    backend_session_id = %backend_session_id,
                    stage = %ZkBackendMetrics::STAGE_ARTIFACT,
                    elapsed_ms = elapsed.as_millis(),
                    "decoded downloaded SP1 proof artifact"
                );
                Ok(proof.into())
            }
            Err(detail) => {
                Self::record_artifact_decode_failure(backend_session_id, &detail);
                Err(ZkProverError::Verification {
                    backend_session_id: backend_session_id.to_owned(),
                    source: detail.into(),
                })
            }
        }
    }

    fn record_verification_outcome(
        stage: &'static str,
        backend_session_id: &str,
        started_at: Instant,
        result: Result<(), &ProofVerificationError>,
    ) {
        let elapsed = started_at.elapsed();
        ZkBackendMetrics::proof_verification_duration_seconds(stage).record(elapsed.as_secs_f64());
        match result {
            Ok(()) => {
                ZkBackendMetrics::proof_verification_total(stage, ZkBackendMetrics::OUTCOME_OK)
                    .increment(1);
                debug!(
                    backend_session_id = %backend_session_id,
                    stage = %stage,
                    elapsed_ms = elapsed.as_millis(),
                    "verified downloaded SP1 proof"
                );
            }
            Err(error) => {
                let outcome = error.metric_outcome();
                ZkBackendMetrics::proof_verification_total(stage, outcome).increment(1);
                warn!(
                    backend_session_id = %backend_session_id,
                    stage = %stage,
                    outcome = %outcome,
                    elapsed_ms = elapsed.as_millis(),
                    error = %error,
                    "downloaded SP1 proof failed pre-submission verification"
                );
            }
        }
    }

    fn verification_error(
        backend_session_id: &str,
        error: ProofVerificationError,
    ) -> ZkProverError {
        ZkProverError::Verification {
            backend_session_id: backend_session_id.to_owned(),
            source: Box::new(error),
        }
    }

    /// Validates the stage, encoding, and committed [`BootInfoStruct`] of a compressed (STARK)
    /// range proof against `request` and `keys`.
    pub fn verify_compressed_journal(
        proof: &SP1ProofWithPublicValues,
        request: &ZkProofRequest,
        keys: &SuccinctVerificationKeys,
    ) -> Result<BootInfoStruct, ProofVerificationError> {
        if proof.tee_proof.is_some() {
            return Err(ProofVerificationError::TeeProofNotSupported);
        }
        if !matches!(proof.proof, SP1Proof::Compressed(_)) {
            return Err(ProofVerificationError::WrongProofStage {
                expected: "Compressed",
                actual: Self::proof_stage_name(&proof.proof),
            });
        }

        let expected_end_block =
            request.validate_range().map_err(ProofVerificationError::InvalidRequestRange)?;

        // SP1 guest `sp1_zkvm::io::commit` encodes public values with bincode v1 (legacy).
        let raw_pv = proof.public_values.as_slice();
        let (boot_info, decoded): (BootInfoStruct, usize) = bincode::serde::decode_from_slice(
            raw_pv,
            bincode::config::legacy().with_limit::<{ Self::MAX_RANGE_PUBLIC_VALUES_BYTES }>(),
        )
        .map_err(ProofVerificationError::DecodePublicValues)?;
        if decoded != raw_pv.len() {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "range proof public values had trailing bytes: decoded {decoded} of {} bytes",
                raw_pv.len()
            )));
        }

        if boot_info.l2PreBlockNumber != request.start_block_number {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "committed l2PreBlockNumber {} does not match requested start block {}",
                boot_info.l2PreBlockNumber, request.start_block_number
            )));
        }
        if boot_info.l2BlockNumber != expected_end_block {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "committed l2BlockNumber {} does not match requested end block {expected_end_block}",
                boot_info.l2BlockNumber
            )));
        }
        if boot_info.intermediateBlockInterval != request.intermediate_block_interval.get() {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "committed intermediateBlockInterval {} does not match requested interval {}",
                boot_info.intermediateBlockInterval,
                request.intermediate_block_interval.get()
            )));
        }

        for (field, value) in [
            ("l1Head", boot_info.l1Head),
            ("l2PreRoot", boot_info.l2PreRoot),
            ("l2PostRoot", boot_info.l2PostRoot),
            ("rollupConfigHash", boot_info.rollupConfigHash),
        ] {
            if value == B256::ZERO {
                return Err(ProofVerificationError::InvalidJournal(format!(
                    "committed journal field `{field}` must not be zero"
                )));
            }
        }

        if let Some(expected_l1_head) = request.l1_head
            && boot_info.l1Head != expected_l1_head
        {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "committed l1Head {} does not match requested l1_head {expected_l1_head}",
                boot_info.l1Head
            )));
        }
        if boot_info.rollupConfigHash != keys.committed_rollup_config_hash {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "committed rollupConfigHash {} does not match expected {}",
                boot_info.rollupConfigHash, keys.committed_rollup_config_hash
            )));
        }

        let expected_schedule_id = BootInfo::expected_schedule_id(
            &keys.rollup_config,
            expected_end_block,
            request.schedule_l2_block_number,
        )
        .map_err(ProofVerificationError::InvalidSchedule)?;
        if boot_info.scheduleId != expected_schedule_id {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "committed scheduleId {} does not match expected {expected_schedule_id}",
                boot_info.scheduleId
            )));
        }

        let expected_root_count =
            request.number_of_blocks_to_prove / request.intermediate_block_interval;
        let expected_roots_len = usize::try_from(expected_root_count)
            .ok()
            .and_then(|count| count.checked_mul(32))
            .ok_or_else(|| {
                ProofVerificationError::InvalidJournal(format!(
                    "expected intermediateRoots byte length overflows usize for {expected_root_count} roots"
                ))
            })?;
        if boot_info.intermediateRoots.len() != expected_roots_len {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "committed intermediateRoots length {} does not match expected {expected_roots_len} bytes",
                boot_info.intermediateRoots.len()
            )));
        }

        let final_root = B256::from_slice(&boot_info.intermediateRoots[expected_roots_len - 32..]);
        if final_root != boot_info.l2PostRoot {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "final intermediate root {final_root} does not match committed l2PostRoot {}",
                boot_info.l2PostRoot
            )));
        }

        Ok(boot_info)
    }

    /// Ensures a compressed (STARK) proof committed a SHA-256 public-values digest.
    ///
    /// SP1's [`LightProver::verify`] accepts either SHA-256 or Blake3 public-values digests, while
    /// the aggregation guest (`crates/proof/zk/programs/succinct/aggregation/src/main.rs`) always
    /// hashes `BootInfoStruct` with SHA-256 before calling `verify_sp1_proof`.
    pub fn verify_compressed_sha256_digest(
        proof: &SP1ProofWithPublicValues,
    ) -> Result<(), ProofVerificationError> {
        let SP1Proof::Compressed(reduce_proof) = &proof.proof else {
            return Err(ProofVerificationError::WrongProofStage {
                expected: "Compressed",
                actual: Self::proof_stage_name(&proof.proof),
            });
        };
        let raw_pv = reduce_proof.proof.public_values.as_slice();
        if raw_pv.len() != RECURSIVE_PROOF_NUM_PV_ELTS {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "compressed recursion public values length mismatch: expected {RECURSIVE_PROOF_NUM_PV_ELTS} elements, got {}",
                raw_pv.len()
            )));
        }
        let recursion_pv: &RecursionPublicValues<_> = raw_pv.borrow();
        let mut committed_digest = [0u8; 32];
        for (word_idx, word) in recursion_pv.committed_value_digest.iter().enumerate() {
            for (byte_idx, elem) in word.iter().enumerate() {
                committed_digest[word_idx * 4 + byte_idx] = u8::try_from(elem.as_canonical_u32())
                    .map_err(|_| {
                    ProofVerificationError::InvalidJournal(
                        "compressed committed_value_digest element exceeds u8".to_owned(),
                    )
                })?;
            }
        }
        let expected_sha256 = proof.public_values.hash();
        if committed_digest.as_slice() != expected_sha256.as_slice() {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "compressed proof committed_value_digest {} does not match SHA-256 public values digest {}",
                B256::from(committed_digest),
                B256::from_slice(&expected_sha256)
            )));
        }
        Ok(())
    }

    /// Validates a compressed (STARK) range proof's journal and runs local SP1 cryptographic
    /// STARK verification against `keys.range_vk`.
    pub fn verify_compressed(
        proof: &SP1ProofWithPublicValues,
        request: &ZkProofRequest,
        keys: &SuccinctVerificationKeys,
    ) -> Result<BootInfoStruct, ProofVerificationError> {
        let boot_info = Self::verify_compressed_journal(proof, request, keys)?;
        Self::verify_compressed_sha256_digest(proof)?;

        Self::light_verifier()
            .verify(proof, &keys.range_vk, None)
            .map_err(|e| ProofVerificationError::Sp1Verification(e.to_string()))?;

        Ok(boot_info)
    }

    /// Runs [`Self::verify_compressed`] on Tokio's blocking thread pool and maps failures into
    /// [`ZkProverError::Verification`].
    pub async fn verify_compressed_async(
        proof: SP1ProofWithPublicValues,
        keys: &SuccinctVerificationKeys,
        request: ZkProofRequest,
        backend_session_id: &str,
    ) -> Result<(SP1ProofWithPublicValues, BootInfoStruct), ZkProverError> {
        let keys = keys.clone();
        let session_id = backend_session_id.to_owned();
        Self::run_blocking_task(backend_session_id, ZkBackendMetrics::STAGE_COMPRESSED, move || {
            let started_at = Instant::now();
            let result = Self::verify_compressed(&proof, &request, &keys);
            Self::record_verification_outcome(
                ZkBackendMetrics::STAGE_COMPRESSED,
                &session_id,
                started_at,
                result.as_ref().map(|_| ()),
            );
            let boot_info = result.map_err(|e| Self::verification_error(&session_id, e))?;
            Ok((proof, boot_info))
        })
        .await
    }

    /// Runs [`Self::verify_compressed_journal`] on Tokio's blocking thread pool and maps failures
    /// into [`ZkProverError::Verification`].
    pub async fn verify_compressed_journal_async(
        proof: SP1ProofWithPublicValues,
        keys: &SuccinctVerificationKeys,
        request: ZkProofRequest,
        backend_session_id: &str,
    ) -> Result<BootInfoStruct, ZkProverError> {
        let keys = keys.clone();
        let session_id = backend_session_id.to_owned();
        Self::run_blocking_task(
            backend_session_id,
            ZkBackendMetrics::STAGE_RANGE_JOURNAL,
            move || {
                let started_at = Instant::now();
                let result = Self::verify_compressed_journal(&proof, &request, &keys);
                Self::record_verification_outcome(
                    ZkBackendMetrics::STAGE_RANGE_JOURNAL,
                    &session_id,
                    started_at,
                    result.as_ref().map(|_| ()),
                );
                result.map_err(|e| Self::verification_error(&session_id, e))
            },
        )
        .await
    }

    /// Validates the stage, encoding, PLONK verifier selector hash, SHA-256 public-values hash,
    /// and journal digest of a PLONK (SNARK) proof against `request` and `expected_digest`.
    pub fn verify_plonk_structure(
        proof: &SP1ProofWithPublicValues,
        request: &ZkProofRequest,
        expected_digest: B256,
    ) -> Result<B256, ProofVerificationError> {
        request.validate_range().map_err(ProofVerificationError::InvalidRequestRange)?;

        if proof.tee_proof.is_some() {
            return Err(ProofVerificationError::TeeProofNotSupported);
        }
        let SP1Proof::Plonk(plonk) = &proof.proof else {
            return Err(ProofVerificationError::WrongProofStage {
                expected: "Plonk",
                actual: Self::proof_stage_name(&proof.proof),
            });
        };
        if plonk.encoded_proof.is_empty() {
            return Err(ProofVerificationError::InvalidPlonkProof(
                "PLONK proof carries no proof bytes".to_owned(),
            ));
        }
        if plonk.encoded_proof.starts_with("0x") || plonk.encoded_proof.starts_with("0X") {
            return Err(ProofVerificationError::InvalidPlonkProof(
                "PLONK proof hex must not include a 0x prefix".to_owned(),
            ));
        }
        hex::decode(&plonk.encoded_proof).map_err(|e| {
            ProofVerificationError::InvalidPlonkProof(format!("invalid PLONK proof hex: {e}"))
        })?;

        let expected_vkey_hash = Self::expected_plonk_vkey_hash();
        let actual_vkey_hash = B256::from(plonk.plonk_vkey_hash);
        if actual_vkey_hash != expected_vkey_hash {
            return Err(ProofVerificationError::InvalidPlonkProof(format!(
                "PLONK vkey hash {actual_vkey_hash} does not match expected {expected_vkey_hash}"
            )));
        }

        let raw_pv = proof.public_values.as_slice();
        if raw_pv.len() != Self::SNARK_JOURNAL_DIGEST_LEN {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "invalid SNARK journal length: expected {} bytes, got {}",
                Self::SNARK_JOURNAL_DIGEST_LEN,
                raw_pv.len()
            )));
        }

        let digest = B256::from_slice(raw_pv);
        if digest == B256::ZERO {
            return Err(ProofVerificationError::InvalidJournal(
                "committed journal field `journalDigest` must not be zero".to_owned(),
            ));
        }
        if digest != expected_digest {
            return Err(ProofVerificationError::InvalidJournal(format!(
                "committed SNARK journal digest {digest} does not match expected {expected_digest}"
            )));
        }

        // On-chain SP1VerifierPlonk hashes public values with SHA-256 (masked to 253 bits), while
        // SP1's LightProver::verify also accepts Blake3 digests. Parse strictly as an ASCII base-10
        // 256-bit integer (matching sp1-prover's `parse_bn254_public_input`) and reject non-SHA-256
        // commitments.
        let mut expected_pv_hash_bytes: [u8; 32] =
            Sha256::digest(proof.public_values.as_slice()).into();
        expected_pv_hash_bytes[0] &= 0b0001_1111;
        let expected_pv_hash = U256::from_be_bytes(expected_pv_hash_bytes);
        let raw_pv_input = plonk.public_inputs[1].as_str();
        let actual_pv_hash =
            if raw_pv_input.is_empty() || !raw_pv_input.bytes().all(|b| b.is_ascii_digit()) {
                None
            } else {
                U256::from_str_radix(raw_pv_input, 10).ok()
            }
            .ok_or_else(|| {
                let preview: String = raw_pv_input.chars().take(96).collect();
                ProofVerificationError::InvalidPlonkProof(format!(
                    "invalid PLONK public_inputs[1] (len {}): {preview:?}",
                    raw_pv_input.len()
                ))
            })?;
        if actual_pv_hash != expected_pv_hash {
            return Err(ProofVerificationError::InvalidPlonkProof(format!(
                "PLONK public_inputs[1] {actual_pv_hash} does not match expected SHA-256 digest {expected_pv_hash}"
            )));
        }

        Ok(digest)
    }

    /// Validates a PLONK (SNARK) proof structurally and runs local SP1 PLONK verification against
    /// `keys.aggregation_vk`.
    pub fn verify_plonk(
        proof: &SP1ProofWithPublicValues,
        request: &ZkProofRequest,
        keys: &SuccinctVerificationKeys,
        expected_digest: B256,
    ) -> Result<B256, ProofVerificationError> {
        let digest = Self::verify_plonk_structure(proof, request, expected_digest)?;

        Self::light_verifier()
            .verify(proof, &keys.aggregation_vk, None)
            .map_err(|e| ProofVerificationError::Sp1Verification(e.to_string()))?;

        Ok(digest)
    }

    /// Verifies and encodes a downloaded SP1 proof according to `request`.
    ///
    /// For `SnarkPlonk` requests:
    /// - When `expected_journal_digest` is `Some`, verifies the PLONK proof directly against that
    ///   digest without re-fetching the range artifact. Note: the persisted digest is trusted as
    ///   computed by the worker that verified the range proof and submitted the SNARK session; if a
    ///   rolling deploy changes `RANGE_ELF` or `rollup_config` while a SNARK is in flight, this
    ///   fast path drains the submitting worker's digest unless active SNARK sessions are cancelled
    ///   or cleared before cutover.
    /// - When `expected_journal_digest` is `None`, calls `fetch_range_proof`, validates its
    ///   journal against `request` and `keys` (skipping redundant STARK verification because the
    ///   verified PLONK aggregation proof itself proves a valid STARK under `keys.range_vk`), and
    ///   derives the expected digest before verifying the PLONK proof.
    pub async fn verify_and_encode_download<F, Fut>(
        request: &ZkDownloadRequest,
        proof: SP1ProofWithPublicValues,
        keys: &SuccinctVerificationKeys,
        fetch_range_proof: F,
    ) -> Result<ProofResult, ZkProverError>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<SP1ProofWithPublicValues, ZkProverError>>,
    {
        let keys = keys.clone();
        match request {
            ZkDownloadRequest::Compressed { request: zk_request, backend_session_id } => {
                let zk_request = zk_request.clone();
                let session_id = backend_session_id.clone();
                Self::run_blocking_task(
                    backend_session_id,
                    ZkBackendMetrics::STAGE_COMPRESSED,
                    move || {
                        let started_at = Instant::now();
                        let result = Self::verify_compressed(&proof, &zk_request, &keys);
                        Self::record_verification_outcome(
                            ZkBackendMetrics::STAGE_COMPRESSED,
                            &session_id,
                            started_at,
                            result.as_ref().map(|_| ()),
                        );
                        result.map_err(|e| Self::verification_error(&session_id, e))?;
                        Ok(ProofResult::Compressed(Self::encode_proof(&proof)?))
                    },
                )
                .await
            }
            ZkDownloadRequest::SnarkPlonk {
                request: snark_request,
                backend_session_id,
                range_backend_session_id,
                expected_journal_digest,
            } => {
                let snark_request = snark_request.clone();
                let snark_session_id = backend_session_id.clone();
                let expected_digest = match *expected_journal_digest {
                    Some(expected_digest) => expected_digest,
                    None => {
                        let range_proof =
                            fetch_range_proof(range_backend_session_id.clone()).await?;
                        let boot_info = Self::verify_compressed_journal_async(
                            range_proof,
                            &keys,
                            snark_request.proof.clone(),
                            range_backend_session_id,
                        )
                        .await?;
                        Self::expected_aggregation_digest(
                            &boot_info,
                            &keys.range_vk,
                            snark_request.prover_address,
                        )
                    }
                };
                Self::run_blocking_task(
                    backend_session_id,
                    ZkBackendMetrics::STAGE_PLONK,
                    move || {
                        let started_at = Instant::now();
                        let result = Self::verify_plonk(
                            &proof,
                            &snark_request.proof,
                            &keys,
                            expected_digest,
                        );
                        Self::record_verification_outcome(
                            ZkBackendMetrics::STAGE_PLONK,
                            &snark_session_id,
                            started_at,
                            result.as_ref().map(|_| ()),
                        );
                        result.map_err(|e| Self::verification_error(&snark_session_id, e))?;
                        Ok(ProofResult::SnarkPlonk(SnarkPlonkProofResult {
                            proof: Self::encode_proof(&proof)?,
                        }))
                    },
                )
                .await
            }
        }
    }

    /// Serializes a verified SP1 receipt into a [`ZkProofResult`].
    pub fn encode_proof(proof: &SP1ProofWithPublicValues) -> Result<ZkProofResult, ZkProverError> {
        let encoded =
            bincode::serde::encode_to_vec(proof, bincode::config::standard()).map_err(|e| {
                ZkProverError::Backend(
                    std::io::Error::other(format!("failed to serialize proof: {e}")).into(),
                )
            })?;
        Ok(ZkProofResult { zk_vm: ZkVm::Sp1, proof: encoded.into(), execution_stats: None })
    }
}

#[cfg(test)]
mod tests {
    use std::{borrow::BorrowMut, num::NonZeroU64};

    use alloy_primitives::{Address, B256, Bytes, U256, hex, keccak256};
    use base_common_chains::ChainConfig;
    use base_common_genesis::RollupConfig;
    use base_proof::{BootInfo, OracleProviderError, ScheduleId};
    use base_proof_zk_host::{ZkDownloadRequest, ZkProverError};
    use base_proof_zk_utils::boot::{BootInfoStruct, hash_rollup_config};
    use base_prover_service_protocol::{SnarkPlonkProofRequest, ZkBackend, ZkProofRequest, ZkVm};
    use slop_algebra::AbstractField;
    use sp1_recursion_executor::{RECURSIVE_PROOF_NUM_PV_ELTS, RecursionPublicValues};
    use sp1_sdk::{
        CpuProver, Elf, HashableKey, ProveRequest, Prover, ProvingKey, SP1_CIRCUIT_VERSION,
        SP1Proof, SP1ProofMode, SP1ProofWithPublicValues, SP1PublicValues, SP1Stdin,
        SP1VerifyingKey,
    };

    use super::{ProofVerificationError, SuccinctProofVerifier, SuccinctVerificationKeys};

    fn sample_rollup_config() -> RollupConfig {
        ChainConfig::MAINNET.rollup_config()
    }

    fn dummy_vk() -> SP1VerifyingKey {
        let (vk, _): (SP1VerifyingKey, _) =
            bincode::serde::decode_from_slice(&[0u8; 512], bincode::config::standard())
                .expect("zeroed verifying key should decode");
        vk
    }

    fn sample_keys_with_config(rollup_config: RollupConfig) -> SuccinctVerificationKeys {
        SuccinctVerificationKeys::new(dummy_vk(), dummy_vk(), rollup_config)
    }

    fn sample_keys() -> SuccinctVerificationKeys {
        sample_keys_with_config(sample_rollup_config())
    }

    fn sample_request() -> ZkProofRequest {
        ZkProofRequest {
            start_block_number: 100,
            number_of_blocks_to_prove: 20,
            sequence_window: None,
            l1_head: Some(B256::repeat_byte(0x11)),
            schedule_l2_block_number: None,
            intermediate_block_interval: NonZeroU64::new(10).unwrap(),
            zk_vm: ZkVm::Sp1,
            zk_backend: ZkBackend::Cluster,
        }
    }

    fn sample_snark_request() -> SnarkPlonkProofRequest {
        SnarkPlonkProofRequest {
            proof: sample_request(),
            prover_address: Address::repeat_byte(0xaa),
        }
    }

    fn expected_schedule_id_for(request: &ZkProofRequest) -> B256 {
        let end_block = request.validate_range().unwrap();
        BootInfo::expected_schedule_id(
            &sample_rollup_config(),
            end_block,
            request.schedule_l2_block_number,
        )
        .unwrap()
    }

    fn sample_boot_info() -> BootInfoStruct {
        let mid_root = B256::repeat_byte(0x31);
        let post_root = B256::repeat_byte(0x33);
        let mut intermediate_roots = Vec::with_capacity(64);
        intermediate_roots.extend_from_slice(mid_root.as_slice());
        intermediate_roots.extend_from_slice(post_root.as_slice());

        BootInfoStruct {
            l1Head: B256::repeat_byte(0x11),
            l2PreRoot: B256::repeat_byte(0x22),
            l2PostRoot: post_root,
            l2PreBlockNumber: 100,
            l2BlockNumber: 120,
            rollupConfigHash: hash_rollup_config(&sample_rollup_config()),
            scheduleId: expected_schedule_id_for(&sample_request()),
            intermediateBlockInterval: 10,
            intermediateRoots: Bytes::from(intermediate_roots),
        }
    }

    fn compressed_proof_with_public_values(
        public_values: SP1PublicValues,
    ) -> SP1ProofWithPublicValues {
        SP1ProofWithPublicValues::create_mock_proof(
            &dummy_vk(),
            public_values,
            SP1ProofMode::Compressed,
            SP1_CIRCUIT_VERSION,
        )
    }

    fn compressed_proof_with_boot_info(boot_info: &BootInfoStruct) -> SP1ProofWithPublicValues {
        let mut public_values = SP1PublicValues::new();
        public_values.write(boot_info);
        compressed_proof_with_public_values(public_values)
    }

    fn plonk_proof(encoded_proof: &str, public_values: &[u8]) -> SP1ProofWithPublicValues {
        let mut proof = SP1ProofWithPublicValues {
            proof: SP1Proof::Plonk(Default::default()),
            public_values: SP1PublicValues::from(public_values),
            sp1_version: SP1_CIRCUIT_VERSION.to_owned(),
            tee_proof: None,
        };
        if let SP1Proof::Plonk(plonk) = &mut proof.proof {
            plonk.encoded_proof = encoded_proof.to_owned();
            plonk.plonk_vkey_hash = SuccinctProofVerifier::expected_plonk_vkey_hash().0;
            plonk.public_inputs[1] = proof.public_values.hash_bn254().to_string();
        }
        proof
    }

    /// Builds a PLONK receipt whose version, selector hash, `public_inputs`, and 96-byte metadata
    /// header satisfy SP1's pre-pairing checks so local verification reaches gnark PLONK decoding.
    fn forged_plonk_with_consistent_inputs(
        aggregation_vk: &SP1VerifyingKey,
        digest: B256,
    ) -> SP1ProofWithPublicValues {
        let public_values = SP1PublicValues::from(digest.as_slice());
        let vkey_hash_dec = U256::from_be_bytes(aggregation_vk.bytes32_raw()).to_string();
        let pv_hash_dec = public_values.hash_bn254().to_string();
        let vk_root_bytes = *sp1_verifier::VK_ROOT_BYTES;
        let vk_root_dec = U256::from_be_bytes(vk_root_bytes).to_string();

        // Metadata prefix inside `encoded_proof`: exit_code(32) || vk_root(32) || proof_nonce(32).
        let mut encoded_bytes = Vec::with_capacity(96 + 128);
        encoded_bytes.extend_from_slice(&[0u8; 32]);
        encoded_bytes.extend_from_slice(&vk_root_bytes);
        encoded_bytes.extend_from_slice(&[0u8; 32]);
        encoded_bytes.extend_from_slice(&[0xab; 128]);

        let mut proof = plonk_proof(&hex::encode(encoded_bytes), digest.as_slice());
        if let SP1Proof::Plonk(plonk) = &mut proof.proof {
            plonk.public_inputs =
                [vkey_hash_dec, pv_hash_dec, "0".to_owned(), vk_root_dec, "0".to_owned()];
        }
        proof
    }

    #[test]
    fn verify_compressed_journal_accepts_matching_boot_info() {
        let request = sample_request();
        let keys = sample_keys();
        let proof = compressed_proof_with_boot_info(&sample_boot_info());

        let decoded = SuccinctProofVerifier::verify_compressed_journal(&proof, &request, &keys)
            .expect("matching compressed journal must pass");
        assert_eq!(decoded.l2PreBlockNumber, 100);
        assert_eq!(decoded.l2BlockNumber, 120);
        assert_eq!(decoded.l1Head, B256::repeat_byte(0x11));
        assert_eq!(decoded.rollupConfigHash, keys.committed_rollup_config_hash);
        assert_eq!(decoded.scheduleId, expected_schedule_id_for(&request));
    }

    fn write_compressed_committed_digest(proof: &mut SP1ProofWithPublicValues, digest: &[u8]) {
        let SP1Proof::Compressed(reduce_proof) = &mut proof.proof else {
            panic!("expected compressed proof");
        };
        if reduce_proof.proof.public_values.len() != RECURSIVE_PROOF_NUM_PV_ELTS {
            reduce_proof.proof.public_values =
                vec![AbstractField::zero(); RECURSIVE_PROOF_NUM_PV_ELTS];
        }
        let pv: &mut RecursionPublicValues<_> =
            reduce_proof.proof.public_values.as_mut_slice().borrow_mut();
        for (word_idx, chunk) in digest.as_chunks::<4>().0.iter().enumerate() {
            for (byte_idx, &byte) in chunk.iter().enumerate() {
                pv.committed_value_digest[word_idx][byte_idx] =
                    AbstractField::from_canonical_u8(byte);
            }
        }
    }

    #[test]
    fn verify_compressed_rejects_mock_proof_via_sp1_verifier() {
        let request = sample_request();
        let keys = sample_keys();
        let mut mock = compressed_proof_with_boot_info(&sample_boot_info());

        // Without a SHA-256 committed_value_digest, fail fast before expensive STARK verification.
        let fast_err = SuccinctProofVerifier::verify_compressed(&mock, &request, &keys)
            .expect_err("mock proof without SHA-256 recursion digest must fail fast");
        assert!(
            matches!(fast_err, ProofVerificationError::InvalidJournal(_)),
            "expected fail-fast InvalidJournal error, got: {fast_err:?}"
        );

        // With a valid SHA-256 committed_value_digest, verification must reach LightProver::verify.
        let sha256_digest = mock.public_values.hash();
        write_compressed_committed_digest(&mut mock, &sha256_digest);
        let err = SuccinctProofVerifier::verify_compressed(&mock, &request, &keys)
            .expect_err("mock compressed proof must fail SP1 verification");
        assert!(
            matches!(err, ProofVerificationError::Sp1Verification(ref msg) if !msg.contains("Version mismatch")),
            "expected SP1 verification error, got: {err:?}"
        );
    }

    #[test]
    fn verify_compressed_journal_rejects_wrong_stage_tee_and_bad_encoding() {
        let request = sample_request();
        let keys = sample_keys();

        let plonk = plonk_proof("abcd", &[0x11; 32]);
        assert!(matches!(
            SuccinctProofVerifier::verify_compressed_journal(&plonk, &request, &keys),
            Err(ProofVerificationError::WrongProofStage {
                expected: "Compressed",
                actual: "Plonk",
            })
        ));

        let mut tee = compressed_proof_with_boot_info(&sample_boot_info());
        tee.tee_proof = Some(vec![0xee; 8]);
        assert!(matches!(
            SuccinctProofVerifier::verify_compressed_journal(&tee, &request, &keys),
            Err(ProofVerificationError::TeeProofNotSupported)
        ));

        for bad_pv in [SP1PublicValues::new(), SP1PublicValues::from(&[0xff; 8][..])] {
            let proof = compressed_proof_with_public_values(bad_pv);
            assert!(matches!(
                SuccinctProofVerifier::verify_compressed_journal(&proof, &request, &keys),
                Err(ProofVerificationError::DecodePublicValues(_))
            ));
        }

        let mut trailing_pv = SP1PublicValues::new();
        trailing_pv.write(&sample_boot_info());
        trailing_pv.write_slice(&[0xaa, 0xbb]);
        let err = SuccinctProofVerifier::verify_compressed_journal(
            &compressed_proof_with_public_values(trailing_pv),
            &request,
            &keys,
        )
        .expect_err("trailing bytes must fail");
        assert!(
            matches!(err, ProofVerificationError::InvalidJournal(ref m) if m.contains("trailing bytes"))
        );

        // Oversized `intermediateRoots` length prefix must fail decode without OOM abort.
        let mut crafted =
            bincode::serde::encode_to_vec(sample_boot_info(), bincode::config::legacy()).unwrap();
        let roots_len_offset = crafted.len() - 64 - 8;
        crafted[roots_len_offset..roots_len_offset + 8]
            .copy_from_slice(&(1u64 << 62).to_le_bytes());
        crafted.truncate(roots_len_offset + 8);
        let crafted_proof =
            compressed_proof_with_public_values(SP1PublicValues::from(crafted.as_slice()));
        assert!(matches!(
            SuccinctProofVerifier::verify_compressed_journal(&crafted_proof, &request, &keys),
            Err(ProofVerificationError::DecodePublicValues(_))
        ));
    }

    #[test]
    fn verify_compressed_journal_rejects_mismatched_zero_and_bad_root_fields() {
        let keys = sample_keys();
        let request = sample_request();

        type BootMutator = fn(&mut BootInfoStruct);
        let cases: [(&str, ZkProofRequest, BootMutator); 13] = [
            ("l2PreBlockNumber 99", request.clone(), |b| b.l2PreBlockNumber = 99),
            ("l2BlockNumber 121", request.clone(), |b| b.l2BlockNumber = 121),
            ("intermediateBlockInterval 5", request.clone(), |b| b.intermediateBlockInterval = 5),
            ("l1Head", request.clone(), |b| b.l1Head = B256::repeat_byte(0x99)),
            ("rollupConfigHash", request.clone(), |b| b.rollupConfigHash = B256::repeat_byte(0x77)),
            ("scheduleId", request.clone(), |b| b.scheduleId = B256::repeat_byte(0xee)),
            (
                "`l1Head` must not be zero",
                ZkProofRequest { l1_head: Some(B256::ZERO), ..request.clone() },
                |b| b.l1Head = B256::ZERO,
            ),
            (
                "`l1Head` must not be zero",
                ZkProofRequest { l1_head: None, ..request.clone() },
                |b| b.l1Head = B256::ZERO,
            ),
            ("`l2PreRoot` must not be zero", request.clone(), |b| b.l2PreRoot = B256::ZERO),
            ("`l2PostRoot` must not be zero", request.clone(), |b| b.l2PostRoot = B256::ZERO),
            ("`rollupConfigHash` must not be zero", request.clone(), |b| {
                b.rollupConfigHash = B256::ZERO;
            }),
            ("intermediateRoots length 32 does not match expected 64", request.clone(), |b| {
                b.intermediateRoots = Bytes::from(vec![0x33; 32]);
            }),
            ("final intermediate root", request.clone(), |b| {
                b.intermediateRoots = Bytes::from(vec![0x99; 64]);
            }),
        ];

        for (expected_msg, req, mutate) in cases {
            let mut boot = sample_boot_info();
            mutate(&mut boot);
            let err = SuccinctProofVerifier::verify_compressed_journal(
                &compressed_proof_with_boot_info(&boot),
                &req,
                &keys,
            )
            .expect_err("mutated boot info must fail");
            assert!(
                matches!(err, ProofVerificationError::InvalidJournal(ref m) if m.contains(expected_msg)),
                "expected InvalidJournal containing {expected_msg:?}, got: {err:?}"
            );
        }

        // Unpinned request with non-zero l1Head passes.
        let unpinned = ZkProofRequest { l1_head: None, ..request };
        SuccinctProofVerifier::verify_compressed_journal(
            &compressed_proof_with_boot_info(&sample_boot_info()),
            &unpinned,
            &keys,
        )
        .expect("unpinned request with non-zero l1Head should pass");

        // Intermediate roots byte length overflow is rejected cleanly.
        let huge_request = ZkProofRequest {
            start_block_number: 0,
            number_of_blocks_to_prove: u64::MAX,
            intermediate_block_interval: NonZeroU64::MIN,
            ..sample_request()
        };
        let mut huge_boot = sample_boot_info();
        huge_boot.l2PreBlockNumber = 0;
        huge_boot.l2BlockNumber = u64::MAX;
        huge_boot.intermediateBlockInterval = 1;
        huge_boot.scheduleId = expected_schedule_id_for(&huge_request);
        let err = SuccinctProofVerifier::verify_compressed_journal(
            &compressed_proof_with_boot_info(&huge_boot),
            &huge_request,
            &keys,
        )
        .expect_err("overflowing intermediateRoots length must fail");
        assert!(
            matches!(err, ProofVerificationError::InvalidJournal(ref m) if m.contains("overflows usize"))
        );
    }

    #[test]
    fn verify_compressed_journal_checks_schedule_l2_block_number_horizon() {
        let mut rollup_config = sample_rollup_config();
        let end_ts = rollup_config.l2_block_timestamp(120);
        rollup_config.upgrades.base.beryl = Some(end_ts + 10);
        let keys = sample_keys_with_config(rollup_config.clone());

        let pinned_request =
            ZkProofRequest { schedule_l2_block_number: Some(200), ..sample_request() };
        let pinned_schedule_id =
            ScheduleId::pin(&mut rollup_config.clone(), rollup_config.l2_block_timestamp(200));
        let end_schedule_id = ScheduleId::pin(&mut rollup_config, end_ts);
        assert_ne!(pinned_schedule_id, end_schedule_id);

        let mut boot_with_end_schedule = sample_boot_info();
        boot_with_end_schedule.rollupConfigHash = keys.committed_rollup_config_hash;
        boot_with_end_schedule.scheduleId = end_schedule_id;
        let proof = compressed_proof_with_boot_info(&boot_with_end_schedule);

        let err = SuccinctProofVerifier::verify_compressed_journal(&proof, &pinned_request, &keys)
            .expect_err("schedule horizon mismatch must fail");
        assert!(matches!(
            err,
            ProofVerificationError::InvalidJournal(ref m) if m.contains(&pinned_schedule_id.to_string())
        ));

        let zero_schedule_request =
            ZkProofRequest { schedule_l2_block_number: Some(0), ..sample_request() };
        SuccinctProofVerifier::verify_compressed_journal(&proof, &zero_schedule_request, &keys)
            .expect("schedule_l2_block_number = 0 must default to end block");

        let earlier_schedule_request =
            ZkProofRequest { schedule_l2_block_number: Some(119), ..sample_request() };
        assert!(matches!(
            SuccinctProofVerifier::verify_compressed_journal(
                &proof,
                &earlier_schedule_request,
                &keys,
            ),
            Err(ProofVerificationError::InvalidSchedule(
                OracleProviderError::ScheduleBlockBeforeClaim {
                    schedule_block: 119,
                    claim_block: 120,
                }
            ))
        ));
    }

    #[test]
    fn expected_aggregation_digest_matches_guest_packed_layout() {
        let boot_info = sample_boot_info();
        let mut vk_bytes = [0u8; 512];
        vk_bytes[0] = 7;
        vk_bytes[4] = 11;
        let (vk, _): (SP1VerifyingKey, _) =
            bincode::serde::decode_from_slice(&vk_bytes, bincode::config::standard()).unwrap();
        assert_ne!(
            vk.hash_bytes(),
            vk.bytes32_raw(),
            "test VK must distinguish hash_bytes() from bytes32_raw()"
        );
        let prover_address = Address::repeat_byte(0xaa);

        // Independently pack the 10 `AggregationOutputs` fields in the exact Solidity order from
        // `crates/proof/zk/programs/succinct/aggregation/src/main.rs`.
        let mut expected_packed = Vec::new();
        expected_packed.extend_from_slice(prover_address.as_slice());
        expected_packed.extend_from_slice(boot_info.l1Head.as_slice());
        expected_packed.extend_from_slice(boot_info.l2PreRoot.as_slice());
        expected_packed.extend_from_slice(&boot_info.l2PreBlockNumber.to_be_bytes());
        expected_packed.extend_from_slice(boot_info.l2PostRoot.as_slice());
        expected_packed.extend_from_slice(&boot_info.l2BlockNumber.to_be_bytes());
        expected_packed.extend_from_slice(boot_info.intermediateRoots.as_ref());
        expected_packed.extend_from_slice(boot_info.rollupConfigHash.as_slice());
        for word in vk.hash_u32() {
            expected_packed.extend_from_slice(&word.to_be_bytes());
        }
        expected_packed.extend_from_slice(boot_info.scheduleId.as_slice());

        let got =
            SuccinctProofVerifier::expected_aggregation_digest(&boot_info, &vk, prover_address);
        assert_eq!(got, keccak256(&expected_packed));
        assert_ne!(
            got,
            SuccinctProofVerifier::expected_aggregation_digest(
                &boot_info,
                &vk,
                Address::repeat_byte(0xbb),
            )
        );
    }

    #[test]
    fn verify_plonk_structure_rejects_invalid_receipts() {
        let request = sample_request();
        let expected_digest = B256::repeat_byte(0x11);

        let wrong_stage = compressed_proof_with_boot_info(&sample_boot_info());
        assert!(matches!(
            SuccinctProofVerifier::verify_plonk_structure(&wrong_stage, &request, expected_digest),
            Err(ProofVerificationError::WrongProofStage {
                expected: "Plonk",
                actual: "Compressed",
            })
        ));

        let mut tee = plonk_proof("abcd", expected_digest.as_slice());
        tee.tee_proof = Some(vec![0x01; 4]);
        assert!(matches!(
            SuccinctProofVerifier::verify_plonk_structure(&tee, &request, expected_digest),
            Err(ProofVerificationError::TeeProofNotSupported)
        ));

        let mut bad_vkey_hash = plonk_proof("abcd", expected_digest.as_slice());
        if let SP1Proof::Plonk(plonk) = &mut bad_vkey_hash.proof {
            plonk.plonk_vkey_hash = [0u8; 32];
        }
        let mut blake3_pv = plonk_proof("abcd", expected_digest.as_slice());
        let blake3_bn254 = blake3_pv
            .public_values
            .hash_bn254_with_fn(|_| blake3_pv.public_values.blake3_hash())
            .to_string();
        if let SP1Proof::Plonk(plonk) = &mut blake3_pv.proof {
            plonk.public_inputs[1] = blake3_bn254;
        }
        let mut empty_pv = plonk_proof("abcd", expected_digest.as_slice());
        if let SP1Proof::Plonk(plonk) = &mut empty_pv.proof {
            plonk.public_inputs[1] = String::new();
        }
        let mut underscore_pv = plonk_proof("abcd", expected_digest.as_slice());
        if let SP1Proof::Plonk(plonk) = &mut underscore_pv.proof {
            plonk.public_inputs[1] = "1_234".to_owned();
        }
        let mut non_numeric_pv = plonk_proof("abcd", expected_digest.as_slice());
        if let SP1Proof::Plonk(plonk) = &mut non_numeric_pv.proof {
            plonk.public_inputs[1] = "x".repeat(512);
        }
        let mut overflow_pv = plonk_proof("abcd", expected_digest.as_slice());
        if let SP1Proof::Plonk(plonk) = &mut overflow_pv.proof {
            // 2^256 exceeds the 32-byte BN254 public input limit.
            plonk.public_inputs[1] =
                "115792089237316195423570985008687907853269984665640564039457584007913129639936"
                    .to_owned();
        }
        for (proof, expected_msg) in [
            (plonk_proof("", expected_digest.as_slice()), "no proof bytes"),
            (plonk_proof("zzzz", expected_digest.as_slice()), "invalid PLONK proof hex"),
            (plonk_proof("0xabcd", expected_digest.as_slice()), "0x prefix"),
            (bad_vkey_hash, "PLONK vkey hash"),
            (blake3_pv, "SHA-256 digest"),
            (empty_pv, "invalid PLONK public_inputs[1]"),
            (underscore_pv, "invalid PLONK public_inputs[1]"),
            (non_numeric_pv, "invalid PLONK public_inputs[1]"),
            (overflow_pv, "invalid PLONK public_inputs[1]"),
        ] {
            let err =
                SuccinctProofVerifier::verify_plonk_structure(&proof, &request, expected_digest)
                    .expect_err("invalid PLONK proof must fail");
            assert!(
                matches!(err, ProofVerificationError::InvalidPlonkProof(ref m) if m.contains(expected_msg) && m.len() < 256),
                "expected bounded InvalidPlonkProof containing {expected_msg:?}, got: {err:?}"
            );
        }

        // Numerically equivalent decimal representation (leading zeros) is accepted.
        let mut padded_pv = plonk_proof("abcd", expected_digest.as_slice());
        if let SP1Proof::Plonk(plonk) = &mut padded_pv.proof {
            plonk.public_inputs[1] = format!("00{}", plonk.public_inputs[1]);
        }
        assert_eq!(
            SuccinctProofVerifier::verify_plonk_structure(&padded_pv, &request, expected_digest)
                .expect("numerically equivalent decimal public_inputs[1] should pass"),
            expected_digest
        );

        for (proof, expected_msg) in [
            (plonk_proof("abcd", &[]), "expected 32 bytes, got 0"),
            (plonk_proof("abcd", &[0u8; 32]), "`journalDigest` must not be zero"),
            (plonk_proof("abcd", &[0x22; 32]), "does not match expected"),
        ] {
            let err =
                SuccinctProofVerifier::verify_plonk_structure(&proof, &request, expected_digest)
                    .expect_err("invalid SNARK journal must fail");
            assert!(
                matches!(err, ProofVerificationError::InvalidJournal(ref m) if m.contains(expected_msg)),
                "expected InvalidJournal containing {expected_msg:?}, got: {err:?}"
            );
        }
    }

    #[test]
    fn verify_plonk_reaches_gnark_verifier_and_checks_version_and_vkey() {
        let keys = sample_keys();
        let request = sample_snark_request();
        let expected_digest = SuccinctProofVerifier::expected_aggregation_digest(
            &sample_boot_info(),
            &keys.range_vk,
            request.prover_address,
        );

        let forged = forged_plonk_with_consistent_inputs(&keys.aggregation_vk, expected_digest);
        let ProofVerificationError::Sp1Verification(msg) =
            SuccinctProofVerifier::verify_plonk(&forged, &request.proof, &keys, expected_digest)
                .expect_err("forged PLONK proof must fail gnark verification")
        else {
            panic!("expected Sp1Verification error");
        };
        assert!(
            !msg.contains("VersionMismatch")
                && !msg.contains("Version mismatch")
                && !msg.contains("vk_root mismatch")
                && !msg.contains("verifying key does not match")
                && !msg.contains("metadata does not match"),
            "test must reach gnark PLONK verification rather than failing an earlier pre-check: {msg}"
        );

        let mut wrong_version =
            forged_plonk_with_consistent_inputs(&keys.aggregation_vk, expected_digest);
        wrong_version.sp1_version = "v0.0.0-wrong".to_owned();
        let err = SuccinctProofVerifier::verify_plonk(
            &wrong_version,
            &request.proof,
            &keys,
            expected_digest,
        )
        .expect_err("wrong SP1 version must fail");
        assert!(
            matches!(err, ProofVerificationError::Sp1Verification(ref m) if m.contains("v0.0.0-wrong"))
        );

        let mut wrong_vkey =
            forged_plonk_with_consistent_inputs(&keys.aggregation_vk, expected_digest);
        if let SP1Proof::Plonk(plonk) = &mut wrong_vkey.proof {
            plonk.public_inputs[0] = "1".to_owned();
        }
        let err = SuccinctProofVerifier::verify_plonk(
            &wrong_vkey,
            &request.proof,
            &keys,
            expected_digest,
        )
        .expect_err("mismatched aggregation vkey hash must fail");
        assert!(matches!(
            err,
            ProofVerificationError::Sp1Verification(ref m) if m.contains("verifying key does not match")
        ));
    }

    #[tokio::test]
    async fn verify_and_encode_download_fallback_checks_range_journal_without_redundant_stark_verify()
     {
        let keys = sample_keys();
        let snark_request = sample_snark_request();
        let expected_digest = SuccinctProofVerifier::expected_aggregation_digest(
            &sample_boot_info(),
            &keys.range_vk,
            snark_request.prover_address,
        );
        let forged_plonk =
            forged_plonk_with_consistent_inputs(&keys.aggregation_vk, expected_digest);
        let download_request = ZkDownloadRequest::SnarkPlonk {
            request: snark_request,
            backend_session_id: "snark-session-1".to_owned(),
            range_backend_session_id: "range-session-1".to_owned(),
            expected_journal_digest: None,
        };

        // A bad range journal fails immediately with the range session id.
        let mut bad_boot = sample_boot_info();
        bad_boot.l2BlockNumber = 999;
        let bad_range = compressed_proof_with_boot_info(&bad_boot);
        let err = SuccinctProofVerifier::verify_and_encode_download(
            &download_request,
            forged_plonk.clone(),
            &keys,
            |_| async move { Ok(bad_range) },
        )
        .await
        .expect_err("bad range journal must fail before PLONK verification");
        assert!(matches!(
            err,
            ZkProverError::Verification { ref backend_session_id, .. }
                if backend_session_id == "range-session-1"
        ));

        // A matching range journal skips redundant STARK verification and fails under the SNARK id.
        let valid_journal_range = compressed_proof_with_boot_info(&sample_boot_info());
        let err = SuccinctProofVerifier::verify_and_encode_download(
            &download_request,
            forged_plonk,
            &keys,
            |_| async move { Ok(valid_journal_range) },
        )
        .await
        .expect_err("forged PLONK proof must fail PLONK verification");
        assert!(matches!(
            err,
            ZkProverError::Verification { ref backend_session_id, .. }
                if backend_session_id == "snark-session-1"
        ));
    }

    #[tokio::test]
    async fn run_blocking_task_classifies_panic_as_verification_and_cancel_as_backend() {
        let err = SuccinctProofVerifier::run_blocking_task::<(), _>(
            "session-panic",
            "compressed",
            || panic!("simulated verifier panic"),
        )
        .await
        .expect_err("panicking blocking task must fail");
        assert!(
            matches!(
                err,
                ZkProverError::Verification { ref backend_session_id, .. }
                    if backend_session_id == "session-panic"
            ),
            "verifier panic must classify as Verification so the bad session is resubmitted: {err:?}"
        );

        let handle = tokio::spawn(async { std::future::pending::<()>().await });
        handle.abort();
        let cancel_err = handle.await.expect_err("aborted task must return JoinError");
        let classified =
            SuccinctProofVerifier::classify_join_error("session-cancel", "compressed", cancel_err);
        assert!(
            matches!(classified, ZkProverError::Backend(_)),
            "cancelled task must stay transient Backend error: {classified:?}"
        );
    }

    #[test]
    fn verify_compressed_sha256_digest_accepts_sha256_and_rejects_blake3() {
        let mut proof = compressed_proof_with_boot_info(&sample_boot_info());
        let sha256_digest = proof.public_values.hash();
        let blake3_digest = proof.public_values.blake3_hash();
        assert_ne!(sha256_digest, blake3_digest);

        write_compressed_committed_digest(&mut proof, &sha256_digest);
        SuccinctProofVerifier::verify_compressed_sha256_digest(&proof)
            .expect("SHA-256 committed_value_digest must pass");

        write_compressed_committed_digest(&mut proof, &blake3_digest);
        let err = SuccinctProofVerifier::verify_compressed_sha256_digest(&proof)
            .expect_err("Blake3 committed_value_digest must fail");
        assert!(
            matches!(err, ProofVerificationError::InvalidJournal(ref m) if m.contains("SHA-256")),
            "expected InvalidJournal mentioning SHA-256, got: {err:?}"
        );
    }

    #[tokio::test]
    #[ignore = "generates a real SP1 v6.10.0 compressed STARK proof on CPU; set SP1_TEST_ELF"]
    async fn verify_compressed_accepts_real_sp1_compressed_proof() {
        let elf_path = std::env::var("SP1_TEST_ELF")
            .expect("SP1_TEST_ELF must point to a compiled SP1 guest ELF echoing stdin bytes");
        let elf_bytes = std::fs::read(&elf_path).expect("read SP1_TEST_ELF");
        let request = sample_request();
        let boot_info = sample_boot_info();
        let encoded_boot_info =
            bincode::serde::encode_to_vec(&boot_info, bincode::config::legacy())
                .expect("encode BootInfoStruct with bincode legacy");

        let client = CpuProver::new().await;
        let pk = client.setup(Elf::from(elf_bytes)).await.expect("setup SP1 proving key");
        let mut stdin = SP1Stdin::new();
        stdin.write_vec(encoded_boot_info);
        let proof =
            client.prove(&pk, stdin).compressed().await.expect("generate real compressed proof");

        let keys = SuccinctVerificationKeys::new(
            pk.verifying_key().clone(),
            dummy_vk(),
            sample_rollup_config(),
        );
        let decoded = SuccinctProofVerifier::verify_compressed(&proof, &request, &keys)
            .expect("real SP1 v6.10.0 compressed proof must pass verify_compressed");
        assert_eq!(decoded.l2PreBlockNumber, boot_info.l2PreBlockNumber);
        assert_eq!(decoded.l2BlockNumber, boot_info.l2BlockNumber);
        assert_eq!(decoded.l1Head, boot_info.l1Head);
        assert_eq!(decoded.l2PreRoot, boot_info.l2PreRoot);
        assert_eq!(decoded.l2PostRoot, boot_info.l2PostRoot);
        assert_eq!(decoded.rollupConfigHash, boot_info.rollupConfigHash);
        assert_eq!(decoded.scheduleId, boot_info.scheduleId);
        assert_eq!(decoded.intermediateRoots, boot_info.intermediateRoots);

        // Wrong verifying key must fail local SP1 verification on the real proof.
        let wrong_vk_keys =
            SuccinctVerificationKeys::new(dummy_vk(), dummy_vk(), sample_rollup_config());
        let err = SuccinctProofVerifier::verify_compressed(&proof, &request, &wrong_vk_keys)
            .expect_err("real proof with mismatched range_vk must fail");
        assert!(
            matches!(err, ProofVerificationError::Sp1Verification(_)),
            "expected Sp1Verification for wrong vk, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn decode_proof_artifact_async_decodes_valid_and_rejects_corrupt_or_oversized() {
        let mock = compressed_proof_with_boot_info(&sample_boot_info());
        let network_proof = sp1_sdk::ProofFromNetwork {
            proof: mock.proof,
            public_values: mock.public_values.clone(),
            sp1_version: mock.sp1_version.clone(),
        };
        let encoded = bincode::serde::encode_to_vec(&network_proof, bincode::config::legacy())
            .expect("encode ProofFromNetwork");
        let decoded =
            SuccinctProofVerifier::decode_proof_artifact_async(encoded, "sess-ok", "test")
                .await
                .expect("valid bincode artifact must decode");
        assert_eq!(decoded.public_values.as_slice(), mock.public_values.as_slice());
        assert_eq!(decoded.sp1_version, mock.sp1_version);

        let err = SuccinctProofVerifier::decode_proof_artifact_async(
            vec![0xff; 16],
            "sess-corrupt",
            "test",
        )
        .await
        .expect_err("corrupt bincode must fail verification");
        assert!(matches!(
            err,
            ZkProverError::Verification { ref backend_session_id, .. }
                if backend_session_id == "sess-corrupt"
        ));

        // Malicious bincode length prefix must be rejected without OOM abort.
        let mut crafted = vec![0u8; 32];
        crafted[0..4].copy_from_slice(&2u32.to_le_bytes()); // SP1Proof::Plonk discriminant
        crafted[4..12].copy_from_slice(&(1u64 << 62).to_le_bytes());
        let err = SuccinctProofVerifier::decode_proof_artifact_async(crafted, "sess-oom", "test")
            .await
            .expect_err("oversized bincode length prefix must fail verification");
        assert!(matches!(
            err,
            ZkProverError::Verification { ref backend_session_id, .. }
                if backend_session_id == "sess-oom"
        ));
    }

    #[cfg(feature = "metrics")]
    mod artifact_metrics_tests {
        use std::{
            collections::HashMap,
            sync::{Arc, Mutex},
        };

        use super::*;
        use crate::succinct::ZkBackendMetrics;

        type MetricKey = (String, Vec<(String, String)>);

        #[derive(Default)]
        struct RecordingState {
            counters: Mutex<HashMap<MetricKey, u64>>,
            histograms: Mutex<HashMap<MetricKey, usize>>,
        }

        struct CounterHandle {
            state: Arc<RecordingState>,
            key: MetricKey,
        }

        impl metrics::CounterFn for CounterHandle {
            fn increment(&self, value: u64) {
                *self.state.counters.lock().unwrap().entry(self.key.clone()).or_default() += value;
            }

            fn absolute(&self, value: u64) {
                self.state.counters.lock().unwrap().insert(self.key.clone(), value);
            }
        }

        struct HistogramHandle {
            state: Arc<RecordingState>,
            key: MetricKey,
        }

        impl metrics::HistogramFn for HistogramHandle {
            fn record(&self, _value: f64) {
                *self.state.histograms.lock().unwrap().entry(self.key.clone()).or_default() += 1;
            }
        }

        struct TestRecorder {
            state: Arc<RecordingState>,
        }

        impl metrics::Recorder for TestRecorder {
            fn describe_counter(
                &self,
                _key: metrics::KeyName,
                _unit: Option<metrics::Unit>,
                _description: metrics::SharedString,
            ) {
            }

            fn describe_gauge(
                &self,
                _key: metrics::KeyName,
                _unit: Option<metrics::Unit>,
                _description: metrics::SharedString,
            ) {
            }

            fn describe_histogram(
                &self,
                _key: metrics::KeyName,
                _unit: Option<metrics::Unit>,
                _description: metrics::SharedString,
            ) {
            }

            fn register_counter(
                &self,
                key: &metrics::Key,
                _metadata: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                let mut labels: Vec<(String, String)> =
                    key.labels().map(|l| (l.key().to_owned(), l.value().to_owned())).collect();
                labels.sort();
                metrics::Counter::from_arc(Arc::new(CounterHandle {
                    state: Arc::clone(&self.state),
                    key: (key.name().to_owned(), labels),
                }))
            }

            fn register_gauge(
                &self,
                _key: &metrics::Key,
                _metadata: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }

            fn register_histogram(
                &self,
                key: &metrics::Key,
                _metadata: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                let mut labels: Vec<(String, String)> =
                    key.labels().map(|l| (l.key().to_owned(), l.value().to_owned())).collect();
                labels.sort();
                metrics::Histogram::from_arc(Arc::new(HistogramHandle {
                    state: Arc::clone(&self.state),
                    key: (key.name().to_owned(), labels),
                }))
            }
        }

        #[test]
        fn decode_proof_artifact_async_records_ok_and_failure_metrics_and_duration() {
            let state = Arc::new(RecordingState::default());
            let recorder = TestRecorder { state: Arc::clone(&state) };

            let mock = compressed_proof_with_boot_info(&sample_boot_info());
            let network_proof = sp1_sdk::ProofFromNetwork {
                proof: mock.proof,
                public_values: mock.public_values,
                sp1_version: mock.sp1_version,
            };
            let encoded = bincode::serde::encode_to_vec(&network_proof, bincode::config::legacy())
                .expect("encode ProofFromNetwork");

            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("build current-thread runtime");

            metrics::with_local_recorder(&recorder, || {
                rt.block_on(async {
                    SuccinctProofVerifier::decode_proof_artifact_async(encoded, "m-ok", "test")
                        .await
                        .expect("valid artifact must decode");
                    let _ = SuccinctProofVerifier::decode_proof_artifact_async(
                        vec![0xff; 16],
                        "m-bad",
                        "test",
                    )
                    .await
                    .expect_err("corrupt artifact must fail");
                    let _ = SuccinctProofVerifier::run_blocking_task::<(), _>(
                        "m-panic",
                        ZkBackendMetrics::STAGE_ARTIFACT,
                        || panic!("simulated artifact decode panic"),
                    )
                    .await
                    .expect_err("panicking artifact task must fail");
                });
            });

            let counters = state.counters.lock().unwrap();
            let ok_key = (
                "base_proof_zk_backend.proof_verification_total".to_owned(),
                vec![
                    ("outcome".to_owned(), ZkBackendMetrics::OUTCOME_OK.to_owned()),
                    ("stage".to_owned(), ZkBackendMetrics::STAGE_ARTIFACT.to_owned()),
                ],
            );
            let bad_key = (
                "base_proof_zk_backend.proof_verification_total".to_owned(),
                vec![
                    ("outcome".to_owned(), ZkBackendMetrics::OUTCOME_ARTIFACT_DECODE.to_owned()),
                    ("stage".to_owned(), ZkBackendMetrics::STAGE_ARTIFACT.to_owned()),
                ],
            );
            assert_eq!(counters.get(&ok_key).copied(), Some(1), "counters: {counters:?}");
            assert_eq!(counters.get(&bad_key).copied(), Some(1), "counters: {counters:?}");
            let panic_key = (
                "base_proof_zk_backend.proof_verification_total".to_owned(),
                vec![
                    ("outcome".to_owned(), ZkBackendMetrics::OUTCOME_PANIC.to_owned()),
                    ("stage".to_owned(), ZkBackendMetrics::STAGE_ARTIFACT.to_owned()),
                ],
            );
            assert_eq!(counters.get(&panic_key).copied(), Some(1), "counters: {counters:?}");

            let histograms = state.histograms.lock().unwrap();
            let dur_key = (
                "base_proof_zk_backend.proof_verification_duration_seconds".to_owned(),
                vec![("stage".to_owned(), ZkBackendMetrics::STAGE_ARTIFACT.to_owned())],
            );
            assert_eq!(histograms.get(&dur_key).copied(), Some(2), "histograms: {histograms:?}");
        }
    }

    #[tokio::test]
    #[ignore = "verifies a real SP1 v6.10.0 PLONK proof; set SP1_TEST_PLONK_PROOF (+ SP1_TEST_PLONK_VK or SP1_TEST_ELF) or SP1_TEST_ELF"]
    async fn verify_plonk_accepts_real_sp1_plonk_proof() {
        let request = sample_snark_request();
        let boot_info = sample_boot_info();
        let expected_digest = SuccinctProofVerifier::expected_aggregation_digest(
            &boot_info,
            &dummy_vk(),
            request.prover_address,
        );

        let (proof, aggregation_vk, expected_digest) = if let Ok(proof_path) =
            std::env::var("SP1_TEST_PLONK_PROOF")
        {
            let raw = std::fs::read(&proof_path).expect("read SP1_TEST_PLONK_PROOF");
            let proof: SP1ProofWithPublicValues = bincode::serde::decode_from_slice::<
                SP1ProofWithPublicValues,
                _,
            >(&raw, bincode::config::legacy())
            .map(|(p, _)| p)
            .or_else(|_| {
                bincode::serde::decode_from_slice::<sp1_sdk::ProofFromNetwork, _>(
                    &raw,
                    bincode::config::legacy(),
                )
                .map(|(p, _)| p.into())
            })
            .expect("decode SP1_TEST_PLONK_PROOF as SP1ProofWithPublicValues or ProofFromNetwork");
            let aggregation_vk = if let Ok(vk_path) = std::env::var("SP1_TEST_PLONK_VK") {
                let vk_raw = std::fs::read(&vk_path).expect("read SP1_TEST_PLONK_VK");
                bincode::serde::decode_from_slice::<SP1VerifyingKey, _>(
                    &vk_raw,
                    bincode::config::legacy(),
                )
                .expect("decode SP1_TEST_PLONK_VK")
                .0
            } else {
                let elf_path = std::env::var("SP1_TEST_ELF")
                    .expect("set SP1_TEST_PLONK_VK or SP1_TEST_ELF alongside SP1_TEST_PLONK_PROOF");
                let elf_bytes = std::fs::read(&elf_path).expect("read SP1_TEST_ELF");
                let client = CpuProver::new().await;
                client
                    .setup(Elf::from(elf_bytes))
                    .await
                    .expect("setup SP1 key")
                    .verifying_key()
                    .clone()
            };
            let digest = B256::from_slice(proof.public_values.as_slice());
            (proof, aggregation_vk, digest)
        } else {
            let elf_path = std::env::var("SP1_TEST_ELF").expect(
                "set SP1_TEST_PLONK_PROOF or SP1_TEST_ELF pointing to a guest ELF echoing 32-byte digest",
            );
            let elf_bytes = std::fs::read(&elf_path).expect("read SP1_TEST_ELF");
            let client = CpuProver::new().await;
            let pk = client.setup(Elf::from(elf_bytes)).await.expect("setup SP1 proving key");
            let mut stdin = SP1Stdin::new();
            stdin.write_vec(expected_digest.as_slice().to_vec());
            let proof = client
                .prove(&pk, stdin)
                .plonk()
                .await
                .expect("generate real SP1 v6.10.0 PLONK proof");
            (proof, pk.verifying_key().clone(), expected_digest)
        };

        let keys =
            SuccinctVerificationKeys::new(dummy_vk(), aggregation_vk, sample_rollup_config());
        let verified =
            SuccinctProofVerifier::verify_plonk(&proof, &request.proof, &keys, expected_digest)
                .expect("real SP1 v6.10.0 PLONK proof must pass verify_plonk");
        assert_eq!(verified, expected_digest);

        // Mismatched expected digest must fail journal verification.
        let wrong_digest = B256::from_slice(&[!expected_digest[0]; 32]);
        let err = SuccinctProofVerifier::verify_plonk(&proof, &request.proof, &keys, wrong_digest)
            .expect_err("real PLONK proof with wrong expected digest must fail");
        assert!(matches!(err, ProofVerificationError::InvalidJournal(_)));

        // Mismatched aggregation_vk must fail local SP1 PLONK verification.
        let wrong_vk_keys =
            SuccinctVerificationKeys::new(dummy_vk(), dummy_vk(), sample_rollup_config());
        let err = SuccinctProofVerifier::verify_plonk(
            &proof,
            &request.proof,
            &wrong_vk_keys,
            expected_digest,
        )
        .expect_err("real PLONK proof with mismatched aggregation_vk must fail");
        assert!(matches!(err, ProofVerificationError::Sp1Verification(_)));
    }
}
