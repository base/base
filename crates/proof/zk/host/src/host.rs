//! ZK host orchestration.

use std::{collections::HashMap, sync::Arc, time::Duration};

use base_proof_worker::{
    DEFAULT_JOB_DISCOVERY_LOCK_DURATION_SECONDS, DEFAULT_JOB_DISCOVERY_MAX_CONCURRENT_JOBS,
    DEFAULT_JOB_DISCOVERY_POLL_INTERVAL, JobDiscovery, JobDiscoveryConfig, ProofSubmitter,
};
use base_prover_service_client::ProverWorkerProvider;
use tokio_util::sync::CancellationToken;

use crate::{
    ProofGenerator, ProofGeneratorHeartbeatConfig, ZkBackend, ZkHostReadiness, ZkProver, ZkVm,
};

/// Settings for running a ZK host against the prover service.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ZkHostConfig {
    worker_id: String,
    zk_vms: Vec<ZkVm>,
    job_discovery_poll_interval: Duration,
    job_discovery_lock_duration_seconds: u32,
    job_discovery_max_concurrent_jobs: usize,
    proof_generator_heartbeat: ProofGeneratorHeartbeatConfig,
}

impl ZkHostConfig {
    /// Creates a ZK host config with default timing settings.
    pub fn new(worker_id: impl Into<String>, zk_vms: impl Into<Vec<ZkVm>>) -> Self {
        Self {
            worker_id: worker_id.into(),
            zk_vms: zk_vms.into(),
            job_discovery_poll_interval: DEFAULT_JOB_DISCOVERY_POLL_INTERVAL,
            job_discovery_lock_duration_seconds: DEFAULT_JOB_DISCOVERY_LOCK_DURATION_SECONDS,
            job_discovery_max_concurrent_jobs: DEFAULT_JOB_DISCOVERY_MAX_CONCURRENT_JOBS,
            proof_generator_heartbeat: ProofGeneratorHeartbeatConfig::default(),
        }
    }

    /// Creates an SP1 ZK host config with default timing settings.
    pub fn sp1(worker_id: impl Into<String>) -> Self {
        Self::new(worker_id, vec![ZkVm::Sp1])
    }

    /// Sets the delay after empty or failed discovery attempts.
    #[must_use]
    pub const fn with_job_discovery_poll_interval(
        mut self,
        job_discovery_poll_interval: Duration,
    ) -> Self {
        self.job_discovery_poll_interval = job_discovery_poll_interval;
        self
    }

    /// Sets the requested claim lock duration in seconds.
    #[must_use]
    pub const fn with_job_discovery_lock_duration_seconds(
        mut self,
        job_discovery_lock_duration_seconds: u32,
    ) -> Self {
        self.job_discovery_lock_duration_seconds = job_discovery_lock_duration_seconds;
        self
    }

    /// Sets the maximum number of claimed proof jobs generated concurrently.
    #[must_use]
    pub const fn with_job_discovery_max_concurrent_jobs(
        mut self,
        job_discovery_max_concurrent_jobs: usize,
    ) -> Self {
        self.job_discovery_max_concurrent_jobs = job_discovery_max_concurrent_jobs;
        self
    }

    /// Sets the heartbeat settings used while proofs are generated.
    #[must_use]
    pub const fn with_proof_generator_heartbeat(
        mut self,
        proof_generator_heartbeat: ProofGeneratorHeartbeatConfig,
    ) -> Self {
        self.proof_generator_heartbeat = proof_generator_heartbeat;
        self
    }
}

/// Runs ZK proof generation jobs claimed from the prover service.
#[derive(Debug)]
pub struct ZkHost<Client> {
    client: Client,
    provers: HashMap<ZkBackend, Arc<dyn ZkProver>>,
    config: ZkHostConfig,
    readiness: Option<ZkHostReadiness>,
}

impl<Client> ZkHost<Client> {
    /// Creates a ZK host from a prover-service client and ZK prover backends.
    pub fn new(
        client: Client,
        provers: HashMap<ZkBackend, Arc<dyn ZkProver>>,
        config: ZkHostConfig,
    ) -> Self {
        assert!(!provers.is_empty(), "ZK host requires at least one prover backend");
        Self { client, provers, config, readiness: None }
    }

