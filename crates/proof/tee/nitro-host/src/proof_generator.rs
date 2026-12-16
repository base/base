//! Proof generation orchestration for claimed Nitro worker jobs.

use std::{future::Future, sync::Arc, time::Duration};

use async_trait::async_trait;
use base_proof_primitives::{ProofRequest as NitroProofRequest, ProofResult};
use base_proof_worker::{
    ClaimLease, ClaimedProofJobHandler, ClaimedProofJobMetadata, ClaimedProofJobMetadataError,
    DEFAULT_SUBMISSION_SHUTDOWN_GRACE, ProofSubmitter, ProofTaskController, WorkerHeartbeat,
};
pub use base_proof_worker::{
    DEFAULT_WORKER_HEARTBEAT_INTERVAL as DEFAULT_PROOF_GENERATOR_HEARTBEAT_INTERVAL,
    DEFAULT_WORKER_HEARTBEAT_LOCK_DURATION_SECONDS as DEFAULT_PROOF_GENERATOR_HEARTBEAT_LOCK_DURATION_SECONDS,
    DEFAULT_WORKER_MAX_CONSECUTIVE_HEARTBEAT_FAILURES as DEFAULT_PROOF_GENERATOR_MAX_CONSECUTIVE_HEARTBEAT_FAILURES,
    MIN_WORKER_HEARTBEAT_INTERVAL as MIN_PROOF_GENERATOR_HEARTBEAT_INTERVAL,
    WorkerHeartbeatConfig as ProofGeneratorHeartbeatConfig,
};
use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
use base_prover_service_protocol::{AbandonProofRequest, ProofJob, ProofRequestKind, TeeKind};
use chrono::{DateTime, Utc};
use thiserror::Error;
use tokio::{task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    NitroEnclavePool, NitroEnclavePoolError, ProofSubmitterRequest, ProofSubmitterRequestError,
};

/// How long a Nitro proof submission keeps renewing its claim while delivery retries.
///
/// A TEE proof is cheap to generate again, so a stuck delivery should free the job for another
/// worker quickly.
pub const NITRO_MAX_DELIVERY_LEASE_RENEWAL: Duration = Duration::from_secs(5 * 60);

/// Claimed prover-service job data needed to generate and submit a Nitro proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofGeneratorRequest {
    /// Common worker claim metadata.
    pub claim: ClaimedProofJobMetadata,
    /// Server-issued claim lease expiry from the claim / latest heartbeat.
    pub lock_expires_at: Option<DateTime<Utc>>,
    /// Primitive Nitro proof request.
    pub proof: NitroProofRequest,
}

impl TryFrom<ProofJob> for ProofGeneratorRequest {
    type Error = ProofGeneratorError;

    fn try_from(job: ProofJob) -> Result<Self, Self::Error> {
        let claim = ClaimedProofJobMetadata::from_job(&job)?;
        let session_id = claim.session_id.clone();
        let lock_expires_at = job.lock_expires_at;

        let ProofRequestKind::Tee(tee) = job.request.request else {
            return Err(ProofGeneratorError::UnsupportedProofRequest { session_id });
        };
        let TeeKind::AwsNitro = tee.tee_kind;

        Ok(Self { claim, lock_expires_at, proof: tee.proof })
    }
}

/// Orchestrates Nitro witness generation, enclave proving, and async proof submission.
#[derive(Debug)]
pub struct ProofGenerator<Client> {
    pool: Arc<NitroEnclavePool>,
    submitter: ProofSubmitter<Client>,
    tasks: ProofTaskController,
    heartbeat: ProofGeneratorHeartbeatConfig,
    shutdown: CancellationToken,
}

impl<Client> ProofGenerator<Client> {
    /// Create a proof generator with its own submission cancellation token.
    pub fn new(
        pool: Arc<NitroEnclavePool>,
        submitter: ProofSubmitter<Client>,
        heartbeat: ProofGeneratorHeartbeatConfig,
    ) -> Self {
        Self {
            pool,
            submitter,
            tasks: ProofTaskController::new()
                .with_max_delivery_lease_renewal(NITRO_MAX_DELIVERY_LEASE_RENEWAL),
            heartbeat,
            shutdown: CancellationToken::new(),
        }
    }

    /// Limits how many proof submission tasks may run at once.
    #[must_use]
    pub fn with_max_pending_submissions(mut self, max_pending: usize) -> Self {
        let tasks = self.tasks;
        self.tasks = tasks.with_max_pending_submissions(max_pending);
        self
    }
}

