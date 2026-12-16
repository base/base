//! RPC Server Actor

use std::sync::Arc;

use async_trait::async_trait;
use base_consensus_gossip::P2pRpcRequest;
use base_consensus_rpc::{
    AdminApiServer, AdminNetworkAccess, AdminRpc, BaseApiServer, BaseP2PApiServer, BaseRpc,
    DevEngineApiServer, DevEngineRpc, EngineRpcClient, HealthzApiServer, HealthzRpc,
    L1WatcherQueries, P2pRpc, RollupNodeApiServer, RollupRpc, RpcBuilder, SequencerAdminAPIClient,
    WsRPC, WsServer,
};
use base_consensus_safedb::SafeDBReader;
use base_health::EthHealthCheckLayer;
use base_upgrade_signal::UpgradeSignalRefresher;
use http::StatusCode;
use jsonrpsee::{
    RpcModule,
    core::middleware::RpcServiceBuilder,
    http_client::HttpClientBuilder,
    server::{Server, ServerConfig, ServerHandle, middleware::http::ProxyGetRequestLayer},
};
use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};
use tower_http::timeout::TimeoutLayer;

use crate::{ExecutionForwardingLayer, NodeActor, RpcActorError, actors::CancellableContext};

/// An actor that handles the RPC server for the rollup node.
#[derive(Debug)]
pub struct RpcActor<EngineRpcClient_, SequencerAdminApiClient_>
where
    EngineRpcClient_: EngineRpcClient,
    SequencerAdminApiClient_: SequencerAdminAPIClient,
{
    /// A launcher for the rpc.
    config: RpcBuilder,

    engine_rpc_client: EngineRpcClient_,
    sequencer_admin_rpc_client: Option<SequencerAdminApiClient_>,
    safe_db_reader: Arc<dyn SafeDBReader>,
    upgrade_signal_refresher: Option<UpgradeSignalRefresher>,
    /// Public `base`-namespace RPC server, present when the upgrade signal is configured.
    base_rpc: Option<BaseRpc>,
}

impl<EngineRpcClient_, SequencerAdminApiClient_>
    RpcActor<EngineRpcClient_, SequencerAdminApiClient_>
where
    EngineRpcClient_: EngineRpcClient,
    SequencerAdminApiClient_: SequencerAdminAPIClient,
{
    /// Creates a new [`RpcActor`].
    pub const fn new(
        config: RpcBuilder,
        engine_rpc_client: EngineRpcClient_,
        sequencer_admin_rpc_client: Option<SequencerAdminApiClient_>,
        safe_db_reader: Arc<dyn SafeDBReader>,
        upgrade_signal_refresher: Option<UpgradeSignalRefresher>,
        base_rpc: Option<BaseRpc>,
    ) -> Self {
        Self {
            config,
            engine_rpc_client,
            sequencer_admin_rpc_client,
            safe_db_reader,
            upgrade_signal_refresher,
            base_rpc,
        }
    }
}

/// The communication context used by the RPC actor.
#[derive(Debug)]
pub struct RpcContext {
    /// The network p2p rpc sender.
    pub p2p_network: Option<mpsc::Sender<P2pRpcRequest>>,
    /// Access to network-backed admin RPC methods, or disabled for isolated sequencers.
    pub admin_network_access: AdminNetworkAccess,
    /// The l1 watcher queries sender.
    pub l1_watcher_queries: mpsc::Sender<L1WatcherQueries>,
    /// The cancellation token, shared between all tasks.
    pub cancellation: CancellationToken,
}

impl CancellableContext for RpcContext {
    fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.cancellation.cancelled()
    }
}

/// Launches the jsonrpsee [`Server`].
///
/// With [`RpcBuilder::execution_forwarding_endpoint`] set, the server forwards the methods
/// `module` does not register to that endpoint.
///
/// ## Errors
///
/// - [`std::io::Error`] if the forwarding client cannot be built from the endpoint, such as a
///   URL that is neither `http` nor `https`, or if the server fails to start.
pub(crate) async fn launch_rpc_server(
    config: &RpcBuilder,
    module: RpcModule<()>,
) -> Result<ServerHandle, std::io::Error> {
    // SECURITY: This unauthenticated control-plane RPC is internal.
    // Deployments must restrict it to trusted operators on a private network.
    let middleware = tower::ServiceBuilder::new()
        .layer(TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, config.http_timeout))
        .layer(tower::limit::ConcurrencyLimitLayer::new(config.max_concurrent_requests.get()))
        .layer(tower::load_shed::LoadShedLayer::new())
        .layer(EthHealthCheckLayer)
        .layer(
            ProxyGetRequestLayer::new([("/healthz", "healthz")])
                .expect("Critical: Failed to build GET method proxy"),
        );

    // The tower HTTP middleware above (concurrency limit, timeout, load shed) only bounds HTTP
    // requests — it does not see individual JSON-RPC calls streamed over a WebSocket connection, and
    // jsonrpsee serves WS by default even when the WS engine module is not merged. So a WS client
    // could otherwise stream unauthenticated `base_*` calls past those limits. Disable the WS
    // transport entirely unless it is explicitly enabled, and cap total concurrent connections
    // (transport-independent) as a backstop.
    let mut server_config = ServerConfig::builder()
        .max_connections(u32::try_from(config.max_concurrent_requests.get()).unwrap_or(u32::MAX));
    if !config.ws_enabled() {
        server_config = server_config.http_only();
    }

    // SECURITY: With forwarding, this unauthenticated server also exposes every method of the
    // execution client endpoint.
    let forwarding = match &config.execution_forwarding_endpoint {
        Some(endpoint) => {
            // Give the forwarded calls the HTTP middleware's timeout and concurrency limit, which
            // calls streamed over a WebSocket connection bypass.
            let client = HttpClientBuilder::default()
                .request_timeout(config.http_timeout)
                .max_concurrent_requests(config.max_concurrent_requests.get())
                .build(endpoint.as_str())
                .map_err(std::io::Error::other)?;

            // Log the origin only, since the rest of the URL can carry credentials or an API key.
            info!(
                target: "rpc",
                endpoint = %endpoint.origin().ascii_serialization(),
                "forwarding the RPC methods this server does not serve to the execution client"
            );
            Some(ExecutionForwardingLayer::new(client, module.clone().into()))
        }
        None => None,
    };

    let server = Server::builder()
        .set_config(server_config.build())
        .set_http_middleware(middleware)
        .set_rpc_middleware(RpcServiceBuilder::new().option_layer(forwarding))
        .build(config.socket)
        .await?;

    if let Ok(addr) = server.local_addr() {
        info!(target: "rpc", addr = ?addr, "RPC server bound to address");
    } else {
        error!(target: "rpc", "Failed to get local address for RPC server");
    }

    Ok(server.start(module))
}

