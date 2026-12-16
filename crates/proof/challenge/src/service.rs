//! Full challenger service lifecycle.

use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_provider::{Provider, ProviderBuilder, RootProvider};
use base_balance_monitor::BalanceMonitorLayer;
use base_cli_utils::RuntimeManager;
use base_health::HealthServer;
use base_proof_contracts::{
    AggregateVerifierClient, AggregateVerifierContractClient, AnchorStateRegistryClient,
    AnchorStateRegistryContractClient, DisputeGameFactoryClient, DisputeGameFactoryContractClient,
    resolve_intervals,
};
use base_proof_rpc::{L1Client, L1ClientConfig, L1Provider, L2Client, L2ClientConfig, L2Provider};
use base_prover_service_client::{ProofRequesterClient, ProverServiceClientConfig};
use base_runtime::TokioRuntime;
use base_tx_manager::{BaseTxMetrics, SimpleTxManager};
use eyre::Result;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    AnchorUpdater, BondManager, BondManagerConfig, ChallengeSubmitter, ChallengerConfig,
    ChallengerMetrics, Driver, DriverComponents, GameScanner, OutputValidator,
};

/// Top-level challenger service.
#[derive(Debug)]
pub struct ChallengerService;

impl ChallengerService {
    /// Maximum time to wait for `driver` to exit after shutdown begins before
    /// force-closing the shared [`SimpleTxManager`].
    ///
    /// Once `driver` exits (or this timeout elapses), [`SimpleTxManager::close`]
    /// wakes any in-flight receipt wait immediately. This timeout caps graceful
    /// draining well before SIGKILL if `driver` is blocked behind a slow or
    /// unconfirmable transaction.
    pub const DEFAULT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

    /// Maximum time to wait for remaining tasks (`driver`, `anchor updater`,
    /// `bond manager`) to exit after [`SimpleTxManager`] has been closed before
    /// aborting them.
    ///
    /// Bounds shutdown symmetrically even if any task is stuck inside an
    /// uncancellable RPC call after transaction submission has already been
    /// closed.
    pub const DEFAULT_TASK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

