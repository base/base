//! Registration driver — core orchestration loop.
//!
//! Observes prover endpoints and feeds completed discovery cycles to [`SignerReconciler`].
//! Applies its registration task decisions through [`RegistrationTaskSet`] and delegates
//! signer registration and gated orphan cleanup to [`SignerManager`].

use std::{collections::HashSet, sync::Arc, time::Duration};

use alloy_primitives::Address;
use base_proof_contracts::{CertManagerClient, TEEProverRegistryClient};
use base_tx_manager::TxManager;
use futures::stream::StreamExt;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, warn};
use url::Url;

use crate::{
    EnclaveEndpointClient, InstanceDiscovery, InstanceHealthStatus, ProverClient, ProverInstance,
    RegistrarMetrics, RegistrationTaskSet, Result, SignerManager, SignerReconciler,
};

/// Default maximum number of instances processed concurrently.
///
/// Each instance may trigger CPU-intensive P-384 hint generation, so limiting
/// concurrency keeps resource usage bounded. The transaction manager handles nonce
/// serialization separately.
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;

/// Default number of consecutive discovery cycles to protect last-known active
/// signers for an instance that disappears from discovery or becomes unhealthy,
/// and to defer orphan cleanup for newly observed unhealthy instances.
///
/// Five cycles is roughly 2.5 minutes with the default 30 second poll interval.
/// A shorter window is more vulnerable to transient discovery flakes; a longer
/// window delays cleanup when an instance was genuinely removed.
pub const INSTANCE_CACHE_TTL_CYCLES: u32 = 5;

/// Runtime parameters for the [`RegistrationDriver`] that are not
/// trait-based dependencies.
#[derive(Debug)]
pub struct DriverConfig {
    /// Interval between discovery and registration poll cycles.
    pub poll_interval: Duration,
    /// Cancellation token for graceful shutdown.
    pub cancel: CancellationToken,
    /// Maximum number of instances resolved concurrently per discovery cycle.
    pub max_concurrency: usize,
    /// Number of consecutive discovery cycles to protect last-known active
    /// signers for an instance missing from discovery or reported unhealthy,
    /// and to defer orphan cleanup for newly observed unhealthy instances.
    /// Defaults to [`INSTANCE_CACHE_TTL_CYCLES`].
    pub instance_cache_ttl_cycles: u32,
}

/// A signer and attestation ready to be spawned as a registration task.
#[derive(Debug, Clone)]
pub struct RegisterableSigner {
    /// Source prover instance for attribution.
    pub instance: ProverInstance,
    /// Signer address derived from an enclave public key.
    pub signer: Address,
    /// Pre-fetched attestation blob for the signer.
    pub attestation: Vec<u8>,
}

/// Endpoint I/O outcome for one discovered instance, before applying cache grace.
#[derive(Debug)]
pub enum InstanceObservation {
    /// The instance was unreachable (readiness probe failed, or a draining instance failed
    /// `signer_public_key`).
    Unreachable,
    /// Signer addresses resolved; draining instances have no registerable signers.
    Resolved {
        /// Addresses derived from the enclave public keys.
        signers: Vec<Address>,
        /// Signers with attestations eligible for registration.
        registerable: Vec<RegisterableSigner>,
    },
    /// Signer addresses resolved, but attestations failed or had the wrong count.
    AttestationsUnavailable {
        /// Addresses derived from the enclave public keys.
        signers: Vec<Address>,
    },
    /// Public key fetching or address derivation failed.
    Failed,
}

/// Core registration loop tying together discovery, attestation polling, signer
/// lifecycle reconciliation, and orphan cleanup.
///
/// Generic over discovery and RPC backends.
#[derive(Debug)]
pub struct RegistrationDriver<D, S, R, C, T> {
    discovery: D,
    signer_client: S,
    config: DriverConfig,
    /// Signer lifecycle manager for registration tasks and orphan cleanup.
    signer_manager: Arc<SignerManager<R, C, T>>,
}

impl<D, S, R, C, T> RegistrationDriver<D, S, R, C, T> {
    /// Creates a new registration driver.
    ///
    pub const fn new(
        discovery: D,
        signer_client: S,
        config: DriverConfig,
        signer_manager: Arc<SignerManager<R, C, T>>,
    ) -> Self {
        Self { discovery, signer_client, config, signer_manager }
    }
}

