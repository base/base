//! Full challenger service lifecycle.

use std::{
    future::Future,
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
    /// Once `driver` exits, [`SimpleTxManager`] is closed immediately, aborting
    /// any remaining background bond send. This timeout caps shutdown well
    /// before SIGKILL if `driver` is blocked behind a slow or unconfirmable
    /// transaction.
    pub const DEFAULT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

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
        // Driver and BondManager share one SimpleTxManager, serialized through
        // ChallengeSubmitter's send mutex so TxManager::send() stays single-flight
        // (gas estimation runs before nonce allocation, avoiding both concurrent
        // SendTimeout nonce-reset collisions and pre-publish nonce-gap deadlocks).
        // Running BondManager in the background keeps L1 discovery and reads out of
        // Driver::step() and caps dispute waiting to at most the single in-flight
        // bond tx; a dedicated bond signer remains a follow-up to eliminate single-tx
        // head-of-line waiting on the shared EOA.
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
            anchor_updater,
            poll_interval: config.poll_interval,
            max_proof_duration: config.max_proof_duration,
            tee_submit_retry_limit: config.tee_submit_retry_limit,
            cancel: cancel.child_token(),
        });

        // Signal readiness immediately after initialization — the driver loop
        // itself is purely operational work that should not gate readiness probes.
        ready.store(true, Ordering::SeqCst);
        info!("service is ready");

        let result = Self::run_until_shutdown(
            &cancel,
            &ready,
            driver.run(),
            bond_handle,
            health_handle,
            Self::DEFAULT_SHUTDOWN_DRAIN_TIMEOUT,
            || tx_manager.close(),
        )
        .await;

        signal_handle.abort();
        match signal_handle.await {
            Ok(()) => {}
            Err(e) if e.is_cancelled() => {}
            Err(e) => warn!(error = %e, "Signal handler task panicked"),
        }

        info!("Service stopped");
        result
    }

    async fn run_until_shutdown<D, H>(
        cancel: &CancellationToken,
        ready: &AtomicBool,
        driver: D,
        mut bond_handle: Option<JoinHandle<()>>,
        health_handle: H,
        shutdown_drain_timeout: Duration,
        close_tx_manager: impl FnOnce(),
    ) -> Result<()>
    where
        D: Future<Output = ()>,
        H: Future<Output = std::result::Result<Result<()>, JoinError>>,
    {
        // Drop guard ensures child tasks are cancelled even if the driver future panics.
        let cancel_guard = cancel.clone().drop_guard();
        let mut close_tx_manager = Some(close_tx_manager);
        let mut close_once = || {
            if let Some(close) = close_tx_manager.take() {
                close();
            }
        };
        tokio::pin!(driver);

        let mut drain_deadline: Option<Pin<Box<tokio::time::Sleep>>> = None;
        let mut forced_close = false;
        let mut bond_exit = None;
        loop {
            tokio::select! {
                () = &mut driver => break,
                () = cancel.cancelled(), if drain_deadline.is_none() => {
                    ready.store(false, Ordering::SeqCst);
                    drain_deadline = Some(Box::pin(tokio::time::sleep(shutdown_drain_timeout)));
                }
                () = async {
                    drain_deadline.as_mut().expect("guarded").await;
                }, if drain_deadline.is_some() && !forced_close => {
                    forced_close = true;
                    warn!(
                        timeout = ?shutdown_drain_timeout,
                        "Shutdown drain timeout elapsed; closing transaction manager"
                    );
                    close_once();
                }
                result = async {
                    bond_handle.as_mut().expect("guarded").await
                }, if bond_handle.is_some() => {
                    bond_handle = None;
                    let unexpected = !cancel.is_cancelled();
                    ready.store(false, Ordering::SeqCst);
                    if unexpected {
                        cancel.cancel();
                    }
                    drain_deadline
                        .get_or_insert_with(|| Box::pin(tokio::time::sleep(shutdown_drain_timeout)));
                    bond_exit = match result {
                        Ok(()) if unexpected => {
                            Some(eyre::eyre!("bond manager task exited unexpectedly"))
                        }
                        Ok(()) => None,
                        Err(e) => Some(eyre::eyre!("bond manager task panicked: {e}")),
                    };
                    if let Some(ref err) = bond_exit {
                        warn!(error = %err, "Bond manager stopped unexpectedly, shutting down...");
                    }
                }
            }
        }
        drop(cancel_guard);

        info!("Driver stopped, shutting down...");
        ready.store(false, Ordering::SeqCst);
        close_once();

        let bond_shutdown_err = if let Some(handle) = bond_handle {
            match handle.await {
                Ok(()) => None,
                Err(e) => {
                    warn!(error = %e, "Bond manager task panicked during shutdown");
                    Some(eyre::eyre!("bond manager task panicked: {e}"))
                }
            }
        } else {
            None
        };

        match health_handle.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "Health server error during shutdown"),
            Err(e) => warn!(error = %e, "Health server task panicked"),
        }

        if let Some(err) = bond_exit.or(bond_shutdown_err) {
            return Err(err);
        }
        Ok(())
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

    #[tokio::test]
    async fn bond_task_panic_cancels_driver_and_fails_service() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let tx_closed = Arc::new(AtomicBool::new(false));
        let driver_cancel = cancel.child_token();
        let health_cancel = cancel.child_token();

        let driver = async move {
            driver_cancel.cancelled().await;
        };
        let health_handle = tokio::spawn(async move {
            health_cancel.cancelled().await;
            Ok(())
        });
        let bond_handle = tokio::spawn(async {
            panic!("simulated bond manager panic");
        });

        let tx_closed_ref = Arc::clone(&tx_closed);
        let result = ChallengerService::run_until_shutdown(
            &cancel,
            &ready,
            driver,
            Some(bond_handle),
            health_handle,
            Duration::from_secs(5),
            move || tx_closed_ref.store(true, Ordering::SeqCst),
        )
        .await;

        assert!(result.is_err());
        assert!(cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(tx_closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn bond_task_unexpected_exit_cancels_driver_and_fails_service() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let tx_closed = Arc::new(AtomicBool::new(false));
        let driver_cancel = cancel.child_token();
        let health_cancel = cancel.child_token();

        let driver = async move {
            driver_cancel.cancelled().await;
        };
        let health_handle = tokio::spawn(async move {
            health_cancel.cancelled().await;
            Ok(())
        });
        let bond_handle = tokio::spawn(async {});

        let tx_closed_ref = Arc::clone(&tx_closed);
        let result = ChallengerService::run_until_shutdown(
            &cancel,
            &ready,
            driver,
            Some(bond_handle),
            health_handle,
            Duration::from_secs(5),
            move || tx_closed_ref.store(true, Ordering::SeqCst),
        )
        .await;

        assert!(result.is_err());
        assert!(cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(tx_closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn bond_task_exiting_before_driver_on_shutdown_succeeds() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let driver_finished = Arc::new(AtomicBool::new(false));
        let tx_closed = Arc::new(AtomicBool::new(false));
        let bond_cancel = cancel.child_token();
        let driver_cancel = cancel.child_token();
        let health_cancel = cancel.child_token();
        let driver_finished_ref = Arc::clone(&driver_finished);

        let driver = async move {
            driver_cancel.cancelled().await;
            tokio::task::yield_now().await;
            driver_finished_ref.store(true, Ordering::SeqCst);
        };
        let health_handle = tokio::spawn(async move {
            health_cancel.cancelled().await;
            Ok(())
        });
        let bond_handle = tokio::spawn(async move {
            bond_cancel.cancelled().await;
        });

        cancel.cancel();

        let tx_closed_ref = Arc::clone(&tx_closed);
        let result = ChallengerService::run_until_shutdown(
            &cancel,
            &ready,
            driver,
            Some(bond_handle),
            health_handle,
            Duration::from_secs(5),
            move || tx_closed_ref.store(true, Ordering::SeqCst),
        )
        .await;

        assert!(result.is_ok());
        assert!(driver_finished.load(Ordering::SeqCst));
        assert!(!ready.load(Ordering::SeqCst));
        assert!(tx_closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn shutdown_drains_driver_before_closing_tx_manager() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let tx_closed = Arc::new(AtomicBool::new(false));
        let bond_exited = Arc::new(tokio::sync::Notify::new());
        let health_cancel = cancel.child_token();
        let bond_cancel = cancel.child_token();

        let tx_closed_driver = Arc::clone(&tx_closed);
        let bond_exited_driver = Arc::clone(&bond_exited);
        let driver = async move {
            // Wait until shutdown has cancelled the bond task, then verify tx_manager
            // is still open while the driver finishes its in-flight dispute step.
            bond_exited_driver.notified().await;
            assert!(!tx_closed_driver.load(Ordering::SeqCst));
        };
        let health_handle = tokio::spawn(async move {
            health_cancel.cancelled().await;
            Ok(())
        });
        let bond_exited_task = Arc::clone(&bond_exited);
        let bond_handle = tokio::spawn(async move {
            bond_cancel.cancelled().await;
            bond_exited_task.notify_one();
        });

        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            cancel_trigger.cancel();
        });

        let tx_closed_cb = Arc::clone(&tx_closed);
        let result = ChallengerService::run_until_shutdown(
            &cancel,
            &ready,
            driver,
            Some(bond_handle),
            health_handle,
            Duration::from_secs(5),
            move || tx_closed_cb.store(true, Ordering::SeqCst),
        )
        .await;

        assert!(result.is_ok());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(tx_closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn shutdown_drain_timeout_closes_tx_manager_when_driver_is_stuck() {
        let cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let tx_closed = Arc::new(AtomicBool::new(false));
        let tx_closed_notify = Arc::new(tokio::sync::Notify::new());
        let health_cancel = cancel.child_token();
        let bond_tx_closed_notify = Arc::clone(&tx_closed_notify);

        let driver_tx_closed_notify = Arc::clone(&tx_closed_notify);
        let driver = async move {
            // Simulate a driver waiting behind a stuck bond tx until tx_manager closes.
            driver_tx_closed_notify.notified().await;
        };
        let health_handle = tokio::spawn(async move {
            health_cancel.cancelled().await;
            Ok(())
        });
        let bond_handle = tokio::spawn(async move {
            bond_tx_closed_notify.notified().await;
        });

        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            cancel_trigger.cancel();
        });

        let tx_closed_cb = Arc::clone(&tx_closed);
        let tx_closed_notify_cb = Arc::clone(&tx_closed_notify);
        let result = ChallengerService::run_until_shutdown(
            &cancel,
            &ready,
            driver,
            Some(bond_handle),
            health_handle,
            Duration::from_millis(25),
            move || {
                tx_closed_cb.store(true, Ordering::SeqCst);
                tx_closed_notify_cb.notify_waiters();
            },
        )
        .await;

        assert!(result.is_ok());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(tx_closed.load(Ordering::SeqCst));
    }
}
