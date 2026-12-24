//! Service lifecycle for the prover registrar.

use std::{
    fmt,
    net::SocketAddr,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::Address;
use alloy_provider::{Provider, ProviderLayer, RootProvider};
use async_trait::async_trait;
use base_balance_monitor::BalanceMonitorLayer;
use base_cli_utils::RuntimeManager;
use base_health::{BoundHealthServer, HealthServer};
use base_proof_contracts::{
    CertManagerContractClient, NitroValidatorClient, NitroValidatorContractClient,
    TEEProverRegistryClient, TEEProverRegistryContractClient,
};
use base_proof_rpc::L1Client;
use base_tx_manager::{BaseTxMetrics, SignerConfig, SimpleTxManager, TxManagerConfig};
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use url::Url;

use crate::{
    AwsTargetGroupDiscovery, CertManagerResolver, DriverConfig, ProverClient, RegistrarError,
    RegistrarMetrics, RegistrationDriver, Result, SignerManager, SignerManagerConfig,
};

/// TCP/TLS connection timeout for AWS ELB/EC2 discovery calls.
const AWS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Per-attempt timeout for a single AWS SDK request.
const AWS_OPERATION_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
/// Total timeout (including retries) for an AWS SDK discovery operation.
const AWS_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum time to drain worker tasks on shutdown (15s + 5s health finalize fits inside
/// Kubernetes's default 30s `terminationGracePeriodSeconds`, matching `base-prover-service`).
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum time to wait for the health HTTP server to finish shutting down.
const SHUTDOWN_FINALIZE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum time to wait for an aborted task handle to unwind.
const ABORT_JOIN_TIMEOUT: Duration = Duration::from_millis(250);

/// Configuration needed to run the registrar service.
pub struct RegistrarConfig {
    /// L1 Ethereum RPC endpoint.
    pub l1_rpc_url: Url,
    /// `TEEProverRegistry` contract address on L1.
    pub tee_prover_registry_address: Address,
    /// AWS ALB target group ARN for prover instance discovery.
    pub target_group_arn: String,
    /// AWS region.
    pub aws_region: String,
    /// JSON-RPC port to poll on each prover instance.
    pub prover_port: u16,
    /// L1 transaction signer.
    pub signing: SignerConfig,
    /// Transaction manager configuration.
    pub tx_manager_config: TxManagerConfig,
    /// Maximum accepted attestation age.
    pub max_attestation_age: Duration,
    /// Interval between discovery and registration poll cycles.
    pub poll_interval: Duration,
    /// Timeout for JSON-RPC calls to prover instances.
    pub prover_timeout: Duration,
    /// Maximum number of instances to process concurrently.
    pub max_concurrency: usize,
    /// Discovery cycles to preserve last-known active signers for missing instances.
    pub instance_cache_ttl_cycles: u32,
    /// Maximum number of transaction submission retries for transient errors.
    pub max_tx_retries: u32,
    /// Initial delay between transaction submission retries.
    pub tx_retry_delay: Duration,
    /// Optional Nitro verifier address enabling fail-closed CRL checks; absent disables AWS checks.
    pub crl_nitro_verifier_address: Option<Address>,
    /// Health server bind address.
    pub health_addr: SocketAddr,
    /// Logging configuration.
    pub log_config: base_cli_utils::LogConfig,
    /// Metrics configuration.
    pub metrics_config: base_cli_utils::MetricsConfig,
}

impl fmt::Debug for RegistrarConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistrarConfig")
            .field("l1_rpc_url", &self.l1_rpc_url.origin().unicode_serialization())
            .field("tee_prover_registry_address", &self.tee_prover_registry_address)
            .field("target_group_arn", &self.target_group_arn)
            .field("aws_region", &self.aws_region)
            .field("prover_port", &self.prover_port)
            .field("signing", &self.signing)
            .field("tx_manager_config", &self.tx_manager_config)
            .field("max_attestation_age", &self.max_attestation_age)
            .field("poll_interval", &self.poll_interval)
            .field("prover_timeout", &self.prover_timeout)
            .field("max_concurrency", &self.max_concurrency)
            .field("instance_cache_ttl_cycles", &self.instance_cache_ttl_cycles)
            .field("max_tx_retries", &self.max_tx_retries)
            .field("tx_retry_delay", &self.tx_retry_delay)
            .field("crl_nitro_verifier_address", &self.crl_nitro_verifier_address)
            .field("health_addr", &self.health_addr)
            .field("log_config", &self.log_config)
            .field("metrics_config", &self.metrics_config)
            .finish()
    }
}

