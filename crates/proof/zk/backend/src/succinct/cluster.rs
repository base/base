//! SP1 cluster [`ZkProver`] backend.
//!
//! This backend submits compressed range proofs to a self-hosted SP1 cluster and
//! stores the cluster proof output artifact id inside the backend session id so
//! the stateless worker can later download the completed proof.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::{B256, hex, keccak256};
use async_trait::async_trait;
use base_proof_zk_host::{ProofJobAttempt, ZkProver, ZkProverError, ZkSessionState};
use base_prover_service_protocol::{
    ProofResult, SessionType, SnarkPlonkProofRequest, SnarkPlonkProofResult, ZkProofRequest,
    ZkProofResult, ZkVm,
};
use serde::{Deserialize, Serialize};
use sp1_cluster_common::{
    client::ClusterServiceClient,
    proto::{
        ExecutionFailureCause, ExecutionStatus, ProofRequest as ClusterProtoProofRequest,
        ProofRequestCancelRequest, ProofRequestCreateRequest, ProofRequestGetRequest,
        ProofRequestStatus,
    },
};
use sp1_prover_types::{Artifact, ArtifactClient as _, ArtifactType};
use sp1_sdk::{
    HashableKey, ProofFromNetwork, SP1ProofWithPublicValues, SP1Stdin, SP1VerifyingKey,
    network::proto::types::ProofMode,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::succinct::{
    OpSuccinctWitnessProvider, SuccinctRpcConfig, SuccinctZkProverBuildError,
    SuccinctZkProverBuilder,
};

macro_rules! backend_error {
    ($($arg:tt)*) => {
        ZkProverError::Backend(std::io::Error::other(format!($($arg)*)).into())
    };
}

/// SP1 cluster backend settings.
#[derive(Clone, Debug)]
pub struct SuccinctClusterBackendConfig {
    /// Shared RPC settings.
    pub rpc: SuccinctRpcConfig,
    /// SP1 cluster gRPC endpoint.
    pub cluster_rpc: String,
    /// S3 artifact store bucket.
    pub s3_bucket: String,
    /// S3 artifact store region.
    pub s3_region: String,
    /// Proof timeout.
    pub timeout: Duration,
    /// Cycle limit for range proof requests.
    pub range_cycle_limit: u64,
    /// Gas limit for range proof requests.
    pub range_gas_limit: u64,
    /// Cycle limit for aggregation proof requests.
    pub aggregation_cycle_limit: u64,
    /// Gas limit for aggregation proof requests.
    pub aggregation_gas_limit: u64,
}

/// Configuration for [`ClusterZkProver`].
#[derive(Clone)]
pub struct ClusterZkProverConfig {
    /// Cluster proof submission and artifact configuration.
    pub cluster: Arc<ClusterProofConfig>,
    /// Range program verification key used by the aggregation program.
    pub range_vk: Arc<SP1VerifyingKey>,
    /// Aggregation program verifying key hash, as returned by [`HashableKey::bytes32_raw`].
    pub aggregation_vk: [u8; 32],
    /// Hash of the rollup config the witness provider serves to the range program, from
    /// [`OpSuccinctWitnessProvider::rollup_config_hash`]. It covers the upgrade activation
    /// timestamps, which the committed `rollupConfigHash` leaves out.
    pub rollup_config_hash: B256,
    /// Proof timeout.
    pub timeout: Duration,
    /// Cycle limit for range proof requests.
    pub range_cycle_limit: u64,
    /// Gas limit for range proof requests.
    pub range_gas_limit: u64,
    /// Cycle limit for aggregation proof requests.
    pub aggregation_cycle_limit: u64,
    /// Gas limit for aggregation proof requests.
    pub aggregation_gas_limit: u64,
}

impl std::fmt::Debug for ClusterZkProverConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterZkProverConfig")
            .field("range_vk", &self.range_vk.bytes32())
            .field("aggregation_vk", &hex::encode_prefixed(self.aggregation_vk))
            .field("rollup_config_hash", &self.rollup_config_hash)
            .field("timeout", &self.timeout)
            .field("range_cycle_limit", &self.range_cycle_limit)
            .field("range_gas_limit", &self.range_gas_limit)
            .field("aggregation_cycle_limit", &self.aggregation_cycle_limit)
            .field("aggregation_gas_limit", &self.aggregation_gas_limit)
            .finish_non_exhaustive()
    }
}

/// Artifact storage backend for cluster proofs.
#[derive(Clone)]
pub enum ClusterArtifactStore {
    /// Redis-backed storage.
    Redis(sp1_cluster_artifact::redis::RedisArtifactClient),
    /// S3-backed storage.
    S3(sp1_cluster_artifact::s3::S3ArtifactClient),
}

impl std::fmt::Debug for ClusterArtifactStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterArtifactStore").finish_non_exhaustive()
    }
}

/// Configuration for cluster-based SP1 proving.
pub struct ClusterProofConfig {
    /// Cluster RPC endpoint.
    pub cluster_rpc: String,
    /// Artifact storage backend.
    pub artifact_store: ClusterArtifactStore,
    /// The raw `ArtifactStoreConfig` used to construct per-call `ProofRequestConfig`.
    pub artifact_store_config: sp1_cluster_utils::ArtifactStoreConfig,
    /// Cached gRPC client for polling only. `create_request()` constructs its own internally.
    pub service_client: ClusterServiceClient,
}

impl std::fmt::Debug for ClusterProofConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterProofConfig").finish_non_exhaustive()
    }
}

/// Backend session id persisted by the prover-service worker API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterSessionId {
    /// Cluster proof request id.
    pub proof_id: String,
    /// Cluster proof output artifact id.
    pub proof_output_id: String,
}

impl ClusterSessionId {
    /// Serialize this handle into the backend session id string.
    pub fn to_backend_session_id(&self) -> Result<String, ZkProverError> {
        serde_json::to_string(self)
            .map_err(|e| backend_error!("failed to encode cluster session id: {e}"))
    }

    /// Parse this handle from the backend session id string.
    pub fn parse(value: &str) -> Result<Self, ZkProverError> {
        serde_json::from_str(value).map_err(|e| backend_error!("invalid cluster session id: {e}"))
    }
}

/// [`ZkProver`] backed by an SP1 prover cluster.
#[derive(Clone)]
pub struct ClusterZkProver {
    provider: OpSuccinctWitnessProvider,
    config: ClusterZkProverConfig,
}

impl std::fmt::Debug for ClusterZkProver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterZkProver").field("config", &self.config).finish_non_exhaustive()
    }
}

impl ClusterZkProver {
    /// Maximum number of deterministic cluster proof ids to try for one request.
    pub const MAX_SUBMIT_ATTEMPTS: u64 = 8;

    /// Number of input-hash bytes kept in each cluster proof id.
    pub const PROOF_ID_FINGERPRINT_BYTES: usize = 16;

    /// Create a cluster prover with a witness provider and cluster config.
    pub const fn new(provider: OpSuccinctWitnessProvider, config: ClusterZkProverConfig) -> Self {
        Self { provider, config }
    }