impl<D, S, R, C, T> RegistrationDriver<D, S, R, C, T>
where
    D: InstanceDiscovery,
    S: EnclaveEndpointClient,
    T: TxManager,
{
    /// Runs the registration loop until cancelled.
    pub async fn run(&self) -> Result<()>
    where
        D: 'static,
        S: 'static,
        R: TEEProverRegistryClient + 'static,
        C: CertManagerClient + 'static,
        T: 'static,
    {
        info!(
            poll_interval = ?self.config.poll_interval,
            max_concurrency = self.config.max_concurrency,
            instance_cache_ttl_cycles = self.config.instance_cache_ttl_cycles,
            "starting registration driver"
        );

        let mut registration_tasks = RegistrationTaskSet::default();
        let mut reconciler = SignerReconciler::new(self.config.instance_cache_ttl_cycles);

        loop {
            let discovery = self.discover_and_resolve().await;

            // Keep task state current before reconcile decisions each cycle.
            registration_tasks.reap_finished_tasks();

            match discovery {
                Ok(_) if self.config.cancel.is_cancelled() => {}
                Ok(None) => {}
                Ok(Some((observations, unresolved_instance_ids))) => {
                    let resolution = reconciler.step_with_unresolved(
                        observations,
                        &unresolved_instance_ids,
                        registration_tasks.pending(),
                    );
                    self.apply_task_decisions(
                        &mut registration_tasks,
                        &resolution.cancel,
                        resolution.spawn,
                    );

                    if let Some(protected_signers) = &resolution.orphan_cleanup
                        && let Err(e) = self
                            .signer_manager
                            .run_orphan_dereg(protected_signers, &self.config.cancel)
                            .await
                    {
                        warn!(error = %e, "orphan deregistration pass failed");
                        RegistrarMetrics::processing_errors_total().increment(1);
                    }
                }
                Err(e) => {
                    warn!(error = %e, "discovery cycle failed");
                    RegistrarMetrics::processing_errors_total().increment(1);
                }
            }

            RegistrarMetrics::proof_tasks_pending().set(registration_tasks.pending().len() as f64);

            tokio::select! {
                biased;
                () = self.config.cancel.cancelled() => {
                    info!(
                        pending = registration_tasks.pending().len(),
                        "registration driver received shutdown signal"
                    );
                    break;
                }
                () = tokio::time::sleep(self.config.poll_interval) => {}
            }
        }

        registration_tasks.drain().await;

        info!("registration driver stopped");
        Ok(())
    }

    /// Applies task cancellations and spawns unless shutdown has started.
    pub fn apply_task_decisions(
        &self,
        registration_tasks: &mut RegistrationTaskSet,
        cancel: &[Address],
        spawn: Vec<RegisterableSigner>,
    ) where
        R: TEEProverRegistryClient + 'static,
        C: CertManagerClient + 'static,
        T: 'static,
    {
        if self.config.cancel.is_cancelled() {
            return;
        }

        for signer in cancel {
            registration_tasks.cancel(signer);
        }
        for entry in spawn {
            let signer_cancel = self.config.cancel.child_token();
            let manager = Arc::clone(&self.signer_manager);
            let instance_id = entry.instance.instance_id;
            let task_instance_id = instance_id.clone();
            let task_cancel = signer_cancel.clone();
            let signer = entry.signer;
            let attestation = entry.attestation;
            registration_tasks.spawn(signer, instance_id, signer_cancel, async move {
                manager.register_signer(&task_instance_id, signer, &attestation, &task_cancel).await
            });
        }
    }

    /// Resolves signer keys and attestations without cache grace, omitting cancelled instances.
    async fn resolve_instance(
        &self,
        instance: &ProverInstance,
    ) -> Result<Option<InstanceObservation>> {
        if self.config.cancel.is_cancelled() {
            return Ok(None);
        }

        if instance.health_status == InstanceHealthStatus::Unhealthy {
            debug!(instance = %instance.instance_id, "unhealthy instance, skipping resolution");
            return Ok(Some(InstanceObservation::Unreachable));
        }

        let public_keys = match self.signer_client.signer_public_key(&instance.endpoint).await {
            Ok(keys) => keys,
            Err(e) if instance.health_status == InstanceHealthStatus::Draining => {
                debug!(
                    error = %e,
                    instance = %instance.instance_id,
                    endpoint = %instance.endpoint,
                    "draining instance unreachable on signer_public_key"
                );
                return Ok(Some(InstanceObservation::Unreachable));
            }
            Err(e) => return Err(e),
        };
        let addresses = public_keys
            .iter()
            .map(|key| ProverClient::derive_address(key))
            .collect::<Result<Vec<_>>>()?;

        if addresses.is_empty() {
            return Ok(Some(InstanceObservation::Resolved {
                signers: addresses,
                registerable: Vec::new(),
            }));
        }

        if instance.health_status != InstanceHealthStatus::Healthy {
            debug!(
                status = ?instance.health_status,
                instance = %instance.instance_id,
                "instance not registerable, skipping registration"
            );
            return Ok(Some(InstanceObservation::Resolved {
                signers: addresses,
                registerable: Vec::new(),
            }));
        }

        if self.config.cancel.is_cancelled() {
            return Ok(None);
        }

        let nonces = addresses
            .iter()
            .map(|signer| self.signer_manager.attestation_nonce(*signer).to_vec())
            .collect::<Vec<_>>();
        info!(
            signer_count = addresses.len(),
            instance = %instance.instance_id,
            "requesting attestations with deterministic nonces"
        );
        let all_attestations =
            match self.signer_client.signer_attestation(&instance.endpoint, Some(nonces)).await {
                Ok(attestations) => attestations,
                Err(e) => {
                    warn!(
                        error = %e,
                        instance = %instance.instance_id,
                        "failed to fetch signer attestations after resolving signer addresses"
                    );
                    RegistrarMetrics::processing_errors_total().increment(1);
                    return Ok(Some(InstanceObservation::AttestationsUnavailable {
                        signers: addresses,
                    }));
                }
            };

        if all_attestations.len() != addresses.len() {
            warn!(
                expected = addresses.len(),
                actual = all_attestations.len(),
                instance = %instance.instance_id,
                "signer attestation count did not match signer public key count"
            );
            RegistrarMetrics::processing_errors_total().increment(1);
            return Ok(Some(InstanceObservation::AttestationsUnavailable { signers: addresses }));
        }

        let registerable = addresses
            .iter()
            .copied()
            .zip(all_attestations)
            .map(|(signer, attestation)| RegisterableSigner {
                instance: instance.clone(),
                signer,
                attestation,
            })
            .collect();
        Ok(Some(InstanceObservation::Resolved { signers: addresses, registerable }))
    }

    /// Probes and resolves instances concurrently, omitting cancelled instances.
    pub async fn observe_instances(
        &self,
        instances: Vec<ProverInstance>,
    ) -> Vec<(ProverInstance, InstanceObservation)> {
        // Probe each non-draining target immediately before resolving it. ALB
        // `/healthz` is registration-gated on nitro-host, so trusting it alone
        // deadlocks bootstrap. Pairing the probe with resolution lets healthy
        // targets progress while an unrelated probe waits for its timeout.
        let mut futs =
            futures::stream::iter(instances.into_iter().map(|mut instance| async move {
                if instance.health_status != InstanceHealthStatus::Draining {
                    let readyz = tokio::select! {
                        biased;
                        () = self.config.cancel.cancelled() => return (instance, None),
                        result = self.signer_client.readyz(&instance.endpoint) => result,
                    };
                    instance.health_status = match readyz {
                        Ok(()) => InstanceHealthStatus::Healthy,
                        Err(e) => {
                            debug!(
                                error = %e,
                                instance = %instance.instance_id,
                                endpoint = %instance.endpoint,
                                "readyz probe failed"
                            );
                            InstanceHealthStatus::Unhealthy
                        }
                    };
                }
                let span = tracing::info_span!(
                    "registrar.resolve_instance",
                    instance_id = %instance.instance_id,
                    endpoint = %instance.endpoint,
                    health = ?instance.health_status,
                );
                let result = self.resolve_instance(&instance).instrument(span).await;
                (instance, Some(result))
            }))
            .buffer_unordered(self.config.max_concurrency.max(1));

        let mut observations = Vec::new();
        while let Some((instance, result)) = futs.next().await {
            let Some(result) = result else {
                continue;
            };
            let observation = match result {
                Ok(Some(observation)) => observation,
                Ok(None) => continue,
                Err(e) => {
                    warn!(
                        error = %e,
                        instance = %instance.instance_id,
                        endpoint = %instance.endpoint,
                        "failed to resolve instance"
                    );
                    RegistrarMetrics::processing_errors_total().increment(1);
                    InstanceObservation::Failed
                }
            };
            observations.push((instance, observation));
        }
        observations
    }

    /// Runs discovery and endpoint I/O, returning no cycle when cancelled.
    async fn discover_and_resolve(
        &self,
    ) -> Result<Option<(Vec<(ProverInstance, InstanceObservation)>, Vec<String>)>> {
        let discovery = self.discovery.discover_instances().await?;
        RegistrarMetrics::discovery_success_total().increment(1);
        let active_endpoints: HashSet<Url> =
            discovery.instances.iter().map(|instance| instance.endpoint.clone()).collect();
        let observations = self.observe_instances(discovery.instances).await;
        if self.config.cancel.is_cancelled() {
            return Ok(None);
        }
        self.signer_client.retain_endpoints(&active_endpoints);
        Ok(Some((observations, discovery.unresolved_instance_ids)))
    }
}