impl RegistrarConfig {
    /// Runs the full registrar service lifecycle.
    ///
    /// # Errors
    ///
    /// Returns an error if service initialization fails, the health server
    /// fails to bind or exits unexpectedly, the registration driver exits
    /// unexpectedly or with an error, or graceful shutdown times out.
    pub async fn run(self) -> Result<()> {
        let _ = rustls::crypto::ring::default_provider().install_default();

        info!(version = env!("CARGO_PKG_VERSION"), "Registrar starting");

        self.metrics_config
            .init_with(|| {
                base_cli_utils::register_version_metrics!();
            })
            .map_err(|e| {
                RegistrarError::Service(format!("failed to install Prometheus recorder: {e}"))
            })?;

        let cancel = CancellationToken::new();
        let _cancel_guard = cancel.clone().drop_guard();
        let signal_handle = RuntimeManager::install_signal_handler(cancel.clone());
        let run_result = self.run_with_cancel(cancel).await;

        signal_handle.abort();
        match signal_handle.await {
            Ok(()) => {}
            Err(e) if e.is_cancelled() => {}
            Err(e) => warn!(error = %e, "Signal handler task panicked"),
        }

        run_result
    }

    async fn run_with_cancel(self, cancel: CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let bound_health = HealthServer::bind(self.health_addr)
            .await
            .map_err(|e| RegistrarError::Service(format!("{e:#}")))?;
        self.run_with_health(bound_health, cancel).await
    }

    fn spawn_health_server(
        bound_health: BoundHealthServer,
        ready: Arc<AtomicBool>,
        health_cancel: CancellationToken,
    ) -> JoinHandle<Result<()>> {
        tokio::spawn(async move {
            bound_health
                .serve(ready, health_cancel)
                .await
                .map_err(|e| RegistrarError::Service(format!("health server failed: {e:#}")))
        })
    }

    async fn run_with_health(
        self,
        bound_health: BoundHealthServer,
        cancel: CancellationToken,
    ) -> Result<()> {
        let _cancel_guard = cancel.clone().drop_guard();
        let ready = Arc::new(AtomicBool::new(false));
        let health_cancel = CancellationToken::new();
        let _health_cancel_guard = health_cancel.clone().drop_guard();

        let mut health_handle =
            Self::spawn_health_server(bound_health, Arc::clone(&ready), health_cancel.clone());

        let startup = tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(None),
            result = &mut health_handle => {
                cancel.cancel();
                let err = Self::unexpected_health_exit(result);
                warn!(error = %err, "Health server exited unexpectedly during startup");
                return Err(err);
            }
            result = self.init_components(&cancel) => result.map(Some),
        };

        let (driver, tx_manager, balance_monitor) = match startup {
            Ok(Some(initialized)) if !cancel.is_cancelled() => initialized,
            Ok(maybe_initialized) => {
                info!("Shutdown signal received during startup, aborting initialization");
                if let Some((_, tx_manager, _)) = maybe_initialized {
                    tx_manager.close();
                }
                let res = Self::shutdown_health(&health_cancel, health_handle).await;
                info!("Service stopped");
                return res;
            }
            Err(err) => {
                cancel.cancel();
                let _ = Self::shutdown_health(&health_cancel, health_handle).await;
                return Err(err);
            }
        };

        let balance_monitor_handle = balance_monitor.map(|(account_address, l1_provider)| {
            Self::spawn_balance_monitor(account_address, l1_provider, cancel.clone())
        });
        let driver_handle = tokio::spawn(async move { driver.run().await });
        if !cancel.is_cancelled() {
            ready.store(true, Ordering::SeqCst);
            RegistrarMetrics::up().set(1.0);
            info!("Registrar service is ready");
        }