    /// Runs the full challenger service lifecycle.
    ///
    /// # Errors
    ///
    /// Returns an error if RPC clients cannot connect or onchain
    /// configuration is invalid.
    pub async fn run(config: ChallengerConfig) -> Result<()> {
        // Install the default rustls CryptoProvider before any TLS connections are created.
        let _ = rustls::crypto::ring::default_provider().install_default();

        info!(version = env!("CARGO_PKG_VERSION"), "Challenger starting");

        let cancel = CancellationToken::new();
        let signal_handle = RuntimeManager::install_signal_handler(cancel.clone());

        let sender_addr = config.signing.address();
        let l1_rpc_url = config.l1_eth_rpc.clone();
        let l1_provider = if config.metrics.enabled {
            let (layer, mut balance_rx) = BalanceMonitorLayer::new(
                sender_addr,
                cancel.clone(),
                BalanceMonitorLayer::DEFAULT_POLL_INTERVAL,
            );
            let provider = ProviderBuilder::new().layer(layer).connect_http(l1_rpc_url.clone());
            tokio::spawn(async move {
                while balance_rx.changed().await.is_ok() {
                    ChallengerMetrics::account_balance_wei()
                        .set(f64::from(*balance_rx.borrow_and_update()));
                }
            });
            info!(%sender_addr, "Balance monitor started");
            provider
        } else {
            ProviderBuilder::new().connect_http(l1_rpc_url.clone())
        };
        let chain_id = l1_provider
            .get_chain_id()
            .await
            .map_err(|e| eyre::eyre!("failed to fetch L1 chain ID: {e}"))?;
        let tx_manager = SimpleTxManager::new(
            l1_provider,
            config.signing,
            config.tx_manager,
            chain_id,
            Arc::new(BaseTxMetrics::new("challenger")),
        )
        .await
        .map_err(|e| eyre::eyre!("failed to construct tx manager: {e}"))?;
        // Driver, AnchorUpdater, and BondManager share one SimpleTxManager, serialized
        // through ChallengeSubmitter's FIFO send mutex so TxManager::send() stays
        // single-flight (gas estimation runs before nonce allocation, avoiding both
        // concurrent SendTimeout nonce-reset collisions and pre-publish nonce-gap
        // deadlocks). Running AnchorUpdater and BondManager in the background keeps
        // maintenance reads and tx confirmation waits out of Driver::step(), while the
        // finite tx_send_timeout default (10m) bounds worst-case shared-EOA waits; a
        // dedicated bond signer remains a follow-up to remove EOA contention altogether.
        let submitter = ChallengeSubmitter::new(tx_manager.clone());

        let read_provider = RootProvider::new_http(l1_rpc_url.clone());
        let factory_client = DisputeGameFactoryContractClient::new(
            config.dispute_game_factory_addr,
            read_provider.clone(),
        );
        info!(
            address = %config.dispute_game_factory_addr,
            "DisputeGameFactory client initialized"
        );

        let verifier_client = AggregateVerifierContractClient::new(read_provider.clone());
        let anchor_registry_client = AnchorStateRegistryContractClient::new(
            config.anchor_state_registry_addr,
            read_provider,
        );
        info!(
            address = %config.anchor_state_registry_addr,
            "AnchorStateRegistry client initialized"
        );
        let anchor_block =
            anchor_registry_client.anchor_snapshot().await?.anchor_root.l2_block_number;
        let (block_interval, intermediate_block_interval) =
            resolve_intervals(&factory_client, &verifier_client, config.game_type, anchor_block)
                .await?;
        info!(
            anchor_block,
            block_interval,
            intermediate_block_interval,
            "resolved proposal intervals at anchor block"
        );

        let factory_client: Arc<dyn DisputeGameFactoryClient> = Arc::new(factory_client);
        let verifier_client: Arc<dyn AggregateVerifierClient> = Arc::new(verifier_client);
        let anchor_registry_client: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(anchor_registry_client);

        let l2_client = Arc::new(L2Client::new(L2ClientConfig::new(config.l2_eth_rpc.clone()))?);
        info!(endpoint = %config.l2_eth_rpc, "L2 client initialized");

        let proof_requester_config = ProverServiceClientConfig::new(config.zk_rpc_url.to_string())
            .with_request_timeout(config.zk_request_timeout);
        let proof_requester = Arc::new(ProofRequesterClient::connect(&proof_requester_config)?);
        info!(endpoint = %config.zk_rpc_url, "Prover-service requester client initialized");

        let l1_client = L1Client::new(L1ClientConfig::new(l1_rpc_url.clone()))
            .map_err(|e| eyre::eyre!("failed to create L1 client: {e}"))?;
        let l1_provider: Arc<dyn L1Provider> = Arc::new(l1_client);

        let scanner = GameScanner::new(
            Arc::clone(&factory_client),
            Arc::clone(&verifier_client),
            Arc::clone(&anchor_registry_client),
        );

        let anchor_updater = AnchorUpdater::new(
            Arc::clone(&factory_client),
            Arc::clone(&anchor_registry_client),
            Arc::clone(&l2_client) as Arc<dyn L2Provider>,
            config.anchor_state_registry_addr,
            config.game_type,
        );

        let bond_manager = if !config.bond_claim_addresses.is_empty() {
            Some(BondManager::new(
                BondManagerConfig {
                    claim_addresses: config.bond_claim_addresses,
                    l1_rpc_url,
                    lookback: config.bond_discovery_lookback_games,
                    discovery_interval: config.bond_discovery_interval,
                    retry_interval: config.poll_interval,
                    metrics_enabled: config.metrics.enabled,
                },
                Arc::clone(&factory_client),
                Arc::clone(&l2_client) as Arc<dyn L2Provider>,
                TokioRuntime::new(),
            ))
        } else {
            info!("bond claiming disabled (no --bond-claim-addresses)");
            None
        };

        let validator = OutputValidator::new(l2_client);

        let ready = Arc::new(AtomicBool::new(false));
        let health_handle = tokio::spawn(HealthServer::serve(
            config.health_addr,
            Arc::clone(&ready),
            cancel.clone(),
        ));

        let anchor_handle = tokio::spawn(anchor_updater.run(
            Arc::clone(&verifier_client),
            submitter.clone(),
            config.poll_interval,
            cancel.child_token(),
        ));

        let bond_handle = bond_manager.map(|bond_manager| {
            tokio::spawn(bond_manager.run(
                Arc::clone(&verifier_client),
                submitter.clone(),
                cancel.child_token(),
            ))
        });

        let driver = Driver::new(DriverComponents {
            scanner,
            validator,
            proof_requester,
            submitter,
            l1_provider,
            verifier_client,
            poll_interval: config.poll_interval,
            max_proof_duration: config.max_proof_duration,
            tee_submit_retry_limit: config.tee_submit_retry_limit,
            cancel: cancel.child_token(),
        });
        let driver_handle = tokio::spawn(driver.run());

        // Signal readiness immediately after initialization — the driver loop
        // itself is purely operational work that should not gate readiness probes.
        ready.store(true, Ordering::SeqCst);
        info!("service is ready");

        let result = Self::run_until_shutdown(
            &cancel,
            &ready,
            driver_handle,
            anchor_handle,
            bond_handle,
            || tx_manager.close(),
        )
        .await;

        match health_handle.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "Health server error during shutdown"),
            Err(e) => warn!(error = %e, "Health server task panicked"),
        }

        signal_handle.abort();
        match signal_handle.await {
            Ok(()) => {}
            Err(e) if e.is_cancelled() => {}
            Err(e) => warn!(error = %e, "Signal handler task panicked"),
        }

        info!("Service stopped");
        result
    }

    async fn run_until_shutdown(
        cancel: &CancellationToken,
        ready: &AtomicBool,
        driver_handle: JoinHandle<()>,
        anchor_handle: JoinHandle<()>,
        mut bond_handle: Option<JoinHandle<()>>,
        close_tx_manager: impl FnOnce(),
    ) -> Result<()> {
        // Drop guard ensures child tasks are cancelled even if this future is dropped early.
        let cancel_guard = cancel.clone().drop_guard();
        let mut close_tx_manager = Some(close_tx_manager);
        let mut close_once = || {
            if let Some(close) = close_tx_manager.take() {
                close();
            }
        };

        let mut driver_handle = Some(driver_handle);
        let mut anchor_handle = Some(anchor_handle);
        let mut drain_deadline: Option<Pin<Box<tokio::time::Sleep>>> = None;
        let mut first_error: Option<eyre::Report> = None;

        loop {
            tokio::select! {
                result = async {
                    driver_handle.as_mut().expect("guarded").await
                }, if driver_handle.is_some() => {
                    driver_handle = None;
                    if let Err(e) = result {
                        warn!(error = %e, "Driver task panicked, shutting down...");
                        first_error = first_error
                            .or_else(|| Some(eyre::eyre!("driver task panicked: {e}")));
                    }
                    break;
                }
                () = cancel.cancelled(), if drain_deadline.is_none() => {
                    ready.store(false, Ordering::SeqCst);
                    drain_deadline =
                        Some(Box::pin(tokio::time::sleep(Self::DEFAULT_SHUTDOWN_DRAIN_TIMEOUT)));
                }
                () = async {
                    drain_deadline.as_mut().expect("guarded").await;
                }, if drain_deadline.is_some() => {
                    warn!(
                        timeout = ?Self::DEFAULT_SHUTDOWN_DRAIN_TIMEOUT,
                        "Shutdown drain timeout elapsed; closing transaction manager"
                    );
                    break;
                }
                result = async {
                    anchor_handle.as_mut().expect("guarded").await
                }, if anchor_handle.is_some() => {
                    anchor_handle = None;
                    let err = Self::handle_background_exit(
                        "anchor updater",
                        result,
                        cancel,
                        ready,
                        &mut drain_deadline,
                    );
                    first_error = first_error.or(err);
                }
                result = async {
                    bond_handle.as_mut().expect("guarded").await
                }, if bond_handle.is_some() => {
                    bond_handle = None;
                    let err = Self::handle_background_exit(
                        "bond manager",
                        result,
                        cancel,
                        ready,
                        &mut drain_deadline,
                    );
                    first_error = first_error.or(err);
                }
            }
        }
        drop(cancel_guard);

        info!("Service shutting down...");
        ready.store(false, Ordering::SeqCst);
        close_once();

        let shutdown_deadline = tokio::time::Instant::now() + Self::DEFAULT_TASK_SHUTDOWN_TIMEOUT;
        let (driver_shutdown_err, anchor_shutdown_err, bond_shutdown_err) = tokio::join!(
            async {
                match driver_handle {
                    Some(handle) => Self::shutdown_task("driver", handle, shutdown_deadline).await,
                    None => None,
                }
            },
            async {
                match anchor_handle {
                    Some(handle) => {
                        Self::shutdown_task("anchor updater", handle, shutdown_deadline).await
                    }
                    None => None,
                }
            },
            async {
                match bond_handle {
                    Some(handle) => {
                        Self::shutdown_task("bond manager", handle, shutdown_deadline).await
                    }
                    None => None,
                }
            },
        );
        first_error =
            first_error.or(driver_shutdown_err).or(anchor_shutdown_err).or(bond_shutdown_err);

        if let Some(err) = first_error {
            return Err(err);
        }
        Ok(())
    }

    fn handle_background_exit(
        name: &'static str,
        result: std::result::Result<(), JoinError>,
        cancel: &CancellationToken,
        ready: &AtomicBool,
        drain_deadline: &mut Option<Pin<Box<tokio::time::Sleep>>>,
    ) -> Option<eyre::Report> {
        let unexpected = !cancel.is_cancelled();
        ready.store(false, Ordering::SeqCst);
        if unexpected {
            cancel.cancel();
        }
        drain_deadline.get_or_insert_with(|| {
            Box::pin(tokio::time::sleep(Self::DEFAULT_SHUTDOWN_DRAIN_TIMEOUT))
        });
        let err = match result {
            Ok(()) if unexpected => Some(eyre::eyre!("{name} task exited unexpectedly")),
            Ok(()) => None,
            Err(e) => Some(eyre::eyre!("{name} task panicked: {e}")),
        };
        if let Some(ref err) = err {
            warn!(task = name, error = %err, "Background task stopped unexpectedly, shutting down...");
        }
        err
    }

    async fn shutdown_task(
        name: &'static str,
        mut handle: JoinHandle<()>,
        deadline: tokio::time::Instant,
    ) -> Option<eyre::Report> {
        match tokio::time::timeout_at(deadline, &mut handle).await {
            Ok(Ok(())) => None,
            Ok(Err(e)) => {
                warn!(task = name, error = %e, "Task panicked during shutdown");
                Some(eyre::eyre!("{name} task panicked: {e}"))
            }
            Err(_) => {
                warn!(task = name, "Task did not exit after tx manager close; aborting");
                handle.abort();
                let _ = handle.await;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use tokio_util::sync::CancellationToken;

    use super::*;

    fn spawn_idle_task(cancel: &CancellationToken) -> JoinHandle<()> {
        let task_cancel = cancel.child_token();
        tokio::spawn(async move { task_cancel.cancelled().await })
    }

    async fn run_shutdown_case(
        cancel: &CancellationToken,
        driver_handle: JoinHandle<()>,
        anchor_handle: JoinHandle<()>,
        bond_handle: Option<JoinHandle<()>>,
        on_close: impl FnOnce(),
    ) -> (Result<()>, bool, bool) {
        let ready = AtomicBool::new(true);
        let tx_closed = Arc::new(AtomicBool::new(false));
        let tx_closed_cb = Arc::clone(&tx_closed);
        let result = ChallengerService::run_until_shutdown(
            cancel,
            &ready,
            driver_handle,
            anchor_handle,
            bond_handle,
            move || {
                tx_closed_cb.store(true, Ordering::SeqCst);
                on_close();
            },
        )
        .await;
        (result, ready.load(Ordering::SeqCst), tx_closed.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn bond_task_panic_cancels_driver_and_fails_service() {
        let cancel = CancellationToken::new();
        let driver_handle = spawn_idle_task(&cancel);
        let anchor_handle = spawn_idle_task(&cancel);
        let bond_handle = tokio::spawn(async { panic!("simulated bond manager panic") });

        let (result, ready, tx_closed) =
            run_shutdown_case(&cancel, driver_handle, anchor_handle, Some(bond_handle), || {})
                .await;

        assert!(result.is_err());
        assert!(cancel.is_cancelled());
        assert!(!ready);
        assert!(tx_closed);
    }

    #[tokio::test]
    async fn anchor_task_panic_cancels_driver_and_fails_service() {
        let cancel = CancellationToken::new();
        let driver_handle = spawn_idle_task(&cancel);
        let anchor_handle = tokio::spawn(async { panic!("simulated anchor updater panic") });
        let bond_handle = spawn_idle_task(&cancel);

        let (result, ready, tx_closed) =
            run_shutdown_case(&cancel, driver_handle, anchor_handle, Some(bond_handle), || {})
                .await;

        assert!(result.is_err());
        assert!(cancel.is_cancelled());
        assert!(!ready);
        assert!(tx_closed);
    }

    #[tokio::test]
    async fn bond_task_unexpected_exit_cancels_driver_and_fails_service() {
        let cancel = CancellationToken::new();
        let driver_handle = spawn_idle_task(&cancel);
        let anchor_handle = spawn_idle_task(&cancel);
        let bond_handle = tokio::spawn(async {});

        let (result, ready, tx_closed) =
            run_shutdown_case(&cancel, driver_handle, anchor_handle, Some(bond_handle), || {})
                .await;

        assert!(result.is_err());
        assert!(cancel.is_cancelled());
        assert!(!ready);
        assert!(tx_closed);
    }

    #[tokio::test]
    async fn bond_task_exiting_before_driver_on_shutdown_succeeds() {
        let cancel = CancellationToken::new();
        let driver_finished = Arc::new(AtomicBool::new(false));
        let driver_cancel = cancel.child_token();
        let driver_finished_ref = Arc::clone(&driver_finished);

        let driver_handle = tokio::spawn(async move {
            driver_cancel.cancelled().await;
            tokio::task::yield_now().await;
            driver_finished_ref.store(true, Ordering::SeqCst);
        });
        let anchor_handle = spawn_idle_task(&cancel);
        let bond_handle = spawn_idle_task(&cancel);
        cancel.cancel();

        let (result, ready, tx_closed) =
            run_shutdown_case(&cancel, driver_handle, anchor_handle, Some(bond_handle), || {})
                .await;

        assert!(result.is_ok());
        assert!(driver_finished.load(Ordering::SeqCst));
        assert!(!ready);
        assert!(tx_closed);
    }

    #[tokio::test]
    async fn shutdown_drains_driver_before_closing_tx_manager() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let tx_closed = Arc::new(AtomicBool::new(false));
        let bond_exited = Arc::new(tokio::sync::Notify::new());
        let bond_cancel = cancel.child_token();

        let tx_closed_driver = Arc::clone(&tx_closed);
        let bond_exited_driver = Arc::clone(&bond_exited);
        let driver_handle = tokio::spawn(async move {
            bond_exited_driver.notified().await;
            assert!(!tx_closed_driver.load(Ordering::SeqCst));
        });
        let anchor_handle = spawn_idle_task(&cancel);
        let bond_exited_task = Arc::clone(&bond_exited);
        let bond_handle = tokio::spawn(async move {
            bond_cancel.cancelled().await;
            bond_exited_task.notify_one();
        });

        let cancel_trigger = cancel.clone();
        tokio::spawn(async move { cancel_trigger.cancel() });

        let tx_closed_cb = Arc::clone(&tx_closed);
        let result = ChallengerService::run_until_shutdown(
            &cancel,
            &ready,
            driver_handle,
            anchor_handle,
            Some(bond_handle),
            move || tx_closed_cb.store(true, Ordering::SeqCst),
        )
        .await;

        assert!(result.is_ok());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(tx_closed.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_drain_timeout_lets_driver_exit_after_tx_manager_close() {
        let cancel = CancellationToken::new();
        let tx_closed_notify = Arc::new(tokio::sync::Notify::new());
        let driver_exited_cleanly = Arc::new(AtomicBool::new(false));
        let driver_tx_closed_notify = Arc::clone(&tx_closed_notify);
        let driver_exited_ref = Arc::clone(&driver_exited_cleanly);
        let driver_handle = tokio::spawn(async move {
            driver_tx_closed_notify.notified().await;
            driver_exited_ref.store(true, Ordering::SeqCst);
        });
        let anchor_handle = spawn_idle_task(&cancel);
        // Simulate a bond task stuck inside an uncancellable L1 RPC even after tx_manager closes.
        let bond_handle = tokio::spawn(std::future::pending::<()>());

        cancel.cancel();

        let (result, ready, tx_closed) = run_shutdown_case(
            &cancel,
            driver_handle,
            anchor_handle,
            Some(bond_handle),
            move || tx_closed_notify.notify_waiters(),
        )
        .await;

        assert!(result.is_ok());
        assert!(driver_exited_cleanly.load(Ordering::SeqCst));
        assert!(!ready);
        assert!(tx_closed);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_drain_timeout_closes_tx_manager_and_aborts_stuck_driver() {
        let cancel = CancellationToken::new();
        // Simulate driver, anchor, and bond all hung inside uncancellable RPCs.
        let driver_handle = tokio::spawn(std::future::pending::<()>());
        let anchor_handle = tokio::spawn(std::future::pending::<()>());
        let bond_handle = tokio::spawn(std::future::pending::<()>());

        cancel.cancel();
        let start = tokio::time::Instant::now();

        let (result, ready, tx_closed) =
            run_shutdown_case(&cancel, driver_handle, anchor_handle, Some(bond_handle), || {})
                .await;

        assert!(result.is_ok());
        assert!(!ready);
        assert!(tx_closed);
        assert_eq!(
            start.elapsed(),
            ChallengerService::DEFAULT_SHUTDOWN_DRAIN_TIMEOUT
                + ChallengerService::DEFAULT_TASK_SHUTDOWN_TIMEOUT
        );
    }
}
