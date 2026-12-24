//! SP1 prover network [`ZkProver`] backend.
//!
//! This backend ports the old SP1 network range-proof path into the new
//! stateless worker shape. `submit` generates the range witness and submits it to
//! the network, `poll` checks the network proof request status, and `download`
//! fetches and serializes the completed proof for `submitProof`.

use std::{fmt, sync::Arc, time::Duration};

use alloy_primitives::B256;
use async_trait::async_trait;
use base_common_genesis::RollupConfig;
use base_proof_zk_host::{
    ProofJobAttempt, SubmittedBackendSession, ZkDownloadRequest, ZkProver, ZkProverError,
    ZkSessionState,
};
use base_prover_service_protocol::{ProofResult, SnarkPlonkProofRequest, ZkProofRequest};
use sp1_sdk::{
    HashableKey, NetworkProver, ProveRequest, Prover, ProverClient, ProvingKey,
    SP1ProofWithPublicValues, SP1ProvingKey,
    network::{
        NetworkMode,
        proto::{
            GetProofRequestStatusResponse,
            types::{FulfillmentStatus, FulfillmentStrategy, ProofRequest},
        },
        signer::NetworkSigner,
    },
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::succinct::{
    OpSuccinctWitnessProvider, SuccinctProofVerifier, SuccinctRpcConfig, SuccinctVerificationKeys,
    SuccinctZkProverBuildError, SuccinctZkProverBuilder,
};

macro_rules! backend_error {
    ($($arg:tt)*) => {
        ZkProverError::Backend(std::io::Error::other(format!($($arg)*)).into())
    };
}

/// SP1 Network backend settings.
#[derive(Clone)]
pub struct SuccinctNetworkBackendConfig {
    /// Shared RPC settings.
    pub rpc: SuccinctRpcConfig,
    /// SP1 network requester private key, or KMS key ARN when `use_kms_requester` is true.
    pub network_private_key: String,
    /// Use the requester key as an AWS KMS ARN instead of a local private key.
    pub use_kms_requester: bool,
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

impl fmt::Debug for SuccinctNetworkBackendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuccinctNetworkBackendConfig")
            .field("rpc", &self.rpc)
            .field("network_private_key", &"<redacted>")
            .field("use_kms_requester", &self.use_kms_requester)
            .field("timeout", &self.timeout)
            .field("range_cycle_limit", &self.range_cycle_limit)
            .field("range_gas_limit", &self.range_gas_limit)
            .field("aggregation_cycle_limit", &self.aggregation_cycle_limit)
            .field("aggregation_gas_limit", &self.aggregation_gas_limit)
            .finish()
    }
}

/// Configuration for [`NetworkZkProver`].
#[derive(Clone)]
pub struct NetworkZkProverConfig {
    /// Pre-built SP1 network prover.
    pub network_prover: Arc<NetworkProver>,
    /// Range program proving key.
    pub range_pk: Arc<SP1ProvingKey>,
    /// Aggregation program proving key.
    pub aggregation_pk: Arc<SP1ProvingKey>,
    /// Effective rollup config mirroring `BootInfo::load`, used to verify downloaded proofs.
    pub effective_rollup_config: RollupConfig,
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

impl fmt::Debug for NetworkZkProverConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let range_pk = self.range_pk.verifying_key().bytes32();
        let aggregation_pk = self.aggregation_pk.verifying_key().bytes32();

        f.debug_struct("NetworkZkProverConfig")
            .field("range_pk", &range_pk)
            .field("aggregation_pk", &aggregation_pk)
            .field("chain_id", &self.effective_rollup_config.l2_chain_id.id())
            .field("timeout", &self.timeout)
            .field("range_cycle_limit", &self.range_cycle_limit)
            .field("range_gas_limit", &self.range_gas_limit)
            .field("aggregation_cycle_limit", &self.aggregation_cycle_limit)
            .field("aggregation_gas_limit", &self.aggregation_gas_limit)
            .finish_non_exhaustive()
    }
}

/// [`ZkProver`] backed by the SP1 prover network.
#[derive(Clone)]
pub struct NetworkZkProver {
    provider: OpSuccinctWitnessProvider,
    config: NetworkZkProverConfig,
    verification_keys: SuccinctVerificationKeys,
}

impl std::fmt::Debug for NetworkZkProver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkZkProver").finish_non_exhaustive()
    }
}