#[cfg(test)]
mod tests {
    //! Driver tests use a hand-rolled endpoint client because they coordinate
    //! scripted responses with a blocked readiness request across concurrent
    //! calls.
    //! The counting registry implements an external trait without an automock.

    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use alloy_provider::RootProvider;
    use base_proof_contracts::{CertManagerContractClient, MockTEEProverRegistryClient};
    use base_tx_manager::test_utils::MockTxManager;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        DEFAULT_MAX_TX_RETRIES, DEFAULT_TX_RETRY_DELAY_SECS, DiscoveryResult,
        EnclaveEndpointClient, InstanceHealthStatus, RegistrarError, Result, SignerManagerConfig,
        test_utils::{
            EP1, EP2, EP3, HARDHAT_KEY_0, HARDHAT_KEY_1, HARDHAT_KEY_2, StaticCertManagerResolver,
            TEST_REGISTRY_ADDRESS, healthy_prover_instance, prover_instance,
            public_key_from_private, signer_from_private_key,
        },
    };

    impl InstanceDiscovery for Vec<ProverInstance> {
        async fn discover_instances(&self) -> Result<DiscoveryResult> {
            Ok(DiscoveryResult { instances: self.clone(), unresolved_instance_ids: Vec::new() })
        }
    }

    impl InstanceDiscovery for DiscoveryResult {
        async fn discover_instances(&self) -> Result<Self> {
            Ok(self.clone())
        }
    }

    struct FailingDiscovery;

    impl InstanceDiscovery for FailingDiscovery {
        async fn discover_instances(&self) -> Result<DiscoveryResult> {
            Err(RegistrarError::Discovery("discovery unavailable".into()))
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum DiscoveryCycle {
        Failed,
        Cancelled,
        Complete,
    }

    struct OneCycleDiscovery {
        cycle: DiscoveryCycle,
        cancel: CancellationToken,
        failed: Arc<Notify>,
    }

    impl InstanceDiscovery for OneCycleDiscovery {
        async fn discover_instances(&self) -> Result<DiscoveryResult> {
            match self.cycle {
                DiscoveryCycle::Failed => {
                    self.failed.notify_one();
                    Err(RegistrarError::Discovery("discovery unavailable".into()))
                }
                DiscoveryCycle::Cancelled => {
                    self.cancel.cancel();
                    Ok(DiscoveryResult::default())
                }
                DiscoveryCycle::Complete => Ok(DiscoveryResult::default()),
            }
        }
    }

    fn counting_registry(
        reads: Arc<AtomicUsize>,
        cancel: CancellationToken,
    ) -> MockTEEProverRegistryClient {
        let mut registry = MockTEEProverRegistryClient::new();
        registry.expect_address().return_const(TEST_REGISTRY_ADDRESS);
        registry.expect_get_registered_signers().returning(move || {
            reads.fetch_add(1, Ordering::SeqCst);
            cancel.cancel();
            Ok(vec![])
        });
        registry
    }

    #[derive(Clone, Debug, Default)]
    struct MockEnclaveEndpointClient {
        keys: HashMap<Url, Vec<Vec<u8>>>,
        attestations: HashMap<Url, Vec<Vec<u8>>>,
        fail_attestation: HashSet<Url>,
        fail_readyz: HashSet<Url>,
        block_readyz: HashMap<Url, Arc<Notify>>,
        public_key_requested: Arc<Notify>,
        requested_public_keys: RequestedEndpoints,
        requested_nonces: RequestedNonces,
        requested_readyz: RequestedEndpoints,
        retained_endpoints: Arc<Mutex<Vec<HashSet<Url>>>>,
    }

    type RequestedEndpoints = Arc<Mutex<Vec<Url>>>;
    type RequestedNonces = Arc<Mutex<Vec<Option<Vec<Vec<u8>>>>>>;

    impl MockEnclaveEndpointClient {
        fn from_keys(entries: &[(&str, &[u8; 32])]) -> Self {
            let keys = entries
                .iter()
                .map(|(ep, pk)| (endpoint_url(ep), vec![public_key_from_private(pk)]))
                .collect();
            Self { keys, ..Self::default() }
        }

        fn multi_enclave(host_port: &str, private_keys: &[&[u8; 32]]) -> Self {
            let pubs = private_keys.iter().map(|pk| public_key_from_private(pk)).collect();
            Self { keys: HashMap::from([(endpoint_url(host_port), pubs)]), ..Self::default() }
        }
    }

    impl EnclaveEndpointClient for MockEnclaveEndpointClient {
        async fn readyz(&self, endpoint: &Url) -> Result<()> {
            self.requested_readyz.lock().unwrap().push(endpoint.clone());
            if let Some(blocker) = self.block_readyz.get(endpoint) {
                blocker.notified().await;
            }
            if self.fail_readyz.contains(endpoint) {
                return Err(RegistrarError::ProverClient {
                    instance: endpoint.to_string(),
                    source: "readyz unavailable".into(),
                });
            }
            Ok(())
        }

        async fn signer_public_key(&self, endpoint: &Url) -> Result<Vec<Vec<u8>>> {
            self.requested_public_keys.lock().unwrap().push(endpoint.clone());
            self.public_key_requested.notify_one();
            self.keys.get(endpoint).cloned().ok_or_else(|| RegistrarError::ProverClient {
                instance: endpoint.to_string(),
                source: "unreachable".into(),
            })
        }

        async fn signer_attestation(
            &self,
            endpoint: &Url,
            nonces: Option<Vec<Vec<u8>>>,
        ) -> Result<Vec<Vec<u8>>> {
            self.requested_nonces.lock().unwrap().push(nonces);
            if self.fail_attestation.contains(endpoint) {
                return Err(RegistrarError::ProverClient {
                    instance: endpoint.to_string(),
                    source: "attestation unavailable".into(),
                });
            }
            if let Some(atts) = self.attestations.get(endpoint) {
                return Ok(atts.clone());
            }
            let count = self.keys.get(endpoint).map_or(1, |k| k.len());
            Ok(vec![b"mock-attestation".to_vec(); count])
        }

        fn retain_endpoints(&self, endpoints: &HashSet<Url>) {
            self.retained_endpoints.lock().unwrap().push(endpoints.clone());
        }
    }

    type TestDriver =
        RegistrationDriver<Vec<ProverInstance>, MockEnclaveEndpointClient, (), (), MockTxManager>;

    const TEST_MAX_ATTESTATION_AGE: Duration = Duration::from_secs(3300);

    fn endpoint_url(host_port: &str) -> Url {
        Url::parse(&format!("http://{host_port}")).unwrap()
    }

    fn cycle_driver<D: InstanceDiscovery>(
        instances: D,
        signer_client: MockEnclaveEndpointClient,
        cancel: CancellationToken,
    ) -> RegistrationDriver<D, MockEnclaveEndpointClient, (), (), MockTxManager> {
        let signer_manager = Arc::new(
            SignerManager::new(
                (),
                StaticCertManagerResolver(()),
                MockTxManager::default(),
                SignerManagerConfig {
                    registry_address: TEST_REGISTRY_ADDRESS,
                    max_concurrency: DEFAULT_MAX_CONCURRENCY,
                    max_tx_retries: DEFAULT_MAX_TX_RETRIES,
                    tx_retry_delay: Duration::from_secs(DEFAULT_TX_RETRY_DELAY_SECS),
                    max_attestation_age: TEST_MAX_ATTESTATION_AGE,
                    crl_checks_enabled: false,
                },
            )
            .unwrap(),
        );

        RegistrationDriver::new(
            instances,
            signer_client,
            DriverConfig {
                poll_interval: Duration::from_secs(1),
                cancel,
                max_concurrency: DEFAULT_MAX_CONCURRENCY,
                instance_cache_ttl_cycles: INSTANCE_CACHE_TTL_CYCLES,
            },
            signer_manager,
        )
    }

    async fn discover_once(
        driver: &TestDriver,
    ) -> Option<Vec<(ProverInstance, InstanceObservation)>> {
        driver.discover_and_resolve().await.unwrap().map(|(observations, _)| observations)
    }

    #[tokio::test]
    async fn run_cleans_up_orphans_only_after_completed_discovery() {
        for (cycle, expected_reads) in [
            (DiscoveryCycle::Failed, 0),
            (DiscoveryCycle::Cancelled, 0),
            (DiscoveryCycle::Complete, 1),
        ] {
            #[cfg(feature = "metrics")]
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            #[cfg(feature = "metrics")]
            let _guard = metrics::set_default_local_recorder(&recorder);
            let cancel = CancellationToken::new();
            let reads = Arc::new(AtomicUsize::new(0));
            let failed = Arc::new(Notify::new());
            let manager = SignerManager::new(
                counting_registry(Arc::clone(&reads), cancel.clone()),
                StaticCertManagerResolver(CertManagerContractClient::new(
                    Address::ZERO,
                    RootProvider::new_http(endpoint_url(EP1)),
                )),
                MockTxManager::default(),
                SignerManagerConfig {
                    registry_address: TEST_REGISTRY_ADDRESS,
                    max_concurrency: DEFAULT_MAX_CONCURRENCY,
                    max_tx_retries: DEFAULT_MAX_TX_RETRIES,
                    tx_retry_delay: Duration::from_secs(DEFAULT_TX_RETRY_DELAY_SECS),
                    max_attestation_age: TEST_MAX_ATTESTATION_AGE,
                    crl_checks_enabled: false,
                },
            )
            .unwrap();
            let driver = RegistrationDriver::new(
                OneCycleDiscovery { cycle, cancel: cancel.clone(), failed: Arc::clone(&failed) },
                MockEnclaveEndpointClient::default(),
                DriverConfig {
                    poll_interval: Duration::from_secs(30),
                    cancel: cancel.clone(),
                    max_concurrency: DEFAULT_MAX_CONCURRENCY,
                    instance_cache_ttl_cycles: INSTANCE_CACHE_TTL_CYCLES,
                },
                Arc::new(manager),
            );

            let run = driver.run();
            tokio::pin!(run);
            tokio::time::timeout(Duration::from_secs(1), async {
                tokio::select! {
                    biased;
                    result = &mut run => result,
                    () = failed.notified() => {
                        cancel.cancel();
                        run.await
                    }
                }
            })
            .await
            .expect("driver should stop after one cycle")
            .unwrap();
            #[cfg(feature = "metrics")]
            {
                let snapshot = recorder.snapshotter().snapshot().into_vec();
                let stepped = snapshot.iter().any(|(key, _, _, _)| {
                    key.key().name() == "base_registrar.discovered_instances_count"
                });
                assert_eq!(
                    stepped,
                    matches!(cycle, DiscoveryCycle::Complete),
                    "{cycle:?}: reconciler must step only after completed discovery"
                );
            }
            assert_eq!(reads.load(Ordering::SeqCst), expected_reads, "{cycle:?}");
        }
    }

    #[tokio::test]
    async fn task_decisions_cancel_pending_registration() {
        let driver = task_driver(CancellationToken::new(), endpoint_url(EP1));
        let mut tasks = RegistrationTaskSet::default();
        let signer = Address::repeat_byte(1);
        let task_cancel = CancellationToken::new();
        let wait_cancel = task_cancel.clone();
        let (finished, completion) = tokio::sync::oneshot::channel();
        tasks.spawn(signer, "old".into(), task_cancel.clone(), async move {
            wait_cancel.cancelled().await;
            finished.send(()).unwrap();
            Ok(())
        });

        driver.apply_task_decisions(&mut tasks, &[signer], vec![]);

        assert!(task_cancel.is_cancelled(), "cancel decision must cancel the pending task token");
        tokio::time::timeout(Duration::from_secs(1), completion)
            .await
            .expect("pending task must observe the cancel decision before drain")
            .unwrap();
    }

    #[tokio::test]
    async fn task_decisions_spawn_registration_with_shutdown_child_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cancel = CancellationToken::new();
        let driver =
            task_driver(cancel.clone(), endpoint_url(&listener.local_addr().unwrap().to_string()));
        let raw = hex::decode(include_str!("testdata/nitro_attestation.hex").trim()).unwrap();
        let cose = crate::NitroCose::parse_sign1(&raw).unwrap();
        let signer = crate::AttestationPlanner::prepare_registration_plan(&raw).unwrap().signer;
        let mut payload: ciborium::Value =
            ciborium::de::from_reader(cose.payload.as_slice()).unwrap();
        for (key, value) in payload.as_map_mut().unwrap() {
            if key.as_text() == Some("nonce") {
                *value = ciborium::Value::Bytes(
                    driver.signer_manager.attestation_nonce(signer).to_vec(),
                );
            }
        }
        let mut encoded_payload = Vec::new();
        ciborium::ser::into_writer(&payload, &mut encoded_payload).unwrap();
        let envelope = ciborium::Value::Array(vec![
            ciborium::Value::Bytes(vec![0xa1, 0x01, 0x38, 0x22]),
            ciborium::Value::Map(vec![]),
            ciborium::Value::Bytes(encoded_payload),
            ciborium::Value::Bytes(cose.signature),
        ]);
        let mut attestation = Vec::new();
        ciborium::ser::into_writer(&envelope, &mut attestation).unwrap();
        let mut tasks = RegistrationTaskSet::default();

        driver.apply_task_decisions(
            &mut tasks,
            &[],
            vec![RegisterableSigner {
                instance: healthy_prover_instance(EP1),
                signer,
                attestation,
            }],
        );

        // The unsigned nonce edit is sufficient to reach the first revocation read.
        // Keep that RPC unanswered so only shutdown can complete registration.
        let (_connection, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .expect("spawned registration must make a contract read")
            .unwrap();
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), async {
            while tasks.contains(&signer) {
                tasks.reap_finished_tasks();
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("spawned registration must finish on driver shutdown before drain");
    }

    fn task_driver(
        cancel: CancellationToken,
        cert_manager_url: Url,
    ) -> RegistrationDriver<
        Vec<ProverInstance>,
        MockEnclaveEndpointClient,
        MockTEEProverRegistryClient,
        CertManagerContractClient,
        MockTxManager,
    > {
        let fixture = cycle_driver(vec![], MockEnclaveEndpointClient::default(), cancel.clone());
        let manager = SignerManager::new(
            counting_registry(Arc::new(AtomicUsize::new(0)), cancel),
            StaticCertManagerResolver(CertManagerContractClient::new(
                Address::ZERO,
                RootProvider::new_http(cert_manager_url),
            )),
            MockTxManager::default(),
            SignerManagerConfig {
                registry_address: TEST_REGISTRY_ADDRESS,
                max_concurrency: DEFAULT_MAX_CONCURRENCY,
                max_tx_retries: DEFAULT_MAX_TX_RETRIES,
                tx_retry_delay: Duration::from_secs(DEFAULT_TX_RETRY_DELAY_SECS),
                max_attestation_age: Duration::MAX,
                crl_checks_enabled: false,
            },
        )
        .unwrap();
        RegistrationDriver::new(
            fixture.discovery,
            fixture.signer_client,
            fixture.config,
            Arc::new(manager),
        )
    }

    #[tokio::test]
    async fn cancellation_after_reconciliation_skips_task_decisions() {
        let cancel = CancellationToken::new();
        let driver = task_driver(cancel.clone(), endpoint_url(EP1));
        let mut tasks = RegistrationTaskSet::default();
        let old_signer = Address::repeat_byte(1);
        let new_signer = Address::repeat_byte(2);
        // Independent of shutdown so applying the cancel decision remains observable.
        let task_cancel = CancellationToken::new();
        let wait_cancel = task_cancel.clone();
        tasks.spawn(old_signer, "old".into(), task_cancel.clone(), async move {
            wait_cancel.cancelled().await;
            Ok(())
        });
        let instance = healthy_prover_instance(EP1);
        let observation = InstanceObservation::Resolved {
            signers: vec![new_signer],
            registerable: vec![RegisterableSigner {
                instance: instance.clone(),
                signer: new_signer,
                attestation: b"mock-attestation".to_vec(),
            }],
        };
        let resolution = SignerReconciler::new(INSTANCE_CACHE_TTL_CYCLES)
            .step(vec![(instance, observation)], tasks.pending());
        assert_eq!(resolution.cancel, vec![old_signer]);
        assert_eq!(resolution.spawn.len(), 1);
        cancel.cancel();

        driver.apply_task_decisions(&mut tasks, &resolution.cancel, resolution.spawn);

        assert!(!tasks.contains(&new_signer), "shutdown must not spawn a registration task");
        assert!(!task_cancel.is_cancelled(), "shutdown must not apply task cancel decisions");
        tasks.drain().await;
    }

    #[tokio::test]
    async fn discover_and_resolve_propagates_discovery_error_without_endpoint_io() {
        let driver = cycle_driver(
            FailingDiscovery,
            MockEnclaveEndpointClient::default(),
            CancellationToken::new(),
        );

        let result = driver.discover_and_resolve().await;

        assert!(
            matches!(&result, Err(RegistrarError::Discovery(source))
                if source.to_string() == "discovery unavailable"),
            "expected discovery error, got {result:?}"
        );
        assert!(driver.signer_client.requested_readyz.lock().unwrap().is_empty());
        assert!(driver.signer_client.requested_public_keys.lock().unwrap().is_empty());
        assert!(driver.signer_client.requested_nonces.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn observations_resolve_draining_signers_without_registration_io() {
        let mut client =
            MockEnclaveEndpointClient::multi_enclave(EP1, &[&HARDHAT_KEY_0, &HARDHAT_KEY_1]);
        client.fail_attestation.insert(endpoint_url(EP1));
        client.fail_readyz.insert(endpoint_url(EP1));
        let driver = cycle_driver(vec![], client, CancellationToken::new());
        let observations = driver
            .observe_instances(vec![prover_instance(EP1, InstanceHealthStatus::Draining)])
            .await;
        assert!(matches!(
            &observations[..],
            [(_, InstanceObservation::Resolved { signers, registerable })]
            if *signers == vec![
                signer_from_private_key(&HARDHAT_KEY_0),
                signer_from_private_key(&HARDHAT_KEY_1),
            ] && registerable.is_empty()
        ));
        assert!(driver.signer_client.requested_readyz.lock().unwrap().is_empty());
        assert!(driver.signer_client.requested_nonces.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn observations_omit_cancelled_draining_instance() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let driver = cycle_driver(vec![], MockEnclaveEndpointClient::default(), cancel);

        let observations = driver
            .observe_instances(vec![prover_instance(EP1, InstanceHealthStatus::Draining)])
            .await;

        assert!(
            observations.is_empty(),
            "cancelled instance produced observations: {observations:?}"
        );
    }

    #[tokio::test]
    async fn observations_report_readyz_failure() {
        let mut client = MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0)]);
        client.fail_readyz.insert(endpoint_url(EP1));
        let driver = cycle_driver(vec![], client, CancellationToken::new());

        let observations = driver.observe_instances(vec![healthy_prover_instance(EP1)]).await;

        assert!(matches!(&observations[..], [(_, InstanceObservation::Unreachable)]));
        assert!(driver.signer_client.requested_public_keys.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn observations_report_attestation_failure_with_signers() {
        let mut client = MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0)]);
        client.fail_attestation.insert(endpoint_url(EP1));
        let driver = cycle_driver(vec![], client, CancellationToken::new());

        let observations = driver.observe_instances(vec![healthy_prover_instance(EP1)]).await;

        assert!(matches!(
            &observations[..],
            [(_, InstanceObservation::AttestationsUnavailable { signers })]
            if *signers == vec![signer_from_private_key(&HARDHAT_KEY_0)]
        ));
    }

    #[tokio::test]
    async fn observations_report_too_few_attestations_with_signers() {
        let mut client = MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0)]);
        client.attestations.insert(endpoint_url(EP1), vec![]);
        let driver = cycle_driver(vec![], client, CancellationToken::new());

        let observations = driver.observe_instances(vec![healthy_prover_instance(EP1)]).await;

        assert!(matches!(
            &observations[..],
            [(_, InstanceObservation::AttestationsUnavailable { signers })]
            if *signers == vec![signer_from_private_key(&HARDHAT_KEY_0)]
        ));
    }

    #[tokio::test]
    async fn observations_report_too_many_attestations_with_signers() {
        let mut client = MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0)]);
        client.attestations.insert(endpoint_url(EP1), vec![vec![1], vec![2]]);
        let driver = cycle_driver(vec![], client, CancellationToken::new());

        let observations = driver.observe_instances(vec![healthy_prover_instance(EP1)]).await;

        assert!(matches!(
            &observations[..],
            [(_, InstanceObservation::AttestationsUnavailable { signers })]
            if *signers == vec![signer_from_private_key(&HARDHAT_KEY_0)]
        ));
    }

    #[tokio::test]
    async fn observations_report_key_fetch_failure() {
        let driver =
            cycle_driver(vec![], MockEnclaveEndpointClient::default(), CancellationToken::new());

        let observations = driver.observe_instances(vec![healthy_prover_instance(EP1)]).await;

        assert!(matches!(&observations[..], [(_, InstanceObservation::Failed)]));
    }

    #[tokio::test]
    async fn observations_report_address_derivation_failure() {
        let client = MockEnclaveEndpointClient {
            keys: HashMap::from([(endpoint_url(EP1), vec![vec![0]])]),
            ..Default::default()
        };
        let driver = cycle_driver(vec![], client, CancellationToken::new());

        let observations = driver.observe_instances(vec![healthy_prover_instance(EP1)]).await;

        assert!(matches!(&observations[..], [(_, InstanceObservation::Failed)]));
    }

    #[tokio::test]
    async fn discover_and_resolve_includes_all_reachable_when_one_instance_is_unreachable() {
        let unreachable = healthy_prover_instance("10.0.0.4:8000");
        let instances = vec![
            unreachable.clone(),
            healthy_prover_instance(EP1),
            healthy_prover_instance(EP2),
            healthy_prover_instance(EP3),
        ];

        let signer_client = MockEnclaveEndpointClient::from_keys(&[
            (EP1, &HARDHAT_KEY_0),
            (EP2, &HARDHAT_KEY_1),
            (EP3, &HARDHAT_KEY_2),
        ]);

        let driver = cycle_driver(instances, signer_client, CancellationToken::new());

        let observations = discover_once(&driver).await;
        let observations = observations.unwrap();
        assert_eq!(observations.len(), 4);
        assert!(
            observations
                .iter()
                .any(|(instance, observation)| instance.instance_id == unreachable.instance_id
                    && matches!(observation, InstanceObservation::Failed))
        );
        let resolved = observations.iter().filter(|(_, observation)| {
            matches!(
                observation,
                InstanceObservation::Resolved { registerable, .. }
                if registerable.len() == 1
            )
        });
        assert_eq!(resolved.count(), 3);
    }

    #[tokio::test]
    async fn discover_and_resolve_requests_deterministic_nonce_per_signer() {
        let signer_a = signer_from_private_key(&HARDHAT_KEY_0);
        let signer_b = signer_from_private_key(&HARDHAT_KEY_1);
        let signer_client =
            MockEnclaveEndpointClient::multi_enclave(EP1, &[&HARDHAT_KEY_0, &HARDHAT_KEY_1]);
        let requested_nonces = Arc::clone(&signer_client.requested_nonces);

        let driver = cycle_driver(
            vec![healthy_prover_instance(EP1)],
            signer_client,
            CancellationToken::new(),
        );

        let observations = discover_once(&driver).await;

        assert!(matches!(
            &observations.unwrap()[..],
            [(_, InstanceObservation::Resolved { registerable, .. })]
            if registerable.len() == 2
        ));
        let nonce_a = SignerManager::<(), (), MockTxManager>::attestation_nonce_for(
            TEST_REGISTRY_ADDRESS,
            signer_a,
        )
        .to_vec();
        let nonce_b = SignerManager::<(), (), MockTxManager>::attestation_nonce_for(
            TEST_REGISTRY_ADDRESS,
            signer_b,
        )
        .to_vec();
        assert_eq!(*requested_nonces.lock().unwrap(), vec![Some(vec![nonce_a, nonce_b])]);
    }

    #[tokio::test]
    async fn discover_and_resolve_skips_readyz_when_cancelled() {
        let cancel = CancellationToken::new();
        let signer_client = MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0)]);
        let requested_readyz = Arc::clone(&signer_client.requested_readyz);
        let driver =
            cycle_driver(vec![healthy_prover_instance(EP1)], signer_client, cancel.clone());

        cancel.cancel();

        let observations = discover_once(&driver).await;

        assert!(observations.is_none());
        assert!(requested_readyz.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn discover_and_resolve_pipelines_readyz_with_instance_resolution() {
        let cancel = CancellationToken::new();
        let mut signer_client =
            MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0), (EP2, &HARDHAT_KEY_1)]);
        signer_client.block_readyz.insert(endpoint_url(EP1), Arc::new(Notify::new()));
        let public_key_requested = Arc::clone(&signer_client.public_key_requested);
        let driver = cycle_driver(
            vec![healthy_prover_instance(EP1), healthy_prover_instance(EP2)],
            signer_client,
            cancel.clone(),
        );
        let discovery = discover_once(&driver);
        tokio::pin!(discovery);

        tokio::select! {
            resolution = &mut discovery => {
                panic!("discovery completed before cancellation: {resolution:?}");
            }
            result = tokio::time::timeout(Duration::from_secs(1), public_key_requested.notified()) => {
                result.expect("healthy instance should resolve while another readyz probe blocks");
            }
        }

        cancel.cancel();
        let resolution = tokio::time::timeout(Duration::from_secs(1), &mut discovery)
            .await
            .expect("discovery should stop after cancellation");
        assert!(resolution.is_none());
    }

    #[tokio::test]
    async fn discover_and_resolve_skips_instances_that_fail_readyz() {
        let addr_healthy = signer_from_private_key(&HARDHAT_KEY_1);

        let instances = vec![
            prover_instance(EP1, InstanceHealthStatus::Unhealthy),
            healthy_prover_instance(EP2),
        ];

        let mut signer_client =
            MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0), (EP2, &HARDHAT_KEY_1)]);
        signer_client.fail_readyz.insert(endpoint_url(EP1));
        let requested_public_keys = Arc::clone(&signer_client.requested_public_keys);
        let requested_readyz = Arc::clone(&signer_client.requested_readyz);

        let driver = cycle_driver(instances, signer_client, CancellationToken::new());

        let observations = discover_once(&driver).await;
        let observations = observations.unwrap();
        assert_eq!(observations.len(), 2);
        assert!(
            observations
                .iter()
                .any(|(instance, observation)| instance.instance_id == format!("i-{EP1}")
                    && matches!(observation, InstanceObservation::Unreachable))
        );
        assert!(observations.iter().any(|(_, observation)| {
            matches!(
                observation,
                InstanceObservation::Resolved { signers, registerable }
                if *signers == vec![addr_healthy] && registerable.len() == 1
                    && registerable[0].signer == addr_healthy
            )
        }));
        assert_eq!(*requested_public_keys.lock().unwrap(), vec![endpoint_url(EP2)]);
        let mut probed = requested_readyz.lock().unwrap().clone();
        probed.sort();
        assert_eq!(probed, vec![endpoint_url(EP1), endpoint_url(EP2)]);
    }

    #[tokio::test]
    async fn discover_and_resolve_registers_alb_unhealthy_instance_when_readyz_passes() {
        let addr = signer_from_private_key(&HARDHAT_KEY_0);
        let instances = vec![prover_instance(EP1, InstanceHealthStatus::Unhealthy)];
        let signer_client = MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0)]);
        let requested_readyz = Arc::clone(&signer_client.requested_readyz);

        let driver = cycle_driver(instances, signer_client, CancellationToken::new());

        let observations = discover_once(&driver).await;
        assert!(matches!(
            &observations.unwrap()[..],
            [(_, InstanceObservation::Resolved { signers, registerable })]
            if *signers == vec![addr] && registerable.len() == 1
                && registerable[0].signer == addr
        ));
        assert_eq!(*requested_readyz.lock().unwrap(), vec![endpoint_url(EP1)]);
    }

    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn run_spawns_registration_for_registerable_signer() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);
        // The orphan pass's registry read cancels the driver after one cycle.
        let cancel = CancellationToken::new();
        let manager = SignerManager::new(
            counting_registry(Arc::new(AtomicUsize::new(0)), cancel.clone()),
            StaticCertManagerResolver(CertManagerContractClient::new(
                Address::ZERO,
                RootProvider::new_http(endpoint_url(EP1)),
            )),
            MockTxManager::default(),
            SignerManagerConfig {
                registry_address: TEST_REGISTRY_ADDRESS,
                max_concurrency: DEFAULT_MAX_CONCURRENCY,
                max_tx_retries: DEFAULT_MAX_TX_RETRIES,
                tx_retry_delay: Duration::from_secs(DEFAULT_TX_RETRY_DELAY_SECS),
                max_attestation_age: TEST_MAX_ATTESTATION_AGE,
                crl_checks_enabled: false,
            },
        )
        .unwrap();
        let driver = RegistrationDriver::new(
            vec![healthy_prover_instance(EP1)],
            MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0)]),
            DriverConfig {
                poll_interval: Duration::from_secs(30),
                cancel,
                max_concurrency: DEFAULT_MAX_CONCURRENCY,
                instance_cache_ttl_cycles: INSTANCE_CACHE_TTL_CYCLES,
            },
            Arc::new(manager),
        );

        tokio::time::timeout(Duration::from_secs(1), driver.run())
            .await
            .expect("driver should stop after one cycle")
            .unwrap();

        let snapshot = recorder.snapshotter().snapshot().into_vec();
        let spawned = snapshot
            .iter()
            .find(|(key, _, _, _)| key.key().name() == "base_registrar.proof_tasks_spawned")
            .map(|(_, _, _, value)| value);
        assert_eq!(spawned, Some(&metrics_util::debugging::DebugValue::Counter(1)));
    }

    #[tokio::test]
    async fn observations_map_unreachable_draining_instance_without_processing_error() {
        #[cfg(feature = "metrics")]
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        #[cfg(feature = "metrics")]
        let _guard = metrics::set_default_local_recorder(&recorder);
        let driver =
            cycle_driver(vec![], MockEnclaveEndpointClient::default(), CancellationToken::new());

        let observations = driver
            .observe_instances(vec![prover_instance(EP1, InstanceHealthStatus::Draining)])
            .await;

        assert!(matches!(&observations[..], [(_, InstanceObservation::Unreachable)]));
        #[cfg(feature = "metrics")]
        {
            let snapshot = recorder.snapshotter().snapshot().into_vec();
            let processing_errors = snapshot.iter().find(|(key, _, _, _)| {
                key.key().name() == "base_registrar.processing_errors_total"
            });
            assert!(
                processing_errors.is_none(),
                "stopped draining instance must not increment processing_errors_total"
            );
        }
    }

    #[tokio::test]
    async fn observations_report_draining_invalid_public_key_as_failed() {
        let client = MockEnclaveEndpointClient {
            keys: HashMap::from([(endpoint_url(EP1), vec![vec![0]])]),
            ..Default::default()
        };
        let driver = cycle_driver(vec![], client, CancellationToken::new());

        let observations = driver
            .observe_instances(vec![prover_instance(EP1, InstanceHealthStatus::Draining)])
            .await;

        assert!(matches!(&observations[..], [(_, InstanceObservation::Failed)]));
    }

    #[tokio::test]
    async fn discover_and_resolve_retains_only_active_endpoints() {
        let signer_client = MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0)]);
        let retained = Arc::clone(&signer_client.retained_endpoints);
        let driver = cycle_driver(
            DiscoveryResult {
                instances: vec![healthy_prover_instance(EP1)],
                unresolved_instance_ids: vec!["i-missing".into()],
            },
            signer_client,
            CancellationToken::new(),
        );

        let (observations, unresolved) = driver.discover_and_resolve().await.unwrap().unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(unresolved, vec!["i-missing"]);
        assert_eq!(*retained.lock().unwrap(), vec![HashSet::from([endpoint_url(EP1)])]);
    }

    struct PartialThenCancelDiscovery {
        calls: AtomicUsize,
        cancel: CancellationToken,
        result: DiscoveryResult,
    }

    impl InstanceDiscovery for PartialThenCancelDiscovery {
        async fn discover_instances(&self) -> Result<DiscoveryResult> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(self.result.clone())
            } else {
                self.cancel.cancel();
                Ok(DiscoveryResult::default())
            }
        }
    }

    #[tokio::test]
    async fn run_partial_discovery_registers_healthy_and_skips_orphan_cleanup() {
        #[cfg(feature = "metrics")]
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        #[cfg(feature = "metrics")]
        let _guard = metrics::set_default_local_recorder(&recorder);
        let cancel = CancellationToken::new();
        let reads = Arc::new(AtomicUsize::new(0));
        let signer_client = MockEnclaveEndpointClient::from_keys(&[(EP1, &HARDHAT_KEY_0)]);
        let requested_nonces = Arc::clone(&signer_client.requested_nonces);
        let manager = SignerManager::new(
            counting_registry(Arc::clone(&reads), cancel.clone()),
            CertManagerContractClient::new(Address::ZERO, endpoint_url(EP1)),
            MockTxManager::default(),
            SignerManagerConfig {
                registry_address: TEST_REGISTRY_ADDRESS,
                max_concurrency: DEFAULT_MAX_CONCURRENCY,
                max_tx_retries: DEFAULT_MAX_TX_RETRIES,
                tx_retry_delay: Duration::from_secs(DEFAULT_TX_RETRY_DELAY_SECS),
                max_attestation_age: TEST_MAX_ATTESTATION_AGE,
                crl_checks_enabled: false,
            },
        )
        .unwrap();
        let driver = RegistrationDriver::new(
            PartialThenCancelDiscovery {
                calls: AtomicUsize::new(0),
                cancel: cancel.clone(),
                result: DiscoveryResult {
                    instances: vec![healthy_prover_instance(EP1)],
                    unresolved_instance_ids: vec!["i-missing".into()],
                },
            },
            signer_client,
            DriverConfig {
                poll_interval: Duration::from_millis(10),
                cancel,
                max_concurrency: DEFAULT_MAX_CONCURRENCY,
                instance_cache_ttl_cycles: INSTANCE_CACHE_TTL_CYCLES,
            },
            Arc::new(manager),
        );

        tokio::time::timeout(Duration::from_secs(1), driver.run())
            .await
            .expect("driver should stop after second cycle cancels")
            .unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 0, "partial discovery must block orphan cleanup");
        assert_eq!(requested_nonces.lock().unwrap().len(), 1);
        #[cfg(feature = "metrics")]
        {
            let snapshot = recorder.snapshotter().snapshot().into_vec();
            let spawned = snapshot
                .iter()
                .find(|(key, _, _, _)| key.key().name() == "base_registrar.proof_tasks_spawned")
                .map(|(_, _, _, value)| value);
            assert_eq!(spawned, Some(&metrics_util::debugging::DebugValue::Counter(1)));
        }
    }
}
