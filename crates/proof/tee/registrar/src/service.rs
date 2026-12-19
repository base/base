//! Service lifecycle for the prover registrar.

use std::{
    fmt,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::Address;
use alloy_provider::{Provider, ProviderBuilder, ProviderLayer, RootProvider};
use base_balance_monitor::BalanceMonitorLayer;
use base_cli_utils::RuntimeManager;
use base_health::HealthServer;
use base_proof_contracts::{
    CertManagerContractClient, NitroValidatorClient, NitroValidatorContractClient,
    TEEProverRegistryClient, TEEProverRegistryContractClient,
};
use base_tx_manager::{BaseTxMetrics, SignerConfig, SimpleTxManager, TxManagerConfig};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use url::Url;

use crate::{
    AwsTargetGroupDiscovery, DriverConfig, ProverClient, RegistrarError, RegistrarMetrics,
    RegistrationDriver, Result, SignerManager, SignerManagerConfig,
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
    /// Enables fail-closed AWS CRL checks and issuer/serial revocation transactions.
    pub crl_checks_enabled: bool,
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
            .field("crl_checks_enabled", &self.crl_checks_enabled)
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
        let mut health_handle = None;
        let ready = Arc::new(AtomicBool::new(false));

        let run_result =
            self.run_inner(&cancel, &ready, &mut balance_monitor_handles, &mut health_handle).await;

        ready.store(false, Ordering::SeqCst);
        cancel.cancel();

        info!("Shutting down registrar...");
        RegistrarMetrics::up().set(0.0);

        if let Some(health_handle) = health_handle {
            match health_handle.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!(error = %e, "Health server error during shutdown"),
                Err(e) => warn!(error = %e, "Health server task panicked"),
            }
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
        run_result
    }

    async fn run_inner(
        self,
        cancel: &CancellationToken,
        ready: &Arc<AtomicBool>,
        balance_monitor_handles: &mut Vec<JoinHandle<()>>,
        health_handle: &mut Option<JoinHandle<Result<()>>>,
    ) -> Result<()> {
        self.metrics_config
            .init_with(|| {
                base_cli_utils::register_version_metrics!();
                RegistrarMetrics::up().set(1.0);
            })
            .map_err(|e| {
                RegistrarError::Service(format!("failed to install Prometheus recorder: {e}"))
            })?;

        let bound_health = HealthServer::bind(self.health_addr)
            .await
            .map_err(|e| RegistrarError::Service(format!("failed to bind health server: {e}")))?;
        let health_ready = Arc::clone(ready);
        let health_cancel = cancel.clone();
        *health_handle = Some(tokio::spawn(async move {
            bound_health
                .serve(health_ready, health_cancel)
                .await
                .map_err(|e| RegistrarError::Service(e.to_string()))
        }));

        let network_timeout = self.tx_manager_config.network_timeout;
        let l1_provider = Self::build_l1_provider(self.l1_rpc_url.clone(), network_timeout)?;
        if self.metrics_config.enabled {
            let account_address = self.signing.address();
            let (layer, mut account_balance_rx) = BalanceMonitorLayer::new(
                account_address,
                cancel.clone(),
                BalanceMonitorLayer::DEFAULT_POLL_INTERVAL,
            );
            let _ = layer.layer(l1_provider.clone());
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
        }
        let l1_chain_id = tokio::time::timeout(network_timeout, l1_provider.get_chain_id())
            .await
            .map_err(|_| RegistrarError::Service("failed to fetch L1 chain ID: timed out".into()))?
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

        let aws_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(self.aws_region))
            .timeout_config(Self::aws_timeout_config())
            .load()
            .await;
        let discovery =
            AwsTargetGroupDiscovery::new(&aws_config, self.target_group_arn, self.prover_port);

        let registry = TEEProverRegistryContractClient::from_provider(
            self.tee_prover_registry_address,
            l1_provider.clone(),
        );
        let nitro_validator_address = tokio::time::timeout(
            network_timeout,
            registry.nitro_validator(),
        )
        .await
        .map_err(|_| {
            RegistrarError::Service("failed to fetch NitroValidator address: timed out".into())
        })??;
        if nitro_validator_address.is_zero() {
            return Err(RegistrarError::Service(
                "TEEProverRegistry returned a zero NitroValidator address".into(),
            ));
        }
        let nitro_validator = NitroValidatorContractClient::from_provider(
            nitro_validator_address,
            l1_provider.clone(),
        );
        let cert_manager_address =
            tokio::time::timeout(network_timeout, nitro_validator.cert_manager()).await.map_err(
                |_| {
                    RegistrarError::Service("failed to fetch CertManager address: timed out".into())
                },
            )??;
        if cert_manager_address.is_zero() {
            return Err(RegistrarError::Service(
                "NitroValidator returned a zero CertManager address".into(),
            ));
        }
        let cert_manager =
            CertManagerContractClient::from_provider(cert_manager_address, l1_provider);

        let signer_manager = Arc::new(SignerManager::new(
            registry,
            cert_manager,
            tx_manager.clone(),
            SignerManagerConfig {
                max_concurrency: self.max_concurrency,
                max_tx_retries: self.max_tx_retries,
                tx_retry_delay: self.tx_retry_delay,
                max_attestation_age: self.max_attestation_age,
                crl_checks_enabled: self.crl_checks_enabled,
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
        driver.run().await
    }

    fn build_l1_provider(url: Url, timeout: Duration) -> Result<RootProvider> {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| RegistrarError::Service(format!("failed to build L1 HTTP client: {e}")))?;
        Ok(ProviderBuilder::default().connect_reqwest(http, url))
    }

    fn aws_timeout_config() -> aws_config::timeout::TimeoutConfig {
        aws_config::timeout::TimeoutConfig::builder()
            .connect_timeout(AWS_CONNECT_TIMEOUT)
            .operation_attempt_timeout(AWS_OPERATION_ATTEMPT_TIMEOUT)
            .operation_timeout(AWS_OPERATION_TIMEOUT)
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::TEST_REGISTRY_ADDRESS;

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
            crl_checks_enabled: true,
            health_addr: "127.0.0.1:0".parse().unwrap(),
            log_config: base_cli_utils::LogConfig::default(),
            metrics_config: base_cli_utils::MetricsConfig::default(),
        };

        let debug = format!("{config:?}");

        assert!(!debug.contains(api_key), "L1 RPC URL path must not appear in Debug output");
        assert!(debug.contains("mainnet.infura.io"), "L1 RPC host should still be visible");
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
            crl_checks_enabled: true,
            health_addr,
            log_config: base_cli_utils::LogConfig::default(),
            metrics_config: base_cli_utils::MetricsConfig::default(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shared_l1_provider_times_out_on_silent_endpoint() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url: Url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let timeout = Duration::from_secs(2);
        let provider = RegistrarConfig::build_l1_provider(url, timeout).unwrap();
        let client =
            TEEProverRegistryContractClient::from_provider(TEST_REGISTRY_ADDRESS, provider);

        let err = tokio::time::timeout(timeout * 2, client.nitro_validator())
            .await
            .expect("contract call must time out instead of hanging")
            .unwrap_err();
        assert!(err.is_transient(), "expected transient timeout error, got {err:?}");
    }

    #[test]
    fn aws_timeout_config_bounds_connect_attempt_and_operation() {
        let config = RegistrarConfig::aws_timeout_config();
        assert_eq!(config.connect_timeout(), Some(AWS_CONNECT_TIMEOUT));
        assert_eq!(config.operation_attempt_timeout(), Some(AWS_OPERATION_ATTEMPT_TIMEOUT));
        assert_eq!(config.operation_timeout(), Some(AWS_OPERATION_TIMEOUT));
    }

    #[tokio::test]
    async fn run_fails_immediately_when_health_port_is_in_use() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let health_addr = occupied.local_addr().unwrap();
        let l1_url = Url::parse("http://127.0.0.1:1").unwrap();
        let config = test_config(l1_url, health_addr, Duration::from_secs(30));

        let err = tokio::time::timeout(Duration::from_secs(2), config.run())
            .await
            .expect("health bind error must fail immediately")
            .unwrap_err();
        assert!(
            matches!(err, RegistrarError::Service(ref msg) if msg.contains("failed to bind health server")),
            "expected health server bind error, got {err:?}"
        );
    }

    #[tokio::test]
    async fn run_cleans_up_health_server_on_early_startup_failure() {
        let silent_l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let l1_url: Url = format!("http://{}", silent_l1.local_addr().unwrap()).parse().unwrap();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let health_addr = probe.local_addr().unwrap();
        drop(probe);
        let config = test_config(l1_url, health_addr, Duration::from_millis(50));

        let err = tokio::time::timeout(Duration::from_secs(5), config.run())
            .await
            .expect("startup timeout should return promptly")
            .unwrap_err();
        assert!(
            matches!(err, RegistrarError::Service(ref msg) if msg.contains("L1 chain ID")),
            "expected L1 chain ID error, got {err:?}"
        );
        // Re-binding the health address succeeds only if the spawned health task stopped cleanly.
        let rebound = tokio::net::TcpListener::bind(health_addr).await;
        assert!(rebound.is_ok(), "health server leaked after startup failure: {rebound:?}");
    }
}