impl NetworkZkProver {
    /// Create a network prover with a witness provider and network config.
    ///
    /// Derives [`SuccinctVerificationKeys`] directly from `config.range_pk`,
    /// `config.aggregation_pk`, and `config.effective_rollup_config` so proving and verifying keys
    /// cannot diverge.
    pub fn new(provider: OpSuccinctWitnessProvider, config: NetworkZkProverConfig) -> Self {
        let verification_keys = SuccinctVerificationKeys::new(
            config.range_pk.verifying_key().clone(),
            config.aggregation_pk.verifying_key().clone(),
            config.effective_rollup_config.clone(),
        );
        Self { provider, config, verification_keys }
    }

    /// Builds an SP1 Network backend.
    pub async fn build_until_cancelled(
        config: SuccinctNetworkBackendConfig,
        witness_provider: Option<OpSuccinctWitnessProvider>,
        cancel: &CancellationToken,
    ) -> Result<Option<Arc<dyn ZkProver>>, SuccinctZkProverBuildError> {
        let SuccinctNetworkBackendConfig {
            rpc,
            network_private_key,
            use_kms_requester,
            timeout,
            range_cycle_limit,
            range_gas_limit,
            aggregation_cycle_limit,
            aggregation_gas_limit,
        } = config;

        info!(backend = "network", "using Succinct SP1 Network backend");
        info!("computing range and aggregation proving keys");
        let Some((range_pk, _range_vk, aggregation_pk, _aggregation_vk)) =
            SuccinctZkProverBuilder::complete_unless_cancelled(
                cancel,
                async {
                    super::utils::cluster_setup_keys().await.map_err(|error| {
                        SuccinctZkProverBuildError::boxed_operation(
                            "failed to compute proving keys",
                            error.into_boxed_dyn_error(),
                        )
                    })
                },
                "proving_keys",
            )
            .await?
        else {
            return Ok(None);
        };
        info!("range and aggregation proving keys computed successfully");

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
        let effective_rollup_config = provider.effective_rollup_config().map_err(|error| {
            SuccinctZkProverBuildError::operation(
                "failed to resolve effective rollup config",
                error,
            )
        })?;

        // This worker always submits public SP1 Network auction requests; reserved and hosted
        // capacity are intentionally not exposed as deployment knobs.
        let fulfillment_strategy = FulfillmentStrategy::Auction;
        let network_mode = NetworkMode::Mainnet;
        let Some(network_signer) =
            Self::network_signer(network_private_key, use_kms_requester, cancel).await?
        else {
            return Ok(None);
        };

        info!(
            network_mode = ?network_mode,
            fulfillment_strategy = ?fulfillment_strategy,
            "creating SP1 Network prover"
        );
        let Some(network_prover) = SuccinctZkProverBuilder::complete_unless_cancelled(
            cancel,
            async move {
                Ok(ProverClient::builder()
                    .network_for(network_mode)
                    .signer(network_signer)
                    .build()
                    .await)
            },
            "sp1_network_prover",
        )
        .await?
        else {
            return Ok(None);
        };
        let network_prover = Arc::new(network_prover);

        let prover_config = NetworkZkProverConfig {
            network_prover,
            range_pk: range_pk.into(),
            aggregation_pk: aggregation_pk.into(),
            effective_rollup_config,
            timeout,
            range_cycle_limit,
            range_gas_limit,
            aggregation_cycle_limit,
            aggregation_gas_limit,
        };

        Ok(Some(Arc::new(Self::new(provider, prover_config))))
    }

