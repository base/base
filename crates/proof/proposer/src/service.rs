//! Full proposer service lifecycle.

use std::{future::Future, sync::Arc};

use alloy_primitives::Address;
use alloy_provider::{Provider, ProviderLayer};
use base_balance_monitor::BalanceMonitorLayer;
use base_cli_utils::RuntimeManager;
use base_health::HealthServer;
use base_proof_contracts::{
    AggregateVerifierClient, AggregateVerifierContractClient, AnchorStateRegistryClient,
    AnchorStateRegistryContractClient, DisputeGameFactoryClient, DisputeGameFactoryContractClient,
};
use base_proof_rpc::{HttpProvider, L1Client, L2Client, RollupClient, RpcClientConfig};
use base_prover_service_client::{
    ProofRequesterClient, ProofRequesterProvider, ProverServiceClientConfig,
};
use base_tx_manager::{BaseTxMetrics, NonceMode, SignerConfig, SimpleTxManager, TxManagerConfig};
use eyre::{Result, WrapErr};
use jsonrpsee::server::ServerHandle;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::{
    BoundAdminServer, Metrics,
    config::ProposerConfig,
    driver::{
        DriverConfig, DriverControlError, PipelineHandle, ProposerDriverControl, ProposerReadiness,
    },
    output_proposer::{OutputProposer, ProposalSubmitter},
    pipeline::ProvingPipeline,
    proof_collector::ProofCollector,
    proof_dispatcher::ProofDispatcher,
    proof_recovery::{ProofRecovery, ProofRecoveryConfig},
    proof_submitter::ProofSubmitter,
    proposal_intervals::IntervalResolver,
};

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
            max_in_flight_proofs = config.max_in_flight_proofs.get(),
            "Resolved configuration"
        );

        let readiness = ProposerReadiness::new();
        let health_server = HealthServer::bind(config.health_addr).await?;
        let health_handle =
            tokio::spawn(health_server.serve(readiness.ready_flag(), cancel.clone()));

        let (driver_handle, tx_manager, bound_admin, balance_monitor) = match cancel
            .run_until_cancelled(Self::init_components(config, cancel, readiness.clone()))
            .await
        {
            Some(Ok(initialized)) if !cancel.is_cancelled() => initialized,
            None | Some(Ok(_)) => {
                info!("Shutdown signal received during startup, aborting initialization");
                Self::log_health_shutdown_result(health_handle.await);
                info!("Service stopped");
                return Ok(());
            }
            Some(Err(err)) => {
                cancel.cancel();
                Self::log_health_shutdown_result(health_handle.await);
                return Err(err);
            }
        };

        if let Err(e) = driver_handle.start_proposer().await {
            if cancel.is_cancelled() {
                info!("Shutdown signal received during startup, aborting initialization");
                Self::log_health_shutdown_result(health_handle.await);
                info!("Service stopped");
                return Ok(());
            }
            cancel.cancel();
            Self::log_health_shutdown_result(health_handle.await);
            return Err(eyre::eyre!("failed to start proposer: {e}"));
        }

        let (admin_server, balance_monitor_handle) = if cancel.is_cancelled() {
            (None, None)
        } else {
            let admin_server = bound_admin.map(|server| {
                info!("Admin RPC enabled");
                server.start()
            });
            let balance_monitor_handle = balance_monitor.map(|(sender_addr, provider)| {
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
            info!(
                poll_interval = ?poll_interval,
                game_type,
                "Proposer service started"
            );
            (admin_server, balance_monitor_handle)
        };

        Self::run_until_shutdown(
            cancel,
            &readiness,
            driver_handle.as_ref(),
            move || {
                if let Some(tx_manager) = tx_manager {
                    tx_manager.close();
                }
            },
            admin_server,
            health_handle,
            balance_monitor_handle,
        )
        .await
    }

    async fn build_tx_manager<P>(
        provider: P,
        signing: SignerConfig,
        tx_config: TxManagerConfig,
        l1_chain_id: u64,
    ) -> Result<SimpleTxManager<P>>
    where
        P: Provider + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        let tx_manager = SimpleTxManager::new(
            provider,
            signing,
            tx_config,
            l1_chain_id,
            Arc::new(BaseTxMetrics::new("proposer")),
        )
        .await
        .wrap_err("failed to construct tx manager")?
        // The proposer submits transactions serially. After a restart or send
        // timeout leaves a tx pending at the `latest` nonce, reprice the first
        // send to replace it instead of looping on `ReplacementUnderpriced`.
        .with_nonce_mode(NonceMode::ReplacePending);
        Ok(tx_manager)
    }

    async fn init_components(
        config: ProposerConfig,
        cancel: &CancellationToken,
        readiness: ProposerReadiness,
    ) -> Result<(
        Arc<dyn ProposerDriverControl>,
        Option<SimpleTxManager<HttpProvider>>,
        Option<BoundAdminServer>,
        Option<(Address, HttpProvider)>,
    )> {
        if config.tx_manager.as_ref().is_some_and(|tx| tx.tx_send_timeout.is_zero()) {
            eyre::bail!("tx-manager.tx-send-timeout must be greater than 0");
        }

        let l1_config = RpcClientConfig::new(config.l1_eth_rpc.clone())
            .with_timeout(config.rpc_timeout)
            .with_retry_config(config.retry)
            .with_skip_tls_verify(config.skip_tls_verify)
            .with_metrics_prefix("base_proposer");
        let l1_client = Arc::new(L1Client::new(l1_config)?);
        info!(endpoint = %config.l1_eth_rpc.origin().ascii_serialization(), "L1 client initialized");

        let l2_config = RpcClientConfig::new(config.l2_eth_rpc.clone())
            .with_timeout(config.rpc_timeout)
            .with_retry_config(config.retry)
            .with_skip_tls_verify(config.skip_tls_verify)
            .with_metrics_prefix("base_proposer");
        let l2_client = Arc::new(L2Client::new(l2_config)?);
        info!(endpoint = %config.l2_eth_rpc.origin().ascii_serialization(), "L2 client initialized");

        let rollup_config = RpcClientConfig::new(config.rollup_rpc.clone())
            .with_timeout(config.rpc_timeout)
            .with_retry_config(config.retry)
            .with_skip_tls_verify(config.skip_tls_verify)
            .with_metrics_prefix("base_proposer");
        let rollup_client = Arc::new(RollupClient::new(rollup_config)?);
        info!(endpoint = %config.rollup_rpc.origin().ascii_serialization(), "Rollup client initialized");

        let prover_service_config = ProverServiceClientConfig::new(config.prover_rpc.to_string())
            .with_request_timeout(config.rpc_timeout)
            .with_retry_config(config.retry);
        let proof_requester = ProofRequesterClient::connect(&prover_service_config)
            .wrap_err("failed to create prover-service requester client")?;
        let proof_requester: Arc<dyn ProofRequesterProvider> = Arc::new(proof_requester);
        info!(
            endpoint = %config.prover_rpc.origin().ascii_serialization(),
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
        let anchor_block = anchor_registry.anchor_snapshot().await?.anchor_root.l2_block_number;
        let startup_intervals = intervals.for_starting_block(anchor_block).await?;
        info!(
            anchor_block,
            block_interval = startup_intervals.block_interval,
            intermediate_block_interval = startup_intervals.intermediate_block_interval,
            "Validated proposal interval resolver"
        );
        let (output_proposer, proposer_address, tx_manager, balance_monitor) = if config.dry_run {
            info!("Dry-run mode enabled - proofs will be sourced but NOT submitted onchain");
            (Arc::new(crate::DryRunProposer) as Arc<dyn OutputProposer>, None, None, None)
        } else {
            let signing = config
                .signing
                .ok_or_else(|| eyre::eyre!("signing config required when not in dry-run mode"))?;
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

            let l1_chain_id =
                l1_tx_provider.get_chain_id().await.wrap_err("failed to fetch L1 chain ID")?;
            let tx_manager =
                Self::build_tx_manager(l1_tx_provider.clone(), signing, tx_config, l1_chain_id)
                    .await?;
            info!(addr = %sender_addr, "Transaction manager initialized");

            let submitter = ProposalSubmitter::new(
                tx_manager.clone(),
                config.dispute_game_factory_addr,
                config.game_type,
            );
            let balance_monitor = config.metrics.enabled.then_some((sender_addr, l1_tx_provider));
            (
                Arc::new(submitter) as Arc<dyn OutputProposer>,
                Some(sender_addr),
                Some(tx_manager),
                balance_monitor,
            )
        };
        info!("Output proposer initialized");

        let driver_config = DriverConfig {
            poll_interval: config.poll_interval,
            recovery_scan_concurrency: config.recovery_scan_concurrency,
            max_in_flight_proofs: config.max_in_flight_proofs,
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
            &driver_config,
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
            driver_config.proposer_address,
        );
        let pipeline = ProvingPipeline::new(
            driver_config,
            proof_dispatcher,
            proof_recovery,
            proof_collector,
            readiness,
        );
        info!("Proving pipeline initialized");
        let driver_handle: Arc<dyn ProposerDriverControl> =
            Arc::new(PipelineHandle::new(pipeline, cancel.clone()));

        // Bind the admin socket before starting the pipeline so port conflicts fail fast
        // without launching a proving session; serving starts only after `start_proposer`.
        let bound_admin = if let Some(admin_addr) = config.admin_addr {
            Some(
                crate::admin::ProposerAdminApiServerImpl::bind(
                    admin_addr,
                    Arc::clone(&driver_handle),
                )
                .await?,
            )
        } else {
            None
        };

        Ok((driver_handle, tx_manager, bound_admin, balance_monitor))
    }

    fn log_health_shutdown_result(result: std::result::Result<Result<()>, JoinError>) {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "Health server error during shutdown"),
            Err(e) => warn!(error = %e, "Health server task panicked"),
        }
    }

    async fn run_until_shutdown<F, C>(
        cancel: &CancellationToken,
        readiness: &ProposerReadiness,
        driver_handle: &dyn ProposerDriverControl,
        close_tx_manager: C,
        admin_server: Option<ServerHandle>,
        health_handle: F,
        balance_monitor_handle: Option<JoinHandle<()>>,
    ) -> Result<()>
    where
        F: Future<Output = std::result::Result<Result<()>, JoinError>>,
        C: FnOnce(),
    {
        tokio::pin!(health_handle);
        let (health_exited, health_exit) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("Shutdown requested, stopping service...");
                (false, None)
            }
            result = &mut health_handle => {
                if cancel.is_cancelled() {
                    info!("Shutdown requested, stopping service...");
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

        readiness.mark_stopped();
        Metrics::up().set(0.0);
        // Stop accepting new admin RPCs before closing the tx manager and draining the pipeline.
        if let Some(admin_server) = admin_server.as_ref() {
            let _ = admin_server.stop();
        }
        // Unblock any in-flight `tx_manager.send()` / receipt poll before joining the pipeline.
        close_tx_manager();

        // Unconditional: a run that exited on the shutdown signal still needs joining.
        let pipeline_panic = match driver_handle.stop_proposer().await {
            Ok(()) => None,
            Err(DriverControlError::NotRunning) => {
                info!("Proposer driver was already stopped");
                None
            }
            Err(DriverControlError::Panicked(panic)) => {
                error!(panic = %panic, "Proving pipeline panicked during run");
                Some(panic)
            }
            Err(err) => {
                warn!(error = %err, "Unexpected error stopping proposer driver");
                None
            }
        };

        if let Some(admin_server) = admin_server {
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
        if let Some(panic) = pipeline_panic {
            return Err(DriverControlError::Panicked(panic).into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        future::poll_fn,
        net::{Ipv4Addr, SocketAddr},
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        task::Poll,
        time::Duration,
    };

    use alloy_primitives::B256;
    use alloy_provider::{ProviderBuilder, RootProvider, mock::Asserter};
    use alloy_rpc_types_eth::{Block, Transaction};
    use alloy_signer_local::PrivateKeySigner;
    use async_trait::async_trait;
    use base_health::HealthServer;
    use base_proof_primitives::ProofRequest;
    use base_prover_service_client::ProofRequesterProvider;
    use base_tx_manager::{
        NoopTxMetrics, SignerConfig, TxCandidate, TxManager, TxManagerConfig, TxManagerError,
    };
    use clap::Parser;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::Notify,
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        cli::Cli,
        driver::MockProposerDriverControl,
        proof_adapter::ProposerProofAdapter,
        test_utils::{
            MockAggregateVerifier, MockAnchorStateRegistry, MockDisputeGameFactory, MockL1, MockL2,
            MockProofRequester, MockRollupClient, PanicOnDemandRollup, test_anchor_root,
            test_fixed_interval_resolver, test_proof_request, test_sync_status,
        },
    };

    fn expect_stop_driver() -> MockProposerDriverControl {
        let mut driver = MockProposerDriverControl::new();
        driver.expect_stop_proposer().times(1).returning(|| Ok(()));
        driver
    }

    fn ready_readiness() -> ProposerReadiness {
        let readiness = ProposerReadiness::new();
        readiness.mark_running();
        readiness.record_recovery_success();
        readiness
    }

    #[tokio::test]
    async fn run_until_shutdown_drains_health_and_balance_monitor_on_cancel() {
        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
        let driver = expect_stop_driver();

        let health_server = HealthServer::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind loopback health listener");
        let health_handle =
            tokio::spawn(health_server.serve(readiness.ready_flag(), cancel.clone()));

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
            &readiness,
            &driver,
            || {},
            None,
            health_handle,
            Some(balance_monitor_handle),
        )
        .await;

        assert!(result.is_ok(), "clean cancellation should return Ok: {result:?}");
        assert!(!readiness.is_ready());
        assert!(monitor_stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_prefers_cancel_when_health_already_exited() {
        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
        let driver = expect_stop_driver();
        let health_handle = tokio::spawn(async { Ok(()) });
        tokio::task::yield_now().await;

        cancel.cancel();
        let result = ProposerService::run_until_shutdown(
            &cancel,
            &readiness,
            &driver,
            || {},
            None,
            health_handle,
            None,
        )
        .await;

        assert!(result.is_ok(), "cancel should win when both arms are ready: {result:?}");
        assert!(!readiness.is_ready());
    }

    #[tokio::test]
    async fn run_until_shutdown_treats_raced_health_exit_during_cancel_as_ok() {
        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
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
            &readiness,
            &driver,
            || {},
            None,
            health_future,
            None,
        )
        .await;

        assert!(result.is_ok(), "raced health exit during cancel should return Ok: {result:?}");
        assert_eq!(health_polls.load(Ordering::SeqCst), 1);
        assert!(!readiness.is_ready());
    }

    #[tokio::test]
    async fn run_until_shutdown_cancels_service_and_errors_on_unexpected_health_ok() {
        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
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
            &readiness,
            &driver,
            || {},
            None,
            health_handle,
            Some(balance_monitor_handle),
        )
        .await
        .expect_err("unexpected health exit must fail the service");

        assert!(err.to_string().contains("health server exited unexpectedly"), "got: {err}");
        assert!(cancel.is_cancelled());
        assert!(!readiness.is_ready());
        assert!(monitor_stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_propagates_unexpected_health_error_and_panic() {
        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
        let driver = expect_stop_driver();
        let health_handle = tokio::spawn(async { Err(eyre::eyre!("listener failed")) });

        let err = ProposerService::run_until_shutdown(
            &cancel,
            &readiness,
            &driver,
            || {},
            None,
            health_handle,
            None,
        )
        .await
        .expect_err("health error must fail the service");
        assert!(err.to_string().contains("health server exited with error"), "got: {err}");
        assert!(cancel.is_cancelled());

        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
        let driver = expect_stop_driver();
        let health_handle: JoinHandle<Result<()>> = tokio::spawn(async { panic!("boom") });

        let err = ProposerService::run_until_shutdown(
            &cancel,
            &readiness,
            &driver,
            || {},
            None,
            health_handle,
            None,
        )
        .await
        .expect_err("health panic must fail the service");
        assert!(err.to_string().contains("health server task panicked"), "got: {err}");
        assert!(cancel.is_cancelled());
    }

    fn dry_run_test_config(l1_rpc: &str) -> ProposerConfig {
        let cli = Cli::try_parse_from([
            "proposer",
            "--dry-run",
            "--prover-rpc",
            "http://127.0.0.1:1",
            "--l1-eth-rpc",
            l1_rpc,
            "--l2-eth-rpc",
            "http://127.0.0.1:1",
            "--rollup-rpc",
            "http://127.0.0.1:1",
            "--anchor-state-registry-addr",
            "0x1234567890123456789012345678901234567890",
            "--dispute-game-factory-addr",
            "0x2234567890123456789012345678901234567890",
            "--game-type",
            "1",
            "--rpc-timeout",
            "30s",
            "--rpc-max-retries",
            "0",
        ])
        .expect("parse test proposer CLI");
        let mut config = ProposerConfig::from_cli(cli).expect("build test proposer config");
        config.health_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        config
    }

    #[tokio::test]
    async fn run_with_cancel_exits_cleanly_when_cancelled_during_startup_rpc() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind stalled L1 listener");
        let l1_addr = listener.local_addr().expect("stalled L1 addr");
        let accepted = Arc::new(Notify::new());
        let accepted_clone = Arc::clone(&accepted);
        let listener_handle = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept startup RPC connection");
            accepted_clone.notify_one();
            std::future::pending::<()>().await;
        });

        let config = dry_run_test_config(&format!("http://{l1_addr}"));
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let run_handle =
            tokio::spawn(
                async move { ProposerService::run_with_cancel(config, &run_cancel).await },
            );

        tokio::time::timeout(Duration::from_secs(5), accepted.notified())
            .await
            .expect("startup RPC should connect to stalled L1 listener");
        cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(2), run_handle)
            .await
            .expect("cancelled startup should return promptly before 30s RPC timeout")
            .expect("service task should not panic");
        assert!(result.is_ok(), "cancelled startup should return Ok: {result:?}");

        listener_handle.abort();
        let _ = listener_handle.await;
    }

    #[tokio::test]
    async fn run_with_cancel_l1_read_provider_respects_rpc_timeout() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind stalled L1 listener");
        let l1_addr = listener.local_addr().expect("stalled L1 addr");
        // Accept every connection and hold it open without ever responding.
        let listener_handle = tokio::spawn(async move {
            let mut streams = Vec::new();
            loop {
                let (stream, _) = listener.accept().await.expect("accept startup RPC connection");
                streams.push(stream);
            }
        });

        let mut config = dry_run_test_config(&format!("http://{l1_addr}"));
        config.rpc_timeout = Duration::from_millis(150);

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            ProposerService::run_with_cancel(config, &CancellationToken::new()),
        )
        .await
        .expect("ProposerService should fail within rpc_timeout instead of hanging")
        .expect_err("stalled startup L1 read should fail");
        assert!(
            err.chain().any(|cause| {
                cause.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout)
            }),
            "expected reqwest timeout cause in startup error chain, got: {err:#}"
        );

        listener_handle.abort();
        let _ = listener_handle.await;
    }

    #[tokio::test]
    async fn run_until_shutdown_closes_tx_manager_before_stopping_driver() {
        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
        let closed = Arc::new(AtomicBool::new(false));
        let closed_for_driver = Arc::clone(&closed);
        let mut driver = MockProposerDriverControl::new();
        driver.expect_stop_proposer().times(1).returning(move || {
            assert!(
                closed_for_driver.load(Ordering::SeqCst),
                "tx manager must close before stopping driver"
            );
            Ok(())
        });

        let health_handle = tokio::spawn(async { Ok(()) });
        cancel.cancel();

        let closed_for_cb = Arc::clone(&closed);
        let result = ProposerService::run_until_shutdown(
            &cancel,
            &readiness,
            &driver,
            move || closed_for_cb.store(true, Ordering::SeqCst),
            None,
            health_handle,
            None,
        )
        .await;

        assert!(result.is_ok(), "clean shutdown should return Ok: {result:?}");
        assert!(closed.load(Ordering::SeqCst));
        assert!(!readiness.is_ready());
    }

    #[tokio::test]
    async fn run_until_shutdown_succeeds_when_driver_already_stopped() {
        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
        let mut driver = MockProposerDriverControl::new();
        driver.expect_stop_proposer().times(1).returning(|| Err(DriverControlError::NotRunning));
        let health_handle = tokio::spawn(async { Ok(()) });
        cancel.cancel();

        let result = ProposerService::run_until_shutdown(
            &cancel,
            &readiness,
            &driver,
            || {},
            None,
            health_handle,
            None,
        )
        .await;

        assert!(result.is_ok(), "shutdown when already stopped should return Ok: {result:?}");
        assert!(!readiness.is_ready());
    }

    /// Hand-rolled fake because `mockall::automock` cannot pause inside an
    /// `#[async_trait]` method while the test observes `admin_server.stopped()` concurrently.
    #[derive(Debug, Default)]
    struct BlockingStopDriver {
        entered: Notify,
        released: CancellationToken,
    }

    #[async_trait]
    impl ProposerDriverControl for BlockingStopDriver {
        async fn start_proposer(&self) -> Result<(), DriverControlError> {
            Ok(())
        }

        async fn stop_proposer(&self) -> Result<(), DriverControlError> {
            self.entered.notify_one();
            self.released.cancelled().await;
            Ok(())
        }

        fn is_running(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn run_until_shutdown_stops_admin_server_before_stopping_driver() {
        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
        let admin_driver = Arc::new(MockProposerDriverControl::new());
        let admin_server = crate::admin::ProposerAdminApiServerImpl::spawn(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            admin_driver,
        )
        .await
        .expect("spawn admin RPC server");
        let admin_observer = admin_server.clone();

        let driver = Arc::new(BlockingStopDriver::default());
        let health_handle = tokio::spawn(async { Ok(()) });
        cancel.cancel();

        let shutdown_task = tokio::spawn({
            let cancel = cancel.clone();
            let readiness = readiness.clone();
            let driver = Arc::clone(&driver);
            async move {
                ProposerService::run_until_shutdown(
                    &cancel,
                    &readiness,
                    driver.as_ref(),
                    || {},
                    Some(admin_server),
                    health_handle,
                    None,
                )
                .await
            }
        });

        driver.entered.notified().await;
        tokio::time::timeout(Duration::from_secs(2), admin_observer.stopped())
            .await
            .expect("admin server must stop accepting requests while driver is draining");

        driver.released.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), shutdown_task)
            .await
            .expect("shutdown should finish once driver stops")
            .expect("shutdown task should not panic");
        assert!(result.is_ok(), "clean shutdown should return Ok: {result:?}");
    }

    #[tokio::test]
    async fn run_until_shutdown_unblocks_in_flight_admin_stop_proposer() {
        let cancel = CancellationToken::new();
        let readiness = ready_readiness();
        let driver = Arc::new(BlockingStopDriver::default());
        let bound_admin = crate::admin::ProposerAdminApiServerImpl::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            Arc::clone(&driver) as Arc<dyn ProposerDriverControl>,
        )
        .await
        .expect("bind admin RPC server");
        let admin_addr = bound_admin.local_addr();
        let admin_server = bound_admin.start();

        let entered = driver.entered.notified();
        let rpc_task = tokio::spawn(async move {
            let mut stream = TcpStream::connect(admin_addr).await.expect("connect to admin server");
            let body = r#"{"jsonrpc":"2.0","id":1,"method":"admin_stopProposer","params":[]}"#;
            let req = format!(
                "POST / HTTP/1.1\r\nHost: {admin_addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            );
            stream.write_all(req.as_bytes()).await.expect("write admin RPC request");
            let mut response = String::new();
            stream.read_to_string(&mut response).await.expect("read admin RPC response");
            response
        });

        // Wait until the admin RPC is actively blocked inside `stop_proposer`.
        entered.await;

        let health_handle = tokio::spawn(async { Ok(()) });
        cancel.cancel();

        let driver_for_close = Arc::clone(&driver);
        let shutdown_result = tokio::time::timeout(
            Duration::from_secs(2),
            ProposerService::run_until_shutdown(
                &cancel,
                &readiness,
                driver.as_ref(),
                move || driver_for_close.released.cancel(),
                Some(admin_server),
                health_handle,
                None,
            ),
        )
        .await
        .expect("shutdown must not deadlock with an in-flight admin_stopProposer RPC");
        assert!(shutdown_result.is_ok(), "clean shutdown should return Ok: {shutdown_result:?}");

        let response = tokio::time::timeout(Duration::from_secs(2), rpc_task)
            .await
            .expect("in-flight admin RPC should complete once tx manager closes")
            .expect("admin RPC task should not panic");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "unexpected response: {response}");
        assert!(response.contains(r#""result":null"#), "unexpected response body: {response}");
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn run_until_shutdown_resets_up_gauge_to_zero() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        ::metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                Metrics::up().set(1.0);
                let cancel = CancellationToken::new();
                let readiness = ready_readiness();
                let driver = expect_stop_driver();
                let health_handle = tokio::spawn(async { Ok(()) });
                cancel.cancel();

                ProposerService::run_until_shutdown(
                    &cancel,
                    &readiness,
                    &driver,
                    || {},
                    None,
                    health_handle,
                    None,
                )
                .await
                .expect("clean shutdown should return Ok");
            });
        });

        let up_value = snapshotter.snapshot().into_vec().into_iter().find_map(|(ck, _, _, v)| {
            (ck.kind() == MetricKind::Gauge && ck.key().name() == "base_proposer.up")
                .then(|| match v {
                    DebugValue::Gauge(g) => Some(g.into_inner()),
                    _ => None,
                })
                .flatten()
        });
        assert_eq!(up_value, Some(0.0));
    }

    #[tokio::test]
    async fn init_components_rejects_zero_tx_send_timeout() {
        let mut config = dry_run_test_config("http://127.0.0.1:8545");
        config.tx_manager = Some(TxManagerConfig::default());
        let err = ProposerService::init_components(
            config,
            &CancellationToken::new(),
            ProposerReadiness::new(),
        )
        .await
        .err()
        .expect("zero tx_send_timeout should fail fast before RPC initialization");
        assert!(err.to_string().contains("tx-send-timeout"), "unexpected error: {err}");
    }

    async fn spawn_stalled_l1_tx_rpc() -> (SocketAddr, Arc<Notify>) {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind stalled L1 RPC listener");
        let addr = listener.local_addr().expect("read stalled L1 RPC addr");
        let tx_published = Arc::new(Notify::new());
        let tx_published_server = Arc::clone(&tx_published);
        tokio::spawn(async move {
            let mut block = Block::<Transaction>::default();
            block.header.base_fee_per_gas = Some(1_000_000_000);
            let block_json = serde_json::to_value(&block).expect("serialize mock block");
            let tx_hash = format!("{:#x}", B256::repeat_byte(0x11));
            let handle_one = |req: &serde_json::Value| -> serde_json::Value {
                let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let method = req.get("method").and_then(serde_json::Value::as_str).unwrap_or("");
                let result = match method {
                    "eth_chainId" | "eth_blockNumber" => serde_json::json!("0x1"),
                    "eth_maxPriorityFeePerGas" => serde_json::json!("0x3b9aca00"),
                    "eth_getBlockByNumber" => block_json.clone(),
                    "eth_estimateGas" => serde_json::json!("0x5208"),
                    "eth_getTransactionCount" => serde_json::json!("0x0"),
                    "eth_sendRawTransaction" => {
                        tx_published_server.notify_one();
                        serde_json::json!(tx_hash)
                    }
                    "eth_getTransactionReceipt" => serde_json::Value::Null,
                    other => panic!("unexpected L1 JSON-RPC method: {other}"),
                };
                serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result })
            };
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0_u8; 1024];
                let header_end = loop {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break None,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                        }
                    }
                };
                let Some(header_end) = header_end else { continue };
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_len {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let Ok(req) = serde_json::from_slice::<serde_json::Value>(
                    &buf[header_end..buf.len().min(header_end + content_len)],
                ) else {
                    continue;
                };
                let resp = match &req {
                    serde_json::Value::Array(items) => {
                        serde_json::Value::Array(items.iter().map(handle_one).collect())
                    }
                    _ => handle_one(&req),
                };
                let body = resp.to_string();
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = stream.write_all(http.as_bytes()).await;
            }
        });
        (addr, tx_published)
    }

    async fn spawn_real_tx_manager_pipeline<R: base_proof_rpc::RollupProvider + 'static>(
        rollup: Arc<R>,
    ) -> (SimpleTxManager<HttpProvider>, PipelineHandle<R>, CancellationToken, ProposerReadiness)
    {
        let (rpc_addr, tx_published) = spawn_stalled_l1_tx_rpc().await;
        let provider = RootProvider::new_http(
            format!("http://{rpc_addr}").parse().expect("valid loopback URL"),
        );
        let tx_config = TxManagerConfig {
            tx_send_timeout: Duration::from_secs(600),
            resubmission_timeout: Duration::from_secs(60),
            receipt_query_interval: Duration::from_secs(60),
            ..TxManagerConfig::default()
        };
        let tx_manager = SimpleTxManager::new(
            provider,
            SignerConfig::local(PrivateKeySigner::random()),
            tx_config,
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("construct real SimpleTxManager");

        let target_block = 100;
        let proof_requester = Arc::new(MockProofRequester::default());
        let proof_request = ProofRequest {
            claimed_l2_output_root: B256::repeat_byte(target_block as u8),
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        proof_requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("dispatch test proof session");

        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let anchor_registry: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let factory: Arc<dyn DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::default());
        let verifier: Arc<dyn AggregateVerifierClient> =
            Arc::new(MockAggregateVerifier::default().client());
        let config =
            DriverConfig { poll_interval: Duration::from_millis(20), ..Default::default() };
        let intervals = test_fixed_interval_resolver(target_block, target_block);
        let output_proposer: Arc<dyn OutputProposer> = Arc::new(ProposalSubmitter::new(
            tx_manager.clone(),
            Address::repeat_byte(0xAA),
            config.game_type,
        ));
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester) as Arc<dyn ProofRequesterProvider>,
            Arc::<MockL1>::clone(&l1),
            l2,
            Arc::clone(&rollup) as Arc<dyn base_proof_rpc::RollupProvider>,
            Arc::clone(&intervals),
            &config,
        );
        let proof_submitter = ProofSubmitter::new(
            output_proposer,
            Arc::clone(&rollup) as Arc<dyn base_proof_rpc::RollupProvider>,
            Arc::clone(&factory),
            verifier,
            Arc::clone(&intervals),
            &config,
        );
        let proof_recovery = Arc::new(ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: config.game_type,
                anchor_state_registry_address: config.anchor_state_registry_address,
                scan_concurrency: config.recovery_scan_concurrency,
            },
            Arc::clone(&rollup) as Arc<dyn base_proof_rpc::RollupProvider>,
            anchor_registry,
            factory,
            Arc::clone(&intervals),
        ));
        let proof_collector = ProofCollector::new(
            proof_requester,
            rollup,
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        let readiness = ProposerReadiness::new();
        let pipeline = ProvingPipeline::new(
            config,
            proof_dispatcher,
            proof_recovery,
            proof_collector,
            readiness.clone(),
        );
        let cancel = CancellationToken::new();
        let driver = PipelineHandle::new(pipeline, cancel.clone());
        let published = tx_published.notified();
        driver.start_proposer().await.expect("start pipeline");
        tokio::time::timeout(Duration::from_secs(5), published)
            .await
            .expect("SimpleTxManager should publish the proposal transaction");
        (tx_manager, driver, cancel, readiness)
    }

    async fn run_real_tx_manager_shutdown_scenario() {
        let rollup = Arc::new(MockRollupClient {
            sync_status: test_sync_status(200, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        let (tx_manager, driver, cancel, readiness) = spawn_real_tx_manager_pipeline(rollup).await;
        assert!(readiness.is_ready(), "pipeline should be ready after healthy recovery tick");

        let health_handle = tokio::spawn(async { Ok(()) });
        let tx_manager_for_close = tx_manager.clone();
        cancel.cancel();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            ProposerService::run_until_shutdown(
                &cancel,
                &readiness,
                &driver,
                move || tx_manager_for_close.close(),
                None,
                health_handle,
                None,
            ),
        )
        .await
        .expect("closing real SimpleTxManager must unblock shutdown before tx_send_timeout");
        assert!(result.is_ok(), "clean shutdown should return Ok: {result:?}");
        assert!(tx_manager.is_closed(), "tx_manager should be closed by shutdown");
        assert!(!driver.is_running(), "pipeline should be stopped after shutdown");
        assert!(!readiness.is_ready(), "readiness should be cleared after shutdown");
    }

    #[cfg(not(feature = "metrics"))]
    #[tokio::test]
    async fn run_until_shutdown_closes_real_tx_manager_and_drains_pipeline() {
        run_real_tx_manager_shutdown_scenario().await;
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn run_until_shutdown_closes_real_tx_manager_and_drains_pipeline_without_errors() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        ::metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(run_real_tx_manager_shutdown_scenario());
        });
        let snapshot = snapshotter.snapshot().into_vec();
        let errors_incremented = snapshot.iter().any(|(ck, _, _, value)| {
            ck.kind() == MetricKind::Counter
                && ck.key().name() == "base_proposer.errors_total"
                && matches!(value, DebugValue::Counter(count) if *count > 0)
        });
        assert!(
            !errors_incremented,
            "clean shutdown via SimpleTxManager::close() must not increment errors_total",
        );
    }

    #[tokio::test]
    async fn run_until_shutdown_closes_real_tx_manager_and_errors_on_pipeline_panic() {
        let rollup = Arc::new(PanicOnDemandRollup::toggleable(
            MockRollupClient {
                sync_status: test_sync_status(200, B256::ZERO),
                output_roots: HashMap::new(),
                max_safe_block: None,
            },
            "simulated recovery panic with in-flight tx",
        ));
        let (tx_manager, driver, cancel, readiness) =
            spawn_real_tx_manager_pipeline(Arc::clone(&rollup)).await;
        assert!(readiness.is_ready(), "pipeline should be ready after healthy recovery tick");

        // Trigger a recovery panic while `SimpleTxManager` is awaiting the L1 receipt.
        // Without any external cancel signal, the service must cancel shutdown, close the
        // tx manager to unblock the in-flight tx cleanly, drain the pipeline, and return Err.
        rollup.should_panic.store(true, Ordering::SeqCst);

        let health_cancel = cancel.clone();
        let health_handle = tokio::spawn(async move {
            health_cancel.cancelled().await;
            Ok(())
        });
        let tx_manager_for_close = tx_manager.clone();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            ProposerService::run_until_shutdown(
                &cancel,
                &readiness,
                &driver,
                move || tx_manager_for_close.close(),
                None,
                health_handle,
                None,
            ),
        )
        .await
        .expect("pipeline panic must close real SimpleTxManager and exit before tx_send_timeout")
        .expect_err("pipeline panic must fail ProposerService");

        assert!(err.to_string().contains("recovery loop panicked"), "got: {err}");
        assert!(err.to_string().contains("simulated recovery panic"), "got: {err}");
        assert!(cancel.is_cancelled());
        assert!(!readiness.is_ready());
        assert!(tx_manager.is_closed(), "tx_manager should be closed by panic shutdown");
        assert!(!driver.is_running(), "pipeline should be stopped after panic shutdown");
    }

    #[tokio::test]
    async fn tx_manager_reprices_initial_replacement_underpriced() {
        let asserter = Asserter::new();
        let mut block: Block = Block::default();
        block.header.base_fee_per_gas = Some(1_000_000_000);

        // SimpleTxManager::new chain_id check
        asserter.push_success(&1u64);
        // First send: tip, latest block, gas estimate, nonce 0, refused as underpriced
        asserter.push_success(&1_000_000_000u128);
        asserter.push_success(&Some(&block));
        asserter.push_success(&21_000u64);
        asserter.push_success(&0u64);
        asserter.push_failure_msg("replacement transaction underpriced");
        // Reprice under NonceMode::ReplacePending: tip, latest block, replacement publish
        asserter.push_success(&1_000_000_000u128);
        asserter.push_success(&Some(&block));
        asserter.push_failure_msg("insufficient funds for gas * price + value");

        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        let tx_config = TxManagerConfig {
            publish_retry_delay: Duration::from_millis(1),
            ..TxManagerConfig::default()
        };
        let manager = ProposerService::build_tx_manager(
            provider,
            SignerConfig::local(PrivateKeySigner::random()),
            tx_config,
            1,
        )
        .await
        .expect("tx manager should build");

        assert!(!manager.nonce_manager().uses_pending_tag());

        let err = manager
            .send(TxCandidate {
                to: Some(Address::repeat_byte(0x42)),
                gas_limit: 21_000,
                ..Default::default()
            })
            .await
            .expect_err("replacement publish should surface insufficient funds");

        assert_eq!(err, TxManagerError::InsufficientFunds);
        assert!(asserter.read_q().is_empty(), "every mocked reprice response should be consumed");
    }
}
