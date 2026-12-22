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
use alloy_provider::{Provider, ProviderBuilder, RootProvider};
use async_trait::async_trait;
use base_balance_monitor::BalanceMonitorLayer;
use base_cli_utils::RuntimeManager;
use base_health::HealthServer;
use base_proof_contracts::{
    CertManagerContractClient, NitroValidatorClient, NitroValidatorContractClient,
    TEEProverRegistryClient, TEEProverRegistryContractClient,
};
use base_tx_manager::{BaseTxMetrics, SignerConfig, SimpleTxManager, TxManagerConfig};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use url::Url;

use crate::{
    AwsTargetGroupDiscovery, CertManagerResolver, DriverConfig, ProverClient, RegistrarError,
    RegistrarMetrics, RegistrationDriver, Result, SignerManager, SignerManagerConfig,
};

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
    /// Returns an error if service initialization fails or the registration
    /// driver exits with an error.
    pub async fn run(self) -> Result<()> {
        let _ = rustls::crypto::ring::default_provider().install_default();

        info!(version = env!("CARGO_PKG_VERSION"), "Registrar starting");

        let cancel = CancellationToken::new();
        let signal_handle = RuntimeManager::install_signal_handler(cancel.clone());
        let mut balance_monitor_handles = Vec::new();

        self.metrics_config
            .init_with(|| {
                base_cli_utils::register_version_metrics!();
                RegistrarMetrics::up().set(1.0);
            })
            .map_err(|e| {
                RegistrarError::Service(format!("failed to install Prometheus recorder: {e}"))
            })?;

        let provider = if self.metrics_config.enabled {
            let account_address = self.signing.address();
            let (layer, mut account_balance_rx) = BalanceMonitorLayer::new(
                account_address,
                cancel.clone(),
                BalanceMonitorLayer::DEFAULT_POLL_INTERVAL,
            );
            let account_balance_cancel = cancel.clone();
            balance_monitor_handles.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = account_balance_cancel.cancelled() => break,
                        changed = account_balance_rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            RegistrarMetrics::account_balance_wei()
                                .set(f64::from(*account_balance_rx.borrow_and_update()));
                        }
                    }
                }
            }));

            ProviderBuilder::new().layer(layer).connect_http(self.l1_rpc_url.clone())
        } else {
            ProviderBuilder::new().connect_http(self.l1_rpc_url.clone())
        };
        let l1_chain_id =
            tokio::time::timeout(self.tx_manager_config.network_timeout, provider.get_chain_id())
                .await
                .map_err(|_| {
                    RegistrarError::Service("failed to fetch L1 chain ID: timed out".into())
                })?
                .map_err(|e| {
                    RegistrarError::Service(format!("failed to fetch L1 chain ID: {e}"))
                })?;
        info!(chain_id = l1_chain_id, "discovered L1 chain ID from provider");
        let tx_manager = SimpleTxManager::new(
            provider,
            self.signing,
            self.tx_manager_config,
            l1_chain_id,
            Arc::new(BaseTxMetrics::new("registrar")),
        )
        .await?;

        let aws_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(self.aws_region))
            .load()
            .await;
        let discovery =
            AwsTargetGroupDiscovery::new(&aws_config, self.target_group_arn, self.prover_port);

        let registry = TEEProverRegistryContractClient::new(
            self.tee_prover_registry_address,
            self.l1_rpc_url.clone(),
        );
        let resolver =
            RegistryCertManagerResolver::new(RootProvider::new_http(self.l1_rpc_url.clone()));
        // Fail startup on a misconfigured registry before serving readiness.
        resolver.resolve(&registry).await?;

        let ready = Arc::new(AtomicBool::new(false));
        let health_handle =
            tokio::spawn(HealthServer::serve(self.health_addr, Arc::clone(&ready), cancel.clone()));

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
        ready.store(true, Ordering::SeqCst);
        let driver_result = driver.run().await;
        ready.store(false, Ordering::SeqCst);
        cancel.cancel();

        info!("Driver stopped, shutting down...");
        RegistrarMetrics::up().set(0.0);

        match health_handle.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "Health server error during shutdown"),
            Err(e) => warn!(error = %e, "Health server task panicked"),
        }

        for handle in balance_monitor_handles {
            match handle.await {
                Ok(()) => {}
                Err(e) if e.is_cancelled() => {}
                Err(e) => warn!(error = %e, "Balance monitor metrics task panicked"),
            }
        }

        signal_handle.abort();
        match signal_handle.await {
            Ok(()) => {}
            Err(e) if e.is_cancelled() => {}
            Err(e) => warn!(error = %e, "Signal handler task panicked"),
        }

        info!("Service stopped");
        driver_result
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
}
