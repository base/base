//! Full proposer service lifecycle.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::Address;
use alloy_provider::{Provider, ProviderBuilder};
use base_balance_monitor::BalanceMonitorLayer;
use base_cli_utils::RuntimeManager;
use base_health::HealthServer;
use base_proof_contracts::{
    AggregateVerifierClient, AggregateVerifierContractClient, AnchorStateRegistryClient,
    AnchorStateRegistryContractClient, DisputeGameFactoryClient, DisputeGameFactoryContractClient,
};
use base_proof_rpc::{
    HttpProvider, L1Client, L1ClientConfig, L2Client, L2ClientConfig, RollupClient,
    RollupClientConfig,
};
use base_prover_service_client::{
    ProofRequesterClient, ProofRequesterProvider, ProverServiceClientConfig,
};
use base_tx_manager::{BaseTxMetrics, SimpleTxManager};
use eyre::{Result, WrapErr};
use tokio::task::JoinHandle;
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
        let cancel = CancellationToken::new();
        let signal_handle = RuntimeManager::install_signal_handler(cancel.clone());
        let result = Self::run_until_cancelled(config, cancel.clone()).await;

        cancel.cancel();
        signal_handle.abort();
        match signal_handle.await {
            Ok(()) => {}
            Err(e) if e.is_cancelled() => {}
            Err(e) => warn!(error = %e, "Signal handler task panicked"),
        }

        result
    }

    async fn run_until_cancelled(config: ProposerConfig, cancel: CancellationToken) -> Result<()> {
        let _cancel_guard = cancel.clone().drop_guard();

        // Install the default rustls CryptoProvider before any TLS connections are created.
        // Required by rustls 0.23+ when custom TLS configs are used (e.g. skip_tls_verify).
        let _ = rustls::crypto::ring::default_provider().install_default();

        info!(version = env!("CARGO_PKG_VERSION"), "Proposer starting");
        info!(
            dry_run = config.dry_run,
            anchor_state_registry = %config.anchor_state_registry_addr,
            dispute_game_factory = %config.dispute_game_factory_addr,
            game_type = config.game_type,
            poll_interval = ?config.poll_interval,
            rpc_timeout = ?config.rpc_timeout,
            health_addr = %config.health_addr,
            admin_addr = ?config.admin_addr,
            "Resolved configuration"
        );

        let l1_config = L1ClientConfig::new(config.l1_eth_rpc.clone())
            .with_timeout(config.rpc_timeout)
            .with_retry_config(config.retry)
            .with_skip_tls_verify(config.skip_tls_verify)
            .with_metrics_prefix("base_proposer");
        let l1_client = Arc::new(L1Client::new(l1_config)?);
        info!(endpoint = %config.l1_eth_rpc, "L1 client initialized");

        let l2_config = L2ClientConfig::new(config.l2_eth_rpc.clone())
            .with_timeout(config.rpc_timeout)
            .with_retry_config(config.retry)
            .with_skip_tls_verify(config.skip_tls_verify)
            .with_metrics_prefix("base_proposer");
        let l2_client = Arc::new(L2Client::new(l2_config)?);
        info!(endpoint = %config.l2_eth_rpc, "L2 client initialized");

        let rollup_config = RollupClientConfig::new(config.rollup_rpc.clone())
            .with_timeout(config.rpc_timeout)
            .with_retry_config(config.retry)
            .with_skip_tls_verify(config.skip_tls_verify);
        let rollup_client = Arc::new(RollupClient::new(rollup_config)?);
        info!(endpoint = %config.rollup_rpc, "Rollup client initialized");

        let prover_service_config = ProverServiceClientConfig::new(config.prover_rpc.to_string());
        let proof_requester = ProofRequesterClient::connect(&prover_service_config)
            .wrap_err("failed to create prover-service requester client")?;
        let proof_requester: Arc<dyn ProofRequesterProvider> = Arc::new(proof_requester);
        info!(endpoint = %config.prover_rpc, "Prover-service requester client initialized");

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
        info!(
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
        let submit_timeout =
            config.tx_manager.as_ref().map_or(Some(DEFAULT_SUBMIT_TIMEOUT), |tx| {
                (!tx.tx_send_timeout.is_zero())
                    .then(|| tx.tx_send_timeout.saturating_add(SUBMIT_TIMEOUT_SLACK))
            });

        let (output_proposer, proposer_address): (Arc<dyn OutputProposer>, Option<Address>) =
            if config.dry_run {
                info!("Dry-run mode enabled - proofs will be sourced but NOT submitted onchain");
                (Arc::new(crate::DryRunProposer), None)
            } else {
                let signing = config.signing.ok_or_else(|| {
                    eyre::eyre!("signing config required when not in dry-run mode")
                })?;
                let tx_config = config.tx_manager.ok_or_else(|| {
                    eyre::eyre!("tx manager config required when not in dry-run mode")
                })?;

                let sender_addr = signing.address();

                let l1_tx_provider = Self::build_l1_tx_provider(
                    &l1_client,
                    sender_addr,
                    config.metrics.enabled,
                    &cancel,
                );

                let l1_chain_id =
                    l1_tx_provider.get_chain_id().await.wrap_err("failed to fetch L1 chain ID")?;
                let tx_manager = SimpleTxManager::new(
                    l1_tx_provider,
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
                (Arc::new(submitter), Some(sender_addr))
            };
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

        let ready = Arc::new(AtomicBool::new(false));
        let health_handle: JoinHandle<Result<()>> = {
            let ready = Arc::clone(&ready);
            let addr = config.health_addr;
            let health_cancel = cancel.clone();
            tokio::spawn(async move { HealthServer::serve(addr, ready, health_cancel).await })
        };

        let admin_server = if let Some(admin_addr) = config.admin_addr {
            info!("Admin RPC enabled");
            let driver = Arc::clone(&driver_handle);
            Some(crate::admin::ProposerAdminApiServerImpl::spawn(admin_addr, driver).await?)
        } else {
            None
        };

        driver_handle
            .start_proposer()
            .await
            .map_err(|e| eyre::eyre!("failed to start proposer: {e}"))?;

        ready.store(true, Ordering::SeqCst);
        Metrics::record_startup();
        info!(
            poll_interval = ?config.poll_interval,
            game_type = config.game_type,
            "Service is ready"
        );

        cancel.cancelled().await;
        info!("Shutdown signal received, stopping service...");

        ready.store(false, Ordering::SeqCst);

        // Unconditional: a run that exited on the shutdown signal still needs joining.
        if let Err(e) = driver_handle.stop_proposer().await {
            info!(reason = %e, "Proposer driver was already stopped");
        }

        if let Some(admin_server) = admin_server {
            let _ = admin_server.stop();
            admin_server.stopped().await;
        }

        match health_handle.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "Health server error during shutdown"),
            Err(e) => warn!(error = %e, "Health server task panicked"),
        }

        info!("Service stopped");
        Ok(())
    }

    fn build_l1_tx_provider(
        l1_client: &L1Client,
        sender_addr: Address,
        metrics_enabled: bool,
        cancel: &CancellationToken,
    ) -> HttpProvider {
        if metrics_enabled {
            let (layer, balance_rx) = BalanceMonitorLayer::new(
                sender_addr,
                cancel.clone(),
                BalanceMonitorLayer::DEFAULT_POLL_INTERVAL,
            );
            let provider = ProviderBuilder::default()
                .layer(layer)
                .connect_provider(l1_client.provider().clone());
            tokio::spawn(async move {
                let mut rx = balance_rx;
                while rx.changed().await.is_ok() {
                    Metrics::account_balance_wei().set(f64::from(*rx.borrow_and_update()));
                }
            });
            info!(addr = %sender_addr, "Balance monitor started");
            provider
        } else {
            l1_client.provider().clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error as StdError, time::Duration};

    use alloy_primitives::Address;
    use alloy_provider::Provider;
    use base_cli_utils::{LogConfig, MetricsConfig};
    use base_proof_contracts::ContractError;
    use base_proof_rpc::{L1Client, L1ClientConfig};
    use base_retry::RetryConfig;
    use serde_json::Value;
    use tokio::{
        io::AsyncReadExt,
        net::{TcpListener, TcpStream},
        sync::watch,
    };
    use tokio_util::sync::CancellationToken;
    use url::Url;

    use super::ProposerService;
    use crate::config::ProposerConfig;

    const TEST_RPC_TIMEOUT: Duration = Duration::from_millis(150);
    const TEST_OUTER_TIMEOUT: Duration = Duration::from_secs(5);
    const TEST_SENDER_ADDR: Address = Address::repeat_byte(0x44);

    #[derive(Default)]
    struct RpcEvents {
        received: Vec<String>,
        closed: Vec<String>,
    }

    struct StallingRpcServer {
        url: Url,
        events: watch::Receiver<RpcEvents>,
        shutdown: CancellationToken,
    }

    impl StallingRpcServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (events_tx, events_rx) = watch::channel(RpcEvents::default());
            let shutdown = CancellationToken::new();

            let accept_shutdown = shutdown.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = accept_shutdown.cancelled() => break,
                        accepted = listener.accept() => {
                            let Ok((socket, _)) = accepted else { break };
                            let conn_events = events_tx.clone();
                            let conn_shutdown = accept_shutdown.clone();
                            tokio::spawn(async move {
                                tokio::select! {
                                    () = conn_shutdown.cancelled() => {}
                                    () = handle_stalling_connection(socket, conn_events) => {}
                                }
                            });
                        }
                    }
                }
            });

            Self {
                url: Url::parse(&format!("http://{addr}")).unwrap(),
                events: events_rx,
                shutdown,
            }
        }

        async fn wait_received(&self, method: &str) {
            let mut rx = self.events.clone();
            tokio::time::timeout(
                TEST_OUTER_TIMEOUT,
                rx.wait_for(|events| events.received.iter().any(|m| m == method)),
            )
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {method} request"))
            .expect("stalling RPC server event channel closed");
        }

        async fn wait_closed(&self, method: &str) {
            let mut rx = self.events.clone();
            tokio::time::timeout(
                TEST_OUTER_TIMEOUT,
                rx.wait_for(|events| events.closed.iter().any(|m| m == method)),
            )
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {method} connection to close"))
            .expect("stalling RPC server event channel closed");
        }

        fn received(&self, method: &str) -> bool {
            self.events.borrow().received.iter().any(|m| m == method)
        }
    }

    impl Drop for StallingRpcServer {
        fn drop(&mut self) {
            self.shutdown.cancel();
        }
    }

    async fn read_http_body(socket: &mut TcpStream) -> Option<Vec<u8>> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];

        let header_end = loop {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };

        let headers = std::str::from_utf8(&buf[..header_end]).ok()?;
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);

        while buf.len() < header_end + content_length {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }

        Some(buf[header_end..header_end + content_length].to_vec())
    }

    async fn handle_stalling_connection(mut socket: TcpStream, events: watch::Sender<RpcEvents>) {
        let Some(body) = read_http_body(&mut socket).await else { return };
        let Ok(req) = serde_json::from_slice::<Value>(&body) else { return };
        let Some(method) = req.get("method").and_then(Value::as_str).map(str::to_owned) else {
            return;
        };

        events.send_modify(|e| e.received.push(method.clone()));

        let mut drain = [0u8; 64];
        loop {
            match socket.read(&mut drain).await {
                Ok(0) | Err(_) => {
                    events.send_modify(|e| e.closed.push(method));
                    break;
                }
                Ok(_) => {}
            }
        }
    }

    fn test_config(l1_eth_rpc: Url) -> ProposerConfig {
        ProposerConfig {
            dry_run: true,
            prover_rpc: Url::parse("http://127.0.0.1:9").unwrap(),
            l1_eth_rpc,
            l2_eth_rpc: Url::parse("http://127.0.0.1:9").unwrap(),
            anchor_state_registry_addr: Address::repeat_byte(0x11),
            dispute_game_factory_addr: Address::repeat_byte(0x22),
            game_type: 1,
            poll_interval: Duration::from_secs(12),
            rpc_timeout: TEST_RPC_TIMEOUT,
            rollup_rpc: Url::parse("http://127.0.0.1:9").unwrap(),
            skip_tls_verify: false,
            log: LogConfig::default(),
            metrics: MetricsConfig::default(),
            health_addr: "127.0.0.1:0".parse().unwrap(),
            admin_addr: None,
            retry: RetryConfig::default(),
            signing: None,
            tx_manager: None,
            recovery_scan_concurrency: 1,
        }
    }

    fn has_reqwest_timeout(err: &(dyn StdError + 'static)) -> bool {
        std::iter::successors(Some(err), |cause| (*cause).source()).any(|cause| {
            cause.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout)
        })
    }

    #[tokio::test]
    async fn test_l1_read_provider_respects_rpc_timeout() {
        let server = StallingRpcServer::start().await;
        let config = test_config(server.url.clone());

        let result = tokio::time::timeout(
            TEST_OUTER_TIMEOUT,
            ProposerService::run_until_cancelled(config, CancellationToken::new()),
        )
        .await
        .expect("ProposerService should fail within rpc_timeout instead of hanging");
        let err = result.expect_err("expected L1 read timeout error, got Ok");

        server.wait_received("eth_call").await;
        let contract_err = err
            .downcast_ref::<ContractError>()
            .unwrap_or_else(|| panic!("expected ContractError, got: {err:#}"));
        assert!(
            matches!(contract_err, ContractError::Call { context, .. } if context == "gameImpls failed"),
            "expected gameImpls ContractError::Call, got: {contract_err:?}"
        );
        assert!(
            contract_err.is_transient(),
            "expected transient transport error, got: {contract_err:?}"
        );
        assert!(
            has_reqwest_timeout(contract_err),
            "expected reqwest timeout cause in contract error chain, got: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_l1_tx_provider_respects_rpc_timeout_without_metrics() {
        let server = StallingRpcServer::start().await;
        let l1_client =
            L1Client::new(L1ClientConfig::new(server.url.clone()).with_timeout(TEST_RPC_TIMEOUT))
                .unwrap();
        let cancel = CancellationToken::new();
        let provider =
            ProposerService::build_l1_tx_provider(&l1_client, TEST_SENDER_ADDR, false, &cancel);

        let err = tokio::time::timeout(TEST_OUTER_TIMEOUT, provider.get_chain_id())
            .await
            .expect("tx provider should fail within rpc_timeout instead of hanging")
            .expect_err("expected L1 tx provider timeout error, got Ok");

        server.wait_received("eth_chainId").await;
        assert!(
            !server.received("eth_getBalance"),
            "balance monitor should not poll when metrics are disabled"
        );
        assert!(
            has_reqwest_timeout(&err),
            "expected reqwest timeout cause in transport error chain, got: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_l1_tx_provider_respects_rpc_timeout_with_balance_monitor() {
        let server = StallingRpcServer::start().await;
        let l1_client =
            L1Client::new(L1ClientConfig::new(server.url.clone()).with_timeout(TEST_RPC_TIMEOUT))
                .unwrap();
        let cancel = CancellationToken::new();
        let _cancel_guard = cancel.clone().drop_guard();
        let provider =
            ProposerService::build_l1_tx_provider(&l1_client, TEST_SENDER_ADDR, true, &cancel);

        server.wait_received("eth_getBalance").await;
        server.wait_closed("eth_getBalance").await;

        let err = tokio::time::timeout(TEST_OUTER_TIMEOUT, provider.get_chain_id())
            .await
            .expect("tx provider should fail within rpc_timeout instead of hanging")
            .expect_err("expected L1 tx provider timeout error, got Ok");

        server.wait_received("eth_chainId").await;
        assert!(
            has_reqwest_timeout(&err),
            "expected reqwest timeout cause in transport error chain, got: {err:#}"
        );

        cancel.cancel();
    }
}
