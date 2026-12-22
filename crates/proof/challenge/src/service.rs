//! Full challenger service lifecycle.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use alloy_primitives::Address;
use alloy_provider::{Provider, ProviderBuilder, RootProvider};
use base_balance_monitor::BalanceMonitorLayer;
use base_cli_utils::RuntimeManager;
use base_health::HealthServer;
use base_proof_contracts::{
    AggregateVerifierClient, AggregateVerifierContractClient, AnchorSnapshot,
    AnchorStateRegistryClient, AnchorStateRegistryContractClient, DelayedWETHClient,
    DelayedWETHContractClient, DisputeGameFactoryClient, DisputeGameFactoryContractClient,
};
use base_proof_rpc::{L1Client, L1Provider, L2Client, L2Provider, RpcClientConfig};
use base_prover_service_client::{ProofRequesterClient, ProverServiceClientConfig};
use base_runtime::TokioRuntime;
use base_tx_manager::{BaseTxMetrics, NonceMode, SignerConfig, SimpleTxManager, TxManagerConfig};
use eyre::{Result, WrapErr, ensure};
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
        let tx_manager =
            Self::build_tx_manager(l1_provider, config.signing, config.tx_manager, chain_id)
                .await?;
        let submitter = ChallengeSubmitter::new(tx_manager);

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
            read_provider.clone(),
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
        info!(endpoint = %config.l2_eth_rpc, "L2 client initialized");

        let proof_requester_config = ProverServiceClientConfig::new(config.zk_rpc_url.to_string())
            .with_request_timeout(config.zk_request_timeout);
        let proof_requester = Arc::new(ProofRequesterClient::connect(&proof_requester_config)?);
        info!(endpoint = %config.zk_rpc_url, "Prover-service requester client initialized");

        let l1_client = L1Client::new(RpcClientConfig::new(l1_rpc_url))
            .map_err(|e| eyre::eyre!("failed to create L1 client: {e}"))?;
        let l1_provider: Arc<dyn L1Provider> = Arc::new(l1_client);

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
                Arc::new(DelayedWETHContractClient::new(read_provider))
                    as Arc<dyn DelayedWETHClient>,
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

        // Signal readiness immediately after initialization — the driver loop
        // itself is purely operational work that should not gate readiness probes.
        ready.store(true, Ordering::SeqCst);
        info!("service is ready");

        // Drop guard ensures child tasks are cancelled even if the driver panics.
        let cancel_guard = cancel.clone().drop_guard();
        driver.run().await;
        drop(cancel_guard);

        info!("Driver stopped, shutting down...");
        ready.store(false, Ordering::SeqCst);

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
        Ok(())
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
    use std::{collections::HashMap, time::Duration};

    use alloy_primitives::Address;
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use alloy_rpc_types_eth::Block;
    use alloy_signer_local::PrivateKeySigner;
    use base_proof_contracts::{AnchorRoot, AnchorSnapshot, GameStatus};
    use base_tx_manager::{SignerConfig, TxCandidate, TxManager, TxManagerConfig, TxManagerError};

    use super::ChallengerService;
    use crate::test_utils::{MockAggregateVerifier, MockDisputeGameFactory, addr, mock_state};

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
}