        Self::run_until_shutdown(
            &cancel,
            &ready,
            &health_cancel,
            health_handle,
            driver_handle,
            balance_monitor_handle,
            move || tx_manager.close(),
        )
        .await
    }

    async fn init_components(
        self,
        cancel: &CancellationToken,
    ) -> Result<(
        RegistrationDriver<
            AwsTargetGroupDiscovery,
            ProverClient,
            TEEProverRegistryContractClient,
            CertManagerContractClient,
            SimpleTxManager<RootProvider>,
        >,
        SimpleTxManager<RootProvider>,
        Option<(Address, RootProvider)>,
    )> {
        let network_timeout = self.tx_manager_config.network_timeout;
        let l1_provider = L1Client::build_provider(self.l1_rpc_url.clone(), network_timeout, false)
            .map_err(|e| RegistrarError::Service(format!("failed to build L1 HTTP client: {e}")))?;
        let account_address = self.signing.address();
        let l1_chain_id = l1_provider
            .get_chain_id()
            .await
            .map_err(|e| RegistrarError::Service(format!("failed to fetch L1 chain ID: {e}")))?;
        info!(chain_id = l1_chain_id, "discovered L1 chain ID from provider");
        let tx_manager = SimpleTxManager::new(
            l1_provider.clone(),
            self.signing,
            self.tx_manager_config,
            l1_chain_id,
            Arc::new(BaseTxMetrics::new("registrar")),
        )
        .await?;

        let aws_config = Self::aws_config_loader(self.aws_region).load().await;
        let discovery =
            AwsTargetGroupDiscovery::new(&aws_config, self.target_group_arn, self.prover_port);

        let registry = TEEProverRegistryContractClient::from_provider(
            self.tee_prover_registry_address,
            l1_provider.clone(),
        );
        let resolver = RegistryCertManagerResolver::new(l1_provider.clone());
        // Fail startup on a misconfigured registry before serving readiness.
        resolver.resolve(&registry).await?;

        let signer_manager = Arc::new(SignerManager::new(
            registry,
            resolver,
            tx_manager.clone(),
            SignerManagerConfig {
                registry_address: self.tee_prover_registry_address,
                max_concurrency: self.max_concurrency,
                max_tx_retries: self.max_tx_retries,
                tx_retry_delay: self.tx_retry_delay,
                max_attestation_age: self.max_attestation_age,
                crl_checks_enabled: self.crl_nitro_verifier_address.is_some(),
            },
        )?);
        let driver = RegistrationDriver::new(
            discovery,
            ProverClient::new(self.prover_timeout),
            DriverConfig {
                poll_interval: self.poll_interval,
                cancel: cancel.clone(),
                max_concurrency: self.max_concurrency,
                instance_cache_ttl_cycles: self.instance_cache_ttl_cycles,
            },
            signer_manager,
        );
        let balance_monitor = self.metrics_config.enabled.then_some((account_address, l1_provider));
        Ok((driver, tx_manager, balance_monitor))
    }

    fn aws_config_loader(region: String) -> aws_config::ConfigLoader {
        aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region))
            .timeout_config(
                aws_config::timeout::TimeoutConfig::builder()
                    .connect_timeout(AWS_CONNECT_TIMEOUT)
                    .operation_attempt_timeout(AWS_OPERATION_ATTEMPT_TIMEOUT)
                    .operation_timeout(AWS_OPERATION_TIMEOUT)
                    .build(),
            )
    }

    async fn abort_bounded<T>(handle: JoinHandle<T>) {
        handle.abort();
        let _ = tokio::time::timeout(ABORT_JOIN_TIMEOUT, handle).await;
    }

    async fn shutdown_health(
        health_cancel: &CancellationToken,
        mut health_handle: JoinHandle<Result<()>>,
    ) -> Result<()> {
        health_cancel.cancel();
        match tokio::time::timeout(SHUTDOWN_FINALIZE_TIMEOUT, &mut health_handle).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(err))) => {
                warn!(error = %err, "Health server error during shutdown");
                Err(err)
            }
            Ok(Err(err)) => {
                warn!(error = %err, "Health server task panicked during shutdown");
                Err(RegistrarError::Service(format!("health server task panicked: {err}")))
            }
            Err(_) => {
                warn!(
                    timeout = ?SHUTDOWN_FINALIZE_TIMEOUT,
                    "Timed out shutting down health server"
                );
                Self::abort_bounded(health_handle).await;
                Err(RegistrarError::Service(format!(
                    "timed out after {SHUTDOWN_FINALIZE_TIMEOUT:?} shutting down health server"
                )))
            }
        }
    }

    fn unexpected_health_exit(
        result: std::result::Result<Result<()>, JoinError>,
    ) -> RegistrarError {
        match result {
            Ok(Ok(())) => RegistrarError::Service("health server exited unexpectedly".into()),
            Ok(Err(err)) => err,
            Err(err) => RegistrarError::Service(format!("health server task panicked: {err}")),
        }
    }

    fn driver_exit_result(result: std::result::Result<Result<()>, JoinError>) -> Result<()> {
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                error!(error = %err, "Registration driver exited with error");
                Err(err)
            }
            Err(err) => {
                error!(error = %err, "Registration driver task exited abnormally");
                Err(RegistrarError::Service(format!(
                    "registration driver task exited abnormally: {err}"
                )))
            }
        }
    }

    async fn drain_workers(
        mut driver_handle: Option<JoinHandle<Result<()>>>,
        mut balance_monitor_handle: Option<JoinHandle<()>>,
    ) -> Result<()> {
        let mut driver_result = None;
        let mut monitor_result = None;

        let timed_out = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            tokio::join!(
                async {
                    if let Some(handle) = driver_handle.as_mut() {
                        driver_result = Some(handle.await);
                    }
                },
                async {
                    if let Some(handle) = balance_monitor_handle.as_mut() {
                        monitor_result = Some(handle.await);
                    }
                },
            );
        })
        .await
        .is_err();

        let driver_done = driver_handle.is_none() || driver_result.is_some();
        let balance_monitor_done = balance_monitor_handle.is_none() || monitor_result.is_some();

        let mut outcome = driver_result.map_or(Ok(()), Self::driver_exit_result);
        if let Some(Err(err)) = monitor_result {
            warn!(error = %err, "Balance monitor task panicked");
            outcome = outcome
                .and(Err(RegistrarError::Service(format!("balance monitor task panicked: {err}"))));
        }

        if timed_out {
            warn!(
                timeout = ?SHUTDOWN_DRAIN_TIMEOUT,
                driver_done,
                balance_monitor_done,
                "Timed out draining registrar tasks"
            );
            if !driver_done && let Some(handle) = driver_handle {
                Self::abort_bounded(handle).await;
            }
            if !balance_monitor_done && let Some(handle) = balance_monitor_handle {
                Self::abort_bounded(handle).await;
            }
            outcome = outcome.and(Err(RegistrarError::Service(format!(
                "timed out after {SHUTDOWN_DRAIN_TIMEOUT:?} draining registrar tasks"
            ))));
        }

        outcome
    }

    async fn run_until_shutdown(
        cancel: &CancellationToken,
        ready: &AtomicBool,
        health_cancel: &CancellationToken,
        mut health_handle: JoinHandle<Result<()>>,
        mut driver_handle: JoinHandle<Result<()>>,
        balance_monitor_handle: Option<JoinHandle<()>>,
        close_tx_manager: impl FnOnce(),
    ) -> Result<()> {
        let (mut outcome, health_handle, driver_handle) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("Shutdown requested, stopping registrar...");
                (Ok(()), Some(health_handle), Some(driver_handle))
            }
            result = &mut health_handle => {
                cancel.cancel();
                let err = Self::unexpected_health_exit(result);
                warn!(error = %err, "Health server exited unexpectedly, stopping registrar...");
                (Err(err), None, Some(driver_handle))
            }
            result = &mut driver_handle => {
                match result {
                    Ok(Ok(())) if cancel.is_cancelled() => {
                        info!("Shutdown requested, stopping registrar...");
                        (Ok(()), Some(health_handle), None)
                    }
                    Ok(Ok(())) => {
                        cancel.cancel();
                        let err = RegistrarError::Service(
                            "registration driver exited unexpectedly".into(),
                        );
                        warn!(
                            error = %err,
                            "Registration driver exited unexpectedly, stopping registrar..."
                        );
                        (Err(err), Some(health_handle), None)
                    }
                    other => {
                        cancel.cancel();
                        (Self::driver_exit_result(other), Some(health_handle), None)
                    }
                }
            }
        };

        ready.store(false, Ordering::SeqCst);
        RegistrarMetrics::up().set(0.0);
        // Unblock any in-flight `tx_manager.send()` / receipt poll before joining the driver.
        close_tx_manager();

        let drain_outcome = Self::drain_workers(driver_handle, balance_monitor_handle).await;
        outcome = outcome.and(drain_outcome);

        if let Some(health_handle) = health_handle {
            let finalize_outcome = Self::shutdown_health(health_cancel, health_handle).await;
            outcome = outcome.and(finalize_outcome);
        }

        info!("Service stopped");
        outcome
    }

    fn spawn_balance_monitor(
        account_address: Address,
        l1_provider: RootProvider,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let (layer, mut account_balance_rx) = BalanceMonitorLayer::new(
            account_address,
            cancel,
            BalanceMonitorLayer::DEFAULT_POLL_INTERVAL,
        );
        // `layer()` spawns the polling task and returns the provider unchanged.
        let _ = layer.layer(l1_provider);
        info!(addr = %account_address, "Balance monitor started");
        tokio::spawn(async move {
            while account_balance_rx.changed().await.is_ok() {
                RegistrarMetrics::account_balance_wei()
                    .set(f64::from(*account_balance_rx.borrow_and_update()));
            }
        })
    }
}

