//! Full challenger service lifecycle.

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
use base_health::HealthServer;
use base_proof_contracts::{
    AggregateVerifierClient, AggregateVerifierContractClient, AnchorSnapshot,
    AnchorStateRegistryClient, AnchorStateRegistryContractClient, DelayedWETHClient,
    DelayedWETHContractClient, DisputeGameFactoryClient, DisputeGameFactoryContractClient,
};
use base_proof_rpc::{HttpProvider, L1Client, L1Provider, L2Client, L2Provider, RpcClientConfig};
use base_prover_service_client::{ProofRequesterClient, ProverServiceClientConfig};
use base_runtime::TokioRuntime;
use base_tx_manager::{BaseTxMetrics, NonceMode, SignerConfig, SimpleTxManager, TxManagerConfig};
use eyre::{Result, WrapErr, ensure};
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use url::Url;

use crate::{
    AnchorUpdater, BondManager, BondManagerConfig, ChallengeSubmitter, ChallengerConfig,
    ChallengerMetrics, Driver, DriverComponents, GameScanner, OutputValidator,
};

/// Top-level challenger service.
#[derive(Debug)]
pub struct ChallengerService;

impl ChallengerService {
    /// Phase-1 shutdown deadline for draining the driver after cancellation.
    pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

    /// Phase-2 shutdown deadline for stopping the health server and balance monitor tasks.
    ///
    /// Combined with [`Self::SHUTDOWN_DRAIN_TIMEOUT`] (20s total), this stays within Kubernetes's
    /// default 30s `terminationGracePeriodSeconds`.
    pub const SHUTDOWN_FINALIZE_TIMEOUT: Duration = Duration::from_secs(5);

    /// Upper bound on awaiting a task after `abort()` so a wedged task cannot breach shutdown
    /// deadlines.
    const ABORT_JOIN_TIMEOUT: Duration = Duration::from_millis(250);

    fn l1_rpc_config(endpoint: Url, tx_network_timeout: Duration) -> RpcClientConfig {
        let config = RpcClientConfig::new(endpoint);
        let timeout = config.timeout.max(tx_network_timeout);
        config.with_timeout(timeout)
    }

