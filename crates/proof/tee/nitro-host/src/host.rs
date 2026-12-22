//! Nitro TEE host orchestration.

use std::{sync::Arc, time::Duration};

use base_proof_worker::{JobDiscovery, JobDiscoveryConfig, ProofSubmitter};
use base_prover_service_client::ProverWorkerProvider;
use base_prover_service_protocol::TeeKind;
use tokio_util::sync::CancellationToken;

use crate::{
    DEFAULT_ENCLAVE_STATS_INTERVAL, EnclaveStatsReporter, NitroEnclavePool, ProofGenerator,
    ProofGeneratorHeartbeatConfig,
};

/// Runs Nitro TEE proof generation jobs claimed from the prover service.
#[derive(Debug)]
pub struct NitroHost<Client> {
    client: Client,
    pool: Arc<NitroEnclavePool>,
    discovery: JobDiscoveryConfig,
    heartbeat: ProofGeneratorHeartbeatConfig,
    stats_interval: Duration,
}

impl<Client> NitroHost<Client> {
    /// Creates a Nitro host that claims only AWS Nitro TEE jobs.
    pub fn new(
        client: Client,
        pool: Arc<NitroEnclavePool>,
        worker_id: impl Into<String>,
        heartbeat: ProofGeneratorHeartbeatConfig,
    ) -> Self {
        Self {
            client,
            pool,
            discovery: JobDiscoveryConfig::tee(worker_id, vec![TeeKind::AwsNitro]),
            heartbeat,
            stats_interval: DEFAULT_ENCLAVE_STATS_INTERVAL,
        }
    }

    /// Sets the delay after empty or failed discovery attempts.
    #[must_use]
    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.discovery = self.discovery.with_poll_interval(poll_interval);
        self
    }

    /// Sets the requested claim lock duration in seconds.
    #[must_use]
    pub fn with_lock_duration_seconds(mut self, lock_duration_seconds: u32) -> Self {
        self.discovery = self.discovery.with_lock_duration_seconds(lock_duration_seconds);
        self
    }

    /// Sets the maximum number of claimed proof jobs being generated concurrently.
    #[must_use]
    pub fn with_max_concurrent_jobs(mut self, max_concurrent_jobs: usize) -> Self {
        self.discovery = self.discovery.with_max_concurrent_jobs(max_concurrent_jobs);
        self
    }

    /// Sets the interval between periodic enclave memory and prove-job stats polls.
    #[must_use]
    pub const fn with_stats_interval(mut self, stats_interval: Duration) -> Self {
        self.stats_interval = stats_interval;
        self
    }
}

impl<Client> NitroHost<Client>
where
    Client: Clone + ProverWorkerProvider + 'static,
{
    /// Runs the host until cancellation is requested.
    pub async fn run_until_cancelled(self, cancel: CancellationToken) {
        let enclave_clients = self.pool.enclave_clients();
        let stats_pool = Arc::clone(&self.pool);
        let submitter = ProofSubmitter::new(self.client.clone());
        let proof_generator = Arc::new(
            ProofGenerator::new(self.pool, submitter, self.heartbeat)
                .with_max_pending_submissions(self.discovery.normalized_max_concurrent_jobs()),
        );
        let discovery = JobDiscovery::new(self.client, proof_generator, self.discovery);

        tokio::join!(
            discovery.run_until_cancelled(cancel.clone()),
            EnclaveStatsReporter::run_until_cancelled(
                enclave_clients,
                self.stats_interval,
                cancel.clone(),
            ),
            async move {
                cancel.cancelled().await;
                stats_pool.cancel_stats();
            },
        );
    }
}
