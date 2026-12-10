//! Full proposer service lifecycle.

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::Address;
use alloy_provider::{Provider, ProviderLayer};
use base_balance_monitor::BalanceMonitorLayer;
use base_cli_utils::RuntimeManager;
use base_health::HealthServer;
use base_proof_contracts::{
    AggregateVerifierClient, AggregateVerifierContractClient, AnchorStateRegistryClient,
    AnchorStateRegistryContractClient, DisputeGameFactoryClient, DisputeGameFactoryContractClient,
};
use base_proof_rpc::{
    L1Client, L1ClientConfig, L2Client, L2ClientConfig, RollupClient, RollupClientConfig,
};
use base_prover_service_client::{
    ProofRequesterClient, ProofRequesterProvider, ProverServiceClientConfig,
};
use base_tx_manager::{BaseTxMetrics, SimpleTxManager};
use eyre::{Result, WrapErr};
use jsonrpsee::server::ServerHandle;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    Metrics,
    config::ProposerConfig,
    driver::{DriverConfig, PipelineHandle, ProposerDriverControl},
    output_proposer::{OutputProposer, ProposalSubmitter},
    pipeline::ProvingPipeline,
    proof_collector::ProofCollector,
    proof_dispatcher::ProofDispatcher,
    proof_recovery::{ProofRecovery, ProofRecoveryConfig},
    proof_submitter::ProofSubmitter,
    proposal_intervals::IntervalResolver,
};

const SUBMIT_TIMEOUT_SLACK: Duration = Duration::from_mins(2);
const DEFAULT_TX_SEND_TIMEOUT: Duration = Duration::from_mins(10);
const DEFAULT_SUBMIT_TIMEOUT: Duration =
    Duration::from_secs(DEFAULT_TX_SEND_TIMEOUT.as_secs() + SUBMIT_TIMEOUT_SLACK.as_secs());

/// Top-level proposer service.
#[derive(Debug)]
pub struct ProposerService;

impl ProposerService {
    /// Runs the full proposer service lifecycle.
    pub async fn run(config: ProposerConfig) -> Result<()> {
        // Install the default rustls CryptoProvider before any TLS connections are created.
        // Required by rustls 0.23+ when custom TLS configs are used (e.g. skip_tls_verify).
        let _ = rustls::crypto::ring::default_provider().install_default();

        let cancel = CancellationToken::new();
        let _cancel_guard = cancel.clone().drop_guard();
        let signal_handle = RuntimeManager::install_signal_handler(cancel.clone());

        let result = Self::run_with_cancel(config, &cancel).await;

        signal_handle.abort();
        match signal_handle.await {
            Ok(()) => {}
            Err(e) if e.is_cancelled() => {}
            Err(e) => warn!(error = %e, "Signal handler task panicked"),
        }

        result
    }

    async fn run_with_cancel(config: ProposerConfig, cancel: &CancellationToken) -> Result<()> {
        let poll_interval = config.poll_interval;
        let game_type = config.game_type;
        info!(version = env!("CARGO_PKG_VERSION"), "Proposer starting");
        info!(
            dry_run = config.dry_run,
            anchor_state_registry = %config.anchor_state_registry_addr,
            dispute_game_factory = %config.dispute_game_factory_addr,
            game_type,
            poll_interval = ?poll_interval,
            rpc_timeout = ?config.rpc_timeout,
            health_addr = %config.health_addr,
            admin_addr = ?config.admin_addr,
            "Resolved configuration"
        );

        let ready = Arc::new(AtomicBool::new(false));
        let health_server = HealthServer::bind(config.health_addr).await?;
        let health_handle = tokio::spawn(health_server.serve(Arc::clone(&ready), cancel.clone()));

        let (driver_handle, admin_server, balance_monitor_handle) =
            match Self::start_components(config, cancel).await {
                Ok(Some(started)) => started,
                Ok(None) => {
                    info!("Shutdown signal received during startup, stopping service...");
                    Self::log_health_shutdown_result(health_handle.await);
                    info!("Service stopped");
                    return Ok(());
                }
                Err(err) => {
                    cancel.cancel();
                    Self::log_health_shutdown_result(health_handle.await);
                    return Err(err);
                }
            };

        if !cancel.is_cancelled() {
            ready.store(true, Ordering::SeqCst);
            Metrics::record_startup();
            info!(
                poll_interval = ?poll_interval,
                game_type,
                "Service is ready"
            );
        }

        Self::run_until_shutdown(
            cancel,
            &ready,
            driver_handle.as_ref(),
            admin_server,
            health_handle,
            balance_monitor_handle,
        )
        .await
    }