/// Resolves the active certificate manager through the registry proxy.
///
/// Every resolved client shares one L1 provider, so repeated resolution reuses its connection
/// pool. `RootProvider`'s `Debug` output does not include the RPC URL.
///
/// Logs the first resolved address and every later change, so operators can confirm that a live
/// registry or validator upgrade took effect.
#[derive(Debug)]
pub struct RegistryCertManagerResolver {
    provider: RootProvider,
    last_resolved: Mutex<Option<Address>>,
}

impl RegistryCertManagerResolver {
    /// Creates a resolver that reads and binds contracts through `provider`.
    pub const fn new(provider: RootProvider) -> Self {
        Self { provider, last_resolved: Mutex::new(None) }
    }
}

#[async_trait]
impl CertManagerResolver<CertManagerContractClient> for RegistryCertManagerResolver {
    async fn resolve(
        &self,
        registry: &dyn TEEProverRegistryClient,
    ) -> Result<CertManagerContractClient> {
        let validator = registry.nitro_validator().await?;
        if validator.is_zero() {
            return Err(RegistrarError::Service(
                "TEEProverRegistry returned a zero NitroValidator address".into(),
            ));
        }
        let manager = NitroValidatorContractClient::new(validator, self.provider.clone())
            .cert_manager()
            .await?;
        if manager.is_zero() {
            return Err(RegistrarError::Service(
                "NitroValidator returned a zero CertManager address".into(),
            ));
        }
        let previous =
            self.last_resolved.lock().unwrap_or_else(PoisonError::into_inner).replace(manager);
        match previous {
            None => {
                info!(cert_manager = %manager, nitro_validator = %validator, "resolved CertManager");
            }
            Some(previous) if previous != manager => {
                info!(
                    previous = %previous,
                    cert_manager = %manager,
                    nitro_validator = %validator,
                    "CertManager binding changed"
                );
            }
            Some(_) => {}
        }
        Ok(CertManagerContractClient::new(manager, self.provider.clone()))
    }
}