    /// Builds an SP1 Network signer.
    pub async fn network_signer(
        key: String,
        use_kms_requester: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<NetworkSigner>, SuccinctZkProverBuildError> {
        if use_kms_requester {
            SuccinctZkProverBuilder::complete_unless_cancelled(
                cancel,
                async {
                    NetworkSigner::aws_kms(&key).await.map_err(|error| {
                        SuccinctZkProverBuildError::operation(
                            "failed to create KMS network signer",
                            error,
                        )
                    })
                },
                "kms_network_signer",
            )
            .await
        } else {
            NetworkSigner::local(&key).map(Some).map_err(|error| {
                SuccinctZkProverBuildError::operation(
                    "failed to create local network signer",
                    error,
                )
            })
        }
    }

    /// Parse a network proof ID from its hex string representation.
    pub fn parse_proof_id(proof_id: &str) -> Result<B256, ZkProverError> {
        proof_id.parse::<B256>().map_err(|e| backend_error!("invalid network proof ID: {e}"))
    }

    /// Map SP1 Network fulfillment and execution status codes to the service session state.
    pub fn session_state_from_status(
        fulfillment_status: i32,
        execution_status: i32,
    ) -> ZkSessionState {
        match FulfillmentStatus::try_from(fulfillment_status) {
            Ok(FulfillmentStatus::Fulfilled) => ZkSessionState::Completed,
            Ok(FulfillmentStatus::Unfulfillable) => ZkSessionState::Failed(format!(
                "proof unfulfillable, execution_status={execution_status}"
            )),
            Ok(FulfillmentStatus::Reverted) => {
                ZkSessionState::Failed("proof request reverted".to_string())
            }
            Ok(FulfillmentStatus::Expired) => {
                ZkSessionState::Failed("proof request expired".to_string())
            }
            Ok(
                FulfillmentStatus::UnspecifiedFulfillmentStatus
                | FulfillmentStatus::Requested
                | FulfillmentStatus::Assigned,
            ) => ZkSessionState::Running,
            Err(_) => ZkSessionState::Failed(format!(
                "unknown network proof fulfillment status: {fulfillment_status}"
            )),
        }
    }

    /// Map an SP1 Network proof status response to the service session state.
    pub fn session_state(status: &GetProofRequestStatusResponse) -> ZkSessionState {
        Self::session_state_from_status(status.fulfillment_status(), status.execution_status())
    }

    /// Map an SP1 Network proof request details record to the service session state.
    pub fn session_state_from_request(request: &ProofRequest) -> ZkSessionState {
        Self::session_state_from_status(request.fulfillment_status, request.execution_status)
    }

    /// Returns true if any error in `error`'s chain is a gRPC `NotFound` status.
    pub fn is_tonic_not_found(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<tonic::Status>()
                .is_some_and(|status| status.code() == tonic::Code::NotFound)
        })
    }

    /// Classifies an `sp1-sdk` `get_proof_status` failure during proof download.
    ///
    /// `NetworkClient::get_proof_request_status` downloads and bincode-deserializes the proof
    /// artifact whenever a request is `Fulfilled`. Corrupt artifacts must classify as
    /// [`ZkProverError::Verification`], missing requests as
    /// [`ZkProverError::BackendSessionNotFound`], and missing/purged artifacts as
    /// [`ZkProverError::BackendDownloadFailed`] so the worker marks the session for resubmission
    /// instead of polling a broken proof ID until lease expiry. Transient transport and 5xx
    /// failures stay [`ZkProverError::Backend`].
    pub fn classify_network_download_error(
        backend_session_id: &str,
        error: &anyhow::Error,
    ) -> ZkProverError {
        if Self::is_tonic_not_found(error) {
            return ZkProverError::BackendSessionNotFound {
                backend_session_id: backend_session_id.to_owned(),
            };
        }

        for cause in error.chain() {
            let msg = cause.to_string();
            if msg.contains("Failed to deserialize proof") {
                return ZkProverError::Verification {
                    backend_session_id: backend_session_id.to_owned(),
                    source: format!("failed to deserialize network proof artifact: {error:#}")
                        .into(),
                };
            }
            if msg.contains("No proof URI provided")
                || msg.contains("Failed to download artifact: HTTP 404")
                || msg.contains("Failed to download artifact: HTTP 410")
            {
                return ZkProverError::BackendDownloadFailed {
                    backend_session_id: backend_session_id.to_owned(),
                    source: format!("network proof artifact unavailable: {error:#}").into(),
                };
            }
        }

        backend_error!("failed to get network proof status: {error:#}")
    }

    /// Fetch the network session state and any proof returned by the SP1 Network.
    pub async fn get_network_proof_status(
        &self,
        backend_session_id: &str,
    ) -> Result<(ZkSessionState, Option<SP1ProofWithPublicValues>), ZkProverError> {
        let proof_id = Self::parse_proof_id(backend_session_id)?;
        let (status, proof) = self
            .config
            .network_prover
            .get_proof_status(proof_id)
            .await
            .map_err(|e| Self::classify_network_download_error(backend_session_id, &e))?;

        Ok((Self::session_state(&status), proof))
    }

    /// Submit a compressed range proof to the SP1 prover network.
    pub async fn submit_range_proof(
        &self,
        request: &ZkProofRequest,
        request_session_id: &str,
    ) -> Result<String, ZkProverError> {
        let stdin = self
            .provider
            .generate_range_witness(request)
            .await
            .map_err(|e| backend_error!("witness generation failed: {e}"))?;

        info!(
            request_session_id = %request_session_id,
            range_cycle_limit = self.config.range_cycle_limit,
            range_gas_limit = self.config.range_gas_limit,
            "witness generated, submitting range proof to SP1 Network"
        );

        let proof_id = self
            .config
            .network_prover
            .prove(self.config.range_pk.as_ref(), stdin)
            .compressed()
            .skip_simulation(true)
            .strategy(FulfillmentStrategy::Auction)
            .timeout(self.config.timeout)
            .cycle_limit(self.config.range_cycle_limit)
            .gas_limit(self.config.range_gas_limit)
            .request()
            .await
            .map_err(|e| {
                error!(error = %e, "failed to submit proof to SP1 Network");
                backend_error!("failed to submit to SP1 Network: {e}")
            })?;

        info!(
            request_session_id = %request_session_id,
            proof_id = %proof_id,
            "proof request submitted to SP1 Network"
        );

        Ok(proof_id.to_string())
    }

    /// Submit the PLONK aggregation proof after the compressed range proof completes.
    ///
    /// Unlike the cluster backend, the SP1 Network assigns the proof id, so this submission
    /// cannot be made idempotent: a crash after the network accepts the request but before the
    /// host records the SNARK session will orphan the request and re-submit a fresh one on
    /// resume. The orphaned proof only wastes proving resources; it does not affect correctness.
    pub async fn submit_aggregation_proof(
        &self,
        request: &SnarkPlonkProofRequest,
        request_session_id: &str,
        range_backend_session_id: &str,
    ) -> Result<SubmittedBackendSession, ZkProverError> {
        info!(
            request_session_id = %request_session_id,
            range_backend_session_id = %range_backend_session_id,
            "submitting non-idempotent network aggregation; a crash before the snark session is \
             recorded will orphan this request and re-submit on resume"
        );

        let range_proof = self.download_completed_proof(range_backend_session_id).await?;

        let (range_proof, boot_info) = SuccinctProofVerifier::verify_compressed_async(
            range_proof,
            &self.verification_keys,
            request.proof.clone(),
            range_backend_session_id,
        )
        .await?;
        let expected_journal_digest = SuccinctProofVerifier::expected_aggregation_digest(
            &boot_info,
            &self.verification_keys.range_vk,
            request.prover_address,
        );

        let stdin = self
            .provider
            .generate_aggregation_witness(
                range_proof.proof,
                boot_info,
                self.verification_keys.range_vk.as_ref(),
                request.prover_address,
            )
            .await
            .map_err(|e| backend_error!("aggregation witness generation failed: {e}"))?;

        info!(
            request_session_id = %request_session_id,
            aggregation_cycle_limit = self.config.aggregation_cycle_limit,
            aggregation_gas_limit = self.config.aggregation_gas_limit,
            "aggregation witness generated, submitting PLONK proof to SP1 Network"
        );

        let proof_id = self
            .config
            .network_prover
            .prove(self.config.aggregation_pk.as_ref(), stdin)
            .plonk()
            .skip_simulation(true)
            .strategy(FulfillmentStrategy::Auction)
            .timeout(self.config.timeout)
            .cycle_limit(self.config.aggregation_cycle_limit)
            .gas_limit(self.config.aggregation_gas_limit)
            .request()
            .await
            .map_err(|e| {
                error!(error = %e, "failed to submit aggregation proof to SP1 Network");
                backend_error!("failed to submit aggregation to SP1 Network: {e}")
            })?;

        info!(
            request_session_id = %request_session_id,
            proof_id = %proof_id,
            "aggregation proof request submitted to SP1 Network"
        );

        Ok(SubmittedBackendSession {
            backend_session_id: proof_id.to_string(),
            expected_journal_digest: Some(expected_journal_digest),
        })
    }

    /// Maps a network proof status lookup into the downloaded proof payload or a classified error.
    pub fn classify_download_status(
        backend_session_id: &str,
        state: ZkSessionState,
        proof: Option<SP1ProofWithPublicValues>,
    ) -> Result<SP1ProofWithPublicValues, ZkProverError> {
        match state {
            ZkSessionState::Completed => {
                proof.ok_or_else(|| ZkProverError::BackendDownloadFailed {
                    backend_session_id: backend_session_id.to_owned(),
                    source: format!(
                        "network proof {backend_session_id} is fulfilled but no proof was returned"
                    )
                    .into(),
                })
            }
            ZkSessionState::Running => {
                Err(backend_error!("network proof {backend_session_id} is not fulfilled yet"))
            }
            ZkSessionState::Failed(reason) => Err(ZkProverError::BackendSessionFailed {
                backend_session_id: backend_session_id.to_owned(),
                reason,
            }),
            ZkSessionState::NotFound => Err(ZkProverError::BackendSessionNotFound {
                backend_session_id: backend_session_id.to_owned(),
            }),
        }
    }

    /// Downloads the proof payload for a completed SP1 Network proof session.
    pub async fn download_completed_proof(
        &self,
        backend_session_id: &str,
    ) -> Result<SP1ProofWithPublicValues, ZkProverError> {
        let (state, proof) = self.get_network_proof_status(backend_session_id).await?;
        Self::classify_download_status(backend_session_id, state, proof)
    }
}