#[async_trait]
impl<EngineRpcClient_, SequencerAdminApiClient_> NodeActor
    for RpcActor<EngineRpcClient_, SequencerAdminApiClient_>
where
    EngineRpcClient_: EngineRpcClient + 'static,
    SequencerAdminApiClient_: SequencerAdminAPIClient + 'static,
{
    type Error = RpcActorError;
    type StartData = RpcContext;

    async fn start(
        mut self,
        RpcContext {
            cancellation,
            p2p_network,
            l1_watcher_queries,
            admin_network_access,
        }: Self::StartData,
    ) -> Result<(), Self::Error> {
        let mut modules = RpcModule::new(());

        modules.merge(HealthzApiServer::into_rpc(HealthzRpc {}))?;

        // Build the p2p rpc module.
        if let Some(p2p_network) = p2p_network {
            modules.merge(P2pRpc::new(p2p_network).into_rpc())?;
        }

        // Build the admin rpc module, gated on the `--rpc.enable-admin` flag.
        if self.config.admin_enabled() {
            let sequencer_admin_client = self.sequencer_admin_rpc_client.take();
            let admin_rpc = AdminRpc::new(sequencer_admin_client, admin_network_access);
            modules.merge(
                admin_rpc.with_upgrade_signal_refresher(self.upgrade_signal_refresher).into_rpc(),
            )?;
        }

        // Create context for communication between actors.
        let rollup_rpc = RollupRpc::new(
            self.engine_rpc_client.clone(),
            l1_watcher_queries,
            Arc::clone(&self.safe_db_reader),
        );
        modules.merge(rollup_rpc.into_rpc())?;

        // Public `base` namespace (read-only, non-admin), enabled when the upgrade signal is
        // configured so operators — including external ones — can query upgrade readiness.
        if let Some(base_rpc) = self.base_rpc {
            modules.merge(base_rpc.into_rpc())?;
        }

        // Add development RPC module for engine state introspection if enabled
        if self.config.dev_enabled() {
            let dev_rpc = DevEngineRpc::new(self.engine_rpc_client.clone());
            modules.merge(dev_rpc.into_rpc())?;
        }

        if self.config.ws_enabled() {
            modules.merge(WsRPC::new(self.engine_rpc_client.clone()).into_rpc())?;
        }

        let restarts = self.config.restart_count();

        let mut handle = launch_rpc_server(&self.config, modules.clone()).await?;

        for _ in 0..=restarts {
            tokio::select! {
                _ = handle.clone().stopped() => {
                    match launch_rpc_server(&self.config, modules.clone()).await {
                        Ok(h) => handle = h,
                        Err(err) => {
                            error!(target: "rpc", ?err, "Failed to launch rpc server");
                            cancellation.cancel();
                            return Err(RpcActorError::ServerStopped);
                        }
                    }
                }
                _ = cancellation.cancelled() => {
                    // The cancellation token has been triggered, so we should stop the server.
                    handle.stop().map_err(|_| RpcActorError::StopFailed)?;
                    // Since the RPC Server didn't originate the error, we should return Ok.
                    return Ok(());
                }
            }
        }

        // Stop the node if there has already been 3 rpc restarts.
        cancellation.cancel();
        return Err(RpcActorError::ServerStopped);
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, num::NonZeroUsize, time::Duration};

    use super::*;

    #[tokio::test]
    async fn test_launch_no_modules() {
        let launcher = RpcBuilder {
            socket: SocketAddr::from(([127, 0, 0, 1], 8080)),
            no_restart: false,
            enable_admin: false,
            admin_persistence: None,
            ws_enabled: false,
            dev_enabled: false,
            http_timeout: Duration::from_secs(60),
            max_concurrent_requests: NonZeroUsize::new(1024).expect("nonzero"),
            execution_forwarding_endpoint: None,
        };
        let result = launch_rpc_server(&launcher, RpcModule::new(())).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_launch_with_modules() {
        let launcher = RpcBuilder {
            socket: SocketAddr::from(([127, 0, 0, 1], 8081)),
            no_restart: false,
            enable_admin: false,
            admin_persistence: None,
            ws_enabled: false,
            dev_enabled: false,
            http_timeout: Duration::from_secs(60),
            max_concurrent_requests: NonZeroUsize::new(1024).expect("nonzero"),
            execution_forwarding_endpoint: None,
        };
        let mut modules = RpcModule::new(());

        modules.merge(RpcModule::new(())).expect("module merge");
        modules.merge(RpcModule::new(())).expect("module merge");
        modules.merge(RpcModule::new(())).expect("module merge");

        let result = launch_rpc_server(&launcher, modules).await;
        assert!(result.is_ok());
    }
}