#[cfg(test)]
mod tests {
    //! `FixedValidatorRegistry` is hand-rolled because `TEEProverRegistryClient` is an external
    //! trait without an automock.

    use std::fmt::Debug;

    use alloy_primitives::{B256, Bytes};
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use alloy_sol_types::SolValue;
    use base_proof_contracts::{CertManagerClient, ContractError};
    use tracing::{
        Event, Subscriber,
        field::{Field, Visit},
    };
    use tracing_subscriber::{Layer, layer::Context, prelude::*};

    use super::*;
    use crate::test_utils::TEST_REGISTRY_ADDRESS;

    #[derive(Debug)]
    struct FixedValidatorRegistry(Address);

    #[async_trait]
    impl TEEProverRegistryClient for FixedValidatorRegistry {
        fn address(&self) -> Address {
            TEST_REGISTRY_ADDRESS
        }

        async fn nitro_validator(&self) -> std::result::Result<Address, ContractError> {
            Ok(self.0)
        }

        async fn is_valid_signer(&self, _: Address) -> std::result::Result<bool, ContractError> {
            unreachable!("resolver only reads the validator")
        }

        async fn is_registered_signer(
            &self,
            _: Address,
        ) -> std::result::Result<bool, ContractError> {
            unreachable!("resolver only reads the validator")
        }

        async fn signer_image_hash(&self, _: Address) -> std::result::Result<B256, ContractError> {
            unreachable!("resolver only reads the validator")
        }

        async fn get_registered_signers(&self) -> std::result::Result<Vec<Address>, ContractError> {
            unreachable!("resolver only reads the validator")
        }
    }