    /// Builds an SP1 cluster backend.
    pub async fn build_until_cancelled(
        config: SuccinctClusterBackendConfig,
        witness_provider: Option<OpSuccinctWitnessProvider>,
        cancel: &CancellationToken,
    ) -> Result<Option<Arc<dyn ZkProver>>, SuccinctZkProverBuildError> {
        let SuccinctClusterBackendConfig {
            rpc,
            cluster_rpc,
            s3_bucket,
            s3_region,
            timeout,
            range_cycle_limit,
            range_gas_limit,
            aggregation_cycle_limit,
            aggregation_gas_limit,
        } = config;

        info!(backend = "cluster", "using Succinct SP1 cluster backend");
        info!("computing range verification key");
        let Some((range_vk, aggregation_vk)) = SuccinctZkProverBuilder::complete_unless_cancelled(
            cancel,
            async {
                super::utils::cluster_setup_vkeys().await.map_err(|error| {
                    SuccinctZkProverBuildError::boxed_operation(
                        "failed to compute proof verification keys",
                        error.into_boxed_dyn_error(),
                    )
                })
            },
            "proof_verification_keys",
        )
        .await?
        else {
            return Ok(None);
        };
        info!("range verification key computed successfully");

        let provider = match witness_provider {
            Some(provider) => provider,
            None => {
                let Some(provider) =
                    SuccinctZkProverBuilder::build_witness_provider(rpc, cancel).await?
                else {
                    return Ok(None);
                };
                provider
            }
        };
        let rollup_config_hash = provider.rollup_config_hash().map_err(|error| {
            SuccinctZkProverBuildError::operation("failed to hash rollup config", error)
        })?;
        let Some((artifact_store, artifact_store_config)) =
            Self::s3_artifact_store(s3_bucket, s3_region, cancel).await?
        else {
            return Ok(None);
        };
        let Some(service_client) = SuccinctZkProverBuilder::complete_unless_cancelled(
            cancel,
            async {
                // The upstream constructor consumes the endpoint string, and the proof config
                // needs to retain it for request submission.
                ClusterServiceClient::new(cluster_rpc.clone(), None).await.map_err(|error| {
                    SuccinctZkProverBuildError::boxed_operation(
                        "failed to create SP1 cluster client",
                        error.into(),
                    )
                })
            },
            "sp1_cluster_client",
        )
        .await?
        else {
            return Ok(None);
        };
        let prover_config = ClusterZkProverConfig {
            cluster: Arc::new(ClusterProofConfig {
                cluster_rpc,
                artifact_store,
                artifact_store_config,
                service_client,
            }),
            range_vk: range_vk.into(),
            aggregation_vk: aggregation_vk.bytes32_raw(),
            rollup_config_hash,
            timeout,
            range_cycle_limit,
            range_gas_limit,
            aggregation_cycle_limit,
            aggregation_gas_limit,
        };

        Ok(Some(Arc::new(Self::new(provider, prover_config))))
    }

    /// Builds S3 artifact storage for SP1 cluster requests.
    pub async fn s3_artifact_store(
        bucket: String,
        region: String,
        cancel: &CancellationToken,
    ) -> Result<
        Option<(ClusterArtifactStore, sp1_cluster_utils::ArtifactStoreConfig)>,
        SuccinctZkProverBuildError,
    > {
        info!("using S3 artifact storage");
        let Some(download_client) = SuccinctZkProverBuilder::complete_unless_cancelled(
            cancel,
            async {
                Ok(sp1_cluster_artifact::s3::S3ArtifactClient::create_s3_sdk_download_client(
                    region.clone(),
                )
                .await)
            },
            "s3_download_client",
        )
        .await?
        else {
            return Ok(None);
        };
        let download_mode = sp1_cluster_artifact::s3::S3DownloadMode::AwsSDK(download_client);
        let bucket_for_config = bucket.clone();
        let region_for_config = region.clone();
        let Some(client) = SuccinctZkProverBuilder::complete_unless_cancelled(
            cancel,
            async move {
                Ok(sp1_cluster_artifact::s3::S3ArtifactClient::new(
                    region,
                    bucket,
                    32,
                    download_mode,
                )
                .await)
            },
            "s3_artifact_client",
        )
        .await?
        else {
            return Ok(None);
        };

        Ok(Some((
            ClusterArtifactStore::S3(client),
            sp1_cluster_utils::ArtifactStoreConfig::S3 {
                bucket: bucket_for_config,
                region: region_for_config,
            },
        )))
    }

    /// Build the first-attempt cluster range proof id for a prover-service session.
    ///
    /// `fingerprint` comes from [`Self::range_proof_fingerprint`], so a session id reused with
    /// different inputs gets its own ids and attempt counter. Later attempts add a retry suffix
    /// with [`Self::with_retry`].
    pub fn range_base_proof_id(request_session_id: &str, fingerprint: &str) -> String {
        format!("prover_service_{request_session_id}_{fingerprint}")
    }

    /// Build the first-attempt cluster aggregation proof id for a prover-service session.
    ///
    /// `fingerprint` comes from [`Self::aggregation_proof_fingerprint`].
    pub fn aggregation_base_proof_id(request_session_id: &str, fingerprint: &str) -> String {
        format!("prover_service_{request_session_id}_aggregation_{fingerprint}")
    }

    /// Cluster proof id for `attempt` of a base proof id: the base id itself for the first
    /// attempt, then `{base}_retry_{attempt}`.
    pub fn with_retry(base_proof_id: &str, attempt: u64) -> String {
        if attempt == 0 {
            return base_proof_id.to_owned();
        }
        format!("{base_proof_id}_retry_{attempt}")
    }

    /// Fingerprint of every input that determines a range proof: the block range, the
    /// intermediate block interval, the effective sequence window, the L1 head, the schedule
    /// block, the range program verifying key, and the rollup config hash. Cycle and gas limits
    /// only bound execution, so they are left out; the VM and backend selectors are fixed for this
    /// backend.
    ///
    /// The prover-service job attempt is bound too (see [`Self::encode_job_attempt`]), so each
    /// requeue or recreated request starts a fresh set of [`Self::MAX_SUBMIT_ATTEMPTS`] cluster
    /// ids, while a reclaim or worker restart on the same job attempt reuses them.
    pub fn range_proof_fingerprint(
        request: &ZkProofRequest,
        job_attempt: &ProofJobAttempt,
        default_sequence_window: u64,
        range_vk: [u8; 32],
        rollup_config_hash: B256,
    ) -> String {
        let mut preimage = b"range".to_vec();
        Self::encode_job_attempt(&mut preimage, job_attempt);
        Self::encode_range_inputs(&mut preimage, request, default_sequence_window);
        preimage.extend_from_slice(&range_vk);
        preimage.extend_from_slice(rollup_config_hash.as_slice());
        Self::fingerprint(&preimage)
    }

    /// Fingerprint of every input that determines an aggregation proof: the aggregated range
    /// proof, the range request inputs, the prover address, the range and aggregation program
    /// verifying keys, and the rollup config hash. The aggregation L1 head is derived from the
    /// range proof. The prover-service job attempt is bound as in
    /// [`Self::range_proof_fingerprint`].
    pub fn aggregation_proof_fingerprint(
        request: &SnarkPlonkProofRequest,
        job_attempt: &ProofJobAttempt,
        range_session: &ClusterSessionId,
        default_sequence_window: u64,
        range_vk: [u8; 32],
        aggregation_vk: [u8; 32],
        rollup_config_hash: B256,
    ) -> String {
        let mut preimage = b"aggregation".to_vec();
        Self::encode_job_attempt(&mut preimage, job_attempt);
        Self::encode_range_inputs(&mut preimage, &request.proof, default_sequence_window);
        preimage.extend_from_slice(request.prover_address.as_slice());
        preimage.extend_from_slice(&range_vk);
        preimage.extend_from_slice(&aggregation_vk);
        preimage.extend_from_slice(rollup_config_hash.as_slice());
        for field in [&range_session.proof_id, &range_session.proof_output_id] {
            preimage.extend_from_slice(&(field.len() as u64).to_be_bytes());
            preimage.extend_from_slice(field.as_bytes());
        }
        Self::fingerprint(&preimage)
    }

