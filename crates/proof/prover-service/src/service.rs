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
    /// Returns an error if [`ServerConfig::check`] fails, any RPC body limit is zero,
    /// `status_poller_interval_secs` is zero, `stuck_request_timeout_mins` is not positive,
    /// or any two non-ephemeral listen addresses conflict.
    pub fn validate(&self) -> eyre::Result<()> {
        if let Err(msg) = self.server.check() {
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

        let addrs = [
            ("health_listen_addr", self.health_listen_addr),
            ("requester_rpc_listen_addr", self.requester_rpc_listen_addr),
            ("worker_rpc_listen_addr", self.worker_rpc_listen_addr),
        ];
        for (i, (lhs_name, lhs)) in addrs.iter().enumerate() {
            for (rhs_name, rhs) in &addrs[i + 1..] {
                if Self::listen_addrs_conflict(*lhs, *rhs) {
                    bail!("{lhs_name} ({lhs}) conflicts with {rhs_name} ({rhs})");
                }
            }
        }
        Ok(())
    }

    fn listen_addrs_conflict(lhs: SocketAddr, rhs: SocketAddr) -> bool {
        if lhs.port() == 0 || lhs.port() != rhs.port() {
            return false;
        }
        match (lhs.ip(), rhs.ip()) {
            (IpAddr::V4(a), IpAddr::V4(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
            (IpAddr::V6(a), IpAddr::V6(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
            _ => false,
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
    /// initialization fails, or any supervised component exits unexpectedly.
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
        let health_addr = health_server.local_addr();
        info!(addr = %health_addr, "starting prover health HTTP server");
        let health_handle =
            tokio::spawn(health_server.serve(Arc::clone(&ready), health_cancel.clone()));

        let init_repo = async move {
            let pool = db_config
                .init_pool()
                .await
                .map_err(|err| eyre!("failed to initialize database pool: {err:#}"))?;
            Ok(ProofRequestRepo::new(pool))
        };

        self.run_with_health(ready, health_cancel, health_handle, init_repo, cancel, |_, _| {})
            .await
    }

    async fn run_with_health<InitFut, OnBound>(
        &self,
        ready: Arc<AtomicBool>,
        health_cancel: CancellationToken,
        mut health_handle: JoinHandle<eyre::Result<()>>,
        init_repo: InitFut,
        cancel: CancellationToken,
        on_rpc_bound: OnBound,
    ) -> eyre::Result<()>
    where
        InitFut: Future<Output = eyre::Result<ProofRequestRepo>>,
        OnBound: FnOnce(SocketAddr, SocketAddr),
    {
        let _health_guard = health_cancel.clone().drop_guard();

        let repo = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("shutdown signal received before database connection initialized");
                Self::finalize_shutdown(&health_cancel, Some(health_handle), None).await;
                return Ok(());
            }
            res = &mut health_handle => {
                return Self::health_exit_error(res);
            }
            res = init_repo => match res {
                Ok(repo) => repo,
                Err(err) => {
                    Self::finalize_shutdown(&health_cancel, Some(health_handle), None).await;
                    return Err(err);
                }
            },
        };

        let (outcome, remaining_health) =
            self.serve_with_repo(&ready, &cancel, health_handle, &repo, on_rpc_bound).await;
        Self::finalize_shutdown(&health_cancel, remaining_health, Some(&repo)).await;
        outcome
    }

    async fn serve_with_repo<OnBound>(
        &self,
        ready: &AtomicBool,
        cancel: &CancellationToken,
        health_handle: JoinHandle<eyre::Result<()>>,
        repo: &ProofRequestRepo,
        on_rpc_bound: OnBound,
    ) -> (eyre::Result<()>, Option<JoinHandle<eyre::Result<()>>>)
    where
        OnBound: FnOnce(SocketAddr, SocketAddr),
    {
        if cancel.is_cancelled() {
            info!("shutdown signal received before binding RPC servers");
            return (Ok(()), Some(health_handle));
        }

        let ((requester_rpc_server, requester_local_addr), (worker_rpc_server, worker_local_addr)) =
            match self.bind_rpc_servers().await {
                Ok(bound) => bound,
                Err(err) => return (Err(err), Some(health_handle)),
            };

        if cancel.is_cancelled() {
            info!("shutdown signal received before starting RPC servers");
            return (Ok(()), Some(health_handle));
        }
        if health_handle.is_finished() {
            return (Self::health_exit_error(health_handle.await), None);
        }

        let prover_server = ProverServiceServer::new(repo.clone(), self.config.server);
        info!(
            addr = %requester_local_addr,
            max_request_body_bytes = self.config.requester_max_request_body_bytes,
            max_response_body_bytes = self.config.requester_max_response_body_bytes,
            "starting prover requester JSON-RPC service"
        );
        let requester_handle =
            requester_rpc_server.start(ProverRequesterApiServer::into_rpc(prover_server.clone()));

        info!(
            addr = %worker_local_addr,
            max_request_body_bytes = self.config.worker_max_request_body_bytes,
            max_response_body_bytes = self.config.worker_max_response_body_bytes,
            "starting prover worker JSON-RPC service"
        );
        let worker_handle = worker_rpc_server.start(ProverWorkerApiServer::into_rpc(prover_server));
        on_rpc_bound(requester_local_addr, worker_local_addr);

        let poller_cancel = CancellationToken::new();
        let _poller_guard = poller_cancel.clone().drop_guard();
        let status_poller = StatusPoller::new(
            repo.clone(),
            self.config.status_poller_interval_secs,
            self.config.stuck_request_timeout_mins,
            self.config.server.max_proof_retries,
            self.config.server.worker_queue,
        );
        let poller_task_cancel = poller_cancel.clone();
        let status_handle =
            tokio::spawn(async move { status_poller.run(poller_task_cancel).await });

        Self::supervise_and_drain(
            ready,
            cancel,
            health_handle,
            requester_handle,
            worker_handle,
            poller_cancel,
            status_handle,
        )
        .await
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

    async fn bind_rpc_servers(&self) -> eyre::Result<((Server, SocketAddr), (Server, SocketAddr))> {
        // SECURITY: Both unauthenticated APIs are internal.
        // Deployments must restrict them to trusted callers on a private network.
        let requester = Self::bind_rpc_server(
            "requester",
            self.config.requester_rpc_listen_addr,
            self.config.requester_max_request_body_bytes,
            self.config.requester_max_response_body_bytes,
        )
        .await?;
        let worker = Self::bind_rpc_server(
            "worker",
            self.config.worker_rpc_listen_addr,
            self.config.worker_max_request_body_bytes,
            self.config.worker_max_response_body_bytes,
        )
        .await?;
        Ok((requester, worker))
    }

    fn health_exit_error(res: Result<eyre::Result<()>, JoinError>) -> eyre::Result<()> {
        match res {
            Ok(Ok(())) => Err(eyre!("health HTTP server exited unexpectedly")),
            Ok(Err(err)) => Err(eyre!("health HTTP server failed: {err:#}")),
            Err(err) => Err(eyre!("health HTTP server task panicked: {err}")),
        }
    }

    async fn drain_rpc(slot: &mut Option<ServerHandle>) {
        if let Some(handle) = slot.as_ref() {
            handle.clone().stopped().await;
            *slot = None;
        }
    }

    async fn supervise_and_drain(
        ready: &AtomicBool,
        cancel: &CancellationToken,
        mut health_handle: JoinHandle<eyre::Result<()>>,
        requester_handle: ServerHandle,
        worker_handle: ServerHandle,
        poller_cancel: CancellationToken,
        mut status_handle: JoinHandle<()>,
    ) -> (eyre::Result<()>, Option<JoinHandle<eyre::Result<()>>>) {
        if !cancel.is_cancelled() {
            ready.store(true, Ordering::Release);
        }

        let mut health_exited = false;
        let mut status_exited = false;
        let mut requester_exited = false;
        let mut worker_exited = false;

        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                info!("shutdown signal received, draining prover service");
                Ok(())
            }
            res = &mut health_handle => {
                health_exited = true;
                Self::health_exit_error(res)
            }
            res = &mut status_handle => {
                status_exited = true;
                match res {
                    Ok(()) => Err(eyre!("status poller exited unexpectedly")),
                    Err(err) => Err(eyre!("status poller task failed: {err}")),
                }
            }
            () = requester_handle.clone().stopped() => {
                requester_exited = true;
                Err(eyre!("requester RPC server stopped unexpectedly"))
            }
            () = worker_handle.clone().stopped() => {
                worker_exited = true;
                Err(eyre!("worker RPC server stopped unexpectedly"))
            }
        };

        ready.store(false, Ordering::Release);
        poller_cancel.cancel();

        let mut requester = (!requester_exited).then_some(requester_handle);
        let mut worker = (!worker_exited).then_some(worker_handle);
        let mut status = (!status_exited).then_some(status_handle);

        for handle in [&requester, &worker].into_iter().flatten() {
            let _ = handle.stop();
        }

        let drain_deadline = Instant::now() + Self::SHUTDOWN_DRAIN_TIMEOUT;
        let poller_drain = async {
            if let Some(handle) = status.as_mut() {
                if let Err(err) = handle.await {
                    warn!(error = %err, "status poller task panicked during shutdown");
                }
                status = None;
            }
        };

        if tokio::time::timeout_at(drain_deadline, async {
            tokio::join!(
                Self::drain_rpc(&mut requester),
                Self::drain_rpc(&mut worker),
                poller_drain
            );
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
                handle.abort();
                let _ = handle.await;
            }
        }

        (outcome, (!health_exited).then_some(health_handle))
    }

    async fn finalize_shutdown(
        health_cancel: &CancellationToken,
        mut health_handle: Option<JoinHandle<eyre::Result<()>>>,
        repo: Option<&ProofRequestRepo>,
    ) {
        let finalize_deadline = Instant::now() + Self::SHUTDOWN_FINALIZE_TIMEOUT;
        health_cancel.cancel();
        let mut pool_done = repo.is_none();

        let health_drain = async {
            if let Some(handle) = health_handle.as_mut() {
                match handle.await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => warn!(error = %err, "health HTTP server exited with error"),
                    Err(err) => warn!(error = %err, "health HTTP server task panicked"),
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

        if tokio::time::timeout_at(finalize_deadline, async {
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
                handle.abort();
                let _ = handle.await;
            }
        }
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

    fn lazy_pool_and_repo() -> (PgPool, ProofRequestRepo) {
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

    fn spawn_cancel_tracker() -> (CancellationToken, Arc<AtomicBool>, JoinHandle<()>) {
        let cancel = CancellationToken::new();
        let joined = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&joined);
        let tok = cancel.clone();
        let handle = tokio::spawn(async move {
            tok.cancelled().await;
            flag.store(true, Ordering::SeqCst);
        });
        (cancel, joined, handle)
    }

    async fn spawn_health_server()
    -> (SocketAddr, Arc<AtomicBool>, CancellationToken, JoinHandle<eyre::Result<()>>) {
        let ready = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let server = HealthServer::bind("127.0.0.1:0".parse().expect("valid loopback addr"))
            .await
            .expect("test health server should bind");
        let addr = server.local_addr();
        let handle = tokio::spawn(server.serve(Arc::clone(&ready), cancel.clone()));
        (addr, ready, cancel, handle)
    }

    async fn http_request(addr: SocketAddr, request: &str) -> Option<(u16, String)> {
        let mut stream = TcpStream::connect(addr).await.ok()?;
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.ok()?;
        let response = String::from_utf8(raw).ok()?;
        let status = response
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())?;
        Some((status, response))
    }

    async fn http_get_status(addr: SocketAddr, path: &str) -> u16 {
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        http_request(addr, &req).await.expect("HTTP GET should succeed").0
    }

    async fn send_raw_rpc(addr: SocketAddr, body: &str) -> (u16, String) {
        let req = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        http_request(addr, &req).await.expect("RPC POST should succeed")
    }

    async fn wait_for_health_status(addr: SocketAddr, path: &str, expected: u16) {
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some((status, _)) = http_request(addr, &req).await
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

    fn parse_rpc_error_code(response: &str) -> i32 {
        let (_, body) = response.split_once("\r\n\r\n").expect("HTTP response should have body");
        let parsed: serde_json::Value =
            serde_json::from_str(body).expect("RPC response body should be valid JSON");
        parsed["error"]["code"]
            .as_i64()
            .and_then(|code| i32::try_from(code).ok())
            .expect("RPC error response should carry an integer error code")
    }

    async fn assert_listeners_closed(addrs: &[SocketAddr]) {
        for addr in addrs {
            assert!(TcpStream::connect(addr).await.is_err(), "listener {addr} should be closed");
        }
    }

    #[test]
    fn config_validate_rejects_invalid_fields_and_port_conflicts() {
        ephemeral_config().validate().expect("default test config should be valid");

        type MutateConfig = fn(&mut ProverServiceConfig);
        let cases: [(&str, MutateConfig); 10] = [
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
                c.requester_rpc_listen_addr = "127.0.0.1:9001".parse().unwrap();
                c.worker_rpc_listen_addr = "127.0.0.1:9001".parse().unwrap();
            }),
        ];
        for (expected, mutate) in cases {
            let mut cfg = ephemeral_config();
            mutate(&mut cfg);
            let err = cfg.validate().expect_err("invalid config should be rejected").to_string();
            assert!(err.contains(expected), "error should contain '{expected}', got: {err}");
        }

        // Distinct non-wildcard IPs on the same port do not conflict.
        let mut distinct_ips = ephemeral_config();
        distinct_ips.requester_rpc_listen_addr = "127.0.0.1:9000".parse().unwrap();
        distinct_ips.worker_rpc_listen_addr = "127.0.0.2:9000".parse().unwrap();
        distinct_ips.validate().expect("distinct non-wildcard IPs on the same port should pass");
    }

    #[tokio::test]
    async fn run_validates_config_and_pre_cancel_before_binding_health_port() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let occupied_addr = occupied.local_addr().expect("read occupied addr");

        let mut bad_cfg = ephemeral_config();
        bad_cfg.health_listen_addr = occupied_addr;
        bad_cfg.status_poller_interval_secs = 0;
        let err = ProverService::new(bad_cfg)
            .run(unreachable_db_config(), CancellationToken::new())
            .await
            .expect_err("invalid config should fail before bind");
        assert!(err.to_string().contains("status_poller_interval_secs"), "got: {err:#}");

        let mut conflict_cfg = ephemeral_config();
        conflict_cfg.health_listen_addr = occupied_addr;
        conflict_cfg.requester_rpc_listen_addr = occupied_addr;
        let err = ProverService::new(conflict_cfg)
            .run(unreachable_db_config(), CancellationToken::new())
            .await
            .expect_err("conflicting listen addrs should fail before bind");
        assert!(err.to_string().contains("conflicts with"), "got: {err:#}");

        let mut occupied_health = ephemeral_config();
        occupied_health.health_listen_addr = occupied_addr;
        let cancel = CancellationToken::new();
        cancel.cancel();
        ProverService::new(occupied_health)
            .run(unreachable_db_config(), cancel)
            .await
            .expect("pre-cancelled run should exit cleanly before bind");

        let err = ProverService::new(occupied_health)
            .run(unreachable_db_config(), CancellationToken::new())
            .await
            .expect_err("occupied health port should fail startup");
        assert!(err.to_string().contains("failed to bind health server"), "got: {err:#}");

        drop(occupied);
    }

    #[tokio::test]
    async fn run_serves_healthz_200_and_readyz_503_during_db_init_and_cancels_cleanly() {
        let (health_addr, ready, health_cancel, health_handle) = spawn_health_server().await;
        let cancel = CancellationToken::new();
        let (init_started_tx, init_started_rx) = oneshot::channel();

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::new(ephemeral_config())
                .run_with_health(
                    ready,
                    health_cancel,
                    health_handle,
                    async move {
                        let _ = init_started_tx.send(());
                        std::future::pending::<eyre::Result<ProofRequestRepo>>().await
                    },
                    service_cancel,
                    |_, _| {},
                )
                .await
        });

        init_started_rx.await.expect("DB init should start");
        wait_for_health_status(health_addr, "/healthz", 200).await;
        assert_eq!(http_get_status(health_addr, "/readyz").await, 503);

        cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("service should stop promptly on cancel during DB init")
            .expect("service task should not panic");
        assert!(result.is_ok(), "cancel during DB init should return Ok: {result:?}");
        assert_listeners_closed(&[health_addr]).await;
    }

    #[tokio::test]
    async fn run_cleans_up_on_db_init_error_health_exit_and_rpc_bind_failure() {
        // 1. DB init failure stops health server.
        let (health_addr, ready, health_cancel, health_handle) = spawn_health_server().await;
        let err = ProverService::new(ephemeral_config())
            .run_with_health(
                ready,
                health_cancel,
                health_handle,
                async { Err(eyre!("simulated postgres failure")) },
                CancellationToken::new(),
                |_, _| {},
            )
            .await
            .expect_err("DB init error should propagate");
        assert!(err.to_string().contains("simulated postgres failure"), "got: {err:#}");
        assert_listeners_closed(&[health_addr]).await;

        // 2. Unexpected health exit during DB init fails startup.
        let err = ProverService::new(ephemeral_config())
            .run_with_health(
                Arc::new(AtomicBool::new(false)),
                CancellationToken::new(),
                tokio::spawn(async { Err(eyre!("simulated health accept failure")) }),
                std::future::pending::<eyre::Result<ProofRequestRepo>>(),
                CancellationToken::new(),
                |_, _| {},
            )
            .await
            .expect_err("health failure during DB init should fail startup");
        assert!(
            err.to_string().contains("health HTTP server failed: simulated health accept failure"),
            "got: {err:#}"
        );

        // 3. RPC bind failure after DB init closes pool and stops health server.
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied worker port");
        let mut config = ephemeral_config();
        config.worker_rpc_listen_addr = occupied.local_addr().expect("read occupied addr");
        let (pool, repo) = lazy_pool_and_repo();
        let (health_addr, ready, health_cancel, health_handle) = spawn_health_server().await;

        let err = ProverService::new(config)
            .run_with_health(
                ready,
                health_cancel,
                health_handle,
                async move { Ok(repo) },
                CancellationToken::new(),
                |_, _| {},
            )
            .await
            .expect_err("occupied worker port should fail startup");
        assert!(err.to_string().contains("failed to bind worker RPC server"), "got: {err:#}");
        assert!(pool.is_closed(), "DB pool should close on RPC bind failure");
        assert_listeners_closed(&[health_addr]).await;
        drop(occupied);
    }

    #[tokio::test]
    async fn run_with_health_serves_split_rpcs_readyz_and_shuts_down_cleanly() {
        let (pool, repo) = lazy_pool_and_repo();
        let (health_addr, ready, health_cancel, health_handle) = spawn_health_server().await;
        let (bound_tx, bound_rx) = oneshot::channel();
        let cancel = CancellationToken::new();

        let service_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            ProverService::new(ephemeral_config())
                .run_with_health(
                    ready,
                    health_cancel,
                    health_handle,
                    async move { Ok(repo) },
                    service_cancel,
                    move |req_addr, wrk_addr| {
                        let _ = bound_tx.send((req_addr, wrk_addr));
                    },
                )
                .await
        });

        let (requester_addr, worker_addr) = tokio::time::timeout(Duration::from_secs(5), bound_rx)
            .await
            .expect("RPC servers should bind promptly")
            .expect("bound addresses should be reported");
        wait_for_health_status(health_addr, "/readyz", 200).await;
        assert_eq!(http_get_status(health_addr, "/healthz").await, 200);
        assert!(!pool.is_closed(), "DB pool should remain open while serving");

        // Verify requester and worker APIs are mounted on their respective listeners, not swapped.
        let requester_method = r#"{"jsonrpc":"2.0","id":1,"method":"prover_getProof","params":[]}"#;
        let worker_method =
            r#"{"jsonrpc":"2.0","id":1,"method":"prover_getNextProof","params":[]}"#;
        assert_ne!(
            parse_rpc_error_code(&send_raw_rpc(requester_addr, requester_method).await.1),
            METHOD_NOT_FOUND_CODE
        );
        assert_eq!(
            parse_rpc_error_code(&send_raw_rpc(requester_addr, worker_method).await.1),
            METHOD_NOT_FOUND_CODE
        );
        assert_ne!(
            parse_rpc_error_code(&send_raw_rpc(worker_addr, worker_method).await.1),
            METHOD_NOT_FOUND_CODE
        );
        assert_eq!(
            parse_rpc_error_code(&send_raw_rpc(worker_addr, requester_method).await.1),
            METHOD_NOT_FOUND_CODE
        );

        cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("service should exit promptly on cancel")
            .expect("service task should not panic");
        assert!(result.is_ok(), "graceful shutdown should return Ok: {result:?}");
        assert!(pool.is_closed(), "DB pool should close on shutdown");
        assert_listeners_closed(&[requester_addr, worker_addr, health_addr]).await;
    }

    #[tokio::test]
    async fn bind_rpc_servers_enforces_asymmetric_limits_and_disables_batches() {
        let mut config = ephemeral_config();
        config.requester_max_request_body_bytes = 512;
        config.requester_max_response_body_bytes = 4096;
        config.worker_max_request_body_bytes = 4096;
        config.worker_max_response_body_bytes = 512;

        let ((requester_server, requester_addr), (worker_server, worker_addr)) =
            ProverService::new(config).bind_rpc_servers().await.expect("RPC servers should bind");

        let echo_module = || {
            let mut module = RpcModule::new(());
            module
                .register_method("test_echo", |params, _, _| {
                    let (resp_len, _padding): (usize, String) = params.parse()?;
                    Ok::<String, jsonrpsee::types::ErrorObjectOwned>("x".repeat(resp_len))
                })
                .expect("test_echo should register");
            module
        };

        let requester_handle = requester_server.start(echo_module());
        let worker_handle = worker_server.start(echo_module());

        // Asymmetric request-body caps: requester 512 B, worker 4096 B.
        let medium_req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[10,"{}"]}}"#,
            "a".repeat(700)
        );
        assert_eq!(send_raw_rpc(requester_addr, &medium_req).await.0, 413);
        assert_eq!(send_raw_rpc(worker_addr, &medium_req).await.0, 200);

        let huge_req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[10,"{}"]}}"#,
            "a".repeat(5000)
        );
        assert_eq!(send_raw_rpc(worker_addr, &huge_req).await.0, 413);

        // Asymmetric response-body caps: requester 4096 B, worker 512 B.
        let medium_resp = r#"{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[700,""]}"#;
        let (req_status, req_body) = send_raw_rpc(requester_addr, medium_resp).await;
        assert_eq!(req_status, 200);
        assert!(req_body.contains(&"x".repeat(700)));

        let (_, worker_body) = send_raw_rpc(worker_addr, medium_resp).await;
        assert_eq!(parse_rpc_error_code(&worker_body), OVERSIZED_RESPONSE_CODE);

        let huge_resp = r#"{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[5000,""]}"#;
        let (_, req_huge_body) = send_raw_rpc(requester_addr, huge_resp).await;
        assert_eq!(parse_rpc_error_code(&req_huge_body), OVERSIZED_RESPONSE_CODE);

        // Batch requests disabled on both servers.
        let batch_req = r#"[{"jsonrpc":"2.0","id":1,"method":"test_echo","params":[1,""]}]"#;
        for addr in [requester_addr, worker_addr] {
            let (status, body) = send_raw_rpc(addr, batch_req).await;
            assert_eq!(status, 200);
            assert_eq!(parse_rpc_error_code(&body), BATCHES_NOT_SUPPORTED_CODE);
        }

        let _ = requester_handle.stop();
        let _ = worker_handle.stop();
        requester_handle.stopped().await;
        worker_handle.stopped().await;
    }

    #[tokio::test]
    async fn supervise_flips_readyz_drains_in_flight_rpc_and_poller_then_closes_pool() {
        let (pool, repo) = lazy_pool_and_repo();
        let (health_addr, ready, health_cancel, health_handle) = spawn_health_server().await;
        let ((requester_server, requester_addr), (worker_server, worker_addr)) =
            ProverService::new(ephemeral_config())
                .bind_rpc_servers()
                .await
                .expect("RPC servers should bind");

        let rpc_entered = Arc::new(Notify::new());
        let allow_rpc_finish = Arc::new(Notify::new());
        let entered = Arc::clone(&rpc_entered);
        let release = Arc::clone(&allow_rpc_finish);
        let mut requester_module = RpcModule::new(());
        requester_module
            .register_async_method("test_slow", move |_, _, _| {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok::<&'static str, jsonrpsee::types::ErrorObjectOwned>("drained")
                }
            })
            .expect("test_slow should register");

        let requester_handle = requester_server.start(requester_module);
        let worker_handle = worker_server.start(RpcModule::new(()));
        let (poller_cancel, poller_finished, status_handle) = spawn_cancel_tracker();

        let cancel = CancellationToken::new();
        let service_cancel = cancel.clone();
        let service_ready = Arc::clone(&ready);
        let service_handle = tokio::spawn(async move {
            let (outcome, remaining_health) = ProverService::supervise_and_drain(
                &service_ready,
                &service_cancel,
                health_handle,
                requester_handle,
                worker_handle,
                poller_cancel,
                status_handle,
            )
            .await;
            ProverService::finalize_shutdown(&health_cancel, remaining_health, Some(&repo)).await;
            outcome
        });

        wait_for_health_status(health_addr, "/readyz", 200).await;

        let client = HttpClientBuilder::default()
            .build(format!("http://{requester_addr}"))
            .expect("client should build");
        let rpc_call =
            tokio::spawn(
                async move { client.request::<String, _>("test_slow", rpc_params![]).await },
            );
        rpc_entered.notified().await;

        // Cancel during the in-flight RPC; /readyz flips to 503 while /healthz and pool stay open.
        cancel.cancel();
        wait_for_health_status(health_addr, "/readyz", 503).await;
        assert_eq!(http_get_status(health_addr, "/healthz").await, 200);
        assert!(!service_handle.is_finished(), "must wait for in-flight RPC before exiting");
        assert!(!pool.is_closed(), "DB pool must stay open while in-flight RPC drains");

        allow_rpc_finish.notify_one();
        assert_eq!(rpc_call.await.unwrap().unwrap(), "drained");

        let outcome = tokio::time::timeout(Duration::from_secs(5), service_handle)
            .await
            .expect("service should exit promptly once in-flight RPC finishes")
            .expect("service task should not panic");
        assert!(outcome.is_ok(), "graceful shutdown should return Ok: {outcome:?}");
        assert!(poller_finished.load(Ordering::SeqCst));
        assert!(pool.is_closed());
        assert_listeners_closed(&[requester_addr, worker_addr, health_addr]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn drain_and_finalize_abort_hung_tasks_at_deadlines_and_close_pool() {
        let ((requester_server, _), (worker_server, _)) =
            ProverService::new(ephemeral_config()).bind_rpc_servers().await.expect("bind");

        let poller_dropped = Arc::new(AtomicBool::new(false));
        let poller_flag = Arc::clone(&poller_dropped);
        let status_handle = tokio::spawn(async move {
            let _flag = DropFlag(poller_flag);
            std::future::pending::<()>().await;
        });

        let cancel = CancellationToken::new();
        cancel.cancel();
        let start = Instant::now();
        let (outcome, remaining_health) = ProverService::supervise_and_drain(
            &AtomicBool::new(false),
            &cancel,
            tokio::spawn(std::future::pending::<eyre::Result<()>>()),
            requester_server.start(RpcModule::new(())),
            worker_server.start(RpcModule::new(())),
            CancellationToken::new(),
            status_handle,
        )
        .await;
        assert!(outcome.is_ok(), "cancel shutdown should return Ok: {outcome:?}");
        assert!(start.elapsed() >= ProverService::SHUTDOWN_DRAIN_TIMEOUT);
        assert!(poller_dropped.load(Ordering::SeqCst));
        if let Some(h) = remaining_health {
            h.abort();
            let _ = h.await;
        }

        let (pool, repo) = lazy_pool_and_repo();
        let health_dropped = Arc::new(AtomicBool::new(false));
        let health_flag = Arc::clone(&health_dropped);
        let hung_health = tokio::spawn(async move {
            let _flag = DropFlag(health_flag);
            std::future::pending::<eyre::Result<()>>().await
        });

        let finalize_start = Instant::now();
        ProverService::finalize_shutdown(&CancellationToken::new(), Some(hung_health), Some(&repo))
            .await;
        assert!(finalize_start.elapsed() >= ProverService::SHUTDOWN_FINALIZE_TIMEOUT);
        assert!(health_dropped.load(Ordering::SeqCst));
        assert!(pool.is_closed());
    }

    #[tokio::test]
    async fn supervise_returns_error_and_drains_on_unexpected_component_exits() {
        for (status_handle, expected_err) in [
            (tokio::spawn(async {}), "exited unexpectedly"),
            (tokio::spawn(async { panic!("simulated poller panic") }), "status poller task failed"),
        ] {
            let (pool, repo) = lazy_pool_and_repo();
            let (health_addr, ready, health_cancel, health_handle) = spawn_health_server().await;
            let ((req_srv, _), (wrk_srv, _)) =
                ProverService::new(ephemeral_config()).bind_rpc_servers().await.expect("bind");
            let (outcome, remaining_health) = ProverService::supervise_and_drain(
                &ready,
                &CancellationToken::new(),
                health_handle,
                req_srv.start(RpcModule::new(())),
                wrk_srv.start(RpcModule::new(())),
                CancellationToken::new(),
                status_handle,
            )
            .await;
            ProverService::finalize_shutdown(&health_cancel, remaining_health, Some(&repo)).await;
            let err = outcome.expect_err("unexpected poller exit should err").to_string();
            assert!(err.contains(expected_err), "expected '{expected_err}', got: {err}");
            assert!(pool.is_closed());
            assert_listeners_closed(&[health_addr]).await;
        }

        // Unexpected health exit drains poller, stops RPC listeners, and closes pool.
        let (pool, repo) = lazy_pool_and_repo();
        let ((req_srv, req_addr), (wrk_srv, wrk_addr)) =
            ProverService::new(ephemeral_config()).bind_rpc_servers().await.expect("bind");
        let ready = Arc::new(AtomicBool::new(false));
        let (poller_cancel, poller_joined, status_handle) = spawn_cancel_tracker();

        let (outcome, remaining_health) = ProverService::supervise_and_drain(
            &ready,
            &CancellationToken::new(),
            tokio::spawn(async { Ok(()) }),
            req_srv.start(RpcModule::new(())),
            wrk_srv.start(RpcModule::new(())),
            poller_cancel,
            status_handle,
        )
        .await;
        assert!(remaining_health.is_none());
        ProverService::finalize_shutdown(&CancellationToken::new(), remaining_health, Some(&repo))
            .await;
        assert!(
            outcome
                .expect_err("health exit should err")
                .to_string()
                .contains("health HTTP server exited unexpectedly")
        );
        assert!(!ready.load(Ordering::Acquire));
        assert!(poller_joined.load(Ordering::SeqCst));
        assert!(pool.is_closed());
        assert_listeners_closed(&[req_addr, wrk_addr]).await;
    }
}