impl<Client> ProofGenerator<Client>
where
    Client: Clone + ProverWorkerProvider + 'static,
{
    /// Generate a proof for a claimed worker job and spawn proof submission.
    #[tracing::instrument(
        name = "nitro.generate_and_submit",
        skip_all,
        fields(session_id, worker_id, l2_block)
    )]
    pub async fn generate_and_submit(&self, job: ProofJob) -> Result<(), ProofGeneratorError> {
        let request = ProofGeneratorRequest::try_from(job)?;
        let l2_block = request.proof.claimed_l2_block_number;
        tracing::Span::current()
            .record("session_id", tracing::field::display(&request.claim.session_id))
            .record("worker_id", tracing::field::display(&request.claim.worker_id))
            .record("l2_block", l2_block);

        info!(
            session_id = %request.claim.session_id,
            lock_id = %request.claim.lock_id,
            worker_id = %request.claim.worker_id,
            l2_block,
            "starting nitro proof generation"
        );

        let prove = self.pool.prove(request.proof.clone()).instrument(info_span!(
            "nitro.prove",
            session_id = %request.claim.session_id,
            l2_block,
        ));
        self.prove_and_submit(request, prove).await
    }

    async fn prove_and_submit(
        &self,
        request: ProofGeneratorRequest,
        prove: impl Future<Output = Result<ProofResult, NitroEnclavePoolError>>,
    ) -> Result<(), ProofGeneratorError> {
        let l2_block = request.proof.claimed_l2_block_number;
        let lease = ClaimLease::new(request.lock_expires_at);
        let generated = self
            .with_heartbeat_while_generating(&request, &lease, async {
                let proof = tokio::select! {
                    biased;
                    () = self.shutdown.cancelled() => return Ok(None),
                    result = prove => result?,
                };
                // At shutdown, stop renewing and move the wait into the final delivery budget.
                let permit = tokio::select! {
                    () = self.shutdown.cancelled() => None,
                    permit = self.tasks.acquire_submission_permit() => Some(permit),
                };
                Ok(Some((proof, permit)))
            })
            .await
            .and_then(|result| {
                result.ok_or_else(|| ProofGeneratorError::Shutdown {
                    session_id: request.claim.session_id.clone(),
                })
            });
        let generated = generated.inspect_err(|error| match error {
            ProofGeneratorError::Generate { source, .. } => {
                warn!(
                    session_id = %request.claim.session_id,
                    lock_id = %request.claim.lock_id,
                    worker_id = %request.claim.worker_id,
                    l2_block,
                    error = %source,
                    "nitro proof generation failed"
                );
            }
            ProofGeneratorError::Heartbeat { source, .. } => {
                warn!(
                    session_id = %request.claim.session_id,
                    lock_id = %request.claim.lock_id,
                    worker_id = %request.claim.worker_id,
                    l2_block,
                    error = %source,
                    "aborting nitro proof generation due to heartbeat failure"
                );
            }
            _ => {}
        });
        let (proof, permit) = match generated {
            Ok(generated) => generated,
            Err(error) => {
                if matches!(
                    error,
                    ProofGeneratorError::Generate { source: NitroEnclavePoolError::Prover(_), .. }
                        | ProofGeneratorError::Shutdown { .. }
                ) {
                    self.abandon(&request, &error).await;
                }
                return Err(error);
            }
        };

        let submit_request = ProofSubmitterRequest::from_tee_proof(
            request.claim.session_id.clone(),
            request.claim.lock_id.clone(),
            request.claim.worker_id.clone(),
            proof,
        )
        .map_err(|source| ProofGeneratorError::BuildSubmission {
            session_id: request.claim.session_id.clone(),
            source,
        })?;

        let Some(permit) = permit.filter(|_| !self.shutdown.is_cancelled()) else {
            // Background submissions are cancelled. Share the drain window with them and
            // leave time to release the claim if capacity or delivery stalls.
            const ABANDON_BUDGET: Duration = Duration::from_secs(5);
            let delivery = async {
                let _permit = self.tasks.acquire_submission_permit().await;
                self.submitter.client().submit_proof(submit_request).await
            };
            let error =
                match timeout(DEFAULT_SUBMISSION_SHUTDOWN_GRACE - ABANDON_BUDGET, delivery).await {
                    Ok(Ok(_)) => return Ok(()),
                    Ok(Err(error)) => ProofGeneratorError::Delivery(error),
                    Err(error) => ProofGeneratorError::DeliveryTimeout(error),
                };
            if timeout(ABANDON_BUDGET, self.abandon(&request, &error)).await.is_err() {
                warn!(session_id = %request.claim.session_id, "timed out returning nitro proof claim");
            }
            return Err(error);
        };

        self.tasks
            .spawn_submission_with_permit(
                &self.submitter,
                submit_request,
                self.heartbeat,
                lease,
                permit,
            )
            .await;

        info!(
            session_id = %request.claim.session_id,
            lock_id = %request.claim.lock_id,
            worker_id = %request.claim.worker_id,
            "nitro proof generated; proof submitter task spawned"
        );

        Ok(())
    }

    async fn abandon(&self, request: &ProofGeneratorRequest, error: &ProofGeneratorError) {
        if let Err(abandon_error) = self
            .submitter
            .client()
            .abandon_proof(AbandonProofRequest {
                session_id: request.claim.session_id.clone(),
                lock_id: request.claim.lock_id.clone(),
                worker_id: request.claim.worker_id.clone(),
                error_message: error.to_string(),
            })
            .await
        {
            warn!(
                session_id = %request.claim.session_id,
                lock_id = %request.claim.lock_id,
                worker_id = %request.claim.worker_id,
                error = %abandon_error,
                "failed to abandon nitro proof job"
            );
        }
    }

    async fn with_heartbeat_while_generating<Output, Generate>(
        &self,
        request: &ProofGeneratorRequest,
        lease: &ClaimLease,
        generate: Generate,
    ) -> Result<Output, ProofGeneratorError>
    where
        Generate: Future<Output = Result<Output, NitroEnclavePoolError>>,
    {
        let heartbeat_cancel = CancellationToken::new();
        let _heartbeat_cancel_guard = heartbeat_cancel.clone().drop_guard();
        // Heartbeats run on a dedicated blocking thread so a blocking `pool.prove`
        // future cannot starve lease renewals on the shared async runtime.
        let mut heartbeat_failure = self.spawn_heartbeat_until_failure(
            request.clone(),
            lease.clone(),
            heartbeat_cancel.clone(),
        );
        tokio::pin!(generate);

        tokio::select! {
            biased;
            result = &mut heartbeat_failure => {
                let source = result
                    .unwrap_or_else(|error| {
                        warn!(error = %error, "proof heartbeat task stopped unexpectedly");
                        Some(Self::stopped_heartbeat_error())
                    })
                    .unwrap_or_else(Self::stopped_heartbeat_error);
                match generate.await {
                    Ok(_) => {
                        info!(
                            session_id = %request.claim.session_id,
                            lock_id = %request.claim.lock_id,
                            worker_id = %request.claim.worker_id,
                            l2_block = request.proof.claimed_l2_block_number,
                            "discarding nitro proof generated after heartbeat failure"
                        );
                    }
                    Err(error) => {
                        warn!(
                            session_id = %request.claim.session_id,
                            lock_id = %request.claim.lock_id,
                            worker_id = %request.claim.worker_id,
                            error = %error,
                            "nitro proof generation finished with error after heartbeat failure"
                        );
                    }
                }

                Err(ProofGeneratorError::Heartbeat {
                    session_id: request.claim.session_id.clone(),
                    source,
                })
            },
            result = &mut generate => {
                heartbeat_cancel.cancel();
                if let Some(source) = heartbeat_failure
                    .await
                    .unwrap_or_else(|error| {
                        warn!(error = %error, "proof heartbeat task stopped unexpectedly");
                        Some(Self::stopped_heartbeat_error())
                    })
                {
                    return Err(ProofGeneratorError::Heartbeat {
                        session_id: request.claim.session_id.clone(),
                        source,
                    });
                }

                result.map_err(|source| ProofGeneratorError::Generate {
                    session_id: request.claim.session_id.clone(),
                    source,
                })
            }
        }
    }

    fn spawn_heartbeat_until_failure(
        &self,
        request: ProofGeneratorRequest,
        lease: ClaimLease,
        cancel: CancellationToken,
    ) -> JoinHandle<Option<ProverServiceClientError>> {
        let submitter = self.submitter.clone();
        let heartbeat_config = self.heartbeat;

        let span = tracing::Span::current();
        tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build proof heartbeat runtime");

            runtime.block_on(async {
                tokio::select! {
                    biased;
                    source = WorkerHeartbeat::until_failure(
                        &submitter,
                        &request.claim,
                        heartbeat_config,
                        &lease,
                    )
                    .instrument(span) => Some(source),
                    () = cancel.cancelled() => None,
                }
            })
        })
    }

    fn stopped_heartbeat_error() -> ProverServiceClientError {
        ProverServiceClientError::MissingResult(
            "proof generator heartbeat thread stopped unexpectedly".to_owned(),
        )
    }
}