    async fn start_components(
        config: ProposerConfig,
        cancel: &CancellationToken,
    ) -> Result<
        Option<(Arc<dyn ProposerDriverControl>, Option<ServerHandle>, Option<JoinHandle<()>>)>,
    > {
        if cancel.is_cancelled() {
            return Ok(None);
        }

        let l1_config = L1ClientConfig::new(config.l1_eth_rpc.clone())
            .with_timeout(config.rpc_timeout)
            .with_retry_config(config.retry)
            .with_skip_tls_verify(config.skip_tls_verify)
            .with_metrics_prefix("base_proposer");
        let l1_client = Arc::new(L1Client::new(l1_config)?);
        info!(endpoint = %ProposerConfig::redacted_url(&config.l1_eth_rpc), "L1 client initialized");

        let l2_config = L2ClientConfig::new(config.l2_eth_rpc.clone())
            .with_timeout(config.rpc_timeout)
            .with_retry_config(config.retry)
            .with_skip_tls_verify(config.skip_tls_verify)
            .with_metrics_prefix("base_proposer");
        let l2_client = Arc::new(L2Client::new(l2_config)?);
        info!(endpoint = %ProposerConfig::redacted_url(&config.l2_eth_rpc), "L2 client initialized");

        let rollup_config = RollupClientConfig::new(config.rollup_rpc.clone())
            .with_timeout(config.rpc_timeout)
            .with_retry_config(config.retry)
            .with_skip_tls_verify(config.skip_tls_verify);
        let rollup_client = Arc::new(RollupClient::new(rollup_config)?);
        info!(endpoint = %ProposerConfig::redacted_url(&config.rollup_rpc), "Rollup client initialized");

        let prover_service_config = ProverServiceClientConfig::new(config.prover_rpc.to_string())
            .with_request_timeout(config.rpc_timeout)
            .with_retry_config(config.retry);
        let proof_requester = ProofRequesterClient::connect(&prover_service_config)
            .wrap_err("failed to create prover-service requester client")?;
        let proof_requester: Arc<dyn ProofRequesterProvider> = Arc::new(proof_requester);
        info!(
            endpoint = %ProposerConfig::redacted_url(&config.prover_rpc),
            "Prover-service requester client initialized"
        );

        let read_provider = l1_client.provider().clone();
        let anchor_registry: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(AnchorStateRegistryContractClient::new(
                config.anchor_state_registry_addr,
                read_provider.clone(),
            ));
        info!(address = %config.anchor_state_registry_addr, "AnchorStateRegistry client initialized");

        let factory_client = DisputeGameFactoryContractClient::new(
            config.dispute_game_factory_addr,
            read_provider.clone(),
        );
        info!(address = %config.dispute_game_factory_addr, "DisputeGameFactory client initialized");

        let verifier_client = AggregateVerifierContractClient::new(read_provider);
        let submit_timeout =
            config.tx_manager.as_ref().map_or(Some(DEFAULT_SUBMIT_TIMEOUT), |tx| {
                (!tx.tx_send_timeout.is_zero())
                    .then(|| tx.tx_send_timeout.saturating_add(SUBMIT_TIMEOUT_SLACK))
            });
        let Some((
            factory_client,
            verifier_client,
            intervals,
            output_proposer,
            proposer_address,
            balance_monitor_provider,
        )) = cancel
            .run_until_cancelled(async {
                let impl_address = factory_client.game_impls(config.game_type).await?;
                if impl_address == Address::ZERO {
                    return Err(eyre::eyre!(
                        "no AggregateVerifier implementation registered for game type {}",
                        config.game_type
                    ));
                }
                let init_bond = factory_client.init_bonds(config.game_type).await?;
                info!(
                    init_bond = %init_bond,
                    impl_address = %impl_address,
                    game_type = config.game_type,
                    "Read onchain config from AggregateVerifier and DisputeGameFactory"
                );

                let factory_client: Arc<dyn DisputeGameFactoryClient> = Arc::new(factory_client);
                let verifier_client: Arc<dyn AggregateVerifierClient> = Arc::new(verifier_client);

                // The proposal intervals change at the Denim activation block, so they are
                // resolved from each game's starting block instead of being read once here.
                let intervals = Arc::new(IntervalResolver::new(
                    Arc::clone(&verifier_client),
                    Arc::clone(&factory_client),
                    config.game_type,
                ));
                let anchor_block =
                    anchor_registry.anchor_snapshot().await?.anchor_root.l2_block_number;
                let startup_intervals = intervals.for_starting_block(anchor_block).await?;
                info!(
                    anchor_block,
                    block_interval = startup_intervals.block_interval,
                    intermediate_block_interval = startup_intervals.intermediate_block_interval,
                    "Validated proposal interval resolver"
                );

                let (output_proposer, proposer_address, balance_monitor_provider) = if config
                    .dry_run
                {
                    info!(
                        "Dry-run mode enabled - proofs will be sourced but NOT submitted onchain"
                    );
                    (Arc::new(crate::DryRunProposer) as Arc<dyn OutputProposer>, None, None)
                } else {
                    let signing = config.signing.ok_or_else(|| {
                        eyre::eyre!("signing config required when not in dry-run mode")
                    })?;
                    let tx_config = config.tx_manager.ok_or_else(|| {
                        eyre::eyre!("tx manager config required when not in dry-run mode")
                    })?;

                    let sender_addr = signing.address();
                    let l1_tx_provider = L1Client::build_provider(
                        config.l1_eth_rpc.clone(),
                        tx_config.network_timeout,
                        config.skip_tls_verify,
                    )
                    .wrap_err("failed to build L1 transaction provider")?;

                    let l1_chain_id = l1_tx_provider
                        .get_chain_id()
                        .await
                        .wrap_err("failed to fetch L1 chain ID")?;
                    let tx_manager = SimpleTxManager::new(
                        l1_tx_provider.clone(),
                        signing,
                        tx_config,
                        l1_chain_id,
                        Arc::new(BaseTxMetrics::new("proposer")),
                    )
                    .await
                    .wrap_err("failed to construct tx manager")?;
                    info!(addr = %sender_addr, "Transaction manager initialized");

                    let submitter = ProposalSubmitter::new(
                        tx_manager,
                        Arc::clone(&factory_client),
                        config.dispute_game_factory_addr,
                        config.game_type,
                    );
                    let balance_monitor_provider = config.metrics.enabled.then_some(l1_tx_provider);
                    (
                        Arc::new(submitter) as Arc<dyn OutputProposer>,
                        Some(sender_addr),
                        balance_monitor_provider,
                    )
                };

                Ok::<_, eyre::Report>((
                    factory_client,
                    verifier_client,
                    intervals,
                    output_proposer,
                    proposer_address,
                    balance_monitor_provider,
                ))
            })
            .await
            .transpose()?
        else {
            return Ok(None);
        };
        if cancel.is_cancelled() {
            return Ok(None);
        }
        info!("Output proposer initialized");

        let driver_config = DriverConfig {
            poll_interval: config.poll_interval,
            recovery_scan_concurrency: config.recovery_scan_concurrency,
            submit_timeout,
            game_type: config.game_type,
            proposer_address: proposer_address.unwrap_or_default(),
            anchor_state_registry_address: config.anchor_state_registry_addr,
        };
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::<L1Client>::clone(&l1_client),
            Arc::<L2Client>::clone(&l2_client),
            Arc::<RollupClient>::clone(&rollup_client),
            Arc::clone(&intervals),
            driver_config.proposer_address,
        );
        let proof_submitter = ProofSubmitter::new(
            output_proposer,
            Arc::<RollupClient>::clone(&rollup_client),
            Arc::clone(&factory_client),
            Arc::clone(&verifier_client),
            Arc::clone(&intervals),
            &driver_config,
        );
        let proof_recovery = Arc::new(ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: driver_config.game_type,
                anchor_state_registry_address: driver_config.anchor_state_registry_address,
                scan_concurrency: driver_config.recovery_scan_concurrency,
            },
            Arc::<RollupClient>::clone(&rollup_client),
            anchor_registry,
            factory_client,
            Arc::clone(&intervals),
        ));
        let proof_collector = ProofCollector::new(
            Arc::clone(&proof_requester),
            Arc::clone(&rollup_client),
            proof_submitter,
            Arc::clone(&intervals),
            driver_config.submit_timeout,
            driver_config.proposer_address,
        );
        let pipeline =
            ProvingPipeline::new(driver_config, proof_dispatcher, proof_recovery, proof_collector);
        info!("Proving pipeline initialized");
        let driver_handle: Arc<dyn ProposerDriverControl> =
            Arc::new(PipelineHandle::new(pipeline, cancel.clone()));

        let admin_server = if let Some(admin_addr) = config.admin_addr {
            info!("Admin RPC enabled");
            let driver = Arc::clone(&driver_handle);
            Some(crate::admin::ProposerAdminApiServerImpl::spawn(admin_addr, driver).await?)
        } else {
            None
        };

        if let Err(e) = driver_handle.start_proposer().await {
            cancel.cancel();
            if let Some(admin_server) = admin_server {
                let _ = admin_server.stop();
                admin_server.stopped().await;
            }
            return Err(eyre::eyre!("failed to start proposer: {e}"));
        }

        let balance_monitor_handle =
            proposer_address.zip(balance_monitor_provider).map(|(sender_addr, provider)| {
                let (layer, mut rx) = BalanceMonitorLayer::new(
                    sender_addr,
                    cancel.clone(),
                    BalanceMonitorLayer::DEFAULT_POLL_INTERVAL,
                );
                // `layer()` spawns the polling task and returns the provider unchanged.
                let _ = layer.layer(provider);
                info!(addr = %sender_addr, "Balance monitor started");
                tokio::spawn(async move {
                    while rx.changed().await.is_ok() {
                        Metrics::account_balance_wei().set(f64::from(*rx.borrow_and_update()));
                    }
                })
            });

        Ok(Some((driver_handle, admin_server, balance_monitor_handle)))
    }

    fn log_health_shutdown_result(result: std::result::Result<Result<()>, JoinError>) {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "Health server error during shutdown"),
            Err(e) => warn!(error = %e, "Health server task panicked"),
        }
    }

    async fn run_until_shutdown<F>(
        cancel: &CancellationToken,
        ready: &AtomicBool,
        driver_handle: &dyn ProposerDriverControl,
        admin_server: Option<ServerHandle>,
        health_handle: F,
        balance_monitor_handle: Option<JoinHandle<()>>,
    ) -> Result<()>
    where
        F: Future<Output = std::result::Result<Result<()>, JoinError>>,
    {
        tokio::pin!(health_handle);
        let (health_exited, health_exit) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("Shutdown signal received, stopping service...");
                (false, None)
            }
            result = &mut health_handle => {
                if cancel.is_cancelled() {
                    info!("Shutdown signal received, stopping service...");
                    Self::log_health_shutdown_result(result);
                    (true, None)
                } else {
                    cancel.cancel();
                    let err = match result {
                        Ok(Ok(())) => eyre::eyre!("health server exited unexpectedly"),
                        Ok(Err(e)) => e.wrap_err("health server exited with error"),
                        Err(e) => eyre::eyre!("health server task panicked: {e}"),
                    };
                    warn!(error = %err, "Health server exited unexpectedly, stopping service...");
                    (true, Some(err))
                }
            }
        };

        ready.store(false, Ordering::SeqCst);

        // Unconditional: a run that exited on the shutdown signal still needs joining.
        if let Err(e) = driver_handle.stop_proposer().await {
            info!(reason = %e, "Proposer driver was already stopped");
        }

        if let Some(admin_server) = admin_server {
            let _ = admin_server.stop();
            admin_server.stopped().await;
        }

        if !health_exited {
            Self::log_health_shutdown_result(health_handle.await);
        }

        if let Some(handle) = balance_monitor_handle {
            match handle.await {
                Ok(()) => {}
                Err(e) => warn!(error = %e, "Balance monitor task panicked"),
            }
        }

        info!("Service stopped");
        if let Some(err) = health_exit {
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::poll_fn,
        net::{Ipv4Addr, SocketAddr},
        num::NonZeroUsize,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        task::Poll,
    };

    use base_cli_utils::{LogConfig, MetricsConfig};
    use base_health::HealthServer;
    use base_retry::RetryConfig;
    use tokio::{net::TcpListener, sync::oneshot};
    use tokio_util::sync::CancellationToken;
    use url::Url;

    use super::*;
    use crate::driver::MockProposerDriverControl;

    fn expect_stop_driver() -> MockProposerDriverControl {
        let mut driver = MockProposerDriverControl::new();
        driver.expect_stop_proposer().times(1).returning(|| Ok(()));
        driver
    }

    #[tokio::test]
    async fn run_until_shutdown_drains_health_and_balance_monitor_on_cancel() {
        let cancel = CancellationToken::new();
        let ready = Arc::new(AtomicBool::new(true));
        let driver = expect_stop_driver();

        let health_server = HealthServer::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind loopback health listener");
        let health_handle = tokio::spawn(health_server.serve(Arc::clone(&ready), cancel.clone()));

        let monitor_stopped = Arc::new(AtomicBool::new(false));
        let balance_monitor_handle = {
            let monitor_cancel = cancel.clone();
            let monitor_stopped = Arc::clone(&monitor_stopped);
            tokio::spawn(async move {
                monitor_cancel.cancelled().await;
                monitor_stopped.store(true, Ordering::SeqCst);
            })
        };

        cancel.cancel();
        let result = ProposerService::run_until_shutdown(
            &cancel,
            &ready,
            &driver,
            None,
            health_handle,
            Some(balance_monitor_handle),
        )
        .await;

        assert!(result.is_ok(), "clean cancellation should return Ok: {result:?}");
        assert!(!ready.load(Ordering::SeqCst));
        assert!(monitor_stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_prefers_cancel_when_health_already_exited() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver = expect_stop_driver();
        let health_handle = tokio::spawn(async { Ok(()) });
        tokio::task::yield_now().await;

        cancel.cancel();
        let result = ProposerService::run_until_shutdown(
            &cancel,
            &ready,
            &driver,
            None,
            health_handle,
            None,
        )
        .await;

        assert!(result.is_ok(), "cancel should win when both arms are ready: {result:?}");
        assert!(!ready.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_treats_raced_health_exit_during_cancel_as_ok() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver = expect_stop_driver();
        let health_polls = AtomicUsize::new(0);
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

        let result = ProposerService::run_until_shutdown(
            &cancel,
            &ready,
            &driver,
            None,
            health_future,
            None,
        )
        .await;

        assert!(result.is_ok(), "raced health exit during cancel should return Ok: {result:?}");
        assert_eq!(health_polls.load(Ordering::SeqCst), 1);
        assert!(!ready.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_cancels_service_and_errors_on_unexpected_health_ok() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver = expect_stop_driver();
        let health_handle = tokio::spawn(async { Ok(()) });
        let monitor_stopped = Arc::new(AtomicBool::new(false));
        let balance_monitor_handle = {
            let monitor_cancel = cancel.clone();
            let monitor_stopped = Arc::clone(&monitor_stopped);
            tokio::spawn(async move {
                monitor_cancel.cancelled().await;
                monitor_stopped.store(true, Ordering::SeqCst);
            })
        };

        let err = ProposerService::run_until_shutdown(
            &cancel,
            &ready,
            &driver,
            None,
            health_handle,
            Some(balance_monitor_handle),
        )
        .await
        .expect_err("unexpected health exit must fail the service");

        assert!(err.to_string().contains("health server exited unexpectedly"), "got: {err}");
        assert!(cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(monitor_stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_propagates_unexpected_health_error_and_panic() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver = expect_stop_driver();
        let health_handle = tokio::spawn(async { Err(eyre::eyre!("listener failed")) });

        let err = ProposerService::run_until_shutdown(
            &cancel,
            &ready,
            &driver,
            None,
            health_handle,
            None,
        )
        .await
        .expect_err("health error must fail the service");
        assert!(err.to_string().contains("health server exited with error"), "got: {err}");
        assert!(cancel.is_cancelled());

        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver = expect_stop_driver();
        let health_handle: JoinHandle<Result<()>> = tokio::spawn(async { panic!("boom") });

        let err = ProposerService::run_until_shutdown(
            &cancel,
            &ready,
            &driver,
            None,
            health_handle,
            None,
        )
        .await
        .expect_err("health panic must fail the service");
        assert!(err.to_string().contains("health server task panicked"), "got: {err}");
        assert!(cancel.is_cancelled());
    }

    fn test_service_config(rpc_url: Url, rpc_timeout: Duration) -> ProposerConfig {
        ProposerConfig {
            dry_run: true,
            prover_rpc: rpc_url.clone(),
            l1_eth_rpc: rpc_url.clone(),
            l2_eth_rpc: rpc_url.clone(),
            anchor_state_registry_addr: Address::repeat_byte(0x11),
            dispute_game_factory_addr: Address::repeat_byte(0x22),
            game_type: 1,
            poll_interval: Duration::from_secs(12),
            rpc_timeout,
            rollup_rpc: rpc_url,
            skip_tls_verify: false,
            log: LogConfig::default(),
            metrics: MetricsConfig::default(),
            health_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            admin_addr: None,
            retry: RetryConfig::new(0, Duration::from_millis(10), Duration::from_millis(10)),
            signing: None,
            tx_manager: None,
            recovery_scan_concurrency: NonZeroUsize::MIN,
        }
    }

    #[tokio::test]
    async fn run_with_cancel_exits_promptly_when_cancelled_during_startup_rpc() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind stalled RPC listener");
        let rpc_url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let _server = tokio::spawn(async move {
            if let Ok((_stream, _)) = listener.accept().await {
                let _ = accepted_tx.send(());
                // Hold the connection open without responding so the RPC hangs.
                std::future::pending::<()>().await;
            }
        });

        let cancel = CancellationToken::new();
        let trigger_cancel = cancel.clone();
        tokio::spawn(async move {
            accepted_rx.await.expect("startup RPC should connect to stalled listener");
            trigger_cancel.cancel();
        });

        let config = test_service_config(rpc_url, Duration::from_secs(60));
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            ProposerService::run_with_cancel(config, &cancel),
        )
        .await
        .expect("startup should abort promptly on cancel instead of waiting for rpc_timeout");
        assert!(result.is_ok(), "cancelled startup should return Ok: {result:?}");
    }

    #[tokio::test]
    async fn run_with_cancel_exits_immediately_when_already_cancelled() {
        let rpc_url = Url::parse("http://127.0.0.1:1").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();

        let config = test_service_config(rpc_url, Duration::from_secs(60));
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            ProposerService::run_with_cancel(config, &cancel),
        )
        .await
        .expect("pre-cancelled startup should exit immediately");
        assert!(result.is_ok(), "pre-cancelled startup should return Ok: {result:?}");
    }
}