    /// Attaches a local readiness flag that flips ready when job discovery starts and not-ready on
    /// shutdown.
    #[must_use]
    pub fn with_readiness(mut self, readiness: ZkHostReadiness) -> Self {
        self.readiness = Some(readiness);
        self
    }
}

impl<Client> ZkHost<Client>
where
    Client: Clone + ProverWorkerProvider + 'static,
{
    /// Runs the host until cancellation is requested.
    pub async fn run_until_cancelled(self, cancel: CancellationToken) {
        let Self { client, provers, config, readiness } = self;
        let mut zk_backends = provers.keys().copied().collect::<Vec<_>>();
        zk_backends.sort_unstable_by_key(|backend| backend.as_str());
        let discovery_config = JobDiscoveryConfig::zk(config.worker_id, config.zk_vms, zk_backends)
            .with_poll_interval(config.job_discovery_poll_interval)
            .with_lock_duration_seconds(config.job_discovery_lock_duration_seconds)
            .with_max_concurrent_jobs(config.job_discovery_max_concurrent_jobs);
        let submitter = ProofSubmitter::new(client.clone());
        let proof_generator = Arc::new(
            ProofGenerator::new(provers, submitter, config.proof_generator_heartbeat)
                .with_max_pending_submissions(discovery_config.normalized_max_concurrent_jobs()),
        );
        let discovery = JobDiscovery::new(client, proof_generator, discovery_config);

        if let Some(readiness) = readiness {
            if cancel.is_cancelled() {
                readiness.mark_not_ready();
                return;
            }
            let _guard = readiness.not_ready_guard();
            readiness.mark_ready();
            let cancel_for_readiness = cancel.clone();
            let readiness_watcher = tokio::spawn(async move {
                cancel_for_readiness.cancelled().await;
                readiness.mark_not_ready();
            });
            discovery.run_until_cancelled(cancel).await;
            readiness_watcher.abort();
        } else {
            discovery.run_until_cancelled(cancel).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use async_trait::async_trait;
    use base_health::HealthServer;
    use base_prover_service_client::{ProverServiceClientError, ProverWorkerProvider};
    use base_prover_service_protocol::{
        AbandonProofRequest, AbandonProofResponse, GetNextProofRequest, GetNextProofResponse,
        GetProofSessionRequest, GetProofSessionResponse, HeartbeatRequest, HeartbeatResponse,
        ProofResult, RecordProofSessionRequest, RecordProofSessionResponse, SessionType,
        WorkerSubmitProofRequest, WorkerSubmitProofResponse, ZkBackend, ZkProofRequest,
    };
    use tokio_util::sync::CancellationToken;

    use super::{ZkHost, ZkHostConfig};
    use crate::{ZkHostReadiness, ZkProver, ZkProverError, ZkSessionState};

    #[derive(Debug)]
    struct DummyProver;

    #[async_trait]
    impl ZkProver for DummyProver {
        async fn submit(&self, _: &ZkProofRequest, _: &str) -> Result<String, ZkProverError> {
            Err(ZkProverError::Unimplemented)
        }

        async fn poll(&self, _: &str) -> Result<ZkSessionState, ZkProverError> {
            Err(ZkProverError::Unimplemented)
        }

        async fn download(&self, _: SessionType, _: &str) -> Result<ProofResult, ZkProverError> {
            Err(ZkProverError::Unimplemented)
        }
    }

    #[derive(Clone, Debug)]
    struct FailingDiscoveryClient {
        poll_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ProverWorkerProvider for FailingDiscoveryClient {
        async fn get_next_proof(
            &self,
            _: GetNextProofRequest,
        ) -> Result<GetNextProofResponse, ProverServiceClientError> {
            self.poll_calls.fetch_add(1, Ordering::Relaxed);
            Err(ProverServiceClientError::Timeout("rpc unavailable".to_owned()))
        }

        async fn submit_proof(
            &self,
            _: WorkerSubmitProofRequest,
        ) -> Result<WorkerSubmitProofResponse, ProverServiceClientError> {
            Err(ProverServiceClientError::Timeout("unused".to_owned()))
        }

        async fn heartbeat(
            &self,
            _: HeartbeatRequest,
        ) -> Result<HeartbeatResponse, ProverServiceClientError> {
            Err(ProverServiceClientError::Timeout("unused".to_owned()))
        }

        async fn abandon_proof(
            &self,
            _: AbandonProofRequest,
        ) -> Result<AbandonProofResponse, ProverServiceClientError> {
            Err(ProverServiceClientError::Timeout("unused".to_owned()))
        }

        async fn get_proof_session(
            &self,
            _: GetProofSessionRequest,
        ) -> Result<GetProofSessionResponse, ProverServiceClientError> {
            Err(ProverServiceClientError::Timeout("unused".to_owned()))
        }

        async fn record_proof_session(
            &self,
            _: RecordProofSessionRequest,
        ) -> Result<RecordProofSessionResponse, ProverServiceClientError> {
            Err(ProverServiceClientError::Timeout("unused".to_owned()))
        }
    }

    fn test_provers() -> HashMap<ZkBackend, Arc<dyn ZkProver>> {
        HashMap::from([(ZkBackend::Cluster, Arc::new(DummyProver) as Arc<dyn ZkProver>)])
    }

    #[tokio::test]
    async fn readyz_transitions_starting_ready_shutting_down_and_ignores_rpc_errors() {
        let readiness = ZkHostReadiness::new();
        let health_server = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = health_server.local_addr();
        let health_cancel = CancellationToken::new();
        let health_handle =
            tokio::spawn(health_server.serve(readiness.flag(), health_cancel.clone()));

        // Starting: before ZkHost starts, /healthz is 200 and /readyz is 503.
        assert_eq!(reqwest::get(format!("http://{addr}/healthz")).await.unwrap().status(), 200);
        assert_eq!(reqwest::get(format!("http://{addr}/readyz")).await.unwrap().status(), 503);

        let poll_calls = Arc::new(AtomicUsize::new(0));
        let client = FailingDiscoveryClient { poll_calls: Arc::clone(&poll_calls) };
        let config = ZkHostConfig::sp1("worker-test")
            .with_job_discovery_poll_interval(Duration::from_millis(10));
        let host = ZkHost::new(client, test_provers(), config).with_readiness(readiness.clone());
        let worker_cancel = CancellationToken::new();
        let host_handle = tokio::spawn(host.run_until_cancelled(worker_cancel.clone()));

        // Wait until discovery has polled at least once (and failed upstream RPC).
        tokio::time::timeout(Duration::from_secs(2), async {
            while poll_calls.load(Ordering::Relaxed) == 0 || !readiness.is_ready() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("host should become ready and run discovery");

        // Ready: /readyz is 200 even though upstream discovery RPC returned an error.
        assert_eq!(reqwest::get(format!("http://{addr}/healthz")).await.unwrap().status(), 200);
        assert_eq!(reqwest::get(format!("http://{addr}/readyz")).await.unwrap().status(), 200);

        // Shutting down: /readyz drops to 503 while /healthz stays 200 until health server stops.
        worker_cancel.cancel();
        host_handle.await.unwrap();
        assert_eq!(reqwest::get(format!("http://{addr}/healthz")).await.unwrap().status(), 200);
        assert_eq!(reqwest::get(format!("http://{addr}/readyz")).await.unwrap().status(), 503);

        health_cancel.cancel();
        health_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pre_cancelled_host_never_becomes_ready() {
        let readiness = ZkHostReadiness::new();
        let client = FailingDiscoveryClient { poll_calls: Arc::new(AtomicUsize::new(0)) };
        let host = ZkHost::new(client, test_provers(), ZkHostConfig::sp1("worker-test"))
            .with_readiness(readiness.clone());
        let cancel = CancellationToken::new();
        cancel.cancel();

        host.run_until_cancelled(cancel).await;
        assert!(!readiness.is_ready());
    }
}