    /// Append the prover-service job attempt to a fingerprint preimage at a fixed width: the
    /// request row's creation time as big-endian `i64` unix microseconds (the precision the
    /// prover-service database stores), then the requeue count as big-endian `u32`.
    pub fn encode_job_attempt(preimage: &mut Vec<u8>, job_attempt: &ProofJobAttempt) {
        preimage.extend_from_slice(&job_attempt.created_at.timestamp_micros().to_be_bytes());
        preimage.extend_from_slice(&job_attempt.retry_count.to_be_bytes());
    }

    /// Append the range request inputs to a fingerprint preimage with an unambiguous encoding.
    ///
    /// The sequence window is encoded as the value the witness provider uses, so a request that
    /// omits it binds `default_sequence_window`.
    pub fn encode_range_inputs(
        preimage: &mut Vec<u8>,
        request: &ZkProofRequest,
        default_sequence_window: u64,
    ) {
        // Destructured exhaustively so a new request field must be bound or ignored here.
        let ZkProofRequest {
            start_block_number,
            number_of_blocks_to_prove,
            sequence_window,
            l1_head,
            schedule_l2_block_number,
            intermediate_block_interval,
            zk_vm: _,
            zk_backend: _,
        } = request;
        preimage.extend_from_slice(&start_block_number.to_be_bytes());
        preimage.extend_from_slice(&number_of_blocks_to_prove.to_be_bytes());
        preimage.extend_from_slice(&intermediate_block_interval.get().to_be_bytes());
        preimage
            .extend_from_slice(&sequence_window.unwrap_or(default_sequence_window).to_be_bytes());
        match schedule_l2_block_number {
            Some(value) => {
                preimage.push(1);
                preimage.extend_from_slice(&value.to_be_bytes());
            }
            None => preimage.push(0),
        }
        match l1_head {
            Some(l1_head) => {
                preimage.push(1);
                preimage.extend_from_slice(l1_head.as_slice());
            }
            None => preimage.push(0),
        }
    }

    /// Hex encoding of the first [`Self::PROOF_ID_FINGERPRINT_BYTES`] bytes of the preimage's
    /// keccak256 hash.
    pub fn fingerprint(preimage: &[u8]) -> String {
        hex::encode(&keccak256(preimage)[..Self::PROOF_ID_FINGERPRINT_BYTES])
    }

    /// Build a detailed failure reason from a cluster proof request proto.
    pub fn format_cluster_failure(req: &ClusterProtoProofRequest) -> String {
        let mut parts = vec!["proof generation failed".to_owned()];

        if let Some(exec) = &req.execution_result {
            let exec_status = ExecutionStatus::try_from(exec.status)
                .map(|s| s.as_str_name().to_owned())
                .unwrap_or_else(|_| format!("UNKNOWN({})", exec.status));
            parts.push(format!("execution_status={exec_status}"));

            let cause = ExecutionFailureCause::try_from(exec.failure_cause)
                .map(|c| c.as_str_name().to_owned())
                .unwrap_or_else(|_| format!("UNKNOWN({})", exec.failure_cause));
            if exec.failure_cause != 0 {
                parts.push(format!("failure_cause={cause}"));
            }

            if exec.cycles > 0 {
                parts.push(format!("cycles={}", exec.cycles));
            }
            if exec.gas > 0 {
                parts.push(format!("gas={}", exec.gas));
            }
        }

        if !req.metadata.is_empty() {
            parts.push(format!("metadata={}", req.metadata));
        }
        if let Some(extra) = &req.extra_data
            && !extra.is_empty()
        {
            parts.push(format!("extra_data={extra}"));
        }

        parts.join("; ")
    }

    /// Fetch a cluster proof request by id.
    pub async fn get_cluster_request(
        &self,
        proof_id: &str,
    ) -> Result<Option<ClusterProtoProofRequest>, ZkProverError> {
        let request = ProofRequestGetRequest { proof_id: proof_id.to_owned() };
        backoff::future::retry(self.config.cluster.service_client.backoff.clone(), || async {
            let mut client = self.config.cluster.service_client.rpc.clone();
            match client.proof_request_get(request.clone()).await {
                Ok(response) => Ok(response.into_inner().proof_request),
                Err(status) => {
                    if Self::is_missing_cluster_request_status(
                        i32::from(status.code()),
                        status.message(),
                    ) {
                        return Ok(None);
                    }

                    Err(sp1_cluster_common::util::status_to_backoff_error(status))
                }
            }
        })
        .await
        .map_err(|e| backend_error!("failed to get cluster proof: {e}"))
    }

    /// Fetch a cluster proof request by id without the cluster client's retry policy.
    pub async fn get_cluster_request_once(
        &self,
        proof_id: &str,
    ) -> Result<Option<ClusterProtoProofRequest>, ZkProverError> {
        let request = ProofRequestGetRequest { proof_id: proof_id.to_owned() };
        let mut client = self.config.cluster.service_client.rpc.clone();
        match client.proof_request_get(request).await {
            Ok(response) => Ok(response.into_inner().proof_request),
            Err(status) => {
                if Self::is_missing_cluster_request_status(
                    i32::from(status.code()),
                    status.message(),
                ) {
                    return Ok(None);
                }

                Err(backend_error!("failed to get cluster proof: {status}"))
            }
        }
    }

    /// Returns true if a cluster gRPC status represents a missing proof request.
    pub fn is_missing_cluster_request_status(code: i32, message: &str) -> bool {
        if code == i32::from(tonic::Code::NotFound) {
            return true;
        }

        // Self-hosted sp1-cluster v2.3.2 reports missing rows as Internal.
        if code == i32::from(tonic::Code::Internal)
            && message.contains("Failed to get proof request")
            && message.contains("no rows returned")
        {
            warn!(
                grpc_code = code,
                error_message = %message,
                "cluster proof request missing row returned as internal error"
            );
            return true;
        }

        false
    }

    /// Decode the cluster proof request status without mapping unknown values to unspecified.
    pub fn cluster_proof_status(
        req: &ClusterProtoProofRequest,
    ) -> Result<ProofRequestStatus, ZkProverError> {
        ProofRequestStatus::try_from(req.proof_status).map_err(|_| {
            backend_error!("cluster proof {} has unknown proof status {}", req.id, req.proof_status)
        })
    }

