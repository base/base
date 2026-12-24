//! Service lifecycle for the prover registrar.

use std::{
    fmt,
    future::Future,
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

const AWS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const AWS_OPERATION_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
const AWS_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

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
    /// fails to bind or exits unexpectedly, or the registration driver exits
    /// unexpectedly or with an error.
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
        let bound_health = HealthServer::bind(self.health_addr)
            .await
            .map_err(|e| RegistrarError::Service(format!("{e:#}")))?;
        self.run_with_health(bound_health, cancel).await
    }

    async fn run_with_health(
        self,
        bound_health: BoundHealthServer,
        cancel: CancellationToken,
    ) -> Result<()> {
        let ready = Arc::new(AtomicBool::new(false));
        let health_cancel = CancellationToken::new();
        let health_ready = Arc::clone(&ready);
        let serve_cancel = health_cancel.clone();
        let health_handle = tokio::spawn(async move {
            bound_health.serve(health_ready, serve_cancel).await.map_err(|e| format!("{e:#}"))
        });
        self.run_with_health_task(ready, cancel, health_cancel, health_handle).await
    }

    async fn run_with_health_task<H>(
        self,
        ready: Arc<AtomicBool>,
        cancel: CancellationToken,
        health_cancel: CancellationToken,
        health_handle: H,
    ) -> Result<()>
    where
        H: Future<Output = std::result::Result<std::result::Result<(), String>, JoinError>>,
    {
        let _cancel_guard = cancel.clone().drop_guard();
        let _health_cancel_guard = health_cancel.clone().drop_guard();
        tokio::pin!(health_handle);

        let (driver, tx_manager, balance_monitor) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("Shutdown signal received during startup, aborting initialization");
                health_cancel.cancel();
                Self::log_health_shutdown_result(health_handle.await);
                info!("Service stopped");
                return Ok(());
            }
            result = &mut health_handle => {
                if cancel.is_cancelled() {
                    info!("Shutdown signal received during startup, aborting initialization");
                    Self::log_health_shutdown_result(result);
                    info!("Service stopped");
                    return Ok(());
                }
                cancel.cancel();
                let err = Self::unexpected_health_exit(result);
                warn!(error = %err, "Health server exited unexpectedly during startup");
                return Err(err);
            }
            result = self.init_components(&cancel) => match result {
                Ok(initialized) if !cancel.is_cancelled() => initialized,
                Ok((_, tx_manager, _)) => {
                    info!("Shutdown signal received during startup, aborting initialization");
                    tx_manager.close();
                    health_cancel.cancel();
                    Self::log_health_shutdown_result(health_handle.await);
                    info!("Service stopped");
                    return Ok(());
                }
                Err(err) => {
                    cancel.cancel();
                    health_cancel.cancel();
                    Self::log_health_shutdown_result(health_handle.await);
                    return Err(err);
                }
            },
        };

        let balance_monitor_handle = balance_monitor.map(|(account_address, l1_provider)| {
            Self::spawn_balance_monitor(account_address, l1_provider, cancel.clone())
        });
        let driver_handle = tokio::spawn(async move { driver.run().await });
        ready.store(true, Ordering::SeqCst);
        RegistrarMetrics::up().set(1.0);
        info!("Registrar service is ready");

        Self::run_until_shutdown(
            &cancel,
            &health_cancel,
            &ready,
            driver_handle,
            move || tx_manager.close(),
            health_handle,
            balance_monitor_handle,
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

        let aws_config = Self::load_aws_config(self.aws_region).await;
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

    async fn load_aws_config(aws_region: String) -> aws_config::SdkConfig {
        aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(aws_region))
            .timeout_config(
                aws_config::timeout::TimeoutConfig::builder()
                    .connect_timeout(AWS_CONNECT_TIMEOUT)
                    .operation_attempt_timeout(AWS_OPERATION_ATTEMPT_TIMEOUT)
                    .operation_timeout(AWS_OPERATION_TIMEOUT)
                    .build(),
            )
            .load()
            .await
    }

    fn log_health_shutdown_result(
        result: std::result::Result<std::result::Result<(), String>, JoinError>,
    ) {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "Health server error during shutdown"),
            Err(e) => warn!(error = %e, "Health server task panicked"),
        }
    }

    fn unexpected_health_exit(
        result: std::result::Result<std::result::Result<(), String>, JoinError>,
    ) -> RegistrarError {
        match result {
            Ok(Ok(())) => RegistrarError::Service("health server exited unexpectedly".into()),
            Ok(Err(e)) => RegistrarError::Service(format!("health server exited with error: {e}")),
            Err(e) => RegistrarError::Service(format!("health server task panicked: {e}")),
        }
    }

    fn handle_driver_exit(
        result: std::result::Result<Result<()>, JoinError>,
    ) -> Option<RegistrarError> {
        match result {
            Ok(Ok(())) => None,
            Ok(Err(err)) => {
                error!(error = %err, "Registration driver exited with error");
                Some(err)
            }
            Err(err) => {
                error!(error = %err, "Registration driver task exited abnormally");
                Some(RegistrarError::Service(format!(
                    "registration driver task exited abnormally: {err}"
                )))
            }
        }
    }

    async fn run_until_shutdown<D, H, C>(
        cancel: &CancellationToken,
        health_cancel: &CancellationToken,
        ready: &AtomicBool,
        driver_handle: D,
        close_tx_manager: C,
        health_handle: H,
        balance_monitor_handle: Option<JoinHandle<()>>,
    ) -> Result<()>
    where
        D: Future<Output = std::result::Result<Result<()>, JoinError>>,
        H: Future<Output = std::result::Result<std::result::Result<(), String>, JoinError>>,
        C: FnOnce(),
    {
        tokio::pin!(health_handle);
        tokio::pin!(driver_handle);

        let (health_exited, health_exit, driver_exited, mut driver_exit) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("Shutdown requested, stopping registrar...");
                (false, None, false, None)
            }
            result = &mut health_handle => {
                if cancel.is_cancelled() {
                    info!("Shutdown requested, stopping registrar...");
                    Self::log_health_shutdown_result(result);
                    (true, None, false, None)
                } else {
                    cancel.cancel();
                    let err = Self::unexpected_health_exit(result);
                    warn!(error = %err, "Health server exited unexpectedly, stopping registrar...");
                    (true, Some(err), false, None)
                }
            }
            result = &mut driver_handle => {
                match result {
                    Ok(Ok(())) if cancel.is_cancelled() => {
                        info!("Shutdown requested, stopping registrar...");
                        (false, None, true, None)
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
                        (false, None, true, Some(err))
                    }
                    other => {
                        cancel.cancel();
                        (false, None, true, Self::handle_driver_exit(other))
                    }
                }
            }
        };

        ready.store(false, Ordering::SeqCst);
        RegistrarMetrics::up().set(0.0);
        // Unblock any in-flight `tx_manager.send()` / receipt poll before joining the driver.
        close_tx_manager();

        if !driver_exited {
            driver_exit = Self::handle_driver_exit(driver_handle.await);
        }

        if let Some(handle) = balance_monitor_handle {
            match handle.await {
                Ok(()) => {}
                Err(e) => warn!(error = %e, "Balance monitor task panicked"),
            }
        }

        health_cancel.cancel();
        if !health_exited {
            Self::log_health_shutdown_result(health_handle.await);
        }

        info!("Service stopped");
        if let Some(err) = health_exit {
            return Err(err);
        }
        if let Some(err) = driver_exit {
            return Err(err);
        }
        Ok(())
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

    use std::{fmt::Debug, future::poll_fn, sync::atomic::AtomicUsize, task::Poll};

    use alloy_primitives::{B256, Bytes};
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use alloy_sol_types::SolValue;
    use base_proof_contracts::{CertManagerClient, ContractError};
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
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

    #[test]
    fn debug_redacts_l1_rpc_url_path() {
        let api_key = "SECRET_KEY";
        let config = RegistrarConfig {
            l1_rpc_url: Url::parse(&format!("https://mainnet.infura.io/v3/{api_key}")).unwrap(),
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
            tx_manager_config: TxManagerConfig::default(),
            max_attestation_age: Duration::from_secs(1),
            poll_interval: Duration::from_secs(1),
            prover_timeout: Duration::from_secs(1),
            max_concurrency: 1,
            instance_cache_ttl_cycles: crate::INSTANCE_CACHE_TTL_CYCLES,
            max_tx_retries: 1,
            tx_retry_delay: Duration::from_secs(1),
            crl_nitro_verifier_address: None,
            health_addr: "127.0.0.1:0".parse().unwrap(),
            log_config: base_cli_utils::LogConfig::default(),
            metrics_config: base_cli_utils::MetricsConfig::default(),
        };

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
                        && !msg.contains("failed to bind health server: failed to bind")
            ),
            "expected health server bind error with OS cause, got {err:?}"
        );
    }

    #[tokio::test]
    async fn run_cleans_up_health_server_on_early_startup_failure() {
        let silent_l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let l1_url: Url =
            format!("http://{}/v3/SECRET_KEY", silent_l1.local_addr().unwrap()).parse().unwrap();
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
        assert!(!err.to_string().contains("SECRET_KEY"), "startup error leaked L1 secret: {err}");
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
    async fn startup_fails_fast_when_health_server_exits_unexpectedly() {
        let silent_l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let l1_url: Url = format!("http://{}", silent_l1.local_addr().unwrap()).parse().unwrap();
        let config = test_config(l1_url, "127.0.0.1:0".parse().unwrap(), Duration::from_secs(30));
        let ready = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let health_handle = tokio::spawn(async { Err::<(), _>("listener failed".to_string()) });

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            config.run_with_health_task(
                Arc::clone(&ready),
                cancel.clone(),
                health_cancel,
                health_handle,
            ),
        )
        .await
        .expect("unexpected health exit during startup must fail immediately")
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "service error: health server exited with error: listener failed"
        );
        assert!(cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn load_aws_config_applies_bounded_timeouts() {
        let aws_config = RegistrarConfig::load_aws_config("us-east-1".to_string()).await;
        assert_eq!(aws_config.region().map(|r| r.as_ref()), Some("us-east-1"));
        let timeouts =
            aws_config.timeout_config().expect("AWS SDK config must configure bounded timeouts");
        assert_eq!(timeouts.connect_timeout(), Some(AWS_CONNECT_TIMEOUT));
        assert_eq!(timeouts.operation_attempt_timeout(), Some(AWS_OPERATION_ATTEMPT_TIMEOUT));
        assert_eq!(timeouts.operation_timeout(), Some(AWS_OPERATION_TIMEOUT));
    }

    #[tokio::test]
    async fn spawn_balance_monitor_stops_promptly_on_cancellation() {
        let silent_l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let l1_url: Url = format!("http://{}", silent_l1.local_addr().unwrap()).parse().unwrap();
        let provider = L1Client::build_provider(l1_url, Duration::from_secs(30), false).unwrap();
        let cancel = CancellationToken::new();

        let handle =
            RegistrarConfig::spawn_balance_monitor(Address::ZERO, provider, cancel.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();

        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("balance monitor must exit promptly on cancellation")
            .expect("balance monitor task must not panic");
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

        let bound = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let health_addr = bound.local_addr();
        let health_handle = tokio::spawn({
            let ready = Arc::clone(&ready);
            let health_cancel = health_cancel.clone();
            async move { bound.serve(ready, health_cancel).await.map_err(|e| format!("{e:#}")) }
        });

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

        let resp = reqwest::get(format!("http://{health_addr}/readyz")).await.unwrap();
        assert_eq!(resp.status(), 200);
        let resp = reqwest::get(format!("http://{health_addr}/healthz")).await.unwrap();
        assert_eq!(resp.status(), 200);

        let shutdown_task = tokio::spawn({
            let cancel = cancel.clone();
            let health_cancel = health_cancel.clone();
            let ready = Arc::clone(&ready);
            let tx_closed = Arc::clone(&tx_closed);
            let tx_closed_notify = Arc::clone(&tx_closed_notify);
            async move {
                RegistrarConfig::run_until_shutdown(
                    &cancel,
                    &health_cancel,
                    &ready,
                    driver_handle,
                    move || {
                        tx_closed.store(true, Ordering::SeqCst);
                        tx_closed_notify.notify_one();
                    },
                    health_handle,
                    Some(balance_monitor_handle),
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
        let draining_readyz = reqwest::get(format!("http://{health_addr}/readyz")).await.unwrap();
        assert_eq!(draining_readyz.status(), 503);
        let draining_healthz = reqwest::get(format!("http://{health_addr}/healthz")).await.unwrap();
        assert_eq!(draining_healthz.status(), 200);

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
        let health_handle = tokio::spawn(async { Err::<(), _>("listener failed".to_string()) });

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            RegistrarConfig::run_until_shutdown(
                &cancel,
                &health_cancel,
                &ready,
                driver_handle,
                {
                    let tx_closed = Arc::clone(&tx_closed);
                    move || tx_closed.store(true, Ordering::SeqCst)
                },
                health_handle,
                None,
            ),
        )
        .await
        .expect("unexpected health exit must stop service promptly")
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "service error: health server exited with error: listener failed"
        );
        assert!(cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(tx_closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_fails_when_driver_exits_unexpectedly() {
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = Arc::new(AtomicBool::new(true));
        let tx_closed = Arc::new(AtomicBool::new(false));
        let bound = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let health_addr = bound.local_addr();
        let health_handle = tokio::spawn({
            let ready = Arc::clone(&ready);
            let health_cancel = health_cancel.clone();
            async move { bound.serve(ready, health_cancel).await.map_err(|e| format!("{e:#}")) }
        });
        let driver_handle = tokio::spawn(async { Ok(()) });

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            RegistrarConfig::run_until_shutdown(
                &cancel,
                &health_cancel,
                &ready,
                driver_handle,
                {
                    let tx_closed = Arc::clone(&tx_closed);
                    move || tx_closed.store(true, Ordering::SeqCst)
                },
                health_handle,
                None,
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

    #[tokio::test]
    async fn run_until_shutdown_treats_raced_health_exit_during_cancel_as_ok() {
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let health_polls = AtomicUsize::new(0);
        let driver_handle = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                cancel.cancelled().await;
                Ok(())
            }
        });
        // Simulates cancellation occurring right after the `biased;` select polls
        // `cancel.cancelled()` as `Pending`, just before polling `health_handle`.
        let health_future = poll_fn(|_| {
            assert_eq!(
                health_polls.fetch_add(1, Ordering::SeqCst),
                0,
                "health handle must not be polled a second time after exiting"
            );
            cancel.cancel();
            Poll::Ready(Ok(Ok(())))
        });

        let result = RegistrarConfig::run_until_shutdown(
            &cancel,
            &health_cancel,
            &ready,
            driver_handle,
            || {},
            health_future,
            None,
        )
        .await;
        assert!(result.is_ok(), "raced health exit during cancel should return Ok: {result:?}");
        assert_eq!(health_polls.load(Ordering::SeqCst), 1);
        assert!(!ready.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_treats_raced_driver_exit_during_cancel_as_ok() {
        let cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver_polls = AtomicUsize::new(0);
        let health_handle = tokio::spawn({
            let health_cancel = health_cancel.clone();
            async move {
                health_cancel.cancelled().await;
                Ok(())
            }
        });
        // Simulates cancellation occurring right after the `biased;` select polls
        // `cancel.cancelled()` and `health_handle` as `Pending`, just before polling `driver_handle`.
        let driver_future = poll_fn(|_| {
            assert_eq!(
                driver_polls.fetch_add(1, Ordering::SeqCst),
                0,
                "driver handle must not be polled a second time after exiting"
            );
            cancel.cancel();
            Poll::Ready(Ok(Ok(())))
        });

        let result = RegistrarConfig::run_until_shutdown(
            &cancel,
            &health_cancel,
            &ready,
            driver_future,
            || {},
            health_handle,
            None,
        )
        .await;
        assert!(result.is_ok(), "raced driver exit during cancel should return Ok: {result:?}");
        assert_eq!(driver_polls.load(Ordering::SeqCst), 1);
        assert!(health_cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn run_until_shutdown_resets_up_gauge_to_zero() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        ::metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                RegistrarMetrics::up().set(1.0);
                let cancel = CancellationToken::new();
                let health_cancel = CancellationToken::new();
                let ready = AtomicBool::new(true);
                let driver_handle = tokio::spawn(async { Ok(()) });
                let health_handle = tokio::spawn(async { Ok(()) });
                cancel.cancel();

                RegistrarConfig::run_until_shutdown(
                    &cancel,
                    &health_cancel,
                    &ready,
                    driver_handle,
                    || {},
                    health_handle,
                    None,
                )
                .await
                .expect("clean shutdown should return Ok");
            });
        });

        let up_value = snapshotter.snapshot().into_vec().into_iter().find_map(|(ck, _, _, v)| {
            (ck.kind() == MetricKind::Gauge && ck.key().name() == "base_registrar.up")
                .then(|| match v {
                    DebugValue::Gauge(g) => Some(g.into_inner()),
                    _ => None,
                })
                .flatten()
        });
        assert_eq!(up_value, Some(0.0), "shutdown must reset base_registrar.up gauge to 0");
    }
}