#[async_trait]
impl ZkProver for NetworkZkProver {
    async fn submit(
        &self,
        request: &ZkProofRequest,
        request_session_id: &str,
        _job_attempt: &ProofJobAttempt,
        _resubmit_after: Option<String>,
    ) -> Result<String, ZkProverError> {
        self.submit_range_proof(request, request_session_id).await
    }

    async fn submit_next(
        &self,
        request: &SnarkPlonkProofRequest,
        request_session_id: &str,
        _job_attempt: &ProofJobAttempt,
        completed_backend_session_id: &str,
        _resubmit_after: Option<String>,
    ) -> Result<SubmittedBackendSession, ZkProverError> {
        self.submit_aggregation_proof(request, request_session_id, completed_backend_session_id)
            .await
    }

    async fn poll(&self, backend_session_id: &str) -> Result<ZkSessionState, ZkProverError> {
        let proof_id = Self::parse_proof_id(backend_session_id)?;
        match self.config.network_prover.get_proof_request(proof_id).await {
            Ok(Some(request)) => Ok(Self::session_state_from_request(&request)),
            Ok(None) => Ok(ZkSessionState::NotFound),
            Err(error) if Self::is_tonic_not_found(&error) => Ok(ZkSessionState::NotFound),
            Err(error) => Err(backend_error!("failed to poll network proof request: {error:#}")),
        }
    }