    /// Validate that an existing cluster request is safe to resume after create raced.
    pub fn validate_existing_cluster_request(
        req: &ClusterProtoProofRequest,
    ) -> Result<ProofRequestStatus, ZkProverError> {
        let proof_status = Self::cluster_proof_status(req)?;
        match proof_status {
            ProofRequestStatus::Failed | ProofRequestStatus::Cancelled => {
                error!(
                    proof_id = %req.id,
                    proof_status = %proof_status.as_str_name(),
                    "cluster proof created concurrently but already terminal"
                );
                return Err(backend_error!(
                    "cluster proof {} created concurrently but already terminal: {}",
                    req.id,
                    proof_status.as_str_name()
                ));
            }
            ProofRequestStatus::Unspecified => {
                error!(
                    proof_id = %req.id,
                    "cluster proof created concurrently but has unspecified status"
                );
                return Err(backend_error!(
                    "cluster proof {} created concurrently but has unspecified status",
                    req.id
                ));
            }
            ProofRequestStatus::Pending => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|e| backend_error!("invalid unix timestamp: {e}"))?
                    .as_secs();
                if req.deadline <= now {
                    error!(
                        proof_id = %req.id,
                        deadline = req.deadline,
                        now = now,
                        "cluster proof created concurrently but deadline already elapsed"
                    );
                    return Err(backend_error!(
                        "cluster proof {} created concurrently but deadline already elapsed",
                        req.id
                    ));
                }
            }
            ProofRequestStatus::Completed => {}
        }

        Ok(proof_status)
    }

    /// Convert a cluster proof request into a persisted session id.
    pub fn session_id_from_request(
        req: &ClusterProtoProofRequest,
    ) -> Result<ClusterSessionId, ZkProverError> {
        let proof_output_id = req
            .proof_artifact_id
            .clone()
            .ok_or_else(|| backend_error!("cluster proof {} has no proof artifact id", req.id))?;
        Ok(ClusterSessionId { proof_id: req.id.clone(), proof_output_id })
    }

    /// Find a usable cluster proof id, scanning candidates from `id_for_attempt` and skipping any
    /// terminal or deadline-elapsed request. Returns `(id, None)` for a free id, or `(id,
    /// Some(backend_session_id))` when a still-usable request can be reused directly.
    pub async fn find_available_proof_id(
        &self,
        request_session_id: &str,
        stage: &str,
        id_for_attempt: impl Fn(u64) -> String,
    ) -> Result<(String, Option<String>), ZkProverError> {
        for attempt in 0..Self::MAX_SUBMIT_ATTEMPTS {
            let candidate = id_for_attempt(attempt);
            let Some(existing) = self.get_cluster_request_once(&candidate).await? else {
                return Ok((candidate, None));
            };

            let proof_status = Self::cluster_proof_status(&existing)?;
            match proof_status {
                ProofRequestStatus::Failed | ProofRequestStatus::Cancelled => {
                    info!(
                        proof_id = %candidate,
                        stage = stage,
                        proof_status = %proof_status.as_str_name(),
                        "existing cluster request is terminal, trying next proof id"
                    );
                }
                ProofRequestStatus::Pending => {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|e| backend_error!("invalid unix timestamp: {e}"))?
                        .as_secs();
                    if existing.deadline <= now {
                        info!(
                            proof_id = %candidate,
                            stage = stage,
                            deadline = existing.deadline,
                            now = now,
                            "existing cluster request deadline elapsed, trying next proof id"
                        );
                        continue;
                    }

                    info!(proof_id = %candidate, stage = stage, "cluster request already exists");
                    let backend_session_id =
                        Self::session_id_from_request(&existing)?.to_backend_session_id()?;
                    return Ok((candidate, Some(backend_session_id)));
                }
                ProofRequestStatus::Unspecified => {
                    return Err(backend_error!(
                        "cluster {stage} proof {candidate} has unspecified status"
                    ));
                }
                ProofRequestStatus::Completed => {
                    info!(proof_id = %candidate, stage = stage, "cluster request already exists");
                    let backend_session_id =
                        Self::session_id_from_request(&existing)?.to_backend_session_id()?;
                    return Ok((candidate, Some(backend_session_id)));
                }
            }
        }

        Err(backend_error!(
            "exhausted {} cluster {stage} submit attempts for request session id {request_session_id}",
            Self::MAX_SUBMIT_ATTEMPTS
        ))
    }

    /// Submit a compressed range proof to the cluster.
    pub async fn submit_range_proof(
        &self,
        request: &ZkProofRequest,
        request_session_id: &str,
        job_attempt: &ProofJobAttempt,
    ) -> Result<String, ZkProverError> {
        let fingerprint = Self::range_proof_fingerprint(
            request,
            job_attempt,
            self.provider.default_sequence_window(),
            self.config.range_vk.bytes32_raw(),
            self.config.rollup_config_hash,
        );
        let base_proof_id = Self::range_base_proof_id(request_session_id, &fingerprint);
        let (proof_id, existing_backend_session_id) = self
            .find_available_proof_id(request_session_id, "range", |attempt| {
                Self::with_retry(&base_proof_id, attempt)
            })
            .await?;
        if let Some(backend_session_id) = existing_backend_session_id {
            return Ok(backend_session_id);
        }

        let stdin = self
            .provider
            .generate_range_witness(request)
            .await
            .map_err(|e| backend_error!("witness generation failed: {e}"))?;

        info!(
            proof_id = %proof_id,
            timeout_secs = self.config.timeout.as_secs(),
            range_cycle_limit = self.config.range_cycle_limit,
            range_gas_limit = self.config.range_gas_limit,
            "witness generated, submitting range proof to SP1 cluster"
        );

        let session = self.create_cluster_request(proof_id, stdin, ProofMode::Compressed).await?;
        let backend_session_id = session.to_backend_session_id()?;
        info!(
            proof_id = %session.proof_id,
            proof_output_id = %session.proof_output_id,
            "proof request submitted to SP1 cluster"
        );

        Ok(backend_session_id)
    }

    /// Upload the stage artifacts and create the cluster proof request, dispatching on the
    /// configured artifact store.
    pub async fn create_cluster_request(
        &self,
        proof_id: String,
        stdin: SP1Stdin,
        proof_mode: ProofMode,
    ) -> Result<ClusterSessionId, ZkProverError> {
        match &self.config.cluster.artifact_store {
            ClusterArtifactStore::Redis(client) => {
                self.create_cluster_request_with_client(client.clone(), proof_id, stdin, proof_mode)
                    .await
            }
            ClusterArtifactStore::S3(client) => {
                self.create_cluster_request_with_client(client.clone(), proof_id, stdin, proof_mode)
                    .await
            }
        }
    }

    /// Upload the stage artifacts with the provided client and create the cluster request. The
    /// `proof_mode` selects the stage: `Compressed` for the range proof, `Plonk` for aggregation.
    pub async fn create_cluster_request_with_client<A>(
        &self,
        artifact_client: A,
        proof_id: String,
        stdin: SP1Stdin,
        proof_mode: ProofMode,
    ) -> Result<ClusterSessionId, ZkProverError>
    where
        A: sp1_prover_types::ArtifactClient,
    {
        let (elf, cycle_limit, gas_limit, stage) = match proof_mode {
            ProofMode::Compressed => (
                base_proof_succinct_elfs::RANGE_ELF_EMBEDDED,
                self.config.range_cycle_limit,
                self.config.range_gas_limit,
                "range",
            ),
            ProofMode::Plonk => (
                base_proof_succinct_elfs::AGGREGATION_ELF,
                self.config.aggregation_cycle_limit,
                self.config.aggregation_gas_limit,
                "aggregation",
            ),
            other => {
                return Err(backend_error!(
                    "unsupported cluster proof mode: {}",
                    other.as_str_name()
                ));
            }
        };

        let elf_id = artifact_client
            .create_artifact()
            .map_err(|e| backend_error!("failed to create {stage} ELF artifact: {e}"))?;
        artifact_client
            .upload_with_type(&elf_id, ArtifactType::Program, elf.to_vec())
            .await
            .map_err(|e| backend_error!("failed to upload {stage} ELF: {e}"))?;

        let stdin_id = artifact_client
            .create_artifact()
            .map_err(|e| backend_error!("failed to create {stage} stdin artifact: {e}"))?;
        artifact_client
            .upload_with_type(&stdin_id, ArtifactType::Stdin, stdin)
            .await
            .map_err(|e| backend_error!("failed to upload {stage} stdin: {e}"))?;

        let proof_output_id = artifact_client
            .create_artifact()
            .map_err(|e| backend_error!("failed to create {stage} proof artifact: {e}"))?;
        let proof_output_id = proof_output_id.to_id();
        let deadline = SystemTime::now() + self.config.timeout;
        let deadline = deadline
            .duration_since(UNIX_EPOCH)
            .map_err(|e| backend_error!("invalid cluster {stage} deadline: {e}"))?
            .as_secs();

        let request = ProofRequestCreateRequest {
            proof_id: proof_id.clone(),
            program_artifact_id: elf_id.to_id(),
            stdin_artifact_id: stdin_id.to_id(),
            options_artifact_id: Some((proof_mode as i32).to_string()),
            proof_artifact_id: Some(proof_output_id.clone()),
            requester: vec![],
            deadline,
            cycle_limit,
            gas_limit,
            scheduled_by: None,
            stdin_private: false,
        };

        match self.config.cluster.service_client.create_proof_request(request).await {
            Ok(()) => Ok(ClusterSessionId { proof_id, proof_output_id }),
            Err(e) => {
                if let Some(existing) = self.get_cluster_request(&proof_id).await? {
                    let proof_status = Self::validate_existing_cluster_request(&existing)
                        .inspect_err(|_| {
                            error!(
                                proof_id = %proof_id,
                                stage = stage,
                                error = %e,
                                "cluster proof create raced into an unusable existing request"
                            );
                        })?;

                    info!(
                        proof_id = %proof_id,
                        stage = stage,
                        proof_status = %proof_status.as_str_name(),
                        error = %e,
                        "cluster proof create raced, using existing request"
                    );
                    return Self::session_id_from_request(&existing);
                }

                error!(
                    proof_id = %proof_id,
                    stage = stage,
                    error = %e,
                    "cluster proof create failed with no existing request"
                );
                Err(backend_error!("failed to create cluster {stage} proof: {e}"))
            }
        }
    }

    /// Submit the PLONK aggregation proof after the compressed range proof completes.
    pub async fn submit_aggregation_proof(
        &self,
        request: &SnarkPlonkProofRequest,
        request_session_id: &str,
        job_attempt: &ProofJobAttempt,
        range_backend_session_id: &str,
    ) -> Result<String, ZkProverError> {
        let range_session = ClusterSessionId::parse(range_backend_session_id)?;
        let fingerprint = Self::aggregation_proof_fingerprint(
            request,
            job_attempt,
            &range_session,
            self.provider.default_sequence_window(),
            self.config.range_vk.bytes32_raw(),
            self.config.aggregation_vk,
            self.config.rollup_config_hash,
        );
        let base_proof_id = Self::aggregation_base_proof_id(request_session_id, &fingerprint);
        let (proof_id, existing_backend_session_id) = self
            .find_available_proof_id(request_session_id, "aggregation", |attempt| {
                Self::with_retry(&base_proof_id, attempt)
            })
            .await?;
        if let Some(backend_session_id) = existing_backend_session_id {
            return Ok(backend_session_id);
        }

        let range_proof = self.download_cluster_proof(&range_session).await?;
        let stdin = self
            .provider
            .generate_aggregation_witness(
                range_proof,
                self.config.range_vk.as_ref(),
                request.prover_address,
            )
            .await
            .map_err(|e| backend_error!("aggregation witness generation failed: {e}"))?;

        let session = self.create_cluster_request(proof_id, stdin, ProofMode::Plonk).await?;
        let backend_session_id = session.to_backend_session_id()?;
        info!(
            proof_id = %session.proof_id,
            proof_output_id = %session.proof_output_id,
            cycle_limit = self.config.aggregation_cycle_limit,
            gas_limit = self.config.aggregation_gas_limit,
            "aggregation proof request submitted to SP1 cluster"
        );

        Ok(backend_session_id)
    }

    /// Download the proof output artifact.
    pub async fn download_cluster_proof(
        &self,
        session: &ClusterSessionId,
    ) -> Result<SP1ProofWithPublicValues, ZkProverError> {
        let backend_session_id = session.to_backend_session_id()?;
        let proof_output_id = Artifact::from(session.proof_output_id.clone());
        let proof: ProofFromNetwork = match &self.config.cluster.artifact_store {
            ClusterArtifactStore::Redis(client) => {
                client.download_with_type(&proof_output_id, ArtifactType::Proof).await
            }
            ClusterArtifactStore::S3(client) => {
                client.download_with_type(&proof_output_id, ArtifactType::Proof).await
            }
        }
        .map_err(|e| ZkProverError::BackendDownloadFailed {
            backend_session_id,
            source: format!("failed to download cluster proof artifact: {e:#}").into(),
        })?;

        Ok(proof.into())
    }
}