    async fn build_tx_manager<P>(
        provider: P,
        signing: SignerConfig,
        tx_config: TxManagerConfig,
        chain_id: u64,
    ) -> Result<SimpleTxManager<P>>
    where
        P: Provider + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        let tx_manager = SimpleTxManager::new(
            provider,
            signing,
            tx_config,
            chain_id,
            Arc::new(BaseTxMetrics::new("challenger")),
        )
        .await
        .map_err(|e| eyre::eyre!("failed to construct tx manager: {e}"))?
        // The challenger driver submits transactions serially. After a restart or send
        // timeout leaves a tx pending at the `latest` nonce, reprice the first send to
        // replace it instead of looping on `ReplacementUnderpriced`.
        .with_nonce_mode(NonceMode::ReplacePending);
        Ok(tx_manager)
    }

    /// Runs the full challenger service lifecycle until `cancel` is triggered or a component exits.
    ///
    /// Binds `/healthz` (200) and `/readyz` (503) before startup RPCs, initializes the shared L1
    /// provider and driver while watching `cancel` and the health server, starts the balance
    /// monitor if metrics are enabled, and flips `/readyz` to 200. On shutdown, `/readyz` flips to
    /// 503 while `/healthz` stays 200 during the bounded driver drain
    /// ([`Self::SHUTDOWN_DRAIN_TIMEOUT`]), then the health server and balance monitor stop
    /// together under [`Self::SHUTDOWN_FINALIZE_TIMEOUT`].
    ///
    /// # Errors
    ///
    /// Returns an error if the health server cannot bind or exits unexpectedly, the driver exits
    /// unexpectedly, RPC clients cannot connect, onchain configuration is invalid, or shutdown
    /// times out.
    pub async fn run(config: ChallengerConfig, cancel: CancellationToken) -> Result<()> {
        // Install the default rustls CryptoProvider before any TLS connections are created.
        let _ = rustls::crypto::ring::default_provider().install_default();

        info!(version = env!("CARGO_PKG_VERSION"), "Challenger starting");
        ChallengerMetrics::up().set(0.0);

        if cancel.is_cancelled() {
            info!("Shutdown signal received before startup, exiting");
            info!("Service stopped");
            return Ok(());
        }

        let ready = Arc::new(AtomicBool::new(false));
        let health_server = HealthServer::bind(config.health_addr).await?;

        let service_cancel = cancel.child_token();
        let _service_guard = service_cancel.clone().drop_guard();
        let health_cancel = CancellationToken::new();
        let _health_guard = health_cancel.clone().drop_guard();
        let mut health_handle =
            tokio::spawn(health_server.serve(Arc::clone(&ready), health_cancel.clone()));

        let init_fut = Self::init_components(config, &service_cancel);
        let (driver, tx_manager, balance_monitor) = tokio::select! {
            biased;
            () = service_cancel.cancelled() => {
                info!("Shutdown signal received during startup, aborting initialization");
                let finalize = Self::finalize_shutdown(
                    &health_cancel,
                    Some(health_handle),
                    None,
                    Self::SHUTDOWN_FINALIZE_TIMEOUT,
                )
                .await;
                info!("Service stopped");
                return finalize;
            }
            res = &mut health_handle => {
                let err = Self::health_exit_error(res);
                error!(error = %err, "Health server exited unexpectedly during startup");
                service_cancel.cancel();
                return Err(err);
            }
            res = init_fut => match res {
                Ok(initialized) => initialized,
                Err(err) => {
                    service_cancel.cancel();
                    let _ = Self::finalize_shutdown(
                        &health_cancel,
                        Some(health_handle),
                        None,
                        Self::SHUTDOWN_FINALIZE_TIMEOUT,
                    )
                    .await;
                    return Err(err);
                }
            },
        };

        let balance_monitor_handle = balance_monitor.map(|(sender_addr, provider)| {
            let (layer, mut balance_rx) = BalanceMonitorLayer::new(
                sender_addr,
                service_cancel.clone(),
                BalanceMonitorLayer::DEFAULT_POLL_INTERVAL,
            );
            // `layer()` spawns the polling task and returns the provider unchanged.
            let _ = layer.layer(provider);
            info!(%sender_addr, "Balance monitor started");
            tokio::spawn(async move {
                while balance_rx.changed().await.is_ok() {
                    ChallengerMetrics::account_balance_wei()
                        .set(f64::from(*balance_rx.borrow_and_update()));
                }
            })
        });
        // Signal readiness immediately after initialization — the driver loop
        // itself is purely operational work that should not gate readiness probes.
        ready.store(true, Ordering::SeqCst);
        ChallengerMetrics::up().set(1.0);
        info!("service is ready");

        Self::run_until_shutdown(
            &service_cancel,
            &ready,
            driver.run(),
            move || tx_manager.close(),
            (&health_cancel, health_handle),
            balance_monitor_handle,
            (Self::SHUTDOWN_DRAIN_TIMEOUT, Self::SHUTDOWN_FINALIZE_TIMEOUT),
        )
        .await
    }

    async fn init_components(
        config: ChallengerConfig,
        cancel: &CancellationToken,
    ) -> Result<(
        Driver<L2Client, ProofRequesterClient, SimpleTxManager<HttpProvider>>,
        SimpleTxManager<HttpProvider>,
        Option<(Address, HttpProvider)>,
    )> {
        let sender_addr = config.signing.address();
        let l1_rpc_config =
            Self::l1_rpc_config(config.l1_eth_rpc, config.tx_manager.network_timeout);
        let l1_client = Arc::new(
            L1Client::new(l1_rpc_config)
                .map_err(|e| eyre::eyre!("failed to create L1 client: {e}"))?,
        );
        let l1_provider = l1_client.provider().clone();
        let chain_id = l1_provider
            .get_chain_id()
            .await
            .map_err(|e| eyre::eyre!("failed to fetch L1 chain ID: {e}"))?;
        let tx_manager = Self::build_tx_manager(
            l1_provider.clone(),
            config.signing,
            config.tx_manager,
            chain_id,
        )
        .await?;
        let submitter = ChallengeSubmitter::new(tx_manager.clone());

        let factory_client = DisputeGameFactoryContractClient::new(
            config.dispute_game_factory_addr,
            l1_provider.clone(),
        );
        info!(
            address = %config.dispute_game_factory_addr,
            "DisputeGameFactory client initialized"
        );

        let verifier_client = AggregateVerifierContractClient::new(l1_provider.clone());
        let anchor_registry_client = AnchorStateRegistryContractClient::new(
            config.anchor_state_registry_addr,
            l1_provider.clone(),
        );
        info!(
            address = %config.anchor_state_registry_addr,
            "AnchorStateRegistry client initialized"
        );
        let anchor = anchor_registry_client.anchor_snapshot().await?;
        Self::validate_game_types(&factory_client, &verifier_client, &config.game_types, anchor)
            .await?;

        let factory_client: Arc<dyn DisputeGameFactoryClient> = Arc::new(factory_client);
        let verifier_client: Arc<dyn AggregateVerifierClient> = Arc::new(verifier_client);
        let anchor_registry_client: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(anchor_registry_client);

        let l2_client = Arc::new(L2Client::new(RpcClientConfig::new(config.l2_eth_rpc.clone()))?);
        info!(
            endpoint = %config.l2_eth_rpc.origin().ascii_serialization(),
            "L2 client initialized"
        );

        let proof_requester_config = ProverServiceClientConfig::new(config.zk_rpc_url.to_string())
            .with_request_timeout(config.zk_request_timeout);
        let proof_requester = Arc::new(ProofRequesterClient::connect(&proof_requester_config)?);
        info!(
            endpoint = %config.zk_rpc_url.origin().ascii_serialization(),
            "Prover-service requester client initialized"
        );

        let scanner = GameScanner::new(
            Arc::clone(&factory_client),
            Arc::clone(&verifier_client),
            Arc::clone(&anchor_registry_client),
            config.game_types.clone(),
        );

        let anchor_updater = AnchorUpdater::new(
            Arc::clone(&factory_client),
            Arc::clone(&anchor_registry_client),
            Arc::clone(&l2_client) as Arc<dyn L2Provider>,
            config.anchor_state_registry_addr,
            config.game_types.clone(),
        );

        if let Some(lookback_games) = config.bond_discovery_lookback_games {
            warn!(
                lookback_games,
                "bond-discovery-lookback-games is deprecated and ignored; bond discovery uses bond-discovery-lookback-duration"
            );
        }

        let bond_manager = if !config.bond_claim_addresses.is_empty() {
            Some(BondManager::new(
                BondManagerConfig {
                    claim_addresses: config.bond_claim_addresses,
                    lookback_duration: config.bond_discovery_lookback_duration,
                    discovery_interval: config.bond_discovery_interval,
                    metrics_enabled: config.metrics.enabled,
                    anchor_state_registry: config.anchor_state_registry_addr,
                },
                Arc::clone(&factory_client),
                Arc::new(DelayedWETHContractClient::new(l1_provider.clone()))
                    as Arc<dyn DelayedWETHClient>,
                Arc::clone(&l2_client) as Arc<dyn L2Provider>,
                TokioRuntime::new(),
            ))
        } else {
            info!("bond claiming disabled (no --bond-claim-addresses)");
            None
        };

        let validator = OutputValidator::new(l2_client);
        let balance_monitor = config.metrics.enabled.then_some((sender_addr, l1_provider));
        let l1_provider: Arc<dyn L1Provider> = l1_client;

        let driver = Driver::new(DriverComponents {
            scanner,
            validator,
            proof_requester,
            submitter,
            l1_provider,
            verifier_client,
            bond_manager,
            anchor_updater,
            poll_interval: config.poll_interval,
            max_proof_duration: config.max_proof_duration,
            tee_submit_retry_limit: config.tee_submit_retry_limit,
            cancel: cancel.child_token(),
        });

        Ok((driver, tx_manager, balance_monitor))
    }

    fn health_exit_error(result: std::result::Result<Result<()>, JoinError>) -> eyre::Report {
        match result {
            Ok(Ok(())) => eyre::eyre!("health server exited unexpectedly"),
            Ok(Err(e)) => eyre::eyre!("health server exited with error: {e:#}"),
            Err(e) => eyre::eyre!("health server task panicked: {e}"),
        }
    }

    async fn abort_bounded<T>(handle: JoinHandle<T>) {
        handle.abort();
        let _ = tokio::time::timeout(Self::ABORT_JOIN_TIMEOUT, handle).await;
    }

    async fn finalize_shutdown(
        health_cancel: &CancellationToken,
        mut health_handle: Option<JoinHandle<Result<()>>>,
        mut balance_monitor_handle: Option<JoinHandle<()>>,
        finalize_timeout: Duration,
    ) -> Result<()> {
        health_cancel.cancel();

        let mut health_res = None;
        let mut balance_res = None;

        let timed_out = tokio::time::timeout(finalize_timeout, async {
            tokio::join!(
                async {
                    if let Some(handle) = health_handle.as_mut() {
                        health_res = Some(handle.await);
                    }
                },
                async {
                    if let Some(handle) = balance_monitor_handle.as_mut() {
                        balance_res = Some(handle.await);
                    }
                },
            );
        })
        .await
        .is_err();

        let health_outcome = match &health_res {
            Some(Ok(Err(err))) => {
                warn!(error = %err, "Health server error during shutdown");
                Err(eyre::eyre!("health server failed during shutdown: {err:#}"))
            }
            Some(Err(err)) => {
                warn!(error = %err, "Health server task panicked during shutdown");
                Err(eyre::eyre!("health server task panicked during shutdown: {err}"))
            }
            None | Some(Ok(Ok(()))) => Ok(()),
        };

        let balance_outcome = match &balance_res {
            Some(Err(err)) => {
                warn!(error = %err, "Balance monitor task panicked during shutdown");
                Err(eyre::eyre!("balance monitor task panicked during shutdown: {err}"))
            }
            None | Some(Ok(())) => Ok(()),
        };

        let mut outcome = health_outcome.and(balance_outcome);

        if timed_out {
            let health_done = health_handle.is_none() || health_res.is_some();
            let balance_done = balance_monitor_handle.is_none() || balance_res.is_some();
            warn!(
                timeout = ?finalize_timeout,
                health_server_done = health_done,
                balance_monitor_done = balance_done,
                "Timed out shutting down health server and balance monitor, aborting remaining tasks"
            );
            let abort_health = async {
                if !health_done && let Some(handle) = health_handle {
                    Self::abort_bounded(handle).await;
                }
            };
            let abort_balance = async {
                if !balance_done && let Some(handle) = balance_monitor_handle {
                    Self::abort_bounded(handle).await;
                }
            };
            tokio::join!(abort_health, abort_balance);
            outcome = outcome.and(Err(eyre::eyre!(
                "timed out after {:?} shutting down health server and balance monitor",
                finalize_timeout
            )));
        }

        outcome
    }

    async fn run_until_shutdown<D, C>(
        service_cancel: &CancellationToken,
        ready: &AtomicBool,
        driver_fut: D,
        close_tx_manager: C,
        (health_cancel, mut health_handle): (&CancellationToken, JoinHandle<Result<()>>),
        balance_monitor_handle: Option<JoinHandle<()>>,
        (drain_timeout, finalize_timeout): (Duration, Duration),
    ) -> Result<()>
    where
        D: Future<Output = ()>,
        C: FnOnce(),
    {
        let (outcome, health_handle) = {
            tokio::pin!(driver_fut);
            let (mut outcome, driver_exited, health_handle) = tokio::select! {
                biased;
                () = service_cancel.cancelled() => {
                    info!("Shutdown requested, stopping service...");
                    (Ok(()), false, Some(health_handle))
                }
                () = &mut driver_fut => {
                    let err = eyre::eyre!("challenger driver exited unexpectedly");
                    error!(error = %err, "Driver stopped unexpectedly, shutting down...");
                    service_cancel.cancel();
                    (Err(err), true, Some(health_handle))
                }
                result = &mut health_handle => {
                    let err = Self::health_exit_error(result);
                    error!(error = %err, "Health server exited unexpectedly, stopping service...");
                    service_cancel.cancel();
                    (Err(err), false, None)
                }
            };

            ready.store(false, Ordering::SeqCst);
            ChallengerMetrics::up().set(0.0);
            // Unblock any in-flight `tx_manager.send()` / receipt poll before draining the driver.
            close_tx_manager();

            if !driver_exited && tokio::time::timeout(drain_timeout, &mut driver_fut).await.is_err()
            {
                warn!(
                    timeout = ?drain_timeout,
                    "Driver drain timed out during shutdown, aborting remaining step"
                );
                outcome = outcome.and(Err(eyre::eyre!(
                    "timed out after {:?} draining challenger driver",
                    drain_timeout
                )));
            }

            (outcome, health_handle)
        };

        let finalize_res = Self::finalize_shutdown(
            health_cancel,
            health_handle,
            balance_monitor_handle,
            finalize_timeout,
        )
        .await;

        info!("Service stopped");
        outcome.and(finalize_res)
    }

    /// Validates configured game types against the factory at startup.
    ///
    /// Logs a warning for game types that currently have no registered implementation (for
    /// example, a retired type with in-flight clones or a new type pre-configured ahead of
    /// registration) and fails when a registered implementation cannot resolve proposal intervals
    /// or when no configured type resolves (unless the current anchor game is a retired clone of
    /// a configured type whose intervals resolve).
    ///
    /// # Errors
    ///
    /// Returns an error if `game_types` is empty, an RPC call fails, a registered implementation
    /// cannot resolve proposal intervals, or none of `game_types` resolves.
    pub async fn validate_game_types(
        factory_client: &dyn DisputeGameFactoryClient,
        verifier_client: &dyn AggregateVerifierClient,
        game_types: &[u32],
        anchor: AnchorSnapshot,
    ) -> Result<()> {
        ensure!(!game_types.is_empty(), "game-type must contain at least one game type");
        let anchor_block = anchor.anchor_root.l2_block_number;
        let mut resolved = 0usize;
        for &game_type in game_types {
            let impl_address = factory_client.game_impls(game_type).await.with_context(|| {
                format!("failed to read game implementation for game type {game_type}")
            })?;
            if impl_address.is_zero() {
                warn!(
                    game_type,
                    "no AggregateVerifier implementation registered for game type; \
                     monitoring existing clones and awaiting registration"
                );
                continue;
            }
            let (block_interval, intermediate_block_interval) = verifier_client
                .read_intervals_for_starting_block(impl_address, anchor_block)
                .await
                .with_context(|| {
                    format!(
                        "failed to resolve proposal intervals for game type {game_type} \
                         (implementation {impl_address})"
                    )
                })?;
            info!(
                game_type,
                anchor_block,
                block_interval,
                intermediate_block_interval,
                "resolved proposal intervals at anchor block"
            );
            resolved += 1;
        }

        if resolved == 0 && anchor.anchor_game != Address::ZERO {
            let anchor_game_type =
                verifier_client.game_type(anchor.anchor_game).await.with_context(|| {
                    format!("failed to read game type from anchor game {}", anchor.anchor_game)
                })?;
            if game_types.contains(&anchor_game_type) {
                let (block_interval, intermediate_block_interval) = verifier_client
                    .read_intervals_for_starting_block(anchor.anchor_game, anchor_block)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to resolve proposal intervals for retired game type \
                             {anchor_game_type} from anchor game {}",
                            anchor.anchor_game,
                        )
                    })?;
                warn!(
                    game_type = anchor_game_type,
                    anchor_game = %anchor.anchor_game,
                    anchor_block,
                    block_interval,
                    intermediate_block_interval,
                    "all configured game types are unregistered; continuing using retired anchor game"
                );
                resolved += 1;
            }
        }

        ensure!(
            resolved > 0,
            "none of the configured game types ({game_types:?}) has a registered \
             AggregateVerifier implementation"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        net::{Ipv4Addr, SocketAddr},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use alloy_primitives::{Address, B256, Bytes, U256};
    use alloy_provider::{ProviderBuilder, ProviderLayer, mock::Asserter};
    use alloy_rpc_types_eth::Block;
    use alloy_signer_local::PrivateKeySigner;
    use base_balance_monitor::BalanceMonitorLayer;
    use base_health::HealthServer;
    use base_proof_contracts::{
        AggregateVerifierClient, AnchorRoot, AnchorSnapshot, DisputeGameFactoryClient, GameInfo,
        GameStatus,
    };
    use base_proof_primitives::Proposal;
    use base_proof_rpc::{L1Provider, L2Provider};
    use base_protocol::OutputRoot;
    use base_prover_service_protocol::{ProofResult, ProofStatus, TeeKind, TeeProofResult};
    use base_tx_manager::{
        SendHandle, SendResponse, SignerConfig, TxCandidate, TxManager, TxManagerConfig,
        TxManagerError, test_utils::MockTxManager,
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
        sync::{Notify, oneshot},
        task::JoinHandle,
    };
    use tokio_util::sync::CancellationToken;
    use url::Url;

    use super::ChallengerService;
    use crate::{
        AnchorUpdater, ChallengeSubmitter, ChallengerConfig, Cli, Driver, DriverComponents,
        GameScanner, OutputValidator,
        test_utils::{
            DEFAULT_L1_HEAD, DEFAULT_TEE_PROVER, MockAggregateVerifier, MockDisputeGameFactory,
            MockGameState, MockL1, MockL2Provider, MockZkProofProvider, MockZkProofState, addr,
            build_test_header_and_account, factory_game, mock_anchor_registry, mock_state,
        },
    };

    fn test_config(l1_rpc: &str) -> ChallengerConfig {
        let cli = Cli::try_parse_from([
            "challenger",
            "--l1-eth-rpc",
            l1_rpc,
            "--l2-eth-rpc",
            "http://127.0.0.1:1",
            "--dispute-game-factory-addr",
            "0x1234567890123456789012345678901234567890",
            "--anchor-state-registry-addr",
            "0x2234567890123456789012345678901234567890",
            "--game-type",
            "1",
            "--zk-rpc-url",
            "http://127.0.0.1:1",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        ])
        .expect("parse test challenger CLI");
        let mut config = ChallengerConfig::from_cli(cli).expect("build test challenger config");
        config.health_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        config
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
        let manager = ChallengerService::build_tx_manager(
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

    #[tokio::test]
    async fn validate_game_types_succeeds_when_all_registered() {
        let factory = MockDisputeGameFactory::new(vec![]);
        let verifier = MockAggregateVerifier::new(HashMap::new()).with_intervals(100, 50);
        let anchor = AnchorSnapshot {
            anchor_root: AnchorRoot { root: Default::default(), l2_block_number: 0 },
            anchor_game: Address::ZERO,
        };

        ChallengerService::validate_game_types(&factory, &verifier, &[1, 2], anchor).await.unwrap();
    }

    #[tokio::test]
    async fn validate_game_types_allows_retired_or_pending_types_alongside_active_type() {
        let factory = MockDisputeGameFactory::new(vec![]);
        factory.set_game_impl(1, Address::ZERO);
        factory.set_game_impl(2, Address::repeat_byte(0x22));
        factory.set_game_impl(3, Address::ZERO);
        let verifier = MockAggregateVerifier::new(HashMap::new()).with_intervals(100, 50);
        let anchor = AnchorSnapshot {
            anchor_root: AnchorRoot { root: Default::default(), l2_block_number: 0 },
            anchor_game: Address::ZERO,
        };

        ChallengerService::validate_game_types(&factory, &verifier, &[1, 2, 3], anchor)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn validate_game_types_allows_all_retired_when_anchor_game_matches_configured_type() {
        let anchor_game = addr(10);
        let factory = MockDisputeGameFactory::new(vec![]);
        factory.set_game_impl(1, Address::ZERO);
        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, 100);
        state.game_type = 1;
        let verifier = MockAggregateVerifier::new(HashMap::from([(anchor_game, state)]))
            .with_intervals(100, 50);
        let anchor = AnchorSnapshot {
            anchor_root: AnchorRoot { root: Default::default(), l2_block_number: 100 },
            anchor_game,
        };

        ChallengerService::validate_game_types(&factory, &verifier, &[1], anchor).await.unwrap();
    }

    #[tokio::test]
    async fn validate_game_types_rejects_when_no_type_resolves() {
        let anchor_game = addr(10);
        let factory = MockDisputeGameFactory::new(vec![]);
        factory.set_game_impl(99, Address::ZERO);
        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, 100);
        state.game_type = 1;
        let verifier = MockAggregateVerifier::new(HashMap::from([(anchor_game, state)]))
            .with_intervals(100, 50);
        let anchor = AnchorSnapshot {
            anchor_root: AnchorRoot { root: Default::default(), l2_block_number: 100 },
            anchor_game,
        };

        let err = ChallengerService::validate_game_types(&factory, &verifier, &[99], anchor)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("none of the configured game types"));
    }

    #[tokio::test]
    async fn validate_game_types_rejects_when_registered_impl_fails_interval_read() {
        let bad_impl = Address::repeat_byte(0x99);
        let factory = MockDisputeGameFactory::new(vec![]);
        factory.set_game_impl(1, Address::repeat_byte(0x11));
        factory.set_game_impl(2, bad_impl);
        let verifier = MockAggregateVerifier::new(HashMap::new()).with_intervals(100, 50);
        verifier.fail_intervals_for(bad_impl);
        let anchor = AnchorSnapshot {
            anchor_root: AnchorRoot { root: Default::default(), l2_block_number: 0 },
            anchor_game: Address::ZERO,
        };

        let err = ChallengerService::validate_game_types(&factory, &verifier, &[1, 2], anchor)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("game type 2"), "unexpected error: {message}");
        assert!(message.contains(&bad_impl.to_string()), "unexpected error: {message}");
    }

    #[tokio::test]
    async fn validate_game_types_propagates_anchor_game_type_read_error() {
        let anchor_game = addr(10);
        let factory = MockDisputeGameFactory::new(vec![]);
        factory.set_game_impl(1, Address::ZERO);
        // Absent from MockAggregateVerifier so `game_type(anchor_game)` returns an RPC/read error.
        let verifier = MockAggregateVerifier::new(HashMap::new()).with_intervals(100, 50);
        let anchor = AnchorSnapshot {
            anchor_root: AnchorRoot { root: Default::default(), l2_block_number: 100 },
            anchor_game,
        };

        let err = ChallengerService::validate_game_types(&factory, &verifier, &[1], anchor)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("failed to read game type from anchor game"),
            "unexpected error: {message}"
        );
        assert!(message.contains(&anchor_game.to_string()), "unexpected error: {message}");
    }

    const TEST_TIMEOUT: Duration = Duration::from_millis(50);

    async fn http_get_status(addr: SocketAddr, path: &str) -> u16 {
        let mut stream = TcpStream::connect(addr).await.expect("connect to health server");
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.expect("write HTTP request");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("read HTTP response");
        let status_line = std::str::from_utf8(&resp)
            .expect("valid UTF-8 response")
            .lines()
            .next()
            .expect("HTTP status line");
        status_line
            .split_whitespace()
            .nth(1)
            .expect("HTTP status code")
            .parse()
            .expect("numeric HTTP status code")
    }

    #[test]
    fn l1_rpc_config_enforces_default_and_respects_larger_tx_manager_network_timeout() {
        let endpoint = Url::parse("http://127.0.0.1:8545").expect("valid URL");
        let default_cfg =
            ChallengerService::l1_rpc_config(endpoint.clone(), Duration::from_secs(10));
        assert_eq!(default_cfg.timeout, Duration::from_secs(30));

        let extended_cfg = ChallengerService::l1_rpc_config(endpoint, Duration::from_secs(45));
        assert_eq!(extended_cfg.timeout, Duration::from_secs(45));
    }

    #[tokio::test]
    async fn run_exits_cleanly_when_cancelled_before_startup() {
        let occupied = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind occupied port");
        let mut config = test_config("http://127.0.0.1:1");
        config.health_addr = occupied.local_addr().expect("occupied local addr");
        let cancel = CancellationToken::new();
        cancel.cancel();

        let result = ChallengerService::run(config, cancel).await;
        assert!(result.is_ok(), "pre-cancelled service should exit Ok: {result:?}");
    }

    #[tokio::test]
    async fn run_exits_cleanly_when_cancelled_during_startup_rpc() {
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

        let config = test_config(&format!("http://{l1_addr}"));
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let run_handle =
            tokio::spawn(async move { ChallengerService::run(config, run_cancel).await });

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
    async fn run_fails_fast_when_health_port_is_in_use() {
        let occupied = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind occupied port");
        let mut config = test_config("http://127.0.0.1:1");
        config.health_addr = occupied.local_addr().expect("occupied local addr");

        let err = ChallengerService::run(config, CancellationToken::new())
            .await
            .expect_err("occupied health port must fail startup");
        assert!(
            err.to_string().contains("failed to bind health server"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn run_redacts_l1_credentials_on_startup_error() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind closing L1 listener");
        let l1_addr = listener.local_addr().expect("closing L1 addr");
        let listener_handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });

        let config = test_config(&format!(
            "http://rpcuser:secret-pass@{l1_addr}/v2/secret-api-key?token=secret-tok"
        ));
        let err = ChallengerService::run(config, CancellationToken::new())
            .await
            .expect_err("closed L1 connection must fail startup");
        let formatted = format!("{err:#}");
        for secret in ["rpcuser", "secret-pass", "secret-api-key", "secret-tok"] {
            assert!(!formatted.contains(secret), "leaked {secret} in error: {formatted}");
        }

        listener_handle.abort();
        let _ = listener_handle.await;
    }

    #[tokio::test]
    async fn run_until_shutdown_keeps_healthz_up_and_readyz_503_during_driver_drain() {
        let service_cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = Arc::new(AtomicBool::new(true));
        let health_server = HealthServer::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind loopback health listener");
        let health_addr = health_server.local_addr();
        let health_handle =
            tokio::spawn(health_server.serve(Arc::clone(&ready), health_cancel.clone()));

        assert_eq!(http_get_status(health_addr, "/healthz").await, 200);
        assert_eq!(http_get_status(health_addr, "/readyz").await, 200);

        let asserter = Asserter::new();
        asserter.push_success(&U256::from(1_000u64));
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let (layer, mut balance_rx) = BalanceMonitorLayer::new(
            Address::repeat_byte(0x11),
            service_cancel.clone(),
            BalanceMonitorLayer::DEFAULT_POLL_INTERVAL,
        );
        let _ = layer.layer(provider);
        drop(layer);
        let balance_updated = Arc::new(Notify::new());
        let balance_updated_clone = Arc::clone(&balance_updated);
        let monitor_stopped = Arc::new(AtomicBool::new(false));
        let monitor_stopped_clone = Arc::clone(&monitor_stopped);
        let balance_monitor_handle = tokio::spawn(async move {
            while balance_rx.changed().await.is_ok() {
                let _ = *balance_rx.borrow_and_update();
                balance_updated_clone.notify_one();
            }
            monitor_stopped_clone.store(true, Ordering::SeqCst);
        });
        tokio::time::timeout(Duration::from_secs(2), balance_updated.notified())
            .await
            .expect("balance monitor should publish initial balance");

        let tx_closed = Arc::new(Notify::new());
        let tx_closed_driver = Arc::clone(&tx_closed);
        let release_drain = Arc::new(Notify::new());
        let release_drain_driver = Arc::clone(&release_drain);
        let driver_in_drain = Arc::new(Notify::new());
        let driver_in_drain_clone = Arc::clone(&driver_in_drain);
        let driver_unblocked = Arc::new(AtomicBool::new(false));
        let driver_unblocked_clone = Arc::clone(&driver_unblocked);
        let driver_fut = async move {
            tx_closed_driver.notified().await;
            driver_in_drain_clone.notify_one();
            release_drain_driver.notified().await;
            driver_unblocked_clone.store(true, Ordering::SeqCst);
        };

        let shutdown_service_cancel = service_cancel.clone();
        let shutdown_health_cancel = health_cancel.clone();
        let shutdown_ready = Arc::clone(&ready);
        let shutdown_task = tokio::spawn(async move {
            ChallengerService::run_until_shutdown(
                &shutdown_service_cancel,
                &shutdown_ready,
                driver_fut,
                move || tx_closed.notify_one(),
                (&shutdown_health_cancel, health_handle),
                Some(balance_monitor_handle),
                (Duration::from_secs(2), Duration::from_secs(2)),
            )
            .await
        });

        service_cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), driver_in_drain.notified())
            .await
            .expect("driver should enter drain once tx_manager closes");

        // During Phase-1 drain, /healthz must stay 200 while /readyz returns 503.
        assert_eq!(http_get_status(health_addr, "/healthz").await, 200);
        assert_eq!(http_get_status(health_addr, "/readyz").await, 503);
        assert!(!health_cancel.is_cancelled());

        release_drain.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(2), shutdown_task)
            .await
            .expect("shutdown should complete promptly once driver drains")
            .expect("shutdown task should not panic");

        assert!(result.is_ok(), "clean cancellation should return Ok: {result:?}");
        assert!(health_cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(driver_unblocked.load(Ordering::SeqCst));
        assert!(monitor_stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_cancels_and_errors_on_unexpected_health_exit() {
        let panicked: JoinHandle<eyre::Result<()>> = tokio::spawn(async { panic!("boom") });
        for (health_handle, expected) in [
            (tokio::spawn(async { Ok(()) }), "health server exited unexpectedly"),
            (
                tokio::spawn(async { Err(eyre::eyre!("listener failed")) }),
                "health server exited with error",
            ),
            (panicked, "health server task panicked"),
        ] {
            let service_cancel = CancellationToken::new();
            let health_cancel = CancellationToken::new();
            let ready = AtomicBool::new(true);
            let tx_closed = Arc::new(Notify::new());
            let tx_closed_driver = Arc::clone(&tx_closed);
            let monitor_stopped = Arc::new(AtomicBool::new(false));
            let balance_monitor_handle = {
                let monitor_cancel = service_cancel.clone();
                let monitor_stopped = Arc::clone(&monitor_stopped);
                tokio::spawn(async move {
                    monitor_cancel.cancelled().await;
                    monitor_stopped.store(true, Ordering::SeqCst);
                })
            };

            let err = tokio::time::timeout(
                Duration::from_secs(2),
                ChallengerService::run_until_shutdown(
                    &service_cancel,
                    &ready,
                    async move { tx_closed_driver.notified().await },
                    move || {
                        tx_closed.notify_one();
                    },
                    (&health_cancel, health_handle),
                    Some(balance_monitor_handle),
                    (Duration::from_secs(2), Duration::from_secs(2)),
                ),
            )
            .await
            .expect("unexpected health exit must stop service promptly")
            .expect_err("unexpected health exit must fail service");

            assert!(err.to_string().contains(expected), "expected {expected:?}, got: {err:#}");
            assert!(service_cancel.is_cancelled());
            assert!(!ready.load(Ordering::SeqCst));
            assert!(monitor_stopped.load(Ordering::SeqCst));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn run_until_shutdown_bounds_stalled_driver_drain_and_errors() {
        let service_cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let tx_closed = Arc::new(AtomicBool::new(false));
        let tx_closed_cb = Arc::clone(&tx_closed);
        let driver_dropped = CancellationToken::new();
        let driver_drop_guard = driver_dropped.clone().drop_guard();
        let monitor_stopped = Arc::new(AtomicBool::new(false));
        let balance_monitor_handle = {
            let monitor_cancel = service_cancel.clone();
            let monitor_stopped = Arc::clone(&monitor_stopped);
            tokio::spawn(async move {
                monitor_cancel.cancelled().await;
                monitor_stopped.store(true, Ordering::SeqCst);
            })
        };
        let health_handle = {
            let health_cancel = health_cancel.clone();
            tokio::spawn(async move {
                health_cancel.cancelled().await;
                Ok(())
            })
        };

        service_cancel.cancel();
        let start = tokio::time::Instant::now();
        let err = ChallengerService::run_until_shutdown(
            &service_cancel,
            &ready,
            async move {
                let _guard = driver_drop_guard;
                std::future::pending::<()>().await;
            },
            move || tx_closed_cb.store(true, Ordering::SeqCst),
            (&health_cancel, health_handle),
            Some(balance_monitor_handle),
            (
                ChallengerService::SHUTDOWN_DRAIN_TIMEOUT,
                ChallengerService::SHUTDOWN_FINALIZE_TIMEOUT,
            ),
        )
        .await
        .expect_err("timed-out driver drain must return an error");
        let elapsed = start.elapsed();

        assert!(
            err.to_string().contains("draining challenger driver"),
            "unexpected error: {err:#}"
        );
        assert!(tx_closed.load(Ordering::SeqCst));
        assert!(driver_dropped.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
        assert!(health_cancel.is_cancelled());
        assert!(monitor_stopped.load(Ordering::SeqCst));
        assert!(
            elapsed >= ChallengerService::SHUTDOWN_DRAIN_TIMEOUT
                && elapsed < ChallengerService::SHUTDOWN_DRAIN_TIMEOUT + Duration::from_secs(1),
            "expected drain timeout around {:?}, got {elapsed:?}",
            ChallengerService::SHUTDOWN_DRAIN_TIMEOUT
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_until_shutdown_finalizes_concurrently_and_aborts_stalled_tasks() {
        let service_cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let health_aborted = CancellationToken::new();
        let health_drop_guard = health_aborted.clone().drop_guard();
        let balance_aborted = CancellationToken::new();
        let balance_drop_guard = balance_aborted.clone().drop_guard();

        let health_handle = tokio::spawn(async move {
            let _guard = health_drop_guard;
            std::future::pending::<eyre::Result<()>>().await
        });
        let balance_monitor_handle = tokio::spawn(async move {
            let _guard = balance_drop_guard;
            std::future::pending::<()>().await;
        });

        service_cancel.cancel();
        let start = tokio::time::Instant::now();
        let err = ChallengerService::run_until_shutdown(
            &service_cancel,
            &ready,
            async {},
            || {},
            (&health_cancel, health_handle),
            Some(balance_monitor_handle),
            (TEST_TIMEOUT, ChallengerService::SHUTDOWN_FINALIZE_TIMEOUT),
        )
        .await
        .expect_err("stalled phase-2 tasks must time out with an error");
        let elapsed = start.elapsed();

        assert!(
            err.to_string().contains("shutting down health server and balance monitor"),
            "unexpected error: {err:#}"
        );
        assert!(health_cancel.is_cancelled());
        assert!(health_aborted.is_cancelled(), "stalled health server task must be aborted");
        assert!(balance_aborted.is_cancelled(), "stalled balance monitor task must be aborted");
        assert!(
            elapsed >= ChallengerService::SHUTDOWN_FINALIZE_TIMEOUT
                && elapsed < ChallengerService::SHUTDOWN_FINALIZE_TIMEOUT + Duration::from_secs(1),
            "expected concurrent phase-2 finalize timeout around {:?}, got {elapsed:?}",
            ChallengerService::SHUTDOWN_FINALIZE_TIMEOUT
        );
    }

    #[tokio::test]
    async fn run_until_shutdown_cancels_and_errors_when_driver_exits_unexpectedly() {
        let service_cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let tx_closed = Arc::new(AtomicBool::new(false));
        let tx_closed_cb = Arc::clone(&tx_closed);
        let monitor_stopped = Arc::new(AtomicBool::new(false));
        let balance_monitor_handle = {
            let monitor_cancel = service_cancel.clone();
            let monitor_stopped = Arc::clone(&monitor_stopped);
            tokio::spawn(async move {
                monitor_cancel.cancelled().await;
                monitor_stopped.store(true, Ordering::SeqCst);
            })
        };
        let health_handle = {
            let health_cancel = health_cancel.clone();
            tokio::spawn(async move {
                health_cancel.cancelled().await;
                Ok(())
            })
        };

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            ChallengerService::run_until_shutdown(
                &service_cancel,
                &ready,
                async {},
                move || tx_closed_cb.store(true, Ordering::SeqCst),
                (&health_cancel, health_handle),
                Some(balance_monitor_handle),
                (Duration::from_secs(2), Duration::from_secs(2)),
            ),
        )
        .await
        .expect("unexpected driver exit should shut down background tasks promptly")
        .expect_err("unexpected driver exit must return an error");

        assert!(
            err.to_string().contains("challenger driver exited unexpectedly"),
            "unexpected error: {err:#}"
        );
        assert!(service_cancel.is_cancelled());
        assert!(health_cancel.is_cancelled());
        assert!(tx_closed.load(Ordering::SeqCst));
        assert!(!ready.load(Ordering::SeqCst));
        assert!(monitor_stopped.load(Ordering::SeqCst));
    }

    #[derive(Debug, Clone)]
    struct ClosableTxManager {
        entered: Arc<Notify>,
        closed: CancellationToken,
    }

    impl TxManager for ClosableTxManager {
        async fn send(&self, _candidate: TxCandidate) -> SendResponse {
            self.entered.notify_one();
            self.closed.cancelled().await;
            Err(TxManagerError::ChannelClosed)
        }

        async fn send_async(&self, _candidate: TxCandidate) -> SendHandle {
            let (_tx, rx) = oneshot::channel();
            SendHandle::new(rx)
        }

        fn sender_address(&self) -> Address {
            Address::repeat_byte(0xAA)
        }
    }

    #[tokio::test]
    async fn run_until_shutdown_drains_real_driver_blocked_in_scan() {
        let service_cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = AtomicBool::new(true);
        let scan_entered = Arc::new(Notify::new());

        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        *factory.block_game_count.lock().unwrap() = Some(Arc::clone(&scan_entered));
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::new()));
        let anchor_registry = mock_anchor_registry(Address::ZERO);
        let l2 = Arc::new(MockL2Provider::default());
        let prover = Arc::new(MockZkProofProvider::default());

        let driver = Driver::new(DriverComponents {
            scanner: GameScanner::new(
                Arc::<MockDisputeGameFactory>::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
                Arc::<MockAggregateVerifier>::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
                Arc::clone(&anchor_registry),
                vec![1],
            ),
            validator: OutputValidator::new(Arc::clone(&l2)),
            proof_requester: prover,
            submitter: ChallengeSubmitter::new(MockTxManager::with_responses(vec![])),
            l1_provider: Arc::new(MockL1::failure("unused")) as Arc<dyn L1Provider>,
            verifier_client: verifier as Arc<dyn AggregateVerifierClient>,
            bond_manager: None,
            anchor_updater: AnchorUpdater::new(
                factory as Arc<dyn DisputeGameFactoryClient>,
                anchor_registry,
                l2 as Arc<dyn L2Provider>,
                Address::ZERO,
                vec![1],
            ),
            poll_interval: Duration::from_millis(10),
            max_proof_duration: Duration::from_secs(60),
            tee_submit_retry_limit: 0,
            cancel: service_cancel.child_token(),
        });

        let health_handle = {
            let health_cancel = health_cancel.clone();
            tokio::spawn(async move {
                health_cancel.cancelled().await;
                Ok(())
            })
        };

        let shutdown_cancel = service_cancel.clone();
        let shutdown_health_cancel = health_cancel.clone();
        let shutdown_ready = Arc::new(ready);
        let task_ready = Arc::clone(&shutdown_ready);
        let shutdown_task = tokio::spawn(async move {
            ChallengerService::run_until_shutdown(
                &shutdown_cancel,
                &task_ready,
                driver.run(),
                || {},
                (&shutdown_health_cancel, health_handle),
                None,
                (Duration::from_secs(2), Duration::from_secs(2)),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), scan_entered.notified())
            .await
            .expect("driver should enter blocked factory scan");
        service_cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(2), shutdown_task)
            .await
            .expect("real driver blocked in scan must drain promptly on shutdown")
            .expect("shutdown task should not panic");

        assert!(result.is_ok(), "clean real-driver shutdown must return Ok: {result:?}");
        assert!(health_cancel.is_cancelled());
        assert!(!shutdown_ready.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_until_shutdown_drains_real_driver_blocked_in_submit_without_zk_fallback() {
        let storage = B256::repeat_byte(0xBB);
        let (header_15, account_15) = build_test_header_and_account(15, storage);
        let root_15 =
            OutputRoot::from_parts(header_15.state_root, storage, header_15.hash_slow()).hash();
        let (header_20, account_20) = build_test_header_and_account(20, storage);
        let root_20 =
            OutputRoot::from_parts(header_20.state_root, storage, header_20.hash_slow()).hash();

        let l2 = MockL2Provider::default();
        l2.insert_block(15, header_15, account_15);
        l2.insert_block(20, header_20, account_20);
        let l2 = Arc::new(l2);

        let factory = Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 1)]));
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([(
            addr(0),
            MockGameState {
                tee_prover: DEFAULT_TEE_PROVER,
                game_info: GameInfo {
                    root_claim: B256::repeat_byte(0xFF),
                    l2_block_number: 20,
                    parent_address: Address::ZERO,
                },
                starting_block_number: 10,
                l1_head: DEFAULT_L1_HEAD,
                intermediate_output_roots: vec![root_15, B256::repeat_byte(0xFF)],
                ..Default::default()
            },
        )])));
        let anchor_registry = mock_anchor_registry(Address::ZERO);
        let tee_proposal = Proposal {
            output_root: root_20,
            signature: Bytes::from_static(&[0; 65]),
            l1_origin_hash: DEFAULT_L1_HEAD,
            l1_origin_number: 1000,
            l2_block_number: 20,
            prev_output_root: root_15,
            config_hash: B256::ZERO,
            schedule_id: B256::ZERO,
        };
        let prover = Arc::new(MockZkProofProvider {
            state: Mutex::new(MockZkProofState {
                proof_status: ProofStatus::Succeeded,
                result: Some(ProofResult::Tee(TeeProofResult {
                    intermediate_roots: vec![root_20],
                    aggregate_proposal: tee_proposal,
                    tee_kind: TeeKind::AwsNitro,
                    tee_signer: DEFAULT_TEE_PROVER,
                })),
                ..Default::default()
            }),
        });

        let service_cancel = CancellationToken::new();
        let health_cancel = CancellationToken::new();
        let ready = Arc::new(AtomicBool::new(true));
        let submit_entered = Arc::new(Notify::new());
        let tx_closed = CancellationToken::new();
        let tx_manager =
            ClosableTxManager { entered: Arc::clone(&submit_entered), closed: tx_closed.clone() };

        let driver = Driver::new(DriverComponents {
            scanner: GameScanner::new(
                Arc::<MockDisputeGameFactory>::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
                Arc::<MockAggregateVerifier>::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
                Arc::clone(&anchor_registry),
                vec![1],
            ),
            validator: OutputValidator::new(Arc::clone(&l2)),
            proof_requester: Arc::clone(&prover),
            submitter: ChallengeSubmitter::new(tx_manager),
            l1_provider: Arc::new(MockL1::success(DEFAULT_L1_HEAD, 1000)) as Arc<dyn L1Provider>,
            verifier_client: verifier as Arc<dyn AggregateVerifierClient>,
            bond_manager: None,
            anchor_updater: AnchorUpdater::new(
                factory as Arc<dyn DisputeGameFactoryClient>,
                anchor_registry,
                l2 as Arc<dyn L2Provider>,
                Address::ZERO,
                vec![1],
            ),
            poll_interval: Duration::from_millis(1),
            max_proof_duration: Duration::from_secs(60),
            // Zero retries so any normal submission error would immediately trigger ZK fallback.
            tee_submit_retry_limit: 0,
            cancel: service_cancel.child_token(),
        });

        let health_handle = {
            let health_cancel = health_cancel.clone();
            tokio::spawn(async move {
                health_cancel.cancelled().await;
                Ok(())
            })
        };

        let shutdown_cancel = service_cancel.clone();
        let shutdown_health_cancel = health_cancel.clone();
        let task_ready = Arc::clone(&ready);
        let close_token = tx_closed.clone();
        let shutdown_task = tokio::spawn(async move {
            ChallengerService::run_until_shutdown(
                &shutdown_cancel,
                &task_ready,
                driver.run(),
                move || close_token.cancel(),
                (&shutdown_health_cancel, health_handle),
                None,
                (Duration::from_secs(2), Duration::from_secs(2)),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), submit_entered.notified())
            .await
            .expect("driver should reach in-flight TEE dispute submission");
        service_cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(2), shutdown_task)
            .await
            .expect("closing tx_manager must unblock real driver submission drain promptly")
            .expect("shutdown task should not panic");

        assert!(result.is_ok(), "clean submit-drain shutdown must return Ok: {result:?}");
        assert!(tx_closed.is_cancelled());
        assert!(health_cancel.is_cancelled());
        assert!(!ready.load(Ordering::SeqCst));
        assert_eq!(
            prover.state.lock().unwrap().prove_block_range_log.len(),
            1,
            "ChannelClosed during shutdown drain must not start a ZK fallback proof"
        );
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn run_keeps_up_gauge_zero_when_startup_fails() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut config = test_config("http://127.0.0.1:1");
                config.health_addr = occupied.local_addr().unwrap();
                let _ = ChallengerService::run(config, CancellationToken::new()).await;
                drop(occupied);
            });
        });

        let up_value =
            snapshotter.snapshot().into_vec().into_iter().find_map(|(key, _, _, value)| {
                if key.kind() == MetricKind::Gauge
                    && key.key().name() == "base_challenger.up"
                    && let DebugValue::Gauge(v) = value
                {
                    return Some(v.into_inner());
                }
                None
            });
        assert_eq!(up_value, Some(0.0));
    }
}