#[async_trait]
impl<Client> ClaimedProofJobHandler for ProofGenerator<Client>
where
    Client: Clone + ProverWorkerProvider + 'static,
{
    type Error = ProofGeneratorError;

    async fn ready_to_claim(&self, _worker_id: &str) -> bool {
        let Some(checker) = self.pool.registration_checker() else {
            return true;
        };

        match checker.select_all_valid_enclaves().await {
            Ok(valid) => {
                debug!(
                    valid_signer_count = valid.len(),
                    "registration gate passed for nitro job claim"
                );
                true
            }
            Err(error) => {
                warn!(
                    error = %error,
                    "registration gate not ready; skipping nitro job claim"
                );
                false
            }
        }
    }

    async fn handle_claimed_job(&self, job: ProofJob) -> Result<(), Self::Error> {
        Self::generate_and_submit(self, job).await
    }

    fn shutdown(&self) {
        self.shutdown.cancel();
        self.tasks.cancel_submissions();
    }

    async fn join_shutdown(&self) {
        self.tasks.drain_submissions().await;
    }
}

/// Errors raised while generating and dispatching Nitro proof submissions.
#[derive(Debug, Error)]
pub enum ProofGeneratorError {
    /// A completed proof could not be delivered during shutdown.
    #[error("nitro proof delivery failed during shutdown: {0}")]
    Delivery(#[source] ProverServiceClientError),
    /// The final submission exceeded the shutdown grace period.
    #[error("nitro proof delivery timed out during shutdown: {0}")]
    DeliveryTimeout(#[source] tokio::time::error::Elapsed),
    /// Claim metadata was missing from the proof job.
    #[error(transparent)]
    Metadata(#[from] ClaimedProofJobMetadataError),
    /// Claimed proof job is not a TEE proof request.
    #[error("proof job {session_id} is not an AWS Nitro TEE proof request")]
    UnsupportedProofRequest {
        /// Proof session identifier.
        session_id: String,
    },
    /// Witness generation or enclave proving failed.
    #[error("proof generation failed for job {session_id}: {source}")]
    Generate {
        /// Proof session identifier.
        session_id: String,
        /// Underlying proof generation error.
        #[source]
        source: NitroEnclavePoolError,
    },
    /// Worker API heartbeat failed while the proof was being generated.
    #[error("heartbeat failed while generating proof for job {session_id}: {source}")]
    Heartbeat {
        /// Proof session identifier.
        session_id: String,
        /// Underlying worker API error.
        #[source]
        source: ProverServiceClientError,
    },
    /// The worker shut down before the proof was generated.
    #[error("worker shut down while generating proof for job {session_id}")]
    Shutdown {
        /// Proof session identifier.
        session_id: String,
    },
    /// The generated proof could not be converted into a worker submission request.
    #[error("failed to build proof submission for job {session_id}: {source}")]
    BuildSubmission {
        /// Proof session identifier.
        session_id: String,
        /// Underlying proof submission request error.
        #[source]
        source: ProofSubmitterRequestError,
    },
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU64, sync::Mutex, time::Duration};

    use alloy_genesis::ChainConfig;
    use alloy_primitives::{Address, B256};
    use async_trait::async_trait;
    use base_common_genesis::RollupConfig;
    use base_proof_host::ProverConfig;
    use base_proof_primitives::Proposal;
    use base_proof_tee_nitro_enclave::{EnclaveClient, Server as EnclaveServer};
    use base_proof_worker::ProofSubmitter;
    use base_prover_service_client::ProverServiceClientError;
    use base_prover_service_protocol::{
        AbandonProofResponse, GetNextProofRequest, GetNextProofResponse, GetProofSessionRequest,
        GetProofSessionResponse, HeartbeatRequest, HeartbeatResponse, ProofJobStatus, ProofRequest,
        RecordProofSessionRequest, RecordProofSessionResponse, TeeKind, TeeProofRequest,
        WorkerSubmitProofRequest, WorkerSubmitProofResponse,
    };
    use chrono::Utc;
    use tokio::{sync::Notify, time::sleep};

    use super::*;
    use crate::{RegistrationChecker, test_utils::MockRegistry};

    const TEST_SESSION_ID: &str = "session-1";
    const TEST_LOCK_ID: &str = "lock-1";
    const TEST_WORKER_ID: &str = "worker-1";
    const TEST_HEARTBEAT_LOCK_DURATION_SECONDS: u32 = 123;

    #[derive(Clone, Debug, Default)]
    struct MockWorkerClient {
        state: Arc<Mutex<MockWorkerState>>,
    }

    #[derive(Debug, Default)]
    struct MockWorkerState {
        submission_failure: Option<ProverServiceClientError>,
        hang_submissions: Option<Arc<Notify>>,
        heartbeats: Vec<HeartbeatRequest>,
        heartbeat_failure: Option<MockHeartbeatFailure>,
        heartbeat_lock_expires_at: Option<DateTime<Utc>>,
        abandons: Vec<AbandonProofRequest>,
        abandon_failure: bool,
        submissions: Vec<WorkerSubmitProofRequest>,
    }

    #[derive(Debug, Clone, Copy)]
    enum MockHeartbeatFailure {
        NonRetryable,
    }

    impl MockWorkerClient {
        fn with_heartbeat_failure(failure: MockHeartbeatFailure) -> Self {
            Self {
                state: Arc::new(Mutex::new(MockWorkerState {
                    heartbeat_failure: Some(failure),
                    ..Default::default()
                })),
            }
        }

        fn with_heartbeat_lock_expires_at(lock_expires_at: DateTime<Utc>) -> Self {
            Self {
                state: Arc::new(Mutex::new(MockWorkerState {
                    heartbeat_lock_expires_at: Some(lock_expires_at),
                    ..Default::default()
                })),
            }
        }

        fn with_abandon_failure() -> Self {
            Self {
                state: Arc::new(Mutex::new(MockWorkerState {
                    abandon_failure: true,
                    ..Default::default()
                })),
            }
        }

        fn heartbeats(&self) -> Vec<HeartbeatRequest> {
            self.state.lock().expect("mock state lock should not be poisoned").heartbeats.clone()
        }

        fn submissions(&self) -> Vec<WorkerSubmitProofRequest> {
            self.state.lock().expect("mock state lock should not be poisoned").submissions.clone()
        }

        fn abandons(&self) -> Vec<AbandonProofRequest> {
            self.state.lock().expect("mock state lock should not be poisoned").abandons.clone()
        }
    }

    #[async_trait]
    impl ProverWorkerProvider for MockWorkerClient {
        async fn get_next_proof(
            &self,
            _request: GetNextProofRequest,
        ) -> Result<GetNextProofResponse, ProverServiceClientError> {
            panic!("get_next_proof is not used by proof generator tests")
        }

        async fn heartbeat(
            &self,
            request: HeartbeatRequest,
        ) -> Result<HeartbeatResponse, ProverServiceClientError> {
            let (failure, lock_expires_at) = {
                let mut state = self.state.lock().expect("mock state lock should not be poisoned");
                state.heartbeats.push(request.clone());
                (state.heartbeat_failure, state.heartbeat_lock_expires_at)
            };

            match failure {
                Some(MockHeartbeatFailure::NonRetryable) => {
                    Err(ProverServiceClientError::WorkerLeaseRejected {
                        message: "mock lease rejected".to_owned(),
                    })
                }
                None => {
                    let mut job = proof_job(
                        request.session_id,
                        ProofJobStatus::Claimed,
                        Some(request.lock_id),
                        Some(request.worker_id),
                        PrimitiveRequestKind::Tee,
                    );
                    job.lock_expires_at = lock_expires_at;
                    Ok(HeartbeatResponse { job })
                }
            }
        }

        async fn abandon_proof(
            &self,
            request: AbandonProofRequest,
        ) -> Result<AbandonProofResponse, ProverServiceClientError> {
            let mut state = self.state.lock().expect("mock state lock should not be poisoned");
            state.abandons.push(request);
            if state.abandon_failure {
                return Err(ProverServiceClientError::MissingResult(
                    "mock abandon failed".to_owned(),
                ));
            }
            Ok(AbandonProofResponse {
                job: proof_job(
                    TEST_SESSION_ID,
                    ProofJobStatus::Pending,
                    None,
                    None,
                    PrimitiveRequestKind::Tee,
                ),
            })
        }

        async fn submit_proof(
            &self,
            request: WorkerSubmitProofRequest,
        ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
            let hang = {
                let mut state = self.state.lock().unwrap();
                state.submissions.push(request.clone());
                if let Some(error) = state.submission_failure.take() {
                    return Err(error);
                }
                state.hang_submissions.clone()
            };
            if let Some(started) = hang {
                started.notify_one();
                return std::future::pending().await;
            }

            Ok(WorkerSubmitProofResponse {
                job: proof_job(
                    request.session_id,
                    ProofJobStatus::Succeeded,
                    Some(request.lock_id),
                    Some(request.worker_id),
                    PrimitiveRequestKind::Tee,
                ),
            })
        }

        async fn get_proof_session(
            &self,
            _request: GetProofSessionRequest,
        ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
            panic!("get_proof_session is not used by proof generator tests")
        }

        async fn record_proof_session(
            &self,
            _request: RecordProofSessionRequest,
        ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
            panic!("record_proof_session is not used by proof generator tests")
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum PrimitiveRequestKind {
        Tee,
        Compressed,
    }

    fn primitive_request(block: u64) -> NitroProofRequest {
        NitroProofRequest {
            l1_head: B256::ZERO,
            agreed_l2_head_hash: B256::ZERO,
            agreed_l2_output_root: B256::ZERO,
            claimed_l2_output_root: B256::ZERO,
            claimed_l2_block_number: block,
            proposer: Address::ZERO,
            l1_head_number: 0,
            schedule_l2_block_number: None,
            intermediate_block_interval: NonZeroU64::new(1).unwrap(),
        }
    }

    fn test_prover_config() -> ProverConfig {
        ProverConfig {
            l1_eth_url: "http://127.0.0.1:1".to_string(),
            l2_eth_url: "http://127.0.0.1:1".to_string(),
            l2_node_url: "http://127.0.0.1:1".to_string(),
            l1_beacon_url: "http://127.0.0.1:1".to_string(),
            l2_chain_id: 0,
            rollup_config: RollupConfig::default(),
            l1_config: ChainConfig::default(),
            enable_experimental_witness_endpoint: false,
        }
    }

    fn test_pool() -> NitroEnclavePool {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        NitroEnclavePool::new(test_prover_config(), enclave_client)
    }

    fn test_pool_with_registry(registry: MockRegistry) -> NitroEnclavePool {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        let checker = Arc::new(
            RegistrationChecker::new(vec![Arc::clone(&enclave_client)], registry).unwrap(),
        );

        NitroEnclavePool::new(test_prover_config(), Arc::clone(&enclave_client))
            .with_registration_checker(checker)
            .unwrap()
    }

    fn proof_job(
        session_id: impl Into<String>,
        status: ProofJobStatus,
        lock_id: Option<String>,
        worker_id: Option<String>,
        kind: PrimitiveRequestKind,
    ) -> ProofJob {
        let session_id = session_id.into();
        let now = Utc::now();
        let request = match kind {
            PrimitiveRequestKind::Tee => ProofRequestKind::Tee(TeeProofRequest {
                proof: primitive_request(42),
                tee_kind: TeeKind::AwsNitro,
            }),
            PrimitiveRequestKind::Compressed => {
                ProofRequestKind::Compressed(base_prover_service_protocol::ZkProofRequest {
                    start_block_number: 1,
                    number_of_blocks_to_prove: 1,
                    sequence_window: None,
                    l1_head: None,
                    schedule_l2_block_number: None,
                    intermediate_block_interval: NonZeroU64::new(1).unwrap(),
                    zk_vm: base_prover_service_protocol::ZkVm::Sp1,
                    zk_backend: base_prover_service_protocol::ZkBackend::Cluster,
                })
            }
        };

        ProofJob {
            session_id: session_id.clone(),
            status,
            request: ProofRequest { session_id, request },
            attempt: 1,
            lock_id,
            worker_id,
            lock_expires_at: None,
            created_at: now,
            updated_at: now,
            completed_at: None,
            error_message: None,
        }
    }

    fn claimed_tee_job() -> ProofJob {
        proof_job(
            TEST_SESSION_ID,
            ProofJobStatus::Claimed,
            Some(TEST_LOCK_ID.to_owned()),
            Some(TEST_WORKER_ID.to_owned()),
            PrimitiveRequestKind::Tee,
        )
    }

    fn claimed_tee_request() -> ProofGeneratorRequest {
        ProofGeneratorRequest::try_from(claimed_tee_job())
            .expect("claimed tee job should build generator request")
    }

    fn generator_with_heartbeat(
        client: MockWorkerClient,
        heartbeat: ProofGeneratorHeartbeatConfig,
    ) -> ProofGenerator<MockWorkerClient> {
        ProofGenerator::new(Arc::new(test_pool()), ProofSubmitter::new(client), heartbeat)
    }

    fn generator_with_heartbeat_interval(
        client: MockWorkerClient,
        interval: Duration,
    ) -> ProofGenerator<MockWorkerClient> {
        generator_with_heartbeat(
            client,
            ProofGeneratorHeartbeatConfig::with_max_consecutive_failures(
                interval,
                TEST_HEARTBEAT_LOCK_DURATION_SECONDS,
                1,
            ),
        )
    }

    async fn wait_for_heartbeats(client: &MockWorkerClient, count: usize) {
        for _ in 0..50 {
            if client.heartbeats().len() >= count {
                return;
            }

            sleep(Duration::from_millis(1)).await;
        }

        panic!("expected at least {count} heartbeat(s)");
    }

    #[test]
    fn request_requires_claim_metadata() {
        let job = proof_job(
            TEST_SESSION_ID,
            ProofJobStatus::Claimed,
            None,
            Some(TEST_WORKER_ID.to_owned()),
            PrimitiveRequestKind::Tee,
        );

        let err = ProofGeneratorRequest::try_from(job).unwrap_err();

        assert!(matches!(
            err,
            ProofGeneratorError::Metadata(ClaimedProofJobMetadataError::MissingLockId { .. })
        ));
    }

    #[test]
    fn request_rejects_non_tee_jobs() {
        let job = proof_job(
            TEST_SESSION_ID,
            ProofJobStatus::Claimed,
            Some(TEST_LOCK_ID.to_owned()),
            Some(TEST_WORKER_ID.to_owned()),
            PrimitiveRequestKind::Compressed,
        );

        let err = ProofGeneratorRequest::try_from(job).unwrap_err();

        assert!(matches!(err, ProofGeneratorError::UnsupportedProofRequest { .. }));
    }

    #[tokio::test]
    async fn ready_to_claim_is_false_when_registration_has_no_valid_signer() {
        let client = MockWorkerClient::default();
        let generator = ProofGenerator::new(
            Arc::new(test_pool_with_registry(MockRegistry::new(false))),
            ProofSubmitter::new(client),
            ProofGeneratorHeartbeatConfig::default(),
        );

        assert!(!generator.ready_to_claim(TEST_WORKER_ID).await);
    }

    #[tokio::test]
    async fn heartbeat_failure_wins_after_generation_poll_blocks_runtime_thread() {
        let client = MockWorkerClient::with_heartbeat_failure(MockHeartbeatFailure::NonRetryable);
        let generator = generator_with_heartbeat_interval(client.clone(), Duration::from_millis(5));
        let request = claimed_tee_request();

        let err = generator
            .with_heartbeat_while_generating(&request, &ClaimLease::default(), async {
                std::thread::sleep(Duration::from_millis(50));
                Ok::<(), NitroEnclavePoolError>(())
            })
            .await
            .unwrap_err();

        assert!(matches!(err, ProofGeneratorError::Heartbeat { .. }));
        assert!(
            !client.heartbeats().is_empty(),
            "heartbeat task should run independently of the busy generation task"
        );
    }

    #[tokio::test]
    async fn heartbeat_stops_when_generation_future_is_aborted() {
        let client = MockWorkerClient::default();
        let generator = generator_with_heartbeat_interval(client.clone(), Duration::from_millis(5));
        let request = claimed_tee_request();

        let handle = tokio::spawn(async move {
            generator
                .with_heartbeat_while_generating(
                    &request,
                    &ClaimLease::default(),
                    std::future::pending::<Result<(), NitroEnclavePoolError>>(),
                )
                .await
        });

        wait_for_heartbeats(&client, 1).await;
        handle.abort();
        assert!(handle.await.expect_err("generation task should be aborted").is_cancelled());

        let heartbeat_count = client.heartbeats().len();
        sleep(Duration::from_millis(25)).await;
        assert_eq!(client.heartbeats().len(), heartbeat_count);
    }

    #[tokio::test]
    async fn generation_heartbeat_records_lease_expiry_for_delivery() {
        const RENEWED_LEASE_SECONDS: i64 = 60;

        let renewed_expiry = Utc::now() + chrono::Duration::seconds(RENEWED_LEASE_SECONDS);
        let client = MockWorkerClient::with_heartbeat_lock_expires_at(renewed_expiry);
        let generator = generator_with_heartbeat_interval(client.clone(), Duration::from_millis(5));
        let request = claimed_tee_request();
        let lease = ClaimLease::new(request.lock_expires_at);

        generator
            .with_heartbeat_while_generating(&request, &lease, async {
                wait_for_heartbeats(&client, 1).await;
                Ok::<(), NitroEnclavePoolError>(())
            })
            .await
            .expect("generation should succeed while heartbeats renew the claim");

        assert!(!client.heartbeats().is_empty());
        assert_eq!(lease.expires_at(), Some(renewed_expiry));
    }

    #[tokio::test]
    async fn short_generation_failure_does_not_heartbeat() {
        let client = MockWorkerClient::default();
        let generator =
            generator_with_heartbeat_interval(client.clone(), Duration::from_millis(50));
        let request = claimed_tee_request();

        let err = generator
            .with_heartbeat_while_generating(&request, &ClaimLease::default(), async {
                tokio::task::yield_now().await;
                Err::<(), NitroEnclavePoolError>(NitroEnclavePoolError::Busy)
            })
            .await
            .unwrap_err();

        assert!(matches!(err, ProofGeneratorError::Generate { .. }));
        sleep(Duration::from_millis(75)).await;
        assert!(client.heartbeats().is_empty());
    }

    #[tokio::test]
    async fn heartbeat_failure_waits_for_in_flight_generation() {
        let client = MockWorkerClient::with_heartbeat_failure(MockHeartbeatFailure::NonRetryable);
        let generator = generator_with_heartbeat_interval(client, Duration::from_millis(5));
        let request = claimed_tee_request();
        let generation_finished = Arc::new(Mutex::new(false));
        let generation_finished_for_task = Arc::clone(&generation_finished);

        let err = generator
            .with_heartbeat_while_generating(&request, &ClaimLease::default(), async move {
                sleep(Duration::from_millis(25)).await;
                *generation_finished_for_task
                    .lock()
                    .expect("generation completion flag should not be poisoned") = true;
                Ok::<(), NitroEnclavePoolError>(())
            })
            .await
            .unwrap_err();

        assert!(matches!(err, ProofGeneratorError::Heartbeat { .. }));
        assert!(
            *generation_finished.lock().expect("generation completion flag should not be poisoned"),
            "heartbeat failure must not return until in-flight generation finishes"
        );
    }

    #[tokio::test]
    async fn generate_failure_does_not_spawn_submitter() {
        let client = MockWorkerClient::default();
        let generator =
            generator_with_heartbeat(client.clone(), ProofGeneratorHeartbeatConfig::default());

        let err = generator.generate_and_submit(claimed_tee_job()).await.unwrap_err();

        assert!(matches!(err, ProofGeneratorError::Generate { .. }));
        let abandons = client.abandons();
        assert_eq!(abandons.len(), 1);
        assert_eq!(abandons[0].session_id, TEST_SESSION_ID);
        assert_eq!(abandons[0].lock_id, TEST_LOCK_ID);
        assert_eq!(abandons[0].worker_id, TEST_WORKER_ID);
        assert!(abandons[0].error_message.contains("proof generation failed"));
        assert!(client.submissions().is_empty());
    }

    #[tokio::test]
    async fn abandon_failure_preserves_generation_error() {
        let client = MockWorkerClient::with_abandon_failure();
        let generator =
            generator_with_heartbeat(client.clone(), ProofGeneratorHeartbeatConfig::default());

        let err = generator.generate_and_submit(claimed_tee_job()).await.unwrap_err();

        assert!(matches!(err, ProofGeneratorError::Generate { .. }));
        assert_eq!(client.abandons().len(), 1);
        assert!(client.submissions().is_empty());
    }

    fn completed_proof() -> ProofResult {
        ProofResult::Tee {
            aggregate_proposal: Proposal {
                output_root: B256::ZERO,
                signature: Default::default(),
                l1_origin_hash: B256::ZERO,
                l1_origin_number: 9,
                l2_block_number: 10,
                prev_output_root: B256::ZERO,
                config_hash: B256::ZERO,
                schedule_id: B256::ZERO,
            },
            intermediate_roots: vec![B256::ZERO],
            tee_signer: Address::ZERO,
        }
    }

    async fn shutdown_with_completed_proof(
        generator: &ProofGenerator<MockWorkerClient>,
    ) -> Result<(), ProofGeneratorError> {
        let delivery =
            generator.prove_and_submit(claimed_tee_request(), async { Ok(completed_proof()) });
        tokio::pin!(delivery);
        tokio::select! {
            biased;
            result = &mut delivery => panic!("expected to wait for capacity: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        generator.shutdown();
        delivery.await
    }

    async fn deliver_when_capacity_returns(
        client: &MockWorkerClient,
    ) -> Result<(), ProofGeneratorError> {
        let generator =
            generator_with_heartbeat(client.clone(), ProofGeneratorHeartbeatConfig::default())
                .with_max_pending_submissions(1);
        let occupied = generator.tasks.acquire_submission_permit().await;
        let (result, ()) = tokio::join!(shutdown_with_completed_proof(&generator), async {
            generator.shutdown.cancelled().await;
            drop(occupied);
        });
        result
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_while_waiting_for_capacity_delivers_completed_proof() {
        let client = MockWorkerClient::default();
        deliver_when_capacity_returns(&client).await.unwrap();
        assert!(client.abandons().is_empty());
        assert_eq!(client.submissions().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_returns_claim_when_final_delivery_fails() {
        let client = MockWorkerClient::default();
        client.state.lock().unwrap().submission_failure =
            Some(ProverServiceClientError::Timeout("service unavailable".into()));
        let result = deliver_when_capacity_returns(&client).await;
        assert!(matches!(result, Err(ProofGeneratorError::Delivery(_))));
        assert_eq!(client.submissions().len(), 1);
        assert_eq!(client.abandons().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_returns_claim_when_final_delivery_hangs() {
        let client = MockWorkerClient::default();

        client.state.lock().unwrap().hang_submissions = Some(Arc::new(Notify::new()));
        let result = deliver_when_capacity_returns(&client).await;
        assert!(matches!(result, Err(ProofGeneratorError::DeliveryTimeout(_))));
        assert_eq!(client.submissions().len(), 1);
        assert_eq!(client.abandons().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_returns_waiting_claim_before_hanging_submission_finishes_draining() {
        let client = MockWorkerClient::default();
        let started = Arc::new(Notify::new());
        client.state.lock().unwrap().hang_submissions = Some(Arc::clone(&started));
        let generator =
            generator_with_heartbeat(client.clone(), ProofGeneratorHeartbeatConfig::default())
                .with_max_pending_submissions(1);
        let mut earlier = claimed_tee_request();
        earlier.claim.session_id = "earlier".into();
        generator.prove_and_submit(earlier, async { Ok(completed_proof()) }).await.unwrap();
        timeout(Duration::from_secs(1), started.notified()).await.unwrap();
        assert_eq!(client.submissions().len(), 1);
        let start = tokio::time::Instant::now();
        let (result, ()) = tokio::join!(shutdown_with_completed_proof(&generator), async {
            generator.shutdown.cancelled().await;
            generator.join_shutdown().await;
        });
        assert!(matches!(result, Err(ProofGeneratorError::DeliveryTimeout(_))));
        assert!(start.elapsed() <= DEFAULT_SUBMISSION_SHUTDOWN_GRACE);
        assert_eq!(client.submissions().len(), 1);
        assert_eq!(client.abandons().len(), 1);
        assert_eq!(client.abandons()[0].session_id, TEST_SESSION_ID);
    }

    #[tokio::test]
    async fn shutdown_stops_generation_and_abandons_claim() {
        let client = MockWorkerClient::default();
        let generator =
            generator_with_heartbeat(client.clone(), ProofGeneratorHeartbeatConfig::default());

        generator.shutdown();
        let err = generator.generate_and_submit(claimed_tee_job()).await.unwrap_err();

        assert!(matches!(err, ProofGeneratorError::Shutdown { .. }));
        let abandons = client.abandons();
        assert_eq!(abandons.len(), 1);
        assert_eq!(abandons[0].session_id, TEST_SESSION_ID);
        assert_eq!(abandons[0].lock_id, TEST_LOCK_ID);
        assert_eq!(abandons[0].worker_id, TEST_WORKER_ID);
        assert!(abandons[0].error_message.contains("worker shut down"));
        assert!(client.heartbeats().is_empty());
        assert!(client.submissions().is_empty());
    }
}