#[async_trait]
impl ZkProver for ClusterZkProver {
    /// Submit the initial range (STARK) proof for a request. Range proof ids are keyed on
    /// `request_session_id` plus a fingerprint of the request inputs and `job_attempt`;
    /// aggregation runs later under a distinct `_aggregation` proof id (see
    /// `aggregation_base_proof_id`).
    async fn submit(
        &self,
        request: &ZkProofRequest,
        request_session_id: &str,
        job_attempt: &ProofJobAttempt,
    ) -> Result<String, ZkProverError> {
        self.submit_range_proof(request, request_session_id, job_attempt).await
    }

    async fn poll(&self, backend_session_id: &str) -> Result<ZkSessionState, ZkProverError> {
        let session = ClusterSessionId::parse(backend_session_id)?;
        let Some(req) = self.get_cluster_request(&session.proof_id).await? else {
            return Ok(ZkSessionState::NotFound);
        };

        let proof_status = Self::cluster_proof_status(&req)?;
        match proof_status {
            ProofRequestStatus::Completed => Ok(ZkSessionState::Completed),
            ProofRequestStatus::Failed => {
                Ok(ZkSessionState::Failed(Self::format_cluster_failure(&req)))
            }
            ProofRequestStatus::Cancelled => {
                Ok(ZkSessionState::Failed("proof generation cancelled".to_owned()))
            }
            ProofRequestStatus::Pending => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|e| backend_error!("invalid unix timestamp: {e}"))?
                    .as_secs();
                if req.deadline <= now {
                    warn!(
                        proof_id = %session.proof_id,
                        deadline = req.deadline,
                        now = now,
                        "cluster proof request deadline elapsed"
                    );
                    return Ok(ZkSessionState::Failed(format!(
                        "cluster proof {} deadline elapsed before being picked up",
                        session.proof_id
                    )));
                }

                Ok(ZkSessionState::Running)
            }
            ProofRequestStatus::Unspecified => {
                error!(
                    proof_id = %session.proof_id,
                    proof_status = %proof_status.as_str_name(),
                    "unexpected cluster proof status"
                );
                Err(backend_error!(
                    "unexpected cluster proof status for {}: {}",
                    session.proof_id,
                    proof_status.as_str_name()
                ))
            }
        }
    }

    async fn cancel(&self, backend_session_id: &str) -> Result<(), ZkProverError> {
        let session = ClusterSessionId::parse(backend_session_id)?;
        self.config
            .cluster
            .service_client
            .cancel_proof_request(ProofRequestCancelRequest { proof_id: session.proof_id })
            .await
            .map_err(|e| backend_error!("failed to cancel cluster proof request: {e}"))
    }

    async fn submit_next(
        &self,
        request: &SnarkPlonkProofRequest,
        request_session_id: &str,
        job_attempt: &ProofJobAttempt,
        completed_backend_session_id: &str,
    ) -> Result<String, ZkProverError> {
        self.submit_aggregation_proof(
            request,
            request_session_id,
            job_attempt,
            completed_backend_session_id,
        )
        .await
    }

    async fn download(
        &self,
        session_type: SessionType,
        backend_session_id: &str,
    ) -> Result<ProofResult, ZkProverError> {
        let session = ClusterSessionId::parse(backend_session_id)?;
        let req = self
            .get_cluster_request(&session.proof_id)
            .await?
            .ok_or_else(|| backend_error!("cluster proof {} not found", session.proof_id))?;
        let proof_status = Self::cluster_proof_status(&req)?;
        if proof_status != ProofRequestStatus::Completed {
            return Err(backend_error!(
                "cluster proof {} is not completed (status: {})",
                session.proof_id,
                proof_status.as_str_name()
            ));
        }

        let proof = self.download_cluster_proof(&session).await?;
        let proof = bincode::serde::encode_to_vec(&proof, bincode::config::standard())
            .map_err(|e| backend_error!("failed to serialize proof: {e}"))?;

        let proof = ZkProofResult { zk_vm: ZkVm::Sp1, proof: proof.into(), execution_stats: None };
        match session_type {
            SessionType::Snark => Ok(ProofResult::SnarkPlonk(SnarkPlonkProofResult { proof })),
            SessionType::Stark => Ok(ProofResult::Compressed(proof)),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for [`ClusterZkProver`].
    //!
    //! Download error-classification tests use a hand-rolled [`ClusterService`] gRPC fake and a
    //! minimal missing-key Redis RESP stub instead of `mockall::automock` because
    //! [`ClusterZkProver`] owns concrete third-party clients ([`ClusterServiceClient`] and
    //! [`RedisArtifactClient`]) rather than internal traits, so exercising `download` and
    //! `submit_aggregation_proof` requires real gRPC and RESP responses over localhost.

    use std::{num::NonZeroU64, sync::Arc, time::Duration};

    use alloy_primitives::{Address, B256};
    use alloy_provider::ProviderBuilder;
    use async_trait::async_trait;
    use base_proof_zk_host::{ProofJobAttempt, ZkProver, ZkProverError};
    use base_proof_zk_witness::fetcher::{OPSuccinctDataFetcher, RPCConfig};
    use base_prover_service_protocol::{
        SessionType, SnarkPlonkProofRequest, ZkBackend, ZkProofRequest, ZkVm,
    };
    use chrono::DateTime;
    use sp1_cluster_artifact::redis::RedisArtifactClient;
    use sp1_cluster_common::{
        client::ClusterServiceClient,
        proto::{
            ClusterComponentManifest, ProofRequest as ClusterProtoProofRequest,
            ProofRequestCancelRequest, ProofRequestCreateRequest, ProofRequestGetRequest,
            ProofRequestGetResponse, ProofRequestListRequest, ProofRequestListResponse,
            ProofRequestStatus, ProofRequestUpdateRequest, SetClusterComponentInfoRequest,
            cluster_service_server::{ClusterService, ClusterServiceServer},
        },
    };
    use sp1_cluster_utils::ArtifactStoreConfig;
    use sp1_sdk::SP1VerifyingKey;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    use tonic::{
        Request, Response, Status, codegen::tokio_stream::wrappers::TcpListenerStream,
        transport::Server,
    };

    use super::{
        ClusterArtifactStore, ClusterProofConfig, ClusterSessionId, ClusterZkProver,
        ClusterZkProverConfig,
    };
    use crate::succinct::OpSuccinctWitnessProvider;

    /// Job attempt of a proof request row created at a fixed time and never requeued.
    const FIRST_JOB_ATTEMPT: ProofJobAttempt = ProofJobAttempt {
        created_at: DateTime::from_timestamp_nanos(1_700_000_000_123_456_000),
        retry_count: 0,
    };

    /// Prover-level inputs bound into every proof id, varied one at a time by the tests.
    #[derive(Clone, Copy)]
    struct Binding {
        job_attempt: ProofJobAttempt,
        default_sequence_window: u64,
        range_vk: [u8; 32],
        aggregation_vk: [u8; 32],
        rollup_config_hash: B256,
    }

    impl Binding {
        const BASE: Self = Self {
            job_attempt: FIRST_JOB_ATTEMPT,
            default_sequence_window: 50,
            range_vk: [7; 32],
            aggregation_vk: [3; 32],
            rollup_config_hash: B256::repeat_byte(4),
        };

        fn range_ids(self, request: &ZkProofRequest) -> Vec<String> {
            let fingerprint = ClusterZkProver::range_proof_fingerprint(
                request,
                &self.job_attempt,
                self.default_sequence_window,
                self.range_vk,
                self.rollup_config_hash,
            );
            (0..ClusterZkProver::MAX_SUBMIT_ATTEMPTS)
                .map(|attempt| {
                    ClusterZkProver::with_retry(
                        &ClusterZkProver::range_base_proof_id("session-1", &fingerprint),
                        attempt,
                    )
                })
                .collect()
        }

        fn aggregation_ids(
            self,
            request: &SnarkPlonkProofRequest,
            range_session: &ClusterSessionId,
        ) -> Vec<String> {
            let fingerprint = ClusterZkProver::aggregation_proof_fingerprint(
                request,
                &self.job_attempt,
                range_session,
                self.default_sequence_window,
                self.range_vk,
                self.aggregation_vk,
                self.rollup_config_hash,
            );
            (0..ClusterZkProver::MAX_SUBMIT_ATTEMPTS)
                .map(|attempt| {
                    ClusterZkProver::with_retry(
                        &ClusterZkProver::aggregation_base_proof_id("session-1", &fingerprint),
                        attempt,
                    )
                })
                .collect()
        }
    }

    fn range_request() -> ZkProofRequest {
        ZkProofRequest {
            start_block_number: 100,
            number_of_blocks_to_prove: 20,
            sequence_window: None,
            l1_head: Some(B256::repeat_byte(1)),
            schedule_l2_block_number: Some(90),
            intermediate_block_interval: NonZeroU64::new(5).unwrap(),
            zk_vm: ZkVm::Sp1,
            zk_backend: ZkBackend::Cluster,
        }
    }

    fn aggregation_request() -> SnarkPlonkProofRequest {
        SnarkPlonkProofRequest { proof: range_request(), prover_address: Address::repeat_byte(2) }
    }

    fn range_session() -> ClusterSessionId {
        ClusterSessionId { proof_id: "range-1".to_owned(), proof_output_id: "output-1".to_owned() }
    }

    fn assert_disjoint(left: &[String], right: &[String], case: &str) {
        assert!(left.iter().all(|id| !right.contains(id)), "{case}: proof ids overlap");
    }

    #[test]
    fn range_proof_id_uses_retry_suffix_after_first_attempt() {
        let base = ClusterZkProver::range_base_proof_id("session-1", "abcd");
        let first = ClusterZkProver::with_retry(&base, 0);
        let retry = ClusterZkProver::with_retry(&base, 2);

        assert_eq!(first, "prover_service_session-1_abcd");
        assert_eq!(retry, "prover_service_session-1_abcd_retry_2");
    }

    #[test]
    fn aggregation_proof_id_uses_stage_suffix() {
        let base = ClusterZkProver::aggregation_base_proof_id("session-1", "abcd");
        let first = ClusterZkProver::with_retry(&base, 0);
        let retry = ClusterZkProver::with_retry(&base, 2);

        assert_eq!(first, "prover_service_session-1_aggregation_abcd");
        assert_eq!(retry, "prover_service_session-1_aggregation_abcd_retry_2");
    }

    #[test]
    fn range_proof_ids_bind_the_l1_head() {
        let other = ZkProofRequest { l1_head: Some(B256::repeat_byte(9)), ..range_request() };

        assert_disjoint(
            &Binding::BASE.range_ids(&range_request()),
            &Binding::BASE.range_ids(&other),
            "l1_head",
        );
    }

    #[test]
    fn range_proof_ids_bind_every_proof_input() {
        let base = Binding::BASE.range_ids(&range_request());
        let cases = [
            ("start block", ZkProofRequest { start_block_number: 105, ..range_request() }),
            ("block count", ZkProofRequest { number_of_blocks_to_prove: 25, ..range_request() }),
            (
                "block interval",
                ZkProofRequest {
                    intermediate_block_interval: NonZeroU64::new(10).unwrap(),
                    ..range_request()
                },
            ),
            ("sequence window", ZkProofRequest { sequence_window: Some(51), ..range_request() }),
            ("missing l1_head", ZkProofRequest { l1_head: None, ..range_request() }),
            (
                "schedule block",
                ZkProofRequest { schedule_l2_block_number: Some(91), ..range_request() },
            ),
        ];
        for (case, request) in cases {
            assert_disjoint(&base, &Binding::BASE.range_ids(&request), case);
        }
        assert_disjoint(
            &base,
            &Binding { range_vk: [8; 32], ..Binding::BASE }.range_ids(&range_request()),
            "range vk",
        );
        assert_disjoint(
            &base,
            &Binding { rollup_config_hash: B256::repeat_byte(5), ..Binding::BASE }
                .range_ids(&range_request()),
            "rollup config",
        );
    }

    #[test]
    fn aggregation_proof_ids_bind_every_proof_input() {
        let base = Binding::BASE.aggregation_ids(&aggregation_request(), &range_session());
        let other_prover = SnarkPlonkProofRequest {
            prover_address: Address::repeat_byte(3),
            ..aggregation_request()
        };
        let other_l1_head = SnarkPlonkProofRequest {
            proof: ZkProofRequest { l1_head: Some(B256::repeat_byte(9)), ..range_request() },
            ..aggregation_request()
        };
        let other_range_output =
            ClusterSessionId { proof_output_id: "output-2".to_owned(), ..range_session() };
        let other_range_request =
            ClusterSessionId { proof_id: "range-2".to_owned(), ..range_session() };

        assert_disjoint(
            &base,
            &Binding::BASE.aggregation_ids(&other_prover, &range_session()),
            "prover address",
        );
        assert_disjoint(
            &base,
            &Binding::BASE.aggregation_ids(&other_l1_head, &range_session()),
            "l1_head",
        );
        assert_disjoint(
            &base,
            &Binding::BASE.aggregation_ids(&aggregation_request(), &other_range_output),
            "range proof output",
        );
        assert_disjoint(
            &base,
            &Binding::BASE.aggregation_ids(&aggregation_request(), &other_range_request),
            "range proof request",
        );
        assert_disjoint(
            &base,
            &Binding { range_vk: [8; 32], ..Binding::BASE }
                .aggregation_ids(&aggregation_request(), &range_session()),
            "range vk",
        );
        assert_disjoint(
            &base,
            &Binding { aggregation_vk: [9; 32], ..Binding::BASE }
                .aggregation_ids(&aggregation_request(), &range_session()),
            "aggregation vk",
        );
        assert_disjoint(
            &base,
            &Binding { rollup_config_hash: B256::repeat_byte(5), ..Binding::BASE }
                .aggregation_ids(&aggregation_request(), &range_session()),
            "rollup config",
        );
    }

    #[test]
    fn proof_ids_bind_the_effective_sequence_window() {
        let request = ZkProofRequest { l1_head: None, ..range_request() };
        let explicit = ZkProofRequest {
            sequence_window: Some(Binding::BASE.default_sequence_window),
            ..request
        };
        let other_default = Binding { default_sequence_window: 60, ..Binding::BASE };

        assert_eq!(Binding::BASE.range_ids(&request), Binding::BASE.range_ids(&explicit));
        assert_disjoint(
            &Binding::BASE.range_ids(&request),
            &other_default.range_ids(&request),
            "default sequence window",
        );

        let request = SnarkPlonkProofRequest { proof: request, ..aggregation_request() };
        let explicit = SnarkPlonkProofRequest { proof: explicit, ..aggregation_request() };
        assert_eq!(
            Binding::BASE.aggregation_ids(&request, &range_session()),
            Binding::BASE.aggregation_ids(&explicit, &range_session()),
        );
        assert_disjoint(
            &Binding::BASE.aggregation_ids(&request, &range_session()),
            &other_default.aggregation_ids(&request, &range_session()),
            "default sequence window",
        );
    }

    #[test]
    fn proof_ids_bind_the_job_attempt() {
        let requeued = Binding {
            job_attempt: ProofJobAttempt { retry_count: 1, ..FIRST_JOB_ATTEMPT },
            ..Binding::BASE
        };
        let recreated = Binding {
            job_attempt: ProofJobAttempt {
                created_at: DateTime::from_timestamp_nanos(1_700_000_000_123_457_000),
                ..FIRST_JOB_ATTEMPT
            },
            ..Binding::BASE
        };

        for (case, other) in [("requeued", requeued), ("recreated", recreated)] {
            assert_disjoint(
                &Binding::BASE.range_ids(&range_request()),
                &other.range_ids(&range_request()),
                case,
            );
            assert_disjoint(
                &Binding::BASE.aggregation_ids(&aggregation_request(), &range_session()),
                &other.aggregation_ids(&aggregation_request(), &range_session()),
                case,
            );
        }
    }

    #[test]
    fn proof_ids_are_stable_for_identical_inputs() {
        assert_eq!(
            Binding::BASE.range_ids(&range_request()),
            Binding::BASE.range_ids(&range_request())
        );
        assert_eq!(
            Binding::BASE.aggregation_ids(&aggregation_request(), &range_session()),
            Binding::BASE.aggregation_ids(&aggregation_request(), &range_session()),
        );
    }

    #[test]
    fn range_and_aggregation_proof_ids_do_not_overlap() {
        assert_disjoint(
            &Binding::BASE.range_ids(&range_request()),
            &Binding::BASE.aggregation_ids(&aggregation_request(), &range_session()),
            "stage",
        );
    }

    #[derive(Clone)]
    enum FakeClusterGet {
        Status(ProofRequestStatus),
        RpcError(tonic::Code, &'static str),
    }

    #[derive(Clone)]
    struct FakeClusterService {
        get_response: FakeClusterGet,
    }

    #[async_trait]
    impl ClusterService for FakeClusterService {
        async fn proof_request_create(
            &self,
            _request: Request<ProofRequestCreateRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("unused in download tests"))
        }

        async fn proof_request_cancel(
            &self,
            _request: Request<ProofRequestCancelRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("unused in download tests"))
        }

        async fn proof_request_update(
            &self,
            _request: Request<ProofRequestUpdateRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("unused in download tests"))
        }

        async fn proof_request_get(
            &self,
            request: Request<ProofRequestGetRequest>,
        ) -> Result<Response<ProofRequestGetResponse>, Status> {
            match self.get_response {
                FakeClusterGet::Status(status) => Ok(Response::new(ProofRequestGetResponse {
                    proof_request: Some(ClusterProtoProofRequest {
                        id: request.into_inner().proof_id,
                        proof_status: status as i32,
                        proof_artifact_id: Some("artifact-range-1".to_owned()),
                        ..Default::default()
                    }),
                })),
                FakeClusterGet::RpcError(code, msg) => Err(Status::new(code, msg)),
            }
        }

        async fn proof_request_list(
            &self,
            _request: Request<ProofRequestListRequest>,
        ) -> Result<Response<ProofRequestListResponse>, Status> {
            Err(Status::unimplemented("unused in download tests"))
        }

        async fn set_cluster_component_info(
            &self,
            _request: Request<SetClusterComponentInfoRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("unused in download tests"))
        }

        async fn get_cluster_component_info(
            &self,
            _request: Request<()>,
        ) -> Result<Response<ClusterComponentManifest>, Status> {
            Err(Status::unimplemented("unused in download tests"))
        }

        async fn healthcheck(&self, _request: Request<()>) -> Result<Response<()>, Status> {
            Ok(Response::new(()))
        }
    }

    /// Minimal RESP server that answers every key/hash lookup as missing so
    /// [`RedisArtifactClient::download_with_type`] fails immediately with a permanent
    /// "artifact not found" error instead of waiting for connection retries.
    async fn spawn_missing_redis_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind redis stub");
        let addr = listener.local_addr().expect("redis stub addr");
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        let Ok(n) = reader.read_line(&mut line).await else { break };
                        if n == 0 {
                            break;
                        }
                        if !line.starts_with('*') {
                            continue;
                        }
                        let count: usize = line[1..].trim().parse().unwrap_or(0);
                        let mut args = Vec::with_capacity(count);
                        for _ in 0..count {
                            let mut len_line = String::new();
                            if reader.read_line(&mut len_line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let mut val_line = String::new();
                            if reader.read_line(&mut val_line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            args.push(val_line.trim().to_ascii_uppercase());
                        }
                        let reply: &[u8] = match args.first().map(String::as_str) {
                            Some("HLEN") => b":0\r\n",
                            Some("PING") => b"+PONG\r\n",
                            _ => b"$-1\r\n",
                        };
                        if write_half.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (format!("redis://{addr}"), handle)
    }

    async fn spawn_fake_cluster_prover(
        get_response: FakeClusterGet,
    ) -> (ClusterZkProver, Vec<tokio::task::JoinHandle<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind cluster stub");
        let addr = listener.local_addr().expect("cluster stub addr");
        let grpc_handle = tokio::spawn(async move {
            let _ = Server::builder()
                .add_service(ClusterServiceServer::new(FakeClusterService { get_response }))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await;
        });

        let (redis_url, redis_handle) = spawn_missing_redis_server().await;

        let endpoint = format!("http://{addr}");
        let mut service_client =
            ClusterServiceClient::new(endpoint.clone(), None).await.expect("connect cluster stub");
        service_client.backoff.max_elapsed_time = Some(Duration::ZERO);

        let url: url::Url = "http://127.0.0.1:1".parse().unwrap();
        let fetcher = OPSuccinctDataFetcher {
            rpc_config: RPCConfig {
                l1_rpc: url.clone(),
                l1_beacon_rpc: None,
                l2_rpc: url.clone(),
                l2_node_rpc: url.clone(),
                l1_config_dir: None,
                l2_config_dir: None,
            },
            l1_provider: Arc::new(ProviderBuilder::default().connect_http(url.clone())),
            l2_provider: Arc::new(ProviderBuilder::default().connect_http(url.clone())),
            rollup_config: None,
            rollup_config_path: None,
            l1_config_path: None,
        };
        let provider =
            OpSuccinctWitnessProvider::new(Arc::new(fetcher), 50, url.to_string(), url.to_string());

        let (range_vk, _): (SP1VerifyingKey, usize) =
            bincode::serde::decode_from_slice(&[0u8; 512], bincode::config::legacy())
                .expect("zero bytes should decode dummy SP1VerifyingKey");

        let config = ClusterZkProverConfig {
            cluster: Arc::new(ClusterProofConfig {
                cluster_rpc: endpoint,
                artifact_store: ClusterArtifactStore::Redis(RedisArtifactClient::new(
                    vec![redis_url],
                    1,
                )),
                artifact_store_config: ArtifactStoreConfig::Redis { nodes: Vec::new() },
                service_client,
            }),
            range_vk: Arc::new(range_vk),
            aggregation_vk: [0; 32],
            rollup_config_hash: B256::ZERO,
            timeout: Duration::from_secs(60),
            range_cycle_limit: 1,
            range_gas_limit: 1,
            aggregation_cycle_limit: 1,
            aggregation_gas_limit: 1,
        };

        (ClusterZkProver::new(provider, config), vec![grpc_handle, redis_handle])
    }

    #[tokio::test]
    async fn download_emits_backend_download_failed_when_artifact_is_missing() {
        let (prover, tasks) =
            spawn_fake_cluster_prover(FakeClusterGet::Status(ProofRequestStatus::Completed)).await;
        let session_id = range_session().to_backend_session_id().unwrap();

        let error = prover
            .download(SessionType::Stark, &session_id)
            .await
            .expect_err("missing artifact should fail download");

        for task in tasks {
            task.abort();
        }

        assert!(matches!(
            error,
            ZkProverError::BackendDownloadFailed { ref backend_session_id, .. }
                if backend_session_id == &session_id
        ));
        assert!(
            error.to_string().contains("artifact not found"),
            "error display should keep underlying download cause: {error}"
        );
    }

    #[tokio::test]
    async fn submit_aggregation_proof_emits_backend_download_failed_when_range_artifact_is_missing()
    {
        let (prover, tasks) =
            spawn_fake_cluster_prover(FakeClusterGet::RpcError(tonic::Code::NotFound, "missing"))
                .await;
        let range_session_id = range_session().to_backend_session_id().unwrap();

        let error = prover
            .submit_aggregation_proof(
                &aggregation_request(),
                "session-1",
                &FIRST_JOB_ATTEMPT,
                &range_session_id,
            )
            .await
            .expect_err("missing range artifact should fail aggregation submission");

        for task in tasks {
            task.abort();
        }

        assert!(matches!(
            error,
            ZkProverError::BackendDownloadFailed { ref backend_session_id, .. }
                if backend_session_id == &range_session_id
        ));
        assert!(
            error.to_string().contains("artifact not found"),
            "error display should keep underlying download cause: {error}"
        );
    }

    #[tokio::test]
    async fn download_keeps_backend_error_when_request_is_not_completed() {
        let (prover, tasks) =
            spawn_fake_cluster_prover(FakeClusterGet::Status(ProofRequestStatus::Pending)).await;
        let session_id = range_session().to_backend_session_id().unwrap();

        let error = prover
            .download(SessionType::Stark, &session_id)
            .await
            .expect_err("non-completed cluster request should fail download");

        for task in tasks {
            task.abort();
        }

        assert!(
            matches!(error, ZkProverError::Backend(_)),
            "non-completed status should stay generic Backend error, got: {error:?}"
        );
    }

    #[tokio::test]
    async fn download_keeps_backend_error_on_cluster_rpc_failure() {
        let (prover, tasks) = spawn_fake_cluster_prover(FakeClusterGet::RpcError(
            tonic::Code::Unavailable,
            "cluster unavailable",
        ))
        .await;
        let session_id = range_session().to_backend_session_id().unwrap();

        let error = prover
            .download(SessionType::Stark, &session_id)
            .await
            .expect_err("cluster RPC failure should fail download");

        for task in tasks {
            task.abort();
        }

        assert!(
            matches!(error, ZkProverError::Backend(_)),
            "cluster RPC failure should stay generic Backend error, got: {error:?}"
        );
    }
}