    async fn cancel(&self, backend_session_id: &str) -> Result<(), ZkProverError> {
        let proof_id = Self::parse_proof_id(backend_session_id)?;
        self.config
            .network_prover
            .cancel_request(proof_id)
            .await
            .map_err(|e| backend_error!("failed to cancel network proof request: {e}"))
    }

    async fn download(&self, request: &ZkDownloadRequest) -> Result<ProofResult, ZkProverError> {
        let backend_session_id = request.backend_session_id();
        let proof = self.download_completed_proof(backend_session_id).await?;
        SuccinctProofVerifier::verify_and_encode_download(
            request,
            proof,
            &self.verification_keys,
            |range_id| async move { self.download_completed_proof(&range_id).await },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use sp1_sdk::{SP1Proof, SP1PublicValues, network::proto::auction_types};

    use super::*;

    #[rstest]
    #[case::unspecified(FulfillmentStatus::UnspecifiedFulfillmentStatus, ZkSessionState::Running)]
    #[case::requested(FulfillmentStatus::Requested, ZkSessionState::Running)]
    #[case::assigned(FulfillmentStatus::Assigned, ZkSessionState::Running)]
    #[case::fulfilled(FulfillmentStatus::Fulfilled, ZkSessionState::Completed)]
    #[case::unfulfillable(FulfillmentStatus::Unfulfillable, ZkSessionState::Failed(String::new()))]
    #[case::reverted(FulfillmentStatus::Reverted, ZkSessionState::Failed(String::new()))]
    #[case::expired(FulfillmentStatus::Expired, ZkSessionState::Failed(String::new()))]
    fn session_state_maps_fulfillment_status(
        #[case] fulfillment_status: FulfillmentStatus,
        #[case] expected: ZkSessionState,
    ) {
        let status =
            GetProofRequestStatusResponse::Auction(auction_types::GetProofRequestStatusResponse {
                fulfillment_status: fulfillment_status.into(),
                ..Default::default()
            });

        let state = NetworkZkProver::session_state(&status);

        assert_eq!(std::mem::discriminant(&state), std::mem::discriminant(&expected), "{state:?}");
    }

    #[test]
    fn parse_proof_id_accepts_b256_hex_and_rejects_malformed() {
        let expected = B256::repeat_byte(0xab);
        assert_eq!(NetworkZkProver::parse_proof_id(&expected.to_string()).unwrap(), expected);
        assert!(matches!(
            NetworkZkProver::parse_proof_id("not-a-b256"),
            Err(ZkProverError::Backend(_))
        ));
    }

    #[test]
    fn classify_download_status_maps_all_session_states() {
        let sample_proof = SP1ProofWithPublicValues {
            proof: SP1Proof::Plonk(Default::default()),
            public_values: SP1PublicValues::new(),
            sp1_version: "test".to_owned(),
            tee_proof: None,
        };

        assert!(
            NetworkZkProver::classify_download_status(
                "net-1",
                ZkSessionState::Completed,
                Some(sample_proof),
            )
            .is_ok()
        );
        assert!(matches!(
            NetworkZkProver::classify_download_status("net-1", ZkSessionState::Completed, None),
            Err(ZkProverError::BackendDownloadFailed { ref backend_session_id, .. })
                if backend_session_id == "net-1"
        ));
        assert!(matches!(
            NetworkZkProver::classify_download_status("net-1", ZkSessionState::Running, None),
            Err(ZkProverError::Backend(_))
        ));
        assert!(matches!(
            NetworkZkProver::classify_download_status(
                "net-1",
                ZkSessionState::Failed("expired".to_owned()),
                None,
            ),
            Err(ZkProverError::BackendSessionFailed { ref backend_session_id, ref reason })
                if backend_session_id == "net-1" && reason == "expired"
        ));
        assert!(matches!(
            NetworkZkProver::classify_download_status("net-1", ZkSessionState::NotFound, None),
            Err(ZkProverError::BackendSessionNotFound { ref backend_session_id })
                if backend_session_id == "net-1"
        ));
    }

    #[test]
    fn session_state_from_request_maps_fulfillment_status() {
        let request = ProofRequest {
            fulfillment_status: FulfillmentStatus::Fulfilled.into(),
            execution_status: 0,
            ..Default::default()
        };
        assert!(matches!(
            NetworkZkProver::session_state_from_request(&request),
            ZkSessionState::Completed
        ));

        let unfulfillable = ProofRequest {
            fulfillment_status: FulfillmentStatus::Unfulfillable.into(),
            execution_status: 3,
            ..Default::default()
        };
        assert!(matches!(
            NetworkZkProver::session_state_from_request(&unfulfillable),
            ZkSessionState::Failed(ref msg) if msg.contains("execution_status=3")
        ));
    }

    #[test]
    fn classify_network_download_error_separates_corrupt_missing_and_transient() {
        let corrupt = anyhow::anyhow!("unexpected EOF").context("Failed to deserialize proof");
        assert!(matches!(
            NetworkZkProver::classify_network_download_error("net-1", &corrupt),
            ZkProverError::Verification { ref backend_session_id, .. }
                if backend_session_id == "net-1"
        ));

        let not_found = anyhow::Error::new(tonic::Status::not_found("proof not found"));
        assert!(matches!(
            NetworkZkProver::classify_network_download_error("net-1", &not_found),
            ZkProverError::BackendSessionNotFound { ref backend_session_id }
                if backend_session_id == "net-1"
        ));

        for missing in [
            anyhow::anyhow!("No proof URI provided"),
            anyhow::anyhow!("Failed to download artifact: HTTP 404 Not Found"),
            anyhow::anyhow!("Failed to download artifact: HTTP 410 Gone"),
        ] {
            assert!(matches!(
                NetworkZkProver::classify_network_download_error("net-1", &missing),
                ZkProverError::BackendDownloadFailed { ref backend_session_id, .. }
                    if backend_session_id == "net-1"
            ));
        }

        for transient in [
            anyhow::anyhow!("Failed to download artifact: HTTP 503 Service Unavailable"),
            anyhow::Error::new(tonic::Status::unavailable("network overloaded")),
        ] {
            assert!(matches!(
                NetworkZkProver::classify_network_download_error("net-1", &transient),
                ZkProverError::Backend(_)
            ));
        }
    }
}