    fn mocked_resolver(asserter: &Asserter) -> RegistryCertManagerResolver {
        RegistryCertManagerResolver::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .connect_mocked_client(asserter.clone()),
        )
    }

    #[tokio::test]
    async fn resolver_binds_cert_manager_reported_by_current_validator() {
        let asserter = Asserter::new();
        let manager = Address::repeat_byte(0x55);
        asserter.push_success(&Bytes::from(manager.abi_encode()));

        let client = mocked_resolver(&asserter)
            .resolve(&FixedValidatorRegistry(Address::repeat_byte(0x33)))
            .await
            .unwrap();

        assert_eq!(client.address(), manager);
    }

    /// Records the `cert_manager` field of every event that has one.
    struct CertManagerFieldCapture(Arc<Mutex<Vec<String>>>);

    impl Visit for CertManagerFieldCapture {
        fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
            if field.name() == "cert_manager" {
                self.0.lock().unwrap().push(format!("{value:?}"));
            }
        }
    }

    impl<S: Subscriber> Layer<S> for CertManagerFieldCapture {
        fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
            event.record(&mut Self(Arc::clone(&self.0)));
        }
    }

    #[tokio::test]
    async fn resolver_logs_first_binding_and_each_change() {
        let logged = Arc::new(Mutex::new(Vec::new()));
        // Two dispatchers prevent parallel tests from caching this callsite as disabled.
        let _other_dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(CertManagerFieldCapture(Arc::clone(&logged))),
        );
        let asserter = Asserter::new();
        let resolver = mocked_resolver(&asserter);
        let registry = FixedValidatorRegistry(Address::repeat_byte(0x33));
        let (first, second) = (Address::repeat_byte(0x55), Address::repeat_byte(0x66));

        for manager in [first, first, second, second] {
            asserter.push_success(&Bytes::from(manager.abi_encode()));
            resolver.resolve(&registry).await.unwrap();
        }

        assert_eq!(*logged.lock().unwrap(), [first.to_string(), second.to_string()]);
    }

    #[tokio::test]
    async fn resolver_rejects_zero_validator_without_reading_cert_manager() {
        let asserter = Asserter::new();

        let result =
            mocked_resolver(&asserter).resolve(&FixedValidatorRegistry(Address::ZERO)).await;

        assert!(
            matches!(&result, Err(RegistrarError::Service(message)) if message.contains("zero NitroValidator")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn resolver_rejects_zero_cert_manager() {
        let asserter = Asserter::new();
        asserter.push_success(&Bytes::from(Address::ZERO.abi_encode()));

        let result = mocked_resolver(&asserter)
            .resolve(&FixedValidatorRegistry(Address::repeat_byte(0x33)))
            .await;

        assert!(
            matches!(&result, Err(RegistrarError::Service(message)) if message.contains("zero CertManager")),
            "{result:?}"
        );
    }

    async fn spawn_test_health_server(
        ready: &Arc<AtomicBool>,
        health_cancel: &CancellationToken,
    ) -> (SocketAddr, JoinHandle<Result<()>>) {
        let bound = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = bound.local_addr();
        let handle =
            RegistrarConfig::spawn_health_server(bound, Arc::clone(ready), health_cancel.clone());
        (addr, handle)
    }

    fn test_config(
        l1_rpc_url: Url,
        health_addr: SocketAddr,
        network_timeout: Duration,
    ) -> RegistrarConfig {
        let tx_manager_config = TxManagerConfig { network_timeout, ..TxManagerConfig::default() };
        RegistrarConfig {
            l1_rpc_url,
            tee_prover_registry_address: TEST_REGISTRY_ADDRESS,
            target_group_arn: "arn:aws:elasticloadbalancing:us-east-1:123:targetgroup/test/abc"
                .to_string(),
            aws_region: "us-east-1".to_string(),
            prover_port: 8000,
            signing: SignerConfig::local(
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"
                    .parse()
                    .unwrap(),
            ),
            tx_manager_config,
            max_attestation_age: Duration::from_secs(1),
            poll_interval: Duration::from_secs(1),
            prover_timeout: Duration::from_secs(1),
            max_concurrency: 1,
            instance_cache_ttl_cycles: crate::INSTANCE_CACHE_TTL_CYCLES,
            max_tx_retries: 1,
            tx_retry_delay: Duration::from_secs(1),
            crl_nitro_verifier_address: None,
            health_addr,
            log_config: base_cli_utils::LogConfig::default(),
            metrics_config: base_cli_utils::MetricsConfig::default(),
        }
    }

    #[test]
    fn debug_redacts_l1_rpc_url_path() {
        let api_key = "SECRET_KEY";
        let config = test_config(
            Url::parse(&format!("https://mainnet.infura.io/v3/{api_key}")).unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            Duration::from_secs(1),
        );

        let debug = format!("{config:?}");

        assert!(!debug.contains(api_key), "L1 RPC URL path must not appear in Debug output");
        assert!(debug.contains("mainnet.infura.io"), "L1 RPC host should still be visible");
    }

    #[test]
    fn resolver_debug_redacts_l1_rpc_url() {
        let api_key = "SECRET_KEY";
        let url = Url::parse(&format!("https://mainnet.infura.io/v3/{api_key}")).unwrap();
        let resolver = RegistryCertManagerResolver::new(RootProvider::new_http(url));

        let debug = format!("{resolver:?}");

        assert!(!debug.contains(api_key), "L1 RPC URL path must not appear in Debug output");
    }

    #[tokio::test]
    async fn shared_l1_provider_times_out_and_redacts_secrets_on_silent_endpoint() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url: Url = format!("http://user:pass@{addr}/v3/SECRET_KEY?token=abc").parse().unwrap();
        let timeout = Duration::from_millis(100);
        let provider = L1Client::build_provider(url, timeout, false).unwrap();
        let client =
            TEEProverRegistryContractClient::from_provider(TEST_REGISTRY_ADDRESS, provider);

        let err = tokio::time::timeout(Duration::from_secs(2), client.nitro_validator())
            .await
            .expect("contract call must time out instead of hanging")
            .unwrap_err();
        assert!(err.is_transient(), "expected transient timeout error, got {err:?}");
        let display = err.to_string();
        let debug = format!("{err:?}");
        for secret in ["user", "pass", "SECRET_KEY", "token=abc"] {
            assert!(!display.contains(secret), "leaked {secret} in Display: {display}");
            assert!(!debug.contains(secret), "leaked {secret} in Debug: {debug}");
        }
    }

    #[tokio::test]
    async fn aws_config_loader_applies_region_and_timeouts() {
        let sdk_config = RegistrarConfig::aws_config_loader("us-west-2".to_string())
            .no_credentials()
            .load()
            .await;

        assert_eq!(sdk_config.region().map(|r| r.as_ref()), Some("us-west-2"));
        let timeouts = sdk_config.timeout_config().expect("AWS timeout config must be set");
        assert_eq!(timeouts.connect_timeout(), Some(AWS_CONNECT_TIMEOUT));
        assert_eq!(timeouts.operation_attempt_timeout(), Some(AWS_OPERATION_ATTEMPT_TIMEOUT));
        assert_eq!(timeouts.operation_timeout(), Some(AWS_OPERATION_TIMEOUT));
    }

    #[tokio::test]
    async fn run_with_cancel_returns_immediately_when_already_cancelled() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let health_addr = occupied.local_addr().unwrap();
        let config = test_config(
            Url::parse("http://127.0.0.1:1").unwrap(),
            health_addr,
            Duration::from_secs(30),
        );
        let cancel = CancellationToken::new();
        cancel.cancel();

        let result = config.run_with_cancel(cancel).await;
        assert!(
            result.is_ok(),
            "pre-cancelled run should exit cleanly without binding, got {result:?}"
        );
    }

    #[tokio::test]
    async fn run_fails_immediately_when_health_port_is_in_use() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let health_addr = occupied.local_addr().unwrap();
        let l1_url = Url::parse("http://127.0.0.1:1").unwrap();
        let config = test_config(l1_url, health_addr, Duration::from_secs(30));

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            config.run_with_cancel(CancellationToken::new()),
        )
        .await
        .expect("health bind error must fail immediately")
        .unwrap_err();
        assert!(
            matches!(
                err,
                RegistrarError::Service(ref msg)
                    if msg.contains(&format!("failed to bind health server on {health_addr}: "))
            ),
            "expected health server bind error with OS cause, got {err:?}"
        );
    }

    #[tokio::test]
    async fn run_cleans_up_health_server_on_early_startup_failure() {
        let silent_l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let l1_url: Url =
            format!("http://user:pass@{}/v3/SECRET_KEY?token=abc", silent_l1.local_addr().unwrap())
                .parse()
                .unwrap();
        let bound = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let health_addr = bound.local_addr();
        let config = test_config(l1_url, health_addr, Duration::from_millis(50));

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            config.run_with_health(bound, CancellationToken::new()),
        )
        .await
        .expect("startup timeout should return promptly")
        .unwrap_err();
        assert!(
            matches!(err, RegistrarError::Service(ref msg) if msg.contains("L1 chain ID")),
            "expected L1 chain ID error, got {err:?}"
        );
        let display = err.to_string();
        for secret in ["user", "pass", "SECRET_KEY", "token=abc"] {
            assert!(!display.contains(secret), "startup error leaked {secret}: {display}");
        }
        let rebound = tokio::net::TcpListener::bind(health_addr).await;
        assert!(rebound.is_ok(), "health server leaked after startup failure: {rebound:?}");
    }

    #[tokio::test]
    async fn startup_aborts_promptly_on_cancellation() {
        let silent_l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let l1_url: Url = format!("http://{}", silent_l1.local_addr().unwrap()).parse().unwrap();
        let bound = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let health_addr = bound.local_addr();
        let config = test_config(l1_url, health_addr, Duration::from_secs(30));
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_trigger.cancel();
        });

        let result =
            tokio::time::timeout(Duration::from_secs(2), config.run_with_health(bound, cancel))
                .await
                .expect("startup must abort promptly when cancelled");
        assert!(result.is_ok(), "cancelled startup should exit cleanly, got {result:?}");
        let rebound = tokio::net::TcpListener::bind(health_addr).await;
        assert!(rebound.is_ok(), "health server leaked after cancelled startup: {rebound:?}");
    }

    #[tokio::test]
    async fn run_until_shutdown_marks_unready_and_closes_tx_manager_before_driver_drains() {
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = Arc::new(AtomicBool::new(true));
        let tx_closed = Arc::new(AtomicBool::new(false));
        let tx_closed_notify = Arc::new(tokio::sync::Notify::new());
        let allow_driver_exit = Arc::new(tokio::sync::Notify::new());
        let driver_drained = Arc::new(AtomicBool::new(false));

        let (health_addr, health_handle) = spawn_test_health_server(&ready, &health_cancel).await;

        let driver_handle = tokio::spawn({
            let allow_driver_exit = Arc::clone(&allow_driver_exit);
            let driver_drained = Arc::clone(&driver_drained);
            async move {
                allow_driver_exit.notified().await;
                driver_drained.store(true, Ordering::SeqCst);
                Ok(())
            }
        });

        let monitor_stopped = Arc::new(AtomicBool::new(false));
        let balance_monitor_handle = tokio::spawn({
            let cancel = cancel.clone();
            let monitor_stopped = Arc::clone(&monitor_stopped);
            async move {
                cancel.cancelled().await;
                monitor_stopped.store(true, Ordering::SeqCst);
            }
        });

        assert_eq!(
            reqwest::get(format!("http://{health_addr}/readyz")).await.unwrap().status(),
            200
        );
        assert_eq!(
            reqwest::get(format!("http://{health_addr}/healthz")).await.unwrap().status(),
            200
        );

        let shutdown_task = tokio::spawn({
            let cancel = cancel.clone();
            let health_cancel = health_cancel.clone();
            let ready = Arc::clone(&ready);
            let tx_closed = Arc::clone(&tx_closed);
            let tx_closed_notify = Arc::clone(&tx_closed_notify);
            async move {
                RegistrarConfig::run_until_shutdown(
                    &cancel,
                    &ready,
                    &health_cancel,
                    health_handle,
                    driver_handle,
                    Some(balance_monitor_handle),
                    move || {
                        tx_closed.store(true, Ordering::SeqCst);
                        tx_closed_notify.notify_one();
                    },
                )
                .await
            }
        });

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), tx_closed_notify.notified())
            .await
            .expect("tx manager must be closed immediately on shutdown");
        assert!(
            !ready.load(Ordering::SeqCst),
            "readiness must flip false before the driver finishes draining"
        );
        assert!(tx_closed.load(Ordering::SeqCst));
        assert!(!driver_drained.load(Ordering::SeqCst));

        // Health server stays alive during drain so /readyz serves 503 and /healthz stays 200.
        assert_eq!(
            reqwest::get(format!("http://{health_addr}/readyz")).await.unwrap().status(),
            503
        );
        assert_eq!(
            reqwest::get(format!("http://{health_addr}/healthz")).await.unwrap().status(),
            200
        );

        allow_driver_exit.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(2), shutdown_task)
            .await
            .expect("shutdown should finish once driver drains")
            .unwrap();
        assert!(result.is_ok(), "clean cancellation should return Ok, got {result:?}");
        assert!(driver_drained.load(Ordering::SeqCst));
        assert!(monitor_stopped.load(Ordering::SeqCst));
        let rebound = tokio::net::TcpListener::bind(health_addr).await;
        assert!(rebound.is_ok(), "health server leaked after shutdown: {rebound:?}");
    }

    #[tokio::test]
    async fn run_until_shutdown_fails_fast_when_health_server_exits_unexpectedly() {
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let tx_closed = Arc::new(AtomicBool::new(false));
        let driver_handle = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                cancel.cancelled().await;
                Ok(())
            }
        });
        let health_handle = tokio::spawn(async {
            Err::<(), _>(RegistrarError::Service("health server failed: listener failed".into()))
        });

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            RegistrarConfig::run_until_shutdown(
                &cancel,
                &ready,
                &health_cancel,
                health_handle,
                driver_handle,
                None,
                {
                    let tx_closed = Arc::clone(&tx_closed);
                    move || tx_closed.store(true, Ordering::SeqCst)
                },
            ),
        )
        .await
        .expect("unexpected health exit must stop service promptly")
        .unwrap_err();
        assert_eq!(err.to_string(), "service error: health server failed: listener failed");
        assert!(cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(tx_closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_surfaces_health_failure_even_when_cancelled() {
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver_handle = tokio::spawn(async { Ok(()) });
        let health_handle = tokio::spawn(async {
            Err::<(), _>(RegistrarError::Service("health server failed: listener failed".into()))
        });
        cancel.cancel();

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            RegistrarConfig::run_until_shutdown(
                &cancel,
                &ready,
                &health_cancel,
                health_handle,
                driver_handle,
                None,
                || {},
            ),
        )
        .await
        .expect("shutdown should finish promptly")
        .unwrap_err();
        assert_eq!(err.to_string(), "service error: health server failed: listener failed");
        assert!(!ready.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_fails_when_driver_exits_unexpectedly() {
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = Arc::new(AtomicBool::new(true));
        let tx_closed = Arc::new(AtomicBool::new(false));
        let (health_addr, health_handle) = spawn_test_health_server(&ready, &health_cancel).await;
        let driver_handle = tokio::spawn(async { Ok(()) });

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            RegistrarConfig::run_until_shutdown(
                &cancel,
                &ready,
                &health_cancel,
                health_handle,
                driver_handle,
                None,
                {
                    let tx_closed = Arc::clone(&tx_closed);
                    move || tx_closed.store(true, Ordering::SeqCst)
                },
            ),
        )
        .await
        .expect("unexpected driver exit must stop service promptly")
        .unwrap_err();
        assert!(
            matches!(err, RegistrarError::Service(ref msg) if msg.contains("registration driver exited unexpectedly")),
            "expected driver exit error, got {err:?}"
        );
        assert!(cancel.is_cancelled());
        assert!(health_cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(tx_closed.load(Ordering::SeqCst));
        let rebound = tokio::net::TcpListener::bind(health_addr).await;
        assert!(rebound.is_ok(), "health server leaked after driver exit: {rebound:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn run_until_shutdown_aborts_stalled_driver_after_drain_timeout() {
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver_handle = tokio::spawn(async {
            std::future::pending::<()>().await;
            Ok(())
        });
        let health_handle = tokio::spawn({
            let health_cancel = health_cancel.clone();
            async move {
                health_cancel.cancelled().await;
                Ok(())
            }
        });
        cancel.cancel();

        let err = tokio::time::timeout(
            SHUTDOWN_DRAIN_TIMEOUT + SHUTDOWN_FINALIZE_TIMEOUT + Duration::from_secs(5),
            RegistrarConfig::run_until_shutdown(
                &cancel,
                &ready,
                &health_cancel,
                health_handle,
                driver_handle,
                None,
                || {},
            ),
        )
        .await
        .expect("stalled driver must not hang shutdown past drain timeout")
        .unwrap_err();
        assert!(
            matches!(err, RegistrarError::Service(ref msg) if msg.contains("draining registrar tasks")),
            "expected drain timeout error, got {err:?}"
        );
        assert!(
            health_cancel.is_cancelled(),
            "health server must still shut down after drain timeout"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_until_shutdown_aborts_stalled_health_server_after_finalize_timeout() {
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver_handle = tokio::spawn(async { Ok(()) });
        let health_handle = tokio::spawn(async {
            std::future::pending::<()>().await;
            Ok(())
        });
        cancel.cancel();

        let err = tokio::time::timeout(
            SHUTDOWN_DRAIN_TIMEOUT + SHUTDOWN_FINALIZE_TIMEOUT + Duration::from_secs(5),
            RegistrarConfig::run_until_shutdown(
                &cancel,
                &ready,
                &health_cancel,
                health_handle,
                driver_handle,
                None,
                || {},
            ),
        )
        .await
        .expect("stalled health server must not hang shutdown past finalize timeout")
        .unwrap_err();
        assert!(
            matches!(err, RegistrarError::Service(ref msg) if msg.contains("shutting down health server")),
            "expected health finalize timeout error, got {err:?}"
        );
        assert!(health_cancel.is_cancelled());
    }
}
