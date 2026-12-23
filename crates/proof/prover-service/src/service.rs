//! Runtime lifecycle orchestration for the prover service.

use std::{
    future::Future,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use base_health::HealthServer;
use base_prover_service_db::{DatabaseConfig, ProofRequestRepo};
use base_prover_service_protocol::{ProverRequesterApiServer, ProverWorkerApiServer};
use eyre::{WrapErr as _, bail, eyre};
use jsonrpsee::server::{
    BatchRequestConfig, Server, ServerConfig as JsonRpcServerConfig, ServerHandle,
};
use tokio::{
    task::{JoinError, JoinHandle},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{ProverServiceServer, ServerConfig, StatusPoller};

/// Network, RPC body-limit, poller, and server settings for [`ProverService`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProverServiceConfig {
    /// Socket address for the requester JSON-RPC HTTP server.
    pub requester_rpc_listen_addr: SocketAddr,
    /// Socket address for the worker JSON-RPC HTTP server.
    pub worker_rpc_listen_addr: SocketAddr,
    /// Socket address for the health HTTP server (`/healthz` and `/readyz`).
    pub health_listen_addr: SocketAddr,
    /// Maximum HTTP request body size (bytes) for the requester JSON-RPC server.
    pub requester_max_request_body_bytes: u32,
    /// Maximum HTTP response body size (bytes) for the requester JSON-RPC server.
    pub requester_max_response_body_bytes: u32,
    /// Maximum HTTP request body size (bytes) for the worker JSON-RPC server.
    pub worker_max_request_body_bytes: u32,
    /// Maximum HTTP response body size (bytes) for the worker JSON-RPC server.
    pub worker_max_response_body_bytes: u32,
    /// Interval in seconds between status poller ticks.
    pub status_poller_interval_secs: u64,
    /// Timeout in minutes after which an in-progress proof request is considered stuck.
    pub stuck_request_timeout_mins: i32,
    /// Server and worker-queue tuning shared by the RPC handlers and [`StatusPoller`].
    pub server: ServerConfig,
}

impl ProverServiceConfig {
    /// Validates all configuration invariants without panicking before binding listeners or
    /// connecting to the database.
    ///
    /// # Errors
    ///
    /// Returns an error if [`ServerConfig::validate`] fails, any RPC body limit is zero,
    /// `status_poller_interval_secs` is zero, `stuck_request_timeout_mins` is not positive,
    /// or any two non-ephemeral listen addresses conflict.
    pub fn validate(&self) -> eyre::Result<()> {
        if let Err(msg) = self.server.validate() {
            bail!("{msg}");
        }
        for (name, value) in [
            ("requester_max_request_body_bytes", self.requester_max_request_body_bytes),
            ("requester_max_response_body_bytes", self.requester_max_response_body_bytes),
            ("worker_max_request_body_bytes", self.worker_max_request_body_bytes),
            ("worker_max_response_body_bytes", self.worker_max_response_body_bytes),
        ] {
            if value == 0 {
                bail!("{name} must be greater than 0");
            }
        }
        if self.status_poller_interval_secs == 0 {
            bail!("status_poller_interval_secs must be greater than 0");
        }
        if self.stuck_request_timeout_mins <= 0 {
            bail!("stuck_request_timeout_mins must be greater than 0");
        }

        let addrs = self.listen_addrs();
        for (i, (lhs_name, lhs)) in addrs.iter().enumerate() {
            for (rhs_name, rhs) in &addrs[i + 1..] {
                if Self::listen_addrs_conflict(*lhs, *rhs) {
                    bail!("{lhs_name} ({lhs}) conflicts with {rhs_name} ({rhs})");
                }
            }
        }
        Ok(())
    }

    /// Checks that an external listener (such as Prometheus metrics) does not conflict with
    /// any of this service's listen addresses.
    ///
    /// # Errors
    ///
    /// Returns an error if `addr` conflicts with `health_listen_addr`,
    /// `requester_rpc_listen_addr`, or `worker_rpc_listen_addr`.
    pub fn check_listen_addr_conflict(&self, name: &str, addr: SocketAddr) -> eyre::Result<()> {
        for (existing_name, existing_addr) in self.listen_addrs() {
            if Self::listen_addrs_conflict(addr, existing_addr) {
                bail!("{name} ({addr}) conflicts with {existing_name} ({existing_addr})");
            }
        }
        Ok(())
    }

    const fn listen_addrs(&self) -> [(&'static str, SocketAddr); 3] {
        [
            ("health_listen_addr", self.health_listen_addr),
            ("requester_rpc_listen_addr", self.requester_rpc_listen_addr),
            ("worker_rpc_listen_addr", self.worker_rpc_listen_addr),
        ]
    }

    fn listen_addrs_conflict(lhs: SocketAddr, rhs: SocketAddr) -> bool {
        if lhs.port() == 0 || lhs.port() != rhs.port() {
            return false;
        }
        match (Self::canonicalize_ip(lhs.ip()), Self::canonicalize_ip(rhs.ip())) {
            (IpAddr::V4(a), IpAddr::V4(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
            (IpAddr::V6(a), IpAddr::V6(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
            // Dual-stack Linux (IPV6_V6ONLY=0) binds `[::]:port` over IPv4 too.
            (IpAddr::V6(v6), IpAddr::V4(_)) | (IpAddr::V4(_), IpAddr::V6(v6)) => {
                v6.is_unspecified()
            }
        }
    }

    fn canonicalize_ip(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            IpAddr::V4(v4) => IpAddr::V4(v4),
        }
    }
}

/// Lifecycle coordinator for the prover-service HTTP servers and background status poller.
#[derive(Debug, Clone, Copy)]
pub struct ProverService {
    config: ProverServiceConfig,
}

impl ProverService {
    /// Phase-1 shutdown deadline for draining JSON-RPC servers and joining [`StatusPoller`].
    pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

    /// Phase-2 shutdown deadline for stopping the health server and closing the database pool.
    ///
    /// Combined with [`Self::SHUTDOWN_DRAIN_TIMEOUT`] (20s total), this stays within Kubernetes's
    /// default 30s `terminationGracePeriodSeconds` when paired with a `preStop` delay under 10s.
    pub const SHUTDOWN_FINALIZE_TIMEOUT: Duration = Duration::from_secs(5);

    /// Upper bound on awaiting a task after `abort()` so a wedged task cannot breach shutdown
    /// deadlines.
    const ABORT_JOIN_TIMEOUT: Duration = Duration::from_millis(250);

    /// Creates a new [`ProverService`] for the given configuration.
    pub const fn new(config: ProverServiceConfig) -> Self {
        Self { config }
    }

    /// Runs the prover service lifecycle until `cancel` is triggered or a component exits.
    ///
    /// Startup order:
    /// 1. Validate `self.config`.
    /// 2. Bind and serve `/healthz` (200) and `/readyz` (503) before Postgres initializes.
    /// 3. Connect the Postgres pool while watching `cancel` and health-server exits.
    /// 4. Bind both JSON-RPC listeners before starting traffic or spawning [`StatusPoller`].
    /// 5. Flip `/readyz` to 200 and run until `cancel` or an unexpected component exit.
    /// 6. Flip `/readyz` to 503, stop both RPC servers and [`StatusPoller`] with a bounded drain,
    ///    then stop the health server and close the database pool.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration validation fails, binding any listener fails, database
    /// initialization fails, any supervised component exits unexpectedly, or shutdown times out.
    pub async fn run(
        self,
        db_config: DatabaseConfig,
        cancel: CancellationToken,
    ) -> eyre::Result<()> {
        self.config.validate()?;
        if cancel.is_cancelled() {
            info!("shutdown signal already received before startup; skipping initialization");
            return Ok(());
        }

        let ready = Arc::new(AtomicBool::new(false));
        let health_cancel = CancellationToken::new();
        let health_server = HealthServer::bind(self.config.health_listen_addr).await?;
        let health_handle =
            tokio::spawn(health_server.serve(Arc::clone(&ready), health_cancel.clone()));

        let init_repo = async move {
            let pool = db_config
                .init_pool()
                .await
                .map_err(|err| eyre!("failed to initialize database pool: {err:#}"))?;
            Ok(ProofRequestRepo::new(pool))
        };

        self.run_with_health(ready, health_cancel, health_handle, init_repo, cancel).await
    }

    async fn run_with_health<InitFut>(
        &self,
        ready: Arc<AtomicBool>,
        health_cancel: CancellationToken,
        health_handle: JoinHandle<eyre::Result<()>>,
        init_repo: InitFut,
        cancel: CancellationToken,
    ) -> eyre::Result<()>
    where
        InitFut: Future<Output = eyre::Result<ProofRequestRepo>>,
    {
        let _health_guard = health_cancel.clone().drop_guard();
        let mut health = Some(health_handle);
        let mut repo: Option<ProofRequestRepo> = None;

        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("shutdown signal received before database connection initialized");
                Ok(())
            }
            res = health.as_mut().expect("health handle active") => {
                health = None;
                Self::health_exit_error(res)
            }
            res = init_repo => match res {
                Ok(initialized) => {
                    let repo = repo.insert(initialized);
                    self.bind_and_supervise(&ready, &cancel, &mut health, repo).await
                }
                Err(err) => Err(err),
            },
        };

        let finalize_res = Self::finalize_shutdown(&health_cancel, health, repo.as_ref()).await;
        outcome.and(finalize_res)
    }

    async fn bind_and_supervise(
        &self,
        ready: &AtomicBool,
        cancel: &CancellationToken,
        health: &mut Option<JoinHandle<eyre::Result<()>>>,
        repo: &ProofRequestRepo,
    ) -> eyre::Result<()> {
        if cancel.is_cancelled() {
            info!("shutdown signal received before binding RPC servers");
            return Ok(());
        }

        // SECURITY: Both unauthenticated APIs are internal.
        // Deployments must restrict them to trusted callers on a private network.
        let (req_srv, req_addr) = Self::bind_rpc_server(
            "requester",
            self.config.requester_rpc_listen_addr,
            self.config.requester_max_request_body_bytes,
            self.config.requester_max_response_body_bytes,
        )
        .await?;
        let (wrk_srv, wrk_addr) = Self::bind_rpc_server(
            "worker",
            self.config.worker_rpc_listen_addr,
            self.config.worker_max_request_body_bytes,
            self.config.worker_max_response_body_bytes,
        )
        .await?;

        if cancel.is_cancelled() {
            info!("shutdown signal received before starting RPC servers");
            return Ok(());
        }
        if health.as_ref().is_some_and(JoinHandle::is_finished) {
            let handle = health.take().expect("health handle checked");
            return Self::health_exit_error(handle.await);
        }

        let (requester, worker) =
            self.start_rpc_servers(repo, req_srv, req_addr, wrk_srv, wrk_addr);

        let poller_cancel = CancellationToken::new();
        let _poller_guard = poller_cancel.clone().drop_guard();
        let poller = StatusPoller::new(
            repo.clone(),
            self.config.status_poller_interval_secs,
            self.config.stuck_request_timeout_mins,
            self.config.server.max_proof_retries,
            self.config.server.worker_queue,
        );
        let poller_task_cancel = poller_cancel.clone();
        let status = tokio::spawn(async move { poller.run(poller_task_cancel).await });

        Self::supervise_and_drain(ready, cancel, health, requester, worker, poller_cancel, status)
            .await
    }

    fn start_rpc_servers(
        &self,
        repo: &ProofRequestRepo,
        req_srv: Server,
        req_addr: SocketAddr,
        wrk_srv: Server,
        wrk_addr: SocketAddr,
    ) -> (ServerHandle, ServerHandle) {
        let prover_server = ProverServiceServer::new(repo.clone(), self.config.server);
        info!(
            addr = %req_addr,
            max_request_body_bytes = self.config.requester_max_request_body_bytes,
            max_response_body_bytes = self.config.requester_max_response_body_bytes,
            "starting prover requester JSON-RPC service"
        );
        let requester = req_srv.start(ProverRequesterApiServer::into_rpc(prover_server.clone()));

        info!(
            addr = %wrk_addr,
            max_request_body_bytes = self.config.worker_max_request_body_bytes,
            max_response_body_bytes = self.config.worker_max_response_body_bytes,
            "starting prover worker JSON-RPC service"
        );
        let worker = wrk_srv.start(ProverWorkerApiServer::into_rpc(prover_server));
        (requester, worker)
    }

    async fn bind_rpc_server(
        role: &str,
        addr: SocketAddr,
        max_request_body_size: u32,
        max_response_body_size: u32,
    ) -> eyre::Result<(Server, SocketAddr)> {
        let cfg = JsonRpcServerConfig::builder()
            .max_request_body_size(max_request_body_size)
            .max_response_body_size(max_response_body_size)
            .set_batch_request_config(BatchRequestConfig::Disabled)
            .build();
        let server = Server::builder()
            .set_config(cfg)
            .build(addr)
            .await
            .wrap_err_with(|| format!("failed to bind {role} RPC server on {addr}"))?;
        let local_addr = server
            .local_addr()
            .wrap_err_with(|| format!("failed to read {role} RPC server address"))?;
        Ok((server, local_addr))
    }

    fn health_exit_error(res: Result<eyre::Result<()>, JoinError>) -> eyre::Result<()> {
        match res {
            Ok(Ok(())) => Err(eyre!("health HTTP server exited unexpectedly")),
            Ok(Err(err)) => Err(eyre!("health HTTP server failed: {err:#}")),
            Err(err) => Err(eyre!("health HTTP server task panicked: {err}")),
        }
    }

    async fn abort_bounded<T>(handle: JoinHandle<T>) {
        handle.abort();
        let _ = tokio::time::timeout(Self::ABORT_JOIN_TIMEOUT, handle).await;
    }

    async fn supervise_and_drain(
        ready: &AtomicBool,
        cancel: &CancellationToken,
        health: &mut Option<JoinHandle<eyre::Result<()>>>,
        requester_handle: ServerHandle,
        worker_handle: ServerHandle,
        poller_cancel: CancellationToken,
        status_handle: JoinHandle<()>,
    ) -> eyre::Result<()> {
        if !cancel.is_cancelled() {
            ready.store(true, Ordering::Release);
        }

        let mut status = Some(status_handle);
        let mut requester = Some(requester_handle);
        let mut worker = Some(worker_handle);

        let mut outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("shutdown signal received, draining prover service");
                Ok(())
            }
            res = health.as_mut().expect("health handle active") => {
                *health = None;
                Self::health_exit_error(res)
            }
            res = status.as_mut().expect("status poller handle active") => {
                status = None;
                match res {
                    Ok(()) => Err(eyre!("status poller exited unexpectedly")),
                    Err(err) => Err(eyre!("status poller task failed: {err}")),
                }
            }
            () = requester.as_ref().expect("requester handle active").clone().stopped() => {
                requester = None;
                Err(eyre!("requester RPC server stopped unexpectedly"))
            }
            () = worker.as_ref().expect("worker handle active").clone().stopped() => {
                worker = None;
                Err(eyre!("worker RPC server stopped unexpectedly"))
            }
        };

        ready.store(false, Ordering::Release);
        poller_cancel.cancel();
        for handle in [&requester, &worker].into_iter().flatten() {
            let _ = handle.stop();
        }

        let drain_rpc = async |slot: &mut Option<ServerHandle>| {
            if let Some(handle) = slot.as_ref() {
                handle.clone().stopped().await;
                *slot = None;
            }
        };
        let mut poller_panic = None;
        let poller_drain = async {
            if let Some(handle) = status.as_mut() {
                if let Err(err) = handle.await {
                    warn!(error = %err, "status poller task panicked during shutdown");
                    poller_panic =
                        Some(eyre!("status poller task panicked during shutdown: {err}"));
                }
                status = None;
            }
        };

        if tokio::time::timeout_at(Instant::now() + Self::SHUTDOWN_DRAIN_TIMEOUT, async {
            tokio::join!(drain_rpc(&mut requester), drain_rpc(&mut worker), poller_drain);
        })
        .await
        .is_err()
        {
            warn!(
                timeout_secs = Self::SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                requester_rpc_done = requester.is_none(),
                worker_rpc_done = worker.is_none(),
                status_poller_done = status.is_none(),
                "timed out draining JSON-RPC servers and status poller"
            );
            if let Some(handle) = status {
                Self::abort_bounded(handle).await;
            }
            if outcome.is_ok() {
                outcome = Err(eyre!(
                    "timed out after {}s draining JSON-RPC servers and status poller",
                    Self::SHUTDOWN_DRAIN_TIMEOUT.as_secs()
                ));
            }
        }
        if let Some(err) = poller_panic
            && outcome.is_ok()
        {
            outcome = Err(err);
        }

        outcome
    }

    async fn finalize_shutdown(
        health_cancel: &CancellationToken,
        mut health_handle: Option<JoinHandle<eyre::Result<()>>>,
        repo: Option<&ProofRequestRepo>,
    ) -> eyre::Result<()> {
        health_cancel.cancel();
        let mut pool_done = repo.is_none();
        let mut health_err = None;

        let health_drain = async {
            if let Some(handle) = health_handle.as_mut() {
                match handle.await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        warn!(error = %err, "health HTTP server exited with error during shutdown");
                        health_err =
                            Some(eyre!("health HTTP server failed during shutdown: {err:#}"));
                    }
                    Err(err) => {
                        warn!(error = %err, "health HTTP server task panicked during shutdown");
                        health_err =
                            Some(eyre!("health HTTP server task panicked during shutdown: {err}"));
                    }
                }
                health_handle = None;
            }
        };
        let pool_drain = async {
            if let Some(repo) = repo {
                repo.close().await;
                pool_done = true;
            }
        };

        if tokio::time::timeout_at(Instant::now() + Self::SHUTDOWN_FINALIZE_TIMEOUT, async {
            tokio::join!(health_drain, pool_drain);
        })
        .await
        .is_err()
        {
            warn!(
                timeout_secs = Self::SHUTDOWN_FINALIZE_TIMEOUT.as_secs(),
                health_server_done = health_handle.is_none(),
                db_pool_closed = pool_done,
                "timed out shutting down health server and closing database pool"
            );
            if let Some(handle) = health_handle {
                Self::abort_bounded(handle).await;
            }
            bail!(
                "timed out after {}s shutting down health server and closing database pool",
                Self::SHUTDOWN_FINALIZE_TIMEOUT.as_secs()
            );
        }

        if let Some(err) = health_err {
            return Err(err);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use jsonrpsee::{
        RpcModule,
        core::client::ClientT as _,
        http_client::HttpClientBuilder,
        rpc_params,
        types::error::{
            BATCHES_NOT_SUPPORTED_CODE, METHOD_NOT_FOUND_CODE, OVERSIZED_RESPONSE_CODE,
        },
    };
    use sqlx::{
        PgPool,
        postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{Notify, oneshot},
    };

    use super::*;
    use crate::{WorkerApiConfig, WorkerQueueConfig};

    fn ephemeral_config() -> ProverServiceConfig {
        let ephemeral: SocketAddr = "127.0.0.1:0".parse().expect("valid loopback addr");
        ProverServiceConfig {
            requester_rpc_listen_addr: ephemeral,
            worker_rpc_listen_addr: ephemeral,
            health_listen_addr: ephemeral,
            requester_max_request_body_bytes: 1024 * 1024,
            requester_max_response_body_bytes: 32 * 1024 * 1024,
            worker_max_request_body_bytes: 32 * 1024 * 1024,
            worker_max_response_body_bytes: 1024 * 1024,
            status_poller_interval_secs: 30,
            stuck_request_timeout_mins: 10,
            server: ServerConfig {
                max_proof_retries: 3,
                worker: WorkerApiConfig::default(),
                worker_queue: WorkerQueueConfig::default(),
            },
        }
    }

    fn lazy_repo() -> (PgPool, ProofRequestRepo) {
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(1))
            .connect_lazy_with(PgConnectOptions::new_without_pgpass().host("127.0.0.1").port(1));
        (pool.clone(), ProofRequestRepo::new(pool))
    }

    fn unreachable_db_config() -> DatabaseConfig {
        DatabaseConfig {
            host: "127.0.0.1".to_string(),
            port: 1,
            database: "prover".to_string(),
            username: "prover".to_string(),
            password: "prover".to_string(),
            ssl_mode: PgSslMode::Disable,
            max_connections: NonZeroU32::new(1).expect("non-zero"),
            connection_timeout: Duration::from_secs(1),
        }
    }

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    async fn spawn_health()
    -> (SocketAddr, Arc<AtomicBool>, CancellationToken, JoinHandle<eyre::Result<()>>) {
        let ready = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let server = HealthServer::bind("127.0.0.1:0".parse().expect("valid loopback addr"))
            .await
            .expect("health server should bind");
        let addr = server.local_addr();
        let handle = tokio::spawn(server.serve(Arc::clone(&ready), cancel.clone()));
        (addr, ready, cancel, handle)
    }

    async fn http_req(addr: SocketAddr, req: &str) -> Option<(u16, String)> {
        let mut stream = TcpStream::connect(addr).await.ok()?;
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.ok()?;
        let resp = String::from_utf8(raw).ok()?;
        let status = resp.lines().next()?.split_whitespace().nth(1)?.parse().ok()?;
        Some((status, resp))
    }

    async fn get_status(addr: SocketAddr, path: &str) -> u16 {
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        http_req(addr, &req).await.expect("HTTP GET should succeed").0
    }

    async fn post_rpc(addr: SocketAddr, body: &str) -> (u16, String) {
        let req = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        http_req(addr, &req).await.expect("RPC POST should succeed")
    }

    async fn wait_health(addr: SocketAddr, path: &str, expected: u16) {
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some((status, _)) = http_req(addr, &req).await
                    && status == expected
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("health server should reach expected status");
    }

    fn rpc_error_code(resp: &str) -> i32 {
        let (_, body) = resp.split_once("\r\n\r\n").expect("HTTP response should have body");
        let parsed: serde_json::Value = serde_json::from_str(body).expect("valid JSON");
        parsed["error"]["code"]
            .as_i64()
            .and_then(|c| i32::try_from(c).ok())
            .expect("integer error code")
    }

    async fn assert_closed(addrs: &[SocketAddr]) {
        for addr in addrs {
            assert!(TcpStream::connect(addr).await.is_err(), "listener {addr} should be closed");
        }
    }

    #[test]
    fn config_validation_and_port_conflicts() {
        ephemeral_config().validate().expect("default test config should be valid");

        type MutateConfig = fn(&mut ProverServiceConfig);
        let cases: [(&str, MutateConfig); 12] = [
            ("requester_max_request_body_bytes", |c| c.requester_max_request_body_bytes = 0),
            ("requester_max_response_body_bytes", |c| c.requester_max_response_body_bytes = 0),
            ("worker_max_request_body_bytes", |c| c.worker_max_request_body_bytes = 0),
            ("worker_max_response_body_bytes", |c| c.worker_max_response_body_bytes = 0),
            ("status_poller_interval_secs", |c| c.status_poller_interval_secs = 0),
            ("stuck_request_timeout_mins", |c| c.stuck_request_timeout_mins = 0),
            ("stuck_request_timeout_mins", |c| c.stuck_request_timeout_mins = -5),
            ("default lock duration", |c| c.server.worker.default_lock_duration_seconds = 0),
            ("conflicts with", |c| {
                c.health_listen_addr = "0.0.0.0:9000".parse().unwrap();
                c.requester_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
            }),
            ("conflicts with", |c| {
                c.requester_rpc_listen_addr = "[::]:9000".parse().unwrap();
                c.worker_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
            }),
            ("conflicts with", |c| {
                c.requester_rpc_listen_addr = "[::ffff:127.0.0.1]:9000".parse().unwrap();
                c.worker_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
            }),
            ("conflicts with", |c| {
                c.requester_rpc_listen_addr = "127.0.0.1:9001".parse().unwrap();
                c.worker_rpc_listen_addr = "127.0.0.1:9001".parse().unwrap();
            }),
        ];
        for (expected, mutate) in cases {
            let mut cfg = ephemeral_config();
            mutate(&mut cfg);
            let err = cfg.validate().expect_err("invalid config should be rejected").to_string();
            assert!(err.contains(expected), "expected '{expected}', got: {err}");
        }

        let mut distinct = ephemeral_config();
        distinct.health_listen_addr = "[::1]:9000".parse().unwrap();
        distinct.requester_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
        distinct.worker_rpc_listen_addr = "127.0.0.2:9000".parse().unwrap();
        distinct.validate().expect("distinct non-wildcard IPs should not conflict");
        let err = distinct
            .check_listen_addr_conflict("metrics_listen_addr", "0.0.0.0:9000".parse().unwrap())
            .expect_err("external wildcard addr on same port should conflict");
        assert!(err.to_string().contains("conflicts with"), "got: {err:#}");
    }

    #[tokio::test]
    async fn run_checks_config_and_cancel_before_binding() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let addr = occupied.local_addr().expect("read addr");

        let mut bad = ephemeral_config();
        bad.health_listen_addr = addr;
        bad.status_poller_interval_secs = 0;
        let err = ProverService::new(bad)
            .run(unreachable_db_config(), CancellationToken::new())
            .await
            .expect_err("invalid config should fail before bind");
        assert!(err.to_string().contains("status_poller_interval_secs"));

        let mut cfg = ephemeral_config();
        cfg.health_listen_addr = addr;
        let cancel = CancellationToken::new();
        cancel.cancel();
        ProverService::new(cfg)
            .run(unreachable_db_config(), cancel)
            .await
            .expect("pre-cancelled run should exit cleanly before bind");

        let err = ProverService::new(cfg)
            .run(unreachable_db_config(), CancellationToken::new())
            .await
            .expect_err("occupied health port should fail startup");
        assert!(err.to_string().contains("failed to bind health server"));
        drop(occupied);
    }

    #[tokio::test]
    async fn startup_probes_and_failure_cleanup() {
        // 1. /healthz=200 & /readyz=503 during DB init; cancel exits cleanly and closes health.
        let (health_addr, ready, health_cancel, health_handle) = spawn_health().await;
        let cancel = CancellationToken::new();
        let (started_tx, started_rx) = oneshot::channel();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::new(ephemeral_config())
                .run_with_health(
                    ready,
                    health_cancel,
                    health_handle,
                    async move {
                        let _ = started_tx.send(());
                        std::future::pending::<eyre::Result<ProofRequestRepo>>().await
                    },
                    task_cancel,
                )
                .await
        });
        started_rx.await.expect("DB init should start");
        wait_health(health_addr, "/healthz", 200).await;
        assert_eq!(get_status(health_addr, "/readyz").await, 503);
        cancel.cancel();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap().is_ok()
        );
        assert_closed(&[health_addr]).await;

        // 2. DB init error stops health server.
        let (health_addr, ready, health_cancel, health_handle) = spawn_health().await;
        let err = ProverService::new(ephemeral_config())
            .run_with_health(
                ready,
                health_cancel,
                health_handle,
                async { Err(eyre!("simulated postgres failure")) },
                CancellationToken::new(),
            )
            .await
            .expect_err("DB init error should propagate");
        assert!(err.to_string().contains("simulated postgres failure"));
        assert_closed(&[health_addr]).await;

        // 3. Health crash during DB init fails startup.
        let err = ProverService::new(ephemeral_config())
            .run_with_health(
                Arc::new(AtomicBool::new(false)),
                CancellationToken::new(),
                tokio::spawn(async { Err(eyre!("simulated health accept failure")) }),
                std::future::pending::<eyre::Result<ProofRequestRepo>>(),
                CancellationToken::new(),
            )
            .await
            .expect_err("health failure should fail startup");
        assert!(err.to_string().contains("simulated health accept failure"));

        // 4. RPC bind failure closes DB pool and stops health server.
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied worker port");
        let mut cfg = ephemeral_config();
        cfg.worker_rpc_listen_addr = occupied.local_addr().expect("read addr");
        let (pool, repo) = lazy_repo();
        let (health_addr, ready, health_cancel, health_handle) = spawn_health().await;
        let err = ProverService::new(cfg)
            .run_with_health(
                ready,
                health_cancel,
                health_handle,
                async move { Ok(repo) },
                CancellationToken::new(),
            )
            .await
            .expect_err("occupied worker port should fail startup");
        assert!(err.to_string().contains("failed to bind worker RPC server"));
        assert!(pool.is_closed());
        assert_closed(&[health_addr]).await;
        drop(occupied);
    }

    #[tokio::test]
    async fn serves_split_rpcs_enforces_limits_and_shuts_down_cleanly() {
        // Full run_with_health lifecycle: reaches /readyz=200 and cleans up on cancel.
        let (pool, repo) = lazy_repo();
        let (health_addr, ready, health_cancel, health_handle) = spawn_health().await;
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::new(ephemeral_config())
                .run_with_health(
                    ready,
                    health_cancel,
                    health_handle,
                    async move { Ok(repo) },
                    task_cancel,
                )
                .await
        });
        wait_health(health_addr, "/readyz", 200).await;
        assert_eq!(get_status(health_addr, "/healthz").await, 200);
        assert!(!pool.is_closed());
        cancel.cancel();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap().is_ok()
        );
        assert!(pool.is_closed());
        assert_closed(&[health_addr]).await;

        // Requester and worker APIs are mounted on their respective listeners, not swapped.
        let (_, repo) = lazy_repo();
        let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (req_srv, req_addr) =
            ProverService::bind_rpc_server("requester", loopback, 1024 * 1024, 1024 * 1024)
                .await
                .unwrap();
        let (wrk_srv, wrk_addr) =
            ProverService::bind_rpc_server("worker", loopback, 1024 * 1024, 1024 * 1024)
                .await
                .unwrap();
        let (req_h, wrk_h) = ProverService::new(ephemeral_config())
            .start_rpc_servers(&repo, req_srv, req_addr, wrk_srv, wrk_addr);

        let req_call = r#"{"jsonrpc":"2.0","id":1,"method":"prover_getProof","params":[]}"#;
        let wrk_call = r#"{"jsonrpc":"2.0","id":1,"method":"prover_getNextProof","params":[]}"#;
        assert_ne!(rpc_error_code(&post_rpc(req_addr, req_call).await.1), METHOD_NOT_FOUND_CODE);
        assert_eq!(rpc_error_code(&post_rpc(req_addr, wrk_call).await.1), METHOD_NOT_FOUND_CODE);
        assert_ne!(rpc_error_code(&post_rpc(wrk_addr, wrk_call).await.1), METHOD_NOT_FOUND_CODE);
        assert_eq!(rpc_error_code(&post_rpc(wrk_addr, req_call).await.1), METHOD_NOT_FOUND_CODE);

        let _ = req_h.stop();
        let _ = wrk_h.stop();
        req_h.stopped().await;
        wrk_h.stopped().await;
        assert_closed(&[req_addr, wrk_addr]).await;

        // Asymmetric body limits and disabled batches on both servers.
        let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (req_srv, req_addr) =
            ProverService::bind_rpc_server("requester", loopback, 512, 4096).await.unwrap();
        let (wrk_srv, wrk_addr) =
            ProverService::bind_rpc_server("worker", loopback, 4096, 512).await.unwrap();
        let echo = || {
            let mut m = RpcModule::new(());
            m.register_method("test_echo", |p, _, _| {
                let (len, _pad): (usize, String) = p.parse()?;
                Ok::<String, jsonrpsee::types::ErrorObjectOwned>("x".repeat(len))
            })
            .unwrap();
            m
        };
        let req_h = req_srv.start(echo());
        let wrk_h = wrk_srv.start(echo());

        let med_req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[10,"{}"]}}"#,
            "a".repeat(700)
        );
        assert_eq!(post_rpc(req_addr, &med_req).await.0, 413);
        assert_eq!(post_rpc(wrk_addr, &med_req).await.0, 200);

        let med_resp = r#"{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[700,""]}"#;
        let (status, body) = post_rpc(req_addr, med_resp).await;
        assert_eq!(status, 200);
        assert!(body.contains(&"x".repeat(700)));
        assert_eq!(rpc_error_code(&post_rpc(wrk_addr, med_resp).await.1), OVERSIZED_RESPONSE_CODE);

        let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[1,""]}]"#;
        for addr in [req_addr, wrk_addr] {
            let (status, body) = post_rpc(addr, batch).await;
            assert_eq!(status, 200);
            assert_eq!(rpc_error_code(&body), BATCHES_NOT_SUPPORTED_CODE);
        }

        let _ = req_h.stop();
        let _ = wrk_h.stop();
        req_h.stopped().await;
        wrk_h.stopped().await;
    }

    #[tokio::test]
    async fn supervise_drains_in_flight_rpc_and_fails_on_unexpected_exits() {
        let (pool, repo) = lazy_repo();
        let (health_addr, ready, health_cancel, health_handle) = spawn_health().await;
        let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (req_srv, req_addr) =
            ProverService::bind_rpc_server("requester", loopback, 1024 * 1024, 1024 * 1024)
                .await
                .unwrap();
        let (wrk_srv, wrk_addr) =
            ProverService::bind_rpc_server("worker", loopback, 1024 * 1024, 1024 * 1024)
                .await
                .unwrap();

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (e2, r2) = (Arc::clone(&entered), Arc::clone(&release));
        let mut req_mod = RpcModule::new(());
        req_mod
            .register_async_method("test_slow", move |_, _, _| {
                let (e2, r2) = (Arc::clone(&e2), Arc::clone(&r2));
                async move {
                    e2.notify_one();
                    r2.notified().await;
                    Ok::<&'static str, jsonrpsee::types::ErrorObjectOwned>("drained")
                }
            })
            .unwrap();

        let poller_cancel = CancellationToken::new();
        let poller_joined = Arc::new(AtomicBool::new(false));
        let (pj, pc) = (Arc::clone(&poller_joined), poller_cancel.clone());
        let status_handle = tokio::spawn(async move {
            pc.cancelled().await;
            pj.store(true, Ordering::SeqCst);
        });

        let cancel = CancellationToken::new();
        let (sc, sr) = (cancel.clone(), Arc::clone(&ready));
        let service = tokio::spawn(async move {
            let mut health = Some(health_handle);
            let outcome = ProverService::supervise_and_drain(
                &sr,
                &sc,
                &mut health,
                req_srv.start(req_mod),
                wrk_srv.start(RpcModule::new(())),
                poller_cancel,
                status_handle,
            )
            .await;
            let fin = ProverService::finalize_shutdown(&health_cancel, health, Some(&repo)).await;
            outcome.and(fin)
        });

        wait_health(health_addr, "/readyz", 200).await;
        let client = HttpClientBuilder::default().build(format!("http://{req_addr}")).unwrap();
        let call =
            tokio::spawn(
                async move { client.request::<String, _>("test_slow", rpc_params![]).await },
            );
        entered.notified().await;

        cancel.cancel();
        wait_health(health_addr, "/readyz", 503).await;
        assert_eq!(get_status(health_addr, "/healthz").await, 200);
        assert!(!service.is_finished());
        assert!(!pool.is_closed());

        release.notify_one();
        assert_eq!(call.await.unwrap().unwrap(), "drained");
        assert!(
            tokio::time::timeout(Duration::from_secs(5), service).await.unwrap().unwrap().is_ok()
        );
        assert!(poller_joined.load(Ordering::SeqCst));
        assert!(pool.is_closed());
        assert_closed(&[req_addr, wrk_addr, health_addr]).await;

        // Unexpected poller exit/panic and unexpected health exit fail and clean up.
        for (status_handle, expected) in [
            (tokio::spawn(async {}), "exited unexpectedly"),
            (tokio::spawn(async { panic!("simulated poller panic") }), "status poller task failed"),
        ] {
            let (pool, repo) = lazy_repo();
            let (health_addr, ready, health_cancel, health_handle) = spawn_health().await;
            let (r, _) =
                ProverService::bind_rpc_server("requester", loopback, 1024, 1024).await.unwrap();
            let (w, _) =
                ProverService::bind_rpc_server("worker", loopback, 1024, 1024).await.unwrap();
            let mut health = Some(health_handle);
            let outcome = ProverService::supervise_and_drain(
                &ready,
                &CancellationToken::new(),
                &mut health,
                r.start(RpcModule::new(())),
                w.start(RpcModule::new(())),
                CancellationToken::new(),
                status_handle,
            )
            .await;
            let _ = ProverService::finalize_shutdown(&health_cancel, health, Some(&repo)).await;
            assert!(outcome.unwrap_err().to_string().contains(expected));
            assert!(pool.is_closed());
            assert_closed(&[health_addr]).await;
        }

        let (pool, repo) = lazy_repo();
        let (r, r_addr) =
            ProverService::bind_rpc_server("requester", loopback, 1024, 1024).await.unwrap();
        let (w, w_addr) =
            ProverService::bind_rpc_server("worker", loopback, 1024, 1024).await.unwrap();
        let ready = Arc::new(AtomicBool::new(false));
        let poller_cancel = CancellationToken::new();
        let poller_joined = Arc::new(AtomicBool::new(false));
        let (pj, pc) = (Arc::clone(&poller_joined), poller_cancel.clone());
        let status_handle = tokio::spawn(async move {
            pc.cancelled().await;
            pj.store(true, Ordering::SeqCst);
        });
        let mut health = Some(tokio::spawn(async { Ok(()) }));
        let outcome = ProverService::supervise_and_drain(
            &ready,
            &CancellationToken::new(),
            &mut health,
            r.start(RpcModule::new(())),
            w.start(RpcModule::new(())),
            poller_cancel,
            status_handle,
        )
        .await;
        assert!(health.is_none());
        let _ =
            ProverService::finalize_shutdown(&CancellationToken::new(), None, Some(&repo)).await;
        assert!(
            outcome.unwrap_err().to_string().contains("health HTTP server exited unexpectedly")
        );
        assert!(!ready.load(Ordering::Acquire));
        assert!(poller_joined.load(Ordering::SeqCst));
        assert!(pool.is_closed());
        assert_closed(&[r_addr, w_addr]).await;

        // Panics/errors during shutdown drain and finalize propagate as errors (non-zero exit).
        let (r, _) =
            ProverService::bind_rpc_server("requester", loopback, 1024, 1024).await.unwrap();
        let (w, _) = ProverService::bind_rpc_server("worker", loopback, 1024, 1024).await.unwrap();
        let poller_cancel = CancellationToken::new();
        let pc = poller_cancel.clone();
        let panicking_poller = tokio::spawn(async move {
            pc.cancelled().await;
            panic!("simulated shutdown poller panic");
        });
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut health = Some(tokio::spawn(std::future::pending::<eyre::Result<()>>()));
        let err = ProverService::supervise_and_drain(
            &AtomicBool::new(false),
            &cancel,
            &mut health,
            r.start(RpcModule::new(())),
            w.start(RpcModule::new(())),
            poller_cancel,
            panicking_poller,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("status poller task panicked during shutdown"));
        if let Some(h) = health {
            ProverService::abort_bounded(h).await;
        }

        for (health_task, expected) in [
            (
                tokio::spawn(async { Err(eyre!("simulated health shutdown error")) }),
                "health HTTP server failed during shutdown",
            ),
            (
                tokio::spawn(async { panic!("simulated health shutdown panic") }),
                "health HTTP server task panicked during shutdown",
            ),
        ] {
            let err = ProverService::finalize_shutdown(
                &CancellationToken::new(),
                Some(health_task),
                None,
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains(expected), "got: {err:#}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_timeouts_abort_hung_tasks_and_return_error() {
        let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (r, _) =
            ProverService::bind_rpc_server("requester", loopback, 1024, 1024).await.unwrap();
        let (w, _) = ProverService::bind_rpc_server("worker", loopback, 1024, 1024).await.unwrap();

        let poller_dropped = Arc::new(AtomicBool::new(false));
        let pf = Arc::clone(&poller_dropped);
        let status_handle = tokio::spawn(async move {
            let _flag = DropFlag(pf);
            std::future::pending::<()>().await;
        });

        let cancel = CancellationToken::new();
        cancel.cancel();
        let start = Instant::now();
        let mut health = Some(tokio::spawn(std::future::pending::<eyre::Result<()>>()));
        let outcome = ProverService::supervise_and_drain(
            &AtomicBool::new(false),
            &cancel,
            &mut health,
            r.start(RpcModule::new(())),
            w.start(RpcModule::new(())),
            CancellationToken::new(),
            status_handle,
        )
        .await;
        assert!(outcome.unwrap_err().to_string().contains("timed out"));
        assert!(start.elapsed() >= ProverService::SHUTDOWN_DRAIN_TIMEOUT);
        assert!(poller_dropped.load(Ordering::SeqCst));
        if let Some(h) = health {
            ProverService::abort_bounded(h).await;
        }

        let (pool, repo) = lazy_repo();
        let health_dropped = Arc::new(AtomicBool::new(false));
        let hf = Arc::clone(&health_dropped);
        let hung_health = tokio::spawn(async move {
            let _flag = DropFlag(hf);
            std::future::pending::<eyre::Result<()>>().await
        });

        let start = Instant::now();
        let err = ProverService::finalize_shutdown(
            &CancellationToken::new(),
            Some(hung_health),
            Some(&repo),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(start.elapsed() >= ProverService::SHUTDOWN_FINALIZE_TIMEOUT);
        assert!(health_dropped.load(Ordering::SeqCst));
        assert!(pool.is_closed());
    }

    #[tokio::test]
    async fn shutdown_drain_times_out_on_hung_rpc_handler() {
        let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (r, r_addr) =
            ProverService::bind_rpc_server("requester", loopback, 1024, 1024).await.unwrap();
        let (w, _) = ProverService::bind_rpc_server("worker", loopback, 1024, 1024).await.unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (e2, r2) = (Arc::clone(&entered), Arc::clone(&release));
        let mut hung_mod = RpcModule::new(());
        hung_mod
            .register_async_method("test_hung", move |_, _, _| {
                let (e2, r2) = (Arc::clone(&e2), Arc::clone(&r2));
                async move {
                    e2.notify_one();
                    r2.notified().await;
                    Ok::<&'static str, jsonrpsee::types::ErrorObjectOwned>("done")
                }
            })
            .unwrap();
        let r_handle = r.start(hung_mod);
        let w_handle = w.start(RpcModule::new(()));

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"test_hung","params":[]}"#;
        let req = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(r_addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        entered.notified().await;

        tokio::time::pause();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let poller_cancel = CancellationToken::new();
        let pc = poller_cancel.clone();
        let status_handle = tokio::spawn(async move { pc.cancelled().await });
        let mut health = Some(tokio::spawn(std::future::pending::<eyre::Result<()>>()));
        let start = Instant::now();
        let outcome = ProverService::supervise_and_drain(
            &AtomicBool::new(false),
            &cancel,
            &mut health,
            r_handle,
            w_handle,
            poller_cancel,
            status_handle,
        )
        .await;
        assert!(outcome.unwrap_err().to_string().contains("timed out"));
        assert!(start.elapsed() >= ProverService::SHUTDOWN_DRAIN_TIMEOUT);
        release.notify_one();
        drop(stream);
        if let Some(h) = health {
            ProverService::abort_bounded(h).await;
        }
    }
}
